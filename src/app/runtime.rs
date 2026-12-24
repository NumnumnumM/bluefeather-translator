//! Application runtime bootstrap (`run()`), foreground WinEvent hook,
//! zero-polling `MsgWaitForMultipleObjects` message loop, and clean shutdown.

use crate::app::types::{
    build_speech_config, quick_bar_placement_from_preferences, resolve_dark_mode,
    side_button_enabled, App, AppEvent, EventBridge, SpeakingRole, TIMER_AUTO_UPDATE_CHECK,
    TIMER_GEOM_SAVE, TIMER_IDLE_UNLOAD, TIMER_MAIN_COPY_FEEDBACK, TIMER_POPUP_COPY_FEEDBACK,
    TIMER_POPUP_SRC_COPY_FEEDBACK, TIMER_SPOTLIGHT_COPY_FEEDBACK,
};
use crate::app::workers::{
    DocTranslationWorker, InteractivePriorityGate, TranslationWorker, UiaWorker, WorkerCmd,
};
use crate::core::cloud::CloudClientPool;
use crate::core::config::{
    app_data_dir, load_display_settings, load_glossary, load_interaction_settings,
    load_legacy_model_settings, load_preferences, ConfigPersister, ModelProfilesStore,
    ModelSettings,
};
use crate::core::history::HistoryStore;
use crate::core::local_engine::{app_directory, LocalEngine};
use crate::core::local_ocr_engine::LocalOcrEngine;
use crate::core::rich_text::RichText;
use crate::core::updater;
use crate::platform::clipboard::{
    clipboard_has_unicode_text, read_clipboard_encoded_image, read_clipboard_image_bgra,
};
use crate::platform::double_tap::{DoubleTapHook, DoubleTapModifier};
use crate::platform::hotkeys::HotkeyManager;
use crate::platform::lifecycle::{SingleInstance, StartupRegistration};
use crate::platform::mouse_hook::{
    is_foreground_fullscreen_cached, should_keep_mouse_hook_active, MouseHook,
};
use crate::platform::speech::Speech;
use crate::platform::theme::sync_app_theme_mode;
use crate::platform::tray::TrayIcon;
use crate::platform::winhttp::ProxyMode;
use crate::ui::main_window::{MainAction, MainViewState, MainWindow, SettingsSection};
use crate::ui::overlay::{close_screen_overlay, is_overlay_active};
use crate::ui::palette::Palette;
use crate::ui::popup::{PopupAction, SelectionPopup};
use crate::ui::quick_bar::QuickBar;
use crate::ui::snip_pin::SnipPinManager;
use crate::ui::spotlight::SpotlightBar;
use crate::ui::webview_preview::{
    build_embedded_asset_resolver, detect_webview2_version, WebViewEnvHub,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use windows::Win32::Foundation::{HMODULE, HWND, WAIT_OBJECT_0};
use windows::Win32::UI::Accessibility::{
    SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_ESCAPE, VK_MENU, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetAncestor, KillTimer, MsgWaitForMultipleObjects, PeekMessageW,
    PostQuitMessage, SetTimer, TranslateMessage, EVENT_SYSTEM_FOREGROUND, GA_ROOT, MSG, PM_REMOVE,
    QS_ALLINPUT, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_KEYDOWN, WM_QUIT,
};

// ---------------------------------------------------------------------------
// Foreground Window Change WinEvent Hook (replaces 35ms focus polling)
// ---------------------------------------------------------------------------

thread_local! {
    static FG_BRIDGE: RefCell<Option<EventBridge>> = const { RefCell::new(None) };
}

unsafe extern "system" fn fg_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    FG_BRIDGE.with(|cell| {
        if let Ok(borrow) = cell.try_borrow() {
            if let Some(ref b) = *borrow {
                b.send(AppEvent::ForegroundChanged(hwnd.0 as isize));
            }
        }
    });
}

