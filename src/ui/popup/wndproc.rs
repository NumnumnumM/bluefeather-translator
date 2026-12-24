//! SelectionPopup Win32 window procedures (`popup_wnd_proc`, `popup_tooltip_wnd_proc`),
//! hit-testing, drag/resize/scroll handling, and inline WebView2 preview host events.

use super::footer::{overflow_hit_to_action, show_overflow_menu, show_polish_menu};
use super::layout::{place_popup_window, relayout_popup_in_place};
use super::paint::{popup_hit_tooltip, show_tooltip_for_hover_rc, POPUP_TOOLTIPS};
use super::{
    destroy_popup_window_cleanly, dismiss_popup_rc, dispatch_popup_action, popup_rc,
    set_pending_dpi_discard, step_anim_rc, sync_redraw_popup, PopupAction, PopupHit, PopupInner,
    PopupMode, BADGE_IDLE_LEAVE_MS, FORKED_COPY_FEEDBACK_MS, MA_NOACTIVATE, POPUP_CARD_MIN_W,
    POPUP_FADE_SECS, POPUP_MAP, TIMER_ANIM, TIMER_BADGE_HIDE, TIMER_COPY_FEEDBACK, TIMER_FADE,
    TIMER_SRC_COPY_FEEDBACK, TIMER_TOOLTIP,
};
use crate::core::document::format_popup_rich;
use crate::core::rich_text::RichText;
use crate::platform::clipboard::copy_formatted_text;
use crate::platform::theme::{monitor_at, scale_px, set_window_border_color};
use crate::ui::lang_menu::show_target_lang_menu;
use crate::ui::richedit::handle_request_resize_notify;
use crate::ui::webview_preview::PreviewHostEvent;
use crate::ui::win32_util::{drag_richedit_scroll, is_placing_window, track_mouse_leave};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, InvalidateRect, ScreenToClient, HDC, PAINTSTRUCT,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowRect,
    IsWindow, IsWindowVisible, KillTimer, LoadCursorW, SetCursor, SetTimer, HTTRANSPARENT,
    IDC_ARROW, IDC_HAND, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, WM_CAPTURECHANGED,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_MOVE, WM_NCHITTEST, WM_NOTIFY, WM_PAINT,
    WM_PRINTCLIENT, WM_SETCURSOR, WM_SIZE, WM_TIMER, WM_WINDOWPOSCHANGED,
};

impl PopupInner {
    pub(super) fn hit_test(&self, x: f32, y: f32) -> Option<PopupHit> {
        let is_grip = |id: PopupHit| {
            matches!(
                id,
                PopupHit::GripBR
                    | PopupHit::GripTL
                    | PopupHit::GripTR
                    | PopupHit::GripBL
                    | PopupHit::GripL
                    | PopupHit::GripR
                    | PopupHit::GripT
                    | PopupHit::GripB
            )
        };
        let is_corner_grip = |id: PopupHit| {
            matches!(
                id,
                PopupHit::GripBR | PopupHit::GripTL | PopupHit::GripTR | PopupHit::GripBL
            )
        };
        // 1. Test interactive controls (buttons, chips, scrollbars, badge) first
        for hb in &self.hits {
            if hb.id != PopupHit::DragHeader && !is_grip(hb.id) && hb.contains(x, y) {
                return Some(hb.id);
            }
        }
        // 2. Test corner resize grips
        for hb in &self.hits {
            if is_corner_grip(hb.id) && hb.contains(x, y) {
                return Some(hb.id);
            }
        }
        // 3. Test edge resize grips
        for hb in &self.hits {
            if is_grip(hb.id) && !is_corner_grip(hb.id) && hb.contains(x, y) {
                return Some(hb.id);
            }
        }
        // 4. Test DragHeader last
        for hb in &self.hits {
            if hb.id == PopupHit::DragHeader && hb.contains(x, y) {
                return Some(hb.id);
            }
        }
        None
    }
}

