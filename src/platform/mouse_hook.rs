//! Zero-GIL native Win32 low-level mouse hook (`WH_MOUSE_LL`) for instant
//! drag and double/multi-click selection gesture detection.

use crate::platform::theme::{monitor_at, scale_px};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    GetSystemMetricsForDpi, SetThreadDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetAncestor, GetClassNameW, GetForegroundWindow, GetMessageW, GetParent,
    GetWindowRect, GetWindowThreadProcessId, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, WindowFromPoint, GA_ROOT, HHOOK, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
    SM_CXDOUBLECLK, SM_CXDRAG, SM_CYDOUBLECLK, SM_CYDRAG, WH_MOUSE_LL, WM_APP, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT,
    WM_RBUTTONDOWN, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

const WM_MOUSE_HOOK_SYNC: u32 = WM_APP + 21;
const HOOK_SYNC_TIMEOUT: Duration = Duration::from_millis(500);

/// Monotonic counter incremented on every global mouse click or wheel event
/// (`WM_LBUTTONDOWN`, `WM_RBUTTONDOWN`, `WM_MBUTTONDOWN`, `WM_MOUSEWHEEL`,
/// `WM_MOUSEHWHEEL`, `WM_XBUTTONDOWN`). Used by [`crate::platform::double_tap`]
/// to cancel modifier double-taps during `Ctrl+Wheel` / `Alt+Click`.
static MOUSE_ACTIVITY_SEQ: AtomicU64 = AtomicU64::new(0);

/// Return the current global mouse click/wheel activity sequence number.
pub fn mouse_activity_seq() -> u64 {
    MOUSE_ACTIVITY_SEQ.load(Ordering::Acquire)
}

/// Fast atomic guard checked on high-rate (up to 1000 Hz) `WM_MOUSEMOVE` events
/// before touching thread-local `RefCell` state; `true` only while an eligible
/// left-button press is actively tracked for drag detection.
static PRESS_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Controls whether `WM_LBUTTONDOWN` / `WM_LBUTTONUP` selection-popup events wake
/// the UI thread (`MouseEvent::Press` / `MouseEvent::Gesture`). Defaults to `true`
/// for backward compatibility; when `false`, idle global clicks skip window/DPI
/// queries and main-thread wakeups while `MOUSE_ACTIVITY_SEQ` and side buttons stay active.
static POPUP_DISPATCH_ACTIVE: AtomicBool = AtomicBool::new(true);

/// Cached fullscreen state of the foreground application, maintained outside `WH_MOUSE_LL`
/// (e.g. on `EVENT_SYSTEM_FOREGROUND` / `fullscreen::is_foreground_fullscreen`).
/// Reading this atomic inside `low_level_mouse_proc` avoids synchronous cross-process
/// Explorer RPC (`SHQueryUserNotificationState`), which risks `LowLevelHooksTimeout` unhooking.
static FOREGROUND_IS_FULLSCREEN: AtomicBool = AtomicBool::new(false);

/// Indicates whether a selection popup/badge is visible or a UIA hover probe is active
/// and needs `MouseEvent::Press` wakeups on `WM_LBUTTONDOWN`. When `false`, idle clicks
/// still increment `MOUSE_ACTIVITY_SEQ` and track drag/double-click state locally in the
/// hook, but avoid waking the UI thread.
static POPUP_OR_PROBE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Refresh cadence for caching Win32 `GetDoubleClickTime()` inside the hook thread.
const DOUBLE_CLICK_CACHE_TTL: Duration = Duration::from_secs(30);

/// Enable or disable dispatching left-button selection-popup events to the main thread.
pub fn set_popup_dispatch_active(active: bool) {
    POPUP_DISPATCH_ACTIVE.store(active, Ordering::Release);
}

/// Return whether left-button selection-popup event dispatch is currently enabled.
pub fn is_popup_dispatch_active() -> bool {
    POPUP_DISPATCH_ACTIVE.load(Ordering::Acquire)
}

/// Update the cached foreground fullscreen state read in O(1) by `WH_MOUSE_LL`.
pub fn set_foreground_fullscreen(active: bool) {
    FOREGROUND_IS_FULLSCREEN.store(active, Ordering::Release);
}

/// Return the cached foreground fullscreen state without issuing any Win32/Explorer RPC.
pub fn is_foreground_fullscreen_cached() -> bool {
    FOREGROUND_IS_FULLSCREEN.load(Ordering::Acquire)
}

/// Mark whether a visible popup/badge or active UIA probe requires `MouseEvent::Press`
/// wakeups on left-button presses.
pub fn set_popup_or_probe_active(active: bool) {
    POPUP_OR_PROBE_ACTIVE.store(active, Ordering::Release);
}

/// Return whether `MouseEvent::Press` wakeups on `WM_LBUTTONDOWN` are currently enabled.
pub fn is_popup_or_probe_active() -> bool {
    POPUP_OR_PROBE_ACTIVE.load(Ordering::Acquire)
}

/// Extract the Win32 mouse side button index (`1` for `XBUTTON1`, `2` for `XBUTTON2`)
/// from `MSLLHOOKSTRUCT.mouseData`.
pub fn extract_xbutton(mouse_data: u32) -> Option<u8> {
    match ((mouse_data >> 16) & 0xFFFF) as u8 {
        1 => Some(1),
        2 => Some(2),
        _ => None,
    }
}

type SideButtonCallback = Arc<dyn Fn(u8, i32, i32) + Send + Sync>;

fn encode_side_button_mask(xb1: bool, xb2: bool) -> u8 {
    (u8::from(xb1)) | (u8::from(xb2) << 1)
}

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
        /// Physical screen drag bounding box when the gesture was a stationary-window mouse drag
        /// (distinct from double/multi-click and window move/resize drags).
        drag_rect: Option<RECT>,
    },
}

/// Normalize two arbitrary physical screen endpoints into a non-inverted `RECT`.
pub fn normalize_drag_rect(start_x: i32, start_y: i32, end_x: i32, end_y: i32) -> RECT {
    RECT {
        left: start_x.min(end_x),
        top: start_y.min(end_y),
        right: start_x.max(end_x),
        bottom: start_y.max(end_y),
    }
}

/// Minimum logical width (at 96 DPI) for a drag selection to qualify for Drag-Rect OCR badge.
pub const DRAG_OCR_MIN_WIDTH_LOGICAL: i32 = 24;
/// Minimum logical height (at 96 DPI) for a drag selection to qualify for Drag-Rect OCR badge.
pub const DRAG_OCR_MIN_HEIGHT_LOGICAL: i32 = 12;

