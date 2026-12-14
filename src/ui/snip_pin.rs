//! Snipaste-style always-on-top frameless pinned screenshot floating windows.
//!
//! Renders top-down 32-bit BGRA screenshots via Direct2D (`ID2D1Bitmap` with linear
//! interpolation) inside DWM rounded-corner (`DWMWCP_ROUND`) topmost windows with:
//! - Left-drag anywhere to move smoothly across monitors
//! - Mouse wheel zoom (`25%`..`400%`) centered on cursor, preserving exact aspect ratio
//! - `Ctrl + Mouse Wheel` opacity control (`30%`..`100%`) via `SetLayeredWindowAttributes`
//! - Auto-fading zoom/opacity/copy HUD toast (`~900ms`, 0% idle CPU after fade)
//! - Translucent top-right hover mini-toolbar (Copy / OCR Translate / Close)
//! - Double-click or `Esc` to close, `Ctrl+C` to copy, right-click native Win32 context menu.

use crate::platform::screenshot::{capture_region_bgra, MonitorSnapshot};
use crate::platform::theme::{decorate_window, monitor_at, set_window_border_color, window_dpi};
use crate::ui::palette::{d2d_color, Palette};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::rc::{Rc, Weak};
use std::sync::OnceLock;
use std::time::Instant;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{
    GlobalFree, COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap, ID2D1DCRenderTarget, ID2D1Factory, ID2D1SolidColorBrush,
    ID2D1StrokeStyle, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
    D2D1_BITMAP_PROPERTIES, D2D1_CAP_STYLE_ROUND, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1_LINE_JOIN_ROUND, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EndPaint,
    InvalidateRect, SelectObject, UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_CONTROL, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetAncestor, GetClientRect, GetCursorPos, GetWindowRect, IsWindow, IsWindowVisible, KillTimer,
    LoadCursorW, RegisterClassExW, SetCursor, SetForegroundWindow, SetLayeredWindowAttributes,
    SetTimer, SetWindowPos, TrackPopupMenuEx, CS_DBLCLKS, GA_ROOT, HWND_TOPMOST, IDC_HAND,
    IDC_SIZEALL, LWA_ALPHA, MF_CHECKED, MF_SEPARATOR, MF_STRING, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_SHOWWINDOW, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_TOPALIGN, WM_CAPTURECHANGED,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_PRINTCLIENT,
    WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

/// Maximum number of simultaneous pinned screenshot floating windows.
pub const MAX_SNIP_PINS: usize = 12;

/// Minimum allowed zoom scale (`25%`).
pub const MIN_ZOOM: f32 = 0.25;

/// Maximum allowed zoom scale (`400%`).
pub const MAX_ZOOM: f32 = 4.0;

/// Minimum allowed window opacity (`30%`).
pub const MIN_OPACITY: f32 = 0.30;

/// Maximum allowed window opacity (`100%`).
pub const MAX_OPACITY: f32 = 1.00;

const TIMER_HUD_FADE: usize = 701;
const HUD_HOLD_SECS: f32 = 0.65;
const HUD_FADE_SECS: f32 = 0.25;
const HUD_TOTAL_SECS: f32 = HUD_HOLD_SECS + HUD_FADE_SECS;
const MK_CONTROL_FLAG: usize = 0x0008;
const CF_DIB: u32 = 8;

const CMD_COPY_IMAGE: usize = 1;
const CMD_OCR_TRANSLATE: usize = 2;
const CMD_OCR_COPY: usize = 3;
const CMD_OCR_FORMULA: usize = 10;
const CMD_RESET_ZOOM: usize = 4;
const CMD_OPACITY_100: usize = 5;
const CMD_OPACITY_80: usize = 6;
const CMD_OPACITY_60: usize = 7;
const CMD_CLOSE_THIS: usize = 8;
const CMD_CLOSE_ALL: usize = 9;

/// Top-down 32-bit BGRA image payload for a pinned floating screenshot window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl PinnedImage {
    /// Validate dimensions and buffer length (`width * height * 4` bytes) and construct a `PinnedImage`.
    pub fn new(width: u32, height: u32, bgra: Vec<u8>) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("贴图尺寸无效（宽高必须大于 0）。".into());
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "贴图尺寸溢出。".to_string())?;
        if bgra.len() != expected {
            return Err(format!(
                "贴图像素缓冲区大小不匹配：期望 {} 字节，实际 {} 字节。",
                expected,
                bgra.len()
            ));
        }
        Ok(Self {
            width,
            height,
            bgra,
        })
    }

    /// Crop a physical screen rectangle `bounds` from pre-captured BGRA `MonitorSnapshot`s,
    /// transparently falling back to live `capture_region_bgra(bounds)` if snapshots are empty
    /// or do not overlap `bounds`.
    pub fn from_snapshots(snapshots: &[MonitorSnapshot], bounds: RECT) -> Result<Self, String> {
        let w = bounds.right - bounds.left;
        let h = bounds.bottom - bounds.top;
        if w < 1 || h < 1 {
            return Err("贴图区域无效。".into());
        }
        if let Ok(cropped) = crop_snapshots_to_bgra(snapshots, bounds) {
            return Ok(cropped);
        }
        let (cw, ch, bgra) = capture_region_bgra(bounds)?;
        Self::new(cw as u32, ch as u32, bgra)
    }

    /// Convert this BGRA image to top-down 8-bit BT.601 grayscale for WinRT/Tesseract OCR.
    pub fn to_gray(&self) -> Vec<u8> {
        let px_count = (self.width as usize).saturating_mul(self.height as usize);
        let mut gray = Vec::with_capacity(px_count);
        for px in self.bgra.as_chunks::<4>().0.iter().take(px_count) {
            let y = ((29u32 * px[0] as u32 + 150u32 * px[1] as u32 + 77u32 * px[2] as u32) >> 8)
                as u8;
            gray.push(y);
        }
        gray
    }
}

/// Crop `bounds` directly from pre-captured full-color BGRA `MonitorSnapshot`s without re-capturing.
pub fn crop_snapshots_to_bgra(
    snapshots: &[MonitorSnapshot],
    bounds: RECT,
) -> Result<PinnedImage, String> {
    if snapshots.is_empty() {
        return Err("屏幕快照为空。".into());
    }
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width < 1 || height < 1 {
        return Err("截图区域无效。".into());
    }
    let total_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "截图尺寸溢出。".to_string())?;
    let mut out = vec![0xFFu8; total_bytes];
    let mut copied_pixels: usize = 0;

    for snap in snapshots {
        if snap.width <= 0 || snap.height <= 0 {
            continue;
        }
        let expected = (snap.width as usize)
            .saturating_mul(snap.height as usize)
            .saturating_mul(4);
        if snap.bgra.len() < expected {
            continue;
        }
        let left = snap.bounds.left.max(bounds.left);
        let top = snap.bounds.top.max(bounds.top);
        let right = snap.bounds.right.min(bounds.right);
        let bottom = snap.bounds.bottom.min(bounds.bottom);
        if left >= right || top >= bottom {
            continue;
        }
        let row_pixels = (right - left) as usize;
        let row_bytes = row_pixels * 4;
        for row in top..bottom {
            let src_px = ((row - snap.bounds.top) * snap.width + (left - snap.bounds.left)) as usize;
            let dst_px = ((row - bounds.top) * width + (left - bounds.left)) as usize;
            out[dst_px * 4..dst_px * 4 + row_bytes]
                .copy_from_slice(&snap.bgra[src_px * 4..src_px * 4 + row_bytes]);
            copied_pixels += row_pixels;
        }
    }

    if copied_pixels == 0 {
        return Err("框选区域未与屏幕快照重叠。".into());
    }
    PinnedImage::new(width as u32, height as u32, out)
}

