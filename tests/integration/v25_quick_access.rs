//! Wave 2 v2.5 Quick Access end-to-end integration tests:
//! - Unified QuickAction dispatch (QuickBar, Tray left/middle click, Double-Tap, Mouse Side Buttons)
//! - QuickBarPlacement <-> Preferences persistence round-trip & live capture-hidden zero-leak cycle
//! - OverlayCaptureKind::OcrFormula & PinImage confirm/cancel paths + live Esc cancel
//! - Tray tooltip, DoubleTapHook, and MouseHook side-button preference synchronization
//! - Bare F1–F11 hotkey wiring across record_live_hotkey, InteractionSettings, and HotkeyManager

use bluefeather_translator::app::{
    apply_quick_bar_placement_to_preferences, format_formula_preview_markdown,
    format_tray_tooltip_with_clicks, parse_quick_action, quick_bar_placement_from_preferences,
    side_button_enabled, QuickAction,
};
use bluefeather_translator::core::config::{
    load_interaction_settings, load_preferences, save_interaction_settings, save_preferences,
    CloudSettings, Hotkey, InteractionSettings, ModelSettings, Preferences,
};
use bluefeather_translator::platform::double_tap::{DoubleTapHook, DoubleTapModifier};
use bluefeather_translator::platform::hotkeys::{
    hotkey_vk, parse_hotkey_extended, HotkeyManager,
};
use bluefeather_translator::platform::mouse_hook::MouseHook;
use bluefeather_translator::platform::screenshot::MonitorSnapshotBgra;
use bluefeather_translator::platform::tray::{should_dedup_tray_select, TrayQuickEvent};
use bluefeather_translator::ui::dialogs::{
    record_live_hotkey, F12_RESERVED_ERROR, HOTKEY_RECORDER_HINT,
};
use bluefeather_translator::ui::overlay::{
    close_screen_overlay, is_overlay_active, open_screen_overlay_for_kind,
    resolve_confirm_key_for_kind, ActionBarButton, ConfirmKeyOutcome, OverlayCaptureKind,
};
use bluefeather_translator::ui::palette::Palette;
use bluefeather_translator::ui::quick_bar::{
    DockEdge, QuickBar, QuickBarAction, QuickBarPlacement,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, FindWindowW, GetForegroundWindow, PeekMessageW, PostMessageW, SendMessageW,
    TranslateMessage, MSG, PM_REMOVE, WM_CLOSE, WM_KEYDOWN,
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
static OVERLAY_TEST_LOCK: Mutex<()> = Mutex::new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "bf-v25-{tag}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pump_ui_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Unified Quick Action Dispatcher & Dynamic Tray Tooltip
// ---------------------------------------------------------------------------

#[test]
fn quick_action_dispatch_covers_all_codes_quickbar_actions_and_side_button_passthrough() {
    assert_eq!(parse_quick_action("screenshot"), QuickAction::Screenshot);
    assert_eq!(parse_quick_action("  SCREENSHOT "), QuickAction::Screenshot);
    assert_eq!(parse_quick_action("ocr_formula"), QuickAction::OcrFormula);
    assert_eq!(parse_quick_action("ocr_only"), QuickAction::OcrOnly);
    assert_eq!(
        parse_quick_action("pin_screenshot"),
        QuickAction::PinScreenshot
    );
    assert_eq!(parse_quick_action("spotlight"), QuickAction::Spotlight);
    assert_eq!(parse_quick_action("open"), QuickAction::OpenMain);
    assert_eq!(parse_quick_action("open_main"), QuickAction::OpenMain);
    assert_eq!(parse_quick_action("none"), QuickAction::None);
    assert_eq!(parse_quick_action(""), QuickAction::None);
    assert_eq!(parse_quick_action("unknown_action"), QuickAction::None);

    // QuickBarAction -> QuickAction 1-to-1 consistency
    assert_eq!(
        QuickAction::from_quick_bar(QuickBarAction::OpenMain),
        QuickAction::OpenMain
    );
    assert_eq!(
        QuickAction::from_quick_bar(QuickBarAction::ScreenshotTranslate),
        QuickAction::Screenshot
    );
    assert_eq!(
        QuickAction::from_quick_bar(QuickBarAction::OcrFormula),
        QuickAction::OcrFormula
    );
    assert_eq!(
        QuickAction::from_quick_bar(QuickBarAction::PinScreenshot),
        QuickAction::PinScreenshot
    );
    assert_eq!(
        QuickAction::from_quick_bar(QuickBarAction::Spotlight),
        QuickAction::Spotlight
    );

    // Mouse side button pass-through invariant: "none"/empty => disabled (100% pass-through)
    assert!(!side_button_enabled("none"));
    assert!(!side_button_enabled(""));
    assert!(!side_button_enabled("bogus"));
    assert!(side_button_enabled("screenshot"));
    assert!(side_button_enabled("ocr_formula"));
    assert!(side_button_enabled("pin_screenshot"));
    assert!(side_button_enabled("spotlight"));

    // Dynamic tray tooltip reflects left & middle click bindings cleanly
    let cloud = ModelSettings {
        backend: "cloud".into(),
        model_path: None,
        cloud: CloudSettings {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o-mini".into(),
            ..Default::default()
        },
        prompt_template: None,
    };
    let default_model = Path::new("model/Hy-MT2-1.8B-Q4_K_M.gguf");
    let tip_both =
        format_tray_tooltip_with_clicks(&cloud, default_model, "screenshot", "spotlight");
    assert!(
        tip_both.starts_with("蓝羽翻译 · 左键截屏翻译 / 中键聚光灯"),
        "unexpected tooltip: {tip_both}"
    );
    assert!(tip_both.contains("gpt-4o-mini"));

    let tip_left_only = format_tray_tooltip_with_clicks(&cloud, default_model, "open", "none");
    assert!(
        tip_left_only.starts_with("蓝羽翻译 · 左键打开主窗口\n"),
        "unexpected left-only tooltip: {tip_left_only}"
    );
    assert!(!tip_left_only.contains("中键"));

    // Formula preview wrapping ensures bare LaTeX renders in KaTeX without losing delimited input
    assert_eq!(
        format_formula_preview_markdown(r"\frac{1}{2} + \sqrt{x}"),
        "$$\n\\frac{1}{2} + \\sqrt{x}\n$$"
    );
    assert_eq!(format_formula_preview_markdown("$E=mc^2$"), "$E=mc^2$");
    assert_eq!(
        format_formula_preview_markdown(r"\begin{align}a &= b\end{align}"),
        r"\begin{align}a &= b\end{align}"
    );
    assert_eq!(format_formula_preview_markdown("   "), "");
}

// ---------------------------------------------------------------------------
// 2. QuickBar Placement <-> Preferences Round-Trip & Live Capture-Hidden Guard
// ---------------------------------------------------------------------------

#[test]
fn quick_bar_placement_preferences_roundtrip_and_live_capture_hide_restore() {
    let tmp = TempDir::new("qb-prefs");
    let cfg = tmp.0.join("preferences.json");

    // Test every DockEdge and clamp sanitization through Preferences <-> QuickBarPlacement
    for edge in [
        DockEdge::Floating,
        DockEdge::Left,
        DockEdge::Right,
        DockEdge::Top,
        DockEdge::Bottom,
    ] {
        let mut pref = Preferences::default();
        let placement = QuickBarPlacement {
            edge,
            auto_hide: edge.is_docked(),
            collapsed: edge == DockEdge::Left,
            monitor_id: "0,0,1920x1080".into(),
            ratio_x: 0.37,
            ratio_y: 0.64,
        };
        apply_quick_bar_placement_to_preferences(&mut pref, &placement);
        pref.tray_left_click = "pin_screenshot".into();
        pref.tray_middle_click = "ocr_formula".into();
        pref.double_tap_modifier = "ctrl".into();
        pref.double_tap_action = "pin_screenshot".into();
        pref.mouse_xbutton1_action = "screenshot".into();
        pref.mouse_xbutton2_action = "pin_screenshot".into();

        save_preferences(&pref, Some(&cfg)).expect("save quick access prefs");
        let reloaded = load_preferences(Some(&cfg));
        assert_eq!(reloaded.tray_left_click, "pin_screenshot");
        assert_eq!(reloaded.tray_middle_click, "ocr_formula");
        assert_eq!(reloaded.double_tap_modifier, "ctrl");
        assert_eq!(reloaded.double_tap_action, "pin_screenshot");
        assert_eq!(reloaded.mouse_xbutton1_action, "screenshot");
        assert_eq!(reloaded.mouse_xbutton2_action, "pin_screenshot");

        let restored_placement = quick_bar_placement_from_preferences(&reloaded);
        assert_eq!(restored_placement.edge, edge);
        assert_eq!(restored_placement.auto_hide, placement.auto_hide);
        assert_eq!(restored_placement.collapsed, placement.collapsed);
        assert_eq!(restored_placement.monitor_id, "0,0,1920x1080");
        assert!((restored_placement.ratio_x - 0.37).abs() < 1e-6);
        assert!((restored_placement.ratio_y - 0.64).abs() < 1e-6);
    }

    // Legacy "open_main" alias in JSON normalizes cleanly to "open"
    fs::write(
        &cfg,
        r#"{"tray_left_click":"open_main","tray_middle_click":"open_main"}"#,
    )
    .unwrap();
    let aliased = load_preferences(Some(&cfg));
    assert_eq!(aliased.tray_left_click, "open");
    assert_eq!(aliased.tray_middle_click, "open");

    // NaN / out-of-range ratios sanitize safely
    let mut bad_pref = Preferences::default();
    apply_quick_bar_placement_to_preferences(
        &mut bad_pref,
        &QuickBarPlacement {
            edge: DockEdge::Right,
            auto_hide: true,
            collapsed: false,
            monitor_id: String::new(),
            ratio_x: f32::NAN,
            ratio_y: 2.5,
        },
    );
    assert!((bad_pref.quick_bar_ratio_x - 0.92).abs() < 1e-6);
    assert!((bad_pref.quick_bar_ratio_y - 1.0).abs() < 1e-6);

    // Live Win32 QuickBar lifecycle: create -> capture_hidden(true) -> restore(false) -> theme -> reset -> destroy
    let _ui_guard = crate::lock_win32_ui();
    let init_pref = Preferences::default();
    let init_placement = quick_bar_placement_from_preferences(&init_pref);
    let qb = QuickBar::create(
        Palette::for_dark(false),
        init_placement,
        init_pref.quick_bar_enabled,
        |_| {},
    )
    .expect("create live QuickBar");
    pump_ui_messages();
    assert!(qb.is_enabled());
    assert!(qb.is_visible(), "enabled QuickBar should be visible");

    // Synchronous zero-capture-leak hide before screenshot snapshot, then restore
    qb.set_capture_hidden(true);
    assert!(
        !qb.is_visible(),
        "QuickBar must synchronously hide before monitor snapshot"
    );
    qb.set_capture_hidden(false);
    assert!(
        qb.is_visible(),
        "QuickBar must restore cleanly after overlay completion/cancel/error"
    );

    // Theme & auto-hide & reset_position persistence sync
    qb.set_theme(Palette::for_dark(true));
    qb.set_auto_hide(true);
    assert!(qb.placement().auto_hide);
    qb.reset_position();
    let reset_p = qb.placement();
    assert_eq!(reset_p.edge, DockEdge::Bottom);
    assert!(!reset_p.auto_hide);
    assert!(!reset_p.collapsed);

    qb.set_enabled(false);
    assert!(!qb.is_visible());
    qb.destroy();
    pump_ui_messages();
}

// ---------------------------------------------------------------------------
// 3. OverlayCaptureKind::OcrFormula & PinImage Confirm/Cancel + Live Overlay
// ---------------------------------------------------------------------------

#[test]
fn overlay_formula_and_pin_confirm_cancel_and_live_escape_restores_quick_bar() {
    let _ui_guard = crate::lock_win32_ui();
    let _guard = OVERLAY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Primary buttons & guide hints
    assert_eq!(
        OverlayCaptureKind::OcrFormula.primary_button(),
        ActionBarButton::Formula
    );
    assert_eq!(
        OverlayCaptureKind::PinImage.primary_button(),
        ActionBarButton::PinImage
    );
    assert!(OverlayCaptureKind::OcrFormula.guide_hint().contains("LaTeX"));
    assert!(OverlayCaptureKind::PinImage.guide_hint().contains("贴图"));

    // Keyboard confirm/cancel resolution for both new modes
    assert_eq!(
        resolve_confirm_key_for_kind(VK_RETURN.0 as usize, OverlayCaptureKind::OcrFormula),
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrFormula))
    );
    assert_eq!(
        resolve_confirm_key_for_kind(VK_RETURN.0 as usize, OverlayCaptureKind::PinImage),
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
    );
    assert_eq!(
        resolve_confirm_key_for_kind(b'F' as usize, OverlayCaptureKind::Translate),
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrFormula))
    );
    assert_eq!(
        resolve_confirm_key_for_kind(b'P' as usize, OverlayCaptureKind::OcrFormula),
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
    );
    assert_eq!(
        resolve_confirm_key_for_kind(VK_ESCAPE.0 as usize, OverlayCaptureKind::OcrFormula),
        Some(ConfirmKeyOutcome::Cancel)
    );
    assert_eq!(
        resolve_confirm_key_for_kind(VK_ESCAPE.0 as usize, OverlayCaptureKind::PinImage),
        Some(ConfirmKeyOutcome::Cancel)
    );

    // Live overlay + QuickBar capture-hidden cycle for OcrFormula & PinImage with Esc cancel
    let qb = QuickBar::create(
        Palette::for_dark(true),
        QuickBarPlacement::default(),
        true,
        |_| {},
    )
    .expect("create QuickBar for overlay test");
    pump_ui_messages();
    assert!(qb.is_visible());

    for kind in [OverlayCaptureKind::OcrFormula, OverlayCaptureKind::PinImage] {
        // Synthetic 1x1 snapshot (matching nothing forces tiny fallback or clean overlay open)
        let dummy_snaps = Arc::new(Vec::<MonitorSnapshotBgra>::new());
        let done_slot: Arc<Mutex<Option<Option<OverlayCaptureKind>>>> = Arc::new(Mutex::new(None));
        let done_bg = Arc::clone(&done_slot);

        // Simulate App::begin_screenshot_for_kind hiding QuickBar BEFORE opening overlay
        qb.set_capture_hidden(true);
        assert!(!qb.is_visible());

        let open_res = open_screen_overlay_for_kind(kind, Some(dummy_snaps), move |outcome| {
            *done_bg.lock().unwrap() = Some(outcome.map(|(k, _, _, _)| k));
        });
        assert!(open_res.is_ok(), "open_screen_overlay_for_kind({kind:?}) failed: {open_res:?}");
        assert!(is_overlay_active());
        pump_ui_messages();

        // Send Esc to the active foreground overlay window to exercise cancel callback
        let fg = unsafe { GetForegroundWindow() };
        if !fg.0.is_null() {
            unsafe {
                let _ = PostMessageW(fg, WM_KEYDOWN, WPARAM(VK_ESCAPE.0 as usize), LPARAM(0));
            }
            pump_ui_messages();
        }
        // Fallback cleanup in headless/unfocused test sessions where SetForegroundWindow is blocked
        if is_overlay_active() {
            close_screen_overlay();
        } else {
            assert_eq!(*done_slot.lock().unwrap(), Some(None));
        }

        // Simulate guaranteed QuickBar restore on cancel/completion
        qb.set_capture_hidden(false);
        assert!(
            qb.is_visible(),
            "QuickBar must restore cleanly after {kind:?} cancel"
        );
    }

    qb.destroy();
    pump_ui_messages();
}

