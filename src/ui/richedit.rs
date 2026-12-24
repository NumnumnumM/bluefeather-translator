//! Seamless Win32 RichEdit 4.1 (`MSFTEDIT.DLL`) wrapper embedded inside Direct2D
//! rounded cards: full Chinese IME, undo/redo, rich inline bold/italic/underline spans,
//! O(1) incremental streaming append, and precise height measurement.

use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};
use crate::platform::theme::{apply_dark_control_theme, rgb_to_colorref, window_dpi};
use crate::ui::palette::blend_rgb;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{InvalidateRect, ScreenToClient};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
use windows::Win32::UI::Controls::RichEdit::{
    CFE_AUTOBACKCOLOR, CFE_BOLD, CFE_ITALIC, CFE_STRIKEOUT, CFE_UNDERLINE, CFM_BACKCOLOR,
    CFM_BOLD, CFM_COLOR, CFM_FACE, CFM_ITALIC, CFM_OFFSET, CFM_SIZE, CFM_STRIKEOUT, CFM_UNDERLINE,
    CHARFORMAT2W, CHARRANGE, EM_EXGETSEL, EM_EXSETSEL, EM_GETSCROLLPOS, EM_GETTEXTEX,
    EM_GETTEXTLENGTHEX, EM_REQUESTRESIZE, EM_SETBKGNDCOLOR, EM_SETCHARFORMAT, EM_SETEVENTMASK,
    EM_SETPARAFORMAT, EM_SETSCROLLPOS, EM_SETTEXTEX, ENM_CHANGE, ENM_REQUESTRESIZE,
    EN_REQUESTRESIZE, GETTEXTEX, GETTEXTLENGTHEX, GTL_DEFAULT, GTL_NUMCHARS, PARAFORMAT2,
    PFM_LINESPACING, PFM_SPACEAFTER, REQRESIZE, SCF_ALL, SCF_SELECTION, SETTEXTEX, ST_DEFAULT,
};
use windows::Win32::UI::Controls::{
    EM_GETLINECOUNT, EM_LINESCROLL, EM_POSFROMCHAR, EM_REPLACESEL, EM_SCROLL, EM_SCROLLCARET,
    EM_SETMODIFY, EM_SETREADONLY, EM_SETSEL, NMHDR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, GetClientRect, GetParent, GetWindowLongPtrW, GetWindowRect,
    MoveWindow, SendMessageW, SetWindowLongPtrW, SetWindowPos, ShowWindow, ES_AUTOVSCROLL,
    ES_MULTILINE, ES_READONLY, ES_WANTRETURN, GWLP_WNDPROC, GWL_STYLE, HMENU, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOREDRAW, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CHAR, WM_CLEAR, WM_CUT, WM_DPICHANGED, WM_ERASEBKGND,
    WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCDESTROY, WM_PASTE, WM_SETFONT, WM_SETREDRAW, WM_SETTEXT, WM_SIZE,
    WM_TIMER, WM_UNDO, WM_VSCROLL, WNDPROC, WS_CHILD, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

static MSFTEDIT: OnceLock<()> = OnceLock::new();

#[derive(Debug, Clone, Copy)]
pub struct ScrollState {
    pub ratio_top: f32,
    pub ratio_size: f32,
    pub max_scroll: i32,
}

#[derive(Clone)]
struct SubclassEntry {
    orig_proc: isize,
    font_pt: i32,
    spacing_px: i32,
    scroll_dirty: Rc<Cell<bool>>,
}

thread_local! {
    static RICH_SUBCLASSES: RefCell<HashMap<isize, SubclassEntry>> = RefCell::new(HashMap::new());
    static MEASURE_REQ_TARGET: Cell<isize> = const { Cell::new(0) };
    static MEASURE_REQ_HEIGHT: Cell<Option<i32>> = const { Cell::new(None) };
    static FORWARDING_WHEEL: Cell<bool> = const { Cell::new(false) };
}

struct WheelForwardGuard;

impl WheelForwardGuard {
    fn enter() -> Self {
        FORWARDING_WHEEL.with(|c| c.set(true));
        Self
    }
}

impl Drop for WheelForwardGuard {
    fn drop(&mut self) {
        FORWARDING_WHEEL.with(|c| c.set(false));
    }
}

/// Scale logical paragraph/line spacing pixels by the window's effective DPI factor.
pub(crate) fn scaled_spacing_px(spacing_px: i32, dpi: u32) -> i32 {
    let scale = (dpi.max(72) as f32) / 96.0;
    ((spacing_px as f32) * scale).round() as i32
}

/// Scale wheel scroll step (`54 logical px` per `120` wheel notch) by the window's DPI factor.
pub(crate) fn compute_wheel_step_px(delta: i32, dpi: u32) -> i32 {
    let scale = (dpi.max(72) as f32) / 96.0;
    ((delta as f32) * 54.0 * scale / 120.0).round() as i32
}

fn build_utf16_map(text: &str) -> Vec<i32> {
    let mut utf16_map: Vec<i32> = Vec::with_capacity(text.chars().count() + 1);
    let mut u16_pos = 0i32;
    for ch in text.chars() {
        utf16_map.push(u16_pos);
        u16_pos += ch.len_utf16() as i32;
    }
    utf16_map.push(u16_pos);
    utf16_map
}

/// Capture synchronous `WM_NOTIFY` / `EN_REQUESTRESIZE` height reported by `MSFTEDIT.DLL`
/// without borrowing any parent `RefCell` (100% re-entrancy-safe).
pub fn handle_request_resize_notify(lparam: LPARAM) -> bool {
    if lparam.0 == 0 {
        return false;
    }
    let hdr = unsafe { *(lparam.0 as *const NMHDR) };
    if hdr.code != EN_REQUESTRESIZE {
        return false;
    }
    let target = MEASURE_REQ_TARGET.with(Cell::get);
    if target != 0 && hdr.hwndFrom.0 as isize == target {
        let req = unsafe { *(lparam.0 as *const REQRESIZE) };
        let h = (req.rc.bottom - req.rc.top).max(1);
        MEASURE_REQ_HEIGHT.with(|c| c.set(Some(h)));
    }
    true
}

fn query_scroll_metrics(hwnd: HWND, font_pt: i32, spacing_px: i32) -> Option<ScrollState> {
    unsafe {
        let mut rc = RECT::default();
        if GetClientRect(hwnd, &mut rc).is_err() {
            return None;
        }
        let client_h = (rc.bottom - rc.top).max(1);
        let gtl = GETTEXTLENGTHEX {
            flags: GTL_NUMCHARS | GTL_DEFAULT,
            codepage: 1200,
        };
        let len = SendMessageW(
            hwnd,
            EM_GETTEXTLENGTHEX,
            WPARAM(&gtl as *const GETTEXTLENGTHEX as usize),
            LPARAM(0),
        )
        .0 as isize;
        if len <= 0 {
            return None;
        }
        let mut cur_pt = POINT::default();
        SendMessageW(
            hwnd,
            EM_GETSCROLLPOS,
            WPARAM(0),
            LPARAM(&mut cur_pt as *mut POINT as isize),
        );
        let mut p0 = POINT::default();
        let mut p1 = POINT::default();
        SendMessageW(
            hwnd,
            EM_POSFROMCHAR,
            WPARAM(&mut p0 as *mut POINT as usize),
            LPARAM(0),
        );
        SendMessageW(
            hwnd,
            EM_POSFROMCHAR,
            WPARAM(&mut p1 as *mut POINT as usize),
            LPARAM(len),
        );
        let dpi_u = window_dpi(hwnd).max(72);
        let dpi = dpi_u as f32;
        let spacing_scaled = scaled_spacing_px(spacing_px, dpi_u);
        let line_h =
            ((font_pt.clamp(6, 36) as f32 * dpi / 72.0) * 1.45).ceil() as i32 + spacing_scaled + 4;
        let line_count = SendMessageW(hwnd, EM_GETLINECOUNT, WPARAM(0), LPARAM(0)).0 as i32;
        let pos_span = if p1.y >= p0.y {
            p1.y - p0.y + line_h
        } else {
            line_count.max(1) * line_h
        };
        let min_line_h = ((font_pt.clamp(6, 36) as f32 * dpi / 72.0) * 1.20).ceil() as i32;
        let line_est = line_count.max(1) * min_line_h;
        let total_h = pos_span.max(line_est).max(client_h);
        let max_scroll = (total_h - client_h).max(0);
        if max_scroll <= 4 {
            return None;
        }
        let ratio_size = (client_h as f32 / total_h as f32).clamp(0.14, 0.92);
        let ratio_top = (cur_pt.y as f32 / max_scroll as f32).clamp(0.0, 1.0);
        Some(ScrollState {
            ratio_top,
            ratio_size,
            max_scroll,
        })
    }
}

unsafe extern "system" fn richedit_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let entry = RICH_SUBCLASSES.with(|m| {
        m.try_borrow()
            .ok()
            .and_then(|b| b.get(&(hwnd.0 as isize)).cloned())
    });
    let Some(info) = entry else {
        return LRESULT(0);
    };
    let orig: WNDPROC = Some(std::mem::transmute::<isize, unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>(info.orig_proc));

    match msg {
        WM_NCDESTROY => {
            info.scroll_dirty.set(true);
            RICH_SUBCLASSES.with(|m| {
                if let Ok(mut b) = m.try_borrow_mut() {
                    b.remove(&(hwnd.0 as isize));
                }
            });
            return CallWindowProcW(orig, hwnd, msg, wparam, lparam);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            if let Some(st) = query_scroll_metrics(hwnd, info.font_pt, info.spacing_px) {
                let mut pt = POINT::default();
                SendMessageW(
                    hwnd,
                    EM_GETSCROLLPOS,
                    WPARAM(0),
                    LPARAM(&mut pt as *mut POINT as isize),
                );
                let step = compute_wheel_step_px(delta, window_dpi(hwnd));
                pt.y = (pt.y - step).clamp(0, st.max_scroll);
                SendMessageW(
                    hwnd,
                    EM_SETSCROLLPOS,
                    WPARAM(0),
                    LPARAM(&pt as *const POINT as isize),
                );
                info.scroll_dirty.set(true);
                if let Ok(parent) = GetParent(hwnd) {
                    if !parent.0.is_null() {
                        let _ = InvalidateRect(parent, None, false);
                    }
                }
                return LRESULT(0);
            }
            if !FORWARDING_WHEEL.with(Cell::get) {
                if let Ok(parent) = GetParent(hwnd) {
                    if !parent.0.is_null() {
                        let _guard = WheelForwardGuard::enter();
                        return SendMessageW(parent, msg, wparam, lparam);
                    }
                }
            }
            return CallWindowProcW(orig, hwnd, msg, wparam, lparam);
        }
        WM_ERASEBKGND => {
            // MSFTEDIT.DLL paints 100% of its update region with EM_SETBKGNDCOLOR inside
            // its offscreen-buffered WM_PAINT; skipping the GDI erase pass eliminates
            // white/background flashes when the control elongates during streaming.
            return LRESULT(1);
        }
        WM_KEYUP | WM_LBUTTONUP | WM_VSCROLL => {
            info.scroll_dirty.set(true);
            let res = CallWindowProcW(orig, hwnd, msg, wparam, lparam);
            info.scroll_dirty.set(true);
            if let Ok(parent) = GetParent(hwnd) {
                if !parent.0.is_null() {
                    let _ = InvalidateRect(parent, None, false);
                }
            }
            return res;
        }
        WM_SIZE
        | WM_DPICHANGED
        | WM_KEYDOWN
        | WM_CHAR
        | WM_PASTE
        | WM_CUT
        | WM_CLEAR
        | WM_UNDO
        | WM_SETTEXT
        | WM_SETFONT
        | WM_IME_COMPOSITION
        | WM_IME_ENDCOMPOSITION
        | EM_SETSCROLLPOS
        | EM_SETTEXTEX
        | EM_REPLACESEL
        | EM_SETPARAFORMAT
        | EM_LINESCROLL
        | EM_SCROLL
        | EM_SCROLLCARET => {
            info.scroll_dirty.set(true);
            let res = CallWindowProcW(orig, hwnd, msg, wparam, lparam);
            info.scroll_dirty.set(true);
            return res;
        }
        WM_MOUSEMOVE | WM_TIMER if GetCapture() == hwnd => {
            info.scroll_dirty.set(true);
            let res = CallWindowProcW(orig, hwnd, msg, wparam, lparam);
            info.scroll_dirty.set(true);
            return res;
        }
        _ => {}
    }
    CallWindowProcW(orig, hwnd, msg, wparam, lparam)
}