/// Returns `true` when the target window or hit child window class belongs to the Windows
/// desktop, taskbar shell, or Explorer file-selection view where lasso drags should never
/// trigger the Drag-OCR translation badge.
pub fn is_drag_ocr_excluded_window_class(
    target_class: &str,
    hit_class: &str,
    process_name: &str,
) -> bool {
    const ALWAYS_EXCLUDED: &[&str] = &[
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "NotifyIconOverflowWindow",
        "CabinetWClass",
        "ExploreWClass",
        "SHELLDLL_DefView",
    ];
    const EXPLORER_VIEW_CLASSES: &[&str] = &[
        "SysListView32",
        "DirectUIHWND",
        "UIItemsView",
        "SysTreeView32",
        "DesktopWindowXamlSource",
        "Windows.UI.Composition.DesktopWindowContentBridge",
    ];
    let is_in = |cls: &str, list: &[&str]| {
        !cls.is_empty() && list.iter().any(|&c| cls.eq_ignore_ascii_case(c))
    };
    if is_in(target_class, ALWAYS_EXCLUDED) || is_in(hit_class, ALWAYS_EXCLUDED) {
        return true;
    }
    if process_name.eq_ignore_ascii_case("explorer.exe")
        && (is_in(target_class, EXPLORER_VIEW_CLASSES) || is_in(hit_class, EXPLORER_VIEW_CLASSES))
    {
        return true;
    }
    false
}

