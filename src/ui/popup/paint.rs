//! SelectionPopup Direct2D rendering (badge, card chrome, Word Card banner,
//! drill-down chips, contextual footer, overlay scrollbars) and floating tooltip HWND.

use super::footer::{
    collect_footer_chips, collect_forked_footer_chips, collect_word_card_footer_chips,
    layout_footer_chips, popup_footer_height_logical, resolve_popup_footer_mode, PopupFooterMode,
};
use super::wndproc::popup_tooltip_wnd_proc;
use super::{d2d_rect, PopupHit, PopupInner, PopupMode};
use crate::core::word_card::{DrillChipKind, WordCardData};
use crate::platform::theme::{decorate_window, monitor_at, set_window_border_color};
use crate::ui::d2d::{
    compute_tooltip_rect, pos_badge_colors, BtnStyle, Canvas, D2dSurface, HitBox, IconKind,
};
use crate::ui::lang_menu::short_lang_pill;
use crate::ui::palette::Palette;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;
use windows::core::w;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{ClientToScreen, GetClipBox, InvalidateRect, UpdateWindow, HDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetClientRect, GetWindowRect, IsWindow, LoadCursorW, RegisterClassExW,
    SetWindowPos, ShowWindow, HWND_TOPMOST, IDC_ARROW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE,
    WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

#[inline]
fn push_hit(hits: &mut Vec<HitBox<PopupHit>>, id: PopupHit, rect: D2D_RECT_F, enabled: bool) {
    hits.push(HitBox { id, rect, enabled });
}

pub(super) struct PopupTooltipState {
    pub(super) hwnd: HWND,
    pub(super) surface: D2dSurface,
    pub(super) text: String,
    pub(super) palette: Palette,
    pub(super) dpi: u32,
    pub(super) visible: bool,
}

impl PopupTooltipState {
    pub(super) fn paint(&mut self, hdc: HDC) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left) as f32;
        let h = (rc.bottom - rc.top) as f32;
        if w <= 0.0 || h <= 0.0 || self.text.is_empty() {
            return;
        }
        let Self { surface, text, palette, dpi, .. } = self;
        let sc = (*dpi as f32 / 96.0).max(0.5);
        let pal = *palette;
        let mut clip_rc = RECT::default();
        let dirty_opt = unsafe {
            let clip_type = GetClipBox(hdc, &mut clip_rc);
            if clip_type.0 > 1 && clip_rc.right > clip_rc.left && clip_rc.bottom > clip_rc.top {
                Some(clip_rc)
            } else {
                None
            }
        };

        surface.paint_hdc_clipped(hdc, dirty_opt, |c: &mut Canvas<'_>| {
            c.clear(pal.card);
            let inner = d2d_rect(0.5, 0.5, (w - 0.5).max(1.0), (h - 0.5).max(1.0));
            c.stroke_round_rect(
                inner,
                5.0 * sc,
                if pal.dark { 0xFFFFFF } else { 0x000000 },
                if pal.dark { 0.14 } else { 0.10 },
                1.0,
            );
            c.draw_text(text, d2d_rect(0.0, 0.0, w, h), 11.0 * sc, 0, 1, pal.ink, false);
        });
    }
}

thread_local! {
    pub(super) static POPUP_TOOLTIPS: RefCell<HashMap<isize, PopupTooltipState>> =
        RefCell::new(HashMap::new());
}

static POPUP_TOOLTIP_CLASS: OnceLock<()> = OnceLock::new();

pub(super) fn create_popup_tooltip_window(owner: HWND, palette: Palette, dpi: u32) -> HWND {
    POPUP_TOOLTIP_CLASS.get_or_init(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(popup_tooltip_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("BluefeatherPopupTooltip"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    });

    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            w!("BluefeatherPopupTooltip"),
            w!(""),
            WS_POPUP,
            0, 0, 1, 1,
            owner,
            None,
            hinst,
            None,
        )
        .unwrap_or_default()
    };
    if !hwnd.0.is_null() {
        POPUP_TOOLTIPS.with(|c| {
            if let Ok(mut map) = c.try_borrow_mut() {
                map.insert(
                    hwnd.0 as isize,
                    PopupTooltipState {
                        hwnd,
                        surface: D2dSurface::new(hwnd),
                        text: String::new(),
                        palette,
                        dpi,
                        visible: false,
                    },
                );
            }
        });
    }
    hwnd
}

