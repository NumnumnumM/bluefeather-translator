//! Seamless Win32 RichEdit 4.1 (`MSFTEDIT.DLL`) wrapper embedded inside Direct2D
//! rounded cards: full Chinese IME, undo/redo, rich inline bold/italic/underline spans,
//! O(1) incremental streaming append, and precise height measurement.

use crate::core::rich_text::{InlineStyle, RichText};
use crate::platform::theme::{apply_dark_control_theme, rgb_to_colorref, window_dpi};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::OnceLock;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
use windows::Win32::UI::Controls::RichEdit::{
    CFE_BOLD, CFE_ITALIC, CFE_UNDERLINE, CFM_BOLD, CFM_COLOR, CFM_FACE, CFM_ITALIC, CFM_SIZE,
    CFM_UNDERLINE, CHARFORMAT2W, CHARRANGE, EM_EXSETSEL, EM_GETSCROLLPOS, EM_GETTEXTEX,
    EM_GETTEXTLENGTHEX, EM_REQUESTRESIZE, EM_SETBKGNDCOLOR, EM_SETCHARFORMAT, EM_SETEVENTMASK,
    EM_SETPARAFORMAT, EM_SETSCROLLPOS, EM_SETTEXTEX, ENM_CHANGE, ENM_REQUESTRESIZE,
    EN_REQUESTRESIZE, GETTEXTEX, GETTEXTLENGTHEX, GTL_DEFAULT, GTL_NUMCHARS, PARAFORMAT2,
    PFM_LINESPACING, PFM_SPACEAFTER, REQRESIZE, SCF_ALL, SCF_SELECTION, SETTEXTEX, ST_DEFAULT,
};
use windows::Win32::UI::Controls::{
    EM_GETLINECOUNT, EM_POSFROMCHAR, EM_REPLACESEL, EM_SETMODIFY, EM_SETREADONLY, EM_SETSEL, NMHDR,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, GetClientRect, GetParent, MoveWindow, SendMessageW,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY,
    ES_WANTRETURN, GWLP_WNDPROC, HMENU, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOREDRAW,
    SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_KEYUP,
    WM_LBUTTONUP, WM_MOUSEWHEEL, WM_NCDESTROY, WM_SETREDRAW, WM_SIZE, WM_VSCROLL, WNDPROC,
    WS_CHILD, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

static MSFTEDIT: OnceLock<()> = OnceLock::new();

#[derive(Debug, Clone, Copy)]
pub struct ScrollState {
    pub ratio_top: f32,
    pub ratio_size: f32,
    pub max_scroll: i32,
}

#[derive(Clone, Copy)]
struct SubclassEntry {
    orig_proc: isize,
    font_pt: i32,
    spacing_px: i32,
}

thread_local! {
    static RICH_SUBCLASSES: RefCell<HashMap<isize, SubclassEntry>> = RefCell::new(HashMap::new());
    static MEASURE_REQ_TARGET: Cell<isize> = const { Cell::new(0) };
    static MEASURE_REQ_HEIGHT: Cell<Option<i32>> = const { Cell::new(None) };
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
        let dpi = window_dpi(hwnd) as f32;
        let line_h =
            ((font_pt.clamp(6, 36) as f32 * dpi / 72.0) * 1.45).ceil() as i32 + spacing_px + 4;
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
            .and_then(|b| b.get(&(hwnd.0 as isize)).copied())
    });
    let Some(info) = entry else {
        return LRESULT(0);
    };
    let orig: WNDPROC = Some(std::mem::transmute::<isize, unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>(info.orig_proc));

    match msg {
        WM_NCDESTROY => {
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
                let step = (delta * 54) / 120;
                pt.y = (pt.y - step).clamp(0, st.max_scroll);
                SendMessageW(
                    hwnd,
                    EM_SETSCROLLPOS,
                    WPARAM(0),
                    LPARAM(&pt as *const POINT as isize),
                );
                if let Ok(parent) = GetParent(hwnd) {
                    if !parent.0.is_null() {
                        let _ = InvalidateRect(parent, None, false);
                    }
                }
            }
            return LRESULT(0);
        }
        WM_KEYUP | WM_LBUTTONUP | WM_VSCROLL | WM_SIZE => {
            let res = CallWindowProcW(orig, hwnd, msg, wparam, lparam);
            if let Ok(parent) = GetParent(hwnd) {
                if !parent.0.is_null() {
                    let _ = InvalidateRect(parent, None, false);
                }
            }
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

pub struct RichEditBox {
    pub hwnd: HWND,
    pub read_only: bool,
    last_plain: String,
    has_spans: bool,
    bg_rgb: u32,
    fg_rgb: u32,
    accent_rgb: u32,
    muted_rgb: u32,
    code_rgb: u32,
    compact_spacing: bool,
    font_family: String,
    font_pt: i32,
    spacing_px: i32,
}

fn default_semantic_colors(bg_rgb: u32) -> (u32, u32, u32) {
    let is_dark = ((bg_rgb >> 16) & 0xFF) < 128;
    if is_dark {
        (0x93C5FD, 0x94A3B8, 0x7DD3FC)
    } else {
        (0x1D4ED8, 0x64748B, 0x0369A1)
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
                    RICH_SUBCLASSES.with(|m| {
                        m.borrow_mut().insert(
                            hwnd.0 as isize,
                            SubclassEntry {
                                orig_proc: prev,
                                font_pt,
                                spacing_px,
                            },
                        );
                    });
                }
            }
        }
        let (accent_rgb, muted_rgb, code_rgb) = default_semantic_colors(bg_rgb);
        let bx = Self {
            hwnd,
            read_only,
            last_plain: String::new(),
            has_spans: false,
            bg_rgb,
            fg_rgb,
            accent_rgb,
            muted_rgb,
            code_rgb,
            compact_spacing: false,
            font_family: if font_family.is_empty() {
                "Microsoft YaHei UI".into()
            } else {
                font_family.into()
            },
            font_pt,
            spacing_px,
        };
        bx.apply_style();
        Ok(bx)
    }

    pub fn scroll_state(&self) -> Option<ScrollState> {
        query_scroll_metrics(self.hwnd, self.font_pt, self.spacing_px)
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
            if cur_w != target_w {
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

            let dpi = window_dpi(self.hwnd) as f32;
            let pad_bottom = ((dpi / 96.0) * 6.0).round() as i32;
            if let Some(rh) = req_h {
                return Some((rh + pad_bottom).max(16));
            }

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
            let line_h =
                ((self.font_pt.clamp(6, 36) as f32 * dpi / 72.0) * 1.45).ceil() as i32
                    + self.spacing_px
                    + 4;
            if p1.y >= p0.y {
                Some((p1.y - p0.y + line_h + pad_bottom).max(16))
            } else {
                let lines = SendMessageW(self.hwnd, EM_GETLINECOUNT, WPARAM(0), LPARAM(0)).0 as i32;
                Some((lines.max(1) * line_h + pad_bottom).max(16))
            }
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
            let step = (delta * 54) / 120;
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
            true
        }
    }

    pub fn set_bounds(&self, x: i32, y: i32, w: i32, h: i32) {
        unsafe {
            let _ = MoveWindow(self.hwnd, x, y, w.max(1), h.max(1), true);
        }
    }

    pub fn set_visible(&self, visible: bool) {
        unsafe {
            let _ = ShowWindow(self.hwnd, if visible { SW_SHOW } else { SW_HIDE });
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
        {
            return;
        }
        self.bg_rgb = bg_rgb;
        self.fg_rgb = fg_rgb;
        let (accent_rgb, muted_rgb, code_rgb) = default_semantic_colors(bg_rgb);
        self.accent_rgb = accent_rgb;
        self.muted_rgb = muted_rgb;
        self.code_rgb = code_rgb;
        self.font_family = fam.to_string();
        self.font_pt = font_pt;
        self.spacing_px = spacing_px;
        RICH_SUBCLASSES.with(|m| {
            if let Some(entry) = m.borrow_mut().get_mut(&(self.hwnd.0 as isize)) {
                entry.font_pt = font_pt;
                entry.spacing_px = spacing_px;
            }
        });
        self.apply_style();
    }

    pub fn set_semantic_colors(&mut self, accent_rgb: u32, muted_rgb: u32, code_rgb: u32) {
        self.accent_rgb = accent_rgb;
        self.muted_rgb = muted_rgb;
        self.code_rgb = code_rgb;
    }

    pub fn set_compact_spacing(&mut self, compact: bool) {
        if self.compact_spacing == compact {
            return;
        }
        self.compact_spacing = compact;
        self.apply_style();
    }

    pub fn set_text_color(&mut self, fg_rgb: u32) {
        if self.fg_rgb == fg_rgb {
            return;
        }
        self.fg_rgb = fg_rgb;
        self.apply_style();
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
            cf.Base.dwMask = CFM_FACE | CFM_SIZE | CFM_COLOR | CFM_BOLD | CFM_ITALIC | CFM_UNDERLINE;
            cf.Base.yHeight = self.font_pt.clamp(6, 36) * 20; // twips
            cf.Base.crTextColor = COLORREF(rgb_to_colorref(self.fg_rgb));
            cf.Base.dwEffects = windows::Win32::UI::Controls::RichEdit::CFE_EFFECTS(0);
            let face_u16: Vec<u16> = self.font_family.encode_utf16().collect();
            let copy_len = face_u16.len().min(cf.Base.szFaceName.len() - 1);
            cf.Base.szFaceName[..copy_len].copy_from_slice(&face_u16[..copy_len]);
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

    /// Set full `RichText` with O(1) incremental append optimization during streaming!
    pub fn set_rich_text(&mut self, content: &RichText) {
        let normalized = content.text.replace("\r\n", "\n").replace('\r', "\n");

        // O(1) streaming fast path: plain text growing monotonically
        if content.spans.is_empty()
            && !self.has_spans
            && !self.last_plain.is_empty()
            && normalized.starts_with(&self.last_plain)
        {
            let suffix = &normalized[self.last_plain.len()..];
            if !suffix.is_empty() {
                unsafe {
                    if self.read_only {
                        SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(0), LPARAM(0));
                    }
                    let end = CHARRANGE { cpMin: -1, cpMax: -1 };
                    SendMessageW(self.hwnd, EM_EXSETSEL, WPARAM(0), LPARAM(&end as *const CHARRANGE as isize));
                    let wide = HSTRING::from(suffix);
                    SendMessageW(self.hwnd, EM_REPLACESEL, WPARAM(0), LPARAM(wide.as_ptr() as isize));
                    if self.read_only {
                        SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(1), LPARAM(0));
                    }
                }
                self.last_plain = normalized;
            }
            return;
        }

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
                // Convert Unicode scalar offsets to UTF-16 code unit offsets for RichEdit
                let mut utf16_map: Vec<i32> = Vec::with_capacity(normalized.chars().count() + 1);
                let mut u16_pos = 0i32;
                for ch in normalized.chars() {
                    utf16_map.push(u16_pos);
                    u16_pos += ch.len_utf16() as i32;
                }
                utf16_map.push(u16_pos);

                for sp in &content.spans {
                    let s = *utf16_map.get(sp.start).unwrap_or(&u16_pos);
                    let e = *utf16_map.get(sp.end).unwrap_or(&u16_pos);
                    if s >= e {
                        continue;
                    }
                    let cr = CHARRANGE { cpMin: s, cpMax: e };
                    SendMessageW(self.hwnd, EM_EXSETSEL, WPARAM(0), LPARAM(&cr as *const CHARRANGE as isize));
                    let mut cf = CHARFORMAT2W::default();
                    cf.Base.cbSize = std::mem::size_of::<CHARFORMAT2W>() as u32;
                    let mut mask = CFM_BOLD | CFM_ITALIC | CFM_UNDERLINE;
                    let mut eff = 0u32;
                    if sp.styles.contains(InlineStyle::BOLD) || sp.styles.contains(InlineStyle::HEADING) {
                        eff |= CFE_BOLD.0;
                    }
                    if sp.styles.contains(InlineStyle::ITALIC) {
                        eff |= CFE_ITALIC.0;
                    }
                    if sp.styles.contains(InlineStyle::UNDERLINE) {
                        eff |= CFE_UNDERLINE.0;
                    }
                    if sp.styles.contains(InlineStyle::HEADING) {
                        mask |= CFM_SIZE;
                        cf.Base.yHeight = (self.font_pt + 2).clamp(8, 36) * 20;
                    }
                    if sp.styles.contains(InlineStyle::ACCENT) {
                        mask |= CFM_COLOR;
                        cf.Base.crTextColor = COLORREF(rgb_to_colorref(self.accent_rgb));
                    } else if sp.styles.contains(InlineStyle::MUTED) {
                        mask |= CFM_COLOR;
                        cf.Base.crTextColor = COLORREF(rgb_to_colorref(self.muted_rgb));
                    } else if sp.styles.contains(InlineStyle::CODE) {
                        mask |= CFM_COLOR;
                        cf.Base.crTextColor = COLORREF(rgb_to_colorref(self.code_rgb));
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
                let home = CHARRANGE { cpMin: 0, cpMax: 0 };
                SendMessageW(self.hwnd, EM_EXSETSEL, WPARAM(0), LPARAM(&home as *const CHARRANGE as isize));
            }
            SendMessageW(self.hwnd, EM_SETMODIFY, WPARAM(0), LPARAM(0));
            if self.read_only {
                SendMessageW(self.hwnd, EM_SETREADONLY, WPARAM(1), LPARAM(0));
            }
            if batch_redraw {
                SendMessageW(self.hwnd, WM_SETREDRAW, WPARAM(1), LPARAM(0));
                let _ = InvalidateRect(self.hwnd, None, true);
            }
        }
        self.last_plain = normalized;
        self.has_spans = !content.spans.is_empty();
    }

    pub fn set_plain(&mut self, text: &str) {
        self.set_rich_text(&RichText::plain(text));
    }

    pub fn select_all(&self) {
        unsafe {
            SendMessageW(self.hwnd, EM_SETSEL, WPARAM(0), LPARAM(-1));
        }
    }

    pub fn reposition_noactivate(&self, r: RECT) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND::default(),
                r.left,
                r.top,
                (r.right - r.left).max(1),
                (r.bottom - r.top).max(1),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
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
}