pub(super) fn handle_popup_preview_host_event(hwnd: HWND, ev: PreviewHostEvent) {
    let Some(rc) = popup_rc(hwnd) else {
        return;
    };
    match ev {
        PreviewHostEvent::Ready => {
            let mut should_place = false;
            let mut should_relayout = false;
            if let Ok(mut p) = rc.try_borrow_mut() {
                let parent_visible =
                    p.mode == PopupMode::Card && unsafe { IsWindowVisible(p.hwnd).as_bool() };
                // Pre-warmed while OCR/LLM is running: stay hidden & warm (do NOT suspend
                // mid-flight while `running == true` so Frame-0 KaTeX switch is instant!).
                let keep_warm = parent_visible && p.running;
                if p.preview.handle_ready(parent_visible, keep_warm) {
                    let _ = p.stop_fade_in();
                    let running = p.running;
                    p.sync_preview_theme();
                    p.push_preview_content(running, true);
                    if p.preview_should_display() {
                        should_place =
                            p.manual_bounds.is_none() && p.preview.user_override().is_none();
                        should_relayout = !should_place;
                    }
                    p.repaint();
                }
            }
            if should_place {
                place_popup_window(&rc);
                sync_redraw_popup(hwnd);
            } else if should_relayout {
                let mut client = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut client);
                }
                if let Ok(mut p) = rc.try_borrow_mut() {
                    p.layout_children(client.right - client.left, client.bottom - client.top);
                    p.repaint();
                }
            }
        }
        PreviewHostEvent::HeightChanged(css_h) => {
            let mut should_place = false;
            if let Ok(mut p) = rc.try_borrow_mut() {
                if p.preview.handle_height_changed(css_h)
                    && p.preview_should_display()
                    && p.manual_bounds.is_none()
                    && p.preview.user_override().is_none()
                {
                    if p.running {
                        p.update_stream_target_bounds();
                        p.start_anim();
                    } else {
                        should_place = true;
                    }
                }
            }
            if should_place {
                place_popup_window(&rc);
                sync_redraw_popup(hwnd);
            }
        }
        PreviewHostEvent::EscapePressed => {
            let is_forked = rc.try_borrow().ok().is_some_and(|p| p.is_forked);
            if is_forked {
                destroy_popup_window_cleanly(hwnd);
            } else {
                dispatch_popup_action(&rc, PopupAction::Close);
            }
        }
        PreviewHostEvent::OpenExternalUrl(url) => {
            dispatch_popup_action(&rc, PopupAction::OpenExternalUrl(url));
        }
        PreviewHostEvent::CopyText(text) => {
            dispatch_popup_action(&rc, PopupAction::PreviewCopyText(text));
        }
        PreviewHostEvent::InitFailed(msg) => {
            let mut should_relayout = false;
            if let Ok(mut p) = rc.try_borrow_mut() {
                if p.preview.handle_init_failed(msg) {
                    let fallback = if p.preview.user_override() == Some(false) {
                        RichText::plain(p.raw_preview_text())
                    } else {
                        format_popup_rich(&p.result)
                    };
                    let ink = p.palette.ink;
                    p.result_box.set_text_color(ink);
                    p.result_box.set_rich_text(&fallback);
                    p.result_box.set_visible(true);
                    p.repaint();
                    should_relayout = true;
                }
            }
            if should_relayout {
                let mut client = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut client);
                }
                if let Ok(mut p) = rc.try_borrow_mut() {
                    p.layout_children(client.right - client.left, client.bottom - client.top);
                }
            }
        }
        PreviewHostEvent::SubmitShortcut => {}
    }
}

fn is_drag_hit(hit: PopupHit) -> bool {
    matches!(
        hit,
        PopupHit::DragHeader
            | PopupHit::GripBR
            | PopupHit::GripTL
            | PopupHit::GripTR
            | PopupHit::GripBL
            | PopupHit::GripL
            | PopupHit::GripR
            | PopupHit::GripT
            | PopupHit::GripB
            | PopupHit::ResultScroll
            | PopupHit::OrigScroll
    )
}

fn compute_drag_rect(
    kind: PopupHit,
    orig: RECT,
    dx: i32,
    dy: i32,
    min_w: i32,
    min_h: i32,
    work: RECT,
) -> RECT {
    if kind == PopupHit::DragHeader {
        return RECT {
            left: orig.left + dx,
            top: orig.top + dy,
            right: orig.right + dx,
            bottom: orig.bottom + dy,
        };
    }
    let left = if matches!(kind, PopupHit::GripTL | PopupHit::GripBL | PopupHit::GripL) {
        (orig.left + dx).min(orig.right - min_w).max(work.left + 8)
    } else {
        orig.left
    };
    let right = if matches!(kind, PopupHit::GripBR | PopupHit::GripTR | PopupHit::GripR) {
        (orig.right + dx).max(orig.left + min_w).min(work.right - 8)
    } else {
        orig.right
    };
    let top = if matches!(kind, PopupHit::GripTL | PopupHit::GripTR | PopupHit::GripT) {
        (orig.top + dy).min(orig.bottom - min_h).max(work.top + 8)
    } else {
        orig.top
    };
    let bottom = if matches!(kind, PopupHit::GripBR | PopupHit::GripBL | PopupHit::GripB) {
        (orig.bottom + dy).max(orig.top + min_h).min(work.bottom - 8)
    } else {
        orig.bottom
    };
    RECT { left, top, right, bottom }
}

pub(super) fn wheel_target_is_orig(
    fx: f32,
    fy: f32,
    orig_region: Option<D2D_RECT_F>,
    orig_scroll_track: Option<D2D_RECT_F>,
) -> bool {
    let in_rect = |r: D2D_RECT_F| fx >= r.left && fx <= r.right && fy >= r.top && fy <= r.bottom;
    if orig_scroll_track.is_some_and(in_rect) {
        return true;
    }
    orig_region.is_some_and(in_rect)
}

