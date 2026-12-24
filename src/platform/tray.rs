//! Native Windows notification-area (system tray) icon with `TaskbarCreated`
//! recovery and native context menu.

use crate::core::PRODUCT_NAME;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, KillTimer,
    LoadIconW, LoadImageW, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
    SetForegroundWindow, SetMenuDefaultItem, SetTimer, TrackPopupMenuEx, UnregisterClassW, HICON,
    IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, MSG, SM_CXSMICON, SM_CYSMICON, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_APP, WM_CANCELMODE, WM_CLOSE, WM_CONTEXTMENU, WM_LBUTTONUP, WM_MBUTTONUP,
    WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
};

const WM_TRAY: u32 = WM_APP + 65;
const WM_TRAY_SHUTDOWN: u32 = WM_APP + 66;
const WM_TRAY_UPDATE_TIP: u32 = WM_APP + 67;
const TIMER_TRAY_NIM_RETRY: usize = 1;
const TRAY_NIM_RETRY_INTERVAL_MS: u32 = 250;
const TRAY_NIM_MAX_RETRIES: u8 = 12;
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
const MENU_OCR_FORMULA: usize = 9;
const MENU_QUICK_BAR: usize = 10;

/// Window (ms) within which paired `WM_LBUTTONUP` + `NIN_SELECT` events under
/// `NOTIFYICON_VERSION_4` are collapsed into a single left-click trigger.
pub const TRAY_SELECT_DEDUP_MS: u64 = 120;

/// Returns `true` when a second primary-select notification (`WM_LBUTTONUP` / `NIN_SELECT`)
/// arrives within [`TRAY_SELECT_DEDUP_MS`] (120ms) of the previous one and should be deduplicated.
pub fn should_dedup_tray_select(last_ms: u64, now_ms: u64) -> bool {
    now_ms >= last_ms && (now_ms - last_ms) <= TRAY_SELECT_DEDUP_MS
}

fn tray_monotonic_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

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

/// Quick-trigger tray events delivered via [`TrayIcon::set_quick_event_handler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayQuickEvent {
    LeftClick,
    MiddleClick,
    OcrFormula,
    ToggleQuickBar,
}

type TrayQuickCallback = Arc<dyn Fn(TrayQuickEvent) + Send + Sync>;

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
    icon_added: bool,
    nim_retries_left: u8,
    taskbar_created: u32,
    startup_enabled: Arc<AtomicBool>,
    selection_enabled: Arc<AtomicBool>,
    quick_bar_enabled: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    pending_tooltip: Arc<Mutex<String>>,
    callback: Arc<dyn Fn(TrayEvent)>,
    quick_callback: Arc<Mutex<Option<TrayQuickCallback>>>,
    last_left_click_ms: Option<u64>,
}

