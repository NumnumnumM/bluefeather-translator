//! Compact, searchable, scrollable Fluent Direct2D Cloud Model Picker Dialog (`选择云端模型`).

use super::host::{
    create_fluent_edit, draw_input_shell, get_win_text, rect_contains, run_fluent_dialog,
    set_win_text, FluentDialogModel,
};
use crate::platform::theme::scale_px;
use crate::ui::d2d::{BtnStyle, Canvas, HitBox, IconKind};
use crate::ui::palette::Palette;
use crate::ui::win32_util::drag_scroll_px_with_offset;
use std::cell::RefCell;
use std::rc::Rc;
use windows::core::HSTRING;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, VK_DOWN, VK_ESCAPE, VK_NEXT, VK_PRIOR, VK_RETURN, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, MoveWindow, SendMessageW, EN_CHANGE, WM_SETFONT,
};

const DIALOG_W: i32 = 500;
const DIALOG_H: i32 = 486;
const ROW_H_LOGICAL: f32 = 36.0;

const EDIT_SEARCH_ID: u16 = 41;
const ID_OK: u32 = 1;
const ID_CANCEL: u32 = 2;
const ID_CLEAR_QUERY: u32 = 3;
const ID_SCROLLBAR: u32 = 4;
const ID_ROW_BASE: u32 = 1000;

/// Filter model indices using case-insensitive substring matching.
fn filter_model_indices(models: &[String], query: &str) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return (0..models.len()).collect();
    }
    models
        .iter()
        .enumerate()
        .filter(|(_, m)| m.to_lowercase().contains(&q))
        .map(|(i, _)| i)
        .collect()
}

/// Compute initial selected index inside `filtered` matching `current_model` (or `0` if non-empty).
fn initial_selection(models: &[String], filtered: &[usize], current_model: &str) -> Option<usize> {
    if filtered.is_empty() {
        return None;
    }
    let cur = current_model.trim();
    if !cur.is_empty() {
        if let Some(pos) = filtered.iter().position(|&idx| models[idx].trim() == cur) {
            return Some(pos);
        }
    }
    Some(0)
}

/// Adjust `scroll_px` minimally so row `selected` is fully visible inside `vis_h`.
fn scroll_to_keep_visible(
    scroll_px: f32,
    selected: usize,
    row_h: f32,
    vis_h: f32,
    max_scroll: f32,
) -> f32 {
    let row_top = (selected as f32) * row_h;
    let row_bot = row_top + row_h;
    let mut next = scroll_px;
    if row_top < next {
        next = row_top;
    } else if row_bot > next + vis_h {
        next = (row_bot - vis_h).max(0.0);
    }
    next.clamp(0.0, max_scroll.max(0.0))
}

/// Center row `selected` inside `vis_h` on initial dialog open.
fn scroll_centered_on(selected: usize, row_h: f32, vis_h: f32, max_scroll: f32) -> f32 {
    let target = (selected as f32) * row_h - (vis_h - row_h).max(0.0) * 0.5;
    target.clamp(0.0, max_scroll.max(0.0))
}

/// Compute updated scroll offset for one `WM_MOUSEWHEEL` event (3 rows per 120-unit notch).
fn wheel_step_scroll(scroll_px: f32, delta: i32, row_h: f32, max_scroll: f32) -> f32 {
    let notches = (delta as f32) / 120.0;
    let step = row_h.max(1.0) * 3.0;
    (scroll_px - notches * step).clamp(0.0, max_scroll.max(0.0))
}