/// Write a `PinnedImage` (top-down 32-bit BGRA) to the Windows clipboard as a universally
/// compatible bottom-up 32-bit `CF_DIB` bitmap.
pub fn copy_bgra_to_clipboard(owner: HWND, img: &PinnedImage) -> Result<(), String> {
    if img.width == 0 || img.height == 0 {
        return Err("无法复制空图片。".into());
    }
    let row_bytes = (img.width as usize)
        .checked_mul(4)
        .ok_or_else(|| "图片行宽溢出。".to_string())?;
    let image_bytes = row_bytes
        .checked_mul(img.height as usize)
        .ok_or_else(|| "图片缓冲区溢出。".to_string())?;
    if img.bgra.len() < image_bytes {
        return Err("图片像素缓冲区不完整。".into());
    }
    let hdr_size = std::mem::size_of::<BITMAPINFOHEADER>();
    let total_size = hdr_size + image_bytes;
    let header = BITMAPINFOHEADER {
        biSize: hdr_size as u32,
        biWidth: img.width as i32,
        biHeight: img.height as i32, // bottom-up DIB for maximum app compatibility
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: image_bytes as u32,
        ..Default::default()
    };

    unsafe {
        if OpenClipboard(owner).is_err() {
            return Err("无法打开系统剪贴板。".into());
        }
        let _ = EmptyClipboard();
        let hmem = match GlobalAlloc(GMEM_MOVEABLE, total_size) {
            Ok(h) => h,
            Err(_) => {
                let _ = CloseClipboard();
                return Err("无法分配剪贴板位图内存。".into());
            }
        };
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return Err("无法锁定剪贴板位图内存。".into());
        }
        std::ptr::copy_nonoverlapping(
            &header as *const BITMAPINFOHEADER as *const u8,
            ptr,
            hdr_size,
        );
        let dst_pixels = ptr.add(hdr_size);
        let h = img.height as usize;
        for y in 0..h {
            let src_row = &img.bgra[(h - 1 - y) * row_bytes..(h - y) * row_bytes];
            std::ptr::copy_nonoverlapping(src_row.as_ptr(), dst_pixels.add(y * row_bytes), row_bytes);
        }
        let _ = GlobalUnlock(hmem);
        if SetClipboardData(CF_DIB, HANDLE(hmem.0)).is_err() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return Err("写入剪贴板图片失败。".into());
        }
        let _ = CloseClipboard();
    }
    Ok(())
}

/// Events emitted by pinned screenshot windows back to the application controller.
#[derive(Debug, Clone)]
pub enum SnipPinEvent {
    CopyImage(PinnedImage),
    OcrTranslate(PinnedImage),
    OcrCopy(PinnedImage),
    OcrFormula(PinnedImage),
    Closed(isize),
}

// ---------------------------------------------------------------------------
// Pure Zoom / Opacity / Aspect Geometry Math (unit-tested directly)
// ---------------------------------------------------------------------------

/// Clamp zoom into `[MIN_ZOOM, MAX_ZOOM]`, defaulting non-finite inputs to `1.0`.
pub fn clamp_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() {
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    } else {
        1.0
    }
}

/// Apply `wheel_steps` mouse-wheel notches (`+1.0` = one notch up / zoom in) with
/// smooth `1.10^n` scaling and gentle magnetic snap onto exact `1.0` (`100%`).
pub fn step_zoom(cur_zoom: f32, wheel_steps: f32) -> f32 {
    let cur = clamp_zoom(cur_zoom);
    if !wheel_steps.is_finite() || wheel_steps.abs() < f32::EPSILON {
        return cur;
    }
    let raw = (cur * 1.10_f32.powf(wheel_steps)).clamp(MIN_ZOOM, MAX_ZOOM);
    if (cur - 1.0).abs() > 0.005 && (raw - 1.0).abs() <= 0.035 {
        1.0
    } else {
        raw
    }
}

/// Compute exact aspect-ratio-preserving pixel `(width, height)` for `(base_w, base_h)` at `zoom`.
pub fn aspect_preserving_size(base_w: u32, base_h: u32, zoom: f32) -> (i32, i32) {
    let z = clamp_zoom(zoom);
    let w = ((base_w.max(1) as f32) * z).round().max(1.0) as i32;
    let h = ((base_h.max(1) as f32) * z).round().max(1.0) as i32;
    (w, h)
}

/// Compute the next zoom scale and window `RECT` when zooming by `wheel_steps`,
/// keeping the pixel under `anchor_screen` stationary (when inside `cur_rect`) or
/// scaling symmetrically around window center otherwise, while keeping a grab margin
/// inside `work`.
pub fn compute_zoomed_window_rect(
    cur_rect: RECT,
    base_w: u32,
    base_h: u32,
    cur_zoom: f32,
    wheel_steps: f32,
    anchor_screen: POINT,
    work: RECT,
) -> (f32, RECT) {
    let next_zoom = step_zoom(cur_zoom, wheel_steps);
    let (new_w, new_h) = aspect_preserving_size(base_w, base_h, next_zoom);
    let cur_w = (cur_rect.right - cur_rect.left).max(1) as f32;
    let cur_h = (cur_rect.bottom - cur_rect.top).max(1) as f32;

    let inside = anchor_screen.x >= cur_rect.left
        && anchor_screen.x <= cur_rect.right
        && anchor_screen.y >= cur_rect.top
        && anchor_screen.y <= cur_rect.bottom;
    let (pivot_x, pivot_y, frac_x, frac_y) = if inside {
        (
            anchor_screen.x as f32,
            anchor_screen.y as f32,
            ((anchor_screen.x - cur_rect.left) as f32 / cur_w).clamp(0.0, 1.0),
            ((anchor_screen.y - cur_rect.top) as f32 / cur_h).clamp(0.0, 1.0),
        )
    } else {
        (
            cur_rect.left as f32 + cur_w * 0.5,
            cur_rect.top as f32 + cur_h * 0.5,
            0.5,
            0.5,
        )
    };

    let mut left = (pivot_x - frac_x * (new_w as f32)).round() as i32;
    let mut top = (pivot_y - frac_y * (new_h as f32)).round() as i32;

    // Keep at least a comfortable grabbable strip inside the monitor work area.
    let grab_x = new_w.min(48);
    let grab_y = new_h.min(48);
    if work.right > work.left && work.bottom > work.top {
        let min_left = work.left - new_w + grab_x;
        let max_left = work.right - grab_x;
        let min_top = work.top - new_h + grab_y;
        let max_top = work.bottom - grab_y;
        if min_left <= max_left {
            left = left.clamp(min_left, max_left);
        }
        if min_top <= max_top {
            top = top.clamp(min_top, max_top);
        }
    }

    (
        next_zoom,
        RECT {
            left,
            top,
            right: left + new_w,
            bottom: top + new_h,
        },
    )
}

/// Clamp opacity into `[MIN_OPACITY, MAX_OPACITY]`, defaulting non-finite inputs to `1.0`.
pub fn clamp_opacity(opacity: f32) -> f32 {
    if opacity.is_finite() {
        opacity.clamp(MIN_OPACITY, MAX_OPACITY)
    } else {
        1.0
    }
}

/// Adjust opacity by `5%` per wheel notch, strictly clamped to `[0.30, 1.00]`.
pub fn step_opacity(cur_opacity: f32, wheel_steps: f32) -> f32 {
    let cur = clamp_opacity(cur_opacity);
    if !wheel_steps.is_finite() {
        return cur;
    }
    (cur + 0.05 * wheel_steps).clamp(MIN_OPACITY, MAX_OPACITY)
}

