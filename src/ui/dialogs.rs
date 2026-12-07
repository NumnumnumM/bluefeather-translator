//! 方案 A · 晴空流体 (Fluent Mica) Direct2D modal dialogs & native file pickers:
//! Unified Direct2D + DirectWrite cards, pill buttons, Fluent toggles, popup
//! pickers, smooth virtualized Direct2D lists, and seamless borderless RichEdit
//! controls with matching Fluent overlay pill scrollbars in both Light & Dark mode.

use crate::core::config::{is_valid_exe_name, Hotkey, InteractionSettings};
use crate::core::document::merge_soft_lines;
use crate::core::glossary::{Glossary, GlossaryEntry, MAX_ENTRIES, MAX_TERM_LENGTH};
use crate::core::history::{export_records, HistoryRecord, HistoryStore, MAX_HISTORY};
use crate::core::languages::{language_label, TARGET_LANGUAGES};
use crate::core::prompt::{validate_prompt_template, DEFAULT_PROMPT_TEMPLATE};
use crate::core::rich_text::RichText;
use crate::platform::theme::{decorate_window, monitor_at, rgb_to_colorref, scale_px, window_dpi};
use crate::ui::d2d::{BtnStyle, Canvas, D2dSurface, HitBox, IconKind};
use crate::ui::palette::Palette;
use crate::ui::richedit::RichEditBox;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreateFontW, CreateSolidBrush, DeleteObject, EndPaint,
    InvalidateRect, SetBkColor, SetTextColor, FW_NORMAL, HBRUSH, HDC, HFONT, HGDIOBJ, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST,
    OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetClientRect, GetMessageW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, LoadCursorW, MessageBoxW, MoveWindow, PostQuitMessage, RegisterClassExW,
    SendMessageW,
    SetCursor, SetForegroundWindow, SetWindowTextW, ShowWindow, TrackPopupMenuEx, TranslateMessage,
    ES_AUTOHSCROLL, HMENU, IDC_ARROW, IDC_HAND, IDYES, MB_ICONERROR, MB_ICONINFORMATION,
    MB_ICONQUESTION, MB_OK, MB_YESNO, MF_CHECKED, MF_STRING, MSG, SW_SHOW, TPM_LEFTALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_TOPALIGN, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
    WM_CTLCOLOREDIT, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SETCURSOR, WM_SETFONT, WNDCLASSEXW, WS_CAPTION,
    WS_CHILD, WS_CLIPCHILDREN, WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

// ---------------------------------------------------------------------------
// Native Message Boxes & File Pickers (unchanged public API)
// ---------------------------------------------------------------------------

pub fn show_info(owner: HWND, title: &str, msg: &str) {
    let t = HSTRING::from(title);
    let m = HSTRING::from(msg);
    unsafe {
        MessageBoxW(owner, &m, &t, MB_OK | MB_ICONINFORMATION);
    }
}

pub fn show_error(owner: HWND, title: &str, msg: &str) {
    let t = HSTRING::from(title);
    let m = HSTRING::from(msg);
    unsafe {
        MessageBoxW(owner, &m, &t, MB_OK | MB_ICONERROR);
    }
}

pub fn confirm_yes_no(owner: HWND, title: &str, msg: &str) -> bool {
    let t = HSTRING::from(title);
    let m = HSTRING::from(msg);
    unsafe { MessageBoxW(owner, &m, &t, MB_YESNO | MB_ICONQUESTION) == IDYES }
}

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
        lpstrInitialDir: init_dir.as_ref().map_or(PCWSTR::null(), |s| PCWSTR(s.as_ptr())),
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
    let mut buf = vec![0u16; 32768];
    for (i, ch) in "translations.json".encode_utf16().enumerate() {
        buf[i] = ch;
    }
    let filter: Vec<u16> = "JSON 文件 (*.json)\0*.json\0CSV 表格 (*.csv)\0*.csv\0\0"
        .encode_utf16()
        .collect();
    let def_ext = HSTRING::from("json");
    let title = HSTRING::from("导出翻译记录");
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

trait FluentDialogModel {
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
    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        false
    }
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
            style: windows::Win32::UI::WindowsAndMessaging::CS_DBLCLKS,
            lpfnWndProc: Some(fluent_modal_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("BluefeatherFluentD2dDialog"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    });
}

