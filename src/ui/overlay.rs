//! Multi-monitor frozen-screen screenshot region selector overlay.
//!
//! Captures crisp full-color monitor bitmaps before displaying the overlay so
//! pop-up menus and videos freeze immediately. Renders a darkened translucent
//! veil outside the selection, 100% original crisp brightness inside, a Fluent
//! cobalt border with corner handles, a live pixel dimension pill (`420 × 128`),
//! and a floating post-selection action bar (`翻译`, `仅识字`, `取消`).

use crate::platform::theme::{all_monitors, MonitorMetrics};
use std::cell::RefCell;
use std::sync::OnceLock;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, GdiAlphaBlend, GetDC,
    GetStockObject, InvalidateRect, ReleaseDC, RoundRect, SelectObject, SetBkMode, SetTextColor,
    UpdateWindow, AC_SRC_OVER, BLENDFUNCTION, CAPTUREBLT, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_NORMAL,
    FW_SEMIBOLD, HBITMAP, HDC, HFONT, HGDIOBJ, NULL_BRUSH, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos, LoadCursorW,
    RegisterClassExW, SetCursor, SetForegroundWindow, SetWindowPos, ShowWindow, HWND_TOPMOST,
    IDC_CROSS, IDC_HAND, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_SHOW, WM_CAPTURECHANGED,
    WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT,
    WM_RBUTTONDOWN, WM_SETCURSOR, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const MIN_REGION: i32 = 8;

#[inline]
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(((b as u32) << 16) | ((g as u32) << 8) | (r as u32))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayResult {
    Selected { bounds: RECT, cursor: POINT },
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayAction {
    Translate,
    OcrOnly,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionBarButton {
    Translate,
    OcrOnly,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionBarLayout {
    pub bar: RECT,
    pub translate_btn: RECT,
    pub ocr_only_btn: RECT,
    pub cancel_btn: RECT,
}

impl ActionBarLayout {
    pub fn hit_test(&self, pt: POINT) -> Option<ActionBarButton> {
        if pt_in_rect(self.translate_btn, pt) {
            Some(ActionBarButton::Translate)
        } else if pt_in_rect(self.ocr_only_btn, pt) {
            Some(ActionBarButton::OcrOnly)
        } else if pt_in_rect(self.cancel_btn, pt) {
            Some(ActionBarButton::Cancel)
        } else {
            None
        }
    }
}

fn pt_in_rect(r: RECT, pt: POINT) -> bool {
    pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
}

/// Compute the floating action bar and button rectangles in global screen coordinates,
/// anchored below `bounds` and clamped cleanly inside `mon.bounds`.
pub fn compute_action_bar_layout(bounds: RECT, mon: &MonitorMetrics) -> ActionBarLayout {
    let pad = mon.px(6);
    let gap = mon.px(6);
    let btn_h = mon.px(30);
    let w_tr = mon.px(68);
    let w_ocr = mon.px(78);
    let w_cancel = mon.px(64);
    let bar_w = pad * 2 + w_tr + w_ocr + w_cancel + gap * 2;
    let bar_h = pad * 2 + btn_h;
    let margin = mon.px(10);

    let mut left = bounds.right - bar_w;
    let min_x = mon.bounds.left + margin;
    let max_x = (mon.bounds.right - margin - bar_w).max(min_x);
    if left < min_x {
        left = min_x;
    }
    if left > max_x {
        left = max_x;
    }

    let below_top = bounds.bottom + margin;
    let above_top = bounds.top - margin - bar_h;
    let top = if below_top + bar_h <= mon.bounds.bottom - margin {
        below_top
    } else if above_top >= mon.bounds.top + margin {
        above_top
    } else {
        // Full-screen or tall selection: tuck cleanly inside bottom-right of selection
        let inside_top = bounds.bottom - margin - bar_h;
        let min_y = mon.bounds.top + margin;
        let max_y = (mon.bounds.bottom - margin - bar_h).max(min_y);
        inside_top.clamp(min_y, max_y)
    };

    let bar = RECT {
        left,
        top,
        right: left + bar_w,
        bottom: top + bar_h,
    };
    let bx0 = left + pad;
    let by0 = top + pad;
    let translate_btn = RECT {
        left: bx0,
        top: by0,
        right: bx0 + w_tr,
        bottom: by0 + btn_h,
    };
    let bx1 = translate_btn.right + gap;
    let ocr_only_btn = RECT {
        left: bx1,
        top: by0,
        right: bx1 + w_ocr,
        bottom: by0 + btn_h,
    };
    let bx2 = ocr_only_btn.right + gap;
    let cancel_btn = RECT {
        left: bx2,
        top: by0,
        right: bx2 + w_cancel,
        bottom: by0 + btn_h,
    };

    ActionBarLayout {
        bar,
        translate_btn,
        ocr_only_btn,
        cancel_btn,
    }
}

struct OverlayWindow {
    hwnd: HWND,
    mon: MonitorMetrics,
    frozen_bmp: HBITMAP,
    dimmed_bmp: HBITMAP,
    back_bmp: HBITMAP,
    font_ui: HFONT,
    font_pill: HFONT,
}

impl OverlayWindow {
    unsafe fn free_gdi(&mut self) {
        if !self.frozen_bmp.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(self.frozen_bmp.0));
            self.frozen_bmp = HBITMAP::default();
        }
        if !self.dimmed_bmp.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(self.dimmed_bmp.0));
            self.dimmed_bmp = HBITMAP::default();
        }
        if !self.back_bmp.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(self.back_bmp.0));
            self.back_bmp = HBITMAP::default();
        }
        if !self.font_ui.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(self.font_ui.0));
            self.font_ui = HFONT::default();
        }
        if !self.font_pill.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(self.font_pill.0));
            self.font_pill = HFONT::default();
        }
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        unsafe {
            self.free_gdi();
        }
    }
}