/// Convert normalized opacity (`0.30..=1.00`) to Win32 `LWA_ALPHA` byte (`77..=255`).
pub fn opacity_to_alpha(opacity: f32) -> u8 {
    (clamp_opacity(opacity) * 255.0).round().clamp(1.0, 255.0) as u8
}

// ---------------------------------------------------------------------------
// Direct2D Hardware/DIB-Backed Bitmap & Overlay Renderer
// ---------------------------------------------------------------------------

struct SnipD2dFactories {
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    round_stroke: Option<ID2D1StrokeStyle>,
}

unsafe impl Send for SnipD2dFactories {}
unsafe impl Sync for SnipD2dFactories {}

static SNIP_FACTORIES: OnceLock<SnipD2dFactories> = OnceLock::new();

fn snip_factories() -> &'static SnipD2dFactories {
    SNIP_FACTORIES.get_or_init(|| unsafe {
        let d2d: ID2D1Factory =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None).expect("D2D1CreateFactory");
        let dwrite: IDWriteFactory =
            DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).expect("DWriteCreateFactory");
        let stroke_props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            miterLimit: 4.0,
            ..Default::default()
        };
        let round_stroke = d2d.CreateStrokeStyle(&stroke_props, None).ok();
        SnipD2dFactories {
            d2d,
            dwrite,
            round_stroke,
        }
    })
}