fn repaint_hwnd(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn make_edit_font(dpi: u32, pt: i32) -> HFONT {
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

fn create_fluent_edit(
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

fn get_win_text(hwnd: HWND) -> String {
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

fn set_win_text(hwnd: HWND, text: &str) {
    let w = HSTRING::from(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, &w);
    }
}

fn show_dropdown_menu(hwnd: HWND, anchor: D2D_RECT_F, items: &[(String, bool)]) -> Option<usize> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for (i, (label, checked)) in items.iter().enumerate() {
            let wlabel = HSTRING::from(label.as_str());
            let flags = if *checked {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, i + 1, &wlabel);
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

fn draw_input_shell(c: &Canvas<'_>, r: D2D_RECT_F, sc: f32, pal: &Palette) {
    c.fill_round_rect(r, 7.0 * sc, pal.card, 1.0);
    c.stroke_round_rect(r, 7.0 * sc, pal.border, 1.0, 1.0);
}

fn draw_dropdown_pill(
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
    let rad = 7.0 * sc;
    c.fill_round_rect(r, rad, bg, 1.0);
    c.stroke_round_rect(r, rad, pal.border, 1.0, 1.0);
    c.draw_text(
        label,
        D2D_RECT_F {
            left: r.left + 10.0 * sc,
            top: r.top,
            right: r.right - 22.0 * sc,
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
            left: r.right - 20.0 * sc,
            top: r.top + (r.bottom - r.top - 12.0 * sc) * 0.5,
            right: r.right - 8.0 * sc,
            bottom: r.bottom - (r.bottom - r.top - 12.0 * sc) * 0.5,
        },
        pal.muted,
    );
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
            FLUENT_MODALS.with(|s| {
                if let Ok(mut v) = s.try_borrow_mut() {
                    if let Some(m) = v.iter_mut().rev().find(|m| m.hwnd == hwnd) {
                        m.pressed = m.hits.iter().rev().find(|hb| hb.contains(x, y)).map(|hb| hb.id);
                        repaint_hwnd(hwnd);
                    }
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            // Extract model temporarily so dropdown menus or nested dialogs never hit RefCell conflicts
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
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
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

fn run_fluent_dialog<F>(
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
    let dpi = if owner.0.is_null() {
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
    let mon = monitor_at(cx, cy);
    let w = scale_px(logical_w, dpi).min(mon.work.right - mon.work.left - 24);
    let h = scale_px(logical_h, dpi).min(mon.work.bottom - mon.work.top - 48);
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
    // Query actual per-monitor DPI of the created window so HiDPI scaling is 100% consistent
    // even when opened with a null owner (e.g. from the tray) or across mixed-DPI monitors.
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
        repaint_hwnd(hwnd);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            if msg.message == WM_KEYDOWN && msg.wParam.0 == VK_ESCAPE.0 as usize {
                PostQuitMessage(0);
                continue;
            }
            if msg.message == WM_KEYDOWN && msg.wParam.0 == VK_RETURN.0 as usize {
                // Only handle Enter on single-line EDITs / main dialog, not inside multiline RichEdit
                let mut cls = [0u16; 32];
                let n = windows::Win32::UI::WindowsAndMessaging::GetClassNameW(msg.hwnd, &mut cls);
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

// ---------------------------------------------------------------------------
// 1. Profile Name Dialog (Fluent Direct2D)
// ---------------------------------------------------------------------------

struct ProfileNameModel {
    title: String,
    edit: HWND,
    error: String,
    out: Arc<RefCell<Option<String>>>,
}

impl FluentDialogModel for ProfileNameModel {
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
    ) {
        c.draw_text(
            &self.title,
            D2D_RECT_F {
                left: 20.0 * sc,
                top: 14.0 * sc,
                right: w - 20.0 * sc,
                bottom: 36.0 * sc,
            },
            14.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        let inp_r = D2D_RECT_F {
            left: 20.0 * sc,
            top: 44.0 * sc,
            right: w - 20.0 * sc,
            bottom: 78.0 * sc,
        };
        draw_input_shell(c, inp_r, sc, &pal);

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: 20.0 * sc,
                    top: 84.0 * sc,
                    right: w - 20.0 * sc,
                    bottom: 102.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.error,
                false,
            );
        }

        let by = h - 46.0 * sc;
        let bh = 32.0 * sc;
        let ok_r = D2D_RECT_F {
            left: w - 20.0 * sc - 84.0 * sc,
            top: by,
            right: w - 20.0 * sc,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: ok_r.left - 8.0 * sc - 76.0 * sc,
            top: by,
            right: ok_r.left - 8.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(
            cancel_r,
            "取消",
            None,
            BtnStyle::Secondary,
            hover == Some(2),
            pressed == Some(2),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            ok_r,
            "确定",
            None,
            BtnStyle::Primary,
            hover == Some(1),
            pressed == Some(1),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 2, rect: cancel_r, enabled: true });
        hits.push(HitBox { id: 1, rect: ok_r, enabled: true });
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            1 => self.submit(),
            2 => true,
            _ => false,
        }
    }

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        self.submit()
    }
}

impl ProfileNameModel {
    fn submit(&mut self) -> bool {
        let val = get_win_text(self.edit);
        match crate::core::config::validate_profile_name(&val) {
            Ok(valid) => {
                *self.out.borrow_mut() = Some(valid);
                true
            }
            Err(e) => {
                self.error = e;
                false
            }
        }
    }
}

pub fn open_profile_name_dialog(
    owner: HWND,
    title: &str,
    initial: &str,
    palette: Palette,
) -> Option<String> {
    let result = Arc::new(RefCell::new(None));
    let out = Arc::clone(&result);
    let init_s = initial.to_string();
    let heading = format!("{title}（请输入配置名称）");

    run_fluent_dialog(owner, title, 400, 195, palette, move |hwnd, dpi, font| {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let edit = create_fluent_edit(
            hwnd,
            &init_s,
            px(28),
            px(52),
            (cw - px(56)).max(120),
            px(20),
            11,
            font,
        );
        unsafe {
            let _ = SetFocus(edit);
        }
        Box::new(ProfileNameModel {
            title: heading,
            edit,
            error: String::new(),
            out,
        })
    });
    let val = result.borrow().clone();
    val
}

// ---------------------------------------------------------------------------
// 2. Prompt Template Dialog (`翻译提示词模板` — Fluent Direct2D)
// ---------------------------------------------------------------------------

struct PromptModel {
    editor: RichEditBox,
    error: String,
    out: Arc<RefCell<Option<Option<String>>>>,
}

impl FluentDialogModel for PromptModel {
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
    ) {
        c.draw_text(
            "自定义翻译提示词模板",
            D2D_RECT_F {
                left: 20.0 * sc,
                top: 14.0 * sc,
                right: w - 20.0 * sc,
                bottom: 38.0 * sc,
            },
            15.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "模板须包含 {text} 和 {target_language}，字面花括号请写作 {{ 和 }}。",
            D2D_RECT_F {
                left: 20.0 * sc,
                top: 38.0 * sc,
                right: w - 20.0 * sc,
                bottom: 56.0 * sc,
            },
            11.5 * sc,
            0,
            0,
            pal.muted,
            false,
        );

        // Quick variable insertion chips
        let chip_y = 64.0 * sc;
        let chip_h = 24.0 * sc;
        let c1 = D2D_RECT_F {
            left: 20.0 * sc,
            top: chip_y,
            right: 20.0 * sc + 132.0 * sc,
            bottom: chip_y + chip_h,
        };
        let c2 = D2D_RECT_F {
            left: c1.right + 8.0 * sc,
            top: chip_y,
            right: c1.right + 8.0 * sc + 78.0 * sc,
            bottom: chip_y + chip_h,
        };
        c.draw_pill_button(
            c1,
            "+ {target_language}",
            None,
            BtnStyle::SoftAccent,
            hover == Some(10),
            pressed == Some(10),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            c2,
            "+ {text}",
            None,
            BtnStyle::SoftAccent,
            hover == Some(11),
            pressed == Some(11),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 10, rect: c1, enabled: true });
        hits.push(HitBox { id: 11, rect: c2, enabled: true });

        // Elevated Fluent Editor Card
        let card = D2D_RECT_F {
            left: 20.0 * sc,
            top: 98.0 * sc,
            right: w - 20.0 * sc,
            bottom: h - 76.0 * sc,
        };
        c.draw_card(card, 11.0 * sc, pal.card, pal.border, pal.dark);

        if let Some(ss) = self.editor.scroll_state() {
            let tr = D2D_RECT_F {
                left: card.right - 12.0 * sc,
                top: card.top + 10.0 * sc,
                right: card.right - 2.0 * sc,
                bottom: card.bottom - 10.0 * sc,
            };
            c.draw_fluent_scrollbar(tr, ss.ratio_top, ss.ratio_size, false, false, sc, &pal);
        }

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: 20.0 * sc,
                    top: card.bottom + 6.0 * sc,
                    right: w - 20.0 * sc,
                    bottom: card.bottom + 24.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.error,
                false,
            );
        }

        // Footer action bar
        let by = h - 46.0 * sc;
        let bh = 32.0 * sc;
        let reset_r = D2D_RECT_F {
            left: 20.0 * sc,
            top: by,
            right: 20.0 * sc + 114.0 * sc,
            bottom: by + bh,
        };
        let save_r = D2D_RECT_F {
            left: w - 20.0 * sc - 96.0 * sc,
            top: by,
            right: w - 20.0 * sc,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: save_r.left - 8.0 * sc - 78.0 * sc,
            top: by,
            right: save_r.left - 8.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(
            reset_r,
            "恢复默认模板",
            Some(IconKind::Reload),
            BtnStyle::Secondary,
            hover == Some(3),
            pressed == Some(3),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            cancel_r,
            "取消",
            None,
            BtnStyle::Secondary,
            hover == Some(2),
            pressed == Some(2),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            save_r,
            "保存模板",
            None,
            BtnStyle::Primary,
            hover == Some(1),
            pressed == Some(1),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 3, rect: reset_r, enabled: true });
        hits.push(HitBox { id: 2, rect: cancel_r, enabled: true });
        hits.push(HitBox { id: 1, rect: save_r, enabled: true });
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            10 => {
                let mut cur = self.editor.get_text();
                cur.push_str("{target_language}");
                self.editor.set_plain(&cur);
                self.error.clear();
                false
            }
            11 => {
                let mut cur = self.editor.get_text();
                cur.push_str("{text}");
                self.editor.set_plain(&cur);
                self.error.clear();
                false
            }
            3 => {
                self.editor.set_plain(DEFAULT_PROMPT_TEMPLATE);
                self.error.clear();
                false
            }
            1 => {
                let raw = self.editor.get_text();
                match validate_prompt_template(&raw) {
                    Ok(valid) => {
                        let stored = if valid == DEFAULT_PROMPT_TEMPLATE {
                            None
                        } else {
                            Some(valid)
                        };
                        *self.out.borrow_mut() = Some(stored);
                        true
                    }
                    Err(e) => {
                        self.error = e;
                        false
                    }
                }
            }
            2 => true,
            _ => false,
        }
    }
}

pub fn open_prompt_dialog(
    owner: HWND,
    current: Option<&str>,
    palette: Palette,
) -> Option<Option<String>> {
    let result = Arc::new(RefCell::new(None));
    let out = Arc::clone(&result);
    let init = current.unwrap_or(DEFAULT_PROMPT_TEMPLATE).to_string();

    run_fluent_dialog(owner, "翻译提示词模板", 600, 410, palette, move |hwnd, dpi, _font| {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        let mut editor = RichEditBox::create_with_scrollbar(
            hwnd,
            12,
            false,
            palette.card,
            palette.ink,
            "",
            11,
            4,
            false,
        )
        .unwrap();
        editor.set_bounds(
            px(34),
            px(110),
            (cw - px(68)).max(120),
            (ch - px(198)).max(80),
        );
        editor.set_plain(&init);
        unsafe {
            let _ = SetFocus(editor.hwnd);
        }
        Box::new(PromptModel {
            editor,
            error: String::new(),
            out,
        })
    });
    let val = result.borrow().clone();
    val
}

// ---------------------------------------------------------------------------
// 3. Source Text Correction Dialog (`校正原文` — Fluent Direct2D)
// ---------------------------------------------------------------------------

struct SourceEditorModel {
    editor: RichEditBox,
    error: String,
    out: Arc<RefCell<Option<String>>>,
}

impl FluentDialogModel for SourceEditorModel {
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
    ) {
        c.draw_text(
            "校正原文",
            D2D_RECT_F {
                left: 20.0 * sc,
                top: 14.0 * sc,
                right: w - 20.0 * sc,
                bottom: 38.0 * sc,
            },
            15.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "修改 OCR 识别或选中的文字后重新翻译，支持一键合并 PDF 软折行。",
            D2D_RECT_F {
                left: 20.0 * sc,
                top: 38.0 * sc,
                right: w - 20.0 * sc,
                bottom: 56.0 * sc,
            },
            11.5 * sc,
            0,
            0,
            pal.muted,
            false,
        );

        let card = D2D_RECT_F {
            left: 20.0 * sc,
            top: 66.0 * sc,
            right: w - 20.0 * sc,
            bottom: h - 76.0 * sc,
        };
        c.draw_card(card, 11.0 * sc, pal.card, pal.border, pal.dark);
        if let Some(ss) = self.editor.scroll_state() {
            let tr = D2D_RECT_F {
                left: card.right - 12.0 * sc,
                top: card.top + 10.0 * sc,
                right: card.right - 2.0 * sc,
                bottom: card.bottom - 10.0 * sc,
            };
            c.draw_fluent_scrollbar(tr, ss.ratio_top, ss.ratio_size, false, false, sc, &pal);
        }

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: 20.0 * sc,
                    top: card.bottom + 6.0 * sc,
                    right: w - 20.0 * sc,
                    bottom: card.bottom + 24.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.error,
                false,
            );
        }

        let by = h - 46.0 * sc;
        let bh = 32.0 * sc;
        let merge_r = D2D_RECT_F {
            left: 20.0 * sc,
            top: by,
            right: 20.0 * sc + 108.0 * sc,
            bottom: by + bh,
        };
        let ok_r = D2D_RECT_F {
            left: w - 20.0 * sc - 96.0 * sc,
            top: by,
            right: w - 20.0 * sc,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: ok_r.left - 8.0 * sc - 78.0 * sc,
            top: by,
            right: ok_r.left - 8.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(
            merge_r,
            "合并折行",
            Some(IconKind::Wand),
            BtnStyle::Secondary,
            hover == Some(3),
            pressed == Some(3),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            cancel_r,
            "取消",
            None,
            BtnStyle::Secondary,
            hover == Some(2),
            pressed == Some(2),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            ok_r,
            "重新翻译",
            None,
            BtnStyle::Primary,
            hover == Some(1),
            pressed == Some(1),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 3, rect: merge_r, enabled: true });
        hits.push(HitBox { id: 2, rect: cancel_r, enabled: true });
        hits.push(HitBox { id: 1, rect: ok_r, enabled: true });
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            3 => {
                let raw = self.editor.get_text();
                self.editor.set_plain(&merge_soft_lines(&raw));
                self.error.clear();
                false
            }
            1 => {
                let val = self.editor.get_text();
                if val.trim().is_empty() {
                    self.error = "请保留要翻译的原文。".into();
                    return false;
                }
                if val.chars().count() > crate::core::backend::MAX_DOCUMENT_CHARS {
                    self.error = "原文超出单次最大长度限制。".into();
                    return false;
                }
                *self.out.borrow_mut() = Some(val);
                true
            }
            2 => true,
            _ => false,
        }
    }
}