pub(super) fn popup_hit_tooltip(
    hit: PopupHit,
    pinned: bool,
    show_original: bool,
    copied: bool,
    preview_active: bool,
    is_ocr_badge: bool,
) -> Option<&'static str> {
    match hit {
        PopupHit::Pin => Some(if pinned { "取消置顶" } else { "置顶浮窗" }),
        PopupHit::Original => Some(if show_original { "隐藏原文" } else { "查看原文" }),
        PopupHit::Copy => Some(if copied { "已复制" } else { "复制译文" }),
        PopupHit::Close => Some("关闭 (Esc)"),
        PopupHit::MoreMenu => Some("更多操作"),
        PopupHit::TargetLang => Some("切换目标语言"),
        PopupHit::WordCardBack => Some("返回上一个词"),
        PopupHit::WordSpeakHead => Some("仅朗读词条发音"),
        PopupHit::WordSpeakExample => Some("朗读例句"),
        PopupHit::SpeakSource => Some("朗读原文"),
        PopupHit::BackToTranslation => Some("切回简明译文"),
        PopupHit::WordCardDeep => Some("展开词根记忆与近义辨析"),
        PopupHit::WordCardRefresh => Some("忽略缓存重新生成"),
        PopupHit::DrillChip(_) => Some("点击下钻查词"),
        PopupHit::Preview => Some(if preview_active {
            "切回 Markdown / LaTeX 源码"
        } else {
            "在当前窗口渲染公式与 Markdown"
        }),
        PopupHit::Badge => Some(if is_ocr_badge {
            "识图翻译拖选区域"
        } else {
            "点击翻译选中文本"
        }),
        _ => None,
    }
}

pub(super) fn compute_popup_tooltip_screen_rect(
    anchor_client: D2D_RECT_F,
    popup_origin_screen: POINT,
    work_rect: RECT,
    text: &str,
    dpi: u32,
) -> RECT {
    let sc = (dpi as f32 / 96.0).max(0.5);
    let ox = popup_origin_screen.x as f32;
    let oy = popup_origin_screen.y as f32;
    let anchor_screen = d2d_rect(
        ox + anchor_client.left,
        oy + anchor_client.top,
        ox + anchor_client.right,
        oy + anchor_client.bottom,
    );
    let work_bounds = d2d_rect(
        work_rect.left as f32,
        work_rect.top as f32,
        work_rect.right as f32,
        work_rect.bottom as f32,
    );
    let r = compute_tooltip_rect(anchor_screen, work_bounds, text, sc);
    let left = r.left.round() as i32;
    let top = r.top.round() as i32;
    let w = (r.right - r.left).round().max(24.0) as i32;
    let h = (r.bottom - r.top).round().max(18.0) as i32;
    RECT { left, top, right: left + w, bottom: top + h }
}