fn bucket_dim(v: i32, cur: i32) -> i32 {
    let v = v.max(1);
    if cur >= v && cur <= v + 384 {
        cur
    } else {
        ((v + 127) & !127).max(128)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolbarBtn {
    Copy,
    OcrTranslate,
    Close,
}

#[derive(Debug, Clone, Copy)]
struct ToolbarHit {
    btn: ToolbarBtn,
    rect: D2D_RECT_F,
}

struct SnipSurface {
    hwnd: HWND,
    target: Option<ID2D1DCRenderTarget>,
    bitmap: Option<ID2D1Bitmap>,
    brush: Option<ID2D1SolidColorBrush>,
    hud_format: Option<IDWriteTextFormat>,
    hud_format_dpi: u32,
    mem_dc: HDC,
    mem_bmp: HBITMAP,
    buf_w: i32,
    buf_h: i32,
}

impl Drop for SnipSurface {
    fn drop(&mut self) {
        self.discard();
    }
}

impl SnipSurface {
    fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            target: None,
            bitmap: None,
            brush: None,
            hud_format: None,
            hud_format_dpi: 0,
            mem_dc: HDC::default(),
            mem_bmp: HBITMAP::default(),
            buf_w: 0,
            buf_h: 0,
        }
    }

    fn discard(&mut self) {
        self.bitmap = None;
        self.brush = None;
        self.target = None;
        self.hud_format = None;
        self.hud_format_dpi = 0;
        unsafe {
            if !self.mem_dc.0.is_null() {
                let _ = DeleteDC(self.mem_dc);
                self.mem_dc = HDC::default();
            }
            if !self.mem_bmp.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.mem_bmp.0));
                self.mem_bmp = HBITMAP::default();
            }
        }
        self.buf_w = 0;
        self.buf_h = 0;
    }

    fn ensure_target_and_bitmap(&mut self, img: &PinnedImage) -> Result<(), ()> {
        if self.target.is_none() {
            let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let rt = unsafe {
                snip_factories()
                    .d2d
                    .CreateDCRenderTarget(&rt_props)
                    .map_err(|_| ())?
            };
            unsafe {
                rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                rt.SetDpi(96.0, 96.0);
            }
            let brush = unsafe {
                rt.CreateSolidColorBrush(&d2d_color(0x000000, 1.0), None)
                    .map_err(|_| ())?
            };
            self.target = Some(rt);
            self.brush = Some(brush);
            self.bitmap = None;
        }
        if self.bitmap.is_none() {
            let rt = self.target.as_ref().ok_or(())?;
            let bmp_props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            let size = D2D_SIZE_U {
                width: img.width,
                height: img.height,
            };
            let pitch = img.width.saturating_mul(4);
            let bmp = unsafe {
                rt.CreateBitmap(size, Some(img.bgra.as_ptr() as *const c_void), pitch, &bmp_props)
                    .map_err(|_| ())?
            };
            self.bitmap = Some(bmp);
        }
        Ok(())
    }

    fn ensure_hud_format(&mut self, dpi: u32) -> Option<IDWriteTextFormat> {
        if self.hud_format.is_some() && self.hud_format_dpi == dpi {
            return self.hud_format.clone();
        }
        let sc = (dpi as f32 / 96.0).max(0.75);
        let fmt = unsafe {
            let f = snip_factories()
                .dwrite
                .CreateTextFormat(
                    w!("Segoe UI Variable Text"),
                    None,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    12.5 * sc,
                    w!("zh-CN"),
                )
                .ok()?;
            let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            f
        };
        self.hud_format = Some(fmt.clone());
        self.hud_format_dpi = dpi;
        Some(fmt)
    }

    fn ensure_backbuffer(&mut self, hdc: HDC, w: i32, h: i32) -> bool {
        let alloc_w = bucket_dim(w, self.buf_w);
        let alloc_h = bucket_dim(h, self.buf_h);
        if !self.mem_dc.0.is_null()
            && !self.mem_bmp.0.is_null()
            && self.buf_w == alloc_w
            && self.buf_h == alloc_h
        {
            return true;
        }
        unsafe {
            if self.mem_dc.0.is_null() {
                self.mem_dc = CreateCompatibleDC(hdc);
                if self.mem_dc.0.is_null() {
                    return false;
                }
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: alloc_w,
                    biHeight: -alloc_h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            match CreateDIBSection(self.mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bmp) => {
                    SelectObject(self.mem_dc, HGDIOBJ(bmp.0));
                    if !self.mem_bmp.0.is_null() {
                        let _ = DeleteObject(HGDIOBJ(self.mem_bmp.0));
                    }
                    self.mem_bmp = bmp;
                    self.buf_w = alloc_w;
                    self.buf_h = alloc_h;
                    true
                }
                Err(_) => false,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint(
        &mut self,
        hdc: HDC,
        img: &PinnedImage,
        palette: Palette,
        hovered: bool,
        focused: bool,
        hover_btn: Option<ToolbarBtn>,
        pressed_btn: Option<ToolbarBtn>,
        hud_text: &str,
        hud_alpha: f32,
        dpi: u32,
    ) -> Vec<ToolbarHit> {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let wi = (rc.right - rc.left).max(1);
        let hi = (rc.bottom - rc.top).max(1);
        if self.ensure_target_and_bitmap(img).is_err() || !self.ensure_backbuffer(hdc, wi, hi) {
            return Vec::new();
        }

        let hud_fmt = if hud_alpha > 0.01 && !hud_text.is_empty() {
            self.ensure_hud_format(dpi)
        } else {
            None
        };

        let rt = self.target.as_ref().unwrap().clone();
        let bmp = self.bitmap.as_ref().unwrap().clone();
        let brush = self.brush.as_ref().unwrap().clone();
        let bind_rc = RECT {
            left: 0,
            top: 0,
            right: wi,
            bottom: hi,
        };
        if unsafe { rt.BindDC(self.mem_dc, &bind_rc) }.is_err() {
            self.discard();
            return Vec::new();
        }

        let w = wi as f32;
        let h = hi as f32;
        let sc = (dpi as f32 / 96.0).max(0.75);
        let mut toolbar_hits = Vec::new();
        let stroke_style = snip_factories().round_stroke.as_ref();

        unsafe {
            rt.BeginDraw();
            rt.SetTransform(&Matrix3x2::identity());
            rt.Clear(Some(&d2d_color(palette.card, 1.0)));

            // 1. High-quality scaled screenshot bitmap
            let dst = D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: w,
                bottom: h,
            };
            rt.DrawBitmap(
                &bmp,
                Some(&dst),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );

            // 2. Crisp subtle 1px accent/neutral frame so white-on-white pins remain distinct
            let (frame_rgb, frame_alpha, frame_w) = if hovered || focused {
                (palette.accent, 0.88, 1.5)
            } else {
                (palette.accent, 0.42, 1.0)
            };
            let inset = frame_w * 0.5;
            let frame_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: inset,
                    top: inset,
                    right: (w - inset).max(inset + 1.0),
                    bottom: (h - inset).max(inset + 1.0),
                },
                radiusX: 7.0 * sc,
                radiusY: 7.0 * sc,
            };
            brush.SetColor(&d2d_color(frame_rgb, frame_alpha));
            rt.DrawRoundedRectangle(&frame_rr, &brush, frame_w, None);

            // 3. Hover mini-toolbar pill in top-right corner (Copy / OCR / Close)
            let btn_sz = 24.0 * sc;
            let gap = 4.0 * sc;
            let pad = 4.0 * sc;
            let bar_w = pad * 2.0 + btn_sz * 3.0 + gap * 2.0;
            let bar_h = pad * 2.0 + btn_sz;
            let margin = 8.0 * sc;
            if hovered && w >= bar_w + margin * 2.0 && h >= bar_h + margin * 2.0 {
                let bar_r = D2D_RECT_F {
                    left: w - margin - bar_w,
                    top: margin,
                    right: w - margin,
                    bottom: margin + bar_h,
                };
                let bar_rr = D2D1_ROUNDED_RECT {
                    rect: bar_r,
                    radiusX: 8.0 * sc,
                    radiusY: 8.0 * sc,
                };
                brush.SetColor(&d2d_color(0x161922, 0.84));
                rt.FillRoundedRectangle(&bar_rr, &brush);
                brush.SetColor(&d2d_color(0xFFFFFF, 0.18));
                rt.DrawRoundedRectangle(&bar_rr, &brush, 1.0, None);

                let btns = [ToolbarBtn::Copy, ToolbarBtn::OcrTranslate, ToolbarBtn::Close];
                for (idx, kind) in btns.into_iter().enumerate() {
                    let bx = bar_r.left + pad + (idx as f32) * (btn_sz + gap);
                    let by = bar_r.top + pad;
                    let br = D2D_RECT_F {
                        left: bx,
                        top: by,
                        right: bx + btn_sz,
                        bottom: by + btn_sz,
                    };
                    let is_hov = hover_btn == Some(kind);
                    let is_pre = pressed_btn == Some(kind);
                    if is_hov || is_pre {
                        let (fill_rgb, fill_a) = if kind == ToolbarBtn::Close {
                            if is_pre {
                                (0xC42B1C, 0.95)
                            } else {
                                (0xE81123, 0.88)
                            }
                        } else if is_pre {
                            (palette.accent, 0.90)
                        } else {
                            (0xFFFFFF, 0.18)
                        };
                        let rr = D2D1_ROUNDED_RECT {
                            rect: br,
                            radiusX: 5.5 * sc,
                            radiusY: 5.5 * sc,
                        };
                        brush.SetColor(&d2d_color(fill_rgb, fill_a));
                        rt.FillRoundedRectangle(&rr, &brush);
                    }
                    draw_toolbar_icon(&rt, &brush, stroke_style, kind, br, 0xF5F7FA);
                    toolbar_hits.push(ToolbarHit { btn: kind, rect: br });
                }
            }

            // 4. Auto-fading Zoom / Opacity / Copy HUD badge centered on the image
            if hud_alpha > 0.01 && !hud_text.is_empty() {
                if let Some(ref fmt) = hud_fmt {
                    let a = hud_alpha.clamp(0.0, 1.0);
                    let char_units: f32 = hud_text
                        .chars()
                        .map(|c| if c.is_ascii() { 7.8 } else { 13.0 })
                        .sum();
                    let pill_w = ((char_units + 24.0) * sc).clamp(58.0 * sc, (w - 12.0 * sc).max(58.0 * sc));
                    let pill_h = (30.0 * sc).min((h - 8.0 * sc).max(20.0 * sc));
                    let pr = D2D_RECT_F {
                        left: (w - pill_w) * 0.5,
                        top: (h - pill_h) * 0.5,
                        right: (w + pill_w) * 0.5,
                        bottom: (h + pill_h) * 0.5,
                    };
                    let rr = D2D1_ROUNDED_RECT {
                        rect: pr,
                        radiusX: pill_h * 0.5,
                        radiusY: pill_h * 0.5,
                    };
                    brush.SetColor(&d2d_color(0x141821, 0.84 * a));
                    rt.FillRoundedRectangle(&rr, &brush);
                    brush.SetColor(&d2d_color(0xFFFFFF, 0.20 * a));
                    rt.DrawRoundedRectangle(&rr, &brush, 1.0, None);
                    brush.SetColor(&d2d_color(0xFFFFFF, a));
                    let wide: Vec<u16> = hud_text.encode_utf16().collect();
                    rt.DrawText(
                        &wide,
                        fmt,
                        &pr,
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            }
        }

        let end_res = unsafe { rt.EndDraw(None, None) };
        if end_res.is_ok() {
            unsafe {
                let _ = BitBlt(hdc, 0, 0, wi, hi, self.mem_dc, 0, 0, SRCCOPY);
            }
        } else {
            self.discard();
        }
        toolbar_hits
    }
}

unsafe fn draw_toolbar_icon(
    rt: &ID2D1DCRenderTarget,
    brush: &ID2D1SolidColorBrush,
    stroke: Option<&ID2D1StrokeStyle>,
    kind: ToolbarBtn,
    r: D2D_RECT_F,
    rgb: u32,
) {
    let sz = (r.right - r.left).min(r.bottom - r.top) * 0.58;
    let ox = (r.left + r.right - sz) * 0.5;
    let oy = (r.top + r.bottom - sz) * 0.5;
    let s = sz / 16.0;
    let sw = (1.5 * s).max(1.1);
    let pt = |x: f32, y: f32| D2D_POINT_2F {
        x: ox + x * s,
        y: oy + y * s,
    };
    brush.SetColor(&d2d_color(rgb, 1.0));
    match kind {
        ToolbarBtn::Copy => {
            let front = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: ox + 5.5 * s,
                    top: oy + 5.5 * s,
                    right: ox + 14.0 * s,
                    bottom: oy + 14.0 * s,
                },
                radiusX: 1.5 * s,
                radiusY: 1.5 * s,
            };
            rt.DrawRoundedRectangle(&front, brush, sw, stroke);
            rt.DrawLine(pt(3.5, 10.5), pt(2.0, 10.5), brush, sw, stroke);
            rt.DrawLine(pt(2.0, 10.5), pt(2.0, 2.0), brush, sw, stroke);
            rt.DrawLine(pt(2.0, 2.0), pt(10.5, 2.0), brush, sw, stroke);
            rt.DrawLine(pt(10.5, 2.0), pt(10.5, 3.5), brush, sw, stroke);
        }
        ToolbarBtn::OcrTranslate => {
            // Crisp scan corners + text lines symbolizing OCR translate
            rt.DrawLine(pt(2.0, 5.0), pt(2.0, 2.0), brush, sw, stroke);
            rt.DrawLine(pt(2.0, 2.0), pt(5.0, 2.0), brush, sw, stroke);
            rt.DrawLine(pt(11.0, 2.0), pt(14.0, 2.0), brush, sw, stroke);
            rt.DrawLine(pt(14.0, 2.0), pt(14.0, 5.0), brush, sw, stroke);
            rt.DrawLine(pt(2.0, 11.0), pt(2.0, 14.0), brush, sw, stroke);
            rt.DrawLine(pt(2.0, 14.0), pt(5.0, 14.0), brush, sw, stroke);
            rt.DrawLine(pt(11.0, 14.0), pt(14.0, 14.0), brush, sw, stroke);
            rt.DrawLine(pt(14.0, 14.0), pt(14.0, 11.0), brush, sw, stroke);
            rt.DrawLine(pt(5.0, 6.5), pt(11.0, 6.5), brush, sw, stroke);
            rt.DrawLine(pt(5.0, 9.8), pt(9.5, 9.8), brush, sw, stroke);
        }
        ToolbarBtn::Close => {
            rt.DrawLine(pt(3.5, 3.5), pt(12.5, 12.5), brush, sw, stroke);
            rt.DrawLine(pt(12.5, 3.5), pt(3.5, 12.5), brush, sw, stroke);
        }
    }
}

