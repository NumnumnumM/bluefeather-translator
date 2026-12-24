//! Hardware-accelerated Direct2D + DirectWrite rendering engine for 方案 A · 晴空流体.
//! Renders crisp rounded cards, pill buttons, Fluent toggles, segmented controls,
//! vector icons, and the authentic Bluefeather quill Bézier logo at any Per-Monitor DPI.

use crate::ui::palette::{blend_rgb, d2d_color, darken_rgb, lighten_rgb, Palette};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::OnceLock;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BEZIER_SEGMENT, D2D1_COLOR_F,
    D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED,
    D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, ID2D1LinearGradientBrush,
    ID2D1PathGeometry, ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_ANTIALIAS_MODE_ALIASED,
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_CAP_STYLE_ROUND, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_ELLIPSE, D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1_GAMMA_2_2,
    D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_LINE_JOIN_ROUND, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_LINE_SPACING_METHOD_UNIFORM,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, UpdateLayeredWindow, ULW_ALPHA};
use windows::Foundation::Numerics::Matrix3x2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    Brand,
    History,
    Settings,
    Copy,
    Pin,
    Screenshot,
    Speaker,
    Star,
    StarFilled,
    Book,
    Columns,
    Chevron,
    ArrowLR,
    Close,
    Wand,
    Reload,
    Back,
    Exit,
    Model,
    Type,
    Keyboard,
    Info,
    Zap,
    Eye,
    EyeOff,
    MoreHoriz,
    Formula,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextKey {
    pub size_tenths: u16,
    pub weight: u8, // 0=normal, 1=semibold, 2=bold
    pub align: u8,  // 0=left, 1=center, 2=right
    pub wrap: bool,
}

/// Fixed-capacity UTF-8 stack string (`Copy`, zero heap allocation) for TLS cache keys.
#[derive(Clone, Copy)]
pub(crate) struct SmallStr<const N: usize> {
    len: u8,
    buf: [u8; N],
}

impl<const N: usize> SmallStr<N> {
    #[inline]
    pub(crate) fn try_from_str(s: &str) -> Option<Self> {
        debug_assert!(N <= u8::MAX as usize);
        let bytes = s.as_bytes();
        if bytes.len() > N {
            return None;
        }
        let mut buf = [0u8; N];
        buf[..bytes.len()].copy_from_slice(bytes);
        Some(Self {
            len: bytes.len() as u8,
            buf,
        })
    }

    #[inline]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len as usize]
    }
}

impl<const N: usize> PartialEq for SmallStr<N> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl<const N: usize> Eq for SmallStr<N> {}

impl<const N: usize> std::hash::Hash for SmallStr<N> {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_bytes().hash(state);
    }
}

impl<const N: usize> std::fmt::Debug for SmallStr<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = std::str::from_utf8(self.as_bytes()).unwrap_or("");
        f.debug_tuple("SmallStr").field(&s).finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PreviewTextKey {
    family: SmallStr<64>,
    size_tenths: u16,
    extra_spacing_tenths: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TextWidthKey {
    text: SmallStr<64>,
    size_tenths: u16,
    weight: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GradKey {
    top_rgb: u32,
    bot_rgb: u32,
    alpha_milli: u16,
}

thread_local! {
    static TLS_TEXT_FORMATS: RefCell<HashMap<TextKey, IDWriteTextFormat>> =
        RefCell::new(HashMap::new());
    static TLS_PREVIEW_FORMATS: RefCell<HashMap<PreviewTextKey, IDWriteTextFormat>> =
        RefCell::new(HashMap::new());
    static TLS_TEXT_WIDTHS: RefCell<HashMap<TextWidthKey, f32>> =
        RefCell::new(HashMap::new());
}

struct SharedFactories {
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    round_stroke: Option<ID2D1StrokeStyle>,
    feather_geo: Option<ID2D1PathGeometry>,
    shaft_geo: Option<ID2D1PathGeometry>,
    star_geo: Option<ID2D1PathGeometry>,
    eye_geo: Option<ID2D1PathGeometry>,
}

unsafe impl Send for SharedFactories {}
unsafe impl Sync for SharedFactories {}

static FACTORIES: OnceLock<SharedFactories> = OnceLock::new();

fn factories() -> &'static SharedFactories {
    FACTORIES.get_or_init(|| unsafe {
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
        let feather_geo = build_feather_geometry(&d2d).ok();
        let shaft_geo = build_shaft_geometry(&d2d).ok();
        let star_geo = build_star_geometry(&d2d).ok();
        let eye_geo = build_eye_geometry(&d2d).ok();
        SharedFactories {
            d2d,
            dwrite,
            round_stroke,
            feather_geo,
            shaft_geo,
            star_geo,
            eye_geo,
        }
    })
}

/// Shared multi-threaded Direct2D factory singleton for sibling UI renderers (e.g. `snip_pin`).
pub(crate) fn shared_d2d_factory() -> &'static ID2D1Factory {
    &factories().d2d
}

/// Shared DirectWrite factory singleton for sibling UI renderers (e.g. `snip_pin`).
pub(crate) fn shared_dwrite_factory() -> &'static IDWriteFactory {
    &factories().dwrite
}

/// Shared round-cap/round-join stroke style singleton.
pub(crate) fn shared_round_stroke() -> Option<&'static ID2D1StrokeStyle> {
    factories().round_stroke.as_ref()
}

#[inline]
fn with_utf16_slice<R>(text: &str, f: impl FnOnce(&[u16]) -> R) -> R {
    if text.len() <= 128 {
        let mut buf = [0u16; 128];
        let mut len = 0usize;
        for u in text.encode_utf16() {
            buf[len] = u;
            len += 1;
        }
        f(&buf[..len])
    } else {
        let wide: Vec<u16> = text.encode_utf16().collect();
        f(&wide)
    }
}

fn cached_text_format(key: TextKey) -> IDWriteTextFormat {
    TLS_TEXT_FORMATS.with(|cell| {
        let mut formats = cell.borrow_mut();
        formats
            .entry(key)
            .or_insert_with(|| unsafe {
                let weight = match key.weight {
                    2 => DWRITE_FONT_WEIGHT_BOLD,
                    1 => DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    _ => DWRITE_FONT_WEIGHT_NORMAL,
                };
                let fmt = factories()
                    .dwrite
                    .CreateTextFormat(
                        w!("Segoe UI Variable Text"),
                        None,
                        weight,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        (key.size_tenths as f32) / 10.0,
                        w!("zh-CN"),
                    )
                    .expect("CreateTextFormat");
                let _ = fmt.SetTextAlignment(match key.align {
                    1 => DWRITE_TEXT_ALIGNMENT_CENTER,
                    2 => DWRITE_TEXT_ALIGNMENT_TRAILING,
                    _ => DWRITE_TEXT_ALIGNMENT_LEADING,
                });
                let _ = fmt.SetParagraphAlignment(if key.wrap {
                    DWRITE_PARAGRAPH_ALIGNMENT_NEAR
                } else {
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER
                });
                let _ = fmt.SetWordWrapping(if key.wrap {
                    DWRITE_WORD_WRAPPING_WRAP
                } else {
                    DWRITE_WORD_WRAPPING_NO_WRAP
                });
                if !key.wrap {
                    let trim = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        ..Default::default()
                    };
                    let _ = fmt.SetTrimming(&trim, None);
                }
                fmt
            })
            .clone()
    })
}

fn cached_preview_format(
    family: &str,
    size_px: f32,
    extra_spacing_px: f32,
) -> Option<IDWriteTextFormat> {
    let sz = size_px.max(8.0);
    let extra = extra_spacing_px.max(0.0);
    let create_fmt = || {
        let fam_w = HSTRING::from(family);
        let line_h = (sz * 1.30 + extra).max(sz * 1.15);
        let baseline = sz * 1.02;
        unsafe {
            let f = factories()
                .dwrite
                .CreateTextFormat(
                    &fam_w,
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    sz,
                    w!("zh-CN"),
                )
                .ok()?;
            let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
            let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
            let _ = f.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line_h, baseline);
            Some(f)
        }
    };
    let Some(family_key) = SmallStr::<64>::try_from_str(family) else {
        return create_fmt();
    };
    let key = PreviewTextKey {
        family: family_key,
        size_tenths: (sz * 10.0).round() as u16,
        extra_spacing_tenths: (extra * 10.0).round() as u16,
    };
    TLS_PREVIEW_FORMATS.with(|cell| {
        let mut map = cell.borrow_mut();
        if let Some(fmt) = map.get(&key) {
            return Some(fmt.clone());
        }
        if map.len() >= 64 {
            map.clear();
        }
        let fmt = create_fmt()?;
        map.insert(key, fmt.clone());
        Some(fmt)
    })
}

fn pt(x: f32, y: f32) -> D2D_POINT_2F {
    D2D_POINT_2F { x, y }
}

unsafe fn build_feather_geometry(d2d: &ID2D1Factory) -> windows::core::Result<ID2D1PathGeometry> {
    let geo = d2d.CreatePathGeometry()?;
    let sink = geo.Open()?;
    sink.BeginFigure(pt(20.85, 3.45), D2D1_FIGURE_BEGIN_FILLED);
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(20.6, 7.5),
        point2: pt(19.25, 11.58),
        point3: pt(15.58, 12.82),
    });
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(16.38, 12.92),
        point2: pt(17.46, 12.77),
        point3: pt(18.53, 12.32),
    });
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(17.37, 15.87),
        point2: pt(14.57, 17.63),
        point3: pt(10.86, 17.88),
    });
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(8.71, 18.02),
        point2: pt(6.67, 19.27),
        point3: pt(5.17, 21.05),
    });
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(4.74, 21.56),
        point2: pt(4.03, 21.62),
        point3: pt(3.54, 21.23),
    });
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(3.07, 20.86),
        point2: pt(3.02, 20.2),
        point3: pt(3.4, 19.71),
    });
    sink.AddLine(pt(5.73, 16.78));
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(4.92, 13.48),
        point2: pt(6.1, 9.86),
        point3: pt(9.55, 7.7),
    });
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(13.05, 5.49),
        point2: pt(17.47, 4.83),
        point3: pt(20.85, 3.45),
    });
    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
    sink.Close()?;
    Ok(geo)
}

