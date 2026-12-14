//! Persistent translation history and LRU rich-text cache backed directly by
//! Windows' built-in `winsqlite3.dll` (zero bundled SQLite DLLs, persistent WAL connection).

use crate::core::config::{app_data_dir, atomic_write_bytes};
use crate::core::crypto::sha256_hex;
use crate::core::glossary::Glossary;
use crate::core::languages::language_label;
use crate::core::rich_text::{ExportRichText, RichText};
use crate::core::word_card::format_word_card_anki;
use serde::Serialize;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::core::w;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

pub const MAX_HISTORY: usize = 1000;
pub const MAX_CACHE: usize = 500;
const MAX_TEXT: usize = 200_000;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;

#[allow(non_camel_case_types)]
type sqlite3 = c_void;
#[allow(non_camel_case_types)]
type sqlite3_stmt = c_void;
type DestructorFn = extern "C" fn(*mut c_void);

struct SqliteApi {
    _module: HMODULE,
    open_v2: unsafe extern "C" fn(*const c_char, *mut *mut sqlite3, c_int, *const c_char) -> c_int,
    close_v2: unsafe extern "C" fn(*mut sqlite3) -> c_int,
    exec: unsafe extern "C" fn(
        *mut sqlite3,
        *const c_char,
        Option<extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>,
        *mut c_void,
        *mut *mut c_char,
    ) -> c_int,
    free: unsafe extern "C" fn(*mut c_void),
    busy_timeout: unsafe extern "C" fn(*mut sqlite3, c_int) -> c_int,
    prepare_v2: unsafe extern "C" fn(
        *mut sqlite3,
        *const c_char,
        c_int,
        *mut *mut sqlite3_stmt,
        *mut *const c_char,
    ) -> c_int,
    step: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    finalize: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    bind_text: unsafe extern "C" fn(
        *mut sqlite3_stmt,
        c_int,
        *const c_char,
        c_int,
        isize,
    ) -> c_int,
    bind_int64: unsafe extern "C" fn(*mut sqlite3_stmt, c_int, i64) -> c_int,
    column_int64: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> i64,
    column_text: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> *const u8,
    column_bytes: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> c_int,
    last_insert_rowid: unsafe extern "C" fn(*mut sqlite3) -> i64,
    _destructor_keep: Option<DestructorFn>,
}

unsafe impl Send for SqliteApi {}
unsafe impl Sync for SqliteApi {}

static SQLITE: OnceLock<Result<SqliteApi, String>> = OnceLock::new();

fn api() -> Result<&'static SqliteApi, String> {
    SQLITE
        .get_or_init(|| unsafe {
            let module = LoadLibraryW(w!("winsqlite3.dll"))
                .map_err(|_| "无法加载 Windows 内置 winsqlite3.dll。".to_string())?;
            macro_rules! load {
                ($name:literal) => {{
                    let ptr = GetProcAddress(module, windows::core::PCSTR(concat!($name, "\0").as_ptr()))
                        .ok_or_else(|| format!("winsqlite3.dll 缺少符号 {}", $name))?;
                    #[allow(clippy::missing_transmute_annotations)]
                    std::mem::transmute(ptr)
                }};
            }
            Ok(SqliteApi {
                _module: module,
                open_v2: load!("sqlite3_open_v2"),
                close_v2: load!("sqlite3_close_v2"),
                exec: load!("sqlite3_exec"),
                free: load!("sqlite3_free"),
                busy_timeout: load!("sqlite3_busy_timeout"),
                prepare_v2: load!("sqlite3_prepare_v2"),
                step: load!("sqlite3_step"),
                finalize: load!("sqlite3_finalize"),
                bind_text: load!("sqlite3_bind_text"),
                bind_int64: load!("sqlite3_bind_int64"),
                column_int64: load!("sqlite3_column_int64"),
                column_text: load!("sqlite3_column_text"),
                column_bytes: load!("sqlite3_column_bytes"),
                last_insert_rowid: load!("sqlite3_last_insert_rowid"),
                _destructor_keep: None,
            })
        })
        .as_ref()
        .map_err(|e| e.clone())
}

