//! Integration & unit tests for Wave 1A quick triggers:
//! - Single-key `F1`–`F11` hotkeys (with bare `F12` rejection) in `config.rs` & `hotkeys.rs`
//! - `Preferences` quick-trigger & floating Quick Bar schema + legacy compat
//! - Fullscreen foreground detector (`fullscreen.rs`)
//! - System tray `NOTIFYICON_VERSION_4` click deduplication (`tray.rs`)
//! - Double-tap modifier state machine & on-demand `WH_KEYBOARD_LL` lifecycle (`double_tap.rs`)
//! - Mouse side-button extraction, activity counter, and handler lifecycle (`mouse_hook.rs`)

use bluefeather_translator::core::config::{
    load_interaction_settings, load_preferences, save_interaction_settings, save_preferences,
    Hotkey, InteractionSettings, Preferences,
};
use bluefeather_translator::platform::double_tap::{
    DoubleTapHook, DoubleTapModifier, DoubleTapStateMachine, COOLDOWN_MS, MAX_GAP_MS, MAX_HOLD_MS,
};
use bluefeather_translator::platform::fullscreen::{
    is_excluded_shell_class, is_foreground_fullscreen, is_rect_covering_monitor,
};
use bluefeather_translator::platform::hotkeys::{
    hotkey_from_live_key_extended, hotkey_vk, parse_hotkey_extended, HotkeyManager,
};
use bluefeather_translator::platform::mouse_hook::{
    extract_xbutton, is_popup_dispatch_active, mouse_activity_seq, set_popup_dispatch_active,
    MouseHook,
};
use bluefeather_translator::platform::tray::{
    should_dedup_tray_select, TrayQuickEvent, TRAY_SELECT_DEDUP_MS,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "bf-qt-{tag}-{}-{}",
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

// ---------------------------------------------------------------------------
// 1. Single-key F1-F11 hotkeys (config.rs + hotkeys.rs)
// ---------------------------------------------------------------------------

#[test]
fn single_function_keys_f1_to_f11_parse_record_display_and_reject_bare_f12() {
    for n in 1u32..=11 {
        let expected_name = format!("F{n}");
        let expected_vk = 0x6F + n;

        let hk = Hotkey::parse(&expected_name).expect("bare F1-F11 must parse");
        assert!(hk.modifiers.is_empty());
        assert_eq!(hk.key, expected_name);
        assert_eq!(hk.label(), expected_name);
        assert_eq!(hk.display(), expected_name);
        assert_eq!(hk.vk(), expected_vk);
        assert_eq!(hotkey_vk(&hk), expected_vk);
        // Only MOD_NOREPEAT (0x4000) when no modifiers are set.
        assert_eq!(hk.win32_modifiers(), 0x4000);

        // Lowercase / whitespace-padded also parses cleanly.
        let lower = Hotkey::parse(&format!("  f{n}  ")).expect("lowercase bare F-key");
        assert_eq!(lower, hk);

        // Extended parser matches identically.
        let ext = parse_hotkey_extended(&expected_name).expect("extended bare F1-F11");
        assert_eq!(ext, hk);

        // Live-key recording accepts bare F1-F11 without modifiers.
        let live = Hotkey::from_live_key(false, false, false, false, expected_vk)
            .expect("live bare F1-F11");
        assert_eq!(live, hk);
        let live_ext = hotkey_from_live_key_extended(false, false, false, false, expected_vk)
            .expect("live extended bare F1-F11");
        assert_eq!(live_ext, hk);
    }

    // Bare F12 MUST be rejected (reserved by Windows kernel debugger) with clear message.
    let err_f12 = Hotkey::parse("F12").expect_err("bare F12 must be rejected");
    assert!(err_f12.contains("F12"), "expected clear F12 error, got: {err_f12}");
    let err_f12_ext = parse_hotkey_extended("f12").expect_err("extended bare f12 must be rejected");
    assert!(
        err_f12_ext.contains("F12"),
        "expected clear F12 error, got: {err_f12_ext}"
    );
    assert!(Hotkey::from_live_key(false, false, false, false, 0x7B).is_none());
    assert!(hotkey_from_live_key_extended(false, false, false, false, 0x7B).is_none());

    // Modifier + F12 remains allowed.
    let ctrl_f12 = Hotkey::parse("Ctrl+F12").expect("Ctrl+F12 allowed");
    assert_eq!(ctrl_f12.display(), "Ctrl + F12");
    assert_eq!(
        Hotkey::from_live_key(true, false, false, false, 0x7B),
        Some(ctrl_f12.clone())
    );
    assert_eq!(parse_hotkey_extended("Ctrl+F12").unwrap(), ctrl_f12);

    // Bare A-Z, 0-9, Space, Shift-only F-key, F0, F13, empty string must still be rejected.
    for bad in ["", "A", "Z", "0", "9", "Space", "Shift+A", "Shift+Space", "Shift+F1", "F0", "F13"]
    {
        assert!(
            Hotkey::parse(bad).is_err(),
            "Hotkey::parse should reject `{bad}`"
        );
        assert!(
            parse_hotkey_extended(bad).is_err(),
            "parse_hotkey_extended should reject `{bad}`"
        );
    }
    assert!(Hotkey::from_live_key(false, false, false, false, b'A' as u32).is_none());
    assert!(Hotkey::from_live_key(false, false, false, false, b'5' as u32).is_none());
    assert!(Hotkey::from_live_key(false, false, false, false, VK_SPACE.0 as u32).is_none());
    assert!(Hotkey::from_live_key(false, false, true, false, 0x70).is_none()); // Shift+F1
    assert!(hotkey_from_live_key_extended(false, false, false, false, VK_SPACE.0 as u32).is_none());
}

#[test]
fn interaction_settings_roundtrips_single_function_keys_and_registers_with_mod_norepeat() {
    let tmp = TempDir::new("fkeys");
    let cfg = tmp.0.join("interaction-settings.json");

    let custom = InteractionSettings {
        selection: Hotkey::parse("F2").unwrap(),
        screenshot: Hotkey::parse("F4").unwrap(),
        replace_selection: Hotkey::parse("Ctrl+Alt+R").unwrap(),
        ocr_only: Hotkey::parse("F6").unwrap(),
        spotlight_hotkey: Hotkey::parse("Ctrl+Alt+Space").unwrap(),
        shortcut_only: Default::default(),
    };
    assert!(!custom.has_duplicate_hotkeys());
    save_interaction_settings(&custom, Some(&cfg)).expect("save single-key settings");

    let reloaded = load_interaction_settings(Some(&cfg));
    assert_eq!(reloaded.selection.display(), "F2");
    assert_eq!(reloaded.screenshot.display(), "F4");
    assert_eq!(reloaded.ocr_only.display(), "F6");
    assert_eq!(reloaded.screenshot.win32_modifiers(), 0x4000);
    assert_eq!(reloaded.screenshot.vk(), 0x73);
    assert!(!reloaded.has_duplicate_hotkeys());

    // Duplicate detection distinguishes bare F4 from Ctrl+F4 and catches two bare F4s.
    let mut dup = reloaded.clone();
    dup.selection = Hotkey::parse("Ctrl+F4").unwrap();
    assert!(!dup.has_duplicate_hotkeys());
    dup.selection = Hotkey::parse("F4").unwrap();
    assert!(dup.has_duplicate_hotkeys());

    // Live HotkeyManager registers/accounts for all 4 slots including bare F-keys cleanly.
    let (_mgr, report) = HotkeyManager::start_with_spotlight(reloaded, None, |_| {})
        .expect("start hotkey manager");
    assert_eq!(report.registered.len() + report.conflicts.len(), 4);
}

// ---------------------------------------------------------------------------
// 2. Preferences quick-trigger & floating Quick Bar schema
// ---------------------------------------------------------------------------

#[test]
fn preferences_quick_trigger_and_quick_bar_defaults_legacy_compat_roundtrip_and_sanitization() {
    let def = Preferences::default();
    assert_eq!(def.tray_left_click, "open");
    assert_eq!(def.tray_middle_click, "screenshot");
    assert_eq!(def.double_tap_modifier, "none");
    assert_eq!(def.double_tap_action, "screenshot");
    assert_eq!(def.mouse_xbutton1_action, "none");
    assert_eq!(def.mouse_xbutton2_action, "none");
    assert!(def.quick_bar_enabled);
    assert!(!def.quick_bar_auto_hide);
    assert!(!def.quick_bar_collapsed);
    assert_eq!(def.quick_bar_edge, "bottom");
    assert_eq!(def.quick_bar_monitor_id, "");
    assert!((def.quick_bar_ratio_x - 0.92).abs() < 1e-6);
    assert!((def.quick_bar_ratio_y - 0.94).abs() < 1e-6);

    // Legacy JSON without any of the 13 new fields deserializes cleanly via serde & load_preferences.
    let legacy_json = r#"{
        "target": "zh",
        "popup_enabled": true,
        "window_width": 920,
        "window_height": 540,
        "window_x": null,
        "window_y": null,
        "maximized": false,
        "history_enabled": true,
        "cache_enabled": true,
        "idle_minutes": 10,
        "ocr_layout": "auto",
        "ocr_engine": "auto",
        "tone": "standard"
    }"#;
    let parsed: Preferences = serde_json::from_str(legacy_json).expect("legacy prefs serde");
    assert_eq!(parsed.tray_left_click, "open");
    assert_eq!(parsed.tray_middle_click, "screenshot");
    assert_eq!(parsed.double_tap_modifier, "none");
    assert_eq!(parsed.double_tap_action, "screenshot");
    assert_eq!(parsed.mouse_xbutton1_action, "none");
    assert_eq!(parsed.mouse_xbutton2_action, "none");
    assert!(parsed.quick_bar_enabled);
    assert!(!parsed.quick_bar_auto_hide);
    assert!(!parsed.quick_bar_collapsed);
    assert_eq!(parsed.quick_bar_edge, "bottom");
    assert_eq!(parsed.quick_bar_monitor_id, "");
    assert!((parsed.quick_bar_ratio_x - 0.92).abs() < 1e-6);
    assert!((parsed.quick_bar_ratio_y - 0.94).abs() < 1e-6);

    let tmp = TempDir::new("prefs");
    let cfg = tmp.0.join("preferences.json");
    fs::write(&cfg, legacy_json).unwrap();
    let loaded_legacy = load_preferences(Some(&cfg));
    assert_eq!(loaded_legacy.tray_left_click, "open");
    assert_eq!(loaded_legacy.tray_middle_click, "screenshot");
    assert!(loaded_legacy.quick_bar_enabled);
    assert_eq!(loaded_legacy.quick_bar_edge, "bottom");

    // Full non-default roundtrip via save_preferences + load_preferences.
    let custom = Preferences {
        tray_left_click: "ocr_formula".into(),
        tray_middle_click: "none".into(),
        double_tap_modifier: "alt".into(),
        double_tap_action: "spotlight".into(),
        mouse_xbutton1_action: "screenshot".into(),
        mouse_xbutton2_action: "ocr_formula".into(),
        quick_bar_enabled: false,
        quick_bar_auto_hide: true,
        quick_bar_collapsed: true,
        quick_bar_edge: "right".into(),
        quick_bar_monitor_id: r"\\.\DISPLAY2".into(),
        quick_bar_ratio_x: 0.25,
        quick_bar_ratio_y: 0.75,
        ..Default::default()
    };
    save_preferences(&custom, Some(&cfg)).expect("save custom prefs");
    let reloaded = load_preferences(Some(&cfg));
    assert_eq!(reloaded.tray_left_click, "ocr_formula");
    assert_eq!(reloaded.tray_middle_click, "none");
    assert_eq!(reloaded.double_tap_modifier, "alt");
    assert_eq!(reloaded.double_tap_action, "spotlight");
    assert_eq!(reloaded.mouse_xbutton1_action, "screenshot");
    assert_eq!(reloaded.mouse_xbutton2_action, "ocr_formula");
    assert!(!reloaded.quick_bar_enabled);
    assert!(reloaded.quick_bar_auto_hide);
    assert!(reloaded.quick_bar_collapsed);
    assert_eq!(reloaded.quick_bar_edge, "right");
    assert_eq!(reloaded.quick_bar_monitor_id, r"\\.\DISPLAY2");
    assert!((reloaded.quick_bar_ratio_x - 0.25).abs() < 1e-6);
    assert!((reloaded.quick_bar_ratio_y - 0.75).abs() < 1e-6);

    // Invalid values sanitize safely back to defaults.
    fs::write(
        &cfg,
        r#"{
            "tray_left_click": "none",
            "tray_middle_click": "bogus",
            "double_tap_modifier": "win",
            "double_tap_action": "open",
            "mouse_xbutton1_action": "open",
            "mouse_xbutton2_action": "exit",
            "quick_bar_edge": "diagonal",
            "quick_bar_monitor_id": "bad\u0000id",
            "quick_bar_ratio_x": 1.5,
            "quick_bar_ratio_y": -0.1
        }"#,
    )
    .unwrap();
    let sanitized = load_preferences(Some(&cfg));
    assert_eq!(sanitized.tray_left_click, "open");
    assert_eq!(sanitized.tray_middle_click, "screenshot");
    assert_eq!(sanitized.double_tap_modifier, "none");
    assert_eq!(sanitized.double_tap_action, "screenshot");
    assert_eq!(sanitized.mouse_xbutton1_action, "none");
    assert_eq!(sanitized.mouse_xbutton2_action, "none");
    assert_eq!(sanitized.quick_bar_edge, "bottom");
    assert_eq!(sanitized.quick_bar_monitor_id, "");
    assert!((sanitized.quick_bar_ratio_x - 0.92).abs() < 1e-6);
    assert!((sanitized.quick_bar_ratio_y - 0.94).abs() < 1e-6);
}

