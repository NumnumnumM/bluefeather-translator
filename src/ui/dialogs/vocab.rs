//! Vocabulary Book SM-2 Spaced Repetition Flashcard Review Dialog (`生词本闪卡复习`).
//! Fluent Direct2D modal dialog backed by the dedicated `vocab_cards` table with:
//! - 4-way SRS filter (`待复习` with live due badge / `学习中` / `已掌握` / `全部`)
//! - Live substring search across terms, phonetics, definitions, and payloads
//! - SM-2 4-grade review (`1 重来`, `2 困难`, `3 良好`, `4 简单`) with live interval previews
//! - Ease factor & interval badges, keyboard shortcuts (`Space`, `1`-`4`, `S`, `←`/`→`),
//!   TTS pronunciation playback, and Anki `.tsv` export.

use super::host::{
    create_fluent_edit, draw_input_shell, get_win_text, pick_anki_export_file, rect_contains,
    run_fluent_dialog, set_win_text, FluentDialogModel,
};
use super::message::{show_error, show_info};
use crate::core::history::{
    export_srs_anki_tsv, now_unix_secs, HistoryStore, SrsVocabCard, VocabFilter, VocabSrsStats,
};
use crate::core::languages::language_label;
use crate::core::srs::{format_due_status, format_interval_preview, is_due, ReviewGrade};
use crate::core::word_card::{format_word_card_rich, WordCardData};
use crate::platform::theme::scale_px;
use crate::ui::d2d::{pos_badge_colors, BtnStyle, Canvas, HitBox, IconKind};
use crate::ui::palette::{darken_rgb, lighten_rgb, Palette};
use crate::ui::richedit::RichEditBox;
use windows::core::HSTRING;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_LEFT, VK_MENU, VK_NUMPAD1,
    VK_NUMPAD2, VK_NUMPAD3, VK_NUMPAD4, VK_RETURN, VK_RIGHT, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, KillTimer, MoveWindow, SendMessageW, SetTimer, WM_SETFONT,
};

const ID_DONE: u32 = 1;
const ID_FILTER_DUE: u32 = 10;
const ID_FILTER_LEARNING: u32 = 11;
const ID_FILTER_MASTERED: u32 = 12;
const ID_FILTER_ALL: u32 = 13;
const ID_REVEAL: u32 = 20;
const ID_CLEAR_SEARCH: u32 = 21;
const ID_PREV: u32 = 30;
const ID_SPEAK: u32 = 31;
const ID_NEXT: u32 = 33;
const ID_EXPORT_ANKI: u32 = 34;
const ID_GRADE_AGAIN: u32 = 41;
const ID_GRADE_HARD: u32 = 42;
const ID_GRADE_GOOD: u32 = 43;
const ID_GRADE_EASY: u32 = 44;

const CTRL_ID_SEARCH: u16 = 200;
const TIMER_SEARCH_DEBOUNCE: usize = 301;
const SEARCH_DEBOUNCE_MS: u32 = 120;
const EN_CHANGE: u16 = 0x0300;
const EM_SETCUEBANNER: u32 = 0x1501;

const DEFAULT_HINT: &str = "快捷键：空格 翻转卡片 · 1~4 SM-2 记忆评分 · S 朗读发音 · ← / → 切换词卡";

struct VocabReviewModel {
    store: Option<HistoryStore>,
    filter: VocabFilter,
    search_query: String,
    search_debounce_pending: bool,
    ed_search: HWND,
    cards: Vec<SrsVocabCard>,
    index: usize,
    parsed_card: Option<WordCardData>,
    stats: VocabSrsStats,
    revealed: bool,
    def_box: RichEditBox,
    def_track: Option<D2D_RECT_F>,
    dragging_scroll: bool,
    status: String,
    status_is_error: bool,
    on_speak: Box<dyn Fn(&str)>,
}

impl VocabReviewModel {
    fn layout_children(&self, hwnd: HWND, dpi: u32, font: Option<HFONT>) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;

        if !self.ed_search.0.is_null() {
            let search_right = (cw - px(24) - px(72)).max(px(220));
            unsafe {
                if let Some(f) = font {
                    SendMessageW(self.ed_search, WM_SETFONT, WPARAM(f.0 as usize), LPARAM(1));
                }
                let _ = MoveWindow(
                    self.ed_search,
                    px(36),
                    px(74),
                    (search_right - px(48)).max(120),
                    px(20),
                    true,
                );
            }
        }

        let card_left = px(24);
        let card_right = cw - px(24);
        let card_top = px(112);
        let card_bot = ch - px(156);

        let area_left = card_left + px(22);
        let area_right = card_right - px(22);
        let area_top = card_top + px(136);
        let area_bot = card_bot - px(16);

