//! SelectionPopup contextual footer modes, action chip collection/layout,
//! and Win32 overflow & polish dropdown menus.

use super::{d2d_rect, PopupAction, PopupHit};
use crate::core::prompt::POLISH_CHOICES;
use crate::ui::d2d::IconKind;
use crate::ui::win32_util::{show_popup_menu_anchored, PopupMenuItem};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PopupFooterMode {
    Running,
    ResultActions,
    StatusOnly,
    Minimal,
}

pub(super) fn resolve_popup_footer_mode(
    running: bool,
    has_result: bool,
    has_status: bool,
) -> PopupFooterMode {
    if running {
        PopupFooterMode::Running
    } else if has_result {
        PopupFooterMode::ResultActions
    } else if has_status {
        PopupFooterMode::StatusOnly
    } else {
        PopupFooterMode::Minimal
    }
}

pub(super) fn popup_footer_height_logical(
    running: bool,
    has_result: bool,
    has_status: bool,
) -> i32 {
    match resolve_popup_footer_mode(running, has_result, has_status) {
        PopupFooterMode::ResultActions => 42,
        PopupFooterMode::Running | PopupFooterMode::StatusOnly => 36,
        PopupFooterMode::Minimal => 14,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FooterChipSpec {
    pub(super) id: PopupHit,
    pub(super) label: &'static str,
    pub(super) icon: IconKind,
    pub(super) active: bool,
}

#[inline]
const fn chip(id: PopupHit, label: &'static str, icon: IconKind, active: bool) -> FooterChipSpec {
    FooterChipSpec {
        id,
        label,
        icon,
        active,
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PlacedFooterChip {
    pub(super) spec: FooterChipSpec,
    pub(super) rect: D2D_RECT_F,
}

#[derive(Debug, Clone)]
pub(super) struct FooterChipLayout {
    pub(super) visible: Vec<PlacedFooterChip>,
    pub(super) more_button: Option<D2D_RECT_F>,
    pub(super) overflow: Vec<PopupHit>,
    pub(super) end_x: f32,
}

fn chip_width(label: &str, sc: f32) -> f32 {
    (label.chars().count() as f32 * 11.5 + 32.0) * sc
}

pub(super) fn collect_forked_footer_chips(
    is_scr: bool,
    has_sel: bool,
    src_copied: bool,
    has_rich_preview: bool,
    preview_active: bool,
) -> Vec<FooterChipSpec> {
    let mut chips = Vec::with_capacity(3);
    if has_rich_preview || preview_active {
        chips.push(chip(
            PopupHit::Preview,
            if preview_active { "源码" } else { "预览" },
            IconKind::Eye,
            preview_active,
        ));
    }
    if is_scr && has_sel {
        chips.push(chip(
            PopupHit::CopySource,
            if src_copied { "已复原文" } else { "复制原文" },
            IconKind::Copy,
            src_copied,
        ));
    }
    chips.push(chip(PopupHit::Speech, "朗读", IconKind::Speaker, false));
    if has_sel {
        chips.push(chip(PopupHit::SpeakSource, "读原文", IconKind::Speaker, false));
    }
    chips
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_footer_chips(
    is_scr: bool,
    has_sel: bool,
    is_word_sel: bool,
    has_seg: bool,
    src_copied: bool,
    fav: bool,
    speaking: bool,
    speaking_source: bool,
    has_rich_preview: bool,
    preview_active: bool,
) -> Vec<FooterChipSpec> {
    let mut chips = Vec::with_capacity(10);
    if has_rich_preview || preview_active {
        chips.push(chip(
            PopupHit::Preview,
            if preview_active { "源码" } else { "预览" },
            IconKind::Eye,
            preview_active,
        ));
    }
    if is_scr {
        chips.push(chip(PopupHit::EditSource, "校正", IconKind::Wand, false));
        if has_sel {
            chips.push(chip(
                PopupHit::CopySource,
                if src_copied { "已复原文" } else { "复制原文" },
                IconKind::Copy,
                src_copied,
            ));
        }
    }
    if is_word_sel {
        chips.push(chip(PopupHit::WordCard, "词卡", IconKind::Book, false));
    }
    if has_seg {
        chips.push(chip(PopupHit::Aligned, "对照", IconKind::Columns, false));
    }
    let fav_icon = if fav { IconKind::StarFilled } else { IconKind::Star };
    chips.push(chip(
        PopupHit::Favourite,
        if fav { "已藏" } else { "收藏" },
        fav_icon,
        fav,
    ));
    chips.push(chip(
        PopupHit::Speech,
        if speaking { "停止" } else { "朗读" },
        IconKind::Speaker,
        speaking,
    ));
    if has_sel {
        chips.push(chip(
            PopupHit::SpeakSource,
            if speaking_source { "停止" } else { "读原文" },
            IconKind::Speaker,
            speaking_source,
        ));
        chips.push(chip(PopupHit::Compare, "复核", IconKind::Zap, false));
        chips.push(chip(PopupHit::Polish, "润色", IconKind::Wand, false));
    }
    if !has_rich_preview && !preview_active {
        chips.push(chip(PopupHit::Preview, "预览", IconKind::Eye, false));
    }
    chips
}

pub(super) fn layout_footer_chips(
    chips: &[FooterChipSpec],
    start_x: f32,
    top_y: f32,
    chip_h: f32,
    max_right: f32,
    sc: f32,
) -> FooterChipLayout {
    let gap = 4.0 * sc;
    let more_w = 28.0 * sc;

    // Pass 1: if all eligible chips fit before `max_right`, render them all without `···`.
    let mut cx = start_x;
    let mut all_fit = true;
    for (idx, c) in chips.iter().enumerate() {
        let cw = chip_width(c.label, sc);
        if idx > 0 {
            cx += gap;
        }
        if cx + cw > max_right {
            all_fit = false;
            break;
        }
        cx += cw;
    }

    if all_fit {
        let mut visible = Vec::with_capacity(chips.len());
        let mut x = start_x;
        for c in chips {
            let cw = chip_width(c.label, sc);
            let rect = d2d_rect(x, top_y, x + cw, top_y + chip_h);
            visible.push(PlacedFooterChip { spec: *c, rect });
            x = rect.right + gap;
        }
        return FooterChipLayout {
            visible,
            more_button: None,
            overflow: Vec::new(),
            end_x: x,
        };
    }

    // Pass 2: reserve room for compact `28 * sc` MoreMenu pill and collect overflow in order.
    let mut visible = Vec::new();
    let mut overflow = Vec::new();
    let mut x = start_x;
    let mut overflowed = false;
    for c in chips {
        let cw = chip_width(c.label, sc);
        if !overflowed && x + cw + gap + more_w <= max_right {
            let rect = d2d_rect(x, top_y, x + cw, top_y + chip_h);
            visible.push(PlacedFooterChip { spec: *c, rect });
            x = rect.right + gap;
        } else {
            overflowed = true;
            overflow.push(c.id);
        }
    }

    let more_left = x.min((max_right - more_w).max(start_x));
    let more_rect = d2d_rect(more_left, top_y, more_left + more_w, top_y + chip_h);

    FooterChipLayout {
        visible,
        more_button: (!overflow.is_empty()).then_some(more_rect),
        overflow,
        end_x: more_rect.right + gap,
    }
}

pub(super) fn collect_word_card_footer_chips(
    has_deep: bool,
    deep_loading: bool,
    fav: bool,
    speaking: bool,
    has_sel: bool,
) -> Vec<FooterChipSpec> {
    let mut chips = Vec::with_capacity(7);
    if has_sel {
        chips.push(chip(
            PopupHit::BackToTranslation,
            "译文",
            IconKind::ArrowLR,
            false,
        ));
    }
    let deep_label = if deep_loading {
        "解析中"
    } else if has_deep {
        "已深度"
    } else {
        "深度"
    };
    chips.push(chip(
        PopupHit::WordCardDeep,
        deep_label,
        IconKind::Wand,
        has_deep || deep_loading,
    ));
    let fav_icon = if fav { IconKind::StarFilled } else { IconKind::Star };
    chips.push(chip(
        PopupHit::Favourite,
        if fav { "已藏" } else { "收藏" },
        fav_icon,
        fav,
    ));
    chips.push(chip(
        PopupHit::Speech,
        if speaking { "停止" } else { "朗读" },
        IconKind::Speaker,
        speaking,
    ));
    chips.push(chip(
        PopupHit::WordCardRefresh,
        "刷新",
        IconKind::Reload,
        false,
    ));
    if has_sel {
        chips.push(chip(PopupHit::Compare, "复核", IconKind::Zap, false));
        chips.push(chip(PopupHit::Polish, "润色", IconKind::Wand, false));
    }
    chips
}

pub(super) fn overflow_menu_label(
    hit: PopupHit,
    src_copied: bool,
    is_fav: bool,
    speaking: bool,
    speaking_source: bool,
    preview_active: bool,
) -> Option<&'static str> {
    match hit {
        PopupHit::EditSource => Some("校正原文"),
        PopupHit::CopySource => Some(if src_copied { "已复制原文" } else { "复制原文" }),
        PopupHit::WordCard => Some("词卡"),
        PopupHit::BackToTranslation => Some("切回译文"),
        PopupHit::WordCardDeep => Some("深度解析（词根与辨析）"),
        PopupHit::WordCardRefresh => Some("重新生成词卡"),
        PopupHit::Aligned => Some("对照阅读"),
        PopupHit::Favourite => Some(if is_fav { "取消收藏" } else { "收藏" }),
        PopupHit::Speech => Some(if speaking { "停止朗读" } else { "朗读" }),
        PopupHit::SpeakSource => Some(if speaking_source { "停止朗读原文" } else { "朗读原文" }),
        PopupHit::Compare => Some("多引擎复核"),
        PopupHit::Polish => Some("润色…"),
        PopupHit::Preview => Some(if preview_active {
            "切回 Markdown / LaTeX 源码"
        } else {
            "原地预览公式 / Markdown"
        }),
        _ => None,
    }
}

pub(super) fn overflow_hit_to_action(hit: PopupHit) -> Option<PopupAction> {
    match hit {
        PopupHit::EditSource => Some(PopupAction::EditSource),
        PopupHit::CopySource => Some(PopupAction::CopySource),
        PopupHit::WordCard => Some(PopupAction::WordCard),
        PopupHit::BackToTranslation => Some(PopupAction::BackToTranslation),
        PopupHit::WordCardDeep => Some(PopupAction::WordCardDeep),
        PopupHit::WordCardRefresh => Some(PopupAction::WordCardRefresh),
        PopupHit::Aligned => Some(PopupAction::AlignedReading),
        PopupHit::Favourite => Some(PopupAction::ToggleFavourite),
        PopupHit::Speech => Some(PopupAction::ToggleSpeech),
        PopupHit::SpeakSource => Some(PopupAction::ToggleSpeakSource),
        PopupHit::Compare => Some(PopupAction::CompareReview),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn show_overflow_menu(
    hwnd: HWND,
    anchor: D2D_RECT_F,
    items: &[PopupHit],
    src_copied: bool,
    is_fav: bool,
    speaking: bool,
    speaking_source: bool,
    preview_active: bool,
) -> Option<PopupHit> {
    let mut mapped: Vec<PopupHit> = Vec::with_capacity(items.len());
    let mut entries: Vec<PopupMenuItem<'_>> = Vec::with_capacity(items.len());
    for &hit in items {
        if let Some(label) = overflow_menu_label(
            hit,
            src_copied,
            is_fav,
            speaking,
            speaking_source,
            preview_active,
        ) {
            mapped.push(hit);
            entries.push(PopupMenuItem::Item {
                id: mapped.len(),
                label,
                checked: false,
            });
        }
    }
    let cmd = show_popup_menu_anchored(hwnd, anchor, 2, &entries)?;
    mapped.get(cmd - 1).copied()
}

pub(super) fn show_polish_menu(hwnd: HWND, anchor: D2D_RECT_F) -> Option<String> {
    let entries: Vec<PopupMenuItem<'_>> = POLISH_CHOICES
        .iter()
        .enumerate()
        .map(|(i, &(_code, label))| PopupMenuItem::Item {
            id: i + 1,
            label,
            checked: false,
        })
        .collect();
    let cmd = show_popup_menu_anchored(hwnd, anchor, 2, &entries)?;
    POLISH_CHOICES
        .get(cmd - 1)
        .map(|&(code, _)| code.to_string())
}