pub fn ensure_richedit_loaded() {
    MSFTEDIT.get_or_init(|| unsafe {
        let _ = LoadLibraryW(w!("msftedit.dll"));
    });
}

/// Duration (seconds) over which newly revealed streaming characters glide from
/// background color into full crisp ink via cubic ease-out.
const INK_FADE_DURATION_SECS: f32 = 0.24;

/// Maximum total stagger window (seconds) across trailing micro-cohorts during
/// instant or completion reveals so full paragraphs still settle swiftly.
const MAX_STAGGER_SECS: f32 = 0.16;

/// Adaptive 60 FPS character pacer that smooths bursty LLM SSE token streams into
/// a steady, fluid reading ribbon without lagging behind fast cloud engines.
#[derive(Debug, Default, Clone)]
pub struct StreamRevealer {
    target: RichText,
    target_chars: usize,
    displayed_chars: usize,
    budget: f32,
    active: bool,
}

impl StreamRevealer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.target = RichText::default();
        self.target_chars = 0;
        self.displayed_chars = 0;
        self.budget = 0.0;
        self.active = false;
    }

    /// Feed the latest cumulative partial `RichText` snapshot from a streaming engine.
    pub fn push_partial(&mut self, incoming: &RichText) {
        let normalized = normalize_newlines(&incoming.text);
        let (common, next_target_chars) =
            if !self.target.text.is_empty() && normalized.starts_with(&self.target.text) {
                let delta = normalized[self.target.text.len()..].chars().count();
                (self.target_chars, self.target_chars + delta)
            } else {
                (
                    common_prefix_chars(&self.target.text, &normalized),
                    normalized.chars().count(),
                )
            };
        if common < self.displayed_chars {
            self.displayed_chars = common;
        }
        self.target_chars = next_target_chars;
        self.target = RichText {
            text: normalized,
            spans: incoming.spans.clone(),
        };
        if !self.active && self.target_chars > 0 {
            // Seed immediate first-frame glide so there is zero perceived latency
            self.budget = self.budget.max(1.0);
        }
        self.active = true;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn has_pending(&self) -> bool {
        self.active && self.displayed_chars < self.target_chars
    }

    /// Advance the reveal frontier by `dt_secs` and return the next sliced `RichText`
    /// snapshot if at least one new character is ready to glide into view.
    pub fn advance(&mut self, dt_secs: f32) -> Option<RichText> {
        if !self.active || self.displayed_chars >= self.target_chars {
            return None;
        }
        let backlog = (self.target_chars - self.displayed_chars) as f32;
        let dt = dt_secs.clamp(0.004, 0.05);
        // Smooth adaptive curve: gentle 34-55 chars/sec for small bursts,
        // smoothly scaling up to 360 chars/sec so fast cloud engines never lag behind.
        let rate = (34.0 + backlog * 5.8).min(360.0);
        self.budget = (self.budget + rate * dt).min(backlog);
        let step = self.budget.floor() as usize;
        if step == 0 {
            return None;
        }
        self.budget -= step as f32;
        self.displayed_chars = (self.displayed_chars + step).min(self.target_chars);
        Some(slice_rich_text(&self.target, self.displayed_chars))
    }

    /// Mark streaming finished and advance cursor to full final content.
    pub fn finish(&mut self, final_content: &RichText) {
        let normalized = normalize_newlines(&final_content.text);
        self.target_chars = normalized.chars().count();
        self.displayed_chars = self.target_chars;
        self.target = RichText {
            text: normalized,
            spans: final_content.spans.clone(),
        };
        self.budget = 0.0;
        self.active = false;
    }
}

fn normalize_newlines(s: &str) -> String {
    if !s.contains('\r') {
        s.to_string()
    } else {
        s.replace("\r\n", "\n").replace('\r', "\n")
    }
}

