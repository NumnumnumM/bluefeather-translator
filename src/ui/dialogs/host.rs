//! Shared Direct2D 方案 A · 晴空流体 (Fluent Mica) modal dialog engine, native file
//! pickers, `WM_DPICHANGED` live rescaling, scrollbar thumb drag capture, and live key capture.

use crate::platform::theme::{
    decorate_window, monitor_at, rgb_to_colorref, scale_px, set_window_border_color, window_dpi,
};
use crate::ui::d2d::{Canvas, D2dSurface, HitBox, IconKind};
use crate::ui::palette::Palette;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreateFontW, CreateSolidBrush, DeleteObject, EndPaint,
    InvalidateRect, ScreenToClient, SetBkColor, SetTextColor, FW_NORMAL, HBRUSH, HDC, HFONT,
    HGDIOBJ, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST,
    OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::Controls::{EM_SETSEL, WM_MOUSELEAVE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent,
    TME_LEAVE, TRACKMOUSEEVENT, VK_CONTROL, VK_ESCAPE, VK_MENU, VK_RETURN, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetClassNameW, GetClientRect, GetMessageW, GetWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, IsChild, LoadCursorW, MoveWindow,
    PostQuitMessage, RegisterClassExW, SendMessageW, SetCursor, SetForegroundWindow, SetWindowPos,
    SetWindowTextW, ShowWindow, TrackPopupMenuEx, TranslateMessage, CS_DBLCLKS, ES_AUTOHSCROLL,
    GWL_STYLE, GW_CHILD, GW_HWNDNEXT, HMENU, IDC_ARROW, IDC_HAND, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, MSG, SWP_NOACTIVATE, SWP_NOZORDER, SW_SHOW, TPM_LEFTALIGN, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_TOPALIGN, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CAPTURECHANGED, WM_CLOSE,
    WM_COMMAND, WM_CTLCOLOREDIT, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SETCURSOR, WM_SETFONT,
    WM_SYSKEYDOWN, WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_DISABLED,
    WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

// ---------------------------------------------------------------------------
// Native File Pickers
// ---------------------------------------------------------------------------

pub fn pick_gguf_file(owner: HWND, initial_dir: Option<&Path>) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let filter: Vec<u16> = "GGUF 模型 (*.gguf)\0*.gguf\0所有文件 (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title = HSTRING::from("选择本地 GGUF 模型文件");
    let init_dir = initial_dir.map(|p| HSTRING::from(p.as_os_str()));
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrInitialDir: init_dir
            .as_ref()
            .map_or(PCWSTR::null(), |s| PCWSTR(s.as_ptr())),
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut ofn) }.as_bool() {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if end > 0 {
            return Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])));
        }
    }
    None
}

pub fn pick_exe_files(owner: HWND) -> Vec<String> {
    let mut buf = vec![0u16; 65536];
    let filter: Vec<u16> = "Windows 应用 (*.exe)\0*.exe\0\0".encode_utf16().collect();
    let title = HSTRING::from("选择应用");
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_ALLOWMULTISELECT | OFN_EXPLORER,
        ..Default::default()
    };
    if !unsafe { GetOpenFileNameW(&mut ofn) }.as_bool() {
        return Vec::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut start = 0usize;
    while start < buf.len() {
        let len = buf[start..].iter().position(|&c| c == 0).unwrap_or(0);
        if len == 0 {
            break;
        }
        parts.push(String::from_utf16_lossy(&buf[start..start + len]));
        start += len + 1;
    }
    if parts.is_empty() {
        return Vec::new();
    }
    if parts.len() == 1 {
        Path::new(&parts[0])
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| vec![s.to_lowercase()])
            .unwrap_or_default()
    } else {
        parts[1..]
            .iter()
            .filter_map(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
            .map(|s| s.to_lowercase())
            .collect()
    }
}

pub fn pick_export_file(owner: HWND) -> Option<PathBuf> {
    pick_save_json_csv(owner, "导出翻译记录", "translations.json")
}

pub fn pick_glossary_import_file(owner: HWND) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let filter: Vec<u16> =
        "术语表文件 (*.json;*.csv)\0*.json;*.csv\0JSON 文件 (*.json)\0*.json\0CSV 表格 (*.csv)\0*.csv\0\0"
            .encode_utf16()
            .collect();
    let title = HSTRING::from("导入术语表（JSON / CSV）");
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut ofn) }.as_bool() {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if end > 0 {
            return Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])));
        }
    }
    None
}

