//! Win32 window procedure, click/menu/keyboard/wheel/scroll/drag handling,
//! and inline WebView2 preview event dispatch for `MainWindow`.

use crate::core::cloud::PROVIDER_PRESETS;
use crate::core::config::{MAX_FONT_SIZE, MAX_SPACING, MIN_FONT_SIZE, MIN_SPACING};
use crate::core::markdown::has_complex_formula_or_table;
use crate::core::prompt::{TranslationTone, POLISH_CHOICES, TONE_CHOICES};
use crate::core::updater::UPDATE_MIRROR_PRESETS;
use crate::core::COMPONENTS;
use crate::platform::speech::{EDGE_EN_VOICES, EDGE_ZH_VOICES, SPEECH_RATES};
use crate::platform::theme::{rgb_to_colorref, scale_px, window_dpi};
use crate::ui::lang_menu::show_target_lang_menu;
use crate::ui::webview_preview::{PreviewHostEvent, WEBVIEW2_DOWNLOAD_URL};
use crate::ui::win32_util::{
    show_popup_menu, track_mouse_leave, track_mouse_leave_nonclient,
};
use std::path::PathBuf;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DeleteObject, EndPaint, InvalidateRect, ScreenToClient, SetBkColor, SetTextColor,
    HDC, HGDIOBJ, PAINTSTRUCT,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetClientRect, GetWindowPlacement, IsWindowVisible, IsZoomed, KillTimer,
    LoadCursorW, SendMessageW, SetCursor, SetWindowPos, ShowWindow, HTCAPTION, HTCLIENT,
    HTMAXBUTTON, HTTOP, HTTOPLEFT, HTTOPRIGHT, IDC_HAND, MINMAXINFO, NCCALCSIZE_PARAMS,
    SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CYSIZEFRAME, SWP_FRAMECHANGED, SWP_NOZORDER, SW_MAXIMIZE,
    SW_MINIMIZE, SW_RESTORE, WA_INACTIVE, WINDOWPLACEMENT, WM_ACTIVATE, WM_CAPTURECHANGED,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_DPICHANGED, WM_DROPFILES, WM_ENDSESSION,
    WM_ERASEBKGND, WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_MOVE, WM_NCCALCSIZE, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP,
    WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WM_PAINT, WM_QUERYENDSESSION, WM_SETCURSOR, WM_SETFONT,
    WM_SETTINGCHANGE, WM_SIZE, WM_TIMER, WM_WINDOWPOSCHANGED,
};

use super::state::{
    get_edit_text, main_hit_tooltip, make_ui_font, redraw_settings_children, set_edit_text,
    MainAction, MainHit, SettingsSection, DOUBLE_TAP_ACTION_CHOICES, DOUBLE_TAP_MOD_CHOICES,
    EM_SETPASSWORDCHAR, EN_CHANGE, EN_KILLFOCUS, EN_SETFOCUS, FONT_CHOICES, ID_CLOUD_KEY,
    ID_CLOUD_MODEL, ID_CLOUD_URL, MAIN_INST, MOUSE_XBUTTON_CHOICES, TIMER_MAIN_ANIM,
    TIMER_MAIN_TOOLTIP, TIMER_PREVIEW_FLUSH, TRAY_LEFT_CLICK_CHOICES, TRAY_MIDDLE_CLICK_CHOICES,
    WM_APP_EVENT,
};

