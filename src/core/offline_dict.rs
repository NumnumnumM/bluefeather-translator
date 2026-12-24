//! 0ms Offline Core English-Chinese Dictionary + Lemmatizer + Dual-Track AI Word Card Merger.
//!
//! Architecture:
//! - Embedded high-frequency CET4 / CET6 / 考研 / IELTS / GRE / Academic core lexicon
//!   compressed at build time via Windows `cabinet.dll` MSZIP (`0` idle RAM until first lookup).
//! - Optional user extension dictionaries in `%LOCALAPPDATA%\Bluefeather-Translator\dict\`:
//!   supports both UTF-8 `.tsv` (`word\tphonetic\ttags\tdefinitions`) and read-only SQLite
//!   `.db`/`.sqlite`/`.sqlite3` databases (ECDICT `stardict` or `entries` schema via Windows
//!   built-in `winsqlite3.dll`).
//! - English irregular + regular morphological lemmatization (`-s/-es/-ies/-ves/-ed/-ied/-ing/
//!   -er/-est/-ly` and doubled-consonant stems).
//! - Seamless dual-track merging into canonical `[词头]`/`[音标]`/`[标签]`/`[释义]`/`[例句]`
//!   Word Card markup so Popup, MainWindow, Deep Analysis, Vocab Flashcards, and Anki export
//!   all benefit automatically with 0ms instant headword rendering and full offline resilience.

use crate::core::config::app_data_dir;
use crate::core::preview_html::decompress_embedded_blob;
use crate::core::word_card::{normalize_pos, parse_word_card, WordCardData, WordSense};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;
use windows::core::w;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

const CORE_DICT_BLOB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/offline_core_en_zh.dict.bin"));

const MAX_USER_TSV_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CACHED_TSV_FILES: usize = 16;
const MAX_CACHED_SQLITE_FILES: usize = 8;
const MAX_BINARY_NOCASE_FALLBACK_ROWS: usize = 50_000;
const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;

/// Single dictionary lookup result from either user extension dictionaries or the embedded core lexicon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineDictEntry {
    /// Canonical lemma / headword stored in the dictionary.
    pub word: String,
    /// IPA phonetic transcription (e.g. `"/ɪˈfemərəl/"`).
    pub phonetic: String,
    /// Exam / frequency tags (e.g. `"CET4 · 考研 · IELTS"`).
    pub tags: String,
    /// Ordered list of POS + Chinese definitions (e.g. `["v. 放弃；抛弃", "n. 放任"]`).
    pub senses: Vec<String>,
    /// Populated when the queried form was inflected and resolved via lemmatization.
    pub matched_from: Option<String>,
    /// `true` when served from a user-installed extension dictionary in `dict/`.
    pub from_user_dict: bool,
}

/// Zero-copy binary reader over a single contiguous MSZIP-decompressed `BDC1` buffer (~115 KB,
/// 1 permanent heap allocation, O(log N) slice binary search with 0 per-query allocations).
struct CoreBinaryDict {
    blob: Box<[u8]>,
    entry_count: usize,
    tag_count: usize,
    entries_offset: usize,
    pool_offset: usize,
}

impl CoreBinaryDict {
    fn empty() -> Self {
        Self {
            blob: Box::new([]),
            entry_count: 0,
            tag_count: 0,
            entries_offset: 0,
            pool_offset: 0,
        }
    }

    fn from_bytes(bytes: Vec<u8>) -> Option<Self> {
        if bytes.len() < 16 || &bytes[0..4] != b"BDC1" {
            return None;
        }
        let entry_count = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
        let tag_count = u16::from_le_bytes(bytes[8..10].try_into().ok()?) as usize;
        let pool_offset = u32::from_le_bytes(bytes[12..16].try_into().ok()?) as usize;
        let entries_offset = 16usize.checked_add(tag_count.checked_mul(8)?)?;
        let expected_pool = entries_offset.checked_add(entry_count.checked_mul(12)?)?;
        if expected_pool != pool_offset || pool_offset > bytes.len() {
            return None;
        }
        Some(Self {
            blob: bytes.into_boxed_slice(),
            entry_count,
            tag_count,
            entries_offset,
            pool_offset,
        })
    }

    #[inline]
    fn len(&self) -> usize {
        self.entry_count
    }

    fn read_u16(&self, off: usize) -> Option<u16> {
        Some(u16::from_le_bytes(self.blob.get(off..off + 2)?.try_into().ok()?))
    }

    fn read_u32(&self, off: usize) -> Option<u32> {
        Some(u32::from_le_bytes(self.blob.get(off..off + 4)?.try_into().ok()?))
    }

    fn pool_str(&self, rel_off: usize, len: usize) -> Option<&str> {
        let start = self.pool_offset.checked_add(rel_off)?;
        let end = start.checked_add(len)?;
        std::str::from_utf8(self.blob.get(start..end)?).ok()
    }

    fn lookup(&self, lower_cand: &str) -> Option<OfflineDictEntry> {
        if self.entry_count == 0 || !lower_cand.is_ascii() {
            return None;
        }
        let needle = lower_cand.as_bytes();
        let mut lo = 0usize;
        let mut hi = self.entry_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let rec = self.entries_offset + mid * 12;
            let str_off = self.read_u32(rec)? as usize;
            let word_len = self.read_u16(rec + 4)? as usize;
            let word_start = self.pool_offset.checked_add(str_off)?;
            let word_bytes = self.blob.get(word_start..word_start.checked_add(word_len)?)?;
            match cmp_ascii_lower_bytes(word_bytes, needle) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let phon_len = self.read_u16(rec + 6)? as usize;
                    let defs_len = self.read_u16(rec + 8)? as usize;
                    let tag_id = self.read_u16(rec + 10)? as usize;
                    if tag_id >= self.tag_count {
                        return None;
                    }
                    let tag_rec = 16 + tag_id * 8;
                    let tag_off = self.read_u32(tag_rec)? as usize;
                    let tag_len = self.read_u32(tag_rec + 4)? as usize;

                    let word = self.pool_str(str_off, word_len)?.to_string();
                    let phonetic = self.pool_str(str_off + word_len, phon_len)?.to_string();
                    let defs_raw = self.pool_str(str_off + word_len + phon_len, defs_len)?;
                    let tags = self.pool_str(tag_off, tag_len)?.to_string();
                    let senses: Vec<String> = if defs_raw.is_empty() {
                        Vec::new()
                    } else {
                        defs_raw.split('\x1F').map(str::to_string).collect()
                    };
                    return Some(OfflineDictEntry {
                        word,
                        phonetic,
                        tags,
                        senses,
                        matched_from: None,
                        from_user_dict: false,
                    });
                }
            }
        }
        None
    }
}

#[inline]
fn cmp_ascii_lower_bytes(a: &[u8], b_already_lower: &[u8]) -> std::cmp::Ordering {
    let min_len = a.len().min(b_already_lower.len());
    for i in 0..min_len {
        let la = a[i].to_ascii_lowercase();
        let lb = b_already_lower[i];
        if la != lb {
            return la.cmp(&lb);
        }
    }
    a.len().cmp(&b_already_lower.len())
}

static BUILTIN_DICT: OnceLock<CoreBinaryDict> = OnceLock::new();

fn builtin_dict() -> &'static CoreBinaryDict {
    BUILTIN_DICT.get_or_init(|| {
        decompress_embedded_blob(CORE_DICT_BLOB)
            .ok()
            .and_then(CoreBinaryDict::from_bytes)
            .unwrap_or_else(CoreBinaryDict::empty)
    })
}

/// Default directory where users may place optional `.tsv` or ECDICT-compatible `.db`/`.sqlite`
/// extension dictionaries (`%LOCALAPPDATA%\Bluefeather-Translator\dict\`).
pub fn user_dict_dir() -> PathBuf {
    app_data_dir().join("dict")
}

/// Parse UTF-8 TSV lines `word\tphonetic\ttags\tdefinition` (with ` || ` or `\n` separating senses).
pub fn parse_tsv_dictionary(text: &str, from_user_dict: bool) -> HashMap<String, OfflineDictEntry> {
    let mut map = HashMap::new();
    let cleaned = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    for raw_line in cleaned.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.splitn(4, '\t');
        let Some(word_raw) = cols.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let phonetic_raw = cols.next().map(str::trim).unwrap_or("");
        let tags_raw = cols.next().map(str::trim).unwrap_or("");
        let def_raw = cols.next().map(str::trim).unwrap_or("");
        if def_raw.is_empty() {
            continue;
        }
        let senses = split_definition_senses(def_raw);
        if senses.is_empty() {
            continue;
        }
        let key = word_raw.to_ascii_lowercase();
        let entry = OfflineDictEntry {
            word: word_raw.to_string(),
            phonetic: format_phonetic(phonetic_raw),
            tags: normalize_exam_tags(tags_raw),
            senses,
            matched_from: None,
            from_user_dict,
        };
        map.entry(key).or_insert(entry);
    }
    map
}

fn format_phonetic(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    if (t.starts_with('/') && t.ends_with('/')) || (t.starts_with('[') && t.ends_with(']')) {
        t.to_string()
    } else {
        format!("/{t}/")
    }
}

/// Normalize ECDICT short tags (`zk gk cet4 cet6 ky toefl ielts gre`) or already-formatted
/// tags (`CET4 · 考研 · IELTS`) into consistent display labels.
pub fn normalize_exam_tags(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains('·') {
        return trimmed.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    for tok in trimmed.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '/' | '|')) {
        let t = tok.trim();
        if t.is_empty() {
            continue;
        }
        let mapped = match t.to_ascii_lowercase().as_str() {
            "zk" => "中考",
            "gk" => "高考",
            "cet4" => "CET4",
            "cet6" => "CET6",
            "ky" => "考研",
            "ielts" => "IELTS",
            "toefl" => "TOEFL",
            "gre" => "GRE",
            "ox3000" => "牛津3000",
            "ox5000" => "牛津5000",
            _ => t,
        };
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(mapped)) {
            out.push(mapped.to_string());
        }
    }
    out.join(" · ")
}

