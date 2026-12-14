//! Single-instance Win32 coordination (exact mutex/event contract with Inno Setup)
//! and Windows Startup folder `.lnk` registration with legacy `Run` migration.

use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::core::{w, HSTRING, Interface, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, HANDLE, HLOCAL, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STGM,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_QUERY_VALUE, KEY_SET_VALUE, REG_BINARY, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, OpenProcessToken, ReleaseMutex, SetEvent,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Startup, IShellLinkW, SHGetKnownFolderPath, ShellLink, KF_FLAG_DONT_VERIFY,
    SLGP_RAWPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};

const MAX_CRASH_LOG_BYTES: u64 = 512 * 1024;
static CRASH_HOOK_ONCE: Once = Once::new();

/// Path to the persistent panic/crash log (`%LOCALAPPDATA%\Bluefeather-Translator\logs\crash.log`).
pub fn crash_log_path() -> PathBuf {
    crate::core::config::app_data_dir()
        .join("logs")
        .join("crash.log")
}

/// Retry `std::fs::rename` briefly to ride out transient antivirus / OneDrive sharing violations.
pub fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    const BACKOFF_MS: [u64; 5] = [15, 30, 50, 80, 120];
    let mut last_err = match fs::rename(from, to) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    for delay_ms in BACKOFF_MS {
        let retryable = matches!(last_err.raw_os_error(), Some(5 | 32 | 33))
            || last_err.kind() == io::ErrorKind::PermissionDenied;
        if !retryable {
            return Err(last_err);
        }
        std::thread::sleep(Duration::from_millis(delay_ms));
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn format_utc_timestamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (Gregorian UTC date from Unix day count).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if month <= 2 { 1 } else { 0 };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn is_secret_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

/// Redact API keys, Bearer tokens, and authorization headers from diagnostic text.
pub fn redact_sensitive(input: &str) -> String {
    // Pass 1: redact `Bearer <token>` (case-insensitive).
    let mut pass1 = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if prev_ok
            && i + 7 <= bytes.len()
            && input.is_char_boundary(i)
            && input.is_char_boundary(i + 7)
            && input[i..i + 7].eq_ignore_ascii_case("bearer ")
        {
            pass1.push_str(&input[i..i + 7]);
            i += 7;
            while i < bytes.len() && bytes[i] == b' ' {
                pass1.push(' ');
                i += 1;
            }
            let start = i;
            while i < bytes.len() && is_secret_token_byte(bytes[i]) {
                i += 1;
            }
            if i > start {
                pass1.push_str("[REDACTED]");
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        pass1.push(ch);
        i += ch.len_utf8();
    }

    // Pass 2: redact known API key prefixes (`sk-`, `sk_`, `gsk_`, `xai-`, `AIza`, `hf_`,
    // `ghp_`, `gho_`, `ghu_`, `ghs_`, `github_pat_`) followed by >= 8 token chars.
    const PREFIXES: &[&str] = &[
        "github_pat_",
        "sk-",
        "sk_",
        "gsk_",
        "xai-",
        "AIza",
        "hf_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
    ];
    let mut pass2 = String::with_capacity(pass1.len());
    let b2 = pass1.as_bytes();
    let mut j = 0usize;
    while j < b2.len() {
        let prev_ok = j == 0 || !b2[j - 1].is_ascii_alphanumeric();
        let mut matched = false;
        if prev_ok && pass1.is_char_boundary(j) {
            for &pfx in PREFIXES {
                if pass1[j..].starts_with(pfx) {
                    let mut end = j + pfx.len();
                    while end < b2.len() && is_secret_token_byte(b2[end]) {
                        end += 1;
                    }
                    if end - (j + pfx.len()) >= 8 {
                        pass2.push_str("[REDACTED_KEY]");
                        j = end;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if matched {
            continue;
        }
        let ch = pass1[j..].chars().next().unwrap();
        pass2.push(ch);
        j += ch.len_utf8();
    }

    // Pass 3: redact key-value pairs like `"api_key": "..."`, `api_key=...`, `x-api-key: ...`.
    const KV_KEYS: &[&str] = &["x-api-key", "api_key", "api-key", "apikey", "authorization"];
    let mut out = String::with_capacity(pass2.len());
    let b3 = pass2.as_bytes();
    let mut k = 0usize;
    while k < b3.len() {
        let prev_ok = k == 0 || !b3[k - 1].is_ascii_alphanumeric();
        let mut matched = false;
        if prev_ok && pass2.is_char_boundary(k) {
            for &key in KV_KEYS {
                let klen = key.len();
                if k + klen <= b3.len()
                    && pass2.is_char_boundary(k + klen)
                    && pass2[k..k + klen].eq_ignore_ascii_case(key)
                {
                    let mut pos = k + klen;
                    // Optional closing quote on JSON key name.
                    if pos < b3.len() && matches!(b3[pos], b'"' | b'\'') {
                        pos += 1;
                    }
                    while pos < b3.len() && matches!(b3[pos], b' ' | b'\t') {
                        pos += 1;
                    }
                    if pos < b3.len() && matches!(b3[pos], b':' | b'=') {
                        pos += 1;
                        while pos < b3.len() && matches!(b3[pos], b' ' | b'\t') {
                            pos += 1;
                        }
                        let quote = if pos < b3.len() && matches!(b3[pos], b'"' | b'\'') {
                            let q = b3[pos];
                            pos += 1;
                            Some(q)
                        } else {
                            None
                        };
                        let val_start = pos;
                        let val_end = if let Some(q) = quote {
                            let mut e = pos;
                            while e < b3.len() && b3[e] != q && b3[e] != b'\n' && b3[e] != b'\r' {
                                e += 1;
                            }
                            e
                        } else {
                            let mut e = pos;
                            while e < b3.len()
                                && !b3[e].is_ascii_whitespace()
                                && !matches!(b3[e], b',' | b'}' | b']' | b';' | b'"' | b'\'')
                            {
                                e += 1;
                            }
                            e
                        };
                        if val_end > val_start {
                            let val_str = &pass2[val_start..val_end];
                            if !val_str.contains("[REDACTED")
                                && !val_str.eq_ignore_ascii_case("bearer")
                            {
                                out.push_str(&pass2[k..val_start]);
                                out.push_str("[REDACTED]");
                                k = val_end;
                                matched = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
        if matched {
            continue;
        }
        let ch = pass2[k..].chars().next().unwrap();
        out.push(ch);
        k += ch.len_utf8();
    }
    out
}

fn rotated_backup_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("crash.log");
    let rotated = format!("{name}.1");
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(rotated),
        _ => PathBuf::from(rotated),
    }
}

fn append_crash_entry_to(path: &Path, entry: &str, max_bytes: u64) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    if let Ok(meta) = fs::metadata(path) {
        let len = meta.len();
        if len > 0 && (len >= max_bytes || len.saturating_add(entry.len() as u64) > max_bytes) {
            let backup = rotated_backup_path(path);
            let _ = fs::remove_file(&backup);
            if rename_with_retry(path, &backup).is_err() {
                let _ = fs::File::create(path);
            }
        }
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(entry.as_bytes())?;
    file.flush()?;
    Ok(())
}

fn format_panic_entry(info: &PanicHookInfo<'_>) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let ts = format_utc_timestamp(secs);
    let version = crate::core::APP_VERSION;
    let pid = std::process::id();
    let thread_name = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_string();
    let location = match info.location() {
        Some(loc) => format!("{}:{}:{}", loc.file(), loc.line(), loc.column()),
        None => "<unknown>".to_string(),
    };
    let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    };
    let safe_msg = redact_sensitive(&payload).replace(['\r', '\n'], " ");
    format!(
        "[{ts}] v{version} pid={pid} thread={thread_name} location={location} panic={safe_msg}\n"
    )
}

/// Install a lightweight process-wide panic hook that appends an API-key-redacted crash record
/// to `%LOCALAPPDATA%\Bluefeather-Translator\logs\crash.log` (rotated around 512 KB).
///
/// Safe under `panic = "abort"` and idempotent if called more than once.
pub fn install_crash_hook() {
    CRASH_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let entry = format_panic_entry(info);
            let path = crash_log_path();
            let _ = append_crash_entry_to(&path, &entry, MAX_CRASH_LOG_BYTES);
            prev(info);
        }));
    });
}

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_NAME: &str = "Bluefeather-Translator";
const LEGACY_STARTUP_NAME: &str = "HyMT-Translate";
const STARTUP_LINK: &str = "蓝羽翻译.lnk";
const LEGACY_STARTUP_LINK: &str = "划词翻译.lnk";
const APPROVED_PREFIX: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved";

fn current_user_sid() -> Result<String, String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|_| "无法读取当前用户令牌。".to_string())?;
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            let _ = CloseHandle(token);
            return Err("无法读取当前用户 SID。".into());
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed,
        );
        let _ = CloseHandle(token);
        ok.map_err(|_| "无法读取当前用户 SID。".to_string())?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_str = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid_str)
            .map_err(|_| "无法转换用户 SID。".to_string())?;
        let out = sid_str.to_string().unwrap_or_default();
        let _ = LocalFree(HLOCAL(sid_str.0 as _));
        Ok(out)
    }
}