/// Compute thumb geometry `(thumb_top, thumb_h, travel)` matching `Canvas::draw_fluent_scrollbar`.
fn scrollbar_thumb_metrics(
    track: D2D_RECT_F,
    scroll_px: f32,
    max_scroll: f32,
    vis_h: f32,
    total_h: f32,
    sc: f32,
) -> (f32, f32, f32) {
    let track_h = (track.bottom - track.top).max(1.0);
    let ratio_size = (vis_h / total_h.max(1.0)).clamp(0.14, 0.92);
    let thumb_h = (track_h * ratio_size).clamp(24.0 * sc, track_h);
    let travel = (track_h - thumb_h).max(0.0);
    let ratio_top = if max_scroll > 0.0 {
        (scroll_px / max_scroll).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let thumb_top = track.top + travel * ratio_top;
    (thumb_top, thumb_h, travel)
}

struct ModelPickerModel {
    models: Vec<String>,
    current_model: String,
    query: String,
    filtered: Vec<usize>,
    selected: Option<usize>,
    scroll_px: f32,
    max_scroll: f32,
    last_sc: f32,
    last_row_h: f32,
    last_vis_h: f32,
    last_total_h: f32,
    need_initial_scroll: bool,
    scroll_track: Option<D2D_RECT_F>,
    scroll_hit_rect: Option<D2D_RECT_F>,
    dragging_scroll: bool,
    drag_grab_offset: f32,
    ed_search: HWND,
    out: Rc<RefCell<Option<String>>>,
}

impl ModelPickerModel {
    fn layout_children(&mut self, hwnd: HWND, dpi: u32, font: HFONT) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
            let cw = (rc.right - rc.left).max(px(240));
            let ch = (rc.bottom - rc.top).max(px(240));
            SendMessageW(
                self.ed_search,
                WM_SETFONT,
                WPARAM(font.0 as usize),
                LPARAM(1),
            );
            let _ = MoveWindow(
                self.ed_search,
                px(54),
                px(54),
                (cw - px(108)).max(120),
                px(20),
                true,
            );
            let sc = dpi as f32 / 96.0;
            self.last_sc = sc;
            self.last_row_h = ROW_H_LOGICAL * sc;
            self.last_vis_h = ((ch as f32) - 62.0 * sc - 94.0 * sc - 16.0 * sc).max(self.last_row_h);
            self.recompute_scroll_bounds();
        }
    }

    fn recompute_scroll_bounds(&mut self) {
        self.last_total_h = (self.filtered.len() as f32) * self.last_row_h;
        self.max_scroll = (self.last_total_h - self.last_vis_h).max(0.0);
        self.scroll_px = self.scroll_px.clamp(0.0, self.max_scroll);
    }

    fn apply_filter(&mut self) {
        let prev_orig = self.selected.and_then(|vi| self.filtered.get(vi).copied());
        self.filtered = filter_model_indices(&self.models, &self.query);
        self.recompute_scroll_bounds();
        self.need_initial_scroll = false;

        if self.filtered.is_empty() {
            self.selected = None;
            self.scroll_px = 0.0;
            return;
        }

        if let Some(orig) = prev_orig {
            if let Some(pos) = self.filtered.iter().position(|&idx| idx == orig) {
                self.selected = Some(pos);
                self.scroll_px = scroll_to_keep_visible(
                    0.0,
                    pos,
                    self.last_row_h,
                    self.last_vis_h,
                    self.max_scroll,
                );
                return;
            }
        }

        self.selected = initial_selection(&self.models, &self.filtered, &self.current_model);
        if let Some(pos) = self.selected {
            self.scroll_px = scroll_to_keep_visible(
                0.0,
                pos,
                self.last_row_h,
                self.last_vis_h,
                self.max_scroll,
            );
        } else {
            self.scroll_px = 0.0;
        }
    }

    fn ensure_selected_visible(&mut self) {
        if let Some(sel) = self.selected {
            self.scroll_px = scroll_to_keep_visible(
                self.scroll_px,
                sel,
                self.last_row_h,
                self.last_vis_h,
                self.max_scroll,
            );
        }
    }

    fn move_selection(&mut self, delta: isize) -> bool {
        if self.filtered.is_empty() {
            return false;
        }
        self.need_initial_scroll = false;
        let max_idx = self.filtered.len() - 1;
        let next = match self.selected {
            Some(cur) => {
                if delta < 0 {
                    cur.saturating_sub(delta.unsigned_abs())
                } else {
                    cur.saturating_add(delta as usize).min(max_idx)
                }
            }
            None => 0,
        };
        self.selected = Some(next);
        self.ensure_selected_visible();
        true
    }

    fn confirm_selected(&mut self) -> bool {
        let chosen = self
            .selected
            .and_then(|vi| self.filtered.get(vi).copied())
            .and_then(|orig| self.models.get(orig).cloned());
        if let Some(model_id) = chosen {
            if let Ok(mut slot) = self.out.try_borrow_mut() {
                *slot = Some(model_id);
            }
            true
        } else {
            false
        }
    }

    fn apply_scrollbar_drag(&mut self, y: f32) -> bool {
        let Some(tr) = self.scroll_track else {
            return false;
        };
        if self.max_scroll <= 0.0 {
            return false;
        }
        let (_, _, travel) = scrollbar_thumb_metrics(
            tr,
            self.scroll_px,
            self.max_scroll,
            self.last_vis_h,
            self.last_total_h,
            self.last_sc,
        );
        drag_scroll_px_with_offset(
            Some(tr),
            y,
            self.drag_grab_offset,
            travel,
            self.max_scroll,
            &mut self.scroll_px,
        )
    }
}

