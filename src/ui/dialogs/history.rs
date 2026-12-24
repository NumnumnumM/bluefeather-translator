//! History & Favourites Dialog (`历史与收藏`) with scrollbar drag & live `WM_DPICHANGED`.

use super::host::{
    create_fluent_edit, draw_dropdown_pill, draw_input_shell, get_win_text, pick_anki_export_file,
    pick_export_file, rect_contains, run_fluent_dialog, show_dropdown_menu, FluentDialogModel,
};
use super::message::{confirm_yes_no, show_info};
use crate::core::history::{
    export_records, export_srs_anki_tsv, now_unix_secs, HistoryRecord, HistoryStore, VocabFilter,
    MAX_HISTORY,
};
use crate::core::languages::language_label;
use crate::platform::theme::scale_px;
use crate::ui::d2d::{BtnStyle, Canvas, HitBox, IconKind};
use crate::ui::palette::Palette;
use crate::ui::richedit::RichEditBox;
use crate::ui::scroll_list::{ScrollListState, ScrollbarMetrics};
use crate::ui::win32_util::drag_richedit_scroll;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use windows::core::HSTRING;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, MoveWindow, SendMessageW, WM_SETFONT};

#[derive(Clone, Copy)]
enum HistoryDrag {
    List,
    Orig,
    Trans,
}

const HISTORY_ROW_H_LOGICAL: f32 = 36.0;

struct HistoryModel {
    store: Arc<HistoryStore>,
    records: Vec<HistoryRecord>,
    selected: Option<usize>,
    list: ScrollListState,
    list_scrollbar: Option<ScrollbarMetrics>,
    orig_track: Option<D2D_RECT_F>,
    tr_track: Option<D2D_RECT_F>,
    active_drag: Option<HistoryDrag>,
    kind_word_only: bool,
    fav_only: bool,
    ed_query: HWND,
    orig_box: RichEditBox,
    tr_box: RichEditBox,
    vocab_count: usize,
    status: String,
    out: Rc<RefCell<Option<HistoryRecord>>>,
}

impl HistoryModel {
    fn layout_children(&self, hwnd: HWND, dpi: u32, font: HFONT) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        let q_right = (cw - px(356)).max(px(220));
        unsafe {
            SendMessageW(self.ed_query, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            let _ = MoveWindow(
                self.ed_query,
                px(36),
                px(55),
                (q_right - px(48)).max(120),
                px(20),
                true,
            );
        }
        let gap = px(16);
        let pw = (cw - px(48) - gap) / 2;
        let p_top = px(336);
        let p_bot = ch - px(84);
        let ph = (p_bot - p_top - px(58)).max(64);
        self.orig_box
            .set_bounds(px(40), p_top + px(46), (pw - px(32)).max(100), ph);
        self.tr_box.set_bounds(
            px(24) + pw + gap + px(16),
            p_top + px(46),
            (cw - (px(24) + pw + gap) - px(56)).max(100),
            ph,
        );
    }

