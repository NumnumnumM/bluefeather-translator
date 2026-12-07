//! Multi-monitor translucent screenshot region selector overlay.
//! Drag to select a screen rectangle; Esc or right-click cancels.

use crate::platform::theme::{all_monitors, MonitorMetrics};
use std::cell::RefCell;
use std::sync::OnceLock;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetStockObject, InvalidateRect, RoundRect, SelectObject, SetBkMode, SetTextColor,
    DT_CENTER, DT_SINGLELINE, DT_VCENTER, HGDIOBJ, NULL_BRUSH, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, LoadCursorW, RegisterClassExW,
    SetForegroundWindow, SetLayeredWindowAttributes, SetWindowPos, ShowWindow, HWND_TOPMOST,
    IDC_CROSS, LWA_ALPHA, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_SHOW, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const MIN_REGION: i32 = 8;

#[derive(Clone, Copy)]
pub enum OverlayResult {
    Selected { bounds: RECT, cursor: POINT },
    Cancelled,
}

struct OverlaySession {
    windows: Vec<(HWND, MonitorMetrics)>,
    origin: Option<POINT>,
    current: Option<POINT>,
    callback: Box<dyn FnOnce(OverlayResult)>,
}

thread_local! {
    static OVERLAY: RefCell<Option<OverlaySession>> = const { RefCell::new(None) };
}

static OVERLAY_CLASS: OnceLock<()> = OnceLock::new();

fn ensure_class() {
    OVERLAY_CLASS.get_or_init(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
            lpszClassName: w!("BluefeatherScreenOverlay"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    });
}

pub fn show_screen_overlay<F>(on_done: F) -> Result<(), String>
where
    F: FnOnce(OverlayResult) + 'static,
{
    close_screen_overlay();
    ensure_class();
    let monitors = all_monitors();
    if monitors.is_empty() {
        return Err("无法获取显示器范围。".into());
    }
    let mut cur = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cur);
    }
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let mut windows = Vec::with_capacity(monitors.len());
    let mut focus_hwnd = HWND::default();

    for mon in monitors {
        let w = mon.bounds.right - mon.bounds.left;
        let h = mon.bounds.bottom - mon.bounds.top;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                w!("BluefeatherScreenOverlay"),
                w!("截屏翻译选区"),
                WS_POPUP,
                mon.bounds.left,
                mon.bounds.top,
                w,
                h,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .map_err(|_| "无法显示截图选区。".to_string())?
        };
        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 120, LWA_ALPHA);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                mon.bounds.left,
                mon.bounds.top,
                w,
                h,
                SWP_SHOWWINDOW | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        if cur.x >= mon.bounds.left
            && cur.x < mon.bounds.right
            && cur.y >= mon.bounds.top
            && cur.y < mon.bounds.bottom
        {
            focus_hwnd = hwnd;
        }
        windows.push((hwnd, mon));
    }

    if focus_hwnd.0.is_null() {
        focus_hwnd = windows[0].0;
    }
    OVERLAY.with(|c| {
        *c.borrow_mut() = Some(OverlaySession {
            windows,
            origin: None,
            current: None,
            callback: Box::new(on_done),
        });
    });
    unsafe {
        let _ = SetForegroundWindow(focus_hwnd);
    }
    Ok(())
}

