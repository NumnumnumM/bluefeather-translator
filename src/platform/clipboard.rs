//! Win32 clipboard rich HTML (`CF_HTML`) + `CF_UNICODETEXT` encoding/decoding,
//! lossless clipboard backup/restore, and `SendInput` Ctrl+C foreground selection capture.

use crate::core::backend::{unescape_xml_text, MAX_DOCUMENT_CHARS};
use crate::core::rich_text::{char_range_to_bytes, InlineStyle, RichText, StyleSpan};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{
    GetLastError, GlobalFree, SetLastError, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WIN32_ERROR,
    WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CopyEnhMetaFileW, DeleteEnhMetaFile, DeleteMetaFile, DeleteObject, HENHMETAFILE, HGDIOBJ,
    HMETAFILE,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, EnumClipboardFormats,
    GetClipboardData, GetClipboardFormatNameW, GetClipboardOwner, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{OleDuplicateData, CLIPBOARD_FORMAT};

#[repr(C)]
struct MetafilePict {
    mm: i32,
    x_ext: i32,
    y_ext: i32,
    h_mf: HMETAFILE,
}
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetWindowThreadProcessId, MsgWaitForMultipleObjects, PeekMessageW, RegisterClassExW,
    HWND_MESSAGE, MSG, PM_REMOVE, QS_ALLINPUT, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLIPBOARDUPDATE,
    WM_RENDERALLFORMATS, WM_RENDERFORMAT, WNDCLASSEXW,
};

const CF_TEXT: u32 = 1;
const CF_BITMAP: u32 = 2;
const CF_METAFILEPICT: u32 = 3;
const CF_OEMTEXT: u32 = 7;
const CF_DIB: u32 = 8;
const CF_PALETTE: u32 = 9;
const CF_UNICODETEXT: u32 = 13;
const CF_ENHMETAFILE: u32 = 14;
const CF_LOCALE: u32 = 16;
const CF_DIBV5: u32 = 17;
const CF_OWNERDISPLAY: u32 = 0x0080;
const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
const MAX_SILENT_BACKUP_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENCODED_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_CLIPBOARD_IMAGE_DIM: i32 = 8192;
const BI_RGB_U32: u32 = 0;
const BI_BITFIELDS_U32: u32 = 3;
const BI_ALPHABITFIELDS_U32: u32 = 6;

static CF_HTML_ID: OnceLock<u32> = OnceLock::new();
static CF_PNG_ID: OnceLock<u32> = OnceLock::new();
static CF_IMAGE_PNG_ID: OnceLock<u32> = OnceLock::new();
static CF_JFIF_ID: OnceLock<u32> = OnceLock::new();
static CF_IMAGE_JPEG_ID: OnceLock<u32> = OnceLock::new();
static CF_EXCLUDE_MONITOR_ID: OnceLock<u32> = OnceLock::new();
static CF_CAN_INCLUDE_HISTORY_ID: OnceLock<u32> = OnceLock::new();
static CF_CAN_UPLOAD_CLOUD_ID: OnceLock<u32> = OnceLock::new();
static HELPER_CLASS_REGISTERED: OnceLock<bool> = OnceLock::new();

fn cf_html() -> u32 {
    *CF_HTML_ID.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("HTML Format")) })
}

fn cf_png() -> u32 {
    *CF_PNG_ID.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("PNG")) })
}

fn cf_image_png() -> u32 {
    *CF_IMAGE_PNG_ID.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("image/png")) })
}

fn cf_jfif() -> u32 {
    *CF_JFIF_ID.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("JFIF")) })
}

fn cf_image_jpeg() -> u32 {
    *CF_IMAGE_JPEG_ID.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("image/jpeg")) })
}

fn cf_exclude_monitor() -> u32 {
    *CF_EXCLUDE_MONITOR_ID.get_or_init(|| unsafe {
        RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"))
    })
}

fn cf_can_include_history() -> u32 {
    *CF_CAN_INCLUDE_HISTORY_ID
        .get_or_init(|| unsafe { RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")) })
}

fn cf_can_upload_cloud() -> u32 {
    *CF_CAN_UPLOAD_CLOUD_ID
        .get_or_init(|| unsafe { RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")) })
}

/// Returns `true` if `exe_name` belongs to a Windows terminal emulator where synthesizing
/// `Ctrl+C` would send `SIGINT` and terminate running foreground commands.
pub fn is_terminal_process_name(exe_name: &str) -> bool {
    matches!(
        exe_name.trim().to_ascii_lowercase().as_str(),
        "windowsterminal.exe"
            | "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "conhost.exe"
            | "mintty.exe"
    )
}

unsafe fn set_clipboard_exclusion_markers() {
    let zero_dword = 0u32.to_le_bytes();
    for fmt in [
        cf_exclude_monitor(),
        cf_can_include_history(),
        cf_can_upload_cloud(),
    ] {
        if fmt == 0 {
            continue;
        }
        if let Ok(h) = alloc_global(&zero_dword) {
            if SetClipboardData(fmt, HANDLE(h.0)).is_err() {
                let _ = GlobalFree(h);
            }
        }
    }
}

fn is_exclusion_marker_format(fmt: u32) -> bool {
    fmt != 0
        && (fmt == cf_exclude_monitor()
            || fmt == cf_can_include_history()
            || fmt == cf_can_upload_cloud())
}

// ---------------------------------------------------------------------------
// CF_HTML Encoder / Decoder (1:1 parity with rich_clipboard.py)
// ---------------------------------------------------------------------------

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
    for ch in norm.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' => out.push_str("<br>"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn encode_cf_html(content: &RichText) -> Vec<u8> {
    let mut frag = String::from(r#"<div style="white-space:pre-wrap">"#);
    let mut prev = 0usize;
    let total = content.char_len();
    for sp in &content.spans {
        let (b0, b1) = char_range_to_bytes(&content.text, prev, sp.start);
        frag.push_str(&escape_html(&content.text[b0..b1]));
        let mut tags: Vec<&str> = Vec::new();
        if sp.styles.contains(InlineStyle::BOLD) {
            tags.push("b");
        }
        if sp.styles.contains(InlineStyle::ITALIC) {
            tags.push("i");
        }
        if sp.styles.contains(InlineStyle::UNDERLINE) {
            tags.push("u");
        }
        for t in &tags {
            frag.push('<');
            frag.push_str(t);
            frag.push('>');
        }
        let (s0, s1) = char_range_to_bytes(&content.text, sp.start, sp.end);
        frag.push_str(&escape_html(&content.text[s0..s1]));
        for t in tags.iter().rev() {
            frag.push_str("</");
            frag.push_str(t);
            frag.push('>');
        }
        prev = sp.end;
    }
    let (tb, _) = char_range_to_bytes(&content.text, prev, total);
    frag.push_str(&escape_html(&content.text[tb..]));
    frag.push_str("</div>");

    let prefix = b"<!doctype html><html><body><!--StartFragment-->";
    let suffix = b"<!--EndFragment--></body></html>";
    let header_len =
        "Version:1.0\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n"
            .len();
    let start_html = header_len;
    let start_frag = start_html + prefix.len();
    let end_frag = start_frag + frag.len();
    let end_html = end_frag + suffix.len();
    let header = format!(
        "Version:1.0\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_frag:010}\r\nEndFragment:{end_frag:010}\r\n"
    );
    let mut out = Vec::with_capacity(end_html + 1);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(prefix);
    out.extend_from_slice(frag.as_bytes());
    out.extend_from_slice(suffix);
    out.push(0);
    out
}

pub fn decode_cf_html(data: &[u8], plain_text: &str) -> RichText {
    if data.is_empty()
        || plain_text.is_empty()
        || data.len() > MAX_HTML_BYTES
        || plain_text.len() > 64 * 1024
    {
        return RichText::plain(plain_text);
    }
    let header_scan = &data[..data.len().min(16 * 1024)];
    let header_str = String::from_utf8_lossy(header_scan);
    let mut start_html: Option<usize> = None;
    let mut start_frag: Option<usize> = None;
    let mut end_frag: Option<usize> = None;
    for line in header_str.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim().parse::<isize>().ok().filter(|&n| n >= 0).map(|n| n as usize);
            match k.as_str() {
                "starthtml" if start_html.is_none() => start_html = v,
                "startfragment" if start_frag.is_none() => start_frag = v,
                "endfragment" if end_frag.is_none() => end_frag = v,
                _ => {}
            }
        }
    }
    let (sf, ef) = match (start_frag, end_frag) {
        (Some(s), Some(e)) if s <= e && e <= data.len() => (s, e),
        _ => return RichText::plain(plain_text),
    };
    let mut parser = MiniHtmlParser::new();
    if let Some(sh) = start_html {
        if sh < sf {
            if let Ok(pre) = std::str::from_utf8(&data[sh..sf]) {
                parser.feed(pre, false);
            }
        }
    }
    let Ok(frag) = std::str::from_utf8(&data[sf..ef]) else {
        return RichText::plain(plain_text);
    };
    parser.feed(frag, true);
    let spans = align_html_spans(&parser.parts, plain_text);
    RichText::new(plain_text, spans)
}

struct MiniHtmlParser {
    stack: Vec<(String, InlineStyle, bool)>,
    parts: Vec<(String, InlineStyle)>,
}

impl MiniHtmlParser {
    fn new() -> Self {
        Self {
            stack: vec![(String::new(), InlineStyle::NONE, false)],
            parts: Vec::new(),
        }
    }

    fn feed(&mut self, html: &str, include_text: bool) {
        let mut i = 0;
        let bytes = html.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'<' {
                if html[i..].starts_with("<!--") {
                    i = html[i + 4..].find("-->").map_or(bytes.len(), |p| i + 4 + p + 3);
                    continue;
                }
                let Some(close_rel) = html[i + 1..].find('>') else {
                    break;
                };
                let raw_tag = html[i + 1..i + 1 + close_rel].trim();
                i += close_rel + 2;
                if raw_tag.is_empty() || raw_tag.starts_with('!') || raw_tag.starts_with('?') {
                    continue;
                }
                if let Some(end_name) = raw_tag.strip_prefix('/') {
                    let name = end_name
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if let Some(pos) = self.stack.iter().rposition(|(t, _, _)| *t == name) {
                        if pos > 0 {
                            self.stack.truncate(pos);
                        }
                    }
                    if is_block_tag(&name) && include_text && !self.stack.last().unwrap().2 {
                        self.parts.push(("\n".into(), InlineStyle::NONE));
                    }
                } else {
                    let self_closing = raw_tag.ends_with('/');
                    let inner = raw_tag.trim_end_matches('/').trim();
                    let name_end = inner
                        .find(|c: char| c.is_whitespace())
                        .unwrap_or(inner.len());
                    let name = inner[..name_end].to_ascii_lowercase();
                    let attrs = &inner[name_end..];
                    let cur_style = self.stack.last().unwrap().1;
                    let cur_hidden = self.stack.last().unwrap().2;
                    if name == "br" {
                        if include_text && !cur_hidden {
                            self.parts.push(("\n".into(), cur_style));
                        }
                        continue;
                    }
                    if is_block_tag(&name) && include_text && !cur_hidden {
                        self.parts.push(("\n".into(), InlineStyle::NONE));
                    }
                    if self_closing || is_void_tag(&name) || self.stack.len() >= 128 {
                        continue;
                    }
                    let css = extract_style_attr(attrs);
                    let style = compute_tag_style(&name, &css, cur_style);
                    let hidden = cur_hidden
                        || matches!(name.as_str(), "head" | "script" | "style" | "template")
                        || css.contains("display:none")
                        || css.contains("display: none");
                    self.stack.push((name, style, hidden));
                }
            } else {
                let next_lt = html[i..].find('<').map_or(bytes.len(), |p| i + p);
                if include_text && !self.stack.last().unwrap().2 {
                    let text = unescape_xml_text(&html[i..next_lt]);
                    if !text.is_empty() {
                        self.parts.push((text, self.stack.last().unwrap().1));
                    }
                }
                i = next_lt;
            }
        }
    }
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "address" | "blockquote" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            | "li" | "ol" | "p" | "pre" | "section" | "table" | "td" | "th" | "tr" | "ul"
    )
}

