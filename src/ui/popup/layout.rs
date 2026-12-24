//! SelectionPopup auto-sizing, cascade placement, spring target updates,
//! and in-place child layout (RichEdit + inline WebView2 preview pane).

use super::footer::popup_footer_height_logical;
use super::{
    clear_pending_dpi_discard, sync_redraw_popup, take_pending_dpi_discard, PopupInner, PopupMode,
    StreamMeasureKey, MAX_PINNED_POPUPS, POPUP_CARD_BASE_W, POPUP_CARD_MIN_W,
};
use crate::platform::theme::{decorate_window, set_window_border_color};
use crate::ui::win32_util::{PlacingGuard, SpringRect};
use std::cell::RefCell;
use std::rc::Rc;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::Controls::EM_GETLINECOUNT;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowRect, IsWindow, IsWindowVisible, SendMessageW, SetWindowPos,
    HWND_TOPMOST, SWP_NOACTIVATE, SWP_SHOWWINDOW,
};

/// Shift `candidate` in diagonal cascade steps (`step_px`) when its top-left corner sits
/// within `threshold_px` of any existing pinned card, clamping cleanly inside `work`.
pub fn cascade_avoid_overlap(
    candidate: RECT,
    existing: &[RECT],
    work: RECT,
    step_px: i32,
    threshold_px: i32,
) -> RECT {
    if existing.is_empty() {
        return candidate;
    }
    let w = (candidate.right - candidate.left).max(1);
    let h = (candidate.bottom - candidate.top).max(1);
    let step = step_px.max(8);
    let thresh = threshold_px.max(4);
    let margin = 10;
    let min_x = work.left + margin;
    let max_x = (work.right - margin - w).max(min_x);
    let min_y = work.top + margin;
    let max_y = (work.bottom - margin - h).max(min_y);

    let mut cur = candidate;
    for _ in 0..=MAX_PINNED_POPUPS {
        let overlaps = existing
            .iter()
            .any(|r| (cur.left - r.left).abs() < thresh && (cur.top - r.top).abs() < thresh);
        if !overlaps {
            return cur;
        }
        let mut nx = cur.left + step;
        let mut ny = cur.top + step;
        if nx > max_x {
            nx = min_x + ((nx - min_x) % (step * 3).max(1));
        }
        if ny > max_y {
            ny = min_y + ((ny - min_y) % (step * 3).max(1));
        }
        nx = nx.clamp(min_x, max_x);
        ny = ny.clamp(min_y, max_y);
        cur = RECT {
            left: nx,
            top: ny,
            right: nx + w,
            bottom: ny + h,
        };
    }
    cur
}

/// Swap inline child view (e.g. KaTeX Preview <-> Markdown Source) in place without
/// moving or resizing the popup window.
pub(super) fn relayout_popup_in_place(inst: &Rc<RefCell<PopupInner>>, hwnd: HWND) {
    if let Ok(mut p) = inst.try_borrow_mut() {
        p.layout_children_current();
        p.repaint();
    }
    sync_redraw_popup(hwnd);
}

