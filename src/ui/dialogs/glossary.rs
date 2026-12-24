//! Glossary & Code-Literal Protection Dialog (`术语表`) with JSON/CSV Import & Export,
//! scrollbar thumb drag, and live `WM_DPICHANGED` rescaling.

use super::host::{
    create_fluent_edit, draw_dropdown_pill, draw_input_shell, get_win_text,
    pick_glossary_export_file, pick_glossary_import_file, rect_contains, run_fluent_dialog,
    set_win_text, show_dropdown_menu, FluentDialogModel,
};
use crate::core::config::recent_target_language_items;
use crate::core::glossary::{Glossary, GlossaryEntry, MAX_ENTRIES, MAX_TERM_LENGTH};
use crate::core::languages::{language_label, TARGET_LANGUAGES};
use crate::platform::theme::scale_px;
use crate::ui::d2d::{BtnStyle, Canvas, HitBox};
use crate::ui::palette::Palette;
use crate::ui::scroll_list::{ScrollListState, ScrollbarMetrics};
use std::cell::RefCell;
use std::rc::Rc;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, MoveWindow, SendMessageW, WM_SETFONT};

const GLOSSARY_ROW_H_LOGICAL: f32 = 36.0;

struct GlossaryModel {
    entries: Vec<GlossaryEntry>,
    protect_literals: bool,
    editing: Option<usize>,
    list: ScrollListState,
    list_scrollbar: Option<ScrollbarMetrics>,
    dragging_scroll: bool,
    lang_choices: Vec<(String, String)>,
    recent_targets: Vec<String>,
    selected_lang: usize,
    ed_src: HWND,
    ed_tr: HWND,
    notice: String,
    notice_is_error: bool,
    out: Rc<RefCell<Option<Glossary>>>,
}

impl GlossaryModel {
    fn layout_children(&self, hwnd: HWND, dpi: u32, font: HFONT) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
            let cw = rc.right - rc.left;
            let cw_in = (cw - px(84)).max(200);
            let f_w1 = (cw_in as f32 * 0.34).floor() as i32;
            let f_w2 = (cw_in as f32 * 0.34).floor() as i32;
            let f_x1 = px(42);
            let f_x2 = f_x1 + f_w1 + px(12);
            SendMessageW(self.ed_src, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            SendMessageW(self.ed_tr, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            let _ = MoveWindow(
                self.ed_src,
                f_x1 + px(12),
                px(313),
                (f_w1 - px(24)).max(60),
                px(20),
                true,
            );
            let _ = MoveWindow(
                self.ed_tr,
                f_x2 + px(12),
                px(313),
                (f_w2 - px(24)).max(60),
                px(20),
                true,
            );
        }
    }