struct DbConn {
    raw: *mut sqlite3,
}

unsafe impl Send for DbConn {}

impl Drop for DbConn {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            if let Ok(a) = api() {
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
            if let Ok(a) = api() {
                unsafe {
                    (a.finalize)(self.raw);
                }
            }
        }
    }
}

impl DbConn {
    fn open(path: &Path) -> Result<Self, String> {
        let a = api()?;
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
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX,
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
        Ok(Self { raw })
    }

    fn exec(&self, sql: &str) -> Result<(), String> {
        let a = api()?;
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

    fn prepare(&self, sql: &str) -> Result<Stmt, String> {
        let a = api()?;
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
            return Err("无法读写翻译记录，请检查应用数据目录。".into());
        }
        Ok(Stmt { raw: stmt })
    }

    fn last_insert_rowid(&self) -> i64 {
        api().map(|a| unsafe { (a.last_insert_rowid)(self.raw) }).unwrap_or(0)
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
}

impl Stmt {
    fn bind_text(&self, idx: c_int, val: &str) -> Result<(), String> {
        let a = api()?;
        // SQLITE_TRANSIENT = -1
        let rc = unsafe {
            (a.bind_text)(
                self.raw,
                idx,
                val.as_ptr() as *const c_char,
                val.len() as c_int,
                -1isize,
            )
        };
        if rc != SQLITE_OK {
            return Err("SQLite bind_text failed".into());
        }
        Ok(())
    }

    fn bind_i64(&self, idx: c_int, val: i64) -> Result<(), String> {
        let a = api()?;
        let rc = unsafe { (a.bind_int64)(self.raw, idx, val) };
        if rc != SQLITE_OK {
            return Err("SQLite bind_int64 failed".into());
        }
        Ok(())
    }

    fn step(&self) -> Result<bool, String> {
        let a = api()?;
        let rc = unsafe { (a.step)(self.raw) };
        match rc {
            SQLITE_ROW => Ok(true),
            SQLITE_DONE => Ok(false),
            _ => Err("无法读写翻译记录，请检查应用数据目录。".into()),
        }
    }

    fn col_i64(&self, idx: c_int) -> i64 {
        api().map(|a| unsafe { (a.column_int64)(self.raw, idx) }).unwrap_or(0)
    }

    fn col_str(&self, idx: c_int) -> String {
        let Ok(a) = api() else {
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
    All,
    Unmastered,
    Mastered,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VocabCard {
    pub id: i64,
    pub word: String,
    pub definition: String,
    pub target: String,
    pub mastered: bool,
    pub created_at: String,
}

/// Build deterministic JSON with sorted keys and no spaces (matching Python's
/// `json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":"))`).
fn canonical_json(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::Null => "null".into(),
        serde_json::Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => serde_json::to_string(s).unwrap(),
        serde_json::Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(canonical_json).collect();
            format!("[{}]", items.join(","))
        }
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let items: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap(),
                        canonical_json(&map[k])
                    )
                })
                .collect();
            format!("{{{}}}", items.join(","))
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
    let source_val = serde_json::to_value(content.to_export_value()).unwrap();
    let glossary_val = match glossary {
        Some(g) => serde_json::to_value(g).unwrap(),
        None => serde_json::Value::Null,
    };
    let prompt_val = match prompt_template {
        Some(p) => serde_json::Value::String(p.to_string()),
        None => serde_json::Value::Null,
    };
    let payload = serde_json::json!({
        "version": 2,
        "source": source_val,
        "target": target,
        "model": model_identity,
        "prompt": prompt_val,
        "glossary": glossary_val,
    });
    sha256_hex(canonical_json(&payload).as_bytes())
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

fn utc_iso8601_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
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

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}

// ---------------------------------------------------------------------------
// HistoryStore
// ---------------------------------------------------------------------------