fn is_void_tag(name: &str) -> bool {
    matches!(
        name,
        "area" | "base" | "br" | "col" | "embed" | "hr" | "img" | "input" | "link" | "meta"
            | "param" | "source" | "track" | "wbr"
    )
}

fn extract_style_attr(attrs: &str) -> String {
    let lower = attrs.to_ascii_lowercase();
    let Some(pos) = lower.find("style=") else {
        return String::new();
    };
    let rest = &attrs[pos + 6..].trim_start();
    if let Some(q) = rest.chars().next().filter(|&c| c == '"' || c == '\'') {
        if let Some(end) = rest[1..].find(q) {
            return rest[1..1 + end].to_ascii_lowercase();
        }
    }
    String::new()
}

fn compute_tag_style(tag: &str, css: &str, inherited: InlineStyle) -> InlineStyle {
    let mut st = inherited;
    match tag {
        "b" | "strong" => st = st.union(InlineStyle::BOLD),
        "i" | "em" => st = st.union(InlineStyle::ITALIC),
        "u" | "ins" => st = st.union(InlineStyle::UNDERLINE),
        _ => {}
    }
    for decl in css.split(';') {
        let Some((k, v)) = decl.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.split("!important").next().unwrap_or("").trim();
        match key {
            "font-weight" => {
                if val == "bold" || val == "bolder" || val.parse::<u32>().is_ok_and(|w| w >= 600) {
                    st = st.union(InlineStyle::BOLD);
                } else if val == "normal" || val == "lighter" || val.parse::<u32>().is_ok() {
                    st = st.difference(InlineStyle::BOLD);
                }
            }
            "font-style" => {
                if val == "italic" || val.starts_with("oblique") {
                    st = st.union(InlineStyle::ITALIC);
                } else if val == "normal" {
                    st = st.difference(InlineStyle::ITALIC);
                }
            }
            "text-decoration" | "text-decoration-line"
                if val.split_whitespace().any(|w| w == "underline") => {
                    st = st.union(InlineStyle::UNDERLINE);
                }
            _ => {}
        }
    }
    st
}

fn comparison_units(text: &str) -> Vec<(char, usize, usize)> {
    // Each unit is (representative char: ' ' for any whitespace run, char_start, char_end)
    let mut units = Vec::new();
    let mut ws_start: Option<usize> = None;
    let mut ci = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if ws_start.is_none() {
                ws_start = Some(ci);
            }
        } else {
            if let Some(ws) = ws_start.take() {
                units.push((' ', ws, ci));
            }
            units.push((ch, ci, ci + 1));
        }
        ci += 1;
    }
    if let Some(ws) = ws_start {
        units.push((' ', ws, ci));
    }
    if units.first().is_some_and(|u| u.0 == ' ') {
        units.remove(0);
    }
    if units.last().is_some_and(|u| u.0 == ' ') {
        units.pop();
    }
    units
}

fn align_html_spans(parts: &[(String, InlineStyle)], plain_text: &str) -> Vec<StyleSpan> {
    let mut html_text = String::new();
    let mut styles_by_char: Vec<InlineStyle> = Vec::new();
    for (txt, st) in parts {
        html_text.push_str(txt);
        for _ in txt.chars() {
            styles_by_char.push(*st);
        }
    }
    if html_text.len() > 64 * 1024 {
        return Vec::new();
    }
    let hu = comparison_units(&html_text);
    let pu = comparison_units(plain_text);
    if hu.len() != pu.len() || hu.iter().zip(&pu).any(|(a, b)| a.0 != b.0) {
        return Vec::new();
    }
    let mut spans: Vec<StyleSpan> = Vec::new();
    for (&(_, hs, he), &(_, ps, pe)) in hu.iter().zip(&pu) {
        let st = styles_by_char[hs];
        if st.is_empty() || styles_by_char[hs + 1..he].iter().any(|&s| s != st) {
            continue;
        }
        if let Some(last) = spans.last_mut() {
            if last.end == ps && last.styles == st {
                last.end = pe;
                continue;
            }
        }
        spans.push(StyleSpan::new(ps, pe, st));
    }
    spans
}

// ---------------------------------------------------------------------------
// Thread-local HWND_MESSAGE Clipboard Helper (WM_CLIPBOARDUPDATE + WM_RENDERFORMAT)
// ---------------------------------------------------------------------------

struct ClipboardHelperWindow {
    hwnd: HWND,
}

impl Drop for ClipboardHelperWindow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

thread_local! {
    static CLIPBOARD_HELPER_WINDOW: RefCell<Option<ClipboardHelperWindow>> = const { RefCell::new(None) };
    static CLIPBOARD_UPDATED: Cell<bool> = const { Cell::new(false) };
    static RENDER_CONSUMED: Cell<bool> = const { Cell::new(false) };
    static PENDING_RENDER_UTF16: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn clipboard_helper_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            CLIPBOARD_UPDATED.with(|flag| flag.set(true));
            LRESULT(0)
        }
        WM_RENDERFORMAT => {
            if wparam.0 as u32 == CF_UNICODETEXT {
                PENDING_RENDER_UTF16.with(|slot| {
                    if let Ok(guard) = slot.try_borrow() {
                        if let Some(ref bytes) = *guard {
                            if let Ok(h) = alloc_global(bytes) {
                                if SetClipboardData(CF_UNICODETEXT, HANDLE(h.0)).is_err() {
                                    let _ = GlobalFree(h);
                                }
                            }
                        }
                    }
                });
                RENDER_CONSUMED.with(|flag| flag.set(true));
            }
            LRESULT(0)
        }
        WM_RENDERALLFORMATS => {
            let rendered_bytes = PENDING_RENDER_UTF16.with(|slot| {
                slot.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().cloned())
            });
            if let Some(bytes) = rendered_bytes {
                if OpenClipboard(hwnd).is_ok() {
                    if let Ok(h) = alloc_global(&bytes) {
                        if SetClipboardData(CF_UNICODETEXT, HANDLE(h.0)).is_err() {
                            let _ = GlobalFree(h);
                        }
                    }
                    let _ = CloseClipboard();
                }
                RENDER_CONSUMED.with(|flag| flag.set(true));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn ensure_clipboard_helper_hwnd() -> HWND {
    CLIPBOARD_HELPER_WINDOW.with(|cell| {
        if let Ok(guard) = cell.try_borrow() {
            if let Some(ref win) = *guard {
                if !win.hwnd.0.is_null() {
                    return win.hwnd;
                }
            }
        }
        let class_name = w!("BluefeatherClipboardHelper");
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let _ = HELPER_CLASS_REGISTERED.get_or_init(|| unsafe {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(clipboard_helper_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassExW(&wc) != 0
        });
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!(""),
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
            .unwrap_or_default()
        };
        if !hwnd.0.is_null() {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                *guard = Some(ClipboardHelperWindow { hwnd });
            }
        }
        hwnd
    })
}

