//! Unified Windows built-in `winsqlite3.dll` dynamic FFI loader shared by `history` and `offline_dict`.
//!
//! Zero bundled SQLite binaries or third-party FFI crates: resolves the OS `winsqlite3.dll`
//! once per process via `OnceLock`.

use std::ffi::{c_char, c_int, c_void};
use std::sync::OnceLock;
use windows::core::{w, PCSTR};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

pub(crate) const SQLITE_OK: c_int = 0;
pub(crate) const SQLITE_ROW: c_int = 100;
pub(crate) const SQLITE_DONE: c_int = 101;
pub(crate) const SQLITE_NULL: c_int = 5;

pub(crate) const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
pub(crate) const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
pub(crate) const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
pub(crate) const SQLITE_OPEN_NOMUTEX: c_int = 0x0000_8000;

pub(crate) const SQLITE_TRANSIENT: isize = -1;

#[allow(non_camel_case_types)]
pub(crate) type sqlite3 = c_void;
#[allow(non_camel_case_types)]
pub(crate) type sqlite3_stmt = c_void;
pub(crate) type SqliteExecCallback =
    extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;

pub(crate) struct SqliteApi {
    pub(crate) _module: HMODULE,
    pub(crate) open_v2:
        unsafe extern "C" fn(*const c_char, *mut *mut sqlite3, c_int, *const c_char) -> c_int,
    #[cfg(test)]
    pub(crate) close: unsafe extern "C" fn(*mut sqlite3) -> c_int,
    pub(crate) close_v2: unsafe extern "C" fn(*mut sqlite3) -> c_int,
    pub(crate) exec: unsafe extern "C" fn(
        *mut sqlite3,
        *const c_char,
        Option<SqliteExecCallback>,
        *mut c_void,
        *mut *mut c_char,
    ) -> c_int,
    pub(crate) free: unsafe extern "C" fn(*mut c_void),
    pub(crate) busy_timeout: unsafe extern "C" fn(*mut sqlite3, c_int) -> c_int,
    pub(crate) prepare_v2: unsafe extern "C" fn(
        *mut sqlite3,
        *const c_char,
        c_int,
        *mut *mut sqlite3_stmt,
        *mut *const c_char,
    ) -> c_int,
    pub(crate) step: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    pub(crate) reset: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    pub(crate) clear_bindings: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    pub(crate) finalize: unsafe extern "C" fn(*mut sqlite3_stmt) -> c_int,
    pub(crate) bind_text:
        unsafe extern "C" fn(*mut sqlite3_stmt, c_int, *const c_char, c_int, isize) -> c_int,
    pub(crate) bind_int64: unsafe extern "C" fn(*mut sqlite3_stmt, c_int, i64) -> c_int,
    pub(crate) bind_double: unsafe extern "C" fn(*mut sqlite3_stmt, c_int, f64) -> c_int,
    pub(crate) bind_null: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> c_int,
    pub(crate) column_int64: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> i64,
    pub(crate) column_double: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> f64,
    pub(crate) column_type: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> c_int,
    pub(crate) column_text: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> *const u8,
    pub(crate) column_bytes: unsafe extern "C" fn(*mut sqlite3_stmt, c_int) -> c_int,
    pub(crate) last_insert_rowid: unsafe extern "C" fn(*mut sqlite3) -> i64,
    pub(crate) changes: unsafe extern "C" fn(*mut sqlite3) -> c_int,
}

// SAFETY: `SqliteApi` holds immutable process-wide function pointers resolved from `winsqlite3.dll`.
unsafe impl Send for SqliteApi {}
unsafe impl Sync for SqliteApi {}

static SQLITE_API: OnceLock<Result<SqliteApi, String>> = OnceLock::new();

pub(crate) fn sqlite_api() -> Result<&'static SqliteApi, String> {
    SQLITE_API
        .get_or_init(|| unsafe {
            let module = LoadLibraryW(w!("winsqlite3.dll"))
                .map_err(|_| "无法加载 Windows 内置 winsqlite3.dll。".to_string())?;
            macro_rules! load {
                ($name:literal) => {{
                    let ptr = GetProcAddress(module, PCSTR(concat!($name, "\0").as_ptr()))
                        .ok_or_else(|| format!("winsqlite3.dll 缺少符号 {}", $name))?;
                    #[allow(clippy::missing_transmute_annotations)]
                    std::mem::transmute(ptr)
                }};
            }
            Ok(SqliteApi {
                _module: module,
                open_v2: load!("sqlite3_open_v2"),
                #[cfg(test)]
                close: load!("sqlite3_close"),
                close_v2: load!("sqlite3_close_v2"),
                exec: load!("sqlite3_exec"),
                free: load!("sqlite3_free"),
                busy_timeout: load!("sqlite3_busy_timeout"),
                prepare_v2: load!("sqlite3_prepare_v2"),
                step: load!("sqlite3_step"),
                reset: load!("sqlite3_reset"),
                clear_bindings: load!("sqlite3_clear_bindings"),
                finalize: load!("sqlite3_finalize"),
                bind_text: load!("sqlite3_bind_text"),
                bind_int64: load!("sqlite3_bind_int64"),
                bind_double: load!("sqlite3_bind_double"),
                bind_null: load!("sqlite3_bind_null"),
                column_int64: load!("sqlite3_column_int64"),
                column_double: load!("sqlite3_column_double"),
                column_type: load!("sqlite3_column_type"),
                column_text: load!("sqlite3_column_text"),
                column_bytes: load!("sqlite3_column_bytes"),
                last_insert_rowid: load!("sqlite3_last_insert_rowid"),
                changes: load!("sqlite3_changes"),
            })
        })
        .as_ref()
        .map_err(Clone::clone)
}

#[inline]
pub(crate) fn sqlite3_api_opt() -> Option<&'static SqliteApi> {
    sqlite_api().ok()
}
