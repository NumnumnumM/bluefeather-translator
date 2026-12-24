//! Push-based `AppEvent` dispatcher and completion handlers for translation,
//! OCR, document jobs, cloud checks, foreground changes, and auto-updates.

use crate::app::types::{
    format_formula_preview_markdown, ActiveOfflineDict, App, AppEvent, JobOrigin, SpeakingRole,
    TIMER_POPUP_COPY_FEEDBACK,
};
use crate::core::config::save_preferences;
use crate::core::diff::render_inline_diff_rich;
use crate::core::languages::{is_single_word, is_word, language_label};
use crate::core::offline_dict::{
    is_zh_cn_target, merge_offline_and_ai_raw_for_target, offline_entry_to_tagged_raw,
};
use crate::core::rich_text::RichText;
use crate::core::updater::{self, ReleaseInfo, DEFAULT_GITHUB_REPO};
use crate::core::word_card::format_word_card_rich;
use crate::core::APP_VERSION;
use crate::platform::clipboard::{copy_formatted_text, paste_replacement_to_foreground};
use crate::platform::fullscreen::is_foreground_fullscreen;
use crate::platform::theme::open_shell_target;
use crate::platform::winhttp::ProxyMode;
use crate::ui::dialogs::{
    confirm_yes_no, open_cloud_model_picker_dialog, open_update_dialog, open_update_status_dialog,
    show_error, UpdateDialogOutcome, UpdateStatusAction, UpdateStatusKind,
};
use crate::ui::overlay::is_overlay_active;
use std::path::PathBuf;
use std::thread;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::SetTimer;