pub fn pick_glossary_export_file(owner: HWND) -> Option<PathBuf> {
    pick_save_json_csv(owner, "导出术语表", "glossary.json")
}

pub fn pick_doc_file(owner: HWND) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let filter: Vec<u16> =
        "支持的文档 (*.md;*.txt;*.srt)\0*.md;*.txt;*.srt\0Markdown (*.md)\0*.md\0SRT 字幕 (*.srt)\0*.srt\0纯文本 (*.txt)\0*.txt\0\0"
            .encode_utf16()
            .collect();
    let title = HSTRING::from("选择要翻译的文档或字幕文件");
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut ofn) }.as_bool() {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if end > 0 {
            return Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])));
        }
    }
    None
}

pub fn pick_anki_export_file(owner: HWND) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    for (i, ch) in "bluefeather-vocab.tsv".encode_utf16().enumerate() {
        buf[i] = ch;
    }
    let filter: Vec<u16> = "Anki 卡片 (*.tsv)\0*.tsv\0\0".encode_utf16().collect();
    let def_ext = HSTRING::from("tsv");
    let title = HSTRING::from("导出 Anki 闪卡（TSV）");
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        lpstrDefExt: PCWSTR(def_ext.as_ptr()),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_EXPLORER,
        ..Default::default()
    };
    if unsafe { GetSaveFileNameW(&mut ofn) }.as_bool() {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if end > 0 {
            let mut path = PathBuf::from(String::from_utf16_lossy(&buf[..end]));
            if path.extension().is_none() {
                path.set_extension("tsv");
            }
            return Some(path);
        }
    }
    None
}

pub fn pick_image_or_doc_file(owner: HWND) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let filter: Vec<u16> = concat!(
        "文档与图片 (*.txt;*.md;*.srt;*.png;*.jpg;*.jpeg;*.bmp;*.webp)\0",
        "*.txt;*.md;*.srt;*.png;*.jpg;*.jpeg;*.bmp;*.webp\0",
        "文档与字幕 (*.txt;*.md;*.srt)\0*.txt;*.md;*.srt\0",
        "图片文件 (*.png;*.jpg;*.jpeg;*.bmp;*.webp)\0*.png;*.jpg;*.jpeg;*.bmp;*.webp\0\0"
    )
    .encode_utf16()
    .collect();
    let title = HSTRING::from("选择要翻译的文档或图片");
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut ofn) }.as_bool() {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if end > 0 {
            return Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])));
        }
    }
    None
}