impl App {
    pub(super) fn handle_main_timer(&mut self, id: usize) {
        if matches!(
            id,
            TIMER_IDLE_UNLOAD
                | TIMER_MAIN_COPY_FEEDBACK
                | TIMER_POPUP_COPY_FEEDBACK
                | TIMER_POPUP_SRC_COPY_FEEDBACK
                | TIMER_SPOTLIGHT_COPY_FEEDBACK
                | TIMER_GEOM_SAVE
                | TIMER_AUTO_UPDATE_CHECK
        ) {
            unsafe {
                let _ = KillTimer(self.main_win.hwnd(), id);
            }
        }
        match id {
            TIMER_IDLE_UNLOAD => {
                if self.main_job.is_none()
                    && self.doc_job.is_none()
                    && self.popup_job.is_none()
                    && self.spotlight_job.is_none()
                    && !self.compare_review_open
                {
                    self.worker.send(WorkerCmd::IdleUnload);
                } else {
                    self.arm_idle_timer();
                }
            }
            TIMER_MAIN_COPY_FEEDBACK => self.main_win.with_state(|s| s.copied_feedback = false),
            TIMER_POPUP_COPY_FEEDBACK => self.popup.set_copied_feedback(false),
            TIMER_POPUP_SRC_COPY_FEEDBACK => self.popup.set_source_copied_feedback(false),
            TIMER_SPOTLIGHT_COPY_FEEDBACK => self.spotlight.set_copied_feedback(false),
            TIMER_GEOM_SAVE => self.flush_pending_geom(),
            TIMER_AUTO_UPDATE_CHECK
                if updater::should_auto_check_updates(
                    self.preferences.auto_check_updates,
                    self.preferences.last_update_check_epoch,
                    updater::now_unix_secs(),
                ) =>
            {
                self.start_update_check(true);
            }
            _ => {}
        }
    }

    pub(super) fn shutdown(&mut self) {
        if self.exiting {
            return;
        }
        self.exiting = true;
        close_screen_overlay();
        self.cancel_main_job();
        self.cancel_doc_job();
        self.cancel_popup_job();
        self.cancel_spotlight_job();
        self.cloud_pool.abort_active_requests();
        self.flush_pending_geom();
        ConfigPersister::global().flush();
        let hwnd = self.main_win.hwnd();
        unsafe {
            let _ = KillTimer(hwnd, TIMER_IDLE_UNLOAD);
            let _ = KillTimer(hwnd, TIMER_MAIN_COPY_FEEDBACK);
            let _ = KillTimer(hwnd, TIMER_POPUP_COPY_FEEDBACK);
            let _ = KillTimer(hwnd, TIMER_POPUP_SRC_COPY_FEEDBACK);
            let _ = KillTimer(hwnd, TIMER_SPOTLIGHT_COPY_FEEDBACK);
            let _ = KillTimer(hwnd, TIMER_GEOM_SAVE);
            let _ = KillTimer(hwnd, TIMER_AUTO_UPDATE_CHECK);
            if !self.fg_hook.0.is_null() {
                let _ = UnhookWinEvent(self.fg_hook);
            }
        }
        FG_BRIDGE.with(|c| *c.borrow_mut() = None);
        self.spotlight.hide();
        self.popup.close_all_pinned();
        self.popup.dismiss();
        self.uia_hover_probe_serial = None;
        self.sync_popup_mouse_dispatch();
        self.snip_pins.close_all();
        if let Some(qb) = self.quick_bar.take() {
            qb.destroy();
        }
        self.main_win.destroy_previews();
        self.main_win.hide();
        self.speech.stop();
        self.double_tap.take();
        self.mouse_hook.take();
        self.hotkeys.take();
        self.tray.take();
        self.uia.stop();
        self.engine.close();
        self.ocr_vl_engine.close();
        self.doc_worker.stop();
        self.worker.stop();
        unsafe {
            PostQuitMessage(0);
        }
    }

    fn ensure_lazy_quick_bar(&mut self) {
        if self.preferences.quick_bar_enabled && self.quick_bar.is_none() {
            let bridge_qb = self.bridge.clone();
            let placement = quick_bar_placement_from_preferences(&self.preferences);
            if let Ok(qb) = QuickBar::create(self.palette, placement, true, move |ev| {
                bridge_qb.send(AppEvent::QuickBar(ev));
            }) {
                self.quick_bar = Some(qb);
                self.refresh_quick_bar_fullscreen();
            }
        }
    }

    fn ensure_lazy_background_ready(&mut self, main_ready: &Cell<bool>) {
        if main_ready.get() {
            return;
        }
        main_ready.set(true);
        if self.webview2_version.is_none() {
            self.webview2_version = detect_webview2_version();
        }
        self.sync_main_view();
    }