fn split_definition_senses(raw: &str) -> Vec<String> {
    let normalized = raw
        .replace("\\n", "\n")
        .replace(" || ", "\n")
        .replace("||", "\n");
    normalized
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

// ---------------------------------------------------------------------------
// English Morphological Lemmatizer (Irregular + Regular Rules)
// ---------------------------------------------------------------------------

/// Strictly ASCII-sorted irregular morphological table (`binary_search_by_key` O(log N)).
const IRREGULAR_LEMMAS: &[(&str, &str)] = &[
    ("am", "be"),
    ("analyses", "analysis"),
    ("are", "be"),
    ("arisen", "arise"),
    ("arose", "arise"),
    ("became", "become"),
    ("been", "be"),
    ("began", "begin"),
    ("begun", "begin"),
    ("being", "be"),
    ("best", "good"),
    ("better", "good"),
    ("bit", "bite"),
    ("bitten", "bite"),
    ("bled", "bleed"),
    ("bore", "bear"),
    ("born", "bear"),
    ("borne", "bear"),
    ("bought", "buy"),
    ("bound", "bind"),
    ("bred", "breed"),
    ("broke", "break"),
    ("broken", "break"),
    ("brought", "bring"),
    ("built", "build"),
    ("came", "come"),
    ("caught", "catch"),
    ("children", "child"),
    ("chose", "choose"),
    ("chosen", "choose"),
    ("crises", "crisis"),
    ("criteria", "criterion"),
    ("dealt", "deal"),
    ("did", "do"),
    ("does", "do"),
    ("done", "do"),
    ("drank", "drink"),
    ("drawn", "draw"),
    ("drew", "draw"),
    ("driven", "drive"),
    ("drove", "drive"),
    ("drunk", "drink"),
    ("fallen", "fall"),
    ("fed", "feed"),
    ("feet", "foot"),
    ("fell", "fall"),
    ("felt", "feel"),
    ("fled", "flee"),
    ("flew", "fly"),
    ("flown", "fly"),
    ("foci", "focus"),
    ("forbade", "forbid"),
    ("forbidden", "forbid"),
    ("forgave", "forgive"),
    ("forgiven", "forgive"),
    ("forgot", "forget"),
    ("forgotten", "forget"),
    ("found", "find"),
    ("froze", "freeze"),
    ("frozen", "freeze"),
    ("further", "far"),
    ("gave", "give"),
    ("geese", "goose"),
    ("given", "give"),
    ("goes", "go"),
    ("gone", "go"),
    ("grew", "grow"),
    ("grown", "grow"),
    ("had", "have"),
    ("has", "have"),
    ("having", "have"),
    ("heard", "hear"),
    ("held", "hold"),
    ("hid", "hide"),
    ("hidden", "hide"),
    ("hypotheses", "hypothesis"),
    ("indices", "index"),
    ("is", "be"),
    ("kept", "keep"),
    ("knew", "know"),
    ("known", "know"),
    ("led", "lead"),
    ("left", "leave"),
    ("lit", "light"),
    ("lost", "lose"),
    ("made", "make"),
    ("matrices", "matrix"),
    ("meant", "mean"),
    ("media", "medium"),
    ("men", "man"),
    ("met", "meet"),
    ("mice", "mouse"),
    ("overcame", "overcome"),
    ("paid", "pay"),
    ("people", "person"),
    ("phenomena", "phenomenon"),
    ("proven", "prove"),
    ("radii", "radius"),
    ("ran", "run"),
    ("rang", "ring"),
    ("risen", "rise"),
    ("rose", "rise"),
    ("rung", "ring"),
    ("said", "say"),
    ("sang", "sing"),
    ("sank", "sink"),
    ("sat", "sit"),
    ("saw", "see"),
    ("seen", "see"),
    ("sent", "send"),
    ("shown", "show"),
    ("shrank", "shrink"),
    ("shrunk", "shrink"),
    ("slept", "sleep"),
    ("sought", "seek"),
    ("spent", "spend"),
    ("spoke", "speak"),
    ("spoken", "speak"),
    ("sprang", "spring"),
    ("sprung", "spring"),
    ("stimuli", "stimulus"),
    ("stole", "steal"),
    ("stolen", "steal"),
    ("stood", "stand"),
    ("struck", "strike"),
    ("stuck", "stick"),
    ("sung", "sing"),
    ("sunk", "sink"),
    ("swam", "swim"),
    ("swept", "sweep"),
    ("swore", "swear"),
    ("sworn", "swear"),
    ("swum", "swim"),
    ("taken", "take"),
    ("taught", "teach"),
    ("teeth", "tooth"),
    ("theses", "thesis"),
    ("thought", "think"),
    ("threw", "throw"),
    ("thrown", "throw"),
    ("told", "tell"),
    ("took", "take"),
    ("tore", "tear"),
    ("torn", "tear"),
    ("undergone", "undergo"),
    ("understood", "understand"),
    ("underwent", "undergo"),
    ("vertices", "vertex"),
    ("was", "be"),
    ("went", "go"),
    ("wept", "weep"),
    ("were", "be"),
    ("withdrawn", "withdraw"),
    ("withdrew", "withdraw"),
    ("woke", "wake"),
    ("woken", "wake"),
    ("women", "woman"),
    ("won", "win"),
    ("wore", "wear"),
    ("worn", "wear"),
    ("worst", "worse"),
    ("wound", "wind"),
    ("written", "write"),
    ("wrote", "write"),
];

fn clean_query_token(raw: &str) -> &str {
    raw.trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '.' | ','
                    | ';'
                    | ':'
                    | '!'
                    | '?'
                    | '"'
                    | '\''
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | '`'
                    | '*'
                    | '_'
            )
        })
        .trim()
}

fn is_ascii_consonant(b: u8) -> bool {
    b.is_ascii_alphabetic() && !matches!(b, b'a' | b'e' | b'i' | b'o' | b'u')
}

fn push_unique(out: &mut Vec<String>, cand: String) {
    if !cand.is_empty() && !out.iter().any(|existing| existing == &cand) {
        out.push(cand);
    }
}