impl FluentDialogModel for ModelPickerModel {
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
        self.last_sc = sc;
        let pad_x = 22.0 * sc;

        // 1. Header: Title + live count pill
        let badge_txt = if self.query.trim().is_empty() {
            format!("共 {} 个", self.models.len())
        } else {
            format!("匹配 {} / {}", self.filtered.len(), self.models.len())
        };
        let badge_w = ((badge_txt.chars().count() as f32) * 8.4 + 26.0).clamp(72.0, 156.0) * sc;
        let badge_r = D2D_RECT_F {
            left: w - pad_x - badge_w,
            top: 15.0 * sc,
            right: w - pad_x,
            bottom: 37.0 * sc,
        };
        c.draw_text(
            "选择云端模型",
            D2D_RECT_F {
                left: pad_x,
                top: 14.0 * sc,
                right: (badge_r.left - 12.0 * sc).max(pad_x + 80.0 * sc),
                bottom: 38.0 * sc,
            },
            15.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.fill_round_rect(badge_r, 11.0 * sc, pal.accent_soft, 1.0);
        c.draw_text(&badge_txt, badge_r, 11.0 * sc, 1, 1, pal.accent_text, false);

        // 2. Real-time search shell (houses native borderless EDIT)
        let search_r = D2D_RECT_F {
            left: pad_x,
            top: 46.0 * sc,
            right: w - pad_x,
            bottom: 82.0 * sc,
        };
        draw_input_shell(c, search_r, sc, &pal);

        // Subtle Direct2D vector magnifying glass inside left of search shell
        let mag_cx = search_r.left + 16.0 * sc;
        let mag_cy = (search_r.top + search_r.bottom) * 0.5 - 1.0 * sc;
        c.stroke_circle(mag_cx, mag_cy, 4.5 * sc, pal.muted, 0.85, 1.5 * sc);
        c.draw_line(
            mag_cx + 3.2 * sc,
            mag_cy + 3.2 * sc,
            mag_cx + 6.8 * sc,
            mag_cy + 6.8 * sc,
            pal.muted,
            0.85,
            1.6 * sc,
        );

        // Clear query icon button when query is non-empty
        if !self.query.is_empty() {
            let clear_r = D2D_RECT_F {
                left: search_r.right - 28.0 * sc,
                top: search_r.top + 7.0 * sc,
                right: search_r.right - 6.0 * sc,
                bottom: search_r.bottom - 7.0 * sc,
            };
            if pressed == Some(ID_CLEAR_QUERY) {
                c.fill_round_rect(clear_r, 11.0 * sc, pal.pressed, 1.0);
            } else if hover == Some(ID_CLEAR_QUERY) {
                c.fill_round_rect(clear_r, 11.0 * sc, pal.hover, 1.0);
            }
            let ic_pad = 5.0 * sc;
            c.draw_icon(
                IconKind::Close,
                D2D_RECT_F {
                    left: clear_r.left + ic_pad,
                    top: clear_r.top + ic_pad,
                    right: clear_r.right - ic_pad,
                    bottom: clear_r.bottom - ic_pad,
                },
                if hover == Some(ID_CLEAR_QUERY) {
                    pal.ink
                } else {
                    pal.muted
                },
            );
            hits.push(HitBox {
                id: ID_CLEAR_QUERY,
                rect: clear_r,
                enabled: true,
            });
        }

        // 3. Scrollable Model List Card
        let list_card = D2D_RECT_F {
            left: pad_x,
            top: 94.0 * sc,
            right: w - pad_x,
            bottom: (h - 62.0 * sc).max(180.0 * sc),
        };
        c.draw_card(list_card, 12.0 * sc, pal.card, pal.border, pal.dark);

        let body_top = list_card.top + 8.0 * sc;
        let body_bot = list_card.bottom - 8.0 * sc;
        let vis_h = (body_bot - body_top).max(1.0);
        let row_h = ROW_H_LOGICAL * sc;
        let total_h = (self.filtered.len() as f32) * row_h;
        let max_scroll = (total_h - vis_h).max(0.0);

        self.last_row_h = row_h;
        self.last_vis_h = vis_h;
        self.last_total_h = total_h;
        self.max_scroll = max_scroll;

        if self.need_initial_scroll {
            self.need_initial_scroll = false;
            if let Some(sel) = self.selected {
                self.scroll_px = scroll_centered_on(sel, row_h, vis_h, max_scroll);
            }
        }
        self.scroll_px = self.scroll_px.clamp(0.0, max_scroll);

        let has_scrollbar = max_scroll > 1.0;
        let body = D2D_RECT_F {
            left: list_card.left + 8.0 * sc,
            top: body_top,
            right: if has_scrollbar {
                list_card.right - 16.0 * sc
            } else {
                list_card.right - 8.0 * sc
            },
            bottom: body_bot,
        };

        if self.filtered.is_empty() {
            self.scroll_track = None;
            self.scroll_hit_rect = None;
            c.draw_text(
                "未找到匹配的模型，请调整关键词",
                body,
                12.5 * sc,
                0,
                1,
                pal.muted,
                false,
            );
        } else {
            c.push_clip(body);
            let first = (self.scroll_px / row_h).floor().max(0.0) as usize;
            for (vis_idx, &orig_idx) in self.filtered.iter().enumerate().skip(first) {
                let ry = body.top + (vis_idx as f32) * row_h - self.scroll_px;
                if ry >= body.bottom {
                    break;
                }
                if ry + row_h <= body.top {
                    continue;
                }

                let row = D2D_RECT_F {
                    left: body.left,
                    top: ry + 1.5 * sc,
                    right: body.right,
                    bottom: ry + row_h - 1.5 * sc,
                };
                let id = ID_ROW_BASE + vis_idx as u32;
                let model_id = &self.models[orig_idx];
                let is_sel = self.selected == Some(vis_idx);
                let is_cur = !self.current_model.is_empty() && model_id.trim() == self.current_model;

                if is_sel {
                    c.fill_round_rect(row, 7.0 * sc, pal.accent_soft, 1.0);
                    c.stroke_round_rect(row, 7.0 * sc, pal.border_accent, 0.9, 1.0);
                    c.fill_round_rect(
                        D2D_RECT_F {
                            left: row.left + 3.0 * sc,
                            top: row.top + 7.5 * sc,
                            right: row.left + 6.0 * sc,
                            bottom: row.bottom - 7.5 * sc,
                        },
                        1.5 * sc,
                        pal.accent,
                        1.0,
                    );
                } else if pressed == Some(id) {
                    c.fill_round_rect(row, 7.0 * sc, pal.pressed, 1.0);
                } else if hover == Some(id) {
                    c.fill_round_rect(row, 7.0 * sc, pal.hover, 1.0);
                }

                let text_right = if is_cur {
                    let row_inner_h = row.bottom - row.top;
                    let pill_h = 20.0 * sc;
                    let pill = D2D_RECT_F {
                        left: row.right - 46.0 * sc,
                        top: row.top + (row_inner_h - pill_h) * 0.5,
                        right: row.right - 8.0 * sc,
                        bottom: row.bottom - (row_inner_h - pill_h) * 0.5,
                    };
                    c.fill_round_rect(
                        pill,
                        10.0 * sc,
                        if is_sel { pal.accent } else { pal.accent_soft },
                        1.0,
                    );
                    c.draw_text(
                        "当前",
                        pill,
                        10.5 * sc,
                        1,
                        1,
                        if is_sel {
                            pal.accent_ink
                        } else {
                            pal.accent_text
                        },
                        false,
                    );
                    pill.left - 8.0 * sc
                } else {
                    row.right - 12.0 * sc
                };

                c.draw_text(
                    model_id,
                    D2D_RECT_F {
                        left: row.left + 14.0 * sc,
                        top: row.top,
                        right: text_right.max(row.left + 60.0 * sc),
                        bottom: row.bottom,
                    },
                    12.5 * sc,
                    if is_sel { 1 } else { 0 },
                    0,
                    if is_sel { pal.accent_text } else { pal.ink },
                    false,
                );

                let hit_rect = D2D_RECT_F {
                    left: row.left,
                    top: row.top.max(body.top),
                    right: row.right,
                    bottom: row.bottom.min(body.bottom),
                };
                if hit_rect.bottom > hit_rect.top + 2.0 {
                    hits.push(HitBox {
                        id,
                        rect: hit_rect,
                        enabled: true,
                    });
                }
            }
            c.pop_clip();

            if has_scrollbar {
                let tr = D2D_RECT_F {
                    left: list_card.right - 12.0 * sc,
                    top: body.top + 2.0 * sc,
                    right: list_card.right - 3.0 * sc,
                    bottom: body.bottom - 2.0 * sc,
                };
                let hit_tr = D2D_RECT_F {
                    left: list_card.right - 15.0 * sc,
                    top: tr.top,
                    right: list_card.right - 1.0 * sc,
                    bottom: tr.bottom,
                };
                self.scroll_track = Some(tr);
                self.scroll_hit_rect = Some(hit_tr);
                c.draw_fluent_scrollbar(
                    tr,
                    self.scroll_px / max_scroll,
                    (vis_h / total_h).clamp(0.14, 0.92),
                    hover == Some(ID_SCROLLBAR),
                    self.dragging_scroll,
                    sc,
                    &pal,
                );
                hits.push(HitBox {
                    id: ID_SCROLLBAR,
                    rect: hit_tr,
                    enabled: true,
                });
            } else {
                self.scroll_track = None;
                self.scroll_hit_rect = None;
            }
        }

        // 4. Footer: subtle keyboard hint + Cancel & Primary confirm buttons
        let by = h - 48.0 * sc;
        let bh = 34.0 * sc;
        let has_sel = self
            .selected
            .and_then(|vi| self.filtered.get(vi))
            .is_some();

        let ok_r = D2D_RECT_F {
            left: w - pad_x - 106.0 * sc,
            top: by,
            right: w - pad_x,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: ok_r.left - 10.0 * sc - 76.0 * sc,
            top: by,
            right: ok_r.left - 10.0 * sc,
            bottom: by + bh,
        };

        c.draw_text(
            "↑↓ 选择 · 双击 / Enter 确认",
            D2D_RECT_F {
                left: pad_x,
                top: by,
                right: (cancel_r.left - 8.0 * sc).max(pad_x + 40.0 * sc),
                bottom: by + bh,
            },
            10.5 * sc,
            0,
            0,
            pal.muted,
            false,
        );

        c.draw_pill_button(
            cancel_r,
            "取消",
            None,
            BtnStyle::Secondary,
            hover == Some(ID_CANCEL),
            pressed == Some(ID_CANCEL),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            ok_r,
            "使用该模型",
            None,
            BtnStyle::Primary,
            hover == Some(ID_OK),
            pressed == Some(ID_OK),
            !has_sel,
            dpi,
            &pal,
        );

        hits.push(HitBox {
            id: ID_CANCEL,
            rect: cancel_r,
            enabled: true,
        });
        hits.push(HitBox {
            id: ID_OK,
            rect: ok_r,
            enabled: has_sel,
        });
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        if id >= ID_ROW_BASE {
            let vis_idx = (id - ID_ROW_BASE) as usize;
            if vis_idx < self.filtered.len() {
                self.selected = Some(vis_idx);
                self.ensure_selected_visible();
            }
            return false;
        }
        match id {
            ID_OK => self.confirm_selected(),
            ID_CANCEL => true,
            ID_CLEAR_QUERY => {
                set_win_text(self.ed_search, "");
                self.query.clear();
                self.apply_filter();
                unsafe {
                    let _ = SetFocus(self.ed_search);
                }
                false
            }
            _ => false,
        }
    }