    pub(super) fn sync_mouse_hook_active(&self) {
        if let Some(ref mh) = self.mouse_hook {
            let active = should_keep_mouse_hook_active(
                self.popup.is_visible(),
                self.preferences.popup_enabled,
                mh.has_enabled_side_buttons(),
                self.double_tap.as_ref().is_some_and(|dt| dt.is_hook_active()),
                is_foreground_fullscreen_cached(),
            );
            mh.request_active(active);
        }
    }
}

struct LiveDebounceGuard;

impl LiveDebounceGuard {
    fn activate() -> Self {
        ConfigPersister::set_live_debounce_enabled(true);
        Self
    }
}

impl Drop for LiveDebounceGuard {
    fn drop(&mut self) {
        ConfigPersister::set_live_debounce_enabled(false);
        ConfigPersister::global().flush();
    }
}

fn event_is_passive_background_signal(ev: &AppEvent) -> bool {
    matches!(
        ev,
        AppEvent::ForegroundChanged(_) | AppEvent::Mouse(_) | AppEvent::UpdateChecked { silent: true, .. }
    )
}

pub(super) fn should_intercept_popup_escape(
    root_is_popup: bool,
    root_is_main: bool,
    popup_visible: bool,
    popup_pinned: bool,
    popup_dragging: bool,
    overlay_active: bool,
) -> bool {
    if overlay_active || !popup_visible || popup_dragging {
        return false;
    }
    if root_is_popup {
        true
    } else {
        root_is_main && !popup_pinned
    }
}

pub(super) fn should_hijack_ctrl_v_as_image_ocr(
    settings_open: bool,
    clipboard_has_text: bool,
) -> bool {
    !settings_open && !clipboard_has_text
}

// ---------------------------------------------------------------------------
// Public Application Entry Point (Zero-Polling MsgWaitForMultipleObjects Loop)
// ---------------------------------------------------------------------------