pub struct SingleInstance {
    pub is_primary: bool,
    mutex: HANDLE,
    show_event: HANDLE,
}

unsafe impl Send for SingleInstance {}

impl SingleInstance {
    pub fn acquire() -> Result<Self, String> {
        Self::acquire_with_wait(0)
    }

    pub fn acquire_with_wait(wait_ms: u32) -> Result<Self, String> {
        let sid = current_user_sid()?;
        let show_name = HSTRING::from(format!(r"Local\Bluefeather-Translator.{sid}.Show"));
        let mutex_name = HSTRING::from(format!(r"Local\Bluefeather-Translator.{sid}.Instance"));
        unsafe {
            let show_event = CreateEventW(None, false, false, &show_name)
                .map_err(|_| "无法创建单实例事件对象。".to_string())?;
            let mutex = match CreateMutexW(None, false, &mutex_name) {
                Ok(h) => h,
                Err(_) => {
                    let _ = CloseHandle(show_event);
                    return Err("无法创建单实例互斥体。".into());
                }
            };
            let wait = WaitForSingleObject(mutex, wait_ms);
            let is_primary = wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED;
            if !is_primary && wait != WAIT_TIMEOUT {
                let _ = CloseHandle(mutex);
                let _ = CloseHandle(show_event);
                return Err("无法检查应用运行实例。".into());
            }
            Ok(Self {
                is_primary,
                mutex,
                show_event,
            })
        }
    }

