//! Embedded 5-Section Apple-style Fluent Settings D2D Painting.

use crate::core::config::{MAX_FONT_SIZE, MAX_SPACING, MIN_FONT_SIZE, MIN_SPACING};
use crate::core::local_engine::MODEL_FILE;
use crate::core::{APP_VERSION, COMPONENTS, CONTACT_EMAIL, PRODUCT_NAME};
use crate::platform::speech::{
    voice_display_label, EDGE_EN_VOICES, EDGE_ZH_VOICES, SPEECH_RATES,
};
use crate::ui::d2d::{BtnStyle, HitBox, IconKind};
use crate::ui::dialogs::short_mirror_label;
use std::borrow::Cow;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

use super::paint_main::paint_caption_buttons;
use super::state::{
    choice_label, MainHit, MainViewState, SettingsSection, UiPaintCtx, DOUBLE_TAP_ACTION_CHOICES,
    DOUBLE_TAP_MOD_CHOICES, FONT_CHOICES, INTERACTION_CONTENT_BOTTOM_LOGICAL,
    MOUSE_XBUTTON_CHOICES, TRAY_LEFT_CLICK_CHOICES, TRAY_MIDDLE_CLICK_CHOICES,
};

#[derive(Debug, Clone, Copy)]
pub(super) struct DataOcrEngineLayout {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) stacked: bool,
    pub(super) label_rect: D2D_RECT_F,
    pub(super) buttons: [(MainHit, &'static str, &'static str, D2D_RECT_F); 4],
    pub(super) row_h: f32,
}

pub(super) fn data_ocr_engine_extra_h_logical(cw_log: f32) -> f32 {
    if cw_log < 520.0 {
        28.0
    } else {
        0.0
    }
}

pub(super) fn compute_data_ocr_engine_layout(
    card_left: f32,
    card_right: f32,
    row_top: f32,
    sc: f32,
) -> DataOcrEngineLayout {
    let cw_log = (card_right - card_left) / sc.max(0.5);
    let specs = [
        (MainHit::OcrEngAuto, "auto", "自动", 54.0 * sc),
        (MainHit::OcrEngWinrt, "winrt", "Windows OCR", 96.0 * sc),
        (MainHit::OcrEngTesseract, "tesseract", "Tesseract", 76.0 * sc),
        (MainHit::OcrEngPaddleVl, "paddle_vl", "公式 OCR (VL)", 102.0 * sc),
    ];
    let gap = 6.0 * sc;
    let total_btn_w = specs.iter().map(|s| s.3).sum::<f32>() + gap * 3.0;
    let stacked = cw_log < 520.0;
    let (label_rect, btn_top, mut ex, row_h) = if stacked {
        (
            D2D_RECT_F {
                left: card_left + 18.0 * sc,
                top: row_top,
                right: card_right - 18.0 * sc,
                bottom: row_top + 22.0 * sc,
            },
            row_top + 28.0 * sc,
            card_left + 18.0 * sc,
            74.0 * sc,
        )
    } else {
        let start_x = card_right - 18.0 * sc - total_btn_w;
        (
            D2D_RECT_F {
                left: card_left + 18.0 * sc,
                top: row_top,
                right: (start_x - 10.0 * sc).max(card_left + 18.0 * sc),
                bottom: row_top + 30.0 * sc,
            },
            row_top,
            start_x,
            46.0 * sc,
        )
    };
    let mut buttons = [(MainHit::OcrEngAuto, "", "", D2D_RECT_F::default()); 4];
    for (idx, (hit, key, lbl, bw)) in specs.into_iter().enumerate() {
        let r = D2D_RECT_F {
            left: ex,
            top: btn_top,
            right: ex + bw,
            bottom: btn_top + 30.0 * sc,
        };
        buttons[idx] = (hit, key, lbl, r);
        ex += bw + gap;
    }
    DataOcrEngineLayout {
        stacked,
        label_rect,
        buttons,
        row_h,
    }
}

pub(super) fn data_speech_card_height_logical(engine: &str) -> f32 {
    match engine {
        "edge" => 236.0,
        "cloud" => 196.0,
        _ => 188.0,
    }
}

