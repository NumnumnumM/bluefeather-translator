//! Win32 clipboard rich HTML (`CF_HTML`) + `CF_UNICODETEXT` encoding/decoding,
//! lossless clipboard backup/restore, and `SendInput` Ctrl+C foreground selection capture.

use crate::core::backend::{unescape_xml_text, MAX_DOCUMENT_CHARS};
use crate::core::rich_text::{char_range_to_bytes, InlineStyle, RichText, StyleSpan};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{
    GetLastError, GlobalFree, SetLastError, HANDLE, HGLOBAL, HWND, WIN32_ERROR,
};
use windows::Win32::Graphics::Gdi::{
    CopyEnhMetaFileW, DeleteEnhMetaFile, DeleteMetaFile, DeleteObject, HENHMETAFILE, HGDIOBJ,
    HMETAFILE,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardOwner,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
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
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

const CF_BITMAP: u32 = 2;
const CF_METAFILEPICT: u32 = 3;
const CF_DIB: u32 = 8;
const CF_PALETTE: u32 = 9;
const CF_UNICODETEXT: u32 = 13;
const CF_ENHMETAFILE: u32 = 14;
const CF_DIBV5: u32 = 17;
const CF_OWNERDISPLAY: u32 = 0x0080;
const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
const MAX_CLIPBOARD_IMAGE_DIM: i32 = 8192;
const BI_RGB_U32: u32 = 0;
const BI_BITFIELDS_U32: u32 = 3;
const BI_ALPHABITFIELDS_U32: u32 = 6;

static CF_HTML_ID: OnceLock<u32> = OnceLock::new();
static CF_PNG_ID: OnceLock<u32> = OnceLock::new();
static CF_EXCLUDE_MONITOR_ID: OnceLock<u32> = OnceLock::new();
static CF_CAN_INCLUDE_HISTORY_ID: OnceLock<u32> = OnceLock::new();
static CF_CAN_UPLOAD_CLOUD_ID: OnceLock<u32> = OnceLock::new();

fn cf_html() -> u32 {
    *CF_HTML_ID.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("HTML Format")) })
}

fn cf_png() -> u32 {
    *CF_PNG_ID.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("PNG")) })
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
// Win32 Clipboard Read / Write & Backup / Restore
// ---------------------------------------------------------------------------