/// Resolve a valid non-NULL Win32 owner HWND for `OpenClipboard` (using the thread-local
/// `HWND_MESSAGE` helper window whenever callers pass `HWND::default()`).
fn resolve_clipboard_owner(owner_hwnd: HWND) -> HWND {
    if !owner_hwnd.0.is_null() {
        owner_hwnd
    } else {
        ensure_clipboard_helper_hwnd()
    }
}

struct ClipboardListenerGuard {
    hwnd: HWND,
    registered: bool,
}

impl ClipboardListenerGuard {
    fn register(hwnd: HWND) -> Self {
        CLIPBOARD_UPDATED.with(|f| f.set(false));
        let registered = !hwnd.0.is_null()
            && unsafe { AddClipboardFormatListener(hwnd) }.is_ok();
        Self { hwnd, registered }
    }
}

impl Drop for ClipboardListenerGuard {
    fn drop(&mut self) {
        if self.registered {
            unsafe {
                let _ = RemoveClipboardFormatListener(self.hwnd);
            }
        }
    }
}

struct DelayedRenderGuard;

impl DelayedRenderGuard {
    fn arm(utf16_bytes: Vec<u8>) -> Self {
        RENDER_CONSUMED.with(|f| f.set(false));
        PENDING_RENDER_UTF16.with(|slot| {
            if let Ok(mut g) = slot.try_borrow_mut() {
                *g = Some(utf16_bytes);
            }
        });
        Self
    }
}

impl Drop for DelayedRenderGuard {
    fn drop(&mut self) {
        PENDING_RENDER_UTF16.with(|slot| {
            if let Ok(mut g) = slot.try_borrow_mut() {
                *g = None;
            }
        });
    }
}

/// Wait on the Win32 message queue up to `timeout_ms` and dispatch any queued messages for
/// the thread-local helper window (`WM_CLIPBOARDUPDATE` / `WM_RENDERFORMAT`).
fn wait_and_pump_helper_messages(helper_hwnd: HWND, timeout_ms: u32) {
    unsafe {
        let mut msg = MSG::default();
        let mut pumped = false;
        while PeekMessageW(&mut msg, helper_hwnd, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&msg);
            pumped = true;
        }
        if pumped || timeout_ms == 0 {
            return;
        }
        let _ = MsgWaitForMultipleObjects(None, false, timeout_ms, QS_ALLINPUT);
        while PeekMessageW(&mut msg, helper_hwnd, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&msg);
        }
    }
}

/// Returns `true` when `fmt` is an OS auto-synthesized clipboard format that Windows
/// transparently regenerates on paste from a higher-fidelity canonical format already
/// present in `available_formats` (avoiding 3x ~100MB 4K DIB/BITMAP duplication).
pub fn should_skip_synthesized_clipboard_format(fmt: u32, available_formats: &[u32]) -> bool {
    let has_unicode = available_formats.contains(&CF_UNICODETEXT);
    let has_dibv5 = available_formats.contains(&CF_DIBV5);
    let has_dib = available_formats.contains(&CF_DIB);
    match fmt {
        CF_TEXT | CF_OEMTEXT | CF_LOCALE => has_unicode,
        CF_DIB => has_dibv5,
        CF_BITMAP | CF_PALETTE => has_dibv5 || has_dib,
        _ => false,
    }
}

/// Returns `true` when a registered clipboard format name belongs to heavy delayed-render
/// Office / OLE formats (Excel, Word, PowerShell/Photoshop OLE objects) where calling
/// `GetClipboardData` during silent hover capture could stall the source app for >500ms.
pub fn is_heavy_ole_format_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "embed source"
            | "embedded object"
            | "object descriptor"
            | "link source"
            | "link source descriptor"
            | "biff12"
            | "biff8"
            | "xml spreadsheet"
            | "ole private data"
    )
}

fn clipboard_format_name(fmt: u32) -> Option<String> {
    if fmt < 0xC000 {
        return None;
    }
    let mut buf = [0u16; 128];
    let len = unsafe { GetClipboardFormatNameW(fmt, &mut buf) };
    if len <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

// ---------------------------------------------------------------------------
// Win32 Clipboard Read / Write & Backup / Restore
// ---------------------------------------------------------------------------

fn open_clipboard_retry(hwnd: HWND) -> Result<(), String> {
    let effective = resolve_clipboard_owner(hwnd);
    for attempt in 0..10 {
        if unsafe { OpenClipboard(effective) }.is_ok() {
            return Ok(());
        }
        if attempt < 2 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_millis(if attempt < 5 { 4 } else { 10 }));
        }
    }
    Err("剪贴板正被其他程序占用，请重试。".into())
}

fn alloc_global(bytes: &[u8]) -> Result<HGLOBAL, String> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len())
            .map_err(|_| "无法分配剪贴板内存。".to_string())?;
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            let _ = GlobalFree(h);
            return Err("无法锁定剪贴板内存。".into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(h);
        Ok(h)
    }
}

fn copy_formatted_text_internal(
    hwnd: HWND,
    content: &RichText,
    exclude_from_history: bool,
) -> Result<(), String> {
    let mut wide: Vec<u16> = content
        .text
        .replace("\r\n", "\n")
        .replace('\n', "\r\n")
        .encode_utf16()
        .collect();
    wide.push(0);
    let wide_bytes =
        unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };

    open_clipboard_retry(hwnd)?;
    let res = (|| -> Result<(), String> {
        unsafe {
            EmptyClipboard().map_err(|_| "无法清空剪贴板。".to_string())?;
            let h_text = alloc_global(wide_bytes)?;
            if SetClipboardData(CF_UNICODETEXT, HANDLE(h_text.0)).is_err() {
                let _ = GlobalFree(h_text);
                return Err("写入纯文本到剪贴板失败。".into());
            }
            if !content.spans.is_empty() {
                let html = encode_cf_html(content);
                let h_html = alloc_global(&html)?;
                if SetClipboardData(cf_html(), HANDLE(h_html.0)).is_err() {
                    let _ = GlobalFree(h_html);
                }
            }
            if exclude_from_history {
                set_clipboard_exclusion_markers();
            }
        }
        Ok(())
    })();
    unsafe {
        let _ = CloseClipboard();
    }
    res
}

pub fn copy_formatted_text(hwnd: HWND, content: &RichText) -> Result<(), String> {
    copy_formatted_text_internal(hwnd, content, false)
}

/// Write temporary clipboard text tagged with Windows clipboard-history / cloud-sync exclusion
/// markers (`ExcludeClipboardContentFromMonitorProcessing`, `CanIncludeInClipboardHistory = 0`,
/// `CanUploadToCloudClipboard = 0`) so transient operations never pollute `Win+V`.
pub fn copy_formatted_text_ephemeral(hwnd: HWND, content: &RichText) -> Result<(), String> {
    copy_formatted_text_internal(hwnd, content, true)
}

fn display_format_kind(fmt: u32) -> u32 {
    match fmt {
        0x0082 => CF_BITMAP,
        0x0083 => CF_METAFILEPICT,
        0x008E => CF_ENHMETAFILE,
        _ => fmt,
    }
}

fn free_duplicate(fmt: u32, handle: HANDLE) {
    unsafe {
        match display_format_kind(fmt) {
            CF_BITMAP | CF_PALETTE => {
                let _ = DeleteObject(HGDIOBJ(handle.0));
            }
            CF_ENHMETAFILE => {
                let _ = DeleteEnhMetaFile(HENHMETAFILE(handle.0));
            }
            CF_METAFILEPICT => {
                let hg = HGLOBAL(handle.0);
                let ptr = GlobalLock(hg);
                if !ptr.is_null() {
                    let mfp = &*(ptr as *const MetafilePict);
                    let _ = DeleteMetaFile(mfp.h_mf);
                    let _ = GlobalUnlock(hg);
                }
                let _ = GlobalFree(hg);
            }
            _ => {
                let _ = GlobalFree(HGLOBAL(handle.0));
            }
        }
    }
}

fn backup_clipboard() -> Result<HashMap<u32, HANDLE>, String> {
    backup_clipboard_internal(false)
}

