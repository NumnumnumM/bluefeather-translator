//! Multi-monitor frozen-screen screenshot region selector overlay.
//!
//! Captures crisp full-color monitor bitmaps before displaying the overlay so
//! pop-up menus and videos freeze immediately. Renders a darkened translucent
//! veil outside the selection, 100% original crisp brightness inside, a Fluent
//! cobalt border with 8 interactive resize handles + interior move, a live
//! pixel dimension pill (`420 × 128`), a `4×` pixel-accurate crosshair
//! magnifier loupe during selection/resize, and a floating post-selection
//! action bar (`翻译`, `识字`, `公式`, `贴图`, `取消`).

use crate::platform::screenshot::{MonitorSnapshot, MonitorSnapshotBgra, SharedMonitorSnapshot};
use crate::platform::theme::{all_monitors, MonitorMetrics};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, OnceLock};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush, DeleteDC,
    DeleteObject, DrawTextW, EndPaint, FillRect, GdiAlphaBlend, GetDC, GetPixel, GetStockObject,
    IntersectClipRect, InvalidateRect, LineTo, MoveToEx, Rectangle, ReleaseDC, RestoreDC,
    RoundRect, SaveDC, SelectClipRgn, SelectObject, SetBkMode, SetStretchBltMode, SetTextColor,
    StretchBlt, UpdateWindow, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    CAPTUREBLT, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLORONCOLOR, DEFAULT_CHARSET,
    DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_NORMAL,
    FW_SEMIBOLD, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN, HRGN, NULL_BRUSH, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, PS_SOLID, SRCCOPY, STRETCH_BLT_MODE, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos, LoadCursorW,
    RegisterClassExW, SetCursor, SetForegroundWindow, SetWindowPos, ShowWindow, CS_DBLCLKS,
    HWND_TOPMOST, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
    IDC_SIZENWSE, IDC_SIZEWE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_SHOW, WM_CAPTURECHANGED,
    WM_CLOSE, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_PAINT, WM_PRINTCLIENT, WM_RBUTTONDOWN, WM_SETCURSOR, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const MIN_REGION: i32 = 8;
const LOUPE_ZOOM: i32 = 4;

#[inline]
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(((b as u32) << 16) | ((g as u32) << 8) | (r as u32))
}

/// Full set of screenshot capture intents supported by the frozen-screen overlay,
/// including direct Formula OCR (`OcrFormula`) and direct Pin (`PinImage`) launch modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayCaptureKind {
    Translate,
    OcrOnly,
    PinImage,
    OcrFormula,
}

impl OverlayCaptureKind {
    /// Action bar button highlighted as the primary (`Enter` / double-click) action.
    pub const fn primary_button(self) -> ActionBarButton {
        match self {
            Self::Translate => ActionBarButton::Translate,
            Self::OcrOnly => ActionBarButton::OcrOnly,
            Self::PinImage => ActionBarButton::PinImage,
            Self::OcrFormula => ActionBarButton::Formula,
        }
    }

    /// Top instruction banner hint displayed while awaiting a selection drag.
    pub const fn guide_hint(self) -> &'static str {
        match self {
            Self::Translate => "拖动框选翻译区域 · F 公式 · P 贴图 · Esc 或右键取消",
            Self::OcrOnly => "拖动框选识字区域 · F 公式 · P 贴图 · Esc 或右键取消",
            Self::OcrFormula => "拖拽框选数学公式 · 松开直接识别为 LaTeX 并预览（Esc 取消）",
            Self::PinImage => "拖拽框选区域 · 松开直接置顶贴图（Esc 取消）",
        }
    }
}