pub(super) fn place_popup_window(inst: &Rc<RefCell<PopupInner>>) {
    // Collect visible pinned card rects before borrowing `inst` mutably so auto-placed
    // new cards cascade cleanly instead of burying an existing pinned card.
    let pinned_rects: Vec<RECT> = {
        let pool_opt = inst.try_borrow().ok().and_then(|p| {
            if !p.is_forked && p.mode == PopupMode::Card && p.manual_bounds.is_none() {
                p.pinned_pool.upgrade().map(|pool| (p.hwnd, pool))
            } else {
                None
            }
        });
        if let Some((self_hwnd, pool)) = pool_opt {
            let handles: Vec<HWND> = pool
                .try_borrow()
                .ok()
                .map(|v| v.iter().map(|h| h.hwnd).collect())
                .unwrap_or_default();
            let mut rects = Vec::with_capacity(handles.len());
            for h in handles {
                if h != self_hwnd
                    && unsafe { IsWindow(h).as_bool() && IsWindowVisible(h).as_bool() }
                {
                    let mut rc = RECT::default();
                    if unsafe { GetWindowRect(h, &mut rc) }.is_ok() {
                        rects.push(rc);
                    }
                }
            }
            rects
        } else {
            Vec::new()
        }
    };

    let plan = {
        let Ok(mut p) = inst.try_borrow_mut() else {
            return;
        };
        let work = p.monitor.work;
        let gap = p.px(10);
        let bounds = match p.mode {
            PopupMode::Hidden => return,
            PopupMode::Badge => {
                let sz = p.px(p.display.button_px());
                let mut x = p.anchor.x + p.px(12);
                let mut y = p.anchor.y + p.px(14);
                x = x.clamp(work.left + gap, (work.right - sz - gap).max(work.left));
                if y + sz + gap > work.bottom {
                    y = p.anchor.y - sz - gap;
                }
                y = y.clamp(work.top + gap, (work.bottom - sz - gap).max(work.top));
                let b = RECT {
                    left: x,
                    top: y,
                    right: x + sz,
                    bottom: y + sz,
                };
                p.last_applied_bounds = Some(b);
                b
            }
            PopupMode::Card => {
                let mut b = p.compute_card_bounds();
                if p.manual_bounds.is_none() && !pinned_rects.is_empty() {
                    let step = p.px(28);
                    let thresh = p.px(20);
                    b = cascade_avoid_overlap(b, &pinned_rects, work, step, thresh);
                }
                p.anim_spring = Some(SpringRect::from_rect(b));
                p.target_bounds = Some(b);
                p.last_applied_bounds = Some(b);
                p.bounds_gliding = false;
                b
            }
        };
        let border = p.border_color();
        (p.hwnd, bounds, p.palette.dark, border)
    };

    let (hwnd, bounds, is_dark, border) = plan;
    let w = (bounds.right - bounds.left).max(1);
    let h = (bounds.bottom - bounds.top).max(1);
    decorate_window(hwnd, is_dark, None, None, false, false);
    if let Some(rgb) = border {
        set_window_border_color(hwnd, Some(rgb));
    } else {
        set_window_border_color(hwnd, None);
    }
    clear_pending_dpi_discard(hwnd);
    {
        let _placing = PlacingGuard::enter(hwnd);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                bounds.left,
                bounds.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
    if take_pending_dpi_discard(hwnd) {
        if let Ok(mut p) = inst.try_borrow_mut() {
            p.surface.discard();
        }
        decorate_window(hwnd, is_dark, None, None, false, false);
        set_window_border_color(hwnd, border);
    }
    if let Ok(mut p) = inst.try_borrow_mut() {
        p.surface.resize(w as u32, h as u32);
        p.layout_children_opts(w, h, true);
        if p.mode == PopupMode::Card && p.manual_bounds.is_none() {
            if p.result_box.scroll_state().is_none() {
                p.result_box.scroll_to_top();
            }
            if p.show_original && p.orig_box.scroll_state().is_none() {
                p.orig_box.scroll_to_top();
            }
        }
    }
}

impl PopupInner {
    pub(super) fn estimate_text_height(
        &self,
        text: &str,
        width_px: i32,
        font_pt: i32,
        spacing: i32,
    ) -> i32 {
        let chars_per_line =
            ((width_px as f32) / (font_pt as f32 * (self.dpi as f32 / 96.0) * 1.15)).max(12.0);
        let mut lines = 0i32;
        for raw in text.split('\n') {
            let mut units = 0.0f32;
            for ch in raw.chars() {
                units += if ch.is_ascii() { 0.58 } else { 1.05 };
            }
            lines += ((units / chars_per_line).ceil() as i32).max(1);
        }
        let line_h = ((font_pt as f32 * 1.65) + (spacing as f32 * 0.7)) * (self.dpi as f32 / 96.0);
        ((lines.max(1) as f32) * line_h).ceil() as i32 + self.px(12)
    }

    pub(super) fn card_chrome_base_px(&self) -> i32 {
        let head_h = self.px(42);
        let banner_h = self.word_banner_height_px();
        let drill_h = self.drill_strip_height_px();
        let foot_h = self.px(popup_footer_height_logical(
            self.running,
            !self.result.text.is_empty(),
            !self.status.is_empty(),
        ));
        head_h + banner_h + self.px(22) + drill_h + foot_h
    }

    pub(super) fn compute_card_bounds(&mut self) -> RECT {
        self.compute_card_bounds_with_min_w(0)
    }

    /// Compute auto-sized card bounds, starting the width expansion search at
    /// `min_w_hint.max(base_w)` to avoid redundant narrower `measure_content_height()`
    /// reflow probes during monotonic streaming growth.
    pub(super) fn compute_card_bounds_with_min_w(&mut self, min_w_hint: i32) -> RECT {
        if let Some(mb) = self.manual_bounds {
            return mb;
        }
        let work = self.monitor.work;
        let gap = self.px(10);
        let preview_active = self.preview.is_active();
        let has_display_math_or_table = preview_active
            && (self.doc_features.has_table()
                || (self.doc_features.has_complex_formula() && {
                    let raw = self.raw_preview_str();
                    raw.contains("$$") || raw.contains("\\[") || raw.contains("\\begin{")
                }));
        let base_w_log = if has_display_math_or_table {
            580
        } else if preview_active {
            512
        } else if self.is_word_card {
            476
        } else if self.is_screenshot {
            464
        } else {
            POPUP_CARD_BASE_W
        };
        let max_w = (work.right - work.left - self.px(32)).max(self.px(POPUP_CARD_MIN_W));
        let max_popup_h = (work.bottom - work.top - gap * 2).max(self.px(180));
        let chrome_base = self.card_chrome_base_px();
        let body_spacing = self.display.spacing;

        let measure_body = |this: &Self, width_px: i32| -> i32 {
            if this.preview_should_display() {
                if let Some(css_h) = this.preview.css_height() {
                    let phys_h = (css_h * (this.dpi as f32 / 96.0)).ceil() as i32 + this.px(8);
                    return phys_h.max(this.px(44));
                }
            }
            let inner_w = (width_px - this.px(36)).max(this.px(120));
            this.result_box
                .measure_content_height(inner_w)
                .unwrap_or_else(|| {
                    let display_txt = if this.result.text.is_empty() {
                        this.status.as_str()
                    } else {
                        this.result.text.as_str()
                    };
                    this.estimate_text_height(
                        display_txt,
                        inner_w,
                        this.display.font_size,
                        body_spacing,
                    )
                })
        };

        let base_w = self.px(base_w_log).min(max_w);
        let mut w = base_w.max(min_w_hint).min(max_w);
        let mut raw_body_h = measure_body(self, w);

        // Gently widen for long passages / expanded deep word cards so full content
        // stays comfortable to read and fits cleanly inside the monitor work area.
        let wide_1 = self.px(548).min(max_w);
        if wide_1 > w && raw_body_h + chrome_base > (max_popup_h * 58 / 100) {
            w = wide_1;
            raw_body_h = measure_body(self, w);
        }
        let wide_2 = self.px(628).min(max_w);
        if wide_2 > w && raw_body_h + chrome_base > (max_popup_h * 82 / 100) {
            w = wide_2;
            raw_body_h = measure_body(self, w);
        }

        let inner_w = (w - self.px(36)).max(self.px(120));
        let orig_h = if self.show_original && !self.selection.text.is_empty() {
            let max_orig_box = (max_popup_h / 3).clamp(self.px(80), self.px(240));
            let measured_orig = self
                .orig_box
                .measure_content_height(inner_w - self.px(16))
                .unwrap_or_else(|| {
                    self.estimate_text_height(
                        &self.selection.text,
                        inner_w - self.px(20),
                        (self.display.font_size - 1).max(9),
                        3,
                    )
                })
                .clamp(self.px(36), max_orig_box);
            self.auto_orig_box_h = measured_orig;
            measured_orig + self.px(36)
        } else {
            self.auto_orig_box_h = 0;
            0
        };

        let max_body = (max_popup_h - chrome_base - orig_h).max(self.px(64));
        let body_h = raw_body_h.clamp(self.px(44), max_body);
        let h = (chrome_base + body_h + orig_h).min(max_popup_h);
        let mut x = self.anchor.x + self.px(14);
        let mut y = self.anchor.y + self.px(16);
        x = x.clamp(work.left + gap, (work.right - w - gap).max(work.left));
        if y + h + gap > work.bottom {
            y = self.anchor.y - h - gap;
        }
        y = y.clamp(work.top + gap, (work.bottom - h - gap).max(work.top));
        RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        }
    }

    pub(super) fn max_popup_height_px(&self) -> i32 {
        let work = self.monitor.work;
        let gap = self.px(10);
        (work.bottom - work.top - gap * 2).max(self.px(180))
    }

    pub(super) fn auto_fit_without_scroll(&self) -> bool {
        if self.mode != PopupMode::Card || self.manual_bounds.is_some() {
            return false;
        }
        let max_h = self.max_popup_height_px();
        match self.target_bounds {
            Some(tgt) => (tgt.bottom - tgt.top) < max_h - self.px(4),
            None => true,
        }
    }

    pub(super) fn update_stream_target_bounds(&mut self) {
        if self.mode != PopupMode::Card || self.manual_bounds.is_some() {
            return;
        }
        let work = self.monitor.work;
        let gap = self.px(10);
        let max_w = (work.right - work.left - self.px(32)).max(self.px(POPUP_CARD_MIN_W));
        let max_popup_h = self.max_popup_height_px();
        let prev_ref = self
            .target_bounds
            .or_else(|| self.anim_spring.map(|s| s.current_rect()));
        let (prev_w, prev_h) = prev_ref
            .map(|r| (r.right - r.left, r.bottom - r.top))
            .unwrap_or((0, 0));

        let preview_showing = self.preview_should_display();
        if !preview_showing && !self.show_original && self.target_bounds.is_some() {
            // Once already widened to max streaming width & full work height, monotonic
            // expansion cannot grow any further.
            let wide_2 = self.px(628).min(max_w);
            if prev_w >= wide_2 && prev_h >= max_popup_h {
                return;
            }
            // Fast-path: when RichEdit is already laid out at `prev_w` and its wrapped line
            // count, chrome height, and span count are unchanged, skip `EM_REQUESTRESIZE`.
            if !self.is_word_card {
                let expected_inner_w = (prev_w - self.px(36)).max(self.px(120));
                if self.result_box_client_width() == expected_inner_w {
                    let line_count = self.result_box_line_count();
                    let key = StreamMeasureKey {
                        line_count,
                        inner_w: expected_inner_w,
                        chrome_base: self.card_chrome_base_px(),
                        span_count: self.result.spans.len(),
                    };
                    if line_count > 0 && self.stream_measure_key == Some(key) {
                        return;
                    }
                }
            }
        }

        let mut next = self.compute_card_bounds_with_min_w(prev_w);
        // Prevent downward height twitching mid-stream; card expands smoothly as text flows.
        if prev_ref.is_some() {
            let next_w = (next.right - next.left).max(prev_w);
            let next_h = (next.bottom - next.top).max(prev_h);
            let mut x = next
                .left
                .clamp(work.left + gap, (work.right - next_w - gap).max(work.left));
            let mut y = next.top;
            if y + next_h + gap > work.bottom {
                y = (work.bottom - next_h - gap).max(work.top + gap);
            }
            x = x.clamp(work.left + gap, (work.right - next_w - gap).max(work.left));
            next = RECT {
                left: x,
                top: y,
                right: x + next_w,
                bottom: y + next_h,
            };
        }

        if !preview_showing && !self.show_original && !self.is_word_card {
            let next_w = next.right - next.left;
            let expected_inner_w = (next_w - self.px(36)).max(self.px(120));
            if self.result_box_client_width() == expected_inner_w {
                let line_count = self.result_box_line_count();
                self.stream_measure_key = Some(StreamMeasureKey {
                    line_count,
                    inner_w: expected_inner_w,
                    chrome_base: self.card_chrome_base_px(),
                    span_count: self.result.spans.len(),
                });
            } else {
                self.stream_measure_key = None;
            }
        } else {
            self.stream_measure_key = None;
        }

        if self.anim_spring.is_none() {
            let mut rc = RECT::default();
            let seed = if unsafe { GetWindowRect(self.hwnd, &mut rc) }.is_ok()
                && rc.right > rc.left
                && rc.bottom > rc.top
            {
                rc
            } else {
                next
            };
            self.anim_spring = Some(SpringRect::from_rect(seed));
            self.last_applied_bounds = Some(seed);
        }
        self.target_bounds = Some(next);
    }

    fn result_box_client_width(&self) -> i32 {
        let mut rc = RECT::default();
        if unsafe { GetClientRect(self.result_box.hwnd, &mut rc) }.is_ok() {
            rc.right - rc.left
        } else {
            0
        }
    }

    fn result_box_line_count(&self) -> i32 {
        unsafe { SendMessageW(self.result_box.hwnd, EM_GETLINECOUNT, WPARAM(0), LPARAM(0)).0 as i32 }
    }

    pub(super) fn layout_children_current(&mut self) {
        let mut rc = RECT::default();
        if unsafe { GetClientRect(self.hwnd, &mut rc) }.is_ok()
            && rc.right > rc.left
            && rc.bottom > rc.top
        {
            self.layout_children_opts(rc.right - rc.left, rc.bottom - rc.top, true);
        }
    }

    pub(super) fn layout_children(&mut self, w: i32, h: i32) {
        self.layout_children_opts(w, h, false);
    }

    pub(super) fn layout_children_opts(&mut self, w: i32, h: i32, silent_redraw: bool) {
        if self.mode != PopupMode::Card {
            self.result_box.set_visible(false);
            self.orig_box.set_visible(false);
            self.preview.set_visible(false);
            return;
        }
        let head_h = self.px(42);
        let banner_h = self.word_banner_height_px();
        let drill_h = self.drill_strip_height_px();
        let foot_h = self.px(popup_footer_height_logical(
            self.running,
            !self.result.text.is_empty(),
            !self.status.is_empty(),
        ));
        let pad_x = self.px(18);
        let top = head_h + banner_h + self.px(12);
        let bottom = (h - foot_h - drill_h - self.px(10)).max(top + self.px(24));
        let show_wv = self.preview_should_display();

        let (res_rect, orig_rect) = if self.show_original && !self.selection.text.is_empty() {
            let avail = (bottom - top).max(self.px(48));
            let orig_box_h = if self.auto_orig_box_h > 0 && self.manual_bounds.is_none() {
                self.auto_orig_box_h
                    .min((avail - self.px(56)).max(self.px(36)))
            } else {
                (avail / 3).clamp(self.px(44), self.px(220))
            };
            let res_bottom = (bottom - orig_box_h - self.px(36)).max(top + self.px(24));
            let orig_top = res_bottom + self.px(30);
            (
                RECT {
                    left: pad_x,
                    top,
                    right: w - pad_x,
                    bottom: res_bottom,
                },
                Some(RECT {
                    left: pad_x + self.px(8),
                    top: orig_top,
                    right: w - pad_x - self.px(8),
                    bottom: (bottom - self.px(6)).max(orig_top + self.px(20)),
                }),
            )
        } else {
            (
                RECT {
                    left: pad_x,
                    top,
                    right: w - pad_x,
                    bottom,
                },
                None,
            )
        };

        let _ = self
            .result_box
            .reposition_noactivate_opts(res_rect, silent_redraw);
        self.preview.set_bounds_and_visible(res_rect, show_wv);
        self.result_box.set_visible(!show_wv);

        if let Some(orig_r) = orig_rect {
            let _ = self
                .orig_box
                .reposition_noactivate_opts(orig_r, silent_redraw);
            self.orig_box.set_visible(true);
        } else {
            self.orig_box.set_visible(false);
        }
    }
}