pub(super) fn show_tooltip_for_hover_rc(inst: &Rc<RefCell<PopupInner>>) {
    let tip_plan = {
        let Ok(mut p) = inst.try_borrow_mut() else {
            return;
        };
        if !matches!(p.mode, PopupMode::Card | PopupMode::Badge)
            || p.drag_kind.is_some()
            || p.menu_open
        {
            p.hide_tooltip();
            return;
        }
        let Some(hov) = p.hover else {
            p.hide_tooltip();
            return;
        };
        let Some(tip_text) = popup_hit_tooltip(
            hov,
            p.pinned,
            p.show_original,
            p.copy_feedback,
            p.preview.is_active(),
            p.ocr_badge_rect.is_some(),
        ) else {
            p.hide_tooltip();
            return;
        };
        let Some(hb) = p.hits.iter().find(|hb| hb.id == hov && hb.enabled).copied() else {
            p.hide_tooltip();
            return;
        };
        let tip_hwnd = p.tooltip_hwnd;
        if tip_hwnd.0.is_null() || !unsafe { IsWindow(tip_hwnd).as_bool() } {
            return;
        }
        let mut origin = POINT { x: 0, y: 0 };
        unsafe {
            let _ = ClientToScreen(p.hwnd, &mut origin);
        }
        let anchor_cx = origin.x + ((hb.rect.left + hb.rect.right) * 0.5).round() as i32;
        let anchor_cy = origin.y + ((hb.rect.top + hb.rect.bottom) * 0.5).round() as i32;
        let mon = monitor_at(anchor_cx, anchor_cy);
        let screen_r = compute_popup_tooltip_screen_rect(hb.rect, origin, mon.work, tip_text, p.dpi);
        p.tooltip_ready = true;
        (tip_hwnd, screen_r, tip_text.to_string(), p.dpi, p.palette)
    };

    let (tip_hwnd, screen_r, tip_text, dpi, palette) = tip_plan;
    let w = (screen_r.right - screen_r.left).max(1);
    let h = (screen_r.bottom - screen_r.top).max(1);
    let tip_key = tip_hwnd.0 as isize;
    POPUP_TOOLTIPS.with(|c| {
        if let Ok(mut map) = c.try_borrow_mut() {
            if let Some(t) = map.get_mut(&tip_key) {
                if t.dpi != dpi {
                    t.surface.discard();
                }
                t.dpi = dpi;
                t.palette = palette;
                t.text = tip_text;
                t.visible = true;
            }
        }
    });
    decorate_window(tip_hwnd, palette.dark, None, None, true, false);
    set_window_border_color(tip_hwnd, Some(palette.border));
    unsafe {
        let _ = SetWindowPos(
            tip_hwnd,
            HWND_TOPMOST,
            screen_r.left,
            screen_r.top,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    POPUP_TOOLTIPS.with(|c| {
        if let Ok(mut map) = c.try_borrow_mut() {
            if let Some(t) = map.get_mut(&tip_key) {
                t.surface.resize(w as u32, h as u32);
            }
        }
    });
    unsafe {
        let _ = InvalidateRect(tip_hwnd, None, false);
        let _ = UpdateWindow(tip_hwnd);
    }
}

impl PopupInner {
    pub(super) fn hide_tooltip(&mut self) {
        self.stop_tooltip_timer();
        self.tooltip_ready = false;
        let tip_hwnd = self.tooltip_hwnd;
        if !tip_hwnd.0.is_null() {
            let tip_key = tip_hwnd.0 as isize;
            let was_visible = POPUP_TOOLTIPS.with(|c| {
                c.try_borrow_mut()
                    .ok()
                    .and_then(|mut map| {
                        map.get_mut(&tip_key).map(|t| {
                            let v = t.visible;
                            t.visible = false;
                            v
                        })
                    })
                    .unwrap_or(false)
            });
            if was_visible {
                unsafe {
                    if IsWindow(tip_hwnd).as_bool() {
                        let _ = ShowWindow(tip_hwnd, SW_HIDE);
                    }
                }
            }
        }
    }

    pub(super) fn paint(&mut self, hdc: HDC) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left) as f32;
        let h = (rc.bottom - rc.top) as f32;
        let preview_active = self.preview.is_active();
        let preview_showing = self.preview_should_display();
        let banner_h = self.word_banner_height_px() as f32;
        let drill_h = self.drill_strip_height_px() as f32;
        let res_scroll =
            if preview_showing || (self.bounds_gliding && self.auto_fit_without_scroll()) {
                None
            } else {
                self.result_box.scroll_state()
            };
        let has_sel = !self.selection.text.is_empty();
        let orig_scroll = if self.show_original && has_sel {
            self.orig_box.scroll_state()
        } else {
            None
        };
        let mut wp_win = RECT::default();
        let mut rb_win = RECT::default();
        let mut ob_win = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut wp_win);
            let _ = GetWindowRect(self.result_box.hwnd, &mut rb_win);
            if self.show_original && has_sel {
                let _ = GetWindowRect(self.orig_box.hwnd, &mut ob_win);
            }
        }

        // Split-borrow fields so 60 FPS painting borrows strings/word-card data directly
        // and reuses `self.hits` / `self.overflow_chips` buffers with zero heap churn.
        let PopupInner {
            surface, palette, dpi, mode, ocr_badge_rect, pinned, is_forked, show_original, result, heading,
            status, status_error, running, anim_start, latency_badge, target_code, copy_feedback,
            source_copied_feedback, is_screenshot, is_word_card, word_card_can_back,
            word_card_deep_loading, word_card_data, word_card_drill_chips, has_segments,
            is_favourite, speaking, speaking_source, has_rich_preview, is_word_selection, res_scroll_track,
            orig_scroll_track, overflow_chips, hits, hover, pressed, ..
        } = self;

        let (pal, dpi, mode, hover, pressed) = (*palette, *dpi, *mode, *hover, *pressed);
        let is_ocr_badge = ocr_badge_rect.is_some();
        let sc = dpi as f32 / 96.0;
        let elapsed_s = anim_start.elapsed().as_secs_f32();
        let has_result = !result.text.is_empty();
        let target_pill = short_lang_pill(target_code);

        *res_scroll_track = None;
        *orig_scroll_track = None;
        overflow_chips.clear();
        hits.clear();

        let mut clip_rc = RECT::default();
        let dirty_opt = unsafe {
            let clip_type = GetClipBox(hdc, &mut clip_rc);
            if clip_type.0 > 1 && clip_rc.right > clip_rc.left && clip_rc.bottom > clip_rc.top {
                Some(clip_rc)
            } else {
                None
            }
        };

        surface.paint_hdc_clipped(hdc, dirty_opt, |c: &mut Canvas<'_>| {
            if mode == PopupMode::Badge {
                let full = d2d_rect(0.0, 0.0, w, h);
                if is_ocr_badge {
                    let bg = if pressed == Some(PopupHit::Badge) {
                        0x0B5E58
                    } else if hover == Some(PopupHit::Badge) {
                        0x0D9488
                    } else {
                        0x0F766E
                    };
                    c.fill_rect(full, bg, 1.0);
                    let inset = (w.min(h) * 0.22).max(4.0);
                    let icon_rect = d2d_rect(inset, inset, (w - inset).max(inset + 1.0), (h - inset).max(inset + 1.0));
                    c.draw_icon(IconKind::Screenshot, icon_rect, 0xFFFFFF);
                } else {
                    let bg = if pressed == Some(PopupHit::Badge) {
                        0x1A47B0
                    } else if hover == Some(PopupHit::Badge) {
                        0x2563EB
                    } else {
                        0x2157CF
                    };
                    c.draw_brand_badge_full(full, bg);
                }
                push_hit(hits, PopupHit::Badge, full, true);
                return;
            }
            if mode != PopupMode::Card {
                return;
            }

            c.clear(pal.card);
            let head_h = 42.0 * sc;
            let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
            let hairline_alpha = if pal.dark { 0.065 } else { 0.06 };
            // Clean neutral Apple header bar
            c.fill_rect(d2d_rect(0.0, 0.0, w, head_h), pal.header, 1.0);
            c.draw_line(0.0, head_h, w, head_h, hairline_rgb, hairline_alpha, 1.0);

            // Animated cobalt progress sweep during OCR/loading/streaming
            if *running {
                let sweep = (1.0 - (elapsed_s * std::f32::consts::TAU / 1.4).cos()) * 0.5;
                let seg_w = w * 0.34;
                let sx = (w - seg_w) * sweep;
                c.fill_rect(d2d_rect(sx, head_h - 2.0 * sc, sx + seg_w, head_h), pal.accent, 1.0);
            }

            // Top-left brand badge & title
            let logo_sz = 18.0 * sc;
            let logo_r = d2d_rect(14.0 * sc, (head_h - logo_sz) * 0.5, 14.0 * sc + logo_sz, (head_h + logo_sz) * 0.5);
            c.draw_brand_logo(logo_r);

            // Header action buttons (right to left)
            let btn_h = 26.0 * sc;
            let btn_y = (head_h - btn_h) * 0.5;
            let mut rx = w - 10.0 * sc;

            let close_r = d2d_rect(rx - btn_h, btn_y, rx, btn_y + btn_h);
            c.draw_pill_button(
                close_r, "", Some(IconKind::Close), BtnStyle::Borderless,
                hover == Some(PopupHit::Close), pressed == Some(PopupHit::Close), false, dpi, &pal,
            );
            push_hit(hits, PopupHit::Close, close_r, true);
            rx = close_r.left - 4.0 * sc;

            let copy_w = if *copy_feedback { 52.0 * sc } else { btn_h };
            let copy_r = d2d_rect(rx - copy_w, btn_y, rx, btn_y + btn_h);
            c.draw_pill_button(
                copy_r,
                if *copy_feedback { "已复制" } else { "" },
                if *copy_feedback { None } else { Some(IconKind::Copy) },
                if *copy_feedback { BtnStyle::SoftAccent } else { BtnStyle::Borderless },
                hover == Some(PopupHit::Copy), pressed == Some(PopupHit::Copy), !has_result, dpi, &pal,
            );
            push_hit(hits, PopupHit::Copy, copy_r, has_result);
            rx = copy_r.left - 4.0 * sc;

            let orig_r = d2d_rect(rx - 42.0 * sc, btn_y, rx, btn_y + btn_h);
            c.draw_pill_button(
                orig_r, "原文", None,
                if *show_original { BtnStyle::SoftAccent } else { BtnStyle::Borderless },
                hover == Some(PopupHit::Original), pressed == Some(PopupHit::Original), !has_sel, dpi, &pal,
            );
            push_hit(hits, PopupHit::Original, orig_r, has_sel);
            rx = orig_r.left - 4.0 * sc;

            let pin_w = if *pinned { 64.0 * sc } else { 56.0 * sc };
            let pin_r = d2d_rect(rx - pin_w, btn_y, rx, btn_y + btn_h);
            c.draw_pill_button(
                pin_r,
                if *pinned { "已固定" } else { "固定" },
                Some(IconKind::Pin),
                if *pinned { BtnStyle::Primary } else { BtnStyle::Borderless },
                hover == Some(PopupHit::Pin), pressed == Some(PopupHit::Pin), false, dpi, &pal,
            );
            push_hit(hits, PopupHit::Pin, pin_r, true);
            rx = pin_r.left - 4.0 * sc;

            // In-place target language switcher pill (`自动 ▾` / `简中 ▾` / `英语 ▾`) on active popup
            let header_controls_left = if !*is_forked {
                let lang_label = format!("{target_pill} ▾");
                let lang_w = ((target_pill.chars().count() as f32) * 11.5 + 24.0).clamp(52.0, 76.0) * sc;
                let lang_r = d2d_rect(rx - lang_w, btn_y, rx, btn_y + btn_h);
                c.draw_pill_button(
                    lang_r, &lang_label, None, BtnStyle::Secondary,
                    hover == Some(PopupHit::TargetLang), pressed == Some(PopupHit::TargetLang), false, dpi, &pal,
                );
                push_hit(hits, PopupHit::TargetLang, lang_r, true);
                lang_r.left
            } else {
                pin_r.left
            };

            // Heading text + optional Word Card back button + draggable header region
            let mut title_left = logo_r.right + 7.0 * sc;
            if !*is_forked && *is_word_card && *word_card_can_back {
                let back_r = d2d_rect(logo_r.right + 5.0 * sc, btn_y, logo_r.right + 5.0 * sc + btn_h, btn_y + btn_h);
                c.draw_pill_button(
                    back_r, "", Some(IconKind::Back), BtnStyle::Borderless,
                    hover == Some(PopupHit::WordCardBack), pressed == Some(PopupHit::WordCardBack), false, dpi, &pal,
                );
                push_hit(hits, PopupHit::WordCardBack, back_r, true);
                title_left = back_r.right + 4.0 * sc;
            }
            let title_right = (header_controls_left - 6.0 * sc).max(title_left);
            if title_right - title_left >= 8.0 * sc {
                c.draw_text(heading, d2d_rect(title_left, 0.0, title_right, head_h), 12.5 * sc, 2, 0, pal.ink, false);
            }
            push_hit(hits, PopupHit::DragHeader, d2d_rect(0.0, 0.0, header_controls_left.max(title_left), head_h), true);

            // Structured Direct2D Word Card Banner (headword + lemma + IPA + word TTS + POS pills)
            if banner_h > 0.0 {
                if let Some(wd) = word_card_data.as_ref() {
                    let b_top = head_h;
                    let b_bot = head_h + banner_h;
                    c.fill_rect(d2d_rect(0.0, b_top, w, b_bot), pal.card_result, 1.0);
                    c.draw_line(0.0, b_bot, w, b_bot, hairline_rgb, hairline_alpha, 1.0);

                    let (r1_top, r1_bot) = (b_top + 9.0 * sc, b_top + 33.0 * sc);
                    let mut right_edge = w - 14.0 * sc;
                    let speak_hw_r = d2d_rect(right_edge - 62.0 * sc, r1_top + 1.0 * sc, right_edge, r1_bot - 1.0 * sc);
                    c.draw_pill_button(
                        speak_hw_r, "读词", Some(IconKind::Speaker), BtnStyle::SoftAccent,
                        hover == Some(PopupHit::WordSpeakHead), pressed == Some(PopupHit::WordSpeakHead), false, dpi, &pal,
                    );
                    push_hit(hits, PopupHit::WordSpeakHead, speak_hw_r, true);
                    right_edge = speak_hw_r.left - 6.0 * sc;

                    if !wd.level.is_empty() {
                        let lv_w = ((wd.level.chars().count() as f32) * 10.0 + 16.0).clamp(42.0, 108.0) * sc;
                        if right_edge - lv_w > 160.0 * sc {
                            let lv_r = d2d_rect(right_edge - lv_w, r1_top + 2.0 * sc, right_edge, r1_bot - 2.0 * sc);
                            c.draw_tag_pill(lv_r, &wd.level, pal.subtle, Some(pal.border), pal.muted, 10.0 * sc, false, 6.0 * sc);
                            right_edge = lv_r.left - 6.0 * sc;
                        }
                    }

                    let hw_display: Cow<'_, str> = if !wd.lemma.is_empty() {
                        Cow::Owned(format!("{}  → {}", wd.headword, wd.lemma))
                    } else {
                        Cow::Borrowed(&wd.headword)
                    };
                    c.draw_text(&hw_display, d2d_rect(18.0 * sc, r1_top, right_edge.max(110.0 * sc), r1_bot), 16.0 * sc, 2, 0, pal.ink, false);

                    let (r2_top, r2_bot) = (b_top + 37.0 * sc, b_top + 57.0 * sc);
                    let mut r2_right = w - 14.0 * sc;
                    if !wd.examples.is_empty() {
                        let ex_r = d2d_rect(r2_right - 78.0 * sc, r2_top, r2_right, r2_bot);
                        c.draw_pill_button(
                            ex_r, "读例句", Some(IconKind::Speaker), BtnStyle::Borderless,
                            hover == Some(PopupHit::WordSpeakExample), pressed == Some(PopupHit::WordSpeakExample), false, dpi, &pal,
                        );
                        push_hit(hits, PopupHit::WordSpeakExample, ex_r, true);
                        r2_right = ex_r.left - 6.0 * sc;
                    }

                    let mut mx = 18.0 * sc;
                    if !wd.phonetic.is_empty() {
                        let ph_w = ((wd.phonetic.chars().count() as f32) * 6.5 + 10.0).clamp(44.0, 175.0) * sc;
                        let ph_r = d2d_rect(mx, r2_top, (mx + ph_w).min(r2_right), r2_bot);
                        c.draw_text(&wd.phonetic, ph_r, 11.5 * sc, 1, 0, pal.accent_text, false);
                        mx = ph_r.right + 6.0 * sc;
                    }

                    for pos in wd.unique_pos_tags() {
                        let pw = ((pos.chars().count() as f32) * 7.2 + 14.0).clamp(28.0, 62.0) * sc;
                        if mx + pw > r2_right {
                            break;
                        }
                        let (bg, br, fg) = pos_badge_colors(&pos, pal.dark);
                        let pr = d2d_rect(mx, r2_top + 1.0 * sc, mx + pw, r2_bot - 1.0 * sc);
                        c.draw_tag_pill(pr, &pos, bg, Some(br), fg, 10.5 * sc, true, 5.0 * sc);
                        mx = pr.right + 5.0 * sc;
                    }
                }
            }

            // Original collapsed card frame (reusing pre-fetched `ob_win` & `wp_win`)
            let footer_mode = resolve_popup_footer_mode(*running, has_result, !status.is_empty());
            let foot_h = (popup_footer_height_logical(*running, has_result, !status.is_empty()) as f32) * sc;
            if *show_original && has_sel {
                let box_r = d2d_rect(
                    16.0 * sc,
                    (ob_win.top - wp_win.top) as f32 - 22.0 * sc,
                    w - 16.0 * sc,
                    (ob_win.bottom - wp_win.top) as f32 + 6.0 * sc,
                );
                c.fill_round_rect(box_r, 10.0 * sc, pal.subtle, 1.0);
                c.stroke_round_rect(box_r, 10.0 * sc, pal.border, 1.0, 1.0);
                let orig_spk_w = if *speaking_source { 50.0 * sc } else { 62.0 * sc };
                let orig_spk_r = d2d_rect(
                    box_r.right - 6.0 * sc - orig_spk_w,
                    box_r.top + 2.0 * sc,
                    box_r.right - 6.0 * sc,
                    box_r.top + 20.0 * sc,
                );
                c.draw_text(
                    "原文",
                    d2d_rect(box_r.left + 10.0 * sc, box_r.top + 4.0 * sc, (orig_spk_r.left - 6.0 * sc).max(box_r.left + 10.0 * sc), box_r.top + 20.0 * sc),
                    10.5 * sc, 1, 0, pal.muted, false,
                );
                c.draw_pill_button(
                    orig_spk_r,
                    if *speaking_source { "停止" } else { "读原文" },
                    Some(IconKind::Speaker),
                    if *speaking_source { BtnStyle::SoftAccent } else { BtnStyle::Borderless },
                    hover == Some(PopupHit::SpeakSource),
                    pressed == Some(PopupHit::SpeakSource),
                    false,
                    dpi,
                    &pal,
                );
                push_hit(hits, PopupHit::SpeakSource, orig_spk_r, true);
            }

            // Footer area & optional Word Card interactive drill-down chip strip
            let fy = h - foot_h;
            if drill_h > 0.0 && !word_card_drill_chips.is_empty() {
                let d_top = fy - drill_h;
                c.draw_line(16.0 * sc, d_top, w - 16.0 * sc, d_top, hairline_rgb, hairline_alpha, 1.0);
                let ch = 24.0 * sc;
                let cy = d_top + (drill_h - ch) * 0.5;
                let mut dx = 16.0 * sc;
                let max_dx = w - 16.0 * sc;
                for (idx, chip) in word_card_drill_chips.iter().enumerate().take(8) {
                    let hit_id = PopupHit::DrillChip(idx as u8);
                    let display: Cow<'_, str> = if chip.kind == DrillChipKind::Lemma {
                        Cow::Owned(format!("原型 {}", chip.label))
                    } else {
                        Cow::Borrowed(&chip.label)
                    };
                    let est_units: f32 = display.chars().map(|ch| if ch.is_ascii() { 6.6 } else { 11.0 }).sum();
                    let cw = (est_units + 16.0) * sc;
                    if dx + cw > max_dx {
                        break;
                    }
                    let cr = d2d_rect(dx, cy, dx + cw, cy + ch);
                    let (bg, br, fg) = if pressed == Some(hit_id) {
                        (pal.pressed, pal.accent, pal.ink)
                    } else if hover == Some(hit_id) {
                        (pal.accent_soft, pal.accent, pal.accent_text)
                    } else if chip.kind == DrillChipKind::Lemma {
                        (pal.accent_soft, pal.border_accent, pal.accent_text)
                    } else {
                        (pal.subtle, pal.border, pal.muted)
                    };
                    c.draw_tag_pill(cr, &display, bg, Some(br), fg, 10.5 * sc, false, 6.0 * sc);
                    push_hit(hits, hit_id, cr, true);
                    dx = cr.right + 6.0 * sc;
                }
            }

            match footer_mode {
                PopupFooterMode::Running => {
                    c.draw_line(0.0, fy, w, fy, hairline_rgb, hairline_alpha, 1.0);
                    let (cw, ch) = (64.0 * sc, 24.0 * sc);
                    let cr = d2d_rect(w - 18.0 * sc - cw, fy + (foot_h - ch) * 0.5, w - 18.0 * sc, fy + (foot_h + ch) * 0.5);
                    c.draw_pill_button(
                        cr, "取消", None, BtnStyle::Secondary,
                        hover == Some(PopupHit::Cancel), pressed == Some(PopupHit::Cancel), false, dpi, &pal,
                    );
                    push_hit(hits, PopupHit::Cancel, cr, true);
                    c.draw_text(
                        status,
                        d2d_rect(16.0 * sc, fy, (cr.left - 8.0 * sc).max(16.0 * sc), h),
                        11.5 * sc, 0, 0, if *status_error { pal.error } else { pal.muted }, false,
                    );
                }
                PopupFooterMode::ResultActions => {
                    c.draw_line(0.0, fy, w, fy, hairline_rgb, hairline_alpha, 1.0);
                    let chip_h = 26.0 * sc;
                    let cy = fy + (foot_h - chip_h) * 0.5;
                    let eligible = if *is_forked {
                        collect_forked_footer_chips(*is_screenshot, has_sel, *source_copied_feedback, *has_rich_preview, preview_active)
                    } else if *is_word_card {
                        let has_deep = word_card_data.as_ref().is_some_and(WordCardData::has_deep_analysis);
                        collect_word_card_footer_chips(has_deep, *word_card_deep_loading, *is_favourite, *speaking, has_sel)
                    } else {
                        collect_footer_chips(
                            *is_screenshot, has_sel, *is_word_selection, *has_segments,
                            *source_copied_feedback, *is_favourite, *speaking, *speaking_source, *has_rich_preview, preview_active,
                        )
                    };
                    let right_text = if !status.is_empty() {
                        Some((status.as_str(), if *status_error { pal.error } else { pal.muted }))
                    } else if !latency_badge.is_empty() {
                        Some((latency_badge.as_str(), pal.muted))
                    } else {
                        None
                    };
                    let max_right = if !status.is_empty() {
                        let reserve = ((status.chars().count() as f32) * 10.5 + 24.0).clamp(64.0, 128.0) * sc;
                        (w - reserve).max(14.0 * sc + 32.0 * sc)
                    } else if !latency_badge.is_empty() {
                        w - 58.0 * sc
                    } else {
                        w - 24.0 * sc
                    };
                    let chip_layout = layout_footer_chips(&eligible, 14.0 * sc, cy, chip_h, max_right, sc);

                    for placed in &chip_layout.visible {
                        let spec = placed.spec;
                        c.draw_pill_button(
                            placed.rect, spec.label, Some(spec.icon),
                            if spec.active { BtnStyle::SoftAccent } else { BtnStyle::Borderless },
                            hover == Some(spec.id), pressed == Some(spec.id), false, dpi, &pal,
                        );
                        push_hit(hits, spec.id, placed.rect, true);
                    }
                    if let Some(more_r) = chip_layout.more_button {
                        c.draw_pill_button(
                            more_r, "", Some(IconKind::MoreHoriz), BtnStyle::Borderless,
                            hover == Some(PopupHit::MoreMenu), pressed == Some(PopupHit::MoreMenu), false, dpi, &pal,
                        );
                        push_hit(hits, PopupHit::MoreMenu, more_r, true);
                    }
                    overflow_chips.extend(chip_layout.overflow);

                    if let Some((txt, rgb)) = right_text {
                        let r_right = w - 16.0 * sc;
                        if r_right - chip_layout.end_x >= 16.0 * sc {
                            c.draw_text(txt, d2d_rect(chip_layout.end_x, fy, r_right, h), 10.5 * sc, 1, 2, rgb, false);
                        }
                    }
                }
                PopupFooterMode::StatusOnly => {
                    c.draw_line(0.0, fy, w, fy, hairline_rgb, hairline_alpha, 1.0);
                    c.draw_text(
                        status,
                        d2d_rect(16.0 * sc, fy, (w - 20.0 * sc).max(16.0 * sc), h),
                        11.5 * sc, 0, 0, if *status_error { pal.error } else { pal.muted }, false,
                    );
                }
                PopupFooterMode::Minimal => {}
            }

            // Always expose corner & edge resize grips in Card mode
            // (including loading, streaming, cancelled, error, and forked pinned cards).
            let (gsz, edge) = (14.0 * sc, 5.0 * sc);
            c.draw_line(w - 4.0 * sc, h - 9.0 * sc, w - 9.0 * sc, h - 4.0 * sc, pal.muted, 0.55, 1.1);
            c.draw_line(w - 4.0 * sc, h - 5.0 * sc, w - 5.0 * sc, h - 4.0 * sc, pal.muted, 0.55, 1.1);
            for (id, rect) in [
                (PopupHit::GripBR, d2d_rect(w - gsz, h - gsz, w, h)),
                (PopupHit::GripTL, d2d_rect(0.0, 0.0, 11.0 * sc, 11.0 * sc)),
                (PopupHit::GripTR, d2d_rect((w - 8.0 * sc).max(0.0), 0.0, w, 8.0 * sc)),
                (PopupHit::GripBL, d2d_rect(0.0, (h - 12.0 * sc).max(0.0), 12.0 * sc, h)),
                (PopupHit::GripL, d2d_rect(0.0, 11.0 * sc, edge, (h - 12.0 * sc).max(11.0 * sc))),
                (PopupHit::GripR, d2d_rect((w - edge).max(0.0), 8.0 * sc, w, (h - gsz).max(8.0 * sc))),
                (PopupHit::GripT, d2d_rect(11.0 * sc, 0.0, (w - 8.0 * sc).max(11.0 * sc), 4.0 * sc)),
                (PopupHit::GripB, d2d_rect(12.0 * sc, (h - edge).max(0.0), (w - gsz).max(12.0 * sc), h)),
            ] {
                push_hit(hits, id, rect, true);
            }

            // Sleek Fluent overlay pill scrollbars (zero mismatched scrollbar gutter)
            if let Some(st) = res_scroll {
                let track = d2d_rect(
                    w - 12.0 * sc,
                    ((rb_win.top - wp_win.top) as f32).max(head_h + banner_h + 8.0 * sc),
                    w - 3.0 * sc,
                    ((rb_win.bottom - wp_win.top) as f32).min(fy - 6.0 * sc),
                );
                if track.bottom - track.top > 18.0 * sc {
                    c.draw_fluent_scrollbar(
                        track, st.ratio_top, st.ratio_size,
                        hover == Some(PopupHit::ResultScroll), pressed == Some(PopupHit::ResultScroll), sc, &pal,
                    );
                    *res_scroll_track = Some(track);
                    push_hit(hits, PopupHit::ResultScroll, track, true);
                }
            }
            if let Some(st) = orig_scroll {
                let track = d2d_rect(
                    w - 24.0 * sc,
                    (ob_win.top - wp_win.top) as f32,
                    w - 16.0 * sc,
                    (ob_win.bottom - wp_win.top) as f32,
                );
                if track.bottom - track.top > 16.0 * sc {
                    c.draw_fluent_scrollbar(
                        track, st.ratio_top, st.ratio_size,
                        hover == Some(PopupHit::OrigScroll), pressed == Some(PopupHit::OrigScroll), sc, &pal,
                    );
                    *orig_scroll_track = Some(track);
                    push_hit(hits, PopupHit::OrigScroll, track, true);
                }
            }

            // Crisp Apple neutral outer rim (accent-tinted when pinned) + subtle Dark specular top highlight
            let card_bounds = d2d_rect(0.5, 0.5, (w - 0.5).max(1.0), (h - 0.5).max(1.0));
            let (rim_rgb, rim_alpha, rim_w) = if *pinned {
                (pal.accent, if pal.dark { 0.65 } else { 0.55 }, 1.25)
            } else {
                (if pal.dark { 0xFFFFFF } else { 0x000000 }, if pal.dark { 0.12 } else { 0.09 }, 1.0)
            };
            c.stroke_round_rect(card_bounds, 8.0 * sc, rim_rgb, rim_alpha, rim_w);
            if pal.dark && w > 24.0 * sc {
                c.draw_line(8.0 * sc, 0.8, w - 8.0 * sc, 0.8, 0xFFFFFF, 0.09, 1.0);
            }
        });
    }
}