pub(super) unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ACTIVATE => {
            let state = wparam.0 & 0xFFFF;
            let minimized = ((wparam.0 >> 16) & 0xFFFF) != 0;
            if state != WA_INACTIVE as usize && !minimized {
                dispatch_main_action(MainAction::WindowActivated);
            }
        }
        WM_NCCALCSIZE => {
            if wparam.0 != 0 {
                let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                let dpi = window_dpi(hwnd);
                let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                let fx = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + pad;
                let fy = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + pad;
                params.rgrc[0].left += fx;
                params.rgrc[0].right -= fx;
                params.rgrc[0].bottom -= fy;
                if IsZoomed(hwnd).as_bool() {
                    params.rgrc[0].top += fy;
                }
                return LRESULT(0);
            }
        }
        WM_NCHITTEST => {
            let def = DefWindowProcW(hwnd, msg, wparam, lparam);
            if def.0 != HTCLIENT as isize {
                return def;
            }
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut pt = POINT { x: sx, y: sy };
            let _ = ScreenToClient(hwnd, &mut pt);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let dpi = window_dpi(hwnd);
            if !IsZoomed(hwnd).as_bool() {
                let top_edge = scale_px(6, dpi);
                let corner_x = scale_px(10, dpi);
                if pt.y >= 0 && pt.y < top_edge {
                    if pt.x < corner_x {
                        return LRESULT(HTTOPLEFT as isize);
                    }
                    if pt.x >= rc.right - corner_x {
                        return LRESULT(HTTOPRIGHT as isize);
                    }
                    return LRESULT(HTTOP as isize);
                }
            }
            let drag_band_h = scale_px(52, dpi);
            if pt.y >= 0 && pt.y < drag_band_h {
                let hit = MAIN_INST.with(|c| {
                    c.try_borrow().ok().and_then(|b| {
                        b.as_ref().and_then(|m| m.hit_test(pt.x as f32, pt.y as f32))
                    })
                });
                match hit {
                    Some(MainHit::WinMaxBtn) => return LRESULT(HTMAXBUTTON as isize),
                    None => return LRESULT(HTCAPTION as isize),
                    Some(_) => {}
                }
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_NCMOUSEMOVE => {
            if wparam.0 == HTMAXBUTTON as usize {
                track_mouse_leave_nonclient(hwnd);
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            if m.hover != Some(MainHit::WinMaxBtn) {
                                m.hover = Some(MainHit::WinMaxBtn);
                                m.arm_tooltip_for_hover();
                                m.ensure_anim_running();
                                m.repaint();
                            }
                        }
                    }
                });
                return LRESULT(0);
            }
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if m.hover.is_some() {
                            m.clear_tooltip();
                            m.hover = None;
                            m.ensure_anim_running();
                            m.repaint();
                        }
                    }
                }
            });
        }
        WM_NCMOUSELEAVE => {
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        let had = m.hover == Some(MainHit::WinMaxBtn)
                            || m.pressed == Some(MainHit::WinMaxBtn)
                            || m.tooltip_ready;
                        m.clear_tooltip();
                        if m.hover == Some(MainHit::WinMaxBtn) {
                            m.hover = None;
                        }
                        if m.pressed == Some(MainHit::WinMaxBtn) {
                            m.pressed = None;
                        }
                        if !m.hover_t.is_empty() {
                            m.ensure_anim_running();
                        }
                        if had {
                            m.repaint();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_NCLBUTTONDOWN => {
            if wparam.0 == HTMAXBUTTON as usize {
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            m.clear_tooltip();
                            m.pressed = Some(MainHit::WinMaxBtn);
                            m.repaint();
                        }
                    }
                });
                return LRESULT(0);
            }
        }
        WM_NCLBUTTONUP => {
            if wparam.0 == HTMAXBUTTON as usize {
                let do_toggle = MAIN_INST.with(|c| {
                    c.try_borrow_mut()
                        .ok()
                        .and_then(|mut b| {
                            b.as_mut().map(|m| {
                                let matched = m.pressed.take() == Some(MainHit::WinMaxBtn);
                                m.repaint();
                                matched
                            })
                        })
                        .unwrap_or(false)
                });
                if do_toggle {
                    let zoomed = IsZoomed(hwnd).as_bool();
                    let _ = ShowWindow(hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE });
                }
                return LRESULT(0);
            }
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if m.pressed == Some(MainHit::WinMaxBtn) {
                            m.pressed = None;
                            m.repaint();
                        }
                    }
                }
            });
        }
        WM_CAPTURECHANGED => {
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        let had_drag = m.scroll_drag.take().is_some();
                        let had_pressed = m.pressed.take().is_some();
                        if had_drag || had_pressed {
                            m.repaint();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_APP_EVENT => {
            dispatch_main_action(MainAction::DrainAppEvents);
            return LRESULT(0);
        }
        WM_TIMER => {
            if wparam.0 == TIMER_MAIN_ANIM {
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            m.step_animations();
                        }
                    }
                });
                return LRESULT(0);
            }
            if wparam.0 == TIMER_MAIN_TOOLTIP {
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            let _ = KillTimer(m.hwnd, TIMER_MAIN_TOOLTIP);
                            if m.scroll_drag.is_none()
                                && m.pressed.is_none()
                                && m.hover.is_some_and(|h| {
                                    main_hit_tooltip(h, &m.state, m.cloud_key_visible).is_some()
                                })
                            {
                                m.tooltip_ready = true;
                                m.repaint();
                            }
                        }
                    }
                });
                return LRESULT(0);
            }
            if wparam.0 == TIMER_PREVIEW_FLUSH {
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            m.result_flush_pending = false;
                            let _ = KillTimer(m.hwnd, TIMER_PREVIEW_FLUSH);
                            if m.state.result_preview_active && !m.state.settings_open {
                                let _ = m.result_preview.push_content(
                                    &m.result_raw_text,
                                    m.result_last_streaming,
                                    true,
                                );
                            }
                        }
                    }
                });
                return LRESULT(0);
            }
            dispatch_main_action(MainAction::Timer(wparam.0));
            return LRESULT(0);
        }
        WM_CLOSE => {
            dispatch_main_action(MainAction::HideToTray);
            return LRESULT(0);
        }
        WM_QUERYENDSESSION => {
            return LRESULT(1);
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                dispatch_main_action(MainAction::SessionEnding);
            }
            return LRESULT(0);
        }
        WM_DROPFILES => {
            let hdrop = HDROP(wparam.0 as _);
            let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
            let mut dropped: Option<PathBuf> = None;
            if count > 0 {
                let need = DragQueryFileW(hdrop, 0, None);
                if need > 0 {
                    let mut buf = vec![0u16; (need as usize) + 1];
                    let got = DragQueryFileW(hdrop, 0, Some(&mut buf));
                    if got > 0 {
                        dropped = Some(PathBuf::from(String::from_utf16_lossy(&buf[..got as usize])));
                    }
                }
            }
            DragFinish(hdrop);
            if let Some(path) = dropped {
                dispatch_main_action(MainAction::TranslateDocument(Some(path)));
            }
            return LRESULT(0);
        }
        WM_SETTINGCHANGE => {
            if is_theme_setting_change(lparam) {
                let _ = crate::platform::theme::refresh_system_dark_mode();
                dispatch_main_action(MainAction::ThemeChanged);
            }
            return LRESULT(0);
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
            let dpi = window_dpi(hwnd);
            mmi.ptMinTrackSize.x = scale_px(680, dpi);
            mmi.ptMinTrackSize.y = scale_px(400, dpi);
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let suggested = *(lparam.0 as *const RECT);
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        m.dpi = new_dpi.max(72);
                        let _ = DeleteObject(HGDIOBJ(m.edit_font.0));
                        m.edit_font = make_ui_font(m.dpi, 10);
                        for ed in [m.cloud_url_edit, m.cloud_model_edit, m.cloud_key_edit] {
                            SendMessageW(ed, WM_SETFONT, WPARAM(m.edit_font.0 as usize), LPARAM(1));
                        }
                        m.surface.discard();
                    }
                }
            });
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_FRAMECHANGED,
            );
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        m.layout();
                        m.repaint();
                    }
                }
            });
            return LRESULT(0);
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if w > 0 && h > 0 {
                let mut in_settings = false;
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            m.surface.resize(w, h);
                            m.layout();
                            m.repaint();
                            in_settings = m.state.settings_open;
                        }
                    }
                });
                if in_settings {
                    redraw_settings_children(hwnd);
                }
                notify_window_geometry(hwnd);
            }
            return LRESULT(0);
        }
        WM_MOVE => {
            MAIN_INST.with(|c| {
                if let Ok(b) = c.try_borrow() {
                    if let Some(m) = b.as_ref() {
                        m.notify_preview_window_moved();
                    }
                }
            });
            notify_window_geometry(hwnd);
            return LRESULT(0);
        }
        WM_WINDOWPOSCHANGED => {
            MAIN_INST.with(|c| {
                if let Ok(b) = c.try_borrow() {
                    if let Some(m) = b.as_ref() {
                        m.notify_preview_window_moved();
                    }
                }
            });
            // Fall through to DefWindowProcW so WM_SIZE and WM_MOVE are still delivered.
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as _);
            let brush = MAIN_INST.with(|c| {
                c.try_borrow().ok().and_then(|b| {
                    b.as_ref().map(|m| {
                        SetTextColor(hdc, COLORREF(rgb_to_colorref(m.state.palette.ink)));
                        SetBkColor(hdc, COLORREF(rgb_to_colorref(m.state.palette.card)));
                        m.edit_brush
                    })
                })
            });
            if let Some(b) = brush {
                return LRESULT(b.0 as isize);
            }
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as u16;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
            if id == 101 && code == EN_CHANGE {
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            let txt = m.source_box.get_text();
                            m.state.source_chars = txt.chars().count();
                            m.state.source_has_formula_or_table = has_complex_formula_or_table(&txt);
                            m.repaint();
                        }
                    }
                });
            } else if matches!(id, ID_CLOUD_URL | ID_CLOUD_MODEL | ID_CLOUD_KEY)
                && (code == EN_SETFOCUS || code == EN_KILLFOCUS)
            {
                let idx = (id - ID_CLOUD_URL) as usize;
                MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            let next = if code == EN_SETFOCUS {
                                Some(idx)
                            } else if m.focused_cloud_edit == Some(idx) {
                                None
                            } else {
                                m.focused_cloud_edit
                            };
                            if next != m.focused_cloud_edit {
                                m.focused_cloud_edit = next;
                                m.repaint();
                            }
                        }
                    }
                });
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                let closed_settings = MAIN_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(m) = b.as_mut() {
                            if m.state.settings_open {
                                m.close_settings_view();
                                m.repaint();
                                return true;
                            }
                        }
                    }
                    false
                });
                if !closed_settings {
                    dispatch_main_action(MainAction::HideToTray);
                }
                return LRESULT(0);
            }
            if wparam.0 == VK_RETURN.0 as usize
                && ((GetKeyState(VK_CONTROL.0 as i32) as u16) & 0x8000) != 0
            {
                dispatch_main_action(MainAction::Translate);
                return LRESULT(0);
            }
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        m.paint(hdc);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let hit_code = (lparam.0 & 0xFFFF) as u32;
            if hit_code == HTCLIENT || hit_code == HTMAXBUTTON {
                let is_btn = MAIN_INST.with(|c| {
                    c.try_borrow()
                        .ok()
                        .is_some_and(|b| b.as_ref().is_some_and(|m| m.hover.is_some()))
                });
                if is_btn {
                    if let Ok(cur) = LoadCursorW(None, IDC_HAND) {
                        SetCursor(cur);
                        return LRESULT(1);
                    }
                }
            }
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            track_mouse_leave(hwnd);
            let mut settings_scrolled = false;
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if let Some((kind, tr)) = m.scroll_drag {
                            m.clear_tooltip();
                            settings_scrolled = m.apply_scroll_drag(kind, tr, y);
                            m.repaint();
                            return;
                        }
                        let next = m.hit_test(x, y);
                        if next != m.hover {
                            m.hover = next;
                            m.arm_tooltip_for_hover();
                            m.ensure_anim_running();
                            m.repaint();
                        }
                    }
                }
            });
            if settings_scrolled {
                redraw_settings_children(hwnd);
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        let had_visual =
                            m.hover.is_some() || m.tooltip_ready || !m.hover_t.is_empty();
                        m.clear_tooltip();
                        m.hover = None;
                        if !m.hover_t.is_empty() {
                            m.ensure_anim_running();
                        }
                        if had_visual {
                            m.repaint();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy_scr = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut pt = POINT { x: sx, y: sy_scr };
            let _ = ScreenToClient(hwnd, &mut pt);
            let mut settings_scrolled = false;
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        let had_tip = m.tooltip_ready;
                        m.clear_tooltip();
                        let mut repainted = false;
                        if m.state.settings_open {
                            if m.settings_max_scroll > 0.5 {
                                let step = (delta as f32 / 120.0) * 44.0;
                                let next = (m.settings_scroll_y - step)
                                    .clamp(0.0, m.settings_max_scroll);
                                if (next - m.settings_scroll_y).abs() > 0.1 {
                                    m.settings_scroll_y = next;
                                    m.layout();
                                    m.repaint();
                                    repainted = true;
                                    settings_scrolled = true;
                                }
                            }
                        } else {
                            let mut rc = RECT::default();
                            let _ = GetClientRect(hwnd, &mut rc);
                            let mid_x = (rc.right - rc.left) / 2;
                            let changed = if pt.x <= mid_x {
                                !m.source_showing_webview() && m.source_box.scroll_by_wheel(delta)
                            } else {
                                !m.result_showing_webview() && m.result_box.scroll_by_wheel(delta)
                            };
                            if changed {
                                m.repaint();
                                repainted = true;
                            }
                        }
                        if had_tip && !repainted {
                            m.repaint();
                        }
                    }
                }
            });
            if settings_scrolled {
                redraw_settings_children(hwnd);
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut settings_scrolled = false;
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        m.clear_tooltip();
                        let hit = m.hit_test(x, y);
                        m.pressed = hit;
                        if let Some(kind) = hit {
                            let tr_opt = match kind {
                                MainHit::SourceScroll => m.src_scroll_track,
                                MainHit::ResultScroll => m.res_scroll_track,
                                MainHit::SettingsScroll => m.settings_scroll_track,
                                _ => None,
                            };
                            if let Some(tr) = tr_opt {
                                settings_scrolled = m.apply_scroll_drag(kind, tr, y);
                                m.scroll_drag = Some((kind, tr));
                                SetCapture(hwnd);
                            }
                        }
                        m.repaint();
                    }
                }
            });
            if settings_scrolled {
                redraw_settings_children(hwnd);
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let ended_scroll = MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if m.scroll_drag.take().is_some() {
                            m.pressed = None;
                            m.repaint();
                            return true;
                        }
                    }
                }
                false
            });
            if ended_scroll {
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            if let Some(act) = handle_main_click(x, y) {
                dispatch_main_action(act);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn choice_menu_items(choices: &[(&str, &str)], current: &str) -> Vec<(String, bool)> {
    choices
        .iter()
        .map(|&(code, lbl)| (lbl.to_string(), code == current))
        .collect()
}

fn handle_main_click(x: f32, y: f32) -> Option<MainAction> {
    type PendingMainMenu = Option<(HWND, D2D_RECT_F, MainHit, Vec<(String, bool)>)>;
    let mut act: Option<MainAction> = None;
    let mut pending_menu: PendingMainMenu = None;
    let mut pending_lang_menu: Option<(HWND, D2D_RECT_F, String, Vec<String>)> = None;

    MAIN_INST.with(|c| {
        let Ok(mut borrow) = c.try_borrow_mut() else {
            return;
        };
        let Some(m) = borrow.as_mut() else { return };
        let prev = m.pressed.take();
        let hit_box = m.hits.iter().rev().find(|hb| hb.contains(x, y)).copied();
        let hit = hit_box.map(|hb| hb.id);
        if prev.is_none() || prev != hit {
            m.repaint();
            return;
        }
        let anchor = hit_box.unwrap().rect;
        match hit.unwrap() {
            MainHit::WinMinBtn => unsafe {
                let _ = ShowWindow(m.hwnd, SW_MINIMIZE);
            },
            MainHit::WinMaxBtn => unsafe {
                let zoomed = IsZoomed(m.hwnd).as_bool();
                let _ = ShowWindow(m.hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE });
            },
            MainHit::WinCloseBtn => act = Some(MainAction::HideToTray),
            MainHit::LangPicker => {
                pending_lang_menu = Some((
                    m.hwnd,
                    anchor,
                    m.state.target_code.clone(),
                    m.state.recent_target_languages.clone(),
                ));
            }
            MainHit::TonePicker => {
                let cur = TranslationTone::from_code(&m.state.preferences.tone).code();
                pending_menu = Some((
                    m.hwnd,
                    anchor,
                    MainHit::TonePicker,
                    choice_menu_items(TONE_CHOICES, cur),
                ));
            }
            MainHit::EnginePill => {
                let is_cloud = m.state.model_settings.backend == "cloud";
                let load_lbl = if is_cloud {
                    "配置云端 API…"
                } else if m.state.model_state == "ready" {
                    "重新加载本地模型"
                } else {
                    "加载本地模型"
                };
                let mut items: Vec<(String, bool)> = vec![
                    (
                        format!("{} · {}", m.state.model_detail_name, m.state.model_detail_device),
                        true,
                    ),
                    ("---".into(), false),
                    (load_lbl.into(), false),
                ];
                if !is_cloud && m.state.model_state == "ready" {
                    items.push(("卸载释放本地模型".into(), false));
                }
                items.push(("本地模型管理与下载…".into(), false));
                items.push(("打开模型与提示词设置".into(), false));
                pending_menu = Some((m.hwnd, anchor, MainHit::EnginePill, items));
            }
            MainHit::VocabBtn | MainHit::OpenVocabBtn => act = Some(MainAction::OpenVocabReview),
            MainHit::HistoryBtn | MainHit::OpenHistoryBtn => act = Some(MainAction::OpenHistory),
            MainHit::SettingsBtn => m.open_settings_view(None),
            MainHit::BackBtn => m.close_settings_view(),
            MainHit::NavModel => m.open_settings_view(Some(SettingsSection::Model)),
            MainHit::NavDisplay => m.open_settings_view(Some(SettingsSection::Display)),
            MainHit::NavInteraction => m.open_settings_view(Some(SettingsSection::Interaction)),
            MainHit::NavData => m.open_settings_view(Some(SettingsSection::Data)),
            MainHit::NavAbout => m.open_settings_view(Some(SettingsSection::About)),
            MainHit::ExitBtn => act = Some(MainAction::ExitApp),
            MainHit::PolishBtn => {
                let items = POLISH_CHOICES
                    .iter()
                    .map(|&(_code, label)| (label.to_string(), false))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::PolishBtn, items));
            }
            MainHit::SourcePreviewBtn => act = Some(MainAction::ToggleSourcePreview),
            MainHit::ClearSourceBtn => act = Some(MainAction::ClearSource),
            MainHit::EditSourceBtn => act = Some(MainAction::EditMainSource),
            MainHit::SpeakSourceBtn => act = Some(MainAction::SpeakSource),
            MainHit::SwapBtn => act = Some(MainAction::SwapSourceResult),
            MainHit::BackTranslateBtn => act = Some(MainAction::BackTranslate),
            MainHit::PolishDiffBtn => act = Some(MainAction::TogglePolishDiff),
            MainHit::ResultPreviewBtn => act = Some(MainAction::ToggleResultPreview),
            MainHit::FavBtn => act = Some(MainAction::ToggleFavourite),
            MainHit::CopyBtn => act = Some(MainAction::CopyResult),
            MainHit::ScreenshotBtn => act = Some(MainAction::Screenshot),
            MainHit::DocTranslateBtn => act = Some(MainAction::TranslateDocument(None)),
            MainHit::AlignedBtn => act = Some(MainAction::AlignedReading),
            MainHit::WordCardBtn => act = Some(MainAction::WordCard),
            MainHit::CompareBtn => act = Some(MainAction::CompareReview),
            MainHit::SpeakBtn => act = Some(MainAction::SpeakTranslation),
            MainHit::StopSpeakBtn => act = Some(MainAction::StopSpeech),
            MainHit::CancelBtn => act = Some(MainAction::CancelTranslation),
            MainHit::TranslateBtn => act = Some(MainAction::Translate),

            // Settings: Model
            MainHit::ProfilePicker => {
                let items = m
                    .state
                    .profiles
                    .iter()
                    .map(|p| (p.clone(), *p == m.state.active_profile))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::ProfilePicker, items));
            }
            MainHit::ProfileSaveAs => act = Some(MainAction::SaveAsProfile),
            MainHit::ProfileRename => act = Some(MainAction::RenameProfile),
            MainHit::ProfileDelete => act = Some(MainAction::DeleteProfile),
            MainHit::SegLocal => act = Some(MainAction::SelectBackend("local".into())),
            MainHit::SegCloud => act = Some(MainAction::SelectBackend("cloud".into())),
            MainHit::BrowseModel => act = Some(MainAction::BrowseLocalModel),
            MainHit::ManageModels => act = Some(MainAction::OpenModelManager),
            MainHit::DevAuto => act = Some(MainAction::SelectInferenceDevice("auto".into())),
            MainHit::DevCpu => act = Some(MainAction::SelectInferenceDevice("cpu".into())),
            MainHit::ModelLoadBtn => act = Some(MainAction::ModelLoadOrReload),
            MainHit::ModelUnloadBtn => act = Some(MainAction::ModelUnload),
            MainHit::CloudPresetBtn => {
                let cur_url = get_edit_text(m.cloud_url_edit);
                let items = PROVIDER_PRESETS
                    .iter()
                    .map(|p| {
                        (
                            format!("{}  ({})", p.name, p.default_model),
                            cur_url.trim().eq_ignore_ascii_case(p.base_url),
                        )
                    })
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::CloudPresetBtn, items));
            }
            MainHit::CloudFetchModelsBtn => {
                act = Some(MainAction::FetchCloudModels {
                    base_url: get_edit_text(m.cloud_url_edit),
                    api_key: get_edit_text(m.cloud_key_edit),
                });
            }
            MainHit::CloudKeyEyeBtn => {
                m.cloud_key_visible = !m.cloud_key_visible;
                m.clear_tooltip();
                let ch: usize = if m.cloud_key_visible { 0 } else { 0x25CF };
                unsafe {
                    SendMessageW(m.cloud_key_edit, EM_SETPASSWORDCHAR, WPARAM(ch), LPARAM(0));
                    let _ = InvalidateRect(m.cloud_key_edit, None, true);
                }
            }
            MainHit::ToggleSuppressThinking => act = Some(MainAction::ToggleSuppressThinking),
            MainHit::CloudTestBtn => {
                act = Some(MainAction::TestCloud {
                    base_url: get_edit_text(m.cloud_url_edit),
                    model: get_edit_text(m.cloud_model_edit),
                    api_key: get_edit_text(m.cloud_key_edit),
                    suppress_thinking: m.state.model_settings.cloud.suppress_thinking,
                });
            }
            MainHit::CloudSaveBtn => {
                act = Some(MainAction::SaveCloud {
                    base_url: get_edit_text(m.cloud_url_edit),
                    model: get_edit_text(m.cloud_model_edit),
                    api_key: get_edit_text(m.cloud_key_edit),
                    suppress_thinking: m.state.model_settings.cloud.suppress_thinking,
                });
            }
            MainHit::EditPromptBtn => act = Some(MainAction::EditPrompt),
            MainHit::EditGlossaryBtn => act = Some(MainAction::EditGlossary),

            // Settings: Display
            MainHit::FontPicker => {
                let items = FONT_CHOICES
                    .iter()
                    .map(|&(label, fam)| (label.to_string(), fam == m.state.display.font_family))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::FontPicker, items));
            }
            MainHit::FontSizeMinus => {
                let mut d = m.state.display.clone();
                d.font_size = (d.font_size - 1).max(MIN_FONT_SIZE);
                act = Some(MainAction::UpdateDisplay(d));
            }
            MainHit::FontSizePlus => {
                let mut d = m.state.display.clone();
                d.font_size = (d.font_size + 1).min(MAX_FONT_SIZE);
                act = Some(MainAction::UpdateDisplay(d));
            }
            MainHit::SpacingMinus => {
                let mut d = m.state.display.clone();
                d.spacing = (d.spacing - 1).max(MIN_SPACING);
                act = Some(MainAction::UpdateDisplay(d));
            }
            MainHit::SpacingPlus => {
                let mut d = m.state.display.clone();
                d.spacing = (d.spacing + 1).min(MAX_SPACING);
                act = Some(MainAction::UpdateDisplay(d));
            }
            MainHit::BtnSizeSmall | MainHit::BtnSizeMedium | MainHit::BtnSizeLarge => {
                let mut d = m.state.display.clone();
                d.button_size = match hit.unwrap() {
                    MainHit::BtnSizeSmall => "small",
                    MainHit::BtnSizeLarge => "large",
                    _ => "medium",
                }
                .to_string();
                act = Some(MainAction::UpdateDisplay(d));
            }
            MainHit::ThemeSystem => act = Some(MainAction::SetThemeMode("system".into())),
            MainHit::ThemeLight => act = Some(MainAction::SetThemeMode("light".into())),
            MainHit::ThemeDark => act = Some(MainAction::SetThemeMode("dark".into())),
            MainHit::ToggleMarkdownRender => act = Some(MainAction::ToggleMarkdownRender),
            MainHit::ToggleAutoPreviewFormula => act = Some(MainAction::ToggleAutoPreviewFormula),
            MainHit::DownloadWebView2Btn => {
                act = Some(MainAction::OpenExternal(WEBVIEW2_DOWNLOAD_URL.to_string()));
            }

            // Settings: Interaction & Data & About
            MainHit::EditRulesBtn => act = Some(MainAction::EditInteraction),
            MainHit::ToggleQuickBar => act = Some(MainAction::ToggleQuickBar),
            MainHit::ToggleQuickBarAutoHide => act = Some(MainAction::ToggleQuickBarAutoHide),
            MainHit::ResetQuickBarPosBtn => act = Some(MainAction::ResetQuickBarPosition),
            MainHit::TrayLeftClickPicker => {
                pending_menu = Some((
                    m.hwnd,
                    anchor,
                    MainHit::TrayLeftClickPicker,
                    choice_menu_items(TRAY_LEFT_CLICK_CHOICES, &m.state.preferences.tray_left_click),
                ));
            }
            MainHit::TrayMiddleClickPicker => {
                pending_menu = Some((
                    m.hwnd,
                    anchor,
                    MainHit::TrayMiddleClickPicker,
                    choice_menu_items(
                        TRAY_MIDDLE_CLICK_CHOICES,
                        &m.state.preferences.tray_middle_click,
                    ),
                ));
            }
            MainHit::DoubleTapModPicker => {
                pending_menu = Some((
                    m.hwnd,
                    anchor,
                    MainHit::DoubleTapModPicker,
                    choice_menu_items(
                        DOUBLE_TAP_MOD_CHOICES,
                        &m.state.preferences.double_tap_modifier,
                    ),
                ));
            }
            MainHit::DoubleTapActionPicker => {
                pending_menu = Some((
                    m.hwnd,
                    anchor,
                    MainHit::DoubleTapActionPicker,
                    choice_menu_items(
                        DOUBLE_TAP_ACTION_CHOICES,
                        &m.state.preferences.double_tap_action,
                    ),
                ));
            }
            MainHit::MouseX1Picker => {
                pending_menu = Some((
                    m.hwnd,
                    anchor,
                    MainHit::MouseX1Picker,
                    choice_menu_items(
                        MOUSE_XBUTTON_CHOICES,
                        &m.state.preferences.mouse_xbutton1_action,
                    ),
                ));
            }
            MainHit::MouseX2Picker => {
                pending_menu = Some((
                    m.hwnd,
                    anchor,
                    MainHit::MouseX2Picker,
                    choice_menu_items(
                        MOUSE_XBUTTON_CHOICES,
                        &m.state.preferences.mouse_xbutton2_action,
                    ),
                ));
            }
            MainHit::TogglePopup => act = Some(MainAction::TogglePopupEnabled),
            MainHit::ToggleAutoWordCard => act = Some(MainAction::ToggleAutoWordCard),
            MainHit::ToggleUiaClipboardFallback => {
                act = Some(MainAction::ToggleUiaClipboardFallback);
            }
            MainHit::ToggleDragOcrBadge => act = Some(MainAction::ToggleDragOcrBadge),
            MainHit::ToggleStartup => act = Some(MainAction::ToggleStartup),
            MainHit::ToggleHistory => act = Some(MainAction::ToggleHistoryEnabled),
            MainHit::ToggleCache => act = Some(MainAction::ToggleCacheEnabled),
            MainHit::ToggleTm => act = Some(MainAction::ToggleTm),
            MainHit::ClearCacheBtn => act = Some(MainAction::ClearCache),
            MainHit::ClearTmBtn => act = Some(MainAction::ClearTm),
            MainHit::IdlePicker => {
                let opts = [
                    (0, "始终保留"),
                    (5, "5 分钟"),
                    (10, "10 分钟"),
                    (15, "15 分钟"),
                    (30, "30 分钟"),
                    (60, "60 分钟"),
                ];
                let items = opts
                    .iter()
                    .map(|&(min, lbl)| (lbl.to_string(), min == m.state.preferences.idle_minutes))
                    .collect();
                pending_menu = Some((m.hwnd, anchor, MainHit::IdlePicker, items));
            }
            MainHit::VisionAuto => act = Some(MainAction::SetVisionMode("auto".into())),
            MainHit::VisionAlways => act = Some(MainAction::SetVisionMode("always".into())),
            MainHit::VisionOff => act = Some(MainAction::SetVisionMode("off".into())),
            MainHit::OcrEngAuto => act = Some(MainAction::SetOcrEngine("auto".into())),
            MainHit::OcrEngWinrt => act = Some(MainAction::SetOcrEngine("winrt".into())),
            MainHit::OcrEngTesseract => act = Some(MainAction::SetOcrEngine("tesseract".into())),
            MainHit::OcrEngPaddleVl => act = Some(MainAction::SetOcrEngine("paddle_vl".into())),
            MainHit::OcrAuto => act = Some(MainAction::SetOcrLayout("auto".into())),
            MainHit::OcrBlock => act = Some(MainAction::SetOcrLayout("block".into())),
            MainHit::OcrSparse => act = Some(MainAction::SetOcrLayout("sparse".into())),
            MainHit::SpeechEngineEdge => act = Some(MainAction::SetSpeechEngine("edge".into())),
            MainHit::SpeechEngineCloud => act = Some(MainAction::SetSpeechEngine("cloud".into())),
            MainHit::SpeechEngineLocal => act = Some(MainAction::SetSpeechEngine("local".into())),
            MainHit::SpeechZhVoicePicker => {
                pending_menu = Some((
                    m.hwnd,
                    anchor,
                    MainHit::SpeechZhVoicePicker,
                    choice_menu_items(EDGE_ZH_VOICES, &m.state.preferences.speech_zh_voice),
                ));
            }
            MainHit::SpeechEnVoicePicker => {
                pending_menu = Some((
                    m.hwnd,
                    anchor,
                    MainHit::SpeechEnVoicePicker,
                    choice_menu_items(EDGE_EN_VOICES, &m.state.preferences.speech_en_voice),
                ));
            }
            MainHit::EditSpeechCloudBtn => act = Some(MainAction::EditSpeechCloud),
            MainHit::SpeechRate(idx) => {
                if let Some(&(code, _)) = SPEECH_RATES.get(idx) {
                    act = Some(MainAction::SetSpeechRate(code.to_string()));
                }
            }
            MainHit::TestSpeechBtn => act = Some(MainAction::TestSpeech),
            MainHit::AvailableUpdateBadge => act = Some(MainAction::OpenAvailableUpdate),
            MainHit::CheckUpdateBtn => act = Some(MainAction::CheckUpdate),
            MainHit::CopyEmailBtn => act = Some(MainAction::CopyContactEmail),
            MainHit::ToggleAutoUpdate => act = Some(MainAction::ToggleAutoCheckUpdates),
            MainHit::MirrorPicker => {
                let cur = m.state.preferences.update_mirror.trim();
                let mut is_preset = false;
                let mut items: Vec<(String, bool)> = UPDATE_MIRROR_PRESETS
                    .iter()
                    .map(|&(url, label)| {
                        let matched = cur.eq_ignore_ascii_case(url);
                        if matched {
                            is_preset = true;
                        }
                        (label.to_string(), matched)
                    })
                    .collect();
                items.push(("---".into(), false));
                items.push(("自定义镜像地址…".into(), !is_preset && !cur.is_empty()));
                pending_menu = Some((m.hwnd, anchor, MainHit::MirrorPicker, items));
            }
            MainHit::CompSource(idx) => {
                if let Some(&(_, _, _, url)) = COMPONENTS.get(idx) {
                    act = Some(MainAction::OpenExternal(url.to_string()));
                }
            }
            MainHit::OpenLicensesBtn => act = Some(MainAction::OpenLicenses(false)),
            MainHit::OpenOcrLicensesBtn => act = Some(MainAction::OpenLicenses(true)),
            MainHit::SourceScroll | MainHit::ResultScroll | MainHit::SettingsScroll => {}
        }
        m.repaint();
    });

    // Show modal target-language menu AFTER releasing MAIN_INST borrow
    if let Some((hwnd, anchor, current_code, recent)) = pending_lang_menu {
        if let Some(code) = show_target_lang_menu(hwnd, anchor, &current_code, &recent) {
            act = Some(MainAction::ChangeTarget(code));
        }
        MAIN_INST.with(|c| {
            if let Ok(b) = c.try_borrow() {
                if let Some(m) = b.as_ref() {
                    m.repaint();
                }
            }
        });
    }

    // Show modal popup menu AFTER releasing MAIN_INST borrow so WM_PAINT/WM_TIMER stay re-entrant safe
    if let Some((hwnd, anchor, menu_hit, items)) = pending_menu {
        if let Some(idx) = show_popup_menu(hwnd, anchor, &items) {
            MAIN_INST.with(|c| {
                let Ok(mut borrow) = c.try_borrow_mut() else {
                    return;
                };
                let Some(m) = borrow.as_mut() else { return };
                match menu_hit {
                    MainHit::TonePicker => {
                        if let Some(&(code, _)) = TONE_CHOICES.get(idx) {
                            act = Some(MainAction::SelectTone(code.to_string()));
                        }
                    }
                    MainHit::EnginePill => {
                        let is_cloud = m.state.model_settings.backend == "cloud";
                        if idx == 2 {
                            if is_cloud {
                                m.open_settings_view(Some(SettingsSection::Model));
                            } else {
                                act = Some(MainAction::ModelLoadOrReload);
                            }
                        } else if !is_cloud && m.state.model_state == "ready" && idx == 3 {
                            act = Some(MainAction::ModelUnload);
                        } else if idx == items.len() - 2 {
                            act = Some(MainAction::OpenModelManager);
                        } else if idx == items.len() - 1 {
                            m.open_settings_view(Some(SettingsSection::Model));
                        }
                    }
                    MainHit::ProfilePicker => {
                        if let Some(name) = m.state.profiles.get(idx).cloned() {
                            if name != m.state.active_profile {
                                m.reset_cloud_key_visibility();
                            }
                            act = Some(MainAction::SelectProfile(name));
                        }
                    }
                    MainHit::FontPicker => {
                        if let Some(&(_, fam)) = FONT_CHOICES.get(idx) {
                            let mut d = m.state.display.clone();
                            d.font_family = fam.to_string();
                            act = Some(MainAction::UpdateDisplay(d));
                        }
                    }
                    MainHit::IdlePicker => {
                        if let Some(&min) = [0, 5, 10, 15, 30, 60].get(idx) {
                            act = Some(MainAction::SetIdleMinutes(min));
                        }
                    }
                    MainHit::SpeechZhVoicePicker => {
                        if let Some(&(voice, _)) = EDGE_ZH_VOICES.get(idx) {
                            act = Some(MainAction::SetSpeechZhVoice(voice.to_string()));
                        }
                    }
                    MainHit::SpeechEnVoicePicker => {
                        if let Some(&(voice, _)) = EDGE_EN_VOICES.get(idx) {
                            act = Some(MainAction::SetSpeechEnVoice(voice.to_string()));
                        }
                    }
                    MainHit::TrayLeftClickPicker => {
                        if let Some(&(code, _)) = TRAY_LEFT_CLICK_CHOICES.get(idx) {
                            act = Some(MainAction::SetTrayLeftClick(code.to_string()));
                        }
                    }
                    MainHit::TrayMiddleClickPicker => {
                        if let Some(&(code, _)) = TRAY_MIDDLE_CLICK_CHOICES.get(idx) {
                            act = Some(MainAction::SetTrayMiddleClick(code.to_string()));
                        }
                    }
                    MainHit::DoubleTapModPicker => {
                        if let Some(&(code, _)) = DOUBLE_TAP_MOD_CHOICES.get(idx) {
                            act = Some(MainAction::SetDoubleTapModifier(code.to_string()));
                        }
                    }
                    MainHit::DoubleTapActionPicker => {
                        if let Some(&(code, _)) = DOUBLE_TAP_ACTION_CHOICES.get(idx) {
                            act = Some(MainAction::SetDoubleTapAction(code.to_string()));
                        }
                    }
                    MainHit::MouseX1Picker => {
                        if let Some(&(code, _)) = MOUSE_XBUTTON_CHOICES.get(idx) {
                            act = Some(MainAction::SetMouseXButton1Action(code.to_string()));
                        }
                    }
                    MainHit::MouseX2Picker => {
                        if let Some(&(code, _)) = MOUSE_XBUTTON_CHOICES.get(idx) {
                            act = Some(MainAction::SetMouseXButton2Action(code.to_string()));
                        }
                    }
                    MainHit::MirrorPicker => {
                        if let Some(&(url, _)) = UPDATE_MIRROR_PRESETS.get(idx) {
                            act = Some(MainAction::SetUpdateMirror(url.to_string()));
                        } else if idx > UPDATE_MIRROR_PRESETS.len() {
                            act = Some(MainAction::EditCustomUpdateMirror);
                        }
                    }
                    MainHit::PolishBtn => {
                        if let Some(&(code, _)) = POLISH_CHOICES.get(idx) {
                            act = Some(MainAction::PolishText(code.to_string()));
                        }
                    }
                    MainHit::CloudPresetBtn => {
                        if let Some(preset) = PROVIDER_PRESETS.get(idx) {
                            set_edit_text(m.cloud_url_edit, preset.base_url);
                            set_edit_text(m.cloud_model_edit, preset.default_model);
                            m.state.cloud_feedback = if preset.requires_key {
                                format!("已填入 {} 预设，请填写 API 密钥后保存。", preset.name)
                            } else {
                                format!("已填入 {} 本地预设，可直接测试连接或保存。", preset.name)
                            };
                            m.state.cloud_feedback_error = false;
                        }
                    }
                    _ => {}
                }
                m.repaint();
            });
        }
    }
    act
}