fn backup_clipboard_internal(silent_guard: bool) -> Result<HashMap<u32, HANDLE>, String> {
    // Pass 1: enumerate format IDs only (zero delayed rendering triggered).
    let mut formats = Vec::new();
    let mut fmt = 0u32;
    loop {
        unsafe {
            SetLastError(WIN32_ERROR(0));
            fmt = EnumClipboardFormats(fmt);
            if fmt == 0 {
                if GetLastError().0 != 0 {
                    return Err("无法读取原剪贴板内容，请再试一次。".into());
                }
                break;
            }
            formats.push(fmt);
        }
    }

    // In silent hover fallback mode, abort cleanly if heavy delayed-render OLE formats
    // (e.g. Excel workbooks / embedded OLE objects) are on the clipboard so we never stall them.
    if silent_guard {
        for &f in &formats {
            if let Some(name) = clipboard_format_name(f) {
                if is_heavy_ole_format_name(&name) {
                    return Err("剪贴板包含重型 OLE 对象，跳过静默复制。".into());
                }
            }
        }
    }

    let mut duplicates = HashMap::new();
    let mut total_silent_bytes: usize = 0;
    for &fmt in &formats {
        unsafe {
            // Skip owner-display, private app formats, transient history-exclusion markers,
            // and OS auto-synthesized formats (Windows regenerates them on paste).
            if fmt == CF_OWNERDISPLAY
                || (0x0200..=0x03FF).contains(&fmt)
                || is_exclusion_marker_format(fmt)
                || should_skip_synthesized_clipboard_format(fmt, &formats)
            {
                continue;
            }
            SetLastError(WIN32_ERROR(0));
            let Ok(data) = GetClipboardData(fmt) else {
                // Delayed-render / virtual / protected formats (e.g. Excel, Office, Photoshop,
                // EnterpriseDataProtectionId) can legally return NULL; skip just this format.
                continue;
            };
            if data.is_invalid() {
                continue;
            }
            let kind = display_format_kind(fmt);
            if silent_guard
                && !matches!(
                    kind,
                    CF_BITMAP | CF_PALETTE | CF_ENHMETAFILE | CF_METAFILEPICT
                )
            {
                let sz = GlobalSize(HGLOBAL(data.0));
                total_silent_bytes = total_silent_bytes.saturating_add(sz);
                if sz > MAX_SILENT_BACKUP_BYTES || total_silent_bytes > MAX_SILENT_BACKUP_BYTES {
                    for (f, h) in duplicates {
                        free_duplicate(f, h);
                    }
                    return Err("剪贴板内容超过 16MB，跳过静默复制。".into());
                }
            }
            let dup = if kind == CF_ENHMETAFILE {
                let h = CopyEnhMetaFileW(HENHMETAFILE(data.0), None);
                HANDLE(h.0)
            } else {
                OleDuplicateData(data, CLIPBOARD_FORMAT(kind as u16), GMEM_MOVEABLE)
            };
            if dup.is_invalid() {
                // Skip individual unduplicatable private/delayed formats rather than aborting.
                continue;
            }
            duplicates.insert(fmt, dup);
        }
    }
    Ok(duplicates)
}

fn restore_clipboard(mut duplicates: HashMap<u32, HANDLE>) {
    unsafe {
        if EmptyClipboard().is_ok() {
            let keys: Vec<u32> = duplicates.keys().copied().collect();
            for fmt in keys {
                if let Some(h) = duplicates.remove(&fmt) {
                    if SetClipboardData(fmt, h).is_err() {
                        free_duplicate(fmt, h);
                    }
                }
            }
            // Mark the restored snapshot as excluded so Win+V and Cloud Clipboard do not
            // record a duplicate entry whenever we restore the user's prior clipboard.
            set_clipboard_exclusion_markers();
        }
        for (fmt, h) in duplicates {
            free_duplicate(fmt, h);
        }
    }
}

fn read_clipboard_rich() -> Option<RichText> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        let hg = HGLOBAL(handle.0);
        let size = GlobalSize(hg);
        if size < 2 {
            return None;
        }
        let ptr = GlobalLock(hg);
        if ptr.is_null() {
            return None;
        }
        let u16_slice = std::slice::from_raw_parts(ptr as *const u16, size / 2);
        let end = u16_slice.iter().position(|&c| c == 0).unwrap_or(u16_slice.len());
        let plain = String::from_utf16_lossy(&u16_slice[..end]);
        let _ = GlobalUnlock(hg);

        if plain.trim().is_empty() {
            return None;
        }
        if plain.chars().count() > MAX_DOCUMENT_CHARS {
            return Some(RichText::plain(
                plain.chars().take(MAX_DOCUMENT_CHARS + 1).collect::<String>(),
            ));
        }

        let html_fmt = cf_html();
        if IsClipboardFormatAvailable(html_fmt).is_ok() {
            if let Ok(hh) = GetClipboardData(html_fmt) {
                let hhg = HGLOBAL(hh.0);
                let hsize = GlobalSize(hhg);
                if hsize > 0 && hsize <= MAX_HTML_BYTES {
                    let hptr = GlobalLock(hhg);
                    if !hptr.is_null() {
                        let bytes = std::slice::from_raw_parts(hptr as *const u8, hsize);
                        let trimmed = bytes
                            .iter()
                            .position(|&b| b == 0)
                            .map_or(bytes, |p| &bytes[..p]);
                        let rich = decode_cf_html(trimmed, &plain);
                        let _ = GlobalUnlock(hhg);
                        return Some(rich);
                    }
                }
            }
        }
        Some(RichText::plain(plain))
    }
}

