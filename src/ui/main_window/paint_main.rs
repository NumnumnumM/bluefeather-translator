//! Apple Craft · Main Translation View D2D Painting (Unified Titlebar + Dual Cards).

use crate::core::languages::language_label;
use crate::core::prompt::TranslationTone;
use crate::ui::d2d::{BtnStyle, CaptionBtnKind, HitBox, IconKind};
use crate::ui::palette::blend_rgb;
use std::borrow::Cow;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

use super::state::{MainHit, MainViewState, UiPaintCtx};

pub(super) fn paint_caption_buttons(
    ctx: &mut UiPaintCtx<'_, '_>,
    w: f32,
    top_y: f32,
    is_maximized: bool,
) -> f32 {
    let sc = ctx.sc;
    let bw = 34.0 * sc;
    let bh = 28.0 * sc;
    let gap = 2.0 * sc;
    let close_r = D2D_RECT_F {
        left: w - 10.0 * sc - bw,
        top: top_y,
        right: w - 10.0 * sc,
        bottom: top_y + bh,
    };
    let max_r = D2D_RECT_F {
        left: close_r.left - gap - bw,
        top: top_y,
        right: close_r.left - gap,
        bottom: top_y + bh,
    };
    let min_r = D2D_RECT_F {
        left: max_r.left - gap - bw,
        top: top_y,
        right: max_r.left - gap,
        bottom: top_y + bh,
    };
    let max_kind = if is_maximized {
        CaptionBtnKind::Restore
    } else {
        CaptionBtnKind::Maximize
    };
    for (id, rect, kind) in [
        (MainHit::WinMinBtn, min_r, CaptionBtnKind::Minimize),
        (MainHit::WinMaxBtn, max_r, max_kind),
        (MainHit::WinCloseBtn, close_r, CaptionBtnKind::Close),
    ] {
        ctx.c.draw_caption_button(
            rect,
            kind,
            ctx.ht(id),
            ctx.pressed == Some(id),
            sc,
            &ctx.pal,
        );
        ctx.hits.push(HitBox {
            id,
            rect,
            enabled: true,
        });
    }
    min_r.left
}

fn draw_dropdown_pill_shell(
    ctx: &mut UiPaintCtx<'_, '_>,
    rect: D2D_RECT_F,
    radius: f32,
    id: MainHit,
    accent_active: bool,
) {
    let sc = ctx.sc;
    let pal = ctx.pal;
    let bg = if ctx.pressed == Some(id) {
        pal.pressed
    } else if accent_active {
        blend_rgb(pal.accent_soft, pal.hover, ctx.ht(id) * 0.5)
    } else {
        blend_rgb(pal.card, pal.hover, ctx.ht(id))
    };
    if !pal.dark && !accent_active {
        ctx.c.fill_round_rect(
            D2D_RECT_F {
                left: rect.left,
                top: rect.top + 1.0 * sc,
                right: rect.right,
                bottom: rect.bottom + 1.5 * sc,
            },
            radius,
            0x000000,
            0.04,
        );
    }
    ctx.c.fill_round_rect(rect, radius, bg, 1.0);
    if accent_active {
        ctx.c
            .stroke_round_rect(rect, radius, pal.border_accent, 0.7, 1.0);
    } else {
        ctx.c.stroke_round_rect(
            rect,
            radius,
            if pal.dark { 0xFFFFFF } else { 0x000000 },
            if pal.dark { 0.09 } else { 0.075 },
            1.0,
        );
    }
    ctx.hits.push(HitBox {
        id,
        rect,
        enabled: true,
    });
}