        let bx = area_left + px(18);
        let by = area_top + px(12);
        let bw = (area_right - area_left - px(36)).max(120);
        let bh = (area_bot - area_top - px(24)).max(60);
        self.def_box.set_bounds(bx, by, bw, bh);
    }

    fn current_card(&self) -> Option<&SrsVocabCard> {
        self.cards.get(self.index)
    }

    fn sync_card_ui(&mut self) {
        if let Some(card) = self.cards.get(self.index) {
            let payload = card.effective_payload();
            let (mut parsed, rich) = format_word_card_rich(&card.term, payload, false, false);
            if parsed.phonetic.is_empty() && !card.phonetic.is_empty() {
                parsed.phonetic = card.phonetic.clone();
            }
            self.parsed_card = Some(parsed);
            self.def_box.set_rich_text(&rich);
            self.def_box.set_visible(self.revealed);
        } else {
            self.parsed_card = None;
            self.def_box.set_plain("");
            self.def_box.set_visible(false);
        }
    }

    fn cancel_search_debounce(&mut self, hwnd: HWND) {
        self.search_debounce_pending = false;
        if !hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_SEARCH_DEBOUNCE);
            }
        }
    }

    fn reload_cards(&mut self, preserve_id: Option<i64>, refresh_stats: bool) {
        let now = now_unix_secs();
        if let Some(ref st) = self.store {
            if refresh_stats {
                self.stats = st.vocab_srs_stats(now);
            }
            match st.list_srs_vocab_cards(self.filter, &self.search_query, now, 2000) {
                Ok(list) => {
                    self.cards = list;
                    if let Some(pid) = preserve_id {
                        if let Some(pos) = self.cards.iter().position(|c| c.id == pid) {
                            self.index = pos;
                        } else if !self.cards.is_empty() {
                            self.index = self.index.min(self.cards.len() - 1);
                            self.revealed = false;
                        } else {
                            self.index = 0;
                            self.revealed = false;
                        }
                    } else {
                        self.index = 0;
                        self.revealed = false;
                    }
                }
                Err(e) => {
                    self.status = e;
                    self.status_is_error = true;
                }
            }
        }
        self.sync_card_ui();
    }

    fn set_filter(&mut self, hwnd: HWND, filter: VocabFilter) {
        if self.filter == filter {
            return;
        }
        self.cancel_search_debounce(hwnd);
        self.filter = filter;
        self.revealed = false;
        self.status = DEFAULT_HINT.into();
        self.status_is_error = false;
        self.reload_cards(None, false);
    }

    fn step_card(&mut self, delta: isize) {
        let len = self.cards.len();
        if len <= 1 {
            return;
        }
        let next = ((self.index as isize + delta).rem_euclid(len as isize)) as usize;
        self.index = next;
        self.revealed = false;
        self.status = DEFAULT_HINT.into();
        self.status_is_error = false;
        self.sync_card_ui();
    }

    fn toggle_reveal(&mut self) {
        if self.cards.is_empty() {
            return;
        }
        self.revealed = !self.revealed;
        self.def_box.set_visible(self.revealed);
    }

    fn rate_current(&mut self, grade: ReviewGrade) {
        let Some(card) = self.cards.get(self.index).cloned() else {
            return;
        };
        if !self.revealed {
            self.revealed = true;
            self.def_box.set_visible(true);
            self.status = "已显示释义，请再次按 1~4 或点击下方评分按钮完成本次记忆评分。".into();
            self.status_is_error = false;
            return;
        }
        let now = now_unix_secs();
        let preview = format_interval_preview(&card.srs, grade, now);
        let updated_opt = if let Some(ref st) = self.store {
            match st.record_vocab_review(card.id, grade, now) {
                Ok(updated) => Some(updated),
                Err(e) => {
                    self.status = e;
                    self.status_is_error = true;
                    return;
                }
            }
        } else {
            let next_srs = crate::core::srs::apply_sm2(&card.srs, grade, now);
            let next_mastered = crate::core::srs::is_mastered(&next_srs);
            let mut next = card.clone();
            next.srs = next_srs;
            next.mastered = next_mastered;
            next.updated_at = now;
            if let Some(slot) = self.cards.get_mut(self.index) {
                *slot = next.clone();
            }
            Some(next)
        };

        if let Some(updated) = updated_opt {
            self.status = format!(
                "「{}」已评为 {} · 下次复习：{}后（难度 {:.2}）",
                short_word(&updated.term, 24),
                grade.label_zh(),
                preview,
                updated.srs.ease_factor
            );
            self.status_is_error = false;
            self.revealed = false;

            if self.store.is_some() {
                // Reload from SQLite (including refreshed deck SRS stats since data changed);
                // if the card left the current filter (e.g. Due queue), keep the same index
                // position so the next due card appears seamlessly.
                let prev_len = self.cards.len();
                let prev_idx = self.index;
                self.reload_cards(None, true);
                if self.cards.len() == prev_len && prev_len > 1 {
                    self.index = (prev_idx + 1) % self.cards.len();
                    self.sync_card_ui();
                } else if !self.cards.is_empty() {
                    self.index = prev_idx.min(self.cards.len() - 1);
                    self.sync_card_ui();
                }
            } else {
                if self.cards.len() > 1 {
                    self.index = (self.index + 1) % self.cards.len();
                }
                self.sync_card_ui();
            }
        }
    }

    fn speak_current(&mut self) {
        if let Some(card) = self.current_card() {
            let word = card.term.trim().to_string();
            if !word.is_empty() {
                (self.on_speak)(&word);
                self.status = format!("正在朗读「{}」…", short_word(&word, 24));
                self.status_is_error = false;
            }
        }
    }

    fn clear_search(&mut self, hwnd: HWND) {
        self.cancel_search_debounce(hwnd);
        if self.search_query.is_empty() {
            return;
        }
        self.search_query.clear();
        if !self.ed_search.0.is_null() {
            set_win_text(self.ed_search, "");
        }
        self.status = DEFAULT_HINT.into();
        self.status_is_error = false;
        self.reload_cards(None, false);
    }

    fn export_anki(&mut self, hwnd: HWND) {
        let now = now_unix_secs();
        let export_cards: Vec<SrsVocabCard> = if !self.cards.is_empty() {
            self.cards.clone()
        } else if let Some(ref st) = self.store {
            st.list_srs_vocab_cards(VocabFilter::All, "", now, 10_000)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if export_cards.is_empty() {
            show_info(hwnd, "导出 Anki", "生词本暂无可导出的词卡。");
            return;
        }
        if let Some(dest) = pick_anki_export_file(hwnd) {
            match export_srs_anki_tsv(&dest, &export_cards) {
                Ok(n) => {
                    self.status = format!("已导出 {n} 张 Anki 闪卡。");
                    self.status_is_error = false;
                    show_info(
                        hwnd,
                        "导出 Anki 成功",
                        &format!(
                            "已导出 {n} 张生词闪卡至：\n{}\n\n在 Anki 中点击「文件 → 导入」，选择制表符（Tab）分隔即可。",
                            dest.display()
                        ),
                    );
                }
                Err(e) => {
                    self.status = e.clone();
                    self.status_is_error = true;
                    show_error(hwnd, "导出 Anki 失败", &e);
                }
            }
        }
    }

    fn search_is_focused(&self) -> bool {
        !self.ed_search.0.is_null() && unsafe { GetFocus() == self.ed_search }
    }
}

fn short_word(s: &str, max_chars: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max_chars {
        format!(
            "{}…",
            flat.chars()
                .take(max_chars.saturating_sub(1))
                .collect::<String>()
        )
    } else {
        flat
    }
}

fn grade_colors(grade: ReviewGrade, pal: &Palette) -> (u32, u32, u32) {
    match grade {
        ReviewGrade::Again => {
            if pal.dark {
                (0x3A1E20, 0x7F2F34, 0xFF6961)
            } else {
                (0xFEECEE, 0xF5B5B2, 0xC92A2A)
            }
        }
        ReviewGrade::Hard => {
            if pal.dark {
                (0x3A2C16, 0x8A5D1E, 0xFFB340)
            } else {
                (0xFFF4E0, 0xF4CF8E, 0xB45309)
            }
        }
        ReviewGrade::Good => (pal.accent_soft, pal.border_accent, pal.accent_text),
        ReviewGrade::Easy => {
            if pal.dark {
                (0x163327, 0x246B45, pal.success)
            } else {
                (0xDCFCE7, 0x9BE0B4, 0x15803D)
            }
        }
    }
}

impl FluentDialogModel for VocabReviewModel {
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
        let now = now_unix_secs();
        let pad_x = 24.0 * sc;
        let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
        let hairline_alpha = if pal.dark { 0.075 } else { 0.065 };

        // --- Header: Title + Live Due/Mastery Counter Pill + 4-Way SRS Filter ---
        c.draw_text(
            "生词本闪卡复习",
            D2D_RECT_F {
                left: pad_x,
                top: 14.0 * sc,
                right: 162.0 * sc,
                bottom: 44.0 * sc,
            },
            16.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );

        let seg_w = 336.0 * sc;
        let seg_r = D2D_RECT_F {
            left: w - pad_x - seg_w,
            top: 14.0 * sc,
            right: w - pad_x,
            bottom: 46.0 * sc,
        };