impl App {
    pub(super) fn handle_event(&mut self, ev: AppEvent) {
        if self.exiting {
            return;
        }
        match ev {
            AppEvent::Main(act) => self.handle_main_action(act),
            AppEvent::Popup(act) => self.handle_popup_action(act),
            AppEvent::Spotlight(sev) => self.handle_spotlight_event(sev),
            AppEvent::SnipPin(spev) => self.handle_snip_pin_event(spev),
            AppEvent::QuickBar(qev) => self.handle_quick_bar_event(qev),
            AppEvent::Tray(te) => self.handle_tray_event(te),
            AppEvent::TrayQuick(tqev) => self.handle_tray_quick_event(tqev),
            AppEvent::Hotkey(he) => self.handle_hotkey_event(he),
            AppEvent::DoubleTapTriggered => {
                // Fullscreen guard runs here on the UI thread (not inside WH_KEYBOARD_LL)
                // so Explorer RPC calls never risk LowLevelHooksTimeout unhooking.
                if !is_overlay_active()
                    && self.preferences.double_tap_modifier != "none"
                    && !is_foreground_fullscreen(&self.own_window_hwnds())
                {
                    let act = self.preferences.double_tap_action.clone();
                    self.dispatch_quick_action_code(&act);
                }
            }
            AppEvent::MouseSideButton(btn) => {
                if !is_overlay_active() {
                    let act = match btn {
                        1 => self.preferences.mouse_xbutton1_action.clone(),
                        2 => self.preferences.mouse_xbutton2_action.clone(),
                        _ => String::new(),
                    };
                    self.dispatch_quick_action_code(&act);
                }
            }
            AppEvent::Mouse(me) => self.handle_mouse_event(me),
            AppEvent::OverlayCaptureFinished(outcome) => {
                self.handle_overlay_capture_finished(outcome);
            }
            AppEvent::OcrClipboardEncodedImage { bytes, mime } => {
                self.begin_clipboard_encoded_image_ocr(bytes, mime);
            }
            AppEvent::ForegroundChanged(fg) => self.handle_foreground_changed(fg),
            AppEvent::SpeechError(msg) => {
                self.set_speaking_role(SpeakingRole::None);
                self.set_main_status(&msg, true, false);
                if self.main_win.is_settings_open() {
                    show_error(self.main_win.hwnd(), "朗读语音", &msg);
                }
            }
            AppEvent::SpeechNotice(msg) => {
                self.set_main_status(&msg, false, false);
            }
            AppEvent::SpeechFinished => {
                self.set_speaking_role(SpeakingRole::None);
                self.main_win.with_state(|s| {
                    if s.status_text.starts_with("正在朗读") || s.status_text.starts_with("正在试听")
                    {
                        s.status_text.clear();
                        s.status_is_error = false;
                        s.status_is_success = false;
                    }
                });
            }
            AppEvent::UiaHoverResult {
                serial,
                hwnd,
                x,
                y,
                text,
                ocr_rect,
                from_clipboard,
            } => {
                if self.uia_hover_probe_serial == Some(serial) {
                    self.uia_hover_probe_serial = None;
                }
                if serial != self.latest_mouse_serial || !self.preferences.popup_enabled {
                    return;
                }
                if let Some(rt) = text {
                    if !rt.text.trim().is_empty() {
                        self.popup_badge_from_clipboard = from_clipboard;
                        self.popup.offer_badge(rt, hwnd, x, y);
                        return;
                    }
                }
                if let Some(rect) = ocr_rect {
                    if self.preferences.drag_ocr_badge_enabled {
                        self.popup_badge_from_clipboard = false;
                        self.popup.offer_ocr_badge(rect, hwnd, x, y);
                    }
                }
            }
            AppEvent::UiaRichResult { job_id, text } => {
                let Some(pending) = self.pending_rich_trigger.take() else {
                    return;
                };
                if pending.job_id != job_id {
                    return;
                }
                let origin = if self.preferences.auto_word_card_on_single_word
                    && is_single_word(&text.text)
                {
                    JobOrigin::PopupWordCard
                } else {
                    JobOrigin::Popup
                };
                self.start_popup_translation(
                    text,
                    pending.source_hwnd,
                    pending.anchor,
                    origin,
                    true,
                    None,
                );
            }
            AppEvent::OcrFinished {
                ocr_id,
                cursor,
                ocr_only,
                is_formula,
                result,
            } => self.handle_ocr_finished(ocr_id, cursor, ocr_only, is_formula, result),
            AppEvent::OcrFallbackReady { id, cursor, result } => {
                self.handle_ocr_fallback_ready(id, cursor, result);
            }
            AppEvent::ImageOcrFinished { id, result } => {
                self.handle_image_ocr_finished(id, result);
            }
            AppEvent::ReplacePasteFinished {
                anchor,
                source,
                translated,
                result,
            } => match result {
                Ok(()) => {
                    self.set_main_status("已完成原地翻译并替换。", false, true);
                }
                Err(msg) => {
                    self.popup.start_card(
                        source,
                        0,
                        anchor.x,
                        anchor.y,
                        "原地替换（已复制）",
                        "",
                        false,
                        false,
                    );
                    let display = self.format_regular_result(&translated, false);
                    self.popup.complete_with_raw(
                        &display,
                        &translated.text,
                        false,
                        "已复制",
                        false,
                        Some("原地替换（已复制）"),
                    );
                    self.popup.update_waiting(&msg);
                }
            },
            AppEvent::DocProgress { id, done, total } => {
                if self.doc_job.as_ref().is_some_and(|j| j.id == id) {
                    self.set_main_status(
                        &format!("文档翻译中：第 {done}/{total} 段…"),
                        false,
                        false,
                    );
                }
            }
            AppEvent::DocFinished {
                id,
                output_path,
                result,
                cancelled,
            } => self.handle_doc_finished(id, output_path, result, cancelled),
            AppEvent::ModelStatus {
                state,
                message,
                is_error,
            } => {
                self.model_state = state;
                self.sync_main_view();
                self.arm_idle_timer();
                if let Some(msg) = message {
                    self.set_main_status(&msg, is_error, !is_error && self.model_state == "ready");
                }
            }
            AppEvent::TranslateWaiting { id, origin, status } => {
                if origin.is_main() {
                    if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                        self.set_main_status(&status, false, false);
                    }
                } else if origin.is_spotlight() {
                    if self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                        self.spotlight.set_loading(&status);
                    }
                } else if self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                    self.popup.update_waiting(&status);
                }
            }
            AppEvent::TranslatePartial {
                id,
                origin,
                partial,
                status,
            } => self.handle_translate_partial(id, origin, partial, status),
            AppEvent::TranslateProgress {
                id,
                origin,
                partial,
                done,
                total,
            } => self.handle_translate_progress(id, origin, partial, done, total),
            AppEvent::TranslateDone {
                id,
                origin,
                source,
                result,
                segments,
                target_code,
                record_id,
                favourite,
                elapsed_ms,
                cached,
                tm_hit,
                vision_used,
            } => self.handle_translate_done(
                id,
                origin,
                source,
                result,
                segments,
                target_code,
                record_id,
                favourite,
                elapsed_ms,
                cached,
                tm_hit,
                vision_used,
            ),
            AppEvent::TranslateCancelled { id, origin } => {
                if origin.is_main() {
                    if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                        self.main_job = None;
                        self.main_offline_dict = None;
                        self.main_win.with_state(|s| {
                            s.translating = false;
                            s.status_text = "已取消翻译。".into();
                            s.status_is_error = false;
                            s.status_is_success = false;
                        });
                    }
                } else if origin.is_spotlight() {
                    if self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                        self.spotlight_job = None;
                    }
                } else if self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                    self.popup_job = None;
                    self.popup_offline_dict = None;
                    self.popup.set_cancelled();
                }
            }
            AppEvent::TranslateError {
                id,
                origin,
                message,
            } => {
                if origin.is_main() {
                    if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                        self.main_job = None;
                        if origin.is_word_card() {
                            if let Some(off) = self
                                .main_offline_dict
                                .take()
                                .filter(ActiveOfflineDict::is_zh_cn)
                            {
                                let off_raw =
                                    offline_entry_to_tagged_raw(&self.main_source.text, &off.entry);
                                let (_, wc_rt) = format_word_card_rich(
                                    &self.main_source.text,
                                    &off_raw,
                                    true,
                                    false,
                                );
                                self.main_result = wc_rt.clone();
                                self.main_is_word_card = true;
                                self.main_win.finish_result_rich(&wc_rt);
                                self.main_win.with_state(|s| {
                                    s.translating = false;
                                    s.has_result = true;
                                    s.result_badge = "词卡 · 离线词典".into();
                                    s.status_text =
                                        "离线模式 · 已展示内置权威词典（AI 语境释义暂不可用）"
                                            .into();
                                    s.status_is_error = false;
                                    s.status_is_success = true;
                                });
                                return;
                            }
                        }
                        self.main_offline_dict = None;
                        self.main_win.with_state(|s| {
                            s.translating = false;
                            s.status_text = message;
                            s.status_is_error = true;
                            s.status_is_success = false;
                        });
                    }
                } else if origin.is_spotlight() {
                    if self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                        self.spotlight_job = None;
                        self.spotlight.set_error(&message);
                    }
                } else if self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                    self.popup_job = None;
                    if origin.is_word_card() {
                        if let Some(off) = self
                            .popup_offline_dict
                            .take()
                            .filter(ActiveOfflineDict::is_zh_cn)
                        {
                            let sel = self.popup.selection();
                            let off_raw = offline_entry_to_tagged_raw(&sel.text, &off.entry);
                            self.popup_last_badge = "离线词典".into();
                            self.popup.complete(
                                &RichText::plain(off_raw),
                                false,
                                "离线词典",
                                false,
                                Some("词卡释义"),
                            );
                            return;
                        }
                    }
                    self.popup_offline_dict = None;
                    self.popup
                        .complete(&RichText::plain(message), true, "", false, None);
                }
            }
            AppEvent::CloudTestFinished { req_id, result } => {
                if req_id != self.cloud_test_seq {
                    return;
                }
                self.main_win.with_state(|s| {
                    s.cloud_testing = false;
                    match result {
                        Ok(()) => {
                            s.cloud_feedback = "连接成功！接口与模型响应正常。".into();
                            s.cloud_feedback_error = false;
                        }
                        Err(e) => {
                            s.cloud_feedback = e;
                            s.cloud_feedback_error = true;
                        }
                    }
                });
            }
            AppEvent::CloudModelsFetched { req_id, result } => {
                self.handle_cloud_models_fetched(req_id, result);
            }
            AppEvent::UpdateChecked { result, silent } => {
                self.handle_update_checked(result, silent);
            }
        }
    }

    fn handle_foreground_changed(&mut self, fg: isize) {
        self.refresh_quick_bar_fullscreen();
        if self.popup.is_visible()
            && !self.popup.is_pinned()
            && self.popup.dismiss_on_focus_loss()
            && !self.popup.is_dragging()
        {
            let fg_hwnd = HWND(fg as _);
            let pop_h = self.popup.hwnd().0 as isize;
            let main_h = self.main_win.hwnd().0 as isize;
            let src_h = self.popup.source_hwnd();
            if fg != 0
                && fg != pop_h
                && fg != main_h
                && (src_h == 0 || fg != src_h)
                && !self.popup.contains_hwnd(fg_hwnd)
                && !self.snip_pins.contains_hwnd(fg_hwnd)
                && !self.spotlight.contains_hwnd(fg_hwnd)
                && !self.quick_bar_contains_hwnd(fg_hwnd)
            {
                self.cancel_popup_job();
                self.popup.dismiss();
            }
        }
    }

    fn handle_ocr_finished(
        &mut self,
        ocr_id: u64,
        cursor: POINT,
        ocr_only: bool,
        is_formula: bool,
        result: Result<String, String>,
    ) {
        let is_active = self.ocr_job.as_ref().is_some_and(|j| j.id == ocr_id);
        if !is_active {
            return;
        }
        self.ocr_job = None;
        match result {
            Ok(text) => {
                if ocr_only {
                    let raw_rt = RichText::plain(text);
                    let copied_ok = copy_formatted_text(self.main_win.hwnd(), &raw_rt).is_ok();
                    let chars = raw_rt.text.chars().count();
                    let heading = if is_formula {
                        if copied_ok {
                            "公式识别 (LaTeX · 已复制)"
                        } else {
                            "公式识别 (LaTeX)"
                        }
                    } else if copied_ok {
                        "截屏识字（已复制）"
                    } else {
                        "截屏识字"
                    };
                    let preview_raw = if is_formula {
                        format_formula_preview_markdown(&raw_rt.text)
                    } else {
                        raw_rt.text.clone()
                    };
                    let display_rt = self.format_regular_result(&raw_rt, false);
                    self.popup_is_screenshot = false;
                    self.popup.start_card(
                        raw_rt,
                        0,
                        cursor.x,
                        cursor.y,
                        heading,
                        "",
                        false,
                        false,
                    );
                    self.popup.complete_with_raw(
                        &display_rt,
                        &preview_raw,
                        false,
                        &format!("{chars} 字"),
                        false,
                        Some(heading),
                    );
                    if copied_ok {
                        self.popup.set_copied_feedback(true);
                        unsafe {
                            let _ = SetTimer(
                                self.main_win.hwnd(),
                                TIMER_POPUP_COPY_FEEDBACK,
                                1800,
                                None,
                            );
                        }
                    }
                } else {
                    self.start_popup_translation(
                        RichText::plain(text),
                        0,
                        cursor,
                        JobOrigin::Screenshot,
                        false,
                        None,
                    );
                }
            }
            Err(msg) if msg == "__cancelled__" => {}
            Err(msg) => {
                self.popup
                    .complete(&RichText::plain(msg), true, "", false, None);
            }
        }
    }

    fn handle_ocr_fallback_ready(
        &mut self,
        id: u64,
        cursor: POINT,
        result: Result<String, String>,
    ) {
        if !self.popup_job.as_ref().is_some_and(|j| j.id == id) {
            return;
        }
        match result {
            Ok(text) => {
                self.start_popup_translation(
                    RichText::plain(text),
                    0,
                    cursor,
                    JobOrigin::Screenshot,
                    false,
                    None,
                );
            }
            Err(msg) if msg == "__cancelled__" => {
                self.popup_job = None;
                self.popup.set_cancelled();
            }
            Err(msg) => {
                self.popup_job = None;
                self.popup
                    .complete(&RichText::plain(msg), true, "", false, None);
            }
        }
    }

    fn handle_image_ocr_finished(&mut self, id: u64, result: Result<String, String>) {
        if !self.main_job.as_ref().is_some_and(|j| j.id == id) {
            return;
        }
        self.main_job = None;
        match result {
            Ok(text) => {
                if text.trim().is_empty() {
                    self.main_win.with_state(|s| {
                        s.translating = false;
                        s.status_text = "未在图片中识别到文字。".into();
                        s.status_is_error = true;
                        s.status_is_success = false;
                    });
                } else {
                    self.main_win.set_source_text(&text);
                    self.start_main_translation(false);
                }
            }
            Err(msg) if msg == "__cancelled__" => {
                self.main_win.with_state(|s| {
                    s.translating = false;
                    s.status_text = "已取消图片识别。".into();
                    s.status_is_error = false;
                    s.status_is_success = false;
                });
            }
            Err(msg) => {
                self.main_win.with_state(|s| {
                    s.translating = false;
                    s.status_text = msg;
                    s.status_is_error = true;
                    s.status_is_success = false;
                });
            }
        }
    }

    fn handle_doc_finished(
        &mut self,
        id: u64,
        output_path: PathBuf,
        result: Result<usize, String>,
        cancelled: bool,
    ) {
        if !self.doc_job.as_ref().is_some_and(|j| j.id == id) {
            return;
        }
        self.doc_job = None;
        self.doc_job_uses_local = false;
        self.arm_idle_timer();
        let still_translating = self.main_job.is_some();
        if cancelled {
            self.main_win.with_state(|s| {
                s.translating = still_translating;
                s.status_text = "已取消文档翻译。".into();
                s.status_is_error = false;
                s.status_is_success = false;
            });
            return;
        }
        match result {
            Ok(count) => {
                let out_name = output_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| output_path.to_string_lossy().into_owned());
                self.main_win.with_state(|s| {
                    s.translating = still_translating;
                    s.status_text = format!("文档翻译完成（共 {count} 段）：{out_name}");
                    s.status_is_error = false;
                    s.status_is_success = true;
                });
                if confirm_yes_no(
                    self.main_win.hwnd(),
                    "文档翻译完成",
                    &format!(
                        "已完成共 {count} 段翻译并保存至：\n{}\n\n是否立即打开译文文件？",
                        output_path.display()
                    ),
                ) {
                    let _ = open_shell_target(&output_path.to_string_lossy());
                }
            }
            Err(msg) => {
                self.main_win.with_state(|s| {
                    s.translating = still_translating;
                    s.status_text = msg.clone();
                    s.status_is_error = true;
                    s.status_is_success = false;
                });
                show_error(self.main_win.hwnd(), "文档翻译失败", &msg);
            }
        }
    }

    fn handle_translate_partial(
        &mut self,
        id: u64,
        origin: JobOrigin,
        partial: RichText,
        status: String,
    ) {
        if origin.is_main() {
            if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                if origin.is_word_card() {
                    let effective_raw = if let Some(ref off) = self.main_offline_dict {
                        merge_offline_and_ai_raw_for_target(
                            &self.main_source.text,
                            &off.entry,
                            &partial.text,
                            &off.resolved_target,
                        )
                    } else {
                        partial.text.clone()
                    };
                    let (_, formatted) =
                        format_word_card_rich(&self.main_source.text, &effective_raw, true, true);
                    self.main_win.stream_result_rich(&formatted);
                    self.main_win.set_result_preview_raw("", false);
                } else {
                    self.maybe_auto_preview_main_result(&partial.text, true);
                    if !self.main_win.is_result_preview_active() {
                        let rendered = if self.main_result_preview_user_override == Some(false) {
                            RichText::plain(&partial.text)
                        } else {
                            self.format_regular_result(&partial, true)
                        };
                        self.main_win.stream_result_rich(&rendered);
                    }
                }
                self.set_main_status(&status, false, false);
            }
        } else if origin.is_spotlight() {
            if self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                let rendered = self.format_regular_result(&partial, true);
                self.spotlight
                    .set_streaming_text_with_raw(&rendered, &partial.text);
            }
        } else if self.popup_job.as_ref().is_some_and(|j| j.id == id) {
            if !origin.is_word_card() && !origin.is_word_card_deep() {
                let rendered = self.format_regular_result(&partial, true);
                self.popup
                    .update_progress_with_raw(&rendered, &partial.text, &status);
            } else if origin.is_word_card() {
                if let Some(ref off) = self.popup_offline_dict {
                    let sel = self.popup.selection();
                    let merged = merge_offline_and_ai_raw_for_target(
                        &sel.text,
                        &off.entry,
                        &partial.text,
                        &off.resolved_target,
                    );
                    let progress_status = if off.is_zh_cn() {
                        "离线词典 · AI 正在补全语境释义与例句…"
                    } else {
                        status.as_str()
                    };
                    self.popup
                        .update_progress(&RichText::plain(merged), progress_status);
                } else {
                    self.popup.update_progress(&partial, &status);
                }
            } else {
                self.popup.update_progress(&partial, &status);
            }
        }
    }

    fn handle_translate_progress(
        &mut self,
        id: u64,
        origin: JobOrigin,
        partial: RichText,
        done: usize,
        total: usize,
    ) {
        let status = format!("正在翻译第 {done}/{total} 段…");
        if origin.is_main() {
            if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                let rendered = if self.main_result_preview_user_override == Some(false) {
                    RichText::plain(&partial.text)
                } else {
                    self.format_regular_result(&partial, true)
                };
                self.main_win.stream_result_rich(&rendered);
                self.maybe_auto_preview_main_result(&partial.text, true);
                self.set_main_status(&status, false, false);
            }
        } else if origin.is_spotlight() {
            if self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                let rendered = self.format_regular_result(&partial, true);
                self.spotlight
                    .set_streaming_text_with_raw(&rendered, &partial.text);
            }
        } else if self.popup_job.as_ref().is_some_and(|j| j.id == id) {
            let rendered = self.format_regular_result(&partial, true);
            self.popup
                .update_progress_with_raw(&rendered, &partial.text, &status);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_translate_done(
        &mut self,
        id: u64,
        origin: JobOrigin,
        source: RichText,
        result: RichText,
        segments: Vec<(RichText, RichText)>,
        target_code: String,
        record_id: Option<i64>,
        favourite: bool,
        elapsed_ms: u64,
        cached: bool,
        tm_hit: bool,
        vision_used: bool,
    ) {
        let badge = if tm_hit {
            "TM 命中".into()
        } else if cached {
            "缓存命中".into()
        } else if elapsed_ms < 1000 {
            format!("{elapsed_ms} ms")
        } else {
            format!("{:.1} s", elapsed_ms as f64 / 1000.0)
        };
        let lang_name = language_label(&target_code).unwrap_or("译文");
        let has_segs = segments.len() > 1;
        self.arm_idle_timer();
        self.refresh_live_counts();
        self.prewarm_speech_if_used();

        if origin.is_main() {
            if !self.main_job.as_ref().is_some_and(|j| j.id == id) {
                return;
            }
            self.main_job = None;
            if origin != JobOrigin::MainBackTranslate {
                if vision_used && !source.text.is_empty() {
                    self.main_win.set_source_text(&source.text);
                }
                self.main_source = source;
                self.main_last_target = target_code.clone();
            }
            let is_polish = origin.polish_mode().is_some();
            self.main_is_polish = is_polish;
            self.main_is_word_card = origin.is_word_card();

            let main_offline_hit = if origin.is_word_card() {
                self.main_offline_dict.take()
            } else {
                self.main_offline_dict = None;
                None
            };
            let used_dual_track = main_offline_hit.as_ref().is_some_and(|off| {
                let eff = if target_code.eq_ignore_ascii_case("auto") {
                    off.resolved_target.as_str()
                } else {
                    target_code.as_str()
                };
                is_zh_cn_target(eff)
            });
            let (stored_result, display_result, polish_summary) = if origin.is_word_card() {
                let effective_raw = if let Some(ref off) = main_offline_hit {
                    let eff = if target_code.eq_ignore_ascii_case("auto") {
                        off.resolved_target.as_str()
                    } else {
                        target_code.as_str()
                    };
                    let merged = merge_offline_and_ai_raw_for_target(
                        &self.main_source.text,
                        &off.entry,
                        &result.text,
                        eff,
                    );
                    if let Some(rid) = record_id {
                        let _ = self
                            .history
                            .update_record_result(rid, &RichText::plain(&merged));
                    }
                    merged
                } else {
                    result.text.clone()
                };
                let (_, wc_rt) =
                    format_word_card_rich(&self.main_source.text, &effective_raw, true, false);
                (wc_rt.clone(), wc_rt, None)
            } else if is_polish {
                let (diff_rt, summary) =
                    render_inline_diff_rich(&self.main_source.text, &result.text);
                let shown = if self.polish_diff_enabled {
                    diff_rt
                } else if self.main_result_preview_user_override == Some(false) {
                    RichText::plain(&result.text)
                } else {
                    self.format_regular_result(&result, false)
                };
                (result.clone(), shown, Some(summary))
            } else {
                let rendered = if self.main_result_preview_user_override == Some(false) {
                    RichText::plain(&result.text)
                } else {
                    self.format_regular_result(&result, false)
                };
                (result.clone(), rendered, None)
            };

            self.main_result = stored_result;
            self.main_segments = segments;
            self.main_record_id = record_id;
            self.main_favourite = favourite;
            self.main_win.finish_result_rich(&display_result);
            let result_badge = if let Some(pm) = origin.polish_mode() {
                format!("润色 · {}", pm.label())
            } else if origin == JobOrigin::MainBackTranslate {
                format!("回译校验 · {lang_name}")
            } else if origin.is_word_card() {
                if used_dual_track {
                    format!("词卡 · 离线+AI · {badge}")
                } else {
                    format!("词卡 · {badge}")
                }
            } else if vision_used {
                format!("{lang_name} · 视觉直译 · {badge}")
            } else {
                format!("{lang_name} · {badge}")
            };
            let status_text = if tm_hit {
                "已命中句级翻译记忆（0ms）".into()
            } else if cached {
                if origin.is_word_card() {
                    "已秒开本地缓存词卡".into()
                } else {
                    "已命中本地翻译缓存".into()
                }
            } else if let Some(pm) = origin.polish_mode() {
                if let Some(sum) = polish_summary {
                    if sum.identical {
                        format!("{}完成 · 原文表达已很流畅（{badge}）", pm.label())
                    } else {
                        format!(
                            "{}完成（+{} / -{} · {badge}）",
                            pm.label(),
                            sum.added_tokens,
                            sum.deleted_tokens
                        )
                    }
                } else {
                    format!("{}完成（{badge}）", pm.label())
                }
            } else if origin == JobOrigin::MainBackTranslate {
                format!("回译校验完成（{badge}）")
            } else if origin.is_word_card() {
                format!("词卡生成完成（{badge}）")
            } else if vision_used {
                format!("视觉直译完成（{badge}）")
            } else {
                format!("翻译完成（{badge}）")
            };
            let is_fav = self.main_favourite;
            let diff_on = self.polish_diff_enabled;
            let can_preview = !self.main_is_word_card && !self.main_result.text.is_empty();
            self.main_win.with_state(|s| {
                s.translating = false;
                s.has_result = !self.main_result.text.is_empty();
                s.has_segments = has_segs;
                s.is_polish_result = is_polish;
                s.polish_diff_enabled = diff_on;
                s.result_can_preview = can_preview;
                s.is_favourite = is_fav;
                s.result_badge = result_badge;
                s.status_text = status_text;
                s.status_is_error = false;
                s.status_is_success = true;
            });
            let final_raw = self.main_result.text.clone();
            self.maybe_auto_preview_main_result(&final_raw, false);
        } else if origin.is_spotlight() {
            if !self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                return;
            }
            self.spotlight_job = None;
            let rendered = self.format_regular_result(&result, false);
            let single_word = is_word(&source.text);
            self.spotlight.set_result_rich_with_raw(
                &rendered,
                &result.text,
                elapsed_ms,
                single_word,
            );
        } else if origin == JobOrigin::Replace {
            if !self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                return;
            }
            self.popup_job = None;
            let target_info = self.pending_replace.take();
            self.popup.dismiss();
            if let Some((_rid, target_hwnd, anchor)) = target_info {
                let owner_raw = self.main_win.hwnd().0 as isize;
                let bridge = self.bridge.clone();
                let _ = thread::Builder::new().name("replace-paste".into()).spawn(move || {
                    let res = paste_replacement_to_foreground(
                        HWND(owner_raw as _),
                        HWND(target_hwnd as _),
                        &result.text,
                    );
                    bridge.send(AppEvent::ReplacePasteFinished {
                        anchor,
                        source,
                        translated: result,
                        result: res,
                    });
                });
            }
        } else {
            if !self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                return;
            }
            self.popup_job = None;
            self.popup_segments = segments;
            self.popup_record_id = record_id;
            self.popup_favourite = favourite;
            let popup_badge = if vision_used {
                format!("视觉 · {badge}")
            } else {
                badge
            };
            self.popup_last_badge = popup_badge.clone();
            let polish_heading: String;
            let heading = if let Some(pm) = origin.polish_mode() {
                polish_heading = format!("润色 · {}", pm.label());
                Some(polish_heading.as_str())
            } else if origin.is_word_card() || origin.is_word_card_deep() {
                Some("词卡释义")
            } else if origin == JobOrigin::Screenshot {
                if vision_used {
                    Some("截屏视觉直译")
                } else {
                    Some("截屏翻译")
                }
            } else {
                None
            };
            let is_wc = origin.is_word_card() || origin.is_word_card_deep();
            let popup_offline_hit = if origin.is_word_card() {
                self.popup_offline_dict.take()
            } else {
                self.popup_offline_dict = None;
                None
            };
            self.popup.set_favourite_state(self.popup_favourite);
            if is_wc {
                let popup_used_zh_offline = popup_offline_hit.as_ref().is_some_and(|off| {
                    let eff = if target_code.eq_ignore_ascii_case("auto") {
                        off.resolved_target.as_str()
                    } else {
                        target_code.as_str()
                    };
                    is_zh_cn_target(eff)
                });
                let final_wc = if let Some(ref off) = popup_offline_hit {
                    let eff = if target_code.eq_ignore_ascii_case("auto") {
                        off.resolved_target.as_str()
                    } else {
                        target_code.as_str()
                    };
                    let merged = merge_offline_and_ai_raw_for_target(
                        &source.text,
                        &off.entry,
                        &result.text,
                        eff,
                    );
                    let merged_rt = RichText::plain(merged);
                    if let Some(rid) = record_id {
                        let _ = self.history.update_record_result(rid, &merged_rt);
                    }
                    merged_rt
                } else {
                    result
                };
                let wc_badge = if popup_used_zh_offline {
                    format!("离线+AI · {popup_badge}")
                } else {
                    popup_badge
                };
                self.popup_last_badge = wc_badge.clone();
                self.popup
                    .complete(&final_wc, false, &wc_badge, has_segs, heading);
            } else {
                let display_result = self.format_regular_result(&result, false);
                self.popup.complete_with_raw(
                    &display_result,
                    &result.text,
                    false,
                    &popup_badge,
                    has_segs,
                    heading,
                );
            }
        }
    }

    fn handle_cloud_models_fetched(&mut self, req_id: u64, result: Result<Vec<String>, String>) {
        if req_id != self.cloud_models_seq {
            return;
        }
        match result {
            Ok(models) if models.is_empty() => {
                self.main_win.with_state(|s| {
                    s.cloud_fetching_models = false;
                    s.cloud_feedback = "接口未返回可用模型，请手动填写模型名称。".into();
                    s.cloud_feedback_error = true;
                });
            }
            Ok(models) => {
                let count = models.len();
                self.main_win.with_state(|s| {
                    s.cloud_fetching_models = false;
                    s.cloud_feedback = format!("已获取 {count} 个可用模型，请在列表中选择。");
                    s.cloud_feedback_error = false;
                });
                if let Some(current_model) = self.main_win.active_cloud_model_text() {
                    if let Some(chosen) = open_cloud_model_picker_dialog(
                        self.main_win.hwnd(),
                        &models,
                        &current_model,
                        self.palette,
                    ) {
                        self.main_win.set_cloud_model_text(&chosen);
                        self.main_win.with_state(|s| {
                            s.cloud_feedback =
                                format!("已选择模型：{chosen}，点击「保存配置」生效。");
                            s.cloud_feedback_error = false;
                        });
                    }
                }
            }
            Err(e) => {
                self.main_win.with_state(|s| {
                    s.cloud_fetching_models = false;
                    s.cloud_feedback = e;
                    s.cloud_feedback_error = true;
                });
            }
        }
    }

    pub(super) fn start_update_check(&mut self, silent: bool) {
        if self.checking_update {
            return;
        }
        self.checking_update = true;
        if !silent {
            self.main_win.with_state(|s| s.checking_update = true);
        }
        let bridge = self.bridge.clone();
        let proxy_mode = ProxyMode::from_pref(&self.preferences.proxy_mode);
        let update_mirror = self.preferences.update_mirror.clone();
        let _ = thread::Builder::new().name("update-check".into()).spawn(move || {
            let res = updater::check_latest_release_with_options(
                DEFAULT_GITHUB_REPO,
                APP_VERSION,
                &update_mirror,
                proxy_mode,
            );
            bridge.send(AppEvent::UpdateChecked {
                result: res,
                silent,
            });
        });
    }

    pub(super) fn present_update_dialog(&mut self, info: ReleaseInfo) {
        let can_hot_swap = std::env::current_exe()
            .ok()
            .is_some_and(|p| updater::can_hot_swap_exe(&p));
        let owner = self.visible_modal_owner();
        let outcome = open_update_dialog(
            owner,
            APP_VERSION,
            &info,
            &self.preferences.update_mirror,
            can_hot_swap,
            self.palette,
        );
        match outcome {
            UpdateDialogOutcome::LaunchHotSwap(exe_path) => {
                match updater::launch_after_hot_swap(&exe_path) {
                    Ok(()) => self.shutdown(),
                    Err(e) => show_error(self.main_win.hwnd(), "重启更新失败", &e),
                }
            }
            UpdateDialogOutcome::LaunchInstaller(installer_path) => {
                match updater::launch_silent_installer(&installer_path) {
                    Ok(()) => self.shutdown(),
                    Err(e) => show_error(self.main_win.hwnd(), "启动安装包失败", &e),
                }
            }
            UpdateDialogOutcome::SkippedVersion(ver) => {
                self.preferences.skipped_update_version = ver;
                let _ = save_preferences(&self.preferences, None);
                self.pending_update = None;
                self.sync_main_view();
            }
            UpdateDialogOutcome::OpenedBrowser => {
                let _ = open_shell_target(&info.html_url);
            }
            UpdateDialogOutcome::Later => {}
        }
    }

    fn handle_update_checked(&mut self, result: Result<Option<ReleaseInfo>, String>, silent: bool) {
        self.checking_update = false;
        self.main_win.with_state(|s| s.checking_update = false);
        match result {
            Ok(None) => {
                self.preferences.last_update_check_epoch = updater::now_unix_secs();
                let _ = save_preferences(&self.preferences, None);
                self.pending_update = None;
                self.sync_main_view();
                if !silent {
                    let act = open_update_status_dialog(
                        self.main_win.hwnd(),
                        UpdateStatusKind::UpToDate,
                        APP_VERSION,
                        &self.preferences.update_mirror,
                        self.preferences.auto_check_updates,
                        self.palette,
                    );
                    if act == UpdateStatusAction::OpenReleases {
                        let url = format!("https://github.com/{DEFAULT_GITHUB_REPO}/releases");
                        let _ = open_shell_target(&url);
                    }
                }
            }
            Ok(Some(info)) => {
                self.preferences.last_update_check_epoch = updater::now_unix_secs();
                let _ = save_preferences(&self.preferences, None);
                if silent
                    && !self.preferences.skipped_update_version.is_empty()
                    && self.preferences.skipped_update_version == info.version
                {
                    return;
                }
                let ver = info.version.clone();
                self.pending_update = Some(info.clone());
                self.sync_main_view();
                if silent {
                    self.set_main_status(
                        &format!(
                            "发现新版本 v{ver}，点击右上角「新版 v{ver}」可一键在线更新。"
                        ),
                        false,
                        true,
                    );
                } else {
                    if self.preferences.skipped_update_version == ver {
                        self.preferences.skipped_update_version.clear();
                        let _ = save_preferences(&self.preferences, None);
                    }
                    self.present_update_dialog(info);
                }
            }
            Err(err) => {
                if !silent {
                    let act = open_update_status_dialog(
                        self.main_win.hwnd(),
                        UpdateStatusKind::CheckFailed(err),
                        APP_VERSION,
                        &self.preferences.update_mirror,
                        self.preferences.auto_check_updates,
                        self.palette,
                    );
                    match act {
                        UpdateStatusAction::Retry => self.start_update_check(false),
                        UpdateStatusAction::OpenReleases => {
                            let url = format!("https://github.com/{DEFAULT_GITHUB_REPO}/releases");
                            let _ = open_shell_target(&url);
                        }
                        UpdateStatusAction::Close => {}
                    }
                }
            }
        }
    }
}