fn pick_save_json_csv(owner: HWND, title_str: &str, default_name: &str) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    for (i, ch) in default_name.encode_utf16().enumerate() {
        buf[i] = ch;
    }
    let filter: Vec<u16> = "JSON 文件 (*.json)\0*.json\0CSV 表格 (*.csv)\0*.csv\0\0"
        .encode_utf16()
        .collect();
    let def_ext = HSTRING::from("json");
    let title = HSTRING::from(title_str);
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        lpstrDefExt: PCWSTR(def_ext.as_ptr()),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_EXPLORER,
        ..Default::default()
    };
    if unsafe { GetSaveFileNameW(&mut ofn) }.as_bool() {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if end > 0 {
            let mut path = PathBuf::from(String::from_utf16_lossy(&buf[..end]));
            if ofn.nFilterIndex == 2 && path.extension().and_then(|e| e.to_str()) != Some("csv") {
                path.set_extension("csv");
            }
            return Some(path);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Shared Direct2D 方案 A · 晴空流体 Modal Dialog Engine
// ---------------------------------------------------------------------------

pub(super) trait FluentDialogModel {
    #[allow(clippy::too_many_arguments)]
    fn paint(
        &mut self,
        c: &mut Canvas<'_>,
        w: f32,
        h: f32,
        sc: f32,
        dpi: u32,
        pal: Palette,
        hover: Option<u32>,
        pressed: Option<u32>,
        hits: &mut Vec<HitBox<u32>>,
    );
    /// Return `true` to close the modal dialog.
    fn on_click(&mut self, hwnd: HWND, id: u32, anchor: D2D_RECT_F, y: f32) -> bool;
    fn on_double_click(&mut self, _hwnd: HWND, _id: u32) -> bool {
        false
    }
    fn on_wheel(&mut self, _delta: i32, _x: f32, _y: f32) -> bool {
        false
    }
    /// Return `true` if a scrollbar drag started at `(x, y)` and mouse capture should be held.
    fn on_mouse_down(&mut self, _x: f32, _y: f32) -> bool {
        false
    }
    /// Called during active drag capture.
    fn on_drag(&mut self, _x: f32, _y: f32) -> bool {
        false
    }
    fn on_drag_end(&mut self) {}
    /// Handle keydown inside the dialog (returns `(consumed, should_close)`).
    fn on_key_down(&mut self, _hwnd: HWND, _vk: u32) -> (bool, bool) {
        (false, false)
    }
    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        false
    }
    /// Handle `WM_COMMAND` notifications from child controls (returns `true` to repaint).
    fn on_command(&mut self, _hwnd: HWND, _ctrl_id: u16, _notify_code: u16) -> bool {
        false
    }
    /// Optional periodic timer tick (returns `true` to repaint).
    fn on_timer(&mut self, _hwnd: HWND) -> bool {
        false
    }
    /// Reposition child controls on live `WM_DPICHANGED`.
    fn on_dpi_changed(&mut self, _hwnd: HWND, _dpi: u32, _font: HFONT) {}
}

struct FluentModalHost {
    hwnd: HWND,
    dpi: u32,
    palette: Palette,
    surface: D2dSurface,
    edit_brush: HBRUSH,
    edit_font: HFONT,
    hits: Vec<HitBox<u32>>,
    hover: Option<u32>,
    pressed: Option<u32>,
    dragging: bool,
    model: Option<Box<dyn FluentDialogModel>>,
}

thread_local! {
    static FLUENT_MODALS: RefCell<Vec<FluentModalHost>> = const { RefCell::new(Vec::new()) };
}

static FLUENT_MODAL_CLASS: OnceLock<()> = OnceLock::new();

fn ensure_fluent_modal_class() {
    FLUENT_MODAL_CLASS.get_or_init(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(fluent_modal_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("BluefeatherFluentD2dDialog"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    });
}

pub(super) fn repaint_hwnd(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

pub(super) fn make_edit_font(dpi: u32, pt: i32) -> HFONT {
    let height = -((pt as f64) * (dpi as f64) / 72.0).round() as i32;
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            w!("Microsoft YaHei UI"),
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_fluent_edit(
    parent: HWND,
    initial: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: usize,
    font: HFONT,
) -> HWND {
    let txt_w = HSTRING::from(initial);
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            &txt_w,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | (ES_AUTOHSCROLL as u32)),
            x,
            y,
            w,
            h,
            parent,
            HMENU(id as _),
            hinst,
            None,
        )
        .unwrap_or_default()
    };
    unsafe {
        SendMessageW(hwnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    hwnd
}

pub(super) fn get_win_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let got = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..got as usize])
    }
}

pub(super) fn set_win_text(hwnd: HWND, text: &str) {
    let w = HSTRING::from(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, &w);
    }
}

pub(super) fn show_dropdown_menu(
    hwnd: HWND,
    anchor: D2D_RECT_F,
    items: &[(String, bool)],
) -> Option<usize> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for (i, (label, checked)) in items.iter().enumerate() {
            if label == "---" {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            } else {
                let wlabel = HSTRING::from(label.as_str());
                let flags = if *checked {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, flags, i + 1, &wlabel);
            }
        }
        let mut pt = POINT {
            x: anchor.left as i32,
            y: anchor.bottom as i32 + 2,
        };
        let _ = ClientToScreen(hwnd, &mut pt);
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
        if cmd.0 > 0 {
            Some((cmd.0 as usize) - 1)
        } else {
            None
        }
    }
}

pub(super) fn draw_input_shell(c: &Canvas<'_>, r: D2D_RECT_F, sc: f32, pal: &Palette) {
    c.fill_round_rect(r, 8.0 * sc, pal.card, 1.0);
    c.stroke_round_rect(
        r,
        8.0 * sc,
        if pal.dark { 0xFFFFFF } else { 0x000000 },
        if pal.dark { 0.11 } else { 0.09 },
        1.0,
    );
}