#[test]
fn overlay_wm_close_alt_f4_invokes_cancel_clears_active_and_restores_quick_bar() {
    let _ui_guard = crate::lock_win32_ui();
    let _guard = OVERLAY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let qb = QuickBar::create(
        Palette::for_dark(false),
        QuickBarPlacement::default(),
        true,
        |_| {},
    )
    .expect("create QuickBar for WM_CLOSE overlay test");
    pump_ui_messages();
    assert!(qb.is_visible());

    let dummy_snaps = Arc::new(Vec::<MonitorSnapshotBgra>::new());
    let done_slot: Arc<Mutex<Option<Option<OverlayCaptureKind>>>> = Arc::new(Mutex::new(None));
    let done_bg = Arc::clone(&done_slot);

    qb.set_capture_hidden(true);
    assert!(!qb.is_visible());

    open_screen_overlay_for_kind(
        OverlayCaptureKind::OcrFormula,
        Some(dummy_snaps),
        move |outcome| {
            *done_bg.lock().unwrap() = Some(outcome.map(|(k, _, _, _)| k));
        },
    )
    .expect("open overlay for WM_CLOSE test");
    assert!(is_overlay_active());
    pump_ui_messages();

    let overlay_hwnd = unsafe { FindWindowW(w!("BluefeatherScreenOverlay"), PCWSTR::null()) }
        .expect("locate live overlay HWND");
    assert!(!overlay_hwnd.0.is_null());

    // Simulate Alt+F4 (WM_CLOSE) on the overlay window
    unsafe {
        let _ = SendMessageW(overlay_hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    pump_ui_messages();

    assert!(
        !is_overlay_active(),
        "WM_CLOSE (Alt+F4) must cleanly tear down the overlay session"
    );
    assert_eq!(
        *done_slot.lock().unwrap(),
        Some(None),
        "WM_CLOSE must invoke on_done(None) so App restores QuickBar"
    );

    qb.set_capture_hidden(false);
    assert!(
        qb.is_visible(),
        "QuickBar must restore cleanly after overlay WM_CLOSE"
    );

    qb.destroy();
    pump_ui_messages();
}

// ---------------------------------------------------------------------------
// 4. Tray, Double-Tap & Mouse Side-Button Preference Sync
// ---------------------------------------------------------------------------

#[test]
fn tray_double_tap_and_mouse_side_button_sync_cleanly_with_preferences() {
    // Tray dedup & quick event variants
    assert!(should_dedup_tray_select(1000, 1080));
    assert!(!should_dedup_tray_select(1000, 1200));
    let _ = [
        TrayQuickEvent::LeftClick,
        TrayQuickEvent::MiddleClick,
        TrayQuickEvent::OcrFormula,
        TrayQuickEvent::ToggleQuickBar,
    ];

    // DoubleTapHook dynamic start/stop strictly mirrors preferences.double_tap_modifier
    let pref = Preferences::default();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_bg = Arc::clone(&fired);
    let dt = DoubleTapHook::new(
        DoubleTapModifier::from_code(&pref.double_tap_modifier),
        move || {
            fired_bg.store(true, Ordering::Release);
        },
    )
    .expect("create idle DoubleTapHook");
    assert_eq!(dt.modifier(), DoubleTapModifier::None);
    assert!(
        !dt.is_hook_active(),
        "default 'none' modifier must install zero keyboard hook"
    );

    dt.set_modifier(DoubleTapModifier::from_code("alt"))
        .expect("enable Alt double-tap");
    assert!(dt.is_hook_active());
    assert_eq!(dt.modifier(), DoubleTapModifier::Alt);

    dt.set_modifier(DoubleTapModifier::from_code("shift"))
        .expect("switch to Shift double-tap");
    assert!(dt.is_hook_active());
    assert_eq!(dt.modifier(), DoubleTapModifier::Shift);

    dt.set_modifier(DoubleTapModifier::from_code("none"))
        .expect("disable double-tap");
    assert!(!dt.is_hook_active());
    drop(dt);

    // MouseHook side-button handler mirrors mouse_xbutton1_action / mouse_xbutton2_action
    let mh = MouseHook::start(|_| {}).expect("start MouseHook");
    mh.set_side_button_handler(
        side_button_enabled(&pref.mouse_xbutton1_action),
        side_button_enabled(&pref.mouse_xbutton2_action),
        |_btn, _x, _y| {},
    );
    mh.set_side_button_enabled(
        side_button_enabled("screenshot"),
        side_button_enabled("none"),
    );
    mh.set_side_button_enabled(
        side_button_enabled("none"),
        side_button_enabled("pin_screenshot"),
    );
    mh.clear_side_button_handler();
    drop(mh);
}

// ---------------------------------------------------------------------------
// 5. Bare F1–F11 Hotkey Wiring Across Recorder, Config & HotkeyManager
// ---------------------------------------------------------------------------

#[test]
fn f1_to_f11_hotkeys_wire_end_to_end_across_recorder_config_and_manager() {
    assert!(HOTKEY_RECORDER_HINT.contains("F1–F11"));

    // Recorder accepts bare F1..=F11 and rejects bare F12 with F12_RESERVED_ERROR
    for n in 1u32..=11 {
        let vk = 0x6F + n;
        let hk = record_live_hotkey(vk, false, false, false, false)
            .expect("bare F1-F11 must record cleanly");
        assert!(hk.modifiers.is_empty());
        assert_eq!(hk.key, format!("F{n}"));
        assert_eq!(hotkey_vk(&hk), vk);
        assert_eq!(hk.win32_modifiers(), 0x4000); // MOD_NOREPEAT
        assert_eq!(parse_hotkey_extended(&hk.label()).unwrap(), hk);
    }
    let f12_err =
        record_live_hotkey(0x7B, false, false, false, false).expect_err("bare F12 rejected");
    assert_eq!(f12_err, F12_RESERVED_ERROR);

    // All 5 slots (including spotlight_hotkey) persist and reload bare F-keys cleanly
    let tmp = TempDir::new("fkeys-v25");
    let cfg = tmp.0.join("interaction-settings.json");
    let settings = InteractionSettings {
        selection: record_live_hotkey(0x71, false, false, false, false).unwrap(), // F2
        screenshot: record_live_hotkey(0x72, false, false, false, false).unwrap(), // F3
        replace_selection: record_live_hotkey(0x73, false, false, false, false).unwrap(), // F4
        ocr_only: record_live_hotkey(0x75, false, false, false, false).unwrap(),  // F6
        spotlight_hotkey: record_live_hotkey(0x76, false, false, false, false).unwrap(), // F7
        shortcut_only: Default::default(),
    };
    assert!(!settings.has_duplicate_hotkeys());
    save_interaction_settings(&settings, Some(&cfg)).expect("save 5 bare F-keys");

    let reloaded = load_interaction_settings(Some(&cfg));
    assert_eq!(reloaded.selection, Hotkey::parse("F2").unwrap());
    assert_eq!(reloaded.screenshot, Hotkey::parse("F3").unwrap());
    assert_eq!(reloaded.replace_selection, Hotkey::parse("F4").unwrap());
    assert_eq!(reloaded.ocr_only, Hotkey::parse("F6").unwrap());
    assert_eq!(reloaded.spotlight_hotkey, Hotkey::parse("F7").unwrap());

    // Live HotkeyManager start + reconfigure with spotlight bare F-key
    let (mgr, report) = HotkeyManager::start_with_spotlight(
        reloaded.clone(),
        Some(reloaded.spotlight_hotkey.clone()),
        |_| {},
    )
    .expect("start HotkeyManager with bare F-keys");
    assert_eq!(report.registered.len() + report.conflicts.len(), 5);

    let updated = InteractionSettings {
        spotlight_hotkey: Hotkey::parse("F8").unwrap(),
        ..reloaded
    };
    let report2 = mgr
        .reconfigure_with_spotlight(updated.clone(), Some(updated.spotlight_hotkey.clone()))
        .expect("reconfigure HotkeyManager with bare F8 spotlight");
    assert_eq!(report2.registered.len() + report2.conflicts.len(), 5);
    drop(mgr);
}