        let all_done = self.stats.total > 0 && self.stats.due_now == 0;
        let (counter_bg, counter_fg, counter_txt) = if self.stats.total == 0 {
            (pal.subtle, pal.muted, "共 0 张词卡".to_string())
        } else if all_done {
            (
                if pal.dark { 0x163327 } else { 0xDCFCE7 },
                pal.success,
                format!(
                    "今日已完成 · 已掌握 {} / {}",
                    self.stats.mastered, self.stats.total
                ),
            )
        } else {
            (
                pal.accent_soft,
                pal.accent_text,
                format!(
                    "待复习 {} · 已掌握 {} / {}",
                    self.stats.due_now, self.stats.mastered, self.stats.total
                ),
            )
        };
        let counter_r = D2D_RECT_F {
            left: 168.0 * sc,
            top: 18.0 * sc,
            right: (seg_r.left - 12.0 * sc).max(290.0 * sc),
            bottom: 42.0 * sc,
        };
        c.fill_round_rect(counter_r, 12.0 * sc, counter_bg, 1.0);
        c.draw_text(
            &counter_txt,
            counter_r,
            11.2 * sc,
            1,
            1,
            counter_fg,
            false,
        );

        // 4-way SRS segmented tabs (`待复习` / `学习中` / `已掌握` / `全部`)
        c.fill_round_rect(seg_r, 16.0 * sc, pal.subtle, 1.0);
        c.stroke_round_rect(seg_r, 16.0 * sc, pal.border, 1.0, 1.0);

        let due_label = if self.stats.due_now > 99 {
            "待复习 99+".to_string()
        } else if self.stats.due_now > 0 {
            format!("待复习 {}", self.stats.due_now)
        } else {
            "待复习".to_string()
        };
        let filters = [
            (ID_FILTER_DUE, VocabFilter::Due, due_label.as_str()),
            (ID_FILTER_LEARNING, VocabFilter::Learning, "学习中"),
            (ID_FILTER_MASTERED, VocabFilter::Mastered, "已掌握"),
            (ID_FILTER_ALL, VocabFilter::All, "全部"),
        ];
        let pill_pad = 3.0 * sc;
        let each_w = (seg_w - pill_pad * 2.0) / 4.0;
        for (idx, (fid, fval, label)) in filters.iter().enumerate() {
            let pr = D2D_RECT_F {
                left: seg_r.left + pill_pad + (idx as f32) * each_w,
                top: seg_r.top + pill_pad,
                right: seg_r.left + pill_pad + ((idx + 1) as f32) * each_w,
                bottom: seg_r.bottom - pill_pad,
            };
            let active = self.filter == *fval;
            let is_hov = hover == Some(*fid);
            let is_prs = pressed == Some(*fid);
            if active {
                c.fill_round_rect(pr, 13.0 * sc, pal.accent, 1.0);
            } else if is_prs {
                c.fill_round_rect(pr, 13.0 * sc, pal.pressed, 1.0);
            } else if is_hov {
                c.fill_round_rect(pr, 13.0 * sc, pal.hover, 1.0);
            }
            c.draw_text(
                label,
                pr,
                11.0 * sc,
                if active { 1 } else { 0 },
                1,
                if active { pal.accent_ink } else { pal.ink },
                false,
            );
            hits.push(HitBox {
                id: *fid,
                rect: pr,
                enabled: true,
            });
        }

        // Mastery progress bar
        let prog_r = D2D_RECT_F {
            left: pad_x,
            top: 54.0 * sc,
            right: w - pad_x,
            bottom: 60.0 * sc,
        };
        c.fill_round_rect(prog_r, 3.0 * sc, pal.subtle, 1.0);
        if self.stats.total > 0 && self.stats.mastered > 0 {
            let frac = (self.stats.mastered as f32 / self.stats.total as f32).clamp(0.0, 1.0);
            let fill_w = ((prog_r.right - prog_r.left) * frac).max(6.0 * sc);
            let all_mastered = self.stats.mastered >= self.stats.total;
            c.fill_round_rect(
                D2D_RECT_F {
                    left: prog_r.left,
                    top: prog_r.top,
                    right: (prog_r.left + fill_w).min(prog_r.right),
                    bottom: prog_r.bottom,
                },
                3.0 * sc,
                if all_mastered { pal.success } else { pal.accent },
                1.0,
            );
        }

