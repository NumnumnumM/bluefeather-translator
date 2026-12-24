//! Aligned Paragraph Reading Dialog (`段落对照`) with scrollbar thumb drag & DPI rescaling.

use super::host::{rect_contains, run_fluent_dialog, FluentDialogModel};
use crate::core::rich_text::RichText;
use crate::platform::theme::scale_px;
use crate::ui::d2d::{Canvas, HitBox};
use crate::ui::palette::Palette;
use crate::ui::richedit::RichEditBox;
use crate::ui::scroll_list::{ScrollListState, ScrollbarMetrics};
use crate::ui::win32_util::drag_richedit_scroll;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

#[derive(Clone, Copy)]
enum AlignedDrag {
    List,
    Orig,
    Trans,
}

const ALIGNED_ROW_H_LOGICAL: f32 = 36.0;

struct AlignedModel {
    segments: Vec<(RichText, RichText)>,
    selected: usize,
    list: ScrollListState,
    list_scrollbar: Option<ScrollbarMetrics>,
    orig_track: Option<D2D_RECT_F>,
    tr_track: Option<D2D_RECT_F>,
    active_drag: Option<AlignedDrag>,
    orig_box: RichEditBox,
    tr_box: RichEditBox,
}

impl AlignedModel {
    fn layout_children(&self, hwnd: HWND, dpi: u32) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        let pad = px(22);
        let rx = pad + px(240) + px(16);
        let rw = (cw - rx - pad - px(36)).max(160);
        let half_h = ((ch - pad * 2 - px(16)) / 2).max(px(120));
        self.orig_box
            .set_bounds(rx + px(18), pad + px(52), rw, (half_h - px(66)).max(48));
        self.tr_box.set_bounds(
            rx + px(18),
            pad + half_h + px(16) + px(52),
            rw,
            (ch - (pad + half_h + px(16)) - pad - px(66)).max(48),
        );
    }

    fn apply_drag(&mut self, which: AlignedDrag, y: f32) -> bool {
        match which {
            AlignedDrag::List => self
                .list_scrollbar
                .is_some_and(|sb| self.list.drag_scrollbar_direct(sb.track, y)),
            AlignedDrag::Orig => drag_richedit_scroll(self.orig_track, y, &self.orig_box),
            AlignedDrag::Trans => drag_richedit_scroll(self.tr_track, y, &self.tr_box),
        }
    }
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
        let pad = 22.0 * sc;
        let gap = 16.0 * sc;
        let list_w = 240.0 * sc;
        let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
        let hairline_alpha = if pal.dark { 0.075 } else { 0.065 };

        let left_card = D2D_RECT_F {
            left: pad,
            top: pad,
            right: pad + list_w,
            bottom: h - pad,
        };
        c.draw_card(left_card, 12.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            &format!("段落目录（共 {} 段）", self.segments.len()),
            D2D_RECT_F {
                left: left_card.left + 16.0 * sc,
                top: left_card.top + 10.0 * sc,
                right: left_card.right - 16.0 * sc,
                bottom: left_card.top + 34.0 * sc,
            },
            12.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_line(
            left_card.left + 14.0 * sc,
            left_card.top + 40.0 * sc,
            left_card.right - 14.0 * sc,
            left_card.top + 40.0 * sc,
            hairline_rgb,
            hairline_alpha,
            1.0,
        );

        let body = D2D_RECT_F {
            left: left_card.left + 8.0 * sc,
            top: left_card.top + 48.0 * sc,
            right: left_card.right - 16.0 * sc,
            bottom: left_card.bottom - 8.0 * sc,
        };
        self.list
            .set_fixed_rows(self.segments.len(), ALIGNED_ROW_H_LOGICAL * sc);
        self.list.set_viewport(body);

        c.push_clip(body);
        for i in self.list.visible_range() {
            let (src, _) = &self.segments[i];
            let Some(r) = self.list.row_rect(i, 2.0 * sc) else {
                continue;
            };
            let id = 100 + i as u32;
            let is_sel = i == self.selected;
            if is_sel {
                c.fill_round_rect(r, 8.0 * sc, pal.accent_soft, 1.0);
                c.stroke_round_rect(r, 8.0 * sc, pal.border_accent, 0.85, 1.0);
            } else if hover == Some(id) {
                c.fill_round_rect(r, 8.0 * sc, pal.hover, 1.0);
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
                    left: r.left + 12.0 * sc,
                    top: r.top,
                    right: r.right - 10.0 * sc,
                    bottom: r.bottom,
                },
                12.0 * sc,
                if is_sel { 1 } else { 0 },
                0,
                if is_sel { pal.accent_text } else { pal.ink },
                false,
            );
            if let Some(hit_r) = self.list.row_hit_rect(i, 2.0 * sc) {
                hits.push(HitBox { id, rect: hit_r, enabled: true });
            }
        }
        c.pop_clip();

        let tr = D2D_RECT_F {
            left: left_card.right - 12.0 * sc,
            top: body.top,
            right: left_card.right - 3.0 * sc,
            bottom: body.bottom,
        };
        self.list_scrollbar = self.list.scrollbar_metrics(tr, tr, sc);
        if let Some(sb) = self.list_scrollbar {
            c.draw_fluent_scrollbar(
                sb.track,
                sb.ratio_top,
                sb.ratio_size,
                false,
                matches!(self.active_drag, Some(AlignedDrag::List)),
                sc,
                &pal,
            );
        }

        let rx = left_card.right + gap;
        let half_h = ((h - pad * 2.0 - gap) * 0.5).max(120.0 * sc);
        let top_card = D2D_RECT_F {
            left: rx,
            top: pad,
            right: w - pad,
            bottom: pad + half_h,
        };
        let bot_card = D2D_RECT_F {
            left: rx,
            top: top_card.bottom + gap,
            right: w - pad,
            bottom: h - pad,
        };
        c.draw_card(top_card, 12.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            "原文",
            D2D_RECT_F {
                left: top_card.left + 18.0 * sc,
                top: top_card.top + 10.0 * sc,
                right: top_card.right - 18.0 * sc,
                bottom: top_card.top + 34.0 * sc,
            },
            12.5 * sc,
            1,
            0,
            pal.muted,
            false,
        );
        c.draw_line(
            top_card.left + 16.0 * sc,
            top_card.top + 40.0 * sc,
            top_card.right - 16.0 * sc,
            top_card.top + 40.0 * sc,
            hairline_rgb,
            hairline_alpha,
            1.0,
        );
        if let Some(ss) = self.orig_box.scroll_state() {
            let tr = D2D_RECT_F {
                left: top_card.right - 11.0 * sc,
                top: top_card.top + 48.0 * sc,
                right: top_card.right - 3.0 * sc,
                bottom: top_card.bottom - 12.0 * sc,
            };
            self.orig_track = Some(tr);
            c.draw_fluent_scrollbar(
                tr,
                ss.ratio_top,
                ss.ratio_size,
                false,
                matches!(self.active_drag, Some(AlignedDrag::Orig)),
                sc,
                &pal,
            );
        } else {
            self.orig_track = None;
        }

        c.draw_card(bot_card, 12.0 * sc, pal.card_result, pal.border, pal.dark);
        c.draw_text(
            "译文",
            D2D_RECT_F {
                left: bot_card.left + 18.0 * sc,
                top: bot_card.top + 10.0 * sc,
                right: bot_card.right - 18.0 * sc,
                bottom: bot_card.top + 34.0 * sc,
            },
            12.5 * sc,
            1,
            0,
            pal.accent_text,
            false,
        );
        c.draw_line(
            bot_card.left + 16.0 * sc,
            bot_card.top + 40.0 * sc,
            bot_card.right - 16.0 * sc,
            bot_card.top + 40.0 * sc,
            hairline_rgb,
            hairline_alpha,
            1.0,
        );
        if let Some(ss) = self.tr_box.scroll_state() {
            let tr = D2D_RECT_F {
                left: bot_card.right - 11.0 * sc,
                top: bot_card.top + 48.0 * sc,
                right: bot_card.right - 3.0 * sc,
                bottom: bot_card.bottom - 12.0 * sc,
            };
            self.tr_track = Some(tr);
            c.draw_fluent_scrollbar(
                tr,
                ss.ratio_top,
                ss.ratio_size,
                false,
                matches!(self.active_drag, Some(AlignedDrag::Trans)),
                sc,
                &pal,
            );
        } else {
            self.tr_track = None;
        }
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, y: f32) -> bool {
        if id >= 100 {
            let idx = self.list.hit_test(y).unwrap_or((id - 100) as usize);
            if idx < self.segments.len() {
                self.selected = idx;
                self.orig_box.set_rich_text(&self.segments[idx].0);
                self.tr_box.set_rich_text(&self.segments[idx].1);
            }
        }
        false
    }

    fn on_wheel(&mut self, delta: i32, x: f32, y: f32) -> bool {
        if self.list.contains_wheel_point(x, y, 16.0) {
            let _ = self.list.scroll_wheel_px(delta, 0.45);
            return true;
        }
        false
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        for (which, track) in [
            (AlignedDrag::List, self.list_scrollbar.map(|sb| sb.hit_rect)),
            (AlignedDrag::Orig, self.orig_track),
            (AlignedDrag::Trans, self.tr_track),
        ] {
            if let Some(tr) = track {
                if rect_contains(tr, x, y) {
                    self.active_drag = Some(which);
                    let _ = self.apply_drag(which, y);
                    return true;
                }
            }
        }
        false
    }

    fn on_drag(&mut self, _x: f32, y: f32) -> bool {
        if let Some(which) = self.active_drag {
            return self.apply_drag(which, y);
        }
        false
    }

    fn on_drag_end(&mut self) {
        self.active_drag = None;
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, _font: HFONT) {
        self.layout_children(hwnd, dpi);
    }
}

