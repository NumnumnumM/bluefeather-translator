//! Persistent translation history and LRU rich-text cache backed directly by
//! Windows' built-in `winsqlite3.dll` (zero bundled SQLite DLLs, persistent WAL connection).

use crate::core::config::{app_data_dir, atomic_write_bytes};
use crate::core::crypto::Sha256Hasher;
use crate::core::glossary::Glossary;
use crate::core::languages::{language_label, looks_like_wrong_target_language};
use crate::core::rich_text::{ExportRichText, RichText, StyleSpan};
use crate::core::sqlite_ffi::{
    sqlite3, sqlite3_stmt, sqlite_api, SQLITE_DONE, SQLITE_NULL, SQLITE_OK, SQLITE_OPEN_CREATE,
    SQLITE_OPEN_NOMUTEX, SQLITE_OPEN_READWRITE, SQLITE_ROW, SQLITE_TRANSIENT,
};
use crate::core::srs::{
    apply_sm2, is_mastered, ReviewGrade, SrsState, MASTERED_INTERVAL_DAYS, SECS_PER_DAY,
};
use crate::core::tm::{normalize_for_tm, split_sentences, TmMatch};
use crate::core::word_card::{format_word_card_anki, parse_word_card};
use serde::Serialize;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::io::Write;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_HISTORY: usize = 1000;
pub const MAX_CACHE: usize = 500;
pub const MAX_TM_ENTRIES: usize = 10_000;
const MAX_CACHE_LRU_BYTES: usize = 4 * 1024 * 1024;
const MAX_TEXT: usize = 200_000;
const MAX_TM_SEGMENT_CHARS: usize = 2000;
const MAX_LOADED_TM_PARTITIONS: usize = 4;
const CSR_DELTA_COMPACT_THRESHOLD: usize = 128;
const CSR_TOMBSTONE_COMPACT_THRESHOLD: usize = 256;
const MAX_PREPARED_CACHE_STMTS: usize = 48;
const SCHEMA_VERSION: i64 = 2;

#[derive(Default)]
struct PreparedCache {
    idle: HashMap<Cow<'static, str>, *mut sqlite3_stmt>,
    #[cfg(test)]
    hits: usize,
    #[cfg(test)]
    misses: usize,
}

impl PreparedCache {
    fn finalize_all(&mut self) {
        if self.idle.is_empty() {
            return;
        }
        if let Ok(a) = sqlite_api() {
            for (_, raw) in self.idle.drain() {
                if !raw.is_null() {
                    unsafe {
                        let _ = (a.finalize)(raw);
                    }
                }
            }
        } else {
            self.idle.clear();
        }
    }
}

struct DbConn {
    raw: *mut sqlite3,
    prepared: RefCell<PreparedCache>,
}

// SAFETY: `DbConn` is `!Sync` and exclusively guarded by `Mutex<DbConn>`, satisfying SQLite's
// `SQLITE_OPEN_NOMUTEX` contract (serialized single-thread access at any instant).
unsafe impl Send for DbConn {}

impl Drop for DbConn {
    fn drop(&mut self) {
        // Must finalize all cached `sqlite3_stmt` handles BEFORE closing `self.raw`!
        self.prepared.get_mut().finalize_all();
        if !self.raw.is_null() {
            if let Ok(a) = sqlite_api() {
                unsafe {
                    (a.close_v2)(self.raw);
                }
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

struct Stmt {
    raw: *mut sqlite3_stmt,
}

impl Drop for Stmt {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            if let Ok(a) = sqlite_api() {
                unsafe {
                    (a.finalize)(self.raw);
                }
            }
        }
    }
}

struct CachedStmt<'a> {
    conn: &'a DbConn,
    key: Option<Cow<'static, str>>,
    stmt: ManuallyDrop<Stmt>,
}

impl std::ops::Deref for CachedStmt<'_> {
    type Target = Stmt;
    #[inline]
    fn deref(&self) -> &Stmt {
        &self.stmt
    }
}

impl Drop for CachedStmt<'_> {
    fn drop(&mut self) {
        let raw = self.stmt.raw;
        if raw.is_null() {
            return;
        }
        if let (Some(key), Ok(a)) = (self.key.take(), sqlite_api()) {
            unsafe {
                let rc1 = (a.reset)(raw);
                let rc2 = (a.clear_bindings)(raw);
                if rc1 == SQLITE_OK && rc2 == SQLITE_OK {
                    let mut cache = self.conn.prepared.borrow_mut();
                    if cache.idle.len() < MAX_PREPARED_CACHE_STMTS
                        && !cache.idle.contains_key(key.as_ref())
                    {
                        cache.idle.insert(key, raw);
                        return;
                    }
                }
                let _ = (a.finalize)(raw);
            }
        } else if let Ok(a) = sqlite_api() {
            unsafe {
                let _ = (a.finalize)(raw);
            }
        }
    }
}

impl DbConn {
    fn open(path: &Path) -> Result<Self, String> {
        let a = sqlite_api()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|_| "无法创建翻译记录目录。".to_string())?;
        }
        let path_c = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| "数据库路径无效。".to_string())?;
        let mut raw: *mut sqlite3 = std::ptr::null_mut();
        let rc = unsafe {
            (a.open_v2)(
                path_c.as_ptr(),
                &mut raw,
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_NOMUTEX,
                std::ptr::null(),
            )
        };
        if rc != SQLITE_OK || raw.is_null() {
            if !raw.is_null() {
                unsafe {
                    (a.close_v2)(raw);
                }
            }
            return Err("无法读写翻译记录，请检查应用数据目录。".into());
        }
        unsafe {
            (a.busy_timeout)(raw, 2000);
        }
        Ok(Self {
            raw,
            prepared: RefCell::new(PreparedCache::default()),
        })
    }

    fn exec(&self, sql: &str) -> Result<(), String> {
        let a = sqlite_api()?;
        let sql_c = CString::new(sql).map_err(|_| "SQL 无效".to_string())?;
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let rc = unsafe {
            (a.exec)(
                self.raw,
                sql_c.as_ptr(),
                None,
                std::ptr::null_mut(),
                &mut err_ptr,
            )
        };
        if !err_ptr.is_null() {
            let msg = unsafe { CStr::from_ptr(err_ptr).to_string_lossy().into_owned() };
            unsafe {
                (a.free)(err_ptr as *mut c_void);
            }
            if rc != SQLITE_OK {
                return Err(format!("无法读写翻译记录：{msg}"));
            }
        }
        if rc != SQLITE_OK {
            return Err("无法读写翻译记录，请检查应用数据目录。".into());
        }
        Ok(())
    }

    fn prepare_raw(&self, sql: &str) -> Result<*mut sqlite3_stmt, String> {
        let a = sqlite_api()?;
        let mut stmt: *mut sqlite3_stmt = std::ptr::null_mut();
        let rc = unsafe {
            (a.prepare_v2)(
                self.raw,
                sql.as_ptr() as *const c_char,
                sql.len() as c_int,
                &mut stmt,
                std::ptr::null_mut(),
            )
        };
        if rc != SQLITE_OK || stmt.is_null() {
            if !stmt.is_null() {
                unsafe {
                    let _ = (a.finalize)(stmt);
                }
            }
            return Err("无法读写翻译记录，请检查应用数据目录。".into());
        }
        Ok(stmt)
    }

    fn prepare(&self, sql: &str) -> Result<Stmt, String> {
        self.prepare_raw(sql).map(|raw| Stmt { raw })
    }

    fn prepare_cached(&self, sql: &'static str) -> Result<CachedStmt<'_>, String> {
        let cached_ptr = self.prepared.borrow_mut().idle.remove(sql);
        let raw = match cached_ptr {
            Some(ptr) => {
                #[cfg(test)]
                {
                    self.prepared.borrow_mut().hits += 1;
                }
                ptr
            }
            None => {
                #[cfg(test)]
                {
                    self.prepared.borrow_mut().misses += 1;
                }
                self.prepare_raw(sql)?
            }
        };
        Ok(CachedStmt {
            conn: self,
            key: Some(Cow::Borrowed(sql)),
            stmt: ManuallyDrop::new(Stmt { raw }),
        })
    }

    fn prepare_cached_dynamic(&self, sql: String) -> Result<CachedStmt<'_>, String> {
        let cached_ptr = self.prepared.borrow_mut().idle.remove(sql.as_str());
        let raw = match cached_ptr {
            Some(ptr) => {
                #[cfg(test)]
                {
                    self.prepared.borrow_mut().hits += 1;
                }
                ptr
            }
            None => {
                #[cfg(test)]
                {
                    self.prepared.borrow_mut().misses += 1;
                }
                self.prepare_raw(&sql)?
            }
        };
        Ok(CachedStmt {
            conn: self,
            key: Some(Cow::Owned(sql)),
            stmt: ManuallyDrop::new(Stmt { raw }),
        })
    }

    fn last_insert_rowid(&self) -> i64 {
        sqlite_api()
            .map(|a| unsafe { (a.last_insert_rowid)(self.raw) })
            .unwrap_or(0)
    }

    fn changes(&self) -> i64 {
        sqlite_api()
            .map(|a| i64::from(unsafe { (a.changes)(self.raw) }))
            .unwrap_or(0)
    }

    fn in_transaction<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        self.exec("BEGIN IMMEDIATE")?;
        match f() {
            Ok(val) => {
                if let Err(e) = self.exec("COMMIT") {
                    let _ = self.exec("ROLLBACK");
                    return Err(e);
                }
                Ok(val)
            }
            Err(e) => {
                let _ = self.exec("ROLLBACK");
                Err(e)
            }
        }
    }

    #[cfg(test)]
    fn prepared_cache_stats(&self) -> (usize, usize, usize) {
        let c = self.prepared.borrow();
        (c.hits, c.misses, c.idle.len())
    }

    #[cfg(test)]
    fn close_strict_for_test(mut self) -> c_int {
        self.prepared.get_mut().finalize_all();
        let raw = std::mem::replace(&mut self.raw, std::ptr::null_mut());
        if raw.is_null() {
            return SQLITE_OK;
        }
        let a = sqlite_api().expect("winsqlite3.dll available");
        unsafe { (a.close)(raw) }
    }
}

impl Stmt {
    fn bind_text(&self, idx: c_int, val: &str) -> Result<(), String> {
        let a = sqlite_api()?;
        let rc = unsafe {
            (a.bind_text)(
                self.raw,
                idx,
                val.as_ptr() as *const c_char,
                val.len() as c_int,
                SQLITE_TRANSIENT,
            )
        };
        if rc != SQLITE_OK {
            return Err("SQLite bind_text failed".into());
        }
        Ok(())
    }

    fn bind_i64(&self, idx: c_int, val: i64) -> Result<(), String> {
        let a = sqlite_api()?;
        let rc = unsafe { (a.bind_int64)(self.raw, idx, val) };
        if rc != SQLITE_OK {
            return Err("SQLite bind_int64 failed".into());
        }
        Ok(())
    }

    fn bind_f64(&self, idx: c_int, val: f64) -> Result<(), String> {
        let a = sqlite_api()?;
        let rc = unsafe { (a.bind_double)(self.raw, idx, val) };
        if rc != SQLITE_OK {
            return Err("SQLite bind_double failed".into());
        }
        Ok(())
    }

    fn bind_opt_i64(&self, idx: c_int, val: Option<i64>) -> Result<(), String> {
        let a = sqlite_api()?;
        let rc = match val {
            Some(v) => unsafe { (a.bind_int64)(self.raw, idx, v) },
            None => unsafe { (a.bind_null)(self.raw, idx) },
        };
        if rc != SQLITE_OK {
            return Err("SQLite bind_opt_i64 failed".into());
        }
        Ok(())
    }

    fn step(&self) -> Result<bool, String> {
        let a = sqlite_api()?;
        let rc = unsafe { (a.step)(self.raw) };
        match rc {
            SQLITE_ROW => Ok(true),
            SQLITE_DONE => Ok(false),
            _ => Err("无法读写翻译记录，请检查应用数据目录。".into()),
        }
    }

    fn reset(&self) -> Result<(), String> {
        let a = sqlite_api()?;
        let rc = unsafe { (a.reset)(self.raw) };
        let rc2 = unsafe { (a.clear_bindings)(self.raw) };
        if rc != SQLITE_OK || rc2 != SQLITE_OK {
            return Err("SQLite reset failed".into());
        }
        Ok(())
    }

    fn col_i64(&self, idx: c_int) -> i64 {
        sqlite_api()
            .map(|a| unsafe { (a.column_int64)(self.raw, idx) })
            .unwrap_or(0)
    }

    fn col_f64(&self, idx: c_int) -> f64 {
        sqlite_api()
            .map(|a| unsafe { (a.column_double)(self.raw, idx) })
            .unwrap_or(0.0)
    }

    fn col_opt_i64(&self, idx: c_int) -> Option<i64> {
        let a = sqlite_api().ok()?;
        unsafe {
            if (a.column_type)(self.raw, idx) == SQLITE_NULL {
                None
            } else {
                Some((a.column_int64)(self.raw, idx))
            }
        }
    }

    fn col_str(&self, idx: c_int) -> String {
        let Ok(a) = sqlite_api() else {
            return String::new();
        };
        unsafe {
            let ptr = (a.column_text)(self.raw, idx);
            let len = (a.column_bytes)(self.raw, idx);
            if ptr.is_null() || len <= 0 {
                return String::new();
            }
            let slice = std::slice::from_raw_parts(ptr, len as usize);
            String::from_utf8_lossy(slice).into_owned()
        }
    }
}

// ---------------------------------------------------------------------------
// Data Model & Cache Key v2 (100% compatible with Python's history_store.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRecord {
    pub id: i64,
    pub created_at: String,
    pub source: RichText,
    pub result: RichText,
    pub target: String,
    pub model_label: String,
    pub kind: String,
    pub favourite: bool,
    pub segments: Vec<(RichText, RichText)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VocabFilter {
    Due,
    All,
    Learning,
    Mastered,
}

/// Full SM-2 spaced repetition vocabulary card stored in the dedicated `vocab_cards` table.
#[derive(Debug, Clone, PartialEq)]
pub struct SrsVocabCard {
    pub id: i64,
    pub term: String,
    pub normalized_term: String,
    pub source_lang: String,
    pub target_lang: String,
    pub phonetic: String,
    pub definition: String,
    pub card_payload: String,
    pub source_translation_id: Option<i64>,
    pub srs: SrsState,
    pub mastered: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl SrsVocabCard {
    /// Returns the richest available definition payload (`card_payload` if present, else `definition`).
    pub fn effective_payload(&self) -> &str {
        if !self.card_payload.trim().is_empty() {
            &self.card_payload
        } else {
            &self.definition
        }
    }
}

/// Input parameters for inserting or updating a vocabulary card in `vocab_cards`.
#[derive(Debug, Clone, Default)]
pub struct VocabCardUpsert<'a> {
    pub term: &'a str,
    pub source_lang: &'a str,
    pub target_lang: &'a str,
    pub phonetic: &'a str,
    pub definition: &'a str,
    pub card_payload: &'a str,
    pub source_translation_id: Option<i64>,
}

/// Aggregate SM-2 vocabulary deck statistics at a given timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VocabSrsStats {
    pub total: usize,
    pub due_now: usize,
    pub learning: usize,
    pub mastered: usize,
}

/// Normalize a vocabulary term for unique indexing (`normalized_term`):
/// trims outer whitespace, collapses internal whitespace runs, and lowercases ASCII.
pub fn normalize_vocab_term(term: &str) -> String {
    normalize_for_tm(term)
}

/// Current UTC Unix timestamp in seconds.
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

struct Sha256Writer<'a>(&'a mut Sha256Hasher);

impl Write for Sha256Writer<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn hash_json_str(w: &mut Sha256Writer<'_>, s: &str) {
    let _ = serde_json::to_writer(&mut *w, s);
}

/// Stream deterministic JSON with sorted keys and no spaces directly into `Sha256Hasher`
/// (bit-for-bit identical to Python's
/// `json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":"))`).
fn hash_canonical_value(w: &mut Sha256Writer<'_>, val: &serde_json::Value) {
    match val {
        serde_json::Value::Null => w.0.update(b"null"),
        serde_json::Value::Bool(b) => w.0.update(if *b { b"true" } else { b"false" }),
        serde_json::Value::Number(n) => {
            let _ = serde_json::to_writer(&mut *w, n);
        }
        serde_json::Value::String(s) => hash_json_str(w, s),
        serde_json::Value::Array(arr) => {
            w.0.update(b"[");
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    w.0.update(b",");
                }
                hash_canonical_value(w, item);
            }
            w.0.update(b"]");
        }
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            w.0.update(b"{");
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    w.0.update(b",");
                }
                hash_json_str(w, k);
                w.0.update(b":");
                hash_canonical_value(w, &map[k]);
            }
            w.0.update(b"}");
        }
    }
}

pub fn cache_key(
    content: &RichText,
    target: &str,
    model_identity: &serde_json::Value,
    prompt_template: Option<&str>,
    glossary: Option<&Glossary>,
) -> String {
    let mut hasher = Sha256Hasher::new();
    let mut w = Sha256Writer(&mut hasher);

    // Top-level sorted keys: "glossary", "model", "prompt", "source", "target", "version"
    w.0.update(b"{\"glossary\":");
    match glossary {
        Some(g) => {
            w.0.update(b"{\"entries\":[");
            for (i, e) in g.entries.iter().enumerate() {
                if i > 0 {
                    w.0.update(b",");
                }
                w.0.update(b"{\"source\":");
                hash_json_str(&mut w, &e.source);
                w.0.update(b",\"target\":");
                hash_json_str(&mut w, &e.target);
                w.0.update(b",\"translation\":");
                hash_json_str(&mut w, &e.translation);
                w.0.update(b"}");
            }
            w.0.update(b"],\"protect_literals\":");
            w.0.update(if g.protect_literals { b"true" } else { b"false" });
            w.0.update(b"}");
        }
        None => w.0.update(b"null"),
    }

    w.0.update(b",\"model\":");
    hash_canonical_value(&mut w, model_identity);

    w.0.update(b",\"prompt\":");
    match prompt_template {
        Some(p) => hash_json_str(&mut w, p),
        None => w.0.update(b"null"),
    }

    // ExportRichText sorted keys: "spans", "text"
    // ExportStyleSpan sorted keys: "end", "start", "styles"
    w.0.update(b",\"source\":{\"spans\":[");
    for (i, sp) in content.spans.iter().enumerate() {
        if i > 0 {
            w.0.update(b",");
        }
        let _ = write!(w, "{{\"end\":{},\"start\":{},\"styles\":[", sp.end, sp.start);
        for (si, name) in sp.styles.to_names().into_iter().enumerate() {
            if si > 0 {
                w.0.update(b",");
            }
            w.0.update(b"\"");
            w.0.update(name.as_bytes());
            w.0.update(b"\"");
        }
        w.0.update(b"]}");
    }
    w.0.update(b"],\"text\":");
    hash_json_str(&mut w, &content.text);

    w.0.update(b"},\"target\":");
    hash_json_str(&mut w, target);

    w.0.update(b",\"version\":2}");
    hasher.finalize_hex()
}