unsafe fn build_shaft_geometry(d2d: &ID2D1Factory) -> windows::core::Result<ID2D1PathGeometry> {
    let geo = d2d.CreatePathGeometry()?;
    let sink = geo.Open()?;
    sink.BeginFigure(pt(4.96, 19.4), D2D1_FIGURE_BEGIN_FILLED);
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(7.7, 14.29),
        point2: pt(11.99, 10.19),
        point3: pt(17.32, 7.59),
    });
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(13.92, 10.33),
        point2: pt(10.5, 13.97),
        point3: pt(7.11, 17.83),
    });
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(6.32, 18.2),
        point2: pt(5.6, 18.79),
        point3: pt(4.96, 19.4),
    });
    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
    sink.Close()?;
    Ok(geo)
}

const STAR_UNIT_PTS: [(f32, f32); 11] = [
    (12.0, 2.8),
    (14.9, 8.6),
    (21.2, 9.5),
    (16.6, 13.9),
    (17.7, 20.2),
    (12.0, 17.2),
    (6.3, 20.2),
    (7.4, 13.9),
    (2.8, 9.5),
    (9.1, 8.6),
    (12.0, 2.8),
];

unsafe fn build_star_geometry(d2d: &ID2D1Factory) -> windows::core::Result<ID2D1PathGeometry> {
    let geo = d2d.CreatePathGeometry()?;
    let sink = geo.Open()?;
    sink.BeginFigure(
        pt(STAR_UNIT_PTS[0].0, STAR_UNIT_PTS[0].1),
        D2D1_FIGURE_BEGIN_FILLED,
    );
    for &(x, y) in &STAR_UNIT_PTS[1..] {
        sink.AddLine(pt(x, y));
    }
    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
    sink.Close()?;
    Ok(geo)
}

unsafe fn build_eye_geometry(d2d: &ID2D1Factory) -> windows::core::Result<ID2D1PathGeometry> {
    let geo = d2d.CreatePathGeometry()?;
    let sink = geo.Open()?;
    sink.BeginFigure(pt(2.2, 12.0), D2D1_FIGURE_BEGIN_HOLLOW);
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(5.8, 5.2),
        point2: pt(18.2, 5.2),
        point3: pt(21.8, 12.0),
    });
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: pt(18.2, 18.8),
        point2: pt(5.8, 18.8),
        point3: pt(2.2, 12.0),
    });
    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
    sink.Close()?;
    Ok(geo)
}

/// Reusable 32-bit top-down BGRA offscreen DIB backbuffer with 128px high-water-mark
/// bucketing, shared by `D2dSurface`, `LayeredD2dSurface`, and `SnipSurface`.
pub struct D2dDibBackbuffer {
    mem_dc: HDC,
    mem_bmp: HBITMAP,
    buf_w: i32,
    buf_h: i32,
}

impl Default for D2dDibBackbuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for D2dDibBackbuffer {
    fn drop(&mut self) {
        self.discard();
    }
}

impl D2dDibBackbuffer {
    pub const fn new() -> Self {
        Self {
            mem_dc: HDC(std::ptr::null_mut()),
            mem_bmp: HBITMAP(std::ptr::null_mut()),
            buf_w: 0,
            buf_h: 0,
        }
    }

    pub fn discard(&mut self) {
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

    pub fn ensure(&mut self, ref_dc: HDC, w: i32, h: i32) -> bool {
        self.ensure_tracking_realloc(ref_dc, w, h).0
    }

    /// Ensure the DIB backbuffer covers `(w, h)` and report `(ok, reallocated)`.
    pub fn ensure_tracking_realloc(&mut self, ref_dc: HDC, w: i32, h: i32) -> (bool, bool) {
        let (alloc_w, alloc_h) = bucketed_backbuffer_size(w, h, self.buf_w, self.buf_h);
        if !self.mem_dc.0.is_null()
            && !self.mem_bmp.0.is_null()
            && self.buf_w == alloc_w
            && self.buf_h == alloc_h
        {
            return (true, false);
        }
        unsafe {
            if self.mem_dc.0.is_null() {
                self.mem_dc = CreateCompatibleDC(ref_dc);
                if self.mem_dc.0.is_null() {
                    return (false, false);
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
                    (true, true)
                }
                Err(_) => (false, false),
            }
        }
    }

    #[inline]
    pub fn dc(&self) -> HDC {
        self.mem_dc
    }

    #[inline]
    pub fn is_valid(&self) -> bool {
        !self.mem_dc.0.is_null() && !self.mem_bmp.0.is_null()
    }
}

pub struct D2dSurface {
    hwnd: HWND,
    target: Option<ID2D1DCRenderTarget>,
    brush: Option<ID2D1SolidColorBrush>,
    grad_brushes: RefCell<HashMap<GradKey, ID2D1LinearGradientBrush>>,
    backbuffer: D2dDibBackbuffer,
    last_painted_size: Option<(i32, i32)>,
}

impl Drop for D2dSurface {
    fn drop(&mut self) {
        self.discard();
    }
}

/// Choose an offscreen DIB capacity `(alloc_w, alloc_h)` using 128px high-water-mark
/// buckets so smooth 60 FPS resize animations reuse the existing DIB section instead of
/// reallocating GDI bitmaps on every incremental pixel change.
pub fn bucketed_backbuffer_size(w: i32, h: i32, cur_w: i32, cur_h: i32) -> (i32, i32) {
    let w = w.max(1);
    let h = h.max(1);
    if cur_w >= w && cur_h >= h && cur_w <= w + 384 && cur_h <= h + 384 {
        return (cur_w, cur_h);
    }
    let next_w = ((w + 127) & !127).max(128);
    let next_h = ((h + 127) & !127).max(128);
    (next_w, next_h)
}

/// Clamp and expand `rc_paint` by `pad_px` (for AA safety margin) against client bounds
/// `(client_w, client_h)`. Returns `None` when `rc_paint` is empty or completely outside.
pub fn normalize_dirty_rect(
    rc_paint: RECT,
    client_w: i32,
    client_h: i32,
    pad_px: i32,
) -> Option<RECT> {
    if client_w <= 0
        || client_h <= 0
        || rc_paint.right <= rc_paint.left
        || rc_paint.bottom <= rc_paint.top
    {
        return None;
    }
    let pad = pad_px.max(0);
    let left = rc_paint.left.saturating_sub(pad).clamp(0, client_w);
    let top = rc_paint.top.saturating_sub(pad).clamp(0, client_h);
    let right = rc_paint.right.saturating_add(pad).clamp(0, client_w);
    let bottom = rc_paint.bottom.saturating_add(pad).clamp(0, client_h);
    if right <= left || bottom <= top {
        None
    } else {
        Some(RECT {
            left,
            top,
            right,
            bottom,
        })
    }
}

impl D2dSurface {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            target: None,
            brush: None,
            grad_brushes: RefCell::new(HashMap::new()),
            backbuffer: D2dDibBackbuffer::new(),
            last_painted_size: None,
        }
    }

    pub fn discard(&mut self) {
        self.grad_brushes.borrow_mut().clear();
        self.brush = None;
        self.target = None;
        self.backbuffer.discard();
        self.last_painted_size = None;
    }

    pub fn resize(&mut self, _width: u32, _height: u32) {
        // Offscreen DIB automatically resizes on next paint_hdc
    }

    fn ensure_target(&mut self) -> Result<(), ()> {
        if self.target.is_some() {
            return Ok(());
        }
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
            factories()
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
        Ok(())
    }

    pub fn paint_hdc<F>(&mut self, hdc: HDC, draw_fn: F)
    where
        F: FnOnce(&mut Canvas<'_>),
    {
        self.paint_hdc_clipped(hdc, None, draw_fn);
    }

    /// Render onto the software Direct2D backbuffer clipped to `dirty_rc` (usually `ps.rcPaint`),
    /// pushing an aliased D2D axis-aligned clip rect and performing a local `BitBlt` of only
    /// the dirty region. Automatically falls back to a full-surface paint after creation,
    /// resize, `discard()`, or backbuffer reallocation so preserved offscreen pixels stay valid.
    pub fn paint_hdc_clipped<F>(&mut self, hdc: HDC, dirty_rc: Option<RECT>, draw_fn: F)
    where
        F: FnOnce(&mut Canvas<'_>),
    {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);
        if self.ensure_target().is_err() {
            return;
        }
        let (ok, reallocated) = self.backbuffer.ensure_tracking_realloc(hdc, w, h);
        if !ok {
            return;
        }

        let full_rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let must_paint_full = reallocated || self.last_painted_size != Some((w, h));
        let clip_rc = if must_paint_full {
            full_rc
        } else if let Some(rc_paint) = dirty_rc {
            match normalize_dirty_rect(rc_paint, w, h, 2) {
                Some(norm) => norm,
                None => return,
            }
        } else {
            full_rc
        };
        let is_partial = clip_rc != full_rc;

        let rt = self.target.as_ref().unwrap().clone();
        let brush = self.brush.as_ref().unwrap().clone();
        if unsafe { rt.BindDC(self.backbuffer.dc(), &full_rc) }.is_err() {
            self.discard();
            return;
        }
        let clip_f = is_partial.then_some(D2D_RECT_F {
            left: clip_rc.left as f32,
            top: clip_rc.top as f32,
            right: clip_rc.right as f32,
            bottom: clip_rc.bottom as f32,
        });
        unsafe {
            rt.BeginDraw();
            rt.SetTransform(&Matrix3x2::identity());
            if let Some(ref cf) = clip_f {
                rt.PushAxisAlignedClip(cf, D2D1_ANTIALIAS_MODE_ALIASED);
            }
        }
        {
            let mut canvas = Canvas {
                rt: &rt,
                brush: &brush,
                grad_brushes: &self.grad_brushes,
                clip_rect: clip_f,
            };
            draw_fn(&mut canvas);
        }
        let end_res = unsafe {
            if clip_f.is_some() {
                rt.PopAxisAlignedClip();
            }
            rt.EndDraw(None, None)
        };
        if end_res.is_ok() {
            self.last_painted_size = Some((w, h));
            let bw = (clip_rc.right - clip_rc.left).max(0);
            let bh = (clip_rc.bottom - clip_rc.top).max(0);
            if bw > 0 && bh > 0 {
                unsafe {
                    let _ = BitBlt(
                        hdc,
                        clip_rc.left,
                        clip_rc.top,
                        bw,
                        bh,
                        self.backbuffer.dc(),
                        clip_rc.left,
                        clip_rc.top,
                        SRCCOPY,
                    );
                }
            }
        } else {
            self.discard();
        }
    }
}

