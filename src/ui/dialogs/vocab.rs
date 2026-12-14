//! Vocabulary Book Flashcard Review Dialog (`生词本闪卡复习`) — Item #9.
//! Fluent Direct2D modal dialog with 3-way mastery filter (`待掌握` / `全部` / `已掌握`),
//! masked/revealed flashcard view, keyboard shortcuts (Space, Left/Right, M), TTS playback,
//! and Anki `.tsv` export.

use super::host::{
    pick_anki_export_file, rect_contains, run_fluent_dialog, FluentDialogModel,
};
use super::message::{show_error, show_info};
use crate::core::history::{export_anki_tsv, HistoryStore, VocabCard, VocabFilter};
use crate::core::languages::language_label;
use crate::core::word_card::{format_word_card_rich, WordCardData};
use crate::platform::theme::scale_px;
use crate::ui::d2d::{pos_badge_colors, BtnStyle, Canvas, HitBox, IconKind};
use crate::ui::palette::Palette;
use crate::ui::richedit::RichEditBox;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_LEFT, VK_MENU, VK_RIGHT, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

const ID_DONE: u32 = 1;
const ID_FILTER_UNMASTERED: u32 = 10;
const ID_FILTER_ALL: u32 = 11;
const ID_FILTER_MASTERED: u32 = 12;
const ID_REVEAL: u32 = 20;
const ID_PREV: u32 = 30;
const ID_SPEAK: u32 = 31;
const ID_TOGGLE_MASTERED: u32 = 32;
const ID_NEXT: u32 = 33;
const ID_EXPORT_ANKI: u32 = 34;

const DEFAULT_HINT: &str = "快捷键：空格 显示/隐藏释义 · ← / → 切换词卡 · M 标记已掌握";

struct VocabReviewModel {
    store: Option<HistoryStore>,
    filter: VocabFilter,
    cards: Vec<VocabCard>,
    index: usize,
    parsed_card: Option<WordCardData>,
    total_count: usize,
    mastered_count: usize,
    revealed: bool,
    def_box: RichEditBox,
    def_track: Option<D2D_RECT_F>,
    dragging_scroll: bool,
    status: String,
    status_is_error: bool,
    on_speak: Box<dyn Fn(&str)>,
}

impl VocabReviewModel {
    fn layout_children(&self, hwnd: HWND, dpi: u32) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;

        let card_left = px(24);
        let card_right = cw - px(24);
        let card_top = px(78);
        let card_bot = ch - px(96);

        let area_left = card_left + px(22);
        let area_right = card_right - px(22);
        let area_top = card_top + px(144);
        let area_bot = card_bot - px(20);