fn open_clipboard_retry(hwnd: HWND) -> Result<(), String> {
    for _ in 0..10 {
        if unsafe { OpenClipboard(hwnd) }.is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(12));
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
    let mut duplicates = HashMap::new();
    let mut fmt = 0u32;
    loop {
        unsafe {
            SetLastError(WIN32_ERROR(0));
            fmt = EnumClipboardFormats(fmt);
            if fmt == 0 {
                if GetLastError().0 != 0 {
                    for (f, h) in duplicates {
                        free_duplicate(f, h);
                    }
                    return Err("无法读取原剪贴板内容，请再试一次。".into());
                }
                break;
            }
            // Skip owner-display, private app formats, and transient history-exclusion markers
            // individually instead of aborting the whole capture.
            if fmt == CF_OWNERDISPLAY
                || (0x0200..=0x03FF).contains(&fmt)
                || is_exclusion_marker_format(fmt)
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

fn wait_modifiers_released() {
    let deadline = Instant::now() + Duration::from_millis(600);
    let mods = [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN];
    while Instant::now() < deadline {
        let down = mods
            .iter()
            .any(|&vk| unsafe { (GetAsyncKeyState(vk.0 as i32) as u16) & 0x8000 != 0 });
        if !down {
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

    open_clipboard_retry(owner_hwnd)?;
    let backup = backup_clipboard();
    unsafe {
        let _ = CloseClipboard();
    }
    let duplicates = backup?;
    let seq_before = unsafe { GetClipboardSequenceNumber() };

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
        let now_seq = unsafe { GetClipboardSequenceNumber() };
        if now_seq != seq_before {
            seq_after = now_seq;
            // Wait for CF_UNICODETEXT to actually be populated rather than breaking right after
            // an app's EmptyClipboard() call bumps the sequence number.
            let has_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() };
            if has_text && now_seq != last_seq_checked {
                let clip_owner_pid =
                    window_pid(unsafe { GetClipboardOwner().unwrap_or_default() });
                if clip_owner_pid != std::process::id()
                    && open_clipboard_retry(owner_hwnd).is_ok()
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
        std::thread::sleep(Duration::from_millis(12));
    }

    // Restore original clipboard if no third-party modified it afterwards
    if unsafe { GetClipboardSequenceNumber() } == seq_after && seq_after != seq_before {
        if open_clipboard_retry(owner_hwnd).is_ok() {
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

/// Replace the active selection in `expected_hwnd` by temporarily placing `replacement`
/// onto the clipboard, sending Ctrl+V via `SendInput`, and restoring the prior clipboard.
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

    open_clipboard_retry(owner_hwnd)?;
    let backup = backup_clipboard();
    unsafe {
        let _ = CloseClipboard();
    }
    let duplicates = backup?;

    if let Err(e) = copy_formatted_text_ephemeral(owner_hwnd, &RichText::plain(replacement)) {
        for (f, h) in duplicates {
            free_duplicate(f, h);
        }
        return Err(e);
    }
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
        for (f, h) in duplicates {
            free_duplicate(f, h);
        }
        return Err("无法向当前窗口发送粘贴快捷键，译文已保存在剪贴板。".into());
    }

    // Give target app time to read CF_UNICODETEXT before restoring prior clipboard
    std::thread::sleep(Duration::from_millis(160));

    if unsafe { GetClipboardSequenceNumber() } == seq_after_copy {
        if open_clipboard_retry(owner_hwnd).is_ok() {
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
// Clipboard DIB / DIBV5 Image Reader -> 8-bit Grayscale (Item #6)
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

#[inline]
fn rgb_to_gray(r: u8, g: u8, b: u8) -> u8 {
    ((29u32 * b as u32 + 150u32 * g as u32 + 77u32 * r as u32) >> 8) as u8
}

/// Decode a raw Win32 `CF_DIB` or `CF_DIBV5` memory block (starting at `BITMAPINFOHEADER`)
/// into top-down 8-bit grayscale `(width, height, pixels)`.
///
/// Supports 24-bit and 32-bit `BI_RGB` / `BI_BITFIELDS` (plus 8-bit paletted DIBs),
/// both bottom-up (`biHeight > 0`) and top-down (`biHeight < 0`), with strict
/// `<= 8192 × 8192` bounds checking.
pub fn dib_bytes_to_gray(dib: &[u8]) -> Result<(i32, i32, Vec<u8>), String> {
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

    // Color masks live at bytes 40..52 for BITMAPINFOHEADER+BI_BITFIELDS AND inside
    // BITMAPV2/V3/V4/V5 headers at the exact same offsets (40..52), with alpha mask at 52..56.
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
    let mut gray = vec![0u8; pixel_count];

    let w_usize = width as usize;
    let h_usize = height as usize;

    match bpp {
        24 => {
            for y in 0..h_usize {
                let src_y = if top_down { y } else { h_usize - 1 - y };
                let row = &dib[pixel_offset + src_y * row_stride..][..w_usize * 3];
                let dst = &mut gray[y * w_usize..(y + 1) * w_usize];
                for (d, px) in dst.iter_mut().zip(row.as_chunks::<3>().0) {
                    *d = rgb_to_gray(px[2], px[1], px[0]);
                }
            }
        }
        32 => {
            let standard_bgra = compression == BI_RGB_U32
                || (r_mask == 0x00FF_0000 && g_mask == 0x0000_FF00 && b_mask == 0x0000_00FF);
            let standard_alpha = a_mask == 0xFF00_0000;

            // Only composite alpha over white when an explicit alpha mask is present and
            // the alpha channel is meaningful (ignoring legacy GDI DIBV5 captures where
            // RGB has real pixels while every alpha byte was left uninitialized at 0).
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
                let dst = &mut gray[y * w_usize..(y + 1) * w_usize];
                if standard_bgra && (!use_alpha || standard_alpha) {
                    for (d, px) in dst.iter_mut().zip(row.as_chunks::<4>().0) {
                        if use_alpha {
                            let a = px[3];
                            let r = blend_channel_over_white(px[2], a);
                            let g = blend_channel_over_white(px[1], a);
                            let b = blend_channel_over_white(px[0], a);
                            *d = rgb_to_gray(r, g, b);
                        } else {
                            *d = rgb_to_gray(px[2], px[1], px[0]);
                        }
                    }
                } else {
                    for (d, px) in dst.iter_mut().zip(row.as_chunks::<4>().0) {
                        let word = u32::from_le_bytes(*px);
                        let mut r = extract_masked_channel(word, r_mask);
                        let mut g = extract_masked_channel(word, g_mask);
                        let mut b = extract_masked_channel(word, b_mask);
                        if use_alpha {
                            let a = extract_masked_channel(word, a_mask);
                            r = blend_channel_over_white(r, a);
                            g = blend_channel_over_white(g, a);
                            b = blend_channel_over_white(b, a);
                        }
                        *d = rgb_to_gray(r, g, b);
                    }
                }
            }
        }
        8 => {
            let pal = &dib[palette_offset..palette_offset + palette_bytes];
            let mut lut = [0u8; 256];
            for (i, entry) in pal.as_chunks::<4>().0.iter().enumerate() {
                lut[i] = rgb_to_gray(entry[2], entry[1], entry[0]);
            }
            for y in 0..h_usize {
                let src_y = if top_down { y } else { h_usize - 1 - y };
                let row = &dib[pixel_offset + src_y * row_stride..][..w_usize];
                let dst = &mut gray[y * w_usize..(y + 1) * w_usize];
                for (d, &idx) in dst.iter_mut().zip(row.iter()) {
                    *d = lut[idx as usize];
                }
            }
        }
        _ => unreachable!(),
    }

    Ok((width, height, gray))
}

/// Returns `true` when the Windows clipboard currently contains `CF_UNICODETEXT`
/// (e.g. plain text or rich Excel/Word/browser copy that also includes a `CF_DIB` preview).
pub fn clipboard_has_unicode_text() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() }
}

/// Read an image (`PNG`, `CF_DIBV5`, or `CF_DIB`) from the Windows clipboard and convert it
/// directly into top-down 8-bit grayscale `(width, height, Vec<u8>)`.
///
/// Returns `Ok(None)` when the clipboard does not currently hold an image.
pub fn read_clipboard_image_gray(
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

        // Prefer registered "PNG" format when available (preserves full alpha metadata cleanly).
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
                        match crate::platform::screenshot::decode_image_bytes_gray(&png_bytes) {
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
                let out = dib_bytes_to_gray(slice);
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

/// Decode a raw Win32 `CF_DIB` or `CF_DIBV5` memory block into opaque top-down
/// 32-bit BGRA `(width, height, bgra)` composited over white.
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
            for y in 0..h_usize {
                let src_y = if top_down { y } else { h_usize - 1 - y };
                let row = &dib[pixel_offset + src_y * row_stride..][..w_usize];
                let dst = &mut bgra[y * w_usize * 4..(y + 1) * w_usize * 4];
                for (d, &idx) in dst.as_chunks_mut::<4>().0.iter_mut().zip(row.iter()) {
                    let off = (idx as usize) * 4;
                    if off + 3 < pal.len() {
                        d[0] = pal[off];
                        d[1] = pal[off + 1];
                        d[2] = pal[off + 2];
                    }
                    d[3] = 255;
                }
            }
        }
        _ => unreachable!(),
    }

    Ok((width, height, bgra))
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
        let (w, h, gray) = dib_bytes_to_gray(&transparent).unwrap();
        assert_eq!((w, h), (3, 1));
        assert_eq!(gray[0], 0);
        assert_eq!(gray[1], 255);
        assert!((gray[2] as i32 - 127).abs() <= 1, "got {}", gray[2]);

        // Legacy GDI DIBV5 with RGB colors but every alpha byte left 0 must NOT blank to white
        let legacy_gdi = make_v5(&[[0, 0, 255, 0], [0, 255, 0, 0]]);
        let (_, _, g2) = dib_bytes_to_gray(&legacy_gdi).unwrap();
        assert_eq!(g2, vec![76, 149]);
    }
}