// ---------------------------------------------------------------------------
// 3. Fullscreen detector (fullscreen.rs)
// ---------------------------------------------------------------------------

#[test]
fn fullscreen_geometry_shell_filter_and_ignore_hwnd_guard() {
    let mon = RECT {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };
    assert!(is_rect_covering_monitor(mon, mon));
    assert!(is_rect_covering_monitor(
        RECT {
            left: -4,
            top: -4,
            right: 2564,
            bottom: 1444,
        },
        mon
    ));
    // Windowed & maximized-with-taskbar do not cover full monitor bounds.
    assert!(!is_rect_covering_monitor(
        RECT {
            left: 100,
            top: 80,
            right: 1600,
            bottom: 900,
        },
        mon
    ));
    assert!(!is_rect_covering_monitor(
        RECT {
            left: -8,
            top: -8,
            right: 2568,
            bottom: 1396,
        },
        mon
    ));
    assert!(!is_rect_covering_monitor(
        RECT {
            left: 10,
            top: 10,
            right: 10,
            bottom: 10,
        },
        mon
    ));

    // Excluded Windows shell classes
    for cls in ["Shell_TrayWnd", "Shell_SecondaryTrayWnd", "Progman", "WorkerW"] {
        assert!(is_excluded_shell_class(cls));
    }
    assert!(!is_excluded_shell_class("Chrome_WidgetWin_1"));
    assert!(!is_excluded_shell_class("ApplicationFrameWindow"));

    // Ignoring the active foreground window always bypasses fullscreen detection.
    let fg = unsafe { GetForegroundWindow() };
    if !fg.0.is_null() {
        assert!(!is_foreground_fullscreen(&[fg]));
    }
}