enum OverlayPhase {
    Idle,
    Dragging {
        origin: POINT,
        current: POINT,
    },
    Confirming {
        bounds: RECT,
        cursor: POINT,
        action_bar: ActionBarLayout,
        action_bar_hwnd: HWND,
        hover: Option<ActionBarButton>,
    },
}

struct OverlaySession {
    windows: Vec<OverlayWindow>,
    default_ocr_only: bool,
    phase: OverlayPhase,
    callback: Box<dyn FnOnce(OverlayAction, RECT, POINT)>,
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

unsafe fn create_ui_font(height_px: i32, semibold: bool) -> HFONT {
    CreateFontW(
        -height_px.max(10),
        0,
        0,
        0,
        if semibold {
            FW_SEMIBOLD.0 as i32
        } else {
            FW_NORMAL.0 as i32
        },
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_DEFAULT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        CLEARTYPE_QUALITY.0 as u32,
        (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
        w!("Microsoft YaHei UI"),
    )
}

/// Capture full-color frozen bitmap, pre-dimmed backdrop bitmap, and reusable backbuffer
/// for a monitor BEFORE showing any overlay window.
unsafe fn capture_monitor_surfaces(mon: &MonitorMetrics) -> (HBITMAP, HBITMAP, HBITMAP) {
    let w = mon.bounds.right - mon.bounds.left;
    let h = mon.bounds.bottom - mon.bounds.top;
    if w <= 0 || h <= 0 {
        return (HBITMAP::default(), HBITMAP::default(), HBITMAP::default());
    }
    let screen_dc = GetDC(HWND::default());
    if screen_dc.0.is_null() {
        return (HBITMAP::default(), HBITMAP::default(), HBITMAP::default());
    }
    let mem_dc = CreateCompatibleDC(screen_dc);
    if mem_dc.0.is_null() {
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return (HBITMAP::default(), HBITMAP::default(), HBITMAP::default());
    }

    let frozen_bmp = CreateCompatibleBitmap(screen_dc, w, h);
    if frozen_bmp.0.is_null() {
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return (HBITMAP::default(), HBITMAP::default(), HBITMAP::default());
    }
    let old = SelectObject(mem_dc, HGDIOBJ(frozen_bmp.0));
    let ok = BitBlt(
        mem_dc,
        0,
        0,
        w,
        h,
        screen_dc,
        mon.bounds.left,
        mon.bounds.top,
        SRCCOPY | CAPTUREBLT,
    )
    .is_ok();
    let _ = SelectObject(mem_dc, old);
    if !ok {
        let _ = DeleteObject(HGDIOBJ(frozen_bmp.0));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return (HBITMAP::default(), HBITMAP::default(), HBITMAP::default());
    }

    let dimmed_bmp = CreateCompatibleBitmap(screen_dc, w, h);
    if !dimmed_bmp.0.is_null() {
        let src_dc = CreateCompatibleDC(screen_dc);
        let tint_dc = CreateCompatibleDC(screen_dc);
        let tint_bmp = CreateCompatibleBitmap(screen_dc, 1, 1);
        if !src_dc.0.is_null() && !tint_dc.0.is_null() && !tint_bmp.0.is_null() {
            let old_dst = SelectObject(mem_dc, HGDIOBJ(dimmed_bmp.0));
            let old_src = SelectObject(src_dc, HGDIOBJ(frozen_bmp.0));
            let _ = BitBlt(mem_dc, 0, 0, w, h, src_dc, 0, 0, SRCCOPY);

            let old_tint = SelectObject(tint_dc, HGDIOBJ(tint_bmp.0));
            let tint_brush = CreateSolidBrush(rgb(10, 16, 28));
            let one_px = RECT {
                left: 0,
                top: 0,
                right: 1,
                bottom: 1,
            };
            FillRect(tint_dc, &one_px, tint_brush);
            let _ = DeleteObject(HGDIOBJ(tint_brush.0));

            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 132,
                AlphaFormat: 0,
            };
            let _ = GdiAlphaBlend(mem_dc, 0, 0, w, h, tint_dc, 0, 0, 1, 1, blend);

            let _ = SelectObject(tint_dc, old_tint);
            let _ = SelectObject(src_dc, old_src);
            let _ = SelectObject(mem_dc, old_dst);
        }
        if !tint_bmp.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(tint_bmp.0));
        }
        if !tint_dc.0.is_null() {
            let _ = DeleteDC(tint_dc);
        }
        if !src_dc.0.is_null() {
            let _ = DeleteDC(src_dc);
        }
    }

    let back_bmp = CreateCompatibleBitmap(screen_dc, w, h);
    let _ = DeleteDC(mem_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);
    (frozen_bmp, dimmed_bmp, back_bmp)
}