pub fn open_source_editor(owner: HWND, initial: &str, palette: Palette) -> Option<String> {
    let result = Arc::new(RefCell::new(None));
    let out = Arc::clone(&result);
    let init = initial.replace("\r\n", "\n");

    run_fluent_dialog(owner, "校正原文", 660, 470, palette, move |hwnd, dpi, _font| {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        let mut editor = RichEditBox::create_with_scrollbar(
            hwnd,
            12,
            false,
            palette.card,
            palette.ink,
            "",
            11,
            4,
            false,
        )
        .unwrap();
        editor.set_bounds(
            px(34),
            px(78),
            (cw - px(68)).max(120),
            (ch - px(166)).max(100),
        );
        editor.set_plain(&init);
        unsafe {
            let _ = SetFocus(editor.hwnd);
        }
        Box::new(SourceEditorModel {
            editor,
            error: String::new(),
            out,
        })
    });
    let val = result.borrow().clone();
    val
}

// ---------------------------------------------------------------------------
// 4. Interaction Settings Dialog (`快捷键与应用规则` — Fluent Direct2D)
// ---------------------------------------------------------------------------

struct InteractionModel {
    ed_sel: HWND,
    ed_scr: HWND,
    apps_box: RichEditBox,
    error: String,
    out: Arc<RefCell<Option<InteractionSettings>>>,
}

impl FluentDialogModel for InteractionModel {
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
    ) {
        // Card 1: Hotkeys
        let c1 = D2D_RECT_F {
            left: 20.0 * sc,
            top: 16.0 * sc,
            right: w - 20.0 * sc,
            bottom: 146.0 * sc,
        };
        c.draw_card(c1, 11.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            "全局快捷键",
            D2D_RECT_F {
                left: c1.left + 16.0 * sc,
                top: c1.top + 10.0 * sc,
                right: c1.right - 16.0 * sc,
                bottom: c1.top + 30.0 * sc,
            },
            13.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "划词翻译",
            D2D_RECT_F {
                left: c1.left + 16.0 * sc,
                top: c1.top + 40.0 * sc,
                right: c1.left + 106.0 * sc,
                bottom: c1.top + 68.0 * sc,
            },
            12.0 * sc,
            0,
            0,
            pal.muted,
            false,
        );
        draw_input_shell(
            c,
            D2D_RECT_F {
                left: c1.left + 110.0 * sc,
                top: c1.top + 38.0 * sc,
                right: c1.right - 16.0 * sc,
                bottom: c1.top + 68.0 * sc,
            },
            sc,
            &pal,
        );
        c.draw_text(
            "截屏翻译",
            D2D_RECT_F {
                left: c1.left + 16.0 * sc,
                top: c1.top + 78.0 * sc,
                right: c1.left + 106.0 * sc,
                bottom: c1.top + 106.0 * sc,
            },
            12.0 * sc,
            0,
            0,
            pal.muted,
            false,
        );
        draw_input_shell(
            c,
            D2D_RECT_F {
                left: c1.left + 110.0 * sc,
                top: c1.top + 76.0 * sc,
                right: c1.right - 16.0 * sc,
                bottom: c1.top + 106.0 * sc,
            },
            sc,
            &pal,
        );
        c.draw_text(
            "格式示例：Ctrl + Alt + T 或 Ctrl + Alt + O",
            D2D_RECT_F {
                left: c1.left + 110.0 * sc,
                top: c1.top + 109.0 * sc,
                right: c1.right - 16.0 * sc,
                bottom: c1.top + 125.0 * sc,
            },
            10.8 * sc,
            0,
            0,
            pal.muted,
            false,
        );

        // Card 2: Shortcut-only apps
        let c2 = D2D_RECT_F {
            left: 20.0 * sc,
            top: 158.0 * sc,
            right: w - 20.0 * sc,
            bottom: h - 76.0 * sc,
        };
        c.draw_card(c2, 11.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            "仅使用快捷键的应用",
            D2D_RECT_F {
                left: c2.left + 16.0 * sc,
                top: c2.top + 10.0 * sc,
                right: c2.right - 120.0 * sc,
                bottom: c2.top + 32.0 * sc,
            },
            13.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "每行填写一个 .exe 文件名（在这些应用中不弹悬停图标）",
            D2D_RECT_F {
                left: c2.left + 16.0 * sc,
                top: c2.top + 31.0 * sc,
                right: c2.right - 120.0 * sc,
                bottom: c2.top + 48.0 * sc,
            },
            11.0 * sc,
            0,
            0,
            pal.muted,
            false,
        );
        let browse_r = D2D_RECT_F {
            left: c2.right - 16.0 * sc - 96.0 * sc,
            top: c2.top + 14.0 * sc,
            right: c2.right - 16.0 * sc,
            bottom: c2.top + 42.0 * sc,
        };
        c.draw_pill_button(
            browse_r,
            "浏览应用…",
            None,
            BtnStyle::Secondary,
            hover == Some(3),
            pressed == Some(3),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 3, rect: browse_r, enabled: true });

        let inner_box = D2D_RECT_F {
            left: c2.left + 14.0 * sc,
            top: c2.top + 54.0 * sc,
            right: c2.right - 14.0 * sc,
            bottom: c2.bottom - 12.0 * sc,
        };
        draw_input_shell(c, inner_box, sc, &pal);
        if let Some(ss) = self.apps_box.scroll_state() {
            let tr = D2D_RECT_F {
                left: inner_box.right - 10.0 * sc,
                top: inner_box.top + 6.0 * sc,
                right: inner_box.right - 2.0 * sc,
                bottom: inner_box.bottom - 6.0 * sc,
            };
            c.draw_fluent_scrollbar(tr, ss.ratio_top, ss.ratio_size, false, false, sc, &pal);
        }

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: 20.0 * sc,
                    top: c2.bottom + 6.0 * sc,
                    right: w - 20.0 * sc,
                    bottom: c2.bottom + 24.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.error,
                false,
            );
        }

        let by = h - 46.0 * sc;
        let bh = 32.0 * sc;
        let save_r = D2D_RECT_F {
            left: w - 20.0 * sc - 96.0 * sc,
            top: by,
            right: w - 20.0 * sc,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: save_r.left - 8.0 * sc - 78.0 * sc,
            top: by,
            right: save_r.left - 8.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(
            cancel_r,
            "取消",
            None,
            BtnStyle::Secondary,
            hover == Some(2),
            pressed == Some(2),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            save_r,
            "保存规则",
            None,
            BtnStyle::Primary,
            hover == Some(1),
            pressed == Some(1),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 2, rect: cancel_r, enabled: true });
        hits.push(HitBox { id: 1, rect: save_r, enabled: true });
    }

    fn on_click(&mut self, hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            3 => {
                let picked = pick_exe_files(hwnd);
                if !picked.is_empty() {
                    let mut lines = self.apps_box.get_text().trim().to_string();
                    for name in picked {
                        if !lines.is_empty() {
                            lines.push('\n');
                        }
                        lines.push_str(&name);
                    }
                    self.apps_box.set_plain(&lines);
                }
                false
            }
            1 => self.submit(),
            2 => true,
            _ => false,
        }
    }

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        self.submit()
    }
}

impl InteractionModel {
    fn submit(&mut self) -> bool {
        let sel = match Hotkey::parse(&get_win_text(self.ed_sel)) {
            Ok(k) => k,
            Err(e) => {
                self.error = e;
                return false;
            }
        };
        let scr = match Hotkey::parse(&get_win_text(self.ed_scr)) {
            Ok(k) => k,
            Err(e) => {
                self.error = e;
                return false;
            }
        };
        if sel == scr {
            self.error = "划词翻译和截屏翻译需要使用不同的快捷键。".into();
            return false;
        }
        let mut set = BTreeSet::new();
        for line in self.apps_box.get_text().lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if !is_valid_exe_name(t) {
                self.error = "应用规则中请填写 .exe 文件名，例如 msedge.exe。".into();
                return false;
            }
            set.insert(t.to_lowercase());
        }
        *self.out.borrow_mut() = Some(InteractionSettings {
            selection: sel,
            screenshot: scr,
            shortcut_only: set,
        });
        true
    }
}

pub fn open_interaction_dialog(
    owner: HWND,
    current: &InteractionSettings,
    palette: Palette,
) -> Option<InteractionSettings> {
    let result = Arc::new(RefCell::new(None));
    let out = Arc::clone(&result);
    let sel_init = current.selection.label();
    let scr_init = current.screenshot.label();
    let apps_init: String = current
        .shortcut_only
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");

    run_fluent_dialog(owner, "快捷键与应用规则", 520, 440, palette, move |hwnd, dpi, font| {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        let ed_sel = create_fluent_edit(
            hwnd,
            &sel_init,
            px(138),
            px(60),
            (cw - px(182)).max(120),
            px(20),
            11,
            font,
        );
        let ed_scr = create_fluent_edit(
            hwnd,
            &scr_init,
            px(138),
            px(98),
            (cw - px(182)).max(120),
            px(20),
            12,
            font,
        );
        let mut apps_box = RichEditBox::create_with_scrollbar(
            hwnd,
            13,
            false,
            palette.card,
            palette.ink,
            "",
            10,
            3,
            false,
        )
        .unwrap();
        apps_box.set_bounds(
            px(42),
            px(220),
            (cw - px(92)).max(120),
            (ch - px(316)).max(64),
        );
        apps_box.set_plain(&apps_init);
        Box::new(InteractionModel {
            ed_sel,
            ed_scr,
            apps_box,
            error: String::new(),
            out,
        })
    });
    let val = result.borrow().clone();
    val
}