    fn refresh(&mut self) {
        self.vocab_count = self.store.vocab_srs_stats(now_unix_secs()).total;
        let q = get_win_text(self.ed_query);
        let kind = if self.kind_word_only { Some("word") } else { None };
        match self.store.search_summaries(&q, self.fav_only, kind, 200) {
            Ok(list) => {
                self.records = list;
                let row_h = self.list.fixed_row_height().unwrap_or(HISTORY_ROW_H_LOGICAL);
                self.list.set_fixed_rows(self.records.len(), row_h);
                self.list.set_scroll_y(0.0);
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

    fn apply_drag(&mut self, which: HistoryDrag, y: f32) -> bool {
        match which {
            HistoryDrag::List => self
                .list_scrollbar
                .is_some_and(|sb| self.list.drag_scrollbar_direct(sb.track, y)),
            HistoryDrag::Orig => drag_richedit_scroll(self.orig_track, y, &self.orig_box),
            HistoryDrag::Trans => drag_richedit_scroll(self.tr_track, y, &self.tr_box),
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
        let pad_x = 24.0 * sc;
        let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
        let hairline_alpha = if pal.dark { 0.075 } else { 0.065 };

        c.draw_text(
            &format!("历史与收藏（最多保留 {MAX_HISTORY} 条，收藏优先）"),
            D2D_RECT_F {
                left: pad_x,
                top: 16.0 * sc,
                right: w - pad_x,
                bottom: 40.0 * sc,
            },
            15.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );

        let bar_y = 48.0 * sc;
        let bar_h = 34.0 * sc;
        let q_right = (w - 356.0 * sc).max(220.0 * sc);
        draw_input_shell(
            c,
            D2D_RECT_F {
                left: pad_x,
                top: bar_y,
                right: q_right,
                bottom: bar_y + bar_h,
            },
            sc,
            &pal,
        );
        let search_r = D2D_RECT_F {
            left: q_right + 10.0 * sc,
            top: bar_y,
            right: q_right + 76.0 * sc,
            bottom: bar_y + bar_h,
        };
        let kind_r = D2D_RECT_F {
            left: search_r.right + 10.0 * sc,
            top: bar_y,
            right: search_r.right + 122.0 * sc,
            bottom: bar_y + bar_h,
        };
        let fav_r = D2D_RECT_F {
            left: kind_r.right + 10.0 * sc,
            top: bar_y,
            right: w - pad_x,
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

        let list_card = D2D_RECT_F {
            left: pad_x,
            top: 94.0 * sc,
            right: w - pad_x,
            bottom: 322.0 * sc,
        };
        c.draw_card(list_card, 12.0 * sc, pal.card, pal.border, pal.dark);
        let body = D2D_RECT_F {
            left: list_card.left + 8.0 * sc,
            top: list_card.top + 8.0 * sc,
            right: list_card.right - 16.0 * sc,
            bottom: list_card.bottom - 8.0 * sc,
        };
        self.list
            .set_fixed_rows(self.records.len(), HISTORY_ROW_H_LOGICAL * sc);
        self.list.set_viewport(body);

        if self.records.is_empty() {
            self.list_scrollbar = None;
            c.draw_text("暂无匹配的历史记录", body, 12.0 * sc, 0, 1, pal.muted, false);
        } else {
            c.push_clip(body);
            for i in self.list.visible_range() {
                let r = &self.records[i];
                let Some(row) = self.list.row_rect(i, 1.5 * sc) else {
                    continue;
                };
                let id = 300 + i as u32;
                let is_sel = self.selected == Some(i);
                if is_sel {
                    c.fill_round_rect(row, 8.0 * sc, pal.accent_soft, 1.0);
                    c.stroke_round_rect(row, 8.0 * sc, pal.border_accent, 0.85, 1.0);
                } else if hover == Some(id) {
                    c.fill_round_rect(row, 8.0 * sc, pal.hover, 1.0);
                }

                let star_x = row.left + 12.0 * sc;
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
                    top: row.top + (row.bottom - row.top - 22.0 * sc) * 0.5,
                    right: star_x + 186.0 * sc,
                    bottom: row.bottom - (row.bottom - row.top - 22.0 * sc) * 0.5,
                };
                c.fill_round_rect(lang_pill, 11.0 * sc, pal.subtle, 1.0);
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
                        left: lang_pill.right + 14.0 * sc,
                        top: row.top,
                        right: (row.right - right_tag_w - 10.0 * sc).max(lang_pill.right + 60.0 * sc),
                        bottom: row.bottom,
                    },
                    12.0 * sc,
                    if is_sel { 1 } else { 0 },
                    0,
                    if is_sel { pal.accent_text } else { pal.ink },
                    false,
                );
                if r.kind == "word_card" || r.kind == "word" {
                    let badge = D2D_RECT_F {
                        left: row.right - 66.0 * sc,
                        top: row.top + (row.bottom - row.top - 22.0 * sc) * 0.5,
                        right: row.right - 10.0 * sc,
                        bottom: row.bottom - (row.bottom - row.top - 22.0 * sc) * 0.5,
                    };
                    c.fill_round_rect(badge, 11.0 * sc, pal.accent_soft, 1.0);
                    c.draw_text("生词卡", badge, 10.0 * sc, 1, 1, pal.accent_text, false);
                } else if !r.model_label.is_empty() {
                    c.draw_text(
                        &r.model_label,
                        D2D_RECT_F {
                            left: row.right - right_tag_w,
                            top: row.top,
                            right: row.right - 12.0 * sc,
                            bottom: row.bottom,
                        },
                        10.5 * sc,
                        0,
                        2,
                        pal.muted,
                        false,
                    );
                }
                if let Some(hit_r) = self.list.row_hit_rect(i, 1.5 * sc) {
                    hits.push(HitBox { id, rect: hit_r, enabled: true });
                }
            }
            c.pop_clip();

            let tr = D2D_RECT_F {
                left: list_card.right - 12.0 * sc,
                top: body.top,
                right: list_card.right - 3.0 * sc,
                bottom: body.bottom,
            };
            self.list_scrollbar = self.list.scrollbar_metrics(tr, tr, sc);
            if let Some(sb) = self.list_scrollbar {
                c.draw_fluent_scrollbar(
                    sb.track,
                    sb.ratio_top,
                    sb.ratio_size,
                    false,
                    matches!(self.active_drag, Some(HistoryDrag::List)),
                    sc,
                    &pal,
                );
            }
        }

        let gap = 16.0 * sc;
        let pw = (w - pad_x * 2.0 - gap) * 0.5;
        let p_top = 336.0 * sc;
        let p_bot = h - 84.0 * sc;
        let left_p = D2D_RECT_F { left: pad_x, top: p_top, right: pad_x + pw, bottom: p_bot };
        let right_p = D2D_RECT_F { left: left_p.right + gap, top: p_top, right: w - pad_x, bottom: p_bot };

        c.draw_card(left_p, 12.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text("原文预览", D2D_RECT_F { left: left_p.left + 16.0 * sc, top: left_p.top + 8.0 * sc, right: left_p.right - 16.0 * sc, bottom: left_p.top + 30.0 * sc }, 11.5 * sc, 1, 0, pal.muted, false);
        c.draw_line(left_p.left + 14.0 * sc, left_p.top + 36.0 * sc, left_p.right - 14.0 * sc, left_p.top + 36.0 * sc, hairline_rgb, hairline_alpha, 1.0);
        if let Some(ss) = self.orig_box.scroll_state() {
            let tr = D2D_RECT_F {
                left: left_p.right - 11.0 * sc,
                top: left_p.top + 42.0 * sc,
                right: left_p.right - 3.0 * sc,
                bottom: left_p.bottom - 10.0 * sc,
            };
            self.orig_track = Some(tr);
            c.draw_fluent_scrollbar(
                tr,
                ss.ratio_top,
                ss.ratio_size,
                false,
                matches!(self.active_drag, Some(HistoryDrag::Orig)),
                sc,
                &pal,
            );
        } else {
            self.orig_track = None;
        }

        c.draw_card(right_p, 12.0 * sc, pal.card_result, pal.border, pal.dark);
        c.draw_text("译文预览", D2D_RECT_F { left: right_p.left + 16.0 * sc, top: right_p.top + 8.0 * sc, right: right_p.right - 16.0 * sc, bottom: right_p.top + 30.0 * sc }, 11.5 * sc, 1, 0, pal.accent_text, false);
        c.draw_line(right_p.left + 14.0 * sc, right_p.top + 36.0 * sc, right_p.right - 14.0 * sc, right_p.top + 36.0 * sc, hairline_rgb, hairline_alpha, 1.0);
        if let Some(ss) = self.tr_box.scroll_state() {
            let tr = D2D_RECT_F {
                left: right_p.right - 11.0 * sc,
                top: right_p.top + 42.0 * sc,
                right: right_p.right - 3.0 * sc,
                bottom: right_p.bottom - 10.0 * sc,
            };
            self.tr_track = Some(tr);
            c.draw_fluent_scrollbar(
                tr,
                ss.ratio_top,
                ss.ratio_size,
                false,
                matches!(self.active_drag, Some(HistoryDrag::Trans)),
                sc,
                &pal,
            );
        } else {
            self.tr_track = None;
        }

        c.draw_text(
            &self.status,
            D2D_RECT_F { left: pad_x, top: p_bot + 8.0 * sc, right: w - pad_x, bottom: p_bot + 26.0 * sc },
            11.0 * sc,
            0,
            0,
            pal.muted,
            false,
        );

        let by = h - 50.0 * sc;
        let bh = 34.0 * sc;
        let has_sel = self.selected.is_some();
        let b_fav = D2D_RECT_F { left: pad_x, top: by, right: pad_x + 108.0 * sc, bottom: by + bh };
        let b_del = D2D_RECT_F { left: b_fav.right + 10.0 * sc, top: by, right: b_fav.right + 10.0 * sc + 70.0 * sc, bottom: by + bh };
        let b_clr = D2D_RECT_F { left: b_del.right + 10.0 * sc, top: by, right: b_del.right + 10.0 * sc + 88.0 * sc, bottom: by + bh };
        let b_open = D2D_RECT_F { left: w - pad_x - 98.0 * sc, top: by, right: w - pad_x, bottom: by + bh };
        let b_exp = D2D_RECT_F { left: b_open.left - 10.0 * sc - 82.0 * sc, top: by, right: b_open.left - 10.0 * sc, bottom: by + bh };
        let b_anki = D2D_RECT_F { left: b_exp.left - 10.0 * sc - 108.0 * sc, top: by, right: b_exp.left - 10.0 * sc, bottom: by + bh };

        c.draw_pill_button(b_fav, "收藏 / 取消", Some(IconKind::Star), BtnStyle::Secondary, hover == Some(30), pressed == Some(30), !has_sel, dpi, &pal);
        c.draw_pill_button(b_del, "删除", None, BtnStyle::Secondary, hover == Some(31), pressed == Some(31), !has_sel, dpi, &pal);
        c.draw_pill_button(b_clr, "清空全部", None, BtnStyle::Secondary, hover == Some(32), pressed == Some(32), self.records.is_empty(), dpi, &pal);
        c.draw_pill_button(b_anki, "导出 Anki", Some(IconKind::Book), BtnStyle::Secondary, hover == Some(34), pressed == Some(34), self.vocab_count == 0, dpi, &pal);
        c.draw_pill_button(b_exp, "导出…", None, BtnStyle::Secondary, hover == Some(33), pressed == Some(33), self.records.is_empty(), dpi, &pal);
        c.draw_pill_button(b_open, "打开记录", None, BtnStyle::Primary, hover == Some(1), pressed == Some(1), !has_sel, dpi, &pal);

        hits.push(HitBox { id: 30, rect: b_fav, enabled: has_sel });
        hits.push(HitBox { id: 31, rect: b_del, enabled: has_sel });
        hits.push(HitBox { id: 32, rect: b_clr, enabled: !self.records.is_empty() });
        hits.push(HitBox { id: 34, rect: b_anki, enabled: self.vocab_count > 0 });
        hits.push(HitBox { id: 33, rect: b_exp, enabled: !self.records.is_empty() });
        hits.push(HitBox { id: 1, rect: b_open, enabled: has_sel });
    }

    fn on_click(&mut self, hwnd: HWND, id: u32, anchor: D2D_RECT_F, y: f32) -> bool {
        if id >= 300 {
            let idx = self.list.hit_test(y).unwrap_or((id - 300) as usize);
            self.select_row(idx);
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
            34 => {
                match self
                    .store
                    .list_srs_vocab_cards(VocabFilter::All, "", now_unix_secs(), 10_000)
                {
                    Ok(cards) if cards.is_empty() => {
                        self.status = "暂无生词卡可导出为 Anki。".into();
                    }
                    Ok(cards) => {
                        if let Some(dest) = pick_anki_export_file(hwnd) {
                            match export_srs_anki_tsv(&dest, &cards) {
                                Ok(n) => {
                                    self.status = format!("已导出 {n} 张 Anki 闪卡。");
                                    show_info(
                                        hwnd,
                                        "导出 Anki 成功",
                                        &format!(
                                            "已导出 {n} 张生词闪卡至：\n{}\n\n在 Anki 中点击「文件 → 导入」，选择制表符（Tab）分隔即可。",
                                            dest.display()
                                        ),
                                    );
                                }
                                Err(e) => self.status = e,
                            }
                        }
                    }
                    Err(e) => self.status = e,
                }
                false
            }
            1 => {
                if let Some(idx) = self.selected {
                    if let Some(r) = self.records.get(idx).cloned() {
                        let full = self.store.get(r.id).ok().flatten().unwrap_or(r);
                        *self.out.borrow_mut() = Some(full);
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
                let full = self.store.get(r.id).ok().flatten().unwrap_or(r);
                *self.out.borrow_mut() = Some(full);
                return true;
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
            (HistoryDrag::List, self.list_scrollbar.map(|sb| sb.hit_rect)),
            (HistoryDrag::Orig, self.orig_track),
            (HistoryDrag::Trans, self.tr_track),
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

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        self.refresh();
        false
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, font: HFONT) {
        self.layout_children(hwnd, dpi, font);
    }
}

pub fn open_history_dialog(
    owner: HWND,
    store: &Arc<HistoryStore>,
    palette: Palette,
) -> Option<HistoryRecord> {
    let reuse = Rc::new(RefCell::new(None));
    let out = Rc::clone(&reuse);
    let store_bg = Arc::clone(store);

    run_fluent_dialog(owner, "历史与收藏", 880, 640, palette, move |hwnd, dpi, font| {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let q_right = (cw - px(356)).max(px(220));
        let ed_query = create_fluent_edit(
            hwnd,
            "",
            px(36),
            px(55),
            (q_right - px(48)).max(120),
            px(20),
            21,
            font,
        );
        let cue = HSTRING::from("搜索原文、译文或目标语言…");
        unsafe {
            SendMessageW(ed_query, 0x1501, WPARAM(1), LPARAM(cue.as_ptr() as isize));
        }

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

        let mut model = HistoryModel {
            store: store_bg,
            records: Vec::new(),
            selected: None,
            list: ScrollListState::with_fixed_rows(0, HISTORY_ROW_H_LOGICAL),
            list_scrollbar: None,
            orig_track: None,
            tr_track: None,
            active_drag: None,
            kind_word_only: false,
            fav_only: false,
            ed_query,
            orig_box,
            tr_box,
            vocab_count: 0,
            status: String::new(),
            out,
        };
        model.layout_children(hwnd, dpi, font);
        model.refresh();
        Box::new(model)
    });
    let val = reuse.borrow().clone();
    val
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_dialog_virtualized_list_renders_only_visible_window_for_large_history() {
        let mut list = ScrollListState::with_fixed_rows(MAX_HISTORY, HISTORY_ROW_H_LOGICAL);
        let body = D2D_RECT_F {
            left: 32.0,
            top: 102.0,
            right: 840.0,
            bottom: 314.0,
        };
        list.set_viewport(body);
        let vis0 = list.visible_range();
        assert!(vis0.len() <= 8, "expected <= 8 visible rows, got {}", vis0.len());
        assert_eq!(vis0.start, 0);

        // Scroll deep into 1,000-item history via wheel and verify exact hit_test
        for _ in 0..100 {
            let _ = list.scroll_wheel_px(-120, 0.45);
        }
        let vis_mid = list.visible_range();
        assert!(vis_mid.start >= 100);
        assert!(vis_mid.len() <= 8);
        let hit_row = vis_mid.start + 2;
        let row_r = list.row_rect(hit_row, 1.5).expect("visible row rect");
        assert_eq!(
            list.hit_test((row_r.top + row_r.bottom) * 0.5),
            Some(hit_row)
        );
    }
}