fn key_input(vk: VIRTUAL_KEY, keyup: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if keyup {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Returns `true` if any keyboard modifier (`Shift`, `Ctrl`, `Alt`, `LWin`, `RWin`) is
/// currently held down. Used to prevent silent Ctrl+C fallback from clobbering user chords.
pub fn any_modifier_key_down() -> bool {
    let mods = [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN];
    mods.iter()
        .any(|&vk| unsafe { (GetAsyncKeyState(vk.0 as i32) as u16) & 0x8000 != 0 })
}

/// Pure policy gate for optional silent clipboard fallback when UIA selection reading returns empty.
/// Strictly skips disabled mode, terminal emulators (`SIGINT` hazard), `shortcut_only` apps,
/// fullscreen applications, password fields, and any held modifier keys.
pub fn should_allow_silent_clipboard_fallback(
    enabled: bool,
    app_name: &str,
    shortcut_only: &BTreeSet<String>,
    is_fullscreen: bool,
    is_password: bool,
    modifier_down: bool,
) -> bool {
    if !enabled || is_fullscreen || is_password || modifier_down {
        return false;
    }
    let normalized = app_name.trim().to_ascii_lowercase();
    if is_terminal_process_name(&normalized) {
        return false;
    }
    if !normalized.is_empty() && shortcut_only.contains(&normalized) {
        return false;
    }
    true
}

fn wait_modifiers_released() {
    let deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < deadline {
        if !any_modifier_key_down() {
            return;
        }
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    if !hwnd.0.is_null() {
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
    }
    pid
}

/// Capture the foreground application's selection via Ctrl+C while faithfully
/// preserving and restoring the user's previous clipboard contents.
pub fn capture_foreground_selection(owner_hwnd: HWND) -> Result<RichText, String> {
    capture_foreground_selection_with_hwnd(owner_hwnd).map(|(rt, _)| rt)
}

/// Same as `capture_foreground_selection`, also returning the foreground `HWND`
/// so callers like in-place input replacement can verify the target window.
pub fn capture_foreground_selection_with_hwnd(owner_hwnd: HWND) -> Result<(RichText, HWND), String> {
    wait_modifiers_released();
    let target = unsafe { GetForegroundWindow() };
    let target_pid = window_pid(target);
    if target.0.is_null() || target_pid == std::process::id() {
        return Err("请先在目标应用中选中要翻译的文字。".into());
    }
    let fg_app = crate::platform::theme::application_name(target);
    if is_terminal_process_name(&fg_app) {
        return Err(
            "当前焦点位于终端窗口，为避免发送 Ctrl+C 中断正在运行的命令，已取消自动复制。请手动复制后粘贴翻译。"
                .into(),
        );
    }

    let effective_owner = resolve_clipboard_owner(owner_hwnd);
    open_clipboard_retry(effective_owner)?;
    let backup = backup_clipboard();
    unsafe {
        let _ = CloseClipboard();
    }
    let duplicates = backup?;
    let seq_before = unsafe { GetClipboardSequenceNumber() };

    let helper_hwnd = ensure_clipboard_helper_hwnd();
    let listener = ClipboardListenerGuard::register(helper_hwnd);

    let events = [
        key_input(VK_CONTROL, false),
        key_input(VIRTUAL_KEY(b'C' as u16), false),
        key_input(VIRTUAL_KEY(b'C' as u16), true),
        key_input(VK_CONTROL, true),
    ];
    let sent = unsafe { SendInput(&events, std::mem::size_of::<INPUT>() as i32) };
    if sent != events.len() as u32 {
        if sent > 0 {
            let rel = [events[2], events[3]];
            unsafe {
                SendInput(&rel, std::mem::size_of::<INPUT>() as i32);
            }
        }
        drop(listener);
        for (f, h) in duplicates {
            free_duplicate(f, h);
        }
        return Err("无法向当前窗口发送复制快捷键。可以手动复制，再粘贴到翻译窗口。".into());
    }

    let deadline = Instant::now() + Duration::from_millis(850);
    let mut copied: Option<RichText> = None;
    let mut seq_after = seq_before;
    let mut last_seq_checked = seq_before;

    while Instant::now() < deadline {
        let updated_evt = CLIPBOARD_UPDATED.with(|f| f.replace(false));
        let now_seq = unsafe { GetClipboardSequenceNumber() };
        if updated_evt || now_seq != seq_before {
            seq_after = now_seq;
            // Wait for CF_UNICODETEXT to actually be populated rather than breaking right after
            // an app's EmptyClipboard() call bumps the sequence number.
            let has_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() };
            if has_text && (updated_evt || now_seq != last_seq_checked) {
                let clip_owner_pid =
                    window_pid(unsafe { GetClipboardOwner().unwrap_or_default() });
                if clip_owner_pid != std::process::id()
                    && open_clipboard_retry(effective_owner).is_ok()
                {
                    copied = read_clipboard_rich();
                    seq_after = unsafe { GetClipboardSequenceNumber() };
                    unsafe {
                        let _ = CloseClipboard();
                    }
                    last_seq_checked = seq_after;
                    if copied.is_some() {
                        break;
                    }
                }
            }
        }
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        if rem_ms == 0 {
            break;
        }
        if listener.registered {
            wait_and_pump_helper_messages(helper_hwnd, rem_ms.min(50));
        } else {
            std::thread::sleep(Duration::from_millis(rem_ms.min(10) as u64));
        }
    }
    drop(listener);

    // Restore original clipboard if no third-party modified it afterwards
    if unsafe { GetClipboardSequenceNumber() } == seq_after && seq_after != seq_before {
        if open_clipboard_retry(effective_owner).is_ok() {
            restore_clipboard(duplicates);
            unsafe {
                let _ = CloseClipboard();
            }
        } else {
            for (f, h) in duplicates {
                free_duplicate(f, h);
            }
        }
    } else {
        for (f, h) in duplicates {
            free_duplicate(f, h);
        }
    }

    copied
        .map(|rt| (rt, target))
        .ok_or_else(|| "未读取到选中的文字，请先选中文字后重试。".into())
}

/// Non-intrusive silent clipboard fallback for mouse selection hover when UIA returns empty.
/// Immediately aborts if any modifier key is currently pressed, if the foreground window changed
/// away from `expected_hwnd`, if heavy OLE / >16MB formats are present on the clipboard, or if
/// the foreground process is a terminal emulator. Always backs up and restores the user's prior
/// clipboard with `Win+V` / Cloud Clipboard exclusion markers using kernel `WM_CLIPBOARDUPDATE`.
pub fn capture_foreground_selection_silent(
    owner_hwnd: HWND,
    expected_hwnd: HWND,
) -> Option<RichText> {
    if any_modifier_key_down() {
        return None;
    }
    let target = unsafe { GetForegroundWindow() };
    let target_pid = window_pid(target);
    if target.0.is_null()
        || (!expected_hwnd.0.is_null() && target != expected_hwnd)
        || target_pid == std::process::id()
    {
        return None;
    }
    let fg_app = crate::platform::theme::application_name(target);
    if is_terminal_process_name(&fg_app) {
        return None;
    }

    let effective_owner = resolve_clipboard_owner(owner_hwnd);
    if open_clipboard_retry(effective_owner).is_err() {
        return None;
    }
    let backup = backup_clipboard_internal(true);
    unsafe {
        let _ = CloseClipboard();
    }
    let Ok(duplicates) = backup else {
        return None;
    };

    // Re-check modifiers & foreground right before synthesizing Ctrl+C.
    if any_modifier_key_down() || unsafe { GetForegroundWindow() } != target {
        for (f, h) in duplicates {
            free_duplicate(f, h);
        }
        return None;
    }

    let seq_before = unsafe { GetClipboardSequenceNumber() };
    let helper_hwnd = ensure_clipboard_helper_hwnd();
    let listener = ClipboardListenerGuard::register(helper_hwnd);

    let events = [
        key_input(VK_CONTROL, false),
        key_input(VIRTUAL_KEY(b'C' as u16), false),
        key_input(VIRTUAL_KEY(b'C' as u16), true),
        key_input(VK_CONTROL, true),
    ];
    let sent = unsafe { SendInput(&events, std::mem::size_of::<INPUT>() as i32) };
    if sent != events.len() as u32 {
        if sent > 0 {
            let rel = [events[2], events[3]];
            unsafe {
                SendInput(&rel, std::mem::size_of::<INPUT>() as i32);
            }
        }
        drop(listener);
        for (f, h) in duplicates {
            free_duplicate(f, h);
        }
        return None;
    }

    let deadline = Instant::now() + Duration::from_millis(220);
    let mut copied: Option<RichText> = None;
    let mut seq_after = seq_before;
    let mut last_seq_checked = seq_before;

    while Instant::now() < deadline {
        if unsafe { GetForegroundWindow() } != target {
            break;
        }
        let updated_evt = CLIPBOARD_UPDATED.with(|f| f.replace(false));
        let now_seq = unsafe { GetClipboardSequenceNumber() };
        if updated_evt || now_seq != seq_before {
            seq_after = now_seq;
            let has_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() };
            if has_text && (updated_evt || now_seq != last_seq_checked) {
                let clip_owner_pid =
                    window_pid(unsafe { GetClipboardOwner().unwrap_or_default() });
                if clip_owner_pid != std::process::id()
                    && open_clipboard_retry(effective_owner).is_ok()
                {
                    copied = read_clipboard_rich();
                    seq_after = unsafe { GetClipboardSequenceNumber() };
                    unsafe {
                        let _ = CloseClipboard();
                    }
                    last_seq_checked = seq_after;
                    if copied.is_some() {
                        break;
                    }
                }
            }
        }
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        if rem_ms == 0 {
            break;
        }
        if listener.registered {
            wait_and_pump_helper_messages(helper_hwnd, rem_ms.min(25));
        } else {
            std::thread::sleep(Duration::from_millis(rem_ms.min(8) as u64));
        }
    }
    drop(listener);

    // Always restore original clipboard with Win+V exclusion markers if unchanged afterwards.
    if unsafe { GetClipboardSequenceNumber() } == seq_after && seq_after != seq_before {
        if open_clipboard_retry(effective_owner).is_ok() {
            restore_clipboard(duplicates);
            unsafe {
                let _ = CloseClipboard();
            }
        } else {
            for (f, h) in duplicates {
                free_duplicate(f, h);
            }
        }
    } else {
        for (f, h) in duplicates {
            free_duplicate(f, h);
        }
    }

    if unsafe { GetForegroundWindow() } == target {
        copied
    } else {
        None
    }
}

/// Replace the active selection in `expected_hwnd` by placing delayed-rendered `CF_UNICODETEXT`
/// onto the clipboard, sending Ctrl+V via `SendInput`, awaiting `WM_RENDERFORMAT` so we know
/// the target app actually consumed the paste, and restoring the prior clipboard immediately.
pub fn paste_replacement_to_foreground(
    owner_hwnd: HWND,
    expected_hwnd: HWND,
    replacement: &str,
) -> Result<(), String> {
    if replacement.is_empty() {
        return Err("译文为空，未执行替换。".into());
    }
    wait_modifiers_released();
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() || (!expected_hwnd.0.is_null() && fg != expected_hwnd) {
        let _ = copy_formatted_text(owner_hwnd, &RichText::plain(replacement));
        return Err("焦点窗口已切换，已将译文写入剪贴板供手动粘贴。".into());
    }

    let helper_hwnd = ensure_clipboard_helper_hwnd();
    let effective_owner = if !helper_hwnd.0.is_null() {
        helper_hwnd
    } else {
        resolve_clipboard_owner(owner_hwnd)
    };

    open_clipboard_retry(effective_owner)?;
    let backup = backup_clipboard();
    unsafe {
        let _ = CloseClipboard();
    }
    let duplicates = backup?;

    let mut wide: Vec<u16> = replacement
        .replace("\r\n", "\n")
        .replace('\n', "\r\n")
        .encode_utf16()
        .collect();
    wide.push(0);
    let utf16_bytes: Vec<u8> = wide
        .iter()
        .flat_map(|&u| u.to_le_bytes())
        .collect();

    let use_delayed = !helper_hwnd.0.is_null();
    let _render_guard = if use_delayed {
        let guard = DelayedRenderGuard::arm(utf16_bytes);
        if let Err(e) = (|| -> Result<(), String> {
            open_clipboard_retry(helper_hwnd)?;
            let put_res = unsafe {
                EmptyClipboard().map_err(|_| "无法清空剪贴板。".to_string())?;
                // Delayed rendering: Windows sends WM_RENDERFORMAT to helper_hwnd the instant
                // the target app calls GetClipboardData(CF_UNICODETEXT).
                let _ = SetClipboardData(CF_UNICODETEXT, HANDLE::default());
                set_clipboard_exclusion_markers();
                Ok(())
            };
            unsafe {
                let _ = CloseClipboard();
            }
            put_res
        })() {
            for (f, h) in duplicates {
                free_duplicate(f, h);
            }
            return Err(e);
        }
        Some(guard)
    } else {
        if let Err(e) =
            copy_formatted_text_ephemeral(effective_owner, &RichText::plain(replacement))
        {
            for (f, h) in duplicates {
                free_duplicate(f, h);
            }
            return Err(e);
        }
        None
    };

    let seq_after_copy = unsafe { GetClipboardSequenceNumber() };

    let events = [
        key_input(VK_CONTROL, false),
        key_input(VIRTUAL_KEY(b'V' as u16), false),
        key_input(VIRTUAL_KEY(b'V' as u16), true),
        key_input(VK_CONTROL, true),
    ];
    let sent = unsafe { SendInput(&events, std::mem::size_of::<INPUT>() as i32) };
    if sent != events.len() as u32 {
        if sent > 0 {
            let rel = [events[2], events[3]];
            unsafe {
                SendInput(&rel, std::mem::size_of::<INPUT>() as i32);
            }
        }
        // Materialize concrete text on clipboard so the user can manually paste if SendInput failed.
        let _ = copy_formatted_text(effective_owner, &RichText::plain(replacement));
        for (f, h) in duplicates {
            free_duplicate(f, h);
        }
        return Err("无法向当前窗口发送粘贴快捷键，译文已保存在剪贴板。".into());
    }

    if use_delayed {
        // Wait for WM_RENDERFORMAT (usually 2-15ms) with a 350ms safety fallback for slow apps.
        let deadline = Instant::now() + Duration::from_millis(350);
        while Instant::now() < deadline {
            if RENDER_CONSUMED.with(|f| f.get()) {
                // Target app just received the rendered HGLOBAL; give it a brief moment to
                // finish GlobalUnlock/CloseClipboard before restoring the user's prior clipboard.
                std::thread::sleep(Duration::from_millis(8));
                break;
            }
            if unsafe { GetClipboardSequenceNumber() } != seq_after_copy {
                break;
            }
            let rem_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u32;
            if rem_ms == 0 {
                break;
            }
            wait_and_pump_helper_messages(helper_hwnd, rem_ms.min(25));
        }
    } else {
        std::thread::sleep(Duration::from_millis(160));
    }

    if unsafe { GetClipboardSequenceNumber() } == seq_after_copy {
        if open_clipboard_retry(effective_owner).is_ok() {
            restore_clipboard(duplicates);
            unsafe {
                let _ = CloseClipboard();
            }
        } else {
            for (f, h) in duplicates {
                free_duplicate(f, h);
            }
        }
    } else {
        for (f, h) in duplicates {
            free_duplicate(f, h);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Clipboard DIB / DIBV5 Image Reader -> Opaque 32-bit BGRA (Item #6)
// ---------------------------------------------------------------------------

#[inline]
fn read_le_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn read_le_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn read_le_i32(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn extract_masked_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    let raw = (pixel & mask) >> shift;
    if max_val == 0xFF {
        raw as u8
    } else {
        ((raw as u64 * 255 + (max_val as u64 / 2)) / (max_val as u64)) as u8
    }
}

#[inline]
fn blend_channel_over_white(c: u8, a: u8) -> u8 {
    if a == 255 {
        c
    } else if a == 0 {
        255
    } else {
        let a32 = a as u32;
        ((c as u32 * a32 + 255 * (255 - a32) + 127) / 255) as u8
    }
}

/// Returns `true` when the Windows clipboard currently contains `CF_UNICODETEXT`
/// (e.g. plain text or rich Excel/Word/browser copy that also includes a `CF_DIB` preview).
pub fn clipboard_has_unicode_text() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() }
}

/// Decode a raw Win32 `CF_DIB` or `CF_DIBV5` memory block (starting at `BITMAPINFOHEADER`)
/// into opaque top-down 32-bit BGRA `(width, height, bgra)` composited over white.
///
/// Supports 24-bit and 32-bit `BI_RGB` / `BI_BITFIELDS` (plus 8-bit paletted DIBs),
/// both bottom-up (`biHeight > 0`) and top-down (`biHeight < 0`), with strict
/// `<= 8192 × 8192` bounds checking.
pub fn dib_bytes_to_bgra(dib: &[u8]) -> Result<(i32, i32, Vec<u8>), String> {
    if dib.len() < 40 {
        return Err("剪贴板图像数据不完整。".into());
    }
    let header_size = read_le_u32(dib, 0) as usize;
    if header_size < 40 || header_size > dib.len() {
        return Err("剪贴板图像头无效。".into());
    }
    let width = read_le_i32(dib, 4);
    let raw_height = read_le_i32(dib, 8);
    let bpp = read_le_u16(dib, 14);
    let compression = read_le_u32(dib, 16);
    let clr_used = read_le_u32(dib, 32) as usize;

    let top_down = raw_height < 0;
    let abs_height = raw_height.unsigned_abs();
    if width <= 0
        || width > MAX_CLIPBOARD_IMAGE_DIM
        || abs_height == 0
        || abs_height > MAX_CLIPBOARD_IMAGE_DIM as u32
    {
        return Err("剪贴板图像尺寸超出允许范围（最大 8192×8192）。".into());
    }
    let height = abs_height as i32;

    let (r_mask, g_mask, b_mask, a_mask, extra_mask_bytes) = match compression {
        BI_RGB_U32 => {
            let a = if header_size >= 56 && dib.len() >= 56 {
                read_le_u32(dib, 52)
            } else {
                0
            };
            (0x00FF_0000u32, 0x0000_FF00u32, 0x0000_00FFu32, a, 0usize)
        }
        BI_BITFIELDS_U32 | BI_ALPHABITFIELDS_U32 => {
            if bpp != 32 {
                return Err("暂不支持该位深的位域图像格式。".into());
            }
            let needed = if compression == BI_ALPHABITFIELDS_U32 {
                56
            } else {
                52
            };
            if header_size > 40 && header_size < needed {
                return Err("剪贴板位域图像头长度无效。".into());
            }
            if dib.len() < needed {
                return Err("剪贴板位域图像掩码不完整。".into());
            }
            let r = read_le_u32(dib, 40);
            let g = read_le_u32(dib, 44);
            let b = read_le_u32(dib, 48);
            if r == 0 && g == 0 && b == 0 {
                return Err("剪贴板图像色彩掩码无效。".into());
            }
            let a = if (compression == BI_ALPHABITFIELDS_U32 || header_size >= 56) && dib.len() >= 56
            {
                read_le_u32(dib, 52)
            } else {
                0
            };
            let extra = if header_size == 40 {
                if compression == BI_ALPHABITFIELDS_U32 {
                    16
                } else {
                    12
                }
            } else {
                0
            };
            (r, g, b, a, extra)
        }
        _ => return Err("暂不支持该压缩格式的剪贴板图像。".into()),
    };

    let palette_entries = match bpp {
        8 => {
            if clr_used == 0 {
                256
            } else if clr_used <= 256 {
                clr_used
            } else {
                return Err("剪贴板图像调色板无效。".into());
            }
        }
        24 | 32 => {
            if clr_used <= 256 {
                clr_used
            } else {
                return Err("剪贴板图像调色板无效。".into());
            }
        }
        _ => return Err("暂不支持该位深的剪贴板图像（支持 24/32 位）。".into()),
    };

    let palette_offset = header_size
        .checked_add(extra_mask_bytes)
        .ok_or_else(|| "剪贴板图像偏移溢出。".to_string())?;
    let palette_bytes = palette_entries
        .checked_mul(4)
        .ok_or_else(|| "剪贴板图像调色板溢出。".to_string())?;
    let pixel_offset = palette_offset
        .checked_add(palette_bytes)
        .ok_or_else(|| "剪贴板图像偏移溢出。".to_string())?;

    let row_bits = (width as usize)
        .checked_mul(bpp as usize)
        .and_then(|v| v.checked_add(31))
        .ok_or_else(|| "剪贴板图像行宽溢出。".to_string())?;
    let row_stride = (row_bits / 32)
        .checked_mul(4)
        .ok_or_else(|| "剪贴板图像行跨度溢出。".to_string())?;
    let total_src_bytes = row_stride
        .checked_mul(height as usize)
        .ok_or_else(|| "剪贴板图像字节数溢出。".to_string())?;
    let end_offset = pixel_offset
        .checked_add(total_src_bytes)
        .ok_or_else(|| "剪贴板图像字节范围溢出。".to_string())?;
    if end_offset > dib.len() {
        return Err("剪贴板图像像素数据不完整。".into());
    }

    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "剪贴板图像像素数溢出。".to_string())?;
    let bgra_len = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "剪贴板图像像素字节溢出。".to_string())?;
    let mut bgra = vec![255u8; bgra_len];

    let w_usize = width as usize;
    let h_usize = height as usize;

    match bpp {
        24 => {
            for y in 0..h_usize {
                let src_y = if top_down { y } else { h_usize - 1 - y };
                let row = &dib[pixel_offset + src_y * row_stride..][..w_usize * 3];
                let dst = &mut bgra[y * w_usize * 4..(y + 1) * w_usize * 4];
                for (d, px) in dst.as_chunks_mut::<4>().0.iter_mut().zip(row.as_chunks::<3>().0) {
                    d[0] = px[0];
                    d[1] = px[1];
                    d[2] = px[2];
                    d[3] = 255;
                }
            }
        }
        32 => {
            let standard_bgra = compression == BI_RGB_U32
                || (r_mask == 0x00FF_0000 && g_mask == 0x0000_FF00 && b_mask == 0x0000_00FF);
            let standard_alpha = a_mask == 0xFF00_0000;

            let use_alpha = if a_mask != 0 {
                let mut any_nonzero_alpha = false;
                let mut any_nonzero_rgb = false;
                'scan: for y in 0..h_usize {
                    let row = &dib[pixel_offset + y * row_stride..][..w_usize * 4];
                    for px in row.as_chunks::<4>().0 {
                        let (r, g, b, a) = if standard_bgra && standard_alpha {
                            (px[2], px[1], px[0], px[3])
                        } else {
                            let word = u32::from_le_bytes(*px);
                            (
                                extract_masked_channel(word, r_mask),
                                extract_masked_channel(word, g_mask),
                                extract_masked_channel(word, b_mask),
                                extract_masked_channel(word, a_mask),
                            )
                        };
                        if a != 0 {
                            any_nonzero_alpha = true;
                            break 'scan;
                        }
                        if r != 0 || g != 0 || b != 0 {
                            any_nonzero_rgb = true;
                        }
                    }
                }
                any_nonzero_alpha || !any_nonzero_rgb
            } else {
                false
            };

            for y in 0..h_usize {
                let src_y = if top_down { y } else { h_usize - 1 - y };
                let row = &dib[pixel_offset + src_y * row_stride..][..w_usize * 4];
                let dst = &mut bgra[y * w_usize * 4..(y + 1) * w_usize * 4];
                for (d, px) in dst.as_chunks_mut::<4>().0.iter_mut().zip(row.as_chunks::<4>().0) {
                    let (mut b, mut g, mut r, a) = if standard_bgra && (!use_alpha || standard_alpha)
                    {
                        (px[0], px[1], px[2], px[3])
                    } else {
                        let word = u32::from_le_bytes(*px);
                        (
                            extract_masked_channel(word, b_mask),
                            extract_masked_channel(word, g_mask),
                            extract_masked_channel(word, r_mask),
                            if use_alpha {
                                extract_masked_channel(word, a_mask)
                            } else {
                                255
                            },
                        )
                    };
                    if use_alpha {
                        r = blend_channel_over_white(r, a);
                        g = blend_channel_over_white(g, a);
                        b = blend_channel_over_white(b, a);
                    }
                    d[0] = b;
                    d[1] = g;
                    d[2] = r;
                    d[3] = 255;
                }
            }
        }
        8 => {
            let pal = &dib[palette_offset..palette_offset + palette_bytes];
            let mut lut = [[0u8, 0, 0, 255]; 256];
            for (dst, entry) in lut.iter_mut().zip(pal.as_chunks::<4>().0) {
                *dst = [entry[0], entry[1], entry[2], 255];
            }
            for y in 0..h_usize {
                let src_y = if top_down { y } else { h_usize - 1 - y };
                let row = &dib[pixel_offset + src_y * row_stride..][..w_usize];
                let dst = &mut bgra[y * w_usize * 4..(y + 1) * w_usize * 4];
                for (d, &idx) in dst.as_chunks_mut::<4>().0.iter_mut().zip(row.iter()) {
                    *d = lut[idx as usize];
                }
            }
        }
        _ => unreachable!(),
    }

    Ok((width, height, bgra))
}

