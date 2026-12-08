//! Blocking Win32 global hotkey manager (`GetMessageW` — 0.00% idle CPU!).

use crate::core::config::InteractionSettings;
use crate::core::rich_text::RichText;
use crate::platform::clipboard::{
    capture_foreground_selection, capture_foreground_selection_with_hwnd,
};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, PeekMessageW,
    PostThreadMessageW, HWND_MESSAGE, MSG, PM_NOREMOVE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
    WM_HOTKEY, WM_QUIT,
};

const ID_SELECTION: i32 = 1;
const ID_SCREENSHOT: i32 = 2;
const ID_REPLACE: i32 = 3;
const ID_OCR_ONLY: i32 = 4;
const WM_RECONFIGURE: u32 = WM_APP + 10;

pub enum HotkeyEvent {
    Selection { text: RichText, x: i32, y: i32 },
    SelectionError { message: String, x: i32, y: i32 },
    Screenshot,
    OcrOnly,
    ReplaceSelection { text: RichText, target_hwnd: isize, x: i32, y: i32 },
    ReplaceError { message: String, x: i32, y: i32 },
}

pub struct HotkeyManager {
    thread_id: u32,
    pending_config: Arc<Mutex<Option<(InteractionSettings, mpsc::Sender<Result<(), String>>)>>>,
    worker: Option<JoinHandle<()>>,
}

impl HotkeyManager {
    pub fn start<F>(settings: InteractionSettings, on_event: F) -> Result<Self, String>
    where
        F: Fn(HotkeyEvent) + Send + 'static,
    {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let pending_config: Arc<
            Mutex<Option<(InteractionSettings, mpsc::Sender<Result<(), String>>)>>,
        > = Arc::new(Mutex::new(None));
        let pending_bg = Arc::clone(&pending_config);

        let worker = thread::Builder::new()
            .name("win32-hotkeys".into())
            .spawn(move || unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                let tid = GetCurrentThreadId();
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("Message"),
                    w!("BluefeatherHotkeys"),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    None,
                    hinst,
                    None,
                )
                .unwrap_or_default();

                let mut active = settings;
                if let Err(e) = register_all(hwnd, &active) {
                    let _ = DestroyWindow(hwnd);
                    let _ = ready_tx.send(Err(e));
                    return;
                }
                let _ = ready_tx.send(Ok(tid));

                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    if msg.message == WM_HOTKEY {
                        match msg.wParam.0 as i32 {
                            ID_SELECTION => {
                                let mut pt = POINT::default();
                                let _ = GetCursorPos(&mut pt);
                                match capture_foreground_selection(hwnd) {
                                    Ok(text) => on_event(HotkeyEvent::Selection {
                                        text,
                                        x: pt.x,
                                        y: pt.y,
                                    }),
                                    Err(message) => on_event(HotkeyEvent::SelectionError {
                                        message,
                                        x: pt.x,
                                        y: pt.y,
                                    }),
                                }
                            }
                            ID_SCREENSHOT => {
                                on_event(HotkeyEvent::Screenshot);
                            }
                            ID_OCR_ONLY => {
                                on_event(HotkeyEvent::OcrOnly);
                            }
                            ID_REPLACE => {
                                let mut pt = POINT::default();
                                let _ = GetCursorPos(&mut pt);
                                match capture_foreground_selection_with_hwnd(hwnd) {
                                    Ok((text, target_hwnd)) => {
                                        on_event(HotkeyEvent::ReplaceSelection {
                                            text,
                                            target_hwnd: target_hwnd.0 as isize,
                                            x: pt.x,
                                            y: pt.y,
                                        })
                                    }
                                    Err(message) => on_event(HotkeyEvent::ReplaceError {
                                        message,
                                        x: pt.x,
                                        y: pt.y,
                                    }),
                                }
                            }
                            _ => {}
                        }
                    } else if msg.message == WM_RECONFIGURE {
                        if let Some((next, reply)) = pending_bg.lock().unwrap().take() {
                            unregister_all(hwnd);
                            match register_all(hwnd, &next) {
                                Ok(()) => {
                                    active = next;
                                    let _ = reply.send(Ok(()));
                                }
                                Err(e) => {
                                    let _ = register_all(hwnd, &active);
                                    let _ = reply.send(Err(e));
                                }
                            }
                        }
                    } else {
                        DispatchMessageW(&msg);
                    }
                }

                unregister_all(hwnd);
                if !hwnd.0.is_null() {
                    let _ = DestroyWindow(hwnd);
                }
            })
            .map_err(|_| "无法启动快捷键监听线程。".to_string())?;

        let thread_id = ready_rx
            .recv()
            .map_err(|_| "快捷键监听初始化失败。".to_string())??;
        Ok(Self {
            thread_id,
            pending_config,
            worker: Some(worker),
        })
    }

    pub fn reconfigure(&self, settings: InteractionSettings) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        *self.pending_config.lock().unwrap() = Some((settings, tx));
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_RECONFIGURE, WPARAM(0), LPARAM(0));
        }
        rx.recv()
            .map_err(|_| "更新快捷键超时。".to_string())?
    }
}

unsafe fn unregister_all(hwnd: HWND) {
    for id in [ID_SELECTION, ID_SCREENSHOT, ID_REPLACE, ID_OCR_ONLY] {
        let _ = UnregisterHotKey(hwnd, id);
    }
}

unsafe fn register_all(hwnd: HWND, s: &InteractionSettings) -> Result<(), String> {
    let entries = [
        (ID_SELECTION, &s.selection),
        (ID_SCREENSHOT, &s.screenshot),
        (ID_REPLACE, &s.replace_selection),
        (ID_OCR_ONLY, &s.ocr_only),
    ];
    let mut registered = Vec::with_capacity(entries.len());
    for (id, hk) in entries {
        if RegisterHotKey(hwnd, id, HOT_KEY_MODIFIERS(hk.win32_modifiers()), hk.vk()).is_err() {
            for prev_id in registered {
                let _ = UnregisterHotKey(hwnd, prev_id);
            }
            return Err(format!(
                "全局快捷键 {} 已被其他程序占用，请在设置中修改。",
                hk.label()
            ));
        }
        registered.push(id);
    }
    Ok(())
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}
