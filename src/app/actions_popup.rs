//! SelectionPopup, Spotlight, SnipPin, QuickBar, Tray, Hotkey, and Mouse action handlers.

use crate::app::image_jobs::ImageInput;
use crate::app::types::{
    apply_quick_bar_placement_to_preferences, ActiveJob, ActiveOfflineDict, App, JobOrigin,
    PendingPopupTrigger, QuickAction, SpeakingRole, WordCardSnapshot, TIMER_IDLE_UNLOAD,
    TIMER_POPUP_COPY_FEEDBACK, TIMER_POPUP_SRC_COPY_FEEDBACK, TIMER_SPOTLIGHT_COPY_FEEDBACK,
};
use crate::app::workers::{spawn_compare_worker, TranslateJob, WorkerCmd};
use crate::core::config::{save_preferences, ModelProfile};
use crate::core::glossary::Glossary;
use crate::core::languages::{is_single_word, is_word, language_label, resolve_target};
use crate::core::offline_dict::{self, offline_entry_to_tagged_raw};
use crate::core::prompt::{
    build_word_card_prompt_template, build_word_deep_prompt_template, PolishMode,
};
use crate::core::rich_text::RichText;
use crate::platform::clipboard::{
    any_modifier_key_down, copy_formatted_text, should_allow_silent_clipboard_fallback,
};
use crate::platform::fullscreen::is_foreground_fullscreen;
use crate::platform::hotkeys::HotkeyAction;
use crate::platform::mouse_hook::{is_drag_ocr_excluded_target, MouseEvent};
use crate::platform::screenshot::{capture_region_bgra, effective_dpi_for_rect};
use crate::platform::theme::{application_name, monitor_at, open_shell_target};
use crate::platform::tray::{TrayEvent, TrayQuickEvent};
use crate::platform::uia::should_skip_rich_upgrade;
use crate::ui::dialogs::{
    open_aligned_reading, open_compare_dialog_with_preview, open_source_editor, CompareUpdate,
};
use crate::ui::main_window::{MainAction, SettingsSection};
use crate::ui::overlay::OverlayCaptureKind;
use crate::ui::popup::PopupAction;
use crate::ui::quick_bar::QuickBarEvent;
use crate::ui::snip_pin::{copy_bgra_to_clipboard, SnipPinEvent};
use crate::ui::spotlight::SpotlightEvent;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, KillTimer, SetTimer, WindowFromPoint};