/// Read raw encoded `PNG` or `JFIF`/`image/jpeg` bytes directly from the Windows clipboard
/// without decoding to 32-bit BGRA, enabling zero-decode `ImageInput::Encoded` passthrough
/// for Vision-LLM and PaddleOCR-VL.
///
/// Returns `Ok(None)` when the clipboard holds no raw encoded PNG/JPEG format.
pub fn read_clipboard_encoded_image(
    owner_hwnd: HWND,
) -> Result<Option<(Vec<u8>, &'static str)>, String> {
    let candidates: [(u32, &'static str, &[u8]); 4] = [
        (cf_png(), "image/png", &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        (
            cf_image_png(),
            "image/png",
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        ),
        (cf_jfif(), "image/jpeg", &[0xFF, 0xD8, 0xFF]),
        (cf_image_jpeg(), "image/jpeg", &[0xFF, 0xD8, 0xFF]),
    ];

    let any_avail = candidates
        .iter()
        .any(|&(fmt, _, _)| fmt != 0 && unsafe { IsClipboardFormatAvailable(fmt).is_ok() });
    if !any_avail {
        return Ok(None);
    }

    open_clipboard_retry(owner_hwnd)?;
    let res = (|| -> Result<Option<(Vec<u8>, &'static str)>, String> {
        for (fmt, mime, magic) in candidates {
            if fmt == 0 || unsafe { IsClipboardFormatAvailable(fmt).is_err() } {
                continue;
            }
            let Ok(handle) = (unsafe { GetClipboardData(fmt) }) else {
                continue;
            };
            let hg = HGLOBAL(handle.0);
            let size = unsafe { GlobalSize(hg) };
            if size < magic.len() || size > MAX_ENCODED_IMAGE_BYTES {
                continue;
            }
            let ptr = unsafe { GlobalLock(hg) };
            if ptr.is_null() {
                continue;
            }
            let bytes = unsafe {
                let slice = std::slice::from_raw_parts(ptr as *const u8, size);
                let out = if slice.starts_with(magic) {
                    Some(slice.to_vec())
                } else {
                    None
                };
                let _ = GlobalUnlock(hg);
                out
            };
            if let Some(raw) = bytes {
                return Ok(Some((raw, mime)));
            }
        }
        Ok(None)
    })();
    unsafe {
        let _ = CloseClipboard();
    }
    res
}

/// Read an image (`PNG`, `CF_DIBV5`, or `CF_DIB`) from the Windows clipboard and decode it
/// into opaque top-down 32-bit BGRA `(width, height, Vec<u8>)` suitable for Vision-LLM and OCR.
///
/// Returns `Ok(None)` when the clipboard does not currently hold an image.
pub fn read_clipboard_image_bgra(
    owner_hwnd: HWND,
) -> Result<Option<(i32, i32, Vec<u8>)>, String> {
    let png_fmt = cf_png();
    let has_png = png_fmt != 0 && unsafe { IsClipboardFormatAvailable(png_fmt).is_ok() };
    let has_dibv5 = unsafe { IsClipboardFormatAvailable(CF_DIBV5).is_ok() };
    let has_dib = unsafe { IsClipboardFormatAvailable(CF_DIB).is_ok() };
    if !has_png && !has_dibv5 && !has_dib {
        return Ok(None);
    }

    open_clipboard_retry(owner_hwnd)?;
    let res = (|| -> Result<Option<(i32, i32, Vec<u8>)>, String> {
        let mut last_err: Option<String> = None;

        if png_fmt != 0 && unsafe { IsClipboardFormatAvailable(png_fmt).is_ok() } {
            if let Ok(handle) = unsafe { GetClipboardData(png_fmt) } {
                let hg = HGLOBAL(handle.0);
                let size = unsafe { GlobalSize(hg) };
                if size >= 8 {
                    let ptr = unsafe { GlobalLock(hg) };
                    if !ptr.is_null() {
                        let png_bytes = unsafe {
                            let bytes = std::slice::from_raw_parts(ptr as *const u8, size).to_vec();
                            let _ = GlobalUnlock(hg);
                            bytes
                        };
                        match crate::platform::screenshot::decode_image_bytes_bgra(&png_bytes) {
                            Ok(img) => return Ok(Some(img)),
                            Err(e) => last_err = Some(e),
                        }
                    }
                }
            }
        }

        for fmt in [CF_DIBV5, CF_DIB] {
            if unsafe { IsClipboardFormatAvailable(fmt).is_err() } {
                continue;
            }
            let Ok(handle) = (unsafe { GetClipboardData(fmt) }) else {
                continue;
            };
            let hg = HGLOBAL(handle.0);
            let size = unsafe { GlobalSize(hg) };
            if size < 40 {
                last_err = Some("剪贴板图像数据为空。".into());
                continue;
            }
            let ptr = unsafe { GlobalLock(hg) };
            if ptr.is_null() {
                last_err = Some("无法锁定剪贴板图像内存。".into());
                continue;
            }
            let decoded = unsafe {
                let slice = std::slice::from_raw_parts(ptr as *const u8, size);
                let out = dib_bytes_to_bgra(slice);
                let _ = GlobalUnlock(hg);
                out
            };
            match decoded {
                Ok(img) => return Ok(Some(img)),
                Err(e) => last_err = Some(e),
            }
        }
        match last_err {
            Some(e) => Err(e),
            None => Ok(None),
        }
    })();

    unsafe {
        let _ = CloseClipboard();
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_process_guard_detects_all_common_windows_terminals() {
        for exe in [
            "windowsterminal.exe",
            "WindowsTerminal.exe",
            "CMD.EXE",
            "powershell.exe",
            "pwsh.exe",
            "conhost.exe",
            "mintty.exe",
        ] {
            assert!(
                is_terminal_process_name(exe),
                "expected `{exe}` to be guarded as a terminal"
            );
        }
        for exe in ["notepad.exe", "msedge.exe", "code.exe", "winword.exe", ""] {
            assert!(
                !is_terminal_process_name(exe),
                "did not expect `{exe}` to be treated as a terminal"
            );
        }
    }

    #[test]
    fn clipboard_history_exclusion_formats_register_successfully() {
        assert_ne!(cf_exclude_monitor(), 0);
        assert_ne!(cf_can_include_history(), 0);
        assert_ne!(cf_can_upload_cloud(), 0);
        assert!(is_exclusion_marker_format(cf_exclude_monitor()));
        assert!(is_exclusion_marker_format(cf_can_include_history()));
        assert!(is_exclusion_marker_format(cf_can_upload_cloud()));
        assert!(!is_exclusion_marker_format(CF_UNICODETEXT));
    }

    #[test]
    fn dibv5_composites_transparent_pixels_over_white_and_preserves_uninitialized_gdi_alpha() {
        let make_v5 = |pixels: &[[u8; 4]]| -> Vec<u8> {
            let mut dib = vec![0u8; 124];
            dib[0..4].copy_from_slice(&124u32.to_le_bytes());
            dib[4..8].copy_from_slice(&(pixels.len() as i32).to_le_bytes());
            dib[8..12].copy_from_slice(&(-1i32).to_le_bytes());
            dib[12..14].copy_from_slice(&1u16.to_le_bytes());
            dib[14..16].copy_from_slice(&32u16.to_le_bytes());
            dib[16..20].copy_from_slice(&BI_BITFIELDS_U32.to_le_bytes());
            dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
            dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
            dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
            dib[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // A
            for px in pixels {
                dib.extend_from_slice(px);
            }
            dib
        };

        // Dark text (0,0,0,255) on transparent background (0,0,0,0) + 50% black (0,0,0,128)
        let transparent = make_v5(&[[0, 0, 0, 255], [0, 0, 0, 0], [0, 0, 0, 128]]);
        let (w, h, bgra) = dib_bytes_to_bgra(&transparent).unwrap();
        assert_eq!((w, h), (3, 1));
        assert_eq!(&bgra[0..4], &[0, 0, 0, 255]);
        assert_eq!(&bgra[4..8], &[255, 255, 255, 255]);
        assert!((bgra[8] as i32 - 127).abs() <= 1, "got {}", bgra[8]);
        assert_eq!(bgra[11], 255);
        let gray = crate::platform::screenshot::composite_bgra_over_white_to_gray(&bgra, false);
        assert_eq!(gray[0], 0);
        assert_eq!(gray[1], 255);
        assert!((gray[2] as i32 - 127).abs() <= 1, "got {}", gray[2]);

        // Legacy GDI DIBV5 with RGB colors but every alpha byte left 0 must NOT blank to white
        let legacy_gdi = make_v5(&[[0, 0, 255, 0], [0, 255, 0, 0]]);
        let (_, _, bgra2) = dib_bytes_to_bgra(&legacy_gdi).unwrap();
        assert_eq!(bgra2, vec![0, 0, 255, 255, 0, 255, 0, 255]);
        let g2 = crate::platform::screenshot::composite_bgra_over_white_to_gray(&bgra2, false);
        assert_eq!(g2, vec![76, 149]);
    }

    #[test]
    fn silent_clipboard_fallback_guard_enforces_all_safety_exclusions() {
        let mut shortcut_only = BTreeSet::new();
        shortcut_only.insert("wechat.exe".to_string());

        // Allowed for a normal non-terminal app when explicitly enabled and all checks clear
        assert!(should_allow_silent_clipboard_fallback(
            true,
            "SumatraPDF.exe",
            &shortcut_only,
            false,
            false,
            false
        ));
        // Opt-in disabled
        assert!(!should_allow_silent_clipboard_fallback(
            false,
            "SumatraPDF.exe",
            &shortcut_only,
            false,
            false,
            false
        ));
        // Terminal emulator skipped to avoid Ctrl+C SIGINT
        assert!(!should_allow_silent_clipboard_fallback(
            true,
            "WindowsTerminal.exe",
            &shortcut_only,
            false,
            false,
            false
        ));
        assert!(!should_allow_silent_clipboard_fallback(
            true,
            "pwsh.exe",
            &shortcut_only,
            false,
            false,
            false
        ));
        // shortcut_only list skipped (case-insensitive)
        assert!(!should_allow_silent_clipboard_fallback(
            true,
            "WeChat.exe",
            &shortcut_only,
            false,
            false,
            false
        ));
        // Fullscreen app skipped
        assert!(!should_allow_silent_clipboard_fallback(
            true,
            "SumatraPDF.exe",
            &shortcut_only,
            true,
            false,
            false
        ));
        // Password field skipped
        assert!(!should_allow_silent_clipboard_fallback(
            true,
            "SumatraPDF.exe",
            &shortcut_only,
            false,
            true,
            false
        ));
        // Held modifier key skipped
        assert!(!should_allow_silent_clipboard_fallback(
            true,
            "SumatraPDF.exe",
            &shortcut_only,
            false,
            false,
            true
        ));
    }

    #[test]
    fn synthesized_clipboard_format_filter_skips_os_derived_formats_only_when_canonical_present() {
        // When CF_UNICODETEXT is present, CF_TEXT / CF_OEMTEXT / CF_LOCALE are skipped
        let text_formats = [CF_UNICODETEXT, CF_TEXT, CF_OEMTEXT, CF_LOCALE, cf_html()];
        assert!(!should_skip_synthesized_clipboard_format(
            CF_UNICODETEXT,
            &text_formats
        ));
        assert!(should_skip_synthesized_clipboard_format(
            CF_TEXT,
            &text_formats
        ));
        assert!(should_skip_synthesized_clipboard_format(
            CF_OEMTEXT,
            &text_formats
        ));
        assert!(should_skip_synthesized_clipboard_format(
            CF_LOCALE,
            &text_formats
        ));
        assert!(!should_skip_synthesized_clipboard_format(
            cf_html(),
            &text_formats
        ));

        // Without CF_UNICODETEXT, CF_TEXT is preserved
        let ansi_only = [CF_TEXT, CF_LOCALE];
        assert!(!should_skip_synthesized_clipboard_format(CF_TEXT, &ansi_only));
        assert!(!should_skip_synthesized_clipboard_format(
            CF_LOCALE, &ansi_only
        ));

        // When CF_DIBV5 is present, CF_DIB / CF_BITMAP / CF_PALETTE are skipped (saves ~66MB on 4K)
        let img_v5 = [CF_DIBV5, CF_DIB, CF_BITMAP, CF_PALETTE, cf_png()];
        assert!(!should_skip_synthesized_clipboard_format(CF_DIBV5, &img_v5));
        assert!(should_skip_synthesized_clipboard_format(CF_DIB, &img_v5));
        assert!(should_skip_synthesized_clipboard_format(CF_BITMAP, &img_v5));
        assert!(should_skip_synthesized_clipboard_format(
            CF_PALETTE, &img_v5
        ));
        assert!(!should_skip_synthesized_clipboard_format(cf_png(), &img_v5));

        // When only CF_DIB + CF_BITMAP are present, CF_DIB is kept and CF_BITMAP is skipped
        let img_dib = [CF_DIB, CF_BITMAP];
        assert!(!should_skip_synthesized_clipboard_format(CF_DIB, &img_dib));
        assert!(should_skip_synthesized_clipboard_format(
            CF_BITMAP, &img_dib
        ));
    }

    #[test]
    fn heavy_ole_format_detection_guards_excel_and_office_formats() {
        for heavy in [
            "Embed Source",
            "Embedded Object",
            "Object Descriptor",
            "Biff12",
            "XML Spreadsheet",
            "Link Source",
        ] {
            assert!(
                is_heavy_ole_format_name(heavy),
                "expected `{heavy}` to be flagged as heavy OLE"
            );
        }
        for light in ["HTML Format", "PNG", "JFIF", "Rich Text Format", ""] {
            assert!(
                !is_heavy_ole_format_name(light),
                "did not expect `{light}` to be flagged as heavy OLE"
            );
        }
    }

    #[test]
    fn helper_hwnd_message_window_resolves_non_null_for_null_owner() {
        let resolved = resolve_clipboard_owner(HWND::default());
        assert!(
            !resolved.0.is_null(),
            "thread-local HWND_MESSAGE helper must supply a valid non-NULL HWND"
        );
    }
}
