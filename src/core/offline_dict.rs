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
    include_bytes!(concat!(env!("OUT_DIR"), "/offline_core_en_zh.tsv.bin"));

const MAX_USER_TSV_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CACHED_TSV_FILES: usize = 16;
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

static BUILTIN_DICT: OnceLock<HashMap<String, OfflineDictEntry>> = OnceLock::new();

fn builtin_dict() -> &'static HashMap<String, OfflineDictEntry> {
    BUILTIN_DICT.get_or_init(|| {
        let Ok(bytes) = decompress_embedded_blob(CORE_DICT_BLOB) else {
            return HashMap::new();
        };
        let Ok(text) = String::from_utf8(bytes) else {
            return HashMap::new();
        };
        parse_tsv_dictionary(&text, false)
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

const IRREGULAR_LEMMAS: &[(&str, &str)] = &[
    // Irregular verbs
    ("am", "be"),
    ("is", "be"),
    ("are", "be"),
    ("was", "be"),
    ("were", "be"),
    ("been", "be"),
    ("being", "be"),
    ("has", "have"),
    ("had", "have"),
    ("having", "have"),
    ("does", "do"),
    ("did", "do"),
    ("done", "do"),
    ("went", "go"),
    ("gone", "go"),
    ("goes", "go"),
    ("arose", "arise"),
    ("arisen", "arise"),
    ("bore", "bear"),
    ("borne", "bear"),
    ("born", "bear"),
    ("became", "become"),
    ("began", "begin"),
    ("begun", "begin"),
    ("bound", "bind"),
    ("bit", "bite"),
    ("bitten", "bite"),
    ("bled", "bleed"),
    ("bred", "breed"),
    ("broke", "break"),
    ("broken", "break"),
    ("brought", "bring"),
    ("built", "build"),
    ("bought", "buy"),
    ("caught", "catch"),
    ("chose", "choose"),
    ("chosen", "choose"),
    ("came", "come"),
    ("dealt", "deal"),
    ("drank", "drink"),
    ("drunk", "drink"),
    ("drove", "drive"),
    ("driven", "drive"),
    ("drew", "draw"),
    ("drawn", "draw"),
    ("fell", "fall"),
    ("fallen", "fall"),
    ("fed", "feed"),
    ("felt", "feel"),
    ("fled", "flee"),
    ("flew", "fly"),
    ("flown", "fly"),
    ("forbade", "forbid"),
    ("forbidden", "forbid"),
    ("forgave", "forgive"),
    ("forgiven", "forgive"),
    ("forgot", "forget"),
    ("forgotten", "forget"),
    ("found", "find"),
    ("froze", "freeze"),
    ("frozen", "freeze"),
    ("gave", "give"),
    ("given", "give"),
    ("grew", "grow"),
    ("grown", "grow"),
    ("heard", "hear"),
    ("held", "hold"),
    ("hid", "hide"),
    ("hidden", "hide"),
    ("kept", "keep"),
    ("knew", "know"),
    ("known", "know"),
    ("led", "lead"),
    ("left", "leave"),
    ("lit", "light"),
    ("lost", "lose"),
    ("made", "make"),
    ("meant", "mean"),
    ("met", "meet"),
    ("overcame", "overcome"),
    ("paid", "pay"),
    ("proven", "prove"),
    ("ran", "run"),
    ("rang", "ring"),
    ("rung", "ring"),
    ("rose", "rise"),
    ("risen", "rise"),
    ("said", "say"),
    ("sang", "sing"),
    ("sung", "sing"),
    ("sank", "sink"),
    ("sunk", "sink"),
    ("sat", "sit"),
    ("saw", "see"),
    ("seen", "see"),
    ("sent", "send"),
    ("shrank", "shrink"),
    ("shrunk", "shrink"),
    ("shown", "show"),
    ("slept", "sleep"),
    ("sought", "seek"),
    ("spent", "spend"),
    ("spoke", "speak"),
    ("spoken", "speak"),
    ("sprang", "spring"),
    ("sprung", "spring"),
    ("stood", "stand"),
    ("stole", "steal"),
    ("stolen", "steal"),
    ("struck", "strike"),
    ("stuck", "stick"),
    ("swam", "swim"),
    ("swum", "swim"),
    ("swept", "sweep"),
    ("swore", "swear"),
    ("sworn", "swear"),
    ("taught", "teach"),
    ("threw", "throw"),
    ("thrown", "throw"),
    ("thought", "think"),
    ("told", "tell"),
    ("took", "take"),
    ("taken", "take"),
    ("tore", "tear"),
    ("torn", "tear"),
    ("understood", "understand"),
    ("underwent", "undergo"),
    ("undergone", "undergo"),
    ("wept", "weep"),
    ("withdrew", "withdraw"),
    ("withdrawn", "withdraw"),
    ("woke", "wake"),
    ("woken", "wake"),
    ("won", "win"),
    ("wore", "wear"),
    ("worn", "wear"),
    ("wound", "wind"),
    ("wrote", "write"),
    ("written", "write"),
    // Irregular plurals & academic Greek/Latin plurals
    ("children", "child"),
    ("men", "man"),
    ("women", "woman"),
    ("people", "person"),
    ("mice", "mouse"),
    ("teeth", "tooth"),
    ("feet", "foot"),
    ("geese", "goose"),
    ("analyses", "analysis"),
    ("criteria", "criterion"),
    ("phenomena", "phenomenon"),
    ("hypotheses", "hypothesis"),
    ("theses", "thesis"),
    ("crises", "crisis"),
    ("indices", "index"),
    ("matrices", "matrix"),
    ("vertices", "vertex"),
    ("radii", "radius"),
    ("foci", "focus"),
    ("stimuli", "stimulus"),
    ("media", "medium"),
    // Irregular comparatives / superlatives
    ("better", "good"),
    ("best", "good"),
    ("worst", "worse"),
    ("further", "far"),
];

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
    let cleaned = raw
        .trim()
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
        .trim();
    if cleaned.is_empty() || cleaned.len() > 80 {
        return Vec::new();
    }
    let lower = cleaned.to_ascii_lowercase();
    let mut out = Vec::with_capacity(8);
    push_unique(&mut out, lower.clone());

    if !lower.is_ascii() || lower.contains(' ') {
        return out;
    }

    // 1. Irregular dictionary mapping
    if let Some(&(_, lemma)) = IRREGULAR_LEMMAS.iter().find(|&&(infl, _)| infl == lower) {
        push_unique(&mut out, lemma.to_string());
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
        if stem.len() >= 3
            && !lower.ends_with("ss")
            && !lower.ends_with("us")
            && !lower.ends_with("is")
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
    finalize: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    bind_text:
        unsafe extern "C" fn(*mut sqlite3_stmt, c_int, *const c_char, c_int, isize) -> c_int,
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
                finalize: load!("sqlite3_finalize"),
                bind_text: load!("sqlite3_bind_text"),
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

fn lookup_sqlite_file(db_path: &Path, candidates: &[String]) -> Option<OfflineDictEntry> {
    let api = dict_sqlite_api()?;
    let path_c = CString::new(db_path.to_string_lossy().as_bytes()).ok()?;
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
                (api.close_v2)(db);
            }
        }
        return None;
    }

    // Support both ECDICT `stardict` schema and simple custom `entries` schema
    let queries = [
        "SELECT word, COALESCE(phonetic, ''), COALESCE(tag, ''), COALESCE(translation, '') \
         FROM stardict WHERE word = ?1 COLLATE NOCASE LIMIT 1",
        "SELECT word, COALESCE(phonetic, ''), COALESCE(tags, ''), COALESCE(definition, '') \
         FROM entries WHERE word = ?1 COLLATE NOCASE LIMIT 1",
    ];

    let mut found: Option<OfflineDictEntry> = None;
    'outer: for sql in queries {
        let Ok(sql_c) = CString::new(sql) else {
            continue;
        };
        let mut stmt: *mut sqlite3_stmt = std::ptr::null_mut();
        let prep = unsafe {
            (api.prepare_v2)(db, sql_c.as_ptr(), -1, &mut stmt, std::ptr::null_mut())
        };
        if prep != SQLITE_OK || stmt.is_null() {
            continue;
        }
        unsafe {
            (api.finalize)(stmt);
        }
        for (idx, cand) in candidates.iter().enumerate() {
            let mut stmt: *mut sqlite3_stmt = std::ptr::null_mut();
            let prep = unsafe {
                (api.prepare_v2)(db, sql_c.as_ptr(), -1, &mut stmt, std::ptr::null_mut())
            };
            if prep != SQLITE_OK || stmt.is_null() {
                break;
            }
            let bind_ok = unsafe {
                (api.bind_text)(
                    stmt,
                    1,
                    cand.as_ptr().cast(),
                    cand.len() as c_int,
                    -1, // SQLITE_TRANSIENT
                ) == SQLITE_OK
            };
            if bind_ok && unsafe { (api.step)(stmt) } == SQLITE_ROW {
                let word = read_stmt_col(api, stmt, 0);
                let phonetic = format_phonetic(&read_stmt_col(api, stmt, 1));
                let tags = normalize_exam_tags(&read_stmt_col(api, stmt, 2));
                let translation = read_stmt_col(api, stmt, 3);
                let senses = split_definition_senses(&translation);
                unsafe {
                    (api.finalize)(stmt);
                }
                if !word.is_empty() && !senses.is_empty() {
                    found = Some(OfflineDictEntry {
                        word,
                        phonetic,
                        tags,
                        senses,
                        matched_from: (idx > 0).then(|| candidates[0].clone()),
                        from_user_dict: true,
                    });
                    break 'outer;
                }
            } else {
                unsafe {
                    (api.finalize)(stmt);
                }
            }
        }
    }

    unsafe {
        (api.close_v2)(db);
    }
    found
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
static TSV_PARSE_COUNT: AtomicU64 = AtomicU64::new(0);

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
    TSV_PARSE_COUNT.fetch_add(1, Ordering::Relaxed);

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