/// Premultiplied-alpha 32-bit BGRA Direct2D surface for `WS_EX_LAYERED` windows committed
/// atomically via `UpdateLayeredWindow(..., ULW_ALPHA)`. Enables true full-stadium capsules,
/// diffused drop shadows, and single-sided edge ears on both Windows 10 and Windows 11.
pub struct LayeredD2dSurface {
    target: Option<ID2D1DCRenderTarget>,
    brush: Option<ID2D1SolidColorBrush>,
    grad_brushes: RefCell<HashMap<GradKey, ID2D1LinearGradientBrush>>,
    backbuffer: D2dDibBackbuffer,
    last_committed_size: Option<(i32, i32)>,
}

impl Default for LayeredD2dSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LayeredD2dSurface {
    fn drop(&mut self) {
        self.discard();
    }
}

impl LayeredD2dSurface {
    pub fn new() -> Self {
        Self {
            target: None,
            brush: None,
            grad_brushes: RefCell::new(HashMap::new()),
            backbuffer: D2dDibBackbuffer::new(),
            last_committed_size: None,
        }
    }

    pub fn discard(&mut self) {
        self.grad_brushes.borrow_mut().clear();
        self.brush = None;
        self.target = None;
        self.backbuffer.discard();
        self.last_committed_size = None;
    }

    fn ensure_target(&mut self) -> Result<(), ()> {
        if self.target.is_some() {
            return Ok(());
        }
        let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let rt = unsafe {
            factories()
                .d2d
                .CreateDCRenderTarget(&rt_props)
                .map_err(|_| ())?
        };
        unsafe {
            rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            rt.SetDpi(96.0, 96.0);
        }
        let brush = unsafe {
            rt.CreateSolidColorBrush(&d2d_color(0x000000, 1.0), None)
                .map_err(|_| ())?
        };
        self.target = Some(rt);
        self.brush = Some(brush);
        Ok(())
    }

    /// Fast-path commit that updates only window position and `SourceConstantAlpha`
    /// reusing the already-rasterized offscreen DIB (zero Direct2D draw work).
    /// Returns `false` if no valid DIB of size `(w, h)` has been rendered yet.
    pub fn commit_layered_alpha_only(
        &self,
        hwnd: HWND,
        dst_x: i32,
        dst_y: i32,
        w: i32,
        h: i32,
        constant_alpha: u8,
    ) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        let w = w.max(1);
        let h = h.max(1);
        if !self.backbuffer.is_valid() || self.last_committed_size != Some((w, h)) {
            return false;
        }
        let screen_dc = unsafe { GetDC(HWND::default()) };
        if screen_dc.0.is_null() {
            return false;
        }
        let dst_pt = POINT { x: dst_x, y: dst_y };
        let win_sz = SIZE { cx: w, cy: h };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: constant_alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let ok = unsafe {
            UpdateLayeredWindow(
                hwnd,
                screen_dc,
                Some(&dst_pt),
                Some(&win_sz),
                self.backbuffer.dc(),
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .is_ok()
        };
        unsafe {
            let _ = ReleaseDC(HWND::default(), screen_dc);
        }
        ok
    }

    /// Render premultiplied-alpha content into the offscreen 32-bit BGRA DIB and commit
    /// position, size, and per-pixel alpha atomically to `hwnd` via `UpdateLayeredWindow`.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_layered<F>(
        &mut self,
        hwnd: HWND,
        dst_x: i32,
        dst_y: i32,
        w: i32,
        h: i32,
        constant_alpha: u8,
        draw_fn: F,
    ) -> bool
    where
        F: FnOnce(&mut Canvas<'_>),
    {
        if hwnd.0.is_null() {
            return false;
        }
        let w = w.max(1);
        let h = h.max(1);
        let screen_dc = unsafe { GetDC(HWND::default()) };
        if screen_dc.0.is_null() {
            return false;
        }
        if self.ensure_target().is_err() || !self.backbuffer.ensure(screen_dc, w, h) {
            unsafe {
                let _ = ReleaseDC(HWND::default(), screen_dc);
            }
            return false;
        }
        let rt = self.target.as_ref().unwrap().clone();
        let brush = self.brush.as_ref().unwrap().clone();
        let bind_rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        if unsafe { rt.BindDC(self.backbuffer.dc(), &bind_rc) }.is_err() {
            self.discard();
            unsafe {
                let _ = ReleaseDC(HWND::default(), screen_dc);
            }
            return false;
        }
        unsafe {
            rt.BeginDraw();
            rt.SetTransform(&Matrix3x2::identity());
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
        }
        {
            let mut canvas = Canvas {
                rt: &rt,
                brush: &brush,
                grad_brushes: &self.grad_brushes,
                clip_rect: None,
            };
            draw_fn(&mut canvas);
        }
        let end_res = unsafe { rt.EndDraw(None, None) };
        let ok = if end_res.is_ok() {
            self.last_committed_size = Some((w, h));
            let dst_pt = POINT { x: dst_x, y: dst_y };
            let win_sz = SIZE { cx: w, cy: h };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: constant_alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            unsafe {
                UpdateLayeredWindow(
                    hwnd,
                    screen_dc,
                    Some(&dst_pt),
                    Some(&win_sz),
                    self.backbuffer.dc(),
                    Some(&src_pt),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
                .is_ok()
            }
        } else {
            self.discard();
            false
        };
        unsafe {
            let _ = ReleaseDC(HWND::default(), screen_dc);
        }
        ok
    }
}

pub struct Canvas<'a> {
    rt: &'a ID2D1DCRenderTarget,
    brush: &'a ID2D1SolidColorBrush,
    grad_brushes: &'a RefCell<HashMap<GradKey, ID2D1LinearGradientBrush>>,
    clip_rect: Option<D2D_RECT_F>,
}

impl<'a> Canvas<'a> {
    /// Active dirty-rect clip bounds when painting via [`D2dSurface::paint_hdc_clipped`],
    /// or `None` during a full-surface paint.
    #[inline]
    pub fn clip_rect(&self) -> Option<D2D_RECT_F> {
        self.clip_rect
    }

    /// Return `true` if `r` intersects the active clip rect (or if painting full-surface).
    #[inline]
    pub fn intersects_clip(&self, r: D2D_RECT_F) -> bool {
        match self.clip_rect {
            None => true,
            Some(c) => {
                r.right > c.left && r.left < c.right && r.bottom > c.top && r.top < c.bottom
            }
        }
    }