/// Backwards-compatible screenshot overlay entry point (delegates to `show_screen_overlay_v2`).
pub fn show_screen_overlay<F>(on_done: F) -> Result<(), String>
where
    F: FnOnce(OverlayResult) + 'static,
{
    show_screen_overlay_v2(false, move |action, bounds, cursor| match action {
        OverlayAction::Translate | OverlayAction::OcrOnly => {
            on_done(OverlayResult::Selected { bounds, cursor });
        }
        OverlayAction::Cancelled => on_done(OverlayResult::Cancelled),
    })
}

/// Show the upgraded frozen-screen screenshot overlay with floating post-selection
/// action bar (`翻译`, `仅识字`, `取消`).
///
/// `default_ocr_only` controls which primary action is highlighted and triggered by `Enter`.
pub fn show_screen_overlay_v2<F>(default_ocr_only: bool, on_done: F) -> Result<(), String>
where
    F: FnOnce(OverlayAction, RECT, POINT) + 'static,
{
    close_screen_overlay();
    ensure_class();
    let monitors = all_monitors();
    if monitors.is_empty() {
        return Err("无法获取显示器范围。".into());
    }

    // 1. Freeze ALL monitors BEFORE creating or displaying any overlay window.
    let mut captured: Vec<(MonitorMetrics, HBITMAP, HBITMAP, HBITMAP)> =
        Vec::with_capacity(monitors.len());
    for mon in monitors {
        let (frozen, dimmed, back) = unsafe { capture_monitor_surfaces(&mon) };
        captured.push((mon, frozen, dimmed, back));
    }

    let mut cur = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cur);
    }
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let mut windows: Vec<OverlayWindow> = Vec::with_capacity(captured.len());
    let mut focus_hwnd = HWND::default();

    for (mon, frozen_bmp, dimmed_bmp, back_bmp) in captured {
        let w = mon.bounds.right - mon.bounds.left;
        let h = mon.bounds.bottom - mon.bounds.top;
        let create_res = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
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
        };
        let hwnd = match create_res {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    if !frozen_bmp.0.is_null() {
                        let _ = DeleteObject(HGDIOBJ(frozen_bmp.0));
                    }
                    if !dimmed_bmp.0.is_null() {
                        let _ = DeleteObject(HGDIOBJ(dimmed_bmp.0));
                    }
                    if !back_bmp.0.is_null() {
                        let _ = DeleteObject(HGDIOBJ(back_bmp.0));
                    }
                    for win in &windows {
                        let _ = DestroyWindow(win.hwnd);
                    }
                }
                return Err("无法显示截图选区。".into());
            }
        };

        let font_ui = unsafe { create_ui_font(mon.px(14), true) };
        let font_pill = unsafe { create_ui_font(mon.px(13), true) };

        if cur.x >= mon.bounds.left
            && cur.x < mon.bounds.right
            && cur.y >= mon.bounds.top
            && cur.y < mon.bounds.bottom
        {
            focus_hwnd = hwnd;
        }
        windows.push(OverlayWindow {
            hwnd,
            mon,
            frozen_bmp,
            dimmed_bmp,
            back_bmp,
            font_ui,
            font_pill,
        });
    }

    if focus_hwnd.0.is_null() {
        focus_hwnd = windows[0].hwnd;
    }

    let hwnds_and_bounds: Vec<(HWND, RECT)> =
        windows.iter().map(|w| (w.hwnd, w.mon.bounds)).collect();

    OVERLAY.with(|c| {
        *c.borrow_mut() = Some(OverlaySession {
            windows,
            default_ocr_only,
            phase: OverlayPhase::Idle,
            callback: Box::new(on_done),
        });
    });

    for (hwnd, b) in hwnds_and_bounds {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                b.left,
                b.top,
                b.right - b.left,
                b.bottom - b.top,
                SWP_SHOWWINDOW | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = UpdateWindow(hwnd);
        }
    }
    unsafe {
        let _ = SetForegroundWindow(focus_hwnd);
        let _ = SetFocus(focus_hwnd);
    }
    Ok(())
}