impl App {
    pub(super) fn toggle_spotlight(&mut self) {
        let target = self.target_code.clone();
        let recent = self.preferences.recent_target_languages.clone();
        let shown = self.spotlight.toggle(None, &target, &recent, self.palette);
        if !shown {
            self.cancel_spotlight_job();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_popup_translation(
        &mut self,
        source: RichText,
        source_hwnd: isize,
        anchor: POINT,
        origin: JobOrigin,
        dismiss_on_focus_loss: bool,
        target_override: Option<String>,
    ) {
        self.start_popup_translation_ex(
            source,
            source_hwnd,
            anchor,
            origin,
            dismiss_on_focus_loss,
            target_override,
            false,
            false,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_popup_translation_ex(
        &mut self,
        source: RichText,
        source_hwnd: isize,
        anchor: POINT,
        origin: JobOrigin,
        dismiss_on_focus_loss: bool,
        target_override: Option<String>,
        force_refresh: bool,
        preserve_wc_stack: bool,
    ) {
        self.cancel_popup_job();
        if !preserve_wc_stack {
            self.popup_word_card_stack.clear();
        }
        let (id, cancel) = self.alloc_job();
        self.popup_job = Some(ActiveJob {
            id,
            cancel: cancel.clone(),
        });
        self.popup_segments.clear();
        self.popup_record_id = None;
        self.popup_favourite = false;
        self.popup_last_badge.clear();
        let effective_target = target_override.unwrap_or_else(|| self.target_code.clone());
        let resolved_target = resolve_target(&source.text, &effective_target)
            .unwrap_or_else(|_| effective_target.clone());
        self.popup_offline_dict = if origin.is_word_card() {
            offline_dict::lookup(&source.text).map(|entry| ActiveOfflineDict {
                entry,
                resolved_target: resolved_target.clone(),
            })
        } else {
            None
        };
        if matches!(
            self.speaking_role,
            SpeakingRole::PopupTranslation | SpeakingRole::PopupSource
        ) {
            self.set_speaking_role(SpeakingRole::None);
        } else {
            self.popup.set_speaking_state(false);
        }
        self.popup_is_screenshot = origin == JobOrigin::Screenshot;

        if !origin.is_word_card() && !origin.is_word_card_deep() {
            self.remember_context(&source.text);
        }

        let heading_owned: String;
        let heading: &str = match origin {
            JobOrigin::Screenshot => "截屏翻译",
            JobOrigin::PopupWordCard | JobOrigin::PopupWordCardDeep => "词卡释义",
            JobOrigin::Replace => "原地替换",
            JobOrigin::PopupPolish(pm) => {
                heading_owned = format!("润色 · {}", pm.label());
                &heading_owned
            }
            _ => "译文",
        };
        let status_owned: String;
        let status: &str = if let Some(pm) = origin.polish_mode() {
            status_owned = format!("正在{}…", pm.label());
            &status_owned
        } else if origin.is_word_card() {
            "正在生成词卡…"
        } else if origin == JobOrigin::Replace {
            "正在翻译并原地替换…"
        } else {
            "正在翻译…"
        };
        self.popup.start_card(
            source.clone(),
            source_hwnd,
            anchor.x,
            anchor.y,
            heading,
            status,
            origin == JobOrigin::Screenshot,
            dismiss_on_focus_loss,
        );
        if origin.polish_mode().is_none() {
            self.popup.set_target_code(&effective_target);
        }
        if origin.is_word_card() {
            self.popup
                .set_word_card_mode(true, !self.popup_word_card_stack.is_empty());
            if let Some(ref off) = self.popup_offline_dict {
                if off.is_zh_cn() {
                    let off_raw = offline_entry_to_tagged_raw(&source.text, &off.entry);
                    self.popup.update_progress(
                        &RichText::plain(off_raw),
                        "离线权威词典 · AI 正在补全语境释义与例句…",
                    );
                }
            }
        }
        if origin == JobOrigin::Replace {
            self.pending_replace = Some((id, source_hwnd, anchor));
        }

        let profile = self.profiles.current();
        let effective_tpl = if origin.is_word_card() {
            let ctx = self.context_for_word(&source.text);
            Some(build_word_card_prompt_template(ctx.as_deref()))
        } else {
            self.effective_prompt(profile.settings.prompt_template.as_deref())
        };
        self.worker.send(WorkerCmd::Translate(TranslateJob {
            id,
            origin,
            source,
            target_code: effective_target,
            glossary: Arc::clone(&self.glossary),
            prompt_template: effective_tpl,
            deep_base: None,
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            use_cache: self.preferences.cache_enabled && !force_refresh,
            save_history: self.preferences.history_enabled,
            tm_enabled: self.preferences.tm_enabled
                && !origin.is_word_card()
                && !origin.is_word_card_deep()
                && origin.polish_mode().is_none(),
            tone: self.preferences.tone.clone(),
            cancel,
        }));
    }

    pub(super) fn start_popup_word_card_deep(&mut self) {
        if !self.popup.is_word_card() {
            return;
        }
        let sel = self.popup.selection();
        let base_raw = self.popup.word_card_raw();
        if sel.text.trim().is_empty() || base_raw.trim().is_empty() {
            return;
        }
        let hint = self
            .popup
            .word_card_data()
            .map(|d| d.brief_summary())
            .filter(|s| !s.is_empty());
        self.cancel_popup_job();
        let (id, cancel) = self.alloc_job();
        self.popup_job = Some(ActiveJob {
            id,
            cancel: cancel.clone(),
        });
        self.popup
            .set_word_card_deep_loading(true, "正在深度解析词根与近义辨析…");

        let profile = self.profiles.current();
        let target_code = self.popup.target_code();
        self.worker.send(WorkerCmd::Translate(TranslateJob {
            id,
            origin: JobOrigin::PopupWordCardDeep,
            source: sel,
            target_code,
            glossary: Arc::new(Glossary::default()),
            prompt_template: Some(build_word_deep_prompt_template(hint.as_deref())),
            deep_base: Some((base_raw, self.popup_record_id)),
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            use_cache: false,
            save_history: self.preferences.history_enabled,
            tm_enabled: false,
            tone: self.preferences.tone.clone(),
            cancel,
        }));
    }

    pub(super) fn handle_popup_action(&mut self, act: PopupAction) {
        match act {
            PopupAction::TriggerTranslate => {
                let sel = self.popup.selection();
                let src_hwnd = self.popup.source_hwnd();
                let anchor = self.popup.anchor();
                let from_clipboard = std::mem::take(&mut self.popup_badge_from_clipboard);
                if sel.text.trim().is_empty() {
                    self.popup.dismiss();
                    return;
                }
                let auto_wc = self.preferences.auto_word_card_on_single_word
                    && is_single_word(&sel.text);
                // Skip the expensive second UIA `upgrade_rich` roundtrip in 0ms when:
                // - selection already arrived via silent clipboard fallback (which includes CF_HTML),
                // - no source HWND exists,
                // - auto Word Card is triggered (word cards never need inline rich spans), or
                // - `should_skip_rich_upgrade` identifies a short single token / plain selection.
                if src_hwnd == 0
                    || from_clipboard
                    || auto_wc
                    || should_skip_rich_upgrade(&sel.text)
                {
                    self.pending_rich_trigger = None;
                    let origin = if auto_wc {
                        JobOrigin::PopupWordCard
                    } else {
                        JobOrigin::Popup
                    };
                    self.start_popup_translation(sel, src_hwnd, anchor, origin, true, None);
                    return;
                }
                // Upgrade selection with rich-text spans via UIA before starting translation
                let (job_id, _) = self.alloc_job();
                self.pending_rich_trigger = Some(PendingPopupTrigger {
                    job_id,
                    source_hwnd: src_hwnd,
                    anchor,
                });
                self.popup.start_card(
                    sel.clone(),
                    src_hwnd,
                    anchor.x,
                    anchor.y,
                    if auto_wc { "词卡释义" } else { "译文" },
                    if auto_wc { "正在准备词卡…" } else { "正在准备翻译…" },
                    false,
                    true,
                );
                if auto_wc {
                    self.popup.set_word_card_mode(true, false);
                }
                self.uia
                    .upgrade_rich(job_id, src_hwnd, anchor.x, anchor.y, sel);
            }
            PopupAction::TriggerDragOcr(rect) => {
                let anchor = self.popup.anchor();
                self.popup_badge_from_clipboard = false;
                self.popup.dismiss();
                unsafe {
                    let _ = DwmFlush();
                }
                match capture_region_bgra(rect) {
                    Ok((width, height, bgra)) => {
                        let dpi = effective_dpi_for_rect(rect);
                        self.start_popup_image_translation(
                            ImageInput::Bgra {
                                width,
                                height,
                                bgra,
                            },
                            anchor,
                            dpi,
                        );
                    }
                    Err(e) => {
                        self.show_popup_error_card(anchor, "识图翻译", e);
                    }
                }
            }
            PopupAction::ChangeTarget(code) => {
                self.preferences.record_recent_target_language(&code);
                let _ = save_preferences(&self.preferences, None);
                let recent = self.preferences.recent_target_languages.clone();
                self.popup.set_target_code(&code);
                self.popup.set_recent_target_languages(recent.clone());
                self.main_win.with_state(|s| {
                    s.recent_target_languages = recent.clone();
                    s.preferences.recent_target_languages = recent;
                });
                let sel = self.popup.selection();
                if !sel.text.trim().is_empty() {
                    let src_hwnd = self.popup.source_hwnd();
                    let anchor = self.popup.anchor();
                    let was_wc = self.popup.is_word_card();
                    let origin = if was_wc {
                        JobOrigin::PopupWordCard
                    } else if self.popup_is_screenshot {
                        JobOrigin::Screenshot
                    } else {
                        JobOrigin::Popup
                    };
                    self.start_popup_translation_ex(
                        sel,
                        src_hwnd,
                        anchor,
                        origin,
                        false,
                        Some(code),
                        false,
                        was_wc,
                    );
                }
            }
            PopupAction::CopySource => {
                let sel = self.popup.selection();
                if !sel.text.is_empty()
                    && copy_formatted_text(self.popup.hwnd(), &sel).is_ok()
                {
                    self.popup.set_source_copied_feedback(true);
                    unsafe {
                        let _ = SetTimer(
                            self.main_win.hwnd(),
                            TIMER_POPUP_SRC_COPY_FEEDBACK,
                            1600,
                            None,
                        );
                    }
                }
            }
            PopupAction::Copy => {
                let res = self.popup.result();
                if !res.text.is_empty()
                    && copy_formatted_text(self.popup.hwnd(), &res).is_ok()
                {
                    self.popup.set_copied_feedback(true);
                    unsafe {
                        let _ = SetTimer(
                            self.main_win.hwnd(),
                            TIMER_POPUP_COPY_FEEDBACK,
                            1600,
                            None,
                        );
                    }
                }
            }
            PopupAction::Close => {
                self.cancel_popup_job();
                self.popup_word_card_stack.clear();
                self.speech.stop();
                self.set_speaking_role(SpeakingRole::None);
                self.popup.dismiss();
            }
            PopupAction::BadgeAutoDismissed => {}
            PopupAction::Cancel => {
                self.cancel_popup_job();
                self.popup.set_cancelled();
            }
            PopupAction::EditSource => {
                let sel = self.popup.selection();
                let src_hwnd = self.popup.source_hwnd();
                let anchor = self.popup.anchor();
                if let Some(edited) =
                    open_source_editor(self.visible_modal_owner(), &sel.text, self.palette)
                {
                    self.start_popup_translation(
                        RichText::plain(edited),
                        src_hwnd,
                        anchor,
                        JobOrigin::Popup,
                        false,
                        Some(self.popup.target_code()),
                    );
                }
            }
            PopupAction::WordCard => {
                let sel = self.popup.selection();
                let src_hwnd = self.popup.source_hwnd();
                let anchor = self.popup.anchor();
                if is_word(&sel.text) {
                    self.start_popup_translation(
                        sel,
                        src_hwnd,
                        anchor,
                        JobOrigin::PopupWordCard,
                        false,
                        Some(self.popup.target_code()),
                    );
                }
            }
            PopupAction::BackToTranslation => {
                let sel = self.popup.selection();
                if !sel.text.trim().is_empty() {
                    let src_hwnd = self.popup.source_hwnd();
                    let anchor = self.popup.anchor();
                    self.start_popup_translation(
                        sel,
                        src_hwnd,
                        anchor,
                        JobOrigin::Popup,
                        false,
                        Some(self.popup.target_code()),
                    );
                }
            }
            PopupAction::WordCardDeep => {
                self.start_popup_word_card_deep();
            }
            PopupAction::WordCardRefresh => {
                let sel = self.popup.selection();
                if !sel.text.trim().is_empty() {
                    let src_hwnd = self.popup.source_hwnd();
                    let anchor = self.popup.anchor();
                    self.start_popup_translation_ex(
                        sel,
                        src_hwnd,
                        anchor,
                        JobOrigin::PopupWordCard,
                        false,
                        Some(self.popup.target_code()),
                        true,
                        true,
                    );
                }
            }
            PopupAction::WordCardDrill(term) => {
                let clean = term.trim();
                if clean.is_empty() {
                    return;
                }
                let cur_raw = self.popup.word_card_raw();
                if !cur_raw.is_empty() {
                    if self.popup_word_card_stack.len() >= 16 {
                        self.popup_word_card_stack.remove(0);
                    }
                    self.popup_word_card_stack.push(WordCardSnapshot {
                        selection: self.popup.selection(),
                        raw_result: cur_raw,
                        target_code: self.popup.target_code(),
                        record_id: self.popup_record_id,
                        favourite: self.popup_favourite,
                        badge: self.popup_last_badge.clone(),
                    });
                }
                let src_hwnd = self.popup.source_hwnd();
                let anchor = self.popup.anchor();
                let target = self.popup.target_code();
                self.start_popup_translation_ex(
                    RichText::plain(clean),
                    src_hwnd,
                    anchor,
                    JobOrigin::PopupWordCard,
                    false,
                    Some(target),
                    false,
                    true,
                );
            }
            PopupAction::WordCardBack => {
                let Some(snap) = self.popup_word_card_stack.pop() else {
                    self.popup.set_word_card_can_back(false);
                    return;
                };
                self.cancel_popup_job();
                let src_hwnd = self.popup.source_hwnd();
                let anchor = self.popup.anchor();
                let can_back = !self.popup_word_card_stack.is_empty();
                self.popup_record_id = snap.record_id;
                self.popup_favourite = snap.favourite;
                self.popup_last_badge = snap.badge.clone();
                self.popup.set_target_code(&snap.target_code);
                self.popup.start_card(
                    snap.selection,
                    src_hwnd,
                    anchor.x,
                    anchor.y,
                    "词卡释义",
                    "",
                    false,
                    false,
                );
                self.popup.set_word_card_mode(true, can_back);
                self.popup.set_favourite_state(snap.favourite);
                self.popup.complete(
                    &RichText::plain(snap.raw_result),
                    false,
                    &snap.badge,
                    false,
                    Some("词卡释义"),
                );
            }
            PopupAction::SpeakText(text) => {
                let clean = text.trim();
                if !clean.is_empty() {
                    self.speech_used_in_session.set(true);
                    self.speech.speak(clean);
                    self.set_speaking_role(SpeakingRole::PopupTranslation);
                }
            }
            PopupAction::AlignedReading => {
                if !self.popup_segments.is_empty() {
                    open_aligned_reading(
                        self.visible_modal_owner(),
                        &self.popup_segments,
                        self.palette,
                    );
                }
            }
            PopupAction::ToggleFavourite => {
                if let Some(rid) = self.popup_record_id {
                    let next = !self.popup_favourite;
                    if self.history.set_favourite(rid, next).is_ok() {
                        self.popup_favourite = next;
                        self.popup.set_favourite_state(next);
                        self.refresh_live_counts();
                    }
                }
            }
            PopupAction::ToggleSpeech => {
                let speak_txt = if self.popup.is_word_card() {
                    self.popup
                        .word_card_data()
                        .map(|d| d.headword)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| self.popup.selection().text)
                } else {
                    self.popup.result().text
                };
                self.toggle_speech_for(SpeakingRole::PopupTranslation, &speak_txt, None);
            }
            PopupAction::ToggleSpeakSource => {
                let src = self.popup.selection().text;
                self.toggle_speech_for(SpeakingRole::PopupSource, &src, None);
            }
            PopupAction::CompareReview => {
                self.open_compare_review(true);
            }
            PopupAction::Polish(code) => {
                let sel = self.popup.selection();
                if !sel.text.trim().is_empty() {
                    let mode = PolishMode::from_code(&code);
                    let src_hwnd = self.popup.source_hwnd();
                    let anchor = self.popup.anchor();
                    self.start_popup_translation(
                        sel,
                        src_hwnd,
                        anchor,
                        JobOrigin::PopupPolish(mode),
                        false,
                        Some(format!("polish:{}", mode.code())),
                    );
                }
            }
            PopupAction::OpenExternalUrl(url) => {
                let _ = open_shell_target(&url);
            }
            PopupAction::PreviewCopyText(text) => {
                if !text.is_empty()
                    && copy_formatted_text(self.popup.hwnd(), &RichText::plain(&text)).is_ok()
                {
                    self.popup.set_copied_feedback(true);
                    unsafe {
                        let _ = SetTimer(
                            self.main_win.hwnd(),
                            TIMER_POPUP_COPY_FEEDBACK,
                            1600,
                            None,
                        );
                    }
                }
            }
        }
    }

    pub(super) fn handle_spotlight_event(&mut self, ev: SpotlightEvent) {
        match ev {
            SpotlightEvent::Translate { text, target } => {
                let clean = text.trim();
                if clean.is_empty() {
                    return;
                }
                self.cancel_spotlight_job();
                let (id, cancel) = self.alloc_job();
                self.spotlight_job = Some(ActiveJob {
                    id,
                    cancel: cancel.clone(),
                });
                self.remember_context(clean);
                self.spotlight.set_loading("正在翻译…");

                let profile = self.profiles.current();
                let effective_tpl =
                    self.effective_prompt(profile.settings.prompt_template.as_deref());
                self.worker.send(WorkerCmd::Translate(TranslateJob {
                    id,
                    origin: JobOrigin::Spotlight,
                    source: RichText::plain(clean),
                    target_code: target,
                    glossary: Arc::clone(&self.glossary),
                    prompt_template: effective_tpl,
                    deep_base: None,
                    model_settings: profile.settings,
                    inference_device: profile.inference_device,
                    use_cache: self.preferences.cache_enabled,
                    save_history: self.preferences.history_enabled,
                    tm_enabled: self.preferences.tm_enabled,
                    tone: self.preferences.tone.clone(),
                    cancel,
                }));
            }
            SpotlightEvent::Cancel => {
                self.cancel_spotlight_job();
            }
            SpotlightEvent::TargetChanged(code) => {
                self.preferences.record_recent_target_language(&code);
                let _ = save_preferences(&self.preferences, None);
                let recent = self.preferences.recent_target_languages.clone();
                self.popup.set_recent_target_languages(recent.clone());
                self.main_win.with_state(|s| {
                    s.recent_target_languages = recent.clone();
                    s.preferences.recent_target_languages = recent;
                });
            }
            SpotlightEvent::CopyResult(rich) => {
                if !rich.text.is_empty()
                    && copy_formatted_text(self.spotlight.hwnd(), &RichText::plain(&rich.text))
                        .is_ok()
                {
                    self.spotlight.set_copied_feedback(true);
                    unsafe {
                        let _ = SetTimer(
                            self.main_win.hwnd(),
                            TIMER_SPOTLIGHT_COPY_FEEDBACK,
                            1600,
                            None,
                        );
                    }
                }
            }
            SpotlightEvent::PinToDesktop {
                source,
                result,
                target,
            } => {
                self.cancel_spotlight_job();
                self.spotlight.hide();
                self.cancel_popup_job();
                self.popup_word_card_stack.clear();
                self.popup_segments.clear();
                self.popup_record_id = None;
                self.popup_favourite = false;
                if matches!(
                    self.speaking_role,
                    SpeakingRole::PopupTranslation | SpeakingRole::PopupSource
                ) {
                    self.set_speaking_role(SpeakingRole::None);
                }
                self.popup_is_screenshot = false;
                self.popup_last_badge = "已固定".into();
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                self.popup.start_card(
                    RichText::plain(&source),
                    0,
                    pt.x,
                    pt.y,
                    "译文",
                    "",
                    false,
                    false,
                );
                self.popup.set_target_code(&target);
                self.popup.set_favourite_state(false);
                self.popup.set_speaking_state(false);
                self.popup.set_pinned(true);
                let display = self.format_regular_result(&result, false);
                self.popup.complete_with_raw(
                    &display,
                    &result.text,
                    false,
                    "已固定",
                    false,
                    Some("译文"),
                );
            }
            SpotlightEvent::OpenInMain {
                source,
                result,
                target,
            } => {
                self.cancel_spotlight_job();
                self.spotlight.hide();
                self.cancel_main_job();
                self.main_source = RichText::plain(&source);
                self.main_result = RichText::plain(&result.text);
                self.main_last_target = target.clone();
                self.main_segments.clear();
                self.main_record_id = None;
                self.main_favourite = false;
                self.main_is_polish = false;
                self.main_is_word_card = false;
                self.reset_main_result_preview();
                self.main_win.set_source_text(&source);
                self.main_win.set_result_compact(false);
                let display = self.format_regular_result(&self.main_result, false);
                self.main_win.set_result_rich(&display);
                let lang_name = language_label(&target).unwrap_or("译文");
                let has_res = !self.main_result.text.is_empty();
                self.main_win.with_state(|s| {
                    s.settings_open = false;
                    s.translating = false;
                    s.has_result = has_res;
                    s.has_segments = false;
                    s.is_polish_result = false;
                    s.result_can_preview = has_res;
                    s.is_favourite = false;
                    s.result_badge = format!("{lang_name} · 聚光灯");
                    s.status_text = "已从聚光灯快译载入。".into();
                    s.status_is_error = false;
                    s.status_is_success = true;
                });
                let final_raw = self.main_result.text.clone();
                self.maybe_auto_preview_main_result(&final_raw, false);
                self.show_main_window();
            }
            SpotlightEvent::OpenWordCard { word, target } => {
                self.cancel_spotlight_job();
                self.spotlight.hide();
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                self.start_popup_translation(
                    RichText::plain(word),
                    0,
                    pt,
                    JobOrigin::PopupWordCard,
                    false,
                    Some(target),
                );
            }
            SpotlightEvent::ToggleSpeak { text } => {
                self.toggle_speech_for(SpeakingRole::SpotlightTranslation, &text, None);
            }
            SpotlightEvent::ToggleSpeakSource { text } => {
                self.toggle_speech_for(SpeakingRole::SpotlightSource, &text, None);
            }
            SpotlightEvent::OpenExternalUrl(url) => {
                let _ = open_shell_target(&url);
            }
            SpotlightEvent::PreviewCopyText(text) => {
                if !text.is_empty()
                    && copy_formatted_text(self.spotlight.hwnd(), &RichText::plain(&text)).is_ok()
                {
                    self.spotlight.set_copied_feedback(true);
                }
            }
            SpotlightEvent::Hidden => {
                self.cancel_spotlight_job();
                if matches!(
                    self.speaking_role,
                    SpeakingRole::SpotlightTranslation | SpeakingRole::SpotlightSource
                ) {
                    self.speech.stop();
                    self.set_speaking_role(SpeakingRole::None);
                }
            }
        }
    }

    pub(super) fn handle_snip_pin_event(&mut self, ev: SnipPinEvent) {
        match ev {
            SnipPinEvent::CopyImage(img) => {
                if let Err(e) = copy_bgra_to_clipboard(self.main_win.hwnd(), &img) {
                    self.set_main_status(&e, true, false);
                }
            }
            SnipPinEvent::OcrTranslate(img) => {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                let dpi = monitor_at(pt.x, pt.y).dpi;
                self.start_popup_image_translation(ImageInput::Pinned(img), pt, dpi);
            }
            SnipPinEvent::OcrCopy(img) => {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                self.start_popup_ocr_copy_image(img, pt);
            }
            SnipPinEvent::OcrFormula(img) => {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                self.start_popup_formula_ocr(ImageInput::Pinned(img), pt);
            }
            SnipPinEvent::Closed(_hwnd_id) => {}
        }
    }

    pub(super) fn handle_quick_bar_event(&mut self, ev: QuickBarEvent) {
        match ev {
            QuickBarEvent::Action(act) => {
                self.dispatch_quick_action(QuickAction::from_quick_bar(act));
            }
            QuickBarEvent::PlacementChanged(placement) => {
                apply_quick_bar_placement_to_preferences(&mut self.preferences, &placement);
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
            }
            QuickBarEvent::HideRequested => {
                self.set_quick_bar_enabled(false);
            }
            QuickBarEvent::OpenSettings => {
                self.main_win.open_settings(SettingsSection::Interaction);
                self.show_main_window();
            }
        }
    }

    pub(super) fn handle_tray_quick_event(&mut self, ev: TrayQuickEvent) {
        match ev {
            TrayQuickEvent::LeftClick => {
                let code = self.preferences.tray_left_click.clone();
                self.dispatch_quick_action_code(&code);
            }
            TrayQuickEvent::MiddleClick => {
                let code = self.preferences.tray_middle_click.clone();
                self.dispatch_quick_action_code(&code);
            }
            TrayQuickEvent::OcrFormula => {
                self.begin_screenshot_for_kind(false, OverlayCaptureKind::OcrFormula);
            }
            TrayQuickEvent::ToggleQuickBar => {
                self.set_quick_bar_enabled(!self.preferences.quick_bar_enabled);
            }
        }
    }

    pub(super) fn handle_tray_event(&mut self, ev: TrayEvent) {
        match ev {
            TrayEvent::Open => self.dispatch_quick_action(QuickAction::OpenMain),
            TrayEvent::Spotlight => self.toggle_spotlight(),
            TrayEvent::Screenshot => self.begin_screenshot(false, false),
            TrayEvent::OcrOnly => self.begin_screenshot(false, true),
            TrayEvent::OpenVocab => {
                let owner = self.visible_modal_owner();
                self.open_vocab_review(owner);
            }
            TrayEvent::ToggleSelectionEnabled => {
                self.handle_main_action(MainAction::TogglePopupEnabled);
            }
            TrayEvent::ToggleStartup => self.handle_main_action(MainAction::ToggleStartup),
            TrayEvent::Exit => self.shutdown(),
        }
    }

    pub(super) fn handle_hotkey_event(&mut self, ev: HotkeyAction) {
        match ev {
            HotkeyAction::Spotlight { .. } => self.toggle_spotlight(),
            HotkeyAction::Screenshot => self.begin_screenshot(false, false),
            HotkeyAction::OcrOnly => self.begin_screenshot(false, true),
            HotkeyAction::Selection { text, x, y } => {
                let origin = if self.preferences.auto_word_card_on_single_word
                    && is_single_word(&text.text)
                {
                    JobOrigin::PopupWordCard
                } else {
                    JobOrigin::Popup
                };
                self.start_popup_translation(
                    text,
                    0,
                    POINT { x, y },
                    origin,
                    false,
                    None,
                );
            }
            HotkeyAction::SelectionError { message, x, y } => {
                self.show_popup_error_card(POINT { x, y }, "划词翻译", message);
            }
            HotkeyAction::ReplaceSelection {
                text,
                target_hwnd,
                x,
                y,
            } => {
                self.start_popup_translation(
                    text,
                    target_hwnd,
                    POINT { x, y },
                    JobOrigin::Replace,
                    false,
                    None,
                );
            }
            HotkeyAction::ReplaceError { message, x, y } => {
                self.show_popup_error_card(POINT { x, y }, "原地翻译替换", message);
            }
        }
    }

    pub(super) fn handle_mouse_event(&mut self, ev: MouseEvent) {
        match ev {
            MouseEvent::Press { serial, x, y } => {
                self.latest_mouse_serial = serial;
                self.uia_hover_probe_serial = None;
                self.uia.note_serial(serial);
                // Gate `WindowFromPoint` behind visibility & fast rect checks so idle clicks
                // never issue a synchronous cross-window hit-test Win32 syscall.
                if self.popup.is_visible()
                    && !self.popup.is_pinned()
                    && !self.popup.is_dragging()
                    && self.popup.dismiss_on_focus_loss()
                    && !self.popup.contains_point(x, y)
                    && !self.snip_pins.contains_point(x, y)
                    && !self.quick_bar_contains_point(x, y)
                {
                    let pt_hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
                    if !self.popup.contains_hwnd(pt_hwnd)
                        && !self.snip_pins.contains_hwnd(pt_hwnd)
                        && !self.spotlight.contains_hwnd(pt_hwnd)
                        && !self.quick_bar_contains_hwnd(pt_hwnd)
                    {
                        self.cancel_popup_job();
                        self.popup.dismiss();
                    }
                }
            }
            MouseEvent::Gesture {
                serial,
                hwnd,
                x,
                y,
                drag_rect,
            } => {
                self.latest_mouse_serial = serial;
                self.uia_hover_probe_serial = None;
                if !self.preferences.popup_enabled {
                    return;
                }
                let app_name = application_name(HWND(hwnd as _));
                if !app_name.is_empty() && self.interaction.shortcut_only.contains(&app_name) {
                    return;
                }
                let is_fullscreen = is_foreground_fullscreen(&self.own_window_hwnds());
                let clipboard_fallback_allowed = should_allow_silent_clipboard_fallback(
                    self.preferences.uia_clipboard_fallback,
                    &app_name,
                    &self.interaction.shortcut_only,
                    is_fullscreen,
                    false,
                    any_modifier_key_down(),
                );
                let drag_ocr_allowed = self.preferences.drag_ocr_badge_enabled
                    && !is_fullscreen
                    && !is_drag_ocr_excluded_target(HWND(hwnd as _), POINT { x, y }, &app_name);
                self.uia_hover_probe_serial = Some(serial);
                self.sync_popup_mouse_dispatch();
                self.uia.probe_hover(
                    serial,
                    hwnd,
                    x,
                    y,
                    drag_rect,
                    clipboard_fallback_allowed,
                    drag_ocr_allowed,
                    (!app_name.is_empty()).then_some(app_name),
                );
            }
        }
    }

    pub(super) fn open_compare_review(&mut self, from_popup: bool) {
        let (source_text, primary_result, target_code) = if from_popup {
            (
                self.popup.selection().text,
                self.popup.result().text,
                self.popup.target_code(),
            )
        } else {
            let src = if self.main_source.text.trim().is_empty() {
                self.main_win.get_source_text()
            } else {
                self.main_source.text.clone()
            };
            (src, self.main_result.text.clone(), self.target_code.clone())
        };
        if source_text.trim().is_empty() || primary_result.trim().is_empty() {
            self.set_main_status("请先完成一次翻译后再进行多引擎复核。", true, false);
            return;
        }

        let all_profiles = self.profiles.names();
        let active_name = self.profiles.active_name();
        let mut profiles_map: HashMap<String, ModelProfile> = HashMap::new();
        for name in &all_profiles {
            if let Ok(p) = self.profiles.get(name) {
                profiles_map.insert(name.clone(), p);
            }
        }
        let initial_review_profile = if !self.preferences.review_profile.is_empty()
            && all_profiles.contains(&self.preferences.review_profile)
        {
            self.preferences.review_profile.clone()
        } else {
            all_profiles
                .iter()
                .find(|n| **n != active_name)
                .cloned()
                .unwrap_or_else(|| active_name.clone())
        };

        let profiles_arc = Arc::new(profiles_map);
        let cloud_pool = Arc::clone(&self.cloud_pool);
        let local_engine = Arc::clone(&self.engine);
        let glossary = Arc::clone(&self.glossary);
        let tone = self.preferences.tone.clone();
        let src_rt = RichText::plain(source_text.clone());
        let last_selected = Arc::new(Mutex::new(initial_review_profile.clone()));
        let last_selected_cb = Arc::clone(&last_selected);

        let owner = self.visible_modal_owner();

        self.compare_review_open = true;
        unsafe {
            let _ = KillTimer(self.main_win.hwnd(), TIMER_IDLE_UNLOAD);
        }
        let adopted = open_compare_dialog_with_preview(
            owner,
            &source_text,
            &active_name,
            &primary_result,
            &all_profiles,
            &initial_review_profile,
            self.palette,
            self.display.clone(),
            Some((
                self.webview_env_hub.clone(),
                Arc::clone(&self.preview_asset_resolver),
            )),
            move |profile_name, cancel, tx| {
                if let Ok(mut g) = last_selected_cb.lock() {
                    *g = profile_name.clone();
                }
                let Some(profile) = profiles_arc.get(&profile_name).cloned() else {
                    let _ = tx.send(CompareUpdate::Error(format!("未找到配置：{profile_name}")));
                    return;
                };
                spawn_compare_worker(
                    profile,
                    Arc::clone(&cloud_pool),
                    Arc::clone(&local_engine),
                    Arc::clone(&glossary),
                    tone.clone(),
                    src_rt.clone(),
                    target_code.clone(),
                    cancel,
                    tx,
                );
            },
        );

        // Restore active local engine model preference if compare switched local models
        self.compare_review_open = false;
        let cur_profile = self.profiles.current();
        self.engine.set_model(cur_profile.settings.model_path);
        self.engine.set_preference(&cur_profile.inference_device);
        self.arm_idle_timer();

        // Persist user's preferred review profile when switched to another profile
        if let Ok(chosen) = last_selected.lock() {
            if !chosen.is_empty()
                && *chosen != active_name
                && *chosen != self.preferences.review_profile
            {
                self.preferences.review_profile = chosen.clone();
                let _ = save_preferences(&self.preferences, None);
            }
        }

        if let Some(adopted_text) = adopted {
            let rt = RichText::plain(adopted_text);
            if from_popup {
                let _ = copy_formatted_text(self.popup.hwnd(), &rt);
                let display = self.format_regular_result(&rt, false);
                self.popup.complete_with_raw(
                    &display,
                    &rt.text,
                    false,
                    "已采用复核",
                    false,
                    None,
                );
            } else {
                self.main_is_polish = false;
                self.main_is_word_card = false;
                self.reset_main_result_preview();
                self.main_result = rt.clone();
                let display = self.format_regular_result(&rt, false);
                self.main_win.set_result_compact(false);
                self.main_win.set_result_rich(&display);
                self.main_win.with_state(|s| {
                    s.has_result = !rt.text.is_empty();
                    s.result_can_preview = !rt.text.is_empty();
                    s.is_polish_result = false;
                    s.result_badge = "已采用复核译文".into();
                    s.status_text = "已采用复核译文。".into();
                    s.status_is_error = false;
                    s.status_is_success = true;
                });
                self.maybe_auto_preview_main_result(&rt.text, false);
            }
        }
    }
}