pub(super) fn paint_translation_view(
    ctx: &mut UiPaintCtx<'_, '_>,
    w: f32,
    h: f32,
    st: &MainViewState,
    is_maximized: bool,
) {
    let sc = ctx.sc;
    let pal = ctx.pal;
    let topbar_h = 52.0 * sc;
    let footer_h = 54.0 * sc;
    let status_h = if st.status_text.is_empty() { 0.0 } else { 24.0 * sc };
    let (hairline_rgb, _) = ctx.hairline();

    // 1. Unified 52px Single-Row Titlebar + Toolbar
    ctx.c.fill_rect(
        D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: w,
            bottom: topbar_h,
        },
        pal.header,
        1.0,
    );
    ctx.sep(0.0, topbar_h, w);

    // Brand feather emblem
    let logo_sz = 26.0 * sc;
    let logo_r = D2D_RECT_F {
        left: 20.0 * sc,
        top: (topbar_h - logo_sz) * 0.5,
        right: 20.0 * sc + logo_sz,
        bottom: (topbar_h + logo_sz) * 0.5,
    };
    ctx.c.draw_brand_logo(logo_r);
    let div_x = logo_r.right + 12.0 * sc;
    ctx.c
        .draw_line(div_x, 16.0 * sc, div_x, topbar_h - 16.0 * sc, hairline_rgb, 0.09, 1.0);

    // Language selector pill: `自动检测 → 简体中文 ▾`
    let lang_label = language_label(&st.target_code).unwrap_or("简体中文");
    let lang_txt = format!("自动检测  →  {lang_label}");
    let lang_w = ((lang_txt.chars().count() as f32) * 9.5 + 46.0).clamp(146.0, 224.0) * sc;
    let lang_r = D2D_RECT_F {
        left: div_x + 12.0 * sc,
        top: (topbar_h - 30.0 * sc) * 0.5,
        right: div_x + 12.0 * sc + lang_w,
        bottom: (topbar_h + 30.0 * sc) * 0.5,
    };
    draw_dropdown_pill_shell(ctx, lang_r, 9.0 * sc, MainHit::LangPicker, false);
    ctx.c.draw_text(
        &lang_txt,
        D2D_RECT_F {
            left: lang_r.left + 12.0 * sc,
            top: lang_r.top,
            right: lang_r.right - 24.0 * sc,
            bottom: lang_r.bottom,
        },
        12.5 * sc,
        1,
        0,
        pal.ink,
        false,
    );
    ctx.c.draw_icon(
        IconKind::Chevron,
        D2D_RECT_F {
            left: lang_r.right - 22.0 * sc,
            top: lang_r.top + 8.0 * sc,
            right: lang_r.right - 8.0 * sc,
            bottom: lang_r.bottom - 8.0 * sc,
        },
        pal.muted,
    );

    // Tone / style selector pill (`标准直译 ▾` / `学术论文 ▾` ...)
    let tone = TranslationTone::from_code(&st.preferences.tone);
    let tone_active = tone != TranslationTone::Standard;
    let tone_txt = tone.label();
    let tone_w = ((tone_txt.chars().count() as f32) * 12.0 + 36.0).clamp(84.0, 118.0) * sc;
    let tone_r = D2D_RECT_F {
        left: lang_r.right + 8.0 * sc,
        top: (topbar_h - 30.0 * sc) * 0.5,
        right: lang_r.right + 8.0 * sc + tone_w,
        bottom: (topbar_h + 30.0 * sc) * 0.5,
    };
    draw_dropdown_pill_shell(ctx, tone_r, 9.0 * sc, MainHit::TonePicker, tone_active);
    let tone_fg = if tone_active { pal.accent_text } else { pal.ink };
    ctx.c.draw_text(
        tone_txt,
        D2D_RECT_F {
            left: tone_r.left + 10.0 * sc,
            top: tone_r.top,
            right: tone_r.right - 22.0 * sc,
            bottom: tone_r.bottom,
        },
        12.0 * sc,
        1,
        0,
        tone_fg,
        false,
    );
    ctx.c.draw_icon(
        IconKind::Chevron,
        D2D_RECT_F {
            left: tone_r.right - 20.0 * sc,
            top: tone_r.top + 8.0 * sc,
            right: tone_r.right - 7.0 * sc,
            bottom: tone_r.bottom - 8.0 * sc,
        },
        if tone_active { pal.accent_text } else { pal.muted },
    );

    // Right side of Unified Titlebar: integrated `— □ ×` + hairline + borderless icons + Engine Pill
    let cap_left = paint_caption_buttons(ctx, w, 12.0 * sc, is_maximized);
    let cap_div_x = cap_left - 8.0 * sc;
    ctx.c.draw_line(
        cap_div_x,
        17.0 * sc,
        cap_div_x,
        topbar_h - 17.0 * sc,
        hairline_rgb,
        0.10,
        1.0,
    );

    let ico_sz = 30.0 * sc;
    let ico_y = (topbar_h - ico_sz) * 0.5;
    let set_r = D2D_RECT_F {
        left: cap_div_x - 8.0 * sc - ico_sz,
        top: ico_y,
        right: cap_div_x - 8.0 * sc,
        bottom: ico_y + ico_sz,
    };
    ctx.btn(set_r, "", Some(IconKind::Settings), BtnStyle::Borderless, MainHit::SettingsBtn, true);
    if st.available_update.is_some() {
        ctx.c.fill_circle(
            set_r.right - 6.0 * sc,
            set_r.top + 6.0 * sc,
            3.3 * sc,
            pal.accent,
            1.0,
        );
    }

    let hist_r = D2D_RECT_F {
        left: set_r.left - 4.0 * sc - ico_sz,
        top: ico_y,
        right: set_r.left - 4.0 * sc,
        bottom: ico_y + ico_sz,
    };
    ctx.btn(hist_r, "", Some(IconKind::History), BtnStyle::Borderless, MainHit::HistoryBtn, true);

    let (vocab_lbl, vocab_w, vocab_style): (Cow<'static, str>, f32, BtnStyle) =
        if st.vocab_due_count > 0 {
            let lbl = if w >= 760.0 * sc {
                format!("生词本 · {}", st.vocab_due_count)
            } else {
                format!("· {}", st.vocab_due_count)
            };
            let vw = ((lbl.chars().count() as f32) * 8.6 + 34.0).clamp(52.0, 126.0) * sc;
            (Cow::Owned(lbl), vw, BtnStyle::SoftAccent)
        } else {
            (Cow::Borrowed(""), ico_sz, BtnStyle::Borderless)
        };
    let vocab_r = D2D_RECT_F {
        left: hist_r.left - 4.0 * sc - vocab_w,
        top: ico_y,
        right: hist_r.left - 4.0 * sc,
        bottom: ico_y + ico_sz,
    };
    ctx.btn(
        vocab_r,
        &vocab_lbl,
        Some(IconKind::Book),
        vocab_style,
        MainHit::VocabBtn,
        true,
    );

    // Optional Update Available Pill + Engine Status Pill
    let mut right_edge = vocab_r.left - 10.0 * sc;
    if let Some(ref ver) = st.available_update {
        let upd_lbl = format!("新版 v{ver}");
        let upd_w = ((upd_lbl.chars().count() as f32) * 8.2 + 24.0).clamp(76.0, 114.0) * sc;
        if right_edge - upd_w - 8.0 * sc - 120.0 * sc > tone_r.right + 10.0 * sc {
            let upd_r = D2D_RECT_F {
                left: right_edge - upd_w,
                top: (topbar_h - 28.0 * sc) * 0.5,
                right: right_edge,
                bottom: (topbar_h + 28.0 * sc) * 0.5,
            };
            ctx.btn(
                upd_r,
                &upd_lbl,
                None,
                BtnStyle::SoftAccent,
                MainHit::AvailableUpdateBadge,
                true,
            );
            right_edge = upd_r.left - 8.0 * sc;
        }
    }

    // Engine Status Pill: crisp neutral capsule with luminous live status dot
    let eng_w = ((st.model_pill_label.chars().count() as f32) * 8.0 + 52.0).clamp(124.0, 232.0) * sc;
    let eng_r = D2D_RECT_F {
        left: (right_edge - eng_w).max(tone_r.right + 10.0 * sc),
        top: (topbar_h - 30.0 * sc) * 0.5,
        right: right_edge,
        bottom: (topbar_h + 30.0 * sc) * 0.5,
    };
    if eng_r.right - eng_r.left > 86.0 * sc {
        let rad = (eng_r.bottom - eng_r.top) * 0.5;
        draw_dropdown_pill_shell(ctx, eng_r, rad, MainHit::EnginePill, false);
        let dot_color = match st.model_state.as_str() {
            "ready" | "cloud" => pal.success,
            "missing" | "failed" => pal.error,
            _ => pal.muted,
        };
        let dot_cx = eng_r.left + 14.0 * sc;
        let dot_cy = (eng_r.top + eng_r.bottom) * 0.5;
        ctx.c.fill_circle(dot_cx, dot_cy, 6.0 * sc, dot_color, 0.20);
        ctx.c.fill_circle(dot_cx, dot_cy, 3.2 * sc, dot_color, 1.0);
        ctx.c.draw_text(
            &st.model_pill_label,
            D2D_RECT_F {
                left: dot_cx + 9.0 * sc,
                top: eng_r.top,
                right: eng_r.right - 22.0 * sc,
                bottom: eng_r.bottom,
            },
            12.0 * sc,
            1,
            0,
            pal.ink,
            false,
        );
        ctx.c.draw_icon(
            IconKind::Chevron,
            D2D_RECT_F {
                left: eng_r.right - 20.0 * sc,
                top: eng_r.top + 8.0 * sc,
                right: eng_r.right - 7.0 * sc,
                bottom: eng_r.bottom - 8.0 * sc,
            },
            pal.muted,
        );
    }

    // 2. Dual Floating Cards Workspace
    let pad_x = 20.0 * sc;
    let pad_y = 14.0 * sc;
    let gap = 16.0 * sc;
    let card_top = topbar_h + pad_y;
    let card_bot = (h - footer_h - status_h - pad_y).max(card_top + 110.0 * sc);
    let card_w = ((w - pad_x * 2.0 - gap) * 0.5).max(200.0 * sc);
    let card_rad = 14.0 * sc;
    let head_h = 42.0 * sc;
    let foot_h = 34.0 * sc;
    let mb_h = 26.0 * sc;
    let mb_y = card_top + (head_h - mb_h) * 0.5;

    // Left Card: Source (`原文`)
    let left_card = D2D_RECT_F {
        left: pad_x,
        top: card_top,
        right: pad_x + card_w,
        bottom: card_bot,
    };
    ctx.c.draw_card(left_card, card_rad, pal.card, pal.border, pal.dark);
    ctx.sep(left_card.left + 18.0 * sc, left_card.top + head_h, left_card.right - 18.0 * sc);
    ctx.c.draw_text(
        "原文",
        D2D_RECT_F {
            left: left_card.left + 18.0 * sc,
            top: left_card.top,
            right: left_card.left + 84.0 * sc,
            bottom: left_card.top + head_h,
        },
        12.5 * sc,
        1,
        0,
        pal.muted,
        false,
    );

    let has_src = st.source_chars > 0;
    let narrow_card = card_w < 365.0 * sc;
    let (spk_src_lbl, spk_src_w) = if st.speaking_source {
        ("停止", 58.0 * sc)
    } else if narrow_card {
        ("读原文", 64.0 * sc)
    } else {
        ("朗读原文", 78.0 * sc)
    };
    let spk_src_r = D2D_RECT_F {
        left: left_card.right - 14.0 * sc - spk_src_w,
        top: mb_y,
        right: left_card.right - 14.0 * sc,
        bottom: mb_y + mb_h,
    };
    ctx.btn(
        spk_src_r,
        spk_src_lbl,
        Some(IconKind::Speaker),
        if st.speaking_source {
            BtnStyle::SoftAccent
        } else {
            BtnStyle::Borderless
        },
        MainHit::SpeakSourceBtn,
        has_src || st.speaking_source,
    );

    let edit_w = if narrow_card { 52.0 * sc } else { 76.0 * sc };
    let edit_src_r = D2D_RECT_F {
        left: spk_src_r.left - 3.0 * sc - edit_w,
        top: mb_y,
        right: spk_src_r.left - 3.0 * sc,
        bottom: mb_y + mb_h,
    };
    ctx.btn(
        edit_src_r,
        if narrow_card { "校正" } else { "校正原文" },
        Some(IconKind::Wand),
        BtnStyle::Borderless,
        MainHit::EditSourceBtn,
        true,
    );

    let clear_src_r = D2D_RECT_F {
        left: edit_src_r.left - 45.0 * sc,
        top: mb_y,
        right: edit_src_r.left - 3.0 * sc,
        bottom: mb_y + mb_h,
    };
    ctx.btn(clear_src_r, "清空", None, BtnStyle::Borderless, MainHit::ClearSourceBtn, has_src);

    let mut leftmost_src_btn = clear_src_r.left;
    if st.source_has_formula_or_table || st.source_preview_active {
        let src_prev_r = D2D_RECT_F {
            left: leftmost_src_btn - 57.0 * sc,
            top: mb_y,
            right: leftmost_src_btn - 3.0 * sc,
            bottom: mb_y + mb_h,
        };
        if src_prev_r.left >= left_card.left + 52.0 * sc {
            ctx.btn(
                src_prev_r,
                if st.source_preview_active { "源码" } else { "预览" },
                Some(if st.source_preview_active { IconKind::Type } else { IconKind::Eye }),
                if st.source_preview_active { BtnStyle::SoftAccent } else { BtnStyle::Borderless },
                MainHit::SourcePreviewBtn,
                has_src,
            );
            if !st.source_preview_active && st.source_has_formula_or_table && has_src {
                ctx.c.fill_circle(
                    src_prev_r.right - 4.5 * sc,
                    src_prev_r.top + 4.5 * sc,
                    2.6 * sc,
                    pal.accent,
                    0.92,
                );
            }
            leftmost_src_btn = src_prev_r.left;
        }
    }

    let polish_r = D2D_RECT_F {
        left: leftmost_src_btn - 61.0 * sc,
        top: mb_y,
        right: leftmost_src_btn - 3.0 * sc,
        bottom: mb_y + mb_h,
    };
    if polish_r.left >= left_card.left + 52.0 * sc {
        ctx.btn(polish_r, "润色 ▾", None, BtnStyle::Borderless, MainHit::PolishBtn, has_src);
    }

    // Source card footer
    ctx.sep(left_card.left + 18.0 * sc, left_card.bottom - foot_h, left_card.right - 18.0 * sc);
    let src_meta = if st.glossary_hits > 0 {
        format!("{} 字符 · 命中 {} 条术语", st.source_chars, st.glossary_hits)
    } else {
        format!("{} 字符", st.source_chars)
    };
    ctx.c.draw_text(
        &src_meta,
        D2D_RECT_F {
            left: left_card.left + 18.0 * sc,
            top: left_card.bottom - foot_h,
            right: left_card.right - 18.0 * sc,
            bottom: left_card.bottom,
        },
        11.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    if card_w >= 250.0 * sc {
        let (hint, offset) = if card_w >= 335.0 * sc {
            ("拖入文档/图片 · Ctrl+V 贴图识字", 130.0 * sc)
        } else {
            ("支持拖入文档或图片", 120.0 * sc)
        };
        ctx.c.draw_text(
            hint,
            D2D_RECT_F {
                left: left_card.left + offset,
                top: left_card.bottom - foot_h,
                right: left_card.right - 18.0 * sc,
                bottom: left_card.bottom,
            },
            10.5 * sc,
            0,
            2,
            pal.muted,
            false,
        );
    }

    // Right Card: Translation (`译文`)
    let right_card = D2D_RECT_F {
        left: left_card.right + gap,
        top: card_top,
        right: w - pad_x,
        bottom: card_bot,
    };
    ctx.c
        .draw_card(right_card, card_rad, pal.card_result, pal.border, pal.dark);
    ctx.sep(right_card.left + 18.0 * sc, right_card.top + head_h, right_card.right - 18.0 * sc);
    ctx.c.draw_text(
        "译文",
        D2D_RECT_F {
            left: right_card.left + 18.0 * sc,
            top: right_card.top,
            right: right_card.left + 60.0 * sc,
            bottom: right_card.top + head_h,
        },
        12.5 * sc,
        1,
        0,
        pal.muted,
        false,
    );

    let copy_w = if st.copied_feedback { 66.0 * sc } else { 58.0 * sc };
    let copy_r = D2D_RECT_F {
        left: right_card.right - 14.0 * sc - copy_w,
        top: mb_y,
        right: right_card.right - 14.0 * sc,
        bottom: mb_y + mb_h,
    };
    ctx.btn(
        copy_r,
        if st.copied_feedback { "已复制" } else { "复制" },
        Some(IconKind::Copy),
        if st.copied_feedback { BtnStyle::SoftAccent } else { BtnStyle::Borderless },
        MainHit::CopyBtn,
        st.has_result,
    );

    let fav_r = D2D_RECT_F {
        left: copy_r.left - 59.0 * sc,
        top: mb_y,
        right: copy_r.left - 3.0 * sc,
        bottom: mb_y + mb_h,
    };
    ctx.btn(
        fav_r,
        if st.is_favourite { "已藏" } else { "收藏" },
        Some(if st.is_favourite { IconKind::StarFilled } else { IconKind::Star }),
        if st.is_favourite { BtnStyle::SoftAccent } else { BtnStyle::Borderless },
        MainHit::FavBtn,
        st.has_result,
    );

    let mut leftmost_res_btn = fav_r.left;
    if st.result_can_preview
        && (st.has_result || st.result_preview_active || st.result_has_formula_or_table)
    {
        let prev_r = D2D_RECT_F {
            left: leftmost_res_btn - 59.0 * sc,
            top: mb_y,
            right: leftmost_res_btn - 3.0 * sc,
            bottom: mb_y + mb_h,
        };
        if prev_r.left >= right_card.left + 52.0 * sc {
            ctx.btn(
                prev_r,
                if st.result_preview_active { "源码" } else { "预览" },
                Some(if st.result_preview_active { IconKind::Type } else { IconKind::Eye }),
                if st.result_preview_active { BtnStyle::SoftAccent } else { BtnStyle::Borderless },
                MainHit::ResultPreviewBtn,
                true,
            );
            if !st.result_preview_active && st.result_has_formula_or_table {
                ctx.c.fill_circle(
                    prev_r.right - 4.5 * sc,
                    prev_r.top + 4.5 * sc,
                    2.6 * sc,
                    pal.accent,
                    0.92,
                );
            }
            leftmost_res_btn = prev_r.left;
        }
    }
    if st.is_polish_result && st.has_result {
        let diff_r = D2D_RECT_F {
            left: leftmost_res_btn - 71.0 * sc,
            top: mb_y,
            right: leftmost_res_btn - 3.0 * sc,
            bottom: mb_y + mb_h,
        };
        if diff_r.left >= right_card.left + 52.0 * sc {
            ctx.btn(
                diff_r,
                "差异对比",
                None,
                if st.polish_diff_enabled { BtnStyle::SoftAccent } else { BtnStyle::Borderless },
                MainHit::PolishDiffBtn,
                true,
            );
            leftmost_res_btn = diff_r.left;
        }
    }
    let back_tr_r = D2D_RECT_F {
        left: leftmost_res_btn - 45.0 * sc,
        top: mb_y,
        right: leftmost_res_btn - 3.0 * sc,
        bottom: mb_y + mb_h,
    };
    if back_tr_r.left >= right_card.left + 52.0 * sc {
        ctx.btn(back_tr_r, "回译", None, BtnStyle::Borderless, MainHit::BackTranslateBtn, st.has_result);
        leftmost_res_btn = back_tr_r.left;

        let swap_r = D2D_RECT_F {
            left: back_tr_r.left - 45.0 * sc,
            top: mb_y,
            right: back_tr_r.left - 3.0 * sc,
            bottom: mb_y + mb_h,
        };
        if swap_r.left >= right_card.left + 52.0 * sc {
            ctx.btn(swap_r, "互换", None, BtnStyle::Borderless, MainHit::SwapBtn, st.has_result);
            leftmost_res_btn = swap_r.left;
        }
    }

    if !st.result_badge.is_empty() {
        let badge_left = right_card.left + 50.0 * sc;
        let max_badge_right = leftmost_res_btn - 6.0 * sc;
        if max_badge_right - badge_left >= 42.0 * sc {
            let bw = ((st.result_badge.chars().count() as f32) * 8.6 + 16.0).clamp(52.0, 152.0) * sc;
            let br = D2D_RECT_F {
                left: badge_left,
                top: right_card.top + (head_h - 20.0 * sc) * 0.5,
                right: (badge_left + bw).min(max_badge_right),
                bottom: right_card.top + (head_h + 20.0 * sc) * 0.5,
            };
            ctx.c.fill_round_rect(br, 6.0 * sc, pal.accent_soft, 1.0);
            ctx.c.draw_text(
                &st.result_badge,
                D2D_RECT_F {
                    left: br.left + 4.0 * sc,
                    top: br.top,
                    right: br.right - 4.0 * sc,
                    bottom: br.bottom,
                },
                10.5 * sc,
                1,
                1,
                pal.accent_text,
                false,
            );
        }
    }

    // Result card footer
    ctx.sep(right_card.left + 18.0 * sc, right_card.bottom - foot_h, right_card.right - 18.0 * sc);
    ctx.c.draw_text(
        &st.model_detail_name,
        D2D_RECT_F {
            left: right_card.left + 18.0 * sc,
            top: right_card.bottom - foot_h,
            right: right_card.right - 134.0 * sc,
            bottom: right_card.bottom,
        },
        11.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    let typo_meta = format!("字号 {}pt · 行距 {}px", st.display.font_size, st.display.spacing);
    ctx.c.draw_text(
        &typo_meta,
        D2D_RECT_F {
            left: right_card.right - 144.0 * sc,
            top: right_card.bottom - foot_h,
            right: right_card.right - 18.0 * sc,
            bottom: right_card.bottom,
        },
        11.0 * sc,
        0,
        2,
        pal.muted,
        false,
    );

    // 3. Inline status strip (only when message present)
    if !st.status_text.is_empty() {
        let sy = h - footer_h - status_h;
        let color = if st.status_is_error {
            pal.error
        } else if st.status_is_success {
            pal.success
        } else {
            pal.muted
        };
        ctx.c.draw_text(
            &st.status_text,
            D2D_RECT_F {
                left: pad_x + 4.0 * sc,
                top: sy,
                right: w - pad_x,
                bottom: sy + status_h,
            },
            11.5 * sc,
            0,
            0,
            color,
            false,
        );
    }

    // 4. Clean Borderless Footer Action Strip
    let fy = h - footer_h;
    ctx.c.fill_rect(
        D2D_RECT_F {
            left: 0.0,
            top: fy,
            right: w,
            bottom: h,
        },
        pal.canvas,
        1.0,
    );
    ctx.sep(0.0, fy, w);

    let bh = 32.0 * sc;
    let by = fy + (footer_h - bh) * 0.5;
    let mut lx = pad_x;

    let tr_r = D2D_RECT_F {
        left: w - pad_x - 132.0 * sc,
        top: by,
        right: w - pad_x,
        bottom: by + bh,
    };
    let mut right_limit = tr_r.left - 8.0 * sc;
    if st.translating {
        let can_r = D2D_RECT_F {
            left: tr_r.left - 88.0 * sc,
            top: by,
            right: tr_r.left - 8.0 * sc,
            bottom: by + bh,
        };
        ctx.btn(can_r, "取消翻译", None, BtnStyle::Secondary, MainHit::CancelBtn, true);
        right_limit = can_r.left - 8.0 * sc;
    }

    let (spk_res_lbl, spk_res_w, spk_res_style) = if st.speaking_translation {
        ("停止", 62.0f32, BtnStyle::SoftAccent)
    } else {
        ("朗读译文", 86.0f32, BtnStyle::Borderless)
    };
    for (id, label, icon, style, enabled, bw_log) in [
        (MainHit::ScreenshotBtn, "截屏翻译", IconKind::Screenshot, BtnStyle::Borderless, true, 96.0f32),
        (MainHit::DocTranslateBtn, "文档/图片", IconKind::Type, BtnStyle::Borderless, true, 94.0),
        (MainHit::AlignedBtn, "段落对照", IconKind::Columns, BtnStyle::Borderless, st.has_segments, 90.0),
        (MainHit::WordCardBtn, "生词卡", IconKind::Book, BtnStyle::Borderless, has_src, 76.0),
        (MainHit::CompareBtn, "精翻复核", IconKind::Zap, BtnStyle::Borderless, st.has_result && has_src, 90.0),
        (MainHit::SpeakBtn, spk_res_lbl, IconKind::Speaker, spk_res_style, st.has_result || st.speaking_translation, spk_res_w),
    ] {
        let br = D2D_RECT_F {
            left: lx,
            top: by,
            right: lx + bw_log * sc,
            bottom: by + bh,
        };
        if br.right <= right_limit {
            ctx.btn(br, label, Some(icon), style, id, enabled);
            lx = br.right + 4.0 * sc;
        }
    }

    let stop_r = D2D_RECT_F {
        left: lx,
        top: by,
        right: lx + 46.0 * sc,
        bottom: by + bh,
    };
    if stop_r.right <= right_limit {
        ctx.btn(stop_r, "停止", None, BtnStyle::Borderless, MainHit::StopSpeakBtn, true);
    }

    ctx.btn(tr_r, "翻译  Ctrl+Enter", None, BtnStyle::Primary, MainHit::TranslateBtn, true);
}