pub(super) fn draw_dropdown_pill(
    c: &mut Canvas<'_>,
    r: D2D_RECT_F,
    label: &str,
    hovered: bool,
    pressed: bool,
    sc: f32,
    pal: &Palette,
) {
    let bg = if pressed {
        pal.pressed
    } else if hovered {
        pal.hover
    } else {
        pal.card
    };
    let rad = 8.0 * sc;
    c.fill_round_rect(r, rad, bg, 1.0);
    c.stroke_round_rect(
        r,
        rad,
        if pal.dark { 0xFFFFFF } else { 0x000000 },
        if pal.dark { 0.11 } else { 0.09 },
        1.0,
    );
    c.draw_text(
        label,
        D2D_RECT_F {
            left: r.left + 12.0 * sc,
            top: r.top,
            right: r.right - 24.0 * sc,
            bottom: r.bottom,
        },
        12.0 * sc,
        0,
        0,
        pal.ink,
        false,
    );
    c.draw_icon(
        IconKind::Chevron,
        D2D_RECT_F {
            left: r.right - 22.0 * sc,
            top: r.top + (r.bottom - r.top - 12.0 * sc) * 0.5,
            right: r.right - 10.0 * sc,
            bottom: r.bottom - (r.bottom - r.top - 12.0 * sc) * 0.5,
        },
        pal.muted,
    );
}

pub(super) fn rect_contains(r: D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

fn next_tab_index(len: usize, current: Option<usize>, reverse: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match current {
        None => {
            if reverse {
                len - 1
            } else {
                0
            }
        }
        Some(i) => {
            if reverse {
                (i + len - 1) % len
            } else {
                (i + 1) % len
            }
        }
    })
}

fn collect_tabbable_child_inputs(dialog: HWND) -> Vec<(HWND, bool)> {
    let mut out = Vec::new();
    let mut cur = unsafe { GetWindow(dialog, GW_CHILD) }.unwrap_or_default();
    while !cur.0.is_null() {
        let style = unsafe { GetWindowLongPtrW(cur, GWL_STYLE) } as u32;
        let visible = (style & WS_VISIBLE.0) != 0;
        let disabled = (style & WS_DISABLED.0) != 0;
        let tabstop = (style & WS_TABSTOP.0) != 0;
        if visible && !disabled && tabstop {
            let mut cls = [0u16; 32];
            let n = unsafe { GetClassNameW(cur, &mut cls) };
            let cname = String::from_utf16_lossy(&cls[..n as usize]);
            if cname.eq_ignore_ascii_case("EDIT") {
                out.push((cur, true));
            } else if cname.eq_ignore_ascii_case("RICHEDIT50W") {
                out.push((cur, false));
            }
        }
        cur = unsafe { GetWindow(cur, GW_HWNDNEXT) }.unwrap_or_default();
    }
    out
}

fn cycle_tab_focus(dialog: HWND, reverse: bool) -> bool {
    let inputs = collect_tabbable_child_inputs(dialog);
    if inputs.is_empty() {
        return false;
    }
    let focused = unsafe { GetFocus() };
    let cur_idx = inputs.iter().position(|(h, _)| *h == focused);
    if inputs.len() == 1 && cur_idx == Some(0) && !inputs[0].1 {
        return false;
    }
    let Some(next_idx) = next_tab_index(inputs.len(), cur_idx, reverse) else {
        return false;
    };
    let (target, is_single_edit) = inputs[next_idx];
    unsafe {
        let _ = SetFocus(target);
        if is_single_edit {
            SendMessageW(target, EM_SETSEL, WPARAM(0), LPARAM(-1));
        }
    }
    true
}