pub fn run(instance: SingleInstance, background: bool) -> Result<(), String> {
    let app_dir = app_directory();
    let preferences = load_preferences(None);
    sync_app_theme_mode(&preferences.theme_mode);
    let palette = Palette::for_dark(resolve_dark_mode(&preferences.theme_mode));
    let initial_target = preferences.target.clone();
    let display = load_display_settings(None);
    let interaction = load_interaction_settings(None);
    let glossary = Arc::new(load_glossary(None));
    let profiles_path = app_data_dir().join("model-profiles.json");
    let (legacy_settings, legacy_dev) = if profiles_path.is_file() {
        (ModelSettings::default(), "auto".to_string())
    } else {
        load_legacy_model_settings(Some(&app_dir))
    };
    let profiles = ModelProfilesStore::new(
        legacy_settings,
        legacy_dev,
        Some(app_dir.clone()),
        Some(profiles_path),
    );
    let _debounce_guard = LiveDebounceGuard::activate();
    let startup = StartupRegistration::current();
    let startup_enabled = startup.enabled();
    let history = Arc::new(HistoryStore::open(None)?);
    let engine = Arc::new(LocalEngine::new(app_dir.clone()));
    let ocr_vl_engine = Arc::new(LocalOcrEngine::new(app_dir.clone()));
    let cloud_pool = Arc::new(CloudClientPool::new_with_proxy(ProxyMode::from_pref(
        &preferences.proxy_mode,
    )));

    let active_profile = profiles.current();
    engine.set_model(active_profile.settings.model_path.clone());
    engine.set_preference(&active_profile.inference_device);
    ocr_vl_engine.set_preference(&active_profile.inference_device);

    let (tx, rx) = mpsc::channel::<AppEvent>();
    let bridge = EventBridge::new(tx);

    // Live SQLite counts (`vocab_due_count`, `tm_entry_count`) are populated
    // when `show_main_window()` brings MainWindow onscreen, avoiding 2 table
    // scans during cold `--background` startup.
    let initial_view = MainViewState {
        palette,
        target_code: initial_target.clone(),
        recent_target_languages: preferences.recent_target_languages.clone(),
        model_state: "idle".into(),
        model_pill_label: "正在准备…".into(),
        model_detail_name: String::new(),
        model_detail_device: String::new(),
        result_badge: String::new(),
        status_text: "就绪 · 划词或输入文本开始翻译".into(),
        status_is_error: false,
        status_is_success: false,
        translating: false,
        has_result: false,
        has_segments: false,
        is_polish_result: false,
        polish_diff_enabled: true,
        result_can_preview: false,
        result_preview_active: false,
        result_has_formula_or_table: false,
        source_preview_active: false,
        source_has_formula_or_table: false,
        webview2_version: if background {
            None
        } else {
            detect_webview2_version()
        },
        is_favourite: false,
        speaking_source: false,
        speaking_translation: false,
        copied_feedback: false,
        source_chars: 0,
        glossary_hits: 0,
        vocab_due_count: 0,
        tm_entry_count: 0,
        settings_open: false,
        section: SettingsSection::Model,
        profiles: profiles.names(),
        active_profile: profiles.active_name(),
        model_settings: active_profile.settings.clone(),
        inference_device: active_profile.inference_device.clone(),
        cloud_feedback: String::new(),
        cloud_feedback_error: false,
        cloud_testing: false,
        cloud_fetching_models: false,
        checking_update: false,
        available_update: None,
        display: display.clone(),
        interaction: interaction.clone(),
        preferences: preferences.clone(),
        glossary: (*glossary).clone(),
        startup_enabled,
    };

    // Re-entrancy-safe event drain handle installed once App is constructed
    type DrainHandle = Rc<RefCell<Option<Box<dyn Fn()>>>>;
    let drain_fn: DrainHandle = Rc::new(RefCell::new(None));
    let drain_for_wnd = Rc::clone(&drain_fn);
    let bridge_main = bridge.clone();
    let engine_for_end = Arc::clone(&engine);
    let ocr_vl_for_end = Arc::clone(&ocr_vl_engine);
    let cloud_for_end = Arc::clone(&cloud_pool);
    let webview_env_hub = WebViewEnvHub::new(app_data_dir().join("webview2"));
    let preview_asset_resolver = build_embedded_asset_resolver();
    let webview2_version = initial_view.webview2_version.clone();

    let main_win = MainWindow::create(initial_view, move |act| {
        if matches!(act, MainAction::DrainAppEvents) {
            if let Some(ref f) = *drain_for_wnd.borrow() {
                f();
            }
        } else if matches!(act, MainAction::SessionEnding) {
            // WM_ENDSESSION is synchronous: flush debounced config writes, abort WinHTTP,
            // and tear down llama-server immediately, then drain shutdown cleanly.
            ConfigPersister::global().flush();
            cloud_for_end.abort_active_requests();
            engine_for_end.close();
            ocr_vl_for_end.close();
            bridge_main.send(AppEvent::Main(MainAction::SessionEnding));
            if let Some(ref f) = *drain_for_wnd.borrow() {
                f();
            }
        } else {
            bridge_main.send(AppEvent::Main(act));
        }
    })?;
    main_win.attach_webview_runtime(
        webview_env_hub.clone(),
        Arc::clone(&preview_asset_resolver),
    );
    bridge.attach_hwnd(main_win.hwnd());

    let bridge_popup = bridge.clone();
    let popup = SelectionPopup::create(palette, display.clone(), move |act| {
        bridge_popup.send(AppEvent::Popup(act));
    })?;
    popup.attach_webview_runtime(
        webview_env_hub.clone(),
        Arc::clone(&preview_asset_resolver),
    );
    popup.set_auto_preview_formula(preferences.auto_preview_formula);
    popup.set_target_code(&initial_target);
    popup.set_recent_target_languages(preferences.recent_target_languages.clone());

    let bridge_spotlight = bridge.clone();
    let spotlight = SpotlightBar::create(palette, display.clone(), move |ev| {
        bridge_spotlight.send(AppEvent::Spotlight(ev));
    })?;
    spotlight.attach_webview_runtime(
        webview_env_hub.clone(),
        Arc::clone(&preview_asset_resolver),
    );
    spotlight.set_auto_preview_formula(preferences.auto_preview_formula);

    let bridge_snip = bridge.clone();
    let snip_pins = SnipPinManager::new(move |ev| {
        bridge_snip.send(AppEvent::SnipPin(ev));
    });

    // Skip creating QuickBar's top-most layered D2D window + tooltip HWND when disabled;
    // `ensure_lazy_quick_bar()` creates it on demand the first time the user enables it.
    let quick_bar = if preferences.quick_bar_enabled {
        let bridge_qb = bridge.clone();
        let qb_placement = quick_bar_placement_from_preferences(&preferences);
        QuickBar::create(palette, qb_placement, true, move |ev| {
            bridge_qb.send(AppEvent::QuickBar(ev));
        })
        .ok()
    } else {
        None
    };

    let bridge_speech_err = bridge.clone();
    let bridge_speech_done = bridge.clone();
    let bridge_speech_notice = bridge.clone();
    let speech = Rc::new(Speech::new_with_all_callbacks(
        move |msg| {
            bridge_speech_err.send(AppEvent::SpeechError(msg));
        },
        move || {
            bridge_speech_done.send(AppEvent::SpeechFinished);
        },
        move |notice| {
            bridge_speech_notice.send(AppEvent::SpeechNotice(notice));
        },
    ));
    speech.set_config(build_speech_config(
        &preferences,
        &active_profile.settings.cloud,
    ));

    let icon_path = app_dir.join("assets").join("translator.ico");
    let icon_opt = if icon_path.is_file() {
        Some(icon_path)
    } else {
        None
    };
    let bridge_tray = bridge.clone();
    let tray = TrayIcon::start(icon_opt, startup_enabled, move |te| {
        bridge_tray.send(AppEvent::Tray(te));
    })
    .ok();
    if let Some(ref tray_icon) = tray {
        let bridge_tq = bridge.clone();
        tray_icon.set_quick_event_handler(move |qev| {
            bridge_tq.send(AppEvent::TrayQuick(qev));
        });
        tray_icon.set_quick_bar_checked(preferences.quick_bar_enabled);
    }

    let bridge_hk = bridge.clone();
    let (hotkeys, hotkey_startup_warning) = match HotkeyManager::start_with_spotlight(
        interaction.clone(),
        Some(interaction.spotlight_hotkey.clone()),
        move |he| {
            bridge_hk.send(AppEvent::Hotkey(he));
        },
    ) {
        Ok((mgr, report)) => (Some(mgr), report.conflict_summary()),
        Err(err) => (None, Some(format!("全局快捷键启动失败：{err}"))),
    };

    let bridge_dt = bridge.clone();
    let dt_mod = DoubleTapModifier::from_code(&preferences.double_tap_modifier);
    let double_tap = DoubleTapHook::new(dt_mod, move || {
        bridge_dt.send(AppEvent::DoubleTapTriggered);
    })
    .ok();

    let xb1 = side_button_enabled(&preferences.mouse_xbutton1_action);
    let xb2 = side_button_enabled(&preferences.mouse_xbutton2_action);
    let init_mouse_hook_active = should_keep_mouse_hook_active(
        false,
        preferences.popup_enabled,
        xb1 || xb2,
        dt_mod != DoubleTapModifier::None,
        false,
    );
    let bridge_mouse = bridge.clone();
    let mouse_hook = MouseHook::start_with_initial_state(init_mouse_hook_active, move |me| {
        bridge_mouse.send(AppEvent::Mouse(me));
    })
    .ok();
    if let Some(ref mh) = mouse_hook {
        let bridge_sb = bridge.clone();
        mh.set_side_button_handler(xb1, xb2, move |btn, _x, _y| {
            bridge_sb.send(AppEvent::MouseSideButton(btn));
        });
    }

    // Lazy UIA worker: defers OS thread spawn and `UIAutomationCore.dll` loading
    // until the first selection hover or rich-text upgrade request.
    let uia = UiaWorker::new_lazy(bridge.clone());
    let priority_gate = InteractivePriorityGate::new();
    let worker = TranslationWorker::start(
        Arc::clone(&engine),
        Arc::clone(&ocr_vl_engine),
        Arc::clone(&cloud_pool),
        Arc::clone(&history),
        bridge.clone(),
        priority_gate.clone(),
    );
    let doc_worker = DocTranslationWorker::start(
        Arc::clone(&engine),
        Arc::clone(&cloud_pool),
        bridge.clone(),
        priority_gate,
    );

    FG_BRIDGE.with(|c| *c.borrow_mut() = Some(bridge.clone()));
    let fg_hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            HMODULE::default(),
            Some(fg_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };

    let main_hwnd = main_win.hwnd();
    let main_source_hwnd = main_win.source_hwnd();

    let synced_glossary_ptr = Cell::new(Arc::as_ptr(&glossary) as usize);
    let app = Rc::new(RefCell::new(App {
        app_dir,
        bridge: bridge.clone(),
        main_win,
        popup,
        spotlight,
        snip_pins,
        quick_bar,
        webview_env_hub,
        preview_asset_resolver,
        webview2_version,
        main_result_preview_user_override: None,
        tray,
        hotkeys,
        double_tap,
        mouse_hook,
        uia,
        worker,
        doc_worker,
        engine,
        ocr_vl_engine,
        cloud_pool,
        history,
        profiles,
        speech,
        speech_used_in_session: Rc::new(Cell::new(false)),
        startup,
        startup_enabled,
        fg_hook,
        palette,
        preferences,
        display,
        interaction,
        glossary,
        synced_glossary_ptr,
        target_code: initial_target,
        model_state: "idle".into(),
        cloud_test_seq: 0,
        cloud_models_seq: 0,
        checking_update: false,
        pending_update: None,
        next_job_id: 0,
        main_job: None,
        doc_job: None,
        doc_job_uses_local: false,
        popup_job: None,
        spotlight_job: None,
        ocr_job: None,
        pending_rich_trigger: None,
        pending_replace: None,
        popup_is_screenshot: false,
        popup_badge_from_clipboard: false,
        main_source: RichText::default(),
        main_result: RichText::default(),
        main_last_target: String::new(),
        main_segments: Vec::new(),
        main_record_id: None,
        main_favourite: false,
        main_is_polish: false,
        main_is_word_card: false,
        main_offline_dict: None,
        polish_diff_enabled: true,
        popup_segments: Vec::new(),
        popup_record_id: None,
        popup_favourite: false,
        speaking_role: SpeakingRole::None,
        popup_last_badge: String::new(),
        popup_offline_dict: None,
        popup_word_card_stack: Vec::new(),
        last_context_sentence: None,
        latest_mouse_serial: 0,
        uia_hover_probe_serial: None,
        pending_geom: None,
        compare_review_open: false,
        exiting: false,
    }));

    let main_ready = Rc::new(Cell::new(!background));
    if background {
        // Cold `--background` boot: avoid redundant MainWindow state cloning, disk `is_file()`
        // probing, and WebView2Loader DLL/registry queries until the user first interacts.
        let a = app.borrow();
        if let Some(ref tray) = a.tray {
            tray.set_startup_enabled(a.startup_enabled);
            tray.set_selection_enabled(a.preferences.popup_enabled);
            tray.set_quick_bar_checked(a.preferences.quick_bar_enabled);
            tray.set_tooltip(&a.compute_tray_tooltip());
        }
    } else {
        app.borrow().sync_main_view();
    }
    app.borrow().refresh_quick_bar_fullscreen();
    app.borrow().sync_popup_mouse_dispatch();
    app.borrow().sync_mouse_hook_active();
    if let Some(warn) = hotkey_startup_warning {
        app.borrow().set_main_status(&warn, true, false);
    }
    if !background {
        app.borrow().show_main_window();
    }
    if updater::should_auto_check_updates(
        app.borrow().preferences.auto_check_updates,
        app.borrow().preferences.last_update_check_epoch,
        updater::now_unix_secs(),
    ) {
        unsafe {
            let _ = SetTimer(main_hwnd, TIMER_AUTO_UPDATE_CHECK, 4_000, None);
        }
    }

    // Install re-entrancy-safe drain closure (never double-borrows across modal dialogs)
    let in_dispatch = Rc::new(Cell::new(false));
    let rx_rc = Rc::new(RefCell::new(rx));
    {
        let app_d = Rc::clone(&app);
        let in_d = Rc::clone(&in_dispatch);
        let rx_d = Rc::clone(&rx_rc);
        let bridge_d = bridge.clone();
        let main_ready_d = Rc::clone(&main_ready);
        *drain_fn.borrow_mut() = Some(Box::new(move || {
            if in_d.get() {
                return;
            }
            in_d.set(true);
            loop {
                let batch = {
                    let rx_guard = rx_d.borrow();
                    bridge_d.drain_coalesced(&rx_guard)
                };
                if batch.is_empty() {
                    break;
                }
                for ev in batch {
                    if !main_ready_d.get() && !event_is_passive_background_signal(&ev) {
                        app_d.borrow_mut().ensure_lazy_background_ready(&main_ready_d);
                    }
                    app_d.borrow_mut().handle_event(ev);
                    app_d.borrow_mut().ensure_lazy_quick_bar();
                }
            }
            {
                let a = app_d.borrow();
                a.sync_popup_mouse_dispatch();
                a.sync_mouse_hook_active();
            }
            in_d.set(false);
        }));
    }

    // Zero-polling Win32 main event loop with kernel single-instance event wakeup
    let show_handle = instance.show_event_handle();
    let handles = [show_handle];
    let mut msg = MSG::default();

    'main_loop: loop {
        while unsafe { PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                break 'main_loop;
            }
            // Intercept Esc to dismiss SelectionPopup reliably even when focus is inside
            // MainWindow or child RichEditBoxes, without stealing Esc from ScreenshotOverlay
            // or modal dialogs (which run in their own root HWND / nested modal loop).
            if msg.message == WM_KEYDOWN && msg.wParam.0 == VK_ESCAPE.0 as usize {
                let overlay_on = is_overlay_active();
                if !overlay_on
                    && app.try_borrow().ok().is_some_and(|a| {
                        let handled = a.popup.handle_escape_for_hwnd(msg.hwnd);
                        if handled {
                            a.sync_popup_mouse_dispatch();
                            a.sync_mouse_hook_active();
                        }
                        handled
                    })
                {
                    continue;
                }
                let root = unsafe {
                    let anc = GetAncestor(msg.hwnd, GA_ROOT);
                    if anc.0.is_null() {
                        msg.hwnd
                    } else {
                        anc
                    }
                };
                let popup_flags = app.try_borrow().ok().map(|a| {
                    (
                        a.popup.hwnd(),
                        a.popup.is_visible(),
                        a.popup.is_pinned(),
                        a.popup.is_dragging(),
                    )
                });
                if let Some((active_popup_hwnd, pop_vis, pop_pin, pop_drag)) = popup_flags {
                    if should_intercept_popup_escape(
                        root == active_popup_hwnd,
                        root == main_hwnd,
                        pop_vis,
                        pop_pin,
                        pop_drag,
                        overlay_on,
                    ) {
                        bridge.send(AppEvent::Popup(PopupAction::Close));
                        continue;
                    }
                }
            }
            // Intercept Ctrl+Enter inside source RichEdit so it translates cleanly without inserting a newline
            if msg.message == WM_KEYDOWN
                && msg.hwnd == main_source_hwnd
                && msg.wParam.0 == VK_RETURN.0 as usize
                && ((unsafe { GetKeyState(VK_CONTROL.0 as i32) } as u16) & 0x8000) != 0
            {
                bridge.send(AppEvent::Main(MainAction::Translate));
                continue;
            }
            // Intercept Ctrl+V in main translation view when clipboard holds an image (and NOT text) -> Vision-LLM / OCR
            if msg.message == WM_KEYDOWN
                && (msg.hwnd == main_source_hwnd || msg.hwnd == main_hwnd)
                && msg.wParam.0 == (b'V' as usize)
                && ((unsafe { GetKeyState(VK_CONTROL.0 as i32) } as u16) & 0x8000) != 0
                && ((unsafe { GetKeyState(VK_MENU.0 as i32) } as u16) & 0x8000) == 0
                && should_hijack_ctrl_v_as_image_ocr(
                    app.borrow().main_win.is_settings_open(),
                    clipboard_has_unicode_text(),
                )
            {
                if let Ok(Some((bytes, mime))) = read_clipboard_encoded_image(main_hwnd) {
                    bridge.send(AppEvent::OcrClipboardEncodedImage { bytes, mime });
                    continue;
                }
                if let Ok(Some((width, height, bgra))) = read_clipboard_image_bgra(main_hwnd) {
                    bridge.send(AppEvent::Main(MainAction::OcrClipboardImage {
                        width,
                        height,
                        bgra,
                    }));
                    continue;
                }
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Block with 0.00% CPU until either a Win32 message OR second-instance Show event arrives
        let wait = unsafe {
            MsgWaitForMultipleObjects(Some(&handles), false, u32::MAX, QS_ALLINPUT)
        };
        if wait == WAIT_OBJECT_0 {
            if let Ok(mut a) = app.try_borrow_mut() {
                a.ensure_lazy_background_ready(&main_ready);
                a.show_main_window();
            }
        }
    }

    // Ensure clean teardown if loop exited via external WM_QUIT
    app.borrow_mut().shutdown();
    Ok(())
}