/// Alias matching `show_screen_overlay_v2` for callers using the mode-aware naming.
pub fn show_screen_overlay_with_mode<F>(default_ocr_only: bool, on_done: F) -> Result<(), String>
where
    F: FnOnce(OverlayAction, RECT, POINT) + 'static,
{
    show_screen_overlay_v2(default_ocr_only, on_done)
}

pub fn close_screen_overlay() {
    let sess = OVERLAY.with(|c| c.try_borrow_mut().ok().and_then(|mut b| b.take()));
    if let Some(mut s) = sess {
        unsafe {
            let _ = ReleaseCapture();
            for win in &mut s.windows {
                let _ = DestroyWindow(win.hwnd);
                win.free_gdi();
            }
        }
    }
}

pub fn is_overlay_active() -> bool {
    OVERLAY.with(|c| c.try_borrow().map(|b| b.is_some()).unwrap_or(false))
}

fn finish_overlay(action: OverlayAction, bounds: RECT, cursor: POINT) {
    let sess = OVERLAY.with(|c| c.try_borrow_mut().ok().and_then(|mut b| b.take()));
    if let Some(mut s) = sess {
        unsafe {
            let _ = ReleaseCapture();
            for win in &mut s.windows {
                let _ = DestroyWindow(win.hwnd);
                win.free_gdi();
            }
        }
        (s.callback)(action, bounds, cursor);
    }
}