pub fn close_screen_overlay() {
    let sess = OVERLAY.with(|c| c.borrow_mut().take());
    if let Some(s) = sess {
        unsafe {
            let _ = ReleaseCapture();
            for (hwnd, _) in s.windows {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

pub fn is_overlay_active() -> bool {
    OVERLAY.with(|c| c.borrow().is_some())
}

fn finish_overlay(result: OverlayResult) {
    let sess = OVERLAY.with(|c| c.try_borrow_mut().ok().and_then(|mut b| b.take()));
    if let Some(s) = sess {
        unsafe {
            let _ = ReleaseCapture();
            for (hwnd, _) in s.windows {
                let _ = DestroyWindow(hwnd);
            }
        }
        (s.callback)(result);
    }
}

fn repaint_all() {
    OVERLAY.with(|c| {
        if let Ok(b) = c.try_borrow() {
            if let Some(ref s) = *b {
                for &(hwnd, _) in &s.windows {
                    unsafe {
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
        }
    });
}

fn normalized_rect(a: POINT, b: POINT) -> RECT {
    RECT {
        left: a.x.min(b.x),
        top: a.y.min(b.y),
        right: a.x.max(b.x),
        bottom: a.y.max(b.y),
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                finish_overlay(OverlayResult::Cancelled);
                return LRESULT(0);
            }
        }
        WM_RBUTTONDOWN => {
            finish_overlay(OverlayResult::Cancelled);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            SetCapture(hwnd);
            OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        s.origin = Some(pt);
                        s.current = Some(pt);
                    }
                }
            });
            repaint_all();
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let dragging = OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        if s.origin.is_some() {
                            let mut pt = POINT::default();
                            let _ = GetCursorPos(&mut pt);
                            s.current = Some(pt);
                            return true;
                        }
                    }
                }
                false
            });
            if dragging {
                repaint_all();
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let sel = OVERLAY.with(|c| {
                c.try_borrow()
                    .ok()
                    .and_then(|b| b.as_ref().and_then(|s| s.origin.map(|o| (o, s.current.unwrap_or(o)))))
            });
            if let Some((orig, _)) = sel {
                let mut cur = POINT::default();
                let _ = GetCursorPos(&mut cur);
                let bounds = normalized_rect(orig, cur);
                if (bounds.right - bounds.left) >= MIN_REGION
                    && (bounds.bottom - bounds.top) >= MIN_REGION
                {
                    finish_overlay(OverlayResult::Selected { bounds, cursor: cur });
                } else {
                    finish_overlay(OverlayResult::Cancelled);
                }
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut client = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
            let bg = CreateSolidBrush(COLORREF(0x00241810)); // deep slate BGR
            FillRect(hdc, &client, bg);
            let _ = DeleteObject(bg);

            OVERLAY.with(|c| {
                let Ok(borrow) = c.try_borrow() else {
                    return;
                };
                let Some(s) = borrow.as_ref() else {
                    return;
                };
                let Some(&(_, mon)) = s.windows.iter().find(|(h, _)| *h == hwnd) else {
                    return;
                };
                if let (Some(orig), Some(cur)) = (s.origin, s.current) {
                    let g = normalized_rect(orig, cur);
                    let local = RECT {
                        left: g.left - mon.bounds.left,
                        top: g.top - mon.bounds.top,
                        right: g.right - mon.bounds.left,
                        bottom: g.bottom - mon.bounds.top,
                    };
                    // Bright cobalt frame
                    let fill = CreateSolidBrush(COLORREF(0x00FFDFBD));
                    let pen = CreatePen(PS_SOLID, 3, COLORREF(0x00FF9638)); // vibrant sky-blue BGR
                    let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
                    let old_b = SelectObject(hdc, GetStockObject(NULL_BRUSH));
                    let _ = windows::Win32::Graphics::Gdi::Rectangle(
                        hdc,
                        local.left,
                        local.top,
                        local.right,
                        local.bottom,
                    );
                    let _ = SelectObject(hdc, old_p);
                    let _ = SelectObject(hdc, old_b);
                    let _ = DeleteObject(HGDIOBJ(pen.0));
                    let _ = DeleteObject(HGDIOBJ(fill.0));
                } else {
                    // Guide banner at top-center
                    let gw = mon.px(350);
                    let gh = mon.px(42);
                    let cx = (client.right - client.left) / 2;
                    let mut pill = RECT {
                        left: cx - gw / 2,
                        top: mon.px(22),
                        right: cx + gw / 2,
                        bottom: mon.px(22) + gh,
                    };
                    let pbg = CreateSolidBrush(COLORREF(0x002A1E15));
                    let ppen = CreatePen(PS_SOLID, 1, COLORREF(0x00CF5721));
                    let op = SelectObject(hdc, HGDIOBJ(ppen.0));
                    let ob = SelectObject(hdc, HGDIOBJ(pbg.0));
                    let _ = RoundRect(hdc, pill.left, pill.top, pill.right, pill.bottom, 12, 12);
                    let _ = SelectObject(hdc, op);
                    let _ = SelectObject(hdc, ob);
                    let _ = DeleteObject(HGDIOBJ(ppen.0));
                    let _ = DeleteObject(HGDIOBJ(pbg.0));

                    SetBkMode(hdc, TRANSPARENT);
                    SetTextColor(hdc, COLORREF(0x00FFFFFF));
                    let mut txt: Vec<u16> = HSTRING::from("拖动鼠标框选翻译区域 · Esc 或右键取消")
                        .as_wide()
                        .to_vec();
                    DrawTextW(hdc, &mut txt, &mut pill, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