// ---------------------------------------------------------------------------
// 4. Tray NOTIFYICON_VERSION_4 left-click deduplication (tray.rs)
// ---------------------------------------------------------------------------

#[test]
fn tray_select_deduplication_window_is_exact_120ms() {
    assert_eq!(TRAY_SELECT_DEDUP_MS, 120);
    assert!(should_dedup_tray_select(1000, 1000));
    assert!(should_dedup_tray_select(1000, 1004));
    assert!(should_dedup_tray_select(1000, 1120));
    assert!(!should_dedup_tray_select(1000, 1121));
    assert!(!should_dedup_tray_select(1000, 1500));
    // Non-monotonic timestamp never falsely suppresses.
    assert!(!should_dedup_tray_select(1000, 999));

    // Verify all TrayQuickEvent variants exist and are distinct.
    let events = [
        TrayQuickEvent::LeftClick,
        TrayQuickEvent::MiddleClick,
        TrayQuickEvent::OcrFormula,
        TrayQuickEvent::ToggleQuickBar,
    ];
    for i in 0..events.len() {
        for j in (i + 1)..events.len() {
            assert_ne!(events[i], events[j]);
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Double-tap modifier state machine & on-demand hook (double_tap.rs)
// ---------------------------------------------------------------------------

#[test]
fn double_tap_state_machine_enforces_timings_cancellations_and_cooldown() {
    assert_eq!(DoubleTapModifier::from_code("none"), DoubleTapModifier::None);
    assert_eq!(DoubleTapModifier::from_code("ALT"), DoubleTapModifier::Alt);
    assert_eq!(DoubleTapModifier::from_code(" ctrl "), DoubleTapModifier::Ctrl);
    assert_eq!(DoubleTapModifier::from_code("Shift"), DoubleTapModifier::Shift);
    assert_eq!(DoubleTapModifier::from_code("bogus"), DoubleTapModifier::None);
    assert_eq!(DoubleTapModifier::None.code(), "none");
    assert_eq!(DoubleTapModifier::Alt.code(), "alt");
    assert_eq!(DoubleTapModifier::Ctrl.code(), "ctrl");
    assert_eq!(DoubleTapModifier::Shift.code(), "shift");

    let lalt = VK_LMENU.0 as u32;
    let ralt = VK_RMENU.0 as u32;
    let lctrl = VK_LCONTROL.0 as u32;
    let rctrl = VK_RCONTROL.0 as u32;
    let lshift = VK_LSHIFT.0 as u32;
    let rshift = VK_RSHIFT.0 as u32;

    // 1. Valid double-tap on both Left & Right variants for Alt, Ctrl, Shift (at exact bounds).
    for (m, vks) in [
        (DoubleTapModifier::Alt, [lalt, ralt]),
        (DoubleTapModifier::Ctrl, [lctrl, rctrl]),
        (DoubleTapModifier::Shift, [lshift, rshift]),
    ] {
        for vk in vks {
            let mut sm = DoubleTapStateMachine::new(m);
            assert!(!sm.on_key_event(vk, true, 0, 10));
            assert!(!sm.on_key_event(vk, false, MAX_HOLD_MS, 10));
            assert!(!sm.on_key_event(vk, true, MAX_HOLD_MS + MAX_GAP_MS, 10));
            assert!(sm.on_key_event(vk, false, MAX_HOLD_MS + MAX_GAP_MS + MAX_HOLD_MS, 10));
        }
    }

    // 2. None modifier never fires.
    let mut sm_none = DoubleTapStateMachine::new(DoubleTapModifier::None);
    assert!(!sm_none.on_key_event(lalt, true, 0, 0));
    assert!(!sm_none.on_key_event(lalt, false, 50, 0));
    assert!(!sm_none.on_key_event(lalt, true, 120, 0));
    assert!(!sm_none.on_key_event(lalt, false, 160, 0));

    // 3. Hold1 > 240ms cancels.
    let mut sm = DoubleTapStateMachine::new(DoubleTapModifier::Ctrl);
    assert!(!sm.on_key_event(lctrl, true, 100, 1));
    assert!(!sm.on_key_event(lctrl, false, 100 + MAX_HOLD_MS + 1, 1));
    assert!(!sm.on_key_event(lctrl, true, 100 + MAX_HOLD_MS + 50, 1));
    assert!(!sm.on_key_event(lctrl, false, 100 + MAX_HOLD_MS + 100, 1));

    // 4. Gap > 300ms does NOT fire on tap 2, but starts a fresh tap 1 so tap 3 completes!
    let mut sm = DoubleTapStateMachine::new(DoubleTapModifier::Alt);
    assert!(!sm.on_key_event(lalt, true, 0, 1));
    assert!(!sm.on_key_event(lalt, false, 60, 1));
    assert!(!sm.on_key_event(lalt, true, 60 + MAX_GAP_MS + 1, 1)); // too late -> fresh Down1
    assert!(!sm.on_key_event(lalt, false, 60 + MAX_GAP_MS + 50, 1)); // Up1
    assert!(!sm.on_key_event(lalt, true, 60 + MAX_GAP_MS + 150, 1)); // Down2
    assert!(sm.on_key_event(lalt, false, 60 + MAX_GAP_MS + 200, 1)); // Up2 -> fires!

    // 5. Intervening non-modifier key (Ctrl+C, Alt+Tab) resets immediately.
    let mut sm = DoubleTapStateMachine::new(DoubleTapModifier::Ctrl);
    assert!(!sm.on_key_event(lctrl, true, 0, 1));
    assert!(!sm.on_key_event(b'C' as u32, true, 30, 1)); // Ctrl+C
    assert!(!sm.on_key_event(lctrl, false, 60, 1));
    assert!(!sm.on_key_event(lctrl, true, 120, 1));
    assert!(!sm.on_key_event(lctrl, false, 170, 1)); // only 1 clean tap, must NOT fire

    // 6. Mouse activity (Ctrl+Wheel / Alt+Click) cancels immediately.
    let mut sm = DoubleTapStateMachine::new(DoubleTapModifier::Ctrl);
    assert!(!sm.on_key_event(lctrl, true, 0, 5));
    assert!(!sm.on_key_event(lctrl, false, 80, 6)); // wheel scrolled while Ctrl held
    assert!(!sm.on_key_event(lctrl, true, 140, 6));
    assert!(!sm.on_key_event(lctrl, false, 190, 6)); // must NOT fire

    // Mouse activity during gap between Tap 1 and Tap 2 cancels Tap 1.
    let mut sm = DoubleTapStateMachine::new(DoubleTapModifier::Alt);
    assert!(!sm.on_key_event(lalt, true, 0, 5));
    assert!(!sm.on_key_event(lalt, false, 60, 5));
    assert!(!sm.on_key_event(lalt, true, 160, 6)); // mouse click during gap -> fresh Down1
    assert!(!sm.on_key_event(lalt, false, 210, 6)); // Up1, must NOT fire

    // 7. Held key-repeat (is_down while already down) cancels and stays suppressed until release.
    let mut sm = DoubleTapStateMachine::new(DoubleTapModifier::Shift);
    assert!(!sm.on_key_event(lshift, true, 0, 0));
    assert!(!sm.on_key_event(lshift, true, 500, 0)); // repeat 1
    assert!(!sm.on_key_event(lshift, true, 530, 0)); // repeat 2 (must NOT become Down1!)
    assert!(!sm.on_key_event(lshift, false, 560, 0)); // release
    assert!(!sm.on_key_event(lshift, true, 640, 0)); // single tap after release
    assert!(!sm.on_key_event(lshift, false, 690, 0)); // must NOT fire!

    // 8. Cooldown (450ms) blocks triple-tap double-fire, then re-enables cleanly after 450ms.
    let mut sm = DoubleTapStateMachine::new(DoubleTapModifier::Alt);
    assert!(!sm.on_key_event(lalt, true, 1000, 0));
    assert!(!sm.on_key_event(lalt, false, 1050, 0));
    assert!(!sm.on_key_event(lalt, true, 1150, 0));
    assert!(sm.on_key_event(lalt, false, 1200, 0)); // fires at t=1200
    // Triple tap inside 450ms cooldown must NOT fire
    assert!(!sm.on_key_event(lalt, true, 1280, 0));
    assert!(!sm.on_key_event(lalt, false, 1320, 0));
    assert!(!sm.on_key_event(lalt, true, 1400, 0));
    assert!(!sm.on_key_event(lalt, false, 1450, 0));
    // Once t >= 1200 + COOLDOWN_MS, a fresh double-tap fires again
    let after = 1200 + COOLDOWN_MS;
    assert!(!sm.on_key_event(lalt, true, after, 0));
    assert!(!sm.on_key_event(lalt, false, after + 50, 0));
    assert!(!sm.on_key_event(lalt, true, after + 150, 0));
    assert!(sm.on_key_event(lalt, false, after + 200, 0));
}

#[test]
fn double_tap_hook_installs_zero_hook_when_none_and_toggles_dynamically() {
    let hook = DoubleTapHook::new(DoubleTapModifier::None, || {})
        .expect("None double-tap hook should initialize with zero thread");
    assert_eq!(hook.modifier(), DoubleTapModifier::None);
    assert!(
        !hook.is_hook_active(),
        "no WH_KEYBOARD_LL thread may exist when modifier is None"
    );

    hook.set_modifier(DoubleTapModifier::Alt)
        .expect("enabling Alt double-tap hook should succeed");
    assert_eq!(hook.modifier(), DoubleTapModifier::Alt);
    assert!(hook.is_hook_active());

    hook.set_modifier(DoubleTapModifier::Ctrl)
        .expect("switching active modifier should reuse worker cleanly");
    assert_eq!(hook.modifier(), DoubleTapModifier::Ctrl);
    assert!(hook.is_hook_active());

    hook.set_modifier(DoubleTapModifier::None)
        .expect("disabling double-tap hook should stop worker cleanly");
    assert_eq!(hook.modifier(), DoubleTapModifier::None);
    assert!(!hook.is_hook_active());

    // Re-enable and verify Drop tears down cleanly without hanging.
    hook.set_modifier(DoubleTapModifier::Shift)
        .expect("re-enabling Shift double-tap hook should succeed");
    assert!(hook.is_hook_active());
    drop(hook);
}

// ---------------------------------------------------------------------------
// 6. Mouse hook side buttons & activity sequence (mouse_hook.rs)
// ---------------------------------------------------------------------------

#[test]
fn mouse_hook_extracts_xbuttons_exposes_activity_seq_and_updates_side_button_handler() {
    assert_eq!(extract_xbutton(1u32 << 16), Some(1));
    assert_eq!(extract_xbutton(2u32 << 16), Some(2));
    assert_eq!(extract_xbutton((1u32 << 16) | 0xBEEF), Some(1));
    assert_eq!(extract_xbutton(0), None);
    assert_eq!(extract_xbutton(3u32 << 16), None);

    let _seq = mouse_activity_seq();

    assert!(is_popup_dispatch_active());
    set_popup_dispatch_active(false);
    assert!(!is_popup_dispatch_active());
    set_popup_dispatch_active(true);
    assert!(is_popup_dispatch_active());

    let hook = MouseHook::start(|_| {}).expect("MouseHook should start cleanly");
    hook.set_side_button_handler(true, false, |_btn, _x, _y| {});
    hook.set_side_button_enabled(false, true);
    hook.clear_side_button_handler();
    drop(hook);
}