    fn apply_form(&mut self) -> bool {
        let src = get_win_text(self.ed_src).trim().to_string();
        let tr = get_win_text(self.ed_tr).trim().to_string();
        if src.is_empty() {
            self.notice = "请输入原文词语。".into();
            self.notice_is_error = true;
            return false;
        }
        if src.chars().count().max(tr.chars().count()) > MAX_TERM_LENGTH
            || src.chars().chain(tr.chars()).any(|ch| (ch as u32) < 32)
        {
            self.notice = "词语长度超限或包含控制字符。".into();
            self.notice_is_error = true;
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
                self.notice = "这个原文词语和目标语言已有条目。".into();
                self.notice_is_error = true;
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
            self.notice = "术语表条目数已达上限。".into();
            self.notice_is_error = true;
            return false;
        }
        self.editing = None;
        set_win_text(self.ed_src, "");
        set_win_text(self.ed_tr, "");
        self.notice.clear();
        self.notice_is_error = false;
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
        let pad_x = 24.0 * sc;
        let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
        let hairline_alpha = if pal.dark { 0.075 } else { 0.065 };

        c.draw_text(
            "术语表与代码保护",
            D2D_RECT_F {
                left: pad_x,
                top: 18.0 * sc,
                right: w - 170.0 * sc,
                bottom: 42.0 * sc,
            },
            16.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        let badge_txt = format!("共 {} 条 · 上限 {MAX_ENTRIES}", self.entries.len());
        let badge_r = D2D_RECT_F {
            left: w - pad_x - 138.0 * sc,
            top: 19.0 * sc,
            right: w - pad_x,
            bottom: 41.0 * sc,
        };
        c.fill_round_rect(badge_r, 11.0 * sc, pal.accent_soft, 1.0);
        c.draw_text(&badge_txt, badge_r, 11.0 * sc, 1, 1, pal.accent_text, false);

        // Card 1: Entries Table/List
        let c1 = D2D_RECT_F {
            left: pad_x,
            top: 54.0 * sc,
            right: w - pad_x,
            bottom: 254.0 * sc,
        };
        c.draw_card(c1, 12.0 * sc, pal.card, pal.border, pal.dark);

        let hdr_h = 36.0 * sc;
        c.draw_line(
            c1.left + 16.0 * sc,
            c1.top + hdr_h,
            c1.right - 16.0 * sc,
            c1.top + hdr_h,
            hairline_rgb,
            hairline_alpha,
            1.0,
        );
        let col1_x = c1.left + 18.0 * sc;
        let col2_x = c1.left + (c1.right - c1.left) * 0.42;
        let col3_x = c1.right - 122.0 * sc;
        c.draw_text(
            "原文词语",
            D2D_RECT_F { left: col1_x, top: c1.top + 2.0 * sc, right: col2_x - 10.0 * sc, bottom: c1.top + hdr_h },
            11.5 * sc,
            1,
            0,
            pal.muted,
            false,
        );
        c.draw_text(
            "固定译法（留空保留原文）",
            D2D_RECT_F { left: col2_x, top: c1.top + 2.0 * sc, right: col3_x - 10.0 * sc, bottom: c1.top + hdr_h },
            11.5 * sc,
            1,
            0,
            pal.muted,
            false,
        );
        c.draw_text(
            "目标语言",
            D2D_RECT_F { left: col3_x, top: c1.top + 2.0 * sc, right: c1.right - 18.0 * sc, bottom: c1.top + hdr_h },
            11.5 * sc,
            1,
            0,
            pal.muted,
            false,
        );

        let body = D2D_RECT_F {
            left: c1.left + 8.0 * sc,
            top: c1.top + hdr_h + 6.0 * sc,
            right: c1.right - 16.0 * sc,
            bottom: c1.bottom - 8.0 * sc,
        };
        self.list
            .set_fixed_rows(self.entries.len(), GLOSSARY_ROW_H_LOGICAL * sc);
        self.list.set_viewport(body);

        if self.entries.is_empty() {
            self.list_scrollbar = None;
            c.draw_text(
                "暂无术语条目 · 在下方输入后添加，或点击左下角「导入…」批量导入",
                body,
                12.0 * sc,
                0,
                1,
                pal.muted,
                false,
            );
        } else {
            c.push_clip(body);
            for i in self.list.visible_range() {
                let e = &self.entries[i];
                let Some(r) = self.list.row_rect(i, 1.5 * sc) else {
                    continue;
                };
                let id = 200 + i as u32;
                let is_sel = self.editing == Some(i);
                if is_sel {
                    c.fill_round_rect(r, 8.0 * sc, pal.accent_soft, 1.0);
                    c.stroke_round_rect(r, 8.0 * sc, pal.border_accent, 0.85, 1.0);
                } else if hover == Some(id) {
                    c.fill_round_rect(r, 8.0 * sc, pal.hover, 1.0);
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
                    top: r.top + (r.bottom - r.top - 22.0 * sc) * 0.5,
                    right: (col3_x + 88.0 * sc).min(r.right - 6.0 * sc),
                    bottom: r.bottom - (r.bottom - r.top - 22.0 * sc) * 0.5,
                };
                c.fill_round_rect(pill, 11.0 * sc, pal.subtle, 1.0);
                c.draw_text(lang_lbl, pill, 10.5 * sc, 0, 1, pal.muted, false);
                if let Some(hit_r) = self.list.row_hit_rect(i, 1.5 * sc) {
                    hits.push(HitBox { id, rect: hit_r, enabled: true });
                }
            }
            c.pop_clip();

            let tr = D2D_RECT_F {
                left: c1.right - 12.0 * sc,
                top: body.top,
                right: c1.right - 3.0 * sc,
                bottom: body.bottom,
            };
            self.list_scrollbar = self.list.scrollbar_metrics(tr, tr, sc);
            if let Some(sb) = self.list_scrollbar {
                c.draw_fluent_scrollbar(
                    sb.track,
                    sb.ratio_top,
                    sb.ratio_size,
                    false,
                    self.dragging_scroll,
                    sc,
                    &pal,
                );
            }
        }

        // Card 2: Entry Editor Form
        let c2 = D2D_RECT_F {
            left: pad_x,
            top: 268.0 * sc,
            right: w - pad_x,
            bottom: 400.0 * sc,
        };
        c.draw_card(c2, 12.0 * sc, pal.card, pal.border, pal.dark);
        let cw_in = c2.right - c2.left - 36.0 * sc;
        let f_w1 = (cw_in * 0.34).floor();
        let f_w2 = (cw_in * 0.34).floor();
        let f_x1 = c2.left + 18.0 * sc;
        let f_x2 = f_x1 + f_w1 + 12.0 * sc;
        let f_x3 = f_x2 + f_w2 + 12.0 * sc;

        c.draw_text("原文", D2D_RECT_F { left: f_x1, top: c2.top + 14.0 * sc, right: f_x1 + f_w1, bottom: c2.top + 32.0 * sc }, 11.5 * sc, 1, 0, pal.muted, false);
        c.draw_text("固定译法（留空保留原文）", D2D_RECT_F { left: f_x2, top: c2.top + 14.0 * sc, right: f_x2 + f_w2, bottom: c2.top + 32.0 * sc }, 11.5 * sc, 1, 0, pal.muted, false);
        c.draw_text("目标语言", D2D_RECT_F { left: f_x3, top: c2.top + 14.0 * sc, right: c2.right - 18.0 * sc, bottom: c2.top + 32.0 * sc }, 11.5 * sc, 1, 0, pal.muted, false);

        draw_input_shell(c, D2D_RECT_F { left: f_x1, top: c2.top + 38.0 * sc, right: f_x1 + f_w1, bottom: c2.top + 72.0 * sc }, sc, &pal);
        draw_input_shell(c, D2D_RECT_F { left: f_x2, top: c2.top + 38.0 * sc, right: f_x2 + f_w2, bottom: c2.top + 72.0 * sc }, sc, &pal);

        let lang_r = D2D_RECT_F {
            left: f_x3,
            top: c2.top + 38.0 * sc,
            right: c2.right - 18.0 * sc,
            bottom: c2.top + 72.0 * sc,
        };
        let lang_label = self
            .lang_choices
            .get(self.selected_lang)
            .map(|(_, l)| l.as_str())
            .unwrap_or("简体中文");
        draw_dropdown_pill(c, lang_r, lang_label, hover == Some(23), pressed == Some(23), sc, &pal);
        hits.push(HitBox { id: 23, rect: lang_r, enabled: true });

        let act_y = c2.top + 84.0 * sc;
        let act_h = 32.0 * sc;
        let b_new = D2D_RECT_F { left: f_x1, top: act_y, right: f_x1 + 74.0 * sc, bottom: act_y + act_h };
        let b_add = D2D_RECT_F { left: b_new.right + 10.0 * sc, top: act_y, right: b_new.right + 10.0 * sc + 104.0 * sc, bottom: act_y + act_h };
        let b_del = D2D_RECT_F { left: b_add.right + 10.0 * sc, top: act_y, right: b_add.right + 10.0 * sc + 90.0 * sc, bottom: act_y + act_h };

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
            left: pad_x,
            top: 414.0 * sc,
            right: w - pad_x,
            bottom: 484.0 * sc,
        };
        c.draw_card(c3, 12.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            "自动保留代码与技术标识",
            D2D_RECT_F { left: c3.left + 18.0 * sc, top: c3.top + 14.0 * sc, right: c3.right - 80.0 * sc, bottom: c3.top + 34.0 * sc },
            13.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "翻译时自动保护行内代码、命令、路径、URL、文件名和 --flags",
            D2D_RECT_F { left: c3.left + 18.0 * sc, top: c3.top + 37.0 * sc, right: c3.right - 80.0 * sc, bottom: c3.top + 56.0 * sc },
            11.2 * sc,
            0,
            0,
            pal.muted,
            false,
        );
        let tog_r = D2D_RECT_F {
            left: c3.right - 18.0 * sc - 42.0 * sc,
            top: c3.top + 25.0 * sc,
            right: c3.right - 18.0 * sc,
            bottom: c3.top + 45.0 * sc,
        };
        c.draw_toggle(tog_r, self.protect_literals, &pal);
        hits.push(HitBox { id: 24, rect: tog_r, enabled: true });

        if !self.notice.is_empty() {
            c.draw_text(
                &self.notice,
                D2D_RECT_F {
                    left: pad_x,
                    top: c3.bottom + 8.0 * sc,
                    right: w - pad_x,
                    bottom: c3.bottom + 26.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                if self.notice_is_error {
                    pal.error
                } else {
                    pal.success
                },
                false,
            );
        }

        // Footer: Left [导入…] [导出…] | Right [取消] [保存术语表]
        let by = h - 50.0 * sc;
        let bh = 34.0 * sc;
        let imp_r = D2D_RECT_F {
            left: pad_x,
            top: by,
            right: pad_x + 80.0 * sc,
            bottom: by + bh,
        };
        let exp_r = D2D_RECT_F {
            left: imp_r.right + 10.0 * sc,
            top: by,
            right: imp_r.right + 10.0 * sc + 80.0 * sc,
            bottom: by + bh,
        };
        let save_r = D2D_RECT_F {
            left: w - pad_x - 106.0 * sc,
            top: by,
            right: w - pad_x,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: save_r.left - 10.0 * sc - 78.0 * sc,
            top: by,
            right: save_r.left - 10.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(imp_r, "导入…", None, BtnStyle::Secondary, hover == Some(33), pressed == Some(33), false, dpi, &pal);
        c.draw_pill_button(exp_r, "导出…", None, BtnStyle::Secondary, hover == Some(34), pressed == Some(34), self.entries.is_empty(), dpi, &pal);
        c.draw_pill_button(cancel_r, "取消", None, BtnStyle::Secondary, hover == Some(2), pressed == Some(2), false, dpi, &pal);
        c.draw_pill_button(save_r, "保存术语表", None, BtnStyle::Primary, hover == Some(1), pressed == Some(1), false, dpi, &pal);
        hits.push(HitBox { id: 33, rect: imp_r, enabled: true });
        hits.push(HitBox { id: 34, rect: exp_r, enabled: !self.entries.is_empty() });
        hits.push(HitBox { id: 2, rect: cancel_r, enabled: true });
        hits.push(HitBox { id: 1, rect: save_r, enabled: true });
    }

    fn on_click(&mut self, hwnd: HWND, id: u32, anchor: D2D_RECT_F, y: f32) -> bool {
        if id >= 200 {
            let idx = self.list.hit_test(y).unwrap_or((id - 200) as usize);
            if let Some(e) = self.entries.get(idx).cloned() {
                self.editing = Some(idx);
                set_win_text(self.ed_src, &e.source);
                set_win_text(self.ed_tr, &e.translation);
                self.selected_lang = self
                    .lang_choices
                    .iter()
                    .position(|(code, _)| *code == e.target)
                    .unwrap_or(0);
                self.notice.clear();
            }
            return false;
        }
        match id {
            23 => {
                let (items, idx_map) = build_glossary_lang_menu(
                    &self.lang_choices,
                    &self.recent_targets,
                    self.selected_lang,
                );
                if let Some(menu_idx) = show_dropdown_menu(hwnd, anchor, &items) {
                    if let Some(Some(choice_idx)) = idx_map.get(menu_idx).copied() {
                        self.selected_lang = choice_idx;
                    }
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
                self.notice.clear();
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
                    self.notice.clear();
                }
                false
            }
            33 => {
                if let Some(src_path) = pick_glossary_import_file(hwnd) {
                    let cur = Glossary {
                        entries: self.entries.clone(),
                        protect_literals: self.protect_literals,
                    };
                    match Glossary::import_file(&src_path, &cur) {
                        Ok(rep) => {
                            self.entries = rep.glossary.entries;
                            self.protect_literals = rep.glossary.protect_literals;
                            self.editing = None;
                            set_win_text(self.ed_src, "");
                            set_win_text(self.ed_tr, "");
                            self.notice = format!(
                                "已导入：新增 {} 条，更新 {} 条，跳过 {} 条。",
                                rep.added, rep.updated, rep.skipped
                            );
                            self.notice_is_error = false;
                        }
                        Err(e) => {
                            self.notice = e;
                            self.notice_is_error = true;
                        }
                    }
                }
                false
            }
            34 => {
                if let Some(dest) = pick_glossary_export_file(hwnd) {
                    let cur = Glossary {
                        entries: self.entries.clone(),
                        protect_literals: self.protect_literals,
                    };
                    match cur.export_file(&dest) {
                        Ok(n) => {
                            self.notice = format!("已导出 {n} 条术语。");
                            self.notice_is_error = false;
                        }
                        Err(e) => {
                            self.notice = e;
                            self.notice_is_error = true;
                        }
                    }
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
        if self.list.contains_wheel_point(x, y, 16.0) {
            let _ = self.list.scroll_wheel_px(delta, 0.45);
            return true;
        }
        false
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        if let Some(sb) = self.list_scrollbar {
            if rect_contains(sb.hit_rect, x, y) {
                self.dragging_scroll = true;
                return self.list.drag_scrollbar_direct(sb.track, y);
            }
        }
        false
    }

    fn on_drag(&mut self, _x: f32, y: f32) -> bool {
        if self.dragging_scroll {
            if let Some(sb) = self.list_scrollbar {
                return self.list.drag_scrollbar_direct(sb.track, y);
            }
        }
        false
    }

    fn on_drag_end(&mut self) {
        self.dragging_scroll = false;
    }

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        let _ = self.apply_form();
        false
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, font: HFONT) {
        self.layout_children(hwnd, dpi, font);
    }
}

fn build_glossary_lang_menu(
    lang_choices: &[(String, String)],
    recent_targets: &[String],
    selected_lang: usize,
) -> (Vec<(String, bool)>, Vec<Option<usize>>) {
    let recent_non_auto: Vec<(&'static str, &'static str)> = recent_target_language_items(recent_targets)
        .into_iter()
        .filter(|&(code, _)| code != "auto")
        .collect();
    let mut items = Vec::with_capacity(lang_choices.len() + recent_non_auto.len() + 1);
    let mut idx_map = Vec::with_capacity(lang_choices.len() + recent_non_auto.len() + 1);

    if let Some((_, all_lbl)) = lang_choices.first() {
        items.push((all_lbl.clone(), selected_lang == 0));
        idx_map.push(Some(0));
    }

    if !recent_non_auto.is_empty() {
        for &(code, label) in &recent_non_auto {
            if let Some(pos) = lang_choices.iter().position(|(c, _)| c == code) {
                items.push((label.to_string(), pos == selected_lang));
                idx_map.push(Some(pos));
            }
        }
        items.push(("---".to_string(), false));
        idx_map.push(None);
    }

    for (pos, (_, lbl)) in lang_choices.iter().enumerate().skip(1) {
        items.push((lbl.clone(), pos == selected_lang));
        idx_map.push(Some(pos));
    }

    (items, idx_map)
}

pub fn open_glossary_dialog(
    owner: HWND,
    current: &Glossary,
    recent_targets: &[String],
    palette: Palette,
) -> Option<Glossary> {
    let result = Rc::new(RefCell::new(None));
    let out = Rc::clone(&result);
    let init_entries = current.entries.clone();
    let protect_init = current.protect_literals;
    let recent_init = recent_targets.to_vec();
    let mut lang_choices = vec![("".to_string(), "全部目标语言".to_string())];
    for &(code, label) in TARGET_LANGUAGES {
        if code != "auto" {
            lang_choices.push((code.to_string(), label.to_string()));
        }
    }

    run_fluent_dialog(owner, "术语表", 700, 616, palette, move |hwnd, dpi, font| {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let cw_in = (cw - px(84)).max(200);
        let f_w1 = (cw_in as f32 * 0.34).floor() as i32;
        let f_w2 = (cw_in as f32 * 0.34).floor() as i32;
        let f_x1 = px(42);
        let f_x2 = f_x1 + f_w1 + px(12);

        let ed_src = create_fluent_edit(
            hwnd,
            "",
            f_x1 + px(12),
            px(313),
            (f_w1 - px(24)).max(60),
            px(20),
            21,
            font,
        );
        let ed_tr = create_fluent_edit(
            hwnd,
            "",
            f_x2 + px(12),
            px(313),
            (f_w2 - px(24)).max(60),
            px(20),
            22,
            font,
        );

        Box::new(GlossaryModel {
            entries: init_entries,
            protect_literals: protect_init,
            editing: None,
            list: ScrollListState::with_fixed_rows(0, GLOSSARY_ROW_H_LOGICAL),
            list_scrollbar: None,
            dragging_scroll: false,
            lang_choices,
            recent_targets: recent_init,
            selected_lang: 1,
            ed_src,
            ed_tr,
            notice: String::new(),
            notice_is_error: false,
            out,
        })
    });
    let val = result.borrow().clone();
    val
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glossary_dialog_virtualized_list_bounds_and_hit_test() {
        let mut list = ScrollListState::with_fixed_rows(MAX_ENTRIES, GLOSSARY_ROW_H_LOGICAL);
        let body = D2D_RECT_F {
            left: 32.0,
            top: 96.0,
            right: 660.0,
            bottom: 246.0,
        };
        list.set_viewport(body);
        assert!(list.has_scrollbar());
        let vis = list.visible_range();
        assert_eq!(vis, 0..5);

        // Drag scrollbar to bottom and verify last entry hit-tests accurately
        let tr = D2D_RECT_F {
            left: 664.0,
            top: body.top,
            right: 673.0,
            bottom: body.bottom,
        };
        assert!(list.drag_scrollbar_direct(tr, tr.bottom));
        let vis_bot = list.visible_range();
        assert_eq!(vis_bot.end, MAX_ENTRIES);
        assert!(vis_bot.len() <= 6);
        let last_r = list.row_rect(MAX_ENTRIES - 1, 1.5).expect("last row rect");
        assert_eq!(
            list.hit_test((last_r.top + last_r.bottom) * 0.5),
            Some(MAX_ENTRIES - 1)
        );
    }
}
