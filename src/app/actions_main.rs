//! Main window action handlers: exhaustive `handle_main_action` dispatcher
//! delegating to focused workspace, model/profile/cloud, and settings domain methods.

use crate::app::types::{
    apply_quick_bar_placement_to_preferences, parse_quick_action, resolve_dark_mode, ActiveJob,
    ActiveOfflineDict, App, AppEvent, JobOrigin, SpeakingRole, TIMER_GEOM_SAVE,
    TIMER_MAIN_COPY_FEEDBACK,
};
use crate::app::workers::{DocJob, TranslateJob, WorkerCmd};
use crate::core::backend::VisionMode;
use crate::core::cloud::{cloud_models_url, fetch_cloud_models_with_client, reset_endpoint_caps};
use crate::core::config::{
    save_display_settings, save_glossary, save_interaction_settings, save_preferences,
    validate_cloud_settings, ModelSettings,
};
use crate::core::doc_file::{default_output_path, DocFileFormat, DocOutputMode};
use crate::core::glossary::Glossary;
use crate::core::history::HistoryRecord;
use crate::core::languages::{is_word, language_label, resolve_document_target, resolve_target};
use crate::core::markdown::has_complex_formula_or_table;
use crate::core::offline_dict::{self, offline_entry_to_tagged_raw};
use crate::core::word_card::format_word_card_rich;
use crate::core::prompt::{build_word_card_prompt_template, PolishMode, TranslationTone};
use crate::core::rich_text::RichText;
use crate::core::updater;
use crate::core::{CONTACT_EMAIL, PRODUCT_NAME};
use crate::platform::clipboard::copy_formatted_text;
use crate::platform::double_tap::{DoubleTapHook, DoubleTapModifier};
use crate::platform::screenshot::is_supported_image_file;
use crate::platform::theme::{open_shell_target, sync_app_theme_mode};
use crate::ui::dialogs::{
    confirm_yes_no, open_aligned_reading, open_glossary_dialog, open_history_dialog,
    open_interaction_dialog_with_spotlight, open_model_manager_dialog, open_profile_name_dialog,
    open_prompt_dialog, open_source_editor, open_speech_cloud_dialog, open_update_mirror_dialog,
    pick_gguf_file, pick_image_or_doc_file, show_error, show_info, SpeechCloudInput,
};
use crate::ui::main_window::MainAction;
use crate::ui::quick_bar::QuickBarPlacement;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use windows::Win32::UI::WindowsAndMessaging::SetTimer;

