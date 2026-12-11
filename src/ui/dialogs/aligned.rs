//! Aligned Paragraph Reading Dialog (`段落对照`) with scrollbar thumb drag & DPI rescaling.

use super::host::{rect_contains, run_fluent_dialog, FluentDialogModel};
use crate::core::rich_text::RichText;
use crate::platform::theme::scale_px;
use crate::ui::d2d::{Canvas, HitBox};
use crate::ui::palette::Palette;
use crate::ui::richedit::RichEditBox;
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

struct AlignedModel {
    segments: Vec<(RichText, RichText)>,
    selected: usize,
    scroll_px: f32,
    max_scroll: f32,
    list_rect: D2D_RECT_F,
    list_track: Option<D2D_RECT_F>,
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
            AlignedDrag::List => {
                if let Some(tr) = self.list_track {
                    let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                    self.scroll_px = frac * self.max_scroll;
                    return true;
                }
            }
            AlignedDrag::Orig => {
                if let Some(tr) = self.orig_track {
                    let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                    self.orig_box.scroll_to_fraction(frac);
                    return true;
                }
            }
            AlignedDrag::Trans => {
                if let Some(tr) = self.tr_track {
                    let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                    self.tr_box.scroll_to_fraction(frac);
                    return true;
                }
            }
        }
        false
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
        self.list_rect = body;
        let row_h = 36.0 * sc;
        let total_h = (self.segments.len() as f32) * row_h;
        let vis_h = (body.bottom - body.top).max(1.0);
        let max_scroll = (total_h - vis_h).max(0.0);
        self.max_scroll = max_scroll;
        self.scroll_px = self.scroll_px.clamp(0.0, max_scroll);

        c.push_clip(body);
        for (i, (src, _)) in self.segments.iter().enumerate() {
            let ry = body.top + (i as f32) * row_h - self.scroll_px;
            if ry >= body.bottom {
                break;
            }
            if ry + row_h <= body.top {
                continue;
            }
            let r = D2D_RECT_F {
                left: body.left,
                top: ry + 2.0 * sc,
                right: body.right,
                bottom: ry + row_h - 2.0 * sc,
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
            let hit_r = D2D_RECT_F {
                left: r.left,
                top: r.top.max(body.top),
                right: r.right,
                bottom: r.bottom.min(body.bottom),
            };
            if hit_r.bottom > hit_r.top + 2.0 {
                hits.push(HitBox { id, rect: hit_r, enabled: true });
            }
        }
        c.pop_clip();

        if max_scroll > 1.0 {
            let tr = D2D_RECT_F {
                left: left_card.right - 12.0 * sc,
                top: body.top,
                right: left_card.right - 3.0 * sc,
                bottom: body.bottom,
            };
            self.list_track = Some(tr);
            c.draw_fluent_scrollbar(
                tr,
                self.scroll_px / max_scroll,
                (vis_h / total_h).clamp(0.14, 0.92),
                false,
                matches!(self.active_drag, Some(AlignedDrag::List)),
                sc,
                &pal,
            );
        } else {
            self.list_track = None;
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

    fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        for (which, track) in [
            (AlignedDrag::List, self.list_track),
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
            segments: segs,
            selected: 0,
            scroll_px: 0.0,
            max_scroll: 0.0,
            list_rect: D2D_RECT_F::default(),
            list_track: None,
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