pub struct HistoryStore {
    pub path: PathBuf,
    conn: Mutex<DbConn>,
    max_history: usize,
    max_cache: usize,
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
        conn.exec("PRAGMA journal_mode=WAL;")?;
        conn.exec("PRAGMA synchronous = NORMAL;")?;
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
            CREATE INDEX IF NOT EXISTS cache_accessed ON cache(accessed);",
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
                conn.exec("ALTER TABLE history ADD COLUMN mastered INTEGER NOT NULL DEFAULT 0")?;
            }
        }
        conn.exec(
            "CREATE INDEX IF NOT EXISTS idx_history_kind_mastered ON history(kind, mastered);
             CREATE INDEX IF NOT EXISTS idx_history_kind_target_source ON history(kind, target, LOWER(TRIM(source)));",
        )?;
        Ok(Self {
            path,
            conn: Mutex::new(conn),
            max_history,
            max_cache,
        })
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

        let conn = self.conn.lock().unwrap();
        conn.in_transaction(|| {
            let ins = conn.prepare(
                "INSERT INTO history (created_at, source, source_spans, result, result_spans, target, model_label, kind, segments)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )?;
            ins.bind_text(1, &created_at)?;
            ins.bind_text(2, &source.text)?;
            ins.bind_text(3, &src_spans)?;
            ins.bind_text(4, &result.text)?;
            ins.bind_text(5, &res_spans)?;
            ins.bind_text(6, target)?;
            ins.bind_text(7, model_label)?;
            ins.bind_text(8, kind)?;
            ins.bind_text(9, &seg_json)?;
            ins.step()?;
            let id = conn.last_insert_rowid();

            // Never evict favourite rows or vocabulary cards (`word` / `word_card`), and
            // count only non-favourite, non-vocab history rows against `max_history`.
            let trim = conn.prepare(
                "DELETE FROM history WHERE id IN (
                    SELECT id FROM history
                    WHERE favourite = 0 AND kind NOT IN ('word', 'word_card')
                    ORDER BY id ASC
                    LIMIT MAX(
                        0,
                        (SELECT COUNT(*) FROM history
                         WHERE favourite = 0 AND kind NOT IN ('word', 'word_card')) - ?
                    )
                )",
            )?;
            trim.bind_i64(1, self.max_history as i64)?;
            trim.step()?;

            let check = conn.prepare("SELECT 1 FROM history WHERE id = ?")?;
            check.bind_i64(1, id)?;
            let retained = check.step()?;
            Ok(if retained { Some(id) } else { None })
        })
    }

    pub fn search(
        &self,
        query: &str,
        favourites: bool,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HistoryRecord>, String> {
        let q: String = query.trim().chars().take(1000).collect();
        let escaped = q
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        let kind_str = kind.unwrap_or("");
        let capped = limit.clamp(1, self.max_history.max(MAX_HISTORY)) as i64;

        let conn = self.conn.lock().unwrap();
        let stmt = conn.prepare(
            "SELECT id, created_at, source, source_spans, result, result_spans, target, model_label, kind, favourite, segments
             FROM history
             WHERE (? = 0 OR favourite = 1)
               AND (? = '' OR kind = ?)
               AND (source LIKE ? ESCAPE '\\' OR result LIKE ? ESCAPE '\\' OR model_label LIKE ? ESCAPE '\\')
             ORDER BY id DESC LIMIT ?",
        )?;
        stmt.bind_i64(1, if favourites { 1 } else { 0 })?;
        stmt.bind_text(2, kind_str)?;
        stmt.bind_text(3, kind_str)?;
        stmt.bind_text(4, &pattern)?;
        stmt.bind_text(5, &pattern)?;
        stmt.bind_text(6, &pattern)?;
        stmt.bind_i64(7, capped)?;

        let mut records = Vec::new();
        while stmt.step()? {
            if let Ok(rec) = row_to_record(&stmt) {
                records.push(rec);
            }
        }
        Ok(records)
    }

    pub fn get(&self, id: i64) -> Result<Option<HistoryRecord>, String> {
        let conn = self.conn.lock().unwrap();
        let stmt = conn.prepare(
            "SELECT id, created_at, source, source_spans, result, result_spans, target, model_label, kind, favourite, segments
             FROM history WHERE id = ?",
        )?;
        stmt.bind_i64(1, id)?;
        if stmt.step()? {
            Ok(row_to_record(&stmt).ok())
        } else {
            Ok(None)
        }
    }

    pub fn set_favourite(&self, id: i64, enabled: bool) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let stmt = conn.prepare("UPDATE history SET favourite = ? WHERE id = ?")?;
        stmt.bind_i64(1, if enabled { 1 } else { 0 })?;
        stmt.bind_i64(2, id)?;
        stmt.step()?;
        Ok(())
    }

    pub fn delete(&self, id: i64) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let stmt = conn.prepare("DELETE FROM history WHERE id = ?")?;
        stmt.bind_i64(1, id)?;
        stmt.step()?;
        Ok(())
    }

    pub fn clear(&self) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.exec("DELETE FROM history")
    }

    pub fn list_vocab_cards(&self, filter: VocabFilter) -> Result<Vec<VocabCard>, String> {
        let conn = self.conn.lock().unwrap();
        let sql = match filter {
            VocabFilter::All => {
                "SELECT id, source, result, target, mastered, created_at
                 FROM history
                 WHERE kind IN ('word', 'word_card')
                 ORDER BY id DESC"
            }
            VocabFilter::Unmastered => {
                "SELECT id, source, result, target, mastered, created_at
                 FROM history
                 WHERE kind IN ('word', 'word_card') AND mastered = 0
                 ORDER BY id DESC"
            }
            VocabFilter::Mastered => {
                "SELECT id, source, result, target, mastered, created_at
                 FROM history
                 WHERE kind IN ('word', 'word_card') AND mastered != 0
                 ORDER BY id DESC"
            }
        };
        let stmt = conn.prepare(sql)?;
        let mut cards = Vec::new();
        while stmt.step()? {
            cards.push(VocabCard {
                id: stmt.col_i64(0),
                word: stmt.col_str(1),
                definition: stmt.col_str(2),
                target: stmt.col_str(3),
                mastered: stmt.col_i64(4) != 0,
                created_at: stmt.col_str(5),
            });
        }
        Ok(cards)
    }

    pub fn set_mastered(&self, id: i64, mastered: bool) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let stmt = conn.prepare("UPDATE history SET mastered = ? WHERE id = ?")?;
        stmt.bind_i64(1, if mastered { 1 } else { 0 })?;
        stmt.bind_i64(2, id)?;
        stmt.step()?;
        Ok(())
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
        let conn = self.conn.lock().unwrap();
        let stmt = conn.prepare(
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
        let conn = self.conn.lock().unwrap();
        let stmt = conn.prepare("UPDATE history SET result = ?, result_spans = ? WHERE id = ?")?;
        stmt.bind_text(1, &result.text)?;
        stmt.bind_text(2, &spans)?;
        stmt.bind_i64(3, id)?;
        stmt.step()?;
        Ok(())
    }

    /// Return `(total, mastered)` counts for vocabulary word cards.
    pub fn vocab_stats(&self) -> Result<(usize, usize), String> {
        let conn = self.conn.lock().unwrap();
        let stmt = conn.prepare(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN mastered != 0 THEN 1 ELSE 0 END), 0)
             FROM history
             WHERE kind IN ('word', 'word_card')",
        )?;
        if stmt.step()? {
            let total = stmt.col_i64(0).max(0) as usize;
            let mastered = stmt.col_i64(1).max(0) as usize;
            Ok((total, mastered))
        } else {
            Ok((0, 0))
        }
    }

    /// Fetch both cached rich result and aligned segments in ONE single lock/query!
    #[allow(clippy::type_complexity)]
    pub fn cache_get_full(
        &self,
        key: &str,
    ) -> Result<Option<(RichText, Vec<(RichText, RichText)>)>, String> {
        let conn = self.conn.lock().unwrap();
        let stmt = conn.prepare("SELECT result, result_spans, segments FROM cache WHERE key = ?")?;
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
                let upd = conn.prepare("UPDATE cache SET accessed = ? WHERE key = ?")?;
                upd.bind_i64(1, now_ns())?;
                upd.bind_text(2, key)?;
                let _ = upd.step();
                Ok(Some((rich, segments_from_json(&segs_raw))))
            }
            Err(_) => {
                let del = conn.prepare("DELETE FROM cache WHERE key = ?")?;
                del.bind_text(1, key)?;
                let _ = del.step();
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
        let conn = self.conn.lock().unwrap();
        conn.in_transaction(|| {
            let ins = conn.prepare(
                "INSERT INTO cache (key, result, result_spans, accessed, segments) VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT(key) DO UPDATE SET result = excluded.result, result_spans = excluded.result_spans,
                 accessed = excluded.accessed, segments = excluded.segments",
            )?;
            ins.bind_text(1, key)?;
            ins.bind_text(2, &result.text)?;
            ins.bind_text(3, &spans)?;
            ins.bind_i64(4, now_ns())?;
            ins.bind_text(5, &seg_json)?;
            ins.step()?;

            let trim = conn.prepare(
                "DELETE FROM cache WHERE key IN (
                    SELECT key FROM cache ORDER BY accessed DESC LIMIT -1 OFFSET ?
                )",
            )?;
            trim.bind_i64(1, self.max_cache as i64)?;
            trim.step()?;
            Ok(())
        })
    }

    pub fn clear_cache(&self) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.exec("DELETE FROM cache")
    }
}

