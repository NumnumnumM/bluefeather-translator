//! System light/dark mode detection, DWM Win11 styling (Mica, rounded corners,
//! matched caption), per-monitor DPI queries, and process image lookup.

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWINDOWATTRIBUTE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromPoint, HDC, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
    REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, SW_SHOWNORMAL};

#[derive(Debug, Clone, Copy)]
pub struct MonitorMetrics {
    pub bounds: RECT,
    pub work: RECT,
    pub dpi: u32,
}

impl MonitorMetrics {
    pub fn px(&self, logical: i32) -> i32 {
        ((logical as f64) * (self.dpi as f64) / 96.0).round() as i32
    }
}

pub fn scale_px(logical: i32, dpi: u32) -> i32 {
    ((logical as f64) * (dpi as f64) / 96.0).round() as i32
}

pub fn window_dpi(hwnd: HWND) -> u32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi >= 72 {
        dpi
    } else {
        96
    }
}

pub fn monitor_at(x: i32, y: i32) -> MonitorMetrics {
    unsafe {
        let mon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        monitor_metrics(mon)
    }
}

unsafe fn monitor_metrics(mon: HMONITOR) -> MonitorMetrics {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let _ = GetMonitorInfoW(mon, &mut info);
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
    MonitorMetrics {
        bounds: info.rcMonitor,
        work: info.rcWork,
        dpi: if dpi_x >= 72 { dpi_x } else { 96 },
    }
}

pub fn all_monitors() -> Vec<MonitorMetrics> {
    unsafe extern "system" fn enum_proc(
        mon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = &mut *(lparam.0 as *mut Vec<MonitorMetrics>);
        list.push(monitor_metrics(mon));
        BOOL(1)
    }
    let mut list = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(enum_proc),
            LPARAM(&mut list as *mut Vec<MonitorMetrics> as isize),
        );
    }
    list
}

/// Process-wide effective theme override: `0 = System`, `1 = Light`, `2 = Dark`.
static APP_THEME_OVERRIDE: AtomicU8 = AtomicU8::new(0);

const SYSTEM_DARK_UNINIT: u8 = 0;
const SYSTEM_DARK_LIGHT: u8 = 1;
const SYSTEM_DARK_DARK: u8 = 2;

/// Cached HKCU `AppsUseLightTheme` dark-mode state:
/// `0 = uninitialized`, `1 = Light`, `2 = Dark`.
static SYSTEM_DARK_MODE: AtomicU8 = AtomicU8::new(SYSTEM_DARK_UNINIT);

/// Return the effective dark-mode state, honoring manual Light/Dark overrides
/// set via [`sync_app_theme_mode`] and falling back to [`is_system_dark_mode`].
pub fn is_effective_dark_mode() -> bool {
    match APP_THEME_OVERRIDE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => is_system_dark_mode(),
    }
}

/// Query HKCU `AppsUseLightTheme` directly from the Windows registry.
fn query_system_dark_mode_registry() -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let mut data: u32 = 1;
        let mut size = std::mem::size_of::<u32>() as u32;
        let mut kind = REG_VALUE_TYPE::default();
        let ok = RegQueryValueExW(
            hkey,
            w!("AppsUseLightTheme"),
            None,
            Some(&mut kind),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut size),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        ok && kind == REG_DWORD && data == 0
    }
}

/// Re-read HKCU `AppsUseLightTheme` from the registry and update the atomic cache.
/// Called on `WM_SETTINGCHANGE` (`"ImmersiveColorSet"`) or explicit refresh.
pub fn refresh_system_dark_mode() -> bool {
    let dark = query_system_dark_mode_registry();
    SYSTEM_DARK_MODE.store(
        if dark {
            SYSTEM_DARK_DARK
        } else {
            SYSTEM_DARK_LIGHT
        },
        Ordering::Release,
    );
    dark
}