pub(super) fn settings_content_bottom_logical(st: &MainViewState, w_log: f32) -> f32 {
    let cw_log = (w_log - 204.0 - 56.0).clamp(320.0, 740.0);
    match st.section {
        SettingsSection::Model => {
            if st.model_settings.backend == "cloud" {
                674.0
            } else {
                530.0
            }
        }
        SettingsSection::Display => 606.0,
        SettingsSection::Interaction => INTERACTION_CONTENT_BOTTOM_LOGICAL,
        SettingsSection::Data => {
            let ocr_extra = data_ocr_engine_extra_h_logical(cw_log);
            let c2_bot = 608.0 + ocr_extra;
            let c3_h = data_speech_card_height_logical(&st.preferences.speech_engine);
            c2_bot + 14.0 + c3_h + 28.0
        }
        SettingsSection::About => {
            340.0 + (COMPONENTS.len() as f32) * 52.0 + 16.0 + 14.0 + 30.0 + 28.0
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_settings_view(
    ctx: &mut UiPaintCtx<'_, '_>,
    w: f32,
    h: f32,
    st: &MainViewState,
    is_maximized: bool,
    scroll_y: f32,
    focused_cloud_edit: Option<usize>,
    cloud_key_visible: bool,
) {
    let sc = ctx.sc;
    let pal = ctx.pal;
    let rail_w = 204.0 * sc;
    let (hairline_rgb, hairline_alpha) = ctx.hairline();
    let card_rad = 14.0 * sc;

    // Left Navigation Rail
    ctx.c.fill_rect(
        D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: rail_w,
            bottom: h,
        },
        pal.header,
        1.0,
    );
    ctx.c
        .draw_line(rail_w, 0.0, rail_w, h, hairline_rgb, hairline_alpha, 1.0);

    let back_r = D2D_RECT_F {
        left: 14.0 * sc,
        top: 12.0 * sc,
        right: rail_w - 14.0 * sc,
        bottom: 44.0 * sc,
    };
    ctx.btn(back_r, "返回翻译", Some(IconKind::Back), BtnStyle::NavIdle, MainHit::BackBtn, true);
    ctx.sep(18.0 * sc, 54.0 * sc, rail_w - 18.0 * sc);
    ctx.c.draw_text(
        "设置",
        D2D_RECT_F {
            left: 22.0 * sc,
            top: 66.0 * sc,
            right: rail_w - 16.0 * sc,
            bottom: 94.0 * sc,
        },
        17.0 * sc,
        2,
        0,
        pal.ink,
        false,
    );

    let sections = [
        (SettingsSection::Model, MainHit::NavModel, "模型与提示词", IconKind::Model),
        (SettingsSection::Display, MainHit::NavDisplay, "显示与排版", IconKind::Type),
        (SettingsSection::Interaction, MainHit::NavInteraction, "快捷键与启动", IconKind::Keyboard),
        (SettingsSection::Data, MainHit::NavData, "记录与资源", IconKind::History),
        (SettingsSection::About, MainHit::NavAbout, "关于", IconKind::Info),
    ];
    let mut ny = 104.0 * sc;
    for (sec, hit_id, label, icon) in sections {
        let nr = D2D_RECT_F {
            left: 14.0 * sc,
            top: ny,
            right: rail_w - 14.0 * sc,
            bottom: ny + 36.0 * sc,
        };
        let style = if st.section == sec {
            BtnStyle::NavSelected
        } else {
            BtnStyle::NavIdle
        };
        ctx.btn(nr, label, Some(icon), style, hit_id, true);
        if sec == SettingsSection::About && st.available_update.is_some() {
            ctx.c.fill_circle(
                nr.right - 14.0 * sc,
                (nr.top + nr.bottom) * 0.5,
                3.5 * sc,
                pal.accent,
                1.0,
            );
        }
        ny += 41.0 * sc;
    }

    // Bottom Exit button
    let exit_r = D2D_RECT_F {
        left: 14.0 * sc,
        top: h - 48.0 * sc,
        right: rail_w - 14.0 * sc,
        bottom: h - 14.0 * sc,
    };
    ctx.sep(18.0 * sc, exit_r.top - 10.0 * sc, rail_w - 18.0 * sc);
    ctx.btn(exit_r, "退出应用", Some(IconKind::Exit), BtnStyle::NavIdle, MainHit::ExitBtn, true);

    // Top-right integrated Win11 Caption Buttons
    let cap_left = paint_caption_buttons(ctx, w, 12.0 * sc, is_maximized);

    // Right Content Area
    let cx = rail_w + 28.0 * sc;
    let cw = (w - cx - 28.0 * sc).min(740.0 * sc).max(320.0 * sc);
    let title_right = (cx + cw).min(cap_left - 12.0 * sc);
    let (title, subtitle) = match st.section {
        SettingsSection::Model => ("模型与提示词", "选择本地 GGUF 模型或云端 OpenAI 接口，管理配置、提示词与术语表。"),
        SettingsSection::Display => ("显示与排版", "适用于主窗口和译文浮窗，修改后即时生效。"),
        SettingsSection::Interaction => ("快捷键与启动", "管理全局快捷键、悬浮快捷栏、托盘快捷点击与触发手势。"),
        SettingsSection::Data => ("记录与资源", "管理本地历史、翻译缓存、空闲模型释放和截屏 OCR 布局。"),
        SettingsSection::About => ("关于蓝羽翻译", "Windows 原生 Rust + Direct2D 高性能桌面翻译工具。"),
    };
    ctx.c.draw_text(
        title,
        D2D_RECT_F { left: cx, top: 18.0 * sc, right: title_right, bottom: 48.0 * sc },
        21.0 * sc,
        2,
        0,
        pal.ink,
        false,
    );
    ctx.c.draw_text(
        subtitle,
        D2D_RECT_F { left: cx, top: 50.0 * sc, right: cx + cw, bottom: 70.0 * sc },
        12.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    ctx.sep(cx, 80.0 * sc, cx + cw);

    let scroll_top = 81.0 * sc;
    let sy = -scroll_y * sc;
    let hits_before = ctx.hits.len();
    ctx.c.push_clip(D2D_RECT_F {
        left: rail_w,
        top: scroll_top,
        right: w,
        bottom: h,
    });

    match st.section {
        SettingsSection::Model => {
            paint_settings_model(ctx, cx, cw, sy, card_rad, st, focused_cloud_edit, cloud_key_visible);
        }
        SettingsSection::Display => paint_settings_display(ctx, cx, cw, sy, card_rad, st),
        SettingsSection::Interaction => paint_settings_interaction(ctx, cx, cw, sy, card_rad, st),
        SettingsSection::Data => paint_settings_data(ctx, cx, cw, sy, card_rad, st),
        SettingsSection::About => paint_settings_about(ctx, cx, cw, sy, card_rad, st),
    }

    ctx.c.pop_clip();

    // O(N) in-place compaction clipping hit-boxes inside the scrolled viewport
    let mut write = hits_before;
    for read in hits_before..ctx.hits.len() {
        let mut hb = ctx.hits[read];
        if hb.rect.bottom <= scroll_top || hb.rect.top >= h {
            continue;
        }
        if hb.rect.top < scroll_top {
            hb.rect.top = scroll_top;
        }
        if hb.rect.bottom > h {
            hb.rect.bottom = h;
        }
        ctx.hits[write] = hb;
        write += 1;
    }
    ctx.hits.truncate(write);
}

#[allow(clippy::too_many_arguments)]
fn paint_settings_model(
    ctx: &mut UiPaintCtx<'_, '_>,
    cx: f32,
    cw: f32,
    sy: f32,
    card_rad: f32,
    st: &MainViewState,
    focused_cloud_edit: Option<usize>,
    cloud_key_visible: bool,
) {
    let sc = ctx.sc;
    let pal = ctx.pal;
    let (hairline_rgb, _) = ctx.hairline();

    // Card 1: Translation Profile
    let c1 = D2D_RECT_F { left: cx, top: 92.0 * sc + sy, right: cx + cw, bottom: 176.0 * sc + sy };
    ctx.c.draw_card(c1, card_rad, pal.card, pal.border, pal.dark);
    ctx.c.draw_text(
        "翻译配置",
        D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.top + 14.0 * sc, right: c1.right - 18.0 * sc, bottom: c1.top + 34.0 * sc },
        13.0 * sc,
        2,
        0,
        pal.ink,
        false,
    );
    let py = c1.top + 40.0 * sc;
    let ph = 30.0 * sc;
    let del_r = D2D_RECT_F { left: c1.right - 76.0 * sc, top: py, right: c1.right - 18.0 * sc, bottom: py + ph };
    let ren_r = D2D_RECT_F { left: del_r.left - 72.0 * sc, top: py, right: del_r.left - 8.0 * sc, bottom: py + ph };
    let sav_r = D2D_RECT_F { left: ren_r.left - 78.0 * sc, top: py, right: ren_r.left - 8.0 * sc, bottom: py + ph };
    let pk_r = D2D_RECT_F { left: c1.left + 18.0 * sc, top: py, right: (sav_r.left - 12.0 * sc).max(c1.left + 140.0 * sc), bottom: py + ph };

    ctx.btn(pk_r, &format!("{}  ▾", st.active_profile), None, BtnStyle::Secondary, MainHit::ProfilePicker, true);
    ctx.btn(sav_r, "另存为", None, BtnStyle::Secondary, MainHit::ProfileSaveAs, true);
    ctx.btn(ren_r, "重命名", None, BtnStyle::Secondary, MainHit::ProfileRename, true);
    ctx.btn(del_r, "删除", None, BtnStyle::Secondary, MainHit::ProfileDelete, st.profiles.len() > 1);

    // Card 2: Model Source (Local GGUF vs Cloud API)
    let is_cloud = st.model_settings.backend == "cloud";
    let c2 = D2D_RECT_F {
        left: cx,
        top: 190.0 * sc + sy,
        right: cx + cw,
        bottom: (if is_cloud { 562.0 } else { 418.0 }) * sc + sy,
    };
    ctx.c.draw_card(c2, card_rad, pal.card, pal.border, pal.dark);
    ctx.c.draw_text(
        "模型来源",
        D2D_RECT_F { left: c2.left + 18.0 * sc, top: c2.top + 14.0 * sc, right: c2.right - 18.0 * sc, bottom: c2.top + 36.0 * sc },
        13.0 * sc,
        2,
        0,
        pal.ink,
        false,
    );
    let seg_shell = D2D_RECT_F {
        left: c2.left + 18.0 * sc,
        top: c2.top + 44.0 * sc,
        right: c2.left + 328.0 * sc,
        bottom: c2.top + 78.0 * sc,
    };
    ctx.c.fill_round_rect(seg_shell, 9.5 * sc, pal.subtle, 1.0);
    let seg_mid = (seg_shell.left + seg_shell.right) * 0.5;
    let seg_l = D2D_RECT_F { left: seg_shell.left + 3.0 * sc, top: seg_shell.top + 3.0 * sc, right: seg_mid - 1.5 * sc, bottom: seg_shell.bottom - 3.0 * sc };
    let seg_r = D2D_RECT_F { left: seg_mid + 1.5 * sc, top: seg_shell.top + 3.0 * sc, right: seg_shell.right - 3.0 * sc, bottom: seg_shell.bottom - 3.0 * sc };
    ctx.btn(seg_l, "本地模型 (GGUF)", None, if !is_cloud { BtnStyle::Primary } else { BtnStyle::Borderless }, MainHit::SegLocal, true);
    ctx.btn(seg_r, "云端 API (OpenAI)", None, if is_cloud { BtnStyle::Primary } else { BtnStyle::Borderless }, MainHit::SegCloud, true);

    if !is_cloud {
        let y1 = c2.top + 94.0 * sc;
        ctx.c.draw_text("模型文件", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y1, right: c2.left + 100.0 * sc, bottom: y1 + 30.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
        let mp_label: Cow<'_, str> = st
            .model_settings
            .model_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy())
            .unwrap_or_else(|| Cow::Owned(format!("默认 ({MODEL_FILE})")));
        let br_btn = D2D_RECT_F { left: c2.right - 104.0 * sc, top: y1, right: c2.right - 18.0 * sc, bottom: y1 + 30.0 * sc };
        let mgr_btn = D2D_RECT_F { left: br_btn.left - 98.0 * sc, top: y1, right: br_btn.left - 8.0 * sc, bottom: y1 + 30.0 * sc };
        ctx.c.draw_text(&mp_label, D2D_RECT_F { left: c2.left + 108.0 * sc, top: y1, right: mgr_btn.left - 12.0 * sc, bottom: y1 + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
        ctx.btn(mgr_btn, "模型管理…", None, BtnStyle::SoftAccent, MainHit::ManageModels, true);
        ctx.btn(br_btn, "浏览模型…", None, BtnStyle::Secondary, MainHit::BrowseModel, true);

        let y2 = y1 + 44.0 * sc;
        ctx.c.draw_text("推理设备", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y2, right: c2.left + 100.0 * sc, bottom: y2 + 30.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
        let da = D2D_RECT_F { left: c2.left + 108.0 * sc, top: y2, right: c2.left + 244.0 * sc, bottom: y2 + 30.0 * sc };
        let dc = D2D_RECT_F { left: da.right + 8.0 * sc, top: y2, right: da.right + 108.0 * sc, bottom: y2 + 30.0 * sc };
        let is_cpu = st.inference_device == "cpu";
        ctx.btn(da, "自动（GPU 优先）", None, if !is_cpu { BtnStyle::SoftAccent } else { BtnStyle::Secondary }, MainHit::DevAuto, true);
        ctx.btn(dc, "仅 CPU", None, if is_cpu { BtnStyle::SoftAccent } else { BtnStyle::Secondary }, MainHit::DevCpu, true);

        let y3 = y2 + 44.0 * sc;
        let state_desc = format!("{} · {}", st.model_detail_name, st.model_detail_device);
        ctx.c.draw_text(&state_desc, D2D_RECT_F { left: c2.left + 18.0 * sc, top: y3, right: c2.right - 216.0 * sc, bottom: y3 + 30.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
        let ul = D2D_RECT_F { left: c2.right - 98.0 * sc, top: y3, right: c2.right - 18.0 * sc, bottom: y3 + 30.0 * sc };
        let ld = D2D_RECT_F { left: ul.left - 106.0 * sc, top: y3, right: ul.left - 8.0 * sc, bottom: y3 + 30.0 * sc };
        let ld_label = if st.model_state == "ready" { "重新加载" } else { "加载模型" };
        ctx.btn(ld, ld_label, Some(IconKind::Reload), BtnStyle::SoftAccent, MainHit::ModelLoadBtn, st.model_state != "loading");
        ctx.btn(ul, "卸载释放", None, BtnStyle::Secondary, MainHit::ModelUnloadBtn, st.model_state == "ready");
    } else {
        let py_row = c2.top + 90.0 * sc;
        ctx.c.draw_text("快捷预设", D2D_RECT_F { left: c2.left + 18.0 * sc, top: py_row, right: c2.left + 110.0 * sc, bottom: py_row + 30.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
        let preset_r = D2D_RECT_F { left: c2.left + 116.0 * sc, top: py_row, right: c2.left + 232.0 * sc, bottom: py_row + 30.0 * sc };
        let fetch_r = D2D_RECT_F { left: preset_r.right + 8.0 * sc, top: py_row, right: preset_r.right + 98.0 * sc, bottom: py_row + 30.0 * sc };
        ctx.btn(preset_r, "常用服务商 ▾", None, BtnStyle::SoftAccent, MainHit::CloudPresetBtn, true);
        ctx.btn(fetch_r, if st.cloud_fetching_models { "拉取中…" } else { "拉取模型" }, None, BtnStyle::Secondary, MainHit::CloudFetchModelsBtn, !st.cloud_fetching_models);
        if c2.right - 18.0 * sc - (fetch_r.right + 12.0 * sc) >= 110.0 * sc {
            ctx.c.draw_text(
                "支持 OpenAI 兼容 /models",
                D2D_RECT_F { left: fetch_r.right + 12.0 * sc, top: py_row, right: c2.right - 18.0 * sc, bottom: py_row + 30.0 * sc },
                11.0 * sc,
                0,
                0,
                pal.muted,
                false,
            );
        }

        for (i, lbl) in ["API 地址", "模型名称", "API 密钥"].iter().enumerate() {
            let y = c2.top + (132.0 + (i as f32) * 44.0) * sc;
            ctx.c.draw_text(lbl, D2D_RECT_F { left: c2.left + 18.0 * sc, top: y, right: c2.left + 110.0 * sc, bottom: y + 34.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
            let shell = D2D_RECT_F { left: c2.left + 116.0 * sc, top: y, right: c2.right - 18.0 * sc, bottom: y + 34.0 * sc };
            ctx.c.fill_round_rect(shell, 9.0 * sc, pal.card, 1.0);
            if focused_cloud_edit == Some(i) {
                ctx.c.stroke_round_rect(shell, 9.0 * sc, pal.accent, 1.0, 1.5 * sc);
            } else {
                ctx.c.stroke_round_rect(shell, 9.0 * sc, hairline_rgb, if pal.dark { 0.12 } else { 0.10 }, 1.0);
            }
            if i == 2 {
                let eye_r = D2D_RECT_F {
                    left: shell.right - 31.0 * sc,
                    top: shell.top + 3.0 * sc,
                    right: shell.right - 3.0 * sc,
                    bottom: shell.bottom - 3.0 * sc,
                };
                ctx.btn(
                    eye_r,
                    "",
                    Some(if cloud_key_visible { IconKind::EyeOff } else { IconKind::Eye }),
                    BtnStyle::Borderless,
                    MainHit::CloudKeyEyeBtn,
                    true,
                );
            }
        }
        draw_toggle_row(
            ctx,
            c2.left,
            c2.right,
            c2.top + 266.0 * sc,
            "极速翻译（抑制思考链）",
            "对 Qwen3 / 豆包 / GLM / Gemini 等混合推理模型关闭思考过程，不支持时自动兼容回退。",
            MainHit::ToggleSuppressThinking,
            st.model_settings.cloud.suppress_thinking,
        );
        let by = c2.bottom - 48.0 * sc;
        let sv = D2D_RECT_F { left: c2.right - 116.0 * sc, top: by, right: c2.right - 18.0 * sc, bottom: by + 32.0 * sc };
        let ts = D2D_RECT_F { left: sv.left - 102.0 * sc, top: by, right: sv.left - 8.0 * sc, bottom: by + 32.0 * sc };
        ctx.btn(ts, if st.cloud_testing { "测试中…" } else { "测试连接" }, None, BtnStyle::Secondary, MainHit::CloudTestBtn, !st.cloud_testing);
        ctx.btn(sv, "保存配置", None, BtnStyle::Primary, MainHit::CloudSaveBtn, true);

        if !st.cloud_feedback.is_empty() {
            ctx.c.draw_text(
                &st.cloud_feedback,
                D2D_RECT_F { left: c2.left + 18.0 * sc, top: by, right: ts.left - 12.0 * sc, bottom: by + 32.0 * sc },
                11.5 * sc,
                0,
                0,
                if st.cloud_feedback_error { pal.error } else { pal.success },
                false,
            );
        }
    }

    // Card 3: Prompt & Glossary
    let c3_top = c2.bottom + 14.0 * sc;
    let c3 = D2D_RECT_F { left: cx, top: c3_top, right: cx + cw, bottom: c3_top + 72.0 * sc };
    ctx.c.draw_card(c3, card_rad, pal.card, pal.border, pal.dark);
    let p_desc = if st.model_settings.prompt_template.is_some() {
        "提示词：已自定义"
    } else {
        "提示词：默认模板"
    };
    let pg_desc = format!(
        "{p_desc}    ·    术语表：{} 条 · 代码保护{}",
        st.glossary.entries.len(),
        if st.glossary.protect_literals { "开" } else { "关" }
    );
    ctx.c.draw_text(&pg_desc, D2D_RECT_F { left: c3.left + 18.0 * sc, top: c3.top, right: c3.right - 224.0 * sc, bottom: c3.bottom }, 12.5 * sc, 0, 0, pal.ink, false);
    let gl_r = D2D_RECT_F { left: c3.right - 108.0 * sc, top: c3.top + 21.0 * sc, right: c3.right - 18.0 * sc, bottom: c3.top + 51.0 * sc };
    let pr_r = D2D_RECT_F { left: gl_r.left - 108.0 * sc, top: c3.top + 21.0 * sc, right: gl_r.left - 8.0 * sc, bottom: c3.top + 51.0 * sc };
    ctx.btn(pr_r, "编辑提示词", None, BtnStyle::Secondary, MainHit::EditPromptBtn, true);
    ctx.btn(gl_r, "术语表…", None, BtnStyle::Secondary, MainHit::EditGlossaryBtn, true);
}

fn paint_settings_display(
    ctx: &mut UiPaintCtx<'_, '_>,
    cx: f32,
    cw: f32,
    sy: f32,
    card_rad: f32,
    st: &MainViewState,
) {
    let sc = ctx.sc;
    let pal = ctx.pal;
    let (hairline_rgb, hairline_alpha) = ctx.hairline();
    let split = (cw * 0.57).max(284.0 * sc).min((cw - 160.0 * sc).max(250.0 * sc));
    let card_bot_y = 378.0 * sc + sy;
    let left = D2D_RECT_F { left: cx, top: 92.0 * sc + sy, right: cx + split, bottom: card_bot_y };
    ctx.c.draw_card(left, card_rad, pal.card, pal.border, pal.dark);

    // Row 1: Font Family
    let r1y = left.top + 18.0 * sc;
    ctx.c.draw_text("译文字体", D2D_RECT_F { left: left.left + 18.0 * sc, top: r1y, right: left.left + 114.0 * sc, bottom: r1y + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
    let fam_label = FONT_CHOICES
        .iter()
        .find(|(_, v)| *v == st.display.font_family)
        .map(|(l, _)| *l)
        .unwrap_or("默认（随应用）");
    let fp_r = D2D_RECT_F { left: left.right - 190.0 * sc, top: r1y, right: left.right - 18.0 * sc, bottom: r1y + 30.0 * sc };
    ctx.btn(fp_r, &format!("{fam_label} ▾"), None, BtnStyle::Secondary, MainHit::FontPicker, true);

    // Row 2 & 3: Font Size + Spacing steppers
    for (row_idx, title, val_lbl, minus_id, plus_id, can_minus, can_plus) in [
        (1, "译文字号", format!("{} pt", st.display.font_size), MainHit::FontSizeMinus, MainHit::FontSizePlus, st.display.font_size > MIN_FONT_SIZE, st.display.font_size < MAX_FONT_SIZE),
        (2, "译文间距", format!("{} px", st.display.spacing), MainHit::SpacingMinus, MainHit::SpacingPlus, st.display.spacing > MIN_SPACING, st.display.spacing < MAX_SPACING),
    ] {
        let ry = r1y + (row_idx as f32) * 54.0 * sc;
        ctx.sep(left.left + 18.0 * sc, ry - 12.0 * sc, left.right - 18.0 * sc);
        ctx.c.draw_text(title, D2D_RECT_F { left: left.left + 18.0 * sc, top: ry, right: left.left + 120.0 * sc, bottom: ry + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
        let plus_r = D2D_RECT_F { left: left.right - 48.0 * sc, top: ry, right: left.right - 18.0 * sc, bottom: ry + 30.0 * sc };
        let minus_r = D2D_RECT_F { left: plus_r.left - 96.0 * sc, top: ry, right: plus_r.left - 66.0 * sc, bottom: ry + 30.0 * sc };
        ctx.btn(minus_r, "−", None, BtnStyle::Secondary, minus_id, can_minus);
        ctx.c.draw_text(&val_lbl, D2D_RECT_F { left: minus_r.right, top: ry, right: plus_r.left, bottom: ry + 30.0 * sc }, 12.5 * sc, 1, 1, pal.ink, false);
        ctx.btn(plus_r, "+", None, BtnStyle::Secondary, plus_id, can_plus);
    }

    // Row 4: Hover button size
    let r4y = r1y + 162.0 * sc;
    ctx.sep(left.left + 18.0 * sc, r4y - 12.0 * sc, left.right - 18.0 * sc);
    ctx.c.draw_text("划词按钮大小", D2D_RECT_F { left: left.left + 18.0 * sc, top: r4y, right: left.left + 120.0 * sc, bottom: r4y + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
    let mut bx = left.right - 156.0 * sc;
    for (hit, key, lbl) in [
        (MainHit::BtnSizeSmall, "small", "小"),
        (MainHit::BtnSizeMedium, "medium", "中"),
        (MainHit::BtnSizeLarge, "large", "大"),
    ] {
        let br = D2D_RECT_F { left: bx, top: r4y, right: bx + 42.0 * sc, bottom: r4y + 30.0 * sc };
        let style = if st.display.button_size == key { BtnStyle::Primary } else { BtnStyle::Secondary };
        ctx.btn(br, lbl, None, style, hit, true);
        bx += 48.0 * sc;
    }

    // Row 5: Manual Theme Mode
    let r5y = r4y + 54.0 * sc;
    ctx.sep(left.left + 18.0 * sc, r5y - 12.0 * sc, left.right - 18.0 * sc);
    ctx.c.draw_text("界面主题", D2D_RECT_F { left: left.left + 18.0 * sc, top: r5y, right: left.left + 90.0 * sc, bottom: r5y + 30.0 * sc }, 12.5 * sc, 1, 0, pal.ink, false);
    let mut tx = left.right - 186.0 * sc;
    for (hit, key, lbl, bw) in [
        (MainHit::ThemeSystem, "system", "跟随系统", 68.0 * sc),
        (MainHit::ThemeLight, "light", "浅色", 45.0 * sc),
        (MainHit::ThemeDark, "dark", "深色", 45.0 * sc),
    ] {
        let tr = D2D_RECT_F { left: tx, top: r5y, right: tx + bw, bottom: r5y + 30.0 * sc };
        let style = if st.preferences.theme_mode == key { BtnStyle::Primary } else { BtnStyle::Secondary };
        ctx.btn(tr, lbl, None, style, hit, true);
        tx += bw + 5.0 * sc;
    }

    // Right Live Preview Card
    let prev = D2D_RECT_F { left: left.right + 16.0 * sc, top: 92.0 * sc + sy, right: cx + cw, bottom: card_bot_y };
    ctx.c.draw_card(prev, card_rad, pal.card, pal.border, pal.dark);
    ctx.c.draw_text("实时预览", D2D_RECT_F { left: prev.left + 18.0 * sc, top: prev.top + 16.0 * sc, right: prev.right - 18.0 * sc, bottom: prev.top + 38.0 * sc }, 13.0 * sc, 2, 0, pal.ink, false);
    let sample_box = D2D_RECT_F { left: prev.left + 18.0 * sc, top: prev.top + 48.0 * sc, right: prev.right - 18.0 * sc, bottom: prev.bottom - 72.0 * sc };
    ctx.c.fill_round_rect(sample_box, 10.0 * sc, pal.subtle, 1.0);
    ctx.c.stroke_round_rect(sample_box, 10.0 * sc, hairline_rgb, hairline_alpha, 1.0);
    let sample_sz = (st.display.font_size as f32 * (96.0 / 72.0)).clamp(10.0, 24.0) * sc;
    ctx.c.draw_text_preview(
        "好的想法始于一个问题。\n每天留一点时间核对译文，细节会更清楚。",
        D2D_RECT_F { left: sample_box.left + 16.0 * sc, top: sample_box.top + 14.0 * sc, right: sample_box.right - 16.0 * sc, bottom: sample_box.bottom - 12.0 * sc },
        &st.display.font_family,
        sample_sz,
        st.display.spacing as f32 * sc,
        pal.ink,
    );
    ctx.c.draw_text("划词按钮预览", D2D_RECT_F { left: prev.left + 18.0 * sc, top: prev.bottom - 56.0 * sc, right: prev.right - 72.0 * sc, bottom: prev.bottom - 16.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
    let bsz = st.display.button_px() as f32 * sc;
    ctx.c.draw_brand_logo(D2D_RECT_F {
        left: prev.right - 18.0 * sc - bsz,
        top: prev.bottom - 36.0 * sc - bsz * 0.5,
        right: prev.right - 18.0 * sc,
        bottom: prev.bottom - 36.0 * sc + bsz * 0.5,
    });

    // Card 2: Markdown / Formula / WebView2 Rendering Settings
    let md_card = D2D_RECT_F { left: cx, top: 392.0 * sc + sy, right: cx + cw, bottom: 582.0 * sc + sy };
    ctx.c.draw_card(md_card, card_rad, pal.card, pal.border, pal.dark);
    draw_toggle_row(
        ctx,
        md_card.left,
        md_card.right,
        md_card.top + 13.0 * sc,
        "译文 Markdown / 代码渲染",
        "将常规译文中的代码块、行内代码、粗体、列表、公式与表格渲染为排版样式（复制仍为原始源码）。",
        MainHit::ToggleMarkdownRender,
        st.preferences.markdown_render_enabled,
    );
    ctx.sep(md_card.left + 18.0 * sc, md_card.top + 68.0 * sc, md_card.right - 18.0 * sc);
    draw_toggle_row(
        ctx,
        md_card.left,
        md_card.right,
        md_card.top + 80.0 * sc,
        "公式 / 表格自动渲染预览",
        "检测到 LaTeX 数学公式或 Markdown / HTML 表格时自动切换离线 KaTeX 渲染预览。",
        MainHit::ToggleAutoPreviewFormula,
        st.preferences.auto_preview_formula,
    );
    ctx.sep(md_card.left + 18.0 * sc, md_card.top + 136.0 * sc, md_card.right - 18.0 * sc);
    let wv_row_y = md_card.top + 144.0 * sc;
    let wv_dot_y = wv_row_y + 16.0 * sc;
    if let Some(ref ver) = st.webview2_version {
        ctx.c.fill_circle(md_card.left + 23.0 * sc, wv_dot_y, 4.0 * sc, pal.success, 1.0);
        let msg = format!("WebView2 渲染引擎已就绪 (v{ver}) · 100% 离线 KaTeX 公式与表格渲染");
        ctx.c.draw_text(&msg, D2D_RECT_F { left: md_card.left + 35.0 * sc, top: wv_row_y + 4.0 * sc, right: md_card.right - 18.0 * sc, bottom: wv_row_y + 28.0 * sc }, 11.5 * sc, 0, 0, pal.muted, false);
    } else {
        ctx.c.fill_circle(md_card.left + 23.0 * sc, wv_dot_y, 4.0 * sc, pal.error, 0.9);
        let dl_r = D2D_RECT_F { left: md_card.right - 154.0 * sc, top: wv_row_y + 2.0 * sc, right: md_card.right - 18.0 * sc, bottom: wv_row_y + 30.0 * sc };
        ctx.c.draw_text(
            "未检测到 Edge WebView2 运行时（当前使用原生轻量排版兜底）",
            D2D_RECT_F { left: md_card.left + 35.0 * sc, top: wv_row_y + 4.0 * sc, right: dl_r.left - 10.0 * sc, bottom: wv_row_y + 28.0 * sc },
            11.5 * sc,
            0,
            0,
            pal.muted,
            false,
        );
        ctx.btn(dl_r, "下载 WebView2 运行时", None, BtnStyle::SoftAccent, MainHit::DownloadWebView2Btn, true);
    }
}

fn paint_settings_interaction(
    ctx: &mut UiPaintCtx<'_, '_>,
    cx: f32,
    cw: f32,
    sy: f32,
    card_rad: f32,
    st: &MainViewState,
) {
    let sc = ctx.sc;
    let pal = ctx.pal;

    // Card 1: Global Hotkeys & App Rules
    let c1 = D2D_RECT_F { left: cx, top: 92.0 * sc + sy, right: cx + cw, bottom: 236.0 * sc + sy };
    ctx.c.draw_card(c1, card_rad, pal.card, pal.border, pal.dark);
    ctx.c.draw_text("快捷键与应用规则", D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.top + 16.0 * sc, right: c1.right - 126.0 * sc, bottom: c1.top + 38.0 * sc }, 13.0 * sc, 2, 0, pal.ink, false);
    let sum1 = format!("划词  {}    ·    截屏  {}", st.interaction.selection.label(), st.interaction.screenshot.label());
    let sum2 = format!("原地替换  {}    ·    截屏识字  {}", st.interaction.replace_selection.label(), st.interaction.ocr_only.label());
    let sum3 = format!("聚光灯快译  {}", st.interaction.spotlight_hotkey.label());
    for (idx, line) in [sum1.as_str(), sum2.as_str(), sum3.as_str()].into_iter().enumerate() {
        let top = c1.top + (44.0 + (idx as f32) * 22.0) * sc;
        ctx.c.draw_text(line, D2D_RECT_F { left: c1.left + 18.0 * sc, top, right: c1.right - 126.0 * sc, bottom: top + 20.0 * sc }, 12.0 * sc, 0, 0, pal.muted, false);
    }
    ctx.c.draw_text("支持 F1–F11 单键直达（F12 为系统保留键）", D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.top + 112.0 * sc, right: c1.right - 126.0 * sc, bottom: c1.top + 130.0 * sc }, 11.0 * sc, 0, 0, pal.muted, false);
    let eb = D2D_RECT_F { left: c1.right - 108.0 * sc, top: c1.top + 56.0 * sc, right: c1.right - 18.0 * sc, bottom: c1.top + 88.0 * sc };
    ctx.btn(eb, "编辑规则", None, BtnStyle::Secondary, MainHit::EditRulesBtn, true);

    // Card 2: Bluefeather Floating Quick Bar
    let c_qb = D2D_RECT_F { left: cx, top: 250.0 * sc + sy, right: cx + cw, bottom: 434.0 * sc + sy };
    ctx.c.draw_card(c_qb, card_rad, pal.card, pal.border, pal.dark);
    let reset_r = D2D_RECT_F { left: c_qb.right - 138.0 * sc, top: c_qb.top + 10.0 * sc, right: c_qb.right - 18.0 * sc, bottom: c_qb.top + 38.0 * sc };
    ctx.c.draw_text("羽蓝悬浮快捷栏", D2D_RECT_F { left: c_qb.left + 18.0 * sc, top: c_qb.top + 14.0 * sc, right: reset_r.left - 12.0 * sc, bottom: c_qb.top + 36.0 * sc }, 13.0 * sc, 2, 0, pal.ink, false);
    ctx.btn(reset_r, "重置快捷栏位置", None, BtnStyle::Secondary, MainHit::ResetQuickBarPosBtn, true);
    ctx.sep(c_qb.left + 18.0 * sc, c_qb.top + 48.0 * sc, c_qb.right - 18.0 * sc);
    draw_toggle_row(ctx, c_qb.left, c_qb.right, c_qb.top + 60.0 * sc, "显示桌面悬浮快捷栏", "桌面边缘悬浮快捷胶囊，一键直达常用功能。", MainHit::ToggleQuickBar, st.preferences.quick_bar_enabled);
    ctx.sep(c_qb.left + 18.0 * sc, c_qb.top + 114.0 * sc, c_qb.right - 18.0 * sc);
    draw_toggle_row(ctx, c_qb.left, c_qb.right, c_qb.top + 126.0 * sc, "贴边自动隐身", "贴近屏幕外沿自动收起为蓝羽光条，悬停展开。", MainHit::ToggleQuickBarAutoHide, st.preferences.quick_bar_auto_hide);

    // Card 3: Taskbar Tray Quick Clicks
    let c_tray = D2D_RECT_F { left: cx, top: 448.0 * sc + sy, right: cx + cw, bottom: 624.0 * sc + sy };
    ctx.c.draw_card(c_tray, card_rad, pal.card, pal.border, pal.dark);
    ctx.c.draw_text("任务栏托盘快捷点击", D2D_RECT_F { left: c_tray.left + 18.0 * sc, top: c_tray.top + 14.0 * sc, right: c_tray.right - 18.0 * sc, bottom: c_tray.top + 36.0 * sc }, 13.0 * sc, 2, 0, pal.ink, false);
    ctx.sep(c_tray.left + 18.0 * sc, c_tray.top + 46.0 * sc, c_tray.right - 18.0 * sc);
    let left_lbl = format!("{} ▾", choice_label(TRAY_LEFT_CLICK_CHOICES, &st.preferences.tray_left_click, "打开主窗口"));
    draw_selector_row(ctx, c_tray.left, c_tray.right, c_tray.top + 58.0 * sc, "托盘左键单击", "单击通知区域蓝羽图标时触发的动作。", &left_lbl, 124.0 * sc, MainHit::TrayLeftClickPicker);
    ctx.sep(c_tray.left + 18.0 * sc, c_tray.top + 110.0 * sc, c_tray.right - 18.0 * sc);
    let mid_lbl = format!("{} ▾", choice_label(TRAY_MIDDLE_CLICK_CHOICES, &st.preferences.tray_middle_click, "截屏翻译"));
    draw_selector_row(ctx, c_tray.left, c_tray.right, c_tray.top + 122.0 * sc, "托盘中键单击", "中键点击通知区域蓝羽图标时触发。", &mid_lbl, 124.0 * sc, MainHit::TrayMiddleClickPicker);

    // Card 4: Minimalist Trigger Gestures
    let c_gest = D2D_RECT_F { left: cx, top: 638.0 * sc + sy, right: cx + cw, bottom: 968.0 * sc + sy };
    ctx.c.draw_card(c_gest, card_rad, pal.card, pal.border, pal.dark);
    ctx.c.draw_text("极简触发手势", D2D_RECT_F { left: c_gest.left + 18.0 * sc, top: c_gest.top + 14.0 * sc, right: c_gest.right - 18.0 * sc, bottom: c_gest.top + 36.0 * sc }, 13.0 * sc, 2, 0, pal.ink, false);
    for (idx, title, desc, label, hit_id) in [
        (0, "双击修饰键", "连按两次修饰键触发；关闭时不装键盘钩子。", format!("{} ▾", choice_label(DOUBLE_TAP_MOD_CHOICES, &st.preferences.double_tap_modifier, "关闭")), MainHit::DoubleTapModPicker),
        (1, "双击触发动作", "双击修饰键后执行的功能，全屏自动避让。", format!("{} ▾", choice_label(DOUBLE_TAP_ACTION_CHOICES, &st.preferences.double_tap_action, "截屏翻译")), MainHit::DoubleTapActionPicker),
        (2, "鼠标侧键 1 (X1)", "鼠标后退侧键快捷动作，全屏自动放行。", format!("{} ▾", choice_label(MOUSE_XBUTTON_CHOICES, &st.preferences.mouse_xbutton1_action, "无操作")), MainHit::MouseX1Picker),
        (3, "鼠标侧键 2 (X2)", "鼠标前进侧键快捷动作，全屏自动放行。", format!("{} ▾", choice_label(MOUSE_XBUTTON_CHOICES, &st.preferences.mouse_xbutton2_action, "无操作")), MainHit::MouseX2Picker),
    ] {
        let sep_y = c_gest.top + (46.0 + (idx as f32) * 64.0) * sc;
        ctx.sep(c_gest.left + 18.0 * sc, sep_y, c_gest.right - 18.0 * sc);
        draw_selector_row(ctx, c_gest.left, c_gest.right, sep_y + 12.0 * sc, title, desc, &label, 124.0 * sc, hit_id);
    }
    ctx.c.draw_text(
        "设为「无操作」时 100% 透传，不影响浏览器前进/后退。",
        D2D_RECT_F { left: c_gest.left + 18.0 * sc, top: c_gest.top + 298.0 * sc, right: c_gest.right - 18.0 * sc, bottom: c_gest.top + 318.0 * sc },
        11.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );

    // Card 5: Selection Popup, Fallbacks & Launch on Startup
    let c2 = D2D_RECT_F { left: cx, top: 982.0 * sc + sy, right: cx + cw, bottom: 1324.0 * sc + sy };
    ctx.c.draw_card(c2, card_rad, pal.card, pal.border, pal.dark);
    draw_toggle_row(ctx, c2.left, c2.right, c2.top + 16.0 * sc, "划词浮窗", "选中文字后在光标旁轻巧浮现蓝羽按钮。", MainHit::TogglePopup, st.preferences.popup_enabled);
    ctx.sep(c2.left + 18.0 * sc, c2.top + 70.0 * sc, c2.right - 18.0 * sc);
    draw_toggle_row(ctx, c2.left, c2.right, c2.top + 84.0 * sc, "划词直出词卡", "选中单个词时直接展示结构化词卡释义（免再点击词卡）。", MainHit::ToggleAutoWordCard, st.preferences.auto_word_card_on_single_word);
    ctx.sep(c2.left + 18.0 * sc, c2.top + 138.0 * sc, c2.right - 18.0 * sc);
    draw_toggle_row(ctx, c2.left, c2.right, c2.top + 152.0 * sc, "剪贴板辅助取词（UIA 兜底）", "UIA 读字失败时对非终端应用静默复制并无损还原（跳过终端/密码框/全屏）。", MainHit::ToggleUiaClipboardFallback, st.preferences.uia_clipboard_fallback);
    ctx.sep(c2.left + 18.0 * sc, c2.top + 206.0 * sc, c2.right - 18.0 * sc);
    draw_toggle_row(ctx, c2.left, c2.right, c2.top + 220.0 * sc, "拖选区域识图浮标", "扫描 PDF 或图片拖选无文本时，浮现「识图翻译」徽标一键 OCR 翻译。", MainHit::ToggleDragOcrBadge, st.preferences.drag_ocr_badge_enabled);
    ctx.sep(c2.left + 18.0 * sc, c2.top + 274.0 * sc, c2.right - 18.0 * sc);
    draw_toggle_row(ctx, c2.left, c2.right, c2.top + 288.0 * sc, "开机自动启动", "登录 Windows 后在通知区域静默运行（极低占用）。", MainHit::ToggleStartup, st.startup_enabled);
    ctx.c.draw_text("关闭主窗口后，蓝羽翻译会继续在系统通知区域常驻运行。", D2D_RECT_F { left: cx + 2.0 * sc, top: c2.bottom + 14.0 * sc, right: cx + cw, bottom: c2.bottom + 36.0 * sc }, 11.5 * sc, 0, 0, pal.muted, false);
}

fn paint_settings_data(
    ctx: &mut UiPaintCtx<'_, '_>,
    cx: f32,
    cw: f32,
    sy: f32,
    card_rad: f32,
    st: &MainViewState,
) {
    let sc = ctx.sc;
    let pal = ctx.pal;

    let c1 = D2D_RECT_F { left: cx, top: 92.0 * sc + sy, right: cx + cw, bottom: 344.0 * sc + sy };
    ctx.c.draw_card(c1, card_rad, pal.card, pal.border, pal.dark);
    draw_toggle_row(ctx, c1.left, c1.right, c1.top + 16.0 * sc, "自动保存历史", "在本机 SQLite 保存原文与译文，可搜索、收藏和导出。", MainHit::ToggleHistory, st.preferences.history_enabled);
    ctx.sep(c1.left + 18.0 * sc, c1.top + 68.0 * sc, c1.right - 18.0 * sc);
    draw_toggle_row(ctx, c1.left, c1.right, c1.top + 80.0 * sc, "复用翻译缓存", "相同内容与配置再次翻译时，毫秒级直接返回已有译文。", MainHit::ToggleCache, st.preferences.cache_enabled);
    ctx.sep(c1.left + 18.0 * sc, c1.top + 132.0 * sc, c1.right - 18.0 * sc);
    let tm_desc = format!("按句复用历史译文并向大模型提供相似句参考 · 已记忆 {} 条句对", st.tm_entry_count);
    draw_toggle_row(ctx, c1.left, c1.right, c1.top + 144.0 * sc, "句级翻译记忆（TM）", &tm_desc, MainHit::ToggleTm, st.preferences.tm_enabled);
    ctx.sep(c1.left + 18.0 * sc, c1.top + 196.0 * sc, c1.right - 18.0 * sc);
    let vocab_btn_lbl: Cow<'static, str> = if st.vocab_due_count > 0 {
        Cow::Owned(format!("生词本 · {}", st.vocab_due_count))
    } else {
        Cow::Borrowed("生词本复习")
    };
    let hb = D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.bottom - 44.0 * sc, right: c1.left + 110.0 * sc, bottom: c1.bottom - 14.0 * sc };
    let vb = D2D_RECT_F { left: hb.right + 8.0 * sc, top: hb.top, right: hb.right + 104.0 * sc, bottom: hb.bottom };
    let cb = D2D_RECT_F { left: vb.right + 8.0 * sc, top: hb.top, right: vb.right + 92.0 * sc, bottom: hb.bottom };
    let tmb = D2D_RECT_F { left: cb.right + 8.0 * sc, top: hb.top, right: (cb.right + 92.0 * sc).min(c1.right - 18.0 * sc), bottom: hb.bottom };
    ctx.btn(hb, "历史与收藏", None, BtnStyle::Secondary, MainHit::OpenHistoryBtn, true);
    ctx.btn(vb, &vocab_btn_lbl, None, BtnStyle::SoftAccent, MainHit::OpenVocabBtn, true);
    ctx.btn(cb, "清空缓存", None, BtnStyle::Secondary, MainHit::ClearCacheBtn, true);
    ctx.btn(tmb, "清空记忆", None, BtnStyle::Secondary, MainHit::ClearTmBtn, st.tm_entry_count > 0);

    let ocr_extra = data_ocr_engine_extra_h_logical(cw / sc.max(0.5)) * sc;
    let c2 = D2D_RECT_F { left: cx, top: 358.0 * sc + sy, right: cx + cw, bottom: 608.0 * sc + ocr_extra + sy };
    ctx.c.draw_card(c2, card_rad, pal.card, pal.border, pal.dark);
    let y1 = c2.top + 16.0 * sc;
    ctx.c.draw_text("空闲释放本地模型", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y1, right: c2.right - 160.0 * sc, bottom: y1 + 22.0 * sc }, 12.5 * sc, 2, 0, pal.ink, false);
    ctx.c.draw_text("无操作达到时长后自动卸载释放显存与内存。", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y1 + 22.0 * sc, right: c2.right - 160.0 * sc, bottom: y1 + 40.0 * sc }, 11.0 * sc, 0, 0, pal.muted, false);
    let idle_lbl: Cow<'static, str> = if st.preferences.idle_minutes == 0 {
        Cow::Borrowed("始终保留 ▾")
    } else {
        Cow::Owned(format!("{} 分钟 ▾", st.preferences.idle_minutes))
    };
    let id_r = D2D_RECT_F { left: c2.right - 130.0 * sc, top: y1 + 6.0 * sc, right: c2.right - 18.0 * sc, bottom: y1 + 36.0 * sc };
    ctx.btn(id_r, &idle_lbl, None, BtnStyle::Secondary, MainHit::IdlePicker, true);

    ctx.sep(c2.left + 18.0 * sc, c2.top + 70.0 * sc, c2.right - 18.0 * sc);
    let yv = c2.top + 84.0 * sc;
    let mut vx = c2.right - 18.0 * sc - (56.0 + 76.0 + 68.0 + 12.0) * sc;
    ctx.c.draw_text("截屏视觉直译", D2D_RECT_F { left: c2.left + 18.0 * sc, top: yv, right: (vx - 10.0 * sc).max(c2.left + 18.0 * sc), bottom: yv + 30.0 * sc }, 12.5 * sc, 2, 0, pal.ink, false);
    for (hit, key, lbl, bw) in [
        (MainHit::VisionAuto, "auto", "自动", 56.0 * sc),
        (MainHit::VisionAlways, "always", "始终启用", 76.0 * sc),
        (MainHit::VisionOff, "off", "仅 OCR", 68.0 * sc),
    ] {
        let r = D2D_RECT_F { left: vx, top: yv, right: vx + bw, bottom: yv + 30.0 * sc };
        let style = if st.preferences.vision_mode == key { BtnStyle::SoftAccent } else { BtnStyle::Secondary };
        ctx.btn(r, lbl, None, style, hit, true);
        vx += bw + 6.0 * sc;
    }

    ctx.sep(c2.left + 18.0 * sc, c2.top + 130.0 * sc, c2.right - 18.0 * sc);
    let y2 = c2.top + 144.0 * sc;
    let ocr_layout = compute_data_ocr_engine_layout(c2.left, c2.right, y2, sc);
    ctx.c.draw_text("截屏 OCR 引擎", ocr_layout.label_rect, 12.5 * sc, 2, 0, pal.ink, false);
    for (hit, key, lbl, r) in ocr_layout.buttons {
        let style = if st.preferences.ocr_engine == key { BtnStyle::SoftAccent } else { BtnStyle::Secondary };
        ctx.btn(r, lbl, None, style, hit, true);
    }

    let sep3_y = y2 + ocr_layout.row_h;
    ctx.sep(c2.left + 18.0 * sc, sep3_y, c2.right - 18.0 * sc);
    let y3 = sep3_y + 14.0 * sc;
    let mut ox = c2.right - 252.0 * sc;
    ctx.c.draw_text("截屏 OCR 识别布局", D2D_RECT_F { left: c2.left + 18.0 * sc, top: y3, right: (ox - 10.0 * sc).max(c2.left + 18.0 * sc), bottom: y3 + 30.0 * sc }, 12.5 * sc, 2, 0, pal.ink, false);
    for (hit, key, lbl) in [
        (MainHit::OcrAuto, "auto", "自动分析"),
        (MainHit::OcrBlock, "block", "单块文字"),
        (MainHit::OcrSparse, "sparse", "零散文字"),
    ] {
        let r = D2D_RECT_F { left: ox, top: y3, right: ox + 74.0 * sc, bottom: y3 + 30.0 * sc };
        let style = if st.preferences.ocr_layout == key { BtnStyle::SoftAccent } else { BtnStyle::Secondary };
        ctx.btn(r, lbl, None, style, hit, true);
        ox += 80.0 * sc;
    }

    // Card 3: Neural Speech & Voice Phrasing
    let engine = st.preferences.speech_engine.as_str();
    let c3_h = data_speech_card_height_logical(engine) * sc;
    let c3 = D2D_RECT_F {
        left: cx,
        top: c2.bottom + 14.0 * sc,
        right: cx + cw,
        bottom: c2.bottom + 14.0 * sc + c3_h,
    };
    ctx.c.draw_card(c3, card_rad, pal.card, pal.border, pal.dark);

    // Row 1: TTS Engine Switcher
    let se_y = c3.top + 16.0 * sc;
    let eng_specs = [
        (MainHit::SpeechEngineEdge, "edge", "Edge 神经语音", 104.0 * sc),
        (MainHit::SpeechEngineCloud, "cloud", "自定义云端", 82.0 * sc),
        (MainHit::SpeechEngineLocal, "local", "系统本地", 72.0 * sc),
    ];
    let eng_total_w = eng_specs.iter().map(|s| s.3).sum::<f32>() + 12.0 * sc;
    let mut eng_x = c3.right - 18.0 * sc - eng_total_w;
    let eng_desc = match engine {
        "cloud" => "调用 OpenAI 兼容 /audio/speech 接口，可复用云端翻译密钥。",
        "local" => "离线使用 Windows OneCore / SAPI5 增强断句与自然停顿。",
        _ => "免费神经拟真语音 + 智能断句韵律，离线自动回退本地。",
    };
    ctx.c.draw_text(
        "朗读语音引擎",
        D2D_RECT_F {
            left: c3.left + 18.0 * sc,
            top: se_y,
            right: (eng_x - 10.0 * sc).max(c3.left + 18.0 * sc),
            bottom: se_y + 22.0 * sc,
        },
        12.5 * sc,
        2,
        0,
        pal.ink,
        false,
    );
    ctx.c.draw_text(
        eng_desc,
        D2D_RECT_F {
            left: c3.left + 18.0 * sc,
            top: se_y + 22.0 * sc,
            right: (eng_x - 10.0 * sc).max(c3.left + 18.0 * sc),
            bottom: se_y + 40.0 * sc,
        },
        11.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    for (hit, key, lbl, bw) in eng_specs {
        let r = D2D_RECT_F {
            left: eng_x,
            top: se_y + 5.0 * sc,
            right: eng_x + bw,
            bottom: se_y + 35.0 * sc,
        };
        let style = if engine == key { BtnStyle::SoftAccent } else { BtnStyle::Secondary };
        ctx.btn(r, lbl, None, style, hit, true);
        eng_x += bw + 6.0 * sc;
    }

    let se_sep1 = c3.top + 68.0 * sc;
    ctx.sep(c3.left + 18.0 * sc, se_sep1, c3.right - 18.0 * sc);

    // Row 2: Engine-specific voice / endpoint configuration
    let rate_sep_y = if engine == "edge" {
        let vy1 = se_sep1 + 14.0 * sc;
        let zh_lbl = format!(
            "{} ▾",
            voice_display_label(EDGE_ZH_VOICES, &st.preferences.speech_zh_voice)
        );
        let picker_w = 216.0 * sc;
        let zh_r = D2D_RECT_F {
            left: c3.right - 18.0 * sc - picker_w,
            top: vy1,
            right: c3.right - 18.0 * sc,
            bottom: vy1 + 30.0 * sc,
        };
        ctx.c.draw_text(
            "中文音色",
            D2D_RECT_F {
                left: c3.left + 18.0 * sc,
                top: vy1,
                right: (zh_r.left - 10.0 * sc).max(c3.left + 18.0 * sc),
                bottom: vy1 + 30.0 * sc,
            },
            12.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        ctx.btn(zh_r, &zh_lbl, None, BtnStyle::Secondary, MainHit::SpeechZhVoicePicker, true);

        let vy2 = vy1 + 42.0 * sc;
        let en_lbl = format!(
            "{} ▾",
            voice_display_label(EDGE_EN_VOICES, &st.preferences.speech_en_voice)
        );
        let en_r = D2D_RECT_F {
            left: c3.right - 18.0 * sc - picker_w,
            top: vy2,
            right: c3.right - 18.0 * sc,
            bottom: vy2 + 30.0 * sc,
        };
        ctx.c.draw_text(
            "英文 / 多语音色",
            D2D_RECT_F {
                left: c3.left + 18.0 * sc,
                top: vy2,
                right: (en_r.left - 10.0 * sc).max(c3.left + 18.0 * sc),
                bottom: vy2 + 30.0 * sc,
            },
            12.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        ctx.btn(en_r, &en_lbl, None, BtnStyle::Secondary, MainHit::SpeechEnVoicePicker, true);
        se_sep1 + 104.0 * sc
    } else if engine == "cloud" {
        let cy = se_sep1 + 12.0 * sc;
        let cfg_r = D2D_RECT_F {
            left: c3.right - 114.0 * sc,
            top: cy + 5.0 * sc,
            right: c3.right - 18.0 * sc,
            bottom: cy + 35.0 * sc,
        };
        let src_tag = if st.preferences.speech_cloud_base_url.trim().is_empty() {
            "复用云端翻译地址"
        } else {
            "独立 TTS 地址"
        };
        let summary = format!(
            "{} · 模型 {} · 音色 {}",
            src_tag, st.preferences.speech_cloud_model, st.preferences.speech_cloud_voice
        );
        ctx.c.draw_text(
            "云端 TTS 接口",
            D2D_RECT_F {
                left: c3.left + 18.0 * sc,
                top: cy,
                right: (cfg_r.left - 12.0 * sc).max(c3.left + 18.0 * sc),
                bottom: cy + 22.0 * sc,
            },
            12.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        ctx.c.draw_text(
            &summary,
            D2D_RECT_F {
                left: c3.left + 18.0 * sc,
                top: cy + 22.0 * sc,
                right: (cfg_r.left - 12.0 * sc).max(c3.left + 18.0 * sc),
                bottom: cy + 40.0 * sc,
            },
            11.0 * sc,
            0,
            0,
            pal.muted,
            false,
        );
        ctx.btn(cfg_r, "配置接口…", None, BtnStyle::Secondary, MainHit::EditSpeechCloudBtn, true);
        se_sep1 + 64.0 * sc
    } else {
        let ly = se_sep1 + 12.0 * sc;
        ctx.c.draw_text(
            "离线增强语音引擎",
            D2D_RECT_F {
                left: c3.left + 18.0 * sc,
                top: ly,
                right: c3.right - 18.0 * sc,
                bottom: ly + 22.0 * sc,
            },
            12.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        ctx.c.draw_text(
            "已自动优选 Windows OneCore（Yaoyao / Kangkang / Natural）与 SAPI5 增强断句。",
            D2D_RECT_F {
                left: c3.left + 18.0 * sc,
                top: ly + 22.0 * sc,
                right: c3.right - 18.0 * sc,
                bottom: ly + 40.0 * sc,
            },
            11.0 * sc,
            0,
            0,
            pal.muted,
            false,
        );
        se_sep1 + 56.0 * sc
    };

    // Row 3: Speech Rate + Test Preview Button
    ctx.sep(c3.left + 18.0 * sc, rate_sep_y, c3.right - 18.0 * sc);
    let y4 = rate_sep_y + 14.0 * sc;
    let test_w = 66.0 * sc;
    let test_r = D2D_RECT_F {
        left: c3.right - 18.0 * sc - test_w,
        top: y4,
        right: c3.right - 18.0 * sc,
        bottom: y4 + 30.0 * sc,
    };
    let rate_btn_w = 48.0 * sc;
    let rate_gap = 5.0 * sc;
    let rates_w = rate_btn_w * 4.0 + rate_gap * 3.0;
    let mut sx_rate = test_r.left - 8.0 * sc - rates_w;
    ctx.c.draw_text(
        "朗读语速",
        D2D_RECT_F {
            left: c3.left + 18.0 * sc,
            top: y4,
            right: (sx_rate - 8.0 * sc).max(c3.left + 18.0 * sc),
            bottom: y4 + 30.0 * sc,
        },
        12.5 * sc,
        2,
        0,
        pal.ink,
        false,
    );
    for (idx, &(code, full_lbl)) in SPEECH_RATES.iter().enumerate() {
        let short_lbl = full_lbl.split_whitespace().next().unwrap_or(code);
        let r = D2D_RECT_F {
            left: sx_rate,
            top: y4,
            right: sx_rate + rate_btn_w,
            bottom: y4 + 30.0 * sc,
        };
        let style = if st.preferences.speech_rate == code {
            BtnStyle::SoftAccent
        } else {
            BtnStyle::Secondary
        };
        ctx.btn(r, short_lbl, None, style, MainHit::SpeechRate(idx), true);
        sx_rate += rate_btn_w + rate_gap;
    }
    ctx.btn(test_r, "试听", Some(IconKind::Speaker), BtnStyle::SoftAccent, MainHit::TestSpeechBtn, true);
}

fn paint_settings_about(
    ctx: &mut UiPaintCtx<'_, '_>,
    cx: f32,
    cw: f32,
    sy: f32,
    card_rad: f32,
    st: &MainViewState,
) {
    let sc = ctx.sc;
    let pal = ctx.pal;

    let c1 = D2D_RECT_F { left: cx, top: 92.0 * sc + sy, right: cx + cw, bottom: 176.0 * sc + sy };
    ctx.c.draw_card(c1, card_rad, pal.card, pal.border, pal.dark);
    ctx.c.draw_brand_logo(D2D_RECT_F { left: c1.left + 18.0 * sc, top: c1.top + 21.0 * sc, right: c1.left + 60.0 * sc, bottom: c1.top + 63.0 * sc });
    let em_r = D2D_RECT_F { left: c1.right - 104.0 * sc, top: c1.top + 27.0 * sc, right: c1.right - 18.0 * sc, bottom: c1.top + 57.0 * sc };
    let upd_btn_w = if st.available_update.is_some() { 98.0 * sc } else { 86.0 * sc };
    let upd_r = D2D_RECT_F { left: em_r.left - 8.0 * sc - upd_btn_w, top: c1.top + 27.0 * sc, right: em_r.left - 8.0 * sc, bottom: c1.top + 57.0 * sc };
    ctx.c.draw_text(&format!("{PRODUCT_NAME}  v{APP_VERSION}"), D2D_RECT_F { left: c1.left + 74.0 * sc, top: c1.top + 18.0 * sc, right: upd_r.left - 12.0 * sc, bottom: c1.top + 42.0 * sc }, 15.0 * sc, 2, 0, pal.ink, false);
    let sub_line = match &st.available_update {
        Some(ver) => format!("发现新版本 v{ver} · 联系邮箱：{CONTACT_EMAIL}"),
        None => format!("联系邮箱：{CONTACT_EMAIL}"),
    };
    ctx.c.draw_text(&sub_line, D2D_RECT_F { left: c1.left + 74.0 * sc, top: c1.top + 44.0 * sc, right: upd_r.left - 12.0 * sc, bottom: c1.top + 64.0 * sc }, 11.5 * sc, 0, 0, if st.available_update.is_some() { pal.accent_text } else { pal.muted }, false);
    let (upd_lbl, upd_style): (Cow<'static, str>, BtnStyle) = if st.checking_update {
        (Cow::Borrowed("检查中…"), BtnStyle::SoftAccent)
    } else if let Some(ref ver) = st.available_update {
        (Cow::Owned(format!("升级 v{ver}")), BtnStyle::Primary)
    } else {
        (Cow::Borrowed("检查更新"), BtnStyle::SoftAccent)
    };
    ctx.btn(upd_r, &upd_lbl, None, upd_style, MainHit::CheckUpdateBtn, !st.checking_update);
    ctx.btn(em_r, "复制邮箱", None, BtnStyle::Secondary, MainHit::CopyEmailBtn, true);

    // Online Update Preferences Card
    let c_upd = D2D_RECT_F { left: cx, top: 190.0 * sc + sy, right: cx + cw, bottom: 326.0 * sc + sy };
    ctx.c.draw_card(c_upd, card_rad, pal.card, pal.border, pal.dark);
    draw_toggle_row(
        ctx,
        c_upd.left,
        c_upd.right,
        c_upd.top + 16.0 * sc,
        "启动时自动检查更新",
        "后台静默检测新版本（每日最多一次），支持应用内极速热更新。",
        MainHit::ToggleAutoUpdate,
        st.preferences.auto_check_updates,
    );
    ctx.sep(c_upd.left + 18.0 * sc, c_upd.top + 70.0 * sc, c_upd.right - 18.0 * sc);
    let ym = c_upd.top + 82.0 * sc;
    ctx.c.draw_text("更新下载源", D2D_RECT_F { left: c_upd.left + 18.0 * sc, top: ym, right: c_upd.right - 186.0 * sc, bottom: ym + 22.0 * sc }, 12.5 * sc, 2, 0, pal.ink, false);
    ctx.c.draw_text("GitHub 下载慢时可切换加速镜像或填写自定义 HTTPS 代理。", D2D_RECT_F { left: c_upd.left + 18.0 * sc, top: ym + 22.0 * sc, right: c_upd.right - 186.0 * sc, bottom: ym + 40.0 * sc }, 11.0 * sc, 0, 0, pal.muted, false);
    let mir_lbl = format!("{} ▾", short_mirror_label(&st.preferences.update_mirror));
    let mir_r = D2D_RECT_F { left: c_upd.right - 174.0 * sc, top: ym + 5.0 * sc, right: c_upd.right - 18.0 * sc, bottom: ym + 35.0 * sc };
    ctx.btn(mir_r, &mir_lbl, None, BtnStyle::Secondary, MainHit::MirrorPicker, true);

    let c2 = D2D_RECT_F { left: cx, top: 340.0 * sc + sy, right: cx + cw, bottom: 340.0 * sc + sy + (COMPONENTS.len() as f32) * 52.0 * sc + 16.0 * sc };
    ctx.c.draw_card(c2, card_rad, pal.card, pal.border, pal.dark);
    for (i, &(role, name, lic, _url)) in COMPONENTS.iter().enumerate() {
        let ry = c2.top + 8.0 * sc + (i as f32) * 52.0 * sc;
        if i > 0 {
            ctx.sep(c2.left + 18.0 * sc, ry, c2.right - 18.0 * sc);
        }
        ctx.c.draw_text(name, D2D_RECT_F { left: c2.left + 18.0 * sc, top: ry + 6.0 * sc, right: c2.right - 114.0 * sc, bottom: ry + 26.0 * sc }, 12.0 * sc, 2, 0, pal.ink, false);
        ctx.c.draw_text(&format!("{role} · {lic}"), D2D_RECT_F { left: c2.left + 18.0 * sc, top: ry + 26.0 * sc, right: c2.right - 114.0 * sc, bottom: ry + 44.0 * sc }, 11.0 * sc, 0, 0, pal.muted, false);
        let sr = D2D_RECT_F { left: c2.right - 98.0 * sc, top: ry + 12.0 * sc, right: c2.right - 18.0 * sc, bottom: ry + 40.0 * sc };
        ctx.btn(sr, "查看来源", None, BtnStyle::Secondary, MainHit::CompSource(i), true);
    }

    let fy = c2.bottom + 14.0 * sc;
    let l1 = D2D_RECT_F { left: cx, top: fy, right: cx + 96.0 * sc, bottom: fy + 30.0 * sc };
    let l2 = D2D_RECT_F { left: l1.right + 8.0 * sc, top: fy, right: l1.right + 104.0 * sc, bottom: fy + 30.0 * sc };
    ctx.btn(l1, "组件许可", None, BtnStyle::Secondary, MainHit::OpenLicensesBtn, true);
    ctx.btn(l2, "OCR 许可", None, BtnStyle::Secondary, MainHit::OpenOcrLicensesBtn, true);
}

#[allow(clippy::too_many_arguments)]
fn draw_toggle_row(
    ctx: &mut UiPaintCtx<'_, '_>,
    left: f32,
    right: f32,
    top: f32,
    title: &str,
    desc: &str,
    hit_id: MainHit,
    on: bool,
) {
    let sc = ctx.sc;
    let pal = ctx.pal;
    ctx.c.draw_text(
        title,
        D2D_RECT_F { left: left + 18.0 * sc, top, right: right - 76.0 * sc, bottom: top + 22.0 * sc },
        12.5 * sc,
        2,
        0,
        pal.ink,
        false,
    );
    ctx.c.draw_text(
        desc,
        D2D_RECT_F { left: left + 18.0 * sc, top: top + 22.0 * sc, right: right - 76.0 * sc, bottom: top + 40.0 * sc },
        11.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    let tr = D2D_RECT_F {
        left: right - 58.0 * sc,
        top: top + 10.0 * sc,
        right: right - 18.0 * sc,
        bottom: top + 30.0 * sc,
    };
    ctx.c.draw_toggle_progress(tr, ctx.tt(hit_id, on), &pal);
    ctx.hits.push(HitBox { id: hit_id, rect: tr, enabled: true });
}

#[allow(clippy::too_many_arguments)]
fn draw_selector_row(
    ctx: &mut UiPaintCtx<'_, '_>,
    left: f32,
    right: f32,
    top: f32,
    title: &str,
    desc: &str,
    pill_label: &str,
    pill_w: f32,
    hit_id: MainHit,
) {
    let sc = ctx.sc;
    let pal = ctx.pal;
    let pr = D2D_RECT_F {
        left: right - 18.0 * sc - pill_w,
        top: top + 5.0 * sc,
        right: right - 18.0 * sc,
        bottom: top + 35.0 * sc,
    };
    let text_right = (pr.left - 12.0 * sc).max(left + 18.0 * sc);
    ctx.c.draw_text(
        title,
        D2D_RECT_F { left: left + 18.0 * sc, top, right: text_right, bottom: top + 22.0 * sc },
        12.5 * sc,
        2,
        0,
        pal.ink,
        false,
    );
    ctx.c.draw_text(
        desc,
        D2D_RECT_F { left: left + 18.0 * sc, top: top + 22.0 * sc, right: text_right, bottom: top + 40.0 * sc },
        11.0 * sc,
        0,
        0,
        pal.muted,
        false,
    );
    ctx.btn(pr, pill_label, None, BtnStyle::Secondary, hit_id, true);
}