// ---------------------------------------------------------------------------
// 5. Aligned Paragraph Reading Dialog (`段落对照` — Fluent Direct2D)
// ---------------------------------------------------------------------------

struct AlignedModel {
    segments: Vec<(RichText, RichText)>,
    selected: usize,
    scroll_px: f32,
    list_rect: D2D_RECT_F,
    orig_box: RichEditBox,
    tr_box: RichEditBox,
}

impl FluentDialogModel for AlignedModel {
    fn paint(
        &mut self,
        c: &mut Canvas<'_>,
        w: f32,
        h: f32,
        sc: f32,
        _dpi: u32,
        pal: Palette,
        hover: Option<u32>,
        _pressed: Option<u32>,
        hits: &mut Vec<HitBox<u32>>,
    ) {
        let pad = 16.0 * sc;
        let list_w = 230.0 * sc;
        let left_card = D2D_RECT_F {
            left: pad,
            top: pad,
            right: pad + list_w,
            bottom: h - pad,
        };
        c.draw_card(left_card, 11.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            &format!("段落目录（共 {} 段）", self.segments.len()),
            D2D_RECT_F {
                left: left_card.left + 14.0 * sc,
                top: left_card.top + 10.0 * sc,
                right: left_card.right - 14.0 * sc,
                bottom: left_card.top + 32.0 * sc,
            },
            12.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_line(
            left_card.left + 12.0 * sc,
            left_card.top + 36.0 * sc,
            left_card.right - 12.0 * sc,
            left_card.top + 36.0 * sc,
            pal.border,
            0.55,
            1.0,
        );

        let body = D2D_RECT_F {
            left: left_card.left + 8.0 * sc,
            top: left_card.top + 42.0 * sc,
            right: left_card.right - 14.0 * sc,
            bottom: left_card.bottom - 10.0 * sc,
        };
        self.list_rect = body;
        let row_h = 36.0 * sc;
        let total_h = (self.segments.len() as f32) * row_h;
        let vis_h = (body.bottom - body.top).max(1.0);
        let max_scroll = (total_h - vis_h).max(0.0);
        self.scroll_px = self.scroll_px.clamp(0.0, max_scroll);

        for (i, (src, _)) in self.segments.iter().enumerate() {
            let ry = body.top + (i as f32) * row_h - self.scroll_px;
            if ry + row_h < body.top || ry > body.bottom {
                continue;
            }
            let r = D2D_RECT_F {
                left: body.left,
                top: ry.max(body.top) + 2.0 * sc,
                right: body.right,
                bottom: (ry + row_h).min(body.bottom) - 2.0 * sc,
            };
            if r.bottom - r.top < 14.0 * sc {
                continue;
            }
            let id = 100 + i as u32;
            let is_sel = i == self.selected;
            if is_sel {
                c.fill_round_rect(r, 7.0 * sc, pal.accent_soft, 1.0);
                c.stroke_round_rect(r, 7.0 * sc, pal.border_accent, 0.85, 1.0);
            } else if hover == Some(id) {
                c.fill_round_rect(r, 7.0 * sc, pal.hover, 1.0);
            }
            let flat = src.text.split_whitespace().collect::<Vec<_>>().join(" ");
            let preview = if flat.chars().count() > 22 {
                format!("{}…", flat.chars().take(21).collect::<String>())
            } else {
                flat
            };
            c.draw_text(
                &format!("{}. {}", i + 1, preview),
                D2D_RECT_F {
                    left: r.left + 10.0 * sc,
                    top: r.top,
                    right: r.right - 8.0 * sc,
                    bottom: r.bottom,
                },
                12.0 * sc,
                if is_sel { 1 } else { 0 },
                0,
                if is_sel { pal.accent_text } else { pal.ink },
                false,
            );
            hits.push(HitBox { id, rect: r, enabled: true });
        }

        if max_scroll > 1.0 {
            let tr = D2D_RECT_F {
                left: left_card.right - 11.0 * sc,
                top: body.top,
                right: left_card.right - 3.0 * sc,
                bottom: body.bottom,
            };
            c.draw_fluent_scrollbar(
                tr,
                self.scroll_px / max_scroll,
                (vis_h / total_h).clamp(0.14, 0.92),
                false,
                false,
                sc,
                &pal,
            );
        }

        // Right dual cards
        let rx = left_card.right + 14.0 * sc;
        let half_h = ((h - pad * 2.0 - 14.0 * sc) * 0.5).max(120.0 * sc);
        let top_card = D2D_RECT_F {
            left: rx,
            top: pad,
            right: w - pad,
            bottom: pad + half_h,
        };
        let bot_card = D2D_RECT_F {
            left: rx,
            top: top_card.bottom + 14.0 * sc,
            right: w - pad,
            bottom: h - pad,
        };
        c.draw_card(top_card, 11.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            "原文",
            D2D_RECT_F {
                left: top_card.left + 14.0 * sc,
                top: top_card.top + 8.0 * sc,
                right: top_card.right - 14.0 * sc,
                bottom: top_card.top + 30.0 * sc,
            },
            12.5 * sc,
            1,
            0,
            pal.muted,
            false,
        );
        c.draw_line(
            top_card.left + 12.0 * sc,
            top_card.top + 34.0 * sc,
            top_card.right - 12.0 * sc,
            top_card.top + 34.0 * sc,
            pal.border,
            0.55,
            1.0,
        );
        if let Some(ss) = self.orig_box.scroll_state() {
            let tr = D2D_RECT_F {
                left: top_card.right - 11.0 * sc,
                top: top_card.top + 40.0 * sc,
                right: top_card.right - 3.0 * sc,
                bottom: top_card.bottom - 10.0 * sc,
            };
            c.draw_fluent_scrollbar(tr, ss.ratio_top, ss.ratio_size, false, false, sc, &pal);
        }

        c.draw_card(bot_card, 11.0 * sc, pal.card_result, pal.border_accent, pal.dark);
        c.draw_text(
            "译文",
            D2D_RECT_F {
                left: bot_card.left + 14.0 * sc,
                top: bot_card.top + 8.0 * sc,
                right: bot_card.right - 14.0 * sc,
                bottom: bot_card.top + 30.0 * sc,
            },
            12.5 * sc,
            1,
            0,
            pal.accent_text,
            false,
        );
        c.draw_line(
            bot_card.left + 12.0 * sc,
            bot_card.top + 34.0 * sc,
            bot_card.right - 12.0 * sc,
            bot_card.top + 34.0 * sc,
            pal.border,
            0.55,
            1.0,
        );
        if let Some(ss) = self.tr_box.scroll_state() {
            let tr = D2D_RECT_F {
                left: bot_card.right - 11.0 * sc,
                top: bot_card.top + 40.0 * sc,
                right: bot_card.right - 3.0 * sc,
                bottom: bot_card.bottom - 10.0 * sc,
            };
            c.draw_fluent_scrollbar(tr, ss.ratio_top, ss.ratio_size, false, false, sc, &pal);
        }
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        if id >= 100 {
            let idx = (id - 100) as usize;
            if idx < self.segments.len() {
                self.selected = idx;
                self.orig_box.set_rich_text(&self.segments[idx].0);
                self.tr_box.set_rich_text(&self.segments[idx].1);
            }
        }
        false
    }

    fn on_wheel(&mut self, delta: i32, x: f32, y: f32) -> bool {
        if x >= self.list_rect.left
            && x <= self.list_rect.right + 16.0
            && y >= self.list_rect.top
            && y <= self.list_rect.bottom
        {
            self.scroll_px = (self.scroll_px - (delta as f32) * 0.45).max(0.0);
            return true;
        }
        false
    }
}

pub fn open_aligned_reading(owner: HWND, segments: &[(RichText, RichText)], palette: Palette) {
    if segments.is_empty() {
        return;
    }
    let segs = segments.to_vec();
    let title = format!("段落对照 · 共 {} 段", segs.len());

    run_fluent_dialog(owner, &title, 860, 560, palette, move |hwnd, dpi, _font| {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        let pad = px(16);
        let rx = pad + px(230) + px(14);
        let rw = (cw - rx - pad - px(28)).max(160);
        let half_h = ((ch - pad * 2 - px(14)) / 2).max(px(120));

        let mut orig_box = RichEditBox::create_with_scrollbar(
            hwnd,
            21,
            true,
            palette.card,
            palette.ink,
            "",
            11,
            4,
            false,
        )
        .unwrap();
        orig_box.set_bounds(rx + px(14), pad + px(40), rw, (half_h - px(52)).max(48));

        let mut tr_box = RichEditBox::create_with_scrollbar(
            hwnd,
            22,
            true,
            palette.card_result,
            palette.ink,
            "",
            12,
            6,
            false,
        )
        .unwrap();
        tr_box.set_bounds(
            rx + px(14),
            pad + half_h + px(14) + px(40),
            rw,
            (ch - (pad + half_h + px(14)) - pad - px(52)).max(48),
        );

        orig_box.set_rich_text(&segs[0].0);
        tr_box.set_rich_text(&segs[0].1);

        Box::new(AlignedModel {
            segments: segs,
            selected: 0,
            scroll_px: 0.0,
            list_rect: D2D_RECT_F::default(),
            orig_box,
            tr_box,
        })
    });
}

// ---------------------------------------------------------------------------
// 6. Glossary Dialog (`术语表` — Fluent Direct2D)
// ---------------------------------------------------------------------------

struct GlossaryModel {
    entries: Vec<GlossaryEntry>,
    protect_literals: bool,
    editing: Option<usize>,
    scroll_px: f32,
    list_rect: D2D_RECT_F,
    lang_choices: Vec<(String, String)>,
    selected_lang: usize,
    ed_src: HWND,
    ed_tr: HWND,
    error: String,
    out: Arc<RefCell<Option<Glossary>>>,
}

impl GlossaryModel {
    fn apply_form(&mut self) -> bool {
        let src = get_win_text(self.ed_src).trim().to_string();
        let tr = get_win_text(self.ed_tr).trim().to_string();
        if src.is_empty() {
            self.error = "请输入原文词语。".into();
            return false;
        }
        if src.chars().count().max(tr.chars().count()) > MAX_TERM_LENGTH
            || src.chars().chain(tr.chars()).any(|ch| (ch as u32) < 32)
        {
            self.error = "词语长度超限或包含控制字符。".into();
            return false;
        }
        let target = self
            .lang_choices
            .get(self.selected_lang)
            .map(|(c, _)| c.clone())
            .unwrap_or_default();
        let existing = self
            .entries
            .iter()
            .position(|e| e.source.eq_ignore_ascii_case(&src) && e.target == target);
        if let (Some(ed), Some(ex)) = (self.editing, existing) {
            if ed != ex {
                self.error = "这个原文词语和目标语言已有条目。".into();
                return false;
            }
        }
        let entry = GlossaryEntry {
            source: src,
            translation: tr,
            target,
        };
        if let Some(idx) = self.editing.or(existing) {
            self.entries[idx] = entry;
        } else if self.entries.len() < MAX_ENTRIES {
            self.entries.push(entry);
        } else {
            self.error = "术语表条目数已达上限。".into();
            return false;
        }
        self.editing = None;
        set_win_text(self.ed_src, "");
        set_win_text(self.ed_tr, "");
        self.error.clear();
        true
    }
}

impl FluentDialogModel for GlossaryModel {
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
    ) {
        // Header
        c.draw_text(
            "术语表与代码保护",
            D2D_RECT_F {
                left: 20.0 * sc,
                top: 14.0 * sc,
                right: w - 160.0 * sc,
                bottom: 38.0 * sc,
            },
            15.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        let badge_txt = format!("共 {} 条 · 上限 {MAX_ENTRIES}", self.entries.len());
        let badge_r = D2D_RECT_F {
            left: w - 20.0 * sc - 134.0 * sc,
            top: 16.0 * sc,
            right: w - 20.0 * sc,
            bottom: 38.0 * sc,
        };
        c.fill_round_rect(badge_r, 11.0 * sc, pal.accent_soft, 1.0);
        c.draw_text(&badge_txt, badge_r, 11.0 * sc, 1, 1, pal.accent_text, false);

        // Card 1: Entries Table/List
        let c1 = D2D_RECT_F {
            left: 20.0 * sc,
            top: 48.0 * sc,
            right: w - 20.0 * sc,
            bottom: 242.0 * sc,
        };
        c.draw_card(c1, 11.0 * sc, pal.card, pal.border, pal.dark);

        // Column header strip
        c.fill_rect(
            D2D_RECT_F {
                left: c1.left + 1.0,
                top: c1.top + 1.0,
                right: c1.right - 1.0,
                bottom: c1.top + 30.0 * sc,
            },
            pal.subtle,
            1.0,
        );
        c.draw_line(
            c1.left + 1.0,
            c1.top + 30.0 * sc,
            c1.right - 1.0,
            c1.top + 30.0 * sc,
            pal.border,
            0.7,
            1.0,
        );
        let col1_x = c1.left + 16.0 * sc;
        let col2_x = c1.left + (c1.right - c1.left) * 0.42;
        let col3_x = c1.right - 118.0 * sc;
        c.draw_text(
            "原文词语",
            D2D_RECT_F { left: col1_x, top: c1.top, right: col2_x - 8.0 * sc, bottom: c1.top + 30.0 * sc },
            11.5 * sc,
            1,
            0,
            pal.muted,
            false,
        );
        c.draw_text(
            "固定译法（留空保留原文）",
            D2D_RECT_F { left: col2_x, top: c1.top, right: col3_x - 8.0 * sc, bottom: c1.top + 30.0 * sc },
            11.5 * sc,
            1,
            0,
            pal.muted,
            false,
        );
        c.draw_text(
            "目标语言",
            D2D_RECT_F { left: col3_x, top: c1.top, right: c1.right - 16.0 * sc, bottom: c1.top + 30.0 * sc },
            11.5 * sc,
            1,
            0,
            pal.muted,
            false,
        );

        let body = D2D_RECT_F {
            left: c1.left + 6.0 * sc,
            top: c1.top + 34.0 * sc,
            right: c1.right - 14.0 * sc,
            bottom: c1.bottom - 6.0 * sc,
        };
        self.list_rect = body;

        if self.entries.is_empty() {
            c.draw_text(
                "暂无术语条目 · 在下方输入原文与译法后点击「添加 / 更新」",
                body,
                12.0 * sc,
                0,
                1,
                pal.muted,
                false,
            );
        } else {
            let row_h = 34.0 * sc;
            let total_h = (self.entries.len() as f32) * row_h;
            let vis_h = (body.bottom - body.top).max(1.0);
            let max_scroll = (total_h - vis_h).max(0.0);
            self.scroll_px = self.scroll_px.clamp(0.0, max_scroll);

            for (i, e) in self.entries.iter().enumerate() {
                let ry = body.top + (i as f32) * row_h - self.scroll_px;
                if ry + row_h < body.top || ry > body.bottom {
                    continue;
                }
                let r = D2D_RECT_F {
                    left: body.left,
                    top: ry.max(body.top) + 1.5 * sc,
                    right: body.right,
                    bottom: (ry + row_h).min(body.bottom) - 1.5 * sc,
                };
                if r.bottom - r.top < 14.0 * sc {
                    continue;
                }
                let id = 200 + i as u32;
                let is_sel = self.editing == Some(i);
                if is_sel {
                    c.fill_round_rect(r, 7.0 * sc, pal.accent_soft, 1.0);
                    c.stroke_round_rect(r, 7.0 * sc, pal.border_accent, 0.85, 1.0);
                } else if hover == Some(id) {
                    c.fill_round_rect(r, 7.0 * sc, pal.hover, 1.0);
                }
                c.draw_text(
                    &e.source,
                    D2D_RECT_F { left: col1_x, top: r.top, right: col2_x - 10.0 * sc, bottom: r.bottom },
                    12.0 * sc,
                    1,
                    0,
                    if is_sel { pal.accent_text } else { pal.ink },
                    false,
                );
                let tr_disp = if e.translation.is_empty() {
                    "保留原文"
                } else {
                    &e.translation
                };
                c.draw_text(
                    tr_disp,
                    D2D_RECT_F { left: col2_x, top: r.top, right: col3_x - 10.0 * sc, bottom: r.bottom },
                    12.0 * sc,
                    0,
                    0,
                    if e.translation.is_empty() { pal.muted } else { pal.ink },
                    false,
                );
                let lang_lbl = if e.target.is_empty() {
                    "全部语言"
                } else {
                    language_label(&e.target).unwrap_or(&e.target)
                };
                let pill = D2D_RECT_F {
                    left: col3_x,
                    top: r.top + (r.bottom - r.top - 20.0 * sc) * 0.5,
                    right: (col3_x + 86.0 * sc).min(r.right - 4.0 * sc),
                    bottom: r.bottom - (r.bottom - r.top - 20.0 * sc) * 0.5,
                };
                c.fill_round_rect(pill, 10.0 * sc, pal.subtle, 1.0);
                c.draw_text(lang_lbl, pill, 10.5 * sc, 0, 1, pal.muted, false);
                hits.push(HitBox { id, rect: r, enabled: true });
            }

            if max_scroll > 1.0 {
                let tr = D2D_RECT_F {
                    left: c1.right - 11.0 * sc,
                    top: body.top,
                    right: c1.right - 3.0 * sc,
                    bottom: body.bottom,
                };
                c.draw_fluent_scrollbar(
                    tr,
                    self.scroll_px / max_scroll,
                    (vis_h / total_h).clamp(0.14, 0.92),
                    false,
                    false,
                    sc,
                    &pal,
                );
            }
        }

        // Card 2: Entry Editor Form
        let c2 = D2D_RECT_F {
            left: 20.0 * sc,
            top: 254.0 * sc,
            right: w - 20.0 * sc,
            bottom: 374.0 * sc,
        };
        c.draw_card(c2, 11.0 * sc, pal.card, pal.border, pal.dark);
        let cw_in = c2.right - c2.left - 32.0 * sc;
        let f_w1 = (cw_in * 0.34).floor();
        let f_w2 = (cw_in * 0.34).floor();
        let f_x1 = c2.left + 16.0 * sc;
        let f_x2 = f_x1 + f_w1 + 10.0 * sc;
        let f_x3 = f_x2 + f_w2 + 10.0 * sc;

        c.draw_text("原文", D2D_RECT_F { left: f_x1, top: c2.top + 10.0 * sc, right: f_x1 + f_w1, bottom: c2.top + 28.0 * sc }, 11.5 * sc, 1, 0, pal.muted, false);
        c.draw_text("固定译法（留空保留原文）", D2D_RECT_F { left: f_x2, top: c2.top + 10.0 * sc, right: f_x2 + f_w2, bottom: c2.top + 28.0 * sc }, 11.5 * sc, 1, 0, pal.muted, false);
        c.draw_text("目标语言", D2D_RECT_F { left: f_x3, top: c2.top + 10.0 * sc, right: c2.right - 16.0 * sc, bottom: c2.top + 28.0 * sc }, 11.5 * sc, 1, 0, pal.muted, false);

        draw_input_shell(c, D2D_RECT_F { left: f_x1, top: c2.top + 32.0 * sc, right: f_x1 + f_w1, bottom: c2.top + 64.0 * sc }, sc, &pal);
        draw_input_shell(c, D2D_RECT_F { left: f_x2, top: c2.top + 32.0 * sc, right: f_x2 + f_w2, bottom: c2.top + 64.0 * sc }, sc, &pal);

        let lang_r = D2D_RECT_F {
            left: f_x3,
            top: c2.top + 32.0 * sc,
            right: c2.right - 16.0 * sc,
            bottom: c2.top + 64.0 * sc,
        };
        let lang_label = self
            .lang_choices
            .get(self.selected_lang)
            .map(|(_, l)| l.as_str())
            .unwrap_or("简体中文");
        draw_dropdown_pill(c, lang_r, lang_label, hover == Some(23), pressed == Some(23), sc, &pal);
        hits.push(HitBox { id: 23, rect: lang_r, enabled: true });

        let act_y = c2.top + 76.0 * sc;
        let act_h = 30.0 * sc;
        let b_new = D2D_RECT_F { left: f_x1, top: act_y, right: f_x1 + 72.0 * sc, bottom: act_y + act_h };
        let b_add = D2D_RECT_F { left: b_new.right + 8.0 * sc, top: act_y, right: b_new.right + 8.0 * sc + 102.0 * sc, bottom: act_y + act_h };
        let b_del = D2D_RECT_F { left: b_add.right + 8.0 * sc, top: act_y, right: b_add.right + 8.0 * sc + 88.0 * sc, bottom: act_y + act_h };

        c.draw_pill_button(b_new, "新建", None, BtnStyle::Secondary, hover == Some(30), pressed == Some(30), false, dpi, &pal);
        c.draw_pill_button(
            b_add,
            if self.editing.is_some() { "更新条目" } else { "添加条目" },
            None,
            BtnStyle::SoftAccent,
            hover == Some(31),
            pressed == Some(31),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(b_del, "删除所选", None, BtnStyle::Secondary, hover == Some(32), pressed == Some(32), self.editing.is_none(), dpi, &pal);
        hits.push(HitBox { id: 30, rect: b_new, enabled: true });
        hits.push(HitBox { id: 31, rect: b_add, enabled: true });
        hits.push(HitBox { id: 32, rect: b_del, enabled: self.editing.is_some() });

        // Card 3: Code & Literal Auto-Protection Toggle
        let c3 = D2D_RECT_F {
            left: 20.0 * sc,
            top: 386.0 * sc,
            right: w - 20.0 * sc,
            bottom: 442.0 * sc,
        };
        c.draw_card(c3, 11.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            "自动保留代码与技术标识",
            D2D_RECT_F { left: c3.left + 16.0 * sc, top: c3.top + 8.0 * sc, right: c3.right - 76.0 * sc, bottom: c3.top + 28.0 * sc },
            12.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "翻译时自动保护行内代码、命令、路径、URL、文件名和 --flags",
            D2D_RECT_F { left: c3.left + 16.0 * sc, top: c3.top + 29.0 * sc, right: c3.right - 76.0 * sc, bottom: c3.top + 46.0 * sc },
            11.0 * sc,
            0,
            0,
            pal.muted,
            false,
        );
        let tog_r = D2D_RECT_F {
            left: c3.right - 16.0 * sc - 40.0 * sc,
            top: c3.top + 18.0 * sc,
            right: c3.right - 16.0 * sc,
            bottom: c3.top + 38.0 * sc,
        };
        c.draw_toggle(tog_r, self.protect_literals, &pal);
        hits.push(HitBox { id: 24, rect: tog_r, enabled: true });

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: 20.0 * sc,
                    top: c3.bottom + 6.0 * sc,
                    right: w - 220.0 * sc,
                    bottom: c3.bottom + 24.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.error,
                false,
            );
        }

        // Footer
        let by = h - 46.0 * sc;
        let bh = 32.0 * sc;
        let save_r = D2D_RECT_F {
            left: w - 20.0 * sc - 102.0 * sc,
            top: by,
            right: w - 20.0 * sc,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: save_r.left - 8.0 * sc - 78.0 * sc,
            top: by,
            right: save_r.left - 8.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(cancel_r, "取消", None, BtnStyle::Secondary, hover == Some(2), pressed == Some(2), false, dpi, &pal);
        c.draw_pill_button(save_r, "保存术语表", None, BtnStyle::Primary, hover == Some(1), pressed == Some(1), false, dpi, &pal);
        hits.push(HitBox { id: 2, rect: cancel_r, enabled: true });
        hits.push(HitBox { id: 1, rect: save_r, enabled: true });
    }

    fn on_click(&mut self, hwnd: HWND, id: u32, anchor: D2D_RECT_F, _y: f32) -> bool {
        if id >= 200 {
            let idx = (id - 200) as usize;
            if let Some(e) = self.entries.get(idx).cloned() {
                self.editing = Some(idx);
                set_win_text(self.ed_src, &e.source);
                set_win_text(self.ed_tr, &e.translation);
                self.selected_lang = self
                    .lang_choices
                    .iter()
                    .position(|(code, _)| *code == e.target)
                    .unwrap_or(0);
                self.error.clear();
            }
            return false;
        }
        match id {
            23 => {
                let items: Vec<(String, bool)> = self
                    .lang_choices
                    .iter()
                    .enumerate()
                    .map(|(i, (_, lbl))| (lbl.clone(), i == self.selected_lang))
                    .collect();
                if let Some(idx) = show_dropdown_menu(hwnd, anchor, &items) {
                    self.selected_lang = idx;
                }
                false
            }
            24 => {
                self.protect_literals = !self.protect_literals;
                false
            }
            30 => {
                self.editing = None;
                set_win_text(self.ed_src, "");
                set_win_text(self.ed_tr, "");
                self.error.clear();
                unsafe {
                    let _ = SetFocus(self.ed_src);
                }
                false
            }
            31 => {
                let _ = self.apply_form();
                false
            }
            32 => {
                if let Some(idx) = self.editing.take() {
                    if idx < self.entries.len() {
                        self.entries.remove(idx);
                    }
                    set_win_text(self.ed_src, "");
                    set_win_text(self.ed_tr, "");
                    self.error.clear();
                }
                false
            }
            1 => {
                if !get_win_text(self.ed_src).trim().is_empty() && !self.apply_form() {
                    return false;
                }
                *self.out.borrow_mut() = Some(Glossary {
                    entries: self.entries.clone(),
                    protect_literals: self.protect_literals,
                });
                true
            }
            2 => true,
            _ => false,
        }
    }

    fn on_wheel(&mut self, delta: i32, x: f32, y: f32) -> bool {
        if x >= self.list_rect.left
            && x <= self.list_rect.right + 16.0
            && y >= self.list_rect.top
            && y <= self.list_rect.bottom
        {
            self.scroll_px = (self.scroll_px - (delta as f32) * 0.45).max(0.0);
            return true;
        }
        false
    }

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        let _ = self.apply_form();
        false
    }
}