pub(super) unsafe extern "system" fn popup_tooltip_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let key = hwnd.0 as isize;
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE),
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => return LRESULT(1),
        WM_DPICHANGED => {
            POPUP_TOOLTIPS.with(|c| {
                if let Ok(mut map) = c.try_borrow_mut() {
                    if let Some(t) = map.get_mut(&key) {
                        t.surface.discard();
                    }
                }
            });
            return LRESULT(0);
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            POPUP_TOOLTIPS.with(|c| {
                if let Ok(mut map) = c.try_borrow_mut() {
                    if let Some(t) = map.get_mut(&key) {
                        t.surface.resize(w, h);
                    }
                }
            });
            return LRESULT(0);
        }
        WM_PRINTCLIENT => {
            let hdc = HDC(wparam.0 as _);
            if !hdc.0.is_null() {
                POPUP_TOOLTIPS.with(|c| {
                    if let Ok(mut map) = c.try_borrow_mut() {
                        if let Some(t) = map.get_mut(&key) {
                            t.paint(hdc);
                        }
                    }
                });
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            POPUP_TOOLTIPS.with(|c| {
                if let Ok(mut map) = c.try_borrow_mut() {
                    if let Some(t) = map.get_mut(&key) {
                        t.paint(hdc);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_DESTROY => {
            POPUP_TOOLTIPS.with(|c| {
                if let Ok(mut map) = c.try_borrow_mut() {
                    if let Some(mut old) = map.remove(&key) {
                        old.surface.discard();
                    }
                }
            });
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub(super) unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            let is_forked = popup_rc(hwnd)
                .and_then(|rc| rc.try_borrow().ok().map(|p| p.is_forked))
                .unwrap_or(false);
            if is_forked {
                // Allow forked pinned cards to take keyboard focus on click so Esc closes that card directly.
                return LRESULT(1); // MA_ACTIVATE
            }
            return LRESULT(MA_NOACTIVATE);
        }
        WM_NOTIFY => {
            if handle_request_resize_notify(lparam) {
                return LRESULT(0);
            }
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                if let Some(rc) = popup_rc(hwnd) {
                    let is_forked = rc.try_borrow().ok().is_some_and(|p| p.is_forked);
                    if is_forked {
                        destroy_popup_window_cleanly(hwnd);
                    } else {
                        dispatch_popup_action(&rc, PopupAction::Close);
                    }
                }
                return LRESULT(0);
            }
        }
        WM_TIMER => {
            if wparam.0 == TIMER_FADE {
                let (needs_sync_redraw, reveal_preview) = popup_rc(hwnd)
                    .and_then(|rc| {
                        rc.try_borrow_mut().ok().map(|mut p| {
                            let finished = if let Some(start) = p.fade_start {
                                let t = (start.elapsed().as_secs_f32() / POPUP_FADE_SECS)
                                    .clamp(0.0, 1.0);
                                if t >= 1.0 {
                                    (p.stop_fade_in(), true)
                                } else {
                                    let eased = 1.0 - (1.0 - t).powi(3);
                                    let alpha = (48.0 + 207.0 * eased).round() as u8;
                                    p.set_alpha(alpha);
                                    (false, false)
                                }
                            } else {
                                (p.stop_fade_in(), true)
                            };
                            let reveal = finished.1 && p.preview_should_display();
                            (finished.0, reveal)
                        })
                    })
                    .unwrap_or((false, false));
                if reveal_preview {
                    if let Some(rc) = popup_rc(hwnd) {
                        let mut client = RECT::default();
                        let _ = GetClientRect(hwnd, &mut client);
                        if let Ok(mut p) = rc.try_borrow_mut() {
                            p.layout_children(
                                client.right - client.left,
                                client.bottom - client.top,
                            );
                            p.repaint();
                        }
                    }
                }
                if needs_sync_redraw || reveal_preview {
                    sync_redraw_popup(hwnd);
                }
                return LRESULT(0);
            }
            if wparam.0 == TIMER_ANIM {
                let needs_sync_redraw = popup_rc(hwnd)
                    .map(|rc| step_anim_rc(&rc))
                    .unwrap_or(false);
                if needs_sync_redraw {
                    sync_redraw_popup(hwnd);
                }
                return LRESULT(0);
            }
            if wparam.0 == TIMER_BADGE_HIDE {
                if let Some(rc) = popup_rc(hwnd) {
                    let should_dismiss = rc.try_borrow_mut().ok().is_some_and(|p| {
                        p.stop_badge_hide_timer();
                        p.mode == PopupMode::Badge
                            && p.hover != Some(PopupHit::Badge)
                            && p.pressed != Some(PopupHit::Badge)
                            && !p.menu_open
                    });
                    if should_dismiss {
                        dismiss_popup_rc(&rc);
                        dispatch_popup_action(&rc, PopupAction::BadgeAutoDismissed);
                    }
                }
                return LRESULT(0);
            }
            if wparam.0 == TIMER_TOOLTIP {
                if let Some(rc) = popup_rc(hwnd) {
                    if let Ok(p) = rc.try_borrow_mut() {
                        p.stop_tooltip_timer();
                    }
                    show_tooltip_for_hover_rc(&rc);
                }
                return LRESULT(0);
            }
            if wparam.0 == TIMER_COPY_FEEDBACK {
                let _ = KillTimer(hwnd, TIMER_COPY_FEEDBACK);
                if let Some(rc) = popup_rc(hwnd) {
                    if let Ok(mut p) = rc.try_borrow_mut() {
                        p.copy_feedback = false;
                        p.repaint();
                    }
                }
                return LRESULT(0);
            }
            if wparam.0 == TIMER_SRC_COPY_FEEDBACK {
                let _ = KillTimer(hwnd, TIMER_SRC_COPY_FEEDBACK);
                if let Some(rc) = popup_rc(hwnd) {
                    if let Ok(mut p) = rc.try_borrow_mut() {
                        p.source_copied_feedback = false;
                        p.repaint();
                    }
                }
                return LRESULT(0);
            }
        }
        WM_CAPTURECHANGED => {
            if let Some(rc) = popup_rc(hwnd) {
                if let Ok(mut p) = rc.try_borrow_mut() {
                    let had_drag = p.drag_kind.take().is_some();
                    let had_pressed = p.pressed.take().is_some();
                    if had_drag || had_pressed {
                        p.repaint();
                    }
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
            let handled = popup_rc(hwnd)
                .and_then(|rc| {
                    let mut p = rc.try_borrow_mut().ok()?;
                    if p.mode != PopupMode::Card {
                        return Some(false);
                    }
                    p.hide_tooltip();
                    let fx = pt.x as f32;
                    let fy = pt.y as f32;
                    let use_orig = if p.show_original && !p.selection.text.is_empty() {
                        let mut wp = RECT::default();
                        let mut ob = RECT::default();
                        let _ = GetWindowRect(hwnd, &mut wp);
                        let _ = GetWindowRect(p.orig_box.hwnd, &mut ob);
                        let sc = p.dpi as f32 / 96.0;
                        let orig_region = D2D_RECT_F {
                            left: 0.0,
                            top: (ob.top - wp.top) as f32 - 22.0 * sc,
                            right: (wp.right - wp.left) as f32,
                            bottom: (ob.bottom - wp.top) as f32 + 6.0 * sc,
                        };
                        wheel_target_is_orig(fx, fy, Some(orig_region), p.orig_scroll_track)
                    } else {
                        false
                    };
                    if !use_orig && p.preview_should_display() {
                        return Some(false);
                    }
                    let changed = if use_orig {
                        p.orig_box.scroll_by_wheel(delta)
                    } else {
                        p.result_box.scroll_by_wheel(delta)
                    };
                    if changed {
                        p.repaint();
                    }
                    Some(true)
                })
                .unwrap_or(false);
            if handled {
                return LRESULT(0);
            }
        }
        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 & 0xFFFF) as u32).max(72);
            let suggested = *(lparam.0 as *const RECT);
            if is_placing_window(hwnd) {
                // Programmatic `place_popup_window()` already computed exact physical bounds
                // for the destination monitor's DPI; never let Windows' stale `suggested`
                // rect overwrite it synchronously inside `SetWindowPos`.
                set_pending_dpi_discard(hwnd);
                return LRESULT(0);
            }
            if let Some(rc) = popup_rc(hwnd) {
                let should_place = rc.try_borrow_mut().ok().is_some_and(|mut p| {
                    p.hide_tooltip();
                    p.dpi = new_dpi;
                    p.stream_measure_key = None;
                    p.surface.discard();
                    match p.mode {
                        PopupMode::Hidden => false,
                        PopupMode::Badge => {
                            p.monitor = monitor_at(p.anchor.x, p.anchor.y);
                            p.dpi = new_dpi;
                            true
                        }
                        PopupMode::Card => {
                            let cx = (suggested.left + suggested.right) / 2;
                            let cy = (suggested.top + suggested.bottom) / 2;
                            p.monitor = monitor_at(cx, cy);
                            p.dpi = new_dpi;
                            if p.manual_bounds.is_some() {
                                p.manual_bounds = Some(suggested);
                            }
                            true
                        }
                    }
                });
                if should_place {
                    place_popup_window(&rc);
                    sync_redraw_popup(hwnd);
                }
            }
            return LRESULT(0);
        }
        WM_MOVE | WM_WINDOWPOSCHANGED => {
            if let Some(rc) = popup_rc(hwnd) {
                if let Ok(p) = rc.try_borrow() {
                    p.notify_preview_moved();
                }
            }
        }
        WM_SIZE => {
            if is_placing_window(hwnd) {
                return LRESULT(0);
            }
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if let Some(rc) = popup_rc(hwnd) {
                if let Ok(mut p) = rc.try_borrow_mut() {
                    p.surface.resize(w, h);
                    p.layout_children(w as i32, h as i32);
                }
            }
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PRINTCLIENT => {
            let hdc = HDC(wparam.0 as _);
            if !hdc.0.is_null() {
                if let Some(rc) = popup_rc(hwnd) {
                    if let Ok(mut p) = rc.try_borrow_mut() {
                        p.paint(hdc);
                    }
                }
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let painted = popup_rc(hwnd)
                .and_then(|rc| {
                    rc.try_borrow_mut().ok().map(|mut p| {
                        p.paint(hdc);
                        true
                    })
                })
                .unwrap_or(false);
            let _ = EndPaint(hwnd, &ps);
            if !painted {
                // Never silently validate an unpainted surface if a reentrant borrow ever occurs
                let _ = InvalidateRect(hwnd, None, false);
            }
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let hit = popup_rc(hwnd)
                .and_then(|rc| rc.try_borrow().ok().and_then(|p| p.hover));
            let cursor_id = match hit {
                Some(PopupHit::GripBR | PopupHit::GripTL) => IDC_SIZENWSE,
                Some(PopupHit::GripTR | PopupHit::GripBL) => IDC_SIZENESW,
                Some(PopupHit::GripL | PopupHit::GripR) => IDC_SIZEWE,
                Some(PopupHit::GripT | PopupHit::GripB) => IDC_SIZENS,
                Some(PopupHit::DragHeader) | None => IDC_ARROW,
                Some(_) => IDC_HAND,
            };
            if let Ok(cur) = LoadCursorW(None, cursor_id) {
                SetCursor(cur);
            }
            return LRESULT(1);
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            track_mouse_leave(hwnd);

            if let Some(rc) = popup_rc(hwnd) {
                let should_place = rc.try_borrow_mut().ok().is_some_and(|mut p| {
                    if let Some((kind, start_pt, orig_rc)) = p.drag_kind {
                        p.hide_tooltip();
                        if matches!(kind, PopupHit::ResultScroll | PopupHit::OrigScroll) {
                            let dragged = if kind == PopupHit::ResultScroll {
                                drag_richedit_scroll(p.res_scroll_track, y, &p.result_box)
                            } else {
                                drag_richedit_scroll(p.orig_scroll_track, y, &p.orig_box)
                            };
                            if dragged {
                                p.repaint();
                            }
                            return false;
                        }
                        let mut cur = POINT::default();
                        let _ = GetCursorPos(&mut cur);
                        let dx = cur.x - start_pt.x;
                        let dy = cur.y - start_pt.y;
                        let next = compute_drag_rect(
                            kind,
                            orig_rc,
                            dx,
                            dy,
                            p.px(POPUP_CARD_MIN_W),
                            p.px(110),
                            p.monitor.work,
                        );
                        if kind == PopupHit::DragHeader {
                            let cx = (next.left + next.right) / 2;
                            let cy = (next.top + next.bottom) / 2;
                            let next_mon = monitor_at(cx, cy);
                            if next_mon.dpi != p.dpi {
                                let old_dpi = p.dpi.max(72) as f64;
                                let new_dpi = next_mon.dpi.max(72) as f64;
                                let ratio = new_dpi / old_dpi;
                                let new_w =
                                    (((next.right - next.left).max(1) as f64) * ratio).round()
                                        as i32;
                                let new_h =
                                    (((next.bottom - next.top).max(1) as f64) * ratio).round()
                                        as i32;
                                let rel_x = ((cur.x - next.left) as f64) * ratio;
                                let rel_y = ((cur.y - next.top) as f64) * ratio;
                                let left = ((cur.x as f64) - rel_x).round() as i32;
                                let top = ((cur.y as f64) - rel_y).round() as i32;
                                let scaled = RECT {
                                    left,
                                    top,
                                    right: left
                                        + new_w.max(scale_px(POPUP_CARD_MIN_W, next_mon.dpi)),
                                    bottom: top + new_h.max(scale_px(110, next_mon.dpi)),
                                };
                                p.monitor = next_mon;
                                p.dpi = next_mon.dpi;
                                p.surface.discard();
                                p.drag_kind = Some((kind, cur, scaled));
                                p.manual_bounds = Some(scaled);
                            } else {
                                p.monitor = next_mon;
                                p.manual_bounds = Some(next);
                            }
                        } else {
                            p.manual_bounds = Some(next);
                        }
                        return true;
                    }
                    let next_hover = p.hit_test(x, y);
                    if next_hover != p.hover {
                        p.hover = next_hover;
                        p.hide_tooltip();
                        if p.mode == PopupMode::Badge && next_hover == Some(PopupHit::Badge) {
                            p.stop_badge_hide_timer();
                        }
                        if matches!(p.mode, PopupMode::Card | PopupMode::Badge)
                            && p.drag_kind.is_none()
                            && !p.menu_open
                        {
                            if let Some(hit) = next_hover {
                                if popup_hit_tooltip(
                                    hit,
                                    p.pinned,
                                    p.show_original,
                                    p.copy_feedback,
                                    p.preview.is_active(),
                                    p.ocr_badge_rect.is_some(),
                                )
                                .is_some()
                                {
                                    p.start_tooltip_timer();
                                }
                            }
                        }
                        p.repaint();
                    }
                    false
                });
                if should_place {
                    place_popup_window(&rc);
                    sync_redraw_popup(hwnd);
                }
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            if let Some(rc) = popup_rc(hwnd) {
                if let Ok(mut p) = rc.try_borrow_mut() {
                    let need_repaint = p.hover.is_some();
                    p.hover = None;
                    p.hide_tooltip();
                    if p.mode == PopupMode::Badge {
                        p.start_badge_hide_timer(BADGE_IDLE_LEAVE_MS);
                    }
                    if need_repaint {
                        p.repaint();
                    }
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let need_capture = popup_rc(hwnd)
                .and_then(|rc| {
                    let mut p = rc.try_borrow_mut().ok()?;
                    p.hide_tooltip();
                    if p.mode == PopupMode::Badge {
                        p.stop_badge_hide_timer();
                    }
                    let hit = p.hit_test(x, y);
                    p.pressed = hit;
                    let capture = if let Some(kind) = hit.filter(|&h| is_drag_hit(h)) {
                        if kind == PopupHit::ResultScroll {
                            let _ = drag_richedit_scroll(p.res_scroll_track, y, &p.result_box);
                        } else if kind == PopupHit::OrigScroll {
                            let _ = drag_richedit_scroll(p.orig_scroll_track, y, &p.orig_box);
                        }
                        let mut pt = POINT::default();
                        let mut rc_win = RECT::default();
                        let _ = GetCursorPos(&mut pt);
                        let _ = GetWindowRect(hwnd, &mut rc_win);
                        p.drag_kind = Some((kind, pt, rc_win));
                        true
                    } else {
                        false
                    };
                    p.repaint();
                    Some(capture)
                })
                .unwrap_or(false);
            if need_capture {
                SetCapture(hwnd);
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let Some(rc) = popup_rc(hwnd) else {
                return LRESULT(0);
            };
            let mut action: Option<PopupAction> = None;
            let mut pending_lang_menu: Option<(D2D_RECT_F, String, Vec<String>)> = None;
            struct PendingMoreMenu {
                anchor: D2D_RECT_F,
                items: Vec<PopupHit>,
                src_copied: bool,
                is_fav: bool,
                speaking: bool,
                speaking_source: bool,
                preview_active: bool,
            }
            let mut pending_more_menu: Option<PendingMoreMenu> = None;
            let mut pending_polish_menu: Option<D2D_RECT_F> = None;
            let mut place_and_redraw = false;
            let mut relayout_in_place = false;
            let mut ended_drag = false;
            let mut destroy_this_pinned = false;
            let mut forked_copy_result: Option<RichText> = None;
            let mut forked_copy_source: Option<RichText> = None;
            let mut update_border_color: Option<Option<u32>> = None;

            if let Ok(mut p) = rc.try_borrow_mut() {
                if p.drag_kind.take().is_some() {
                    p.pressed = None;
                    p.repaint();
                    ended_drag = true;
                } else {
                    let prev = p.pressed.take();
                    let hit = p.hit_test(x, y);
                    if prev.is_some() && prev == hit {
                        let is_forked = p.is_forked;
                        match hit.unwrap() {
                            PopupHit::Badge => {
                                if let Some(rect) = p.ocr_badge_rect {
                                    action = Some(PopupAction::TriggerDragOcr(rect));
                                } else {
                                    action = Some(PopupAction::TriggerTranslate);
                                }
                            }
                            PopupHit::TargetLang if !is_forked => {
                                if let Some(hb) =
                                    p.hits.iter().find(|h| h.id == PopupHit::TargetLang).copied()
                                {
                                    p.menu_open = true;
                                    p.hide_tooltip();
                                    pending_lang_menu = Some((
                                        hb.rect,
                                        p.target_code.clone(),
                                        p.recent_target_languages.clone(),
                                    ));
                                }
                            }
                            PopupHit::Pin => {
                                if is_forked {
                                    destroy_this_pinned = true;
                                } else {
                                    p.pinned = !p.pinned;
                                    if !p.pinned {
                                        let fg = GetForegroundWindow();
                                        if !fg.0.is_null() {
                                            p.source_hwnd = fg.0 as isize;
                                        }
                                    }
                                    update_border_color = Some(p.border_color());
                                    p.repaint();
                                }
                            }
                            PopupHit::Original => {
                                if !p.selection.text.is_empty() {
                                    p.show_original = !p.show_original;
                                    p.stream_measure_key = None;
                                    if p.show_original {
                                        let formatted = format_popup_rich(&p.selection);
                                        p.orig_box.set_rich_text(&formatted);
                                    }
                                    place_and_redraw = true;
                                }
                            }
                            PopupHit::Copy => {
                                if is_forked {
                                    let res = p.effective_result();
                                    if !res.text.is_empty() {
                                        forked_copy_result = Some(res);
                                    }
                                } else {
                                    action = Some(PopupAction::Copy);
                                }
                            }
                            PopupHit::CopySource => {
                                if is_forked {
                                    if !p.selection.text.is_empty() {
                                        forked_copy_source = Some(p.selection.clone());
                                    }
                                } else {
                                    action = Some(PopupAction::CopySource);
                                }
                            }
                            PopupHit::Close => {
                                if is_forked {
                                    destroy_this_pinned = true;
                                } else {
                                    action = Some(PopupAction::Close);
                                }
                            }
                            PopupHit::Cancel if !is_forked => action = Some(PopupAction::Cancel),
                            PopupHit::EditSource if !is_forked => {
                                action = Some(PopupAction::EditSource)
                            }
                            PopupHit::WordCard if !is_forked => {
                                action = Some(PopupAction::WordCard)
                            }
                            PopupHit::BackToTranslation if !is_forked => {
                                action = Some(PopupAction::BackToTranslation)
                            }
                            PopupHit::WordCardDeep if !is_forked => {
                                action = Some(PopupAction::WordCardDeep)
                            }
                            PopupHit::WordCardRefresh if !is_forked => {
                                action = Some(PopupAction::WordCardRefresh)
                            }
                            PopupHit::WordCardBack if !is_forked => {
                                action = Some(PopupAction::WordCardBack)
                            }
                            PopupHit::WordSpeakHead => {
                                let term = p
                                    .word_card_data
                                    .as_ref()
                                    .map(|d| d.headword.clone())
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or_else(|| p.selection.text.trim().to_string());
                                if !term.is_empty() {
                                    action = Some(PopupAction::SpeakText(term));
                                }
                            }
                            PopupHit::WordSpeakExample => {
                                if let Some(ex) = p
                                    .word_card_data
                                    .as_ref()
                                    .and_then(|d| d.examples.first())
                                    .map(|e| e.sentence.clone())
                                    .filter(|s| !s.trim().is_empty())
                                {
                                    action = Some(PopupAction::SpeakText(ex));
                                }
                            }
                            PopupHit::DrillChip(idx) if !is_forked => {
                                if let Some(chip) = p.word_card_drill_chips.get(idx as usize) {
                                    action = Some(PopupAction::WordCardDrill(chip.term.clone()));
                                }
                            }
                            PopupHit::Aligned if !is_forked => {
                                action = Some(PopupAction::AlignedReading)
                            }
                            PopupHit::Favourite if !is_forked => {
                                action = Some(PopupAction::ToggleFavourite)
                            }
                            PopupHit::Speech => {
                                if is_forked {
                                    let txt = p.speakable_text();
                                    if !txt.trim().is_empty() {
                                        action = Some(PopupAction::SpeakText(txt));
                                    }
                                } else {
                                    action = Some(PopupAction::ToggleSpeech);
                                }
                            }
                            PopupHit::SpeakSource => {
                                if is_forked {
                                    let txt = p.selection.text.trim().to_string();
                                    if !txt.is_empty() {
                                        action = Some(PopupAction::SpeakText(txt));
                                    }
                                } else {
                                    action = Some(PopupAction::ToggleSpeakSource);
                                }
                            }
                            PopupHit::Compare if !is_forked => {
                                action = Some(PopupAction::CompareReview)
                            }
                            PopupHit::Preview => {
                                if p.toggle_inline_preview() {
                                    relayout_in_place = true;
                                }
                            }
                            PopupHit::Polish if !is_forked => {
                                if let Some(hb) =
                                    p.hits.iter().find(|h| h.id == PopupHit::Polish).copied()
                                {
                                    p.menu_open = true;
                                    p.hide_tooltip();
                                    pending_polish_menu = Some(hb.rect);
                                }
                            }
                            PopupHit::MoreMenu if !is_forked && !p.overflow_chips.is_empty() => {
                                if let Some(hb) =
                                    p.hits.iter().find(|h| h.id == PopupHit::MoreMenu).copied()
                                {
                                    p.menu_open = true;
                                    p.hide_tooltip();
                                    pending_more_menu = Some(PendingMoreMenu {
                                        anchor: hb.rect,
                                        items: p.overflow_chips.clone(),
                                        src_copied: p.source_copied_feedback,
                                        is_fav: p.is_favourite,
                                        speaking: p.speaking,
                                        speaking_source: p.speaking_source,
                                        preview_active: p.preview.is_active(),
                                    });
                                }
                            }
                            _ => {}
                        }
                    } else {
                        p.repaint();
                    }
                }
            }

            if ended_drag {
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            if destroy_this_pinned {
                destroy_popup_window_cleanly(hwnd);
                return LRESULT(0);
            }
            if let Some(border) = update_border_color {
                set_window_border_color(hwnd, border);
            }
            if let Some(res) = forked_copy_result {
                if copy_formatted_text(hwnd, &res).is_ok() {
                    if let Ok(mut p) = rc.try_borrow_mut() {
                        p.copy_feedback = true;
                        p.repaint();
                    }
                    let _ = SetTimer(hwnd, TIMER_COPY_FEEDBACK, FORKED_COPY_FEEDBACK_MS, None);
                }
            }
            if let Some(sel) = forked_copy_source {
                if copy_formatted_text(hwnd, &sel).is_ok() {
                    if let Ok(mut p) = rc.try_borrow_mut() {
                        p.source_copied_feedback = true;
                        p.repaint();
                    }
                    let _ = SetTimer(hwnd, TIMER_SRC_COPY_FEEDBACK, FORKED_COPY_FEEDBACK_MS, None);
                }
            }
            if place_and_redraw {
                place_popup_window(&rc);
                sync_redraw_popup(hwnd);
            } else if relayout_in_place {
                relayout_popup_in_place(&rc, hwnd);
            }

            if let Some((anchor, cur_code, recent)) = pending_lang_menu {
                let picked = show_target_lang_menu(hwnd, anchor, &cur_code, &recent);
                if let Ok(mut p) = rc.try_borrow_mut() {
                    p.menu_open = false;
                    if let Some(ref code) = picked {
                        p.target_code = code.clone();
                    }
                    p.repaint();
                }
                if let Some(code) = picked {
                    action = Some(PopupAction::ChangeTarget(code));
                }
            }

            if let Some(menu) = pending_more_menu {
                let picked = show_overflow_menu(
                    hwnd,
                    menu.anchor,
                    &menu.items,
                    menu.src_copied,
                    menu.is_fav,
                    menu.speaking,
                    menu.speaking_source,
                    menu.preview_active,
                );
                let anchor = menu.anchor;
                if picked == Some(PopupHit::Polish) {
                    pending_polish_menu = Some(anchor);
                } else if picked == Some(PopupHit::Preview) {
                    let toggled = rc.try_borrow_mut().ok().is_some_and(|mut p| {
                        p.menu_open = false;
                        p.toggle_inline_preview()
                    });
                    if toggled {
                        relayout_popup_in_place(&rc, hwnd);
                    }
                } else {
                    if let Ok(mut p) = rc.try_borrow_mut() {
                        p.menu_open = false;
                        p.repaint();
                    }
                    if let Some(chosen) = picked {
                        action = overflow_hit_to_action(chosen);
                    }
                }
            }

            if let Some(anchor) = pending_polish_menu {
                let picked = show_polish_menu(hwnd, anchor);
                if let Ok(mut p) = rc.try_borrow_mut() {
                    p.menu_open = false;
                    p.repaint();
                }
                if let Some(code) = picked {
                    action = Some(PopupAction::Polish(code));
                }
            }

            if let Some(act) = action {
                dispatch_popup_action(&rc, act);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            let key = hwnd.0 as isize;
            let removed =
                POPUP_MAP.with(|m| m.try_borrow_mut().ok().and_then(|mut map| map.remove(&key)));
            let (tip_hwnd, pool_opt) = if let Some(rc) = removed {
                let mut tip = HWND::default();
                let mut pool = None;
                if let Ok(mut p) = rc.try_borrow_mut() {
                    p.stop_anim();
                    let _ = p.stop_fade_in();
                    p.stop_badge_hide_timer();
                    p.hide_tooltip();
                    let _ = KillTimer(hwnd, TIMER_COPY_FEEDBACK);
                    let _ = KillTimer(hwnd, TIMER_SRC_COPY_FEEDBACK);
                    p.preview.close();
                    p.surface.discard();
                    tip = p.tooltip_hwnd;
                    p.tooltip_hwnd = HWND::default();
                    pool = p.pinned_pool.upgrade();
                }
                (tip, pool)
            } else {
                (HWND::default(), None)
            };
            if let Some(pool) = pool_opt {
                if let Ok(mut v) = pool.try_borrow_mut() {
                    v.retain(|h| h.hwnd != hwnd);
                }
            }
            if !tip_hwnd.0.is_null() && IsWindow(tip_hwnd).as_bool() {
                let _ = DestroyWindow(tip_hwnd);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