unsafe extern "system" fn fluent_modal_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLOSE => {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let suggested = *(lparam.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        m.dpi = new_dpi.max(96);
                        let new_font = make_edit_font(m.dpi, 10);
                        let old_font = std::mem::replace(&mut m.edit_font, new_font);
                        if let Some(ref mut model) = m.model {
                            model.on_dpi_changed(hwnd, m.dpi, m.edit_font);
                        }
                        let _ = DeleteObject(HGDIOBJ(old_font.0));
                        m.surface.discard();
                    }
                }
            });
            repaint_hwnd(hwnd);
            return LRESULT(0);
        }
        WM_TIMER => {
            let mut need_paint = false;
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        if let Some(ref mut model) = m.model {
                            need_paint = model.on_timer(hwnd);
                        }
                    }
                }
            });
            if need_paint {
                repaint_hwnd(hwnd);
            }
            return LRESULT(0);
        }
        WM_COMMAND => {
            let ctrl_id = (wparam.0 & 0xFFFF) as u16;
            let notify_code = ((wparam.0 >> 16) & 0xFFFF) as u16;
            let mut extracted: Option<Box<dyn FluentDialogModel>> = None;
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        extracted = m.model.take();
                    }
                }
            });
            if let Some(mut model) = extracted {
                let changed = model.on_command(hwnd, ctrl_id, notify_code);
                FLUENT_MODALS.with(|s| {
                    if let Ok(mut v) = s.try_borrow_mut() {
                        if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                            m.model = Some(model);
                        }
                    }
                });
                if changed {
                    repaint_hwnd(hwnd);
                    return LRESULT(0);
                }
            }
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as _);
            let brush = FLUENT_MODALS.with(|s| {
                s.try_borrow().ok().and_then(|v| {
                    v.iter().rev().find(|m| m.hwnd == hwnd).map(|m| {
                        SetTextColor(hdc, COLORREF(rgb_to_colorref(m.palette.ink)));
                        SetBkColor(hdc, COLORREF(rgb_to_colorref(m.palette.card)));
                        m.edit_brush
                    })
                })
            });
            if let Some(b) = brush {
                return LRESULT(b.0 as isize);
            }
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let w = (rc.right - rc.left).max(1) as f32;
            let h = (rc.bottom - rc.top).max(1) as f32;
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        let sc = m.dpi as f32 / 96.0;
                        let dpi = m.dpi;
                        let pal = m.palette;
                        let hover = m.hover;
                        let pressed = m.pressed;
                        let mut new_hits = Vec::new();
                        if let Some(mut model) = m.model.take() {
                            m.surface.paint_hdc(hdc, |c| {
                                c.clear(pal.canvas);
                                model.paint(c, w, h, sc, dpi, pal, hover, pressed, &mut new_hits);
                            });
                            m.model = Some(model);
                        }
                        m.hits = new_hits;
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let is_btn = FLUENT_MODALS.with(|s| {
                s.try_borrow()
                    .ok()
                    .and_then(|v| v.iter().rev().find(|m| m.hwnd == hwnd).map(|m| m.hover.is_some()))
                    .unwrap_or(false)
            });
            if is_btn {
                if let Ok(cur) = LoadCursorW(None, IDC_HAND) {
                    SetCursor(cur);
                    return LRESULT(1);
                }
            }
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
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        if m.dragging {
                            if let Some(ref mut model) = m.model {
                                if model.on_drag(x, y) {
                                    repaint_hwnd(hwnd);
                                }
                            }
                            return;
                        }
                        let next = m.hits.iter().rev().find(|hb| hb.contains(x, y)).map(|hb| hb.id);
                        if next != m.hover {
                            m.hover = next;
                            repaint_hwnd(hwnd);
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        if m.hover.is_some() {
                            m.hover = None;
                            repaint_hwnd(hwnd);
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut started_drag = false;
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        if let Some(ref mut model) = m.model {
                            if model.on_mouse_down(x, y) {
                                m.dragging = true;
                                started_drag = true;
                                repaint_hwnd(hwnd);
                                return;
                            }
                        }
                        m.pressed = m.hits.iter().rev().find(|hb| hb.contains(x, y)).map(|hb| hb.id);
                        repaint_hwnd(hwnd);
                    }
                }
            });
            if started_drag {
                SetCapture(hwnd);
            }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        let was_dragging = m.dragging;
                        let had_pressed = m.pressed.take().is_some();
                        m.dragging = false;
                        if was_dragging {
                            if let Some(ref mut model) = m.model {
                                model.on_drag_end();
                            }
                        }
                        if was_dragging || had_pressed {
                            repaint_hwnd(hwnd);
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let ended_drag = FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        if m.dragging {
                            m.dragging = false;
                            if let Some(ref mut model) = m.model {
                                model.on_drag_end();
                            }
                            repaint_hwnd(hwnd);
                            return true;
                        }
                    }
                }
                false
            });
            if ended_drag {
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut extracted: Option<(Box<dyn FluentDialogModel>, u32, D2D_RECT_F)> = None;
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        let prev = m.pressed.take();
                        let hit_box = m.hits.iter().rev().find(|hb| hb.contains(x, y)).copied();
                        if prev.is_some() && prev == hit_box.map(|hb| hb.id) {
                            if let Some(model) = m.model.take() {
                                let hb = hit_box.unwrap();
                                extracted = Some((model, hb.id, hb.rect));
                            }
                        } else {
                            repaint_hwnd(hwnd);
                        }
                    }
                }
            });
            if let Some((mut model, id, rect)) = extracted {
                let close = model.on_click(hwnd, id, rect, y);
                FLUENT_MODALS.with(|s| {
                    if let Ok(mut v) = s.try_borrow_mut() {
                        if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                            m.model = Some(model);
                        }
                    }
                });
                repaint_hwnd(hwnd);
                if close {
                    PostQuitMessage(0);
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDBLCLK => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut extracted: Option<(Box<dyn FluentDialogModel>, u32)> = None;
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        if let Some(hb) = m.hits.iter().rev().find(|hb| hb.contains(x, y)).copied() {
                            if let Some(model) = m.model.take() {
                                extracted = Some((model, hb.id));
                            }
                        }
                    }
                }
            });
            if let Some((mut model, id)) = extracted {
                let close = model.on_double_click(hwnd, id);
                FLUENT_MODALS.with(|s| {
                    if let Ok(mut v) = s.try_borrow_mut() {
                        if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                            m.model = Some(model);
                        }
                    }
                });
                repaint_hwnd(hwnd);
                if close {
                    PostQuitMessage(0);
                }
            }
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            let _ = ScreenToClient(hwnd, &mut pt);
            let mut changed = false;
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        if let Some(ref mut model) = m.model {
                            changed = model.on_wheel(delta, pt.x as f32, pt.y as f32);
                        }
                    }
                }
            });
            if changed {
                repaint_hwnd(hwnd);
                return LRESULT(0);
            }
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub(super) fn run_fluent_dialog<F>(
    owner: HWND,
    title: &str,
    logical_w: i32,
    logical_h: i32,
    palette: Palette,
    build: F,
) where
    F: FnOnce(HWND, u32, HFONT) -> Box<dyn FluentDialogModel>,
{
    ensure_fluent_modal_class();
    let init_dpi = if owner.0.is_null() {
        96
    } else {
        window_dpi(owner)
    };
    let mut cx = 640;
    let mut cy = 400;
    if !owner.0.is_null() {
        let mut orc = RECT::default();
        if unsafe { GetWindowRect(owner, &mut orc) }.is_ok() {
            cx = (orc.left + orc.right) / 2;
            cy = (orc.top + orc.bottom) / 2;
        }
    }
    let mon = if !owner.0.is_null() {
        monitor_at(cx, cy)
    } else {
        let m = monitor_at(0, 0);
        cx = (m.work.left + m.work.right) / 2;
        cy = (m.work.top + m.work.bottom) / 2;
        m
    };
    let w = scale_px(logical_w, init_dpi).min(mon.work.right - mon.work.left - 24);
    let h = scale_px(logical_h, init_dpi).min(mon.work.bottom - mon.work.top - 48);
    let x = (cx - w / 2).clamp(mon.work.left + 12, (mon.work.right - w - 12).max(mon.work.left));
    let y = (cy - h / 2).clamp(mon.work.top + 12, (mon.work.bottom - h - 12).max(mon.work.top));

    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let title_w = HSTRING::from(title);
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            w!("BluefeatherFluentD2dDialog"),
            &title_w,
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            owner,
            None,
            hinst,
            None,
        )
        .unwrap_or_default()
    };
    // Query actual per-monitor DPI so HiDPI dialogs stay crisp even when opened with null owner.
    let dpi = window_dpi(hwnd);
    let w = scale_px(logical_w, dpi).min(mon.work.right - mon.work.left - 24);
    let h = scale_px(logical_h, dpi).min(mon.work.bottom - mon.work.top - 48);
    let x = (cx - w / 2).clamp(mon.work.left + 12, (mon.work.right - w - 12).max(mon.work.left));
    let y = (cy - h / 2).clamp(mon.work.top + 12, (mon.work.bottom - h - 12).max(mon.work.top));
    unsafe {
        let _ = MoveWindow(hwnd, x, y, w, h, false);
    }
    decorate_window(
        hwnd,
        palette.dark,
        Some(palette.canvas),
        Some(palette.ink),
        false,
        false,
    );
    set_window_border_color(hwnd, Some(palette.border));

    let edit_brush = unsafe { CreateSolidBrush(COLORREF(rgb_to_colorref(palette.card))) };
    let edit_font = make_edit_font(dpi, 10);
    let model = build(hwnd, dpi, edit_font);

    FLUENT_MODALS.with(|s| {
        s.borrow_mut().push(FluentModalHost {
            hwnd,
            dpi,
            palette,
            surface: D2dSurface::new(hwnd),
            edit_brush,
            edit_font,
            hits: Vec::new(),
            hover: None,
            pressed: None,
            dragging: false,
            model: Some(model),
        });
    });

    if !owner.0.is_null() {
        unsafe {
            let _ = EnableWindow(owner, false);
        }
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        repaint_hwnd(hwnd);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let belongs_to_modal = msg.hwnd == hwnd || IsChild(hwnd, msg.hwnd).as_bool();
            if msg.message == WM_MOUSEWHEEL && belongs_to_modal && msg.hwnd != hwnd {
                let mut cls = [0u16; 32];
                let n = GetClassNameW(msg.hwnd, &mut cls);
                let cname = String::from_utf16_lossy(&cls[..n as usize]);
                if cname.eq_ignore_ascii_case("EDIT") {
                    let _ = SendMessageW(hwnd, WM_MOUSEWHEEL, msg.wParam, msg.lParam);
                    continue;
                }
            }
            // Route Esc inside an open sibling PreviewDialog (e.g. opened from CompareDialog)
            // cleanly to PreviewDialog without closing the underlying modal dialog.
            if msg.message == WM_KEYDOWN
                && msg.wParam.0 == VK_ESCAPE.0 as usize
                && !belongs_to_modal
                && super::preview::handle_escape_for_any_preview_hwnd(msg.hwnd)
            {
                continue;
            }
            if belongs_to_modal && (msg.message == WM_KEYDOWN || msg.message == WM_SYSKEYDOWN) {
                let vk = msg.wParam.0 as u32;
                let mut extracted: Option<Box<dyn FluentDialogModel>> = None;
                FLUENT_MODALS.with(|s| {
                    if let Ok(mut v) = s.try_borrow_mut() {
                        if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                            extracted = m.model.take();
                        }
                    }
                });
                let mut consumed = false;
                let mut close_now = false;
                if let Some(mut model) = extracted {
                    let (c, cl) = model.on_key_down(hwnd, vk);
                    consumed = c;
                    close_now = cl;
                    FLUENT_MODALS.with(|s| {
                        if let Ok(mut v) = s.try_borrow_mut() {
                            if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                                m.model = Some(model);
                            }
                        }
                    });
                }
                if consumed {
                    repaint_hwnd(hwnd);
                    if close_now {
                        PostQuitMessage(0);
                    }
                    continue;
                }
            }
            if belongs_to_modal && msg.message == WM_KEYDOWN && msg.wParam.0 == VK_ESCAPE.0 as usize
            {
                PostQuitMessage(0);
                continue;
            }
            if belongs_to_modal && msg.message == WM_KEYDOWN && msg.wParam.0 == VK_TAB.0 as usize {
                let ctrl = ((GetKeyState(VK_CONTROL.0 as i32) as u16) & 0x8000) != 0;
                let alt = ((GetKeyState(VK_MENU.0 as i32) as u16) & 0x8000) != 0;
                if !ctrl && !alt {
                    let shift = ((GetKeyState(VK_SHIFT.0 as i32) as u16) & 0x8000) != 0;
                    if cycle_tab_focus(hwnd, shift) {
                        continue;
                    }
                }
            }
            if belongs_to_modal && msg.message == WM_KEYDOWN && msg.wParam.0 == VK_RETURN.0 as usize
            {
                let mut cls = [0u16; 32];
                let n = GetClassNameW(msg.hwnd, &mut cls);
                let cname = String::from_utf16_lossy(&cls[..n as usize]);
                if !cname.eq_ignore_ascii_case("RICHEDIT50W") {
                    let mut extracted: Option<Box<dyn FluentDialogModel>> = None;
                    FLUENT_MODALS.with(|s| {
                        if let Ok(mut v) = s.try_borrow_mut() {
                            if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                                extracted = m.model.take();
                            }
                        }
                    });
                    if let Some(mut model) = extracted {
                        let handled_close = model.on_enter_key(hwnd);
                        FLUENT_MODALS.with(|s| {
                            if let Ok(mut v) = s.try_borrow_mut() {
                                if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                                    m.model = Some(model);
                                }
                            }
                        });
                        repaint_hwnd(hwnd);
                        if handled_close {
                            PostQuitMessage(0);
                            continue;
                        }
                    }
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if !owner.0.is_null() {
            let _ = EnableWindow(owner, true);
            let _ = SetForegroundWindow(owner);
        }
        let _ = DestroyWindow(hwnd);
    }

    FLUENT_MODALS.with(|s| {
        let mut v = s.borrow_mut();
        if let Some(pos) = v.iter().rposition(|m| m.hwnd == hwnd) {
            let mut host = v.remove(pos);
            host.surface.discard();
            unsafe {
                let _ = DeleteObject(HGDIOBJ(host.edit_brush.0));
                let _ = DeleteObject(HGDIOBJ(host.edit_font.0));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::richedit::RichEditBox;
    use std::cell::Cell;
    use std::rc::Rc;

    struct DummyModal {
        drag_ended: Rc<Cell<bool>>,
    }

    impl FluentDialogModel for DummyModal {
        fn paint(
            &mut self,
            _c: &mut Canvas<'_>,
            _w: f32,
            _h: f32,
            _sc: f32,
            _dpi: u32,
            _pal: Palette,
            _hover: Option<u32>,
            _pressed: Option<u32>,
            _hits: &mut Vec<HitBox<u32>>,
        ) {
        }

        fn on_click(&mut self, _hwnd: HWND, _id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
            false
        }

        fn on_drag_end(&mut self) {
            self.drag_ended.set(true);
        }
    }

    #[test]
    fn tab_index_cycles_forward_and_reverse_cleanly() {
        assert_eq!(next_tab_index(0, None, false), None);
        assert_eq!(next_tab_index(1, None, false), Some(0));
        assert_eq!(next_tab_index(1, None, true), Some(0));
        assert_eq!(next_tab_index(3, None, false), Some(0));
        assert_eq!(next_tab_index(3, None, true), Some(2));
        assert_eq!(next_tab_index(3, Some(0), false), Some(1));
        assert_eq!(next_tab_index(3, Some(2), false), Some(0));
        assert_eq!(next_tab_index(3, Some(0), true), Some(2));
        assert_eq!(next_tab_index(3, Some(2), true), Some(1));
    }

    #[test]
    fn fluent_modal_capturechanged_and_tab_collection_work_live_win32() {
        ensure_fluent_modal_class();
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_DLGMODALFRAME,
                w!("BluefeatherFluentD2dDialog"),
                w!("Test"),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                320,
                220,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create modal host")
        };
        let pal = Palette::for_dark(true);
        let edit_brush = unsafe { CreateSolidBrush(COLORREF(rgb_to_colorref(pal.card))) };
        let edit_font = make_edit_font(96, 10);
        let drag_ended = Rc::new(Cell::new(false));

        let e1 = create_fluent_edit(hwnd, "one", 10, 10, 120, 24, 1, edit_font);
        let e2 = create_fluent_edit(hwnd, "two", 10, 44, 120, 24, 2, edit_font);
        let ro_rich = RichEditBox::create_with_scrollbar(
            hwnd, 3, true, pal.card, pal.ink, "", 10, 3, false,
        )
        .expect("ro richedit");
        let rw_rich = RichEditBox::create_with_scrollbar(
            hwnd, 4, false, pal.card, pal.ink, "", 10, 3, false,
        )
        .expect("rw richedit");

        // Tab collection must pick up visible editable EDIT + RICHEDIT50W in order, skipping read-only
        let tabbable = collect_tabbable_child_inputs(hwnd);
        assert_eq!(tabbable.len(), 3, "expected 2 EDITs + 1 editable RICHEDIT50W");
        assert_eq!(tabbable[0], (e1, true));
        assert_eq!(tabbable[1], (e2, true));
        assert_eq!(tabbable[2], (rw_rich.hwnd, false));
        assert!(!tabbable.iter().any(|(h, _)| *h == ro_rich.hwnd));

        // WM_CAPTURECHANGED must clear dragging, pressed, and notify model.on_drag_end()
        FLUENT_MODALS.with(|s| {
            s.borrow_mut().push(FluentModalHost {
                hwnd,
                dpi: 96,
                palette: pal,
                surface: D2dSurface::new(hwnd),
                edit_brush,
                edit_font,
                hits: Vec::new(),
                hover: None,
                pressed: Some(7),
                dragging: true,
                model: Some(Box::new(DummyModal {
                    drag_ended: Rc::clone(&drag_ended),
                })),
            });
        });
        unsafe {
            SendMessageW(hwnd, WM_CAPTURECHANGED, WPARAM(0), LPARAM(0));
        }
        assert!(drag_ended.get(), "WM_CAPTURECHANGED must invoke on_drag_end()");
        FLUENT_MODALS.with(|s| {
            let mut v = s.borrow_mut();
            let pos = v.iter().rposition(|m| m.hwnd == hwnd).unwrap();
            assert!(!v[pos].dragging, "WM_CAPTURECHANGED must clear dragging");
            assert!(v[pos].pressed.is_none(), "WM_CAPTURECHANGED must clear pressed");
            let mut host = v.remove(pos);
            host.surface.discard();
            unsafe {
                let _ = DeleteObject(HGDIOBJ(host.edit_brush.0));
                let _ = DeleteObject(HGDIOBJ(host.edit_font.0));
            }
        });
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}
