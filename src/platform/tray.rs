//! Native Windows notification-area (system tray) icon with `TaskbarCreated`
//! recovery and native context menu.

use crate::core::PRODUCT_NAME;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, LoadIconW,
    LoadImageW, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
    SetForegroundWindow, SetMenuDefaultItem, TrackPopupMenuEx, UnregisterClassW, HICON,
    IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, MSG, SM_CXSMICON, SM_CYSMICON, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_APP, WM_CANCELMODE, WM_CLOSE, WM_CONTEXTMENU, WM_LBUTTONUP, WM_NULL,
    WM_RBUTTONUP, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
};

const WM_TRAY: u32 = WM_APP + 65;
const WM_TRAY_SHUTDOWN: u32 = WM_APP + 66;
const WM_TRAY_UPDATE_TIP: u32 = WM_APP + 67;
const NIN_SELECT: u32 = 0x0400;
const NIN_KEYSELECT: u32 = 0x0401;
const ICON_ID: u32 = 1;

const MENU_OPEN: usize = 1;
const MENU_SCREENSHOT: usize = 2;
const MENU_STARTUP: usize = 3;
const MENU_EXIT: usize = 4;
const MENU_OCR_ONLY: usize = 5;
const MENU_VOCAB: usize = 6;
const MENU_SELECTION: usize = 7;
const MENU_SPOTLIGHT: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    Open,
    Spotlight,
    Screenshot,
    OcrOnly,
    OpenVocab,
    ToggleSelectionEnabled,
    ToggleStartup,
    Exit,
}

fn encode_tray_tip(tip: &str) -> [u16; 128] {
    let mut out = [0u16; 128];
    let mut idx = 0usize;
    let mut buf = [0u16; 2];
    for ch in tip.chars() {
        let encoded = ch.encode_utf16(&mut buf);
        if idx + encoded.len() > out.len() - 1 {
            break;
        }
        out[idx..idx + encoded.len()].copy_from_slice(encoded);
        idx += encoded.len();
    }
    out
}

struct TrayState {
    _hwnd: HWND,
    nid: NOTIFYICONDATAW,
    taskbar_created: u32,
    startup_enabled: Arc<AtomicBool>,
    selection_enabled: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    pending_tooltip: Arc<Mutex<String>>,
    callback: Arc<dyn Fn(TrayEvent)>,
}

