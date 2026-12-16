//! 方案 A · 晴空流体 (Fluent Mica) Main Window + Embedded 5-Section Settings View.
//! Hardware-accelerated Direct2D + DirectWrite chrome with seamless RichEdit 4.1 panes
//! and dual lazy inline WebView2 KaTeX preview panes.

mod paint_main;
mod paint_settings;
mod state;
mod wndproc;

pub use state::{MainAction, MainViewState, SettingsSection, WM_APP_EVENT};

use crate::core::markdown::has_complex_formula_or_table;
use crate::core::PRODUCT_NAME;
use crate::platform::theme::{decorate_window, monitor_at, scale_px, set_window_border_color};
use crate::ui::d2d::D2dSurface;
use crate::ui::preview_pane::InlinePreviewPane;
use crate::ui::richedit::{RichEditBox, StreamRevealer};
use crate::ui::webview_preview::{AssetResolver, WebViewEnvHub};
use state::{
    create_edit_brush, get_edit_text, make_ui_font, set_edit_text, toggle_targets, MainInner,
    ID_CLOUD_KEY, ID_CLOUD_MODEL, ID_CLOUD_URL, MAIN_INST,
};
use std::collections::HashMap;
use std::sync::OnceLock;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
use windows::Win32::Graphics::Gdi::{DeleteObject, InvalidateRect, HGDIOBJ};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::Shell::DragAcceptFiles;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetSystemMetrics, LoadCursorW, LoadImageW, RegisterClassExW, SendMessageW,
    SetForegroundWindow, SetWindowPos, ShowWindow, ES_AUTOHSCROLL, ES_PASSWORD, HICON, HMENU,
    IDC_ARROW, IMAGE_ICON, LR_DEFAULTCOLOR, LR_DEFAULTSIZE, SM_CXICON, SM_CXSMICON, SM_CYICON,
    SM_CYSMICON, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
    SW_MAXIMIZE, SW_RESTORE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_SETFONT, WNDCLASSEXW, WS_CHILD,
    WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW, WS_TABSTOP,
};
use wndproc::{handle_inline_preview_event, main_wnd_proc};

static MAIN_CLASS: OnceLock<()> = OnceLock::new();

pub struct MainWindow {
    hwnd: HWND,
}

impl MainWindow {
    pub fn create<F>(initial: MainViewState, on_action: F) -> Result<Self, String>
    where
        F: Fn(MainAction) + 'static,
    {
        MAIN_CLASS.get_or_init(|| unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            // Resource ID 1 = MAKEINTRESOURCEW(1) (exact address 1, never alignment-derived 2).
            let res_id_1 = PCWSTR(std::ptr::without_provenance::<u16>(1));
            let big_w = GetSystemMetrics(SM_CXICON).max(32);
            let big_h = GetSystemMetrics(SM_CYICON).max(32);
            let sm_w = GetSystemMetrics(SM_CXSMICON).max(16);
            let sm_h = GetSystemMetrics(SM_CYSMICON).max(16);
            let icon_big = LoadImageW(hinst, res_id_1, IMAGE_ICON, big_w, big_h, LR_DEFAULTCOLOR)
                .or_else(|_| LoadImageW(hinst, res_id_1, IMAGE_ICON, 0, 0, LR_DEFAULTSIZE))
                .ok()
                .map(|h| HICON(h.0))
                .unwrap_or_default();
            let icon_sm = LoadImageW(hinst, res_id_1, IMAGE_ICON, sm_w, sm_h, LR_DEFAULTCOLOR)
                .ok()
                .map(|h| HICON(h.0))
                .unwrap_or(icon_big);
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(main_wnd_proc),
                hInstance: hinst.into(),
                hIcon: icon_big,
                hIconSm: icon_sm,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("BluefeatherMainWindow"),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });

        let pref = &initial.preferences;
        let mon = match (pref.window_x, pref.window_y) {
            (Some(x), Some(y)) => monitor_at(x, y),
            _ => monitor_at(0, 0),
        };
        let dpi = mon.dpi;
        let w = scale_px(pref.window_width, dpi).min(mon.work.right - mon.work.left - 24);
        let h = scale_px(pref.window_height, dpi).min(mon.work.bottom - mon.work.top - 48);
        let x = pref
            .window_x
            .unwrap_or_else(|| mon.work.left + (mon.work.right - mon.work.left - w) / 2)
            .clamp(mon.work.left, (mon.work.right - w).max(mon.work.left));
        let y = pref
            .window_y
            .unwrap_or_else(|| mon.work.top + (mon.work.bottom - mon.work.top - h) / 3)
            .clamp(mon.work.top, (mon.work.bottom - h).max(mon.work.top));

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let title_w = HSTRING::from(PRODUCT_NAME);
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BluefeatherMainWindow"),
                &title_w,
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                x,
                y,
                w,
                h,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .map_err(|_| "无法创建主窗口。".to_string())?
        };
        decorate_window(
            hwnd,
            initial.palette.dark,
            Some(initial.palette.header),
            Some(initial.palette.ink),
            false,
            false,
        );
        set_window_border_color(hwnd, Some(initial.palette.border));
        unsafe {
            let margins = MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: 1,
                cyBottomHeight: 0,
            };
            let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            DragAcceptFiles(hwnd, true);
        }

        let pal = initial.palette;
        let disp = &initial.display;
        let source_box = RichEditBox::create_with_scrollbar(
            hwnd,
            101,
            false,
            pal.card,
            pal.ink,
            "",
            12,
            4,
            false,
        )?;
        let mut result_box = RichEditBox::create_with_scrollbar(
            hwnd,
            102,
            true,
            pal.card_result,
            pal.ink,
            &disp.font_family,
            disp.font_size,
            disp.spacing,
            false,
        )?;
        result_box.set_semantic_colors(pal.accent_text, pal.muted, pal.code_accent());

        let edit_font = make_ui_font(dpi, 10);
        let edit_brush = create_edit_brush(pal.card);
        let make_edit = |id: usize, password: bool| -> HWND {
            let mut st = WS_CHILD.0 | WS_TABSTOP.0 | (ES_AUTOHSCROLL as u32);
            if password {
                st |= ES_PASSWORD as u32;
            }
            let h = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("EDIT"),
                    w!(""),
                    WINDOW_STYLE(st),
                    0,
                    0,
                    10,
                    10,
                    hwnd,
                    HMENU(id as _),
                    hinst,
                    None,
                )
                .unwrap_or_default()
            };
            unsafe {
                SendMessageW(h, WM_SETFONT, WPARAM(edit_font.0 as usize), LPARAM(1));
            }
            h
        };
        let cloud_url_edit = make_edit(ID_CLOUD_URL as usize, false);
        let cloud_model_edit = make_edit(ID_CLOUD_MODEL as usize, false);
        let cloud_key_edit = make_edit(ID_CLOUD_KEY as usize, true);

        let mut inner = MainInner {
            hwnd,
            dpi,
            surface: D2dSurface::new(hwnd),
            source_box,
            result_box,
            result_revealer: StreamRevealer::new(),
            result_preview: InlinePreviewPane::new(false),
            result_raw_text: String::new(),
            result_last_streaming: false,
            result_flush_pending: false,
            source_preview: InlinePreviewPane::new(false),
            cloud_url_edit,
            cloud_model_edit,
            cloud_key_edit,
            edit_font,
            edit_brush,
            cloud_edits_synced: false,
            cloud_key_visible: false,
            focused_cloud_edit: None,
            state: initial,
            hits: Vec::new(),
            hover: None,
            pressed: None,
            hover_t: HashMap::new(),
            toggle_t: HashMap::new(),
            anim_running: false,
            last_anim_tick: None,
            tooltip_ready: false,
            scroll_drag: None,
            src_scroll_track: None,
            res_scroll_track: None,
            settings_scroll_y: 0.0,
            settings_max_scroll: 0.0,
            settings_scroll_track: None,
            on_action: Some(Box::new(on_action)),
        };
        inner.seed_toggle_targets();
        inner.sync_cloud_edits();
        inner.layout();
        MAIN_INST.with(|c| *c.borrow_mut() = Some(inner));
        Ok(Self { hwnd })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Attach the app's shared lazy WebView2 environment hub and embedded offline asset resolver.
    pub fn attach_webview_runtime(&self, env_hub: WebViewEnvHub, asset_resolver: AssetResolver) {
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    m.result_preview
                        .set_context(env_hub.clone(), asset_resolver.clone());
                    m.source_preview.set_context(env_hub, asset_resolver);
                }
            }
        });
    }

    /// Cleanly close any lazily-created inline WebView2 preview hosts on application exit.
    pub fn destroy_previews(&self) {
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    m.clear_preview_flush_timer();
                    m.result_preview.close();
                    m.source_preview.close();
                    m.state.result_preview_active = false;
                    m.state.source_preview_active = false;
                }
            }
        });
    }

    pub fn is_result_preview_active(&self) -> bool {
        MAIN_INST.with(|c| {
            c.try_borrow()
                .ok()
                .is_some_and(|b| b.as_ref().is_some_and(|m| m.state.result_preview_active))
        })
    }

    pub fn is_source_preview_active(&self) -> bool {
        MAIN_INST.with(|c| {
            c.try_borrow()
                .ok()
                .is_some_and(|b| b.as_ref().is_some_and(|m| m.state.source_preview_active))
        })
    }

    /// Update the verbatim raw Markdown/LaTeX snapshot backing the Result pane's inline Preview.
    /// Throttles WebView2 IPC during streaming (~55 ms) and flushes immediately on completion.
    pub fn set_result_preview_raw(&self, raw: &str, streaming: bool) {
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    m.result_raw_text.clear();
                    m.result_raw_text.push_str(raw);
                    m.result_last_streaming = streaming;
                    let has_complex = has_complex_formula_or_table(raw);
                    let changed_flag = m.state.result_has_formula_or_table != has_complex;
                    m.state.result_has_formula_or_table = has_complex;
                    if raw.is_empty() {
                        let was_active = m.state.result_preview_active;
                        m.state.result_preview_active = false;
                        m.clear_preview_flush_timer();
                        m.result_preview.deactivate(false, true);
                        if was_active {
                            m.layout();
                        }
                        m.repaint();
                        return;
                    }
                    if m.state.result_preview_active
                        && !m.state.settings_open
                        && m.window_is_visible()
                    {
                        m.push_result_preview(streaming);
                    }
                    if changed_flag {
                        m.repaint();
                    }
                }
            }
        });
    }

    /// Toggle the Result pane between inline WebView2 KaTeX Preview and RichEdit source/Layer 1.
    pub fn set_result_preview_active(&self, active: bool) -> Result<(), String> {
        MAIN_INST.with(|c| {
            let Ok(mut b) = c.try_borrow_mut() else {
                return Ok(());
            };
            let Some(m) = b.as_mut() else {
                return Ok(());
            };
            m.set_result_preview_active_inner(active)
        })
    }

    /// Prepare the Result preview host for a brand-new translation job: hides and clears
    /// stale rendered DOM without calling `TrySuspend`, and optionally pre-warms/resumes
    /// the hidden WebView2 host while OCR/LLM runs so KaTeX renders with zero lag.
    pub fn prepare_result_preview_for_new_job(&self, prewarm: bool) {
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    m.state.result_preview_active = false;
                    m.state.result_has_formula_or_table = false;
                    m.result_raw_text.clear();
                    m.result_last_streaming = false;
                    m.clear_preview_flush_timer();
                    m.result_preview.deactivate(false, false);
                    let can_warm = prewarm && m.window_is_visible() && !m.state.settings_open;
                    if can_warm && m.result_preview.failure_reason().is_none() {
                        let (_, res_rect) = m.current_preview_rects();
                        let pal = m.state.palette;
                        m.result_preview.prewarm(
                            m.hwnd,
                            res_rect,
                            pal.card_result,
                            pal,
                            &m.state.display,
                            true,
                            |ev| handle_inline_preview_event(false, ev),
                        );
                    }
                    m.layout();
                    m.repaint();
                }
            }
        });
    }

    /// Toggle the Source pane between inline WebView2 KaTeX Preview and editable RichEdit source.
    pub fn set_source_preview_active(&self, active: bool) -> Result<(), String> {
        MAIN_INST.with(|c| {
            let Ok(mut b) = c.try_borrow_mut() else {
                return Ok(());
            };
            let Some(m) = b.as_mut() else {
                return Ok(());
            };
            m.set_source_preview_active_inner(active)
        })
    }

    pub fn source_hwnd(&self) -> HWND {
        MAIN_INST.with(|c| {
            c.borrow()
                .as_ref()
                .map(|m| m.source_box.hwnd)
                .unwrap_or_default()
        })
    }

    pub fn is_settings_open(&self) -> bool {
        MAIN_INST.with(|c| {
            c.try_borrow()
                .ok()
                .is_some_and(|b| b.as_ref().is_some_and(|m| m.state.settings_open))
        })
    }

    pub fn set_cloud_model_text(&self, model: &str) {
        MAIN_INST.with(|c| {
            if let Ok(b) = c.try_borrow() {
                if let Some(m) = b.as_ref() {
                    set_edit_text(m.cloud_model_edit, model);
                }
            }
        });
    }

    pub fn active_cloud_model_text(&self) -> Option<String> {
        MAIN_INST.with(|c| {
            c.try_borrow().ok().and_then(|b| {
                b.as_ref().and_then(|m| {
                    if !m.state.settings_open
                        || m.state.section != SettingsSection::Model
                        || m.state.model_settings.backend != "cloud"
                    {
                        return None;
                    }
                    Some(get_edit_text(m.cloud_model_edit))
                })
            })
        })
    }

    pub fn open_settings(&self, section: SettingsSection) {
        self.with_state(|s| {
            s.settings_open = true;
            s.section = section;
        });
    }

    pub fn show(&self, maximized: bool) {
        unsafe {
            let _ = ShowWindow(self.hwnd, if maximized { SW_MAXIMIZE } else { SW_RESTORE });
            let _ = SetForegroundWindow(self.hwnd);
        }
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    if !m.state.settings_open {
                        m.resume_active_previews();
                    }
                    m.layout();
                }
            }
        });
        self.repaint();
    }

    pub fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        MAIN_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(m) = b.as_mut() {
                    m.clear_tooltip();
                    m.stop_anim();
                    m.suspend_all_previews();
                    m.result_box.finish_fade_immediately();
                    m.hover = None;
                    m.hover_t.clear();
                    m.surface.discard();
                }
            }
        });
    }

    pub fn repaint(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    pub fn get_source_text(&self) -> String {
        MAIN_INST.with(|c| {
            c.borrow()
                .as_ref()
                .map(|m| m.source_box.get_text())
                .unwrap_or_default()
        })
    }

    pub fn set_source_text(&self, text: &str) {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                m.source_box.set_plain(text);
                m.state.source_chars = text.chars().count();
                m.state.source_has_formula_or_table = has_complex_formula_or_table(text);
                if text.trim().is_empty() {
                    let was_active = m.state.source_preview_active;
                    m.state.source_preview_active = false;
                    m.source_preview.deactivate(false, true);
                    if was_active {
                        m.layout();
                    }
                } else if m.state.source_preview_active && !m.state.settings_open {
                    let _ = m.source_preview.push_content(text, false, false);
                }
                m.repaint();
            }
        });
    }

    pub fn set_result_rich(&self, content: &crate::core::rich_text::RichText) {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                m.result_revealer.reset();
                m.result_box.clear_fade();
                m.result_box.set_rich_text(content);
                m.state.has_result = !content.text.is_empty();
                m.repaint();
            }
        });
    }

    /// Feed a streaming partial `RichText` snapshot into the 60 FPS smooth revealer +
    /// liquid-ink fade-in engine so tokens glide smoothly instead of popping abruptly.
    pub fn stream_result_rich(&self, partial: &crate::core::rich_text::RichText) {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                let first_chunk = !m.result_revealer.is_active();
                if first_chunk {
                    m.result_box.clear_fade();
                    m.result_box.set_plain("");
                }
                m.result_revealer.push_partial(partial);
                if let Some(slice) = m.result_revealer.advance(0.016) {
                    let _ = m
                        .result_box
                        .set_rich_text_animated_and_tick_fade(&slice, 0.0, true);
                }
                m.state.has_result = !partial.text.is_empty();
                m.ensure_anim_running();
                m.repaint();
            }
        });
    }

    /// Finalize a translation into `result_box`: commits 100% of the final text immediately
    /// (for instant Copy/selection) while smoothly sweeping any remaining newly-added characters
    /// from background into crisp ink over ~240ms.
    pub fn finish_result_rich(&self, content: &crate::core::rich_text::RichText) {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                let was_streaming = m.result_revealer.is_active();
                if !was_streaming {
                    m.result_box.clear_fade();
                    m.result_box.set_plain("");
                }
                m.result_revealer.finish(content);
                let stagger = if was_streaming { 14.0 } else { 10.0 };
                m.result_box.set_rich_text_animated(content, stagger, false);
                m.state.has_result = !content.text.is_empty();
                if m.result_box.has_active_fade() {
                    m.ensure_anim_running();
                }
                m.repaint();
            }
        });
    }

    pub fn set_result_compact(&self, compact: bool) {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                m.result_box.set_compact_spacing(compact);
            }
        });
    }

    pub fn with_state<F>(&self, f: F)
    where
        F: FnOnce(&mut MainViewState),
    {
        MAIN_INST.with(|c| {
            if let Some(m) = c.borrow_mut().as_mut() {
                let prev_dark = m.state.palette.dark;
                let prev_disp = m.state.display.clone();
                let prev_open = m.state.settings_open;
                let prev_sec = m.state.section;
                let prev_profile = m.state.active_profile.clone();
                let prev_backend = m.state.model_settings.backend.clone();
                let prev_cloud = m.state.model_settings.cloud.clone();
                let prev_status_empty = m.state.status_text.is_empty();
                let prev_toggles = toggle_targets(&m.state);
                f(&mut m.state);

                if m.state.palette.dark != prev_dark {
                    decorate_window(
                        m.hwnd,
                        m.state.palette.dark,
                        Some(m.state.palette.header),
                        Some(m.state.palette.ink),
                        false,
                        false,
                    );
                    set_window_border_color(m.hwnd, Some(m.state.palette.border));
                    unsafe {
                        let _ = DeleteObject(HGDIOBJ(m.edit_brush.0));
                        m.edit_brush = create_edit_brush(m.state.palette.card);
                        for ed in [m.cloud_url_edit, m.cloud_model_edit, m.cloud_key_edit] {
                            let _ = InvalidateRect(ed, None, true);
                        }
                    }
                    m.sync_editors();
                } else if m.state.display != prev_disp {
                    m.sync_editors();
                }

                if m.state.active_profile != prev_profile
                    || (prev_open && !m.state.settings_open)
                {
                    m.reset_cloud_key_visibility();
                }

                if m.state.model_settings.cloud != prev_cloud {
                    m.sync_cloud_edits();
                }

                if m.state.settings_open != prev_open
                    || m.state.section != prev_sec
                    || m.state.model_settings.backend != prev_backend
                {
                    m.clear_tooltip();
                    m.hover = None;
                    m.hover_t.clear();
                    if m.state.settings_open != prev_open || m.state.section != prev_sec {
                        m.seed_toggle_targets();
                    }
                    if prev_open && !m.state.settings_open {
                        m.resume_active_previews();
                    }
                    m.settings_scroll_y = 0.0;
                    m.layout();
                } else if m.state.status_text.is_empty() != prev_status_empty {
                    m.layout();
                }
                if toggle_targets(&m.state) != prev_toggles {
                    m.ensure_anim_running();
                }
                m.repaint();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::{DisplaySettings, InteractionSettings, ModelSettings, Preferences};
    use crate::core::glossary::Glossary;
    use crate::ui::d2d::HitBox;
    use crate::ui::palette::Palette;
    use paint_settings::{compute_data_ocr_engine_layout, settings_content_bottom_logical};
    use state::{
        choice_label, main_hit_tooltip, toggle_eased, MainHit, DOUBLE_TAP_ACTION_CHOICES,
        DOUBLE_TAP_MOD_CHOICES, EM_SETPASSWORDCHAR, MOUSE_XBUTTON_CHOICES,
        TRAY_LEFT_CLICK_CHOICES, TRAY_MIDDLE_CLICK_CHOICES,
    };
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, HTMAXBUTTON, WA_INACTIVE, WM_ACTIVATE, WM_CAPTURECHANGED, WM_NCHITTEST,
    };

    fn sample_state(dark: bool, settings_open: bool, section: SettingsSection) -> MainViewState {
        MainViewState {
            palette: Palette::for_dark(dark),
            target_code: "zh".into(),
            recent_target_languages: Vec::new(),
            model_state: "idle".into(),
            model_pill_label: "本地".into(),
            model_detail_name: "Hy-MT2".into(),
            model_detail_device: "CPU".into(),
            result_badge: String::new(),
            status_text: String::new(),
            status_is_error: false,
            status_is_success: false,
            translating: false,
            has_result: true,
            has_segments: false,
            is_polish_result: false,
            polish_diff_enabled: true,
            result_can_preview: false,
            result_preview_active: false,
            result_has_formula_or_table: false,
            source_preview_active: false,
            source_has_formula_or_table: false,
            webview2_version: None,
            is_favourite: false,
            speaking_source: false,
            speaking_translation: false,
            copied_feedback: false,
            source_chars: 5,
            glossary_hits: 0,
            vocab_due_count: 0,
            tm_entry_count: 0,
            settings_open,
            section,
            profiles: vec!["Profile A".into(), "Profile B".into()],
            active_profile: "Profile A".into(),
            model_settings: ModelSettings::default(),
            inference_device: "auto".into(),
            cloud_feedback: String::new(),
            cloud_feedback_error: false,
            cloud_testing: false,
            cloud_fetching_models: false,
            checking_update: false,
            available_update: None,
            display: DisplaySettings::default(),
            interaction: InteractionSettings::default(),
            preferences: Preferences::default(),
            glossary: Glossary::default(),
            startup_enabled: false,
        }
    }

    #[test]
    fn main_window_tooltip_labels_cover_icon_and_eye_buttons() {
        let st = sample_state(false, false, SettingsSection::Model);
        assert_eq!(main_hit_tooltip(MainHit::WinMinBtn, &st, false), Some("最小化"));
        assert_eq!(main_hit_tooltip(MainHit::WinMaxBtn, &st, false), Some("最大化 / 还原"));
        assert_eq!(main_hit_tooltip(MainHit::WinCloseBtn, &st, false), Some("隐藏到托盘"));
        assert_eq!(main_hit_tooltip(MainHit::VocabBtn, &st, false), Some("生词本闪卡复习"));
        assert_eq!(main_hit_tooltip(MainHit::HistoryBtn, &st, false), Some("历史与收藏"));
        assert_eq!(main_hit_tooltip(MainHit::SettingsBtn, &st, false), Some("设置"));
        assert_eq!(main_hit_tooltip(MainHit::CloudKeyEyeBtn, &st, false), Some("显示 API 密钥"));
        assert_eq!(main_hit_tooltip(MainHit::CloudKeyEyeBtn, &st, true), Some("隐藏 API 密钥"));

        let mut map = HashMap::new();
        assert_eq!(toggle_eased(&map, MainHit::TogglePopup, true), 1.0);
        assert_eq!(toggle_eased(&map, MainHit::TogglePopup, false), 0.0);
        map.insert(MainHit::TogglePopup, 0.5);
        assert!((toggle_eased(&map, MainHit::TogglePopup, false) - 0.5).abs() < 1e-5);
    }

    #[test]
    fn data_ocr_engine_layout_avoids_overlap_at_680px_and_stays_inline_when_wide() {
        let narrow_left = 232.0;
        let narrow_right = narrow_left + 420.0;
        let narrow = compute_data_ocr_engine_layout(narrow_left, narrow_right, 378.0, 1.0);
        assert!(narrow.stacked, "680px narrow layout must stack label above OCR engine pills");
        for (_, _, _, br) in narrow.buttons {
            assert!(
                br.top >= narrow.label_rect.bottom,
                "label {:?} must not overlap button {:?}",
                narrow.label_rect,
                br
            );
            assert!(
                br.left >= narrow_left + 17.5 && br.right <= narrow_right - 17.5,
                "button {:?} overflowed narrow card [{narrow_left}, {narrow_right}]",
                br
            );
        }

        let wide_left = 232.0;
        let wide_right = wide_left + 660.0;
        let wide = compute_data_ocr_engine_layout(wide_left, wide_right, 378.0, 1.0);
        assert!(!wide.stacked, "wide layout should keep label and OCR engine pills inline");
        assert!(
            wide.label_rect.right < wide.buttons[0].3.left,
            "inline label {:?} overlaps first button {:?}",
            wide.label_rect,
            wide.buttons[0].3
        );
    }

    #[test]
    fn interaction_settings_scroll_bounds_and_toggle_targets_cover_quick_bar_and_triggers() {
        let mut st = sample_state(false, true, SettingsSection::Interaction);
        let bottom = settings_content_bottom_logical(&st, 920.0);
        assert!(
            bottom >= 1240.0,
            "Interaction content bottom ({bottom}) must comfortably clear bottom card + footer"
        );
        assert!((bottom - 540.0) > 650.0);
        assert!((bottom - 360.0) > 850.0);

        st.preferences.quick_bar_enabled = false;
        st.preferences.quick_bar_auto_hide = true;
        let targets = toggle_targets(&st);
        assert!(targets.contains(&(MainHit::ToggleQuickBar, false)));
        assert!(targets.contains(&(MainHit::ToggleQuickBarAutoHide, true)));

        assert_eq!(choice_label(TRAY_LEFT_CLICK_CHOICES, "pin_screenshot", ""), "截屏贴图");
        assert_eq!(choice_label(TRAY_MIDDLE_CLICK_CHOICES, "none", ""), "无操作");
        assert_eq!(choice_label(DOUBLE_TAP_MOD_CHOICES, "alt", ""), "Alt × 2");
        assert_eq!(choice_label(DOUBLE_TAP_ACTION_CHOICES, "ocr_formula", ""), "公式识别");
        assert_eq!(choice_label(MOUSE_XBUTTON_CHOICES, "spotlight", ""), "聚光灯");
    }

    #[test]
    fn main_window_capturechanged_htmaxbutton_and_profile_key_reset_live_win32() {
        use windows::Win32::Graphics::Gdi::{ClientToScreen, UpdateWindow};
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        };

        let pump = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };

        let st = sample_state(true, true, SettingsSection::Model);
        let activated = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let activated_cb = std::rc::Rc::clone(&activated);
        let win = MainWindow::create(st, move |act| {
            if matches!(act, MainAction::WindowActivated) {
                activated_cb.set(activated_cb.get() + 1);
            }
        })
        .expect("create main win");
        let hwnd = win.hwnd();

        // 0. WM_ACTIVATE emits WindowActivated on activation and never on WA_INACTIVE
        unsafe {
            SendMessageW(hwnd, WM_ACTIVATE, WPARAM(WA_INACTIVE as usize), LPARAM(0));
        }
        assert_eq!(activated.get(), 0, "WA_INACTIVE must not emit WindowActivated");
        unsafe {
            SendMessageW(hwnd, WM_ACTIVATE, WPARAM(1), LPARAM(0));
        }
        let after_active = activated.get();
        assert!(after_active >= 1, "WA_ACTIVE must emit WindowActivated");
        unsafe {
            SendMessageW(hwnd, WM_ACTIVATE, WPARAM(WA_INACTIVE as usize), LPARAM(0));
        }
        assert_eq!(
            activated.get(),
            after_active,
            "subsequent WA_INACTIVE must not emit WindowActivated"
        );

        // 1. WM_CAPTURECHANGED clears scroll_drag and pressed
        MAIN_INST.with(|c| {
            let mut b = c.borrow_mut();
            let m = b.as_mut().unwrap();
            m.scroll_drag = Some((
                MainHit::SettingsScroll,
                D2D_RECT_F {
                    left: 900.0,
                    top: 80.0,
                    right: 912.0,
                    bottom: 500.0,
                },
            ));
            m.pressed = Some(MainHit::SettingsScroll);
        });
        unsafe {
            SendMessageW(hwnd, WM_CAPTURECHANGED, WPARAM(0), LPARAM(0));
        }
        MAIN_INST.with(|c| {
            let b = c.borrow();
            let m = b.as_ref().unwrap();
            assert!(m.scroll_drag.is_none(), "WM_CAPTURECHANGED must clear scroll_drag");
            assert!(m.pressed.is_none(), "WM_CAPTURECHANGED must clear pressed");
        });

        // 2. Switching active_profile resets cloud_key_visible to false
        MAIN_INST.with(|c| {
            let mut b = c.borrow_mut();
            let m = b.as_mut().unwrap();
            m.cloud_key_visible = true;
            unsafe {
                SendMessageW(m.cloud_key_edit, EM_SETPASSWORDCHAR, WPARAM(0), LPARAM(0));
            }
        });
        win.with_state(|s| {
            s.active_profile = "Profile B".into();
        });
        MAIN_INST.with(|c| {
            let b = c.borrow();
            let m = b.as_ref().unwrap();
            assert!(
                !m.cloud_key_visible,
                "switching active_profile must reset cloud_key_visible to false"
            );
        });

        // 3. WM_NCHITTEST over WinMaxBtn returns HTMAXBUTTON (Win11 Snap Layouts)
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        pump();
        MAIN_INST.with(|c| {
            let mut b = c.borrow_mut();
            let m = b.as_mut().unwrap();
            if !m.hits.iter().any(|h| h.id == MainHit::WinMaxBtn) {
                let sc = m.dpi as f32 / 96.0;
                let mut rc = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                }
                let w = (rc.right - rc.left) as f32;
                let bw = 34.0 * sc;
                let bh = 28.0 * sc;
                let gap = 2.0 * sc;
                let close_left = w - 10.0 * sc - bw;
                let max_r = D2D_RECT_F {
                    left: close_left - gap - bw,
                    top: 12.0 * sc,
                    right: close_left - gap,
                    bottom: 12.0 * sc + bh,
                };
                m.hits.push(HitBox {
                    id: MainHit::WinMaxBtn,
                    rect: max_r,
                    enabled: true,
                });
            }
        });
        let mut max_pt = MAIN_INST.with(|c| {
            let b = c.borrow();
            let m = b.as_ref().unwrap();
            let hb = m.hits.iter().find(|h| h.id == MainHit::WinMaxBtn).unwrap();
            POINT {
                x: ((hb.rect.left + hb.rect.right) * 0.5) as i32,
                y: ((hb.rect.top + hb.rect.bottom) * 0.5) as i32,
            }
        });
        unsafe {
            let _ = ClientToScreen(hwnd, &mut max_pt);
            let lp = LPARAM(((max_pt.y as isize) << 16) | (max_pt.x as isize & 0xFFFF));
            let ht = SendMessageW(hwnd, WM_NCHITTEST, WPARAM(0), lp).0;
            assert_eq!(
                ht, HTMAXBUTTON as isize,
                "WM_NCHITTEST over custom maximize button must return HTMAXBUTTON"
            );
        }

        MAIN_INST.with(|c| {
            if let Some(mut m) = c.borrow_mut().take() {
                m.surface.discard();
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(m.edit_brush.0));
                    let _ = DeleteObject(HGDIOBJ(m.edit_font.0));
                }
            }
        });
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump();
    }

    #[test]
    fn main_window_dual_inline_preview_and_settings_scroll_drag_live_win32() {
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        };

        let pump = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };

        let mut st = sample_state(false, false, SettingsSection::Model);
        st.result_can_preview = true;
        st.webview2_version = Some("130.0.0.0".into());
        let win = MainWindow::create(st, |_| {}).expect("create main win");
        let hwnd = win.hwnd();

        // Result preview raw + deferred hidden activation + new-job reset via InlinePreviewPane
        win.set_result_preview_raw("$$E = mc^2$$", true);
        win.set_result_preview_active(true)
            .expect("hidden window defers host creation cleanly");
        assert!(win.is_result_preview_active());
        win.prepare_result_preview_for_new_job(false);
        assert!(!win.is_result_preview_active());

        // Source text formula detection and empty reset
        win.set_source_text("$$\\int_0^1 x\\,dx$$");
        MAIN_INST.with(|c| {
            let b = c.borrow();
            let m = b.as_ref().unwrap();
            assert!(m.state.source_has_formula_or_table);
            assert!(!m.source_preview.is_active());
        });
        win.set_source_text("");
        assert!(!win.is_source_preview_active());

        // Settings scrollbar drag delegates to win32_util::drag_scroll_px cleanly
        MAIN_INST.with(|c| {
            let mut b = c.borrow_mut();
            let m = b.as_mut().unwrap();
            m.state.settings_open = true;
            m.state.section = SettingsSection::Interaction;
            m.layout();
            assert!(
                m.settings_max_scroll > 200.0,
                "Interaction settings should have positive scroll range"
            );
            let expected_mid = m.settings_max_scroll * 0.5;
            let track = D2D_RECT_F {
                left: 880.0,
                top: 100.0,
                right: 890.0,
                bottom: 300.0,
            };
            assert!(m.apply_scroll_drag(MainHit::SettingsScroll, track, 200.0));
            assert!((m.settings_scroll_y - expected_mid).abs() < 1e-3);
        });

        win.destroy_previews();
        MAIN_INST.with(|c| {
            if let Some(mut m) = c.borrow_mut().take() {
                m.surface.discard();
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(m.edit_brush.0));
                    let _ = DeleteObject(HGDIOBJ(m.edit_font.0));
                }
            }
        });
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump();
    }
}