/// Count the longest matching prefix in Unicode scalar values.
pub fn common_prefix_chars(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

/// Count the longest matching prefix in both Unicode scalar values and UTF-8 bytes.
fn common_prefix_chars_and_bytes(a: &str, b: &str) -> (usize, usize) {
    let mut chars = 0usize;
    let mut bytes = 0usize;
    for (ca, cb) in a.chars().zip(b.chars()) {
        if ca != cb {
            break;
        }
        chars += 1;
        bytes += ca.len_utf8();
    }
    (chars, bytes)
}

/// Slice a `RichText` to its first `max_chars` Unicode scalars, trimming spans cleanly.
pub fn slice_rich_text(rt: &RichText, max_chars: usize) -> RichText {
    if max_chars == 0 {
        return RichText::default();
    }
    let byte_end = rt
        .text
        .char_indices()
        .nth(max_chars)
        .map(|(i, _)| i)
        .unwrap_or(rt.text.len());
    let text = rt.text[..byte_end].to_string();
    let spans = if rt.spans.is_empty() {
        Vec::new()
    } else {
        rt.spans
            .iter()
            .filter_map(|sp| {
                if sp.start >= max_chars {
                    return None;
                }
                let end = sp.end.min(max_chars);
                if end > sp.start {
                    Some(StyleSpan {
                        start: sp.start,
                        end,
                        styles: sp.styles,
                    })
                } else {
                    None
                }
            })
            .collect()
    };
    RichText { text, spans }
}

/// Largest character prefix `<= common_chars` where formatting spans are unchanged
/// between `old_spans` and `new_spans`.
fn valid_span_prefix_chars(
    common_chars: usize,
    old_spans: &[StyleSpan],
    new_spans: &[StyleSpan],
) -> usize {
    if old_spans.is_empty() && new_spans.is_empty() {
        return common_chars;
    }
    let mut limit = common_chars;
    let mut oi = 0usize;
    let mut ni = 0usize;
    while oi < old_spans.len() || ni < new_spans.len() {
        let o = old_spans.get(oi).filter(|s| s.start < limit);
        let n = new_spans.get(ni).filter(|s| s.start < limit);
        match (o, n) {
            (None, None) => break,
            (Some(a), Some(b))
                if a.start == b.start && a.end == b.end && a.styles == b.styles =>
            {
                oi += 1;
                ni += 1;
            }
            (Some(a), Some(b)) => {
                limit = limit.min(a.start.min(b.start));
                break;
            }
            (Some(a), None) => {
                limit = limit.min(a.start);
                break;
            }
            (None, Some(b)) => {
                limit = limit.min(b.start);
                break;
            }
        }
    }
    limit
}

/// Cubic ease-out progress curve `[0.0, 1.0]` for smooth liquid-ink character reveal.
pub fn compute_fade_progress(elapsed_secs: f32, duration_secs: f32) -> f32 {
    if elapsed_secs <= 0.0 || duration_secs <= 0.0 {
        return 0.0;
    }
    let t = (elapsed_secs / duration_secs).clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

#[derive(Clone, Copy)]
struct FadeCohort {
    utf16_start: i32,
    utf16_end: i32,
    target_rgb: u32,
    started_at: Instant,
    duration_secs: f32,
    last_rgb: u32,
}

pub struct RichEditBox {
    pub hwnd: HWND,
    pub read_only: bool,
    last_plain: String,
    last_utf16_map: Vec<i32>,
    last_spans: Vec<StyleSpan>,
    has_spans: bool,
    fade_cohorts: Vec<FadeCohort>,
    has_unfinished_fade: bool,
    bg_rgb: u32,
    fg_rgb: u32,
    accent_rgb: u32,
    muted_rgb: u32,
    code_rgb: u32,
    has_custom_semantic_colors: bool,
    semantic_dirty: bool,
    compact_spacing: bool,
    font_family: String,
    font_pt: i32,
    spacing_px: i32,
    scroll_dirty: Rc<Cell<bool>>,
    cached_scroll: Cell<Option<ScrollState>>,
    scroll_cache_enabled: bool,
    #[cfg(test)]
    test_clock_advance: Duration,
    #[cfg(test)]
    scroll_query_count: Cell<usize>,
}

fn default_semantic_colors(bg_rgb: u32) -> (u32, u32, u32) {
    let is_dark = ((bg_rgb >> 16) & 0xFF) < 128;
    let code = crate::ui::palette::Palette::for_dark(is_dark).code_accent();
    if is_dark {
        (0x93C5FD, 0x94A3B8, code)
    } else {
        (0x1D4ED8, 0x64748B, code)
    }
}

#[derive(Clone, Copy)]
struct SpanThemeColors {
    code_bg: u32,
    code_block_fg: u32,
    code_block_bg: u32,
    diff_add_fg: u32,
    diff_add_bg: u32,
    diff_del_fg: u32,
    diff_del_bg: u32,
    math_fg: u32,
}

fn span_theme_colors(bg_rgb: u32) -> SpanThemeColors {
    let is_dark = ((bg_rgb >> 16) & 0xFF) < 128;
    if is_dark {
        SpanThemeColors {
            code_bg: blend_rgb(bg_rgb, 0x94A3B8, 0.16),
            code_block_fg: 0xE2E8F0,
            code_block_bg: blend_rgb(bg_rgb, 0x64748B, 0.14),
            diff_add_fg: 0x6EE7B7,
            diff_add_bg: 0x153B2B,
            diff_del_fg: 0xFDA4AF,
            diff_del_bg: 0x441B22,
            math_fg: 0xDCEBFF,
        }
    } else {
        SpanThemeColors {
            code_bg: 0xEEF2F7,
            code_block_fg: 0x1E293B,
            code_block_bg: 0xF1F5F9,
            diff_add_fg: 0x116329,
            diff_add_bg: 0xDAFBE1,
            diff_del_fg: 0xB91C1C,
            diff_del_bg: 0xFFE4E6,
            math_fg: 0x1E3A5F,
        }
    }
}

fn set_cf_face(cf: &mut CHARFORMAT2W, face: &str) {
    cf.Base.szFaceName.fill(0);
    let max_len = cf.Base.szFaceName.len().saturating_sub(1);
    for (dst, u) in cf.Base.szFaceName[..max_len]
        .iter_mut()
        .zip(face.encode_utf16())
    {
        *dst = u;
    }
}

impl RichEditBox {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        parent: HWND,
        control_id: usize,
        read_only: bool,
        bg_rgb: u32,
        fg_rgb: u32,
        font_family: &str,
        font_pt: i32,
        spacing_px: i32,
    ) -> Result<Self, String> {
        Self::create_with_scrollbar(
            parent,
            control_id,
            read_only,
            bg_rgb,
            fg_rgb,
            font_family,
            font_pt,
            spacing_px,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_with_scrollbar(
        parent: HWND,
        control_id: usize,
        read_only: bool,
        bg_rgb: u32,
        fg_rgb: u32,
        font_family: &str,
        font_pt: i32,
        spacing_px: i32,
        native_vscroll: bool,
    ) -> Result<Self, String> {
        ensure_richedit_loaded();
        let mut style = WS_CHILD.0
            | WS_VISIBLE.0
            | (ES_MULTILINE as u32)
            | (ES_AUTOVSCROLL as u32)
            | (ES_WANTRETURN as u32);
        if native_vscroll {
            style |= WS_VSCROLL.0;
        }
        if read_only {
            style |= ES_READONLY as u32;
        } else {
            style |= WS_TABSTOP.0;
        }
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("RICHEDIT50W"),
                w!(""),
                WINDOW_STYLE(style),
                0,
                0,
                100,
                100,
                parent,
                HMENU(control_id as _),
                hinst,
                None,
            )
            .map_err(|_| "无法创建文本编辑控件。".to_string())?
        };
        let scroll_dirty = Rc::new(Cell::new(true));
        let mut scroll_cache_enabled = false;
        unsafe {
            SendMessageW(
                hwnd,
                EM_SETEVENTMASK,
                WPARAM(0),
                LPARAM((ENM_CHANGE | ENM_REQUESTRESIZE) as isize),
            );
            if read_only {
                SendMessageW(hwnd, EM_SETREADONLY, WPARAM(1), LPARAM(0));
            }
            if !native_vscroll {
                let prev = SetWindowLongPtrW(
                    hwnd,
                    GWLP_WNDPROC,
                    richedit_subclass_proc as *const () as isize,
                );
                if prev != 0 {
                    scroll_cache_enabled = true;
                    RICH_SUBCLASSES.with(|m| {
                        if let Ok(mut map) = m.try_borrow_mut() {
                            map.insert(
                                hwnd.0 as isize,
                                SubclassEntry {
                                    orig_proc: prev,
                                    font_pt,
                                    spacing_px,
                                    scroll_dirty: Rc::clone(&scroll_dirty),
                                },
                            );
                        }
                    });
                }
            }
        }
        let (accent_rgb, muted_rgb, code_rgb) = default_semantic_colors(bg_rgb);
        let bx = Self {
            hwnd,
            read_only,
            last_plain: String::new(),
            last_utf16_map: vec![0],
            last_spans: Vec::new(),
            has_spans: false,
            fade_cohorts: Vec::new(),
            has_unfinished_fade: false,
            bg_rgb,
            fg_rgb,
            accent_rgb,
            muted_rgb,
            code_rgb,
            has_custom_semantic_colors: false,
            semantic_dirty: false,
            compact_spacing: false,
            font_family: if font_family.is_empty() {
                "Microsoft YaHei UI".into()
            } else {
                font_family.into()
            },
            font_pt,
            spacing_px,
            scroll_dirty,
            cached_scroll: Cell::new(None),
            scroll_cache_enabled,
            #[cfg(test)]
            test_clock_advance: Duration::ZERO,
            #[cfg(test)]
            scroll_query_count: Cell::new(0),
        };
        bx.apply_style();
        Ok(bx)
    }

    #[inline]
    fn now(&self) -> Instant {
        #[cfg(test)]
        {
            Instant::now() + self.test_clock_advance
        }
        #[cfg(not(test))]
        {
            Instant::now()
        }
    }

    #[cfg(test)]
    pub(crate) fn advance_test_clock(&mut self, delta: Duration) {
        self.test_clock_advance += delta;
    }

    /// Mark cached scroll metrics dirty so the next [`Self::scroll_state`] queries Win32.
    #[inline]
    pub fn invalidate_scroll_cache(&self) {
        self.scroll_dirty.set(true);
    }

    pub fn scroll_state(&self) -> Option<ScrollState> {
        if self.scroll_cache_enabled && !self.scroll_dirty.get() {
            return self.cached_scroll.get();
        }
        #[cfg(test)]
        self.scroll_query_count
            .set(self.scroll_query_count.get().saturating_add(1));
        let st = query_scroll_metrics(self.hwnd, self.font_pt, self.spacing_px);
        if self.scroll_cache_enabled {
            self.cached_scroll.set(st);
            self.scroll_dirty.set(false);
        }
        st
    }

    pub fn scroll_to_top(&self) {
        let pt = POINT { x: 0, y: 0 };
        unsafe {
            SendMessageW(
                self.hwnd,
                EM_SETSCROLLPOS,
                WPARAM(0),
                LPARAM(&pt as *const POINT as isize),
            );
        }
        self.invalidate_scroll_cache();
    }

    /// Measure the exact pixel height required to display 100% of the RichEdit's formatted
    /// content wrapped to `width_px` using `MSFTEDIT.DLL`'s native `EM_REQUESTRESIZE` layout
    /// engine (with `EM_POSFROMCHAR` cross-check fallback).
    pub fn measure_content_height(&self, width_px: i32) -> Option<i32> {
        let target_w = width_px.max(48);
        unsafe {
            let gtl = GETTEXTLENGTHEX {
                flags: GTL_NUMCHARS | GTL_DEFAULT,
                codepage: 1200,
            };
            let len = SendMessageW(
                self.hwnd,
                EM_GETTEXTLENGTHEX,
                WPARAM(&gtl as *const GETTEXTLENGTHEX as usize),
                LPARAM(0),
            )
            .0 as isize;
            if len <= 0 {
                return None;
            }

            let mut cur_rc = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut cur_rc);
            let cur_w = cur_rc.right - cur_rc.left;
            let cur_h = (cur_rc.bottom - cur_rc.top).max(32);
            let resized_for_probe = cur_w != target_w;
            if resized_for_probe {
                SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(0), LPARAM(0));
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    0,
                    0,
                    target_w,
                    cur_h,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW,
                );
            }

            let prev_target = MEASURE_REQ_TARGET.with(|c| c.replace(self.hwnd.0 as isize));
            MEASURE_REQ_HEIGHT.with(|c| c.set(None));
            SendMessageW(self.hwnd, EM_REQUESTRESIZE, WPARAM(0), LPARAM(0));
            let req_h = MEASURE_REQ_HEIGHT.with(|c| c.take());
            MEASURE_REQ_TARGET.with(|c| c.set(prev_target));

            let dpi_u = window_dpi(self.hwnd).max(72);
            let dpi = dpi_u as f32;
            let pad_bottom = ((dpi / 96.0) * 6.0).round() as i32;
            let measured = if let Some(rh) = req_h {
                Some((rh + pad_bottom).max(16))
            } else {
                // Fallback: `EM_POSFROMCHAR(len) - EM_POSFROMCHAR(0) + single_line_h`
                let mut p0 = POINT::default();
                let mut p1 = POINT::default();
                SendMessageW(
                    self.hwnd,
                    EM_POSFROMCHAR,
                    WPARAM(&mut p0 as *mut POINT as usize),
                    LPARAM(0),
                );
                SendMessageW(
                    self.hwnd,
                    EM_POSFROMCHAR,
                    WPARAM(&mut p1 as *mut POINT as usize),
                    LPARAM(len),
                );
                let spacing_scaled = scaled_spacing_px(self.spacing_px, dpi_u);
                let line_h =
                    ((self.font_pt.clamp(6, 36) as f32 * dpi / 72.0) * 1.45).ceil() as i32
                        + spacing_scaled
                        + 4;
                if p1.y >= p0.y {
                    Some((p1.y - p0.y + line_h + pad_bottom).max(16))
                } else {
                    let lines =
                        SendMessageW(self.hwnd, EM_GETLINECOUNT, WPARAM(0), LPARAM(0)).0 as i32;
                    Some((lines.max(1) * line_h + pad_bottom).max(16))
                }
            };

            if resized_for_probe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    0,
                    0,
                    cur_w.max(1),
                    cur_h,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW,
                );
                SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(1), LPARAM(0));
            }
            measured
        }
    }

    pub fn scroll_to_fraction(&self, frac: f32) {
        if let Some(st) = self.scroll_state() {
            let y = (frac.clamp(0.0, 1.0) * st.max_scroll as f32).round() as i32;
            let pt = POINT { x: 0, y };
            unsafe {
                SendMessageW(
                    self.hwnd,
                    EM_SETSCROLLPOS,
                    WPARAM(0),
                    LPARAM(&pt as *const POINT as isize),
                );
            }
            self.invalidate_scroll_cache();
        }
    }

    pub fn scroll_by_wheel(&self, delta: i32) -> bool {
        let Some(st) = self.scroll_state() else {
            return false;
        };
        unsafe {
            let mut pt = POINT::default();
            SendMessageW(
                self.hwnd,
                EM_GETSCROLLPOS,
                WPARAM(0),
                LPARAM(&mut pt as *mut POINT as isize),
            );
            let step = compute_wheel_step_px(delta, window_dpi(self.hwnd));
            let next_y = (pt.y - step).clamp(0, st.max_scroll);
            if next_y == pt.y {
                return false;
            }
            pt.y = next_y;
            SendMessageW(
                self.hwnd,
                EM_SETSCROLLPOS,
                WPARAM(0),
                LPARAM(&pt as *const POINT as isize),
            );
            self.invalidate_scroll_cache();
            true
        }
    }

    pub fn set_bounds(&self, x: i32, y: i32, w: i32, h: i32) {
        unsafe {
            let _ = MoveWindow(self.hwnd, x, y, w.max(1), h.max(1), true);
        }
        self.invalidate_scroll_cache();
    }

    pub fn set_visible(&self, visible: bool) {
        unsafe {
            // Check this child's own WS_VISIBLE style bit rather than IsWindowVisible(),
            // because IsWindowVisible() returns false whenever the parent window is still
            // hidden during dialog construction — which would skip SW_HIDE and leak a
            // stray 100x100 child at (0, 0) once the parent is later shown!
            let has_visible =
                (GetWindowLongPtrW(self.hwnd, GWL_STYLE) & (WS_VISIBLE.0 as isize)) != 0;
            if has_visible != visible {
                let _ = ShowWindow(self.hwnd, if visible { SW_SHOW } else { SW_HIDE });
            }
        }
    }

    pub fn update_appearance(
        &mut self,
        bg_rgb: u32,
        fg_rgb: u32,
        font_family: &str,
        font_pt: i32,
        spacing_px: i32,
    ) {
        let fam = if font_family.is_empty() {
            "Microsoft YaHei UI"
        } else {
            font_family
        };
        if self.bg_rgb == bg_rgb
            && self.fg_rgb == fg_rgb
            && self.font_family == fam
            && self.font_pt == font_pt
            && self.spacing_px == spacing_px
            && !self.semantic_dirty
        {
            return;
        }
        self.semantic_dirty = false;
        self.bg_rgb = bg_rgb;
        self.fg_rgb = fg_rgb;
        if !self.has_custom_semantic_colors {
            let (accent_rgb, muted_rgb, code_rgb) = default_semantic_colors(bg_rgb);
            self.accent_rgb = accent_rgb;
            self.muted_rgb = muted_rgb;
            self.code_rgb = code_rgb;
        }
        self.font_family = fam.to_string();
        self.font_pt = font_pt;
        self.spacing_px = spacing_px;
        RICH_SUBCLASSES.with(|m| {
            if let Ok(mut map) = m.try_borrow_mut() {
                if let Some(entry) = map.get_mut(&(self.hwnd.0 as isize)) {
                    entry.font_pt = font_pt;
                    entry.spacing_px = spacing_px;
                }
            }
        });
        self.invalidate_scroll_cache();
        self.fade_cohorts.clear();
        self.has_unfinished_fade = false;
        self.reapply_style_and_spans();
    }

    pub fn set_semantic_colors(&mut self, accent_rgb: u32, muted_rgb: u32, code_rgb: u32) {
        if self.accent_rgb != accent_rgb
            || self.muted_rgb != muted_rgb
            || self.code_rgb != code_rgb
        {
            self.accent_rgb = accent_rgb;
            self.muted_rgb = muted_rgb;
            self.code_rgb = code_rgb;
            self.semantic_dirty = true;
        }
        self.has_custom_semantic_colors = true;
    }

    pub fn set_compact_spacing(&mut self, compact: bool) {
        if self.compact_spacing == compact {
            return;
        }
        self.compact_spacing = compact;
        self.invalidate_scroll_cache();
        self.fade_cohorts.clear();
        self.has_unfinished_fade = false;
        self.reapply_style_and_spans();
    }

    pub fn set_text_color(&mut self, fg_rgb: u32) {
        if self.fg_rgb == fg_rgb {
            return;
        }
        self.fg_rgb = fg_rgb;
        self.fade_cohorts.clear();
        self.has_unfinished_fade = false;
        self.reapply_style_and_spans();
    }

    pub fn has_active_fade(&self) -> bool {
        !self.fade_cohorts.is_empty()
    }

    pub fn clear_fade(&mut self) {
        if !self.fade_cohorts.is_empty() {
            self.has_unfinished_fade = true;
        }
        self.fade_cohorts.clear();
    }

    /// Snap any active fade cohorts immediately to their crisp target colors (e.g. when hiding window).
    pub fn finish_fade_immediately(&mut self) {
        if self.fade_cohorts.is_empty() {
            if self.has_unfinished_fade {
                self.has_unfinished_fade = false;
                self.reapply_style_and_spans();
            }
            return;
        }
        let pending: Vec<(i32, i32, u32)> = self
            .fade_cohorts
            .drain(..)
            .map(|c| (c.utf16_start, c.utf16_end, c.target_rgb))
            .collect();
        self.has_unfinished_fade = false;
        unsafe {
            let mut prev_sel = CHARRANGE::default();
            SendMessageW(
                self.hwnd,
                EM_EXGETSEL,
                WPARAM(0),
                LPARAM(&mut prev_sel as *mut CHARRANGE as isize),
            );
            SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(0), LPARAM(0));
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(0), LPARAM(0));
            }
            for (s, e, rgb) in pending {
                self.apply_color_range(s, e, rgb);
            }
            SendMessageW(
                self.hwnd,
                EM_EXSETSEL,
                WPARAM(0),
                LPARAM(&prev_sel as *const CHARRANGE as isize),
            );
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(1), LPARAM(0));
            }
            SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(1), LPARAM(0));
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    fn apply_style(&self) {
        unsafe {
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(0), LPARAM(0));
            }
        }
        self.apply_style_unlocked();
        unsafe {
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(1), LPARAM(0));
            }
        }
    }

    /// Re-apply base theme/font/paragraph formatting while preserving any active inline
    /// `StyleSpan`s, current selection, and vertical scroll position.
    fn reapply_style_and_spans(&self) {
        unsafe {
            let mut prev_sel = CHARRANGE::default();
            SendMessageW(
                self.hwnd,
                EM_EXGETSEL,
                WPARAM(0),
                LPARAM(&mut prev_sel as *mut CHARRANGE as isize),
            );
            let mut prev_scroll = POINT::default();
            SendMessageW(
                self.hwnd,
                EM_GETSCROLLPOS,
                WPARAM(0),
                LPARAM(&mut prev_scroll as *mut POINT as isize),
            );

            SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(0), LPARAM(0));
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(0), LPARAM(0));
            }
            self.apply_style_unlocked();
            if !self.last_spans.is_empty() && !self.last_plain.is_empty() {
                self.apply_spans_range(&self.last_spans, &self.last_utf16_map, 0);
            }
            SendMessageW(
                self.hwnd,
                EM_EXSETSEL,
                WPARAM(0),
                LPARAM(&prev_sel as *const CHARRANGE as isize),
            );
            SendMessageW(
                self.hwnd,
                EM_SETSCROLLPOS,
                WPARAM(0),
                LPARAM(&prev_scroll as *const POINT as isize),
            );
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(1), LPARAM(0));
            }
            SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(1), LPARAM(0));
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    fn apply_style_unlocked(&self) {
        let is_dark = ((self.bg_rgb >> 16) & 0xFF) < 128;
        apply_dark_control_theme(self.hwnd, is_dark);
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND::default(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            let bg = rgb_to_colorref(self.bg_rgb);
            SendMessageW(hwnd_raw(self.hwnd), EM_SETBKGNDCOLOR, WPARAM(0), LPARAM(bg as isize));

            let mut cf = CHARFORMAT2W::default();
            cf.Base.cbSize = std::mem::size_of::<CHARFORMAT2W>() as u32;
            cf.Base.dwMask = CFM_FACE
                | CFM_SIZE
                | CFM_OFFSET
                | CFM_COLOR
                | CFM_BOLD
                | CFM_ITALIC
                | CFM_UNDERLINE
                | CFM_STRIKEOUT
                | CFM_BACKCOLOR;
            cf.Base.yHeight = self.font_pt.clamp(6, 36) * 20; // twips
            cf.Base.yOffset = 0;
            cf.Base.crTextColor = COLORREF(rgb_to_colorref(self.fg_rgb));
            cf.Base.dwEffects = CFE_AUTOBACKCOLOR;
            cf.crBackColor = COLORREF(rgb_to_colorref(self.bg_rgb));
            set_cf_face(&mut cf, &self.font_family);
            SendMessageW(
                self.hwnd,
                EM_SETCHARFORMAT,
                WPARAM(SCF_ALL as usize),
                LPARAM(&cf as *const CHARFORMAT2W as isize),
            );

            // Apply proportional line spacing + paragraph spacing across the full 0..=24 px range
            let (dy_line, dy_after) =
                compute_para_spacing(self.font_pt, self.spacing_px, self.compact_spacing);
            let mut pf = PARAFORMAT2::default();
            pf.Base.cbSize = std::mem::size_of::<PARAFORMAT2>() as u32;
            pf.Base.dwMask = PFM_SPACEAFTER | PFM_LINESPACING;
            pf.dySpaceAfter = dy_after;
            pf.bLineSpacingRule = 5; // multiples of 1/20th of the font's natural single-line height
            pf.dyLineSpacing = dy_line;
            let sel = CHARRANGE { cpMin: 0, cpMax: -1 };
            SendMessageW(self.hwnd, EM_EXSETSEL, WPARAM(0), LPARAM(&sel as *const CHARRANGE as isize));
            SendMessageW(
                self.hwnd,
                EM_SETPARAFORMAT,
                WPARAM(0),
                LPARAM(&pf as *const PARAFORMAT2 as isize),
            );
            let home = CHARRANGE { cpMin: 0, cpMax: 0 };
            SendMessageW(self.hwnd, EM_EXSETSEL, WPARAM(0), LPARAM(&home as *const CHARRANGE as isize));
        }
        self.invalidate_scroll_cache();
    }

    pub fn get_text(&self) -> String {
        unsafe {
            let gtl = GETTEXTLENGTHEX {
                flags: GTL_NUMCHARS | GTL_DEFAULT,
                codepage: 1200, // UTF-16LE
            };
            let len = SendMessageW(
                self.hwnd,
                EM_GETTEXTLENGTHEX,
                WPARAM(&gtl as *const GETTEXTLENGTHEX as usize),
                LPARAM(0),
            )
            .0;
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 2];
            let gt = GETTEXTEX {
                cb: (buf.len() * 2) as u32,
                flags: windows::Win32::UI::Controls::RichEdit::GT_DEFAULT,
                codepage: 1200,
                ..Default::default()
            };
            let got = SendMessageW(
                self.hwnd,
                EM_GETTEXTEX,
                WPARAM(&gt as *const GETTEXTEX as usize),
                LPARAM(buf.as_mut_ptr() as isize),
            )
            .0 as usize;
            let end = got.min(buf.len());
            String::from_utf16_lossy(&buf[..end])
                .replace("\r\n", "\n")
                .replace('\r', "\n")
        }
    }

    fn has_semantic_color(styles: InlineStyle) -> bool {
        styles.contains(InlineStyle::DIFF_ADD)
            || styles.contains(InlineStyle::DIFF_DEL)
            || styles.contains(InlineStyle::LINK)
            || styles.contains(InlineStyle::ACCENT)
            || styles.contains(InlineStyle::MUTED)
            || styles.contains(InlineStyle::CODE)
            || styles.contains(InlineStyle::CODE_BLOCK)
            || styles.contains(InlineStyle::MATH)
    }

    fn span_target_rgb(&self, styles: InlineStyle) -> u32 {
        let theme = span_theme_colors(self.bg_rgb);
        if styles.contains(InlineStyle::DIFF_ADD) {
            theme.diff_add_fg
        } else if styles.contains(InlineStyle::DIFF_DEL) {
            theme.diff_del_fg
        } else if styles.contains(InlineStyle::LINK) || styles.contains(InlineStyle::ACCENT) {
            self.accent_rgb
        } else if styles.contains(InlineStyle::MUTED) {
            self.muted_rgb
        } else if styles.contains(InlineStyle::CODE) {
            self.code_rgb
        } else if styles.contains(InlineStyle::CODE_BLOCK) {
            theme.code_block_fg
        } else if styles.contains(InlineStyle::MATH) {
            theme.math_fg
        } else {
            self.fg_rgb
        }
    }

    fn span_back_rgb(&self, styles: InlineStyle) -> Option<u32> {
        let theme = span_theme_colors(self.bg_rgb);
        if styles.contains(InlineStyle::DIFF_ADD) {
            Some(theme.diff_add_bg)
        } else if styles.contains(InlineStyle::DIFF_DEL) {
            Some(theme.diff_del_bg)
        } else if styles.contains(InlineStyle::CODE_BLOCK) {
            Some(theme.code_block_bg)
        } else if styles.contains(InlineStyle::CODE) {
            Some(theme.code_bg)
        } else {
            None
        }
    }

    /// Collect semantic-colored spans overlapping `[fade_from, total_chars)` once, then
    /// evaluate target colors along span boundaries in O(boundaries) instead of O(delta * spans).
    fn collect_relevant_semantic_spans(
        &self,
        spans: &[StyleSpan],
        fade_from: usize,
        total_chars: usize,
    ) -> Vec<(usize, usize, u32)> {
        let mut out = Vec::new();
        for sp in spans {
            if sp.end > fade_from && sp.start < total_chars && Self::has_semantic_color(sp.styles) {
                out.push((sp.start, sp.end, self.span_target_rgb(sp.styles)));
            }
        }
        out
    }

    fn resolve_rgb_from_relevant(
        &self,
        char_idx: usize,
        relevant: &[(usize, usize, u32)],
    ) -> u32 {
        let mut rgb = self.fg_rgb;
        for &(start, end, c) in relevant {
            if start <= char_idx && char_idx < end {
                rgb = c;
            }
        }
        rgb
    }

    fn next_relevant_boundary(
        char_idx: usize,
        limit: usize,
        relevant: &[(usize, usize, u32)],
    ) -> usize {
        let mut next = limit;
        for &(start, end, _) in relevant {
            if start > char_idx && start < next {
                next = start;
            }
            if end > char_idx && end < next {
                next = end;
            }
        }
        next
    }

    unsafe fn apply_base_char_format_range(&self, start_u16: i32, end_u16: i32, color_rgb: u32) {
        if start_u16 >= end_u16 {
            return;
        }
        let cr = CHARRANGE {
            cpMin: start_u16,
            cpMax: end_u16,
        };
        SendMessageW(
            self.hwnd,
            EM_EXSETSEL,
            WPARAM(0),
            LPARAM(&cr as *const CHARRANGE as isize),
        );
        let mut cf = CHARFORMAT2W::default();
        cf.Base.cbSize = std::mem::size_of::<CHARFORMAT2W>() as u32;
        cf.Base.dwMask = CFM_FACE
            | CFM_SIZE
            | CFM_OFFSET
            | CFM_COLOR
            | CFM_BOLD
            | CFM_ITALIC
            | CFM_UNDERLINE
            | CFM_STRIKEOUT
            | CFM_BACKCOLOR;
        cf.Base.yHeight = self.font_pt.clamp(6, 36) * 20;
        cf.Base.yOffset = 0;
        cf.Base.crTextColor = COLORREF(rgb_to_colorref(color_rgb));
        cf.Base.dwEffects = CFE_AUTOBACKCOLOR;
        cf.crBackColor = COLORREF(rgb_to_colorref(self.bg_rgb));
        set_cf_face(&mut cf, &self.font_family);
        SendMessageW(
            self.hwnd,
            EM_SETCHARFORMAT,
            WPARAM(SCF_SELECTION as usize),
            LPARAM(&cf as *const CHARFORMAT2W as isize),
        );
    }

    unsafe fn apply_color_range(&self, start_u16: i32, end_u16: i32, rgb: u32) {
        if start_u16 >= end_u16 {
            return;
        }
        let cr = CHARRANGE {
            cpMin: start_u16,
            cpMax: end_u16,
        };
        SendMessageW(
            self.hwnd,
            EM_EXSETSEL,
            WPARAM(0),
            LPARAM(&cr as *const CHARRANGE as isize),
        );
        let mut cf = CHARFORMAT2W::default();
        cf.Base.cbSize = std::mem::size_of::<CHARFORMAT2W>() as u32;
        cf.Base.dwMask = CFM_COLOR;
        cf.Base.crTextColor = COLORREF(rgb_to_colorref(rgb));
        SendMessageW(
            self.hwnd,
            EM_SETCHARFORMAT,
            WPARAM(SCF_SELECTION as usize),
            LPARAM(&cf as *const CHARFORMAT2W as isize),
        );
    }

    unsafe fn apply_spans_range(&self, spans: &[StyleSpan], utf16_map: &[i32], from_char: usize) {
        let total_u16 = *utf16_map.last().unwrap_or(&0);
        for sp in spans {
            if sp.end <= from_char {
                continue;
            }
            let sc_idx = sp.start.max(from_char);
            let s = *utf16_map.get(sc_idx).unwrap_or(&total_u16);
            let e = *utf16_map.get(sp.end).unwrap_or(&total_u16);
            if s >= e {
                continue;
            }
            let cr = CHARRANGE { cpMin: s, cpMax: e };
            SendMessageW(
                self.hwnd,
                EM_EXSETSEL,
                WPARAM(0),
                LPARAM(&cr as *const CHARRANGE as isize),
            );
            let mut cf = CHARFORMAT2W::default();
            cf.Base.cbSize = std::mem::size_of::<CHARFORMAT2W>() as u32;
            let mut mask = CFM_BOLD | CFM_ITALIC | CFM_UNDERLINE | CFM_STRIKEOUT | CFM_OFFSET;
            let mut eff = 0u32;
            if sp.styles.contains(InlineStyle::BOLD) || sp.styles.contains(InlineStyle::HEADING) {
                eff |= CFE_BOLD.0;
            }
            if sp.styles.contains(InlineStyle::ITALIC) {
                eff |= CFE_ITALIC.0;
            }
            if sp.styles.contains(InlineStyle::UNDERLINE) || sp.styles.contains(InlineStyle::LINK) {
                eff |= CFE_UNDERLINE.0;
            }
            if sp.styles.contains(InlineStyle::STRIKE) || sp.styles.contains(InlineStyle::DIFF_DEL)
            {
                eff |= CFE_STRIKEOUT.0;
            }
            if sp.styles.contains(InlineStyle::CODE) || sp.styles.contains(InlineStyle::CODE_BLOCK)
            {
                mask |= CFM_FACE;
                set_cf_face(&mut cf, "Consolas");
            } else if sp.styles.contains(InlineStyle::MATH) {
                mask |= CFM_FACE;
                set_cf_face(&mut cf, "Cambria Math");
            }
            let base_height = if sp.styles.contains(InlineStyle::HEADING) {
                (self.font_pt + 2).clamp(8, 36) * 20
            } else {
                self.font_pt.clamp(6, 36) * 20
            };
            if sp.styles.contains(InlineStyle::SUP) {
                mask |= CFM_SIZE | CFM_OFFSET;
                cf.Base.yHeight = (((base_height as f32) * 0.72).round() as i32).max(100);
                cf.Base.yOffset = ((base_height as f32) * 0.35).round() as i32;
            } else if sp.styles.contains(InlineStyle::SUB) {
                mask |= CFM_SIZE | CFM_OFFSET;
                cf.Base.yHeight = (((base_height as f32) * 0.72).round() as i32).max(100);
                cf.Base.yOffset = -(((base_height as f32) * 0.20).round() as i32);
            } else if sp.styles.contains(InlineStyle::HEADING) {
                mask |= CFM_SIZE;
                cf.Base.yHeight = base_height;
            } else if sp.styles.contains(InlineStyle::CODE_BLOCK) {
                mask |= CFM_SIZE;
                cf.Base.yHeight = (((base_height as f32) * 0.92).round() as i32).max(120);
            }
            if Self::has_semantic_color(sp.styles) {
                mask |= CFM_COLOR;
                cf.Base.crTextColor = COLORREF(rgb_to_colorref(self.span_target_rgb(sp.styles)));
            }
            if let Some(back_rgb) = self.span_back_rgb(sp.styles) {
                mask |= CFM_BACKCOLOR;
                cf.crBackColor = COLORREF(rgb_to_colorref(back_rgb));
            }
            cf.Base.dwMask = mask;
            cf.Base.dwEffects = windows::Win32::UI::Controls::RichEdit::CFE_EFFECTS(eff);
            SendMessageW(
                self.hwnd,
                EM_SETCHARFORMAT,
                WPARAM(SCF_SELECTION as usize),
                LPARAM(&cf as *const CHARFORMAT2W as isize),
            );
        }
    }

    /// Incrementally update `RichText` with zero-flicker common-prefix diffing and
    /// smooth 60 FPS liquid-ink color fade-in on newly revealed characters.
    ///
    /// - `stagger_ms == 0.0`: ideal during 60 FPS frame-paced streaming (each frame's
    ///   newly revealed characters enter softly at 10% ink and glide to 100% over 240ms).
    /// - `stagger_ms > 0.0`: ideal when flushing a trailing burst or cached result so
    ///   100% of the text is immediately present for Copy/auto-height while visually
    ///   sweeping smoothly left-to-right across the newly added range.
    pub fn set_rich_text_animated(
        &mut self,
        content: &RichText,
        stagger_ms: f32,
        follow_bottom: bool,
    ) {
        let _ = self.set_rich_text_animated_inner(content, stagger_ms, follow_bottom, false);
    }

    /// Combined 60 FPS streaming helper that appends/styles newly revealed text AND advances
    /// active liquid-ink fade cohorts inside a single `WM_SETREDRAW` / `EM_SETREADONLY` /
    /// `InvalidateRect` pass. Returns `true` while any fade cohort is still animating.
    pub fn set_rich_text_animated_and_tick_fade(
        &mut self,
        content: &RichText,
        stagger_ms: f32,
        follow_bottom: bool,
    ) -> bool {
        self.set_rich_text_animated_inner(content, stagger_ms, follow_bottom, true)
    }

    fn set_rich_text_animated_inner(
        &mut self,
        content: &RichText,
        stagger_ms: f32,
        follow_bottom: bool,
        also_tick_fade: bool,
    ) -> bool {
        let normalized = normalize_newlines(&content.text);
        let stale_cleared_fade = self.has_unfinished_fade && self.fade_cohorts.is_empty();
        if normalized == self.last_plain && content.spans == self.last_spans && !stale_cleared_fade
        {
            return if also_tick_fade {
                self.tick_fade()
            } else {
                !self.fade_cohorts.is_empty()
            };
        }
        if normalized.is_empty() {
            self.set_rich_text(content);
            return false;
        }

        let (common_chars, common_bytes) =
            if !self.last_plain.is_empty() && normalized.starts_with(&self.last_plain) {
                (
                    self.last_utf16_map.len().saturating_sub(1),
                    self.last_plain.len(),
                )
            } else {
                common_prefix_chars_and_bytes(&self.last_plain, &normalized)
            };
        let valid_prefix = if stale_cleared_fade {
            0
        } else {
            valid_span_prefix_chars(common_chars, &self.last_spans, &content.spans)
        };

        // Incrementally extend cached UTF-16 offset map (O(delta) on monotonic streaming appends).
        if self.last_utf16_map.len() < common_chars + 1 {
            self.last_utf16_map = build_utf16_map(&normalized);
        } else {
            self.last_utf16_map.truncate(common_chars + 1);
            let mut u16_pos = *self.last_utf16_map.last().unwrap_or(&0);
            for ch in normalized[common_bytes..].chars() {
                u16_pos += ch.len_utf16() as i32;
                self.last_utf16_map.push(u16_pos);
            }
        }
        let total_chars = self.last_utf16_map.len().saturating_sub(1);
        let prefix_u16 = *self.last_utf16_map.get(valid_prefix).unwrap_or(&0);
        let total_u16 = *self.last_utf16_map.last().unwrap_or(&0);

        // Trim any existing fade cohorts affected by the replacement boundary
        self.fade_cohorts.retain_mut(|coh| {
            if coh.utf16_start >= prefix_u16 {
                return false;
            }
            if coh.utf16_end > prefix_u16 {
                coh.utf16_end = prefix_u16;
            }
            coh.utf16_end > coh.utf16_start
        });

        let now = self.now();
        let relevant_spans = self.collect_relevant_semantic_spans(
            &content.spans,
            common_chars.min(total_chars),
            total_chars,
        );

        unsafe {
            let mut prev_sel = CHARRANGE::default();
            SendMessageW(
                self.hwnd,
                EM_EXGETSEL,
                WPARAM(0),
                LPARAM(&mut prev_sel as *mut CHARRANGE as isize),
            );
            let mut prev_scroll = POINT::default();
            SendMessageW(
                self.hwnd,
                EM_GETSCROLLPOS,
                WPARAM(0),
                LPARAM(&mut prev_scroll as *mut POINT as isize),
            );
            let was_near_bottom = if follow_bottom {
                match self.scroll_state() {
                    None => true,
                    Some(st) => st.max_scroll <= 0 || prev_scroll.y >= st.max_scroll - 28,
                }
            } else {
                false
            };

            SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(0), LPARAM(0));
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(0), LPARAM(0));
            }

            if valid_prefix == 0 {
                let st = SETTEXTEX {
                    flags: ST_DEFAULT,
                    codepage: 1200,
                };
                let wide = HSTRING::from(&normalized);
                SendMessageW(
                    self.hwnd,
                    EM_SETTEXTEX,
                    WPARAM(&st as *const SETTEXTEX as usize),
                    LPARAM(wide.as_ptr() as isize),
                );
                self.apply_style_unlocked();
                if !content.spans.is_empty() {
                    self.apply_spans_range(&content.spans, &self.last_utf16_map, 0);
                }
            } else {
                let byte_start = if valid_prefix == common_chars {
                    common_bytes
                } else {
                    normalized
                        .char_indices()
                        .nth(valid_prefix)
                        .map(|(i, _)| i)
                        .unwrap_or(normalized.len())
                };
                let suffix = &normalized[byte_start..];
                let cr = CHARRANGE {
                    cpMin: prefix_u16,
                    cpMax: -1,
                };
                SendMessageW(
                    self.hwnd,
                    EM_EXSETSEL,
                    WPARAM(0),
                    LPARAM(&cr as *const CHARRANGE as isize),
                );
                let wide = HSTRING::from(suffix);
                SendMessageW(
                    self.hwnd,
                    EM_REPLACESEL,
                    WPARAM(0),
                    LPARAM(wide.as_ptr() as isize),
                );
                if total_u16 > prefix_u16 {
                    self.apply_base_char_format_range(prefix_u16, total_u16, self.fg_rgb);
                    if !content.spans.is_empty() {
                        self.apply_spans_range(&content.spans, &self.last_utf16_map, valid_prefix);
                    }
                }
            }

            // Enqueue smooth liquid-ink fade cohorts for genuinely new trailing characters
            let fade_from = common_chars.min(total_chars);
            if total_chars > fade_from {
                let new_len = total_chars - fade_from;
                let max_chunk = if stagger_ms > 0.0 {
                    ((new_len as f32) / 14.0).ceil().max(2.0) as usize
                } else {
                    new_len.max(1)
                };
                let mut cursor = fade_from;
                let mut wave_idx = 0usize;
                while cursor < total_chars {
                    let target_rgb = self.resolve_rgb_from_relevant(cursor, &relevant_spans);
                    let chunk_cap = (cursor + max_chunk).min(total_chars);
                    let mut end_c =
                        Self::next_relevant_boundary(cursor, chunk_cap, &relevant_spans);
                    while end_c < chunk_cap
                        && self.resolve_rgb_from_relevant(end_c, &relevant_spans) == target_rgb
                    {
                        end_c = Self::next_relevant_boundary(end_c, chunk_cap, &relevant_spans);
                    }
                    let u_start = self.last_utf16_map[cursor];
                    let u_end = self.last_utf16_map[end_c];
                    if u_end > u_start {
                        let delay_s = if stagger_ms > 0.0 {
                            ((wave_idx as f32) * stagger_ms / 1000.0).min(MAX_STAGGER_SECS)
                        } else {
                            0.0
                        };
                        let init_rgb = blend_rgb(self.bg_rgb, target_rgb, 0.10);
                        self.apply_color_range(u_start, u_end, init_rgb);
                        self.fade_cohorts.push(FadeCohort {
                            utf16_start: u_start,
                            utf16_end: u_end,
                            target_rgb,
                            started_at: now + Duration::from_secs_f32(delay_s),
                            duration_secs: INK_FADE_DURATION_SECS,
                            last_rgb: init_rgb,
                        });
                        wave_idx += 1;
                    }
                    cursor = end_c;
                }
            }

            // Batched fade step inside the same WM_SETREDRAW / EM_SETREADONLY lock
            if also_tick_fade && !self.fade_cohorts.is_empty() && GetCapture() != self.hwnd {
                self.advance_fade_cohorts_unlocked(now);
            }

            let restore_sel = if prev_sel.cpMin != prev_sel.cpMax {
                CHARRANGE {
                    cpMin: prev_sel.cpMin.clamp(0, total_u16),
                    cpMax: prev_sel.cpMax.clamp(0, total_u16),
                }
            } else {
                CHARRANGE { cpMin: 0, cpMax: 0 }
            };
            SendMessageW(
                self.hwnd,
                EM_EXSETSEL,
                WPARAM(0),
                LPARAM(&restore_sel as *const CHARRANGE as isize),
            );
            if follow_bottom && was_near_bottom {
                self.invalidate_scroll_cache();
                if let Some(st) = self.scroll_state() {
                    let pt = POINT {
                        x: 0,
                        y: st.max_scroll.max(0),
                    };
                    SendMessageW(
                        self.hwnd,
                        EM_SETSCROLLPOS,
                        WPARAM(0),
                        LPARAM(&pt as *const POINT as isize),
                    );
                }
            } else {
                SendMessageW(
                    self.hwnd,
                    EM_SETSCROLLPOS,
                    WPARAM(0),
                    LPARAM(&prev_scroll as *const POINT as isize),
                );
            }

            SendMessageW(self.hwnd, EM_SETMODIFY, WPARAM(0), LPARAM(0));
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(1), LPARAM(0));
            }
            SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(1), LPARAM(0));
            let _ = InvalidateRect(self.hwnd, None, false);
        }
        self.invalidate_scroll_cache();

        self.last_plain = normalized;
        self.last_spans = content.spans.clone();
        self.has_spans = !content.spans.is_empty();
        if !self.fade_cohorts.is_empty() {
            self.has_unfinished_fade = true;
        } else if valid_prefix == 0 || also_tick_fade {
            self.has_unfinished_fade = false;
        }
        !self.fade_cohorts.is_empty()
    }

    unsafe fn advance_fade_cohorts_unlocked(&mut self, now: Instant) {
        let mut updates: Vec<(i32, i32, u32)> = Vec::new();
        for coh in &mut self.fade_cohorts {
            let elapsed = if now >= coh.started_at {
                now.saturating_duration_since(coh.started_at).as_secs_f32()
            } else {
                0.0
            };
            let eased = compute_fade_progress(elapsed, coh.duration_secs);
            let alpha = (0.10 + 0.90 * eased).clamp(0.10, 1.0);
            let next_rgb = if eased >= 0.999 {
                coh.target_rgb
            } else {
                blend_rgb(self.bg_rgb, coh.target_rgb, alpha)
            };
            if next_rgb != coh.last_rgb {
                coh.last_rgb = next_rgb;
                updates.push((coh.utf16_start, coh.utf16_end, next_rgb));
            }
        }
        for (s, e, rgb) in updates {
            self.apply_color_range(s, e, rgb);
        }
        self.fade_cohorts.retain(|coh| {
            now < coh.started_at + Duration::from_secs_f32(coh.duration_secs)
                || coh.last_rgb != coh.target_rgb
        });
    }

    /// Advance active liquid-ink fade-in cohorts by one 60 FPS frame.
    /// Returns `true` while any cohort is still animating; `false` when 100% settled (0% idle CPU).
    pub fn tick_fade(&mut self) -> bool {
        if self.fade_cohorts.is_empty() {
            return false;
        }
        unsafe {
            // Never disturb an active mouse drag-selection inside this RichEdit
            if GetCapture() == self.hwnd {
                return true;
            }
        }
        let now = self.now();
        let mut updates: Vec<(i32, i32, u32)> = Vec::new();
        for coh in &mut self.fade_cohorts {
            let elapsed = if now >= coh.started_at {
                now.saturating_duration_since(coh.started_at).as_secs_f32()
            } else {
                0.0
            };
            let eased = compute_fade_progress(elapsed, coh.duration_secs);
            let alpha = (0.10 + 0.90 * eased).clamp(0.10, 1.0);
            let next_rgb = if eased >= 0.999 {
                coh.target_rgb
            } else {
                blend_rgb(self.bg_rgb, coh.target_rgb, alpha)
            };
            if next_rgb != coh.last_rgb {
                coh.last_rgb = next_rgb;
                updates.push((coh.utf16_start, coh.utf16_end, next_rgb));
            }
        }

        if !updates.is_empty() {
            unsafe {
                let mut prev_sel = CHARRANGE::default();
                SendMessageW(
                    self.hwnd,
                    EM_EXGETSEL,
                    WPARAM(0),
                    LPARAM(&mut prev_sel as *mut CHARRANGE as isize),
                );
                let mut prev_scroll = POINT::default();
                SendMessageW(
                    self.hwnd,
                    EM_GETSCROLLPOS,
                    WPARAM(0),
                    LPARAM(&mut prev_scroll as *mut POINT as isize),
                );
                SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(0), LPARAM(0));
                if self.read_only {
                    SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(0), LPARAM(0));
                }
                for (s, e, rgb) in updates {
                    self.apply_color_range(s, e, rgb);
                }
                SendMessageW(
                    self.hwnd,
                    EM_EXSETSEL,
                    WPARAM(0),
                    LPARAM(&prev_sel as *const CHARRANGE as isize),
                );
                SendMessageW(
                    self.hwnd,
                    EM_SETSCROLLPOS,
                    WPARAM(0),
                    LPARAM(&prev_scroll as *const POINT as isize),
                );
                if self.read_only {
                    SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(1), LPARAM(0));
                }
                SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(1), LPARAM(0));
                let _ = InvalidateRect(self.hwnd, None, false);
            }
        }

        self.fade_cohorts.retain(|coh| {
            now < coh.started_at + Duration::from_secs_f32(coh.duration_secs)
                || coh.last_rgb != coh.target_rgb
        });
        if self.fade_cohorts.is_empty() {
            self.has_unfinished_fade = false;
        }
        !self.fade_cohorts.is_empty()
    }

    /// Set full `RichText` immediately (with O(1) incremental append optimization).
    pub fn set_rich_text(&mut self, content: &RichText) {
        let normalized = normalize_newlines(&content.text);
        let had_unfinished_fade = self.has_unfinished_fade || !self.fade_cohorts.is_empty();
        self.fade_cohorts.clear();

        // O(1) fast path: plain text growing monotonically with clean, non-faded styling.
        // Never take this path if an earlier streaming fade was interrupted, because Win32
        // `EM_REPLACESEL` inherits the trailing character's dim fade `crTextColor` for the
        // entire appended suffix.
        if !had_unfinished_fade
            && content.spans.is_empty()
            && !self.has_spans
            && !self.last_plain.is_empty()
            && normalized.starts_with(&self.last_plain)
        {
            let suffix = &normalized[self.last_plain.len()..];
            if !suffix.is_empty() {
                let prev_u16 = *self.last_utf16_map.last().unwrap_or(&0);
                let mut u16_pos = prev_u16;
                for ch in suffix.chars() {
                    u16_pos += ch.len_utf16() as i32;
                    self.last_utf16_map.push(u16_pos);
                }
                let next_u16 = u16_pos;
                unsafe {
                    if self.read_only {
                        SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(0), LPARAM(0));
                    }
                    let end = CHARRANGE { cpMin: -1, cpMax: -1 };
                    SendMessageW(
                        self.hwnd,
                        EM_EXSETSEL,
                        WPARAM(0),
                        LPARAM(&end as *const CHARRANGE as isize),
                    );
                    let wide = HSTRING::from(suffix);
                    SendMessageW(
                        self.hwnd,
                        EM_REPLACESEL,
                        WPARAM(0),
                        LPARAM(wide.as_ptr() as isize),
                    );
                    self.apply_base_char_format_range(prev_u16, next_u16, self.fg_rgb);
                    if self.read_only {
                        SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(1), LPARAM(0));
                    }
                }
                self.invalidate_scroll_cache();
                self.last_plain = normalized;
            }
            return;
        }

        self.last_utf16_map = build_utf16_map(&normalized);

        // Full update (initial render, revised snapshot, or rich styled text)
        unsafe {
            let batch_redraw = !content.spans.is_empty();
            if batch_redraw {
                SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(0), LPARAM(0));
            }
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(0), LPARAM(0));
            }
            let st = SETTEXTEX {
                flags: ST_DEFAULT,
                codepage: 1200,
            };
            let wide = HSTRING::from(&normalized);
            SendMessageW(
                self.hwnd,
                EM_SETTEXTEX,
                WPARAM(&st as *const SETTEXTEX as usize),
                LPARAM(wide.as_ptr() as isize),
            );
            self.apply_style_unlocked();

            if !content.spans.is_empty() {
                self.apply_spans_range(&content.spans, &self.last_utf16_map, 0);
                let home = CHARRANGE { cpMin: 0, cpMax: 0 };
                SendMessageW(self.hwnd, EM_EXSETSEL, WPARAM(0), LPARAM(&home as *const CHARRANGE as isize));
            }
            SendMessageW(self.hwnd, EM_SETMODIFY, WPARAM(0), LPARAM(0));
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(1), LPARAM(0));
            }
            if batch_redraw {
                SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(1), LPARAM(0));
                let _ = InvalidateRect(self.hwnd, None, false);
            }
        }
        self.invalidate_scroll_cache();
        self.last_plain = normalized;
        self.last_spans = content.spans.clone();
        self.has_spans = !content.spans.is_empty();
        self.has_unfinished_fade = false;
    }

    pub fn set_plain(&mut self, text: &str) {
        self.set_rich_text(&RichText::plain(text));
    }

    pub fn select_all(&self) {
        unsafe {
            SendMessageW(self.hwnd, EM_SETSEL, WPARAM(0), LPARAM(-1));
        }
    }

    /// Reposition without activating, skipping redundant `SetWindowPos` calls when the
    /// child already occupies `r`. Pass `no_redraw = true` when the parent will commit
    /// both parent + child in one synchronous `RedrawWindow(..., RDW_UPDATENOW | RDW_ALLCHILDREN)`.
    pub fn reposition_noactivate_opts(&self, r: RECT, no_redraw: bool) -> bool {
        let target_w = (r.right - r.left).max(1);
        let target_h = (r.bottom - r.top).max(1);
        unsafe {
            if let Ok(parent) = GetParent(self.hwnd) {
                if !parent.0.is_null() {
                    let mut cur = RECT::default();
                    if GetWindowRect(self.hwnd, &mut cur).is_ok() {
                        let mut tl = POINT {
                            x: cur.left,
                            y: cur.top,
                        };
                        let _ = ScreenToClient(parent, &mut tl);
                        if tl.x == r.left
                            && tl.y == r.top
                            && (cur.right - cur.left) == target_w
                            && (cur.bottom - cur.top) == target_h
                        {
                            return false;
                        }
                    }
                }
            }
            let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
            if no_redraw {
                flags |= SWP_NOREDRAW;
            }
            let _ = SetWindowPos(
                self.hwnd,
                HWND::default(),
                r.left,
                r.top,
                target_w,
                target_h,
                flags,
            );
        }
        self.invalidate_scroll_cache();
        true
    }
}