/// Clean an input query word and return ordered lemma candidates (exact lowercase form first,
/// followed by irregular lookup and regular English morphological stems).
pub fn lemmatize_candidates(raw: &str) -> Vec<String> {
    let cleaned = clean_query_token(raw);
    if cleaned.is_empty() || cleaned.len() > 80 {
        return Vec::new();
    }
    let lower = cleaned.to_ascii_lowercase();
    let mut out = Vec::with_capacity(8);
    push_unique(&mut out, lower.clone());

    if !lower.is_ascii() || lower.contains(' ') {
        return out;
    }

    // 1. Irregular dictionary mapping (O(log N) binary search)
    if let Ok(pos) = IRREGULAR_LEMMAS.binary_search_by_key(&lower.as_str(), |&(infl, _)| infl) {
        push_unique(&mut out, IRREGULAR_LEMMAS[pos].1.to_string());
    }

    // 2. Plurals & 3rd-person singular (`-ies`, `-ves`, `-es`, `-s`)
    if let Some(stem) = lower.strip_suffix("ies") {
        if stem.len() >= 2 {
            push_unique(&mut out, format!("{stem}y"));
        }
    }
    if let Some(stem) = lower.strip_suffix("ves") {
        if stem.len() >= 2 {
            push_unique(&mut out, format!("{stem}fe"));
            push_unique(&mut out, format!("{stem}f"));
        }
    }
    if let Some(stem) = lower.strip_suffix("es") {
        if stem.len() >= 2 {
            push_unique(&mut out, stem.to_string());
            push_unique(&mut out, format!("{stem}e"));
        }
    }
    if let Some(stem) = lower.strip_suffix('s') {
        let acronym_plural = cleaned.ends_with('s')
            && cleaned.len() >= 3
            && cleaned[..cleaned.len() - 1]
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
        if acronym_plural
            || (stem.len() >= 3
                && !lower.ends_with("ss")
                && !lower.ends_with("us")
                && !lower.ends_with("is"))
        {
            push_unique(&mut out, stem.to_string());
        }
    }

    // 3. Past tense & past participle (`-ied`, `-ed`, doubled consonant + `-ed`)
    if let Some(stem) = lower.strip_suffix("ied") {
        if stem.len() >= 2 {
            push_unique(&mut out, format!("{stem}y"));
        }
    }
    if let Some(stem) = lower.strip_suffix("ed") {
        if stem.len() >= 2 {
            push_unique(&mut out, stem.to_string());
            push_unique(&mut out, format!("{stem}e"));
            let b = stem.as_bytes();
            if b.len() >= 3 && b[b.len() - 1] == b[b.len() - 2] && is_ascii_consonant(b[b.len() - 1]) {
                push_unique(&mut out, stem[..stem.len() - 1].to_string());
            }
        }
    }

    // 4. Present participle / gerund (`-ying` -> `-ie`, `-ing`, `-ing` + `e`, doubled consonant)
    if let Some(stem) = lower.strip_suffix("ying") {
        if !stem.is_empty() {
            push_unique(&mut out, format!("{stem}ie"));
        }
    }
    if let Some(stem) = lower.strip_suffix("ing") {
        if stem.len() >= 2 {
            push_unique(&mut out, stem.to_string());
            push_unique(&mut out, format!("{stem}e"));
            let b = stem.as_bytes();
            if b.len() >= 3 && b[b.len() - 1] == b[b.len() - 2] && is_ascii_consonant(b[b.len() - 1]) {
                push_unique(&mut out, stem[..stem.len() - 1].to_string());
            }
        }
    }

    // 5. Comparatives / superlatives / adverbs (`-ier`, `-iest`, `-er`, `-est`, `-ily`, `-ly`)
    if let Some(stem) = lower.strip_suffix("ier") {
        if stem.len() >= 2 {
            push_unique(&mut out, format!("{stem}y"));
        }
    }
    if let Some(stem) = lower.strip_suffix("iest") {
        if stem.len() >= 2 {
            push_unique(&mut out, format!("{stem}y"));
        }
    }
    for suf in ["er", "est"] {
        if let Some(stem) = lower.strip_suffix(suf) {
            if stem.len() >= 3 {
                push_unique(&mut out, stem.to_string());
                push_unique(&mut out, format!("{stem}e"));
                let b = stem.as_bytes();
                if b.len() >= 3
                    && b[b.len() - 1] == b[b.len() - 2]
                    && is_ascii_consonant(b[b.len() - 1])
                {
                    push_unique(&mut out, stem[..stem.len() - 1].to_string());
                }
            }
        }
    }
    if let Some(stem) = lower.strip_suffix("ily") {
        if stem.len() >= 2 {
            push_unique(&mut out, format!("{stem}y"));
        }
    } else if let Some(stem) = lower.strip_suffix("ly") {
        if stem.len() >= 3 {
            push_unique(&mut out, stem.to_string());
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Read-only `winsqlite3.dll` Loader for User Extension Dictionaries (ECDICT)
// ---------------------------------------------------------------------------

#[allow(non_camel_case_types)]
type sqlite3 = c_void;
#[allow(non_camel_case_types)]
type sqlite3_stmt = c_void;

struct DictSqliteApi {
    _module: HMODULE,
    open_v2: unsafe extern "C" fn(*const c_char, *mut *mut sqlite3, c_int, *const c_char) -> c_int,
    close_v2: unsafe extern "C" fn(*mut sqlite3) -> c_int,
    prepare_v2: unsafe extern "C" fn(
        *mut sqlite3,
        *const c_char,
        c_int,
        *mut *mut sqlite3_stmt,
        *mut *const c_char,
    ) -> c_int,
    step: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    reset: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    clear_bindings: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    finalize: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    bind_text:
        unsafe extern "C" fn(*mut sqlite3_stmt, c_int, *const c_char, c_int, isize) -> c_int,
    column_int64: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> i64,
    column_text: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> *const u8,
    column_bytes: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> c_int,
}

unsafe impl Send for DictSqliteApi {}
unsafe impl Sync for DictSqliteApi {}

static DICT_SQLITE: OnceLock<Option<DictSqliteApi>> = OnceLock::new();

fn dict_sqlite_api() -> Option<&'static DictSqliteApi> {
    DICT_SQLITE
        .get_or_init(|| unsafe {
            let module = LoadLibraryW(w!("winsqlite3.dll")).ok()?;
            macro_rules! load {
                ($name:literal) => {{
                    let ptr = GetProcAddress(
                        module,
                        windows::core::PCSTR(concat!($name, "\0").as_ptr()),
                    )?;
                    #[allow(clippy::missing_transmute_annotations)]
                    std::mem::transmute(ptr)
                }};
            }
            Some(DictSqliteApi {
                _module: module,
                open_v2: load!("sqlite3_open_v2"),
                close_v2: load!("sqlite3_close_v2"),
                prepare_v2: load!("sqlite3_prepare_v2"),
                step: load!("sqlite3_step"),
                reset: load!("sqlite3_reset"),
                clear_bindings: load!("sqlite3_clear_bindings"),
                finalize: load!("sqlite3_finalize"),
                bind_text: load!("sqlite3_bind_text"),
                column_int64: load!("sqlite3_column_int64"),
                column_text: load!("sqlite3_column_text"),
                column_bytes: load!("sqlite3_column_bytes"),
            })
        })
        .as_ref()
}

fn read_stmt_col(api: &DictSqliteApi, stmt: *mut sqlite3_stmt, idx: c_int) -> String {
    unsafe {
        let ptr = (api.column_text)(stmt, idx);
        if ptr.is_null() {
            return String::new();
        }
        let len = (api.column_bytes)(stmt, idx).max(0) as usize;
        let slice = std::slice::from_raw_parts(ptr, len);
        String::from_utf8_lossy(slice).trim().to_string()
    }
}

/// Three-state read-only index routing mode detected via `PRAGMA index_list` / `PRAGMA index_xinfo`:
/// - `HasNocaseWordIndex`: Official ECDICT (`word ... COLLATE NOCASE UNIQUE`) -> `WHERE word = ?1 COLLATE NOCASE` hits B-Tree.
/// - `HasSwIndex`: ECDICT `sw` B-Tree index -> `WHERE sw = ?1 AND word = ?2 COLLATE NOCASE` hits `sw` B-Tree.
/// - `BinaryWordIndexOnly`: `BINARY` `word` index -> `WHERE word IN (?1, ?2, ?3, ?4)` (`[raw_exact, lower, Title, UPPER]`)
///   hits `BINARY` B-Tree (preserving `iPhone`/`API`/`ASCII`/`LaTeX`), falling back to `COLLATE NOCASE` only when rows `<= 50,000`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqliteDictIndexMode {
    HasNocaseWordIndex,
    HasSwIndex,
    BinaryWordIndexOnly,
}

struct CachedTablePlan {
    mode: SqliteDictIndexMode,
    primary_stmt: *mut sqlite3_stmt,
    fallback_nocase_stmt: *mut sqlite3_stmt,
    allow_nocase_fallback: bool,
}

struct CachedSqliteDict {
    modified: Option<SystemTime>,
    file_len: u64,
    last_used_seq: u64,
    db: *mut sqlite3,
    plans: Vec<CachedTablePlan>,
}

// SAFETY: `sqlite3_open_v2` is opened with `SQLITE_OPEN_READONLY | SQLITE_OPEN_FULLMUTEX`,
// and every access to `CachedSqliteDict` and its prepared statements is serialized by `Mutex<CachedSqliteDict>`.
unsafe impl Send for CachedSqliteDict {}

impl Drop for CachedSqliteDict {
    fn drop(&mut self) {
        if let Some(api) = dict_sqlite_api() {
            unsafe {
                for plan in &mut self.plans {
                    if !plan.primary_stmt.is_null() {
                        let _ = (api.finalize)(plan.primary_stmt);
                        plan.primary_stmt = std::ptr::null_mut();
                    }
                    if !plan.fallback_nocase_stmt.is_null() {
                        let _ = (api.finalize)(plan.fallback_nocase_stmt);
                        plan.fallback_nocase_stmt = std::ptr::null_mut();
                    }
                }
                if !self.db.is_null() {
                    let _ = (api.close_v2)(self.db);
                    self.db = std::ptr::null_mut();
                }
            }
        }
    }
}

fn prepare_raw_stmt(api: &DictSqliteApi, db: *mut sqlite3, sql: &str) -> Option<*mut sqlite3_stmt> {
    let mut stmt: *mut sqlite3_stmt = std::ptr::null_mut();
    let rc = unsafe {
        (api.prepare_v2)(
            db,
            sql.as_ptr().cast(),
            sql.len() as c_int,
            &mut stmt,
            std::ptr::null_mut(),
        )
    };
    if rc == SQLITE_OK && !stmt.is_null() {
        Some(stmt)
    } else {
        if !stmt.is_null() {
            unsafe {
                let _ = (api.finalize)(stmt);
            }
        }
        None
    }
}

/// Official ECDICT `stripword`: retain alphanumeric characters and lowercase ASCII.
fn ecdict_stripword(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn title_case_ascii(lower: &str) -> String {
    let mut out = String::with_capacity(lower.len());
    let mut chars = lower.chars();
    if let Some(first) = chars.next() {
        out.push(first.to_ascii_uppercase());
        out.push_str(chars.as_str());
    }
    out
}

/// Build the 4 case probes `[raw_exact, lower, Title, UPPER]` for `BinaryWordIndexOnly`.
/// Preserves mixed camelCase stems even on inflected queries (e.g. `"iPhones"` -> stem `"iPhone"`,
/// `"APIs"` -> stem `"API"`).
fn binary_case_variants(cleaned_raw: &str, idx: usize, lower_cand: &str) -> [String; 4] {
    let raw_variant = if idx == 0 && !cleaned_raw.is_empty() {
        cleaned_raw.to_string()
    } else if cleaned_raw.len() >= lower_cand.len()
        && cleaned_raw.is_char_boundary(lower_cand.len())
        && cleaned_raw[..lower_cand.len()].eq_ignore_ascii_case(lower_cand)
    {
        cleaned_raw[..lower_cand.len()].to_string()
    } else {
        lower_cand.to_string()
    };
    let lower = lower_cand.to_string();
    let title = title_case_ascii(lower_cand);
    let upper = lower_cand.to_ascii_uppercase();
    [raw_variant, lower, title, upper]
}

fn inspect_sqlite_table_plan(
    api: &DictSqliteApi,
    db: *mut sqlite3,
    table: &str,
    tag_col: &str,
    def_col: &str,
) -> Option<CachedTablePlan> {
    // 1. Check `PRAGMA table_info(<table>)` to verify columns exist.
    let mut has_word = false;
    let mut has_phonetic = false;
    let mut has_tag = false;
    let mut has_def = false;
    let mut has_sw = false;
    {
        let ti_sql = format!("PRAGMA table_info({table})");
        let stmt = prepare_raw_stmt(api, db, &ti_sql)?;
        while unsafe { (api.step)(stmt) } == SQLITE_ROW {
            let col_name = read_stmt_col(api, stmt, 1);
            if col_name.eq_ignore_ascii_case("word") {
                has_word = true;
            } else if col_name.eq_ignore_ascii_case("phonetic") {
                has_phonetic = true;
            } else if col_name.eq_ignore_ascii_case(tag_col) {
                has_tag = true;
            } else if col_name.eq_ignore_ascii_case(def_col) {
                has_def = true;
            } else if col_name.eq_ignore_ascii_case("sw") {
                has_sw = true;
            }
        }
        unsafe {
            let _ = (api.finalize)(stmt);
        }
    }
    if !has_word || !has_def {
        return None;
    }

    // 2. Inspect indexes via `PRAGMA index_list` + `PRAGMA index_xinfo` to select 3-state routing mode.
    let mut has_nocase_word_idx = false;
    let mut has_sw_idx = false;
    if let Some(il_stmt) = prepare_raw_stmt(api, db, &format!("PRAGMA index_list({table})")) {
        let mut index_names = Vec::new();
        while unsafe { (api.step)(il_stmt) } == SQLITE_ROW {
            let idx_name = read_stmt_col(api, il_stmt, 1);
            if !idx_name.is_empty() {
                index_names.push(idx_name);
            }
        }
        unsafe {
            let _ = (api.finalize)(il_stmt);
        }

        for idx_name in index_names {
            let escaped_idx = idx_name.replace('\'', "''");
            let xi_sql = format!("PRAGMA index_xinfo('{escaped_idx}')");
            let Some(xi_stmt) = prepare_raw_stmt(api, db, &xi_sql) else {
                continue;
            };
            while unsafe { (api.step)(xi_stmt) } == SQLITE_ROW {
                let seqno = unsafe { (api.column_int64)(xi_stmt, 0) };
                let is_key = unsafe { (api.column_int64)(xi_stmt, 5) };
                if seqno == 0 && is_key == 1 {
                    let col_name = read_stmt_col(api, xi_stmt, 2);
                    let coll = read_stmt_col(api, xi_stmt, 4);
                    if col_name.eq_ignore_ascii_case("word") && coll.eq_ignore_ascii_case("NOCASE")
                    {
                        has_nocase_word_idx = true;
                    } else if has_sw && col_name.eq_ignore_ascii_case("sw") {
                        has_sw_idx = true;
                    }
                }
            }
            unsafe {
                let _ = (api.finalize)(xi_stmt);
            }
        }
    }

    let mode = if has_nocase_word_idx {
        SqliteDictIndexMode::HasNocaseWordIndex
    } else if has_sw_idx {
        SqliteDictIndexMode::HasSwIndex
    } else {
        SqliteDictIndexMode::BinaryWordIndexOnly
    };

    let phon_expr = if has_phonetic {
        "COALESCE(phonetic, '')"
    } else {
        "''"
    };
    let tag_expr = if has_tag {
        format!("COALESCE({tag_col}, '')")
    } else {
        "''".to_string()
    };
    let select_prefix =
        format!("SELECT word, {phon_expr}, {tag_expr}, COALESCE({def_col}, '') FROM {table}");

    let primary_sql = match mode {
        SqliteDictIndexMode::HasNocaseWordIndex => {
            format!("{select_prefix} WHERE word = ?1 COLLATE NOCASE LIMIT 1")
        }
        SqliteDictIndexMode::HasSwIndex => {
            format!("{select_prefix} WHERE sw = ?1 AND word = ?2 COLLATE NOCASE LIMIT 1")
        }
        SqliteDictIndexMode::BinaryWordIndexOnly => {
            format!("{select_prefix} WHERE word IN (?1, ?2, ?3, ?4) LIMIT 1")
        }
    };
    let primary_stmt = prepare_raw_stmt(api, db, &primary_sql)?;

    let (allow_nocase_fallback, fallback_nocase_stmt) =
        if mode == SqliteDictIndexMode::BinaryWordIndexOnly {
            let probe_sql = format!(
                "SELECT 1 FROM {table} LIMIT 1 OFFSET {MAX_BINARY_NOCASE_FALLBACK_ROWS}"
            );
            let small_table = if let Some(p_stmt) = prepare_raw_stmt(api, db, &probe_sql) {
                let has_row_beyond = unsafe { (api.step)(p_stmt) } == SQLITE_ROW;
                unsafe {
                    let _ = (api.finalize)(p_stmt);
                }
                !has_row_beyond
            } else {
                false
            };
            if small_table {
                let fb_sql = format!("{select_prefix} WHERE word = ?1 COLLATE NOCASE LIMIT 1");
                let fb_stmt = prepare_raw_stmt(api, db, &fb_sql).unwrap_or(std::ptr::null_mut());
                (!fb_stmt.is_null(), fb_stmt)
            } else {
                (false, std::ptr::null_mut())
            }
        } else {
            (false, std::ptr::null_mut())
        };

    Some(CachedTablePlan {
        mode,
        primary_stmt,
        fallback_nocase_stmt,
        allow_nocase_fallback,
    })
}

static SQLITE_DICT_CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<CachedSqliteDict>>>>> =
    OnceLock::new();
static SQLITE_CACHE_SEQ: AtomicU64 = AtomicU64::new(1);
#[cfg(test)]
static SQLITE_OPEN_COUNT: AtomicU64 = AtomicU64::new(0);

fn sqlite_dict_cache() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<CachedSqliteDict>>>> {
    SQLITE_DICT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn open_sqlite_dict_cached(path: &Path) -> Option<Arc<Mutex<CachedSqliteDict>>> {
    let api = dict_sqlite_api()?;
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => {
            if let Ok(mut guard) = sqlite_dict_cache().lock() {
                guard.remove(path);
            }
            return None;
        }
    };
    if !meta.is_file() {
        return None;
    }
    let file_len = meta.len();
    let modified = meta.modified().ok();

    if let Ok(guard) = sqlite_dict_cache().lock() {
        if let Some(existing_arc) = guard.get(path) {
            if let Ok(mut entry) = existing_arc.lock() {
                if entry.modified == modified && entry.file_len == file_len {
                    entry.last_used_seq = SQLITE_CACHE_SEQ.fetch_add(1, Ordering::Relaxed);
                    return Some(Arc::clone(existing_arc));
                }
            }
        }
    }
    // Remove stale handle before reopening so old file handle is closed first.
    if let Ok(mut guard) = sqlite_dict_cache().lock() {
        guard.remove(path);
    }

    let path_c = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let mut db: *mut sqlite3 = std::ptr::null_mut();
    let rc = unsafe {
        (api.open_v2)(
            path_c.as_ptr(),
            &mut db,
            SQLITE_OPEN_READONLY | SQLITE_OPEN_FULLMUTEX,
            std::ptr::null(),
        )
    };
    if rc != SQLITE_OK || db.is_null() {
        if !db.is_null() {
            unsafe {
                let _ = (api.close_v2)(db);
            }
        }
        return None;
    }

    #[cfg(test)]
    SQLITE_OPEN_COUNT.fetch_add(1, Ordering::Relaxed);

    let mut plans = Vec::with_capacity(2);
    for (tbl, tag_col, def_col) in [
        ("stardict", "tag", "translation"),
        ("entries", "tags", "definition"),
    ] {
        if let Some(plan) = inspect_sqlite_table_plan(api, db, tbl, tag_col, def_col) {
            plans.push(plan);
        }
    }

    let seq = SQLITE_CACHE_SEQ.fetch_add(1, Ordering::Relaxed);
    let handle = Arc::new(Mutex::new(CachedSqliteDict {
        modified,
        file_len,
        last_used_seq: seq,
        db,
        plans,
    }));

    if let Ok(mut guard) = sqlite_dict_cache().lock() {
        if guard.len() >= MAX_CACHED_SQLITE_FILES && !guard.contains_key(path) {
            let evict_key = guard
                .iter()
                .min_by_key(|(_, v)| {
                    v.lock()
                        .map(|g| g.last_used_seq)
                        .unwrap_or(u64::MAX)
                })
                .map(|(k, _)| k.clone());
            if let Some(k) = evict_key {
                guard.remove(&k);
            }
        }
        guard.insert(path.to_path_buf(), Arc::clone(&handle));
    }
    Some(handle)
}

fn step_and_extract_entry(
    api: &DictSqliteApi,
    stmt: *mut sqlite3_stmt,
    candidates: &[String],
    cand_idx: usize,
) -> Option<OfflineDictEntry> {
    let rc = unsafe { (api.step)(stmt) };
    let res = if rc == SQLITE_ROW {
        let word = read_stmt_col(api, stmt, 0);
        let phonetic = format_phonetic(&read_stmt_col(api, stmt, 1));
        let tags = normalize_exam_tags(&read_stmt_col(api, stmt, 2));
        let translation = read_stmt_col(api, stmt, 3);
        let senses = split_definition_senses(&translation);
        if !word.is_empty() && !senses.is_empty() {
            Some(OfflineDictEntry {
                word,
                phonetic,
                tags,
                senses,
                matched_from: (cand_idx > 0).then(|| candidates[0].clone()),
                from_user_dict: true,
            })
        } else {
            None
        }
    } else {
        None
    };
    unsafe {
        let _ = (api.reset)(stmt);
        let _ = (api.clear_bindings)(stmt);
    }
    res
}

fn bind_stmt_str(api: &DictSqliteApi, stmt: *mut sqlite3_stmt, param_idx: c_int, s: &str) -> bool {
    unsafe {
        (api.bind_text)(stmt, param_idx, s.as_ptr().cast(), s.len() as c_int, -1) == SQLITE_OK
    }
}

fn lookup_sqlite_file(
    db_path: &Path,
    cleaned_raw: &str,
    candidates: &[String],
) -> Option<OfflineDictEntry> {
    let api = dict_sqlite_api()?;
    let dict_arc = open_sqlite_dict_cached(db_path)?;
    let dict = dict_arc.lock().ok()?;

    for plan in &dict.plans {
        let stmt = plan.primary_stmt;
        if stmt.is_null() {
            continue;
        }
        match plan.mode {
            SqliteDictIndexMode::HasNocaseWordIndex => {
                for (idx, cand) in candidates.iter().enumerate() {
                    if bind_stmt_str(api, stmt, 1, cand) {
                        if let Some(hit) = step_and_extract_entry(api, stmt, candidates, idx) {
                            return Some(hit);
                        }
                    } else {
                        unsafe {
                            let _ = (api.reset)(stmt);
                            let _ = (api.clear_bindings)(stmt);
                        }
                    }
                }
            }
            SqliteDictIndexMode::HasSwIndex => {
                for (idx, cand) in candidates.iter().enumerate() {
                    let sw = ecdict_stripword(cand);
                    if bind_stmt_str(api, stmt, 1, &sw) && bind_stmt_str(api, stmt, 2, cand) {
                        if let Some(hit) = step_and_extract_entry(api, stmt, candidates, idx) {
                            return Some(hit);
                        }
                    } else {
                        unsafe {
                            let _ = (api.reset)(stmt);
                            let _ = (api.clear_bindings)(stmt);
                        }
                    }
                }
            }
            SqliteDictIndexMode::BinaryWordIndexOnly => {
                for (idx, cand) in candidates.iter().enumerate() {
                    let variants = binary_case_variants(cleaned_raw, idx, cand);
                    if bind_stmt_str(api, stmt, 1, &variants[0])
                        && bind_stmt_str(api, stmt, 2, &variants[1])
                        && bind_stmt_str(api, stmt, 3, &variants[2])
                        && bind_stmt_str(api, stmt, 4, &variants[3])
                    {
                        if let Some(hit) = step_and_extract_entry(api, stmt, candidates, idx) {
                            return Some(hit);
                        }
                    } else {
                        unsafe {
                            let _ = (api.reset)(stmt);
                            let _ = (api.clear_bindings)(stmt);
                        }
                    }
                }
                if plan.allow_nocase_fallback && !plan.fallback_nocase_stmt.is_null() {
                    let fb = plan.fallback_nocase_stmt;
                    for (idx, cand) in candidates.iter().enumerate() {
                        if bind_stmt_str(api, fb, 1, cand) {
                            if let Some(hit) = step_and_extract_entry(api, fb, candidates, idx) {
                                return Some(hit);
                            }
                        } else {
                            unsafe {
                                let _ = (api.reset)(fb);
                                let _ = (api.clear_bindings)(fb);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

struct CachedTsvDict {
    modified: Option<SystemTime>,
    file_len: u64,
    last_used_seq: u64,
    map: Arc<HashMap<String, OfflineDictEntry>>,
}

static TSV_DICT_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedTsvDict>>> = OnceLock::new();
static TSV_CACHE_SEQ: AtomicU64 = AtomicU64::new(1);
#[cfg(test)]
thread_local! {
    static TSV_PARSE_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn tsv_dict_cache() -> &'static Mutex<HashMap<PathBuf, CachedTsvDict>> {
    TSV_DICT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_tsv_dict_cached(path: &Path) -> Option<Arc<HashMap<String, OfflineDictEntry>>> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => {
            if let Ok(mut guard) = tsv_dict_cache().lock() {
                guard.remove(path);
            }
            return None;
        }
    };
    if !meta.is_file() || meta.len() > MAX_USER_TSV_BYTES {
        return None;
    }
    let file_len = meta.len();
    let modified = meta.modified().ok();

    if let Ok(mut guard) = tsv_dict_cache().lock() {
        if let Some(cached) = guard.get_mut(path) {
            if cached.modified == modified && cached.file_len == file_len {
                cached.last_used_seq = TSV_CACHE_SEQ.fetch_add(1, Ordering::Relaxed);
                return Some(Arc::clone(&cached.map));
            }
        }
    }

    let text = fs::read_to_string(path).ok()?;
    let map = Arc::new(parse_tsv_dictionary(&text, true));
    #[cfg(test)]
    TSV_PARSE_COUNT.with(|c| c.set(c.get() + 1));

    if let Ok(mut guard) = tsv_dict_cache().lock() {
        if guard.len() >= MAX_CACHED_TSV_FILES && !guard.contains_key(path) {
            if let Some(evict_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.last_used_seq)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&evict_key);
            }
        }
        let seq = TSV_CACHE_SEQ.fetch_add(1, Ordering::Relaxed);
        guard.insert(
            path.to_path_buf(),
            CachedTsvDict {
                modified,
                file_len,
                last_used_seq: seq,
                map: Arc::clone(&map),
            },
        );
    }

    Some(map)
}

fn lookup_tsv_file(path: &Path, candidates: &[String]) -> Option<OfflineDictEntry> {
    let map = load_tsv_dict_cached(path)?;
    for (idx, cand) in candidates.iter().enumerate() {
        if let Some(mut entry) = map.get(cand).cloned() {
            if idx > 0 {
                entry.matched_from = Some(candidates[0].clone());
            }
            return Some(entry);
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UserDictKind {
    Sqlite,
    Tsv,
}

struct CachedDirManifest {
    modified: Option<SystemTime>,
    files: Arc<Vec<(PathBuf, UserDictKind)>>,
}

static USER_DICT_DIR_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedDirManifest>>> = OnceLock::new();
#[cfg(test)]
static DIR_READ_COUNT: AtomicU64 = AtomicU64::new(0);

fn user_dict_dir_cache() -> &'static Mutex<HashMap<PathBuf, CachedDirManifest>> {
    USER_DICT_DIR_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn list_user_dict_files_cached(dir: &Path) -> Option<Arc<Vec<(PathBuf, UserDictKind)>>> {
    let meta = match fs::metadata(dir) {
        Ok(m) if m.is_dir() => m,
        _ => {
            if let Ok(mut guard) = user_dict_dir_cache().lock() {
                guard.remove(dir);
            }
            if let Ok(mut s_guard) = sqlite_dict_cache().lock() {
                s_guard.retain(|k, _| !k.starts_with(dir));
            }
            if let Ok(mut t_guard) = tsv_dict_cache().lock() {
                t_guard.retain(|k, _| !k.starts_with(dir));
            }
            return None;
        }
    };
    let dir_modified = meta.modified().ok();

    if let Ok(guard) = user_dict_dir_cache().lock() {
        if let Some(cached) = guard.get(dir) {
            if dir_modified.is_some() && cached.modified == dir_modified {
                return Some(Arc::clone(&cached.files));
            }
        }
    }

    let entries = fs::read_dir(dir).ok()?;
    #[cfg(test)]
    DIR_READ_COUNT.fetch_add(1, Ordering::Relaxed);

    let mut paths: Vec<(PathBuf, UserDictKind)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter_map(|p| {
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())?;
            match ext.as_str() {
                "db" | "sqlite" | "sqlite3" => Some((p, UserDictKind::Sqlite)),
                "tsv" => Some((p, UserDictKind::Tsv)),
                _ => None,
            }
        })
        .collect();
    paths.sort_by(|a, b| a.0.cmp(&b.0));

    // Close & evict any cached SQLite handles under `dir` that were deleted from disk.
    if let Ok(mut s_guard) = sqlite_dict_cache().lock() {
        s_guard.retain(|k, _| {
            !k.starts_with(dir) || paths.iter().any(|(p, kind)| *kind == UserDictKind::Sqlite && p == k)
        });
    }

    let files = Arc::new(paths);
    if let Ok(mut guard) = user_dict_dir_cache().lock() {
        if guard.len() >= 16 && !guard.contains_key(dir) {
            guard.clear();
        }
        guard.insert(
            dir.to_path_buf(),
            CachedDirManifest {
                modified: dir_modified,
                files: Arc::clone(&files),
            },
        );
    }
    Some(files)
}

fn lookup_user_dict_dir(
    dir: &Path,
    cleaned_raw: &str,
    candidates: &[String],
) -> Option<OfflineDictEntry> {
    let files = list_user_dict_files_cached(dir)?;
    for (path, kind) in files.iter() {
        match kind {
            UserDictKind::Sqlite => {
                if let Some(hit) = lookup_sqlite_file(path, cleaned_raw, candidates) {
                    return Some(hit);
                }
            }
            UserDictKind::Tsv => {
                if let Some(hit) = lookup_tsv_file(path, candidates) {
                    return Some(hit);
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Public Lookup API (0ms Built-In + Optional User Extension Dict)
// ---------------------------------------------------------------------------

/// Look up `query` in optional user dictionaries (`%LOCALAPPDATA%\Bluefeather-Translator\dict\`)
/// first, then in the built-in MSZIP-compressed high-frequency English-Chinese core lexicon.
pub fn lookup(query: &str) -> Option<OfflineDictEntry> {
    lookup_in_dir(query, Some(user_dict_dir().as_path()))
}

/// Deterministic lookup accepting an explicit optional extension directory (ideal for tests).
pub fn lookup_in_dir(query: &str, user_dir: Option<&Path>) -> Option<OfflineDictEntry> {
    let cleaned_raw = clean_query_token(query);
    let candidates = lemmatize_candidates(query);
    if candidates.is_empty() {
        return None;
    }

    if let Some(dir) = user_dir {
        if let Some(hit) = lookup_user_dict_dir(dir, cleaned_raw, &candidates) {
            return Some(hit);
        }
    }

    let dict = builtin_dict();
    for (idx, cand) in candidates.iter().enumerate() {
        if let Some(mut entry) = dict.lookup(cand) {
            if idx > 0 {
                entry.matched_from = Some(candidates[0].clone());
            }
            return Some(entry);
        }
    }
    None
}

/// Return the number of headwords in the embedded core offline dictionary.
pub fn builtin_entry_count() -> usize {
    builtin_dict().len()
}

// ---------------------------------------------------------------------------
// Dual-Track Word Card Serializer & Offline+AI Merger
// ---------------------------------------------------------------------------

fn parse_offline_sense(raw: &str) -> WordSense {
    let trimmed = raw.trim();
    if let Some(dot_idx) = trimmed.find('.') {
        if dot_idx > 0 && dot_idx <= 7 {
            let prefix = &trimmed[..=dot_idx];
            if prefix
                .bytes()
                .all(|b| b.is_ascii_alphabetic() || b == b'.')
            {
                let rest = trimmed[dot_idx + 1..].trim();
                if !rest.is_empty() {
                    return WordSense {
                        pos: normalize_pos(prefix),
                        domain: String::new(),
                        meaning: rest.to_string(),
                        en_gloss: String::new(),
                    };
                }
            }
        }
    }
    WordSense {
        pos: String::new(),
        domain: String::new(),
        meaning: trimmed.to_string(),
        en_gloss: String::new(),
    }
}

/// Convert an [`OfflineDictEntry`] into a structured [`WordCardData`].
pub fn offline_entry_to_word_card(query: &str, entry: &OfflineDictEntry) -> WordCardData {
    let q_clean = query.trim();
    let headword = if q_clean.is_empty() {
        entry.word.clone()
    } else {
        q_clean.to_string()
    };
    let lemma = if !headword.eq_ignore_ascii_case(&entry.word) {
        entry.word.clone()
    } else {
        String::new()
    };
    let senses: Vec<WordSense> = entry.senses.iter().map(|s| parse_offline_sense(s)).collect();
    WordCardData {
        headword,
        lemma,
        phonetic: entry.phonetic.clone(),
        level: entry.tags.clone(),
        senses,
        raw_fallback: false,
        ..Default::default()
    }
}

/// Serialize a [`WordCardData`] into canonical Bluefeather tagged lines so it round-trips
/// identically through `parse_word_card`, `format_word_card_rich`, Popup, MainWindow,
/// Deep Analysis, Vocab Flashcards, and Anki TSV export.
pub fn serialize_word_card_tagged(card: &WordCardData) -> String {
    let mut lines: Vec<String> = Vec::new();
    if !card.headword.trim().is_empty() {
        lines.push(format!("[词头] {}", card.headword.trim()));
    }
    if !card.lemma.trim().is_empty()
        && !card.lemma.trim().eq_ignore_ascii_case(card.headword.trim())
    {
        lines.push(format!("[原型] {}", card.lemma.trim()));
    }
    if !card.phonetic.trim().is_empty() {
        lines.push(format!("[音标] {}", card.phonetic.trim()));
    }
    if !card.level.trim().is_empty() {
        lines.push(format!("[标签] {}", card.level.trim()));
    }
    if !card.forms.is_empty() {
        lines.push(format!("[词形] {}", card.forms.join(" · ")));
    }
    for s in &card.senses {
        if s.meaning.trim().is_empty() {
            continue;
        }
        let mut parts = vec![s.pos.trim().to_string()];
        if !s.domain.trim().is_empty() {
            parts.push(s.domain.trim().to_string());
        }
        parts.push(s.meaning.trim().to_string());
        if !s.en_gloss.trim().is_empty() {
            parts.push(s.en_gloss.trim().to_string());
        }
        if parts.len() == 2 && parts[0].is_empty() {
            lines.push(format!("[释义] {}", parts[1]));
        } else {
            lines.push(format!("[释义] {}", parts.join(" | ")));
        }
    }
    if !card.collocations.is_empty() {
        lines.push(format!("[搭配] {}", card.collocations.join(" / ")));
    }
    for ex in &card.examples {
        if ex.sentence.trim().is_empty() {
            continue;
        }
        if ex.translation.trim().is_empty() {
            lines.push(format!("[例句] {}", ex.sentence.trim()));
        } else {
            lines.push(format!(
                "[例句] {} | {}",
                ex.sentence.trim(),
                ex.translation.trim()
            ));
        }
    }
    if !card.synonyms.is_empty() {
        lines.push(format!("[近义] {}", card.synonyms.join(", ")));
    }
    if !card.antonyms.is_empty() {
        lines.push(format!("[反义] {}", card.antonyms.join(", ")));
    }
    if !card.etymology.trim().is_empty() {
        lines.push(format!("[词根] {}", card.etymology.trim()));
    }
    if !card.nuance.trim().is_empty() {
        lines.push(format!("[辨析] {}", card.nuance.trim()));
    }
    lines.join("\n")
}

/// Convert an [`OfflineDictEntry`] directly into canonical tagged Word Card text for 0ms display.
pub fn offline_entry_to_tagged_raw(query: &str, entry: &OfflineDictEntry) -> String {
    let card = offline_entry_to_word_card(query, entry);
    serialize_word_card_tagged(&card)
}

fn merge_level_tags(offline_tags: &str, ai_tags: &str) -> String {
    let mut items: Vec<String> = Vec::new();
    for src in [offline_tags, ai_tags] {
        for tok in src.split(['·', '/', ',', '，', '、', '|']) {
            let t = tok.trim();
            if !t.is_empty() && !items.iter().any(|e| e.eq_ignore_ascii_case(t)) {
                items.push(t.to_string());
            }
        }
    }
    items.join(" · ")
}

fn meaning_key(s: &WordSense) -> String {
    let m: String = s
        .meaning
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '；' | ';' | '，' | ',' | '。' | '.'))
        .collect();
    format!("{}|{}", s.pos.to_ascii_lowercase(), m.to_lowercase())
}

/// Returns `true` iff `resolved_target` is Simplified Chinese (`"zh"`), the sole target
/// language for which the built-in English-Chinese offline lexicon's Chinese definitions and
/// Chinese exam tags (`中考`/`高考`/`考研`) should be rendered or merged.
pub fn is_zh_cn_target(resolved_target: &str) -> bool {
    resolved_target.trim().eq_ignore_ascii_case("zh")
}

/// Seamlessly merge an authoritative 0ms offline dictionary entry with a streaming or completed
/// AI Word Card response into ONE unified [`WordCardData`] and canonical tagged string.
///
/// Design invariants:
/// - When `resolved_target` is Simplified Chinese (`"zh"`): authoritative offline IPA phonetic,
///   exam level tags (`CET4`/`CET6`/`考研`/`IELTS`/`GRE`), lemma, and core Chinese senses are
///   merged smoothly with AI contextual senses, examples, collocations, and nuance (and offline
///   senses stay visible during early partial tokens).
/// - When `resolved_target` is NOT `"zh"` (e.g. `"ja"`, `"fr"`, `"en"`, `"zh-Hant"`): Simplified
///   Chinese offline definitions and Chinese-specific exam tags are NEVER injected or flashed;
///   only language-neutral authoritative IPA (`phonetic`) and English `lemma` are safely enriched
///   once AI produces structured card lines.
pub fn merge_offline_and_ai_raw_for_target(
    query: &str,
    offline: &OfflineDictEntry,
    ai_raw: &str,
    resolved_target: &str,
) -> String {
    let base = offline_entry_to_word_card(query, offline);
    let zh_cn = is_zh_cn_target(resolved_target);
    let ai_trimmed = ai_raw.trim();
    if ai_trimmed.is_empty() {
        return if zh_cn {
            serialize_word_card_tagged(&base)
        } else {
            String::new()
        };
    }

    let ai = parse_word_card(query, ai_trimmed);
    if ai.raw_fallback {
        // Early partial token or non-structured AI reply:
        // - For Simplified Chinese (`"zh"`), keep authoritative offline card visible with zero flicker.
        // - For any other target language, pass raw AI text through so no Simplified Chinese leaks.
        return if zh_cn {
            serialize_word_card_tagged(&base)
        } else {
            ai_raw.to_string()
        };
    }

    let mut merged = WordCardData {
        headword: if !base.headword.is_empty() {
            base.headword
        } else {
            ai.headword
        },
        lemma: if !base.lemma.is_empty() {
            base.lemma
        } else {
            ai.lemma
        },
        // Prefer authoritative language-neutral offline IPA when present
        phonetic: if !base.phonetic.is_empty() {
            base.phonetic
        } else {
            ai.phonetic
        },
        level: if zh_cn {
            merge_level_tags(&base.level, &ai.level)
        } else {
            ai.level
        },
        forms: ai.forms,
        senses: Vec::new(),
        collocations: ai.collocations,
        examples: ai.examples,
        synonyms: ai.synonyms,
        antonyms: ai.antonyms,
        etymology: ai.etymology,
        nuance: ai.nuance,
        raw_fallback: false,
    };

    // Place AI context-specific senses first. Only merge offline Simplified Chinese core senses
    // when the resolved target language is Simplified Chinese (`"zh"`).
    let mut seen_keys: Vec<String> = Vec::new();
    for s in ai.senses {
        let key = meaning_key(&s);
        if !seen_keys.contains(&key) {
            seen_keys.push(key);
            merged.senses.push(s);
        }
    }
    if zh_cn {
        for s in base.senses {
            let key = meaning_key(&s);
            if !seen_keys.contains(&key) && merged.senses.len() < 6 {
                seen_keys.push(key);
                merged.senses.push(s);
            }
        }
    }

    serialize_word_card_tagged(&merged)
}

/// Convenience wrapper for Simplified Chinese (`"zh"`) dual-track merging.
pub fn merge_offline_and_ai_raw(
    query: &str,
    offline: &OfflineDictEntry,
    ai_raw: &str,
) -> String {
    merge_offline_and_ai_raw_for_target(query, offline, ai_raw, "zh")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::word_card::format_word_card_rich;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dict_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bf-offline-dict-{tag}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn embedded_mszip_core_dict_loads_and_looks_up_with_ipa_and_exam_tags() {
        assert!(
            builtin_entry_count() >= 500,
            "expected rich embedded core lexicon, got {}",
            builtin_entry_count()
        );
        let hit = lookup_in_dir("ephemeral", None).expect("embedded hit for ephemeral");
        assert_eq!(hit.word, "ephemeral");
        assert!(hit.phonetic.contains('ˈ'), "expected IPA phonetic: {:?}", hit.phonetic);
        assert!(hit.tags.contains("GRE"), "expected GRE exam tag: {:?}", hit.tags);
        assert!(!hit.senses.is_empty());
        assert!(hit.matched_from.is_none());
    }

    #[test]
    fn lemmatizer_handles_regular_and_irregular_inflections() {
        // Regular inflections: -ies, -ed, doubled -ing, -es, -er
        let studies = lookup_in_dir("studies", None).expect("studies -> study");
        assert_eq!(studies.word, "study");
        assert_eq!(studies.matched_from.as_deref(), Some("studies"));

        let running = lookup_in_dir("running", None).expect("running -> run");
        assert_eq!(running.word, "run");

        let stopped = lookup_in_dir("stopped", None).expect("stopped -> stop");
        assert_eq!(stopped.word, "stop");

        let applied = lookup_in_dir("applied", None).expect("applied -> apply");
        assert_eq!(applied.word, "apply");

        let faster = lookup_in_dir("faster", None).expect("faster -> fast");
        assert_eq!(faster.word, "fast");

        // Irregular verbs & academic plurals
        let written = lookup_in_dir("written", None).expect("written -> write");
        assert_eq!(written.word, "write");

        let analyses = lookup_in_dir("analyses", None).expect("analyses -> analysis");
        assert_eq!(analyses.word, "analysis");

        let criteria = lookup_in_dir("criteria", None).expect("criteria -> criterion");
        assert_eq!(criteria.word, "criterion");

        let better = lookup_in_dir("better", None).expect("better -> good");
        assert_eq!(better.word, "good");
    }

    #[test]
    fn user_extension_tsv_and_sqlite_dicts_override_and_extend_builtin() {
        let dir = temp_dict_dir("ext");

        // 1. User TSV extension
        let tsv_path = dir.join("custom.tsv");
        fs::write(
            &tsv_path,
            "quasar\t/ˈkweɪzɑːr/\tGRE · 天体物理\tn. 类星体；准恒星射电源\n",
        )
        .unwrap();
        let tsv_hit = lookup_in_dir("quasars", Some(&dir)).expect("user TSV hit via plural");
        assert_eq!(tsv_hit.word, "quasar");
        assert!(tsv_hit.from_user_dict);
        assert!(tsv_hit.senses[0].contains("类星体"));

        // 2. User ECDICT-compatible SQLite database via winsqlite3.dll
        let db_path = dir.join("stardict.db");
        {
            let store = crate::core::history::HistoryStore::open(Some(&db_path)).unwrap();
            drop(store);
            // Populate ECDICT `stardict` table directly using winsqlite3.dll
            let api = dict_sqlite_api().expect("winsqlite3.dll available");
            let cpath = CString::new(db_path.to_string_lossy().as_bytes()).unwrap();
            let mut db: *mut sqlite3 = std::ptr::null_mut();
            let rc = unsafe { (api.open_v2)(cpath.as_ptr(), &mut db, 0x0000_0002 | 0x0000_0004, std::ptr::null()) };
            assert_eq!(rc, SQLITE_OK);
            let exec_fn: unsafe extern "C" fn(
                *mut sqlite3,
                *const c_char,
                Option<extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>,
                *mut c_void,
                *mut *mut c_char,
            ) -> c_int = unsafe {
                let p = GetProcAddress(api._module, windows::core::PCSTR(c"sqlite3_exec".as_ptr().cast())).unwrap();
                std::mem::transmute(p)
            };
            let sql = CString::new(
                "CREATE TABLE stardict (word TEXT PRIMARY KEY, phonetic TEXT, translation TEXT, tag TEXT);\
                 INSERT INTO stardict (word, phonetic, translation, tag) VALUES \
                 ('serendipity', 'ˌserənˈdɪpəti', 'n. 意外发现珍奇事物的运气；机缘巧合', 'ielts gre');",
            )
            .unwrap();
            let erc = unsafe { exec_fn(db, sql.as_ptr(), None, std::ptr::null_mut(), std::ptr::null_mut()) };
            assert_eq!(erc, SQLITE_OK);
            unsafe { (api.close_v2)(db) };
        }

        let db_hit = lookup_in_dir("Serendipity", Some(&dir)).expect("ECDICT SQLite lookup");
        assert_eq!(db_hit.word, "serendipity");
        assert_eq!(db_hit.phonetic, "/ˌserənˈdɪpəti/");
        assert_eq!(db_hit.tags, "IELTS · GRE");
        assert!(db_hit.from_user_dict);
        assert!(db_hit.senses[0].contains("机缘巧合"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dual_track_merge_preserves_offline_authority_and_layers_ai_context_and_examples() {
        let offline = lookup_in_dir("yielded", None).expect("yielded -> yield");
        assert_eq!(offline.word, "yield");

        // 0ms instant offline card
        let instant_raw = offline_entry_to_tagged_raw("yielded", &offline);
        let (instant_card, instant_rt) = format_word_card_rich("yielded", &instant_raw, true, false);
        assert_eq!(instant_card.headword, "yielded");
        assert_eq!(instant_card.lemma, "yield");
        assert_eq!(instant_card.phonetic, "/jiːld/");
        assert!(instant_card.level.contains("CET4"));
        assert!(instant_rt.text.contains("产出"));

        // Mid-stream partial AI text (incomplete token -> keeps offline intact with zero flicker)
        let early_merged = merge_offline_and_ai_raw("yielded", &offline, "[词头");
        let early_card = parse_word_card("yielded", &early_merged);
        assert_eq!(early_card.phonetic, "/jiːld/");
        assert!(!early_card.senses.is_empty());

        // Final AI response with context-specific sense + bilingual example + synonyms
        let ai_final = "\
[词头] yielded\n\
[音标] /wrong-ai-ipa/\n\
[标签] 高频学术\n\
[释义] v. | 并发编程 | 主动让出执行权（当前语境）\n\
[搭配] yield control / yield a result\n\
[例句] The background thread yielded to the interactive request. | 后台线程主动礼让了交互式请求。\n\
[近义] cede, relinquish\n";
        let merged_raw = merge_offline_and_ai_raw("yielded", &offline, ai_final);
        let (final_card, final_rt) = format_word_card_rich("yielded", &merged_raw, true, false);
        // Authoritative offline IPA beats AI IPA
        assert_eq!(final_card.phonetic, "/jiːld/");
        // Offline exam tags + AI tag merged cleanly without duplicates
        assert!(final_card.level.contains("CET4"));
        assert!(final_card.level.contains("IELTS"));
        assert!(final_card.level.contains("高频学术"));
        // AI contextual sense appears alongside offline core senses + examples + synonyms
        assert!(final_card.senses.iter().any(|s| s.meaning.contains("主动让出执行权")));
        assert!(final_card.senses.iter().any(|s| s.meaning.contains("产出")));
        assert_eq!(final_card.examples.len(), 1);
        assert_eq!(final_card.synonyms, vec!["cede", "relinquish"]);
        assert!(final_rt.text.contains("后台线程主动礼让"));
    }

    #[test]
    fn dual_track_merge_keeps_non_zh_targets_pure_while_preserving_ipa_and_lemma() {
        let offline = lookup_in_dir("algorithms", None).expect("algorithms -> algorithm");
        assert!(is_zh_cn_target("zh"));
        assert!(!is_zh_cn_target("ja"));
        assert!(!is_zh_cn_target("fr"));
        assert!(!is_zh_cn_target("zh-Hant"));
        assert!(!is_zh_cn_target("en"));

        // Early streaming / empty AI under non-zh must NOT flash Simplified Chinese senses
        assert_eq!(
            merge_offline_and_ai_raw_for_target("algorithms", &offline, "", "ja"),
            ""
        );
        let early_ja = merge_offline_and_ai_raw_for_target("algorithms", &offline, "[词头", "ja");
        assert!(!early_ja.contains("算法"), "must not leak zh-CN sense: {early_ja}");

        // Japanese target word card: keeps Japanese senses + enriches IPA & lemma, zero zh-CN leak
        let ai_ja = "\
[词头] algorithms\n\
[释义] n. | 情報工学 | アルゴリズム；計算手順\n\
[例句] Efficient algorithms save time. | 効率的なアルゴリズムは時間を節約する。\n";
        let merged_ja =
            merge_offline_and_ai_raw_for_target("algorithms", &offline, ai_ja, "ja");
        let card_ja = parse_word_card("algorithms", &merged_ja);
        assert_eq!(card_ja.phonetic, offline.phonetic, "authoritative IPA preserved");
        assert_eq!(card_ja.lemma, "algorithm", "language-neutral lemma preserved");
        assert!(card_ja.level.is_empty(), "Chinese exam tags must not leak into ja card: {:?}", card_ja.level);
        assert_eq!(card_ja.senses.len(), 1);
        assert!(card_ja.senses[0].meaning.contains("アルゴリズム"));
        assert!(!merged_ja.contains("算法"), "zh-CN sense leaked into ja card:\n{merged_ja}");

        // French target word card
        let ai_fr = "\
[词头] algorithms\n\
[释义] n. | Informatique | algorithme ; suite d'opérations\n";
        let merged_fr =
            merge_offline_and_ai_raw_for_target("algorithms", &offline, ai_fr, "fr");
        let card_fr = parse_word_card("algorithms", &merged_fr);
        assert_eq!(card_fr.phonetic, offline.phonetic);
        assert_eq!(card_fr.lemma, "algorithm");
        assert!(card_fr.level.is_empty());
        assert_eq!(card_fr.senses.len(), 1);
        assert!(card_fr.senses[0].meaning.contains("algorithme"));
        assert!(!merged_fr.contains("算法"));

        // Traditional Chinese (zh-Hant) target word card must NOT mix Simplified Chinese senses/tags
        let ai_hant = "\
[词头] algorithms\n\
[标签] 資訊科學\n\
[释义] n. | 電腦科學 | 演算法；計算規則\n";
        let merged_hant =
            merge_offline_and_ai_raw_for_target("algorithms", &offline, ai_hant, "zh-Hant");
        let card_hant = parse_word_card("algorithms", &merged_hant);
        assert_eq!(card_hant.phonetic, offline.phonetic);
        assert_eq!(card_hant.lemma, "algorithm");
        assert_eq!(card_hant.level, "資訊科學");
        assert_eq!(card_hant.senses.len(), 1);
        assert!(card_hant.senses[0].meaning.contains("演算法"));
        assert!(
            !merged_hant.contains("算法\n") && !merged_hant.contains("考研"),
            "zh-CN senses/tags leaked into zh-Hant card:\n{merged_hant}"
        );
    }

    #[test]
    fn user_tsv_extension_dict_caches_in_memory_and_hot_reloads_on_change() {
        let dir = temp_dict_dir("tsv-cache");
        let tsv_path = dir.join("cached.tsv");
        fs::write(
            &tsv_path,
            "nebula\t/ˈnebjələ/\tGRE\tn. 星云\n",
        )
        .unwrap();

        let parses_before = TSV_PARSE_COUNT.with(|c| c.get());
        let hit1 = lookup_in_dir("nebula", Some(&dir)).expect("initial TSV lookup");
        assert_eq!(hit1.senses, vec!["n. 星云"]);
        let parses_after_1 = TSV_PARSE_COUNT.with(|c| c.get());
        assert!(parses_after_1 > parses_before, "first lookup must parse file");

        // Second lookup on unchanged file must serve directly from memory cache (0 re-parses)
        let hit2 = lookup_in_dir("nebula", Some(&dir)).expect("cached TSV lookup");
        assert_eq!(hit2.senses, vec!["n. 星云"]);
        let parses_after_2 = TSV_PARSE_COUNT.with(|c| c.get());
        assert_eq!(
            parses_after_2, parses_after_1,
            "unchanged TSV file must hit in-memory cache without re-parsing"
        );

        // Modify TSV file (new length + updated mtime) -> must hot-reload automatically
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            &tsv_path,
            "nebula\t/ˈnebjələ/\tGRE · 天文\tn. 星云；星云状物\n",
        )
        .unwrap();
        let hit3 = lookup_in_dir("nebula", Some(&dir)).expect("reloaded TSV lookup");
        assert_eq!(hit3.senses, vec!["n. 星云；星云状物"]);
        assert_eq!(hit3.tags, "GRE · 天文");
        let parses_after_3 = TSV_PARSE_COUNT.with(|c| c.get());
        assert!(
            parses_after_3 > parses_after_2,
            "modified TSV file must invalidate cache and hot-reload"
        );

        // Deleting the TSV file must evict it cleanly instead of returning stale entries
        fs::remove_file(&tsv_path).unwrap();
        // Touch parent directory or force re-check: file metadata lookup evicts deleted TSV immediately
        let after_delete = lookup_in_dir("nebula", Some(&dir));
        assert!(
            after_delete.is_none() || !after_delete.unwrap().from_user_dict,
            "deleted TSV file must not return stale cached user entry"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bdc1_zero_copy_binary_index_matches_all_tsv_entries_and_irregular_lemmas_sorted() {
        assert!(
            IRREGULAR_LEMMAS.windows(2).all(|w| w[0].0 < w[1].0),
            "IRREGULAR_LEMMAS must be strictly ASCII-sorted without duplicates"
        );

        let tsv_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/dict/core_en_zh.tsv");
        let raw_tsv = fs::read_to_string(&tsv_path).expect("read core_en_zh.tsv");
        let expected = parse_tsv_dictionary(&raw_tsv, false);
        assert_eq!(builtin_entry_count(), expected.len());
        assert!(expected.len() >= 1700);

        let bdc = builtin_dict();
        // Compact contiguous buffer must fit in ~100-130 KB (vs ~1 MB HashMap of heap Strings)
        assert!(
            bdc.blob.len() < 140 * 1024,
            "BDC1 blob unexpectedly large: {} bytes",
            bdc.blob.len()
        );

        for (key, exp_entry) in &expected {
            let actual = bdc
                .lookup(key)
                .unwrap_or_else(|| panic!("BDC1 binary index missed headword `{key}`"));
            assert_eq!(&actual, exp_entry, "BDC1 entry mismatch for `{key}`");
        }
        assert!(bdc.lookup("nonexistent_zzz_word").is_none());
    }

    fn exec_test_sqlite(db_path: &Path, sql: &str) {
        let api = dict_sqlite_api().expect("winsqlite3.dll available");
        let cpath = CString::new(db_path.to_string_lossy().as_bytes()).unwrap();
        let mut db: *mut sqlite3 = std::ptr::null_mut();
        let rc = unsafe {
            (api.open_v2)(
                cpath.as_ptr(),
                &mut db,
                0x0000_0002 | 0x0000_0004,
                std::ptr::null(),
            )
        };
        assert_eq!(rc, SQLITE_OK);
        let exec_fn: unsafe extern "C" fn(
            *mut sqlite3,
            *const c_char,
            Option<extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>,
            *mut c_void,
            *mut *mut c_char,
        ) -> c_int = unsafe {
            let p = GetProcAddress(
                api._module,
                windows::core::PCSTR(c"sqlite3_exec".as_ptr().cast()),
            )
            .unwrap();
            std::mem::transmute(p)
        };
        let csql = CString::new(sql).unwrap();
        let erc = unsafe {
            exec_fn(
                db,
                csql.as_ptr(),
                None,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(erc, SQLITE_OK, "SQLite test setup failed for: {sql}");
        unsafe {
            let _ = (api.close_v2)(db);
        }
    }

    fn explain_dict_plan(db_path: &Path, sql: &str) -> String {
        let api = dict_sqlite_api().unwrap();
        let cpath = CString::new(db_path.to_string_lossy().as_bytes()).unwrap();
        let mut db: *mut sqlite3 = std::ptr::null_mut();
        assert_eq!(
            unsafe { (api.open_v2)(cpath.as_ptr(), &mut db, SQLITE_OPEN_READONLY, std::ptr::null()) },
            SQLITE_OK
        );
        let eqp = format!("EXPLAIN QUERY PLAN {sql}");
        let stmt = prepare_raw_stmt(api, db, &eqp).unwrap();
        let mut out = Vec::new();
        while unsafe { (api.step)(stmt) } == SQLITE_ROW {
            out.push(read_stmt_col(api, stmt, 3));
        }
        unsafe {
            let _ = (api.finalize)(stmt);
            let _ = (api.close_v2)(db);
        }
        out.join(" | ")
    }

    #[test]
    fn sqlite_three_mode_smart_router_preserves_case_recall_and_caches_connections() {
        // --- Mode 1: Official ECDICT `COLLATE NOCASE` index (`HasNocaseWordIndex`) ---
        let dir_nocase = temp_dict_dir("mode-nocase");
        let db_nocase = dir_nocase.join("ecdict_nocase.db");
        exec_test_sqlite(
            &db_nocase,
            "CREATE TABLE stardict (
                id INTEGER PRIMARY KEY,
                word VARCHAR(64) COLLATE NOCASE NOT NULL UNIQUE,
                phonetic VARCHAR(64),
                translation TEXT,
                tag VARCHAR(64)
             );
             INSERT INTO stardict (word, phonetic, translation, tag) VALUES
                ('iPhone', 'ˈaɪfəʊn', 'n. 苹果智能手机', 'cet4'),
                ('API', 'ˌeɪpiːˈaɪ', 'n. 应用程序编程接口', 'cet6'),
                ('ASCII', 'ˈæski', 'n. 美国信息交换标准代码', 'gk');",
        );

        let opens_before = SQLITE_OPEN_COUNT.load(Ordering::Relaxed);
        let dir_reads_before = DIR_READ_COUNT.load(Ordering::Relaxed);
        for q in ["iPhone", "iphone", "iPhones", "API", "api", "APIs", "ascii", "ASCII"] {
            let hit = lookup_in_dir(q, Some(&dir_nocase))
                .unwrap_or_else(|| panic!("Mode HasNocaseWordIndex missed `{q}`"));
            assert!(hit.from_user_dict);
        }
        assert_eq!(
            SQLITE_OPEN_COUNT.load(Ordering::Relaxed),
            opens_before + 1,
            "resident SQLite connection must open only once across 8 queries"
        );
        assert_eq!(
            DIR_READ_COUNT.load(Ordering::Relaxed),
            dir_reads_before + 1,
            "dict directory manifest must be cached by directory mtime"
        );
        {
            let arc = open_sqlite_dict_cached(&db_nocase).unwrap();
            let g = arc.lock().unwrap();
            assert_eq!(g.plans[0].mode, SqliteDictIndexMode::HasNocaseWordIndex);
        }
        let eqp_nocase = explain_dict_plan(
            &db_nocase,
            "SELECT word FROM stardict WHERE word = 'iphone' COLLATE NOCASE LIMIT 1",
        );
        assert!(
            eqp_nocase.contains("SEARCH") && !eqp_nocase.contains("SCAN"),
            "HasNocaseWordIndex must hit B-Tree: {eqp_nocase}"
        );

        // --- Mode 2: ECDICT `sw` stripword B-Tree index (`HasSwIndex`) ---
        let dir_sw = temp_dict_dir("mode-sw");
        let db_sw = dir_sw.join("ecdict_sw.db");
        exec_test_sqlite(
            &db_sw,
            "CREATE TABLE stardict (
                id INTEGER PRIMARY KEY,
                word VARCHAR(64) NOT NULL,
                sw VARCHAR(64) NOT NULL,
                phonetic VARCHAR(64),
                translation TEXT,
                tag VARCHAR(64)
             );
             CREATE INDEX idx_stardict_sw ON stardict(sw);
             INSERT INTO stardict (word, sw, phonetic, translation, tag) VALUES
                ('iPhone', 'iphone', 'ˈaɪfəʊn', 'n. 苹果手机', ''),
                ('API', 'api', 'ˌeɪpiːˈaɪ', 'n. 应用接口', ''),
                ('LaTeX', 'latex', 'ˈlɑːtɛx', 'n. 科技排版系统', '');",
        );
        assert_eq!(
            lookup_in_dir("iphone", Some(&dir_sw)).unwrap().word,
            "iPhone"
        );
        assert_eq!(
            lookup_in_dir("iPhones", Some(&dir_sw)).unwrap().word,
            "iPhone"
        );
        assert_eq!(lookup_in_dir("api", Some(&dir_sw)).unwrap().word, "API");
        assert_eq!(lookup_in_dir("latex", Some(&dir_sw)).unwrap().word, "LaTeX");
        {
            let arc = open_sqlite_dict_cached(&db_sw).unwrap();
            let g = arc.lock().unwrap();
            assert_eq!(g.plans[0].mode, SqliteDictIndexMode::HasSwIndex);
        }
        let eqp_sw = explain_dict_plan(
            &db_sw,
            "SELECT word FROM stardict WHERE sw = 'iphone' AND word = 'iphone' COLLATE NOCASE LIMIT 1",
        );
        assert!(
            eqp_sw.contains("idx_stardict_sw") && !eqp_sw.contains("SCAN"),
            "HasSwIndex must hit idx_stardict_sw B-Tree: {eqp_sw}"
        );

        // --- Mode 3: Pure `BINARY` primary key (`BinaryWordIndexOnly`) ---
        let dir_bin = temp_dict_dir("mode-binary");
        let db_bin = dir_bin.join("custom_binary.db");
        exec_test_sqlite(
            &db_bin,
            "CREATE TABLE entries (
                word TEXT PRIMARY KEY,
                phonetic TEXT,
                tags TEXT,
                definition TEXT
             );
             INSERT INTO entries (word, phonetic, tags, definition) VALUES
                ('iPhone', 'ˈaɪfəʊn', '科技', 'n. 苹果手机'),
                ('API', 'ˌeɪpiːˈaɪ', '计算机', 'n. 编程接口'),
                ('ASCII', 'ˈæski', '计算机', 'n. 标准编码'),
                ('China', 'ˈtʃaɪnə', '地理', 'n. 中国'),
                ('macOS', 'mæk', '科技', 'n. 苹果桌面系统');",
        );
        // Exact camelCase, plural camelCase (`iPhones`), lowercase (`api`/`ascii`/`china`), and small-table `macos` fallback!
        assert_eq!(lookup_in_dir("iPhone", Some(&dir_bin)).unwrap().word, "iPhone");
        assert_eq!(lookup_in_dir("iPhones", Some(&dir_bin)).unwrap().word, "iPhone");
        assert_eq!(lookup_in_dir("api", Some(&dir_bin)).unwrap().word, "API");
        assert_eq!(lookup_in_dir("APIs", Some(&dir_bin)).unwrap().word, "API");
        assert_eq!(lookup_in_dir("ascii", Some(&dir_bin)).unwrap().word, "ASCII");
        assert_eq!(lookup_in_dir("china", Some(&dir_bin)).unwrap().word, "China");
        assert_eq!(lookup_in_dir("macos", Some(&dir_bin)).unwrap().word, "macOS");
        {
            let arc = open_sqlite_dict_cached(&db_bin).unwrap();
            let g = arc.lock().unwrap();
            assert_eq!(g.plans[0].mode, SqliteDictIndexMode::BinaryWordIndexOnly);
            assert!(g.plans[0].allow_nocase_fallback);
        }
        let eqp_bin = explain_dict_plan(
            &db_bin,
            "SELECT word FROM entries WHERE word IN ('iPhone', 'iphone', 'Iphone', 'IPHONE') LIMIT 1",
        );
        assert!(
            eqp_bin.contains("SEARCH") && !eqp_bin.contains("SCAN"),
            "BinaryWordIndexOnly IN (?1,?2,?3,?4) must hit BINARY B-Tree: {eqp_bin}"
        );

        // Evict cached handles before cleaning up temp dirs on Windows
        sqlite_dict_cache().lock().unwrap().clear();
        user_dict_dir_cache().lock().unwrap().clear();
        let _ = fs::remove_dir_all(&dir_nocase);
        let _ = fs::remove_dir_all(&dir_sw);
        let _ = fs::remove_dir_all(&dir_bin);
    }
}