fn notify_window_geometry(hwnd: HWND) {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return;
        }
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut wp).is_err() {
            return;
        }
        let maximized = wp.showCmd == SW_MAXIMIZE.0 as u32;
        let rc = wp.rcNormalPosition;
        let dpi = window_dpi(hwnd).max(72);
        let wl = (((rc.right - rc.left) as f64) * 96.0 / (dpi as f64)).round() as i32;
        let hl = (((rc.bottom - rc.top) as f64) * 96.0 / (dpi as f64)).round() as i32;
        if wl >= 650 && hl >= 360 {
            dispatch_main_action(MainAction::WindowGeometryChanged {
                x: rc.left,
                y: rc.top,
                width_logical: wl,
                height_logical: hl,
                maximized,
            });
        }
    }
}

pub(super) fn handle_inline_preview_event(is_source: bool, ev: PreviewHostEvent) {
    match ev {
        PreviewHostEvent::Ready => {
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        let parent_visible = m.window_is_visible() && !m.state.settings_open;
                        if is_source {
                            let _ = m.source_preview.handle_ready(parent_visible, false);
                        } else {
                            let keep_warm = m.state.translating && parent_visible;
                            let _ = m.result_preview.handle_ready(parent_visible, keep_warm);
                        }
                        m.layout();
                        m.repaint();
                    }
                }
            });
        }
        PreviewHostEvent::InitFailed(msg) => {
            MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if is_source {
                            let _ = m.source_preview.handle_init_failed(msg.clone());
                            m.state.source_preview_active = false;
                        } else {
                            let _ = m.result_preview.handle_init_failed(msg.clone());
                            m.state.result_preview_active = false;
                        }
                        m.layout();
                        m.repaint();
                    }
                }
            });
            dispatch_main_action(MainAction::PreviewFallbackHint(msg));
        }
        PreviewHostEvent::EscapePressed => {
            let closed_settings = MAIN_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(m) = b.as_mut() {
                        if m.state.settings_open {
                            m.close_settings_view();
                            m.repaint();
                            return true;
                        }
                    }
                }
                false
            });
            if !closed_settings {
                dispatch_main_action(MainAction::HideToTray);
            }
        }
        PreviewHostEvent::SubmitShortcut => dispatch_main_action(MainAction::Translate),
        PreviewHostEvent::CopyText(text) => dispatch_main_action(MainAction::PreviewCopyText(text)),
        PreviewHostEvent::OpenExternalUrl(url) => {
            dispatch_main_action(MainAction::OpenExternal(url))
        }
        PreviewHostEvent::HeightChanged(_) => {}
    }
}