/// Compute Win32 RichEdit `PARAFORMAT2` `(dy_line_spacing_20ths, dy_space_after_twips)`
/// for `bLineSpacingRule = 5` (multiples of 1/20th of the font's natural single-line height).
///
/// - `spacing_px == 0` produces exact `1.00x` (`20`) line spacing and `0` paragraph gap.
/// - Every `+1 px` logical spacing adds ~`1 logical px` between wrapped lines across the
///   full `0..=24 px` setting range, calibrated against `font_pt`.
/// - Word cards (`compact = true`) still honor the full `spacing_px` line-spacing curve
///   while using a lighter `dySpaceAfter` so dense `\n`-delimited dictionary lines do not
///   double-inflate vertically.
pub fn compute_para_spacing(font_pt: i32, spacing_px: i32, compact: bool) -> (i32, i32) {
    let pt = font_pt.clamp(6, 36) as f32;
    let sp = spacing_px.clamp(0, 32);
    let natural_line_px = (pt * 1.733).max(10.0);
    let extra_20ths = ((sp as f32) * 20.0 / natural_line_px).round() as i32;
    let dy_line = (20 + extra_20ths).clamp(20, 120);
    let dy_after = if compact { sp * 5 } else { sp * 10 };
    (dy_line, dy_after)
}

