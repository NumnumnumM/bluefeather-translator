//! Single-instance Win32 coordination (exact mutex/event contract with Inno Setup)
//! and Windows Startup folder `.lnk` registration with legacy `Run` migration.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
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
        if std::fs::rename(&temp, path).is_err() {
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