fn hwnd_class_name(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

/// Inspect both the target top-level window and the child window (plus its immediate parent)
/// under `pt` to suppress Drag-OCR badges on Desktop, Taskbar, and Explorer file views.
pub fn is_drag_ocr_excluded_target(target_hwnd: HWND, pt: POINT, process_name: &str) -> bool {
    let target_cls = hwnd_class_name(target_hwnd);
    let hit_hwnd = unsafe { WindowFromPoint(pt) };
    let hit_cls = hwnd_class_name(hit_hwnd);
    if is_drag_ocr_excluded_window_class(&target_cls, &hit_cls, process_name) {
        return true;
    }
    if !hit_hwnd.0.is_null() {
        if let Ok(parent) = unsafe { GetParent(hit_hwnd) } {
            if !parent.0.is_null() {
                let parent_cls = hwnd_class_name(parent);
                if is_drag_ocr_excluded_window_class(&target_cls, &parent_cls, process_name) {
                    return true;
                }
            }
        }
    }
    false
}

/// Validate whether a raw screen drag rectangle meets text-line dimensions for one-click
/// in-memory OCR translation (rejecting tiny accidental slips and huge full-desktop lassos),
/// adding a small glyph-safe margin and clamping strictly inside `work_area`.
pub fn qualify_drag_ocr_rect(drag_rect: RECT, work_area: RECT, dpi: u32) -> Option<RECT> {
    let eff_dpi = dpi.max(72);
    let raw_w = drag_rect.right.saturating_sub(drag_rect.left);
    let raw_h = drag_rect.bottom.saturating_sub(drag_rect.top);
    let min_w = scale_px(DRAG_OCR_MIN_WIDTH_LOGICAL, eff_dpi).max(16);
    let min_h = scale_px(DRAG_OCR_MIN_HEIGHT_LOGICAL, eff_dpi).max(8);
    if raw_w < min_w || raw_h < min_h {
        return None;
    }

    let work_w = (work_area.right - work_area.left).max(1);
    let work_h = (work_area.bottom - work_area.top).max(1);
    // Reject near-fullscreen desktop/canvas lassos (not a text block selection).
    if raw_w * 100 >= work_w * 85 && raw_h * 100 >= work_h * 85 {
        return None;
    }

    let pad_x = scale_px(6, eff_dpi);
    let pad_y = scale_px(4, eff_dpi);
    let clamped = RECT {
        left: drag_rect.left.saturating_sub(pad_x).max(work_area.left),
        top: drag_rect.top.saturating_sub(pad_y).max(work_area.top),
        right: drag_rect.right.saturating_add(pad_x).min(work_area.right),
        bottom: drag_rect.bottom.saturating_add(pad_y).min(work_area.bottom),
    };
    if clamped.right - clamped.left < min_w || clamped.bottom - clamped.top < min_h {
        return None;
    }
    Some(clamped)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DpiThresholds {
    drag_x: i32,
    drag_y: i32,
    double_x: i32,
    double_y: i32,
}

fn compute_metric_for_dpi(metric_at_96: i32, metric_at_dpi: i32, dpi: u32) -> i32 {
    let eff_dpi = dpi.max(72);
    let base = metric_at_96.abs().max(1);
    let queried = metric_at_dpi.abs();
    if eff_dpi != 96 && queried > 0 && queried != base {
        // OS already scaled this metric for `eff_dpi`.
        queried
    } else {
        // Scale the 96-DPI baseline proportionally to the target monitor's DPI.
        (((base as f64) * (eff_dpi as f64) / 96.0).round() as i32).max(1)
    }
}

fn thresholds_for_dpi(dpi: u32) -> DpiThresholds {
    let eff_dpi = if dpi >= 72 { dpi } else { 96 };
    unsafe {
        let drag_x = compute_metric_for_dpi(
            GetSystemMetricsForDpi(SM_CXDRAG, 96),
            GetSystemMetricsForDpi(SM_CXDRAG, eff_dpi),
            eff_dpi,
        );
        let drag_y = compute_metric_for_dpi(
            GetSystemMetricsForDpi(SM_CYDRAG, 96),
            GetSystemMetricsForDpi(SM_CYDRAG, eff_dpi),
            eff_dpi,
        );
        let dbl_w = compute_metric_for_dpi(
            GetSystemMetricsForDpi(SM_CXDOUBLECLK, 96),
            GetSystemMetricsForDpi(SM_CXDOUBLECLK, eff_dpi),
            eff_dpi,
        );
        let dbl_h = compute_metric_for_dpi(
            GetSystemMetricsForDpi(SM_CYDOUBLECLK, 96),
            GetSystemMetricsForDpi(SM_CYDOUBLECLK, eff_dpi),
            eff_dpi,
        );
        DpiThresholds {
            drag_x,
            drag_y,
            double_x: (dbl_w / 2).max(1),
            double_y: (dbl_h / 2).max(1),
        }
    }
}

#[derive(Clone, Copy)]
struct PressState {
    hwnd: isize,
    x: i32,
    y: i32,
    drag_x: i32,
    drag_y: i32,
    win_rect: RECT,
    has_win_rect: bool,
    time: Instant,
    multi_click: bool,
    dragged: bool,
}

struct HookContext {
    pid: u32,
    serial: u64,
    press: Option<PressState>,
    prev_click: Option<PressState>,
    cached_thresholds: Option<(u32, DpiThresholds)>,
    cached_double_click: Option<(Instant, Duration)>,
    callback: Arc<dyn Fn(MouseEvent)>,
    side_btn_mask: Arc<AtomicU8>,
    side_btn_cb: Arc<Mutex<Option<SideButtonCallback>>>,
    swallowed_xbuttons: u8,
}

impl HookContext {
    fn thresholds_for_dpi(&mut self, dpi: u32) -> DpiThresholds {
        let eff_dpi = if dpi >= 72 { dpi } else { 96 };
        if let Some((cached_dpi, thresholds)) = self.cached_thresholds {
            if cached_dpi == eff_dpi {
                return thresholds;
            }
        }
        let thresholds = thresholds_for_dpi(eff_dpi);
        self.cached_thresholds = Some((eff_dpi, thresholds));
        thresholds
    }

    fn double_click_duration(&mut self, now: Instant) -> Duration {
        if let Some((cached_at, dur)) = self.cached_double_click {
            if now.saturating_duration_since(cached_at) < DOUBLE_CLICK_CACHE_TTL {
                return dur;
            }
        }
        let dur = Duration::from_millis(unsafe { GetDoubleClickTime() }.max(200) as u64);
        self.cached_double_click = Some((now, dur));
        dur
    }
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
        if matches!(
            msg,
            WM_LBUTTONDOWN
                | WM_RBUTTONDOWN
                | WM_MBUTTONDOWN
                | WM_MOUSEWHEEL
                | WM_MOUSEHWHEEL
                | WM_XBUTTONDOWN
        ) {
            MOUSE_ACTIVITY_SEQ.fetch_add(1, Ordering::Release);
        }

        if msg == WM_XBUTTONDOWN || msg == WM_XBUTTONUP {
            let ms = *(lparam.0 as *const MSLLHOOKSTRUCT);
            if let Some(button) = extract_xbutton(ms.mouseData) {
                let bit = 1u8 << (button - 1);
                if msg == WM_XBUTTONDOWN {
                    let candidate_cb = HOOK_CTX.with(|cell| {
                        let Ok(borrow) = cell.try_borrow() else {
                            return None;
                        };
                        let ctx = borrow.as_ref()?;
                        if (ctx.side_btn_mask.load(Ordering::Acquire) & bit) == 0 {
                            return None;
                        }
                        ctx.side_btn_cb
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref().map(Arc::clone))
                    });
                    if let Some(cb) = candidate_cb {
                        if !FOREGROUND_IS_FULLSCREEN.load(Ordering::Acquire) {
                            HOOK_CTX.with(|cell| {
                                if let Ok(mut borrow) = cell.try_borrow_mut() {
                                    if let Some(ctx) = borrow.as_mut() {
                                        ctx.swallowed_xbuttons |= bit;
                                    }
                                }
                            });
                            cb(button, ms.pt.x, ms.pt.y);
                            return LRESULT(1);
                        }
                    }
                } else {
                    let swallowed = HOOK_CTX.with(|cell| {
                        let Ok(mut borrow) = cell.try_borrow_mut() else {
                            return false;
                        };
                        let Some(ctx) = borrow.as_mut() else {
                            return false;
                        };
                        if (ctx.swallowed_xbuttons & bit) != 0 {
                            ctx.swallowed_xbuttons &= !bit;
                            true
                        } else {
                            false
                        }
                    });
                    if swallowed {
                        return LRESULT(1);
                    }
                }
            }
            return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
        }

        if msg == WM_MOUSEMOVE && !PRESS_ACTIVE.load(Ordering::Relaxed) {
            return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
        }

        if msg == WM_LBUTTONDOWN || msg == WM_LBUTTONUP || msg == WM_MOUSEMOVE {
            if !POPUP_DISPATCH_ACTIVE.load(Ordering::Acquire) {
                if PRESS_ACTIVE.swap(false, Ordering::Relaxed) {
                    HOOK_CTX.with(|cell| {
                        if let Ok(mut borrow) = cell.try_borrow_mut() {
                            if let Some(ctx) = borrow.as_mut() {
                                ctx.press = None;
                                ctx.prev_click = None;
                            }
                        }
                    });
                }
                return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
            }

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
                                && ((p.x - pt.x).abs() >= p.drag_x
                                    || (p.y - pt.y).abs() >= p.drag_y)
                            {
                                p.dragged = true;
                            }
                        } else {
                            PRESS_ACTIVE.store(false, Ordering::Relaxed);
                        }
                    }
                    WM_LBUTTONDOWN => {
                        ctx.serial += 1;
                        let serial = ctx.serial;
                        if POPUP_OR_PROBE_ACTIVE.load(Ordering::Acquire) {
                            pending_event = Some((
                                Arc::clone(&ctx.callback),
                                MouseEvent::Press {
                                    serial,
                                    x: pt.x,
                                    y: pt.y,
                                },
                            ));
                        }
                        ctx.press = None;
                        PRESS_ACTIVE.store(false, Ordering::Relaxed);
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
                        let mon_dpi = monitor_at(pt.x, pt.y).dpi;
                        let thresholds = ctx.thresholds_for_dpi(mon_dpi);
                        let now = Instant::now();
                        let double_dur = ctx.double_click_duration(now);
                        let multi_click = ctx.prev_click.is_some_and(|prev| {
                            prev.hwnd == root
                                && now.duration_since(prev.time) <= double_dur
                                && (prev.x - pt.x).abs() <= thresholds.double_x
                                && (prev.y - pt.y).abs() <= thresholds.double_y
                        });
                        let mut win_rect = RECT::default();
                        let has_win_rect = GetWindowRect(HWND(root as _), &mut win_rect).is_ok();
                        ctx.press = Some(PressState {
                            hwnd: root,
                            x: pt.x,
                            y: pt.y,
                            drag_x: thresholds.drag_x,
                            drag_y: thresholds.drag_y,
                            win_rect,
                            has_win_rect,
                            time: now,
                            multi_click,
                            dragged: false,
                        });
                        PRESS_ACTIVE.store(true, Ordering::Relaxed);
                    }
                    WM_LBUTTONUP => {
                        PRESS_ACTIVE.store(false, Ordering::Relaxed);
                        let Some(mut p) = ctx.press.take() else {
                            return;
                        };
                        if !p.dragged
                            && ((p.x - pt.x).abs() >= p.drag_x
                                || (p.y - pt.y).abs() >= p.drag_y)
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
                            let drag_rect = if p.dragged {
                                // Exclude titlebar window moves & border resizes from drag-selection OCR.
                                let mut cur_win_rect = RECT::default();
                                let win_moved = p.has_win_rect
                                    && GetWindowRect(HWND(fg as _), &mut cur_win_rect).is_ok()
                                    && cur_win_rect != p.win_rect;
                                if win_moved {
                                    None
                                } else {
                                    Some(normalize_drag_rect(p.x, p.y, pt.x, pt.y))
                                }
                            } else {
                                None
                            };
                            pending_event = Some((
                                Arc::clone(&ctx.callback),
                                MouseEvent::Gesture {
                                    serial: ctx.serial,
                                    hwnd: fg,
                                    x: pt.x,
                                    y: pt.y,
                                    drag_rect,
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

struct HookSyncNotify {
    applied_gen: Mutex<u64>,
    cvar: Condvar,
}

fn reset_transient_hook_state() {
    PRESS_ACTIVE.store(false, Ordering::Relaxed);
    HOOK_CTX.with(|cell| {
        if let Ok(mut borrow) = cell.try_borrow_mut() {
            if let Some(ctx) = borrow.as_mut() {
                ctx.press = None;
                ctx.prev_click = None;
                ctx.swallowed_xbuttons = 0;
            }
        }
    });
}

pub struct MouseHook {
    thread_id: u32,
    side_btn_mask: Arc<AtomicU8>,
    side_btn_cb: Arc<Mutex<Option<SideButtonCallback>>>,
    desired_active: Arc<AtomicBool>,
    hook_installed: Arc<AtomicBool>,
    sync_req_gen: Arc<AtomicU64>,
    sync_notify: Arc<HookSyncNotify>,
    worker: Option<JoinHandle<()>>,
}

impl MouseHook {
    pub fn start<F>(callback: F) -> Result<Self, String>
    where
        F: Fn(MouseEvent) + Send + 'static,
    {
        Self::start_with_initial_state(true, callback)
    }

    /// Start the mouse hook thread with `WH_MOUSE_LL` either installed (`install_immediately = true`)
    /// or initially suspended (`install_immediately = false`, zero 1000–8000Hz global hook tax
    /// until `resume()` / `set_active(true)` is called).
    pub fn start_with_initial_state<F>(
        install_immediately: bool,
        callback: F,
    ) -> Result<Self, String>
    where
        F: Fn(MouseEvent) + Send + 'static,
    {
        let side_btn_mask = Arc::new(AtomicU8::new(0));
        let side_btn_mask_bg = Arc::clone(&side_btn_mask);
        let side_btn_cb: Arc<Mutex<Option<SideButtonCallback>>> = Arc::new(Mutex::new(None));
        let side_btn_cb_bg = Arc::clone(&side_btn_cb);
        let desired_active = Arc::new(AtomicBool::new(install_immediately));
        let desired_bg = Arc::clone(&desired_active);
        let hook_installed = Arc::new(AtomicBool::new(false));
        let installed_bg = Arc::clone(&hook_installed);
        let sync_req_gen = Arc::new(AtomicU64::new(0));
        let req_gen_bg = Arc::clone(&sync_req_gen);
        let sync_notify = Arc::new(HookSyncNotify {
            applied_gen: Mutex::new(0),
            cvar: Condvar::new(),
        });
        let notify_bg = Arc::clone(&sync_notify);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let worker = thread::Builder::new()
            .name("win32-mouse-hook".into())
            .spawn(move || unsafe {
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                let tid = GetCurrentThreadId();

                PRESS_ACTIVE.store(false, Ordering::Relaxed);
                let init_double_click =
                    Duration::from_millis(GetDoubleClickTime().max(200) as u64);
                let ctx = HookContext {
                    pid: std::process::id(),
                    serial: 0,
                    press: None,
                    prev_click: None,
                    cached_thresholds: None,
                    cached_double_click: Some((Instant::now(), init_double_click)),
                    callback: Arc::new(callback),
                    side_btn_mask: side_btn_mask_bg,
                    side_btn_cb: side_btn_cb_bg,
                    swallowed_xbuttons: 0,
                };
                HOOK_CTX.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut() {
                        *g = Some(ctx);
                    }
                });

                let hmod = GetModuleHandleW(None).unwrap_or_default();
                let mut active_hook: Option<HHOOK> = None;
                if desired_bg.load(Ordering::Acquire) {
                    match SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), hmod, 0) {
                        Ok(h) => {
                            active_hook = Some(h);
                            installed_bg.store(true, Ordering::Release);
                        }
                        Err(_) => {
                            HOOK_CTX.with(|c| {
                                if let Ok(mut g) = c.try_borrow_mut() {
                                    *g = None;
                                }
                            });
                            let _ = ready_tx.send(Err("划词鼠标监听启动失败。".into()));
                            return;
                        }
                    }
                }
                let _ = ready_tx.send(Ok(tid));

                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    if msg.message == WM_MOUSE_HOOK_SYNC {
                        let target_gen = req_gen_bg.load(Ordering::Acquire);
                        let want = desired_bg.load(Ordering::Acquire);
                        match (want, active_hook) {
                            (true, None) => {
                                if let Ok(h) = SetWindowsHookExW(
                                    WH_MOUSE_LL,
                                    Some(low_level_mouse_proc),
                                    hmod,
                                    0,
                                ) {
                                    active_hook = Some(h);
                                    installed_bg.store(true, Ordering::Release);
                                }
                            }
                            (false, Some(h)) => {
                                let _ = UnhookWindowsHookEx(h);
                                active_hook = None;
                                installed_bg.store(false, Ordering::Release);
                                reset_transient_hook_state();
                            }
                            _ => {}
                        }
                        let mut applied = notify_bg
                            .applied_gen
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if target_gen > *applied {
                            *applied = target_gen;
                        }
                        notify_bg.cvar.notify_all();
                    }
                }

                if let Some(h) = active_hook.take() {
                    let _ = UnhookWindowsHookEx(h);
                }
                installed_bg.store(false, Ordering::Release);
                reset_transient_hook_state();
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
            side_btn_mask,
            side_btn_cb,
            desired_active,
            hook_installed,
            sync_req_gen,
            sync_notify,
            worker: Some(worker),
        })
    }

    /// Return `true` when `WH_MOUSE_LL` is currently installed on the system hook chain.
    pub fn is_hook_installed(&self) -> bool {
        self.hook_installed.load(Ordering::Acquire)
    }

    /// Return `true` when the low-level mouse hook is currently suspended (unhooked).
    pub fn is_suspended(&self) -> bool {
        !self.is_hook_installed()
    }

    /// Non-blocking request to install (`active = true`) or unhook (`active = false`)
    /// `WH_MOUSE_LL` from the UI thread without stalling the Win32 message pump.
    /// Fast O(1) atomic no-op when already in the requested state.
    pub fn request_active(&self, active: bool) {
        if self.thread_id == 0 {
            return;
        }
        if self.desired_active.load(Ordering::Acquire) == active
            && self.hook_installed.load(Ordering::Acquire) == active
        {
            return;
        }
        self.desired_active.store(active, Ordering::Release);
        self.sync_req_gen.fetch_add(1, Ordering::AcqRel);
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_MOUSE_HOOK_SYNC, WPARAM(0), LPARAM(0));
        }
    }

    /// Synchronously set `WH_MOUSE_LL` active (`true`) or unhooked (`false`), waiting up to
    /// 500ms for the hook thread to complete `SetWindowsHookExW` / `UnhookWindowsHookEx`.
    pub fn set_active(&self, active: bool) -> bool {
        if self.thread_id == 0 {
            return false;
        }
        if self.desired_active.load(Ordering::Acquire) == active
            && self.hook_installed.load(Ordering::Acquire) == active
        {
            return self.is_hook_installed() == active;
        }
        self.desired_active.store(active, Ordering::Release);
        let gen = self.sync_req_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let posted = unsafe {
            PostThreadMessageW(self.thread_id, WM_MOUSE_HOOK_SYNC, WPARAM(0), LPARAM(0))
        };
        if posted.is_err() {
            return false;
        }
        let deadline = Instant::now() + HOOK_SYNC_TIMEOUT;
        let mut applied = self
            .sync_notify
            .applied_gen
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while *applied < gen {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next, _) = self
                .sync_notify
                .cvar
                .wait_timeout(applied, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            applied = next;
        }
        self.is_hook_installed() == active
    }

    /// Unhook `WH_MOUSE_LL` on demand so idle desktops and 1000–8000Hz fullscreen games pay
    /// zero kernel-to-user mouse hook overhead.
    pub fn suspend(&self) -> bool {
        self.set_active(false)
    }

    /// Re-install `WH_MOUSE_LL` immediately when any mouse-triggered capability is enabled.
    pub fn resume(&self) -> bool {
        self.set_active(true)
    }

    /// Install or update the optional mouse side-button (`XButton1` / `XButton2`) handler.
    ///
    /// Only enabled buttons are intercepted (blocking browser Back/Forward when not in
    /// a fullscreen application); disabled buttons pass through untouched.
    pub fn set_side_button_handler<F>(&self, xb1: bool, xb2: bool, cb: F)
    where
        F: Fn(u8, i32, i32) + Send + Sync + 'static,
    {
        if let Ok(mut guard) = self.side_btn_cb.lock() {
            *guard = Some(Arc::new(cb));
        }
        self.side_btn_mask
            .store(encode_side_button_mask(xb1, xb2), Ordering::Release);
    }

    /// Update which side buttons are actively intercepted without replacing the handler.
    pub fn set_side_button_enabled(&self, xb1: bool, xb2: bool) {
        self.side_btn_mask
            .store(encode_side_button_mask(xb1, xb2), Ordering::Release);
    }

    /// Return `true` when at least one mouse side button (`XButton1` or `XButton2`) is enabled.
    pub fn has_enabled_side_buttons(&self) -> bool {
        self.side_btn_mask.load(Ordering::Acquire) != 0
    }

    /// Remove the side-button handler and restore 100% passthrough for both side buttons.
    pub fn clear_side_button_handler(&self) {
        self.side_btn_mask.store(0, Ordering::Release);
        if let Ok(mut guard) = self.side_btn_cb.lock() {
            *guard = None;
        }
    }
}