fn lookup_user_dict_dir(dir: &Path, candidates: &[String]) -> Option<OfflineDictEntry> {
    let entries = fs::read_dir(dir).ok()?;
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    paths.sort();

    for path in paths {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        match ext.as_deref() {
            Some("db") | Some("sqlite") | Some("sqlite3") => {
                if let Some(hit) = lookup_sqlite_file(&path, candidates) {
                    return Some(hit);
                }
            }
            Some("tsv") => {
                if let Some(hit) = lookup_tsv_file(&path, candidates) {
                    return Some(hit);
                }
            }
            _ => {}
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
    let dir = user_dict_dir();
    let dir_opt = dir.is_dir().then_some(dir.as_path());
    lookup_in_dir(query, dir_opt)
}

/// Deterministic lookup accepting an explicit optional extension directory (ideal for tests).
pub fn lookup_in_dir(query: &str, user_dir: Option<&Path>) -> Option<OfflineDictEntry> {
    let candidates = lemmatize_candidates(query);
    if candidates.is_empty() {
        return None;
    }

    if let Some(dir) = user_dir {
        if let Some(hit) = lookup_user_dict_dir(dir, &candidates) {
            return Some(hit);
        }
    }

    let dict = builtin_dict();
    for (idx, cand) in candidates.iter().enumerate() {
        if let Some(mut entry) = dict.get(cand).cloned() {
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

        let parses_before = TSV_PARSE_COUNT.load(Ordering::Relaxed);
        let hit1 = lookup_in_dir("nebula", Some(&dir)).expect("initial TSV lookup");
        assert_eq!(hit1.senses, vec!["n. 星云"]);
        let parses_after_1 = TSV_PARSE_COUNT.load(Ordering::Relaxed);
        assert!(parses_after_1 > parses_before, "first lookup must parse file");

        // Second lookup on unchanged file must serve directly from memory cache (0 re-parses)
        let hit2 = lookup_in_dir("nebula", Some(&dir)).expect("cached TSV lookup");
        assert_eq!(hit2.senses, vec!["n. 星云"]);
        let parses_after_2 = TSV_PARSE_COUNT.load(Ordering::Relaxed);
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
        let parses_after_3 = TSV_PARSE_COUNT.load(Ordering::Relaxed);
        assert!(
            parses_after_3 > parses_after_2,
            "modified TSV file must invalidate cache and hot-reload"
        );

        // Deleting the TSV file must evict it cleanly instead of returning stale entries
        fs::remove_file(&tsv_path).unwrap();
        let after_delete = lookup_in_dir("nebula", Some(&dir));
        assert!(
            after_delete.is_none() || !after_delete.unwrap().from_user_dict,
            "deleted TSV file must not return stale cached user entry"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