fn normalize_tray_action(code: &str, default_code: &'static str) -> &'static str {
    match code {
        "open" | "open_main" => "open",
        "screenshot" => "screenshot",
        "ocr_formula" => "ocr_formula",
        "pin_screenshot" => "pin_screenshot",
        "spotlight" => "spotlight",
        "ocr_only" => "ocr_only",
        _ => default_code,
    }
}

fn normalize_quick_trigger_action(code: &str, default_code: &'static str) -> &'static str {
    match code {
        "screenshot" => "screenshot",
        "ocr_formula" => "ocr_formula",
        "pin_screenshot" => "pin_screenshot",
        "spotlight" => "spotlight",
        _ => default_code,
    }
}

impl App {
    fn save_prefs_and_sync(&self) {
        let _ = save_preferences(&self.preferences, None);
        self.sync_main_view();
    }

    fn commit_profile_and_apply(
        &mut self,
        settings: ModelSettings,
        inference_device: &str,
        save_as: Option<&str>,
        reload_if_local: bool,
        report_error: bool,
    ) {
        match self.profiles.commit(settings, inference_device, save_as) {
            Ok(saved) => self.apply_profile_change(saved, reload_if_local),
            Err(e) if report_error => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
            Err(_) => {}
        }
    }

    fn reset_main_result_fields(&mut self, is_polish: bool, is_word_card: bool) {
        self.main_segments.clear();
        self.main_record_id = None;
        self.main_favourite = false;
        self.main_is_polish = is_polish;
        self.main_is_word_card = is_word_card;
    }

    fn clear_main_view_for_state(
        &self,
        translating: bool,
        can_preview: bool,
        compact: bool,
        glossary_hits: Option<usize>,
        status: String,
        is_success: bool,
    ) {
        self.main_win.with_state(|s| {
            s.translating = translating;
            s.has_result = false;
            s.has_segments = false;
            s.is_polish_result = false;
            s.result_can_preview = can_preview;
            s.is_favourite = false;
            s.result_badge.clear();
            if let Some(h) = glossary_hits {
                s.glossary_hits = h;
            }
            s.status_text = status;
            s.status_is_error = false;
            s.status_is_success = is_success;
        });
        self.main_win.set_result_compact(compact);
        self.main_win.set_result_rich(&RichText::default());
    }

    // -----------------------------------------------------------------------
    // Exhaustive MainAction Dispatcher
    // -----------------------------------------------------------------------

    pub(super) fn handle_main_action(&mut self, act: MainAction) {
        match act {
            MainAction::DrainAppEvents => {}

            // Workspace & Translation
            MainAction::Translate => self.start_main_translation(false),
            MainAction::WordCard => self.start_main_translation(true),
            MainAction::CancelTranslation => self.handle_cancel_main_translation(),
            MainAction::ChangeTarget(code) => self.handle_change_target(code),
            MainAction::SelectTone(code) => self.handle_select_tone(&code),
            MainAction::Screenshot => self.begin_screenshot(true, false),
            MainAction::TranslateDocument(opt_path) => self.begin_doc_translation(opt_path),
            MainAction::AlignedReading => {
                if !self.main_segments.is_empty() {
                    open_aligned_reading(self.main_win.hwnd(), &self.main_segments, self.palette);
                }
            }
            MainAction::SpeakTranslation => {
                let txt = self.main_result.text.clone();
                self.toggle_speech_for(SpeakingRole::MainTranslation, &txt, Some("正在朗读译文…"));
            }
            MainAction::SpeakSource => {
                let src = self.main_win.get_source_text();
                self.toggle_speech_for(SpeakingRole::MainSource, &src, Some("正在朗读原文…"));
            }
            MainAction::StopSpeech => self.handle_stop_speech(),
            MainAction::CopyResult => self.handle_copy_main_result(),
            MainAction::ToggleFavourite => self.handle_toggle_main_favourite(),
            MainAction::EditMainSource => {
                let current = self.main_win.get_source_text();
                if let Some(edited) =
                    open_source_editor(self.main_win.hwnd(), &current, self.palette)
                {
                    self.main_win.set_source_text(&edited);
                    self.start_main_translation(false);
                }
            }
            MainAction::ClearSource => self.handle_clear_source(),
            MainAction::SwapSourceResult => self.handle_swap_source_result(),
            MainAction::BackTranslate => self.start_main_back_translate(),
            MainAction::PolishText(code) => self.start_main_polish(PolishMode::from_code(&code)),
            MainAction::TogglePolishDiff => self.handle_toggle_polish_diff(),
            MainAction::CompareReview => self.open_compare_review(false),
            MainAction::OpenHistory => {
                if let Some(rec) =
                    open_history_dialog(self.main_win.hwnd(), &self.history, self.palette)
                {
                    self.apply_history_record(rec);
                }
                self.refresh_live_counts();
            }
            MainAction::OpenVocabReview => self.open_vocab_review(self.main_win.hwnd()),
            MainAction::OcrClipboardImage {
                width,
                height,
                bgra,
            } => self.begin_clipboard_image_ocr(width, height, bgra),

            // Model, Profile, Cloud, Prompt & Glossary
            MainAction::ModelLoadOrReload => {
                let p = self.profiles.current();
                if p.settings.backend == "local"
                    && self.ensure_local_doc_job_idle("重新加载本地模型")
                {
                    self.worker.send(WorkerCmd::LoadLocal {
                        model_path: p.settings.model_path,
                        inference_device: p.inference_device,
                        force_reload: true,
                    });
                }
            }
            MainAction::ModelUnload => {
                if self.ensure_local_doc_job_idle("卸载释放本地模型") {
                    self.worker.send(WorkerCmd::UnloadLocal);
                }
            }
            MainAction::SelectProfile(name) => self.handle_select_profile(&name),
            MainAction::SaveAsProfile => self.handle_save_as_profile(),
            MainAction::RenameProfile => self.handle_rename_profile(),
            MainAction::DeleteProfile => self.handle_delete_profile(),
            MainAction::BrowseLocalModel => self.handle_browse_local_model(),
            MainAction::OpenModelManager => self.open_model_manager_and_apply(true),
            MainAction::SelectBackend(backend) => self.handle_select_backend(backend),
            MainAction::SelectInferenceDevice(dev) => {
                let cur = self.profiles.current();
                if cur.inference_device != dev {
                    if cur.settings.backend == "local"
                        && !self.ensure_local_doc_job_idle("切换本地推理设备")
                    {
                        self.sync_main_view();
                        return;
                    }
                    self.commit_profile_and_apply(cur.settings, &dev, None, true, true);
                }
            }
            MainAction::SaveCloud {
                base_url,
                model,
                api_key,
                suppress_thinking,
            } => self.handle_save_cloud(base_url, model, api_key, suppress_thinking),
            MainAction::TestCloud {
                base_url,
                model,
                api_key,
                suppress_thinking,
            } => self.handle_test_cloud(base_url, model, api_key, suppress_thinking),
            MainAction::ToggleSuppressThinking => self.handle_toggle_suppress_thinking(),
            MainAction::FetchCloudModels { base_url, api_key } => {
                self.handle_fetch_cloud_models(base_url, api_key);
            }
            MainAction::EditPrompt => self.handle_edit_prompt(),
            MainAction::EditGlossary => self.handle_edit_glossary(),

            // Display, Preview, Theme & Speech
            MainAction::UpdateDisplay(next) => {
                self.display = next.clone();
                let _ = save_display_settings(&self.display, None);
                self.popup.update_display_settings(next.clone());
                self.spotlight.update_display_settings(next);
                self.sync_main_view();
            }
            MainAction::ToggleMarkdownRender => self.handle_toggle_markdown_render(),
            MainAction::ToggleAutoPreviewFormula => {
                self.preferences.auto_preview_formula = !self.preferences.auto_preview_formula;
                self.popup
                    .set_auto_preview_formula(self.preferences.auto_preview_formula);
                self.spotlight
                    .set_auto_preview_formula(self.preferences.auto_preview_formula);
                self.save_prefs_and_sync();
            }
            MainAction::ToggleResultPreview => {
                let next = !self.main_win.is_result_preview_active();
                self.main_result_preview_user_override = Some(next);
                if let Err(hint) = self.main_win.set_result_preview_active(next) {
                    self.set_main_status(&hint, false, false);
                }
                if !next {
                    self.refresh_main_result_display();
                }
            }
            MainAction::ToggleSourcePreview => {
                let next = !self.main_win.is_source_preview_active();
                if let Err(hint) = self.main_win.set_source_preview_active(next) {
                    self.set_main_status(&hint, false, false);
                }
            }
            MainAction::PreviewCopyText(text) => self.handle_preview_copy_text(&text),
            MainAction::PreviewFallbackHint(msg) => self.set_main_status(&msg, false, false),
            MainAction::SetThemeMode(mode) => self.handle_set_theme_mode(&mode),
            MainAction::SetSpeechRate(rate) => {
                let norm = match rate.as_str() {
                    "0.8x" | "1.0x" | "1.25x" | "1.5x" => rate,
                    _ => "1.0x".into(),
                };
                self.preferences.speech_rate = norm;
                self.save_prefs_and_sync();
            }
            MainAction::SetSpeechEngine(engine) => {
                let norm = match engine.as_str() {
                    "edge" | "cloud" | "local" => engine,
                    _ => "edge".into(),
                };
                self.preferences.speech_engine = norm;
                self.save_prefs_and_sync();
                self.prewarm_speech_if_used();
            }
            MainAction::SetSpeechZhVoice(voice) => {
                if !voice.trim().is_empty() {
                    self.preferences.speech_zh_voice = voice.trim().to_string();
                    self.save_prefs_and_sync();
                }
            }
            MainAction::SetSpeechEnVoice(voice) => {
                if !voice.trim().is_empty() {
                    self.preferences.speech_en_voice = voice.trim().to_string();
                    self.save_prefs_and_sync();
                }
            }
            MainAction::EditSpeechCloud => {
                let initial = SpeechCloudInput {
                    base_url: self.preferences.speech_cloud_base_url.clone(),
                    model: self.preferences.speech_cloud_model.clone(),
                    voice: self.preferences.speech_cloud_voice.clone(),
                    api_key: self.preferences.speech_cloud_api_key.clone(),
                };
                if let Some(next) =
                    open_speech_cloud_dialog(self.main_win.hwnd(), &initial, self.palette)
                {
                    self.preferences.speech_cloud_base_url = next.base_url;
                    self.preferences.speech_cloud_model = next.model;
                    self.preferences.speech_cloud_voice = next.voice;
                    self.preferences.speech_cloud_api_key = next.api_key;
                    self.save_prefs_and_sync();
                    self.set_main_status("自定义云端 TTS 配置已加密保存。", false, true);
                }
            }
            MainAction::TestSpeech => {
                self.sync_speech_config();
                self.toggle_speech_for(
                    SpeakingRole::Other,
                    "你好，欢迎使用蓝羽翻译。Neural speech with smart phrasing sounds crisp and natural.",
                    Some("正在试听当前语音配置…"),
                );
            }

            // Updates & Mirrors
            MainAction::CheckUpdate | MainAction::OpenAvailableUpdate => {
                if let Some(info) = self.pending_update.clone() {
                    self.present_update_dialog(info);
                } else {
                    self.start_update_check(false);
                }
            }
            MainAction::ToggleAutoCheckUpdates => {
                self.preferences.auto_check_updates = !self.preferences.auto_check_updates;
                self.save_prefs_and_sync();
            }
            MainAction::SetUpdateMirror(mirror) => match updater::validate_update_mirror(&mirror) {
                Ok(normalized) => {
                    self.preferences.update_mirror = normalized;
                    self.save_prefs_and_sync();
                }
                Err(e) => show_error(self.main_win.hwnd(), "更新镜像配置", &e),
            },
            MainAction::EditCustomUpdateMirror => {
                if let Some(next_mirror) = open_update_mirror_dialog(
                    self.main_win.hwnd(),
                    &self.preferences.update_mirror,
                    self.palette,
                ) {
                    self.preferences.update_mirror = next_mirror;
                    self.save_prefs_and_sync();
                }
            }

            // Interaction, Quick Bar, Tray Clicks, Double-Tap & Mouse Side Buttons
            MainAction::EditInteraction => self.edit_interaction_hotkeys(),
            MainAction::ToggleQuickBar => {
                self.set_quick_bar_enabled(!self.preferences.quick_bar_enabled);
            }
            MainAction::ToggleQuickBarAutoHide => self.handle_toggle_quick_bar_auto_hide(),
            MainAction::ResetQuickBarPosition => self.handle_reset_quick_bar_position(),
            MainAction::SetTrayLeftClick(code) => {
                let norm = normalize_tray_action(&code, "open");
                self.preferences.tray_left_click = norm.to_string();
                self.finish_quick_action_pref("托盘左键单击已设为：", norm, true);
            }
            MainAction::SetTrayMiddleClick(code) => {
                let norm = normalize_tray_action(&code, "none");
                self.preferences.tray_middle_click = norm.to_string();
                self.finish_quick_action_pref("托盘中键单击已设为：", norm, true);
            }
            MainAction::SetDoubleTapModifier(code) => self.handle_set_double_tap_modifier(&code),
            MainAction::SetDoubleTapAction(code) => {
                let norm = normalize_quick_trigger_action(&code, "screenshot");
                self.preferences.double_tap_action = norm.to_string();
                self.finish_quick_action_pref("双击触发动作已设为：", norm, true);
            }
            MainAction::SetMouseXButton1Action(code) => {
                let norm = normalize_quick_trigger_action(&code, "none");
                self.preferences.mouse_xbutton1_action = norm.to_string();
                self.sync_side_button_hook();
                self.finish_quick_action_pref("鼠标侧键 1 (X1) 已设为：", norm, norm != "none");
            }
            MainAction::SetMouseXButton2Action(code) => {
                let norm = normalize_quick_trigger_action(&code, "none");
                self.preferences.mouse_xbutton2_action = norm.to_string();
                self.sync_side_button_hook();
                self.finish_quick_action_pref("鼠标侧键 2 (X2) 已设为：", norm, norm != "none");
            }
            MainAction::TogglePopupEnabled => self.handle_toggle_popup_enabled(),
            MainAction::ToggleAutoWordCard => self.handle_toggle_auto_word_card(),
            MainAction::ToggleUiaClipboardFallback => {
                self.preferences.uia_clipboard_fallback = !self.preferences.uia_clipboard_fallback;
                let on = self.preferences.uia_clipboard_fallback;
                self.save_prefs_and_sync();
                let msg = if on {
                    "已开启 UIA 失败时的非终端静默剪贴板辅助取词（自动跳过终端/密码框/全屏）。"
                } else {
                    "已关闭 UIA 失败时的剪贴板辅助取词。"
                };
                self.set_main_status(msg, false, on);
            }
            MainAction::ToggleDragOcrBadge => {
                self.preferences.drag_ocr_badge_enabled = !self.preferences.drag_ocr_badge_enabled;
                let on = self.preferences.drag_ocr_badge_enabled;
                self.save_prefs_and_sync();
                let msg = if on {
                    "已开启拖选无文本区域的「识图翻译」浮标。"
                } else {
                    "已关闭拖选区域的「识图翻译」浮标。"
                };
                self.set_main_status(msg, false, on);
            }

            // Startup, Storage, OCR, About & Window Lifecycle
            MainAction::ToggleStartup => {
                let target = !self.startup_enabled;
                match self.startup.set_enabled(target) {
                    Ok(()) => self.startup_enabled = target,
                    Err(e) => {
                        self.startup_enabled = self.startup.enabled();
                        show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
                    }
                }
                self.sync_main_view();
            }
            MainAction::ToggleHistoryEnabled => {
                self.preferences.history_enabled = !self.preferences.history_enabled;
                self.save_prefs_and_sync();
            }
            MainAction::ToggleCacheEnabled => {
                self.preferences.cache_enabled = !self.preferences.cache_enabled;
                self.save_prefs_and_sync();
            }
            MainAction::ToggleTm => {
                self.preferences.tm_enabled = !self.preferences.tm_enabled;
                let on = self.preferences.tm_enabled;
                self.save_prefs_and_sync();
                let msg = if on {
                    "已开启句级翻译记忆（TM）。"
                } else {
                    "已关闭句级翻译记忆（TM）。"
                };
                self.set_main_status(msg, false, on);
            }
            MainAction::ClearCache => self.handle_clear_cache(),
            MainAction::ClearTm => self.handle_clear_tm(),
            MainAction::SetIdleMinutes(mins) => {
                self.preferences.idle_minutes = mins;
                let _ = save_preferences(&self.preferences, None);
                self.arm_idle_timer();
                self.sync_main_view();
            }
            MainAction::SetVisionMode(mode) => {
                self.preferences.vision_mode = VisionMode::from_pref(&mode).as_pref().to_string();
                self.save_prefs_and_sync();
            }
            MainAction::SetOcrEngine(engine) => self.handle_set_ocr_engine(engine),
            MainAction::SetOcrLayout(layout) => {
                self.preferences.ocr_layout = layout;
                self.save_prefs_and_sync();
            }
            MainAction::CopyContactEmail => {
                let _ =
                    copy_formatted_text(self.main_win.hwnd(), &RichText::plain(CONTACT_EMAIL));
                show_info(
                    self.main_win.hwnd(),
                    PRODUCT_NAME,
                    &format!("已复制联系邮箱：{CONTACT_EMAIL}"),
                );
            }
            MainAction::OpenExternal(url) => {
                let _ = open_shell_target(&url);
            }
            MainAction::OpenLicenses(ocr) => self.handle_open_licenses(ocr),
            MainAction::WindowGeometryChanged {
                x,
                y,
                width_logical,
                height_logical,
                maximized,
            } => {
                self.pending_geom = Some((x, y, width_logical, height_logical, maximized));
                unsafe {
                    let _ = SetTimer(self.main_win.hwnd(), TIMER_GEOM_SAVE, 500, None);
                }
            }
            MainAction::ThemeChanged => {
                if self.preferences.theme_mode == "system" {
                    sync_app_theme_mode("system");
                }
                let dark = resolve_dark_mode(&self.preferences.theme_mode);
                if dark != self.palette.dark {
                    self.apply_theme_palette(dark);
                }
            }
            MainAction::WindowActivated => self.refresh_quick_bar_fullscreen(),
            MainAction::HideToTray => self.main_win.hide(),
            MainAction::ExitApp | MainAction::SessionEnding => self.shutdown(),
            MainAction::Timer(id) => self.handle_main_timer(id),
        }
    }

    // -----------------------------------------------------------------------
    // Main Translation / Polish / Back-Translate / Document Launchers
    // -----------------------------------------------------------------------

    pub(super) fn start_main_translation(&mut self, word_card: bool) {
        let plain = self.main_win.get_source_text();
        if plain.trim().is_empty() {
            self.set_main_status("请先在左侧输入要翻译的内容。", true, false);
            return;
        }
        if word_card && !is_word(&plain) {
            self.set_main_status("词卡仅适用于单个词或短词组。", true, false);
            return;
        }
        let source = RichText::plain(plain);
        let src_lower = source.text.to_lowercase();
        let hits = self
            .glossary
            .active_entries(&self.target_code)
            .iter()
            .filter(|e| src_lower.contains(&e.source.to_lowercase()))
            .count();
        self.cancel_main_job();
        let (id, cancel) = self.alloc_job();
        self.main_job = Some(ActiveJob {
            id,
            cancel: cancel.clone(),
        });
        self.main_source = source.clone();
        self.main_result = RichText::default();
        let resolved_target = resolve_target(&source.text, &self.target_code)
            .unwrap_or_else(|_| self.target_code.clone());
        self.main_offline_dict = if word_card {
            offline_dict::lookup(&source.text).map(|entry| ActiveOfflineDict {
                entry,
                resolved_target,
            })
        } else {
            None
        };
        let show_instant_offline =
            word_card && self.main_offline_dict.as_ref().is_some_and(ActiveOfflineDict::is_zh_cn);
        self.reset_main_result_fields(false, word_card);
        let likely_formula = !word_card && has_complex_formula_or_table(&source.text);
        self.prepare_main_result_preview_for_job(likely_formula);

        let profile = self.profiles.current();
        let initial_status = if show_instant_offline {
            "离线权威词典 · AI 正在补全语境释义与例句…".into()
        } else if word_card {
            "正在生成词卡…".into()
        } else {
            "正在翻译…".into()
        };
        self.clear_main_view_for_state(
            true,
            !word_card,
            word_card,
            Some(hits),
            initial_status,
            false,
        );
        if show_instant_offline {
            if let Some(ref off) = self.main_offline_dict {
                let off_raw = offline_entry_to_tagged_raw(&source.text, &off.entry);
                let (_, wc_rt) = format_word_card_rich(&source.text, &off_raw, true, false);
                self.main_result = wc_rt.clone();
                self.main_win.stream_result_rich(&wc_rt);
                self.main_win.with_state(|s| {
                    s.has_result = true;
                    s.result_badge = "词卡 · 离线词典".into();
                });
            }
        }
        if !word_card {
            self.remember_context(&source.text);
        }

        let effective_tpl = if word_card {
            let ctx = self.context_for_word(&source.text);
            Some(build_word_card_prompt_template(ctx.as_deref()))
        } else {
            self.effective_prompt(profile.settings.prompt_template.as_deref())
        };
        self.worker.send(WorkerCmd::Translate(TranslateJob {
            id,
            origin: if word_card {
                JobOrigin::MainWordCard
            } else {
                JobOrigin::Main
            },
            source,
            target_code: self.target_code.clone(),
            glossary: Arc::clone(&self.glossary),
            prompt_template: effective_tpl,
            deep_base: None,
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            use_cache: self.preferences.cache_enabled,
            save_history: self.preferences.history_enabled,
            tm_enabled: self.preferences.tm_enabled && !word_card,
            tone: self.preferences.tone.clone(),
            cancel,
        }));
    }

    pub(super) fn start_main_polish(&mut self, mode: PolishMode) {
        let plain = self.main_win.get_source_text();
        if plain.trim().is_empty() {
            self.set_main_status("请先在左侧输入要润色的内容。", true, false);
            return;
        }
        let source = RichText::plain(plain);
        self.cancel_main_job();
        let (id, cancel) = self.alloc_job();
        self.main_job = Some(ActiveJob {
            id,
            cancel: cancel.clone(),
        });
        self.main_source = source.clone();
        self.main_result = RichText::default();
        self.reset_main_result_fields(true, false);
        self.reset_main_result_preview();

        let profile = self.profiles.current();
        self.clear_main_view_for_state(
            true,
            true,
            false,
            Some(0),
            format!("正在{}…", mode.label()),
            false,
        );
        self.worker.send(WorkerCmd::Translate(TranslateJob {
            id,
            origin: JobOrigin::MainPolish(mode),
            source,
            target_code: format!("polish:{}", mode.code()),
            glossary: Arc::new(Glossary::default()),
            prompt_template: None,
            deep_base: None,
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            use_cache: self.preferences.cache_enabled,
            save_history: self.preferences.history_enabled,
            tm_enabled: false,
            tone: self.preferences.tone.clone(),
            cancel,
        }));
    }

    pub(super) fn start_main_back_translate(&mut self) {
        if self.main_result.text.trim().is_empty() {
            self.set_main_status("暂无可回译校验的译文。", true, false);
            return;
        }
        let back_source = self.main_result.clone();
        let back_target = if self.main_last_target == "zh" || self.main_last_target == "zh-Hant" {
            "en".to_string()
        } else if !self.main_last_target.is_empty()
            && !self.main_last_target.starts_with("polish:")
        {
            "zh".to_string()
        } else {
            resolve_document_target(&back_source.text, "auto").unwrap_or_else(|_| "zh".into())
        };

        self.cancel_main_job();
        let (id, cancel) = self.alloc_job();
        self.main_job = Some(ActiveJob {
            id,
            cancel: cancel.clone(),
        });
        self.reset_main_result_fields(false, false);
        self.reset_main_result_preview();

        let profile = self.profiles.current();
        let lang_lbl = language_label(&back_target).unwrap_or("原文语言");
        self.clear_main_view_for_state(
            true,
            true,
            false,
            None,
            format!("正在回译校验为{lang_lbl}…"),
            false,
        );
        let effective_tpl = self.effective_prompt(profile.settings.prompt_template.as_deref());
        self.worker.send(WorkerCmd::Translate(TranslateJob {
            id,
            origin: JobOrigin::MainBackTranslate,
            source: back_source,
            target_code: back_target,
            glossary: Arc::clone(&self.glossary),
            prompt_template: effective_tpl,
            deep_base: None,
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            use_cache: self.preferences.cache_enabled,
            save_history: false,
            tm_enabled: false,
            tone: self.preferences.tone.clone(),
            cancel,
        }));
    }

    pub(super) fn begin_doc_translation(&mut self, opt_path: Option<PathBuf>) {
        let Some(input_path) = opt_path.or_else(|| pick_image_or_doc_file(self.main_win.hwnd()))
        else {
            return;
        };
        if is_supported_image_file(&input_path) {
            self.begin_image_file_ocr(input_path);
            return;
        }
        if let Err(e) = DocFileFormat::from_path(&input_path) {
            show_error(self.main_win.hwnd(), "文档翻译", &e);
            return;
        }
        let file_name = input_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| input_path.to_string_lossy().into_owned());
        let bilingual = confirm_yes_no(
            self.main_win.hwnd(),
            "文档翻译模式",
            &format!(
                "即将翻译：{file_name}\n\n是否生成「原文 + 译文」双语对照文件？\n• 点击「确定」：生成双语对照版本\n• 点击「取消」：仅输出纯译文版本"
            ),
        );
        let mode = if bilingual {
            DocOutputMode::Bilingual
        } else {
            DocOutputMode::TranslatedOnly
        };
        let target_tag = if self.target_code == "auto" {
            "translated"
        } else {
            self.target_code.as_str()
        };
        let output_path = default_output_path(&input_path, target_tag, mode);

        self.cancel_doc_job();
        let (id, cancel) = self.alloc_job();
        let profile = self.profiles.current();
        self.doc_job = Some(ActiveJob {
            id,
            cancel: cancel.clone(),
        });
        self.doc_job_uses_local = profile.settings.backend != "cloud";
        let effective_tpl = self.effective_prompt(profile.settings.prompt_template.as_deref());
        self.main_win.with_state(|s| {
            s.translating = true;
            s.status_text = format!("正在后台翻译文档：{file_name}（划词/聚光灯可正常并行使用）…");
            s.status_is_error = false;
            s.status_is_success = false;
        });
        self.doc_worker.send(DocJob {
            id,
            input_path,
            output_path,
            mode,
            target_code: self.target_code.clone(),
            glossary: Arc::clone(&self.glossary),
            prompt_template: effective_tpl,
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            cancel,
        });
    }

    // -----------------------------------------------------------------------
    // Workspace Domain Helpers
    // -----------------------------------------------------------------------

    fn handle_cancel_main_translation(&mut self) {
        let had_main = self.main_job.is_some();
        if had_main {
            self.cancel_main_job();
        } else {
            self.cancel_doc_job();
        }
        let still_running = self.main_job.is_some() || self.doc_job.is_some();
        self.main_win.with_state(|s| {
            s.translating = still_running;
            s.status_text = if had_main {
                "已取消翻译。".into()
            } else {
                "已取消后台文档翻译。".into()
            };
            s.status_is_error = false;
            s.status_is_success = false;
        });
    }

    fn handle_change_target(&mut self, code: String) {
        self.target_code = code.clone();
        self.preferences.target = code.clone();
        self.preferences.record_recent_target_language(&code);
        let _ = save_preferences(&self.preferences, None);
        let recent = self.preferences.recent_target_languages.clone();
        self.popup.set_target_code(&code);
        self.popup.set_recent_target_languages(recent.clone());
        self.main_win.with_state(|s| {
            s.target_code = code;
            s.recent_target_languages = recent.clone();
            s.preferences.recent_target_languages = recent;
        });
    }

    fn handle_select_tone(&mut self, code: &str) {
        let parsed = TranslationTone::from_code(code);
        self.preferences.tone = parsed.code().to_string();
        self.save_prefs_and_sync();
        self.set_main_status(&format!("已切换译文风格：{}", parsed.label()), false, true);
    }

    fn handle_stop_speech(&mut self) {
        self.speech.stop();
        self.set_speaking_role(SpeakingRole::None);
        self.set_main_status("已停止朗读。", false, false);
    }

    fn handle_copy_main_result(&self) {
        if self.main_result.text.is_empty() {
            return;
        }
        let payload = if self.main_is_polish {
            RichText::plain(&self.main_result.text)
        } else {
            self.main_result.clone()
        };
        if let Err(e) = copy_formatted_text(self.main_win.hwnd(), &payload) {
            self.set_main_status(&e, true, false);
        } else {
            self.main_win.with_state(|s| s.copied_feedback = true);
            unsafe {
                let _ = SetTimer(self.main_win.hwnd(), TIMER_MAIN_COPY_FEEDBACK, 1600, None);
            }
        }
    }

    fn handle_toggle_main_favourite(&mut self) {
        let Some(rid) = self.main_record_id else {
            self.set_main_status("当前结果未保存历史记录，无法收藏。", true, false);
            return;
        };
        let next = !self.main_favourite;
        if self.history.set_favourite(rid, next).is_ok() {
            self.main_favourite = next;
            self.main_win.with_state(|s| s.is_favourite = next);
            self.refresh_live_counts();
        }
    }

    fn handle_clear_source(&mut self) {
        self.cancel_main_job();
        self.main_source = RichText::default();
        self.main_result = RichText::default();
        self.main_last_target.clear();
        self.reset_main_result_fields(false, false);
        self.reset_main_result_preview();
        self.main_win.set_source_text("");
        self.clear_main_view_for_state(false, false, false, Some(0), String::new(), false);
    }

    fn handle_swap_source_result(&mut self) {
        if self.main_result.text.trim().is_empty() {
            return;
        }
        let next_src = self.main_result.text.clone();
        self.cancel_main_job();
        self.main_source = RichText::plain(next_src.clone());
        self.main_result = RichText::default();
        self.reset_main_result_fields(false, false);
        self.reset_main_result_preview();
        self.main_win.set_source_text(&next_src);
        self.clear_main_view_for_state(
            false,
            false,
            false,
            None,
            "已将译文互换至原文框，按 Ctrl+Enter 即可重新翻译或润色。".into(),
            true,
        );
    }

    fn handle_toggle_polish_diff(&mut self) {
        self.polish_diff_enabled = !self.polish_diff_enabled;
        let on = self.polish_diff_enabled;
        if on && self.main_win.is_result_preview_active() {
            self.main_result_preview_user_override = Some(false);
            let _ = self.main_win.set_result_preview_active(false);
        }
        self.main_win.with_state(|s| s.polish_diff_enabled = on);
        self.refresh_main_result_display();
        if !on {
            let raw = self.main_result.text.clone();
            self.maybe_auto_preview_main_result(&raw, false);
        }
    }

    fn apply_history_record(&mut self, rec: HistoryRecord) {
        self.cancel_main_job();
        self.main_source = rec.source.clone();
        self.main_result = rec.result.clone();
        self.main_last_target = rec.target.clone();
        self.main_segments = rec.segments.clone();
        self.main_record_id = Some(rec.id);
        self.main_favourite = rec.favourite;
        self.main_is_polish = false;
        self.main_is_word_card = false;
        self.reset_main_result_preview();
        self.target_code = rec.target.clone();

        self.main_win.set_source_text(&rec.source.text);
        self.main_win.set_result_compact(false);
        let display = self.format_regular_result(&rec.result, false);
        self.main_win.set_result_rich(&display);
        let lang_name = language_label(&rec.target).unwrap_or("译文");
        let has_res = !rec.result.text.is_empty();
        self.main_win.with_state(|s| {
            s.settings_open = false;
            s.target_code = rec.target;
            s.translating = false;
            s.has_result = has_res;
            s.has_segments = rec.segments.len() > 1;
            s.is_polish_result = false;
            s.result_can_preview = has_res;
            s.is_favourite = rec.favourite;
            s.result_badge = format!("{lang_name} · 历史回填");
            s.status_text = "已从历史记录载入。".into();
            s.status_is_error = false;
            s.status_is_success = true;
        });
        self.maybe_auto_preview_main_result(&rec.result.text, false);
    }

    // -----------------------------------------------------------------------
    // Model, Profile & Cloud Domain Helpers
    // -----------------------------------------------------------------------

    /// Guard local model unload/reload/switch operations while a background document
    /// translation job is actively using the shared local GGUF engine.
    fn ensure_local_doc_job_idle(&mut self, action_label: &str) -> bool {
        if !(self.doc_job.is_some() && self.doc_job_uses_local) {
            return true;
        }
        let confirmed = confirm_yes_no(
            self.main_win.hwnd(),
            "后台文档翻译进行中",
            &format!(
                "后台正在使用本地模型翻译文档，{action_label}会中断当前文档任务。\n\n是否取消当前文档翻译并继续？"
            ),
        );
        if !confirmed {
            self.set_main_status(
                "后台正在使用本地模型翻译文档，已取消本次模型变更操作。",
                false,
                false,
            );
            return false;
        }
        self.cancel_doc_job();
        self.main_win.with_state(|s| {
            s.translating = self.main_job.is_some();
            s.status_text = "已取消后台文档翻译，正在更新本地模型…".into();
            s.status_is_error = false;
            s.status_is_success = false;
        });
        true
    }

    fn handle_select_profile(&mut self, name: &str) {
        match self.profiles.get(name) {
            Ok(p) => {
                let cur = self.profiles.current();
                let mutates_local = p.settings.backend == "cloud"
                    || p.settings.model_path != cur.settings.model_path
                    || p.inference_device != cur.inference_device;
                if mutates_local && !self.ensure_local_doc_job_idle("切换模型配置") {
                    self.sync_main_view();
                    return;
                }
                self.commit_profile_and_apply(
                    p.settings,
                    &p.inference_device,
                    Some(&p.name),
                    true,
                    true,
                );
            }
            Err(e) => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
        }
    }

    fn handle_save_as_profile(&mut self) {
        if let Some(name) =
            open_profile_name_dialog(self.main_win.hwnd(), "另存为配置", "", self.palette)
        {
            let cur = self.profiles.current();
            self.commit_profile_and_apply(
                cur.settings,
                &cur.inference_device,
                Some(&name),
                false,
                true,
            );
        }
    }

    fn handle_rename_profile(&mut self) {
        let cur_name = self.profiles.active_name();
        if let Some(new_name) = open_profile_name_dialog(
            self.main_win.hwnd(),
            "重命名配置",
            &cur_name,
            self.palette,
        ) {
            if let Err(e) = self.profiles.rename(&new_name) {
                show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
            } else {
                self.sync_main_view();
            }
        }
    }

    fn handle_delete_profile(&mut self) {
        let cur_name = self.profiles.active_name();
        if self.profiles.names().len() <= 1 {
            show_info(self.main_win.hwnd(), PRODUCT_NAME, "至少需要保留一套模型配置。");
            return;
        }
        if confirm_yes_no(
            self.main_win.hwnd(),
            "删除配置",
            &format!("确定要删除配置“{cur_name}”吗？"),
        ) {
            if !self.ensure_local_doc_job_idle("删除当前模型配置") {
                return;
            }
            if let Err(e) = self.profiles.delete(&cur_name) {
                show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
            } else {
                let next = self.profiles.current();
                self.apply_profile_change(next, true);
            }
        }
    }

    fn handle_browse_local_model(&mut self) {
        let cur = self.profiles.current();
        let init_dir = cur
            .settings
            .model_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.app_dir.join("model"));
        if let Some(chosen) = pick_gguf_file(self.main_win.hwnd(), Some(&init_dir)) {
            if !self.ensure_local_doc_job_idle("切换本地模型文件") {
                return;
            }
            let mut next = cur.settings;
            next.model_path = Some(chosen);
            next.backend = "local".into();
            self.commit_profile_and_apply(next, &cur.inference_device, None, true, true);
        }
    }

    fn open_model_manager_and_apply(&mut self, report_commit_error: bool) {
        let cur = self.profiles.current();
        let active_path = self.resolved_local_model_path(&cur.settings);
        if let Some(chosen) = open_model_manager_dialog(
            self.main_win.hwnd(),
            &self.app_dir,
            Some(&active_path),
            self.palette,
        ) {
            if !self.ensure_local_doc_job_idle("切换本地模型") {
                self.sync_main_view();
                return;
            }
            let mut next = cur.settings;
            next.model_path = Some(chosen);
            next.backend = "local".into();
            self.commit_profile_and_apply(
                next,
                &cur.inference_device,
                None,
                true,
                report_commit_error,
            );
        } else {
            self.sync_main_view();
        }
    }

    fn handle_select_backend(&mut self, backend: String) {
        let mut cur = self.profiles.current();
        if cur.settings.backend == backend {
            return;
        }
        if backend == "cloud" && !self.ensure_local_doc_job_idle("切换至云端引擎") {
            self.sync_main_view();
            return;
        }
        cur.settings.backend = backend.clone();
        if backend == "cloud" {
            if validate_cloud_settings(&cur.settings.cloud).is_ok() {
                if let Ok(saved) = self.profiles.commit(cur.settings, &cur.inference_device, None)
                {
                    self.apply_profile_change(saved, false);
                    return;
                }
            }
            self.main_win.with_state(|s| {
                s.model_settings.backend = "cloud".into();
                s.cloud_feedback = "请填写接口地址、模型名称和 API Key 后点击保存。".into();
                s.cloud_feedback_error = false;
            });
        } else {
            self.commit_profile_and_apply(cur.settings, &cur.inference_device, None, false, true);
        }
    }

    fn handle_save_cloud(
        &mut self,
        base_url: String,
        model: String,
        api_key: String,
        suppress_thinking: bool,
    ) {
        if !self.ensure_local_doc_job_idle("切换至云端模型") {
            return;
        }
        let mut cur = self.profiles.current();
        cur.settings.backend = "cloud".into();
        cur.settings.cloud.base_url = base_url;
        cur.settings.cloud.model = model;
        cur.settings.cloud.suppress_thinking = suppress_thinking;
        if !api_key.is_empty() {
            cur.settings.cloud.api_key = api_key;
            cur.settings.cloud.credential_unavailable = false;
            cur.settings.cloud.protected_key.clear();
        }
        match self.profiles.commit(cur.settings, &cur.inference_device, None) {
            Ok(saved) => {
                reset_endpoint_caps();
                self.apply_profile_change(saved, false);
                self.main_win.with_state(|s| {
                    s.cloud_feedback = "云端模型配置已通过 Windows DPAPI 加密保存。".into();
                    s.cloud_feedback_error = false;
                });
            }
            Err(e) => self.main_win.with_state(|s| {
                s.cloud_feedback = e;
                s.cloud_feedback_error = true;
            }),
        }
    }

    fn handle_toggle_suppress_thinking(&mut self) {
        let mut cur = self.profiles.current();
        let next = !cur.settings.cloud.suppress_thinking;
        cur.settings.cloud.suppress_thinking = next;
        let msg = if next {
            "已开启极速翻译（混合推理模型将自动抑制思考链，不支持时无感回退）。"
        } else {
            "已关闭思考链抑制（允许混合推理模型执行完整思考）。"
        };
        reset_endpoint_caps();
        if self
            .profiles
            .commit(cur.settings, &cur.inference_device, None)
            .is_ok()
        {
            let saved = self.profiles.current();
            self.apply_profile_change(saved, false);
        } else {
            self.main_win.with_state(|s| {
                s.model_settings.cloud.suppress_thinking = next;
            });
        }
        self.main_win.with_state(|s| {
            s.cloud_feedback = msg.into();
            s.cloud_feedback_error = false;
        });
    }

    fn handle_test_cloud(
        &mut self,
        base_url: String,
        model: String,
        api_key: String,
        suppress_thinking: bool,
    ) {
        let mut test_cloud = self.profiles.current().settings.cloud;
        test_cloud.base_url = base_url;
        test_cloud.model = model;
        test_cloud.suppress_thinking = suppress_thinking;
        if !api_key.is_empty() {
            test_cloud.api_key = api_key;
            test_cloud.credential_unavailable = false;
        }
        let validated = match validate_cloud_settings(&test_cloud) {
            Ok(v) => v,
            Err(e) => {
                self.main_win.with_state(|s| {
                    s.cloud_feedback = e;
                    s.cloud_feedback_error = true;
                });
                return;
            }
        };
        reset_endpoint_caps();
        self.cloud_test_seq += 1;
        let req_id = self.cloud_test_seq;
        self.main_win.with_state(|s| {
            s.cloud_testing = true;
            s.cloud_feedback = "正在测试云端接口连通性…".into();
            s.cloud_feedback_error = false;
        });
        let bridge = self.bridge.clone();
        let pool = Arc::clone(&self.cloud_pool);
        let _ = thread::Builder::new().name("cloud-test".into()).spawn(move || {
            let res = pool
                .backend_with_settings(&validated, 25)
                .and_then(|cb| cb.test_connection(None))
                .map_err(|e| e.message().to_string());
            bridge.send(AppEvent::CloudTestFinished { req_id, result: res });
        });
    }

    fn handle_fetch_cloud_models(&mut self, base_url: String, api_key: String) {
        let cur_cloud = self.profiles.current().settings.cloud;
        let eff_key = if !api_key.is_empty() {
            api_key
        } else if !cur_cloud.credential_unavailable {
            cur_cloud.api_key
        } else {
            String::new()
        };
        if let Err(e) = cloud_models_url(&base_url) {
            self.main_win.with_state(|s| {
                s.cloud_feedback = e;
                s.cloud_feedback_error = true;
            });
            return;
        }
        self.cloud_models_seq += 1;
        let req_id = self.cloud_models_seq;
        self.main_win.with_state(|s| {
            s.cloud_fetching_models = true;
            s.cloud_feedback = "正在拉取云端可用模型列表…".into();
            s.cloud_feedback_error = false;
        });
        let bridge = self.bridge.clone();
        let pool = Arc::clone(&self.cloud_pool);
        let _ = thread::Builder::new().name("cloud-models".into()).spawn(move || {
            let res = pool.client().and_then(|client| {
                fetch_cloud_models_with_client(&base_url, &eff_key, 20, &client, None)
            });
            bridge.send(AppEvent::CloudModelsFetched { req_id, result: res });
        });
    }

    fn handle_edit_prompt(&mut self) {
        let cur = self.profiles.current();
        if let Some(new_tpl) = open_prompt_dialog(
            self.main_win.hwnd(),
            cur.settings.prompt_template.as_deref(),
            self.palette,
        ) {
            let mut next = cur.settings;
            next.prompt_template = new_tpl;
            match self.profiles.commit(next, &cur.inference_device, None) {
                Ok(_) => self.sync_main_view(),
                Err(e) => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
            }
        }
    }

    fn handle_edit_glossary(&mut self) {
        if let Some(next) = open_glossary_dialog(
            self.main_win.hwnd(),
            &self.glossary,
            &self.preferences.recent_target_languages,
            self.palette,
        ) {
            if let Err(e) = save_glossary(&next, None) {
                show_error(
                    self.main_win.hwnd(),
                    PRODUCT_NAME,
                    &format!("保存术语表失败：{e}"),
                );
            } else {
                self.glossary = Arc::new(next);
                self.sync_main_view();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Settings, Interaction & Quick-Access Domain Helpers
    // -----------------------------------------------------------------------

    fn handle_toggle_markdown_render(&mut self) {
        self.preferences.markdown_render_enabled = !self.preferences.markdown_render_enabled;
        self.save_prefs_and_sync();
        self.refresh_main_result_display();
        self.popup
            .refresh_markdown_render(self.preferences.markdown_render_enabled);
        self.spotlight
            .refresh_markdown_render(self.preferences.markdown_render_enabled);
    }

    fn handle_preview_copy_text(&self, text: &str) {
        if !text.is_empty()
            && copy_formatted_text(self.main_win.hwnd(), &RichText::plain(text)).is_ok()
        {
            self.main_win.with_state(|s| s.copied_feedback = true);
            self.set_main_status("已复制选中内容到剪贴板。", false, true);
            unsafe {
                let _ = SetTimer(self.main_win.hwnd(), TIMER_MAIN_COPY_FEEDBACK, 1600, None);
            }
        }
    }

    fn handle_set_theme_mode(&mut self, mode: &str) {
        self.preferences.theme_mode = match mode {
            "light" => "light",
            "dark" => "dark",
            _ => "system",
        }
        .to_string();
        let _ = save_preferences(&self.preferences, None);
        sync_app_theme_mode(&self.preferences.theme_mode);
        let dark = resolve_dark_mode(&self.preferences.theme_mode);
        self.apply_theme_palette(dark);
    }

    fn edit_interaction_hotkeys(&mut self) {
        let suspended_hk = self.hotkeys.as_ref().is_some_and(|hk| hk.suspend().is_ok());
        let edited = open_interaction_dialog_with_spotlight(
            self.main_win.hwnd(),
            &self.interaction,
            &self.interaction.spotlight_hotkey,
            self.palette,
        );
        if let Some((mut next, next_spotlight)) = edited {
            next.spotlight_hotkey = next_spotlight.clone();
            let mut conflict_msg: Option<String> = None;
            if let Some(ref hk) = self.hotkeys {
                let report_res = if suspended_hk {
                    match hk.reconfigure_with_spotlight(next.clone(), Some(next_spotlight)) {
                        Ok(_) => hk.resume(),
                        Err(e) => {
                            let _ = hk.resume();
                            Err(e)
                        }
                    }
                } else {
                    hk.reconfigure_with_spotlight(next.clone(), Some(next_spotlight))
                };
                match report_res {
                    Ok(report) => conflict_msg = report.conflict_summary(),
                    Err(e) => {
                        show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
                        return;
                    }
                }
            }
            if let Err(e) = save_interaction_settings(&next, None) {
                show_error(
                    self.main_win.hwnd(),
                    PRODUCT_NAME,
                    &format!("保存快捷键配置失败：{e}"),
                );
            } else {
                self.interaction = next;
                self.sync_main_view();
                if let Some(warn) = conflict_msg {
                    self.set_main_status(&warn, true, false);
                } else {
                    self.set_main_status("全局快捷键已更新并生效。", false, true);
                }
            }
        } else if suspended_hk {
            if let Some(ref hk) = self.hotkeys {
                if let Ok(report) = hk.resume() {
                    if let Some(warn) = report.conflict_summary() {
                        self.set_main_status(&warn, true, false);
                    }
                }
            }
        }
    }

    fn handle_toggle_quick_bar_auto_hide(&mut self) {
        self.preferences.quick_bar_auto_hide = !self.preferences.quick_bar_auto_hide;
        let on = self.preferences.quick_bar_auto_hide;
        if let Some(ref qb) = self.quick_bar {
            qb.set_auto_hide(on);
        }
        self.save_prefs_and_sync();
        let msg = if on {
            "已开启悬浮快捷栏贴边自动隐身。"
        } else {
            "已关闭悬浮快捷栏贴边自动隐身。"
        };
        self.set_main_status(msg, false, on);
    }

    fn handle_reset_quick_bar_position(&mut self) {
        let next_placement = if let Some(ref qb) = self.quick_bar {
            qb.reset_position();
            qb.placement()
        } else {
            QuickBarPlacement::default()
        };
        apply_quick_bar_placement_to_preferences(&mut self.preferences, &next_placement);
        self.save_prefs_and_sync();
        self.set_main_status("悬浮快捷栏位置已重置。", false, true);
    }

    fn handle_set_double_tap_modifier(&mut self, code: &str) {
        let modifier = DoubleTapModifier::from_code(code);
        let prev_code = self.preferences.double_tap_modifier.clone();
        let update_res = if let Some(ref dt) = self.double_tap {
            dt.set_modifier(modifier)
        } else if modifier != DoubleTapModifier::None {
            let bridge_dt = self.bridge.clone();
            match DoubleTapHook::new(modifier, move || {
                bridge_dt.send(AppEvent::DoubleTapTriggered);
            }) {
                Ok(hook) => {
                    self.double_tap = Some(hook);
                    Ok(())
                }
                Err(e) => Err(e),
            }
        } else {
            Ok(())
        };
        match update_res {
            Ok(()) => {
                self.preferences.double_tap_modifier = modifier.code().to_string();
                self.save_prefs_and_sync();
                let msg = match modifier {
                    DoubleTapModifier::None => "已关闭双击修饰键触发（零键盘钩子占用）。",
                    DoubleTapModifier::Alt => "已开启双击触发：Alt × 2。",
                    DoubleTapModifier::Ctrl => "已开启双击触发：Ctrl × 2。",
                    DoubleTapModifier::Shift => "已开启双击触发：Shift × 2。",
                };
                self.set_main_status(msg, false, modifier != DoubleTapModifier::None);
            }
            Err(e) => {
                self.preferences.double_tap_modifier = prev_code;
                self.sync_main_view();
                self.set_main_status(&e, true, false);
            }
        }
    }

    fn finish_quick_action_pref(&mut self, prefix: &str, normalized: &str, is_success: bool) {
        self.save_prefs_and_sync();
        self.set_main_status(
            &format!("{prefix}{}。", parse_quick_action(normalized).short_label()),
            false,
            is_success,
        );
    }

    fn handle_toggle_popup_enabled(&mut self) {
        self.preferences.popup_enabled = !self.preferences.popup_enabled;
        let on = self.preferences.popup_enabled;
        if !on {
            self.cancel_popup_job();
            self.uia_hover_probe_serial = None;
            self.popup.dismiss();
        }
        self.sync_popup_mouse_dispatch();
        self.save_prefs_and_sync();
        self.set_main_status(
            if on {
                "已开启划词浮窗翻译。"
            } else {
                "已暂停划词浮窗翻译。"
            },
            false,
            on,
        );
    }

    fn handle_toggle_auto_word_card(&mut self) {
        self.preferences.auto_word_card_on_single_word =
            !self.preferences.auto_word_card_on_single_word;
        let on = self.preferences.auto_word_card_on_single_word;
        self.save_prefs_and_sync();
        self.set_main_status(
            if on {
                "已开启：划选单个词时直接展示词卡。"
            } else {
                "已关闭划词直出词卡，将先展示译文。"
            },
            false,
            on,
        );
    }

    fn handle_clear_cache(&self) {
        if confirm_yes_no(
            self.main_win.hwnd(),
            "清理翻译缓存",
            "确定要清空所有本地翻译缓存吗？（历史记录和收藏不受影响）",
        ) {
            if let Err(e) = self.history.clear_cache() {
                show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
            } else {
                show_info(self.main_win.hwnd(), PRODUCT_NAME, "已清空翻译缓存。");
            }
        }
    }

    fn handle_clear_tm(&self) {
        if confirm_yes_no(
            self.main_win.hwnd(),
            "清空句级翻译记忆",
            "确定要清空所有句级翻译记忆（TM）句对吗？（历史记录和生词本不受影响）",
        ) {
            if let Err(e) = self.history.clear_tm() {
                show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
            } else {
                self.refresh_live_counts();
                show_info(self.main_win.hwnd(), PRODUCT_NAME, "已清空句级翻译记忆。");
            }
        }
    }

    fn handle_set_ocr_engine(&mut self, engine: String) {
        let want_paddle = engine == "paddle_vl";
        self.preferences.ocr_engine = engine;
        self.save_prefs_and_sync();
        if want_paddle
            && !self.ocr_vl_engine.is_available()
            && confirm_yes_no(
                self.main_win.hwnd(),
                "下载离线公式 OCR 模型",
                "尚未下载离线公式 OCR 模型（PaddleOCR-VL-1.8，约 1.69 GB）。\n是否立即打开「本地模型管理」从 ModelScope 一键下载？",
            )
        {
            self.open_model_manager_and_apply(false);
        }
    }

    fn handle_open_licenses(&self, ocr: bool) {
        let target = if ocr {
            self.app_dir.join("ocr").join("licenses")
        } else {
            self.app_dir.join("licenses")
        };
        if target.exists() {
            let _ = open_shell_target(&target.to_string_lossy());
            return;
        }
        let fallback = self.app_dir.join("THIRD_PARTY_NOTICES.md");
        if fallback.exists() {
            let _ = open_shell_target(&fallback.to_string_lossy());
        } else {
            show_info(
                self.main_win.hwnd(),
                PRODUCT_NAME,
                "当前目录未找到开源许可证文件夹。",
            );
        }
    }
}