    fn on_double_click(&mut self, _hwnd: HWND, id: u32) -> bool {
        if id >= ID_ROW_BASE {
            let vis_idx = (id - ID_ROW_BASE) as usize;
            if vis_idx < self.filtered.len() {
                self.selected = Some(vis_idx);
                return self.confirm_selected();
            }
        }
        false
    }

    fn on_wheel(&mut self, delta: i32, _x: f32, _y: f32) -> bool {
        if self.max_scroll <= 0.0 {
            return false;
        }
        self.need_initial_scroll = false;
        let next = wheel_step_scroll(self.scroll_px, delta, self.last_row_h, self.max_scroll);
        if (next - self.scroll_px).abs() > 0.01 {
            self.scroll_px = next;
            return true;
        }
        false
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        if let (Some(hit_tr), Some(tr)) = (self.scroll_hit_rect, self.scroll_track) {
            if rect_contains(hit_tr, x, y) && self.max_scroll > 0.0 {
                self.need_initial_scroll = false;
                let (thumb_top, thumb_h, _) = scrollbar_thumb_metrics(
                    tr,
                    self.scroll_px,
                    self.max_scroll,
                    self.last_vis_h,
                    self.last_total_h,
                    self.last_sc,
                );
                self.dragging_scroll = true;
                if y >= thumb_top && y <= thumb_top + thumb_h {
                    self.drag_grab_offset = y - thumb_top;
                } else {
                    self.drag_grab_offset = thumb_h * 0.5;
                    let _ = self.apply_scrollbar_drag(y);
                }
                return true;
            }
        }
        false
    }