fn segments_to_json(segments: &[(RichText, RichText)]) -> String {
    let mut rows = Vec::with_capacity(segments.len());
    let mut total_chars = 0usize;
    for (src, res) in segments {
        total_chars += src.char_len() + res.char_len();
        if total_chars > MAX_TEXT * 2 || rows.len() >= 10_000 {
            return "[]".into();
        }
        rows.push(serde_json::json!([
            src.text,
            src.spans_to_json(),
            res.text,
            res.spans_to_json()
        ]));
    }
    serde_json::to_string(&rows).unwrap_or_else(|_| "[]".into())
}

fn segments_from_json(raw: &str) -> Vec<(RichText, RichText)> {
    let Ok(serde_json::Value::Array(rows)) = serde_json::from_str(raw) else {
        return Vec::new();
    };
    if rows.len() > 10_000 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(arr) = row.as_array() else {
            return Vec::new();
        };
        if arr.len() != 4 {
            return Vec::new();
        }
        let (Some(st), Some(ss), Some(rt), Some(rs)) = (
            arr[0].as_str(),
            arr[1].as_str(),
            arr[2].as_str(),
            arr[3].as_str(),
        ) else {
            return Vec::new();
        };
        let Ok(src) = RichText::from_db(st.to_string(), ss, MAX_TEXT) else {
            return Vec::new();
        };
        let Ok(res) = RichText::from_db(rt.to_string(), rs, MAX_TEXT) else {
            return Vec::new();
        };
        out.push((src, res));
    }
    out
}

fn unix_to_iso8601(secs: i64) -> String {
    // Civil date conversion (Howard Hinnant's algorithm)
    let z = secs.div_euclid(86400) + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let rem = secs.rem_euclid(86400);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}+00:00")
}

fn utc_iso8601_now() -> String {
    unix_to_iso8601(now_unix_secs())
}

fn parse_iso8601_to_unix(raw: &str) -> Option<i64> {
    let b = raw.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let y: i64 = raw.get(0..4)?.parse().ok()?;
    let m: u32 = raw.get(5..7)?.parse().ok()?;
    let d: u32 = raw.get(8..10)?.parse().ok()?;
    let hh: i64 = raw.get(11..13)?.parse().ok()?;
    let mm: i64 = raw.get(14..16)?.parse().ok()?;
    let ss: i64 = raw.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&m)
        || !(1..=31).contains(&d)
        || !(0..=23).contains(&hh)
        || !(0..=59).contains(&mm)
        || !(0..=59).contains(&ss)
    {
        return None;
    }
    let adj_y = if m <= 2 { y - 1 } else { y };
    let era = if adj_y >= 0 { adj_y } else { adj_y - 399 } / 400;
    let yoe = (adj_y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + (doe as i64) - 719468;
    Some(days * SECS_PER_DAY + hh * 3600 + mm * 60 + ss)
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}

fn extract_vocab_fields(term: &str, raw_result: &str) -> (String, String) {
    let parsed = parse_word_card(term, raw_result);
    let brief = parsed.brief_summary();
    let definition = if !brief.is_empty() {
        brief
    } else {
        raw_result.trim().to_string()
    };
    (parsed.phonetic, definition)
}

fn migrate_legacy_vocab_cards(conn: &DbConn) -> Result<(), String> {
    let now = now_unix_secs();
    let mut rows = Vec::new();
    {
        let stmt = conn.prepare(
            "SELECT id, created_at, source, result, target, mastered
             FROM history
             WHERE kind IN ('word', 'word_card')
                OR (favourite = 1
                    AND LENGTH(TRIM(source)) > 0
                    AND LENGTH(TRIM(source)) <= 80
                    AND INSTR(TRIM(source), CHAR(10)) = 0)
             ORDER BY id DESC",
        )?;
        while stmt.step()? {
            rows.push((
                stmt.col_i64(0),
                stmt.col_str(1),
                stmt.col_str(2),
                stmt.col_str(3),
                stmt.col_str(4),
                stmt.col_i64(5) != 0,
            ));
        }
    }
    if rows.is_empty() {
        return Ok(());
    }
    conn.in_transaction(|| {
        let ins = conn.prepare(
            "INSERT OR IGNORE INTO vocab_cards (
                term, normalized_term, source_lang, target_lang,
                phonetic, definition, card_payload, source_translation_id,
                ease_factor, interval_days, repetitions, lapses,
                due_at, last_reviewed_at, mastered, created_at, updated_at
             ) VALUES (?, ?, '', ?, ?, ?, ?, ?, 2.5, ?, ?, 0, ?, ?, ?, ?, ?)",
        )?;
        for (hist_id, created_iso, source, result, target, mastered) in rows {
            let term = source.trim();
            let norm = normalize_vocab_term(term);
            if norm.is_empty() {
                continue;
            }
            let target_lang = if target.trim().is_empty() {
                "zh"
            } else {
                target.trim()
            };
            let (phonetic, definition) = extract_vocab_fields(term, &result);
            let created_ts = parse_iso8601_to_unix(&created_iso).unwrap_or(now);
            let (interval_days, repetitions, due_at, last_reviewed_at, mastered_int) = if mastered {
                (
                    i64::from(MASTERED_INTERVAL_DAYS),
                    3i64,
                    now.saturating_add(i64::from(MASTERED_INTERVAL_DAYS) * SECS_PER_DAY),
                    now,
                    1i64,
                )
            } else {
                (0i64, 0i64, 0i64, 0i64, 0i64)
            };
            ins.bind_text(1, term)?;
            ins.bind_text(2, &norm)?;
            ins.bind_text(3, target_lang)?;
            ins.bind_text(4, &phonetic)?;
            ins.bind_text(5, &definition)?;
            ins.bind_text(6, &result)?;
            ins.bind_opt_i64(7, Some(hist_id))?;
            ins.bind_i64(8, interval_days)?;
            ins.bind_i64(9, repetitions)?;
            ins.bind_i64(10, due_at)?;
            ins.bind_i64(11, last_reviewed_at)?;
            ins.bind_i64(12, mastered_int)?;
            ins.bind_i64(13, created_ts)?;
            ins.bind_i64(14, now)?;
            ins.step()?;
            ins.reset()?;
        }
        Ok(())
    })
}

fn upsert_vocab_card_in_conn(
    conn: &DbConn,
    input: &VocabCardUpsert<'_>,
    now_unix: i64,
) -> Result<SrsVocabCard, String> {
    let term = input.term.trim();
    let norm = normalize_vocab_term(term);
    if norm.is_empty() {
        return Err("词条不能为空。".into());
    }
    let target_lang = if input.target_lang.trim().is_empty() {
        "zh"
    } else {
        input.target_lang.trim()
    };
    let source_lang = input.source_lang.trim();
    let raw_for_parse = if !input.card_payload.trim().is_empty() {
        input.card_payload
    } else {
        input.definition
    };
    let (parsed_phonetic, parsed_def) = extract_vocab_fields(term, raw_for_parse);
    let phonetic = if !input.phonetic.trim().is_empty() {
        input.phonetic.trim().to_string()
    } else {
        parsed_phonetic
    };
    let definition = if !input.definition.trim().is_empty() {
        input.definition.trim().to_string()
    } else {
        parsed_def
    };
    let card_payload = input.card_payload;

    let stmt = conn.prepare_cached(
        "INSERT INTO vocab_cards (
            term, normalized_term, source_lang, target_lang,
            phonetic, definition, card_payload, source_translation_id,
            ease_factor, interval_days, repetitions, lapses,
            due_at, last_reviewed_at, mastered, created_at, updated_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 2.5, 0, 0, 0, 0, 0, 0, ?, ?)
         ON CONFLICT(normalized_term) DO UPDATE SET
            term = excluded.term,
            source_lang = CASE WHEN excluded.source_lang != '' THEN excluded.source_lang ELSE vocab_cards.source_lang END,
            target_lang = excluded.target_lang,
            phonetic = CASE WHEN excluded.phonetic != '' THEN excluded.phonetic ELSE vocab_cards.phonetic END,
            definition = CASE WHEN excluded.definition != '' THEN excluded.definition ELSE vocab_cards.definition END,
            card_payload = CASE WHEN excluded.card_payload != '' THEN excluded.card_payload ELSE vocab_cards.card_payload END,
            source_translation_id = COALESCE(excluded.source_translation_id, vocab_cards.source_translation_id),
            updated_at = excluded.updated_at",
    )?;
    stmt.bind_text(1, term)?;
    stmt.bind_text(2, &norm)?;
    stmt.bind_text(3, source_lang)?;
    stmt.bind_text(4, target_lang)?;
    stmt.bind_text(5, &phonetic)?;
    stmt.bind_text(6, &definition)?;
    stmt.bind_text(7, card_payload)?;
    stmt.bind_opt_i64(8, input.source_translation_id)?;
    stmt.bind_i64(9, now_unix)?;
    stmt.bind_i64(10, now_unix)?;
    stmt.step()?;
    drop(stmt);

    let sel = conn.prepare_cached(
        "SELECT id, term, normalized_term, source_lang, target_lang, phonetic,
                definition, card_payload, source_translation_id,
                ease_factor, interval_days, repetitions, lapses,
                due_at, last_reviewed_at, mastered, created_at, updated_at
         FROM vocab_cards
         WHERE normalized_term = ?",
    )?;
    sel.bind_text(1, &norm)?;
    if sel.step()? {
        Ok(row_to_srs_vocab_card(&sel))
    } else {
        Err("保存生词卡失败。".into())
    }
}

fn row_to_srs_vocab_card(stmt: &Stmt) -> SrsVocabCard {
    SrsVocabCard {
        id: stmt.col_i64(0),
        term: stmt.col_str(1),
        normalized_term: stmt.col_str(2),
        source_lang: stmt.col_str(3),
        target_lang: stmt.col_str(4),
        phonetic: stmt.col_str(5),
        definition: stmt.col_str(6),
        card_payload: stmt.col_str(7),
        source_translation_id: stmt.col_opt_i64(8),
        srs: SrsState {
            ease_factor: stmt.col_f64(9),
            interval_days: stmt.col_i64(10).max(0) as u32,
            repetitions: stmt.col_i64(11).max(0) as u32,
            lapses: stmt.col_i64(12).max(0) as u32,
            due_at: stmt.col_i64(13),
            last_reviewed_at: stmt.col_i64(14),
        },
        mastered: stmt.col_i64(15) != 0,
        created_at: stmt.col_i64(16),
        updated_at: stmt.col_i64(17),
    }
}

// ---------------------------------------------------------------------------
// In-Memory Exact Cache LRU (capped at `max_cache` entries & 4 MB bytes)
// ---------------------------------------------------------------------------