// ---------------------------------------------------------------------------
// Per-Window State & Thread-Local HWND Dispatch Map
// ---------------------------------------------------------------------------

struct SnipPinWindow {
    hwnd: HWND,
    image: PinnedImage,
    palette: Palette,
    dpi: u32,
    zoom: f32,
    opacity: f32,
    hovered: bool,
    focused: bool,
    hover_btn: Option<ToolbarBtn>,
    pressed_btn: Option<ToolbarBtn>,
    toolbar_hits: Vec<ToolbarHit>,
    dragging: Option<(POINT, RECT)>,
    hud_text: String,
    hud_shown_at: Option<Instant>,
    hud_alpha: f32,
    surface: SnipSurface,
    on_event: Rc<dyn Fn(SnipPinEvent)>,
    pool: Weak<RefCell<Vec<HWND>>>,
}

impl SnipPinWindow {
    fn hit_test_toolbar(&self, x: f32, y: f32) -> Option<ToolbarBtn> {
        self.toolbar_hits
            .iter()
            .find(|h| x >= h.rect.left && x <= h.rect.right && y >= h.rect.top && y <= h.rect.bottom)
            .map(|h| h.btn)
    }

    fn show_hud(&mut self, text: impl Into<String>) {
        self.hud_text = text.into();
        self.hud_shown_at = Some(Instant::now());
        self.hud_alpha = 1.0;
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_HUD_FADE, 16, None);
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    fn tick_hud(&mut self) -> bool {
        let Some(started) = self.hud_shown_at else {
            return false;
        };
        let elapsed = started.elapsed().as_secs_f32();
        if elapsed >= HUD_TOTAL_SECS {
            self.hud_shown_at = None;
            self.hud_alpha = 0.0;
            self.hud_text.clear();
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_HUD_FADE);
            }
            true
        } else if elapsed <= HUD_HOLD_SECS {
            if (self.hud_alpha - 1.0).abs() > 0.01 {
                self.hud_alpha = 1.0;
                true
            } else {
                false
            }
        } else {
            let fade_t = ((elapsed - HUD_HOLD_SECS) / HUD_FADE_SECS).clamp(0.0, 1.0);
            self.hud_alpha = 1.0 - fade_t;
            true
        }
    }

    fn repaint(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }
}

thread_local! {
    static SNIP_MAP: RefCell<HashMap<isize, Rc<RefCell<SnipPinWindow>>>> = RefCell::new(HashMap::new());
}

static SNIP_CLASS: OnceLock<()> = OnceLock::new();

fn snip_rc(hwnd: HWND) -> Option<Rc<RefCell<SnipPinWindow>>> {
    let key = hwnd.0 as isize;
    if key == 0 {
        return None;
    }
    SNIP_MAP.with(|m| m.try_borrow().ok().and_then(|map| map.get(&key).cloned()))
}

fn destroy_snip_hwnd(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        if IsWindow(hwnd).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
    }
    let key = hwnd.0 as isize;
    SNIP_MAP.with(|m| {
        if let Ok(mut map) = m.try_borrow_mut() {
            map.remove(&key);
        }
    });
}

fn emit_snip_event(rc: &Rc<RefCell<SnipPinWindow>>, ev: SnipPinEvent) {
    let cb = rc.try_borrow().ok().map(|w| Rc::clone(&w.on_event));
    if let Some(f) = cb {
        f(ev);
    }
}

fn apply_snip_opacity(rc: &Rc<RefCell<SnipPinWindow>>, opacity: f32) {
    let clamped = clamp_opacity(opacity);
    let alpha = opacity_to_alpha(clamped);
    let hwnd = {
        let Ok(mut w) = rc.try_borrow_mut() else {
            return;
        };
        w.opacity = clamped;
        w.show_hud(format!("透明度 {}%", (clamped * 100.0).round() as i32));
        w.hwnd
    };
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
    }
}

fn apply_snip_zoom_reset(rc: &Rc<RefCell<SnipPinWindow>>) {
    let plan = {
        let Ok(mut w) = rc.try_borrow_mut() else {
            return;
        };
        let mut cur_rc = RECT::default();
        unsafe {
            let _ = GetWindowRect(w.hwnd, &mut cur_rc);
        }
        let cx = (cur_rc.left + cur_rc.right) / 2;
        let cy = (cur_rc.top + cur_rc.bottom) / 2;
        let new_w = w.image.width.max(1) as i32;
        let new_h = w.image.height.max(1) as i32;
        let left = cx - new_w / 2;
        let top = cy - new_h / 2;
        w.zoom = 1.0;
        w.show_hud("100%");
        (w.hwnd, left, top, new_w, new_h)
    };
    let (hwnd, left, top, new_w, new_h) = plan;
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            left,
            top,
            new_w,
            new_h,
            SWP_NOACTIVATE,
        );
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn show_snip_context_menu(hwnd: HWND, cur_opacity: f32) -> usize {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return 0;
        };
        let add = |id: usize, text: &str, checked: bool| {
            let wtext = HSTRING::from(text);
            let flags = if checked {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, id, &wtext);
        };
        add(CMD_COPY_IMAGE, "复制图片 (Ctrl+C)", false);
        add(CMD_OCR_TRANSLATE, "OCR 翻译", false);
        add(CMD_OCR_COPY, "OCR 仅识字", false);
        add(CMD_OCR_FORMULA, "公式识别 (LaTeX)", false);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        add(CMD_RESET_ZOOM, "重置缩放 (100%)", false);
        add(CMD_OPACITY_100, "透明度 100%", cur_opacity >= 0.95);
        add(
            CMD_OPACITY_80,
            "透明度 80%",
            (0.70..0.95).contains(&cur_opacity),
        );
        add(CMD_OPACITY_60, "透明度 60%", cur_opacity < 0.70);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        add(CMD_CLOSE_THIS, "关闭此贴图 (Esc)", false);
        add(CMD_CLOSE_ALL, "关闭全部贴图", false);

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        cmd.0.max(0) as usize
    }
}