/// Return the cached Windows dark-mode state in O(1), lazily reading HKCU
/// `AppsUseLightTheme` once on first call until refreshed via [`refresh_system_dark_mode`].
pub fn is_system_dark_mode() -> bool {
    match SYSTEM_DARK_MODE.load(Ordering::Acquire) {
        SYSTEM_DARK_LIGHT => false,
        SYSTEM_DARK_DARK => true,
        _ => refresh_system_dark_mode(),
    }
}

pub fn rgb_to_colorref(rgb: u32) -> u32 {
    let r = (rgb >> 16) & 0xFF;
    let g = (rgb >> 8) & 0xFF;
    let b = rgb & 0xFF;
    (b << 16) | (g << 8) | r
}

/// Apply Win11 dark titlebar, rounded corners, matched caption color, and optional Mica backdrop.
pub fn decorate_window(
    hwnd: HWND,
    dark: bool,
    caption_rgb: Option<u32>,
    text_rgb: Option<u32>,
    compact: bool,
    mica: bool,
) {
    unsafe {
        let dark_val: u32 = if dark { 1 } else { 0 };
        // Attribute 20 (`DWMWA_USE_IMMERSIVE_DARK_MODE`) works on Win10 2004+ / Win11;
        // fall back to attribute 19 on Win10 1903-1909 builds when 20 fails.
        if DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .is_err()
        {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWINDOWATTRIBUTE(19),
                &dark_val as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
        }
        // DWMWCP_ROUND (2) for windows, DWMWCP_ROUNDSMALL (3) for compact popups
        let corner: u32 = if compact { 3 } else { 2 };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
        if let Some(cap) = caption_rgb {
            let colorref = rgb_to_colorref(cap);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWINDOWATTRIBUTE(35), // DWMWA_CAPTION_COLOR
                &colorref as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
        }
        if let Some(txt) = text_rgb {
            let colorref = rgb_to_colorref(txt);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWINDOWATTRIBUTE(36), // DWMWA_TEXT_COLOR
                &colorref as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
        }
        if mica {
            let backdrop: u32 = 2; // DWMSBT_MAINWINDOW (Mica)
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWINDOWATTRIBUTE(38), // DWMWA_SYSTEMBACKDROP_TYPE
                &backdrop as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
}

/// Set or hide (`None` -> `DWMWA_COLOR_NONE`) the Windows 11 DWM outer border ring.
pub fn set_window_border_color(hwnd: HWND, border_rgb: Option<u32>) {
    let val: u32 = match border_rgb {
        Some(rgb) => rgb_to_colorref(rgb),
        None => 0xFFFF_FFFE, // DWMWA_COLOR_NONE
    };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(34), // DWMWA_BORDER_COLOR
            &val as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[repr(C)]
struct RtlOsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

type FnRtlGetVersion = unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32;

static WINDOWS_VERSION: OnceLock<(u32, u32, u32)> = OnceLock::new();

/// Query the true Windows `(major, minor, build)` version directly from `ntdll.dll!RtlGetVersion`
/// (unaffected by compatibility shims).
pub fn windows_version() -> (u32, u32, u32) {
    *WINDOWS_VERSION.get_or_init(|| unsafe {
        let hmod = GetModuleHandleW(w!("ntdll.dll"))
            .or_else(|_| LoadLibraryW(w!("ntdll.dll")));
        let Ok(hmod) = hmod else {
            return (0, 0, 0);
        };
        let Some(proc_addr) = GetProcAddress(hmod, windows::core::s!("RtlGetVersion")) else {
            return (0, 0, 0);
        };
        let rtl_get_version: FnRtlGetVersion = std::mem::transmute(proc_addr);
        let mut info = RtlOsVersionInfoW {
            dw_os_version_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0u16; 128],
        };
        if rtl_get_version(&mut info) == 0 {
            (
                info.dw_major_version,
                info.dw_minor_version,
                info.dw_build_number,
            )
        } else {
            (0, 0, 0)
        }
    })
}

/// Undocumented `uxtheme.dll` ordinals `#133` (`AllowDarkModeForWindow`), `#135`
/// (`SetPreferredAppMode`), and `#136` (`FlushMenuThemes`) only have the stable 1903+
/// signatures on Windows 10 build 18362 and newer.
pub fn supports_uxtheme_dark_ordinals(major: u32, build: u32) -> bool {
    major > 10 || (major == 10 && build >= 18362)
}

type FnSetPreferredAppMode = unsafe extern "system" fn(i32) -> i32;
type FnFlushMenuThemes = unsafe extern "system" fn();
type FnAllowDarkModeForWindow = unsafe extern "system" fn(HWND, BOOL) -> BOOL;
type FnSetWindowTheme = unsafe extern "system" fn(HWND, PCWSTR, PCWSTR) -> i32;

struct UxThemeApi {
    set_preferred: Option<FnSetPreferredAppMode>,
    flush_menu: Option<FnFlushMenuThemes>,
    allow_dark: Option<FnAllowDarkModeForWindow>,
    set_theme: Option<FnSetWindowTheme>,
}

static UXTHEME: OnceLock<UxThemeApi> = OnceLock::new();

fn uxtheme() -> &'static UxThemeApi {
    UXTHEME.get_or_init(|| unsafe {
        let Ok(hmod) = LoadLibraryW(w!("uxtheme.dll")) else {
            return UxThemeApi {
                set_preferred: None,
                flush_menu: None,
                allow_dark: None,
                set_theme: None,
            };
        };
        let set_theme = GetProcAddress(hmod, windows::core::s!("SetWindowTheme"))
            .map(|p| std::mem::transmute::<_, FnSetWindowTheme>(p));

        let (major, _minor, build) = windows_version();
        if !supports_uxtheme_dark_ordinals(major, build) {
            return UxThemeApi {
                set_preferred: None,
                flush_menu: None,
                allow_dark: None,
                set_theme,
            };
        }

        // Ordinal 135: SetPreferredAppMode(AllowDark = 1, ForceDark = 2, ForceLight = 3)
        let set_preferred = GetProcAddress(hmod, windows::core::PCSTR(135usize as *const u8))
            .map(|p| std::mem::transmute::<_, FnSetPreferredAppMode>(p));
        if let Some(set_pref) = set_preferred {
            let initial_mode = match APP_THEME_OVERRIDE.load(Ordering::Relaxed) {
                1 => 3, // ForceLight
                2 => 2, // ForceDark
                _ => 1, // AllowDark
            };
            let _ = set_pref(initial_mode);
        }
        // Ordinal 136: FlushMenuThemes()
        let flush_menu = GetProcAddress(hmod, windows::core::PCSTR(136usize as *const u8))
            .map(|p| std::mem::transmute::<_, FnFlushMenuThemes>(p));
        // Ordinal 133: AllowDarkModeForWindow
        let allow_dark = GetProcAddress(hmod, windows::core::PCSTR(133usize as *const u8))
            .map(|p| std::mem::transmute::<_, FnAllowDarkModeForWindow>(p));
        UxThemeApi {
            set_preferred,
            flush_menu,
            allow_dark,
            set_theme,
        }
    })
}

/// Synchronize the effective app theme mode (`"light"`, `"dark"`, or `"system"`)
/// and immediately flush Win32 native popup menu themes via `uxtheme.dll`
/// ordinals `#135` (`SetPreferredAppMode`) and `#136` (`FlushMenuThemes`).
pub fn sync_app_theme_mode(mode: &str) {
    let (override_val, pref_mode) = match mode {
        "light" => (1u8, 3i32), // ForceLight
        "dark" => (2u8, 2i32),  // ForceDark
        _ => (0u8, 1i32),       // AllowDark
    };
    APP_THEME_OVERRIDE.store(override_val, Ordering::Relaxed);
    let api = uxtheme();
    unsafe {
        if let Some(set_pref) = api.set_preferred {
            let _ = set_pref(pref_mode);
        }
        if let Some(flush) = api.flush_menu {
            flush();
        }
    }
}

/// Enable native Windows 11 dark-mode scrollbars & controls (`DarkMode_Explorer`) on a child HWND.
pub fn apply_dark_control_theme(hwnd: HWND, dark: bool) {
    let api = uxtheme();
    unsafe {
        if let Some(allow) = api.allow_dark {
            let _ = allow(hwnd, BOOL(if dark { 1 } else { 0 }));
        }
        if let Some(set_theme) = api.set_theme {
            let theme = if dark && api.allow_dark.is_some() {
                w!("DarkMode_Explorer")
            } else {
                w!("Explorer")
            };
            let _ = set_theme(hwnd, theme, PCWSTR::null());
        }
    }
}

/// Return lowercased `.exe` filename owning `hwnd` (stack buffer, zero heap bloat).
pub fn application_name(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return String::new();
        }
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        if !ok || len == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default()
    }
}