struct LruNode {
    key: String,
    result: RichText,
    segments: Vec<(RichText, RichText)>,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

fn estimate_cache_entry_bytes(
    key: &str,
    result: &RichText,
    segments: &[(RichText, RichText)],
) -> usize {
    let span_sz = std::mem::size_of::<StyleSpan>();
    let seg_bytes: usize = segments
        .iter()
        .map(|(s, t)| s.text.len() + t.text.len() + (s.spans.len() + t.spans.len()) * span_sz)
        .sum();
    key.len() + result.text.len() + result.spans.len() * span_sz + seg_bytes
}

struct CacheLru {
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    head: Option<usize>,
    tail: Option<usize>,
    nodes: Vec<Option<LruNode>>,
    free: Vec<usize>,
    index: HashMap<String, usize>,
    touched_for_db: HashMap<String, i64>,
}

impl CacheLru {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            total_bytes: 0,
            head: None,
            tail: None,
            nodes: Vec::new(),
            free: Vec::new(),
            index: HashMap::new(),
            touched_for_db: HashMap::new(),
        }
    }

    fn unlink(&mut self, idx: usize) {
        let (prev, next) = {
            let Some(n) = self.nodes[idx].as_mut() else {
                return;
            };
            (n.prev.take(), n.next.take())
        };
        if let Some(p) = prev {
            if let Some(pn) = self.nodes[p].as_mut() {
                pn.next = next;
            }
        } else {
            self.head = next;
        }
        if let Some(nx) = next {
            if let Some(nn) = self.nodes[nx].as_mut() {
                nn.prev = prev;
            }
        } else {
            self.tail = prev;
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(n) = self.nodes[idx].as_mut() {
            n.prev = None;
            n.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(hn) = self.nodes[h].as_mut() {
                hn.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    fn pop_back(&mut self) -> Option<()> {
        let idx = self.tail?;
        self.unlink(idx);
        if let Some(node) = self.nodes[idx].take() {
            self.index.remove(&node.key);
            self.total_bytes = self.total_bytes.saturating_sub(node.bytes);
            self.free.push(idx);
        }
        Some(())
    }

    #[allow(clippy::type_complexity)]
    fn get(&mut self, key: &str, touch_ts: i64) -> Option<(RichText, Vec<(RichText, RichText)>)> {
        let idx = *self.index.get(key)?;
        self.move_to_front(idx);
        let node = self.nodes[idx].as_ref()?;
        self.touched_for_db.insert(node.key.clone(), touch_ts);
        Some((node.result.clone(), node.segments.clone()))
    }

    fn put(
        &mut self,
        key: String,
        result: RichText,
        segments: Vec<(RichText, RichText)>,
        db_touch_ts: Option<i64>,
    ) {
        if let Some(idx) = self.index.remove(&key) {
            self.unlink(idx);
            if let Some(node) = self.nodes[idx].take() {
                self.total_bytes = self.total_bytes.saturating_sub(node.bytes);
                self.free.push(idx);
            }
        }
        match db_touch_ts {
            Some(ts) => {
                self.touched_for_db.insert(key.clone(), ts);
            }
            None => {
                self.touched_for_db.remove(&key);
            }
        }
        if self.max_entries == 0 {
            return;
        }
        let bytes = estimate_cache_entry_bytes(&key, &result, &segments);
        if bytes > self.max_bytes {
            return;
        }
        while self.index.len() >= self.max_entries
            || self.total_bytes.saturating_add(bytes) > self.max_bytes
        {
            if self.pop_back().is_none() {
                break;
            }
        }
        let node = LruNode {
            key: key.clone(),
            result,
            segments,
            bytes,
            prev: None,
            next: None,
        };
        let idx = if let Some(slot) = self.free.pop() {
            self.nodes[slot] = Some(node);
            slot
        } else {
            self.nodes.push(Some(node));
            self.nodes.len() - 1
        };
        self.index.insert(key, idx);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.push_front(idx);
    }

    fn remove(&mut self, key: &str) {
        self.touched_for_db.remove(key);
        if let Some(idx) = self.index.remove(key) {
            self.unlink(idx);
            if let Some(node) = self.nodes[idx].take() {
                self.total_bytes = self.total_bytes.saturating_sub(node.bytes);
                self.free.push(idx);
            }
        }
    }

    fn clear(&mut self) {
        self.total_bytes = 0;
        self.head = None;
        self.tail = None;
        self.nodes.clear();
        self.free.clear();
        self.index.clear();
        self.touched_for_db.clear();
    }

    fn take_pending_touches(&mut self) -> Vec<(String, i64)> {
        self.touched_for_db.drain().collect()
    }

    fn restore_pending_touches(&mut self, touches: Vec<(String, i64)>) {
        for (k, ts) in touches {
            self.touched_for_db
                .entry(k)
                .and_modify(|cur| *cur = (*cur).max(ts))
                .or_insert(ts);
        }
    }
}

/// Parameters for committing a completed translation's cache, sentence TM, and history
/// record atomically inside a single WAL transaction.
pub struct TranslationCommit<'a> {
    pub cache_key: Option<&'a str>,
    pub record_tm: bool,
    pub save_history: bool,
    pub source: &'a RichText,
    pub result: &'a RichText,
    pub segments: &'a [(RichText, RichText)],
    pub target: &'a str,
    pub tone: &'a str,
    pub model_label: &'a str,
    pub kind: &'a str,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranslationCommitOutcome {
    pub record_id: Option<i64>,
    pub tm_stored: usize,
}

// ---------------------------------------------------------------------------
// Compact CSR Persistent Translation Memory Index (4~6 MB @ 10k, 0 DB Lock on Query)
// ---------------------------------------------------------------------------

static TM_PARTITION_SEQ: AtomicU64 = AtomicU64::new(1);

#[inline]
fn pack_bigram(c0: char, c1: char) -> u64 {
    ((c0 as u64) << 21) | (c1 as u64)
}

#[inline]
fn pack_trigram(c0: char, c1: char, c2: char) -> u64 {
    ((c0 as u64) << 42) | ((c1 as u64) << 21) | (c2 as u64)
}

fn fill_sorted_bigrams(chars: &[char], out: &mut Vec<u64>) {
    out.clear();
    if chars.len() >= 2 {
        out.reserve(chars.len() - 1);
        for w in chars.windows(2) {
            out.push(pack_bigram(w[0], w[1]));
        }
        out.sort_unstable();
    }
}

fn fill_sorted_trigrams(chars: &[char], out: &mut Vec<u64>) {
    out.clear();
    if chars.len() >= 3 {
        out.reserve(chars.len() - 2);
        for w in chars.windows(3) {
            out.push(pack_trigram(w[0], w[1], w[2]));
        }
        out.sort_unstable();
    }
}

fn sorted_dice_slice<T: Ord>(a: &[T], b: &[T]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut i = 0usize;
    let mut j = 0usize;
    let mut common = 0usize;
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                common += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    (2.0 * common as f64) / ((a.len() + b.len()) as f64)
}

fn levenshtein_sim_reuse(
    a: &[char],
    b: &[char],
    prev: &mut Vec<usize>,
    curr: &mut Vec<usize>,
    ngram_fallback: f64,
) -> f64 {
    let max_len = a.len().max(b.len());
    if max_len == 0 {
        return 1.0;
    }
    if a.len().saturating_mul(b.len()) > 250_000 {
        return ngram_fallback;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let m = short.len();
    prev.clear();
    prev.extend(0..=m);
    curr.resize(m + 1, 0);
    for &lc in long {
        curr[0] = prev[0] + 1;
        for (j, &sc) in short.iter().enumerate() {
            let cost = usize::from(lc != sc);
            let del = prev[j + 1] + 1;
            let ins = curr[j] + 1;
            let sub = prev[j] + cost;
            curr[j + 1] = del.min(ins).min(sub);
        }
        std::mem::swap(prev, curr);
    }
    (1.0 - (prev[m] as f64) / (max_len as f64)).clamp(0.0, 1.0)
}

struct TmCompactEntry {
    id: i64,
    updated_at: i64,
    norm: Arc<str>,
    source: Box<str>,
    target: Box<str>,
    hit_count: u32,
    char_len: u16,
    alive: bool,
}

struct RawTmRow {
    id: i64,
    norm: String,
    source: String,
    target: String,
    hit_count: u32,
    updated_at: i64,
}

struct PartitionTmIndex {
    entries: Vec<TmCompactEntry>,
    exact_map: HashMap<Arc<str>, u32>,
    id_to_slot: HashMap<i64, u32>,
    csr_keys: Vec<u64>,
    csr_offsets: Vec<u32>,
    csr_postings: Vec<u32>,
    delta_postings: HashMap<u64, Vec<u32>>,
    short_slots: Vec<u32>,
    delta_ops: usize,
    tombstones: usize,
    last_used_seq: AtomicU64,
}

impl PartitionTmIndex {
    fn from_rows(rows: Vec<RawTmRow>) -> Self {
        let n = rows.len();
        let mut entries = Vec::with_capacity(n);
        let mut exact_map = HashMap::with_capacity(n);
        let mut id_to_slot = HashMap::with_capacity(n);

        for row in rows {
            if row.norm.is_empty() || row.target.trim().is_empty() {
                continue;
            }
            let slot = entries.len() as u32;
            let char_len = row.norm.chars().count().min(u16::MAX as usize) as u16;
            let norm_arc: Arc<str> = Arc::from(row.norm);
            exact_map.insert(Arc::clone(&norm_arc), slot);
            id_to_slot.insert(row.id, slot);
            entries.push(TmCompactEntry {
                id: row.id,
                updated_at: row.updated_at,
                norm: norm_arc,
                source: row.source.into_boxed_str(),
                target: row.target.into_boxed_str(),
                hit_count: row.hit_count.max(1),
                char_len,
                alive: true,
            });
        }

        let mut part = Self {
            entries,
            exact_map,
            id_to_slot,
            csr_keys: Vec::new(),
            csr_offsets: Vec::new(),
            csr_postings: Vec::new(),
            delta_postings: HashMap::new(),
            short_slots: Vec::new(),
            delta_ops: 0,
            tombstones: 0,
            last_used_seq: AtomicU64::new(TM_PARTITION_SEQ.fetch_add(1, Ordering::Relaxed)),
        };
        part.rebuild_flat_csr();
        part
    }

    fn touch(&self) {
        self.last_used_seq
            .store(TM_PARTITION_SEQ.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
    }

    fn rebuild_flat_csr(&mut self) {
        if self.tombstones > 0 {
            let mut dense = Vec::with_capacity(self.entries.len().saturating_sub(self.tombstones));
            self.exact_map.clear();
            self.id_to_slot.clear();
            for e in self.entries.drain(..) {
                if !e.alive {
                    continue;
                }
                let slot = dense.len() as u32;
                self.exact_map.insert(Arc::clone(&e.norm), slot);
                self.id_to_slot.insert(e.id, slot);
                dense.push(e);
            }
            self.entries = dense;
            self.tombstones = 0;
        }

        self.short_slots.clear();
        self.delta_postings.clear();
        self.delta_ops = 0;

        let est_pairs = self.entries.len().saturating_mul(36);
        let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(est_pairs);
        let mut chars_buf: Vec<char> = Vec::with_capacity(128);
        let mut tris_buf: Vec<u64> = Vec::with_capacity(128);

        for (idx, e) in self.entries.iter().enumerate() {
            if !e.alive {
                continue;
            }
            let slot = idx as u32;
            if e.char_len < 3 {
                self.short_slots.push(slot);
                continue;
            }
            chars_buf.clear();
            chars_buf.extend(e.norm.chars());
            fill_sorted_trigrams(&chars_buf, &mut tris_buf);
            tris_buf.dedup();
            for &tri in &tris_buf {
                pairs.push((tri, slot));
            }
        }

        pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        self.csr_keys.clear();
        self.csr_offsets.clear();
        self.csr_postings.clear();
        self.csr_postings.reserve(pairs.len());

        let mut i = 0usize;
        while i < pairs.len() {
            let key = pairs[i].0;
            self.csr_keys.push(key);
            self.csr_offsets.push(self.csr_postings.len() as u32);
            while i < pairs.len() && pairs[i].0 == key {
                self.csr_postings.push(pairs[i].1);
                i += 1;
            }
        }
        self.csr_offsets.push(self.csr_postings.len() as u32);
        self.csr_keys.shrink_to_fit();
        self.csr_offsets.shrink_to_fit();
        self.csr_postings.shrink_to_fit();
    }

    fn upsert_entry(
        &mut self,
        row_id_opt: Option<i64>,
        norm: &str,
        source: &str,
        target: &str,
        updated_at: i64,
    ) {
        if norm.is_empty() || target.trim().is_empty() {
            return;
        }
        self.touch();
        if let Some(&slot) = self.exact_map.get(norm) {
            let e = &mut self.entries[slot as usize];
            e.source = source.into();
            e.target = target.into();
            e.hit_count = e.hit_count.saturating_add(1);
            e.updated_at = updated_at;
            e.alive = true;
            if let Some(rid) = row_id_opt {
                e.id = rid;
                self.id_to_slot.insert(rid, slot);
            }
            return;
        }

        let row_id = row_id_opt.unwrap_or(0);
        let slot = self.entries.len() as u32;
        let chars: Vec<char> = norm.chars().collect();
        let char_len = chars.len().min(u16::MAX as usize) as u16;
        let norm_arc: Arc<str> = Arc::from(norm);
        self.exact_map.insert(Arc::clone(&norm_arc), slot);
        if row_id > 0 {
            self.id_to_slot.insert(row_id, slot);
        }
        self.entries.push(TmCompactEntry {
            id: row_id,
            updated_at,
            norm: norm_arc,
            source: source.into(),
            target: target.into(),
            hit_count: 1,
            char_len,
            alive: true,
        });

        if chars.len() < 3 {
            self.short_slots.push(slot);
        } else {
            let mut tris = Vec::with_capacity(chars.len() - 2);
            fill_sorted_trigrams(&chars, &mut tris);
            tris.dedup();
            for tri in tris {
                self.delta_postings.entry(tri).or_default().push(slot);
            }
            self.delta_ops += 1;
        }

        if self.delta_ops >= CSR_DELTA_COMPACT_THRESHOLD
            || self.tombstones >= CSR_TOMBSTONE_COMPACT_THRESHOLD
        {
            self.rebuild_flat_csr();
        }
    }

    fn remove_by_id(&mut self, id: i64) {
        if let Some(slot) = self.id_to_slot.remove(&id) {
            if let Some(e) = self.entries.get_mut(slot as usize) {
                if e.alive {
                    e.alive = false;
                    self.exact_map.remove(&e.norm);
                    self.tombstones += 1;
                }
            }
            if self.tombstones >= CSR_TOMBSTONE_COMPACT_THRESHOLD {
                self.rebuild_flat_csr();
            }
        }
    }

    #[inline]
    fn csr_slice(&self, tri: u64) -> &[u32] {
        match self.csr_keys.binary_search(&tri) {
            Ok(idx) => {
                let s = self.csr_offsets[idx] as usize;
                let e = self.csr_offsets[idx + 1] as usize;
                &self.csr_postings[s..e]
            }
            Err(_) => &[],
        }
    }

    fn lookup_exact(&self, norm: &str, lang: &str) -> Option<TmMatch> {
        let &slot = self.exact_map.get(norm)?;
        let e = self.entries.get(slot as usize)?;
        if !e.alive || looks_like_wrong_target_language(&e.source, &e.target, lang) {
            return None;
        }
        Some(TmMatch {
            source: e.source.to_string(),
            target: e.target.to_string(),
            score: 1.0,
            exact: true,
            hit_count: e.hit_count,
        })
    }

    fn lookup_fuzzy(&self, q_norm: &str, threshold: f64, lang: &str) -> Option<TmMatch> {
        if q_norm.is_empty() || self.entries.is_empty() {
            return None;
        }
        let q_chars: Vec<char> = q_norm.chars().collect();
        let q_len = q_chars.len();
        if q_len == 0 {
            return None;
        }

        let mut q_unigrams: Option<Vec<char>> = None;
        let mut q_bigrams = Vec::new();
        let mut q_trigrams = Vec::new();
        fill_sorted_bigrams(&q_chars, &mut q_bigrams);
        fill_sorted_trigrams(&q_chars, &mut q_trigrams);

        let mut c_chars: Vec<char> = Vec::with_capacity(128);
        let mut c_unigrams: Vec<char> = Vec::new();
        let mut c_bigrams: Vec<u64> = Vec::with_capacity(128);
        let mut c_trigrams: Vec<u64> = Vec::with_capacity(128);
        let mut lev_prev: Vec<usize> = Vec::with_capacity(128);
        let mut lev_curr: Vec<usize> = Vec::with_capacity(128);

        // (slot, hit_count, updated_at, id, score)
        let mut best: Option<(u32, u32, i64, i64, f64)> = None;

        let mut eval_slot = |slot: u32,
                             best: &mut Option<(u32, u32, i64, i64, f64)>| {
            let e = &self.entries[slot as usize];
            if !e.alive || e.target.trim().is_empty() {
                return;
            }
            let c_len = e.char_len as usize;
            if c_len == 0 {
                return;
            }
            let max_len = q_len.max(c_len) as f64;
            let min_len = q_len.min(c_len) as f64;
            if max_len > 0.0 && (min_len / max_len) < threshold * 0.5 {
                return;
            }
            c_chars.clear();
            c_chars.extend(e.norm.chars());

            let ngram = if q_len < 2 || c_len < 2 {
                let qu = q_unigrams.get_or_insert_with(|| {
                    let mut v = q_chars.clone();
                    v.sort_unstable();
                    v
                });
                c_unigrams.clear();
                c_unigrams.extend_from_slice(&c_chars);
                c_unigrams.sort_unstable();
                sorted_dice_slice(qu, &c_unigrams)
            } else {
                fill_sorted_bigrams(&c_chars, &mut c_bigrams);
                let d2 = sorted_dice_slice(&q_bigrams, &c_bigrams);
                if q_len >= 3 && c_len >= 3 {
                    fill_sorted_trigrams(&c_chars, &mut c_trigrams);
                    let d3 = sorted_dice_slice(&q_trigrams, &c_trigrams);
                    0.5 * d2 + 0.5 * d3
                } else {
                    d2
                }
            };

            let min_needed =
                best.map_or(threshold, |(_, _, _, _, bs)| threshold.max(bs - 1e-9));
            if ngram + 1e-12 < 2.0 * min_needed - 1.0 {
                return;
            }
            if q_len.saturating_mul(c_len) <= 250_000
                && max_len > 0.0
                && 0.5 * ngram + 0.5 * (min_len / max_len) + 1e-12 < min_needed
            {
                return;
            }
            if looks_like_wrong_target_language(&e.source, &e.target, lang) {
                return;
            }
            let lev = levenshtein_sim_reuse(&q_chars, &c_chars, &mut lev_prev, &mut lev_curr, ngram);
            let score = (0.5 * ngram + 0.5 * lev).clamp(0.0, 1.0);
            if score >= threshold {
                let replace = best.is_none_or(|(_, b_hits, b_upd, b_id, b_score)| {
                    score > b_score + 1e-9
                        || ((score - b_score).abs() <= 1e-9
                            && (e.hit_count > b_hits
                                || (e.hit_count == b_hits
                                    && (e.updated_at, e.id) > (b_upd, b_id))))
                });
                if replace {
                    *best = Some((slot, e.hit_count, e.updated_at, e.id, score));
                }
            }
        };

        // Fast exact-recall CSR inverted index path whenever `q_len >= 3 && threshold >= 0.59`:
        // any candidate with `c_len >= 3` and `0` shared trigrams is mathematically bounded by
        // `score <= 0.5833 < 0.59`, so CSR postings + `short_slots` achieve 100% recall!
        if q_len >= 3 && threshold >= 0.59 {
            let mut hit_counts = vec![0u16; self.entries.len()];
            let mut touched: Vec<u32> = Vec::with_capacity(128);

            let mut ti = 0usize;
            while ti < q_trigrams.len() {
                let tri = q_trigrams[ti];
                let start_ti = ti;
                while ti < q_trigrams.len() && q_trigrams[ti] == tri {
                    ti += 1;
                }
                let mult = (ti - start_ti).min(u16::MAX as usize) as u16;

                for &slot in self.csr_slice(tri) {
                    let prev = hit_counts[slot as usize];
                    if prev == 0 {
                        touched.push(slot);
                    }
                    hit_counts[slot as usize] = prev.saturating_add(mult);
                }
                if let Some(delta_list) = self.delta_postings.get(&tri) {
                    for &slot in delta_list {
                        let prev = hit_counts[slot as usize];
                        if prev == 0 {
                            touched.push(slot);
                        }
                        hit_counts[slot as usize] = prev.saturating_add(mult);
                    }
                }
            }

            // Evaluate any short entries (`char_len < 3`) first if length ratio permits.
            for &slot in &self.short_slots {
                eval_slot(slot, &mut best);
            }

            // Compute exact mathematical upper bound `score_ub` for each CSR-recalled candidate
            // and refine in descending `score_ub` order with branch-and-bound early stop!
            let t_q = q_len - 2;
            let mut recalled: Vec<(f64, u32)> = Vec::with_capacity(touched.len().min(64));
            for slot in touched {
                let e = &self.entries[slot as usize];
                if !e.alive || e.target.trim().is_empty() {
                    continue;
                }
                let c_len = e.char_len as usize;
                if c_len < 3 {
                    continue;
                }
                let max_len = q_len.max(c_len);
                let min_len = q_len.min(c_len);
                if (min_len as f64) / (max_len as f64) < threshold * 0.5 {
                    continue;
                }
                let t_c = c_len - 2;
                let upper_c3 = (hit_counts[slot as usize] as usize).min(t_q).min(t_c);
                let dice3_ub = (2.0 * upper_c3 as f64) / ((t_q + t_c) as f64);
                let ngram_ub = 0.5 + 0.5 * dice3_ub;
                let min_edits_tri = t_q.max(t_c).saturating_sub(upper_c3).div_ceil(3);
                let min_dist = (max_len - min_len).max(min_edits_tri);
                let lev_ub = if q_len.saturating_mul(c_len) <= 250_000 {
                    1.0 - (min_dist as f64) / (max_len as f64)
                } else {
                    ngram_ub
                };
                let score_ub = 0.5 * ngram_ub + 0.5 * lev_ub;
                if score_ub + 1e-12 >= threshold {
                    recalled.push((score_ub, slot));
                }
            }

            recalled.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
            for (score_ub, slot) in recalled {
                let min_needed =
                    best.map_or(threshold, |(_, _, _, _, bs)| threshold.max(bs - 1e-9));
                if score_ub + 1e-12 < min_needed {
                    break;
                }
                eval_slot(slot, &mut best);
            }
        } else {
            for slot in 0..(self.entries.len() as u32) {
                eval_slot(slot, &mut best);
            }
        }

        best.map(|(slot, _, _, _, score)| {
            let e = &self.entries[slot as usize];
            TmMatch {
                source: e.source.to_string(),
                target: e.target.to_string(),
                score,
                exact: false,
                hit_count: e.hit_count,
            }
        })
    }

    #[cfg(test)]
    fn estimated_memory_bytes(&self) -> usize {
        use std::mem::size_of;
        let entries_vec = self.entries.capacity() * size_of::<TmCompactEntry>();
        let strings_bytes: usize = self
            .entries
            .iter()
            .map(|e| e.norm.len() + 16 + e.source.len() + e.target.len())
            .sum();
        let exact_bytes = self.exact_map.capacity() * (size_of::<Arc<str>>() + size_of::<u32>() + 8);
        let id_bytes = self.id_to_slot.capacity() * (size_of::<i64>() + size_of::<u32>() + 8);
        let csr_bytes = self.csr_keys.capacity() * size_of::<u64>()
            + self.csr_offsets.capacity() * size_of::<u32>()
            + self.csr_postings.capacity() * size_of::<u32>()
            + self.short_slots.capacity() * size_of::<u32>();
        let delta_bytes: usize = self
            .delta_postings
            .values()
            .map(|v| size_of::<u64>() + size_of::<Vec<u32>>() + v.capacity() * size_of::<u32>())
            .sum();
        entries_vec + strings_bytes + exact_bytes + id_bytes + csr_bytes + delta_bytes
    }
}

struct TmSyncDiff {
    upserted: Vec<(Option<i64>, String, String, String, i64)>,
    pruned: Vec<(i64, String, String)>,
}

// ---------------------------------------------------------------------------
// HistoryStore (Arc-backed shared handle for single-connection coherence)
// ---------------------------------------------------------------------------

struct HistoryStoreInner {
    conn: Mutex<DbConn>,
    cache_lru: Mutex<CacheLru>,
    tm_index: RwLock<HashMap<(String, String), PartitionTmIndex>>,
    tm_mutation_epoch: AtomicU64,
    max_history: usize,
    max_cache: usize,
    max_tm: AtomicUsize,
    last_tm_ns: AtomicI64,
    last_cache_ns: AtomicI64,
    tm_count: AtomicI64,
    cache_count: AtomicI64,
}

#[derive(Clone)]
pub struct HistoryStore {
    pub path: PathBuf,
    inner: Arc<HistoryStoreInner>,
}

impl HistoryStore {
    pub fn open(path: Option<&Path>) -> Result<Self, String> {
        Self::open_with_limits(path, MAX_HISTORY, MAX_CACHE)
    }

    pub fn open_with_limits(
        path: Option<&Path>,
        max_history: usize,
        max_cache: usize,
    ) -> Result<Self, String> {
        let path = path
            .map(PathBuf::from)
            .unwrap_or_else(|| app_data_dir().join("translations.sqlite3"));
        let conn = DbConn::open(&path)?;
        // Read-only per-connection RAM optimizations (0 database writes on warm open).
        conn.exec(
            "PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -8000;",
        )?;
        let _ = conn.exec("PRAGMA mmap_size = 67108864;");
        let journal_mode = {
            let stmt = conn.prepare("PRAGMA journal_mode;")?;
            if stmt.step()? {
                stmt.col_str(0)
            } else {
                String::new()
            }
        };
        if !journal_mode.eq_ignore_ascii_case("wal") {
            conn.exec("PRAGMA journal_mode=WAL;")?;
        }
        let user_version = {
            let stmt = conn.prepare("PRAGMA user_version;")?;
            if stmt.step()? {
                stmt.col_i64(0)
            } else {
                0
            }
        };
        if user_version < SCHEMA_VERSION {
            if user_version < 1 {
                conn.exec(
                    "CREATE TABLE IF NOT EXISTS history (
                        id INTEGER PRIMARY KEY,
                        created_at TEXT NOT NULL,
                        source TEXT NOT NULL,
                        source_spans TEXT NOT NULL,
                        result TEXT NOT NULL,
                        result_spans TEXT NOT NULL,
                        target TEXT NOT NULL,
                        model_label TEXT NOT NULL,
                        kind TEXT NOT NULL,
                        favourite INTEGER NOT NULL DEFAULT 0,
                        segments TEXT NOT NULL DEFAULT '[]',
                        mastered INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE TABLE IF NOT EXISTS cache (
                        key TEXT PRIMARY KEY,
                        result TEXT NOT NULL,
                        result_spans TEXT NOT NULL,
                        accessed INTEGER NOT NULL,
                        segments TEXT NOT NULL DEFAULT '[]'
                    );
                    CREATE INDEX IF NOT EXISTS cache_accessed ON cache(accessed);
                    CREATE TABLE IF NOT EXISTS vocab_cards (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        term TEXT NOT NULL,
                        normalized_term TEXT NOT NULL UNIQUE,
                        source_lang TEXT NOT NULL DEFAULT '',
                        target_lang TEXT NOT NULL DEFAULT 'zh',
                        phonetic TEXT NOT NULL DEFAULT '',
                        definition TEXT NOT NULL DEFAULT '',
                        card_payload TEXT NOT NULL DEFAULT '',
                        source_translation_id INTEGER,
                        ease_factor REAL NOT NULL DEFAULT 2.5,
                        interval_days INTEGER NOT NULL DEFAULT 0,
                        repetitions INTEGER NOT NULL DEFAULT 0,
                        lapses INTEGER NOT NULL DEFAULT 0,
                        due_at INTEGER NOT NULL DEFAULT 0,
                        last_reviewed_at INTEGER NOT NULL DEFAULT 0,
                        mastered INTEGER NOT NULL DEFAULT 0,
                        created_at INTEGER NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE INDEX IF NOT EXISTS idx_vocab_cards_due_at ON vocab_cards(due_at);
                    CREATE INDEX IF NOT EXISTS idx_vocab_cards_source_tx ON vocab_cards(source_translation_id);
                    CREATE TABLE IF NOT EXISTS translation_memory (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        normalized_source TEXT NOT NULL,
                        source_text TEXT NOT NULL,
                        target_lang TEXT NOT NULL,
                        target_text TEXT NOT NULL,
                        tone TEXT NOT NULL DEFAULT 'standard',
                        hit_count INTEGER NOT NULL DEFAULT 1,
                        updated_at INTEGER NOT NULL,
                        UNIQUE(normalized_source, target_lang, tone)
                    );
                    CREATE INDEX IF NOT EXISTS idx_tm_lang_tone_updated
                        ON translation_memory(target_lang, tone, updated_at DESC);",
                )?;
                for table in ["history", "cache"] {
                    let mut has_segments = false;
                    let mut has_mastered = false;
                    {
                        let stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
                        while stmt.step()? {
                            match stmt.col_str(1).as_str() {
                                "segments" => has_segments = true,
                                "mastered" => has_mastered = true,
                                _ => {}
                            }
                        }
                    }
                    if !has_segments {
                        conn.exec(&format!(
                            "ALTER TABLE {table} ADD COLUMN segments TEXT NOT NULL DEFAULT '[]'"
                        ))?;
                    }
                    if table == "history" && !has_mastered {
                        conn.exec(
                            "ALTER TABLE history ADD COLUMN mastered INTEGER NOT NULL DEFAULT 0",
                        )?;
                    }
                }
                conn.exec(
                    "CREATE INDEX IF NOT EXISTS idx_history_kind_mastered ON history(kind, mastered);
                     CREATE INDEX IF NOT EXISTS idx_history_kind_target_source ON history(kind, target, LOWER(TRIM(source)));
                     CREATE INDEX IF NOT EXISTS idx_history_trim ON history(id DESC) WHERE favourite = 0 AND kind NOT IN ('word', 'word_card');",
                )?;
                migrate_legacy_vocab_cards(&conn)?;
            }

            // Schema v2 performance indexes (eliminates TEMP B-TREE on tm_trim, tm_fuzzy, vocab All/Due/Learning).
            conn.exec(
                "CREATE INDEX IF NOT EXISTS idx_tm_updated_id
                    ON translation_memory(updated_at ASC, id ASC);
                 CREATE INDEX IF NOT EXISTS idx_tm_lang_tone_updated_id
                    ON translation_memory(target_lang, tone, updated_at DESC, id DESC);
                 CREATE INDEX IF NOT EXISTS idx_vocab_cards_due_id
                    ON vocab_cards(due_at ASC, id DESC);
                 CREATE INDEX IF NOT EXISTS idx_vocab_cards_mastered_due
                    ON vocab_cards(mastered, due_at ASC, id DESC);",
            )?;
            conn.exec(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        }
        Ok(Self {
            path,
            inner: Arc::new(HistoryStoreInner {
                conn: Mutex::new(conn),
                cache_lru: Mutex::new(CacheLru::new(max_cache, MAX_CACHE_LRU_BYTES)),
                tm_index: RwLock::new(HashMap::new()),
                tm_mutation_epoch: AtomicU64::new(0),
                max_history,
                max_cache,
                max_tm: AtomicUsize::new(MAX_TM_ENTRIES),
                last_tm_ns: AtomicI64::new(0),
                last_cache_ns: AtomicI64::new(0),
                tm_count: AtomicI64::new(-1),
                cache_count: AtomicI64::new(-1),
            }),
        })
    }

    /// Override the maximum number of retained Translation Memory entries (default: `MAX_TM_ENTRIES`).
    pub fn with_max_tm(self, max_tm: usize) -> Self {
        self.inner.max_tm.store(max_tm.max(1), Ordering::Release);
        self
    }

    fn next_tm_timestamp(&self) -> i64 {
        let now = now_ns();
        loop {
            let prev = self.inner.last_tm_ns.load(Ordering::Relaxed);
            let next = now.max(prev.saturating_add(1));
            if self
                .inner
                .last_tm_ns
                .compare_exchange(prev, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return next;
            }
        }
    }

    fn next_cache_timestamp(&self) -> i64 {
        let now = now_ns();
        loop {
            let prev = self.inner.last_cache_ns.load(Ordering::Relaxed);
            let next = now.max(prev.saturating_add(1));
            if self
                .inner
                .last_cache_ns
                .compare_exchange(prev, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return next;
            }
        }
    }

    fn ensure_tm_count_locked(&self, conn: &DbConn) -> i64 {
        let cur = self.inner.tm_count.load(Ordering::Acquire);
        if cur >= 0 {
            return cur;
        }
        let count = conn
            .prepare_cached("SELECT COUNT(*) FROM translation_memory")
            .ok()
            .and_then(|stmt| {
                if stmt.step().unwrap_or(false) {
                    Some(stmt.col_i64(0).max(0))
                } else {
                    None
                }
            })
            .unwrap_or(0);
        self.inner.tm_count.store(count, Ordering::Release);
        count
    }

    fn ensure_cache_count_locked(&self, conn: &DbConn) -> i64 {
        let cur = self.inner.cache_count.load(Ordering::Acquire);
        if cur >= 0 {
            return cur;
        }
        let count = conn
            .prepare_cached("SELECT COUNT(*) FROM cache")
            .ok()
            .and_then(|stmt| {
                if stmt.step().unwrap_or(false) {
                    Some(stmt.col_i64(0).max(0))
                } else {
                    None
                }
            })
            .unwrap_or(0);
        self.inner.cache_count.store(count, Ordering::Release);
        count
    }

    #[allow(clippy::too_many_arguments)]
    fn record_in_conn(
        &self,
        conn: &DbConn,
        created_at: &str,
        source: &RichText,
        src_spans: &str,
        result: &RichText,
        res_spans: &str,
        target: &str,
        model_label: &str,
        kind: &str,
        seg_json: &str,
    ) -> Result<Option<i64>, String> {
        let ins = conn.prepare_cached(
            "INSERT INTO history (created_at, source, source_spans, result, result_spans, target, model_label, kind, segments)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )?;
        ins.bind_text(1, created_at)?;
        ins.bind_text(2, &source.text)?;
        ins.bind_text(3, src_spans)?;
        ins.bind_text(4, &result.text)?;
        ins.bind_text(5, res_spans)?;
        ins.bind_text(6, target)?;
        ins.bind_text(7, model_label)?;
        ins.bind_text(8, kind)?;
        ins.bind_text(9, seg_json)?;
        ins.step()?;
        drop(ins);
        let id = conn.last_insert_rowid();

        // Never evict favourite rows or vocabulary cards (`word` / `word_card`), and
        // trim non-favourite, non-vocab history rows in a single indexed pass (`idx_history_trim`).
        let trim = conn.prepare_cached(
            "DELETE FROM history WHERE id IN (
                SELECT id FROM history
                WHERE favourite = 0 AND kind NOT IN ('word', 'word_card')
                ORDER BY id DESC
                LIMIT -1 OFFSET ?
            )",
        )?;
        trim.bind_i64(1, self.inner.max_history as i64)?;
        trim.step()?;
        drop(trim);

        let check = conn.prepare_cached("SELECT 1 FROM history WHERE id = ?")?;
        check.bind_i64(1, id)?;
        let retained = check.step()?;
        drop(check);

        // Automatically sync new word / word_card records into the dedicated SM-2 `vocab_cards` table.
        if retained && matches!(kind, "word" | "word_card") {
            let now = now_unix_secs();
            let _ = upsert_vocab_card_in_conn(
                conn,
                &VocabCardUpsert {
                    term: &source.text,
                    source_lang: "",
                    target_lang: target,
                    phonetic: "",
                    definition: "",
                    card_payload: &result.text,
                    source_translation_id: Some(id),
                },
                now,
            );
        }

        Ok(if retained { Some(id) } else { None })
    }

    #[allow(clippy::too_many_arguments)]
    fn cache_put_in_conn(
        &self,
        conn: &DbConn,
        key: &str,
        result_text: &str,
        spans: &str,
        seg_json: &str,
        pending_touches: &[(String, i64)],
        cur_cache_count: i64,
    ) -> Result<(Vec<String>, i64), String> {
        if !pending_touches.is_empty() {
            let upd_touch = conn.prepare_cached("UPDATE cache SET accessed = ? WHERE key = ?")?;
            for (tk, ts) in pending_touches {
                upd_touch.bind_i64(1, *ts)?;
                upd_touch.bind_text(2, tk)?;
                let _ = upd_touch.step();
                upd_touch.reset()?;
            }
        }

        let ts = self.next_cache_timestamp();
        let ins = conn.prepare_cached(
            "INSERT OR IGNORE INTO cache (key, result, result_spans, accessed, segments)
             VALUES (?, ?, ?, ?, ?)",
        )?;
        ins.bind_text(1, key)?;
        ins.bind_text(2, result_text)?;
        ins.bind_text(3, spans)?;
        ins.bind_i64(4, ts)?;
        ins.bind_text(5, seg_json)?;
        ins.step()?;
        drop(ins);
        let inserted = if conn.changes() > 0 {
            1i64
        } else {
            let upd = conn.prepare_cached(
                "UPDATE cache
                 SET result = ?, result_spans = ?, accessed = ?, segments = ?
                 WHERE key = ?",
            )?;
            upd.bind_text(1, result_text)?;
            upd.bind_text(2, spans)?;
            upd.bind_i64(3, ts)?;
            upd.bind_text(4, seg_json)?;
            upd.bind_text(5, key)?;
            upd.step()?;
            0i64
        };

        let next_count = cur_cache_count.saturating_add(inserted);
        let max_cache = self.inner.max_cache as i64;
        if next_count > max_cache {
            let excess = next_count - max_cache;
            let mut evicted = Vec::with_capacity(excess.max(0) as usize);
            let sel = conn.prepare_cached("SELECT key FROM cache ORDER BY accessed ASC LIMIT ?")?;
            sel.bind_i64(1, excess)?;
            while sel.step()? {
                evicted.push(sel.col_str(0));
            }
            drop(sel);

            let mut deleted = 0i64;
            if !evicted.is_empty() {
                let del = conn.prepare_cached("DELETE FROM cache WHERE key = ?")?;
                for ev_key in &evicted {
                    del.bind_text(1, ev_key)?;
                    del.step()?;
                    deleted += conn.changes();
                    del.reset()?;
                }
            }
            Ok((evicted, (next_count - deleted).max(0)))
        } else {
            Ok((Vec::new(), next_count))
        }
    }

    fn record_sentence_tm_in_conn(
        &self,
        conn: &DbConn,
        valid_pairs: &[(String, String, String)],
        lang: &str,
        tone_clean: &str,
        cur_tm_count: i64,
        track_sync_diff: bool,
    ) -> Result<(usize, i64, TmSyncDiff), String> {
        let ins = conn.prepare_cached(
            "INSERT OR IGNORE INTO translation_memory (
                normalized_source, source_text, target_lang, target_text, tone, hit_count, updated_at
             ) VALUES (?, ?, ?, ?, ?, 1, ?)",
        )?;
        let mut upd_opt: Option<CachedStmt<'_>> = None;
        let mut inserted_new = 0i64;
        let mut upserted = if track_sync_diff {
            Vec::with_capacity(valid_pairs.len())
        } else {
            Vec::new()
        };

        for (norm, src_text, tgt_text) in valid_pairs {
            let ts = self.next_tm_timestamp();
            ins.bind_text(1, norm)?;
            ins.bind_text(2, src_text)?;
            ins.bind_text(3, lang)?;
            ins.bind_text(4, tgt_text)?;
            ins.bind_text(5, tone_clean)?;
            ins.bind_i64(6, ts)?;
            ins.step()?;
            let changed = conn.changes();
            ins.reset()?;

            if changed > 0 {
                inserted_new += 1;
                let row_id = conn.last_insert_rowid();
                if track_sync_diff {
                    upserted.push((
                        Some(row_id),
                        norm.clone(),
                        src_text.clone(),
                        tgt_text.clone(),
                        ts,
                    ));
                }
            } else {
                if upd_opt.is_none() {
                    upd_opt = Some(conn.prepare_cached(
                        "UPDATE translation_memory
                         SET source_text = ?,
                             target_text = ?,
                             hit_count = hit_count + 1,
                             updated_at = ?
                         WHERE normalized_source = ? AND target_lang = ? AND tone = ?",
                    )?);
                }
                let upd = upd_opt.as_ref().unwrap();
                upd.bind_text(1, src_text)?;
                upd.bind_text(2, tgt_text)?;
                upd.bind_i64(3, ts)?;
                upd.bind_text(4, norm)?;
                upd.bind_text(5, lang)?;
                upd.bind_text(6, tone_clean)?;
                upd.step()?;
                upd.reset()?;
                if track_sync_diff {
                    upserted.push((
                        None,
                        norm.clone(),
                        src_text.clone(),
                        tgt_text.clone(),
                        ts,
                    ));
                }
            }
        }
        drop(ins);
        drop(upd_opt);

        let next_count = cur_tm_count.saturating_add(inserted_new);
        let max_tm = self.inner.max_tm.load(Ordering::Acquire) as i64;
        let mut pruned = Vec::new();
        let final_count = if next_count > max_tm {
            let excess = next_count - max_tm;
            if track_sync_diff {
                let sel = conn.prepare_cached(
                    "SELECT id, target_lang, tone FROM translation_memory
                     ORDER BY updated_at ASC, id ASC
                     LIMIT ?",
                )?;
                sel.bind_i64(1, excess)?;
                while sel.step()? {
                    pruned.push((sel.col_i64(0), sel.col_str(1), sel.col_str(2)));
                }
                drop(sel);
                let mut deleted = 0i64;
                if !pruned.is_empty() {
                    let del = conn.prepare_cached("DELETE FROM translation_memory WHERE id = ?")?;
                    for (pid, _, _) in &pruned {
                        del.bind_i64(1, *pid)?;
                        del.step()?;
                        deleted += conn.changes();
                        del.reset()?;
                    }
                }
                (next_count - deleted).max(0)
            } else {
                let trim = conn.prepare_cached(
                    "DELETE FROM translation_memory WHERE id IN (
                        SELECT id FROM translation_memory
                        ORDER BY updated_at ASC, id ASC
                        LIMIT ?
                    )",
                )?;
                trim.bind_i64(1, excess)?;
                trim.step()?;
                (next_count - conn.changes()).max(0)
            }
        } else {
            next_count
        };
        Ok((
            valid_pairs.len(),
            final_count,
            TmSyncDiff { upserted, pruned },
        ))
    }

    fn apply_tm_write_through(&self, lang: &str, tone_clean: &str, diff: TmSyncDiff) {
        self.inner.tm_mutation_epoch.fetch_add(1, Ordering::Release);
        let mut idx_map = self
            .inner
            .tm_index
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if idx_map.is_empty() {
            return;
        }
        if let Some(part) = idx_map.get_mut(&(lang.to_string(), tone_clean.to_string())) {
            for (row_id_opt, norm, src, tgt, ts) in diff.upserted {
                part.upsert_entry(row_id_opt, &norm, &src, &tgt, ts);
            }
        }
        for (pid, p_lang, p_tone) in diff.pruned {
            if let Some(part) = idx_map.get_mut(&(p_lang, p_tone)) {
                part.remove_by_id(pid);
            }
        }
    }

    /// Commit exact cache entry, sentence-level TM pairs, and history record inside a
    /// SINGLE WAL transaction (reducing 3 WAL commits per translation to 1).
    pub fn commit_translation_result(
        &self,
        commit: &TranslationCommit<'_>,
    ) -> Result<TranslationCommitOutcome, String> {
        let do_cache = commit.cache_key.is_some()
            && !commit.result.text.trim().is_empty()
            && commit.result.char_len() <= MAX_TEXT;
        let do_history = commit.save_history
            && !commit.source.text.trim().is_empty()
            && !commit.result.text.trim().is_empty()
            && commit.source.char_len().max(commit.result.char_len()) <= MAX_TEXT;
        let tm_prepared = if commit.record_tm {
            prepare_tm_pairs(&commit.source.text, &commit.result.text, commit.target, commit.tone)
        } else {
            None
        };

        if !do_cache && !do_history && tm_prepared.is_none() {
            return Ok(TranslationCommitOutcome::default());
        }

        // Pre-serialize JSON outside the SQLite mutex.
        let res_spans = if do_cache || do_history {
            commit.result.spans_to_json()
        } else {
            String::new()
        };
        let seg_json = if do_cache || do_history {
            segments_to_json(commit.segments)
        } else {
            String::new()
        };
        let (created_at, src_spans) = if do_history {
            (utc_iso8601_now(), commit.source.spans_to_json())
        } else {
            (String::new(), String::new())
        };

        let conn = self.inner.conn.lock().unwrap();
        let pending_touches = if do_cache {
            self.inner
                .cache_lru
                .lock()
                .unwrap()
                .take_pending_touches()
        } else {
            Vec::new()
        };
        let cur_cache_count = if do_cache {
            self.ensure_cache_count_locked(&conn)
        } else {
            0
        };
        let cur_tm_count = if tm_prepared.is_some() {
            self.ensure_tm_count_locked(&conn)
        } else {
            0
        };

        let has_loaded_tm_partitions = tm_prepared.is_some()
            && !self
                .inner
                .tm_index
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty();

        let tx_res = conn.in_transaction(|| {
            let cache_outcome = if let Some(ckey) = commit.cache_key.filter(|_| do_cache) {
                Some(self.cache_put_in_conn(
                    &conn,
                    ckey,
                    &commit.result.text,
                    &res_spans,
                    &seg_json,
                    &pending_touches,
                    cur_cache_count,
                )?)
            } else {
                None
            };

            let tm_outcome = if let Some(ref tm) = tm_prepared {
                Some(self.record_sentence_tm_in_conn(
                    &conn,
                    &tm.pairs,
                    tm.lang,
                    tm.tone,
                    cur_tm_count,
                    has_loaded_tm_partitions,
                )?)
            } else {
                None
            };

            let record_id = if do_history {
                self.record_in_conn(
                    &conn,
                    &created_at,
                    commit.source,
                    &src_spans,
                    commit.result,
                    &res_spans,
                    commit.target,
                    commit.model_label,
                    commit.kind,
                    &seg_json,
                )?
            } else {
                None
            };

            Ok((cache_outcome, tm_outcome, record_id))
        });

        match tx_res {
            Ok((cache_outcome, tm_outcome, record_id)) => {
                if let Some((evicted, new_cache_count)) = cache_outcome {
                    self.inner
                        .cache_count
                        .store(new_cache_count, Ordering::Release);
                    let mut lru = self.inner.cache_lru.lock().unwrap();
                    for ev_key in &evicted {
                        lru.remove(ev_key);
                    }
                    if let Some(ckey) = commit.cache_key {
                        lru.put(
                            ckey.to_string(),
                            commit.result.clone(),
                            commit.segments.to_vec(),
                            None,
                        );
                    }
                }
                let tm_stored = if let Some((stored, new_tm_count, tm_diff)) = tm_outcome {
                    self.inner.tm_count.store(new_tm_count, Ordering::Release);
                    if let Some(ref tm) = tm_prepared {
                        self.apply_tm_write_through(tm.lang, tm.tone, tm_diff);
                    }
                    stored
                } else {
                    0
                };
                Ok(TranslationCommitOutcome {
                    record_id,
                    tm_stored,
                })
            }
            Err(e) => {
                if !pending_touches.is_empty() {
                    self.inner
                        .cache_lru
                        .lock()
                        .unwrap()
                        .restore_pending_touches(pending_touches);
                }
                Err(e)
            }
        }
    }

    pub fn record(
        &self,
        source: &RichText,
        result: &RichText,
        target: &str,
        model_label: &str,
        kind: &str,
        segments: &[(RichText, RichText)],
    ) -> Result<Option<i64>, String> {
        if source.text.trim().is_empty() || result.text.trim().is_empty() {
            return Ok(None);
        }
        if source.char_len().max(result.char_len()) > MAX_TEXT {
            return Ok(None);
        }
        let created_at = utc_iso8601_now();
        let src_spans = source.spans_to_json();
        let res_spans = result.spans_to_json();
        let seg_json = segments_to_json(segments);

        let conn = self.inner.conn.lock().unwrap();
        conn.in_transaction(|| {
            self.record_in_conn(
                &conn,
                &created_at,
                source,
                &src_spans,
                result,
                &res_spans,
                target,
                model_label,
                kind,
                &seg_json,
            )
        })
    }

    fn search_internal(
        &self,
        query: &str,
        favourites: bool,
        kind: Option<&str>,
        limit: usize,
        include_segments: bool,
    ) -> Result<Vec<HistoryRecord>, String> {
        let q: String = query.trim().chars().take(1000).collect();
        let kind_str = kind.unwrap_or("");
        let capped = limit.clamp(1, self.inner.max_history.max(MAX_HISTORY)) as i64;

        let cols = if include_segments {
            "id, created_at, source, source_spans, result, result_spans, target, model_label, kind, favourite, segments"
        } else {
            "id, created_at, source, source_spans, result, result_spans, target, model_label, kind, favourite"
        };

        let mut conds: Vec<&'static str> = Vec::with_capacity(3);
        if favourites {
            conds.push("favourite = 1");
        }
        if !kind_str.is_empty() {
            conds.push("kind = ?");
        }
        let pattern = if !q.is_empty() {
            conds.push(
                "(source LIKE ? ESCAPE '\\' OR result LIKE ? ESCAPE '\\' OR model_label LIKE ? ESCAPE '\\')",
            );
            let escaped = q
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            Some(format!("%{escaped}%"))
        } else {
            None
        };

        let sql = if conds.is_empty() {
            format!("SELECT {cols} FROM history ORDER BY id DESC LIMIT ?")
        } else {
            format!(
                "SELECT {cols} FROM history WHERE {} ORDER BY id DESC LIMIT ?",
                conds.join(" AND ")
            )
        };

        let conn = self.inner.conn.lock().unwrap();
        let stmt = conn.prepare_cached_dynamic(sql)?;
        let mut idx = 1;
        if !kind_str.is_empty() {
            stmt.bind_text(idx, kind_str)?;
            idx += 1;
        }
        if let Some(ref pat) = pattern {
            stmt.bind_text(idx, pat)?;
            idx += 1;
            stmt.bind_text(idx, pat)?;
            idx += 1;
            stmt.bind_text(idx, pat)?;
            idx += 1;
        }
        stmt.bind_i64(idx, capped)?;

        let mut records = Vec::new();
        while stmt.step()? {
            if let Ok(rec) = row_to_record(&stmt, include_segments) {
                records.push(rec);
            }
        }
        Ok(records)
    }

    pub fn search(
        &self,
        query: &str,
        favourites: bool,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HistoryRecord>, String> {
        self.search_internal(query, favourites, kind, limit, true)
    }

    /// Lightweight list projection of [`Self::search`] that omits the `segments` column
    /// (avoiding reading/deserializing up to 400 KB of aligned-segment JSON per row).
    pub fn search_summaries(
        &self,
        query: &str,
        favourites: bool,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HistoryRecord>, String> {
        self.search_internal(query, favourites, kind, limit, false)
    }

    pub fn get(&self, id: i64) -> Result<Option<HistoryRecord>, String> {
        let conn = self.inner.conn.lock().unwrap();
        let stmt = conn.prepare_cached(
            "SELECT id, created_at, source, source_spans, result, result_spans, target, model_label, kind, favourite, segments
             FROM history WHERE id = ?",
        )?;
        stmt.bind_i64(1, id)?;
        if stmt.step()? {
            Ok(row_to_record(&stmt, true).ok())
        } else {
            Ok(None)
        }
    }

    /// Lightweight single-column check for whether a history record is favourited
    /// (reads 1 integer instead of deserializing `source`/`result`/`segments`).
    pub fn is_favourite(&self, id: i64) -> Result<bool, String> {
        let conn = self.inner.conn.lock().unwrap();
        let stmt = conn.prepare_cached("SELECT favourite FROM history WHERE id = ?")?;
        stmt.bind_i64(1, id)?;
        if stmt.step()? {
            Ok(stmt.col_i64(0) != 0)
        } else {
            Ok(false)
        }
    }

    pub fn set_favourite(&self, id: i64, enabled: bool) -> Result<(), String> {
        let conn = self.inner.conn.lock().unwrap();
        let stmt = conn.prepare_cached("UPDATE history SET favourite = ? WHERE id = ?")?;
        stmt.bind_i64(1, if enabled { 1 } else { 0 })?;
        stmt.bind_i64(2, id)?;
        stmt.step()?;
        drop(stmt);

        if enabled {
            let sel = conn.prepare_cached(
                "SELECT source, result, target FROM history
                 WHERE id = ?
                   AND LENGTH(TRIM(source)) > 0
                   AND LENGTH(TRIM(source)) <= 80
                   AND INSTR(TRIM(source), CHAR(10)) = 0",
            )?;
            sel.bind_i64(1, id)?;
            if sel.step()? {
                let src = sel.col_str(0);
                let res = sel.col_str(1);
                let tgt = sel.col_str(2);
                drop(sel);
                let now = now_unix_secs();
                let term = src.trim();
                let norm = normalize_vocab_term(term);
                if !norm.is_empty() {
                    let (phonetic, definition) = extract_vocab_fields(term, &res);
                    let tgt_lang = if tgt.trim().is_empty() { "zh" } else { tgt.trim() };
                    let ins = conn.prepare_cached(
                        "INSERT OR IGNORE INTO vocab_cards (
                            term, normalized_term, source_lang, target_lang,
                            phonetic, definition, card_payload, source_translation_id,
                            ease_factor, interval_days, repetitions, lapses,
                            due_at, last_reviewed_at, mastered, created_at, updated_at
                         ) VALUES (?, ?, '', ?, ?, ?, ?, ?, 2.5, 0, 0, 0, 0, 0, 0, ?, ?)",
                    )?;
                    ins.bind_text(1, term)?;
                    ins.bind_text(2, &norm)?;
                    ins.bind_text(3, tgt_lang)?;
                    ins.bind_text(4, &phonetic)?;
                    ins.bind_text(5, &definition)?;
                    ins.bind_text(6, &res)?;
                    ins.bind_opt_i64(7, Some(id))?;
                    ins.bind_i64(8, now)?;
                    ins.bind_i64(9, now)?;
                    let _ = ins.step();
                }
            }
        }
        Ok(())
    }

    pub fn delete(&self, id: i64) -> Result<(), String> {
        let conn = self.inner.conn.lock().unwrap();
        let stmt = conn.prepare_cached("DELETE FROM history WHERE id = ?")?;
        stmt.bind_i64(1, id)?;
        stmt.step()?;
        Ok(())
    }

    pub fn clear(&self) -> Result<(), String> {
        let conn = self.inner.conn.lock().unwrap();
        conn.exec("DELETE FROM history")
    }

    /// Look up the latest cached Word Card in SQLite (case-insensitive on trimmed term + target)
    /// for 0ms instant Word Card display. Returns `(record_id, raw_definition, favourite)`.
    pub fn find_cached_word_card(
        &self,
        word: &str,
        target: &str,
    ) -> Result<Option<(i64, String, bool)>, String> {
        let clean = word.trim();
        if clean.is_empty() {
            return Ok(None);
        }
        let conn = self.inner.conn.lock().unwrap();
        let stmt = conn.prepare_cached(
            "SELECT id, result, favourite
             FROM history
             WHERE kind IN ('word', 'word_card')
               AND LOWER(TRIM(source)) = LOWER(TRIM(?))
               AND target = ?
             ORDER BY id DESC
             LIMIT 1",
        )?;
        stmt.bind_text(1, clean)?;
        stmt.bind_text(2, target)?;
        if stmt.step()? {
            let id = stmt.col_i64(0);
            let result = stmt.col_str(1);
            let fav = stmt.col_i64(2) != 0;
            if !result.trim().is_empty() {
                return Ok(Some((id, result, fav)));
            }
        }
        Ok(None)
    }

    /// Update an existing history record's stored result (e.g. after appending on-demand
    /// Word Card deep analysis).
    pub fn update_record_result(&self, id: i64, result: &RichText) -> Result<(), String> {
        if result.text.trim().is_empty() || result.char_len() > MAX_TEXT {
            return Ok(());
        }
        let spans = result.spans_to_json();
        let conn = self.inner.conn.lock().unwrap();
        let stmt =
            conn.prepare_cached("UPDATE history SET result = ?, result_spans = ? WHERE id = ?")?;
        stmt.bind_text(1, &result.text)?;
        stmt.bind_text(2, &spans)?;
        stmt.bind_i64(3, id)?;
        stmt.step()?;
        drop(stmt);

        // Keep any linked `vocab_cards` row updated with deep-analysis payload.
        let sel =
            conn.prepare_cached("SELECT term FROM vocab_cards WHERE source_translation_id = ?")?;
        sel.bind_i64(1, id)?;
        if sel.step()? {
            let term = sel.col_str(0);
            drop(sel);
            let (phonetic, definition) = extract_vocab_fields(&term, &result.text);
            let now = now_unix_secs();
            let upd = conn.prepare_cached(
                "UPDATE vocab_cards
                 SET phonetic = CASE WHEN ? != '' THEN ? ELSE phonetic END,
                     definition = ?,
                     card_payload = ?,
                     updated_at = ?
                 WHERE source_translation_id = ?",
            )?;
            upd.bind_text(1, &phonetic)?;
            upd.bind_text(2, &phonetic)?;
            upd.bind_text(3, &definition)?;
            upd.bind_text(4, &result.text)?;
            upd.bind_i64(5, now)?;
            upd.bind_i64(6, id)?;
            let _ = upd.step();
        }
        Ok(())
    }

    /// Fetch both cached rich result and aligned segments with an in-memory LRU fast path
    /// (<= `max_cache` entries & <= 4 MB bytes) and zero read-path SQLite writes.
    #[allow(clippy::type_complexity)]
    pub fn cache_get_full(
        &self,
        key: &str,
    ) -> Result<Option<(RichText, Vec<(RichText, RichText)>)>, String> {
        {
            let mut lru = self.inner.cache_lru.lock().unwrap();
            if let Some(hit) = lru.get(key, self.next_cache_timestamp()) {
                return Ok(Some(hit));
            }
        }

        let conn = self.inner.conn.lock().unwrap();
        let stmt = conn
            .prepare_cached("SELECT result, result_spans, segments FROM cache WHERE key = ?")?;
        stmt.bind_text(1, key)?;
        if !stmt.step()? {
            return Ok(None);
        }
        let text = stmt.col_str(0);
        let spans = stmt.col_str(1);
        let segs_raw = stmt.col_str(2);
        drop(stmt);

        match RichText::from_db(text, &spans, MAX_TEXT) {
            Ok(rich) => {
                let segs = segments_from_json(&segs_raw);
                // Backfill in-memory LRU without writing `UPDATE cache SET accessed` to SQLite!
                self.inner.cache_lru.lock().unwrap().put(
                    key.to_string(),
                    rich.clone(),
                    segs.clone(),
                    Some(self.next_cache_timestamp()),
                );
                Ok(Some((rich, segs)))
            }
            Err(_) => {
                let del = conn.prepare_cached("DELETE FROM cache WHERE key = ?")?;
                del.bind_text(1, key)?;
                if del.step().is_ok() {
                    let deleted = conn.changes();
                    if deleted > 0 {
                        let cur = self.inner.cache_count.load(Ordering::Acquire);
                        if cur > 0 {
                            self.inner
                                .cache_count
                                .store((cur - deleted).max(0), Ordering::Release);
                        }
                    }
                }
                self.inner.cache_lru.lock().unwrap().remove(key);
                Ok(None)
            }
        }
    }

    pub fn cache_put(
        &self,
        key: &str,
        result: &RichText,
        segments: &[(RichText, RichText)],
    ) -> Result<(), String> {
        if result.text.trim().is_empty() || result.char_len() > MAX_TEXT {
            return Ok(());
        }
        let spans = result.spans_to_json();
        let seg_json = segments_to_json(segments);
        let conn = self.inner.conn.lock().unwrap();
        let pending_touches = self
            .inner
            .cache_lru
            .lock()
            .unwrap()
            .take_pending_touches();
        let cur_cache_count = self.ensure_cache_count_locked(&conn);
        let tx_res = conn.in_transaction(|| {
            self.cache_put_in_conn(
                &conn,
                key,
                &result.text,
                &spans,
                &seg_json,
                &pending_touches,
                cur_cache_count,
            )
        });
        match tx_res {
            Ok((evicted, new_count)) => {
                self.inner.cache_count.store(new_count, Ordering::Release);
                let mut lru = self.inner.cache_lru.lock().unwrap();
                for ev_key in &evicted {
                    lru.remove(ev_key);
                }
                lru.put(key.to_string(), result.clone(), segments.to_vec(), None);
                Ok(())
            }
            Err(e) => {
                if !pending_touches.is_empty() {
                    self.inner
                        .cache_lru
                        .lock()
                        .unwrap()
                        .restore_pending_touches(pending_touches);
                }
                Err(e)
            }
        }
    }

    pub fn clear_cache(&self) -> Result<(), String> {
        let conn = self.inner.conn.lock().unwrap();
        conn.exec("DELETE FROM cache")?;
        self.inner.cache_count.store(0, Ordering::Release);
        self.inner.cache_lru.lock().unwrap().clear();
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Dedicated SM-2 `vocab_cards` API
    // -----------------------------------------------------------------------

    /// Insert or update a vocabulary card in the dedicated `vocab_cards` table.
    /// Existing SM-2 scheduling state (`ease_factor`, `interval_days`, `repetitions`,
    /// `lapses`, `due_at`, `last_reviewed_at`, `mastered`) is preserved on upsert.
    pub fn upsert_vocab_card(
        &self,
        input: &VocabCardUpsert<'_>,
        now_unix: i64,
    ) -> Result<SrsVocabCard, String> {
        let conn = self.inner.conn.lock().unwrap();
        conn.in_transaction(|| upsert_vocab_card_in_conn(&conn, input, now_unix))
    }

    /// Fetch a single SM-2 vocabulary card by its primary key.
    pub fn get_vocab_card(&self, card_id: i64) -> Result<Option<SrsVocabCard>, String> {
        let conn = self.inner.conn.lock().unwrap();
        let stmt = conn.prepare_cached(
            "SELECT id, term, normalized_term, source_lang, target_lang, phonetic,
                    definition, card_payload, source_translation_id,
                    ease_factor, interval_days, repetitions, lapses,
                    due_at, last_reviewed_at, mastered, created_at, updated_at
             FROM vocab_cards
             WHERE id = ?",
        )?;
        stmt.bind_i64(1, card_id)?;
        if stmt.step()? {
            Ok(Some(row_to_srs_vocab_card(&stmt)))
        } else {
            Ok(None)
        }
    }

    /// Query SM-2 vocabulary cards from `vocab_cards` with filter, substring search,
    /// current UTC timestamp (for `VocabFilter::Due`), and result limit.
    pub fn list_srs_vocab_cards(
        &self,
        filter: VocabFilter,
        search: &str,
        now_unix: i64,
        limit: usize,
    ) -> Result<Vec<SrsVocabCard>, String> {
        let q: String = search.trim().chars().take(500).collect();
        let has_search = !q.is_empty();
        let escaped = q
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        let capped = limit.clamp(1, 10_000) as i64;

        let conn = self.inner.conn.lock().unwrap();
        // `due_at` is NOT NULL, so `due_at ASC, id DESC` is mathematically identical to
        // `CASE WHEN due_at <= ? THEN 0 ELSE 1 END ASC, due_at ASC, id DESC` while
        // hitting `idx_vocab_cards_due_id` directly with zero TEMP B-TREE sort.
        let (where_filter, order_by) = match filter {
            VocabFilter::Due => (Some("due_at <= ?"), "due_at ASC, id DESC"),
            VocabFilter::Learning => (Some("mastered = 0"), "due_at ASC, id DESC"),
            VocabFilter::Mastered => (Some("mastered != 0"), "updated_at DESC, id DESC"),
            VocabFilter::All => (None, "due_at ASC, id DESC"),
        };

        let search_pred = "(term LIKE ? ESCAPE '\\' OR normalized_term LIKE ? ESCAPE '\\' \
              OR phonetic LIKE ? ESCAPE '\\' OR definition LIKE ? ESCAPE '\\' \
              OR card_payload LIKE ? ESCAPE '\\')";
        let where_clause = match (where_filter, has_search) {
            (Some(wf), true) => format!(" WHERE {wf} AND {search_pred}"),
            (Some(wf), false) => format!(" WHERE {wf}"),
            (None, true) => format!(" WHERE {search_pred}"),
            (None, false) => String::new(),
        };
        let sql = format!(
            "SELECT id, term, normalized_term, source_lang, target_lang, phonetic,
                    definition, card_payload, source_translation_id,
                    ease_factor, interval_days, repetitions, lapses,
                    due_at, last_reviewed_at, mastered, created_at, updated_at
             FROM vocab_cards{where_clause}
             ORDER BY {order_by}
             LIMIT ?"
        );

        let stmt = conn.prepare_cached_dynamic(sql)?;
        let mut idx = 1;
        if filter == VocabFilter::Due {
            stmt.bind_i64(idx, now_unix)?;
            idx += 1;
        }
        if has_search {
            for _ in 0..5 {
                stmt.bind_text(idx, &pattern)?;
                idx += 1;
            }
        }
        stmt.bind_i64(idx, capped)?;

        let mut cards = Vec::new();
        while stmt.step()? {
            cards.push(row_to_srs_vocab_card(&stmt));
        }
        Ok(cards)
    }

    /// Return aggregate SM-2 deck counters (`total`, `due_now`, `learning`, `mastered`) at `now_unix`.
    pub fn vocab_srs_stats(&self, now_unix: i64) -> VocabSrsStats {
        let conn = self.inner.conn.lock().unwrap();
        let Ok(stmt) = conn.prepare_cached(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN due_at <= ? THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN mastered = 0 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN mastered != 0 THEN 1 ELSE 0 END), 0)
             FROM vocab_cards",
        ) else {
            return VocabSrsStats::default();
        };
        if stmt.bind_i64(1, now_unix).is_err() {
            return VocabSrsStats::default();
        }
        if stmt.step().unwrap_or(false) {
            VocabSrsStats {
                total: stmt.col_i64(0).max(0) as usize,
                due_now: stmt.col_i64(1).max(0) as usize,
                learning: stmt.col_i64(2).max(0) as usize,
                mastered: stmt.col_i64(3).max(0) as usize,
            }
        } else {
            VocabSrsStats::default()
        }
    }

    /// Apply an SM-2 review rating (`Again`/`Hard`/`Good`/`Easy`) to `card_id` at `now_unix`,
    /// persist the new schedule, sync `mastered = interval_days >= 21`, and mirror `mastered`
    /// to the linked legacy `history` record when `source_translation_id` is set.
    pub fn record_vocab_review(
        &self,
        card_id: i64,
        grade: ReviewGrade,
        now_unix: i64,
    ) -> Result<SrsVocabCard, String> {
        let conn = self.inner.conn.lock().unwrap();
        conn.in_transaction(|| {
            let sel = conn.prepare_cached(
                "SELECT id, term, normalized_term, source_lang, target_lang, phonetic,
                        definition, card_payload, source_translation_id,
                        ease_factor, interval_days, repetitions, lapses,
                        due_at, last_reviewed_at, mastered, created_at, updated_at
                 FROM vocab_cards
                 WHERE id = ?",
            )?;
            sel.bind_i64(1, card_id)?;
            let mut card = if sel.step()? {
                row_to_srs_vocab_card(&sel)
            } else {
                return Err("未找到对应的生词卡。".into());
            };
            drop(sel);

            let next_srs = apply_sm2(&card.srs, grade, now_unix);
            let next_mastered = is_mastered(&next_srs);

            let upd = conn.prepare_cached(
                "UPDATE vocab_cards
                 SET ease_factor = ?,
                     interval_days = ?,
                     repetitions = ?,
                     lapses = ?,
                     due_at = ?,
                     last_reviewed_at = ?,
                     mastered = ?,
                     updated_at = ?
                 WHERE id = ?",
            )?;
            upd.bind_f64(1, next_srs.ease_factor)?;
            upd.bind_i64(2, i64::from(next_srs.interval_days))?;
            upd.bind_i64(3, i64::from(next_srs.repetitions))?;
            upd.bind_i64(4, i64::from(next_srs.lapses))?;
            upd.bind_i64(5, next_srs.due_at)?;
            upd.bind_i64(6, next_srs.last_reviewed_at)?;
            upd.bind_i64(7, if next_mastered { 1 } else { 0 })?;
            upd.bind_i64(8, now_unix)?;
            upd.bind_i64(9, card_id)?;
            upd.step()?;
            drop(upd);

            if let Some(tx_id) = card.source_translation_id {
                let sync = conn.prepare_cached("UPDATE history SET mastered = ? WHERE id = ?")?;
                sync.bind_i64(1, if next_mastered { 1 } else { 0 })?;
                sync.bind_i64(2, tx_id)?;
                sync.step()?;
            }

            card.srs = next_srs;
            card.mastered = next_mastered;
            card.updated_at = now_unix;
            Ok(card)
        })
    }

    /// Delete a vocabulary card from `vocab_cards` by id.
    pub fn delete_vocab_card(&self, card_id: i64) -> Result<(), String> {
        let conn = self.inner.conn.lock().unwrap();
        let stmt = conn.prepare_cached("DELETE FROM vocab_cards WHERE id = ?")?;
        stmt.bind_i64(1, card_id)?;
        stmt.step()?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Sentence-Level Translation Memory (`translation_memory`)
    // -----------------------------------------------------------------------

    /// Record sentence-level Translation Memory pairs for `(source, target, target_lang, tone)`.
    /// Splits aligned sentences when source and target sentence counts match, and also stores
    /// whole segments for short 1-3 sentence inputs. Prunes oldest entries beyond `max_tm`.
    pub fn record_sentence_tm(
        &self,
        source: &str,
        target: &str,
        target_lang: &str,
        tone: &str,
    ) -> Result<usize, String> {
        let Some(tm) = prepare_tm_pairs(source, target, target_lang, tone) else {
            return Ok(0);
        };

        let conn = self.inner.conn.lock().unwrap();
        let cur_tm_count = self.ensure_tm_count_locked(&conn);
        let track_diff = !self
            .inner
            .tm_index
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();
        let (stored, final_count, tm_diff) = conn.in_transaction(|| {
            self.record_sentence_tm_in_conn(
                &conn,
                &tm.pairs,
                tm.lang,
                tm.tone,
                cur_tm_count,
                track_diff,
            )
        })?;
        self.inner.tm_count.store(final_count, Ordering::Release);
        self.apply_tm_write_through(tm.lang, tm.tone, tm_diff);
        Ok(stored)
    }

    fn query_partition_tm(
        part: &PartitionTmIndex,
        trimmed: &str,
        sentences: Vec<String>,
        lang: &str,
        min_fuzzy: f64,
    ) -> Vec<(String, TmMatch)> {
        part.touch();
        let mut slots: Vec<(String, String, Option<TmMatch>)> =
            Vec::with_capacity(sentences.len());
        let mut any_miss = false;
        for sent in sentences {
            let norm = normalize_for_tm(&sent);
            let exact = if norm.is_empty() {
                None
            } else {
                part.lookup_exact(&norm, lang)
            };
            if exact.is_none() {
                any_miss = true;
            }
            slots.push((sent, norm, exact));
        }

        if any_miss && slots.len() >= 2 && slots.len() <= 3 {
            let whole_norm = normalize_for_tm(trimmed);
            if !whole_norm.is_empty() {
                if let Some(whole_hit) = part.lookup_exact(&whole_norm, lang) {
                    return vec![(trimmed.to_string(), whole_hit)];
                }
            }
        }

        let threshold = min_fuzzy.clamp(0.0, 1.0);
        if any_miss && threshold < 1.0 {
            for (_, norm, hit) in &mut slots {
                if hit.is_none() && !norm.is_empty() {
                    *hit = part.lookup_fuzzy(norm, threshold, lang);
                }
            }
        }

        slots
            .into_iter()
            .filter_map(|(sent, _, m)| m.map(|tm| (sent, tm)))
            .collect()
    }

    fn load_tm_partition_rows(&self, lang: &str, tone_clean: &str) -> (u64, Vec<RawTmRow>) {
        let conn = self.inner.conn.lock().unwrap();
        let epoch = self.inner.tm_mutation_epoch.load(Ordering::Acquire);
        let mut rows = Vec::new();
        if let Ok(stmt) = conn.prepare_cached(
            "SELECT id, normalized_source, source_text, target_text, hit_count, updated_at
             FROM translation_memory
             WHERE target_lang = ? AND tone = ?
             ORDER BY updated_at ASC, id ASC",
        ) {
            if stmt.bind_text(1, lang).is_ok() && stmt.bind_text(2, tone_clean).is_ok() {
                while stmt.step().unwrap_or(false) {
                    rows.push(RawTmRow {
                        id: stmt.col_i64(0),
                        norm: stmt.col_str(1),
                        source: stmt.col_str(2),
                        target: stmt.col_str(3),
                        hit_count: stmt.col_i64(4).max(1) as u32,
                        updated_at: stmt.col_i64(5),
                    });
                }
            }
        }
        (epoch, rows)
    }

    /// Look up sentence-level Translation Memory matches for `text` in `(target_lang, tone)`
    /// via the lazy-loaded in-memory CSR [`PartitionTmIndex`] (0 SQLite locks held on hot path,
    /// 100% recall across all `MAX_TM_ENTRIES = 10,000` entries).
    pub fn lookup_sentence_tm(
        &self,
        text: &str,
        target_lang: &str,
        tone: &str,
        min_fuzzy: f64,
    ) -> Vec<(String, TmMatch)> {
        let trimmed = text.trim();
        let lang = target_lang.trim();
        if trimmed.is_empty() || lang.is_empty() {
            return Vec::new();
        }
        let tone_clean = if tone.trim().is_empty() {
            "standard"
        } else {
            tone.trim()
        };
        let sentences = split_sentences(trimmed);
        if sentences.is_empty() {
            return Vec::new();
        }

        let key = (lang.to_string(), tone_clean.to_string());

        // 1. Hot path: concurrent read lock on `tm_index` (ZERO SQLite `Mutex<DbConn>` lock held!)
        {
            let map = self
                .inner
                .tm_index
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(part) = map.get(&key) {
                return Self::query_partition_tm(part, trimmed, sentences, lang, min_fuzzy);
            }
        }

        // 2. Cold partition lazy load: fetch partition rows once, build compact CSR outside DB lock,
        //    and cache with idle-partition LRU eviction.
        let (epoch_loaded, rows) = self.load_tm_partition_rows(lang, tone_clean);
        let built = PartitionTmIndex::from_rows(rows);

        {
            let mut map = self
                .inner
                .tm_index
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&key) {
                return Self::query_partition_tm(existing, trimmed, sentences, lang, min_fuzzy);
            }
            if self.inner.tm_mutation_epoch.load(Ordering::Acquire) != epoch_loaded {
                // A concurrent TM write raced while building CSR outside the lock:
                // evaluate on the snapshot or reload cleanly on next call without caching stale state.
                drop(map);
                let (_, fresh_rows) = self.load_tm_partition_rows(lang, tone_clean);
                let fresh = PartitionTmIndex::from_rows(fresh_rows);
                return Self::query_partition_tm(&fresh, trimmed, sentences, lang, min_fuzzy);
            }
            while map.len() >= MAX_LOADED_TM_PARTITIONS {
                let evict_key = map
                    .iter()
                    .min_by_key(|(_, p)| p.last_used_seq.load(Ordering::Relaxed))
                    .map(|(k, _)| k.clone());
                if let Some(ek) = evict_key {
                    map.remove(&ek);
                } else {
                    break;
                }
            }
            map.insert(key.clone(), built);
        }

        let map = self
            .inner
            .tm_index
            .read()
            .unwrap_or_else(|e| e.into_inner());
        match map.get(&key) {
            Some(part) => Self::query_partition_tm(part, trimmed, sentences, lang, min_fuzzy),
            None => Vec::new(),
        }
    }

    /// Return the total number of stored rows in `translation_memory` (O(1) atomic read).
    pub fn tm_entry_count(&self) -> usize {
        let cached = self.inner.tm_count.load(Ordering::Acquire);
        if cached >= 0 {
            return cached as usize;
        }
        let conn = self.inner.conn.lock().unwrap();
        self.ensure_tm_count_locked(&conn).max(0) as usize
    }

    /// Remove all entries from `translation_memory` and clear the in-memory CSR TM index.
    pub fn clear_tm(&self) -> Result<(), String> {
        let conn = self.inner.conn.lock().unwrap();
        conn.exec("DELETE FROM translation_memory")?;
        self.inner.tm_count.store(0, Ordering::Release);
        self.inner.tm_mutation_epoch.fetch_add(1, Ordering::Release);
        self.inner
            .tm_index
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(())
    }
}

struct PreparedTmPairs<'a> {
    lang: &'a str,
    tone: &'a str,
    pairs: Vec<(String, String, String)>,
}

fn prepare_tm_pairs<'a>(
    source: &'a str,
    target: &'a str,
    target_lang: &'a str,
    tone: &'a str,
) -> Option<PreparedTmPairs<'a>> {
    let src_trimmed = source.trim();
    let tgt_trimmed = target.trim();
    let lang = target_lang.trim();
    if src_trimmed.is_empty() || tgt_trimmed.is_empty() || lang.is_empty() {
        return None;
    }
    let tone_clean = if tone.trim().is_empty() {
        "standard"
    } else {
        tone.trim()
    };

    let src_sents = split_sentences(src_trimmed);
    let tgt_sents = split_sentences(tgt_trimmed);
    let mut pairs: Vec<(String, String)> = Vec::new();

    if !src_sents.is_empty() && src_sents.len() == tgt_sents.len() {
        for (s, t) in src_sents.iter().zip(tgt_sents.iter()) {
            pairs.push((s.clone(), t.clone()));
        }
        if src_sents.len() >= 2 && src_sents.len() <= 3 {
            pairs.push((src_trimmed.to_string(), tgt_trimmed.to_string()));
        }
    } else if !src_sents.is_empty() && src_sents.len() <= 3 {
        pairs.push((src_trimmed.to_string(), tgt_trimmed.to_string()));
    } else {
        return None;
    }

    let valid_pairs: Vec<(String, String, String)> = pairs
        .into_iter()
        .filter_map(|(s, t)| {
            let s_t = s.trim();
            let t_t = t.trim();
            if s_t.is_empty()
                || t_t.is_empty()
                || s_t.chars().count() > MAX_TM_SEGMENT_CHARS
                || t_t.chars().count() > MAX_TM_SEGMENT_CHARS
                || looks_like_wrong_target_language(s_t, t_t, lang)
            {
                return None;
            }
            let norm = normalize_for_tm(s_t);
            if norm.is_empty() {
                return None;
            }
            Some((norm, s_t.to_string(), t_t.to_string()))
        })
        .collect();

    if valid_pairs.is_empty() {
        None
    } else {
        Some(PreparedTmPairs {
            lang,
            tone: tone_clean,
            pairs: valid_pairs,
        })
    }
}

fn row_to_record(stmt: &Stmt, include_segments: bool) -> Result<HistoryRecord, String> {
    let id = stmt.col_i64(0);
    let created_at = stmt.col_str(1);
    let source = RichText::from_db(stmt.col_str(2), &stmt.col_str(3), MAX_TEXT)?;
    let result = RichText::from_db(stmt.col_str(4), &stmt.col_str(5), MAX_TEXT)?;
    let target = stmt.col_str(6);
    let model_label = stmt.col_str(7);
    let kind = stmt.col_str(8);
    let favourite = stmt.col_i64(9) != 0;
    let segments = if include_segments {
        segments_from_json(&stmt.col_str(10))
    } else {
        Vec::new()
    };
    Ok(HistoryRecord {
        id,
        created_at,
        source,
        result,
        target,
        model_label,
        kind,
        favourite,
        segments,
    })
}

// ---------------------------------------------------------------------------
// JSON & Formula-Safe UTF-8 BOM CSV Export
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ExportRecord {
    id: i64,
    created_at: String,
    source: ExportRichText,
    result: ExportRichText,
    target: String,
    model_label: String,
    kind: String,
    favourite: bool,
    segments: Vec<(ExportRichText, ExportRichText)>,
}

pub(crate) fn csv_escape(field: &str) -> String {
    let trimmed = field.trim_start();
    let safe = if field.starts_with(['\t', '\r']) || trimmed.starts_with(['=', '+', '-', '@']) {
        format!("'{field}")
    } else {
        field.to_string()
    };
    if safe.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}

pub fn export_records(path: &Path, records: &[HistoryRecord]) -> std::io::Result<()> {
    let is_csv = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csv"));
    if is_csv {
        let mut out = Vec::new();
        out.extend_from_slice(&[0xEF, 0xBB, 0xBF]); // UTF-8 BOM for Excel
        out.extend_from_slice("时间,目标语言,模型,收藏,原文,译文\r\n".as_bytes());
        for rec in records {
            let lang = language_label(&rec.target).unwrap_or(&rec.target);
            let fav = if rec.favourite { "是" } else { "否" };
            let line = format!(
                "{},{},{},{},{},{}\r\n",
                csv_escape(&rec.created_at),
                csv_escape(lang),
                csv_escape(&rec.model_label),
                fav,
                csv_escape(&rec.source.text),
                csv_escape(&rec.result.text),
            );
            out.extend_from_slice(line.as_bytes());
        }
        atomic_write_bytes(path, &out)
    } else {
        let exported: Vec<ExportRecord> = records
            .iter()
            .map(|r| ExportRecord {
                id: r.id,
                created_at: r.created_at.clone(),
                source: r.source.to_export_value(),
                result: r.result.to_export_value(),
                target: r.target.clone(),
                model_label: r.model_label.clone(),
                kind: r.kind.clone(),
                favourite: r.favourite,
                segments: r
                    .segments
                    .iter()
                    .map(|(s, t)| (s.to_export_value(), t.to_export_value()))
                    .collect(),
            })
            .collect();
        let mut json = serde_json::to_string_pretty(&exported)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        json.push('\n');
        atomic_write_bytes(path, json.as_bytes())
    }
}

fn sanitize_anki_field(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        match ch {
            '\t' => out.push(' '),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    let trimmed = out.trim_start();
    if trimmed.starts_with(['=', '+', '-', '@']) {
        format!("'{out}")
    } else {
        out
    }
}

fn sanitize_anki_tag(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if !ch.is_control() && !ch.is_whitespace() {
            out.push(ch);
        }
    }
    out
}

/// Export SM-2 `SrsVocabCard` entries as an Anki-compatible UTF-8 TSV file (no BOM) with
/// `#separator:tab` and `#html:false` headers, sanitized fields, and atomic writes.
pub fn export_srs_anki_tsv(path: &Path, cards: &[SrsVocabCard]) -> Result<usize, String> {
    let mut out = String::with_capacity(cards.len() * 96 + 64);
    out.push_str("#separator:tab\n#html:false\n#tags column:3\n");
    for card in cards {
        let (raw_front, raw_back) = format_word_card_anki(&card.term, card.effective_payload());
        let front = sanitize_anki_field(&raw_front);
        let back = sanitize_anki_field(&raw_back);
        let mut tags = vec!["bluefeather".to_string()];
        let tgt = sanitize_anki_tag(&card.target_lang);
        if !tgt.is_empty() {
            tags.push(format!("lang:{tgt}"));
        }
        if card.mastered {
            tags.push("mastered".to_string());
        }
        out.push_str(&front);
        out.push('\t');
        out.push_str(&back);
        out.push('\t');
        out.push_str(&tags.join(" "));
        out.push('\n');
    }
    atomic_write_bytes(path, out.as_bytes())
        .map_err(|e| format!("无法写入 Anki 导出文件：{e}"))?;
    Ok(cards.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::rich_text::{InlineStyle, StyleSpan};
    use std::fs;

    fn unique_temp_db(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bf-hist-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn corrupt_cache_spans_and_legacy_schema_migration() {
        let db_path = unique_temp_db("corrupt.sqlite3");
        {
            let store = HistoryStore::open(Some(&db_path)).unwrap();
            store
                .cache_put("cache-4", &RichText::plain("text 4"), &[])
                .unwrap();
            assert_eq!(store.cache_get_full("cache-4").unwrap().unwrap().0.text, "text 4");
            // Corrupt result_spans directly on disk, then reopen cold HistoryStore to verify
            // disk corruption recovery deletes the bad row and returns None.
            {
                let conn = store.inner.conn.lock().unwrap();
                conn.exec("UPDATE cache SET result_spans = 'invalid' WHERE key = 'cache-4'")
                    .unwrap();
            }
            drop(store);
            let cold = HistoryStore::open(Some(&db_path)).unwrap();
            assert!(cold.cache_get_full("cache-4").unwrap().is_none());
            // Corrupt row must have been purged from SQLite.
            let remaining = {
                let conn = cold.inner.conn.lock().unwrap();
                let s = conn.prepare("SELECT COUNT(*) FROM cache WHERE key = 'cache-4'").unwrap();
                assert!(s.step().unwrap());
                s.col_i64(0)
            };
            assert_eq!(remaining, 0);
        }
        let _ = fs::remove_dir_all(db_path.parent().unwrap());

        // Legacy schema without `segments` column auto-migration
        let legacy_path = unique_temp_db("legacy.sqlite3");
        {
            let conn = DbConn::open(&legacy_path).unwrap();
            conn.exec(
                "CREATE TABLE history (
                    id INTEGER PRIMARY KEY, created_at TEXT NOT NULL, source TEXT NOT NULL,
                    source_spans TEXT NOT NULL, result TEXT NOT NULL, result_spans TEXT NOT NULL,
                    target TEXT NOT NULL, model_label TEXT NOT NULL, kind TEXT NOT NULL,
                    favourite INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE cache (
                    key TEXT PRIMARY KEY, result TEXT NOT NULL, result_spans TEXT NOT NULL,
                    accessed INTEGER NOT NULL
                );
                INSERT INTO history VALUES (
                    1, '2026-11-23T00:00:00+00:00', 'old source', '[]', 'old result', '[]',
                    'en', 'old model', 'translation', 1
                );
                INSERT INTO cache VALUES ('old-key', 'old cached result', '[]', 123);",
            )
            .unwrap();
        }

        let migrated = HistoryStore::open(Some(&legacy_path)).unwrap();
        let rec1 = migrated.get(1).unwrap().unwrap();
        assert!(rec1.favourite);
        assert!(rec1.segments.is_empty());
        assert_eq!(rec1.source.text, "old source");

        let (cached_old, old_segs) = migrated.cache_get_full("old-key").unwrap().unwrap();
        assert_eq!(cached_old.text, "old cached result");
        assert!(old_segs.is_empty());

        let source = RichText::new("bold original", vec![StyleSpan::new(0, 4, InlineStyle::BOLD)]);
        let result = RichText::new(
            "加粗译文",
            vec![StyleSpan::new(0, 2, InlineStyle::BOLD.union(InlineStyle::UNDERLINE))],
        );
        let segments = vec![
            (source.slice_chars(0, 4), result.slice_chars(0, 2)),
            (source.slice_chars(4, 13), result.slice_chars(2, 4)),
        ];
        migrated.cache_put("old-key", &result, &segments).unwrap();
        assert_eq!(migrated.cache_get_full("old-key").unwrap().unwrap().1, segments);
        let id2 = migrated
            .record(&source, &result, "zh", "new model", "translation", &segments)
            .unwrap()
            .unwrap();
        assert_eq!(migrated.get(id2).unwrap().unwrap().segments, segments);
        assert_eq!(migrated.get(1).unwrap().unwrap().source.text, "old source");
        drop(migrated);
        let _ = fs::remove_dir_all(legacy_path.parent().unwrap());
    }

    #[test]
    fn history_trim_preserves_unfavourited_vocab_and_retains_new_rows_with_1000_plus_favourites() {
        let db_path = unique_temp_db("trim-vocab-fav.sqlite3");
        {
            let store = HistoryStore::open_with_limits(Some(&db_path), 5, 3).unwrap();
            let vocab_word = store
                .record(
                    &RichText::plain("ephemeral"),
                    &RichText::plain("adj. 短暂的"),
                    "zh",
                    "Local",
                    "word",
                    &[],
                )
                .unwrap()
                .unwrap();
            let vocab_card = store
                .record(
                    &RichText::plain("resilient"),
                    &RichText::plain("adj. 有韧性的"),
                    "zh",
                    "Local",
                    "word_card",
                    &[],
                )
                .unwrap()
                .unwrap();

            // Record 12 regular non-favourite translations -> only 5 newest regular rows kept,
            // while BOTH unfavourited vocab cards remain intact.
            let mut regular_ids = Vec::new();
            for i in 0..12 {
                let id = store
                    .record(
                        &RichText::plain(format!("regular src {i}")),
                        &RichText::plain(format!("regular res {i}")),
                        "zh",
                        "Local",
                        "translation",
                        &[],
                    )
                    .unwrap()
                    .unwrap();
                regular_ids.push(id);
            }

            assert!(store.get(vocab_word).unwrap().is_some(), "unfavourited word evicted");
            assert!(store.get(vocab_card).unwrap().is_some(), "unfavourited word_card evicted");
            assert_eq!(
                store
                    .list_srs_vocab_cards(VocabFilter::All, "", now_unix_secs(), 100)
                    .unwrap()
                    .len(),
                2
            );

            let regular_rows = store.search("", false, Some("translation"), 100).unwrap();
            assert_eq!(regular_rows.len(), 5);
            assert!(store.get(regular_ids[0]).unwrap().is_none());
            assert!(store.get(*regular_ids.last().unwrap()).unwrap().is_some());
        }
        let _ = fs::remove_dir_all(db_path.parent().unwrap());

        // Real MAX_HISTORY (1,000) with >= 1,000 favourites + unfavourited vocab
        let fav_db = unique_temp_db("fav-1005.sqlite3");
        {
            let store = HistoryStore::open(Some(&fav_db)).unwrap();
            {
                let conn = store.inner.conn.lock().unwrap();
                conn.in_transaction(|| {
                    for i in 0..(MAX_HISTORY + 5) {
                        conn.exec(&format!(
                            "INSERT INTO history (created_at, source, source_spans, result, result_spans, target, model_label, kind, favourite, segments)
                             VALUES ('2026-12-14T00:00:00+00:00', 'fav src {i}', '[]', 'fav res {i}', '[]', 'zh', 'Local', 'translation', 1, '[]')"
                        ))?;
                    }
                    Ok(())
                })
                .unwrap();
            }
            let vocab_id = store
                .record(
                    &RichText::plain("ubiquitous"),
                    &RichText::plain("adj. 无处不在的"),
                    "zh",
                    "Local",
                    "word",
                    &[],
                )
                .unwrap()
                .expect("vocab card must be retained even with >= 1000 favourites");
            let fresh_id = store
                .record(
                    &RichText::plain("brand new sentence"),
                    &RichText::plain("全新的译文"),
                    "zh",
                    "Local",
                    "translation",
                    &[],
                )
                .unwrap()
                .expect("new translation must NOT be evicted when >= 1000 favourites exist");
            assert_eq!(store.get(fresh_id).unwrap().unwrap().source.text, "brand new sentence");
            assert_eq!(store.get(vocab_id).unwrap().unwrap().source.text, "ubiquitous");
            let stats = store.vocab_srs_stats(now_unix_secs());
            assert_eq!((stats.total, stats.mastered), (1, 0));
        }
        let _ = fs::remove_dir_all(fav_db.parent().unwrap());
    }

    #[test]
    fn indexes_synchronous_normal_and_failed_commit_rollback() {
        let db_path = unique_temp_db("pragma-idx-rollback.sqlite3");
        {
            let store = HistoryStore::open(Some(&db_path)).unwrap();
            let conn = store.inner.conn.lock().unwrap();

            // PRAGMA synchronous = NORMAL (1)
            let sync_stmt = conn.prepare("PRAGMA synchronous;").unwrap();
            assert!(sync_stmt.step().unwrap());
            assert_eq!(sync_stmt.col_i64(0), 1);
            drop(sync_stmt);

            // Both performance indexes must exist
            let idx_stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'index' AND name IN ('idx_history_kind_mastered', 'idx_history_kind_target_source')",
                )
                .unwrap();
            let mut found = Vec::new();
            while idx_stmt.step().unwrap() {
                found.push(idx_stmt.col_str(0));
            }
            drop(idx_stmt);
            found.sort();
            assert_eq!(
                found,
                vec![
                    "idx_history_kind_mastered".to_string(),
                    "idx_history_kind_target_source".to_string()
                ]
            );

            // Trigger a COMMIT-time error via a DEFERRABLE INITIALLY DEFERRED FK violation
            // and verify in_transaction rolls back cleanly so subsequent transactions succeed.
            conn.exec(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE fk_parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE fk_child (
                     parent_id INTEGER REFERENCES fk_parent(id) DEFERRABLE INITIALLY DEFERRED
                 );",
            )
            .unwrap();
            let commit_err = conn.in_transaction(|| {
                conn.exec("INSERT INTO fk_child VALUES (999999)")?;
                Ok(())
            });
            assert!(commit_err.is_err(), "deferred FK should fail at COMMIT");

            // Connection must NOT be wedged inside an open transaction!
            conn.in_transaction(|| {
                conn.exec("INSERT INTO fk_parent VALUES (1)")?;
                conn.exec("INSERT INTO fk_child VALUES (1)")?;
                Ok(())
            })
            .expect("subsequent transaction must succeed cleanly after failed COMMIT rollback");
        }
        let _ = fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn streaming_cache_key_matches_canonical_json_reference() {
        fn ref_canonical(val: &serde_json::Value) -> String {
            match val {
                serde_json::Value::Null => "null".into(),
                serde_json::Value::Bool(b) => if *b { "true" } else { "false" }.into(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::String(s) => serde_json::to_string(s).unwrap(),
                serde_json::Value::Array(arr) => {
                    let items: Vec<String> = arr.iter().map(ref_canonical).collect();
                    format!("[{}]", items.join(","))
                }
                serde_json::Value::Object(map) => {
                    let mut keys: Vec<&String> = map.keys().collect();
                    keys.sort();
                    let items: Vec<String> = keys
                        .into_iter()
                        .map(|k| format!("{}:{}", serde_json::to_string(k).unwrap(), ref_canonical(&map[k])))
                        .collect();
                    format!("{{{}}}", items.join(","))
                }
            }
        }
        fn ref_cache_key(
            content: &RichText,
            target: &str,
            model_identity: &serde_json::Value,
            prompt_template: Option<&str>,
            glossary: Option<&Glossary>,
        ) -> String {
            let payload = serde_json::json!({
                "version": 2,
                "source": serde_json::to_value(content.to_export_value()).unwrap(),
                "target": target,
                "model": model_identity,
                "prompt": prompt_template.map(str::to_string),
                "glossary": glossary.map(|g| serde_json::to_value(g).unwrap()),
            });
            crate::core::crypto::sha256_hex(ref_canonical(&payload).as_bytes())
        }

        let styled = RichText::new(
            "Hello \"world\" \\\n 中文 🚀",
            vec![
                StyleSpan::new(0, 5, InlineStyle::BOLD.union(InlineStyle::ITALIC)),
                StyleSpan::new(6, 13, InlineStyle::CODE),
            ],
        );
        let glossary = Glossary {
            entries: vec![
                crate::core::glossary::GlossaryEntry {
                    source: "GPU \"core\"".into(),
                    translation: "图形核心\n加速".into(),
                    target: "zh".into(),
                },
                crate::core::glossary::GlossaryEntry {
                    source: "Rust".into(),
                    translation: String::new(),
                    target: String::new(),
                },
            ],
            protect_literals: true,
        };
        let model = serde_json::json!({
            "z_key": [1, true, null, {"b": "val", "a": 3.5}],
            "a_key": "qwen-mt-turbo",
            "mode": "cloud"
        });

        for prompt in [None, Some("Translate {text} -> {target_language} \"strict\"")] {
            for g in [None, Some(&glossary)] {
                let actual = cache_key(&styled, "zh", &model, prompt, g);
                let expected = ref_cache_key(&styled, "zh", &model, prompt, g);
                assert_eq!(actual, expected, "streaming cache_key diverged for prompt={prompt:?}");
            }
        }
    }

    #[test]
    fn warm_open_gates_migrations_via_user_version_and_creates_trim_index() {
        let db_path = unique_temp_db("warm-open.sqlite3");
        {
            let store = HistoryStore::open(Some(&db_path)).unwrap();
            let conn = store.inner.conn.lock().unwrap();

            let ver = conn.prepare("PRAGMA user_version;").unwrap();
            assert!(ver.step().unwrap());
            assert_eq!(ver.col_i64(0), SCHEMA_VERSION);
            drop(ver);

            let idx = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_history_trim'")
                .unwrap();
            assert!(idx.step().unwrap(), "partial index idx_history_trim must exist");
        }

        // Warm reopen must leave `data_version` & `schema_version` completely untouched (0 DB writes)
        let verifier = DbConn::open(&db_path).unwrap();
        let dv_before = {
            let s = verifier.prepare("PRAGMA data_version;").unwrap();
            assert!(s.step().unwrap());
            s.col_i64(0)
        };
        let warm = HistoryStore::open(Some(&db_path)).unwrap();
        let dv_after = {
            let s = verifier.prepare("PRAGMA data_version;").unwrap();
            assert!(s.step().unwrap());
            s.col_i64(0)
        };
        assert_eq!(
            dv_before, dv_after,
            "warm HistoryStore::open must execute 0 database writes"
        );
        drop(warm);
        drop(verifier);
        let _ = fs::remove_dir_all(db_path.parent().unwrap());
    }

    fn explain_query_plan(conn: &DbConn, sql: &str) -> Vec<String> {
        let stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap_or_else(|e| panic!("EXPLAIN failed for `{sql}`: {e}"));
        let mut details = Vec::new();
        while stmt.step().unwrap() {
            details.push(stmt.col_str(3));
        }
        details
    }

    #[test]
    fn v2_indexes_eliminate_temp_btree_in_explain_query_plan() {
        let db_path = unique_temp_db("v2-eqp.sqlite3");
        {
            let store = HistoryStore::open(Some(&db_path)).unwrap();
            let now = 1_750_000_000i64;
            for i in 0..8 {
                let due = if i % 2 == 0 {
                    now - (i + 1) * 3600
                } else {
                    now + (i + 1) * 3600
                };
                let card = store
                    .upsert_vocab_card(
                        &VocabCardUpsert {
                            term: &format!("word-{i}"),
                            source_lang: "en",
                            target_lang: "zh",
                            phonetic: "",
                            definition: "def",
                            card_payload: "",
                            source_translation_id: None,
                        },
                        now,
                    )
                    .unwrap();
                let conn = store.inner.conn.lock().unwrap();
                let u = conn
                    .prepare("UPDATE vocab_cards SET due_at = ? WHERE id = ?")
                    .unwrap();
                u.bind_i64(1, due).unwrap();
                u.bind_i64(2, card.id).unwrap();
                u.step().unwrap();
            }

            // Verify VocabFilter::All still orders overdue cards before future cards (due_at ASC, id DESC)
            let all_cards = store
                .list_srs_vocab_cards(VocabFilter::All, "", now, 50)
                .unwrap();
            assert_eq!(all_cards.len(), 8);
            for pair in all_cards.windows(2) {
                assert!(
                    pair[0].srs.due_at < pair[1].srs.due_at
                        || (pair[0].srs.due_at == pair[1].srs.due_at && pair[0].id > pair[1].id),
                    "VocabFilter::All ordering violated"
                );
            }

            let conn = store.inner.conn.lock().unwrap();
            let queries = [
                (
                    "tm_trim",
                    "DELETE FROM translation_memory WHERE id IN (SELECT id FROM translation_memory ORDER BY updated_at ASC, id ASC LIMIT 5)",
                    "idx_tm_updated_id",
                ),
                (
                    "tm_fuzzy",
                    "SELECT normalized_source, source_text, target_text, hit_count FROM translation_memory WHERE target_lang = 'zh' AND tone = 'standard' ORDER BY updated_at DESC, id DESC LIMIT 500",
                    "idx_tm_lang_tone_updated_id",
                ),
                (
                    "vocab_all",
                    "SELECT id FROM vocab_cards ORDER BY due_at ASC, id DESC LIMIT 200",
                    "idx_vocab_cards_due_id",
                ),
                (
                    "vocab_due",
                    "SELECT id FROM vocab_cards WHERE due_at <= 1750000000 ORDER BY due_at ASC, id DESC LIMIT 200",
                    "idx_vocab_cards_due_id",
                ),
                (
                    "vocab_learning",
                    "SELECT id FROM vocab_cards WHERE mastered = 0 ORDER BY due_at ASC, id DESC LIMIT 200",
                    "idx_vocab_cards_mastered_due",
                ),
                (
                    "history_empty_search",
                    "SELECT id, created_at, source, source_spans, result, result_spans, target, model_label, kind, favourite FROM history ORDER BY id DESC LIMIT 200",
                    "history",
                ),
            ];
            for (name, sql, expected_idx) in queries {
                let plan = explain_query_plan(&conn, sql);
                let joined = plan.join(" | ");
                assert!(
                    !joined.to_ascii_uppercase().contains("TEMP B-TREE"),
                    "{name} unexpectedly used TEMP B-TREE: {joined}"
                );
                assert!(
                    joined.contains(expected_idx),
                    "{name} expected index `{expected_idx}`, got: {joined}"
                );
            }
        }
        let _ = fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn cold_cache_get_full_zero_data_version_change_and_lru_4mb_cap() {
        let db_path = unique_temp_db("cache-lru-nowrite.sqlite3");
        {
            let store = HistoryStore::open(Some(&db_path)).unwrap();
            let segs = vec![(RichText::plain("src"), RichText::plain("tgt"))];
            store
                .cache_put("cold-k1", &RichText::plain("cached translation"), &segs)
                .unwrap();
        }

        // Open a separate verifier connection and cold HistoryStore:
        // reading `cold-k1` must backfill in-memory LRU with ZERO SQLite writes!
        let verifier = DbConn::open(&db_path).unwrap();
        let dv_before = {
            let s = verifier.prepare("PRAGMA data_version;").unwrap();
            assert!(s.step().unwrap());
            s.col_i64(0)
        };
        let cold = HistoryStore::open(Some(&db_path)).unwrap();
        let shared = cold.clone();
        assert!(
            Arc::ptr_eq(&cold.inner, &shared.inner),
            "HistoryStore::clone must share the single underlying Arc<HistoryStoreInner>"
        );

        let (hit1, segs1) = cold.cache_get_full("cold-k1").unwrap().expect("cold hit");
        assert_eq!(hit1.text, "cached translation");
        assert_eq!(segs1.len(), 1);
        // Second read from shared handle hits in-memory LRU directly
        let (hit2, _) = shared.cache_get_full("cold-k1").unwrap().expect("warm hit");
        assert_eq!(hit2.text, "cached translation");

        let dv_after = {
            let s = verifier.prepare("PRAGMA data_version;").unwrap();
            assert!(s.step().unwrap());
            s.col_i64(0)
        };
        assert_eq!(
            dv_before, dv_after,
            "cold & hot cache_get_full must perform 0 SQLite writes (data_version unchanged)"
        );

        // Verify 4 MB memory byte cap on CacheLru while SQLite stays intact
        let big_payload = "A".repeat(150_000); // 150 KB each; 35 * 150 KB = 5.25 MB > 4 MB
        for i in 0..35 {
            cold.cache_put(&format!("big-{i}"), &RichText::plain(&big_payload), &[])
                .unwrap();
        }
        {
            let lru = cold.inner.cache_lru.lock().unwrap();
            assert!(
                lru.total_bytes <= MAX_CACHE_LRU_BYTES,
                "in-memory LRU exceeded 4 MB cap: {} bytes",
                lru.total_bytes
            );
            assert!(lru.index.len() <= MAX_CACHE);
            assert!(
                lru.index.len() < 35,
                "4 MB byte cap should have evicted older large entries from RAM LRU"
            );
        }
        // Entry evicted from RAM LRU due to 4 MB cap still loads from SQLite cleanly
        assert!(cold.cache_get_full("big-0").unwrap().is_some());

        // clear_cache clears BOTH SQLite and shared in-memory LRU immediately
        shared.clear_cache().unwrap();
        assert_eq!(cold.inner.cache_lru.lock().unwrap().index.len(), 0);
        assert!(cold.cache_get_full("cold-k1").unwrap().is_none());
        assert!(cold.cache_get_full("big-34").unwrap().is_none());

        drop(shared);
        drop(cold);
        drop(verifier);
        let _ = fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn single_tx_commit_tm_trim_gating_v1_upgrade_and_search_summaries() {
        let db_path = unique_temp_db("single-tx-v1-upgrade.sqlite3");

        // 1. Seed a v1 DB (user_version = 1, without the 4 v2 indexes) and verify clean upgrade to v2
        {
            let conn = DbConn::open(&db_path).unwrap();
            conn.exec("PRAGMA journal_mode=WAL;").unwrap();
            conn.exec(
                "CREATE TABLE history (
                    id INTEGER PRIMARY KEY, created_at TEXT NOT NULL, source TEXT NOT NULL,
                    source_spans TEXT NOT NULL, result TEXT NOT NULL, result_spans TEXT NOT NULL,
                    target TEXT NOT NULL, model_label TEXT NOT NULL, kind TEXT NOT NULL,
                    favourite INTEGER NOT NULL DEFAULT 0, segments TEXT NOT NULL DEFAULT '[]',
                    mastered INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE cache (
                    key TEXT PRIMARY KEY, result TEXT NOT NULL, result_spans TEXT NOT NULL,
                    accessed INTEGER NOT NULL, segments TEXT NOT NULL DEFAULT '[]'
                );
                CREATE INDEX cache_accessed ON cache(accessed);
                CREATE TABLE vocab_cards (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, term TEXT NOT NULL,
                    normalized_term TEXT NOT NULL UNIQUE, source_lang TEXT NOT NULL DEFAULT '',
                    target_lang TEXT NOT NULL DEFAULT 'zh', phonetic TEXT NOT NULL DEFAULT '',
                    definition TEXT NOT NULL DEFAULT '', card_payload TEXT NOT NULL DEFAULT '',
                    source_translation_id INTEGER, ease_factor REAL NOT NULL DEFAULT 2.5,
                    interval_days INTEGER NOT NULL DEFAULT 0, repetitions INTEGER NOT NULL DEFAULT 0,
                    lapses INTEGER NOT NULL DEFAULT 0, due_at INTEGER NOT NULL DEFAULT 0,
                    last_reviewed_at INTEGER NOT NULL DEFAULT 0, mastered INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                );
                CREATE TABLE translation_memory (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, normalized_source TEXT NOT NULL,
                    source_text TEXT NOT NULL, target_lang TEXT NOT NULL, target_text TEXT NOT NULL,
                    tone TEXT NOT NULL DEFAULT 'standard', hit_count INTEGER NOT NULL DEFAULT 1,
                    updated_at INTEGER NOT NULL, UNIQUE(normalized_source, target_lang, tone)
                );
                PRAGMA user_version = 1;",
            )
            .unwrap();
        }

        let store = HistoryStore::open(Some(&db_path)).unwrap().with_max_tm(5);
        {
            let conn = store.inner.conn.lock().unwrap();
            let v = conn.prepare("PRAGMA user_version;").unwrap();
            assert!(v.step().unwrap());
            assert_eq!(v.col_i64(0), 2);
            drop(v);
            let idx = conn
                .prepare(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN (
                        'idx_tm_updated_id',
                        'idx_tm_lang_tone_updated_id',
                        'idx_vocab_cards_due_id',
                        'idx_vocab_cards_mastered_due'
                    )",
                )
                .unwrap();
            assert!(idx.step().unwrap());
            assert_eq!(idx.col_i64(0), 4);
        }

        // 2. Single WAL transaction commit writes cache + TM + history atomically
        let verifier = DbConn::open(&db_path).unwrap();
        let dv0 = {
            let s = verifier.prepare("PRAGMA data_version;").unwrap();
            assert!(s.step().unwrap());
            s.col_i64(0)
        };
        let src = RichText::plain("First sentence. Second sentence.");
        let res = RichText::plain("第一句。第二句。");
        let segs = vec![
            (RichText::plain("First sentence."), RichText::plain("第一句。")),
            (RichText::plain("Second sentence."), RichText::plain("第二句。")),
        ];
        let outcome = store
            .commit_translation_result(&TranslationCommit {
                cache_key: Some("tx-k1"),
                record_tm: true,
                save_history: true,
                source: &src,
                result: &res,
                segments: &segs,
                target: "zh",
                tone: "standard",
                model_label: "Cloud",
                kind: "window",
            })
            .unwrap();
        let rid = outcome.record_id.expect("history record inserted");
        assert_eq!(outcome.tm_stored, 3); // 2 sentences + 1 whole 2-sentence segment
        assert_eq!(store.tm_entry_count(), 3);
        assert_eq!(store.cache_get_full("tx-k1").unwrap().unwrap().0, res);
        let dv1 = {
            let s = verifier.prepare("PRAGMA data_version;").unwrap();
            assert!(s.step().unwrap());
            s.col_i64(0)
        };
        assert_eq!(
            dv1,
            dv0 + 1,
            "commit_translation_result must commit cache + TM + history in exactly 1 WAL transaction"
        );

        // 3. search_summaries omits segments while full search & get keep segments
        let summaries = store.search_summaries("", false, None, 20).unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, rid);
        assert_eq!(summaries[0].source.text, src.text);
        assert!(summaries[0].segments.is_empty());
        let full = store.search("", false, None, 20).unwrap();
        assert_eq!(full[0].segments, segs);
        assert!(!store.is_favourite(rid).unwrap());
        store.set_favourite(rid, true).unwrap();
        assert!(store.is_favourite(rid).unwrap());

        // 4. Atomic tm_count gating: duplicate doesn't inflate count; exceeding max_tm=5 prunes oldest
        store
            .record_sentence_tm("First sentence.", "第一句。", "zh", "standard")
            .unwrap();
        assert_eq!(store.tm_entry_count(), 3);
        for i in 0..5 {
            store
                .record_sentence_tm(
                    &format!("Unique sentence {i}."),
                    &format!("独立句子 {i}。"),
                    "zh",
                    "standard",
                )
                .unwrap();
        }
        assert_eq!(store.tm_entry_count(), 5);
        // Verify SQLite actual row count matches atomic counter exactly
        let sql_count = {
            let conn = store.inner.conn.lock().unwrap();
            let s = conn
                .prepare("SELECT COUNT(*) FROM translation_memory")
                .unwrap();
            assert!(s.step().unwrap());
            s.col_i64(0) as usize
        };
        assert_eq!(sql_count, 5);
        // Newest sentence must remain; oldest ("Second sentence.") must have been pruned
        assert!(!store
            .lookup_sentence_tm("Unique sentence 4.", "zh", "standard", 1.0)
            .is_empty());
        assert!(store
            .lookup_sentence_tm("Second sentence.", "zh", "standard", 1.0)
            .is_empty());

        drop(store);
        drop(verifier);
        let _ = fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn csr_persistent_tm_10k_full_recall_memory_budget_write_through_and_zero_db_lock() {
        use crate::core::tm::similarity_score;
        use std::time::Duration;

        let db_path = unique_temp_db("csr-tm-10k.sqlite3");
        let store = HistoryStore::open(Some(&db_path)).unwrap();

        // Bulk-seed 10,000 TM entries in a single transaction, placing a distinctive target
        // sentence at row #1 (which the legacy 500-row scan completely dropped!).
        let ancient_src = "The asynchronous batch pipeline translates complex technical documents concurrently.";
        let ancient_tgt = "异步批处理流水线能够并发翻译复杂的技术文档。";
        {
            let conn = store.inner.conn.lock().unwrap();
            conn.in_transaction(|| {
                let ins = conn.prepare(
                    "INSERT INTO translation_memory (
                        normalized_source, source_text, target_lang, target_text, tone, hit_count, updated_at
                     ) VALUES (?, ?, 'zh', ?, 'standard', 1, ?)",
                )?;
                let norm0 = normalize_for_tm(ancient_src);
                ins.bind_text(1, &norm0)?;
                ins.bind_text(2, ancient_src)?;
                ins.bind_text(3, ancient_tgt)?;
                ins.bind_i64(4, 1)?;
                ins.step()?;
                ins.reset()?;

                for i in 1..MAX_TM_ENTRIES {
                    let s = format!(
                        "Synthetic corpus entry #{i} describes subsystem module {} and throughput profile {}.",
                        i % 97,
                        i * 3
                    );
                    let t = format!(
                        "合成语料第 {i} 条描述了子系统模块 {} 与吞吐量配置 {}。",
                        i % 97,
                        i * 3
                    );
                    let norm = normalize_for_tm(&s);
                    ins.bind_text(1, &norm)?;
                    ins.bind_text(2, &s)?;
                    ins.bind_text(3, &t)?;
                    ins.bind_i64(4, (i as i64) + 1)?;
                    ins.step()?;
                    ins.reset()?;
                }
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(store.tm_entry_count(), MAX_TM_ENTRIES);

        // 1. Cold lookup lazy-loads the 10k CSR partition and recalls row #1 with exact score!
        let fuzzy_query = "The asynchronous batch pipeline translates complex technical document concurrently!";
        let hits = store.lookup_sentence_tm(fuzzy_query, "zh", "standard", 0.78);
        assert_eq!(hits.len(), 1, "must recall ancient row #1 out of 10,000 TM entries");
        assert!(!hits[0].1.exact);
        assert_eq!(hits[0].1.target, ancient_tgt);
        let expected_score = similarity_score(fuzzy_query, ancient_src);
        assert!(
            (hits[0].1.score - expected_score).abs() < 1e-12,
            "CSR score {} diverged from exact reference {}",
            hits[0].1.score,
            expected_score
        );

        // 2. Verify flat CSR layout & strict 4~8 MB memory footprint for 10,000 entries!
        {
            let map = store.inner.tm_index.read().unwrap();
            let part = map
                .get(&("zh".to_string(), "standard".to_string()))
                .expect("partition cached");
            assert_eq!(part.entries.len(), MAX_TM_ENTRIES);
            assert!(part.delta_postings.is_empty(), "fresh CSR must have 0 delta Vecs");
            assert!(!part.csr_postings.is_empty(), "flat Vec<u32> CSR postings populated");
            let mem_bytes = part.estimated_memory_bytes();
            assert!(
                mem_bytes <= 8 * 1024 * 1024,
                "10k CSR TM partition exceeded 8 MB memory ceiling: {} bytes ({:.2} MB)",
                mem_bytes,
                mem_bytes as f64 / (1024.0 * 1024.0)
            );
        }

        // 3. Mechanical proof of 0 SQLite lock held on query path:
        // Lock `store.inner.conn` on main thread while a worker thread executes both exact and fuzzy
        // `lookup_sentence_tm` queries! If `lookup_sentence_tm` touched `conn`, it would deadlock.
        {
            let _held_sqlite_mutex = store.inner.conn.lock().unwrap();
            let store_bg = store.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let exact_res = store_bg.lookup_sentence_tm(ancient_src, "zh", "standard", 0.78);
                let fuzzy_res = store_bg.lookup_sentence_tm(fuzzy_query, "zh", "standard", 0.78);
                tx.send((exact_res, fuzzy_res)).unwrap();
            });
            let (exact_res, fuzzy_res) = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("lookup_sentence_tm deadlocked on SQLite Mutex!");
            assert_eq!(exact_res.len(), 1);
            assert!(exact_res[0].1.exact);
            assert_eq!(exact_res[0].1.target, ancient_tgt);
            assert_eq!(fuzzy_res.len(), 1);
            assert_eq!(fuzzy_res[0].1.target, ancient_tgt);
        }

        // 4. Write-through upsert + max_tm=10,000 eviction removes oldest row #1 from CSR immediately!
        store
            .record_sentence_tm(
                "Brand new neural decoder reduces latency by tenfold.",
                "全新的神经解码器将延迟降低了十倍。",
                "zh",
                "standard",
            )
            .unwrap();
        assert_eq!(store.tm_entry_count(), MAX_TM_ENTRIES);
        // Newly written entry hits exact in-memory CSR without reloading
        let new_hit = store.lookup_sentence_tm(
            "Brand new neural decoder reduces latency by tenfold.",
            "zh",
            "standard",
            0.78,
        );
        assert_eq!(new_hit.len(), 1);
        assert!(new_hit[0].1.exact);
        assert_eq!(new_hit[0].1.target, "全新的神经解码器将延迟降低了十倍。");
        // Evicted oldest row #1 must no longer appear in memory index either!
        assert!(
            store
                .lookup_sentence_tm(ancient_src, "zh", "standard", 0.78)
                .is_empty(),
            "evicted row #1 must be tombstoned in CSR partition via write-through"
        );

        // 5. Partition LRU eviction caps loaded partitions at MAX_LOADED_TM_PARTITIONS (4)
        for tone in ["academic", "technical", "concise", "literary", "casual"] {
            store
                .record_sentence_tm("Hello partition.", "你好分区。", "zh", tone)
                .unwrap();
            let _ = store.lookup_sentence_tm("Hello partition.", "zh", tone, 0.78);
        }
        assert!(
            store.inner.tm_index.read().unwrap().len() <= MAX_LOADED_TM_PARTITIONS,
            "idle TM partitions must be LRU-evicted"
        );

        // 6. clear_tm purges both SQLite and in-memory CSR partitions
        store.clear_tm().unwrap();
        assert_eq!(store.tm_entry_count(), 0);
        assert!(store.inner.tm_index.read().unwrap().is_empty());

        drop(store);
        let _ = fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn nomutex_memory_pragmas_prepared_cache_reuse_and_strict_drop_finalize() {
        let db_path = unique_temp_db("prepared-cache-nomutex.sqlite3");
        let dir = db_path.parent().unwrap().to_path_buf();

        // 1. Verify memory PRAGMAs (`temp_store=MEMORY(2)`, `cache_size=-8000`, `mmap_size`)
        //    AND PreparedCache statement reuse across repeated hot reads/writes.
        {
            let store = HistoryStore::open(Some(&db_path)).unwrap();
            {
                let conn = store.inner.conn.lock().unwrap();
                let ts = conn.prepare("PRAGMA temp_store;").unwrap();
                assert!(ts.step().unwrap());
                assert_eq!(ts.col_i64(0), 2, "PRAGMA temp_store must be MEMORY (2)");

                let cs = conn.prepare("PRAGMA cache_size;").unwrap();
                assert!(cs.step().unwrap());
                assert_eq!(cs.col_i64(0), -8000, "PRAGMA cache_size must be -8000 KiB");

                let mm = conn.prepare("PRAGMA mmap_size;").unwrap();
                assert!(mm.step().unwrap());
                assert!(mm.col_i64(0) >= 0);
            }

            let mut ids = Vec::new();
            for i in 0..6 {
                let outcome = store
                    .commit_translation_result(&TranslationCommit {
                        cache_key: Some(&format!("pc-key-{i}")),
                        record_tm: true,
                        save_history: true,
                        source: &RichText::plain(format!("Prepared sentence {i}.")),
                        result: &RichText::plain(format!("预编译句子 {i}。")),
                        segments: &[],
                        target: "zh",
                        tone: "standard",
                        model_label: "Cloud",
                        kind: if i == 0 { "word_card" } else { "translation" },
                    })
                    .unwrap();
                let rid = outcome.record_id.unwrap();
                ids.push(rid);
                assert!(!store.is_favourite(rid).unwrap());
                assert_eq!(
                    store.get(rid).unwrap().unwrap().result.text,
                    format!("预编译句子 {i}。")
                );
            }
            store.set_favourite(ids[1], true).unwrap();
            assert!(store.is_favourite(ids[1]).unwrap());
            let _ = store.search_summaries("", false, None, 20).unwrap();
            let _ = store.search_summaries("", false, None, 20).unwrap();
            let _ = store.search_summaries("预编译", false, None, 20).unwrap();
            let _ = store.search_summaries("预编译", false, None, 20).unwrap();
            let _ = store.vocab_srs_stats(now_unix_secs());
            let _ = store.vocab_srs_stats(now_unix_secs());
            let _ = store
                .list_srs_vocab_cards(VocabFilter::All, "", now_unix_secs(), 20)
                .unwrap();
            let _ = store
                .list_srs_vocab_cards(VocabFilter::All, "", now_unix_secs(), 20)
                .unwrap();

            let (hits, misses, idle_len) = store.inner.conn.lock().unwrap().prepared_cache_stats();
            assert!(
                hits >= 20,
                "expected substantial PreparedCache hits across repeated hot calls, got hits={hits}, misses={misses}"
            );
            assert!(
                (6..=MAX_PREPARED_CACHE_STMTS).contains(&idle_len),
                "expected active idle statement cache, got idle_len={idle_len}"
            );
        }

        // 2. Warm reopen (`user_version == 2`) with memory PRAGMAs must execute ZERO DB writes!
        let verifier = DbConn::open(&db_path).unwrap();
        let dv_before = {
            let s = verifier.prepare("PRAGMA data_version;").unwrap();
            assert!(s.step().unwrap());
            s.col_i64(0)
        };
        let warm = HistoryStore::open(Some(&db_path)).unwrap();
        let dv_after = {
            let s = verifier.prepare("PRAGMA data_version;").unwrap();
            assert!(s.step().unwrap());
            s.col_i64(0)
        };
        assert_eq!(dv_before, dv_after, "warm open with memory PRAGMAs must execute 0 DB writes");
        // Cold cache hit via cached statement also performs 0 DB writes and clears bindings cleanly
        assert_eq!(
            warm.cache_get_full("pc-key-2").unwrap().unwrap().0.text,
            "预编译句子 2。"
        );
        assert!(warm.cache_get_full("nonexistent-pc-key").unwrap().is_none());
        drop(warm);
        drop(verifier);

        // 3. Mechanical proof that `PreparedCache::finalize_all` finalizes 100% of cached
        //    `sqlite3_stmt` handles BEFORE closing `sqlite3*`: `sqlite3_close` (strict non-v2)
        //    returns `SQLITE_BUSY` if even ONE statement remains unfinalized!
        {
            let strict_conn = DbConn::open(&db_path).unwrap();
            for i in 0..4 {
                let st = strict_conn
                    .prepare_cached("SELECT id, result FROM history WHERE id = ?")
                    .unwrap();
                st.bind_i64(1, (i + 1) as i64).unwrap();
                let _ = st.step().unwrap();
            }
            let (hits, misses, idle_len) = strict_conn.prepared_cache_stats();
            assert_eq!((hits, misses, idle_len), (3, 1, 1));
            assert_eq!(
                strict_conn.close_strict_for_test(),
                SQLITE_OK,
                "sqlite3_close must return SQLITE_OK after PreparedCache::finalize_all"
            );
        }

        // Windows directory removal succeeds cleanly (zero leaked file/mmap handles)
        fs::remove_dir_all(&dir).expect("cleanly closed SQLite DB directory must be removable on Windows");
    }
}