        let bx = area_left + px(18);
        let by = area_top + px(14);
        let bw = (area_right - area_left - px(36)).max(120);
        let bh = (area_bot - area_top - px(28)).max(60);
        self.def_box.set_bounds(bx, by, bw, bh);
    }

    fn current_card(&self) -> Option<&VocabCard> {
        self.cards.get(self.index)
    }

    fn sync_card_ui(&mut self) {
        if let Some(card) = self.cards.get(self.index) {
            let (parsed, rich) = format_word_card_rich(&card.word, &card.definition, false, false);
            self.parsed_card = Some(parsed);
            self.def_box.set_rich_text(&rich);
            self.def_box.set_visible(self.revealed);
        } else {
            self.parsed_card = None;
            self.def_box.set_plain("");
            self.def_box.set_visible(false);
        }
    }

    fn reload_cards(&mut self, preserve_id: Option<i64>) {
        if let Some(ref st) = self.store {
            if let Ok((tot, mast)) = st.vocab_stats() {
                self.total_count = tot;
                self.mastered_count = mast;
            }
            match st.list_vocab_cards(self.filter) {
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

    fn set_filter(&mut self, filter: VocabFilter) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.revealed = false;
        self.status = DEFAULT_HINT.into();
        self.status_is_error = false;
        self.reload_cards(None);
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

    fn toggle_mastered(&mut self) {
        let Some(card) = self.cards.get(self.index).cloned() else {
            return;
        };
        let next_mastered = !card.mastered;
        if let Some(ref st) = self.store {
            if let Err(e) = st.set_mastered(card.id, next_mastered) {
                self.status = e;
                self.status_is_error = true;
                return;
            }
        } else if let Some(c) = self.cards.get_mut(self.index) {
            c.mastered = next_mastered;
            if next_mastered {
                self.mastered_count = (self.mastered_count + 1).min(self.total_count);
            } else {
                self.mastered_count = self.mastered_count.saturating_sub(1);
            }
        }
        self.status = if next_mastered {
            format!("已将「{}」标记为已掌握。", short_word(&card.word, 24))
        } else {
            format!("已将「{}」标为待掌握。", short_word(&card.word, 24))
        };
        self.status_is_error = false;
        self.reload_cards(Some(card.id));
    }

    fn speak_current(&mut self) {
        if let Some(card) = self.current_card() {
            let word = card.word.trim().to_string();
            if !word.is_empty() {
                (self.on_speak)(&word);
                self.status = format!("正在朗读「{}」…", short_word(&word, 24));
                self.status_is_error = false;
            }
        }
    }

    fn export_anki(&mut self, hwnd: HWND) {
        let export_cards: Vec<VocabCard> = if !self.cards.is_empty() {
            self.cards.clone()
        } else if let Some(ref st) = self.store {
            st.list_vocab_cards(VocabFilter::All).unwrap_or_default()
        } else {
            Vec::new()
        };
        if export_cards.is_empty() {
            show_info(hwnd, "导出 Anki", "生词本暂无可导出的词卡。");
            return;
        }
        if let Some(dest) = pick_anki_export_file(hwnd) {
            match export_anki_tsv(&dest, &export_cards) {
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
        let pad_x = 24.0 * sc;
        let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
        let hairline_alpha = if pal.dark { 0.075 } else { 0.065 };

        // --- Header: Title + Mastery Counter Pill + 3-Way Segmented Filter ---
        c.draw_text(
            "生词本闪卡复习",
            D2D_RECT_F {
                left: pad_x,
                top: 16.0 * sc,
                right: 162.0 * sc,
                bottom: 46.0 * sc,
            },
            16.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );

        let all_mastered = self.total_count > 0 && self.mastered_count >= self.total_count;
        let counter_bg = if all_mastered {
            if pal.dark { 0x163327 } else { 0xDCFCE7 }
        } else {
            pal.accent_soft
        };
        let counter_fg = if all_mastered {
            pal.success
        } else {
            pal.accent_text
        };
        let counter_r = D2D_RECT_F {
            left: 166.0 * sc,
            top: 20.0 * sc,
            right: 298.0 * sc,
            bottom: 43.0 * sc,
        };
        c.fill_round_rect(counter_r, 11.5 * sc, counter_bg, 1.0);
        c.draw_text(
            &format!("已掌握 {} / {}", self.mastered_count, self.total_count),
            counter_r,
            11.5 * sc,
            1,
            1,
            counter_fg,
            false,
        );

        // 3-way filter pills
        let seg_w = 244.0 * sc;
        let seg_r = D2D_RECT_F {
            left: w - pad_x - seg_w,
            top: 15.0 * sc,
            right: w - pad_x,
            bottom: 47.0 * sc,
        };
        c.fill_round_rect(seg_r, 16.0 * sc, pal.subtle, 1.0);
        c.stroke_round_rect(seg_r, 16.0 * sc, pal.border, 1.0, 1.0);

        let filters = [
            (ID_FILTER_UNMASTERED, VocabFilter::Unmastered, "待掌握"),
            (ID_FILTER_ALL, VocabFilter::All, "全部"),
            (ID_FILTER_MASTERED, VocabFilter::Mastered, "已掌握"),
        ];
        let pill_pad = 3.0 * sc;
        let each_w = (seg_w - pill_pad * 2.0) / 3.0;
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
                11.5 * sc,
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
            top: 58.0 * sc,
            right: w - pad_x,
            bottom: 64.0 * sc,
        };
        c.fill_round_rect(prog_r, 3.0 * sc, pal.subtle, 1.0);
        if self.total_count > 0 && self.mastered_count > 0 {
            let frac = (self.mastered_count as f32 / self.total_count as f32).clamp(0.0, 1.0);
            let fill_w = ((prog_r.right - prog_r.left) * frac).max(6.0 * sc);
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

        // --- Center Elevated Fluent Flashcard ---
        let card_r = D2D_RECT_F {
            left: pad_x,
            top: 78.0 * sc,
            right: w - pad_x,
            bottom: h - 96.0 * sc,
        };
        let cur_mastered = self.current_card().is_some_and(|c| c.mastered);
        let card_border = if cur_mastered {
            pal.success
        } else {
            pal.border
        };
        c.draw_card(card_r, 14.0 * sc, pal.card, card_border, pal.dark);

        if let Some(card) = self.cards.get(self.index).cloned() {
            // Top meta strip inside card
            let meta_y = card_r.top + 18.0 * sc;
            let meta_h = 24.0 * sc;
            let lang_lbl = language_label(&card.target).unwrap_or(&card.target);
            let lang_r = D2D_RECT_F {
                left: card_r.left + 22.0 * sc,
                top: meta_y,
                right: card_r.left + 110.0 * sc,
                bottom: meta_y + meta_h,
            };
            c.fill_round_rect(lang_r, 12.0 * sc, pal.subtle, 1.0);
            c.draw_text(lang_lbl, lang_r, 11.0 * sc, 1, 1, pal.muted, false);

            let state_r = D2D_RECT_F {
                left: lang_r.right + 8.0 * sc,
                top: meta_y,
                right: lang_r.right + 76.0 * sc,
                bottom: meta_y + meta_h,
            };
            let (st_bg, st_fg, st_txt) = if card.mastered {
                (
                    if pal.dark { 0x163327 } else { 0xDCFCE7 },
                    pal.success,
                    "已掌握",
                )
            } else {
                (pal.accent_soft, pal.accent_text, "待掌握")
            };
            c.fill_round_rect(state_r, 12.0 * sc, st_bg, 1.0);
            c.draw_text(st_txt, state_r, 11.0 * sc, 1, 1, st_fg, false);

            let date_part = card.created_at.get(..10).unwrap_or("");
            let pos_txt = if date_part.is_empty() {
                format!("第 {} / {} 张", self.index + 1, self.cards.len())
            } else {
                format!(
                    "{date_part} · 第 {} / {} 张",
                    self.index + 1,
                    self.cards.len()
                )
            };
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
            c.draw_text(
                &pos_txt,
                D2D_RECT_F {
                    left: state_r.right + 12.0 * sc,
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

            // Prominent large bold DirectWrite word/phrase + structured IPA/lemma/POS strip
            // (reuses cached `WordCardData` parsed once when selecting the card in `sync_card_ui`).
            let fallback_parsed = WordCardData::default();
            let parsed = self.parsed_card.as_ref().unwrap_or(&fallback_parsed);
            let word_clean = card.word.split_whitespace().collect::<Vec<_>>().join(" ");
            let char_cnt = word_clean.chars().count();
            let has_meta = !parsed.phonetic.is_empty()
                || !parsed.lemma.is_empty()
                || !parsed.unique_pos_tags().is_empty();
            let word_sz = if char_cnt <= 18 {
                if has_meta { 28.0 * sc } else { 34.0 * sc }
            } else if char_cnt <= 30 {
                23.0 * sc
            } else if char_cnt <= 46 {
                19.0 * sc
            } else {
                16.0 * sc
            };
            let word_bot = if has_meta {
                card_r.top + 96.0 * sc
            } else {
                card_r.top + 122.0 * sc
            };
            c.draw_text(
                &word_clean,
                D2D_RECT_F {
                    left: card_r.left + 26.0 * sc,
                    top: card_r.top + 48.0 * sc,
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
                let row_y = card_r.top + 100.0 * sc;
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
                let mut mx = ((card_r.left + card_r.right - total_w) * 0.5).max(card_r.left + 20.0 * sc);
                if ph_w > 0.0 {
                    c.draw_text(
                        &parsed.phonetic,
                        D2D_RECT_F {
                            left: mx,
                            top: row_y,
                            right: mx + ph_w,
                            bottom: row_y + row_h,
                        },
                        12.0 * sc,
                        1,
                        1,
                        pal.accent_text,
                        false,
                    );
                    mx += ph_w + 8.0 * sc;
                }
                if lem_w > 0.0 {
                    c.draw_text(
                        &lemma_txt,
                        D2D_RECT_F {
                            left: mx,
                            top: row_y,
                            right: mx + lem_w,
                            bottom: row_y + row_h,
                        },
                        11.5 * sc,
                        1,
                        1,
                        pal.muted,
                        false,
                    );
                    mx += lem_w + 6.0 * sc;
                }
                for (p, pw) in pos_tags.iter().zip(pos_widths.iter()) {
                    if mx + pw > card_r.right - 20.0 * sc {
                        break;
                    }
                    let (bg, br, fg) = pos_badge_colors(p, pal.dark);
                    c.draw_tag_pill(
                        D2D_RECT_F {
                            left: mx,
                            top: row_y + 1.0 * sc,
                            right: mx + *pw,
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
                    mx += *pw + 6.0 * sc;
                }
            }

            c.draw_line(
                card_r.left + 22.0 * sc,
                card_r.top + 132.0 * sc,
                card_r.right - 22.0 * sc,
                card_r.top + 132.0 * sc,
                hairline_rgb,
                hairline_alpha,
                1.0,
            );

            // Definition panel: masked prompt OR revealed RichEdit with Fluent overlay scrollbar
            let def_area = D2D_RECT_F {
                left: card_r.left + 22.0 * sc,
                top: card_r.top + 144.0 * sc,
                right: card_r.right - 22.0 * sc,
                bottom: card_r.bottom - 20.0 * sc,
            };

            if !self.revealed {
                self.def_track = None;
                c.fill_round_rect(def_area, 10.0 * sc, pal.subtle, 1.0);
                c.stroke_round_rect(def_area, 10.0 * sc, pal.border, 0.85, 1.0);

                // Subtle frosted/blurred placeholder lines behind the reveal prompt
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

                // Centered reveal prompt button
                let btn_w = 208.0 * sc;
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
            let (headline, sub) = if self.total_count == 0 {
                (
                    "生词本暂无词卡",
                    "在主窗口或划词悬浮窗中查词后，生词卡会自动收录到这里。",
                )
            } else if self.filter == VocabFilter::Unmastered {
                (
                    "太棒了！当前生词已全部掌握",
                    "可以切换到上方「全部」或「已掌握」继续巩固复习，或导出至 Anki。",
                )
            } else {
                (
                    "还没有标记为「已掌握」的词卡",
                    "切换到「待掌握」或「全部」开始闪卡复习，按 M 键即可标记掌握。",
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
                top: h - 86.0 * sc,
                right: w - pad_x,
                bottom: h - 64.0 * sc,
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
        let has_any_vocab = self.total_count > 0 || !self.cards.is_empty();

        let b_prev = D2D_RECT_F {
            left: pad_x,
            top: by,
            right: pad_x + 72.0 * sc,
            bottom: by + bh,
        };
        let b_speak = D2D_RECT_F {
            left: b_prev.right + 10.0 * sc,
            top: by,
            right: b_prev.right + 10.0 * sc + 78.0 * sc,
            bottom: by + bh,
        };
        let b_master = D2D_RECT_F {
            left: b_speak.right + 10.0 * sc,
            top: by,
            right: b_speak.right + 10.0 * sc + 120.0 * sc,
            bottom: by + bh,
        };
        let b_next = D2D_RECT_F {
            left: b_master.right + 10.0 * sc,
            top: by,
            right: b_master.right + 10.0 * sc + 72.0 * sc,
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

        let master_lbl = if cur_mastered {
            "标为未掌握"
        } else {
            "标记已掌握"
        };
        let master_icon = if cur_mastered {
            IconKind::StarFilled
        } else {
            IconKind::Star
        };
        let master_style = if cur_mastered {
            BtnStyle::Secondary
        } else {
            BtnStyle::SoftAccent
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
            "朗读",
            Some(IconKind::Speaker),
            BtnStyle::Secondary,
            hover == Some(ID_SPEAK),
            pressed == Some(ID_SPEAK),
            !has_card,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            b_master,
            master_lbl,
            Some(master_icon),
            master_style,
            hover == Some(ID_TOGGLE_MASTERED),
            pressed == Some(ID_TOGGLE_MASTERED),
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
            id: ID_TOGGLE_MASTERED,
            rect: b_master,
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
        match id {
            ID_DONE => return true,
            ID_FILTER_UNMASTERED => self.set_filter(VocabFilter::Unmastered),
            ID_FILTER_ALL => self.set_filter(VocabFilter::All),
            ID_FILTER_MASTERED => self.set_filter(VocabFilter::Mastered),
            ID_REVEAL => self.toggle_reveal(),
            ID_PREV => self.step_card(-1),
            ID_NEXT => self.step_card(1),
            ID_SPEAK => self.speak_current(),
            ID_TOGGLE_MASTERED => self.toggle_mastered(),
            ID_EXPORT_ANKI => self.export_anki(hwnd),
            _ => {}
        }
        false
    }

    fn on_key_down(&mut self, _hwnd: HWND, vk: u32) -> (bool, bool) {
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
        if vk == b'M' as u32 {
            self.toggle_mastered();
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

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, _font: HFONT) {
        self.layout_children(hwnd, dpi);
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
    let (init_total, init_mastered) = store.vocab_stats().unwrap_or((0, 0));
    let initial_filter = if init_total > 0 && init_mastered >= init_total {
        VocabFilter::All
    } else {
        VocabFilter::Unmastered
    };
    let fallback_cards = store.list_vocab_cards(initial_filter).unwrap_or_default();
    let live_store = HistoryStore::open(Some(&store.path)).ok();
    let speak_cb: Box<dyn Fn(&str)> = Box::new(on_speak);

    run_fluent_dialog(
        owner,
        "生词本闪卡复习",
        760,
        584,
        palette,
        move |hwnd, dpi, _font| {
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
                cards: fallback_cards,
                index: 0,
                parsed_card: None,
                total_count: init_total,
                mastered_count: init_mastered,
                revealed: false,
                def_box,
                def_track: None,
                dragging_scroll: false,
                status: DEFAULT_HINT.into(),
                status_is_error: false,
                on_speak: speak_cb,
            };
            model.layout_children(hwnd, dpi);
            model.reload_cards(None);
            Box::new(model)
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
    };

    #[test]
    fn sync_card_ui_caches_parsed_word_card_on_selection() {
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
            VocabCard {
                id: 1,
                created_at: "2026-12-14T00:00:00Z".into(),
                word: "serendipity".into(),
                definition: "[音标] /ˌserənˈdɪpəti/\n[释义] n. 机缘巧合".into(),
                target: "zh".into(),
                mastered: false,
            },
            VocabCard {
                id: 2,
                created_at: "2026-12-14T00:01:00Z".into(),
                word: "ephemeral".into(),
                definition: "[音标] /ɪˈfemərəl/\n[释义] adj. 短暂的".into(),
                target: "zh".into(),
                mastered: false,
            },
        ];

        let mut model = VocabReviewModel {
            store: None,
            filter: VocabFilter::Unmastered,
            cards,
            index: 0,
            parsed_card: None,
            total_count: 2,
            mastered_count: 0,
            revealed: false,
            def_box,
            def_track: None,
            dragging_scroll: false,
            status: DEFAULT_HINT.into(),
            status_is_error: false,
            on_speak: Box::new(|_| {}),
        };
        model.sync_card_ui();
        let p0 = model.parsed_card.as_ref().expect("card 0 parsed and cached");
        assert_eq!(p0.phonetic, "/ˌserənˈdɪpəti/");
        assert!(p0.unique_pos_tags().iter().any(|t| t == "n."));

        model.step_card(1);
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
}