pub(super) fn dispatch_main_action(act: MainAction) {
    let cb = MAIN_INST.with(|c| {
        c.try_borrow_mut()
            .ok()
            .and_then(|mut b| b.as_mut().and_then(|m| m.on_action.take()))
    });
    if let Some(f) = cb {
        f(act);
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    if m.on_action.is_none() {
                        m.on_action = Some(f);
                    }
                }
            }
        });
    }
}

/// Returns `true` when a `WM_SETTINGCHANGE` broadcast carries `lparam == 0` (fallback)
/// or points to the null-terminated UTF-16 string `"ImmersiveColorSet"` (ASCII case-insensitive),
/// filtering out unrelated system broadcasts (`"Environment"`, `"Policy"`, `"intl"`, etc.).
unsafe fn is_theme_setting_change(lparam: LPARAM) -> bool {
    if lparam.0 == 0 {
        return true;
    }
    const TARGET: &[u8] = b"ImmersiveColorSet";
    let ptr = lparam.0 as *const u16;
    for (i, &expected) in TARGET.iter().enumerate() {
        let ch = *ptr.add(i);
        if ch == 0 || ch > 0x7F || !(ch as u8).eq_ignore_ascii_case(&expected) {
            return false;
        }
    }
    *ptr.add(TARGET.len()) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide_lparam(s: &str) -> (Vec<u16>, LPARAM) {
        let mut buf: Vec<u16> = s.encode_utf16().collect();
        buf.push(0);
        let lp = LPARAM(buf.as_ptr() as isize);
        (buf, lp)
    }

    #[test]
    fn wm_settingchange_filter_accepts_immersive_color_set_and_null_only() {
        unsafe {
            assert!(is_theme_setting_change(LPARAM(0)));

            let (_b1, lp1) = wide_lparam("ImmersiveColorSet");
            assert!(is_theme_setting_change(lp1));

            let (_b2, lp2) = wide_lparam("immersivecolorset");
            assert!(is_theme_setting_change(lp2));

            for unrelated in [
                "",
                "Environment",
                "Policy",
                "intl",
                "ImmersiveColor",
                "ImmersiveColorSetExtra",
                "WindowsThemeElement",
            ] {
                let (_buf, lp) = wide_lparam(unrelated);
                assert!(
                    !is_theme_setting_change(lp),
                    "unrelated WM_SETTINGCHANGE `{unrelated}` must be filtered out"
                );
            }
        }
    }
}