    fn on_drag(&mut self, _x: f32, y: f32) -> bool {
        if self.dragging_scroll {
            return self.apply_scrollbar_drag(y);
        }
        false
    }

    fn on_drag_end(&mut self) {
        self.dragging_scroll = false;
    }

    fn on_command(&mut self, _hwnd: HWND, ctrl_id: u16, notify_code: u16) -> bool {
        if ctrl_id == EDIT_SEARCH_ID && notify_code == EN_CHANGE as u16 {
            let next = get_win_text(self.ed_search);
            if next != self.query {
                self.query = next;
                self.apply_filter();
                return true;
            }
        }
        false
    }

    fn on_key_down(&mut self, _hwnd: HWND, vk: u32) -> (bool, bool) {
        if vk == VK_DOWN.0 as u32 {
            let _ = self.move_selection(1);
            return (true, false);
        }
        if vk == VK_UP.0 as u32 {
            let _ = self.move_selection(-1);
            return (true, false);
        }
        if vk == VK_NEXT.0 as u32 {
            let page = (self.last_vis_h / self.last_row_h.max(1.0))
                .floor()
                .max(1.0) as isize;
            let _ = self.move_selection(page);
            return (true, false);
        }
        if vk == VK_PRIOR.0 as u32 {
            let page = (self.last_vis_h / self.last_row_h.max(1.0))
                .floor()
                .max(1.0) as isize;
            let _ = self.move_selection(-page);
            return (true, false);
        }
        if vk == VK_RETURN.0 as u32 {
            let confirmed = self.confirm_selected();
            return (true, confirmed);
        }
        if vk == VK_ESCAPE.0 as u32 {
            return (true, true);
        }
        (false, false)
    }

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        self.confirm_selected()
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, font: HFONT) {
        self.layout_children(hwnd, dpi, font);
        self.ensure_selected_visible();
    }
}