thread_local! {
    static TRAY_STATE: std::cell::RefCell<Option<TrayState>> = const { std::cell::RefCell::new(None) };
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TRAY_SHUTDOWN || msg == WM_CLOSE {
        PostQuitMessage(0);
        return LRESULT(0);
    }

    if msg == WM_TRAY_UPDATE_TIP {
        let nid_copy = TRAY_STATE.with(|cell| {
            let Ok(mut borrow) = cell.try_borrow_mut() else {
                return None;
            };
            let state = borrow.as_mut()?;
            let next_tip = state
                .pending_tooltip
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            state.nid.szTip = encode_tray_tip(&next_tip);
            Some(state.nid)
        });
        if let Some(nid) = nid_copy {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
        return LRESULT(0);
    }

    let mut action: Option<TrayEvent> = None;
    let mut show_menu = false;
    let mut restore_icon = false;

    TRAY_STATE.with(|cell| {
        let Ok(borrow) = cell.try_borrow() else {
            return;
        };
        let Some(state) = borrow.as_ref() else {
            return;
        };
        if msg == state.taskbar_created && state.taskbar_created != 0 {
            restore_icon = true;
            return;
        }
        if msg == WM_TRAY {
            let ev = (lparam.0 & 0xFFFF) as u32;
            match ev {
                WM_LBUTTONUP | NIN_SELECT | NIN_KEYSELECT => {
                    action = Some(TrayEvent::Open);
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    show_menu = true;
                }
                _ => {}
            }
        }
    });

    if restore_icon {
        let nid_copy = TRAY_STATE.with(|cell| {
            cell.try_borrow()
                .ok()
                .and_then(|b| b.as_ref().map(|state| state.nid))
        });
        if let Some(nid) = nid_copy {
            if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
        }
        return LRESULT(0);
    }

    if show_menu {
        let (startup, selection) = TRAY_STATE
            .with(|c| {
                c.try_borrow().ok().and_then(|b| {
                    b.as_ref().map(|s| {
                        (
                            s.startup_enabled.load(Ordering::Relaxed),
                            s.selection_enabled.load(Ordering::Relaxed),
                        )
                    })
                })
            })
            .unwrap_or((false, true));
        if let Ok(menu) = CreatePopupMenu() {
            let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN, w!("打开蓝羽翻译"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_SPOTLIGHT, w!("聚光灯快译"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_SCREENSHOT, w!("截屏翻译"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_OCR_ONLY, w!("截屏识字（仅复制）"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_VOCAB, w!("生词本复习"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let sel_flags = if selection {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, sel_flags, MENU_SELECTION, w!("划词浮窗翻译"));
            let startup_flags = if startup {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, startup_flags, MENU_STARTUP, w!("开机自动启动"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT, w!("退出应用"));
            let _ = SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenuEx(
                menu,
                (TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON).0,
                pt.x,
                pt.y,
                hwnd,
                None,
            );
            let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);

            action = match cmd.0 as usize {
                MENU_OPEN => Some(TrayEvent::Open),
                MENU_SPOTLIGHT => Some(TrayEvent::Spotlight),
                MENU_SCREENSHOT => Some(TrayEvent::Screenshot),
                MENU_OCR_ONLY => Some(TrayEvent::OcrOnly),
                MENU_VOCAB => Some(TrayEvent::OpenVocab),
                MENU_SELECTION => Some(TrayEvent::ToggleSelectionEnabled),
                MENU_STARTUP => Some(TrayEvent::ToggleStartup),
                MENU_EXIT => Some(TrayEvent::Exit),
                _ => None,
            };
        }
    }

    if let Some(ev) = action {
        let cb = TRAY_STATE.with(|c| {
            c.try_borrow().ok().and_then(|b| {
                b.as_ref().and_then(|s| {
                    if s.shutting_down.load(Ordering::Acquire) {
                        None
                    } else {
                        Some(Arc::clone(&s.callback))
                    }
                })
            })
        });
        if let Some(cb) = cb {
            cb(ev);
        }
        return LRESULT(0);
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub struct TrayIcon {
    hwnd: isize,
    startup_enabled: Arc<AtomicBool>,
    selection_enabled: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    pending_tooltip: Arc<Mutex<String>>,
    worker: Option<JoinHandle<()>>,
}

impl TrayIcon {
    pub fn start<F>(
        icon_file: Option<std::path::PathBuf>,
        startup_enabled: bool,
        callback: F,
    ) -> Result<Self, String>
    where
        F: Fn(TrayEvent) + Send + 'static,
    {
        let startup_flag = Arc::new(AtomicBool::new(startup_enabled));
        let startup_bg = Arc::clone(&startup_flag);
        let selection_flag = Arc::new(AtomicBool::new(true));
        let selection_bg = Arc::clone(&selection_flag);
        let shutting_down = Arc::new(AtomicBool::new(false));
        let shutting_down_bg = Arc::clone(&shutting_down);
        let tooltip_cell = Arc::new(Mutex::new(PRODUCT_NAME.to_string()));
        let tooltip_bg = Arc::clone(&tooltip_cell);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();

        let worker = thread::Builder::new()
            .name("win32-tray".into())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let class_name = w!("BluefeatherTrayWindow");
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(tray_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: class_name,
                    ..Default::default()
                };
                let _ = RegisterClassExW(&wc);
                let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
                let hwnd = match CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    class_name,
                    w!("蓝羽翻译"),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    HWND::default(),
                    None,
                    hinst,
                    None,
                ) {
                    Ok(h) => h,
                    Err(_) => {
                        let _ = ready_tx.send(Err("无法创建通知区域窗口。".into()));
                        return;
                    }
                };

                // Prefer embedded resource icon ID 1, then external .ico file, then system default
                let cx = GetSystemMetrics(SM_CXSMICON).max(16);
                let cy = GetSystemMetrics(SM_CYSMICON).max(16);
                let mut owned_icon: Option<HICON> = None;
                // Resource ID 1 = MAKEINTRESOURCEW(1) (exact address 1, never alignment-derived 2).
                let res_id_1 = PCWSTR(std::ptr::without_provenance::<u16>(1));
                let res_icon = LoadImageW(hinst, res_id_1, IMAGE_ICON, cx, cy, LR_DEFAULTSIZE)
                    .ok()
                    .map(|h| HICON(h.0));
                let file_icon = if res_icon.is_none() {
                    icon_file.and_then(|p| {
                        let pw = HSTRING::from(p.as_os_str());
                        LoadImageW(None, &pw, IMAGE_ICON, cx, cy, LR_LOADFROMFILE)
                            .ok()
                            .map(|h| HICON(h.0))
                    })
                } else {
                    None
                };
                let icon = if let Some(h) = res_icon.or(file_icon) {
                    owned_icon = Some(h);
                    h
                } else {
                    LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
                };

                let mut nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: ICON_ID,
                    uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
                    uCallbackMessage: WM_TRAY,
                    hIcon: icon,
                    ..Default::default()
                };
                nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                nid.szTip = encode_tray_tip(PRODUCT_NAME);

                let mut added = false;
                for _ in 0..8 {
                    if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                        let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
                        added = true;
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(120));
                }
                if !added {
                    let _ = DestroyWindow(hwnd);
                    if let Some(h) = owned_icon {
                        let _ = DestroyIcon(h);
                    }
                    let _ = UnregisterClassW(class_name, hinst);
                    let _ = ready_tx.send(Err("无法添加任务栏通知区域图标。".into()));
                    return;
                }

                TRAY_STATE.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut() {
                        *g = Some(TrayState {
                            _hwnd: hwnd,
                            nid,
                            taskbar_created,
                            startup_enabled: startup_bg,
                            selection_enabled: selection_bg,
                            shutting_down: shutting_down_bg,
                            pending_tooltip: tooltip_bg,
                            callback: Arc::new(callback),
                        });
                    }
                });
                let _ = ready_tx.send(Ok(hwnd.0 as isize));

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }

                TRAY_STATE.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut() {
                        if let Some(state) = g.take() {
                            let _ = Shell_NotifyIconW(NIM_DELETE, &state.nid);
                        }
                    }
                });
                let _ = DestroyWindow(hwnd);
                if let Some(h) = owned_icon {
                    let _ = DestroyIcon(h);
                }
                let _ = UnregisterClassW(class_name, hinst);
            })
            .map_err(|_| "无法启动托盘线程。".to_string())?;

        let hwnd = ready_rx
            .recv()
            .map_err(|_| "任务栏通知区域初始化超时。".to_string())??;
        Ok(Self {
            hwnd,
            startup_enabled: startup_flag,
            selection_enabled: selection_flag,
            shutting_down,
            pending_tooltip: tooltip_cell,
            worker: Some(worker),
        })
    }

    pub fn set_startup_enabled(&self, enabled: bool) {
        self.startup_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn set_selection_enabled(&self, enabled: bool) {
        self.selection_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn set_tooltip(&self, tip: &str) {
        let effective = if tip.trim().is_empty() {
            PRODUCT_NAME
        } else {
            tip
        };
        if let Ok(mut guard) = self.pending_tooltip.lock() {
            if *guard == effective {
                return;
            }
            *guard = effective.to_string();
        }
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(self.hwnd as _),
                    WM_TRAY_UPDATE_TIP,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        if self.hwnd != 0 {
            unsafe {
                // Cancel any active TrackPopupMenuEx modal menu loop BEFORE closing so
                // shutting down while the tray menu is open never hangs `worker.join()`.
                let _ = PostMessageW(
                    HWND(self.hwnd as _),
                    WM_CANCELMODE,
                    WPARAM(0),
                    LPARAM(0),
                );
                let _ = PostMessageW(
                    HWND(self.hwnd as _),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_tray_tip_truncates_safely_within_127_utf16_units() {
        let short = encode_tray_tip("蓝羽翻译 · 云端");
        let end = short.iter().position(|&u| u == 0).unwrap();
        assert_eq!(String::from_utf16(&short[..end]).unwrap(), "蓝羽翻译 · 云端");

        // 126 ASCII chars + 1 emoji (2 UTF-16 code units): emoji must not be split across index 126..128.
        let boundary = format!("{}🚀", "a".repeat(126));
        let enc = encode_tray_tip(&boundary);
        assert_eq!(enc[126], 0);
        assert_eq!(enc[127], 0);
        let decoded = String::from_utf16(&enc[..126]).unwrap();
        assert_eq!(decoded, "a".repeat(126));

        // 200 CJK chars truncate cleanly at 127 + null terminator.
        let long = "译".repeat(200);
        let enc_long = encode_tray_tip(&long);
        assert_eq!(enc_long[127], 0);
        let decoded_long = String::from_utf16(&enc_long[..127]).unwrap();
        assert_eq!(decoded_long.chars().count(), 127);
    }

    #[test]
    fn tray_wnd_proc_does_not_panic_on_reentrant_borrow() {
        TRAY_STATE.with(|cell| {
            let _guard = cell.borrow_mut();
            unsafe {
                let res = tray_wnd_proc(HWND::default(), WM_TRAY_UPDATE_TIP, WPARAM(0), LPARAM(0));
                assert_eq!(res, LRESULT(0));
            }
        });
    }

    #[test]
    fn tray_wnd_proc_handles_wm_close_and_cancel_mode_cleanly() {
        // Run on a dedicated thread so PostQuitMessage(0) does not affect other tests' queues.
        std::thread::spawn(|| unsafe {
            let res_cancel = tray_wnd_proc(HWND::default(), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            assert_eq!(res_cancel, LRESULT(0));
            let res_close = tray_wnd_proc(HWND::default(), WM_CLOSE, WPARAM(0), LPARAM(0));
            assert_eq!(res_close, LRESULT(0));
        })
        .join()
        .unwrap();
    }
}