pub fn open_glossary_dialog(owner: HWND, current: &Glossary, palette: Palette) -> Option<Glossary> {
    let result = Arc::new(RefCell::new(None));
    let out = Arc::clone(&result);
    let init_entries = current.entries.clone();
    let protect_init = current.protect_literals;
    let mut lang_choices = vec![("".to_string(), "全部目标语言".to_string())];
    for &(code, label) in TARGET_LANGUAGES {
        if code != "auto" {
            lang_choices.push((code.to_string(), label.to_string()));
        }
    }

    run_fluent_dialog(owner, "术语表", 640, 558, palette, move |hwnd, dpi, font| {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let cw_in = (cw - px(72)).max(200);
        let f_w1 = (cw_in as f32 * 0.34).floor() as i32;
        let f_w2 = (cw_in as f32 * 0.34).floor() as i32;
        let f_x1 = px(36);
        let f_x2 = f_x1 + f_w1 + px(10);

        let ed_src = create_fluent_edit(
            hwnd,
            "",
            f_x1 + px(8),
            px(292),
            (f_w1 - px(16)).max(60),
            px(20),
            21,
            font,
        );
        let ed_tr = create_fluent_edit(
            hwnd,
            "",
            f_x2 + px(8),
            px(292),
            (f_w2 - px(16)).max(60),
            px(20),
            22,
            font,
        );

        Box::new(GlossaryModel {
            entries: init_entries,
            protect_literals: protect_init,
            editing: None,
            scroll_px: 0.0,
            list_rect: D2D_RECT_F::default(),
            lang_choices,
            selected_lang: 1, // 简体中文 default
            ed_src,
            ed_tr,
            error: String::new(),
            out,
        })
    });
    let val = result.borrow().clone();
    val
}