/// Pure state transition for non-blocking `SetTimer` `NIM_ADD` retries.
/// Returns `(next_icon_added, next_retries_left, should_kill_timer)`.
fn advance_nim_retry_state(icon_added: bool, retries_left: u8, add_ok: bool) -> (bool, u8, bool) {
    if icon_added || add_ok {
        (true, 0, true)
    } else if retries_left <= 1 {
        (false, 0, true)
    } else {
        (false, retries_left - 1, false)
    }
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
        let _ = KillTimer(hwnd, TIMER_TRAY_NIM_RETRY);
        PostQuitMessage(0);
        return LRESULT(0);
    }

    if msg == WM_TIMER && wparam.0 == TIMER_TRAY_NIM_RETRY {
        let retry_target = TRAY_STATE.with(|cell| {
            let Ok(borrow) = cell.try_borrow() else {
                return None;
            };
            let state = borrow.as_ref()?;
            Some((state.nid, state.icon_added, state.nim_retries_left))
        });
        if let Some((nid, already_added, retries_left)) = retry_target {
            if already_added || retries_left == 0 {
                let _ = KillTimer(hwnd, TIMER_TRAY_NIM_RETRY);
                return LRESULT(0);
            }
            let add_ok = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
            if add_ok {
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
            }
            let (next_added, next_left, kill_timer) =
                advance_nim_retry_state(already_added, retries_left, add_ok);
            TRAY_STATE.with(|cell| {
                if let Ok(mut borrow) = cell.try_borrow_mut() {
                    if let Some(state) = borrow.as_mut() {
                        state.icon_added = next_added;
                        state.nim_retries_left = next_left;
                    }
                }
            });
            if kill_timer {
                let _ = KillTimer(hwnd, TIMER_TRAY_NIM_RETRY);
            }
        }
        return LRESULT(0);
    }

    if msg == WM_TRAY_UPDATE_TIP {
        let tip_target = TRAY_STATE.with(|cell| {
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
            Some((state.nid, state.icon_added))
        });
        if let Some((nid, was_added)) = tip_target {
            if was_added {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            } else if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
                let _ = KillTimer(hwnd, TIMER_TRAY_NIM_RETRY);
                TRAY_STATE.with(|cell| {
                    if let Ok(mut borrow) = cell.try_borrow_mut() {
                        if let Some(state) = borrow.as_mut() {
                            state.icon_added = true;
                            state.nim_retries_left = 0;
                        }
                    }
                });
            }
        }
        return LRESULT(0);
    }

    let mut action: Option<TrayEvent> = None;
    let mut quick_action: Option<TrayQuickEvent> = None;
    let mut show_menu = false;
    let mut restore_icon = false;

    TRAY_STATE.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return;
        };
        let Some(state) = borrow.as_mut() else {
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
                    let now_ms = tray_monotonic_ms();
                    if state
                        .last_left_click_ms
                        .is_some_and(|last| should_dedup_tray_select(last, now_ms))
                    {
                        return;
                    }
                    state.last_left_click_ms = Some(now_ms);
                    let has_quick = state
                        .quick_callback
                        .lock()
                        .map(|g| g.is_some())
                        .unwrap_or(false);
                    if has_quick {
                        quick_action = Some(TrayQuickEvent::LeftClick);
                    } else {
                        action = Some(TrayEvent::Open);
                    }
                }
                WM_MBUTTONUP => {
                    let has_quick = state
                        .quick_callback
                        .lock()
                        .map(|g| g.is_some())
                        .unwrap_or(false);
                    if has_quick {
                        quick_action = Some(TrayQuickEvent::MiddleClick);
                    }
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
            let added = if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                true
            } else {
                Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool()
            };
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
            if added {
                let _ = KillTimer(hwnd, TIMER_TRAY_NIM_RETRY);
                TRAY_STATE.with(|cell| {
                    if let Ok(mut borrow) = cell.try_borrow_mut() {
                        if let Some(state) = borrow.as_mut() {
                            state.icon_added = true;
                            state.nim_retries_left = 0;
                        }
                    }
                });
            }
        }
        return LRESULT(0);
    }

    if show_menu {
        let (startup, selection, quick_bar) = TRAY_STATE
            .with(|c| {
                c.try_borrow().ok().and_then(|b| {
                    b.as_ref().map(|s| {
                        (
                            s.startup_enabled.load(Ordering::Relaxed),
                            s.selection_enabled.load(Ordering::Relaxed),
                            s.quick_bar_enabled.load(Ordering::Relaxed),
                        )
                    })
                })
            })
            .unwrap_or((false, true, true));
        if let Ok(menu) = CreatePopupMenu() {
            let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN, w!("打开蓝羽翻译"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_SPOTLIGHT, w!("聚光灯快译"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_SCREENSHOT, w!("截屏翻译"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_OCR_FORMULA, w!("公式识别 (LaTeX)"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_OCR_ONLY, w!("截屏识字（仅复制）"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_VOCAB, w!("生词本复习"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let qb_flags = if quick_bar {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, qb_flags, MENU_QUICK_BAR, w!("悬浮快捷栏"));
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

            match cmd.0 as usize {
                MENU_OPEN => action = Some(TrayEvent::Open),
                MENU_SPOTLIGHT => action = Some(TrayEvent::Spotlight),
                MENU_SCREENSHOT => action = Some(TrayEvent::Screenshot),
                MENU_OCR_FORMULA => quick_action = Some(TrayQuickEvent::OcrFormula),
                MENU_OCR_ONLY => action = Some(TrayEvent::OcrOnly),
                MENU_VOCAB => action = Some(TrayEvent::OpenVocab),
                MENU_QUICK_BAR => quick_action = Some(TrayQuickEvent::ToggleQuickBar),
                MENU_SELECTION => action = Some(TrayEvent::ToggleSelectionEnabled),
                MENU_STARTUP => action = Some(TrayEvent::ToggleStartup),
                MENU_EXIT => action = Some(TrayEvent::Exit),
                _ => {}
            }
        }
    }

    if let Some(qev) = quick_action {
        let qcb = TRAY_STATE.with(|c| {
            c.try_borrow().ok().and_then(|b| {
                b.as_ref().and_then(|s| {
                    if s.shutting_down.load(Ordering::Acquire) {
                        None
                    } else {
                        s.quick_callback
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref().map(Arc::clone))
                    }
                })
            })
        });
        if let Some(qcb) = qcb {
            qcb(qev);
        }
        return LRESULT(0);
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
    quick_bar_enabled: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    pending_tooltip: Arc<Mutex<String>>,
    quick_callback: Arc<Mutex<Option<TrayQuickCallback>>>,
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
        let quick_bar_flag = Arc::new(AtomicBool::new(true));
        let quick_bar_bg = Arc::clone(&quick_bar_flag);
        let shutting_down = Arc::new(AtomicBool::new(false));
        let shutting_down_bg = Arc::clone(&shutting_down);
        let tooltip_cell = Arc::new(Mutex::new(PRODUCT_NAME.to_string()));
        let tooltip_bg = Arc::clone(&tooltip_cell);
        let quick_cb_cell: Arc<Mutex<Option<TrayQuickCallback>>> = Arc::new(Mutex::new(None));
        let quick_cb_bg = Arc::clone(&quick_cb_cell);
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

                // Attempt immediate NIM_ADD once (0ms). If Explorer's notification area is not
                // ready yet (common during `--background` login autostart), never block startup
                // with `thread::sleep(120ms)` loops; schedule non-blocking `SetTimer` retries
                // alongside `TaskbarCreated` recovery.
                let added = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
                let nim_retries_left = if added {
                    let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
                    0
                } else {
                    TRAY_NIM_MAX_RETRIES
                };

                TRAY_STATE.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut() {
                        *g = Some(TrayState {
                            _hwnd: hwnd,
                            nid,
                            icon_added: added,
                            nim_retries_left,
                            taskbar_created,
                            startup_enabled: startup_bg,
                            selection_enabled: selection_bg,
                            quick_bar_enabled: quick_bar_bg,
                            shutting_down: shutting_down_bg,
                            pending_tooltip: tooltip_bg,
                            callback: Arc::new(callback),
                            quick_callback: quick_cb_bg,
                            last_left_click_ms: None,
                        });
                    }
                });
                if !added {
                    let _ = SetTimer(
                        hwnd,
                        TIMER_TRAY_NIM_RETRY,
                        TRAY_NIM_RETRY_INTERVAL_MS,
                        None,
                    );
                }
                let _ = ready_tx.send(Ok(hwnd.0 as isize));

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }

                let _ = KillTimer(hwnd, TIMER_TRAY_NIM_RETRY);
                TRAY_STATE.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut() {
                        if let Some(state) = g.take() {
                            if state.icon_added {
                                let _ = Shell_NotifyIconW(NIM_DELETE, &state.nid);
                            }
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
            quick_bar_enabled: quick_bar_flag,
            shutting_down,
            pending_tooltip: tooltip_cell,
            quick_callback: quick_cb_cell,
            worker: Some(worker),
        })
    }

    pub fn set_startup_enabled(&self, enabled: bool) {
        self.startup_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn set_selection_enabled(&self, enabled: bool) {
        self.selection_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Update the checkmark on the「悬浮快捷栏」tray context-menu item.
    pub fn set_quick_bar_checked(&self, enabled: bool) {
        self.quick_bar_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Install a handler for quick-trigger tray events (`LeftClick`, `MiddleClick`,
    /// `OcrFormula`, `ToggleQuickBar`). While installed, primary tray clicks are
    /// deduplicated across `WM_LBUTTONUP` / `NIN_SELECT` and dispatched as
    /// [`TrayQuickEvent::LeftClick`] instead of [`TrayEvent::Open`].
    pub fn set_quick_event_handler<F>(&self, cb: F)
    where
        F: Fn(TrayQuickEvent) + Send + Sync + 'static,
    {
        if let Ok(mut guard) = self.quick_callback.lock() {
            *guard = Some(Arc::new(cb));
        }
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

    #[test]
    fn tray_wnd_proc_dedups_left_click_and_dispatches_middle_click_and_legacy_fallback() {
        std::thread::spawn(|| {
            let legacy_events = Arc::new(Mutex::new(Vec::<TrayEvent>::new()));
            let legacy_bg = Arc::clone(&legacy_events);
            let quick_events = Arc::new(Mutex::new(Vec::<TrayQuickEvent>::new()));
            let quick_bg = Arc::clone(&quick_events);
            let quick_cb_slot: Arc<Mutex<Option<TrayQuickCallback>>> = Arc::new(Mutex::new(None));

            TRAY_STATE.with(|cell| {
                *cell.borrow_mut() = Some(TrayState {
                    _hwnd: HWND::default(),
                    nid: NOTIFYICONDATAW::default(),
                    icon_added: true,
                    nim_retries_left: 0,
                    taskbar_created: 0,
                    startup_enabled: Arc::new(AtomicBool::new(false)),
                    selection_enabled: Arc::new(AtomicBool::new(true)),
                    quick_bar_enabled: Arc::new(AtomicBool::new(true)),
                    shutting_down: Arc::new(AtomicBool::new(false)),
                    pending_tooltip: Arc::new(Mutex::new(String::new())),
                    callback: Arc::new(move |ev| {
                        legacy_bg.lock().unwrap().push(ev);
                    }),
                    quick_callback: Arc::clone(&quick_cb_slot),
                    last_left_click_ms: None,
                });
            });

            // 1. Without a quick handler, WM_LBUTTONUP + paired NIN_SELECT fires TrayEvent::Open ONCE.
            unsafe {
                let _ = tray_wnd_proc(HWND::default(), WM_TRAY, WPARAM(0), LPARAM(WM_LBUTTONUP as isize));
                let _ = tray_wnd_proc(HWND::default(), WM_TRAY, WPARAM(0), LPARAM(NIN_SELECT as isize));
            }
            assert_eq!(*legacy_events.lock().unwrap(), vec![TrayEvent::Open]);
            assert!(quick_events.lock().unwrap().is_empty());

            // 2. Install quick handler & reset dedup timestamp to simulate a fresh click.
            *quick_cb_slot.lock().unwrap() = Some(Arc::new(move |qev| {
                quick_bg.lock().unwrap().push(qev);
            }));
            TRAY_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.last_left_click_ms = None;
                }
            });

            // Paired WM_LBUTTONUP + NIN_SELECT dispatches TrayQuickEvent::LeftClick ONCE;
            // WM_MBUTTONUP dispatches TrayQuickEvent::MiddleClick.
            unsafe {
                let _ = tray_wnd_proc(HWND::default(), WM_TRAY, WPARAM(0), LPARAM(WM_LBUTTONUP as isize));
                let _ = tray_wnd_proc(HWND::default(), WM_TRAY, WPARAM(0), LPARAM(NIN_SELECT as isize));
                let _ = tray_wnd_proc(HWND::default(), WM_TRAY, WPARAM(0), LPARAM(WM_MBUTTONUP as isize));
            }
            assert_eq!(*legacy_events.lock().unwrap(), vec![TrayEvent::Open]);
            assert_eq!(
                *quick_events.lock().unwrap(),
                vec![TrayQuickEvent::LeftClick, TrayQuickEvent::MiddleClick]
            );

            TRAY_STATE.with(|cell| {
                *cell.borrow_mut() = None;
            });
        })
        .join()
        .unwrap();
    }

    #[test]
    fn tray_nim_retry_state_transitions_and_timer_reentrancy_are_non_blocking() {
        // Retry countdown decrements until 0, then kills timer cleanly.
        assert_eq!(advance_nim_retry_state(false, 3, false), (false, 2, false));
        assert_eq!(advance_nim_retry_state(false, 1, false), (false, 0, true));
        // Successful NIM_ADD immediately marks icon_added=true and kills timer.
        assert_eq!(advance_nim_retry_state(false, 5, true), (true, 0, true));
        assert_eq!(advance_nim_retry_state(true, 0, false), (true, 0, true));

        // Re-entrant WM_TIMER must never panic when TRAY_STATE is mutably borrowed.
        TRAY_STATE.with(|cell| {
            let _guard = cell.borrow_mut();
            unsafe {
                let res = tray_wnd_proc(
                    HWND::default(),
                    WM_TIMER,
                    WPARAM(TIMER_TRAY_NIM_RETRY),
                    LPARAM(0),
                );
                assert_eq!(res, LRESULT(0));
            }
        });
    }
}