unsafe extern "system" fn snip_pin_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_SETFOCUS => {
            if let Some(rc) = snip_rc(hwnd) {
                if let Ok(mut w) = rc.try_borrow_mut() {
                    w.focused = true;
                    w.repaint();
                }
            }
            return LRESULT(0);
        }
        WM_KILLFOCUS => {
            if let Some(rc) = snip_rc(hwnd) {
                if let Ok(mut w) = rc.try_borrow_mut() {
                    w.focused = false;
                    w.repaint();
                }
            }
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 & 0xFFFF) as u32).max(72);
            if let Some(rc) = snip_rc(hwnd) {
                if let Ok(mut w) = rc.try_borrow_mut() {
                    w.dpi = new_dpi;
                    w.surface.discard();
                    w.repaint();
                }
            }
            return LRESULT(0);
        }
        WM_SIZE => {
            if let Some(rc) = snip_rc(hwnd) {
                if let Ok(w) = rc.try_borrow() {
                    w.repaint();
                }
            }
            return LRESULT(0);
        }
        WM_TIMER => {
            if wparam.0 == TIMER_HUD_FADE {
                if let Some(rc) = snip_rc(hwnd) {
                    if let Ok(mut w) = rc.try_borrow_mut() {
                        if w.tick_hud() {
                            w.repaint();
                        }
                    }
                }
                return LRESULT(0);
            }
        }
        WM_SETCURSOR => {
            let on_btn = snip_rc(hwnd)
                .and_then(|rc| rc.try_borrow().ok().and_then(|w| w.hover_btn))
                .is_some();
            let cur_id = if on_btn { IDC_HAND } else { IDC_SIZEALL };
            if let Ok(cur) = LoadCursorW(None, cur_id) {
                SetCursor(cur);
            }
            return LRESULT(1);
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                destroy_snip_hwnd(hwnd);
                return LRESULT(0);
            }
            let ctrl_down = ((GetKeyState(VK_CONTROL.0 as i32) as u16) & 0x8000) != 0;
            if ctrl_down && wparam.0 == b'C' as usize {
                if let Some(rc) = snip_rc(hwnd) {
                    let img_opt = rc.try_borrow_mut().ok().map(|mut w| {
                        w.show_hud("已复制");
                        w.image.clone()
                    });
                    if let Some(img) = img_opt {
                        emit_snip_event(&rc, SnipPinEvent::CopyImage(img));
                    }
                }
                return LRESULT(0);
            }
            if ctrl_down && wparam.0 == b'0' as usize {
                if let Some(rc) = snip_rc(hwnd) {
                    apply_snip_zoom_reset(&rc);
                }
                return LRESULT(0);
            }
        }
        WM_CAPTURECHANGED => {
            if let Some(rc) = snip_rc(hwnd) {
                if let Ok(mut w) = rc.try_borrow_mut() {
                    let had = w.dragging.take().is_some() || w.pressed_btn.take().is_some();
                    if had {
                        w.repaint();
                    }
                }
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            if let Some(rc) = snip_rc(hwnd) {
                if let Ok(mut w) = rc.try_borrow_mut() {
                    let changed = w.hovered || w.hover_btn.is_some();
                    w.hovered = false;
                    w.hover_btn = None;
                    if changed {
                        w.repaint();
                    }
                }
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tme);

            if let Some(rc) = snip_rc(hwnd) {
                let move_pos = {
                    let Ok(mut w) = rc.try_borrow_mut() else {
                        return LRESULT(0);
                    };
                    if let Some((start_pt, orig_rc)) = w.dragging {
                        let mut cur = POINT::default();
                        let _ = GetCursorPos(&mut cur);
                        Some((orig_rc.left + (cur.x - start_pt.x), orig_rc.top + (cur.y - start_pt.y)))
                    } else {
                        let next_btn = w.hit_test_toolbar(x, y);
                        if !w.hovered || w.hover_btn != next_btn {
                            w.hovered = true;
                            w.hover_btn = next_btn;
                            w.repaint();
                        }
                        None
                    }
                };
                if let Some((nx, ny)) = move_pos {
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        nx,
                        ny,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let _ = SetFocus(hwnd);
            let start_capture = if let Some(rc) = snip_rc(hwnd) {
                let mut cur = POINT::default();
                let mut win_rc = RECT::default();
                let _ = GetCursorPos(&mut cur);
                let _ = GetWindowRect(hwnd, &mut win_rc);
                rc.try_borrow_mut()
                    .ok()
                    .map(|mut w| {
                        let hit = w.hit_test_toolbar(x, y);
                        w.pressed_btn = hit;
                        if hit.is_none() {
                            w.dragging = Some((cur, win_rc));
                            true
                        } else {
                            w.repaint();
                            false
                        }
                    })
                    .unwrap_or(false)
            } else {
                false
            };
            if start_capture {
                SetCapture(hwnd);
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let Some(rc) = snip_rc(hwnd) else {
                return LRESULT(0);
            };
            enum UpOutcome {
                EndDrag,
                CloseThis,
                Emit(SnipPinEvent),
                None,
            }
            let outcome = {
                let Ok(mut w) = rc.try_borrow_mut() else {
                    return LRESULT(0);
                };
                if w.dragging.take().is_some() {
                    w.pressed_btn = None;
                    UpOutcome::EndDrag
                } else {
                    let prev = w.pressed_btn.take();
                    let hit = w.hit_test_toolbar(x, y);
                    w.repaint();
                    if prev.is_some() && prev == hit {
                        match hit.unwrap() {
                            ToolbarBtn::Copy => {
                                w.show_hud("已复制");
                                UpOutcome::Emit(SnipPinEvent::CopyImage(w.image.clone()))
                            }
                            ToolbarBtn::OcrTranslate => {
                                UpOutcome::Emit(SnipPinEvent::OcrTranslate(w.image.clone()))
                            }
                            ToolbarBtn::Close => UpOutcome::CloseThis,
                        }
                    } else {
                        UpOutcome::None
                    }
                }
            };
            match outcome {
                UpOutcome::EndDrag => {
                    let _ = ReleaseCapture();
                }
                UpOutcome::CloseThis => {
                    destroy_snip_hwnd(hwnd);
                }
                UpOutcome::Emit(ev) => {
                    emit_snip_event(&rc, ev);
                }
                UpOutcome::None => {}
            }
            return LRESULT(0);
        }
        WM_LBUTTONDBLCLK => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let on_btn = snip_rc(hwnd)
                .and_then(|rc| rc.try_borrow().ok().and_then(|w| w.hit_test_toolbar(x, y)))
                .is_some();
            if !on_btn {
                destroy_snip_hwnd(hwnd);
            }
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as f32 / 120.0;
            let ctrl_down = (wparam.0 & MK_CONTROL_FLAG) != 0
                || ((GetKeyState(VK_CONTROL.0 as i32) as u16) & 0x8000) != 0;
            let anchor = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            if let Some(rc) = snip_rc(hwnd) {
                if ctrl_down {
                    let next_op = rc
                        .try_borrow()
                        .ok()
                        .map(|w| step_opacity(w.opacity, delta));
                    if let Some(op) = next_op {
                        apply_snip_opacity(&rc, op);
                    }
                } else {
                    let mut cur_rc = RECT::default();
                    let _ = GetWindowRect(hwnd, &mut cur_rc);
                    let mon = monitor_at(
                        (cur_rc.left + cur_rc.right) / 2,
                        (cur_rc.top + cur_rc.bottom) / 2,
                    );
                    let zoom_plan = rc.try_borrow_mut().ok().map(|mut w| {
                        let (next_z, next_r) = compute_zoomed_window_rect(
                            cur_rc,
                            w.image.width,
                            w.image.height,
                            w.zoom,
                            delta,
                            anchor,
                            mon.work,
                        );
                        w.zoom = next_z;
                        w.show_hud(format!("{}%", (next_z * 100.0).round() as i32));
                        next_r
                    });
                    if let Some(nr) = zoom_plan {
                        let nw = (nr.right - nr.left).max(1);
                        let nh = (nr.bottom - nr.top).max(1);
                        let _ = SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            nr.left,
                            nr.top,
                            nw,
                            nh,
                            SWP_NOACTIVATE,
                        );
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            let Some(rc) = snip_rc(hwnd) else {
                return LRESULT(0);
            };
            let cur_opacity = rc.try_borrow().ok().map_or(1.0, |w| w.opacity);
            let cmd = show_snip_context_menu(hwnd, cur_opacity);
            match cmd {
                CMD_COPY_IMAGE => {
                    let img_opt = rc.try_borrow_mut().ok().map(|mut w| {
                        w.show_hud("已复制");
                        w.image.clone()
                    });
                    if let Some(img) = img_opt {
                        emit_snip_event(&rc, SnipPinEvent::CopyImage(img));
                    }
                }
                CMD_OCR_TRANSLATE => {
                    let img_opt = rc.try_borrow().ok().map(|w| w.image.clone());
                    if let Some(img) = img_opt {
                        emit_snip_event(&rc, SnipPinEvent::OcrTranslate(img));
                    }
                }
                CMD_OCR_COPY => {
                    let img_opt = rc.try_borrow().ok().map(|w| w.image.clone());
                    if let Some(img) = img_opt {
                        emit_snip_event(&rc, SnipPinEvent::OcrCopy(img));
                    }
                }
                CMD_OCR_FORMULA => {
                    let img_opt = rc.try_borrow().ok().map(|w| w.image.clone());
                    if let Some(img) = img_opt {
                        emit_snip_event(&rc, SnipPinEvent::OcrFormula(img));
                    }
                }
                CMD_RESET_ZOOM => apply_snip_zoom_reset(&rc),
                CMD_OPACITY_100 => apply_snip_opacity(&rc, 1.0),
                CMD_OPACITY_80 => apply_snip_opacity(&rc, 0.80),
                CMD_OPACITY_60 => apply_snip_opacity(&rc, 0.60),
                CMD_CLOSE_THIS => destroy_snip_hwnd(hwnd),
                CMD_CLOSE_ALL => {
                    let all_hwnds: Vec<HWND> = rc
                        .try_borrow()
                        .ok()
                        .and_then(|w| w.pool.upgrade())
                        .and_then(|pool| pool.try_borrow().ok().map(|v| v.clone()))
                        .unwrap_or_else(|| vec![hwnd]);
                    for h in all_hwnds {
                        destroy_snip_hwnd(h);
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_PRINTCLIENT => {
            let hdc = HDC(wparam.0 as _);
            if !hdc.0.is_null() {
                if let Some(rc) = snip_rc(hwnd) {
                    if let Ok(mut w) = rc.try_borrow_mut() {
                        let img = w.image.clone();
                        let pal = w.palette;
                        let hov = w.hovered;
                        let foc = w.focused;
                        let hbtn = w.hover_btn;
                        let pbtn = w.pressed_btn;
                        let hud = w.hud_text.clone();
                        let ha = w.hud_alpha;
                        let dpi = w.dpi;
                        let hits = w.surface.paint(hdc, &img, pal, hov, foc, hbtn, pbtn, &hud, ha, dpi);
                        w.toolbar_hits = hits;
                    }
                }
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let painted = snip_rc(hwnd)
                .and_then(|rc| {
                    rc.try_borrow_mut().ok().map(|mut w| {
                        let img = w.image.clone();
                        let pal = w.palette;
                        let hov = w.hovered;
                        let foc = w.focused;
                        let hbtn = w.hover_btn;
                        let pbtn = w.pressed_btn;
                        let hud = w.hud_text.clone();
                        let ha = w.hud_alpha;
                        let dpi = w.dpi;
                        let hits = w.surface.paint(hdc, &img, pal, hov, foc, hbtn, pbtn, &hud, ha, dpi);
                        w.toolbar_hits = hits;
                        true
                    })
                })
                .unwrap_or(false);
            let _ = EndPaint(hwnd, &ps);
            if !painted {
                let _ = InvalidateRect(hwnd, None, false);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            let key = hwnd.0 as isize;
            let _ = KillTimer(hwnd, TIMER_HUD_FADE);
            let removed = SNIP_MAP.with(|m| m.try_borrow_mut().ok().and_then(|mut map| map.remove(&key)));
            if let Some(rc) = removed {
                let (pool_opt, on_ev) = {
                    let Ok(mut w) = rc.try_borrow_mut() else {
                        return LRESULT(0);
                    };
                    w.surface.discard();
                    (w.pool.upgrade(), Rc::clone(&w.on_event))
                };
                if let Some(pool) = pool_opt {
                    if let Ok(mut v) = pool.try_borrow_mut() {
                        v.retain(|&h| h != hwnd);
                    }
                }
                on_ev(SnipPinEvent::Closed(key));
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

// ---------------------------------------------------------------------------
// Public SnipPinManager Controller
// ---------------------------------------------------------------------------

/// Manages up to [`MAX_SNIP_PINS`] concurrent Snipaste-style always-on-top pinned screenshot windows.
pub struct SnipPinManager {
    pool: Rc<RefCell<Vec<HWND>>>,
    on_event: Rc<dyn Fn(SnipPinEvent)>,
}

impl Drop for SnipPinManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

impl SnipPinManager {
    pub fn new(on_event: impl Fn(SnipPinEvent) + 'static) -> Self {
        Self {
            pool: Rc::new(RefCell::new(Vec::new())),
            on_event: Rc::new(on_event),
        }
    }

    fn ensure_class() {
        SNIP_CLASS.get_or_init(|| unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_DBLCLKS,
                lpfnWndProc: Some(snip_pin_wnd_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_SIZEALL).unwrap_or_default(),
                lpszClassName: w!("BluefeatherSnipPinWindow"),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });
    }

    fn prune_closed(&self) {
        if let Ok(mut v) = self.pool.try_borrow_mut() {
            v.retain(|&h| {
                !h.0.is_null() && unsafe { IsWindow(h).as_bool() } && snip_rc(h).is_some()
            });
        }
    }

    /// Pin a captured BGRA image onto the desktop at `(screen_x, screen_y)` in physical pixels.
    /// Returns the created window handle as `isize`. Evicts the oldest pin if [`MAX_SNIP_PINS`] is exceeded.
    pub fn pin_image(
        &mut self,
        img: PinnedImage,
        screen_x: i32,
        screen_y: i32,
        palette: Palette,
    ) -> Result<isize, String> {
        // Validate buffer integrity up front before allocating any Win32 window.
        let img = PinnedImage::new(img.width, img.height, img.bgra)?;
        Self::ensure_class();

        let w = img.width.max(1) as i32;
        let h = img.height.max(1) as i32;
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                w!("BluefeatherSnipPinWindow"),
                w!("蓝羽贴图"),
                WS_POPUP,
                screen_x,
                screen_y,
                w,
                h,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .map_err(|_| "无法创建截屏贴图窗口。".to_string())?
        };

        let dpi = window_dpi(hwnd);
        let state = SnipPinWindow {
            hwnd,
            image: img,
            palette,
            dpi,
            zoom: 1.0,
            opacity: 1.0,
            hovered: false,
            focused: false,
            hover_btn: None,
            pressed_btn: None,
            toolbar_hits: Vec::new(),
            dragging: None,
            hud_text: String::new(),
            hud_shown_at: None,
            hud_alpha: 0.0,
            surface: SnipSurface::new(hwnd),
            on_event: Rc::clone(&self.on_event),
            pool: Rc::downgrade(&self.pool),
        };

        let key = hwnd.0 as isize;
        SNIP_MAP.with(|m| {
            m.borrow_mut().insert(key, Rc::new(RefCell::new(state)));
        });

        self.prune_closed();
        let evicted = {
            let mut v = self.pool.borrow_mut();
            v.push(hwnd);
            if v.len() > MAX_SNIP_PINS {
                Some(v.remove(0))
            } else {
                None
            }
        };
        if let Some(old) = evicted {
            destroy_snip_hwnd(old);
        }

        decorate_window(hwnd, palette.dark, None, None, false, false);
        set_window_border_color(hwnd, Some(palette.accent));
        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                screen_x,
                screen_y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(hwnd, None, false);
            let _ = UpdateWindow(hwnd);
        }
        Ok(key)
    }

    /// Close a specific pinned image by its `isize` handle ID.
    pub fn close(&mut self, hwnd_id: isize) -> bool {
        let target = HWND(hwnd_id as _);
        let found = {
            let mut v = self.pool.borrow_mut();
            if let Some(pos) = v.iter().position(|&h| h == target) {
                v.remove(pos);
                true
            } else {
                false
            }
        };
        if found {
            destroy_snip_hwnd(target);
        }
        found
    }

    /// Close and destroy all pinned image windows cleanly.
    pub fn close_all(&mut self) {
        let hwnds: Vec<HWND> = {
            let mut v = self.pool.borrow_mut();
            std::mem::take(&mut *v)
        };
        for h in hwnds {
            destroy_snip_hwnd(h);
        }
    }

    /// Number of currently active pinned image windows.
    pub fn count(&self) -> usize {
        self.prune_closed();
        self.pool.borrow().len()
    }

    /// Currently active pinned image window handles (oldest to newest).
    pub fn hwnds(&self) -> Vec<isize> {
        self.prune_closed();
        self.pool.borrow().iter().map(|h| h.0 as isize).collect()
    }

    /// Update theme palette across all live pinned image windows.
    pub fn update_palette(&mut self, palette: Palette) {
        self.prune_closed();
        let hwnds: Vec<HWND> = self.pool.borrow().clone();
        for h in hwnds {
            if let Some(rc) = snip_rc(h) {
                if let Ok(mut w) = rc.try_borrow_mut() {
                    w.palette = palette;
                }
            }
            decorate_window(h, palette.dark, None, None, false, false);
            set_window_border_color(h, Some(palette.accent));
            unsafe {
                let _ = InvalidateRect(h, None, false);
            }
        }
    }

    /// Returns `true` if `hwnd` (or its root window) is a managed pinned image window.
    pub fn contains_hwnd(&self, hwnd: HWND) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        let root = unsafe {
            let anc = GetAncestor(hwnd, GA_ROOT);
            if anc.0.is_null() { hwnd } else { anc }
        };
        self.prune_closed();
        self.pool
            .borrow()
            .iter()
            .any(|&h| h == hwnd || h == root)
    }

    /// Returns `true` if screen coordinate `(x, y)` lies inside any visible pinned image window.
    pub fn contains_point(&self, x: i32, y: i32) -> bool {
        self.prune_closed();
        let hwnds: Vec<HWND> = self.pool.borrow().clone();
        for h in hwnds {
            if unsafe { IsWindowVisible(h).as_bool() } {
                let mut rc = RECT::default();
                if unsafe { GetWindowRect(h, &mut rc) }.is_ok()
                    && x >= rc.left
                    && x < rc.right
                    && y >= rc.top
                    && y < rc.bottom
                {
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_opacity_and_aspect_math_clamp_and_preserve_ratio() {
        assert_eq!(clamp_zoom(0.05), MIN_ZOOM);
        assert_eq!(clamp_zoom(9.5), MAX_ZOOM);
        assert_eq!(clamp_zoom(f32::NAN), 1.0);

        // Smooth wheel zoom in and out stays clamped in 25%..400%
        let mut z = 1.0;
        for _ in 0..30 {
            z = step_zoom(z, 1.0);
        }
        assert!((z - MAX_ZOOM).abs() < 1e-5);
        for _ in 0..60 {
            z = step_zoom(z, -1.0);
        }
        assert!((z - MIN_ZOOM).abs() < 1e-5);

        // Exact aspect ratio preservation across scales
        let (w2, h2) = aspect_preserving_size(400, 200, 1.5);
        assert_eq!((w2, h2), (600, 300));
        let (wh, hh) = aspect_preserving_size(400, 200, 0.25);
        assert_eq!((wh, hh), (100, 50));

        // Cursor-anchored zoom keeps pivot pixel fixed
        let cur = RECT {
            left: 100,
            top: 100,
            right: 500,
            bottom: 300,
        };
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let anchor = POINT { x: 200, y: 150 }; // (25%, 25%) inside 400x200
        let (nz, nr) = compute_zoomed_window_rect(cur, 400, 200, 1.0, 1.0, anchor, work);
        assert!(nz > 1.05 && nz < 1.15);
        let nw = nr.right - nr.left;
        let nh = nr.bottom - nr.top;
        assert_eq!(nw, (400.0 * nz).round() as i32);
        assert_eq!(nh, (200.0 * nz).round() as i32);
        // Anchor stays at ~25% of the zoomed window
        let rel_x = (anchor.x - nr.left) as f32 / nw as f32;
        let rel_y = (anchor.y - nr.top) as f32 / nh as f32;
        assert!((rel_x - 0.25).abs() < 0.02, "rel_x={rel_x}");
        assert!((rel_y - 0.25).abs() < 0.02, "rel_y={rel_y}");

        // Opacity clamping and byte conversion
        assert_eq!(opacity_to_alpha(1.0), 255);
        assert_eq!(opacity_to_alpha(0.30), 77);
        assert_eq!(opacity_to_alpha(0.0), 77);
        assert!((step_opacity(0.30, -5.0) - MIN_OPACITY).abs() < 1e-5);
        assert!((step_opacity(1.0, 5.0) - MAX_OPACITY).abs() < 1e-5);
    }

    #[test]
    fn pinned_image_validation_crop_and_grayscale_conversion() {
        assert!(PinnedImage::new(0, 10, vec![]).is_err());
        assert!(PinnedImage::new(2, 2, vec![0; 12]).is_err());

        // Build 4x4 synthetic BGRA monitor snapshot
        let mut bgra = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                bgra.extend_from_slice(&[x * 40, y * 50, 200, 255]);
            }
        }
        let snap = MonitorSnapshot {
            bounds: RECT {
                left: 10,
                top: 20,
                right: 14,
                bottom: 24,
            },
            width: 4,
            height: 4,
            gray: Vec::new(),
            bgra,
        };
        let cropped = crop_snapshots_to_bgra(
            &[snap],
            RECT {
                left: 11,
                top: 21,
                right: 13,
                bottom: 23,
            },
        )
        .expect("crop bgra");
        assert_eq!((cropped.width, cropped.height), (2, 2));
        // Top-left pixel of crop corresponds to (x=1, y=1) -> [40, 50, 200, 255]
        assert_eq!(&cropped.bgra[0..4], &[40, 50, 200, 255]);
        // Bottom-right pixel of crop corresponds to (x=2, y=2) -> [80, 100, 200, 255]
        assert_eq!(&cropped.bgra[12..16], &[80, 100, 200, 255]);

        let gray = cropped.to_gray();
        assert_eq!(gray.len(), 4);
        assert!(gray[3] > gray[0]);
    }
}