fn repaint_all() {
    OVERLAY.with(|c| {
        if let Ok(b) = c.try_borrow() {
            if let Some(ref s) = *b {
                for win in &s.windows {
                    unsafe {
                        let _ = InvalidateRect(win.hwnd, None, false);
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

fn to_local_rect(global: RECT, mon: &MonitorMetrics) -> RECT {
    RECT {
        left: global.left - mon.bounds.left,
        top: global.top - mon.bounds.top,
        right: global.right - mon.bounds.left,
        bottom: global.bottom - mon.bounds.top,
    }
}

fn pick_anchor_monitor(windows: &[OverlayWindow], bounds: RECT) -> Option<(HWND, MonitorMetrics)> {
    let br = POINT {
        x: (bounds.right - 1).max(bounds.left),
        y: (bounds.bottom - 1).max(bounds.top),
    };
    if let Some(w) = windows.iter().find(|w| pt_in_rect(w.mon.bounds, br)) {
        return Some((w.hwnd, w.mon));
    }
    let center = POINT {
        x: (bounds.left + bounds.right) / 2,
        y: (bounds.top + bounds.bottom) / 2,
    };
    if let Some(w) = windows.iter().find(|w| pt_in_rect(w.mon.bounds, center)) {
        return Some((w.hwnd, w.mon));
    }
    windows.first().map(|w| (w.hwnd, w.mon))
}

unsafe fn draw_rounded_box(
    hdc: HDC,
    r: RECT,
    radius: i32,
    fill_color: COLORREF,
    border_color: Option<COLORREF>,
    border_width: i32,
) {
    let brush = CreateSolidBrush(fill_color);
    let pen = match border_color {
        Some(bc) => CreatePen(PS_SOLID, border_width.max(1), bc),
        None => CreatePen(PS_SOLID, 1, fill_color),
    };
    let old_b = SelectObject(hdc, HGDIOBJ(brush.0));
    let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
    let dia = (radius * 2).max(2);
    let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, dia, dia);
    let _ = SelectObject(hdc, old_p);
    let _ = SelectObject(hdc, old_b);
    let _ = DeleteObject(HGDIOBJ(pen.0));
    let _ = DeleteObject(HGDIOBJ(brush.0));
}

unsafe fn draw_selection_chrome(
    hdc: HDC,
    local: RECT,
    global_w: i32,
    global_h: i32,
    client_w: i32,
    client_h: i32,
    mon: &MonitorMetrics,
    font_pill: HFONT,
) {
    // 1. Crisp Fluent cobalt selection border
    let border_w = mon.px(2).max(2);
    let pen = CreatePen(PS_SOLID, border_w, rgb(59, 130, 246));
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

    // 2. Corner handles (and edge midpoints when selection is large enough)
    let half = mon.px(4).max(3);
    let mut handles = vec![
        POINT {
            x: local.left,
            y: local.top,
        },
        POINT {
            x: local.right,
            y: local.top,
        },
        POINT {
            x: local.left,
            y: local.bottom,
        },
        POINT {
            x: local.right,
            y: local.bottom,
        },
    ];
    if (local.right - local.left) >= mon.px(48) {
        let mx = (local.left + local.right) / 2;
        handles.push(POINT {
            x: mx,
            y: local.top,
        });
        handles.push(POINT {
            x: mx,
            y: local.bottom,
        });
    }
    if (local.bottom - local.top) >= mon.px(48) {
        let my = (local.top + local.bottom) / 2;
        handles.push(POINT {
            x: local.left,
            y: my,
        });
        handles.push(POINT {
            x: local.right,
            y: my,
        });
    }

    let handle_fill = CreateSolidBrush(rgb(255, 255, 255));
    let handle_pen = CreatePen(PS_SOLID, mon.px(2).max(1), rgb(33, 87, 207));
    let old_hb = SelectObject(hdc, HGDIOBJ(handle_fill.0));
    let old_hp = SelectObject(hdc, HGDIOBJ(handle_pen.0));
    let hr = mon.px(2).max(2);
    for pt in handles {
        let _ = RoundRect(
            hdc,
            pt.x - half,
            pt.y - half,
            pt.x + half,
            pt.y + half,
            hr,
            hr,
        );
    }
    let _ = SelectObject(hdc, old_hp);
    let _ = SelectObject(hdc, old_hb);
    let _ = DeleteObject(HGDIOBJ(handle_pen.0));
    let _ = DeleteObject(HGDIOBJ(handle_fill.0));

    // 3. Live pixel dimension pill (`420 × 128`)
    let label = format!("{} × {}", global_w.max(0), global_h.max(0));
    let pill_w = mon.px((label.chars().count() as i32) * 8 + 20).max(mon.px(78));
    let pill_h = mon.px(26);
    let gap = mon.px(8);
    let margin = mon.px(6);

    let px = local
        .left
        .clamp(margin, (client_w - margin - pill_w).max(margin));
    let py = if local.top - gap - pill_h >= margin {
        local.top - gap - pill_h
    } else {
        (local.top + gap).clamp(margin, (client_h - margin - pill_h).max(margin))
    };
    let mut pill = RECT {
        left: px,
        top: py,
        right: px + pill_w,
        bottom: py + pill_h,
    };
    draw_rounded_box(
        hdc,
        pill,
        mon.px(6),
        rgb(18, 24, 36),
        Some(rgb(59, 130, 246)),
        1,
    );

    let old_f = if !font_pill.0.is_null() {
        Some(SelectObject(hdc, HGDIOBJ(font_pill.0)))
    } else {
        None
    };
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, rgb(241, 245, 252));
    let mut wide: Vec<u16> = HSTRING::from(label).as_wide().to_vec();
    DrawTextW(
        hdc,
        &mut wide,
        &mut pill,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    if let Some(of) = old_f {
        let _ = SelectObject(hdc, of);
    }
}

unsafe fn draw_action_bar(
    hdc: HDC,
    layout: &ActionBarLayout,
    mon: &MonitorMetrics,
    default_ocr_only: bool,
    hover: Option<ActionBarButton>,
    font_ui: HFONT,
) {
    let bar = to_local_rect(layout.bar, mon);
    draw_rounded_box(
        hdc,
        bar,
        mon.px(10),
        rgb(20, 26, 38),
        Some(rgb(58, 76, 108)),
        1,
    );

    let old_f = if !font_ui.0.is_null() {
        Some(SelectObject(hdc, HGDIOBJ(font_ui.0)))
    } else {
        None
    };
    SetBkMode(hdc, TRANSPARENT);

    let buttons = [
        (
            ActionBarButton::Translate,
            to_local_rect(layout.translate_btn, mon),
            "翻译",
            !default_ocr_only,
            false,
        ),
        (
            ActionBarButton::OcrOnly,
            to_local_rect(layout.ocr_only_btn, mon),
            "仅识字",
            default_ocr_only,
            false,
        ),
        (
            ActionBarButton::Cancel,
            to_local_rect(layout.cancel_btn, mon),
            "取消",
            false,
            true,
        ),
    ];

    let btn_r = mon.px(6);
    for (id, mut rect, text, is_primary, is_cancel) in buttons {
        let hovered = hover == Some(id);
        let (fill, border, ink) = if is_primary {
            if hovered {
                (rgb(59, 123, 246), Some(rgb(96, 165, 250)), rgb(255, 255, 255))
            } else {
                (rgb(33, 87, 207), Some(rgb(59, 123, 246)), rgb(255, 255, 255))
            }
        } else if is_cancel && hovered {
            (rgb(185, 56, 68), Some(rgb(220, 82, 94)), rgb(255, 255, 255))
        } else if hovered {
            (rgb(48, 61, 86), Some(rgb(88, 112, 152)), rgb(244, 248, 255))
        } else {
            (rgb(34, 43, 60), Some(rgb(54, 68, 94)), rgb(224, 232, 246))
        };

        draw_rounded_box(hdc, rect, btn_r, fill, border, 1);
        SetTextColor(hdc, ink);
        let mut wide: Vec<u16> = HSTRING::from(text).as_wide().to_vec();
        DrawTextW(
            hdc,
            &mut wide,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }

    if let Some(of) = old_f {
        let _ = SelectObject(hdc, of);
    }
}

unsafe fn draw_guide_banner(
    hdc: HDC,
    client_w: i32,
    mon: &MonitorMetrics,
    default_ocr_only: bool,
    font_ui: HFONT,
) {
    let gw = mon.px(380);
    let gh = mon.px(40);
    let cx = client_w / 2;
    let mut pill = RECT {
        left: cx - gw / 2,
        top: mon.px(22),
        right: cx + gw / 2,
        bottom: mon.px(22) + gh,
    };
    draw_rounded_box(
        hdc,
        pill,
        mon.px(10),
        rgb(20, 26, 38),
        Some(rgb(59, 130, 246)),
        1,
    );

    let old_f = if !font_ui.0.is_null() {
        Some(SelectObject(hdc, HGDIOBJ(font_ui.0)))
    } else {
        None
    };
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, rgb(241, 245, 252));
    let hint = if default_ocr_only {
        "拖动鼠标框选识字区域 · Esc 或右键取消"
    } else {
        "拖动鼠标框选翻译区域 · Esc 或右键取消"
    };
    let mut txt: Vec<u16> = HSTRING::from(hint).as_wide().to_vec();
    DrawTextW(
        hdc,
        &mut txt,
        &mut pill,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    if let Some(of) = old_f {
        let _ = SelectObject(hdc, of);
    }
}

unsafe fn paint_overlay_window(hwnd: HWND, hdc: HDC, session: &OverlaySession) {
    let Some(win) = session.windows.iter().find(|w| w.hwnd == hwnd) else {
        return;
    };
    let mut client = RECT::default();
    let _ = GetClientRect(hwnd, &mut client);
    let cw = client.right - client.left;
    let ch = client.bottom - client.top;
    if cw <= 0 || ch <= 0 {
        return;
    }

    let buf_dc = CreateCompatibleDC(hdc);
    let use_back = !buf_dc.0.is_null() && !win.back_bmp.0.is_null();
    let (target_dc, old_back) = if use_back {
        (buf_dc, Some(SelectObject(buf_dc, HGDIOBJ(win.back_bmp.0))))
    } else {
        (hdc, None)
    };

    // 1. Paint pre-dimmed frozen desktop background (or fallback solid slate)
    let src_dc = CreateCompatibleDC(hdc);
    if !src_dc.0.is_null() && !win.dimmed_bmp.0.is_null() {
        let old_src = SelectObject(src_dc, HGDIOBJ(win.dimmed_bmp.0));
        let _ = BitBlt(target_dc, 0, 0, cw, ch, src_dc, 0, 0, SRCCOPY);
        let _ = SelectObject(src_dc, old_src);
    } else {
        let bg = CreateSolidBrush(rgb(16, 22, 34));
        FillRect(target_dc, &client, bg);
        let _ = DeleteObject(HGDIOBJ(bg.0));
    }

    // 2. Paint selection cutout (100% original crisp brightness!) + Fluent chrome
    let active_bounds = match session.phase {
        OverlayPhase::Idle => None,
        OverlayPhase::Dragging { origin, current } => Some(normalized_rect(origin, current)),
        OverlayPhase::Confirming { bounds, .. } => Some(bounds),
    };

    if let Some(global) = active_bounds {
        let local = to_local_rect(global, &win.mon);
        let vis = RECT {
            left: local.left.max(0),
            top: local.top.max(0),
            right: local.right.min(cw),
            bottom: local.bottom.min(ch),
        };
        if vis.left < vis.right && vis.top < vis.bottom {
            if !src_dc.0.is_null() && !win.frozen_bmp.0.is_null() {
                let old_src = SelectObject(src_dc, HGDIOBJ(win.frozen_bmp.0));
                let _ = BitBlt(
                    target_dc,
                    vis.left,
                    vis.top,
                    vis.right - vis.left,
                    vis.bottom - vis.top,
                    src_dc,
                    vis.left,
                    vis.top,
                    SRCCOPY,
                );
                let _ = SelectObject(src_dc, old_src);
            }
            draw_selection_chrome(
                target_dc,
                local,
                global.right - global.left,
                global.bottom - global.top,
                cw,
                ch,
                &win.mon,
                win.font_pill,
            );
        }

        if let OverlayPhase::Confirming {
            ref action_bar,
            action_bar_hwnd,
            hover,
            ..
        } = session.phase
        {
            if action_bar_hwnd == hwnd {
                draw_action_bar(
                    target_dc,
                    action_bar,
                    &win.mon,
                    session.default_ocr_only,
                    hover,
                    win.font_ui,
                );
            }
        }
    } else {
        draw_guide_banner(target_dc, cw, &win.mon, session.default_ocr_only, win.font_ui);
    }

    if !src_dc.0.is_null() {
        let _ = DeleteDC(src_dc);
    }

    // 3. Atomic flicker-free flip to screen
    if let Some(ob) = old_back {
        let _ = BitBlt(hdc, 0, 0, cw, ch, buf_dc, 0, 0, SRCCOPY);
        let _ = SelectObject(buf_dc, ob);
    }
    if !buf_dc.0.is_null() {
        let _ = DeleteDC(buf_dc);
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => {
            return LRESULT(1);
        }
        WM_CAPTURECHANGED => {
            let reset = OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        if matches!(s.phase, OverlayPhase::Dragging { .. }) {
                            s.phase = OverlayPhase::Idle;
                            return true;
                        }
                    }
                }
                false
            });
            if reset {
                repaint_all();
            }
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let over_btn = OVERLAY.with(|c| {
                if let Ok(b) = c.try_borrow() {
                    if let Some(ref s) = *b {
                        if let OverlayPhase::Confirming { ref action_bar, .. } = s.phase {
                            let mut pt = POINT::default();
                            let _ = GetCursorPos(&mut pt);
                            return action_bar.hit_test(pt).is_some();
                        }
                    }
                }
                false
            });
            let cur_id = if over_btn { IDC_HAND } else { IDC_CROSS };
            if let Ok(hcur) = LoadCursorW(None, cur_id) {
                let _ = SetCursor(hcur);
            }
            return LRESULT(1);
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                finish_overlay(OverlayAction::Cancelled, RECT::default(), POINT::default());
                return LRESULT(0);
            }
            if wparam.0 == VK_RETURN.0 as usize {
                let pending = OVERLAY.with(|c| {
                    c.try_borrow().ok().and_then(|b| {
                        b.as_ref().and_then(|s| match s.phase {
                            OverlayPhase::Confirming { bounds, cursor, .. } => {
                                let act = if s.default_ocr_only {
                                    OverlayAction::OcrOnly
                                } else {
                                    OverlayAction::Translate
                                };
                                Some((act, bounds, cursor))
                            }
                            _ => None,
                        })
                    })
                });
                if let Some((act, bounds, cursor)) = pending {
                    finish_overlay(act, bounds, cursor);
                }
                return LRESULT(0);
            }
        }
        WM_RBUTTONDOWN => {
            finish_overlay(OverlayAction::Cancelled, RECT::default(), POINT::default());
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetFocus(hwnd);

            // Check if clicking one of the floating action bar buttons in Confirming state
            let clicked = OVERLAY.with(|c| {
                c.try_borrow().ok().and_then(|b| {
                    b.as_ref().and_then(|s| match s.phase {
                        OverlayPhase::Confirming {
                            bounds,
                            cursor,
                            ref action_bar,
                            ..
                        } => action_bar.hit_test(pt).map(|btn| (btn, bounds, cursor)),
                        _ => None,
                    })
                })
            });
            if let Some((btn, bounds, cursor)) = clicked {
                let action = match btn {
                    ActionBarButton::Translate => OverlayAction::Translate,
                    ActionBarButton::OcrOnly => OverlayAction::OcrOnly,
                    ActionBarButton::Cancel => OverlayAction::Cancelled,
                };
                finish_overlay(action, bounds, cursor);
                return LRESULT(0);
            }

            // Otherwise start a fresh drag selection
            SetCapture(hwnd);
            OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        s.phase = OverlayPhase::Dragging {
                            origin: pt,
                            current: pt,
                        };
                    }
                }
            });
            repaint_all();
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let need_repaint = OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        match s.phase {
                            OverlayPhase::Dragging {
                                ref mut current, ..
                            } => {
                                *current = pt;
                                return true;
                            }
                            OverlayPhase::Confirming {
                                ref action_bar,
                                ref mut hover,
                                ..
                            } => {
                                let new_hover = action_bar.hit_test(pt);
                                if *hover != new_hover {
                                    *hover = new_hover;
                                    return true;
                                }
                            }
                            OverlayPhase::Idle => {}
                        }
                    }
                }
                false
            });
            if need_repaint {
                repaint_all();
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let mut cur = POINT::default();
            let _ = GetCursorPos(&mut cur);
            let mut should_repaint = false;
            let mut was_dragging = false;

            OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        if let OverlayPhase::Dragging { origin, .. } = s.phase {
                            was_dragging = true;
                            let bounds = normalized_rect(origin, cur);
                            if (bounds.right - bounds.left) >= MIN_REGION
                                && (bounds.bottom - bounds.top) >= MIN_REGION
                            {
                                if let Some((bar_hwnd, bar_mon)) =
                                    pick_anchor_monitor(&s.windows, bounds)
                                {
                                    let action_bar = compute_action_bar_layout(bounds, &bar_mon);
                                    let hover = action_bar.hit_test(cur);
                                    s.phase = OverlayPhase::Confirming {
                                        bounds,
                                        cursor: cur,
                                        action_bar,
                                        action_bar_hwnd: bar_hwnd,
                                        hover,
                                    };
                                    should_repaint = true;
                                }
                            } else {
                                s.phase = OverlayPhase::Idle;
                                should_repaint = true;
                            }
                        }
                    }
                }
            });
            if was_dragging {
                let _ = ReleaseCapture();
            }
            if should_repaint {
                repaint_all();
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            OVERLAY.with(|c| {
                if let Ok(borrow) = c.try_borrow() {
                    if let Some(ref session) = *borrow {
                        paint_overlay_window(hwnd, hdc, session);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