/// Open a compact, searchable, scrollable Fluent Direct2D modal dialog for choosing
/// one model ID from a fetched cloud provider model list.
pub fn open_cloud_model_picker_dialog(
    owner: HWND,
    models: &[String],
    current_model: &str,
    palette: Palette,
) -> Option<String> {
    if models.is_empty() {
        return None;
    }

    let result = Rc::new(RefCell::new(None));
    let out = Rc::clone(&result);
    let owned_models: Vec<String> = models.to_vec();
    let cur_model = current_model.trim().to_string();

    run_fluent_dialog(
        owner,
        "选择云端模型",
        DIALOG_W,
        DIALOG_H,
        palette,
        move |hwnd, dpi, font| {
            let px = |v| scale_px(v, dpi);
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
            }
            let cw = (rc.right - rc.left).max(px(240));
            let ed_search = create_fluent_edit(
                hwnd,
                "",
                px(54),
                px(54),
                (cw - px(108)).max(120),
                px(20),
                EDIT_SEARCH_ID as usize,
                font,
            );
            let cue = HSTRING::from("输入关键词筛选，如 qwen / deepseek / glm");
            unsafe {
                SendMessageW(ed_search, 0x1501, WPARAM(1), LPARAM(cue.as_ptr() as isize));
                let _ = SetFocus(ed_search);
            }

            let filtered: Vec<usize> = (0..owned_models.len()).collect();
            let selected = initial_selection(&owned_models, &filtered, &cur_model);
            let sc = dpi as f32 / 96.0;
            let row_h = ROW_H_LOGICAL * sc;
            let ch = (rc.bottom - rc.top).max(px(240)) as f32;
            let vis_h = (ch - 62.0 * sc - 94.0 * sc - 16.0 * sc).max(row_h);
            let total_h = (filtered.len() as f32) * row_h;
            let max_scroll = (total_h - vis_h).max(0.0);

            let mut model = ModelPickerModel {
                models: owned_models,
                current_model: cur_model,
                query: String::new(),
                filtered,
                selected,
                scroll_px: 0.0,
                max_scroll,
                last_sc: sc,
                last_row_h: row_h,
                last_vis_h: vis_h,
                last_total_h: total_h,
                need_initial_scroll: true,
                scroll_track: None,
                scroll_hit_rect: None,
                dragging_scroll: false,
                drag_grab_offset: 0.0,
                ed_search,
                out,
            };
            model.layout_children(hwnd, dpi, font);
            if let Some(sel) = model.selected {
                model.scroll_px = scroll_centered_on(
                    sel,
                    model.last_row_h,
                    model.last_vis_h,
                    model.max_scroll,
                );
            }
            Box::new(model)
        },
    );

    let val = result.try_borrow().ok().and_then(|v| v.clone());
    val
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_models() -> Vec<String> {
        vec![
            "deepseek-chat".into(),
            "deepseek-reasoner".into(),
            "glm-4-flash".into(),
            "glm-4-plus".into(),
            "kimi-k2-0711-preview".into(),
            "Qwen/Qwen2.5-72B-Instruct".into(),
            "qwen-turbo".into(),
        ]
    }

    #[test]
    fn filter_is_case_insensitive_substring() {
        let m = sample_models();
        assert_eq!(filter_model_indices(&m, ""), vec![0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(filter_model_indices(&m, "   "), vec![0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(filter_model_indices(&m, "QWEN"), vec![5, 6]);
        assert_eq!(filter_model_indices(&m, "deepseek"), vec![0, 1]);
        assert_eq!(filter_model_indices(&m, "  GLM-4  "), vec![2, 3]);
        assert!(filter_model_indices(&m, "nonexistent-model").is_empty());
    }

    #[test]
    fn initial_selection_picks_current_or_first() {
        let m = sample_models();
        let all: Vec<usize> = (0..m.len()).collect();
        assert_eq!(initial_selection(&m, &all, "glm-4-plus"), Some(3));
        assert_eq!(initial_selection(&m, &all, "  qwen-turbo "), Some(6));
        assert_eq!(initial_selection(&m, &all, "other-model"), Some(0));
        assert_eq!(initial_selection(&m, &[], "glm-4-plus"), None);
    }

    #[test]
    fn scroll_helpers_clamp_and_track_selection() {
        // 40 models * 34px = 1360px total, 272px visible => max_scroll = 1088px
        let row_h = 34.0;
        let vis_h = 272.0;
        let max_scroll = 40.0 * row_h - vis_h;

        // Center row 20 => 680 - 119 = 561
        let centered = scroll_centered_on(20, row_h, vis_h, max_scroll);
        assert!((centered - 561.0).abs() < 0.01);

        // Wheel down (negative delta = -120) moves down by 3 rows (102px)
        let after_down = wheel_step_scroll(0.0, -120, row_h, max_scroll);
        assert!((after_down - 102.0).abs() < 0.01);

        // Wheel up at top clamps to 0
        assert_eq!(wheel_step_scroll(50.0, 120, row_h, max_scroll), 0.0);

        // Keeping row 10 visible from scroll=0 pushes scroll to row_bot - vis_h = 374 - 272 = 102
        let kept = scroll_to_keep_visible(0.0, 10, row_h, vis_h, max_scroll);
        assert!((kept - 102.0).abs() < 0.01);
        // Keeping row 2 visible from scroll=102 pulls scroll back to 68
        let kept_up = scroll_to_keep_visible(102.0, 2, row_h, vis_h, max_scroll);
        assert!((kept_up - 68.0).abs() < 0.01);
    }
}