        // --- Search Bar Row ---
        let search_top = 68.0 * sc;
        let search_bot = 100.0 * sc;
        let clear_w = 64.0 * sc;
        let search_right = (w - pad_x - clear_w - 8.0 * sc).max(220.0 * sc);
        draw_input_shell(
            c,
            D2D_RECT_F {
                left: pad_x,
                top: search_top,
                right: search_right,
                bottom: search_bot,
            },
            sc,
            &pal,
        );
        let clear_r = D2D_RECT_F {
            left: search_right + 8.0 * sc,
            top: search_top,
            right: w - pad_x,
            bottom: search_bot,
        };
        let has_search = !self.search_query.trim().is_empty();
        c.draw_pill_button(
            clear_r,
            "清除",
            None,
            BtnStyle::Secondary,
            hover == Some(ID_CLEAR_SEARCH),
            pressed == Some(ID_CLEAR_SEARCH),
            !has_search,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: ID_CLEAR_SEARCH,
            rect: clear_r,
            enabled: has_search,
        });

        // --- Center Elevated Fluent Flashcard ---
        let card_r = D2D_RECT_F {
            left: pad_x,
            top: 112.0 * sc,
            right: w - pad_x,
            bottom: h - 156.0 * sc,
        };
        let cur_mastered = self.current_card().is_some_and(|c| c.mastered);
        let card_border = if cur_mastered {
            pal.success
        } else {
            pal.border
        };
        c.draw_card(card_r, 14.0 * sc, pal.card, card_border, pal.dark);

        if let Some(card) = self.cards.get(self.index).cloned() {
            // Top meta strip inside card: language, SRS status, interval badge, ease badge
            let meta_y = card_r.top + 16.0 * sc;
            let meta_h = 24.0 * sc;
            let mut mx = card_r.left + 22.0 * sc;

            let lang_lbl = language_label(&card.target_lang).unwrap_or(&card.target_lang);
            let lang_w = ((lang_lbl.chars().count() as f32) * 10.5 + 24.0).clamp(58.0, 96.0) * sc;
            let lang_r = D2D_RECT_F {
                left: mx,
                top: meta_y,
                right: mx + lang_w,
                bottom: meta_y + meta_h,
            };
            c.fill_round_rect(lang_r, 12.0 * sc, pal.subtle, 1.0);
            c.draw_text(lang_lbl, lang_r, 11.0 * sc, 1, 1, pal.muted, false);
            mx = lang_r.right + 8.0 * sc;

            let (st_bg, st_fg, st_txt) = if card.mastered {
                (
                    if pal.dark { 0x163327 } else { 0xDCFCE7 },
                    pal.success,
                    "已掌握".to_string(),
                )
            } else if is_due(&card.srs, now) {
                (pal.accent_soft, pal.accent_text, format_due_status(&card.srs, now))
            } else {
                (pal.subtle, pal.muted, format_due_status(&card.srs, now))
            };
            let st_w = ((st_txt.chars().count() as f32) * 10.0 + 24.0).clamp(56.0, 108.0) * sc;
            let state_r = D2D_RECT_F {
                left: mx,
                top: meta_y,
                right: mx + st_w,
                bottom: meta_y + meta_h,
            };
            c.fill_round_rect(state_r, 12.0 * sc, st_bg, 1.0);
            c.draw_text(&st_txt, state_r, 11.0 * sc, 1, 1, st_fg, false);
            mx = state_r.right + 8.0 * sc;

            // SM-2 interval badge
            let ivl_txt = if card.srs.interval_days > 0 {
                format!("间隔 {}天", card.srs.interval_days)
            } else if card.srs.lapses > 0 {
                format!("重学 · 遗忘{}", card.srs.lapses)
            } else {
                "首次复习".to_string()
            };
            let ivl_w = ((ivl_txt.chars().count() as f32) * 8.5 + 22.0).clamp(64.0, 118.0) * sc;
            let ivl_r = D2D_RECT_F {
                left: mx,
                top: meta_y,
                right: mx + ivl_w,
                bottom: meta_y + meta_h,
            };
            c.fill_round_rect(ivl_r, 12.0 * sc, pal.subtle, 1.0);
            c.draw_text(&ivl_txt, ivl_r, 10.5 * sc, 1, 1, pal.muted, false);
            mx = ivl_r.right + 8.0 * sc;

            // SM-2 ease factor badge
            let ef_txt = format!("EF {:.2}", card.srs.ease_factor);
            let ef_w = 64.0 * sc;
            let ef_r = D2D_RECT_F {
                left: mx,
                top: meta_y,
                right: mx + ef_w,
                bottom: meta_y + meta_h,
            };
            c.fill_round_rect(ef_r, 12.0 * sc, pal.subtle, 1.0);
            c.draw_text(&ef_txt, ef_r, 10.5 * sc, 1, 1, pal.muted, false);

            let pos_txt = format!("第 {} / {} 张", self.index + 1, self.cards.len());
            let right_lim = if self.revealed {
                let hide_r = D2D_RECT_F {
                    left: card_r.right - 22.0 * sc - 76.0 * sc,
                    top: meta_y,
                    right: card_r.right - 22.0 * sc,
                    bottom: meta_y + meta_h,
                };
                c.draw_pill_button(
                    hide_r,
                    "隐藏释义",
                    None,
                    BtnStyle::Borderless,
                    hover == Some(ID_REVEAL),
                    pressed == Some(ID_REVEAL),
                    false,
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: ID_REVEAL,
                    rect: hide_r,
                    enabled: true,
                });
                hide_r.left - 8.0 * sc
            } else {
                card_r.right - 22.0 * sc
            };
            if ef_r.right + 10.0 * sc < right_lim {
                c.draw_text(
                    &pos_txt,
                    D2D_RECT_F {
                        left: ef_r.right + 10.0 * sc,
                        top: meta_y,
                        right: right_lim,
                        bottom: meta_y + meta_h,
                    },
                    11.5 * sc,
                    0,
                    2,
                    pal.muted,
                    false,
                );
            }

            // Prominent large bold DirectWrite word/phrase + structured IPA/lemma/POS strip
            let fallback_parsed = WordCardData::default();
            let parsed = self.parsed_card.as_ref().unwrap_or(&fallback_parsed);
            let word_clean = card.term.split_whitespace().collect::<Vec<_>>().join(" ");
            let char_cnt = word_clean.chars().count();
            let has_meta = !parsed.phonetic.is_empty()
                || !parsed.lemma.is_empty()
                || !parsed.unique_pos_tags().is_empty();
            let word_sz = if char_cnt <= 18 {
                if has_meta { 27.0 * sc } else { 33.0 * sc }
            } else if char_cnt <= 30 {
                22.0 * sc
            } else if char_cnt <= 46 {
                18.5 * sc
            } else {
                15.5 * sc
            };
            let word_bot = if has_meta {
                card_r.top + 92.0 * sc
            } else {
                card_r.top + 114.0 * sc
            };
            c.draw_text(
                &word_clean,
                D2D_RECT_F {
                    left: card_r.left + 26.0 * sc,
                    top: card_r.top + 44.0 * sc,
                    right: card_r.right - 26.0 * sc,
                    bottom: word_bot,
                },
                word_sz,
                2,
                1,
                pal.ink,
                false,
            );

            if has_meta {
                let row_y = card_r.top + 94.0 * sc;
                let row_h = 22.0 * sc;
                let pos_tags = parsed.unique_pos_tags();
                let mut total_w = 0.0f32;
                let lemma_txt = if !parsed.lemma.is_empty() {
                    format!("→ {}", parsed.lemma)
                } else {
                    String::new()
                };
                let ph_w = if !parsed.phonetic.is_empty() {
                    ((parsed.phonetic.chars().count() as f32) * 7.6 + 10.0).clamp(44.0, 180.0) * sc
                } else {
                    0.0
                };
                let lem_w = if !lemma_txt.is_empty() {
                    ((lemma_txt.chars().count() as f32) * 7.4 + 10.0).clamp(44.0, 160.0) * sc
                } else {
                    0.0
                };
                if ph_w > 0.0 {
                    total_w += ph_w;
                }
                if lem_w > 0.0 {
                    if total_w > 0.0 {
                        total_w += 8.0 * sc;
                    }
                    total_w += lem_w;
                }
                let mut pos_widths = Vec::new();
                for p in &pos_tags {
                    let pw = ((p.chars().count() as f32) * 7.2 + 16.0).clamp(30.0, 64.0) * sc;
                    if total_w > 0.0 {
                        total_w += 6.0 * sc;
                    }
                    total_w += pw;
                    pos_widths.push(pw);
                }
                let mut px_cur =
                    ((card_r.left + card_r.right - total_w) * 0.5).max(card_r.left + 20.0 * sc);
                if ph_w > 0.0 {
                    c.draw_text(
                        &parsed.phonetic,
                        D2D_RECT_F {
                            left: px_cur,
                            top: row_y,
                            right: px_cur + ph_w,
                            bottom: row_y + row_h,
                        },
                        12.0 * sc,
                        1,
                        1,
                        pal.accent_text,
                        false,
                    );
                    px_cur += ph_w + 8.0 * sc;
                }
                if lem_w > 0.0 {
                    c.draw_text(
                        &lemma_txt,
                        D2D_RECT_F {
                            left: px_cur,
                            top: row_y,
                            right: px_cur + lem_w,
                            bottom: row_y + row_h,
                        },
                        11.5 * sc,
                        1,
                        1,
                        pal.muted,
                        false,
                    );
                    px_cur += lem_w + 6.0 * sc;
                }
                for (p, pw) in pos_tags.iter().zip(pos_widths.iter()) {
                    if px_cur + pw > card_r.right - 20.0 * sc {
                        break;
                    }
                    let (bg, br, fg) = pos_badge_colors(p, pal.dark);
                    c.draw_tag_pill(
                        D2D_RECT_F {
                            left: px_cur,
                            top: row_y + 1.0 * sc,
                            right: px_cur + *pw,
                            bottom: row_y + row_h - 1.0 * sc,
                        },
                        p,
                        bg,
                        Some(br),
                        fg,
                        10.5 * sc,
                        true,
                        5.5 * sc,
                    );
                    px_cur += *pw + 6.0 * sc;
                }
            }

            c.draw_line(
                card_r.left + 22.0 * sc,
                card_r.top + 124.0 * sc,
                card_r.right - 22.0 * sc,
                card_r.top + 124.0 * sc,
                hairline_rgb,
                hairline_alpha,
                1.0,
            );

            // Definition panel: masked prompt OR revealed RichEdit with Fluent overlay scrollbar
            let def_area = D2D_RECT_F {
                left: card_r.left + 22.0 * sc,
                top: card_r.top + 136.0 * sc,
                right: card_r.right - 22.0 * sc,
                bottom: card_r.bottom - 16.0 * sc,
            };

            if !self.revealed {
                self.def_track = None;
                c.fill_round_rect(def_area, 10.0 * sc, pal.subtle, 1.0);
                c.stroke_round_rect(def_area, 10.0 * sc, pal.border, 0.85, 1.0);

                let bar_w = (def_area.right - def_area.left - 80.0 * sc).max(80.0 * sc);
                let cx = (def_area.left + def_area.right) * 0.5;
                let cy = (def_area.top + def_area.bottom) * 0.5;
                let bar_widths = [bar_w * 0.72, bar_w * 0.88, bar_w * 0.54];
                for (k, bw) in bar_widths.iter().enumerate() {
                    let by = cy - 42.0 * sc + (k as f32) * 34.0 * sc;
                    if by > def_area.top + 12.0 * sc && by + 10.0 * sc < def_area.bottom - 12.0 * sc
                    {
                        c.fill_round_rect(
                            D2D_RECT_F {
                                left: cx - *bw * 0.5,
                                top: by,
                                right: cx + *bw * 0.5,
                                bottom: by + 10.0 * sc,
                            },
                            5.0 * sc,
                            pal.border,
                            if pal.dark { 0.32 } else { 0.48 },
                        );
                    }
                }

                let btn_w = 216.0 * sc;
                let btn_h = 38.0 * sc;
                let rev_r = D2D_RECT_F {
                    left: cx - btn_w * 0.5,
                    top: cy - btn_h * 0.5,
                    right: cx + btn_w * 0.5,
                    bottom: cy + btn_h * 0.5,
                };
                c.draw_pill_button(
                    rev_r,
                    "点击显示释义（空格）",
                    None,
                    BtnStyle::SoftAccent,
                    hover == Some(ID_REVEAL),
                    pressed == Some(ID_REVEAL),
                    false,
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: ID_REVEAL,
                    rect: def_area,
                    enabled: true,
                });
            } else {
                c.fill_round_rect(def_area, 10.0 * sc, pal.card_result, 1.0);
                c.stroke_round_rect(def_area, 10.0 * sc, pal.border, 1.0, 1.0);
                if let Some(ss) = self.def_box.scroll_state() {
                    let tr = D2D_RECT_F {
                        left: def_area.right - 10.0 * sc,
                        top: def_area.top + 8.0 * sc,
                        right: def_area.right - 2.0 * sc,
                        bottom: def_area.bottom - 8.0 * sc,
                    };
                    self.def_track = Some(tr);
                    c.draw_fluent_scrollbar(
                        tr,
                        ss.ratio_top,
                        ss.ratio_size,
                        false,
                        self.dragging_scroll,
                        sc,
                        &pal,
                    );
                } else {
                    self.def_track = None;
                }
            }

            // --- SM-2 4-Grade Rating Bar (below card, above status line) ---
            let rate_top = h - 144.0 * sc;
            let rate_bot = h - 90.0 * sc;
            if self.revealed {
                let gap = 10.0 * sc;
                let pill_w = ((w - pad_x * 2.0) - gap * 3.0) / 4.0;
                let grade_items = [
                    (ID_GRADE_AGAIN, ReviewGrade::Again),
                    (ID_GRADE_HARD, ReviewGrade::Hard),
                    (ID_GRADE_GOOD, ReviewGrade::Good),
                    (ID_GRADE_EASY, ReviewGrade::Easy),
                ];
                for (idx, (gid, grade)) in grade_items.iter().enumerate() {
                    let gx = pad_x + (idx as f32) * (pill_w + gap);
                    let gr = D2D_RECT_F {
                        left: gx,
                        top: rate_top,
                        right: gx + pill_w,
                        bottom: rate_bot,
                    };
                    let (base_bg, border_rgb, fg_rgb) = grade_colors(*grade, &pal);
                    let fill_rgb = if pressed == Some(*gid) {
                        if pal.dark {
                            lighten_rgb(base_bg, 0.16)
                        } else {
                            darken_rgb(base_bg, 0.08)
                        }
                    } else if hover == Some(*gid) {
                        if pal.dark {
                            lighten_rgb(base_bg, 0.09)
                        } else {
                            darken_rgb(base_bg, 0.04)
                        }
                    } else {
                        base_bg
                    };
                    c.fill_round_rect(gr, 10.0 * sc, fill_rgb, 1.0);
                    c.stroke_round_rect(gr, 10.0 * sc, border_rgb, 1.0, 1.0);

                    let title_lbl = format!("{}  {}", grade.shortcut_key(), grade.label_zh());
                    let prev_lbl = format_interval_preview(&card.srs, *grade, now);
                    c.draw_text(
                        &title_lbl,
                        D2D_RECT_F {
                            left: gr.left + 6.0 * sc,
                            top: gr.top + 6.0 * sc,
                            right: gr.right - 6.0 * sc,
                            bottom: gr.top + 28.0 * sc,
                        },
                        13.0 * sc,
                        2,
                        1,
                        fg_rgb,
                        false,
                    );
                    c.draw_text(
                        &prev_lbl,
                        D2D_RECT_F {
                            left: gr.left + 6.0 * sc,
                            top: gr.top + 28.0 * sc,
                            right: gr.right - 6.0 * sc,
                            bottom: gr.bottom - 5.0 * sc,
                        },
                        11.0 * sc,
                        1,
                        1,
                        pal.muted,
                        false,
                    );
                    hits.push(HitBox {
                        id: *gid,
                        rect: gr,
                        enabled: true,
                    });
                }
            } else {
                let prompt_r = D2D_RECT_F {
                    left: pad_x,
                    top: rate_top + 6.0 * sc,
                    right: w - pad_x,
                    bottom: rate_bot - 6.0 * sc,
                };
                c.fill_round_rect(prompt_r, 10.0 * sc, pal.subtle, 0.85);
                c.stroke_round_rect(prompt_r, 10.0 * sc, pal.border, 0.7, 1.0);
                c.draw_text(
                    "按 空格 键翻转卡片查看释义，再按 1（重来）/ 2（困难）/ 3（良好）/ 4（简单）安排下次复习",
                    prompt_r,
                    11.5 * sc,
                    0,
                    1,
                    pal.muted,
                    false,
                );
                hits.push(HitBox {
                    id: ID_REVEAL,
                    rect: prompt_r,
                    enabled: true,
                });
            }
        } else {
            self.def_track = None;
            let cx = (card_r.left + card_r.right) * 0.5;
            let cy = (card_r.top + card_r.bottom) * 0.5;
            c.draw_icon(
                IconKind::Book,
                D2D_RECT_F {
                    left: cx - 22.0 * sc,
                    top: cy - 58.0 * sc,
                    right: cx + 22.0 * sc,
                    bottom: cy - 14.0 * sc,
                },
                pal.muted,
            );
            let (headline, sub) = if !self.search_query.trim().is_empty() {
                (
                    "未找到匹配的生词卡",
                    "请尝试更换关键词，或点击右上角「清除」恢复完整词表。",
                )
            } else if self.stats.total == 0 {
                (
                    "生词本暂无词卡",
                    "在主窗口或划词悬浮窗中查词或收藏短语后，词卡会自动收录到这里。",
                )
            } else if self.filter == VocabFilter::Due {
                (
                    "今日待复习词卡已全部完成！",
                    "可以切换到上方「学习中」或「全部」继续巩固，或导出至 Anki。",
                )
            } else if self.filter == VocabFilter::Learning {
                (
                    "太棒了！所有词卡均已进入已掌握状态",
                    "可以切换到「已掌握」或「全部」随时抽查巩固。",
                )
            } else {
                (
                    "还没有达到「已掌握」的词卡",
                    "通过 SM-2 间隔重复复习使间隔达到 21 天以上，词卡会自动晋升为已掌握。",
                )
            };
            c.draw_text(
                headline,
                D2D_RECT_F {
                    left: card_r.left + 24.0 * sc,
                    top: cy - 4.0 * sc,
                    right: card_r.right - 24.0 * sc,
                    bottom: cy + 26.0 * sc,
                },
                15.0 * sc,
                2,
                1,
                pal.ink,
                false,
            );
            c.draw_text(
                sub,
                D2D_RECT_F {
                    left: card_r.left + 32.0 * sc,
                    top: cy + 28.0 * sc,
                    right: card_r.right - 32.0 * sc,
                    bottom: cy + 56.0 * sc,
                },
                12.0 * sc,
                0,
                1,
                pal.muted,
                false,
            );
        }

        // --- Status / Shortcut Hint ---
        c.draw_text(
            &self.status,
            D2D_RECT_F {
                left: pad_x,
                top: h - 82.0 * sc,
                right: w - pad_x,
                bottom: h - 60.0 * sc,
            },
            11.0 * sc,
            0,
            0,
            if self.status_is_error {
                pal.error
            } else {
                pal.muted
            },
            false,
        );

        // --- Bottom Action Bar ---
        let by = h - 52.0 * sc;
        let bh = 34.0 * sc;
        let has_card = self.current_card().is_some();
        let can_step = self.cards.len() > 1;
        let has_any_vocab = self.stats.total > 0 || !self.cards.is_empty();

        let b_prev = D2D_RECT_F {
            left: pad_x,
            top: by,
            right: pad_x + 74.0 * sc,
            bottom: by + bh,
        };
        let b_speak = D2D_RECT_F {
            left: b_prev.right + 10.0 * sc,
            top: by,
            right: b_prev.right + 10.0 * sc + 92.0 * sc,
            bottom: by + bh,
        };
        let b_next = D2D_RECT_F {
            left: b_speak.right + 10.0 * sc,
            top: by,
            right: b_speak.right + 10.0 * sc + 74.0 * sc,
            bottom: by + bh,
        };

        let b_done = D2D_RECT_F {
            left: w - pad_x - 78.0 * sc,
            top: by,
            right: w - pad_x,
            bottom: by + bh,
        };
        let b_anki = D2D_RECT_F {
            left: b_done.left - 10.0 * sc - 138.0 * sc,
            top: by,
            right: b_done.left - 10.0 * sc,
            bottom: by + bh,
        };

        c.draw_pill_button(
            b_prev,
            "上一词",
            None,
            BtnStyle::Secondary,
            hover == Some(ID_PREV),
            pressed == Some(ID_PREV),
            !can_step,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            b_speak,
            "朗读 (S)",
            Some(IconKind::Speaker),
            BtnStyle::Secondary,
            hover == Some(ID_SPEAK),
            pressed == Some(ID_SPEAK),
            !has_card,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            b_next,
            "下一词",
            None,
            BtnStyle::Secondary,
            hover == Some(ID_NEXT),
            pressed == Some(ID_NEXT),
            !can_step,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            b_anki,
            "导出 Anki (.tsv)",
            Some(IconKind::Book),
            BtnStyle::Secondary,
            hover == Some(ID_EXPORT_ANKI),
            pressed == Some(ID_EXPORT_ANKI),
            !has_any_vocab,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            b_done,
            "完成",
            None,
            BtnStyle::Primary,
            hover == Some(ID_DONE),
            pressed == Some(ID_DONE),
            false,
            dpi,
            &pal,
        );

        hits.push(HitBox {
            id: ID_PREV,
            rect: b_prev,
            enabled: can_step,
        });
        hits.push(HitBox {
            id: ID_SPEAK,
            rect: b_speak,
            enabled: has_card,
        });
        hits.push(HitBox {
            id: ID_NEXT,
            rect: b_next,
            enabled: can_step,
        });
        hits.push(HitBox {
            id: ID_EXPORT_ANKI,
            rect: b_anki,
            enabled: has_any_vocab,
        });
        hits.push(HitBox {
            id: ID_DONE,
            rect: b_done,
            enabled: true,
        });
    }

    fn on_click(&mut self, hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        // Return focus to dialog canvas after clicking any button so keyboard shortcuts work immediately.
        if self.search_is_focused() {
            unsafe {
                let _ = SetFocus(hwnd);
            }
        }
        match id {
            ID_DONE => return true,
            ID_FILTER_DUE => self.set_filter(hwnd, VocabFilter::Due),
            ID_FILTER_LEARNING => self.set_filter(hwnd, VocabFilter::Learning),
            ID_FILTER_MASTERED => self.set_filter(hwnd, VocabFilter::Mastered),
            ID_FILTER_ALL => self.set_filter(hwnd, VocabFilter::All),
            ID_CLEAR_SEARCH => self.clear_search(hwnd),
            ID_REVEAL => self.toggle_reveal(),
            ID_PREV => self.step_card(-1),
            ID_NEXT => self.step_card(1),
            ID_SPEAK => self.speak_current(),
            ID_GRADE_AGAIN => self.rate_current(ReviewGrade::Again),
            ID_GRADE_HARD => self.rate_current(ReviewGrade::Hard),
            ID_GRADE_GOOD => self.rate_current(ReviewGrade::Good),
            ID_GRADE_EASY => self.rate_current(ReviewGrade::Easy),
            ID_EXPORT_ANKI => self.export_anki(hwnd),
            _ => {}
        }
        false
    }

    fn on_command(&mut self, hwnd: HWND, ctrl_id: u16, notify_code: u16) -> bool {
        if ctrl_id == CTRL_ID_SEARCH && notify_code == EN_CHANGE && !self.ed_search.0.is_null() {
            let next_q = get_win_text(self.ed_search);
            if next_q != self.search_query {
                let clear_btn_toggled =
                    self.search_query.trim().is_empty() != next_q.trim().is_empty();
                self.search_query = next_q;
                self.revealed = false;
                self.search_debounce_pending = true;
                if !hwnd.0.is_null() {
                    unsafe {
                        let _ = SetTimer(hwnd, TIMER_SEARCH_DEBOUNCE, SEARCH_DEBOUNCE_MS, None);
                    }
                }
                return clear_btn_toggled;
            }
        }
        false
    }

    fn on_timer(&mut self, hwnd: HWND) -> bool {
        if !self.search_debounce_pending {
            return false;
        }
        self.cancel_search_debounce(hwnd);
        // Search typing does not mutate deck totals; skip full-table `vocab_srs_stats`.
        self.reload_cards(None, false);
        true
    }

    fn on_key_down(&mut self, hwnd: HWND, vk: u32) -> (bool, bool) {
        if self.search_is_focused() {
            if vk == VK_RETURN.0 as u32 {
                if self.search_debounce_pending {
                    self.cancel_search_debounce(hwnd);
                    self.reload_cards(None, false);
                }
                unsafe {
                    let _ = SetFocus(hwnd);
                }
                return (true, false);
            }
            if vk == VK_ESCAPE.0 as u32 {
                if !self.search_query.is_empty() {
                    self.clear_search(hwnd);
                }
                unsafe {
                    let _ = SetFocus(hwnd);
                }
                return (true, false);
            }
            return (false, false);
        }

        let ctrl_or_alt = unsafe {
            GetKeyState(VK_CONTROL.0 as i32) < 0 || GetKeyState(VK_MENU.0 as i32) < 0
        };
        if ctrl_or_alt {
            return (false, false);
        }
        if vk == VK_SPACE.0 as u32 {
            self.toggle_reveal();
            return (true, false);
        }
        if vk == VK_LEFT.0 as u32 {
            self.step_card(-1);
            return (true, false);
        }
        if vk == VK_RIGHT.0 as u32 {
            self.step_card(1);
            return (true, false);
        }
        if vk == b'S' as u32 {
            self.speak_current();
            return (true, false);
        }
        if vk == b'1' as u32 || vk == VK_NUMPAD1.0 as u32 {
            self.rate_current(ReviewGrade::Again);
            return (true, false);
        }
        if vk == b'2' as u32 || vk == VK_NUMPAD2.0 as u32 {
            self.rate_current(ReviewGrade::Hard);
            return (true, false);
        }
        if vk == b'3' as u32 || vk == VK_NUMPAD3.0 as u32 {
            self.rate_current(ReviewGrade::Good);
            return (true, false);
        }
        if vk == b'4' as u32 || vk == VK_NUMPAD4.0 as u32 {
            self.rate_current(ReviewGrade::Easy);
            return (true, false);
        }
        (false, false)
    }

    fn on_wheel(&mut self, delta: i32, _x: f32, _y: f32) -> bool {
        if self.revealed {
            return self.def_box.scroll_by_wheel(delta);
        }
        false
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        if let Some(tr) = self.def_track {
            if rect_contains(tr, x, y) {
                self.dragging_scroll = true;
                let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                self.def_box.scroll_to_fraction(frac);
                return true;
            }
        }
        false
    }

    fn on_drag(&mut self, _x: f32, y: f32) -> bool {
        if self.dragging_scroll {
            if let Some(tr) = self.def_track {
                let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                self.def_box.scroll_to_fraction(frac);
                return true;
            }
        }
        false
    }

    fn on_drag_end(&mut self) {
        self.dragging_scroll = false;
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, font: HFONT) {
        self.layout_children(hwnd, dpi, Some(font));
    }
}