// ---------------------------------------------------------------------------
// 7. History & Favourites Dialog (`历史与收藏` — Fluent Direct2D)
// ---------------------------------------------------------------------------

struct HistoryModel {
    store: Arc<HistoryStore>,
    records: Vec<HistoryRecord>,
    selected: Option<usize>,
    scroll_px: f32,
    list_rect: D2D_RECT_F,
    kind_word_only: bool,
    fav_only: bool,
    ed_query: HWND,
    orig_box: RichEditBox,
    tr_box: RichEditBox,
    status: String,
    out: Arc<RefCell<Option<HistoryRecord>>>,
}

impl HistoryModel {
    fn refresh(&mut self) {
        let q = get_win_text(self.ed_query);
        let kind = if self.kind_word_only { Some("word") } else { None };
        match self.store.search(&q, self.fav_only, kind, 200) {
            Ok(list) => {
                self.records = list;
                self.scroll_px = 0.0;
                if !self.records.is_empty() {
                    self.selected = Some(0);
                    self.orig_box.set_rich_text(&self.records[0].source);
                    self.tr_box.set_rich_text(&self.records[0].result);
                    self.status = format!("显示最近 {} 条匹配记录（双击打开）。", self.records.len());
                } else {
                    self.selected = None;
                    self.orig_box.set_plain("");
                    self.tr_box.set_plain("");
                    self.status = "暂无匹配记录。".into();
                }
            }
            Err(e) => self.status = e,
        }
    }