fn hwnd_raw(h: HWND) -> HWND {
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn para_spacing_scales_faithfully_across_full_range_including_word_cards() {
        assert_eq!(compute_para_spacing(12, 0, false), (20, 0));
        assert_eq!(compute_para_spacing(12, 0, true), (20, 0));

        // Strictly monotonic across 0 -> 6 -> 12 -> 18 -> 24 for both normal and Word Card modes.
        let mut prev_norm = (0, -1);
        let mut prev_card = (0, -1);
        for sp in [0, 4, 6, 12, 18, 24] {
            let norm = compute_para_spacing(12, sp, false);
            let card = compute_para_spacing(12, sp, true);
            assert!(norm.0 > prev_norm.0 && norm.1 > prev_norm.1, "normal failed at {sp}: {norm:?}");
            assert!(card.0 > prev_card.0 && card.1 > prev_card.1, "card failed at {sp}: {card:?}");
            assert_eq!(norm.0, card.0, "line spacing must match user setting in Word Card too");
            prev_norm = norm;
            prev_card = card;
        }
    }

    #[test]
    fn stream_revealer_smooths_bursts_preserves_spans_and_handles_revisions() {
        let mut rev = StreamRevealer::new();
        assert!(!rev.is_active());
        assert!(!rev.has_pending());

        // Burst of 12 CJK chars arrives at once -> smoothed across multiple 16ms frames
        let burst = RichText {
            text: "蓝羽翻译让译文丝滑呈现！".into(),
            spans: vec![StyleSpan {
                start: 0,
                end: 4,
                styles: InlineStyle::BOLD.union(InlineStyle::ACCENT),
            }],
        };
        rev.push_partial(&burst);
        assert!(rev.is_active());
        assert!(rev.has_pending());

        let mut frames = Vec::new();
        for _ in 0..30 {
            if let Some(frame) = rev.advance(0.016) {
                frames.push(frame);
            }
            if !rev.has_pending() {
                break;
            }
        }
        assert!(
            frames.len() >= 4,
            "12-char burst should glide across multiple 60fps frames, got {}",
            frames.len()
        );
        // Strictly monotonic reveal ending at exact full burst + preserved span
        for w in frames.windows(2) {
            assert!(w[1].text.chars().count() > w[0].text.chars().count());
        }
        let last = frames.last().unwrap();
        assert_eq!(last.text, burst.text);
        assert_eq!(last.spans, burst.spans);

        // Prefix revision (e.g. Word Card reformatted earlier text) clamps cursor cleanly
        rev.push_partial(&RichText::plain("蓝羽翻译：全新排版已生效"));
        assert!(rev.has_pending());
        while rev.has_pending() {
            let _ = rev.advance(0.016);
        }
        rev.finish(&RichText::plain("蓝羽翻译：全新排版已生效"));
        assert!(!rev.is_active());
        assert!(!rev.has_pending());
    }

    #[test]
    fn fade_curve_and_span_prefix_diff_behave_cleanly() {
        assert_eq!(compute_fade_progress(-0.05, 0.24), 0.0);
        assert_eq!(compute_fade_progress(0.0, 0.24), 0.0);
        let mid = compute_fade_progress(0.12, 0.24);
        assert!(mid > 0.75 && mid < 0.95, "cubic ease-out at 50% should be ~0.875, got {mid}");
        assert_eq!(compute_fade_progress(0.24, 0.24), 1.0);
        assert_eq!(compute_fade_progress(1.0, 0.24), 1.0);

        let s1 = vec![
            StyleSpan { start: 0, end: 4, styles: InlineStyle::BOLD },
            StyleSpan { start: 5, end: 9, styles: InlineStyle::ACCENT },
        ];
        let s2 = vec![
            StyleSpan { start: 0, end: 4, styles: InlineStyle::BOLD },
            StyleSpan { start: 5, end: 12, styles: InlineStyle::ACCENT },
        ];
        assert_eq!(valid_span_prefix_chars(10, &s1, &s2), 5);
        assert_eq!(valid_span_prefix_chars(10, &s1, &s1), 10);
    }

    #[test]
    fn set_visible_false_clears_ws_visible_even_while_parent_is_hidden() {
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, IsWindowVisible, WS_POPUP,
        };

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        // Hidden top-level host window (mimics CompareDialog / VocabDialog / SelectionPopup before ShowWindow)
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                320,
                200,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create hidden host")
        };
        let bx = RichEditBox::create_with_scrollbar(
            parent,
            999,
            true,
            0x1E222B,
            0xF1F5F9,
            "Microsoft YaHei UI",
            11,
            4,
            false,
        )
        .expect("create child richedit");

        // Hide child BEFORE parent is shown
        bx.set_visible(false);
        let style_after_hide = unsafe { GetWindowLongPtrW(bx.hwnd, GWL_STYLE) };
        assert_eq!(
            style_after_hide & (WS_VISIBLE.0 as isize),
            0,
            "WS_VISIBLE must be cleared even when parent is hidden"
        );

        // Once parent becomes visible, child must remain hidden (never leak at 0,0)
        unsafe {
            let _ = ShowWindow(parent, SW_SHOW);
        }
        assert!(
            !unsafe { IsWindowVisible(bx.hwnd).as_bool() },
            "hidden child RichEdit leaked visibly when parent was shown!"
        );

        // Toggling back to visible works cleanly
        bx.set_visible(true);
        assert!(unsafe { IsWindowVisible(bx.hwnd).as_bool() });
        bx.set_visible(false);
        assert!(!unsafe { IsWindowVisible(bx.hwnd).as_bool() });

        unsafe {
            let _ = DestroyWindow(parent);
        }
    }

    #[test]
    fn wheel_step_and_spacing_scale_with_dpi() {
        assert_eq!(compute_wheel_step_px(120, 96), 54);
        assert_eq!(compute_wheel_step_px(-120, 96), -54);
        assert_eq!(compute_wheel_step_px(120, 144), 81);
        assert_eq!(compute_wheel_step_px(120, 192), 108);
        assert_eq!(compute_wheel_step_px(-120, 192), -108);

        assert_eq!(scaled_spacing_px(6, 96), 6);
        assert_eq!(scaled_spacing_px(6, 144), 9);
        assert_eq!(scaled_spacing_px(6, 192), 12);
        assert_eq!(scaled_spacing_px(0, 192), 0);
    }

    #[test]
    fn update_appearance_preserves_inline_spans_and_semantic_colors() {
        use windows::Win32::UI::Controls::RichEdit::EM_GETCHARFORMAT;
        use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, WS_POPUP};

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                360,
                220,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create hidden host")
        };
        let mut bx = RichEditBox::create_with_scrollbar(
            parent,
            998,
            true,
            0x1E222B,
            0xF1F5F9,
            "Microsoft YaHei UI",
            11,
            4,
            false,
        )
        .expect("create child richedit");

        let content = RichText {
            text: "Title Bold Accent Code".into(),
            spans: vec![
                StyleSpan {
                    start: 0,
                    end: 5,
                    styles: InlineStyle::HEADING,
                },
                StyleSpan {
                    start: 6,
                    end: 10,
                    styles: InlineStyle::BOLD.union(InlineStyle::ITALIC),
                },
                StyleSpan {
                    start: 11,
                    end: 17,
                    styles: InlineStyle::ACCENT.union(InlineStyle::UNDERLINE),
                },
                StyleSpan {
                    start: 18,
                    end: 22,
                    styles: InlineStyle::CODE,
                },
            ],
        };
        bx.set_rich_text(&content);

        // Switch theme + font + spacing + custom semantic colors -> spans must survive intact!
        let new_accent = 0x1D4ED8;
        let new_muted = 0x64748B;
        let new_code = 0x0369A1;
        bx.set_semantic_colors(new_accent, new_muted, new_code);
        bx.update_appearance(0xFFFFFF, 0x111827, "Microsoft YaHei UI", 14, 10);

        let query_fmt = |cp: i32| unsafe {
            let cr = CHARRANGE {
                cpMin: cp,
                cpMax: cp + 1,
            };
            SendMessageW(
                bx.hwnd,
                EM_EXSETSEL,
                WPARAM(0),
                LPARAM(&cr as *const CHARRANGE as isize),
            );
            let mut cf = CHARFORMAT2W::default();
            cf.Base.cbSize = std::mem::size_of::<CHARFORMAT2W>() as u32;
            SendMessageW(
                bx.hwnd,
                EM_GETCHARFORMAT,
                WPARAM(SCF_SELECTION as usize),
                LPARAM(&mut cf as *mut CHARFORMAT2W as isize),
            );
            cf
        };

        let heading_cf = query_fmt(1);
        assert_ne!(heading_cf.Base.dwEffects.0 & CFE_BOLD.0, 0, "HEADING bold wiped");
        assert_eq!(
            heading_cf.Base.yHeight,
            (14 + 2) * 20,
            "HEADING font size must scale with updated font_pt"
        );

        let bold_italic_cf = query_fmt(7);
        assert_ne!(bold_italic_cf.Base.dwEffects.0 & CFE_BOLD.0, 0, "BOLD wiped");
        assert_ne!(bold_italic_cf.Base.dwEffects.0 & CFE_ITALIC.0, 0, "ITALIC wiped");

        let accent_cf = query_fmt(12);
        assert_ne!(
            accent_cf.Base.dwEffects.0 & CFE_UNDERLINE.0,
            0,
            "UNDERLINE wiped"
        );
        assert_eq!(
            accent_cf.Base.crTextColor.0,
            rgb_to_colorref(new_accent),
            "ACCENT semantic color must update cleanly on theme switch"
        );

        let code_cf = query_fmt(19);
        assert_eq!(
            code_cf.Base.crTextColor.0,
            rgb_to_colorref(new_code),
            "CODE semantic color must update cleanly on theme switch"
        );

        unsafe {
            let _ = DestroyWindow(parent);
        }
    }

    #[test]
    fn unscrollable_richedit_forwards_mousewheel_to_parent() {
        use std::sync::atomic::{AtomicI32, Ordering};
        use windows::Win32::UI::WindowsAndMessaging::{
            DefWindowProcW, DestroyWindow, RegisterClassExW, WNDCLASSEXW, WS_POPUP,
        };

        static PARENT_WHEEL_DELTA: AtomicI32 = AtomicI32::new(0);
        static TEST_PARENT_CLASS: OnceLock<()> = OnceLock::new();

        unsafe extern "system" fn wheel_test_parent_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            if msg == WM_MOUSEWHEEL {
                let delta = ((wparam.0 >> 16) as i16) as i32;
                PARENT_WHEEL_DELTA.store(delta, Ordering::SeqCst);
                return LRESULT(42);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        TEST_PARENT_CLASS.get_or_init(|| unsafe {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wheel_test_parent_proc),
                hInstance: hinst.into(),
                lpszClassName: w!("BfRichEditWheelForwardHost"),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });

        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BfRichEditWheelForwardHost"),
                w!(""),
                WS_POPUP,
                0,
                0,
                320,
                240,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create wheel host")
        };
        let mut bx = RichEditBox::create_with_scrollbar(
            parent,
            997,
            true,
            0x1E222B,
            0xF1F5F9,
            "Microsoft YaHei UI",
            11,
            4,
            false,
        )
        .expect("create child richedit");
        bx.set_bounds(10, 10, 280, 200);
        bx.set_plain("short");
        assert!(bx.scroll_state().is_none(), "short text must be unscrollable");

        PARENT_WHEEL_DELTA.store(0, Ordering::SeqCst);
        let wp = WPARAM(((-120i16 as u16) as usize) << 16);
        let res = unsafe { SendMessageW(bx.hwnd, WM_MOUSEWHEEL, wp, LPARAM(0)) };
        assert_eq!(res.0, 42, "unscrollable RichEdit must forward WM_MOUSEWHEEL to parent");
        assert_eq!(PARENT_WHEEL_DELTA.load(Ordering::SeqCst), -120);

        unsafe {
            let _ = DestroyWindow(parent);
        }
    }

    #[test]
    fn clear_fade_then_set_plain_prefix_never_inherits_dim_fade_color() {
        use windows::Win32::UI::Controls::RichEdit::EM_GETCHARFORMAT;
        use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, WS_POPUP};

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                400,
                300,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create host parent")
        };

        let bg = 0x1E2128;
        let fg = 0xF1F5F9;
        let mut bx = RichEditBox::create(parent, 996, true, bg, fg, "Microsoft YaHei UI", 11, 4)
            .expect("create richedit");

        // 1. Simulate streaming the opening plain-text prefix before any LaTeX formula arrives:
        //    `set_rich_text_animated` paints the newly revealed chars at 10% dim fade ink.
        let prefix = "使用噪声条件得分网络（NCSN）的连接\n\nSong & Ermon (2019) 提出了基于分数的生成建模方法，其中样本通过使用基于分数匹配估计的数据分";
        bx.set_rich_text_animated(&RichText::plain(prefix), 0.0, false);
        assert!(bx.has_active_fade(), "streaming prefix should enqueue fade cohort");

        // 2. Simulate KaTeX WebView2 taking over mid-stream and calling `clear_fade()` before
        //    the fade cohort finishes settling to `fg`.
        bx.clear_fade();
        assert!(!bx.has_active_fade());

        // 3. Simulate user toggling to「源码」mode after translation completes:
        //    `raw` begins with the exact same `prefix`!
        let full_raw = format!(
            "{prefix}布梯度进行$\\underline{{\\text{{朗之万动力学}}}}$生成。每个样本$\\mathbf{{x}}_s$。"
        );
        bx.set_text_color(fg);
        bx.set_plain(&full_raw);

        let hwnd = bx.hwnd;
        let query_color = |u16_idx: i32| -> u32 {
            unsafe {
                let cr = CHARRANGE {
                    cpMin: u16_idx,
                    cpMax: u16_idx + 1,
                };
                SendMessageW(
                    hwnd,
                    EM_EXSETSEL,
                    WPARAM(0),
                    LPARAM(&cr as *const CHARRANGE as isize),
                );
                let mut cf = CHARFORMAT2W::default();
                cf.Base.cbSize = std::mem::size_of::<CHARFORMAT2W>() as u32;
                SendMessageW(
                    hwnd,
                    EM_GETCHARFORMAT,
                    WPARAM(SCF_SELECTION as usize),
                    LPARAM(&mut cf as *mut CHARFORMAT2W as isize),
                );
                cf.Base.crTextColor.0
            }
        };

        let expected = rgb_to_colorref(fg);
        let prefix_u16: i32 = prefix.chars().map(|c| c.len_utf16() as i32).sum();
        let total_u16: i32 = full_raw.chars().map(|c| c.len_utf16() as i32).sum();

        assert_eq!(
            query_color(0),
            expected,
            "first character in source view must be full crisp ink"
        );
        assert_eq!(
            query_color(prefix_u16 - 1),
            expected,
            "last character of previously-fading prefix must be restored to crisp ink"
        );
        assert_eq!(
            query_color(prefix_u16),
            expected,
            "first character after prefix boundary must not inherit dim fade color"
        );
        assert_eq!(
            query_color(total_u16 - 1),
            expected,
            "trailing character in source view must be full crisp ink"
        );

        // Also verify `finish_fade_immediately` snaps any dim text left after `clear_fade()`
        let other = "取消时的残留译文";
        bx.set_plain("");
        bx.set_rich_text_animated(&RichText::plain(other), 0.0, false);
        bx.clear_fade();
        bx.finish_fade_immediately();
        assert_eq!(
            query_color(0),
            expected,
            "finish_fade_immediately must restore crisp ink even after clear_fade"
        );

        unsafe {
            let _ = DestroyWindow(parent);
        }
    }

    #[test]
    fn scroll_state_cache_avoids_redundant_queries_and_invalidates_on_changes() {
        use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, WS_POPUP};

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                320,
                160,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create host parent")
        };
        let mut bx = RichEditBox::create_with_scrollbar(
            parent,
            995,
            true,
            0x1E222B,
            0xF1F5F9,
            "Microsoft YaHei UI",
            11,
            4,
            false,
        )
        .expect("create subclassed richedit");
        bx.set_bounds(10, 10, 260, 80);
        let long_text = (1..=40)
            .map(|i| format!("Line {i}: scroll state caching verification text"))
            .collect::<Vec<_>>()
            .join("\n");
        bx.set_plain(&long_text);

        bx.scroll_query_count.set(0);
        let first = bx
            .scroll_state()
            .expect("long text in 80px viewport must be scrollable");
        assert_eq!(bx.scroll_query_count.get(), 1);
        assert!(first.max_scroll > 0);
        assert_eq!(first.ratio_top, 0.0);

        // 50 repeated paint-path scroll_state() reads hit the cache with zero Win32 queries.
        for _ in 0..50 {
            let cached = bx.scroll_state().expect("cached scroll state");
            assert_eq!(cached.max_scroll, first.max_scroll);
            assert_eq!(cached.ratio_top, first.ratio_top);
        }
        assert_eq!(
            bx.scroll_query_count.get(),
            1,
            "repeated scroll_state() calls must reuse cache without querying Win32"
        );

        // Wheel scroll through subclass proc invalidates cache and refreshes ratio_top.
        let wheel_down = WPARAM(((-120i16 as u16) as usize) << 16);
        unsafe {
            let _ = SendMessageW(bx.hwnd, WM_MOUSEWHEEL, wheel_down, LPARAM(0));
        }
        let after_wheel = bx.scroll_state().expect("scrollable after wheel");
        assert_eq!(bx.scroll_query_count.get(), 2);
        assert!(
            after_wheel.ratio_top > 0.0,
            "ratio_top should advance after wheel scroll, got {}",
            after_wheel.ratio_top
        );

        // Second read after wheel stays cached.
        let _ = bx.scroll_state();
        assert_eq!(bx.scroll_query_count.get(), 2);

        // Resizing bounds invalidates cache and updates max_scroll.
        bx.set_bounds(10, 10, 260, 140);
        let after_resize = bx.scroll_state().expect("still scrollable after taller bounds");
        assert_eq!(bx.scroll_query_count.get(), 3);
        assert!(after_resize.max_scroll < first.max_scroll);

        // Font/spacing appearance change invalidates cache.
        bx.update_appearance(0x1E222B, 0xF1F5F9, "Microsoft YaHei UI", 16, 8);
        let after_font = bx.scroll_state().expect("scrollable after larger font");
        assert_eq!(bx.scroll_query_count.get(), 4);
        assert!(after_font.max_scroll > after_resize.max_scroll);

        // Text change to short string invalidates cache -> None, and None stays cached too.
        bx.set_plain("short");
        assert!(bx.scroll_state().is_none());
        assert_eq!(bx.scroll_query_count.get(), 5);
        for _ in 0..10 {
            assert!(bx.scroll_state().is_none());
        }
        assert_eq!(bx.scroll_query_count.get(), 5);

        unsafe {
            let _ = DestroyWindow(parent);
        }
    }
}