pub fn open_vocab_review_dialog<F>(
    owner: HWND,
    store: &HistoryStore,
    palette: Palette,
    on_speak: F,
) where
    F: Fn(&str) + 'static,
{
    let now = now_unix_secs();
    let init_stats = store.vocab_srs_stats(now);
    let initial_filter = if init_stats.due_now > 0 {
        VocabFilter::Due
    } else if init_stats.learning > 0 {
        VocabFilter::Learning
    } else {
        VocabFilter::All
    };
    let fallback_cards = store
        .list_srs_vocab_cards(initial_filter, "", now, 2000)
        .unwrap_or_default();
    // Share the caller's single process-wide HistoryStore (Arc-backed) instead of opening
    // a second SQLite connection, preventing cache/counter divergence.
    let live_store = Some(store.clone());
    let speak_cb: Box<dyn Fn(&str)> = Box::new(on_speak);

    run_fluent_dialog(
        owner,
        "生词本闪卡复习",
        820,
        650,
        palette,
        move |hwnd, dpi, font| {
            let px = |v| scale_px(v, dpi);
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
            }
            let cw = rc.right - rc.left;
            let search_right = (cw - px(24) - px(72)).max(px(220));
            let ed_search = create_fluent_edit(
                hwnd,
                "",
                px(36),
                px(74),
                (search_right - px(48)).max(120),
                px(20),
                usize::from(CTRL_ID_SEARCH),
                font,
            );
            let cue = HSTRING::from("搜索生词、音标或释义…");
            unsafe {
                SendMessageW(
                    ed_search,
                    EM_SETCUEBANNER,
                    WPARAM(1),
                    LPARAM(cue.as_ptr() as isize),
                );
            }

            let mut def_box = RichEditBox::create_with_scrollbar(
                hwnd,
                25,
                true,
                palette.card_result,
                palette.ink,
                "",
                11,
                4,
                false,
            )
            .unwrap();
            let code_rgb = if palette.dark { 0x7DD3FC } else { 0x0369A1 };
            def_box.set_semantic_colors(palette.accent_text, palette.muted, code_rgb);
            def_box.set_compact_spacing(true);
            def_box.set_visible(false);

            let mut model = VocabReviewModel {
                store: live_store,
                filter: initial_filter,
                search_query: String::new(),
                search_debounce_pending: false,
                ed_search,
                cards: fallback_cards,
                index: 0,
                parsed_card: None,
                stats: init_stats,
                revealed: false,
                def_box,
                def_track: None,
                dragging_scroll: false,
                status: DEFAULT_HINT.into(),
                status_is_error: false,
                on_speak: speak_cb,
            };
            model.layout_children(hwnd, dpi, Some(font));
            model.sync_card_ui();
            Box::new(model)
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::srs::SrsState;
    use std::cell::RefCell;
    use std::rc::Rc;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
    };

    #[test]
    fn sync_card_ui_caches_parsed_word_card_and_sm2_rating_works() {
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                320,
                200,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create hidden parent")
        };
        let pal = Palette::for_dark(true);
        let def_box = RichEditBox::create_with_scrollbar(
            parent, 25, true, pal.card_result, pal.ink, "", 11, 4, false,
        )
        .expect("create def_box");

        let cards = vec![
            SrsVocabCard {
                id: 1,
                term: "serendipity".into(),
                normalized_term: "serendipity".into(),
                source_lang: "en".into(),
                target_lang: "zh".into(),
                phonetic: "/ˌserənˈdɪpəti/".into(),
                definition: "n. 机缘巧合".into(),
                card_payload: "[音标] /ˌserənˈdɪpəti/\n[释义] n. 机缘巧合".into(),
                source_translation_id: None,
                srs: SrsState::default(),
                mastered: false,
                created_at: 1_700_000_000,
                updated_at: 1_700_000_000,
            },
            SrsVocabCard {
                id: 2,
                term: "ephemeral".into(),
                normalized_term: "ephemeral".into(),
                source_lang: "en".into(),
                target_lang: "zh".into(),
                phonetic: "/ɪˈfemərəl/".into(),
                definition: "adj. 短暂的".into(),
                card_payload: "[音标] /ɪˈfemərəl/\n[释义] adj. 短暂的".into(),
                source_translation_id: None,
                srs: SrsState::default(),
                mastered: false,
                created_at: 1_700_000_060,
                updated_at: 1_700_000_060,
            },
        ];

        let spoken = Rc::new(RefCell::new(Vec::<String>::new()));
        let spoken_cb = Rc::clone(&spoken);

        let mut model = VocabReviewModel {
            store: None,
            filter: VocabFilter::Due,
            search_query: String::new(),
            search_debounce_pending: false,
            ed_search: HWND::default(),
            cards,
            index: 0,
            parsed_card: None,
            stats: VocabSrsStats {
                total: 2,
                due_now: 2,
                learning: 2,
                mastered: 0,
            },
            revealed: false,
            def_box,
            def_track: None,
            dragging_scroll: false,
            status: DEFAULT_HINT.into(),
            status_is_error: false,
            on_speak: Box::new(move |w| spoken_cb.borrow_mut().push(w.to_string())),
        };
        model.sync_card_ui();
        let p0 = model.parsed_card.as_ref().expect("card 0 parsed and cached");
        assert_eq!(p0.phonetic, "/ˌserənˈdɪpəti/");
        assert!(p0.unique_pos_tags().iter().any(|t| t == "n."));

        // `S` shortcut speaks current word
        let (consumed, _) = model.on_key_down(parent, b'S' as u32);
        assert!(consumed);
        assert_eq!(spoken.borrow().as_slice(), &["serendipity".to_string()]);

        // `Space` flips card, `3` rates Good and advances to card 1
        let (c_space, _) = model.on_key_down(parent, VK_SPACE.0 as u32);
        assert!(c_space);
        assert!(model.revealed);

        let (c_good, _) = model.on_key_down(parent, b'3' as u32);
        assert!(c_good);
        assert!(!model.revealed);
        assert_eq!(model.index, 1);
        assert_eq!(model.cards[0].srs.repetitions, 1);
        assert_eq!(model.cards[0].srs.interval_days, 1);

        let p1 = model.parsed_card.as_ref().expect("card 1 parsed and cached");
        assert_eq!(p1.phonetic, "/ɪˈfemərəl/");
        assert!(p1.unique_pos_tags().iter().any(|t| t == "adj."));

        model.cards.clear();
        model.index = 0;
        model.sync_card_ui();
        assert!(model.parsed_card.is_none());

        unsafe {
            let _ = DestroyWindow(parent);
        }
    }

    #[test]
    fn search_debounce_defers_reload_and_skips_stats_refresh() {
        use crate::core::history::VocabCardUpsert;
        use std::time::{SystemTime, UNIX_EPOCH};

        let dir = std::env::temp_dir().join(format!(
            "bf-vocab-debounce-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = HistoryStore::open(Some(&dir.join("vocab.sqlite3"))).unwrap();
        let now = now_unix_secs();
        store
            .upsert_vocab_card(
                &VocabCardUpsert {
                    term: "serendipity",
                    source_lang: "en",
                    target_lang: "zh",
                    phonetic: "",
                    definition: "n. 意外之喜",
                    card_payload: "",
                    source_translation_id: None,
                },
                now,
            )
            .unwrap();
        store
            .upsert_vocab_card(
                &VocabCardUpsert {
                    term: "ephemeral",
                    source_lang: "en",
                    target_lang: "zh",
                    phonetic: "",
                    definition: "adj. 短暂的",
                    card_payload: "",
                    source_translation_id: None,
                },
                now,
            )
            .unwrap();

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                320,
                200,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create hidden parent")
        };
        let font = super::super::host::make_edit_font(96, 10);
        let ed_search =
            create_fluent_edit(parent, "", 10, 10, 200, 22, usize::from(CTRL_ID_SEARCH), font);
        let pal = Palette::for_dark(true);
        let def_box = RichEditBox::create_with_scrollbar(
            parent, 25, true, pal.card_result, pal.ink, "", 11, 4, false,
        )
        .expect("create def_box");

        let init_cards = store
            .list_srs_vocab_cards(VocabFilter::All, "", now, 100)
            .unwrap();
        // Sentinel stats to verify search typing does NOT re-run `vocab_srs_stats`
        let sentinel_stats = VocabSrsStats {
            total: 999,
            due_now: 888,
            learning: 777,
            mastered: 666,
        };
        let mut model = VocabReviewModel {
            store: Some(store.clone()),
            filter: VocabFilter::All,
            search_query: String::new(),
            search_debounce_pending: false,
            ed_search,
            cards: init_cards,
            index: 0,
            parsed_card: None,
            stats: sentinel_stats,
            revealed: false,
            def_box,
            def_track: None,
            dragging_scroll: false,
            status: DEFAULT_HINT.into(),
            status_is_error: false,
            on_speak: Box::new(|_| {}),
        };

        // Typing into search box schedules debounce without immediately hitting SQLite
        set_win_text(ed_search, "ephem");
        let _ = model.on_command(parent, CTRL_ID_SEARCH, EN_CHANGE);
        assert!(model.search_debounce_pending);
        assert_eq!(
            model.cards.len(),
            2,
            "cards must not reload before 120ms timer fires"
        );

        // Firing the debounce timer reloads matching cards WITHOUT recomputing vocab_srs_stats
        assert!(model.on_timer(parent));
        assert!(!model.search_debounce_pending);
        assert_eq!(model.cards.len(), 1);
        assert_eq!(model.cards[0].term, "ephemeral");
        assert_eq!(
            model.stats, sentinel_stats,
            "debounced search must NOT re-run full-table vocab_srs_stats"
        );

        drop(model);
        unsafe {
            let _ = DestroyWindow(parent);
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(
                windows::Win32::Graphics::Gdi::HGDIOBJ(font.0),
            );
        }
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
