//! Native Windows notification-area (system tray) icon with `TaskbarCreated`
//! recovery and native context menu.

use crate::core::PRODUCT_NAME;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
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
    TPM_RIGHTBUTTON, WM_APP, WM_CONTEXTMENU, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

const WM_TRAY: u32 = WM_APP + 65;
const WM_TRAY_SHUTDOWN: u32 = WM_APP + 66;
const NIN_SELECT: u32 = 0x0400;
const NIN_KEYSELECT: u32 = 0x0401;
const ICON_ID: u32 = 1;

const MENU_OPEN: usize = 1;
const MENU_SCREENSHOT: usize = 2;
const MENU_OCR_ONLY: usize = 5;
const MENU_STARTUP: usize = 3;
const MENU_EXIT: usize = 4;

#[derive(Debug, Clone, Copy)]
pub enum TrayEvent {
    Open,
    Screenshot,
    OcrOnly,
    ToggleStartup,
    Exit,
}

struct TrayState {
    _hwnd: HWND,
    nid: NOTIFYICONDATAW,
    taskbar_created: u32,
    startup_enabled: Arc<AtomicBool>,
    callback: Box<dyn Fn(TrayEvent)>,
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
    if msg == WM_TRAY_SHUTDOWN {
        PostQuitMessage(0);
        return LRESULT(0);
    }

    let mut action: Option<TrayEvent> = None;
    let mut show_menu = false;
    let mut restore_icon = false;

    TRAY_STATE.with(|cell| {
        let borrow = cell.borrow();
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
        TRAY_STATE.with(|cell| {
            if let Some(state) = cell.borrow().as_ref() {
                if !Shell_NotifyIconW(NIM_ADD, &state.nid).as_bool() {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &state.nid);
                }
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &state.nid);
            }
        });
        return LRESULT(0);
    }

    if show_menu {
        let startup = TRAY_STATE
            .with(|c| {
                c.borrow()
                    .as_ref()
                    .map(|s| s.startup_enabled.load(Ordering::Relaxed))
            })
            .unwrap_or(false);
        if let Ok(menu) = CreatePopupMenu() {
            let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN, w!("打开蓝羽翻译"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_SCREENSHOT, w!("截屏翻译"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_OCR_ONLY, w!("截屏识字（仅复制）"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let flags = if startup {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, MENU_STARTUP, w!("开机自动启动"));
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
                MENU_SCREENSHOT => Some(TrayEvent::Screenshot),
                MENU_OCR_ONLY => Some(TrayEvent::OcrOnly),
                MENU_STARTUP => Some(TrayEvent::ToggleStartup),
                MENU_EXIT => Some(TrayEvent::Exit),
                _ => None,
            };
        }
    }

    if let Some(ev) = action {
        TRAY_STATE.with(|c| {
            if let Some(state) = c.borrow().as_ref() {
                (state.callback)(ev);
            }
        });
        return LRESULT(0);
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub struct TrayIcon {
    hwnd: isize,
    startup_enabled: Arc<AtomicBool>,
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
                let res_icon = LoadImageW(hinst, PCWSTR(1usize as *const u16), IMAGE_ICON, cx, cy, LR_DEFAULTSIZE)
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
                let tip_u16: Vec<u16> = PRODUCT_NAME.encode_utf16().collect();
                let copy_len = tip_u16.len().min(nid.szTip.len() - 1);
                nid.szTip[..copy_len].copy_from_slice(&tip_u16[..copy_len]);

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
                    *c.borrow_mut() = Some(TrayState {
                        _hwnd: hwnd,
                        nid,
                        taskbar_created,
                        startup_enabled: startup_bg,
                        callback: Box::new(callback),
                    });
                });
                let _ = ready_tx.send(Ok(hwnd.0 as isize));

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }

                TRAY_STATE.with(|c| {
                    if let Some(state) = c.borrow_mut().take() {
                        let _ = Shell_NotifyIconW(NIM_DELETE, &state.nid);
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
            worker: Some(worker),
        })
    }

    pub fn set_startup_enabled(&self, enabled: bool) {
        self.startup_enabled.store(enabled, Ordering::Relaxed);
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(self.hwnd as _),
                    WM_TRAY_SHUTDOWN,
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