    pub fn notify_primary(&self) {
        if !self.show_event.is_invalid() {
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let _ = SetEvent(self.show_event);
            }
        }
    }

    /// Raw Win32 handle waited directly via `MsgWaitForMultipleObjects` (zero polling!).
    pub fn show_event_handle(&self) -> HANDLE {
        self.show_event
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            if !self.mutex.is_invalid() {
                if self.is_primary {
                    let _ = ReleaseMutex(self.mutex);
                }
                let _ = CloseHandle(self.mutex);
                self.mutex = HANDLE::default();
            }
            if !self.show_event.is_invalid() {
                let _ = CloseHandle(self.show_event);
                self.show_event = HANDLE::default();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// StartupRegistration (IShellLinkW + StartupApproved + legacy Run migration)
// ---------------------------------------------------------------------------

pub struct StartupRegistration {
    pub executable: PathBuf,
    pub arguments: String,
    pub command: String,
}

impl StartupRegistration {
    pub fn current() -> Self {
        let exe = std::env::current_exe()
            .unwrap_or_else(|_| PathBuf::from("Bluefeather-Translator.exe"));
        let arguments = "--background".to_string();
        let command = format!("\"{}\" {}", exe.display(), arguments);
        Self {
            executable: exe,
            arguments,
            command,
        }
    }

    fn startup_folder() -> Result<PathBuf, String> {
        unsafe {
            let ptr = SHGetKnownFolderPath(
                &FOLDERID_Startup,
                KF_FLAG_DONT_VERIFY,
                HANDLE::default(),
            )
            .map_err(|_| "查找 Windows 启动文件夹失败。".to_string())?;
            let s = ptr.to_string().unwrap_or_default();
            CoTaskMemFree(Some(ptr.0 as *const c_void));
            Ok(PathBuf::from(s))
        }
    }

    fn shortcut_path(&self) -> Result<PathBuf, String> {
        Ok(Self::startup_folder()?.join(STARTUP_LINK))
    }

    fn read_reg_string(subkey: &str, name: &str) -> Option<String> {
        unsafe {
            let mut hkey = HKEY::default();
            let sub_w = HSTRING::from(subkey);
            if RegOpenKeyExW(HKEY_CURRENT_USER, &sub_w, 0, KEY_QUERY_VALUE, &mut hkey).is_err() {
                return None;
            }
            let name_w = HSTRING::from(name);
            let mut kind = REG_VALUE_TYPE::default();
            let mut size = 0u32;
            let ok = RegQueryValueExW(hkey, &name_w, None, Some(&mut kind), None, Some(&mut size))
                .is_ok();
            if !ok || kind != REG_SZ || size == 0 {
                let _ = RegCloseKey(hkey);
                return None;
            }
            let mut buf = vec![0u16; (size as usize).div_ceil(2)];
            let ok = RegQueryValueExW(
                hkey,
                &name_w,
                None,
                Some(&mut kind),
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut size),
            )
            .is_ok();
            let _ = RegCloseKey(hkey);
            if !ok {
                return None;
            }
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]))
        }
    }

    fn read_reg_bytes(subkey: &str, name: &str) -> Option<Vec<u8>> {
        unsafe {
            let mut hkey = HKEY::default();
            let sub_w = HSTRING::from(subkey);
            if RegOpenKeyExW(HKEY_CURRENT_USER, &sub_w, 0, KEY_QUERY_VALUE, &mut hkey).is_err() {
                return None;
            }
            let name_w = HSTRING::from(name);
            let mut kind = REG_VALUE_TYPE::default();
            let mut size = 0u32;
            let ok = RegQueryValueExW(hkey, &name_w, None, Some(&mut kind), None, Some(&mut size))
                .is_ok();
            if !ok || kind != REG_BINARY || size == 0 {
                let _ = RegCloseKey(hkey);
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            let ok = RegQueryValueExW(
                hkey,
                &name_w,
                None,
                Some(&mut kind),
                Some(buf.as_mut_ptr()),
                Some(&mut size),
            )
            .is_ok();
            let _ = RegCloseKey(hkey);
            if ok { Some(buf) } else { None }
        }
    }

    fn delete_reg_value(subkey: &str, name: &str) {
        unsafe {
            let mut hkey = HKEY::default();
            let sub_w = HSTRING::from(subkey);
            if RegOpenKeyExW(HKEY_CURRENT_USER, &sub_w, 0, KEY_SET_VALUE, &mut hkey).is_ok() {
                let name_w = HSTRING::from(name);
                let _ = RegDeleteValueW(hkey, &name_w);
                let _ = RegCloseKey(hkey);
            }
        }
    }

    fn disabled_by_windows(group: &str, name: &str) -> bool {
        Self::read_reg_bytes(&format!(r"{APPROVED_PREFIX}\{group}"), name)
            .is_some_and(|b| b.len() >= 4 && (b[0] & 1) != 0)
    }

    fn is_packaged_app(target: &str, args: &str) -> bool {
        let p = Path::new(target);
        p.is_absolute()
            && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.eq_ignore_ascii_case("bluefeather-translator.exe")
                    || n.eq_ignore_ascii_case("hymt-translate.exe")
            })
            && args == "--background"
    }

    fn matches(&self, target: &str, args: &str) -> bool {
        target.eq_ignore_ascii_case(&self.executable.to_string_lossy())
            && args.eq_ignore_ascii_case(&self.arguments)
    }

    fn matches_legacy(&self, any_packaged: bool) -> bool {
        for name in [STARTUP_NAME, LEGACY_STARTUP_NAME] {
            let Some(val) = Self::read_reg_string(RUN_KEY, name) else {
                continue;
            };
            if val.eq_ignore_ascii_case(&self.command) {
                return true;
            }
            if any_packaged {
                if let Some(rest) = val.strip_prefix('"') {
                    if let Some((target, args)) = rest.split_once("\" ") {
                        if Self::is_packaged_app(target, args) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    fn read_shortcut(path: &Path) -> (String, String) {
        if !path.is_file() {
            return (String::new(), String::new());
        }
        unsafe {
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let need_uninit = hr.is_ok();
            let res = (|| -> windows::core::Result<(String, String)> {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                let persist: IPersistFile = link.cast()?;
                let path_w = HSTRING::from(path.as_os_str());
                persist.Load(&path_w, STGM(0))?;
                let mut target_buf = vec![0u16; 1024];
                let mut args_buf = vec![0u16; 1024];
                link.GetPath(&mut target_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
                link.GetArguments(&mut args_buf)?;
                let t_end = target_buf.iter().position(|&c| c == 0).unwrap_or(0);
                let a_end = args_buf.iter().position(|&c| c == 0).unwrap_or(0);
                Ok((
                    String::from_utf16_lossy(&target_buf[..t_end]),
                    String::from_utf16_lossy(&args_buf[..a_end]),
                ))
            })();
            if need_uninit {
                CoUninitialize();
            }
            res.unwrap_or_default()
        }
    }

    fn write_shortcut(path: &Path, exe: &Path, args: &str) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|_| "无法访问启动文件夹。".to_string())?;
        }
        let temp = path.with_extension("tmp");
        unsafe {
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let need_uninit = hr.is_ok();
            let res = (|| -> windows::core::Result<()> {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                let persist: IPersistFile = link.cast()?;
                let exe_w = HSTRING::from(exe.as_os_str());
                let args_w = HSTRING::from(args);
                let dir_w = HSTRING::from(exe.parent().unwrap_or(Path::new(".")).as_os_str());
                link.SetPath(&exe_w)?;
                link.SetArguments(&args_w)?;
                link.SetWorkingDirectory(&dir_w)?;
                link.SetDescription(w!("登录 Windows 后在通知区域运行蓝羽翻译"))?;
                let tmp_w = HSTRING::from(temp.as_os_str());
                persist.Save(&tmp_w, false)?;
                Ok(())
            })();
            if need_uninit {
                CoUninitialize();
            }
            if res.is_err() {
                let _ = std::fs::remove_file(&temp);
                return Err("保存 Windows 开机启动快捷方式失败。".into());
            }
        }
        if rename_with_retry(&temp, path).is_err() {
            let _ = std::fs::remove_file(&temp);
            return Err("替换 Windows 开机启动快捷方式失败。".into());
        }
        Ok(())
    }

    pub fn enabled(&self) -> bool {
        let Ok(shortcut) = self.shortcut_path() else {
            return false;
        };
        let (target, args) = Self::read_shortcut(&shortcut);
        self.matches(&target, &args) && !Self::disabled_by_windows("StartupFolder", STARTUP_LINK)
    }

    pub fn migrate_legacy(&self, installed: bool) -> Result<(), String> {
        let folder = Self::startup_folder()?;
        let shortcut = folder.join(STARTUP_LINK);
        let legacy_shortcut = folder.join(LEGACY_STARTUP_LINK);
        let (target, args) = Self::read_shortcut(&shortcut);
        let (old_target, old_args) = Self::read_shortcut(&legacy_shortcut);
        let legacy_run = self.matches_legacy(installed);

        if !target.is_empty() {
            if !self.matches(&target, &args) {
                if !installed || !Self::is_packaged_app(&target, &args) {
                    return Ok(());
                }
                Self::write_shortcut(&shortcut, &self.executable, &self.arguments)?;
            }
        } else if !old_target.is_empty() && Self::is_packaged_app(&old_target, &old_args) {
            if !Self::disabled_by_windows("StartupFolder", LEGACY_STARTUP_LINK) {
                Self::write_shortcut(&shortcut, &self.executable, &self.arguments)?;
            }
            let _ = std::fs::remove_file(&legacy_shortcut);
        } else if legacy_run
            && !Self::disabled_by_windows("Run", STARTUP_NAME)
            && !Self::disabled_by_windows("Run", LEGACY_STARTUP_NAME)
        {
            Self::write_shortcut(&shortcut, &self.executable, &self.arguments)?;
        } else {
            return Ok(());
        }
        if !old_target.is_empty() && Self::is_packaged_app(&old_target, &old_args) {
            let _ = std::fs::remove_file(&legacy_shortcut);
        }
        if legacy_run {
            Self::delete_reg_value(RUN_KEY, STARTUP_NAME);
            Self::delete_reg_value(RUN_KEY, LEGACY_STARTUP_NAME);
        }
        Ok(())
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        let folder = Self::startup_folder()?;
        let shortcut = folder.join(STARTUP_LINK);
        let legacy_shortcut = folder.join(LEGACY_STARTUP_LINK);
        let (target, args) = Self::read_shortcut(&shortcut);
        let (old_target, old_args) = Self::read_shortcut(&legacy_shortcut);
        if enabled {
            if !self.executable.is_file() {
                return Err("找不到用于开机启动的程序文件。".into());
            }
            if shortcut.exists()
                && !(self.matches(&target, &args) || Self::is_packaged_app(&target, &args))
            {
                return Err("启动文件夹中已有同名快捷方式。".into());
            }
            if !self.matches(&target, &args) {
                Self::write_shortcut(&shortcut, &self.executable, &self.arguments)?;
            }
            if Self::disabled_by_windows("StartupFolder", STARTUP_LINK) {
                Self::delete_reg_value(&format!(r"{APPROVED_PREFIX}\StartupFolder"), STARTUP_LINK);
            }
        } else {
            if self.matches(&target, &args) || Self::is_packaged_app(&target, &args) {
                let _ = std::fs::remove_file(&shortcut);
            }
        }
        if !old_target.is_empty() && Self::is_packaged_app(&old_target, &old_args) {
            let _ = std::fs::remove_file(&legacy_shortcut);
        }
        if self.matches_legacy(true) {
            Self::delete_reg_value(RUN_KEY, STARTUP_NAME);
            Self::delete_reg_value(RUN_KEY, LEGACY_STARTUP_NAME);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_utc_timestamp_formats_epoch_and_modern_dates() {
        assert_eq!(format_utc_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_timestamp(1_704_067_200), "2024-01-01T00:00:00Z");
        assert_eq!(format_utc_timestamp(1_797_230_087), "2026-12-14T06:34:47Z");
    }

    #[test]
    fn redact_sensitive_strips_api_keys_bearer_and_json_fields() {
        let raw = "请求失败 Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig \
                   key=sk-proj-1234567890abcdef {\"api_key\": \"AIzaSyA1234567890abcdef\"} \
                   normal=disk-1234567890 中文保留";
        let redacted = redact_sensitive(raw);
        assert!(!redacted.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!redacted.contains("sk-proj-1234567890abcdef"));
        assert!(!redacted.contains("AIzaSyA1234567890abcdef"));
        assert!(redacted.contains("Bearer [REDACTED]"));
        assert!(redacted.contains("[REDACTED_KEY]"));
        assert!(redacted.contains("disk-1234567890"));
        assert!(redacted.contains("中文保留"));

        let kv = "api_key=customsecret987654, x-api-key: my-secret-header-token";
        let kv_redacted = redact_sensitive(kv);
        assert!(!kv_redacted.contains("customsecret987654"));
        assert!(!kv_redacted.contains("my-secret-header-token"));
        assert!(kv_redacted.contains("api_key=[REDACTED]"));
        assert!(kv_redacted.contains("x-api-key: [REDACTED]"));
    }

    #[test]
    fn crash_log_appends_and_rotates_at_cap() {
        let dir = std::env::temp_dir().join(format!(
            "bf-crash-log-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let log = dir.join("logs").join("crash.log");
        let entry1 = format!("[t1] {}\n", "A".repeat(80));
        let entry2 = format!("[t2] {}\n", "B".repeat(80));
        let entry3 = format!("[t3] {}\n", "C".repeat(80));

        // Cap at 120 bytes so entry2 triggers rotation of entry1 to crash.log.1
        append_crash_entry_to(&log, &entry1, 120).unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), entry1);

        append_crash_entry_to(&log, &entry2, 120).unwrap();
        let backup = rotated_backup_path(&log);
        assert_eq!(fs::read_to_string(&backup).unwrap(), entry1);
        assert_eq!(fs::read_to_string(&log).unwrap(), entry2);

        append_crash_entry_to(&log, &entry3, 120).unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), entry2);
        assert_eq!(fs::read_to_string(&log).unwrap(), entry3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_with_retry_replaces_file_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "bf-rename-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let src = dir.join("a.tmp");
        let dst = dir.join("b.lnk");
        fs::write(&src, b"new-content").unwrap();
        fs::write(&dst, b"old-content").unwrap();
        rename_with_retry(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"new-content");
        assert!(!src.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_log_path_ends_with_logs_crash_log() {
        let p = crash_log_path();
        assert_eq!(p.file_name().and_then(|s| s.to_str()), Some("crash.log"));
        assert_eq!(
            p.parent().and_then(|d| d.file_name()).and_then(|s| s.to_str()),
            Some("logs")
        );
    }
}