/// Outcome of pressing a confirmation keyboard shortcut while a selection is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmKeyOutcome {
    Confirm(OverlayCaptureKind),
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionBarButton {
    Translate,
    OcrOnly,
    Formula,
    PinImage,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionBarLayout {
    pub bar: RECT,
    pub translate_btn: RECT,
    pub ocr_only_btn: RECT,
    pub formula_btn: RECT,
    pub pin_image_btn: RECT,
    pub cancel_btn: RECT,
}

impl ActionBarLayout {
    pub fn hit_test(&self, pt: POINT) -> Option<ActionBarButton> {
        if pt_in_rect(self.translate_btn, pt) {
            Some(ActionBarButton::Translate)
        } else if pt_in_rect(self.ocr_only_btn, pt) {
            Some(ActionBarButton::OcrOnly)
        } else if pt_in_rect(self.formula_btn, pt) {
            Some(ActionBarButton::Formula)
        } else if pt_in_rect(self.pin_image_btn, pt) {
            Some(ActionBarButton::PinImage)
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

#[inline]
fn safe_clamp(val: i32, min: i32, max: i32) -> i32 {
    if min <= max {
        val.clamp(min, max)
    } else {
        min
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeHandle {
    NorthWest,
    North,
    NorthEast,
    East,
    SouthEast,
    South,
    SouthWest,
    West,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfirmHit {
    ActionButton(ActionBarButton),
    ActionBarFrame,
    Handle(ResizeHandle),
    Interior,
}

/// Hit-test the 8 resize handles (4 corners + 4 edges) around `bounds` with a comfortable
/// outward `hit_radius` and an inward margin capped at a quarter of each dimension so even
/// compact single-line selections retain a draggable interior for moving.
pub fn hit_test_resize_handle(bounds: RECT, pt: POINT, hit_radius: i32) -> Option<ResizeHandle> {
    let w = bounds.right - bounds.left;
    let h = bounds.bottom - bounds.top;
    if w <= 0 || h <= 0 {
        return None;
    }

    let r = hit_radius.max(1);
    let in_x = r.min((w / 4).max(1));
    let in_y = r.min((h / 4).max(1));

    // 1. Prioritize the 4 corner handles (breaking ties on tiny rects by nearest Euclidean distance).
    let corners = [
        (
            ResizeHandle::NorthWest,
            bounds.left,
            bounds.top,
            bounds.left - r,
            bounds.left + in_x,
            bounds.top - r,
            bounds.top + in_y,
        ),
        (
            ResizeHandle::NorthEast,
            bounds.right,
            bounds.top,
            bounds.right - in_x,
            bounds.right + r,
            bounds.top - r,
            bounds.top + in_y,
        ),
        (
            ResizeHandle::SouthWest,
            bounds.left,
            bounds.bottom,
            bounds.left - r,
            bounds.left + in_x,
            bounds.bottom - in_y,
            bounds.bottom + r,
        ),
        (
            ResizeHandle::SouthEast,
            bounds.right,
            bounds.bottom,
            bounds.right - in_x,
            bounds.right + r,
            bounds.bottom - in_y,
            bounds.bottom + r,
        ),
    ];

    let mut best_corner: Option<(ResizeHandle, i64)> = None;
    for (handle, cx, cy, x0, x1, y0, y1) in corners {
        if pt.x >= x0 && pt.x <= x1 && pt.y >= y0 && pt.y <= y1 {
            let dx = (pt.x - cx) as i64;
            let dy = (pt.y - cy) as i64;
            let dist_sq = dx * dx + dy * dy;
            if best_corner.is_none_or(|(_, best)| dist_sq < best) {
                best_corner = Some((handle, dist_sq));
            }
        }
    }
    if let Some((handle, _)) = best_corner {
        return Some(handle);
    }

    // 2. Check the 4 edge segments (including their visual midpoint dots) between corners.
    let mut best_edge: Option<(ResizeHandle, i32)> = None;
    if pt.x > bounds.left + in_x && pt.x < bounds.right - in_x {
        if pt.y >= bounds.top - r && pt.y <= bounds.top + in_y {
            let d = (pt.y - bounds.top).abs();
            best_edge = Some((ResizeHandle::North, d));
        }
        if pt.y >= bounds.bottom - in_y && pt.y <= bounds.bottom + r {
            let d = (pt.y - bounds.bottom).abs();
            if best_edge.is_none_or(|(_, best)| d < best) {
                best_edge = Some((ResizeHandle::South, d));
            }
        }
    }
    if pt.y > bounds.top + in_y && pt.y < bounds.bottom - in_y {
        if pt.x >= bounds.left - r && pt.x <= bounds.left + in_x {
            let d = (pt.x - bounds.left).abs();
            if best_edge.is_none_or(|(_, best)| d < best) {
                best_edge = Some((ResizeHandle::West, d));
            }
        }
        if pt.x >= bounds.right - in_x && pt.x <= bounds.right + r {
            let d = (pt.x - bounds.right).abs();
            if best_edge.is_none_or(|(_, best)| d < best) {
                best_edge = Some((ResizeHandle::East, d));
            }
        }
    }

    best_edge.map(|(handle, _)| handle)
}

fn confirm_hit_test(
    bounds: RECT,
    action_bar: &ActionBarLayout,
    pt: POINT,
    hit_radius: i32,
) -> Option<ConfirmHit> {
    if let Some(btn) = action_bar.hit_test(pt) {
        return Some(ConfirmHit::ActionButton(btn));
    }
    if pt_in_rect(action_bar.bar, pt) {
        return Some(ConfirmHit::ActionBarFrame);
    }
    if let Some(handle) = hit_test_resize_handle(bounds, pt, hit_radius) {
        return Some(ConfirmHit::Handle(handle));
    }
    if pt_in_rect(bounds, pt) {
        return Some(ConfirmHit::Interior);
    }
    None
}

/// Compute the virtual desktop bounding rectangle across all active monitors.
pub fn virtual_desktop_bounds(monitors: &[MonitorMetrics]) -> RECT {
    let Some(first) = monitors.first() else {
        return RECT::default();
    };
    let mut union = first.bounds;
    for mon in &monitors[1..] {
        union.left = union.left.min(mon.bounds.left);
        union.top = union.top.min(mon.bounds.top);
        union.right = union.right.max(mon.bounds.right);
        union.bottom = union.bottom.max(mon.bounds.bottom);
    }
    union
}

/// Apply an interactive handle resize from `initial` toward `cursor`, clamping to at least
/// `MIN_REGION × MIN_REGION` and staying strictly within `desktop`.
pub fn apply_resize(initial: RECT, handle: ResizeHandle, cursor: POINT, desktop: RECT) -> RECT {
    let mut r = initial;
    let move_west = matches!(
        handle,
        ResizeHandle::NorthWest | ResizeHandle::West | ResizeHandle::SouthWest
    );
    let move_east = matches!(
        handle,
        ResizeHandle::NorthEast | ResizeHandle::East | ResizeHandle::SouthEast
    );
    let move_north = matches!(
        handle,
        ResizeHandle::NorthWest | ResizeHandle::North | ResizeHandle::NorthEast
    );
    let move_south = matches!(
        handle,
        ResizeHandle::SouthWest | ResizeHandle::South | ResizeHandle::SouthEast
    );

    if move_west {
        let max_left = (initial.right - MIN_REGION).min(desktop.right);
        r.left = safe_clamp(cursor.x, desktop.left, max_left);
    }
    if move_east {
        let min_right = (initial.left + MIN_REGION).max(desktop.left);
        r.right = safe_clamp(cursor.x, min_right, desktop.right);
    }
    if move_north {
        let max_top = (initial.bottom - MIN_REGION).min(desktop.bottom);
        r.top = safe_clamp(cursor.y, desktop.top, max_top);
    }
    if move_south {
        let min_bottom = (initial.top + MIN_REGION).max(desktop.top);
        r.bottom = safe_clamp(cursor.y, min_bottom, desktop.bottom);
    }
    r
}

/// Translate `initial` by `(cursor - drag_start)`, preserving its exact width & height and
/// clamping smoothly inside `desktop`.
pub fn apply_move(initial: RECT, drag_start: POINT, cursor: POINT, desktop: RECT) -> RECT {
    let w = (initial.right - initial.left).max(0);
    let h = (initial.bottom - initial.top).max(0);
    let dx = cursor.x - drag_start.x;
    let dy = cursor.y - drag_start.y;
    let max_left = (desktop.right - w).max(desktop.left);
    let max_top = (desktop.bottom - h).max(desktop.top);
    let left = safe_clamp(initial.left + dx, desktop.left, max_left);
    let top = safe_clamp(initial.top + dy, desktop.top, max_top);
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LoupeMetrics {
    width: i32,
    height: i32,
    pad: i32,
    src_w: i32,
    src_h: i32,
    view_w: i32,
    view_h: i32,
}

fn compute_loupe_metrics(mon: &MonitorMetrics) -> LoupeMetrics {
    let target_w = mon.px(124).max(88);
    let target_h = mon.px(148).max(112);
    let pad = mon.px(4).max(2);
    let footer_h = mon.px(44).max(34);
    let divider_h = 1;

    let avail_w = (target_w - pad * 2).max(LOUPE_ZOOM * 9);
    let mut src_w = (avail_w / LOUPE_ZOOM).max(9);
    if src_w % 2 == 0 {
        src_w = (src_w - 1).max(9);
    }
    let view_w = src_w * LOUPE_ZOOM;
    let width = view_w + pad * 2;

    let avail_h = (target_h - pad * 2 - divider_h - footer_h).max(LOUPE_ZOOM * 9);
    let mut src_h = (avail_h / LOUPE_ZOOM).max(9);
    if src_h % 2 == 0 {
        src_h = (src_h - 1).max(9);
    }
    let view_h = src_h * LOUPE_ZOOM;
    let height = view_h + pad * 2 + divider_h + footer_h;

    LoupeMetrics {
        width,
        height,
        pad,
        src_w,
        src_h,
        view_w,
        view_h,
    }
}

/// Compute the magnifier loupe rectangle in local monitor client coordinates, preferring
/// the quadrant indicated by `(prefer_right, prefer_down)` (opposite the selection interior)
/// and automatically flipping + clamping cleanly inside `0..client_w × 0..client_h`.
pub fn compute_loupe_rect(
    focus_local: POINT,
    prefer_right: bool,
    prefer_down: bool,
    client_w: i32,
    client_h: i32,
    mon: &MonitorMetrics,
) -> RECT {
    let metrics = compute_loupe_metrics(mon);
    let offset = mon.px(20).max(12);
    let margin = mon.px(10).max(6);

    let min_x = if client_w >= metrics.width + margin * 2 {
        margin
    } else {
        0
    };
    let max_x = (client_w - min_x - metrics.width).max(0);

    let min_y = if client_h >= metrics.height + margin * 2 {
        margin
    } else {
        0
    };
    let max_y = (client_h - min_y - metrics.height).max(0);

    let right_x = focus_local.x + offset;
    let left_x = focus_local.x - offset - metrics.width;
    let raw_x = if prefer_right {
        if right_x <= max_x {
            right_x
        } else {
            left_x
        }
    } else if left_x >= min_x {
        left_x
    } else {
        right_x
    };

    let down_y = focus_local.y + offset;
    let up_y = focus_local.y - offset - metrics.height;
    let raw_y = if prefer_down {
        if down_y <= max_y {
            down_y
        } else {
            up_y
        }
    } else if up_y >= min_y {
        up_y
    } else {
        down_y
    };

    let left = safe_clamp(raw_x, min_x, max_x);
    let top = safe_clamp(raw_y, min_y, max_y);

    RECT {
        left,
        top,
        right: left + metrics.width,
        bottom: top + metrics.height,
    }
}

/// Compute the floating action bar and button rectangles in global screen coordinates,
/// anchored below `bounds` and clamped cleanly inside `mon.bounds`.
pub fn compute_action_bar_layout(bounds: RECT, mon: &MonitorMetrics) -> ActionBarLayout {
    let pad = mon.px(6);
    let gap = mon.px(6);
    let btn_h = mon.px(30);
    let w_tr = mon.px(64);
    let w_ocr = mon.px(64);
    let w_formula = mon.px(74);
    let w_pin = mon.px(74);
    let w_cancel = mon.px(60);
    let bar_w = pad * 2 + w_tr + w_ocr + w_formula + w_pin + w_cancel + gap * 4;
    let bar_h = pad * 2 + btn_h;
    let margin = mon.px(10);

    let mon_w = (mon.bounds.right - mon.bounds.left).max(0);
    let margin_x = if bar_w + margin * 2 <= mon_w {
        margin
    } else {
        0
    };
    let mut left = bounds.right - bar_w;
    let min_x = mon.bounds.left + margin_x;
    let max_x = (mon.bounds.right - margin_x - bar_w).max(min_x);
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
    let formula_btn = RECT {
        left: bx2,
        top: by0,
        right: bx2 + w_formula,
        bottom: by0 + btn_h,
    };
    let bx3 = formula_btn.right + gap;
    let pin_image_btn = RECT {
        left: bx3,
        top: by0,
        right: bx3 + w_pin,
        bottom: by0 + btn_h,
    };
    let bx4 = pin_image_btn.right + gap;
    let cancel_btn = RECT {
        left: bx4,
        top: by0,
        right: bx4 + w_cancel,
        bottom: by0 + btn_h,
    };

    ActionBarLayout {
        bar,
        translate_btn,
        ocr_only_btn,
        formula_btn,
        pin_image_btn,
        cancel_btn,
    }
}

#[derive(Default)]
struct OverlayGdiCache {
    buf_dc: HDC,
    src_dc: HDC,
    brushes: HashMap<u32, HBRUSH>,
    pens: HashMap<(i32, u32), HPEN>,
}

impl OverlayGdiCache {
    unsafe fn ensure_dcs(&mut self, hdc: HDC) -> (HDC, HDC) {
        if self.buf_dc.0.is_null() {
            self.buf_dc = CreateCompatibleDC(hdc);
        }
        if self.src_dc.0.is_null() {
            self.src_dc = CreateCompatibleDC(hdc);
        }
        (self.buf_dc, self.src_dc)
    }

    unsafe fn brush(&mut self, color: COLORREF) -> HBRUSH {
        *self
            .brushes
            .entry(color.0)
            .or_insert_with(|| CreateSolidBrush(color))
    }

    unsafe fn pen(&mut self, width: i32, color: COLORREF) -> HPEN {
        let w = width.max(1);
        *self
            .pens
            .entry((w, color.0))
            .or_insert_with(|| CreatePen(PS_SOLID, w, color))
    }

    unsafe fn free(&mut self) {
        if !self.buf_dc.0.is_null() {
            let _ = DeleteDC(self.buf_dc);
            self.buf_dc = HDC::default();
        }
        if !self.src_dc.0.is_null() {
            let _ = DeleteDC(self.src_dc);
            self.src_dc = HDC::default();
        }
        for (_, b) in self.brushes.drain() {
            if !b.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(b.0));
            }
        }
        for (_, p) in self.pens.drain() {
            if !p.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(p.0));
            }
        }
    }
}

struct OverlayWindow {
    hwnd: HWND,
    mon: MonitorMetrics,
    frozen_bmp: HBITMAP,
    dimmed_bmp: HBITMAP,
    back_bmp: HBITMAP,
    back_initialized: bool,
    font_ui: HFONT,
    font_pill: HFONT,
    font_loupe: HFONT,
    gdi: OverlayGdiCache,
}

impl OverlayWindow {
    unsafe fn free_gdi(&mut self) {
        self.gdi.free();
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
        if !self.font_loupe.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(self.font_loupe.0));
            self.font_loupe = HFONT::default();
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
    Resizing {
        initial: RECT,
        bounds: RECT,
        handle: ResizeHandle,
        drag_start: POINT,
        cursor: POINT,
        moved: bool,
    },
    Moving {
        initial: RECT,
        bounds: RECT,
        drag_start: POINT,
        cursor: POINT,
    },
    Confirming {
        bounds: RECT,
        cursor: POINT,
        action_bar: ActionBarLayout,
        action_bar_hwnd: HWND,
        hover: Option<ActionBarButton>,
        hover_handle: Option<ResizeHandle>,
    },
}

type OverlayCallback = Box<dyn FnOnce(Option<(OverlayCaptureKind, RECT, POINT)>)>;

struct OverlaySession {
    windows: Vec<OverlayWindow>,
    desktop: RECT,
    initial_kind: OverlayCaptureKind,
    phase: OverlayPhase,
    callback: OverlayCallback,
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
            style: CS_DBLCLKS,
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

/// Build the pre-dimmed backdrop bitmap and reusable backbuffer from an already-captured
/// full-color frozen bitmap for a monitor.
unsafe fn build_dimmed_and_back_surfaces(
    screen_dc: HDC,
    mem_dc: HDC,
    frozen_bmp: HBITMAP,
    w: i32,
    h: i32,
) -> (HBITMAP, HBITMAP) {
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
    (dimmed_bmp, back_bmp)
}

fn find_matching_bgra_snapshot<'a>(
    snapshots: Option<&'a [MonitorSnapshot]>,
    mon: &MonitorMetrics,
) -> Option<&'a [u8]> {
    let w = mon.bounds.right - mon.bounds.left;
    let h = mon.bounds.bottom - mon.bounds.top;
    if w <= 0 || h <= 0 {
        return None;
    }
    let expected_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    snapshots?.iter().find_map(|snap| {
        if snap.bounds == mon.bounds
            && snap.width == w
            && snap.height == h
            && snap.bgra.len() == expected_len
        {
            Some(snap.bgra.as_slice())
        } else {
            None
        }
    })
}

/// Construct overlay surfaces directly from a pre-captured top-down 32-bit BGRA monitor buffer
/// (zero redundant full-screen `BitBlt`), falling back to live capture if DIB allocation fails.
unsafe fn build_monitor_surfaces_from_bgra(
    mon: &MonitorMetrics,
    bgra: &[u8],
) -> (HBITMAP, HBITMAP, HBITMAP) {
    let w = mon.bounds.right - mon.bounds.left;
    let h = mon.bounds.bottom - mon.bounds.top;
    if w <= 0 || h <= 0 || bgra.len() != (w as usize) * (h as usize) * 4 {
        return capture_monitor_surfaces(mon);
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

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down 32-bit BGRA
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: bgra.len() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let frozen_bmp = match CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        Ok(hbmp) if !hbmp.0.is_null() && !bits.is_null() => {
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
            hbmp
        }
        _ => {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return capture_monitor_surfaces(mon);
        }
    };

    let (dimmed_bmp, back_bmp) = build_dimmed_and_back_surfaces(screen_dc, mem_dc, frozen_bmp, w, h);
    let _ = DeleteDC(mem_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);
    (frozen_bmp, dimmed_bmp, back_bmp)
}

fn find_matching_shared_snapshot<'a>(
    snapshots: Option<&'a [SharedMonitorSnapshot]>,
    mon: &MonitorMetrics,
) -> Option<&'a SharedMonitorSnapshot> {
    let w = mon.bounds.right - mon.bounds.left;
    let h = mon.bounds.bottom - mon.bounds.top;
    if w <= 0 || h <= 0 {
        return None;
    }
    snapshots?.iter().find(|snap| {
        snap.bounds == mon.bounds
            && snap.width == w
            && snap.height == h
            && !snap.hbitmap().0.is_null()
    })
}

/// Construct overlay surfaces directly from a zero-copy [`SharedMonitorSnapshot`] DIB
/// via fast GDI `BitBlt` (zero 33 MB 4K `Vec<u8>` intermediate allocation or alpha loop).
unsafe fn build_monitor_surfaces_from_shared(
    mon: &MonitorMetrics,
    snap: &SharedMonitorSnapshot,
) -> (HBITMAP, HBITMAP, HBITMAP) {
    let w = mon.bounds.right - mon.bounds.left;
    let h = mon.bounds.bottom - mon.bounds.top;
    if w <= 0 || h <= 0 || snap.hbitmap().0.is_null() {
        return capture_monitor_surfaces(mon);
    }
    let screen_dc = GetDC(HWND::default());
    if screen_dc.0.is_null() {
        return (HBITMAP::default(), HBITMAP::default(), HBITMAP::default());
    }
    let mem_dc = CreateCompatibleDC(screen_dc);
    let src_dc = CreateCompatibleDC(screen_dc);
    if mem_dc.0.is_null() || src_dc.0.is_null() {
        if !src_dc.0.is_null() {
            let _ = DeleteDC(src_dc);
        }
        if !mem_dc.0.is_null() {
            let _ = DeleteDC(mem_dc);
        }
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return (HBITMAP::default(), HBITMAP::default(), HBITMAP::default());
    }

    let frozen_bmp = CreateCompatibleBitmap(screen_dc, w, h);
    if frozen_bmp.0.is_null() {
        let _ = DeleteDC(src_dc);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return capture_monitor_surfaces(mon);
    }
    let old_dst = SelectObject(mem_dc, HGDIOBJ(frozen_bmp.0));
    let old_src = SelectObject(src_dc, HGDIOBJ(snap.hbitmap().0));
    let ok = BitBlt(mem_dc, 0, 0, w, h, src_dc, 0, 0, SRCCOPY).is_ok();
    let _ = SelectObject(src_dc, old_src);
    let _ = SelectObject(mem_dc, old_dst);
    let _ = DeleteDC(src_dc);
    if !ok {
        let _ = DeleteObject(HGDIOBJ(frozen_bmp.0));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return capture_monitor_surfaces(mon);
    }

    let (dimmed_bmp, back_bmp) = build_dimmed_and_back_surfaces(screen_dc, mem_dc, frozen_bmp, w, h);
    let _ = DeleteDC(mem_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);
    (frozen_bmp, dimmed_bmp, back_bmp)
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

    let (dimmed_bmp, back_bmp) = build_dimmed_and_back_surfaces(screen_dc, mem_dc, frozen_bmp, w, h);
    let _ = DeleteDC(mem_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);
    (frozen_bmp, dimmed_bmp, back_bmp)
}

/// Show the frozen-screen screenshot overlay configured for an initial [`OverlayCaptureKind`]
/// (`Translate`, `OcrOnly`, `PinImage`, or `OcrFormula`), reusing pre-captured BGRA snapshots
/// when supplied.
///
/// Highlights the matching action button (`翻译` / `识字` / `公式` / `贴图`) as the primary
/// `Enter` / double-click action while still allowing the user to switch via the action bar
/// or keyboard shortcuts (`O`, `F`, `P`/`T`, `Enter`, `Esc`).
///
/// Invokes `on_done(Some((chosen_kind, bounds, cursor, snapshots)))` on confirmation or
/// `on_done(None)` when cancelled.
pub fn open_screen_overlay_for_kind<F>(
    kind: OverlayCaptureKind,
    snapshots: Option<Arc<Vec<MonitorSnapshotBgra>>>,
    on_done: F,
) -> Result<(), String>
where
    F: FnOnce(Option<(OverlayCaptureKind, RECT, POINT, Arc<Vec<MonitorSnapshotBgra>>)>) + 'static,
{
    let snaps_for_cb = snapshots.clone().unwrap_or_else(|| Arc::new(Vec::new()));
    let slice = snapshots.as_deref().map(Vec::as_slice);
    show_screen_overlay_internal(kind, slice, None, move |res| {
        on_done(res.map(|(chosen, bounds, cursor)| (chosen, bounds, cursor, snaps_for_cb)));
    })
}

/// Show the frozen-screen screenshot overlay reusing zero-copy [`SharedMonitorSnapshot`]s
/// backed by `CreateDIBSection`, eliminating full-screen 4K BGRA intermediate copies.
pub fn open_screen_overlay_for_kind_shared<F>(
    kind: OverlayCaptureKind,
    snapshots: Option<Arc<Vec<SharedMonitorSnapshot>>>,
    on_done: F,
) -> Result<(), String>
where
    F: FnOnce(Option<(OverlayCaptureKind, RECT, POINT, Arc<Vec<SharedMonitorSnapshot>>)>) + 'static,
{
    let snaps_for_cb = snapshots.clone().unwrap_or_else(|| Arc::new(Vec::new()));
    let slice = snapshots.as_deref().map(Vec::as_slice);
    show_screen_overlay_internal(kind, None, slice, move |res| {
        on_done(res.map(|(chosen, bounds, cursor)| (chosen, bounds, cursor, snaps_for_cb)));
    })
}

fn show_screen_overlay_internal<F>(
    initial_kind: OverlayCaptureKind,
    snapshots: Option<&[MonitorSnapshot]>,
    shared_snapshots: Option<&[SharedMonitorSnapshot]>,
    on_done: F,
) -> Result<(), String>
where
    F: FnOnce(Option<(OverlayCaptureKind, RECT, POINT)>) + 'static,
{
    close_screen_overlay();
    ensure_class();
    let monitors = all_monitors();
    if monitors.is_empty() {
        return Err("无法获取显示器范围。".into());
    }
    let desktop = virtual_desktop_bounds(&monitors);

    // 1. Reuse pre-captured snapshots (preferring zero-copy SharedDibSection) where available.
    let mut captured: Vec<(MonitorMetrics, HBITMAP, HBITMAP, HBITMAP)> =
        Vec::with_capacity(monitors.len());
    for mon in monitors {
        let (frozen, dimmed, back) =
            if let Some(shared) = find_matching_shared_snapshot(shared_snapshots, &mon) {
                unsafe { build_monitor_surfaces_from_shared(&mon, shared) }
            } else if let Some(bgra) = find_matching_bgra_snapshot(snapshots, &mon) {
                unsafe { build_monitor_surfaces_from_bgra(&mon, bgra) }
            } else {
                unsafe { capture_monitor_surfaces(&mon) }
            };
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
        let font_loupe = unsafe { create_ui_font(mon.px(11), false) };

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
            back_initialized: false,
            font_ui,
            font_pill,
            font_loupe,
            gdi: OverlayGdiCache::default(),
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
            desktop,
            initial_kind,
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

fn finish_overlay(result: Option<(OverlayCaptureKind, RECT, POINT)>) {
    let sess = OVERLAY.with(|c| c.try_borrow_mut().ok().and_then(|mut b| b.take()));
    if let Some(mut s) = sess {
        unsafe {
            let _ = ReleaseCapture();
            for win in &mut s.windows {
                let _ = DestroyWindow(win.hwnd);
                win.free_gdi();
            }
        }
        (s.callback)(result);
    }
}

#[inline]
fn rect_union(a: Option<RECT>, b: Option<RECT>) -> Option<RECT> {
    match (a, b) {
        (Some(x), Some(y)) => Some(RECT {
            left: x.left.min(y.left),
            top: x.top.min(y.top),
            right: x.right.max(y.right),
            bottom: x.bottom.max(y.bottom),
        }),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

#[inline]
fn rect_intersect(a: RECT, b: RECT) -> Option<RECT> {
    let left = a.left.max(b.left);
    let top = a.top.max(b.top);
    let right = a.right.min(b.right);
    let bottom = a.bottom.min(b.bottom);
    if right > left && bottom > top {
        Some(RECT {
            left,
            top,
            right,
            bottom,
        })
    } else {
        None
    }
}

#[inline]
fn clamp_local_rect(r: RECT, cw: i32, ch: i32) -> Option<RECT> {
    let left = r.left.clamp(0, cw);
    let top = r.top.clamp(0, ch);
    let right = r.right.clamp(0, cw);
    let bottom = r.bottom.clamp(0, ch);
    if right > left && bottom > top {
        Some(RECT {
            left,
            top,
            right,
            bottom,
        })
    } else {
        None
    }
}

/// Compute the local-coordinate bounding rectangle covering all dynamic overlay visuals
/// (selection + chrome border + 8 resize handles + live dimension pill + magnifier loupe +
/// floating action bar) on a single monitor `mon`, clamped to `[0..cw, 0..ch]`.
fn compute_monitor_dirty_rect(
    mon: &MonitorMetrics,
    phase: &OverlayPhase,
    loupe_target: Option<&LoupeTarget>,
    loupe_on_this_win: bool,
    bar_on_this_win: bool,
) -> Option<RECT> {
    let cw = (mon.bounds.right - mon.bounds.left).max(0);
    let ch = (mon.bounds.bottom - mon.bounds.top).max(0);
    if cw <= 0 || ch <= 0 {
        return None;
    }

    let mut acc: Option<RECT> = None;

    let active_bounds = match *phase {
        OverlayPhase::Idle => None,
        OverlayPhase::Dragging { origin, current } => Some(normalized_rect(origin, current)),
        OverlayPhase::Resizing { bounds, .. }
        | OverlayPhase::Moving { bounds, .. }
        | OverlayPhase::Confirming { bounds, .. } => Some(bounds),
    };

    if let Some(global) = active_bounds {
        let local = to_local_rect(global, mon);
        let handle_pad = mon.px(12).max(8);
        let sel_expanded = RECT {
            left: local.left - handle_pad,
            top: local.top - handle_pad,
            right: local.right + handle_pad,
            bottom: local.bottom + handle_pad,
        };
        if let Some(clamped) = clamp_local_rect(sel_expanded, cw, ch) {
            acc = rect_union(acc, Some(clamped));
        }

        // Include live dimension pill (`420 × 128`) positioned above or inside top-left of selection
        let pill_w = mon.px(148).max(96);
        let pill_h = mon.px(26);
        let gap = mon.px(8);
        let margin = mon.px(6);
        let px = local
            .left
            .clamp(margin, (cw - margin - pill_w).max(margin));
        let py = if local.top - gap - pill_h >= margin {
            local.top - gap - pill_h
        } else {
            (local.top + gap).clamp(margin, (ch - margin - pill_h).max(margin))
        };
        let pill_pad = mon.px(6).max(4);
        let pill_rc = RECT {
            left: px - pill_pad,
            top: py - pill_pad,
            right: px + pill_w + pill_pad,
            bottom: py + pill_h + pill_pad,
        };
        if let Some(clamped) = clamp_local_rect(pill_rc, cw, ch) {
            acc = rect_union(acc, Some(clamped));
        }
    }

    if let OverlayPhase::Confirming { ref action_bar, .. } = *phase {
        if bar_on_this_win {
            let local_bar = to_local_rect(action_bar.bar, mon);
            let pad = mon.px(8).max(6);
            let bar_rc = RECT {
                left: local_bar.left - pad,
                top: local_bar.top - pad,
                right: local_bar.right + pad,
                bottom: local_bar.bottom + pad,
            };
            if let Some(clamped) = clamp_local_rect(bar_rc, cw, ch) {
                acc = rect_union(acc, Some(clamped));
            }
        }
    }

    if loupe_on_this_win {
        if let Some(target) = loupe_target {
            let focus_local_raw = POINT {
                x: target.focus_global.x - mon.bounds.left,
                y: target.focus_global.y - mon.bounds.top,
            };
            let sample_local = POINT {
                x: safe_clamp(focus_local_raw.x, 0, cw - 1),
                y: safe_clamp(focus_local_raw.y, 0, ch - 1),
            };
            let lr = compute_loupe_rect(
                sample_local,
                target.prefer_right,
                target.prefer_down,
                cw,
                ch,
                mon,
            );
            let pad = mon.px(8).max(6);
            let loupe_rc = RECT {
                left: lr.left - pad,
                top: lr.top - pad,
                right: lr.right + pad,
                bottom: lr.bottom + pad,
            };
            if let Some(clamped) = clamp_local_rect(loupe_rc, cw, ch) {
                acc = rect_union(acc, Some(clamped));
            }
        }
    }

    acc
}

fn collect_monitor_dirty_rects(windows: &[OverlayWindow], phase: &OverlayPhase) -> Vec<Option<RECT>> {
    let loupe_target = loupe_target_for_phase(phase);
    let loupe_hwnd = loupe_target
        .as_ref()
        .and_then(|t| pick_loupe_monitor(windows, t.focus_global));
    let bar_hwnd = match *phase {
        OverlayPhase::Confirming {
            action_bar_hwnd, ..
        } => Some(action_bar_hwnd),
        _ => None,
    };
    windows
        .iter()
        .map(|w| {
            compute_monitor_dirty_rect(
                &w.mon,
                phase,
                loupe_target.as_ref(),
                loupe_hwnd == Some(w.hwnd),
                bar_hwnd == Some(w.hwnd),
            )
        })
        .collect()
}

fn invalidate_dirty_unions(
    windows: &[OverlayWindow],
    prev: &[Option<RECT>],
    next: &[Option<RECT>],
) {
    for (idx, win) in windows.iter().enumerate() {
        let prev_rc = prev.get(idx).copied().flatten();
        let next_rc = next.get(idx).copied().flatten();
        if let Some(dirty) = rect_union(prev_rc, next_rc) {
            unsafe {
                let _ = InvalidateRect(win.hwnd, Some(&dirty), false);
            }
        }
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

fn pick_loupe_monitor(windows: &[OverlayWindow], pt: POINT) -> Option<HWND> {
    if let Some(w) = windows.iter().find(|w| pt_in_rect(w.mon.bounds, pt)) {
        return Some(w.hwnd);
    }
    if let Some(w) = windows.iter().find(|w| {
        pt.x >= w.mon.bounds.left
            && pt.x <= w.mon.bounds.right
            && pt.y >= w.mon.bounds.top
            && pt.y <= w.mon.bounds.bottom
    }) {
        return Some(w.hwnd);
    }
    windows.first().map(|w| w.hwnd)
}

fn hit_radius_for_point(windows: &[OverlayWindow], pt: POINT) -> i32 {
    if let Some(w) = windows.iter().find(|w| pt_in_rect(w.mon.bounds, pt)) {
        return w.mon.px(8).max(6);
    }
    if let Some(w) = windows.first() {
        return w.mon.px(8).max(6);
    }
    8
}

fn cursor_for_handle(handle: ResizeHandle) -> PCWSTR {
    match handle {
        ResizeHandle::NorthWest | ResizeHandle::SouthEast => IDC_SIZENWSE,
        ResizeHandle::NorthEast | ResizeHandle::SouthWest => IDC_SIZENESW,
        ResizeHandle::West | ResizeHandle::East => IDC_SIZEWE,
        ResizeHandle::North | ResizeHandle::South => IDC_SIZENS,
    }
}

fn cursor_for_session(session: &OverlaySession, pt: POINT) -> PCWSTR {
    match session.phase {
        OverlayPhase::Idle | OverlayPhase::Dragging { .. } => IDC_CROSS,
        OverlayPhase::Resizing { handle, .. } => cursor_for_handle(handle),
        OverlayPhase::Moving { .. } => IDC_SIZEALL,
        OverlayPhase::Confirming {
            bounds,
            ref action_bar,
            ..
        } => {
            let r = hit_radius_for_point(&session.windows, pt);
            match confirm_hit_test(bounds, action_bar, pt, r) {
                Some(ConfirmHit::ActionButton(_)) => IDC_HAND,
                Some(ConfirmHit::ActionBarFrame) => IDC_ARROW,
                Some(ConfirmHit::Handle(h)) => cursor_for_handle(h),
                Some(ConfirmHit::Interior) => IDC_SIZEALL,
                None => IDC_CROSS,
            }
        }
    }
}

unsafe fn apply_cursor(cur_id: PCWSTR) {
    if let Ok(hcur) = LoadCursorW(None, cur_id) {
        let _ = SetCursor(hcur);
    }
}

fn enter_confirming(session: &mut OverlaySession, bounds: RECT, cursor: POINT) -> bool {
    if let Some((bar_hwnd, bar_mon)) = pick_anchor_monitor(&session.windows, bounds) {
        let action_bar = compute_action_bar_layout(bounds, &bar_mon);
        let r = hit_radius_for_point(&session.windows, cursor);
        let (hover, hover_handle) = match confirm_hit_test(bounds, &action_bar, cursor, r) {
            Some(ConfirmHit::ActionButton(btn)) => (Some(btn), None),
            Some(ConfirmHit::Handle(h)) => (None, Some(h)),
            _ => (None, None),
        };
        session.phase = OverlayPhase::Confirming {
            bounds,
            cursor,
            action_bar,
            action_bar_hwnd: bar_hwnd,
            hover,
            hover_handle,
        };
        true
    } else {
        false
    }
}

struct LoupeTarget {
    focus_global: POINT,
    sel_w: i32,
    sel_h: i32,
    prefer_right: bool,
    prefer_down: bool,
}

fn loupe_target_for_phase(phase: &OverlayPhase) -> Option<LoupeTarget> {
    match *phase {
        OverlayPhase::Dragging { origin, current } => {
            let r = normalized_rect(origin, current);
            Some(LoupeTarget {
                focus_global: current,
                sel_w: r.right - r.left,
                sel_h: r.bottom - r.top,
                prefer_right: current.x >= origin.x,
                prefer_down: current.y >= origin.y,
            })
        }
        OverlayPhase::Resizing {
            bounds,
            handle,
            cursor,
            ..
        } => {
            let (fx, fy, prefer_right, prefer_down) = match handle {
                ResizeHandle::NorthWest => (bounds.left, bounds.top, false, false),
                ResizeHandle::North => (
                    safe_clamp(cursor.x, bounds.left, bounds.right),
                    bounds.top,
                    true,
                    false,
                ),
                ResizeHandle::NorthEast => (bounds.right, bounds.top, true, false),
                ResizeHandle::East => (
                    bounds.right,
                    safe_clamp(cursor.y, bounds.top, bounds.bottom),
                    true,
                    true,
                ),
                ResizeHandle::SouthEast => (bounds.right, bounds.bottom, true, true),
                ResizeHandle::South => (
                    safe_clamp(cursor.x, bounds.left, bounds.right),
                    bounds.bottom,
                    true,
                    true,
                ),
                ResizeHandle::SouthWest => (bounds.left, bounds.bottom, false, true),
                ResizeHandle::West => (
                    bounds.left,
                    safe_clamp(cursor.y, bounds.top, bounds.bottom),
                    false,
                    true,
                ),
            };
            Some(LoupeTarget {
                focus_global: POINT { x: fx, y: fy },
                sel_w: bounds.right - bounds.left,
                sel_h: bounds.bottom - bounds.top,
                prefer_right,
                prefer_down,
            })
        }
        OverlayPhase::Idle | OverlayPhase::Moving { .. } | OverlayPhase::Confirming { .. } => None,
    }
}

unsafe fn draw_rounded_box(
    hdc: HDC,
    gdi: &mut OverlayGdiCache,
    r: RECT,
    radius: i32,
    fill_color: COLORREF,
    border_color: Option<COLORREF>,
    border_width: i32,
) {
    let brush = gdi.brush(fill_color);
    let pen = match border_color {
        Some(bc) => gdi.pen(border_width.max(1), bc),
        None => gdi.pen(1, fill_color),
    };
    let old_b = SelectObject(hdc, HGDIOBJ(brush.0));
    let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
    let dia = (radius * 2).max(2);
    let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, dia, dia);
    let _ = SelectObject(hdc, old_p);
    let _ = SelectObject(hdc, old_b);
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_selection_chrome(
    hdc: HDC,
    gdi: &mut OverlayGdiCache,
    local: RECT,
    global_w: i32,
    global_h: i32,
    client_w: i32,
    client_h: i32,
    mon: &MonitorMetrics,
    font_pill: HFONT,
    active_handle: Option<ResizeHandle>,
) {
    // 1. Crisp Fluent cobalt selection border
    let border_w = mon.px(2).max(2);
    let pen = gdi.pen(border_w, rgb(59, 130, 246));
    let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
    let old_b = SelectObject(hdc, GetStockObject(NULL_BRUSH));
    let _ = Rectangle(hdc, local.left, local.top, local.right, local.bottom);
    let _ = SelectObject(hdc, old_p);
    let _ = SelectObject(hdc, old_b);

    // 2. Corner handles (and edge midpoints when selection is large enough)
    let half = mon.px(4).max(3);
    let mut handles: Vec<(ResizeHandle, POINT)> = Vec::with_capacity(8);
    handles.push((
        ResizeHandle::NorthWest,
        POINT {
            x: local.left,
            y: local.top,
        },
    ));
    handles.push((
        ResizeHandle::NorthEast,
        POINT {
            x: local.right,
            y: local.top,
        },
    ));
    handles.push((
        ResizeHandle::SouthWest,
        POINT {
            x: local.left,
            y: local.bottom,
        },
    ));
    handles.push((
        ResizeHandle::SouthEast,
        POINT {
            x: local.right,
            y: local.bottom,
        },
    ));
    if (local.right - local.left) >= mon.px(36) {
        let mx = (local.left + local.right) / 2;
        handles.push((
            ResizeHandle::North,
            POINT {
                x: mx,
                y: local.top,
            },
        ));
        handles.push((
            ResizeHandle::South,
            POINT {
                x: mx,
                y: local.bottom,
            },
        ));
    }
    if (local.bottom - local.top) >= mon.px(36) {
        let my = (local.top + local.bottom) / 2;
        handles.push((
            ResizeHandle::West,
            POINT {
                x: local.left,
                y: my,
            },
        ));
        handles.push((
            ResizeHandle::East,
            POINT {
                x: local.right,
                y: my,
            },
        ));
    }

    let handle_fill = gdi.brush(rgb(255, 255, 255));
    let handle_pen = gdi.pen(mon.px(2).max(1), rgb(33, 87, 207));
    let old_hb = SelectObject(hdc, HGDIOBJ(handle_fill.0));
    let old_hp = SelectObject(hdc, HGDIOBJ(handle_pen.0));
    let hr = mon.px(2).max(2);
    let mut highlighted_pt: Option<POINT> = None;
    for (kind, pt) in handles {
        if active_handle == Some(kind) {
            highlighted_pt = Some(pt);
            continue;
        }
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

    if let Some(pt) = highlighted_pt {
        let active_half = half + 1;
        let active_fill = gdi.brush(rgb(59, 130, 246));
        let active_pen = gdi.pen(mon.px(2).max(1), rgb(255, 255, 255));
        let old_ab = SelectObject(hdc, HGDIOBJ(active_fill.0));
        let old_ap = SelectObject(hdc, HGDIOBJ(active_pen.0));
        let _ = RoundRect(
            hdc,
            pt.x - active_half,
            pt.y - active_half,
            pt.x + active_half,
            pt.y + active_half,
            hr + 1,
            hr + 1,
        );
        let _ = SelectObject(hdc, old_ap);
        let _ = SelectObject(hdc, old_ab);
    }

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
        gdi,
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

unsafe fn draw_pin_icon(
    hdc: HDC,
    gdi: &mut OverlayGdiCache,
    cx: i32,
    cy: i32,
    size: i32,
    color: COLORREF,
) {
    let pen = gdi.pen((size / 7).max(1), color);
    let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
    let half = (size / 2).max(4);
    let top_w = (half * 55 / 100).max(2);
    let mid_w = (half * 85 / 100).max(3);
    let y_top = cy - half + 1;
    let y_neck = cy - half / 5;
    let y_flange = cy + half / 4;
    let y_tip = cy + half;

    // Classic upright pushpin silhouette (head -> collar -> flange -> needle)
    let _ = MoveToEx(hdc, cx - top_w, y_top, None);
    let _ = LineTo(hdc, cx + top_w, y_top);
    let _ = LineTo(hdc, cx + top_w - 1, y_neck);
    let _ = LineTo(hdc, cx + mid_w, y_flange);
    let _ = LineTo(hdc, cx - mid_w, y_flange);
    let _ = LineTo(hdc, cx - top_w + 1, y_neck);
    let _ = LineTo(hdc, cx - top_w, y_top);
    let _ = MoveToEx(hdc, cx, y_flange, None);
    let _ = LineTo(hdc, cx, y_tip);

    let _ = SelectObject(hdc, old_p);
}

unsafe fn draw_formula_icon(
    hdc: HDC,
    gdi: &mut OverlayGdiCache,
    cx: i32,
    cy: i32,
    size: i32,
    color: COLORREF,
) {
    let pen = gdi.pen((size / 7).max(1), color);
    let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
    let half = (size / 2).max(4);
    let half_w = (half * 78 / 100).max(3);
    let left = cx - half_w;
    let right = cx + half_w;
    let top = cy - half + 1;
    let bottom = cy + half - 1;
    let serif = (size / 6).max(1);
    let mid_x = cx - (half_w / 6);

    // Classic mathematical summation glyph (Σ) with subtle top/bottom serifs
    let _ = MoveToEx(hdc, right, top + serif, None);
    let _ = LineTo(hdc, right, top);
    let _ = LineTo(hdc, left, top);
    let _ = LineTo(hdc, mid_x, cy);
    let _ = LineTo(hdc, left, bottom);
    let _ = LineTo(hdc, right, bottom);
    let _ = LineTo(hdc, right, bottom - serif);

    let _ = SelectObject(hdc, old_p);
}

unsafe fn draw_action_bar(
    hdc: HDC,
    gdi: &mut OverlayGdiCache,
    layout: &ActionBarLayout,
    mon: &MonitorMetrics,
    initial_kind: OverlayCaptureKind,
    hover: Option<ActionBarButton>,
    font_ui: HFONT,
) {
    let bar = to_local_rect(layout.bar, mon);
    draw_rounded_box(
        hdc,
        gdi,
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

    let primary = initial_kind.primary_button();

    #[derive(Clone, Copy)]
    enum BtnDecor {
        Plain,
        Formula,
        Pin,
        Cancel,
    }

    let buttons = [
        (
            ActionBarButton::Translate,
            to_local_rect(layout.translate_btn, mon),
            "翻译",
            BtnDecor::Plain,
        ),
        (
            ActionBarButton::OcrOnly,
            to_local_rect(layout.ocr_only_btn, mon),
            "识字",
            BtnDecor::Plain,
        ),
        (
            ActionBarButton::Formula,
            to_local_rect(layout.formula_btn, mon),
            "公式",
            BtnDecor::Formula,
        ),
        (
            ActionBarButton::PinImage,
            to_local_rect(layout.pin_image_btn, mon),
            "贴图",
            BtnDecor::Pin,
        ),
        (
            ActionBarButton::Cancel,
            to_local_rect(layout.cancel_btn, mon),
            "取消",
            BtnDecor::Cancel,
        ),
    ];

    let btn_r = mon.px(6);
    for (id, mut rect, text, decor) in buttons {
        let is_primary = id == primary;
        let hovered = hover == Some(id);
        let (fill, border, ink) = if is_primary {
            if hovered {
                (rgb(59, 123, 246), Some(rgb(96, 165, 250)), rgb(255, 255, 255))
            } else {
                (rgb(33, 87, 207), Some(rgb(59, 123, 246)), rgb(255, 255, 255))
            }
        } else if matches!(decor, BtnDecor::Cancel) && hovered {
            (rgb(185, 56, 68), Some(rgb(220, 82, 94)), rgb(255, 255, 255))
        } else if matches!(decor, BtnDecor::Pin | BtnDecor::Formula) && hovered {
            (rgb(40, 88, 152), Some(rgb(96, 165, 250)), rgb(248, 251, 255))
        } else if hovered {
            (rgb(48, 61, 86), Some(rgb(88, 112, 152)), rgb(244, 248, 255))
        } else {
            (rgb(34, 43, 60), Some(rgb(54, 68, 94)), rgb(224, 232, 246))
        };

        draw_rounded_box(hdc, gdi, rect, btn_r, fill, border, 1);
        SetTextColor(hdc, ink);
        match decor {
            BtnDecor::Pin | BtnDecor::Formula => {
                let icon_sz = mon.px(12).max(10);
                let icon_cx = rect.left + mon.px(14);
                let icon_cy = (rect.top + rect.bottom) / 2;
                if matches!(decor, BtnDecor::Pin) {
                    draw_pin_icon(hdc, gdi, icon_cx, icon_cy, icon_sz, ink);
                } else {
                    draw_formula_icon(hdc, gdi, icon_cx, icon_cy, icon_sz, ink);
                }
                let mut text_rc = RECT {
                    left: icon_cx + icon_sz / 2 + mon.px(3),
                    top: rect.top,
                    right: rect.right - mon.px(4),
                    bottom: rect.bottom,
                };
                let mut wide: Vec<u16> = HSTRING::from(text).as_wide().to_vec();
                DrawTextW(
                    hdc,
                    &mut wide,
                    &mut text_rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
            BtnDecor::Plain | BtnDecor::Cancel => {
                let mut wide: Vec<u16> = HSTRING::from(text).as_wide().to_vec();
                DrawTextW(
                    hdc,
                    &mut wide,
                    &mut rect,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
        }
    }

    if let Some(of) = old_f {
        let _ = SelectObject(hdc, of);
    }
}

unsafe fn draw_guide_banner(
    hdc: HDC,
    gdi: &mut OverlayGdiCache,
    client_w: i32,
    mon: &MonitorMetrics,
    initial_kind: OverlayCaptureKind,
    font_ui: HFONT,
) {
    let hint = initial_kind.guide_hint();
    let est_dip: i32 = hint
        .chars()
        .map(|c| if c.is_ascii() { 8 } else { 15 })
        .sum::<i32>()
        + 44;
    let max_w = (client_w - mon.px(24)).max(mon.px(280));
    let gw = mon.px(est_dip.max(440)).min(max_w);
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
        gdi,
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

#[allow(clippy::too_many_arguments)]
unsafe fn draw_magnifier_loupe(
    hdc: HDC,
    gdi: &mut OverlayGdiCache,
    frozen_dc: Option<HDC>,
    loupe: RECT,
    metrics: LoupeMetrics,
    sample_local: POINT,
    display_global: POINT,
    sel_w: i32,
    sel_h: i32,
    cw: i32,
    ch: i32,
    mon: &MonitorMetrics,
    font_loupe: HFONT,
) {
    let radius = mon.px(10).max(6);
    draw_rounded_box(
        hdc,
        gdi,
        loupe,
        radius,
        rgb(18, 24, 36),
        Some(rgb(59, 130, 246)),
        mon.px(2).max(1),
    );

    let view = RECT {
        left: loupe.left + metrics.pad,
        top: loupe.top + metrics.pad,
        right: loupe.left + metrics.pad + metrics.view_w,
        bottom: loupe.top + metrics.pad + metrics.view_h,
    };

    // Clip viewport to a crisp rounded inner rect so zoomed pixels never spill over frame corners.
    let inner_r = mon.px(6).max(4);
    let clip_rgn = CreateRoundRectRgn(
        view.left,
        view.top,
        view.right + 1,
        view.bottom + 1,
        inner_r * 2,
        inner_r * 2,
    );
    if !clip_rgn.0.is_null() {
        let _ = SelectClipRgn(hdc, clip_rgn);
    }

    let void_brush = gdi.brush(rgb(12, 16, 26));
    FillRect(hdc, &view, void_brush);

    let half_w = metrics.src_w / 2;
    let half_h = metrics.src_h / 2;
    let src_x0 = sample_local.x - half_w;
    let src_y0 = sample_local.y - half_h;
    let src_x1 = src_x0 + metrics.src_w;
    let src_y1 = src_y0 + metrics.src_h;

    let clamped_x0 = src_x0.max(0);
    let clamped_y0 = src_y0.max(0);
    let clamped_x1 = src_x1.min(cw);
    let clamped_y1 = src_y1.min(ch);

    if let Some(fdc) = frozen_dc {
        if clamped_x0 < clamped_x1 && clamped_y0 < clamped_y1 {
            let dst_x = view.left + (clamped_x0 - src_x0) * LOUPE_ZOOM;
            let dst_y = view.top + (clamped_y0 - src_y0) * LOUPE_ZOOM;
            let dst_w = (clamped_x1 - clamped_x0) * LOUPE_ZOOM;
            let dst_h = (clamped_y1 - clamped_y0) * LOUPE_ZOOM;

            let prev_mode = SetStretchBltMode(hdc, COLORONCOLOR);
            let _ = StretchBlt(
                hdc,
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                fdc,
                clamped_x0,
                clamped_y0,
                clamped_x1 - clamped_x0,
                clamped_y1 - clamped_y0,
                SRCCOPY,
            );
            if prev_mode != 0 {
                let _ = SetStretchBltMode(hdc, STRETCH_BLT_MODE(prev_mode));
            }
        }
    }

    // Subtle cobalt crosshair + high-contrast center pixel reticle around the exact 4x4 center cell.
    let cx0 = view.left + half_w * LOUPE_ZOOM;
    let cy0 = view.top + half_h * LOUPE_ZOOM;
    let cx1 = cx0 + LOUPE_ZOOM;
    let cy1 = cy0 + LOUPE_ZOOM;
    let mid_x = cx0 + LOUPE_ZOOM / 2;
    let mid_y = cy0 + LOUPE_ZOOM / 2;

    let cross_pen = gdi.pen(1, rgb(59, 130, 246));
    let old_p = SelectObject(hdc, HGDIOBJ(cross_pen.0));
    let old_b = SelectObject(hdc, GetStockObject(NULL_BRUSH));

    let _ = MoveToEx(hdc, view.left, mid_y, None);
    let _ = LineTo(hdc, (cx0 - 2).max(view.left), mid_y);
    let _ = MoveToEx(hdc, (cx1 + 2).min(view.right), mid_y, None);
    let _ = LineTo(hdc, view.right, mid_y);

    let _ = MoveToEx(hdc, mid_x, view.top, None);
    let _ = LineTo(hdc, mid_x, (cy0 - 2).max(view.top));
    let _ = MoveToEx(hdc, mid_x, (cy1 + 2).min(view.bottom), None);
    let _ = LineTo(hdc, mid_x, view.bottom);

    let _ = Rectangle(hdc, cx0 - 2, cy0 - 2, cx1 + 2, cy1 + 2);
    let _ = SelectObject(hdc, old_p);

    let reticle_pen = gdi.pen(1, rgb(255, 255, 255));
    let old_rp = SelectObject(hdc, HGDIOBJ(reticle_pen.0));
    let _ = Rectangle(hdc, cx0 - 1, cy0 - 1, cx1 + 1, cy1 + 1);
    let _ = SelectObject(hdc, old_rp);
    let _ = SelectObject(hdc, old_b);

    if !clip_rgn.0.is_null() {
        let _ = SelectClipRgn(hdc, HRGN::default());
        let _ = DeleteObject(HGDIOBJ(clip_rgn.0));
    }

    // Crisp subtle border around viewport
    let view_border_pen = gdi.pen(1, rgb(52, 72, 108));
    let old_vp = SelectObject(hdc, HGDIOBJ(view_border_pen.0));
    let old_vb = SelectObject(hdc, GetStockObject(NULL_BRUSH));
    let _ = RoundRect(
        hdc,
        view.left,
        view.top,
        view.right,
        view.bottom,
        inner_r * 2,
        inner_r * 2,
    );
    let _ = SelectObject(hdc, old_vp);
    let _ = SelectObject(hdc, old_vb);

    // Footer divider & dark info strip: (x, y) + [center color swatch] W × H
    let divider_y = view.bottom + (metrics.pad / 2).max(2);
    let div_pen = gdi.pen(1, rgb(40, 54, 80));
    let old_dp = SelectObject(hdc, HGDIOBJ(div_pen.0));
    let _ = MoveToEx(hdc, loupe.left + metrics.pad, divider_y, None);
    let _ = LineTo(hdc, loupe.right - metrics.pad, divider_y);
    let _ = SelectObject(hdc, old_dp);

    let footer_top = divider_y + 2;
    let footer_bottom = (loupe.bottom - (metrics.pad / 2).max(2)).max(footer_top + 2);
    let footer_mid = (footer_top + footer_bottom) / 2;

    let swatch_color = frozen_dc
        .map(|fdc| GetPixel(fdc, sample_local.x, sample_local.y))
        .filter(|px| px.0 != 0xFFFF_FFFF)
        .unwrap_or_else(|| rgb(59, 130, 246));

    let old_f = if !font_loupe.0.is_null() {
        Some(SelectObject(hdc, HGDIOBJ(font_loupe.0)))
    } else {
        None
    };
    SetBkMode(hdc, TRANSPARENT);

    let mut row1 = RECT {
        left: loupe.left + metrics.pad,
        top: footer_top,
        right: loupe.right - metrics.pad,
        bottom: footer_mid,
    };
    SetTextColor(hdc, rgb(241, 245, 252));
    let coord_label = format!("({}, {})", display_global.x, display_global.y);
    let mut coord_w: Vec<u16> = HSTRING::from(coord_label).as_wide().to_vec();
    DrawTextW(
        hdc,
        &mut coord_w,
        &mut row1,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );

    let sw = mon.px(10).max(8);
    let sw_y = footer_mid + ((footer_bottom - footer_mid - sw) / 2).max(0);
    let sw_rect = RECT {
        left: loupe.left + metrics.pad + mon.px(4),
        top: sw_y,
        right: loupe.left + metrics.pad + mon.px(4) + sw,
        bottom: sw_y + sw,
    };
    // Center swatch pixel color varies dynamically on every cursor move; use transient brush/pen
    // or cached pen so the brush cache never grows unboundedly over all 24-bit desktop colors.
    {
        let sw_brush = CreateSolidBrush(swatch_color);
        let sw_pen = gdi.pen(1, rgb(148, 163, 184));
        let old_b = SelectObject(hdc, HGDIOBJ(sw_brush.0));
        let old_p = SelectObject(hdc, HGDIOBJ(sw_pen.0));
        let dia = (mon.px(2).max(1) * 2).max(2);
        let _ = RoundRect(
            hdc,
            sw_rect.left,
            sw_rect.top,
            sw_rect.right,
            sw_rect.bottom,
            dia,
            dia,
        );
        let _ = SelectObject(hdc, old_p);
        let _ = SelectObject(hdc, old_b);
        let _ = DeleteObject(HGDIOBJ(sw_brush.0));
    }

    let mut row2 = RECT {
        left: sw_rect.right + mon.px(4),
        top: footer_mid,
        right: loupe.right - metrics.pad,
        bottom: footer_bottom,
    };
    SetTextColor(hdc, rgb(147, 197, 253));
    let dim_label = format!("{} × {}", sel_w.max(0), sel_h.max(0));
    let mut dim_w: Vec<u16> = HSTRING::from(dim_label).as_wide().to_vec();
    DrawTextW(
        hdc,
        &mut dim_w,
        &mut row2,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );

    if let Some(of) = old_f {
        let _ = SelectObject(hdc, of);
    }
}

unsafe fn paint_overlay_window(
    hwnd: HWND,
    hdc: HDC,
    dirty_rc: Option<RECT>,
    session: &mut OverlaySession,
) {
    let Some(win_idx) = session.windows.iter().position(|w| w.hwnd == hwnd) else {
        return;
    };
    let loupe_target = loupe_target_for_phase(&session.phase);
    let loupe_on_this_hwnd = loupe_target
        .as_ref()
        .is_some_and(|t| pick_loupe_monitor(&session.windows, t.focus_global) == Some(hwnd));

    let win = &mut session.windows[win_idx];
    let mut client = RECT::default();
    let _ = GetClientRect(hwnd, &mut client);
    let cw = client.right - client.left;
    let ch = client.bottom - client.top;
    if cw <= 0 || ch <= 0 {
        return;
    }

    let full_rc = RECT {
        left: 0,
        top: 0,
        right: cw,
        bottom: ch,
    };
    let dirty = if !win.back_initialized {
        win.back_initialized = true;
        full_rc
    } else if let Some(rc_paint) = dirty_rc {
        match clamp_local_rect(rc_paint, cw, ch) {
            Some(c) => c,
            None => return,
        }
    } else {
        full_rc
    };
    let dx = dirty.left;
    let dy = dirty.top;
    let dw = dirty.right - dirty.left;
    let dh = dirty.bottom - dirty.top;
    let is_partial = dirty != full_rc;

    let (buf_dc, src_dc) = win.gdi.ensure_dcs(hdc);
    let use_back = !buf_dc.0.is_null() && !win.back_bmp.0.is_null();
    let (target_dc, old_back) = if use_back {
        (buf_dc, Some(SelectObject(buf_dc, HGDIOBJ(win.back_bmp.0))))
    } else {
        (hdc, None)
    };

    let saved_dc = if is_partial {
        let s = SaveDC(target_dc);
        let _ = IntersectClipRect(target_dc, dirty.left, dirty.top, dirty.right, dirty.bottom);
        Some(s)
    } else {
        None
    };

    // 1. Restore pre-dimmed frozen desktop background ONLY inside the dirty rectangle
    if !src_dc.0.is_null() && !win.dimmed_bmp.0.is_null() {
        let old_src = SelectObject(src_dc, HGDIOBJ(win.dimmed_bmp.0));
        let _ = BitBlt(target_dc, dx, dy, dw, dh, src_dc, dx, dy, SRCCOPY);
        let _ = SelectObject(src_dc, old_src);
    } else {
        let bg = win.gdi.brush(rgb(16, 22, 34));
        FillRect(target_dc, &dirty, bg);
    }

    // 2. Paint selection cutout (100% original crisp brightness!) + Fluent chrome
    let (active_bounds, active_handle) = match session.phase {
        OverlayPhase::Idle => (None, None),
        OverlayPhase::Dragging { origin, current } => (Some(normalized_rect(origin, current)), None),
        OverlayPhase::Resizing { bounds, handle, .. } => (Some(bounds), Some(handle)),
        OverlayPhase::Moving { bounds, .. } => (Some(bounds), None),
        OverlayPhase::Confirming {
            bounds,
            hover_handle,
            ..
        } => (Some(bounds), hover_handle),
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
            if let Some(clipped_vis) = rect_intersect(vis, dirty) {
                if !src_dc.0.is_null() && !win.frozen_bmp.0.is_null() {
                    let old_src = SelectObject(src_dc, HGDIOBJ(win.frozen_bmp.0));
                    let _ = BitBlt(
                        target_dc,
                        clipped_vis.left,
                        clipped_vis.top,
                        clipped_vis.right - clipped_vis.left,
                        clipped_vis.bottom - clipped_vis.top,
                        src_dc,
                        clipped_vis.left,
                        clipped_vis.top,
                        SRCCOPY,
                    );
                    let _ = SelectObject(src_dc, old_src);
                }
            }
            draw_selection_chrome(
                target_dc,
                &mut win.gdi,
                local,
                global.right - global.left,
                global.bottom - global.top,
                cw,
                ch,
                &win.mon,
                win.font_pill,
                active_handle,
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
                    &mut win.gdi,
                    action_bar,
                    &win.mon,
                    session.initial_kind,
                    hover,
                    win.font_ui,
                );
            }
        }
    } else {
        draw_guide_banner(
            target_dc,
            &mut win.gdi,
            cw,
            &win.mon,
            session.initial_kind,
            win.font_ui,
        );
    }

    // 3. Paint 4x pixel-accurate crosshair magnifier loupe during active selection drag or handle resize
    if let Some(target) = loupe_target {
        if loupe_on_this_hwnd {
            let focus_local_raw = POINT {
                x: target.focus_global.x - win.mon.bounds.left,
                y: target.focus_global.y - win.mon.bounds.top,
            };
            let sample_local = POINT {
                x: safe_clamp(focus_local_raw.x, 0, cw - 1),
                y: safe_clamp(focus_local_raw.y, 0, ch - 1),
            };
            let metrics = compute_loupe_metrics(&win.mon);
            let loupe_rect = compute_loupe_rect(
                sample_local,
                target.prefer_right,
                target.prefer_down,
                cw,
                ch,
                &win.mon,
            );
            let has_frozen = !src_dc.0.is_null() && !win.frozen_bmp.0.is_null();
            let old_src = if has_frozen {
                Some(SelectObject(src_dc, HGDIOBJ(win.frozen_bmp.0)))
            } else {
                None
            };
            draw_magnifier_loupe(
                target_dc,
                &mut win.gdi,
                if has_frozen { Some(src_dc) } else { None },
                loupe_rect,
                metrics,
                sample_local,
                target.focus_global,
                target.sel_w,
                target.sel_h,
                cw,
                ch,
                &win.mon,
                win.font_loupe,
            );
            if let Some(prev) = old_src {
                let _ = SelectObject(src_dc, prev);
            }
        }
    }

    if let Some(saved) = saved_dc {
        let _ = RestoreDC(target_dc, saved);
    }

    // 4. Atomic flicker-free local dirty-rect flip to screen
    if let Some(ob) = old_back {
        let _ = BitBlt(hdc, dx, dy, dw, dh, buf_dc, dx, dy, SRCCOPY);
        let _ = SelectObject(buf_dc, ob);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RightClickOutcome {
    ClearSelection { release_capture: bool },
    CancelOverlay,
}

fn resolve_right_click(phase: &OverlayPhase) -> RightClickOutcome {
    match phase {
        OverlayPhase::Idle => RightClickOutcome::CancelOverlay,
        OverlayPhase::Confirming { .. } => RightClickOutcome::ClearSelection {
            release_capture: false,
        },
        OverlayPhase::Dragging { .. }
        | OverlayPhase::Resizing { .. }
        | OverlayPhase::Moving { .. } => RightClickOutcome::ClearSelection {
            release_capture: true,
        },
    }
}

/// Resolve keyboard shortcuts while a region is confirmed under any initial
/// [`OverlayCaptureKind`]:
/// - `Esc` -> [`ConfirmKeyOutcome::Cancel`]
/// - `Enter` -> [`ConfirmKeyOutcome::Confirm(initial_kind)`]
/// - `O` -> [`ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrOnly)`]
/// - `F` -> [`ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrFormula)`]
/// - `P` or `T` -> [`ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage)`]
pub fn resolve_confirm_key_for_kind(
    vkey: usize,
    initial_kind: OverlayCaptureKind,
) -> Option<ConfirmKeyOutcome> {
    if vkey == VK_ESCAPE.0 as usize {
        Some(ConfirmKeyOutcome::Cancel)
    } else if vkey == VK_RETURN.0 as usize {
        Some(ConfirmKeyOutcome::Confirm(initial_kind))
    } else if vkey == b'F' as usize {
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrFormula))
    } else if vkey == b'O' as usize {
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrOnly))
    } else if vkey == b'P' as usize || vkey == b'T' as usize {
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
    } else {
        None
    }
}

fn resolve_confirm_double_click(
    bounds: RECT,
    action_bar: &ActionBarLayout,
    initial_kind: OverlayCaptureKind,
    pt: POINT,
    hit_radius: i32,
) -> Option<ConfirmKeyOutcome> {
    match confirm_hit_test(bounds, action_bar, pt, hit_radius) {
        Some(ConfirmHit::Interior) => Some(ConfirmKeyOutcome::Confirm(initial_kind)),
        Some(ConfirmHit::ActionButton(ActionBarButton::Translate)) => {
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::Translate))
        }
        Some(ConfirmHit::ActionButton(ActionBarButton::OcrOnly)) => {
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrOnly))
        }
        Some(ConfirmHit::ActionButton(ActionBarButton::Formula)) => {
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrFormula))
        }
        Some(ConfirmHit::ActionButton(ActionBarButton::PinImage)) => {
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
        }
        Some(ConfirmHit::ActionButton(ActionBarButton::Cancel)) => Some(ConfirmKeyOutcome::Cancel),
        _ => None,
    }
}

#[inline]
unsafe fn mouse_screen_point(hwnd: HWND, lparam: LPARAM) -> POINT {
    let mut pt = POINT {
        x: (lparam.0 & 0xFFFF) as i16 as i32,
        y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
    };
    let _ = ClientToScreen(hwnd, &mut pt);
    pt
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
        WM_CLOSE => {
            finish_overlay(None);
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            let changed = OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        match s.phase {
                            OverlayPhase::Dragging { .. } => {
                                s.phase = OverlayPhase::Idle;
                                return true;
                            }
                            OverlayPhase::Resizing { bounds, cursor, .. }
                            | OverlayPhase::Moving { bounds, cursor, .. } => {
                                return enter_confirming(s, bounds, cursor);
                            }
                            _ => {}
                        }
                    }
                }
                false
            });
            if changed {
                repaint_all();
            }
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let cur_id = OVERLAY.with(|c| {
                if let Ok(b) = c.try_borrow() {
                    if let Some(ref s) = *b {
                        return cursor_for_session(s, pt);
                    }
                }
                IDC_CROSS
            });
            apply_cursor(cur_id);
            return LRESULT(1);
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                finish_overlay(None);
                return LRESULT(0);
            }
            let pending = OVERLAY.with(|c| {
                c.try_borrow().ok().and_then(|b| {
                    b.as_ref().and_then(|s| match s.phase {
                        OverlayPhase::Confirming { bounds, cursor, .. } => {
                            resolve_confirm_key_for_kind(wparam.0, s.initial_kind).map(|outcome| {
                                match outcome {
                                    ConfirmKeyOutcome::Confirm(kind) => Some((kind, bounds, cursor)),
                                    ConfirmKeyOutcome::Cancel => None,
                                }
                            })
                        }
                        _ => None,
                    })
                })
            });
            if let Some(res) = pending {
                finish_overlay(res);
                return LRESULT(0);
            }
        }
        WM_RBUTTONDOWN => {
            let outcome = OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        let res = resolve_right_click(&s.phase);
                        if matches!(res, RightClickOutcome::ClearSelection { .. }) {
                            s.phase = OverlayPhase::Idle;
                        }
                        return Some(res);
                    }
                }
                None
            });
            match outcome {
                Some(RightClickOutcome::ClearSelection { release_capture }) => {
                    if release_capture {
                        let _ = ReleaseCapture();
                    }
                    apply_cursor(IDC_CROSS);
                    repaint_all();
                }
                Some(RightClickOutcome::CancelOverlay) | None => {
                    finish_overlay(None);
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDBLCLK => {
            let pt = mouse_screen_point(hwnd, lparam);
            let pending = OVERLAY.with(|c| {
                c.try_borrow().ok().and_then(|b| {
                    b.as_ref().and_then(|s| match s.phase {
                        OverlayPhase::Confirming {
                            bounds,
                            ref action_bar,
                            ..
                        } => {
                            let r = hit_radius_for_point(&s.windows, pt);
                            resolve_confirm_double_click(
                                bounds,
                                action_bar,
                                s.initial_kind,
                                pt,
                                r,
                            )
                            .map(|outcome| match outcome {
                                ConfirmKeyOutcome::Confirm(kind) => Some((kind, bounds, pt)),
                                ConfirmKeyOutcome::Cancel => None,
                            })
                        }
                        _ => None,
                    })
                })
            });
            if let Some(res) = pending {
                finish_overlay(res);
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let pt = mouse_screen_point(hwnd, lparam);
            let _ = SetFocus(hwnd);

            enum DownOutcome {
                Finish(Option<(OverlayCaptureKind, RECT, POINT)>),
                StartCapture(PCWSTR),
                Ignore,
            }

            let outcome = OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        let OverlaySession {
                            ref windows,
                            ref mut phase,
                            ..
                        } = *s;
                        if let OverlayPhase::Confirming {
                            bounds,
                            cursor,
                            ref action_bar,
                            ..
                        } = *phase
                        {
                            let r = hit_radius_for_point(windows, pt);
                            match confirm_hit_test(bounds, action_bar, pt, r) {
                                Some(ConfirmHit::ActionButton(btn)) => {
                                    let res = match btn {
                                        ActionBarButton::Translate => {
                                            Some((OverlayCaptureKind::Translate, bounds, cursor))
                                        }
                                        ActionBarButton::OcrOnly => {
                                            Some((OverlayCaptureKind::OcrOnly, bounds, cursor))
                                        }
                                        ActionBarButton::Formula => {
                                            Some((OverlayCaptureKind::OcrFormula, bounds, cursor))
                                        }
                                        ActionBarButton::PinImage => {
                                            Some((OverlayCaptureKind::PinImage, bounds, cursor))
                                        }
                                        ActionBarButton::Cancel => None,
                                    };
                                    return DownOutcome::Finish(res);
                                }
                                Some(ConfirmHit::ActionBarFrame) => {
                                    return DownOutcome::Ignore;
                                }
                                Some(ConfirmHit::Handle(handle)) => {
                                    *phase = OverlayPhase::Resizing {
                                        initial: bounds,
                                        bounds,
                                        handle,
                                        drag_start: pt,
                                        cursor: pt,
                                        moved: false,
                                    };
                                    return DownOutcome::StartCapture(cursor_for_handle(handle));
                                }
                                Some(ConfirmHit::Interior) => {
                                    *phase = OverlayPhase::Moving {
                                        initial: bounds,
                                        bounds,
                                        drag_start: pt,
                                        cursor: pt,
                                    };
                                    return DownOutcome::StartCapture(IDC_SIZEALL);
                                }
                                None => {}
                            }
                        }
                        *phase = OverlayPhase::Dragging {
                            origin: pt,
                            current: pt,
                        };
                        return DownOutcome::StartCapture(IDC_CROSS);
                    }
                }
                DownOutcome::Ignore
            });

            match outcome {
                DownOutcome::Finish(res) => {
                    finish_overlay(res);
                }
                DownOutcome::StartCapture(cur_id) => {
                    SetCapture(hwnd);
                    apply_cursor(cur_id);
                    repaint_all();
                }
                DownOutcome::Ignore => {}
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let pt = mouse_screen_point(hwnd, lparam);
            OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        let prev_dirty = collect_monitor_dirty_rects(&s.windows, &s.phase);
                        let changed = {
                            let OverlaySession {
                                ref windows,
                                desktop,
                                ref mut phase,
                                ..
                            } = *s;
                            match *phase {
                                OverlayPhase::Dragging {
                                    ref mut current, ..
                                } => {
                                    if *current != pt {
                                        *current = pt;
                                        true
                                    } else {
                                        false
                                    }
                                }
                                OverlayPhase::Resizing {
                                    initial,
                                    ref mut bounds,
                                    handle,
                                    drag_start,
                                    ref mut cursor,
                                    ref mut moved,
                                } => {
                                    if pt != drag_start {
                                        *moved = true;
                                    }
                                    if *moved {
                                        let next = apply_resize(initial, handle, pt, desktop);
                                        if next != *bounds || *cursor != pt {
                                            *bounds = next;
                                            *cursor = pt;
                                            true
                                        } else {
                                            false
                                        }
                                    } else {
                                        false
                                    }
                                }
                                OverlayPhase::Moving {
                                    initial,
                                    ref mut bounds,
                                    drag_start,
                                    ref mut cursor,
                                } => {
                                    let next = apply_move(initial, drag_start, pt, desktop);
                                    if next != *bounds || *cursor != pt {
                                        *bounds = next;
                                        *cursor = pt;
                                        true
                                    } else {
                                        false
                                    }
                                }
                                OverlayPhase::Confirming {
                                    bounds,
                                    ref action_bar,
                                    ref mut hover,
                                    ref mut hover_handle,
                                    ..
                                } => {
                                    let r = hit_radius_for_point(windows, pt);
                                    let (new_hover, new_handle) =
                                        match confirm_hit_test(bounds, action_bar, pt, r) {
                                            Some(ConfirmHit::ActionButton(btn)) => {
                                                (Some(btn), None)
                                            }
                                            Some(ConfirmHit::Handle(h)) => (None, Some(h)),
                                            _ => (None, None),
                                        };
                                    if *hover != new_hover || *hover_handle != new_handle {
                                        *hover = new_hover;
                                        *hover_handle = new_handle;
                                        true
                                    } else {
                                        false
                                    }
                                }
                                OverlayPhase::Idle => false,
                            }
                        };
                        if changed {
                            let next_dirty = collect_monitor_dirty_rects(&s.windows, &s.phase);
                            invalidate_dirty_unions(&s.windows, &prev_dirty, &next_dirty);
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let cur = mouse_screen_point(hwnd, lparam);
            let mut should_repaint = false;
            let mut was_captured = false;
            let mut post_cursor: Option<PCWSTR> = None;

            OVERLAY.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(ref mut s) = *b {
                        match s.phase {
                            OverlayPhase::Dragging { origin, .. } => {
                                was_captured = true;
                                let raw = normalized_rect(origin, cur);
                                let desktop = s.desktop;
                                let bounds = RECT {
                                    left: safe_clamp(raw.left, desktop.left, desktop.right),
                                    top: safe_clamp(raw.top, desktop.top, desktop.bottom),
                                    right: safe_clamp(raw.right, desktop.left, desktop.right),
                                    bottom: safe_clamp(raw.bottom, desktop.top, desktop.bottom),
                                };
                                if (bounds.right - bounds.left) >= MIN_REGION
                                    && (bounds.bottom - bounds.top) >= MIN_REGION
                                {
                                    if enter_confirming(s, bounds, cur) {
                                        should_repaint = true;
                                    }
                                } else {
                                    s.phase = OverlayPhase::Idle;
                                    should_repaint = true;
                                }
                                post_cursor = Some(cursor_for_session(s, cur));
                            }
                            OverlayPhase::Resizing {
                                initial,
                                handle,
                                moved,
                                ..
                            } => {
                                was_captured = true;
                                let final_bounds = if moved {
                                    apply_resize(initial, handle, cur, s.desktop)
                                } else {
                                    initial
                                };
                                if enter_confirming(s, final_bounds, cur) {
                                    should_repaint = true;
                                }
                                post_cursor = Some(cursor_for_session(s, cur));
                            }
                            OverlayPhase::Moving {
                                initial,
                                drag_start,
                                ..
                            } => {
                                was_captured = true;
                                let final_bounds = apply_move(initial, drag_start, cur, s.desktop);
                                if enter_confirming(s, final_bounds, cur) {
                                    should_repaint = true;
                                }
                                post_cursor = Some(cursor_for_session(s, cur));
                            }
                            OverlayPhase::Idle | OverlayPhase::Confirming { .. } => {}
                        }
                    }
                }
            });
            if was_captured {
                let _ = ReleaseCapture();
            }
            if let Some(cur_id) = post_cursor {
                apply_cursor(cur_id);
            }
            if should_repaint {
                repaint_all();
            }
            return LRESULT(0);
        }
        WM_PRINTCLIENT => {
            let hdc = HDC(wparam.0 as _);
            if !hdc.0.is_null() {
                OVERLAY.with(|c| {
                    if let Ok(mut borrow) = c.try_borrow_mut() {
                        if let Some(ref mut session) = *borrow {
                            paint_overlay_window(hwnd, hdc, None, session);
                        }
                    }
                });
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            OVERLAY.with(|c| {
                if let Ok(mut borrow) = c.try_borrow_mut() {
                    if let Some(ref mut session) = *borrow {
                        paint_overlay_window(hwnd, hdc, Some(ps.rcPaint), session);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_monitor(left: i32, top: i32, right: i32, bottom: i32, dpi: u32) -> MonitorMetrics {
        let bounds = RECT {
            left,
            top,
            right,
            bottom,
        };
        MonitorMetrics {
            bounds,
            work: bounds,
            dpi,
        }
    }

    #[test]
    fn dirty_rect_union_covers_drag_selection_and_loupe_with_tiny_4k_footprint() {
        let mon_4k = test_monitor(0, 0, 3840, 2160, 144);
        let phase_a = OverlayPhase::Dragging {
            origin: POINT { x: 400, y: 300 },
            current: POINT { x: 700, y: 500 },
        };
        let phase_b = OverlayPhase::Dragging {
            origin: POINT { x: 400, y: 300 },
            current: POINT { x: 704, y: 503 },
        };
        let dirty_a = compute_monitor_dirty_rect(
            &mon_4k,
            &phase_a,
            loupe_target_for_phase(&phase_a).as_ref(),
            true,
            false,
        )
        .expect("dirty_a");
        let dirty_b = compute_monitor_dirty_rect(
            &mon_4k,
            &phase_b,
            loupe_target_for_phase(&phase_b).as_ref(),
            true,
            false,
        )
        .expect("dirty_b");
        let union = rect_union(Some(dirty_a), Some(dirty_b)).expect("union");

        // Must cover both old and new selection bounds completely
        assert!(union.left <= 400 && union.top <= 300);
        assert!(union.right >= 704 && union.bottom >= 503);
        // Must cover far less than 15% of a 4K display (vs 100% full-screen BitBlt)
        let dirty_px = ((union.right - union.left) as u64) * ((union.bottom - union.top) as u64);
        let full_4k_px = 3840u64 * 2160u64;
        assert!(
            dirty_px * 10 < full_4k_px,
            "expected dirty union ({dirty_px} px) to be <10% of 4K ({full_4k_px} px)"
        );
    }

    #[test]
    fn hit_test_all_8_handles_interior_and_outside() {
        let bounds = RECT {
            left: 100,
            top: 200,
            right: 300,
            bottom: 320,
        };
        let r = 8;

        // Exact 4 corners & 4 edge midpoints
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 100, y: 200 }, r),
            Some(ResizeHandle::NorthWest)
        );
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 200, y: 200 }, r),
            Some(ResizeHandle::North)
        );
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 300, y: 200 }, r),
            Some(ResizeHandle::NorthEast)
        );
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 300, y: 260 }, r),
            Some(ResizeHandle::East)
        );
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 300, y: 320 }, r),
            Some(ResizeHandle::SouthEast)
        );
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 200, y: 320 }, r),
            Some(ResizeHandle::South)
        );
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 100, y: 320 }, r),
            Some(ResizeHandle::SouthWest)
        );
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 100, y: 260 }, r),
            Some(ResizeHandle::West)
        );

        // Comfortable outward hit radius (~8px outside edge/corner)
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 93, y: 194 }, r),
            Some(ResizeHandle::NorthWest)
        );
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 240, y: 193 }, r),
            Some(ResizeHandle::North)
        );
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 307, y: 270 }, r),
            Some(ResizeHandle::East)
        );
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 308, y: 328 }, r),
            Some(ResizeHandle::SouthEast)
        );
        // Just beyond hit radius -> outside
        assert_eq!(
            hit_test_resize_handle(bounds, POINT { x: 91, y: 200 }, r),
            None
        );

        // Interior & outside via confirm_hit_test
        let mon = test_monitor(0, 0, 1920, 1080, 96);
        let bar = compute_action_bar_layout(bounds, &mon);
        assert_eq!(
            confirm_hit_test(bounds, &bar, POINT { x: 200, y: 260 }, r),
            Some(ConfirmHit::Interior)
        );
        assert_eq!(
            confirm_hit_test(bounds, &bar, POINT { x: 40, y: 40 }, r),
            None
        );
        // Action bar button priority
        let tr_center = POINT {
            x: (bar.translate_btn.left + bar.translate_btn.right) / 2,
            y: (bar.translate_btn.top + bar.translate_btn.bottom) / 2,
        };
        assert_eq!(
            confirm_hit_test(bounds, &bar, tr_center, r),
            Some(ConfirmHit::ActionButton(ActionBarButton::Translate))
        );
    }

    #[test]
    fn hit_test_compact_selection_retains_handles_and_interior() {
        let tiny = RECT {
            left: 100,
            top: 100,
            right: 100 + MIN_REGION,
            bottom: 100 + MIN_REGION,
        };
        let mon = test_monitor(0, 0, 1920, 1080, 96);
        let bar = compute_action_bar_layout(tiny, &mon);
        let r = 8;

        assert_eq!(
            hit_test_resize_handle(tiny, POINT { x: 100, y: 100 }, r),
            Some(ResizeHandle::NorthWest)
        );
        assert_eq!(
            hit_test_resize_handle(tiny, POINT { x: 104, y: 100 }, r),
            Some(ResizeHandle::North)
        );
        assert_eq!(
            hit_test_resize_handle(tiny, POINT { x: 108, y: 104 }, r),
            Some(ResizeHandle::East)
        );
        assert_eq!(
            confirm_hit_test(tiny, &bar, POINT { x: 104, y: 104 }, r),
            Some(ConfirmHit::Interior)
        );

        // Full-screen selection where action bar tucks inside bottom-right: button wins over interior
        let full = mon.bounds;
        let full_bar = compute_action_bar_layout(full, &mon);
        let cancel_center = POINT {
            x: (full_bar.cancel_btn.left + full_bar.cancel_btn.right) / 2,
            y: (full_bar.cancel_btn.top + full_bar.cancel_btn.bottom) / 2,
        };
        assert_eq!(
            confirm_hit_test(full, &full_bar, cancel_center, r),
            Some(ConfirmHit::ActionButton(ActionBarButton::Cancel))
        );
    }

    #[test]
    fn resize_corners_edges_and_min_region_and_desktop_clamping() {
        let desktop = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let init = RECT {
            left: 200,
            top: 150,
            right: 500,
            bottom: 350,
        };

        // Normal drags for all 8 handles
        assert_eq!(
            apply_resize(init, ResizeHandle::NorthWest, POINT { x: 120, y: 90 }, desktop),
            RECT { left: 120, top: 90, right: 500, bottom: 350 }
        );
        assert_eq!(
            apply_resize(init, ResizeHandle::North, POINT { x: 999, y: 80 }, desktop),
            RECT { left: 200, top: 80, right: 500, bottom: 350 }
        );
        assert_eq!(
            apply_resize(init, ResizeHandle::NorthEast, POINT { x: 640, y: 110 }, desktop),
            RECT { left: 200, top: 110, right: 640, bottom: 350 }
        );
        assert_eq!(
            apply_resize(init, ResizeHandle::East, POINT { x: 620, y: 999 }, desktop),
            RECT { left: 200, top: 150, right: 620, bottom: 350 }
        );
        assert_eq!(
            apply_resize(init, ResizeHandle::SouthEast, POINT { x: 610, y: 460 }, desktop),
            RECT { left: 200, top: 150, right: 610, bottom: 460 }
        );
        assert_eq!(
            apply_resize(init, ResizeHandle::South, POINT { x: 10, y: 480 }, desktop),
            RECT { left: 200, top: 150, right: 500, bottom: 480 }
        );
        assert_eq!(
            apply_resize(init, ResizeHandle::SouthWest, POINT { x: 140, y: 420 }, desktop),
            RECT { left: 140, top: 150, right: 500, bottom: 420 }
        );
        assert_eq!(
            apply_resize(init, ResizeHandle::West, POINT { x: 130, y: 10 }, desktop),
            RECT { left: 130, top: 150, right: 500, bottom: 350 }
        );

        // MIN_REGION clamping when dragging past opposite edges
        let nw_clamped = apply_resize(
            init,
            ResizeHandle::NorthWest,
            POINT { x: 900, y: 900 },
            desktop,
        );
        assert_eq!(nw_clamped.right - nw_clamped.left, MIN_REGION);
        assert_eq!(nw_clamped.bottom - nw_clamped.top, MIN_REGION);
        assert_eq!(nw_clamped.right, init.right);
        assert_eq!(nw_clamped.bottom, init.bottom);

        let se_clamped = apply_resize(
            init,
            ResizeHandle::SouthEast,
            POINT { x: 50, y: 50 },
            desktop,
        );
        assert_eq!(se_clamped.right - se_clamped.left, MIN_REGION);
        assert_eq!(se_clamped.bottom - se_clamped.top, MIN_REGION);
        assert_eq!(se_clamped.left, init.left);
        assert_eq!(se_clamped.top, init.top);

        // Virtual desktop bounds clamping (including negative left monitor coordinates)
        let multi = virtual_desktop_bounds(&[
            test_monitor(-1920, 0, 0, 1080, 96),
            test_monitor(0, 0, 1920, 1080, 144),
        ]);
        assert_eq!(
            multi,
            RECT {
                left: -1920,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        );
        let far_nw = apply_resize(
            init,
            ResizeHandle::NorthWest,
            POINT { x: -2500, y: -120 },
            multi,
        );
        assert_eq!(far_nw.left, -1920);
        assert_eq!(far_nw.top, 0);

        let far_se = apply_resize(
            init,
            ResizeHandle::SouthEast,
            POINT { x: 2600, y: 1500 },
            multi,
        );
        assert_eq!(far_se.right, 1920);
        assert_eq!(far_se.bottom, 1080);
    }

    #[test]
    fn interior_move_preserves_size_and_clamps_within_virtual_screen() {
        let desktop = RECT {
            left: -1920,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let init = RECT {
            left: 100,
            top: 200,
            right: 400,
            bottom: 350,
        };
        let drag_start = POINT { x: 250, y: 275 };

        // Normal translation
        let moved = apply_move(init, drag_start, POINT { x: 350, y: 325 }, desktop);
        assert_eq!(
            moved,
            RECT {
                left: 200,
                top: 250,
                right: 500,
                bottom: 400,
            }
        );

        // Clamp against left/top desktop boundary (negative left monitor)
        let top_left = apply_move(init, drag_start, POINT { x: -4000, y: -500 }, desktop);
        assert_eq!(top_left.left, -1920);
        assert_eq!(top_left.top, 0);
        assert_eq!(top_left.right - top_left.left, 300);
        assert_eq!(top_left.bottom - top_left.top, 150);

        // Clamp against right/bottom boundary while preserving dimensions
        let bot_right = apply_move(init, drag_start, POINT { x: 5000, y: 3000 }, desktop);
        assert_eq!(bot_right.right, 1920);
        assert_eq!(bot_right.bottom, 1080);
        assert_eq!(bot_right.right - bot_right.left, 300);
        assert_eq!(bot_right.bottom - bot_right.top, 150);

        // Slide smoothly along top edge while moving horizontally
        let slid = apply_move(init, drag_start, POINT { x: 450, y: -200 }, desktop);
        assert_eq!(slid.top, 0);
        assert_eq!(slid.left, 300);
        assert_eq!(slid.right - slid.left, 300);
        assert_eq!(slid.bottom - slid.top, 150);
    }

    #[test]
    fn loupe_placement_clamps_near_all_4_edges_and_never_covers_focus() {
        let mon = test_monitor(0, 0, 1920, 1080, 96);
        let cw = 1920;
        let ch = 1080;

        let metrics = compute_loupe_metrics(&mon);
        assert_eq!(metrics.src_w % 2, 1);
        assert_eq!(metrics.src_h % 2, 1);
        assert_eq!(metrics.view_w, metrics.src_w * LOUPE_ZOOM);
        assert_eq!(metrics.view_h, metrics.src_h * LOUPE_ZOOM);

        // Test center in all 4 drag quadrants + near all 4 edges + all 4 corners
        let cases = [
            // (focus, prefer_right, prefer_down, label)
            (POINT { x: 960, y: 540 }, true, true, "center SE"),
            (POINT { x: 960, y: 540 }, false, false, "center NW"),
            (POINT { x: 960, y: 540 }, true, false, "center NE"),
            (POINT { x: 960, y: 540 }, false, true, "center SW"),
            (POINT { x: 6, y: 540 }, false, true, "left edge"),
            (POINT { x: 1914, y: 540 }, true, true, "right edge"),
            (POINT { x: 960, y: 6 }, true, false, "top edge"),
            (POINT { x: 960, y: 1074 }, true, true, "bottom edge"),
            (POINT { x: 2, y: 2 }, false, false, "top-left corner"),
            (POINT { x: 1918, y: 2 }, true, false, "top-right corner"),
            (POINT { x: 2, y: 1078 }, false, true, "bottom-left corner"),
            (POINT { x: 1918, y: 1078 }, true, true, "bottom-right corner"),
        ];

        for (focus, pr, pd, label) in cases {
            let r = compute_loupe_rect(focus, pr, pd, cw, ch, &mon);
            assert!(
                r.left >= 0 && r.top >= 0 && r.right <= cw && r.bottom <= ch,
                "{label}: loupe clipped out of client bounds: {r:?}"
            );
            assert_eq!(r.right - r.left, metrics.width, "{label}: width mismatch");
            assert_eq!(r.bottom - r.top, metrics.height, "{label}: height mismatch");
            assert!(
                !pt_in_rect(r, focus),
                "{label}: loupe {r:?} should not cover focus pixel {focus:?}"
            );
        }

        // Verify flip directions near edges specifically
        let near_right = compute_loupe_rect(POINT { x: 1905, y: 500 }, true, true, cw, ch, &mon);
        assert!(near_right.right < 1905, "near right edge should flip left of focus");

        let near_left = compute_loupe_rect(POINT { x: 15, y: 500 }, false, true, cw, ch, &mon);
        assert!(near_left.left > 15, "near left edge should flip right of focus");

        let near_bottom = compute_loupe_rect(POINT { x: 500, y: 1065 }, true, true, cw, ch, &mon);
        assert!(near_bottom.bottom < 1065, "near bottom edge should flip above focus");

        let near_top = compute_loupe_rect(POINT { x: 500, y: 15 }, true, false, cw, ch, &mon);
        assert!(near_top.top > 15, "near top edge should flip below focus");

        // High-DPI (150%) loupe metrics and edge clamping
        let hidpi = test_monitor(0, 0, 2560, 1440, 144);
        let hm = compute_loupe_metrics(&hidpi);
        assert_eq!(hm.src_w % 2, 1);
        assert_eq!(hm.src_h % 2, 1);
        let hr = compute_loupe_rect(POINT { x: 2550, y: 1430 }, true, true, 2560, 1440, &hidpi);
        assert!(hr.left >= 0 && hr.top >= 0 && hr.right <= 2560 && hr.bottom <= 1440);
        assert!(!pt_in_rect(hr, POINT { x: 2550, y: 1430 }));
    }

    #[test]
    fn resize_handle_cursors_match_win32_ids() {
        assert_eq!(cursor_for_handle(ResizeHandle::NorthWest), IDC_SIZENWSE);
        assert_eq!(cursor_for_handle(ResizeHandle::SouthEast), IDC_SIZENWSE);
        assert_eq!(cursor_for_handle(ResizeHandle::NorthEast), IDC_SIZENESW);
        assert_eq!(cursor_for_handle(ResizeHandle::SouthWest), IDC_SIZENESW);
        assert_eq!(cursor_for_handle(ResizeHandle::West), IDC_SIZEWE);
        assert_eq!(cursor_for_handle(ResizeHandle::East), IDC_SIZEWE);
        assert_eq!(cursor_for_handle(ResizeHandle::North), IDC_SIZENS);
        assert_eq!(cursor_for_handle(ResizeHandle::South), IDC_SIZENS);
    }

    #[test]
    fn double_click_inside_selection_confirms_default_action_and_ignores_outside() {
        let mon = test_monitor(0, 0, 1920, 1080, 96);
        let bounds = RECT {
            left: 200,
            top: 200,
            right: 500,
            bottom: 360,
        };
        let bar = compute_action_bar_layout(bounds, &mon);
        let inside = POINT { x: 350, y: 280 };
        let outside = POINT { x: 50, y: 50 };
        let on_handle = POINT { x: 200, y: 200 };

        assert_eq!(
            resolve_confirm_double_click(bounds, &bar, OverlayCaptureKind::Translate, inside, 8),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::Translate))
        );
        assert_eq!(
            resolve_confirm_double_click(bounds, &bar, OverlayCaptureKind::OcrOnly, inside, 8),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrOnly))
        );
        assert_eq!(
            resolve_confirm_double_click(bounds, &bar, OverlayCaptureKind::OcrFormula, inside, 8),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrFormula))
        );
        assert_eq!(
            resolve_confirm_double_click(bounds, &bar, OverlayCaptureKind::PinImage, inside, 8),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
        );
        let formula_center = POINT {
            x: (bar.formula_btn.left + bar.formula_btn.right) / 2,
            y: (bar.formula_btn.top + bar.formula_btn.bottom) / 2,
        };
        assert_eq!(
            resolve_confirm_double_click(
                bounds,
                &bar,
                OverlayCaptureKind::Translate,
                formula_center,
                8
            ),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrFormula))
        );
        let pin_center = POINT {
            x: (bar.pin_image_btn.left + bar.pin_image_btn.right) / 2,
            y: (bar.pin_image_btn.top + bar.pin_image_btn.bottom) / 2,
        };
        assert_eq!(
            resolve_confirm_double_click(
                bounds,
                &bar,
                OverlayCaptureKind::Translate,
                pin_center,
                8
            ),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
        );
        assert_eq!(
            resolve_confirm_double_click(bounds, &bar, OverlayCaptureKind::Translate, outside, 8),
            None
        );
        assert_eq!(
            resolve_confirm_double_click(
                bounds,
                &bar,
                OverlayCaptureKind::Translate,
                on_handle,
                8
            ),
            None
        );

        // Keyboard shortcuts in Confirming phase: Enter, O, F, P/T -> PinImage, Esc -> Cancel
        assert_eq!(
            resolve_confirm_key_for_kind(VK_RETURN.0 as usize, OverlayCaptureKind::Translate),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::Translate))
        );
        assert_eq!(
            resolve_confirm_key_for_kind(VK_RETURN.0 as usize, OverlayCaptureKind::OcrOnly),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrOnly))
        );
        assert_eq!(
            resolve_confirm_key_for_kind(b'P' as usize, OverlayCaptureKind::Translate),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
        );
        assert_eq!(
            resolve_confirm_key_for_kind(b'T' as usize, OverlayCaptureKind::OcrOnly),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
        );
        assert_eq!(
            resolve_confirm_key_for_kind(VK_ESCAPE.0 as usize, OverlayCaptureKind::Translate),
            Some(ConfirmKeyOutcome::Cancel)
        );
        assert_eq!(
            resolve_confirm_key_for_kind(b'X' as usize, OverlayCaptureKind::Translate),
            None
        );
    }

    #[test]
    fn right_click_in_confirming_clears_selection_and_second_right_click_cancels() {
        let mon = test_monitor(0, 0, 1920, 1080, 96);
        let bounds = RECT {
            left: 100,
            top: 100,
            right: 400,
            bottom: 300,
        };
        let bar = compute_action_bar_layout(bounds, &mon);
        let confirming = OverlayPhase::Confirming {
            bounds,
            cursor: POINT { x: 400, y: 300 },
            action_bar: bar,
            action_bar_hwnd: HWND::default(),
            hover: None,
            hover_handle: None,
        };
        // First right-click in Confirming clears selection box (does not exit overlay)
        assert_eq!(
            resolve_right_click(&confirming),
            RightClickOutcome::ClearSelection {
                release_capture: false
            }
        );
        // Second right-click (now Idle) cancels overlay
        assert_eq!(
            resolve_right_click(&OverlayPhase::Idle),
            RightClickOutcome::CancelOverlay
        );
    }

    #[test]
    fn bgra_snapshot_matching_and_surface_construction() {
        let mon = test_monitor(0, 0, 16, 16, 96);
        let pixel_count = 16usize * 16usize;
        // Fill with solid BGRA pixel (B=0x33, G=0x77, R=0xBB, A=0xFF)
        let mut bgra = Vec::with_capacity(pixel_count * 4);
        for _ in 0..pixel_count {
            bgra.extend_from_slice(&[0x33, 0x77, 0xBB, 0xFF]);
        }
        let snap = MonitorSnapshot {
            bounds: mon.bounds,
            width: 16,
            height: 16,
            gray: vec![0; pixel_count],
            bgra: bgra.clone(),
        };
        let empty_bgra_snap = MonitorSnapshot {
            bounds: mon.bounds,
            width: 16,
            height: 16,
            gray: vec![0; pixel_count],
            bgra: Vec::new(),
        };

        assert!(find_matching_bgra_snapshot(None, &mon).is_none());
        assert!(find_matching_bgra_snapshot(Some(&[empty_bgra_snap]), &mon).is_none());
        let snaps = [snap];
        let matched = find_matching_bgra_snapshot(Some(&snaps), &mon)
            .expect("matching BGRA snapshot should be reused");
        assert_eq!(matched.len(), pixel_count * 4);

        unsafe {
            let (frozen, dimmed, back) = build_monitor_surfaces_from_bgra(&mon, matched);
            assert!(!frozen.0.is_null(), "frozen_bmp must be created from BGRA");
            assert!(!dimmed.0.is_null(), "dimmed_bmp must be created");
            assert!(!back.0.is_null(), "back_bmp must be created");

            let screen_dc = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            let old = SelectObject(mem_dc, HGDIOBJ(frozen.0));
            let px = GetPixel(mem_dc, 4, 4);
            assert_eq!(px, rgb(0xBB, 0x77, 0x33), "frozen bitmap pixel must match BGRA input");
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(HWND::default(), screen_dc);

            let _ = DeleteObject(HGDIOBJ(frozen.0));
            let _ = DeleteObject(HGDIOBJ(dimmed.0));
            let _ = DeleteObject(HGDIOBJ(back.0));
        }
    }
}