fn row_to_record(stmt: &Stmt) -> Result<HistoryRecord, String> {
    let id = stmt.col_i64(0);
    let created_at = stmt.col_str(1);
    let source = RichText::from_db(stmt.col_str(2), &stmt.col_str(3), MAX_TEXT)?;
    let result = RichText::from_db(stmt.col_str(4), &stmt.col_str(5), MAX_TEXT)?;
    let target = stmt.col_str(6);
    let model_label = stmt.col_str(7);
    let kind = stmt.col_str(8);
    let favourite = stmt.col_i64(9) != 0;
    let segments = segments_from_json(&stmt.col_str(10));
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

/// Export vocabulary cards as an Anki-compatible UTF-8 TSV file (no BOM) with
/// `#separator:tab` and `#html:false` headers, sanitized fields, and atomic writes.
pub fn export_anki_tsv(path: &Path, cards: &[VocabCard]) -> Result<usize, String> {
    let mut out = String::with_capacity(cards.len() * 96 + 64);
    out.push_str("#separator:tab\n#html:false\n#tags column:3\n");
    for card in cards {
        let (raw_front, raw_back) = format_word_card_anki(&card.word, &card.definition);
        let front = sanitize_anki_field(&raw_front);
        let back = sanitize_anki_field(&raw_back);
        let mut tags = vec!["bluefeather".to_string()];
        let tgt = sanitize_anki_tag(&card.target);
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
            // Corrupt result_spans directly via SqliteConn
            let conn = store.conn.lock().unwrap();
            conn.exec("UPDATE cache SET result_spans = 'invalid' WHERE key = 'cache-4'")
                .unwrap();
            drop(conn);
            assert!(store.cache_get_full("cache-4").unwrap().is_none());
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
            assert_eq!(store.list_vocab_cards(VocabFilter::All).unwrap().len(), 2);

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
                let conn = store.conn.lock().unwrap();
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
            assert_eq!(store.vocab_stats().unwrap(), (1, 0));
        }
        let _ = fs::remove_dir_all(fav_db.parent().unwrap());
    }

    #[test]
    fn indexes_synchronous_normal_and_failed_commit_rollback() {
        let db_path = unique_temp_db("pragma-idx-rollback.sqlite3");
        {
            let store = HistoryStore::open(Some(&db_path)).unwrap();
            let conn = store.conn.lock().unwrap();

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
}