    fn select_row(&mut self, idx: usize) {
        if let Some(r) = self.records.get(idx) {
            self.selected = Some(idx);
            self.orig_box.set_rich_text(&r.source);
            self.tr_box.set_rich_text(&r.result);
        }
    }
}

impl FluentDialogModel for HistoryModel {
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
    ) {
        // Header + Search Bar
        c.draw_text(
            &format!("历史与收藏（最多保留 {MAX_HISTORY} 条，收藏优先）"),
            D2D_RECT_F {
                left: 18.0 * sc,
                top: 12.0 * sc,
                right: w - 18.0 * sc,
                bottom: 34.0 * sc,
            },
            14.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );

        let bar_y = 42.0 * sc;
        let bar_h = 32.0 * sc;
        let q_right = (w - 342.0 * sc).max(200.0 * sc);
        draw_input_shell(
            c,
            D2D_RECT_F {
                left: 18.0 * sc,
                top: bar_y,
                right: q_right,
                bottom: bar_y + bar_h,
            },
            sc,
            &pal,
        );
        let search_r = D2D_RECT_F {
            left: q_right + 8.0 * sc,
            top: bar_y,
            right: q_right + 72.0 * sc,
            bottom: bar_y + bar_h,
        };
        let kind_r = D2D_RECT_F {
            left: search_r.right + 8.0 * sc,
            top: bar_y,
            right: search_r.right + 114.0 * sc,
            bottom: bar_y + bar_h,
        };
        let fav_r = D2D_RECT_F {
            left: kind_r.right + 8.0 * sc,
            top: bar_y,
            right: w - 18.0 * sc,
            bottom: bar_y + bar_h,
        };
        c.draw_pill_button(search_r, "搜索", None, BtnStyle::Secondary, hover == Some(22), pressed == Some(22), false, dpi, &pal);
        draw_dropdown_pill(
            c,
            kind_r,
            if self.kind_word_only { "生词卡" } else { "全部类型" },
            hover == Some(23),
            pressed == Some(23),
            sc,
            &pal,
        );
        c.draw_pill_button(
            fav_r,
            "只看收藏",
            Some(if self.fav_only { IconKind::StarFilled } else { IconKind::Star }),
            if self.fav_only { BtnStyle::SoftAccent } else { BtnStyle::Secondary },
            hover == Some(24),
            pressed == Some(24),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox { id: 22, rect: search_r, enabled: true });
        hits.push(HitBox { id: 23, rect: kind_r, enabled: true });
        hits.push(HitBox { id: 24, rect: fav_r, enabled: true });

        // List Card
        let list_card = D2D_RECT_F {
            left: 18.0 * sc,
            top: 84.0 * sc,
            right: w - 18.0 * sc,
            bottom: 306.0 * sc,
        };
        c.draw_card(list_card, 11.0 * sc, pal.card, pal.border, pal.dark);
        let body = D2D_RECT_F {
            left: list_card.left + 8.0 * sc,
            top: list_card.top + 8.0 * sc,
            right: list_card.right - 14.0 * sc,
            bottom: list_card.bottom - 8.0 * sc,
        };
        self.list_rect = body;

        if self.records.is_empty() {
            c.draw_text("暂无匹配的历史记录", body, 12.0 * sc, 0, 1, pal.muted, false);
        } else {
            let row_h = 34.0 * sc;
            let total_h = (self.records.len() as f32) * row_h;
            let vis_h = (body.bottom - body.top).max(1.0);
            let max_scroll = (total_h - vis_h).max(0.0);
            self.scroll_px = self.scroll_px.clamp(0.0, max_scroll);

            for (i, r) in self.records.iter().enumerate() {
                let ry = body.top + (i as f32) * row_h - self.scroll_px;
                if ry + row_h < body.top || ry > body.bottom {
                    continue;
                }
                let row = D2D_RECT_F {
                    left: body.left,
                    top: ry.max(body.top) + 1.5 * sc,
                    right: body.right,
                    bottom: (ry + row_h).min(body.bottom) - 1.5 * sc,
                };
                if row.bottom - row.top < 14.0 * sc {
                    continue;
                }
                let id = 300 + i as u32;
                let is_sel = self.selected == Some(i);
                if is_sel {
                    c.fill_round_rect(row, 7.0 * sc, pal.accent_soft, 1.0);
                    c.stroke_round_rect(row, 7.0 * sc, pal.border_accent, 0.85, 1.0);
                } else if hover == Some(id) {
                    c.fill_round_rect(row, 7.0 * sc, pal.hover, 1.0);
                }

                let star_x = row.left + 10.0 * sc;
                if r.favourite {
                    c.draw_icon(
                        IconKind::StarFilled,
                        D2D_RECT_F {
                            left: star_x,
                            top: row.top + (row.bottom - row.top - 12.0 * sc) * 0.5,
                            right: star_x + 12.0 * sc,
                            bottom: row.bottom - (row.bottom - row.top - 12.0 * sc) * 0.5,
                        },
                        pal.accent,
                    );
                }
                let time_s = r.created_at.get(5..16).unwrap_or(&r.created_at);
                c.draw_text(
                    time_s,
                    D2D_RECT_F { left: star_x + 18.0 * sc, top: row.top, right: star_x + 108.0 * sc, bottom: row.bottom },
                    11.0 * sc,
                    0,
                    0,
                    pal.muted,
                    false,
                );
                let lang = language_label(&r.target).unwrap_or(&r.target);
                let lang_pill = D2D_RECT_F {
                    left: star_x + 112.0 * sc,
                    top: row.top + (row.bottom - row.top - 20.0 * sc) * 0.5,
                    right: star_x + 184.0 * sc,
                    bottom: row.bottom - (row.bottom - row.top - 20.0 * sc) * 0.5,
                };
                c.fill_round_rect(lang_pill, 10.0 * sc, pal.subtle, 1.0);
                c.draw_text(lang, lang_pill, 10.5 * sc, 0, 1, pal.muted, false);

                let flat = r.source.text.split_whitespace().collect::<Vec<_>>().join(" ");
                let short = if flat.chars().count() > 68 {
                    format!("{}…", flat.chars().take(67).collect::<String>())
                } else {
                    flat
                };
                let right_tag_w = 112.0 * sc;
                c.draw_text(
                    &short,
                    D2D_RECT_F {
                        left: lang_pill.right + 12.0 * sc,
                        top: row.top,
                        right: (row.right - right_tag_w - 8.0 * sc).max(lang_pill.right + 60.0 * sc),
                        bottom: row.bottom,
                    },
                    12.0 * sc,
                    if is_sel { 1 } else { 0 },
                    0,
                    if is_sel { pal.accent_text } else { pal.ink },
                    false,
                );
                if r.kind == "word_card" {
                    let badge = D2D_RECT_F {
                        left: row.right - 64.0 * sc,
                        top: row.top + (row.bottom - row.top - 20.0 * sc) * 0.5,
                        right: row.right - 10.0 * sc,
                        bottom: row.bottom - (row.bottom - row.top - 20.0 * sc) * 0.5,
                    };
                    c.fill_round_rect(badge, 10.0 * sc, pal.accent_soft, 1.0);
                    c.draw_text("生词卡", badge, 10.0 * sc, 1, 1, pal.accent_text, false);
                } else if !r.model_label.is_empty() {
                    c.draw_text(
                        &r.model_label,
                        D2D_RECT_F {
                            left: row.right - right_tag_w,
                            top: row.top,
                            right: row.right - 10.0 * sc,
                            bottom: row.bottom,
                        },
                        10.5 * sc,
                        0,
                        2,
                        pal.muted,
                        false,
                    );
                }
                hits.push(HitBox { id, rect: row, enabled: true });
            }

            if max_scroll > 1.0 {
                let tr = D2D_RECT_F {
                    left: list_card.right - 11.0 * sc,
                    top: body.top,
                    right: list_card.right - 3.0 * sc,
                    bottom: body.bottom,
                };
                c.draw_fluent_scrollbar(
                    tr,
                    self.scroll_px / max_scroll,
                    (vis_h / total_h).clamp(0.14, 0.92),
                    false,
                    false,
                    sc,
                    &pal,
                );
            }
        }

        // Dual Preview Cards
        let gap = 12.0 * sc;
        let pw = (w - 36.0 * sc - gap) * 0.5;
        let p_top = 318.0 * sc;
        let p_bot = h - 76.0 * sc;
        let left_p = D2D_RECT_F { left: 18.0 * sc, top: p_top, right: 18.0 * sc + pw, bottom: p_bot };
        let right_p = D2D_RECT_F { left: left_p.right + gap, top: p_top, right: w - 18.0 * sc, bottom: p_bot };

        c.draw_card(left_p, 11.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text("原文预览", D2D_RECT_F { left: left_p.left + 12.0 * sc, top: left_p.top + 6.0 * sc, right: left_p.right - 12.0 * sc, bottom: left_p.top + 26.0 * sc }, 11.5 * sc, 1, 0, pal.muted, false);
        c.draw_line(left_p.left + 10.0 * sc, left_p.top + 28.0 * sc, left_p.right - 10.0 * sc, left_p.top + 28.0 * sc, pal.border, 0.5, 1.0);
        if let Some(ss) = self.orig_box.scroll_state() {
            c.draw_fluent_scrollbar(
                D2D_RECT_F { left: left_p.right - 10.0 * sc, top: left_p.top + 32.0 * sc, right: left_p.right - 2.0 * sc, bottom: left_p.bottom - 8.0 * sc },
                ss.ratio_top,
                ss.ratio_size,
                false,
                false,
                sc,
                &pal,
            );
        }

        c.draw_card(right_p, 11.0 * sc, pal.card_result, pal.border_accent, pal.dark);
        c.draw_text("译文预览", D2D_RECT_F { left: right_p.left + 12.0 * sc, top: right_p.top + 6.0 * sc, right: right_p.right - 12.0 * sc, bottom: right_p.top + 26.0 * sc }, 11.5 * sc, 1, 0, pal.accent_text, false);
        c.draw_line(right_p.left + 10.0 * sc, right_p.top + 28.0 * sc, right_p.right - 10.0 * sc, right_p.top + 28.0 * sc, pal.border, 0.5, 1.0);
        if let Some(ss) = self.tr_box.scroll_state() {
            c.draw_fluent_scrollbar(
                D2D_RECT_F { left: right_p.right - 10.0 * sc, top: right_p.top + 32.0 * sc, right: right_p.right - 2.0 * sc, bottom: right_p.bottom - 8.0 * sc },
                ss.ratio_top,
                ss.ratio_size,
                false,
                false,
                sc,
                &pal,
            );
        }

        // Status line
        c.draw_text(
            &self.status,
            D2D_RECT_F { left: 18.0 * sc, top: p_bot + 5.0 * sc, right: w - 18.0 * sc, bottom: p_bot + 23.0 * sc },
            11.0 * sc,
            0,
            0,
            pal.muted,
            false,
        );

        // Footer buttons
        let by = h - 46.0 * sc;
        let bh = 32.0 * sc;
        let has_sel = self.selected.is_some();
        let b_fav = D2D_RECT_F { left: 18.0 * sc, top: by, right: 18.0 * sc + 106.0 * sc, bottom: by + bh };
        let b_del = D2D_RECT_F { left: b_fav.right + 8.0 * sc, top: by, right: b_fav.right + 8.0 * sc + 68.0 * sc, bottom: by + bh };
        let b_clr = D2D_RECT_F { left: b_del.right + 8.0 * sc, top: by, right: b_del.right + 8.0 * sc + 86.0 * sc, bottom: by + bh };
        let b_open = D2D_RECT_F { left: w - 18.0 * sc - 96.0 * sc, top: by, right: w - 18.0 * sc, bottom: by + bh };
        let b_exp = D2D_RECT_F { left: b_open.left - 8.0 * sc - 80.0 * sc, top: by, right: b_open.left - 8.0 * sc, bottom: by + bh };

        c.draw_pill_button(b_fav, "收藏 / 取消", Some(IconKind::Star), BtnStyle::Secondary, hover == Some(30), pressed == Some(30), !has_sel, dpi, &pal);
        c.draw_pill_button(b_del, "删除", None, BtnStyle::Secondary, hover == Some(31), pressed == Some(31), !has_sel, dpi, &pal);
        c.draw_pill_button(b_clr, "清空全部", None, BtnStyle::Secondary, hover == Some(32), pressed == Some(32), self.records.is_empty(), dpi, &pal);
        c.draw_pill_button(b_exp, "导出…", None, BtnStyle::Secondary, hover == Some(33), pressed == Some(33), self.records.is_empty(), dpi, &pal);
        c.draw_pill_button(b_open, "打开记录", None, BtnStyle::Primary, hover == Some(1), pressed == Some(1), !has_sel, dpi, &pal);

        hits.push(HitBox { id: 30, rect: b_fav, enabled: has_sel });
        hits.push(HitBox { id: 31, rect: b_del, enabled: has_sel });
        hits.push(HitBox { id: 32, rect: b_clr, enabled: !self.records.is_empty() });
        hits.push(HitBox { id: 33, rect: b_exp, enabled: !self.records.is_empty() });
        hits.push(HitBox { id: 1, rect: b_open, enabled: has_sel });
    }

    fn on_click(&mut self, hwnd: HWND, id: u32, anchor: D2D_RECT_F, _y: f32) -> bool {
        if id >= 300 {
            self.select_row((id - 300) as usize);
            return false;
        }
        match id {
            22 => {
                self.refresh();
                false
            }
            23 => {
                let items = vec![
                    ("全部类型".to_string(), !self.kind_word_only),
                    ("生词卡".to_string(), self.kind_word_only),
                ];
                if let Some(idx) = show_dropdown_menu(hwnd, anchor, &items) {
                    self.kind_word_only = idx == 1;
                    self.refresh();
                }
                false
            }
            24 => {
                self.fav_only = !self.fav_only;
                self.refresh();
                false
            }
            30 => {
                if let Some(idx) = self.selected {
                    if let Some(r) = self.records.get(idx).cloned() {
                        let _ = self.store.set_favourite(r.id, !r.favourite);
                        self.refresh();
                    }
                }
                false
            }
            31 => {
                if let Some(idx) = self.selected {
                    if let Some(r) = self.records.get(idx).cloned() {
                        let _ = self.store.delete(r.id);
                        self.refresh();
                    }
                }
                false
            }
            32 => {
                if confirm_yes_no(hwnd, "清空记录", "确定清空全部历史记录和收藏？") {
                    let _ = self.store.clear();
                    self.refresh();
                }
                false
            }
            33 => {
                let q = get_win_text(self.ed_query);
                let kind = if self.kind_word_only { Some("word") } else { None };
                if let Ok(all) = self.store.search(&q, self.fav_only, kind, MAX_HISTORY) {
                    if all.is_empty() {
                        self.status = "暂无可导出的记录。".into();
                    } else if let Some(dest) = pick_export_file(hwnd) {
                        match export_records(&dest, &all) {
                            Ok(()) => self.status = format!("已导出 {} 条记录。", all.len()),
                            Err(_) => self.status = "无法导出记录，请检查保存位置。".into(),
                        }
                    }
                }
                false
            }
            1 => {
                if let Some(idx) = self.selected {
                    if let Some(r) = self.records.get(idx).cloned() {
                        *self.out.borrow_mut() = Some(r);
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn on_double_click(&mut self, _hwnd: HWND, id: u32) -> bool {
        if id >= 300 {
            let idx = (id - 300) as usize;
            if let Some(r) = self.records.get(idx).cloned() {
                *self.out.borrow_mut() = Some(r);
                return true;
            }
        }
        false
    }

    fn on_wheel(&mut self, delta: i32, x: f32, y: f32) -> bool {
        if x >= self.list_rect.left
            && x <= self.list_rect.right + 16.0
            && y >= self.list_rect.top
            && y <= self.list_rect.bottom
        {
            self.scroll_px = (self.scroll_px - (delta as f32) * 0.45).max(0.0);
            return true;
        }
        false
    }

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        self.refresh();
        false
    }
}

pub fn open_history_dialog(
    owner: HWND,
    store: &Arc<HistoryStore>,
    palette: Palette,
) -> Option<HistoryRecord> {
    let reuse = Arc::new(RefCell::new(None));
    let out = Arc::clone(&reuse);
    let store_bg = Arc::clone(store);

    run_fluent_dialog(owner, "历史与收藏", 860, 610, palette, move |hwnd, dpi, font| {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        let q_right = (cw - px(342)).max(px(200));
        let ed_query = create_fluent_edit(
            hwnd,
            "",
            px(26),
            px(48),
            (q_right - px(34)).max(120),
            px(20),
            21,
            font,
        );
        let cue = HSTRING::from("搜索原文、译文或目标语言…");
        unsafe {
            // EM_SETCUEBANNER = 0x1501 (wParam = TRUE shows cue even when focused)
            SendMessageW(ed_query, 0x1501, WPARAM(1), LPARAM(cue.as_ptr() as isize));
        }

        let gap = px(12);
        let pw = (cw - px(36) - gap) / 2;
        let p_top = px(318);
        let p_bot = ch - px(76);
        let ph = (p_bot - p_top - px(42)).max(64);

        let orig_box = RichEditBox::create_with_scrollbar(
            hwnd,
            26,
            true,
            palette.card,
            palette.ink,
            "",
            10,
            4,
            false,
        )
        .unwrap();
        orig_box.set_bounds(px(30), p_top + px(34), (pw - px(26)).max(100), ph);

        let tr_box = RichEditBox::create_with_scrollbar(
            hwnd,
            27,
            true,
            palette.card_result,
            palette.ink,
            "",
            10,
            5,
            false,
        )
        .unwrap();
        tr_box.set_bounds(
            px(18) + pw + gap + px(12),
            p_top + px(34),
            (cw - (px(18) + pw + gap) - px(44)).max(100),
            ph,
        );

        let mut model = HistoryModel {
            store: store_bg,
            records: Vec::new(),
            selected: None,
            scroll_px: 0.0,
            list_rect: D2D_RECT_F::default(),
            kind_word_only: false,
            fav_only: false,
            ed_query,
            orig_box,
            tr_box,
            status: String::new(),
            out,
        };
        model.refresh();
        Box::new(model)
    });
    let val = reuse.borrow().clone();
    val
}
