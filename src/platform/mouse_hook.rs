//! Zero-GIL native Win32 low-level mouse hook (`WH_MOUSE_LL`) for instant
//! drag and double/multi-click selection gesture detection.

use std::cell::RefCell;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetAncestor, GetForegroundWindow, GetMessageW, GetSystemMetrics,
    GetWindowThreadProcessId, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, WindowFromPoint, GA_ROOT, HHOOK, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
    SM_CXDOUBLECLK, SM_CXDRAG, SM_CYDOUBLECLK, SM_CYDRAG, WH_MOUSE_LL, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_QUIT,
};

#[derive(Debug, Clone, Copy)]
pub enum MouseEvent {
    Press {
        serial: u64,
        x: i32,
        y: i32,
    },
    Gesture {
        serial: u64,
        hwnd: isize,
        x: i32,
        y: i32,
    },
}

#[derive(Clone, Copy)]
struct PressState {
    hwnd: isize,
    x: i32,
    y: i32,
    time: Instant,
    multi_click: bool,
    dragged: bool,
}

struct HookContext {
    pid: u32,
    serial: u64,
    drag_x: i32,
    drag_y: i32,
    double_x: i32,
    double_y: i32,
    double_dur: Duration,
    press: Option<PressState>,
    prev_click: Option<PressState>,
    callback: Arc<dyn Fn(MouseEvent)>,
}

thread_local! {
    static HOOK_CTX: RefCell<Option<HookContext>> = const { RefCell::new(None) };
}

fn root_window(hwnd: HWND) -> isize {
    if hwnd.0.is_null() {
        return 0;
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    if root.0.is_null() {
        hwnd.0 as isize
    } else {
        root.0 as isize
    }
}

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == 0 {
        let msg = wparam.0 as u32;
        if msg == WM_LBUTTONDOWN || msg == WM_LBUTTONUP || msg == WM_MOUSEMOVE {
            let pt = (*(lparam.0 as *const MSLLHOOKSTRUCT)).pt;
            type PendingMouseEvent = Option<(Arc<dyn Fn(MouseEvent)>, MouseEvent)>;
            let mut pending_event: PendingMouseEvent = None;
            HOOK_CTX.with(|cell| {
                let Ok(mut borrow) = cell.try_borrow_mut() else {
                    return;
                };
                let Some(ctx) = borrow.as_mut() else {
                    return;
                };
                match msg {
                    WM_MOUSEMOVE => {
                        if let Some(ref mut p) = ctx.press {
                            if !p.dragged
                                && ((p.x - pt.x).abs() >= ctx.drag_x
                                    || (p.y - pt.y).abs() >= ctx.drag_y)
                            {
                                p.dragged = true;
                            }
                        }
                    }
                    WM_LBUTTONDOWN => {
                        ctx.serial += 1;
                        let serial = ctx.serial;
                        pending_event = Some((
                            Arc::clone(&ctx.callback),
                            MouseEvent::Press {
                                serial,
                                x: pt.x,
                                y: pt.y,
                            },
                        ));
                        ctx.press = None;
                        let hwnd = WindowFromPoint(POINT { x: pt.x, y: pt.y });
                        let root = root_window(hwnd);
                        let mut pid = 0u32;
                        if root != 0 {
                            GetWindowThreadProcessId(HWND(root as _), Some(&mut pid));
                        }
                        if root == 0 || pid == 0 || pid == ctx.pid {
                            ctx.prev_click = None;
                            return;
                        }
                        let now = Instant::now();
                        let multi_click = ctx.prev_click.is_some_and(|prev| {
                            prev.hwnd == root
                                && now.duration_since(prev.time) <= ctx.double_dur
                                && (prev.x - pt.x).abs() <= ctx.double_x
                                && (prev.y - pt.y).abs() <= ctx.double_y
                        });
                        ctx.press = Some(PressState {
                            hwnd: root,
                            x: pt.x,
                            y: pt.y,
                            time: now,
                            multi_click,
                            dragged: false,
                        });
                    }
                    WM_LBUTTONUP => {
                        let Some(mut p) = ctx.press.take() else {
                            return;
                        };
                        if !p.dragged
                            && ((p.x - pt.x).abs() >= ctx.drag_x
                                || (p.y - pt.y).abs() >= ctx.drag_y)
                        {
                            p.dragged = true;
                        }
                        let fg = root_window(GetForegroundWindow());
                        if fg != p.hwnd {
                            ctx.prev_click = None;
                            return;
                        }
                        ctx.prev_click = if p.dragged { None } else { Some(p) };
                        if p.dragged || p.multi_click {
                            pending_event = Some((
                                Arc::clone(&ctx.callback),
                                MouseEvent::Gesture {
                                    serial: ctx.serial,
                                    hwnd: fg,
                                    x: pt.x,
                                    y: pt.y,
                                },
                            ));
                        }
                    }
                    _ => {}
                }
            });
            if let Some((cb, ev)) = pending_event {
                cb(ev);
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

pub struct MouseHook {
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
}

impl MouseHook {
    pub fn start<F>(callback: F) -> Result<Self, String>
    where
        F: Fn(MouseEvent) + Send + 'static,
    {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let worker = thread::Builder::new()
            .name("win32-mouse-hook".into())
            .spawn(move || unsafe {
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                let tid = GetCurrentThreadId();

                let ctx = HookContext {
                    pid: std::process::id(),
                    serial: 0,
                    drag_x: GetSystemMetrics(SM_CXDRAG).abs().max(1),
                    drag_y: GetSystemMetrics(SM_CYDRAG).abs().max(1),
                    double_x: (GetSystemMetrics(SM_CXDOUBLECLK) / 2).max(1),
                    double_y: (GetSystemMetrics(SM_CYDOUBLECLK) / 2).max(1),
                    double_dur: Duration::from_millis(GetDoubleClickTime().max(200) as u64),
                    press: None,
                    prev_click: None,
                    callback: Arc::new(callback),
                };
                HOOK_CTX.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut() {
                        *g = Some(ctx);
                    }
                });

                let hmod = GetModuleHandleW(None).unwrap_or_default();
                let hook = match SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), hmod, 0)
                {
                    Ok(h) => h,
                    Err(_) => {
                        HOOK_CTX.with(|c| {
                            if let Ok(mut g) = c.try_borrow_mut() {
                                *g = None;
                            }
                        });
                        let _ = ready_tx.send(Err("划词鼠标监听启动失败。".into()));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(tid));

                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {}

                let _ = UnhookWindowsHookEx(hook);
                HOOK_CTX.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut() {
                        *g = None;
                    }
                });
            })
            .map_err(|_| "无法启动划词鼠标监听线程。".to_string())?;

        let thread_id = ready_rx
            .recv()
            .map_err(|_| "划词鼠标监听启动超时。".to_string())??;
        Ok(Self {
            thread_id,
            worker: Some(worker),
        })
    }
}

impl Drop for MouseHook {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_level_mouse_proc_does_not_panic_on_reentrant_borrow() {
        HOOK_CTX.with(|cell| {
            let _guard = cell.borrow_mut();
            let ms = MSLLHOOKSTRUCT::default();
            unsafe {
                let _ = low_level_mouse_proc(
                    0,
                    WPARAM(WM_MOUSEMOVE as usize),
                    LPARAM(&ms as *const MSLLHOOKSTRUCT as isize),
                );
            }
        });
    }
}