    pub fn push_clip(&self, r: D2D_RECT_F) {
        unsafe {
            self.rt
                .PushAxisAlignedClip(&r, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }

    pub fn pop_clip(&self) {
        unsafe {
            self.rt.PopAxisAlignedClip();
        }
    }

    pub fn clear(&self, rgb: u32) {
        unsafe {
            self.rt.Clear(Some(&d2d_color(rgb, 1.0)));
        }
    }

    fn set_color(&self, rgb: u32, alpha: f32) {
        unsafe {
            self.brush.SetColor(&d2d_color(rgb, alpha));
        }
    }

    pub fn fill_rect(&self, r: D2D_RECT_F, rgb: u32, alpha: f32) {
        self.set_color(rgb, alpha);
        unsafe {
            self.rt.FillRectangle(&r, self.brush);
        }
    }

    pub fn fill_round_rect(&self, r: D2D_RECT_F, radius: f32, rgb: u32, alpha: f32) {
        self.set_color(rgb, alpha);
        let rr = D2D1_ROUNDED_RECT {
            rect: r,
            radiusX: radius,
            radiusY: radius,
        };
        unsafe {
            self.rt.FillRoundedRectangle(&rr, self.brush);
        }
    }

    pub fn stroke_round_rect(&self, r: D2D_RECT_F, radius: f32, rgb: u32, alpha: f32, width: f32) {
        self.set_color(rgb, alpha);
        let inset = width * 0.5;
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: r.left + inset,
                top: r.top + inset,
                right: r.right - inset,
                bottom: r.bottom - inset,
            },
            radiusX: radius,
            radiusY: radius,
        };
        unsafe {
            self.rt.DrawRoundedRectangle(&rr, self.brush, width, None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_line(&self, x1: f32, y1: f32, x2: f32, y2: f32, rgb: u32, alpha: f32, width: f32) {
        self.set_color(rgb, alpha);
        unsafe {
            self.rt.DrawLine(
                pt(x1, y1),
                pt(x2, y2),
                self.brush,
                width,
                factories().round_stroke.as_ref(),
            );
        }
    }

    pub fn fill_circle(&self, cx: f32, cy: f32, radius: f32, rgb: u32, alpha: f32) {
        self.set_color(rgb, alpha);
        let el = D2D1_ELLIPSE {
            point: pt(cx, cy),
            radiusX: radius,
            radiusY: radius,
        };
        unsafe {
            self.rt.FillEllipse(&el, self.brush);
        }
    }

    pub fn stroke_circle(&self, cx: f32, cy: f32, radius: f32, rgb: u32, alpha: f32, width: f32) {
        self.set_color(rgb, alpha);
        let el = D2D1_ELLIPSE {
            point: pt(cx, cy),
            radiusX: radius,
            radiusY: radius,
        };
        unsafe {
            self.rt.DrawEllipse(&el, self.brush, width, None);
        }
    }

    pub fn fill_round_rect_vgrad(
        &self,
        r: D2D_RECT_F,
        radius: f32,
        top_rgb: u32,
        bot_rgb: u32,
        alpha: f32,
    ) {
        let key = GradKey {
            top_rgb,
            bot_rgb,
            alpha_milli: (alpha.clamp(0.0, 1.0) * 1000.0).round() as u16,
        };
        let rr = D2D1_ROUNDED_RECT {
            rect: r,
            radiusX: radius,
            radiusY: radius,
        };
        let cached = {
            let mut map = self.grad_brushes.borrow_mut();
            if let Some(b) = map.get(&key) {
                Some(b.clone())
            } else {
                if map.len() >= 128 {
                    map.clear();
                }
                let stops = [
                    D2D1_GRADIENT_STOP {
                        position: 0.0,
                        color: d2d_color(top_rgb, alpha),
                    },
                    D2D1_GRADIENT_STOP {
                        position: 1.0,
                        color: d2d_color(bot_rgb, alpha),
                    },
                ];
                let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: pt(r.left, r.top),
                    endPoint: pt(r.left, r.bottom),
                };
                unsafe {
                    self.rt
                        .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
                        .ok()
                        .and_then(|sc| self.rt.CreateLinearGradientBrush(&props, None, &sc).ok())
                        .inspect(|grad| {
                            map.insert(key, grad.clone());
                        })
                }
            }
        };
        if let Some(grad) = cached {
            unsafe {
                grad.SetStartPoint(pt(r.left, r.top));
                grad.SetEndPoint(pt(r.left, r.bottom));
                self.rt.FillRoundedRectangle(&rr, &grad);
            }
            return;
        }
        self.fill_round_rect(r, radius, top_rgb, alpha);
    }

    /// Draw an Apple-inspired elevated card:
    /// - Light mode: 3-tier diffused neutral ambient shadow + crisp whisper edge
    /// - Dark mode: soft contact shadow + subtle glass rim + 1px specular top highlight
    pub fn draw_card(&self, r: D2D_RECT_F, radius: f32, fill: u32, border: u32, dark: bool) {
        if dark {
            // Two-tier soft ambient shadow
            for (dy, ex, alpha) in [(5.0f32, 2.0f32, 0.11f32), (2.0, 0.5, 0.24)] {
                let sh = D2D_RECT_F {
                    left: r.left - ex,
                    top: r.top + dy,
                    right: r.right + ex,
                    bottom: r.bottom + dy + ex * 0.5,
                };
                self.fill_round_rect(sh, radius + ex, 0x000000, alpha);
            }
            self.fill_round_rect(r, radius, fill, 1.0);
            // Subtle neutral translucent rim for default dark borders; explicit accent borders keep tint
            if border == 0x38383C {
                self.stroke_round_rect(r, radius, 0xFFFFFF, 0.085, 1.0);
            } else {
                self.stroke_round_rect(r, radius, border, 0.85, 1.0);
            }
            // Crisp 1px top specular highlight simulating overhead lighting
            let rim_pad = radius.min((r.right - r.left) * 0.35);
            if r.right - r.left > rim_pad * 2.0 + 4.0 {
                self.draw_line(
                    r.left + rim_pad,
                    r.top + 0.8,
                    r.right - rim_pad,
                    r.top + 0.8,
                    0xFFFFFF,
                    0.13,
                    1.0,
                );
            }
        } else {
            // Three-tier Apple Light Mode diffused elevation shadow
            for (dy, ex, alpha) in [
                (6.0f32, 2.5f32, 0.015f32),
                (3.0, 1.0, 0.026),
                (1.0, 0.0, 0.038),
            ] {
                let sh = D2D_RECT_F {
                    left: r.left - ex,
                    top: r.top + dy,
                    right: r.right + ex,
                    bottom: r.bottom + dy + ex * 0.4,
                };
                self.fill_round_rect(sh, radius + ex, 0x000000, alpha);
            }
            self.fill_round_rect(r, radius, fill, 1.0);
            if border == 0xE2E2E7 {
                self.stroke_round_rect(r, radius, 0x000000, 0.065, 1.0);
            } else {
                self.stroke_round_rect(r, radius, border, 0.9, 1.0);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_inner(
        &self,
        text: &str,
        rect: D2D_RECT_F,
        size_px: f32,
        weight: u8,
        align: u8,
        rgb: u32,
        wrap: bool,
    ) {
        if text.is_empty() {
            return;
        }
        let key = TextKey {
            size_tenths: (size_px * 10.0).round().max(80.0) as u16,
            weight,
            align,
            wrap,
        };
        let fmt = cached_text_format(key);
        self.set_color(rgb, 1.0);
        with_utf16_slice(text, |wide| unsafe {
            self.rt.DrawText(
                wide,
                &fmt,
                &rect,
                self.brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
            );
        });
    }

    /// Measure the exact rendered DirectWrite advance width of a single-line string,
    /// caching short labels (e.g. pill buttons) in thread-local storage with a stack-allocated key.
    pub fn measure_text_width(&self, text: &str, size_px: f32, weight: u8) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let size_tenths = (size_px * 10.0).round().max(80.0) as u16;
        if let Some(text_key) = SmallStr::<64>::try_from_str(text) {
            let cache_key = TextWidthKey {
                text: text_key,
                size_tenths,
                weight,
            };
            if let Some(w) = TLS_TEXT_WIDTHS.with(|c| c.borrow().get(&cache_key).copied()) {
                return w;
            }
            let measured = self.measure_text_width_uncached(text, size_px, size_tenths, weight);
            TLS_TEXT_WIDTHS.with(|c| {
                let mut map = c.borrow_mut();
                if map.len() >= 512 {
                    map.clear();
                }
                map.insert(cache_key, measured);
            });
            return measured;
        }
        self.measure_text_width_uncached(text, size_px, size_tenths, weight)
    }

    fn measure_text_width_uncached(
        &self,
        text: &str,
        size_px: f32,
        size_tenths: u16,
        weight: u8,
    ) -> f32 {
        let key = TextKey {
            size_tenths,
            weight,
            align: 0,
            wrap: false,
        };
        let fmt = cached_text_format(key);
        with_utf16_slice(text, |wide| unsafe {
            if let Ok(layout) = factories()
                .dwrite
                .CreateTextLayout(wide, &fmt, 4096.0, 256.0)
            {
                let mut m = DWRITE_TEXT_METRICS::default();
                if layout.GetMetrics(&mut m).is_ok() {
                    return m.width.max(0.0);
                }
            }
            (text.chars().count() as f32) * size_px * 0.72
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        text: &str,
        rect: D2D_RECT_F,
        size_px: f32,
        weight: u8,
        align: u8,
        rgb: u32,
        wrap: bool,
    ) {
        self.draw_text_inner(text, rect, size_px, weight, align, rgb, wrap);
    }

    /// Render wrapped preview text honoring a custom font family and extra logical line spacing.
    pub fn draw_text_preview(
        &mut self,
        text: &str,
        rect: D2D_RECT_F,
        font_family: &str,
        size_px: f32,
        extra_spacing_px: f32,
        rgb: u32,
    ) {
        if text.is_empty() {
            return;
        }
        let fam = if font_family.is_empty() {
            "Microsoft YaHei UI"
        } else {
            font_family
        };
        let sz = size_px.max(8.0);
        let Some(fmt) = cached_preview_format(fam, sz, extra_spacing_px) else {
            self.draw_text_inner(text, rect, sz, 0, 0, rgb, true);
            return;
        };
        self.set_color(rgb, 1.0);
        with_utf16_slice(text, |wide| unsafe {
            self.rt.DrawText(
                wide,
                &fmt,
                &rect,
                self.brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
            );
        });
    }

    pub fn draw_brand_logo(&self, r: D2D_RECT_F) {
        let size = (r.right - r.left).min(r.bottom - r.top);
        let radius = size * (6.0 / 24.0);
        self.fill_round_rect_vgrad(r, radius, 0x1F8DFF, 0x0064E0, 1.0);
        self.stroke_round_rect(r, radius, 0xFFFFFF, 0.22, 0.8);
        self.draw_feather_glyph(r, 0x0A6FE8);
    }

    /// Circular Bluefeather brand emblem for floating pill handles and collapsed feather orbs.
    pub fn draw_brand_circle(&self, r: D2D_RECT_F) {
        let size = (r.right - r.left).min(r.bottom - r.top);
        let rad = size * 0.5;
        let sq = D2D_RECT_F {
            left: (r.left + r.right - size) * 0.5,
            top: (r.top + r.bottom - size) * 0.5,
            right: (r.left + r.right + size) * 0.5,
            bottom: (r.top + r.bottom + size) * 0.5,
        };
        self.fill_round_rect_vgrad(sq, rad, 0x2694FF, 0x0064E0, 1.0);
        self.stroke_round_rect(sq, rad, 0xFFFFFF, 0.24, 0.9);
        let inset = size * 0.08;
        let inner = D2D_RECT_F {
            left: sq.left + inset,
            top: sq.top + inset,
            right: sq.right - inset,
            bottom: sq.bottom - inset,
        };
        self.draw_feather_glyph(inner, 0x0A6FE8);
    }

    /// Full-bleed borderless Bluefeather hover badge (relies on DWM rounded corners, zero outer frame).
    pub fn draw_brand_badge_full(&self, r: D2D_RECT_F, bg_rgb: u32) {
        self.clear(bg_rgb);
        let size = (r.right - r.left).min(r.bottom - r.top);
        let inset = (size * 0.09).max(2.0);
        let inner = D2D_RECT_F {
            left: r.left + inset,
            top: r.top + inset,
            right: r.right - inset,
            bottom: r.bottom - inset,
        };
        self.draw_feather_glyph(inner, bg_rgb);
    }

    fn draw_feather_glyph(&self, r: D2D_RECT_F, shaft_rgb: u32) {
        let size = (r.right - r.left).min(r.bottom - r.top);
        let scale = size / 24.0;
        let tx = r.left + ((r.right - r.left) - size) * 0.5;
        let ty = r.top + ((r.bottom - r.top) - size) * 0.5;
        let xf = Matrix3x2 {
            M11: scale,
            M12: 0.0,
            M21: 0.0,
            M22: scale,
            M31: tx,
            M32: ty,
        };
        unsafe {
            let mut prev = Matrix3x2::identity();
            self.rt.GetTransform(&mut prev);
            self.rt.SetTransform(&xf);
            if let Some(ref fgeo) = factories().feather_geo {
                self.set_color(0xF7FAFF, 1.0);
                self.rt.FillGeometry(fgeo, self.brush, None);
            }
            if let Some(ref sgeo) = factories().shaft_geo {
                self.set_color(shaft_rgb, 1.0);
                self.rt.FillGeometry(sgeo, self.brush, None);
            }
            self.rt.SetTransform(&prev);
        }
    }

    pub fn draw_icon(&self, kind: IconKind, r: D2D_RECT_F, rgb: u32) {
        if kind == IconKind::Brand {
            self.draw_brand_logo(r);
            return;
        }
        let size = (r.right - r.left).min(r.bottom - r.top);
        let ox = r.left + ((r.right - r.left) - size) * 0.5;
        let oy = r.top + ((r.bottom - r.top) - size) * 0.5;
        let s = size / 24.0;
        let sw = (1.75 * s).max(1.2);
        let p = |x: f32, y: f32| (ox + x * s, oy + y * s);
        let line = |x1: f32, y1: f32, x2: f32, y2: f32| {
            let (ax, ay) = p(x1, y1);
            let (bx, by) = p(x2, y2);
            self.draw_line(ax, ay, bx, by, rgb, 1.0, sw);
        };
        let poly = |pts: &[(f32, f32)]| {
            for w in pts.windows(2) {
                line(w[0].0, w[0].1, w[1].0, w[1].1);
            }
        };

        match kind {
            IconKind::Close => {
                line(6.0, 6.0, 18.0, 18.0);
                line(18.0, 6.0, 6.0, 18.0);
            }
            IconKind::Chevron => {
                poly(&[(6.0, 9.5), (12.0, 15.5), (18.0, 9.5)]);
            }
            IconKind::Back => {
                poly(&[(11.0, 5.0), (4.0, 12.0), (11.0, 19.0)]);
                line(4.5, 12.0, 20.0, 12.0);
            }
            IconKind::ArrowLR => {
                line(4.5, 9.0, 19.5, 9.0);
                poly(&[(16.0, 5.5), (19.5, 9.0), (16.0, 12.5)]);
                line(19.5, 15.5, 4.5, 15.5);
                poly(&[(8.0, 12.0), (4.5, 15.5), (8.0, 19.0)]);
            }
            IconKind::Copy => {
                let front = D2D_RECT_F {
                    left: ox + 8.5 * s,
                    top: oy + 8.5 * s,
                    right: ox + 20.5 * s,
                    bottom: oy + 20.5 * s,
                };
                self.stroke_round_rect(front, 2.0 * s, rgb, 1.0, sw);
                poly(&[
                    (5.5, 15.5),
                    (4.0, 15.5),
                    (4.0, 4.0),
                    (15.5, 4.0),
                    (15.5, 5.5),
                ]);
            }
            IconKind::Pin => {
                poly(&[
                    (9.0, 3.5),
                    (15.0, 3.5),
                    (14.5, 9.0),
                    (18.0, 13.5),
                    (6.0, 13.5),
                    (9.5, 9.0),
                    (9.0, 3.5),
                ]);
                line(12.0, 13.5, 12.0, 21.0);
            }
            IconKind::Screenshot => {
                poly(&[(3.0, 8.0), (3.0, 3.5), (8.0, 3.5)]);
                poly(&[(16.0, 3.5), (21.0, 3.5), (21.0, 8.0)]);
                poly(&[(21.0, 16.0), (21.0, 20.5), (16.0, 20.5)]);
                poly(&[(8.0, 20.5), (3.0, 20.5), (3.0, 16.0)]);
                let inner = D2D_RECT_F {
                    left: ox + 7.5 * s,
                    top: oy + 8.5 * s,
                    right: ox + 16.5 * s,
                    bottom: oy + 15.5 * s,
                };
                self.stroke_round_rect(inner, 1.4 * s, rgb, 1.0, sw * 0.9);
            }
            IconKind::History => {
                let (cx, cy) = p(12.0, 12.0);
                self.stroke_circle(cx, cy, 8.2 * s, rgb, 1.0, sw);
                poly(&[(12.0, 7.2), (12.0, 12.0), (15.8, 14.2)]);
            }
            IconKind::Settings => {
                let (cx, cy) = p(12.0, 12.0);
                self.stroke_circle(cx, cy, 3.2 * s, rgb, 1.0, sw);
                self.stroke_circle(cx, cy, 7.6 * s, rgb, 1.0, sw);
                for deg in (0..360).step_by(45) {
                    let rad = (deg as f32).to_radians();
                    line(
                        12.0 + 7.6 * rad.cos(),
                        12.0 + 7.6 * rad.sin(),
                        12.0 + 10.0 * rad.cos(),
                        12.0 + 10.0 * rad.sin(),
                    );
                }
            }
            IconKind::Speaker => {
                poly(&[
                    (3.0, 9.5),
                    (7.0, 9.5),
                    (11.5, 5.5),
                    (11.5, 18.5),
                    (7.0, 14.5),
                    (3.0, 14.5),
                    (3.0, 9.5),
                ]);
                poly(&[(15.5, 8.5), (17.2, 12.0), (15.5, 15.5)]);
                poly(&[(18.8, 6.2), (21.0, 12.0), (18.8, 17.8)]);
            }
            IconKind::Star | IconKind::StarFilled => {
                if kind == IconKind::StarFilled {
                    if s > 1e-4 {
                        if let Some(ref geo) = factories().star_geo {
                            let xf = Matrix3x2 {
                                M11: s,
                                M12: 0.0,
                                M21: 0.0,
                                M22: s,
                                M31: ox,
                                M32: oy,
                            };
                            unsafe {
                                let mut prev = Matrix3x2::identity();
                                self.rt.GetTransform(&mut prev);
                                self.rt.SetTransform(&xf);
                                self.set_color(rgb, 1.0);
                                self.rt.FillGeometry(geo, self.brush, None);
                                self.rt.SetTransform(&prev);
                            }
                        }
                    }
                } else {
                    poly(&STAR_UNIT_PTS);
                }
            }
            IconKind::Book => {
                let rect = D2D_RECT_F {
                    left: ox + 4.5 * s,
                    top: oy + 3.0 * s,
                    right: ox + 19.5 * s,
                    bottom: oy + 21.0 * s,
                };
                self.stroke_round_rect(rect, 2.0 * s, rgb, 1.0, sw);
                line(4.5, 17.0, 19.5, 17.0);
                line(8.5, 7.5, 15.5, 7.5);
                line(8.5, 11.5, 13.5, 11.5);
            }
            IconKind::Columns => {
                let rect = D2D_RECT_F {
                    left: ox + 3.5 * s,
                    top: oy + 4.0 * s,
                    right: ox + 20.5 * s,
                    bottom: oy + 20.0 * s,
                };
                self.stroke_round_rect(rect, 2.2 * s, rgb, 1.0, sw);
                line(12.0, 4.0, 12.0, 20.0);
            }
            IconKind::Wand => {
                line(4.0, 20.0, 14.5, 9.5);
                line(15.0, 3.0, 15.0, 6.0);
                line(19.0, 9.0, 21.5, 9.0);
                line(18.0, 5.2, 19.8, 3.4);
                line(18.0, 12.2, 19.8, 14.0);
                line(11.0, 5.2, 9.2, 3.4);
            }
            IconKind::Reload => {
                let (cx, cy) = p(12.0, 12.0);
                self.stroke_circle(cx, cy, 7.5 * s, rgb, 1.0, sw);
                poly(&[(18.5, 4.5), (19.0, 9.5), (14.0, 9.5)]);
            }
            IconKind::Exit => {
                poly(&[(13.0, 4.0), (4.5, 4.0), (4.5, 20.0), (13.0, 20.0)]);
                line(9.5, 12.0, 20.5, 12.0);
                poly(&[(16.5, 8.0), (20.5, 12.0), (16.5, 16.0)]);
            }
            IconKind::Model => {
                poly(&[
                    (12.0, 3.0),
                    (20.5, 7.8),
                    (20.5, 16.2),
                    (12.0, 21.0),
                    (3.5, 16.2),
                    (3.5, 7.8),
                    (12.0, 3.0),
                ]);
                poly(&[(3.5, 7.8), (12.0, 12.5), (20.5, 7.8)]);
                line(12.0, 12.5, 12.0, 21.0);
            }
            IconKind::Type => {
                poly(&[(4.0, 19.0), (9.5, 5.0), (15.0, 19.0)]);
                line(6.0, 14.2, 13.0, 14.2);
                poly(&[(16.5, 13.0), (20.5, 13.0), (20.5, 19.0), (16.5, 19.0), (16.5, 16.0), (20.5, 16.0)]);
            }
            IconKind::Keyboard => {
                let rect = D2D_RECT_F {
                    left: ox + 3.0 * s,
                    top: oy + 6.0 * s,
                    right: ox + 21.0 * s,
                    bottom: oy + 18.0 * s,
                };
                self.stroke_round_rect(rect, 2.0 * s, rgb, 1.0, sw);
                line(6.5, 10.0, 8.0, 10.0);
                line(11.2, 10.0, 12.8, 10.0);
                line(16.0, 10.0, 17.5, 10.0);
                line(7.5, 14.2, 16.5, 14.2);
            }
            IconKind::Info => {
                let (cx, cy) = p(12.0, 12.0);
                self.stroke_circle(cx, cy, 8.8 * s, rgb, 1.0, sw);
                line(12.0, 11.0, 12.0, 16.5);
                self.fill_circle(ox + 12.0 * s, oy + 7.8 * s, 1.1 * s, rgb, 1.0);
            }
            IconKind::Zap => {
                poly(&[
                    (13.5, 2.5),
                    (4.5, 13.5),
                    (11.5, 13.5),
                    (10.5, 21.5),
                    (19.5, 10.5),
                    (12.5, 10.5),
                    (13.5, 2.5),
                ]);
            }
            IconKind::Eye | IconKind::EyeOff => {
                if s > 1e-4 {
                    if let Some(ref geo) = factories().eye_geo {
                        let xf = Matrix3x2 {
                            M11: s,
                            M12: 0.0,
                            M21: 0.0,
                            M22: s,
                            M31: ox,
                            M32: oy,
                        };
                        unsafe {
                            let mut prev = Matrix3x2::identity();
                            self.rt.GetTransform(&mut prev);
                            self.rt.SetTransform(&xf);
                            self.set_color(rgb, 1.0);
                            self.rt.DrawGeometry(
                                geo,
                                self.brush,
                                sw / s,
                                factories().round_stroke.as_ref(),
                            );
                            self.rt.SetTransform(&prev);
                        }
                    }
                }
                let (cx, cy) = p(12.0, 12.0);
                self.stroke_circle(cx, cy, 3.0 * s, rgb, 1.0, sw);
                if kind == IconKind::EyeOff {
                    line(3.5, 3.5, 20.5, 20.5);
                }
            }
            IconKind::MoreHoriz => {
                let dot_r = (1.85 * s).max(1.25);
                for dx in [5.0, 12.0, 19.0] {
                    let (cx, cy) = p(dx, 12.0);
                    self.fill_circle(cx, cy, dot_r, rgb, 1.0);
                }
            }
            IconKind::Formula => {
                // Crisp centered mathematical Sigma (∑) with subtle top/bottom serifs
                poly(&[
                    (18.2, 6.7),
                    (18.2, 4.5),
                    (6.0, 4.5),
                    (12.8, 12.0),
                    (6.0, 19.5),
                    (18.2, 19.5),
                    (18.2, 17.3),
                ]);
            }
            IconKind::Brand => {}
        }
    }

    pub fn draw_toggle(&self, r: D2D_RECT_F, on: bool, pal: &Palette) {
        self.draw_toggle_progress(r, if on { 1.0 } else { 0.0 }, pal);
    }

    /// Smoothly animated Apple-style toggle switch (`progress` in `0.0..=1.0`).
    pub fn draw_toggle_progress(&self, r: D2D_RECT_F, progress: f32, pal: &Palette) {
        let t = progress.clamp(0.0, 1.0);
        let h = r.bottom - r.top;
        let rad = h * 0.5;
        let off_bg = if pal.dark { 0x39393D } else { 0xD1D1D6 };
        let bg = blend_rgb(off_bg, pal.accent, t);
        self.fill_round_rect(r, rad, bg, 1.0);
        if pal.dark && t < 0.99 {
            self.stroke_round_rect(r, rad, 0xFFFFFF, 0.08 * (1.0 - t), 1.0);
        }
        let knob_r = ((h * 0.5) - 2.2).max(3.0);
        let cx = (r.left + rad) + ((r.right - rad) - (r.left + rad)) * t;
        let cy = r.top + rad;
        // Subtle knob contact shadow
        self.fill_circle(cx, cy + 1.0, knob_r + 0.3, 0x000000, if pal.dark { 0.28 } else { 0.16 });
        self.fill_circle(cx, cy, knob_r, 0xFFFFFF, 1.0);
    }

    /// Draw an integrated Windows 11 caption button (`Minimize`, `Maximize`, `Restore`, `Close`)
    /// for our Unified single-row Titlebar.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_caption_button(
        &self,
        r: D2D_RECT_F,
        kind: CaptionBtnKind,
        hover_t: f32,
        pressed: bool,
        sc: f32,
        pal: &Palette,
    ) {
        let ht = hover_t.clamp(0.0, 1.0);
        let is_close = kind == CaptionBtnKind::Close;
        if ht > 0.01 || pressed {
            let (bg, alpha) = if is_close {
                if pressed {
                    (0xC42B1C, 0.92)
                } else {
                    (0xE81123, ht * 0.95)
                }
            } else if pressed {
                (pal.pressed, 1.0)
            } else if pal.dark {
                (0xFFFFFF, ht * 0.09)
            } else {
                (0x000000, ht * 0.055)
            };
            self.fill_round_rect(r, 6.0 * sc, bg, alpha);
        }
        let fg = if is_close && (ht > 0.35 || pressed) {
            0xFFFFFF
        } else if ht > 0.35 || pressed {
            pal.ink
        } else {
            pal.muted
        };
        let cx = (r.left + r.right) * 0.5;
        let cy = (r.top + r.bottom) * 0.5;
        let sw = (1.15 * sc).max(1.0);
        match kind {
            CaptionBtnKind::Minimize => {
                let half = 5.0 * sc;
                self.draw_line(cx - half, cy, cx + half, cy, fg, 1.0, sw);
            }
            CaptionBtnKind::Maximize => {
                let half = 4.6 * sc;
                self.stroke_round_rect(
                    D2D_RECT_F {
                        left: cx - half,
                        top: cy - half,
                        right: cx + half,
                        bottom: cy + half,
                    },
                    1.2 * sc,
                    fg,
                    1.0,
                    sw,
                );
            }
            CaptionBtnKind::Restore => {
                let half = 3.8 * sc;
                let off = 1.6 * sc;
                // Back square top-right L-frame
                self.draw_line(
                    cx - half + off,
                    cy - half - off,
                    cx + half + off,
                    cy - half - off,
                    fg,
                    0.85,
                    sw,
                );
                self.draw_line(
                    cx + half + off,
                    cy - half - off,
                    cx + half + off,
                    cy + half - off,
                    fg,
                    0.85,
                    sw,
                );
                // Front square
                self.stroke_round_rect(
                    D2D_RECT_F {
                        left: cx - half - off * 0.4,
                        top: cy - half + off * 0.4,
                        right: cx + half - off * 0.4,
                        bottom: cy + half + off * 0.4,
                    },
                    1.0 * sc,
                    fg,
                    1.0,
                    sw,
                );
            }
            CaptionBtnKind::Close => {
                let half = 4.5 * sc;
                self.draw_line(cx - half, cy - half, cx + half, cy + half, fg, 1.0, sw);
                self.draw_line(cx + half, cy - half, cx - half, cy + half, fg, 1.0, sw);
            }
        }
    }

    /// Render a compact tinted dictionary tag/capsule (POS badge, domain pill, or drill-down chip).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_tag_pill(
        &mut self,
        r: D2D_RECT_F,
        text: &str,
        bg_rgb: u32,
        border_rgb: Option<u32>,
        fg_rgb: u32,
        font_px: f32,
        bold: bool,
        radius: f32,
    ) {
        self.fill_round_rect(r, radius, bg_rgb, 1.0);
        if let Some(br) = border_rgb {
            self.stroke_round_rect(r, radius, br, 1.0, 1.0);
        }
        self.draw_text(
            text,
            r,
            font_px,
            if bold { 2 } else { 1 },
            1,
            fg_rgb,
            false,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_pill_button(
        &mut self,
        r: D2D_RECT_F,
        label: &str,
        icon: Option<IconKind>,
        style: BtnStyle,
        hovered: bool,
        pressed: bool,
        disabled: bool,
        dpi: u32,
        pal: &Palette,
    ) {
        self.draw_pill_button_fade(
            r,
            label,
            icon,
            style,
            if hovered { 1.0 } else { 0.0 },
            pressed,
            disabled,
            dpi,
            pal,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_pill_button_fade(
        &mut self,
        r: D2D_RECT_F,
        label: &str,
        icon: Option<IconKind>,
        style: BtnStyle,
        hover_t: f32,
        pressed: bool,
        disabled: bool,
        dpi: u32,
        pal: &Palette,
    ) {
        let sc = dpi as f32 / 96.0;
        let ht = if disabled { 0.0 } else { hover_t.clamp(0.0, 1.0) };
        let radius = match style {
            BtnStyle::Pill | BtnStyle::EnginePill => (r.bottom - r.top) * 0.5,
            BtnStyle::Borderless | BtnStyle::Ghost | BtnStyle::NavIdle => 7.5 * sc,
            _ => 8.5 * sc,
        };
        let fg = if disabled {
            pal.disabled_ink
        } else {
            match style {
                BtnStyle::Primary => pal.accent_ink,
                BtnStyle::SoftAccent | BtnStyle::EnginePill | BtnStyle::NavSelected => {
                    pal.accent_text
                }
                BtnStyle::Secondary | BtnStyle::Pill => pal.ink,
                BtnStyle::Borderless | BtnStyle::NavIdle => {
                    if pressed || ht > 0.2 {
                        blend_rgb(pal.muted, pal.ink, if pressed { 1.0 } else { ht })
                    } else {
                        pal.muted
                    }
                }
                BtnStyle::Ghost => {
                    if pressed || ht > 0.2 {
                        blend_rgb(pal.muted, pal.ink, if pressed { 1.0 } else { ht })
                    } else {
                        pal.muted
                    }
                }
            }
        };

        if disabled {
            if !matches!(style, BtnStyle::Ghost | BtnStyle::Borderless | BtnStyle::NavIdle) {
                self.fill_round_rect(r, radius, pal.disabled, 1.0);
                self.stroke_round_rect(
                    r,
                    radius,
                    if pal.dark { 0xFFFFFF } else { 0x000000 },
                    0.055,
                    1.0,
                );
            }
        } else {
            match style {
                BtnStyle::Primary => {
                    let base = if pressed {
                        pal.accent_press
                    } else {
                        blend_rgb(pal.accent, pal.accent_hover, ht)
                    };
                    // Soft luminous drop shadow
                    let sh = D2D_RECT_F {
                        left: r.left,
                        top: r.top + 2.0 * sc,
                        right: r.right,
                        bottom: r.bottom + 3.0 * sc,
                    };
                    self.fill_round_rect(sh, radius, pal.accent, if pal.dark { 0.26 } else { 0.22 });
                    // Subtle Apple vertical sheen gradient
                    let top_c = lighten_rgb(base, if pressed { 0.02 } else { 0.10 });
                    let bot_c = darken_rgb(base, if pressed { 0.08 } else { 0.05 });
                    self.fill_round_rect_vgrad(r, radius, top_c, bot_c, 1.0);
                    // Crisp inner top specular highlight
                    let rim = radius.min((r.right - r.left) * 0.35);
                    if r.right - r.left > rim * 2.0 + 4.0 {
                        self.draw_line(
                            r.left + rim,
                            r.top + 0.8,
                            r.right - rim,
                            r.top + 0.8,
                            0xFFFFFF,
                            if pressed { 0.10 } else { 0.26 },
                            1.0,
                        );
                    }
                }
                BtnStyle::SoftAccent => {
                    let bg = if pressed {
                        pal.pressed
                    } else {
                        blend_rgb(pal.accent_soft, pal.hover, ht * 0.55)
                    };
                    self.fill_round_rect(r, radius, bg, 1.0);
                    self.stroke_round_rect(
                        r,
                        radius,
                        pal.border_accent,
                        if pal.dark { 0.55 } else { 0.70 },
                        1.0,
                    );
                }
                BtnStyle::Secondary | BtnStyle::Pill => {
                    let rest_bg = if pal.dark { pal.subtle } else { pal.card };
                    let bg = if pressed {
                        pal.pressed
                    } else {
                        blend_rgb(rest_bg, pal.hover, ht)
                    };
                    if !pal.dark {
                        let sh = D2D_RECT_F {
                            left: r.left,
                            top: r.top + 1.0 * sc,
                            right: r.right,
                            bottom: r.bottom + 1.5 * sc,
                        };
                        self.fill_round_rect(sh, radius, 0x000000, 0.035);
                    }
                    self.fill_round_rect(r, radius, bg, 1.0);
                    self.stroke_round_rect(
                        r,
                        radius,
                        if pal.dark { 0xFFFFFF } else { 0x000000 },
                        if pal.dark { 0.10 } else { 0.09 },
                        1.0,
                    );
                }
                BtnStyle::EnginePill => {
                    let bg = if pressed {
                        pal.pressed
                    } else {
                        blend_rgb(pal.subtle, pal.hover, ht)
                    };
                    self.fill_round_rect(r, radius, bg, 1.0);
                    self.stroke_round_rect(
                        r,
                        radius,
                        if pal.dark { 0xFFFFFF } else { 0x000000 },
                        if pal.dark { 0.09 } else { 0.08 },
                        1.0,
                    );
                }
                BtnStyle::Borderless | BtnStyle::Ghost | BtnStyle::NavIdle => {
                    if pressed {
                        self.fill_round_rect(
                            r,
                            radius,
                            if pal.dark { 0xFFFFFF } else { 0x000000 },
                            if pal.dark { 0.12 } else { 0.085 },
                        );
                    } else if ht > 0.01 {
                        self.fill_round_rect(
                            r,
                            radius,
                            if pal.dark { 0xFFFFFF } else { 0x000000 },
                            ht * if pal.dark { 0.08 } else { 0.055 },
                        );
                    }
                }
                BtnStyle::NavSelected => {
                    self.fill_round_rect(r, radius, pal.accent_soft, 1.0);
                }
            }
        }

        let compact = (r.bottom - r.top) <= 26.5 * sc;
        let icon_sz = if compact { 12.5 * sc } else { 14.0 * sc };
        let pad_x = if compact { 8.0 * sc } else { 10.0 * sc };
        let gap_x = if compact { 4.5 * sc } else { 6.0 * sc };
        let font_sz = if compact { 11.5 * sc } else { 12.5 * sc };
        if label.is_empty() {
            if let Some(ic) = icon {
                let ir = D2D_RECT_F {
                    left: (r.left + r.right - icon_sz) * 0.5,
                    top: (r.top + r.bottom - icon_sz) * 0.5,
                    right: (r.left + r.right + icon_sz) * 0.5,
                    bottom: (r.top + r.bottom + icon_sz) * 0.5,
                };
                self.draw_icon(ic, ir, fg);
            }
            return;
        }
        let mut text_rect = r;
        if let Some(ic) = icon {
            let weight = if matches!(style, BtnStyle::Primary | BtnStyle::NavSelected | BtnStyle::EnginePill) {
                1
            } else {
                0
            };
            let is_nav = matches!(style, BtnStyle::NavSelected | BtnStyle::NavIdle);
            let ix = if is_nav {
                r.left + 12.0 * sc
            } else {
                let tw = self.measure_text_width(label, font_sz, weight);
                let group_w = icon_sz + gap_x + tw;
                ((r.left + r.right - group_w) * 0.5).max(r.left + pad_x * 0.55)
            };
            let iy = (r.top + r.bottom - icon_sz) * 0.5;
            self.draw_icon(
                ic,
                D2D_RECT_F {
                    left: ix,
                    top: iy,
                    right: ix + icon_sz,
                    bottom: iy + icon_sz,
                },
                fg,
            );
            text_rect.left = ix + icon_sz + gap_x;
            text_rect.right = if is_nav {
                (r.right - pad_x * 0.7).max(text_rect.left + 8.0)
            } else {
                (r.right - 3.0 * sc).max(text_rect.left + 8.0)
            };
            self.draw_text(label, text_rect, font_sz, weight, 0, fg, false);
        } else {
            let weight = if matches!(style, BtnStyle::Primary | BtnStyle::NavSelected) {
                1
            } else {
                0
            };
            self.draw_text(label, text_rect, font_sz, weight, 1, fg, false);
        }
    }

    /// Sleek Fluent thin rounded-pill overlay scrollbar (zero mismatched gutter in light or dark mode).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_fluent_scrollbar(
        &self,
        track: D2D_RECT_F,
        ratio_top: f32,
        ratio_size: f32,
        hovered: bool,
        dragging: bool,
        sc: f32,
        pal: &Palette,
    ) {
        let track_h = (track.bottom - track.top).max(1.0);
        let thumb_h = (track_h * ratio_size).clamp(24.0 * sc, track_h);
        let travel = (track_h - thumb_h).max(0.0);
        let top = track.top + travel * ratio_top.clamp(0.0, 1.0);
        let thick = if hovered || dragging {
            6.0 * sc
        } else {
            4.0 * sc
        };
        let cx = (track.left + track.right) * 0.5;
        let thumb = D2D_RECT_F {
            left: cx - thick * 0.5,
            top,
            right: cx + thick * 0.5,
            bottom: top + thumb_h,
        };
        let (rgb, alpha) = if dragging {
            (pal.accent, 0.85)
        } else if hovered {
            (pal.muted, if pal.dark { 0.72 } else { 0.62 })
        } else {
            (pal.muted, if pal.dark { 0.42 } else { 0.36 })
        };
        self.fill_round_rect(thumb, thick * 0.5, rgb, alpha);
    }

    /// Lightweight high-contrast Fluent capsule tooltip anchored below (or flipped above) `anchor`.
    pub fn draw_tooltip_pill(
        &self,
        anchor: D2D_RECT_F,
        bounds: D2D_RECT_F,
        text: &str,
        sc: f32,
        pal: &Palette,
    ) {
        if text.is_empty() {
            return;
        }
        let sc = sc.max(0.5);
        let r = compute_tooltip_rect(anchor, bounds, text, sc);
        let radius = 7.0 * sc;
        let shadow_alpha = if pal.dark { 0.42 } else { 0.14 };
        let sh = D2D_RECT_F {
            left: r.left,
            top: r.top + 2.5 * sc,
            right: r.right,
            bottom: r.bottom + 4.0 * sc,
        };
        self.fill_round_rect(sh, radius + 1.0 * sc, 0x000000, shadow_alpha);
        self.fill_round_rect(r, radius, pal.card, 1.0);
        self.stroke_round_rect(
            r,
            radius,
            if pal.dark { 0xFFFFFF } else { 0x000000 },
            if pal.dark { 0.12 } else { 0.08 },
            1.0,
        );
        self.draw_text_inner(text, r, 11.0 * sc, 0, 1, pal.ink, false);
    }
}

/// Compute the clamped screen-space rect of a lightweight Fluent capsule tooltip.
pub fn compute_tooltip_rect(
    anchor: D2D_RECT_F,
    bounds: D2D_RECT_F,
    text: &str,
    sc: f32,
) -> D2D_RECT_F {
    let sc = sc.max(0.5);
    let margin = 6.0 * sc;
    let gap = 6.0 * sc;
    let text_units: f32 = text
        .chars()
        .map(|ch| if ch.is_ascii() { 7.0 } else { 11.4 })
        .sum();
    let max_w = ((bounds.right - bounds.left) - margin * 2.0).max(24.0 * sc);
    let pill_w = ((text_units + 18.0) * sc).min(max_w);
    let pill_h = 24.0 * sc;

    let min_x = bounds.left + margin;
    let max_x = (bounds.right - margin - pill_w).max(min_x);
    let anchor_cx = (anchor.left + anchor.right) * 0.5;
    let left = (anchor_cx - pill_w * 0.5).clamp(min_x, max_x);

    let min_y = bounds.top + margin;
    let max_y = (bounds.bottom - margin - pill_h).max(min_y);
    let below_top = anchor.bottom + gap;
    let top = if below_top + pill_h <= bounds.bottom - margin {
        below_top.clamp(min_y, max_y)
    } else {
        (anchor.top - gap - pill_h).clamp(min_y, max_y)
    };

    D2D_RECT_F {
        left,
        top,
        right: left + pill_w,
        bottom: top + pill_h,
    }
}

/// Harmonious Fluent `(bg, border, fg)` colors for dictionary part-of-speech pills.
pub fn pos_badge_colors(pos: &str, dark: bool) -> (u32, u32, u32) {
    let low = pos.trim().to_ascii_lowercase();
    if low.starts_with('v') {
        if dark { (0x163129, 0x265947, 0x6EE7B7) } else { (0xECFDF5, 0xA7F3D0, 0x047857) }
    } else if low.starts_with("adj") || low == "a." {
        if dark { (0x2B2042, 0x4E3878, 0xC4B5FD) } else { (0xF5F3FF, 0xDDD6FE, 0x6D28D9) }
    } else if low.starts_with("adv") {
        if dark { (0x362814, 0x694C22, 0xFCD34D) } else { (0xFFFBEB, 0xFDE68A, 0xB45309) }
    } else if low.starts_with("phr") {
        if dark { (0x142E38, 0x235668, 0x67E8F9) } else { (0xECFEFF, 0xA5F3FC, 0x0E7490) }
    } else if dark {
        (0x1D2F4E, 0x2E4F86, 0x93C5FD)
    } else {
        (0xEFF6FF, 0xBFD7FA, 0x1D4ED8)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionBtnKind {
    Minimize,
    Maximize,
    Restore,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtnStyle {
    Primary,
    Secondary,
    SoftAccent,
    Pill,
    EnginePill,
    Borderless,
    Ghost,
    NavIdle,
    NavSelected,
}

#[derive(Debug, Clone, Copy)]
pub struct HitBox<Id: Copy> {
    pub id: Id,
    pub rect: D2D_RECT_F,
    pub enabled: bool,
}

impl<Id: Copy> HitBox<Id> {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        self.enabled
            && x >= self.rect.left
            && x <= self.rect.right
            && y >= self.rect.top
            && y <= self.rect.bottom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
        D2D_RECT_F {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn tooltip_pill_centers_below_and_clamps_horizontally() {
        let bounds = rect(0.0, 0.0, 420.0, 200.0);
        // Centered anchor near top
        let anchor = rect(180.0, 7.0, 220.0, 31.0);
        let r = compute_tooltip_rect(anchor, bounds, "复制译文 (Ctrl+C)", 1.0);
        assert!((r.bottom - r.top - 24.0).abs() < 0.01);
        assert!((r.top - 37.0).abs() < 0.01);
        assert!(((r.left + r.right) * 0.5 - 200.0).abs() < 0.01);
        assert!(r.right - r.left >= 120.0, "CJK + shortcut pill too narrow: {}", r.right - r.left);

        // Right-edge anchor clamps to bounds.right - 6*sc
        let right_anchor = rect(388.0, 7.0, 412.0, 31.0);
        let rr = compute_tooltip_rect(right_anchor, bounds, "关闭 (Esc)", 1.0);
        assert!(rr.right <= bounds.right - 6.0 + 0.01);
        assert!(rr.left >= bounds.left + 6.0 - 0.01);

        // Left-edge anchor clamps to bounds.left + 6*sc
        let left_anchor = rect(4.0, 7.0, 28.0, 31.0);
        let rl = compute_tooltip_rect(left_anchor, bounds, "切换目标语言", 1.0);
        assert!((rl.left - 6.0).abs() < 0.01);
    }

    #[test]
    fn tooltip_pill_flips_above_near_bottom_and_scales_with_dpi() {
        let sc = 1.5;
        let bounds = rect(0.0, 0.0, 420.0 * sc, 200.0 * sc);
        let bottom_anchor = rect(300.0 * sc, 169.0 * sc, 328.0 * sc, 193.0 * sc);
        let r = compute_tooltip_rect(bottom_anchor, bounds, "更多操作", sc);
        let expected_h = 24.0 * sc;
        assert!((r.bottom - r.top - expected_h).abs() < 0.01);
        // Must flip 6*sc above anchor
        assert!((r.bottom - (bottom_anchor.top - 6.0 * sc)).abs() < 0.01);
        assert!(r.top >= bounds.top + 6.0 * sc - 0.01);
        assert!(r.bottom <= bounds.bottom - 6.0 * sc + 0.01);
    }

    #[test]
    fn bucketed_backbuffer_avoids_realloc_during_incremental_height_glide() {
        let mut bw = 0;
        let mut bh = 0;
        let mut reallocs = 0;
        // Simulate 140px -> 360px smooth 60fps elongation in +3px increments
        for h in (140..=360).step_by(3) {
            let (nw, nh) = bucketed_backbuffer_size(436, h, bw, bh);
            if (nw, nh) != (bw, bh) {
                reallocs += 1;
                bw = nw;
                bh = nh;
            }
            assert!(bw >= 436 && bh >= h);
        }
        assert!(
            reallocs <= 2,
            "incremental height glide should trigger at most 2 bucket allocations, got {reallocs}"
        );
        // Oversized buffer (> 384px slack) shrinks cleanly to reclaim memory
        let (sw, sh) = bucketed_backbuffer_size(436, 120, 512, 896);
        assert_eq!((sw, sh), (512, 128));
    }

    #[test]
    fn small_str_text_width_key_is_copy_hashable_and_bounds_checked() {
        let k1 = TextWidthKey {
            text: SmallStr::<64>::try_from_str("复制译文 (Ctrl+C)").expect("fits 64B"),
            size_tenths: 130,
            weight: 1,
        };
        let k2 = TextWidthKey {
            text: SmallStr::<64>::try_from_str("复制译文 (Ctrl+C)").expect("fits 64B"),
            size_tenths: 130,
            weight: 1,
        };
        let k3 = TextWidthKey {
            text: SmallStr::<64>::try_from_str("复制译文 (Ctrl+C)").expect("fits 64B"),
            size_tenths: 140,
            weight: 1,
        };
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);

        // Exact 64-byte boundary succeeds; 65 bytes cleanly returns None (uncached fallback).
        let exact_64 = "a".repeat(64);
        let over_65 = "a".repeat(65);
        assert!(SmallStr::<64>::try_from_str(&exact_64).is_some());
        assert!(SmallStr::<64>::try_from_str(&over_65).is_none());

        // Copy key round-trips cleanly in HashMap with zero heap String fields.
        let mut map: HashMap<TextWidthKey, f32> = HashMap::new();
        map.insert(k1, 92.5);
        assert_eq!(map.get(&k2).copied(), Some(92.5));
        assert_eq!(map.get(&k3).copied(), None);
    }

    #[test]
    fn normalize_dirty_rect_clamps_expands_and_rejects_empty_bounds() {
        let bar = RECT {
            left: 10,
            top: 62,
            right: 590,
            bottom: 65,
        };
        assert_eq!(
            normalize_dirty_rect(bar, 600, 440, 2),
            Some(RECT {
                left: 8,
                top: 60,
                right: 592,
                bottom: 67,
            })
        );

        let edge = RECT {
            left: 0,
            top: 0,
            right: 600,
            bottom: 3,
        };
        assert_eq!(
            normalize_dirty_rect(edge, 600, 440, 2),
            Some(RECT {
                left: 0,
                top: 0,
                right: 600,
                bottom: 5,
            })
        );

        assert_eq!(
            normalize_dirty_rect(
                RECT {
                    left: 50,
                    top: 50,
                    right: 50,
                    bottom: 80
                },
                600,
                440,
                2
            ),
            None
        );
        assert_eq!(
            normalize_dirty_rect(
                RECT {
                    left: 700,
                    top: 10,
                    right: 750,
                    bottom: 40
                },
                600,
                440,
                2
            ),
            None
        );
        assert_eq!(normalize_dirty_rect(bar, 0, 440, 2), None);
    }

    #[test]
    fn d2d_surface_paint_hdc_clipped_preserves_outside_pixels_and_updates_dirty_strip() {
        use windows::core::w;
        use windows::Win32::Graphics::Gdi::{GetPixel, ReleaseDC};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
        };

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                200,
                100,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create hidden d2d host")
        };
        let mut surface = D2dSurface::new(hwnd);
        let screen_dc = unsafe { GetDC(HWND::default()) };
        let mut dst = D2dDibBackbuffer::new();
        assert!(dst.ensure(screen_dc, 200, 100));

        // 1. First paint fills the entire surface with dark blue (0x102030)
        surface.paint_hdc_clipped(dst.dc(), None, |c| {
            assert!(c.clip_rect().is_none());
            c.clear(0x102030);
        });
        let p_outside_before = unsafe { GetPixel(dst.dc(), 10, 10) };
        let p_inside_before = unsafe { GetPixel(dst.dc(), 50, 50) };
        assert_eq!(p_outside_before.0, 0x0030_2010);
        assert_eq!(p_inside_before.0, 0x0030_2010);

        // 2. Clipped paint clears to bright red (0xE02010) inside dirty strip [40..80, 45..55]
        let dirty = RECT {
            left: 40,
            top: 45,
            right: 80,
            bottom: 55,
        };
        let mut saw_clip = false;
        surface.paint_hdc_clipped(dst.dc(), Some(dirty), |c| {
            saw_clip = c.clip_rect().is_some();
            c.clear(0xE02010);
        });
        assert!(saw_clip, "subsequent partial paint must activate D2D clip rect");

        let p_outside_after = unsafe { GetPixel(dst.dc(), 10, 10) };
        let p_inside_after = unsafe { GetPixel(dst.dc(), 50, 50) };
        assert_eq!(
            p_outside_after.0, 0x0030_2010,
            "pixels outside dirty rect must stay completely untouched"
        );
        assert_eq!(
            p_inside_after.0, 0x0010_20E0,
            "pixels inside dirty rect must update to new color"
        );

        unsafe {
            let _ = ReleaseDC(HWND::default(), screen_dc);
            let _ = DestroyWindow(hwnd);
        }
    }
}