pub fn open_aligned_reading(owner: HWND, segments: &[(RichText, RichText)], palette: Palette) {
    if segments.is_empty() {
        return;
    }
    let segs = segments.to_vec();
    let title = format!("段落对照 · 共 {} 段", segs.len());

    run_fluent_dialog(owner, &title, 880, 588, palette, move |hwnd, dpi, _font| {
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

        orig_box.set_rich_text(&segs[0].0);
        tr_box.set_rich_text(&segs[0].1);

        let model = AlignedModel {
            list: ScrollListState::with_fixed_rows(segs.len(), ALIGNED_ROW_H_LOGICAL),
            segments: segs,
            selected: 0,
            list_scrollbar: None,
            orig_track: None,
            tr_track: None,
            active_drag: None,
            orig_box,
            tr_box,
        };
        model.layout_children(hwnd, dpi);
        Box::new(model)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_dialog_virtualized_list_handles_large_documents() {
        let count = 1_500usize;
        let mut list = ScrollListState::with_fixed_rows(count, ALIGNED_ROW_H_LOGICAL);
        let body = D2D_RECT_F {
            left: 30.0,
            top: 70.0,
            right: 246.0,
            bottom: 558.0,
        };
        list.set_viewport(body);
        assert!(list.has_scrollbar());
        let vis0 = list.visible_range();
        assert!(vis0.len() <= 15, "expected <= 15 visible rows, got {}", vis0.len());

        // Jump to segment 1,200 and verify O(1) visible range & hit test
        assert!(list.scroll_centered_on(1_200));
        let vis = list.visible_range();
        assert!(vis.contains(&1_200));
        assert!(vis.len() <= 15);
        let r = list.row_rect(1_200, 2.0).expect("segment 1200 rect");
        assert_eq!(list.hit_test((r.top + r.bottom) * 0.5), Some(1_200));
    }
}