pub fn open_shell_target(target: &str) -> bool {
    let target_w = HSTRING::from(target);
    let res = unsafe {
        ShellExecuteW(
            HWND::default(),
            w!("open"),
            &target_w,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    (res.0 as isize) > 32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static THEME_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn sync_app_theme_mode_controls_effective_dark_mode() {
        let _guard = THEME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        sync_app_theme_mode("dark");
        assert!(is_effective_dark_mode());

        sync_app_theme_mode("light");
        assert!(!is_effective_dark_mode());

        sync_app_theme_mode("system");
        assert_eq!(is_effective_dark_mode(), is_system_dark_mode());

        // Unknown values fall back to following the system theme.
        sync_app_theme_mode("invalid-mode");
        assert_eq!(is_effective_dark_mode(), is_system_dark_mode());
    }

    #[test]
    fn system_dark_mode_uses_atomic_cache_and_refreshes_on_demand() {
        let _guard = THEME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        sync_app_theme_mode("system");

        // Reset to uninitialized and confirm first call lazily populates cache from registry.
        SYSTEM_DARK_MODE.store(SYSTEM_DARK_UNINIT, Ordering::Release);
        let real = is_system_dark_mode();
        assert_eq!(
            SYSTEM_DARK_MODE.load(Ordering::Acquire),
            if real {
                SYSTEM_DARK_DARK
            } else {
                SYSTEM_DARK_LIGHT
            }
        );

        // Overwriting atomic cache is immediately reflected in O(1) without touching registry.
        SYSTEM_DARK_MODE.store(SYSTEM_DARK_DARK, Ordering::Release);
        assert!(is_system_dark_mode());
        assert!(is_effective_dark_mode());

        SYSTEM_DARK_MODE.store(SYSTEM_DARK_LIGHT, Ordering::Release);
        assert!(!is_system_dark_mode());
        assert!(!is_effective_dark_mode());

        // Explicit refresh restores the live registry value into the atomic cache.
        let refreshed = refresh_system_dark_mode();
        assert_eq!(refreshed, real);
        assert_eq!(is_system_dark_mode(), real);
    }

    #[test]
    fn rtl_get_version_and_uxtheme_ordinal_guard_check_build_18362() {
        let (major, _minor, build) = windows_version();
        assert!(major >= 10, "expected Windows 10+, got major={major}");
        assert!(build >= 10240, "expected valid Windows build, got {build}");

        // Pre-1903 builds (Win7, Win8.1, Win10 1607 LTSC, Win10 1809) MUST NOT load ordinals #133/#135/#136
        assert!(!supports_uxtheme_dark_ordinals(6, 7601));
        assert!(!supports_uxtheme_dark_ordinals(6, 9600));
        assert!(!supports_uxtheme_dark_ordinals(10, 14393));
        assert!(!supports_uxtheme_dark_ordinals(10, 17763));
        assert!(!supports_uxtheme_dark_ordinals(10, 18361));

        // Win10 1903 (18362)+ and Win11 (22000+) support them safely
        assert!(supports_uxtheme_dark_ordinals(10, 18362));
        assert!(supports_uxtheme_dark_ordinals(10, 19045));
        assert!(supports_uxtheme_dark_ordinals(10, 22631));
        assert!(supports_uxtheme_dark_ordinals(11, 1));
    }
}
