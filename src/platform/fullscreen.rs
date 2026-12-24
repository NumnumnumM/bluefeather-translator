//! Fullscreen foreground application detection for auto-hiding the floating Quick Bar
//! and passing through mouse side buttons / double-tap modifier triggers during games,
//! fullscreen videos, and presentations.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetShellWindow, GetWindowRect, IsIconic,
    IsWindowVisible,
};

/// Pure geometry check: returns `true` when `win_rc` completely covers `mon_bounds`
/// (and both rectangles have positive width and height).
pub fn is_rect_covering_monitor(win_rc: RECT, mon_bounds: RECT) -> bool {
    if mon_bounds.right <= mon_bounds.left || mon_bounds.bottom <= mon_bounds.top {
        return false;
    }
    if win_rc.right <= win_rc.left || win_rc.bottom <= win_rc.top {
        return false;
    }
    win_rc.left <= mon_bounds.left
        && win_rc.top <= mon_bounds.top
        && win_rc.right >= mon_bounds.right
        && win_rc.bottom >= mon_bounds.bottom
}

/// Returns `true` if `class_name` belongs to Windows desktop/taskbar shell chrome
/// that naturally spans a monitor and must never be treated as a fullscreen app.
pub fn is_excluded_shell_class(class_name: &str) -> bool {
    class_name.eq_ignore_ascii_case("Shell_TrayWnd")
        || class_name.eq_ignore_ascii_case("Shell_SecondaryTrayWnd")
        || class_name.eq_ignore_ascii_case("Progman")
        || class_name.eq_ignore_ascii_case("WorkerW")
}

#[inline]
fn eq_utf16_ascii_case(wide: &[u16], ascii: &[u8]) -> bool {
    wide.len() == ascii.len()
        && wide
            .iter()
            .zip(ascii.iter())
            .all(|(&w, &a)| w <= 0x7F && (w as u8).eq_ignore_ascii_case(&a))
}

fn is_excluded_shell_class_utf16(wide: &[u16]) -> bool {
    eq_utf16_ascii_case(wide, b"Shell_TrayWnd")
        || eq_utf16_ascii_case(wide, b"Shell_SecondaryTrayWnd")
        || eq_utf16_ascii_case(wide, b"Progman")
        || eq_utf16_ascii_case(wide, b"WorkerW")
}

/// Detect whether the current foreground application is running fullscreen
/// (exclusive Direct3D game, presentation mode, or borderless fullscreen window),
/// and refresh the O(1) atomic fullscreen cache read by `WH_MOUSE_LL`.
///
/// Any HWND listed in `ignore_hwnds` (e.g. our own overlay or floating windows)
/// is never treated as a fullscreen blocker.
pub fn is_foreground_fullscreen(ignore_hwnds: &[HWND]) -> bool {
    let active = detect_foreground_fullscreen(ignore_hwnds);
    crate::platform::mouse_hook::set_foreground_fullscreen(active);
    active
}

/// Return the most recently cached foreground fullscreen state (O(1) atomic load,
/// safe inside low-level hooks without Explorer RPC).
pub fn is_foreground_fullscreen_cached() -> bool {
    crate::platform::mouse_hook::is_foreground_fullscreen_cached()
}

fn detect_foreground_fullscreen(ignore_hwnds: &[HWND]) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() && ignore_hwnds.contains(&fg) {
            return false;
        }

        // 1. OS-level notification state: catches exclusive D3D games, presentation mode,
        //    and Win32 fullscreen apps reported directly by Explorer.
        if let Ok(state) = SHQueryUserNotificationState() {
            if state == QUNS_BUSY
                || state == QUNS_RUNNING_D3D_FULL_SCREEN
                || state == QUNS_PRESENTATION_MODE
            {
                return true;
            }
        }

        // 2. Geometry check: catches borderless fullscreen games & browser/media fullscreen
        //    videos that keep `QUNS_ACCEPTS_NOTIFICATIONS`.
        if fg.0.is_null() {
            return false;
        }
        if fg == GetDesktopWindow() || fg == GetShellWindow() {
            return false;
        }
        if IsIconic(fg).as_bool() || !IsWindowVisible(fg).as_bool() {
            return false;
        }

        let mut class_buf = [0u16; 64];
        let class_len = GetClassNameW(fg, &mut class_buf);
        if class_len > 0 && is_excluded_shell_class_utf16(&class_buf[..class_len as usize]) {
            return false;
        }

        let mut win_rc = RECT::default();
        if GetWindowRect(fg, &mut win_rc).is_err() {
            return false;
        }

        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        if mon.0.is_null() {
            return false;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(mon, &mut info).as_bool() {
            return false;
        }

        is_rect_covering_monitor(win_rc, info.rcMonitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_covering_monitor_handles_exact_overscan_maximized_and_degenerate() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(is_rect_covering_monitor(mon, mon));
        assert!(is_rect_covering_monitor(
            RECT {
                left: -2,
                top: -2,
                right: 1922,
                bottom: 1082,
            },
            mon
        ));
        // Maximized window with 48px taskbar (invisible DWM border overscan on sides, shorter bottom)
        assert!(!is_rect_covering_monitor(
            RECT {
                left: -8,
                top: -8,
                right: 1928,
                bottom: 1040,
            },
            mon
        ));
        // Secondary monitor with negative coordinates
        let mon_left = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        assert!(is_rect_covering_monitor(mon_left, mon_left));
        // Degenerate rects
        assert!(!is_rect_covering_monitor(
            RECT::default(),
            mon
        ));
        assert!(!is_rect_covering_monitor(
            mon,
            RECT::default()
        ));
    }

    #[test]
    fn excluded_shell_classes_match_case_insensitively() {
        assert!(is_excluded_shell_class("Shell_TrayWnd"));
        assert!(is_excluded_shell_class("shell_traywnd"));
        assert!(is_excluded_shell_class("Shell_SecondaryTrayWnd"));
        assert!(is_excluded_shell_class("Progman"));
        assert!(is_excluded_shell_class("WorkerW"));
        assert!(!is_excluded_shell_class("Chrome_WidgetWin_1"));
        assert!(!is_excluded_shell_class(""));

        let to_u16 = |s: &str| -> Vec<u16> { s.encode_utf16().collect() };
        assert!(is_excluded_shell_class_utf16(&to_u16("Shell_TrayWnd")));
        assert!(is_excluded_shell_class_utf16(&to_u16("SHELL_TRAYWND")));
        assert!(is_excluded_shell_class_utf16(&to_u16("Shell_SecondaryTrayWnd")));
        assert!(is_excluded_shell_class_utf16(&to_u16("progman")));
        assert!(is_excluded_shell_class_utf16(&to_u16("WorkerW")));
        assert!(!is_excluded_shell_class_utf16(&to_u16("Chrome_WidgetWin_1")));
        assert!(!is_excluded_shell_class_utf16(&to_u16("Shell_TrayWnd2")));
        assert!(!is_excluded_shell_class_utf16(&to_u16("桌面")));
        assert!(!is_excluded_shell_class_utf16(&[]));
    }
}