/// Pure predicate deciding whether `WH_MOUSE_LL` should be actively installed:
/// - Always needed while a selection popup/badge is visible (for click-outside dismissal);
/// - Otherwise unhooked when fullscreen OR when all three mouse consumers
///   (`popup_enabled`, side buttons `xb1 || xb2`, and `double_tap_active` mouse cancellation)
///   are disabled.
pub const fn should_keep_mouse_hook_active(
    popup_visible: bool,
    popup_enabled: bool,
    side_buttons_enabled: bool,
    double_tap_active: bool,
    foreground_fullscreen: bool,
) -> bool {
    if popup_visible {
        return true;
    }
    if foreground_fullscreen {
        return false;
    }
    popup_enabled || side_buttons_enabled || double_tap_active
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

    static PROC_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn low_level_mouse_proc_does_not_panic_on_reentrant_borrow() {
        let _guard_lock = PROC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_popup_dispatch_active(true);
        PRESS_ACTIVE.store(true, Ordering::Relaxed);
        HOOK_CTX.with(|cell| {
            let _guard = cell.borrow_mut();
            let ms = MSLLHOOKSTRUCT::default();
            unsafe {
                let _ = low_level_mouse_proc(
                    0,
                    WPARAM(WM_MOUSEMOVE as usize),
                    LPARAM(&ms as *const MSLLHOOKSTRUCT as isize),
                );
                let _ = low_level_mouse_proc(
                    0,
                    WPARAM(WM_LBUTTONDOWN as usize),
                    LPARAM(&ms as *const MSLLHOOKSTRUCT as isize),
                );
            }
        });
        PRESS_ACTIVE.store(false, Ordering::Relaxed);
    }

    #[test]
    fn dpi_threshold_cache_reuses_same_dpi_and_updates_on_change() {
        let mut ctx = HookContext {
            pid: std::process::id(),
            serial: 0,
            press: None,
            prev_click: None,
            cached_thresholds: None,
            cached_double_click: None,
            callback: Arc::new(|_| {}),
            side_btn_mask: Arc::new(AtomicU8::new(0)),
            side_btn_cb: Arc::new(Mutex::new(None)),
            swallowed_xbuttons: 0,
        };
        assert!(ctx.cached_thresholds.is_none());
        let t96 = ctx.thresholds_for_dpi(96);
        assert_eq!(ctx.cached_thresholds, Some((96, t96)));
        assert_eq!(ctx.thresholds_for_dpi(0), t96); // invalid DPI normalizes to 96 -> cache hit
        assert_eq!(ctx.cached_thresholds, Some((96, t96)));

        let t192 = ctx.thresholds_for_dpi(192);
        assert_eq!(ctx.cached_thresholds, Some((192, t192)));
        assert!(t192.drag_x > t96.drag_x);
    }

    #[test]
    fn double_click_time_cache_reuses_within_ttl_and_refreshes_after_expiry() {
        let mut ctx = HookContext {
            pid: std::process::id(),
            serial: 0,
            press: None,
            prev_click: None,
            cached_thresholds: None,
            cached_double_click: None,
            callback: Arc::new(|_| {}),
            side_btn_mask: Arc::new(AtomicU8::new(0)),
            side_btn_cb: Arc::new(Mutex::new(None)),
            swallowed_xbuttons: 0,
        };
        let t0 = Instant::now();
        let d1 = ctx.double_click_duration(t0);
        assert!(d1 >= Duration::from_millis(200));
        let (ts1, _) = ctx.cached_double_click.expect("cache populated");

        // Within TTL: returns cached value without updating timestamp.
        let t_within = t0 + Duration::from_secs(5);
        let d2 = ctx.double_click_duration(t_within);
        assert_eq!(d2, d1);
        assert_eq!(ctx.cached_double_click.unwrap().0, ts1);

        // Past TTL: refreshes cache timestamp.
        let t_expired = t0 + DOUBLE_CLICK_CACHE_TTL + Duration::from_secs(1);
        let d3 = ctx.double_click_duration(t_expired);
        assert!(d3 >= Duration::from_millis(200));
        assert_eq!(ctx.cached_double_click.unwrap().0, t_expired);
    }

    #[test]
    fn popup_dispatch_flag_suppresses_idle_click_wakeups_while_keeping_activity_seq() {
        let _guard_lock = PROC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(is_popup_dispatch_active(), "default must stay true for backward compat");

        std::thread::spawn(|| {
            let events = Arc::new(Mutex::new(Vec::<MouseEvent>::new()));
            let events_bg = Arc::clone(&events);
            HOOK_CTX.with(|cell| {
                *cell.borrow_mut() = Some(HookContext {
                    pid: std::process::id(),
                    serial: 0,
                    press: None,
                    prev_click: None,
                    cached_thresholds: None,
                    cached_double_click: None,
                    callback: Arc::new(move |ev| {
                        events_bg.lock().unwrap().push(ev);
                    }),
                    side_btn_mask: Arc::new(AtomicU8::new(0)),
                    side_btn_cb: Arc::new(Mutex::new(None)),
                    swallowed_xbuttons: 0,
                });
            });

            // 1. Disabled dispatch: clicks still bump MOUSE_ACTIVITY_SEQ but emit zero MouseEvents.
            set_popup_dispatch_active(false);
            set_popup_or_probe_active(true);
            assert!(!is_popup_dispatch_active());
            let seq_before = mouse_activity_seq();
            let ms = MSLLHOOKSTRUCT {
                pt: POINT { x: 100, y: 100 },
                ..Default::default()
            };
            unsafe {
                let _ = low_level_mouse_proc(
                    0,
                    WPARAM(WM_LBUTTONDOWN as usize),
                    LPARAM(&ms as *const MSLLHOOKSTRUCT as isize),
                );
                let _ = low_level_mouse_proc(
                    0,
                    WPARAM(WM_LBUTTONUP as usize),
                    LPARAM(&ms as *const MSLLHOOKSTRUCT as isize),
                );
            }
            assert!(mouse_activity_seq() > seq_before);
            assert!(events.lock().unwrap().is_empty());
            assert!(!PRESS_ACTIVE.load(Ordering::Relaxed));

            // 2. Enabled dispatch with POPUP_OR_PROBE_ACTIVE=false: idle single clicks bump
            //    MOUSE_ACTIVITY_SEQ and emit ZERO MouseEvent::Press wakeups!
            //    (Use distinct click positions > double-click radius so we test single clicks,
            //    not rapid multi-click selection gestures.)
            set_popup_dispatch_active(true);
            set_popup_or_probe_active(false);
            assert!(!is_popup_or_probe_active());
            let seq_idle_before = mouse_activity_seq();
            for i in 0..10i32 {
                let click_ms = MSLLHOOKSTRUCT {
                    pt: POINT {
                        x: 100 + (i % 2) * 80,
                        y: 100 + (i / 2) * 80,
                    },
                    ..Default::default()
                };
                unsafe {
                    let _ = low_level_mouse_proc(
                        0,
                        WPARAM(WM_LBUTTONDOWN as usize),
                        LPARAM(&click_ms as *const MSLLHOOKSTRUCT as isize),
                    );
                    let _ = low_level_mouse_proc(
                        0,
                        WPARAM(WM_LBUTTONUP as usize),
                        LPARAM(&click_ms as *const MSLLHOOKSTRUCT as isize),
                    );
                }
            }
            assert!(mouse_activity_seq() >= seq_idle_before + 10);
            assert!(
                events.lock().unwrap().is_empty(),
                "idle single clicks with POPUP_OR_PROBE_ACTIVE=false must not wake UI thread"
            );

            // 3. Enabled dispatch with POPUP_OR_PROBE_ACTIVE=true: WM_LBUTTONDOWN emits MouseEvent::Press.
            set_popup_or_probe_active(true);
            assert!(is_popup_or_probe_active());
            unsafe {
                let _ = low_level_mouse_proc(
                    0,
                    WPARAM(WM_LBUTTONDOWN as usize),
                    LPARAM(&ms as *const MSLLHOOKSTRUCT as isize),
                );
                let _ = low_level_mouse_proc(
                    0,
                    WPARAM(WM_LBUTTONUP as usize),
                    LPARAM(&ms as *const MSLLHOOKSTRUCT as isize),
                );
            }
            assert_eq!(events.lock().unwrap().len(), 1);
            assert!(matches!(events.lock().unwrap()[0], MouseEvent::Press { .. }));
            assert!(!PRESS_ACTIVE.load(Ordering::Relaxed));

            HOOK_CTX.with(|cell| {
                *cell.borrow_mut() = None;
            });
        })
        .join()
        .unwrap();
        set_popup_dispatch_active(true);
        set_popup_or_probe_active(false);
    }

    #[test]
    fn mouse_thresholds_scale_proportionally_with_monitor_dpi() {
        // When OS does not scale SM_CXDRAG natively (returns 4 for all DPIs), scale linearly.
        assert_eq!(compute_metric_for_dpi(4, 4, 96), 4);
        assert_eq!(compute_metric_for_dpi(4, 4, 144), 6);
        assert_eq!(compute_metric_for_dpi(4, 4, 192), 8);
        assert_eq!(compute_metric_for_dpi(4, 4, 240), 10);

        // When OS already returns a scaled metric for higher DPI, preserve it.
        assert_eq!(compute_metric_for_dpi(4, 8, 192), 8);

        // Live Win32 query across 96 vs 192 DPI must increase thresholds monotonically.
        let t96 = thresholds_for_dpi(96);
        let t192 = thresholds_for_dpi(192);
        assert!(t96.drag_x >= 1 && t96.drag_y >= 1);
        assert!(t96.double_x >= 1 && t96.double_y >= 1);
        assert!(
            t192.drag_x > t96.drag_x && t192.drag_y > t96.drag_y,
            "expected 200% DPI drag threshold ({t192:?}) > 100% DPI ({t96:?})"
        );
        assert!(
            t192.double_x > t96.double_x && t192.double_y > t96.double_y,
            "expected 200% DPI double-click threshold ({t192:?}) > 100% DPI ({t96:?})"
        );
    }

    #[test]
    fn low_level_mouse_proc_increments_activity_seq_and_swallows_enabled_xbutton() {
        let _guard_lock = PROC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::thread::spawn(|| {
            let captured = Arc::new(Mutex::new(Vec::<(u8, i32, i32)>::new()));
            let captured_bg = Arc::clone(&captured);
            let mask = Arc::new(AtomicU8::new(encode_side_button_mask(true, false)));
            let cb: Arc<Mutex<Option<SideButtonCallback>>> = Arc::new(Mutex::new(Some(Arc::new(
                move |btn, x, y| {
                    captured_bg.lock().unwrap().push((btn, x, y));
                },
            ))));

            HOOK_CTX.with(|cell| {
                *cell.borrow_mut() = Some(HookContext {
                    pid: std::process::id(),
                    serial: 0,
                    press: None,
                    prev_click: None,
                    cached_thresholds: None,
                    cached_double_click: None,
                    callback: Arc::new(|_| {}),
                    side_btn_mask: Arc::clone(&mask),
                    side_btn_cb: Arc::clone(&cb),
                    swallowed_xbuttons: 0,
                });
            });

            // 1. All 6 activity messages increment MOUSE_ACTIVITY_SEQ.
            for msg in [
                WM_LBUTTONDOWN,
                WM_RBUTTONDOWN,
                WM_MBUTTONDOWN,
                WM_MOUSEWHEEL,
                WM_MOUSEHWHEEL,
                WM_XBUTTONDOWN,
            ] {
                let before = mouse_activity_seq();
                let ms = MSLLHOOKSTRUCT::default();
                unsafe {
                    let _ = low_level_mouse_proc(
                        0,
                        WPARAM(msg as usize),
                        LPARAM(&ms as *const MSLLHOOKSTRUCT as isize),
                    );
                }
                assert!(
                    mouse_activity_seq() > before,
                    "message 0x{msg:X} must increment mouse_activity_seq"
                );
            }

            // 2. XButton2 is disabled (mask = xb1 only): must NOT fire callback & must pass through.
            let ms_xb2 = MSLLHOOKSTRUCT {
                pt: POINT { x: 400, y: 300 },
                mouseData: 2u32 << 16,
                ..Default::default()
            };
            unsafe {
                let res_down = low_level_mouse_proc(
                    0,
                    WPARAM(WM_XBUTTONDOWN as usize),
                    LPARAM(&ms_xb2 as *const MSLLHOOKSTRUCT as isize),
                );
                let res_up = low_level_mouse_proc(
                    0,
                    WPARAM(WM_XBUTTONUP as usize),
                    LPARAM(&ms_xb2 as *const MSLLHOOKSTRUCT as isize),
                );
                assert_eq!(res_down, LRESULT(0));
                assert_eq!(res_up, LRESULT(0));
            }
            assert!(captured.lock().unwrap().is_empty());

            // 3. XButton1 is enabled: consults cached FOREGROUND_IS_FULLSCREEN atomic (0 RPC!).
            //    When cached fullscreen == false, both down and up return LRESULT(1) and fire cb.
            set_foreground_fullscreen(false);
            assert!(!is_foreground_fullscreen_cached());
            let ms_xb1 = MSLLHOOKSTRUCT {
                pt: POINT { x: 512, y: 256 },
                mouseData: 1u32 << 16,
                ..Default::default()
            };
            unsafe {
                let res_down = low_level_mouse_proc(
                    0,
                    WPARAM(WM_XBUTTONDOWN as usize),
                    LPARAM(&ms_xb1 as *const MSLLHOOKSTRUCT as isize),
                );
                assert_eq!(res_down, LRESULT(1));
                let res_up = low_level_mouse_proc(
                    0,
                    WPARAM(WM_XBUTTONUP as usize),
                    LPARAM(&ms_xb1 as *const MSLLHOOKSTRUCT as isize),
                );
                assert_eq!(res_up, LRESULT(1));
                // Subsequent stray XButton1 UP passes through once cleared.
                let res_up2 = low_level_mouse_proc(
                    0,
                    WPARAM(WM_XBUTTONUP as usize),
                    LPARAM(&ms_xb1 as *const MSLLHOOKSTRUCT as isize),
                );
                assert_eq!(res_up2, LRESULT(0));
            }
            assert_eq!(*captured.lock().unwrap(), vec![(1, 512, 256)]);

            // 4. When cached fullscreen == true, enabled XButton1 passes through (LRESULT(0))
            //    and must NOT invoke the callback.
            set_foreground_fullscreen(true);
            assert!(is_foreground_fullscreen_cached());
            unsafe {
                let res_down = low_level_mouse_proc(
                    0,
                    WPARAM(WM_XBUTTONDOWN as usize),
                    LPARAM(&ms_xb1 as *const MSLLHOOKSTRUCT as isize),
                );
                let res_up = low_level_mouse_proc(
                    0,
                    WPARAM(WM_XBUTTONUP as usize),
                    LPARAM(&ms_xb1 as *const MSLLHOOKSTRUCT as isize),
                );
                assert_eq!(res_down, LRESULT(0));
                assert_eq!(res_up, LRESULT(0));
            }
            assert_eq!(
                *captured.lock().unwrap(),
                vec![(1, 512, 256)],
                "side button must pass through when cached foreground fullscreen is true"
            );
            set_foreground_fullscreen(false);

            HOOK_CTX.with(|cell| {
                *cell.borrow_mut() = None;
            });
        })
        .join()
        .unwrap();
    }

    #[test]
    fn normalize_and_qualify_drag_ocr_rect_enforces_thresholds_clamping_and_dpi() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        // Reversed drag endpoints normalize cleanly
        let norm = normalize_drag_rect(340, 220, 120, 180);
        assert_eq!(
            norm,
            RECT {
                left: 120,
                top: 180,
                right: 340,
                bottom: 220,
            }
        );

        // Valid text-block drag at 96 DPI gets glyph padding and stays inside work area
        let q = qualify_drag_ocr_rect(norm, work, 96).expect("valid drag rect");
        assert_eq!(q.left, 114);
        assert_eq!(q.top, 176);
        assert_eq!(q.right, 346);
        assert_eq!(q.bottom, 224);

        // Tiny accidental slip rejected (below width or height threshold)
        assert!(qualify_drag_ocr_rect(
            RECT {
                left: 100,
                top: 100,
                right: 118,
                bottom: 118,
            },
            work,
            96
        )
        .is_none());
        assert!(qualify_drag_ocr_rect(
            RECT {
                left: 100,
                top: 100,
                right: 260,
                bottom: 106,
            },
            work,
            96
        )
        .is_none());

        // Higher DPI scales minimum thresholds proportionally (30x16 passes at 96 DPI, rejected at 192 DPI)
        let small_96 = RECT {
            left: 200,
            top: 200,
            right: 230,
            bottom: 216,
        };
        assert!(qualify_drag_ocr_rect(small_96, work, 96).is_some());
        assert!(qualify_drag_ocr_rect(small_96, work, 192).is_none());

        // Full-desktop lasso (>= 85% width & height) rejected
        assert!(qualify_drag_ocr_rect(
            RECT {
                left: 10,
                top: 10,
                right: 1900,
                bottom: 1020,
            },
            work,
            96
        )
        .is_none());

        // Edge drag clamps cleanly to monitor work area
        let edge = qualify_drag_ocr_rect(
            RECT {
                left: 0,
                top: 0,
                right: 160,
                bottom: 40,
            },
            work,
            96,
        )
        .expect("edge drag should clamp instead of failing");
        assert_eq!(edge.left, 0);
        assert_eq!(edge.top, 0);
    }

    #[test]
    fn drag_ocr_window_class_filter_blocks_desktop_taskbar_and_explorer_views_but_allows_readers() {
        // Desktop & taskbar shell lassos must be excluded
        assert!(is_drag_ocr_excluded_window_class("Progman", "SysListView32", "explorer.exe"));
        assert!(is_drag_ocr_excluded_window_class("WorkerW", "SHELLDLL_DefView", "explorer.exe"));
        assert!(is_drag_ocr_excluded_window_class("Shell_TrayWnd", "MSTaskListWClass", "explorer.exe"));
        assert!(is_drag_ocr_excluded_window_class("Shell_SecondaryTrayWnd", "", "explorer.exe"));

        // File Explorer windows and file views must be excluded
        assert!(is_drag_ocr_excluded_window_class("CabinetWClass", "DirectUIHWND", "explorer.exe"));
        assert!(is_drag_ocr_excluded_window_class("ExploreWClass", "SysListView32", "explorer.exe"));
        assert!(is_drag_ocr_excluded_window_class("#32770", "SHELLDLL_DefView", "notepad.exe"));
        assert!(is_drag_ocr_excluded_window_class("ApplicationFrameWindow", "SysListView32", "explorer.exe"));

        // Scanned PDF viewers, image viewers, and browsers must remain allowed
        assert!(!is_drag_ocr_excluded_window_class("SUMATRA_PDF_FRAME", "SUMATRA_PDF_CANVAS", "sumatrapdf.exe"));
        assert!(!is_drag_ocr_excluded_window_class("Chrome_WidgetWin_1", "Chrome_RenderWidgetHostHWND", "msedge.exe"));
        assert!(!is_drag_ocr_excluded_window_class("Qt5QWindowIcon", "Qt5QWindowIcon", "cajviewer.exe"));
    }

    #[test]
    fn mouse_hook_supports_on_demand_suspend_resume_and_fullscreen_idle_policy() {
        // Policy matrix:
        // 1. All triggers disabled -> unhooked (zero 1000-8000Hz event tax).
        assert!(!should_keep_mouse_hook_active(false, false, false, false, false));
        // 2. Fullscreen game/video -> unhooked unless a popup/badge is currently visible.
        assert!(!should_keep_mouse_hook_active(false, true, true, true, true));
        assert!(should_keep_mouse_hook_active(true, false, false, false, true));
        // 3. Any single active trigger on desktop keeps WH_MOUSE_LL active.
        assert!(should_keep_mouse_hook_active(false, true, false, false, false));
        assert!(should_keep_mouse_hook_active(false, false, true, false, false));
        assert!(should_keep_mouse_hook_active(false, false, false, true, false));

        // Live Win32 hook lifecycle: start initially suspended -> resume -> suspend -> resume -> drop.
        let hook = MouseHook::start_with_initial_state(false, |_| {})
            .expect("initially suspended MouseHook must start cleanly");
        assert!(!hook.is_hook_installed());
        assert!(hook.is_suspended());

        assert!(hook.resume(), "resume() must install WH_MOUSE_LL");
        assert!(hook.is_hook_installed());
        assert!(!hook.is_suspended());

        assert!(hook.suspend(), "suspend() must unhook WH_MOUSE_LL");
        assert!(!hook.is_hook_installed());
        assert!(hook.is_suspended());

        assert!(hook.set_active(true));
        assert!(hook.is_hook_installed());
        drop(hook);
    }
}
