//! Unit and live Win32 integration tests for Feature #2:
//! - 5-slot global [`HotkeyManager`] including `Spotlight` (`Ctrl+Alt+Space`)
//! - [`compute_spotlight_layout`] multi-DPI & multi-monitor clamping
//! - Live Win32 [`SpotlightBar`] lifecycle, streaming expansion, keyboard UX, theme switch, and clean drop

use bluefeather_translator::core::config::{DisplaySettings, Hotkey, InteractionSettings};
use bluefeather_translator::core::rich_text::{InlineStyle, RichText, StyleSpan};
use bluefeather_translator::platform::hotkeys::{
    default_spotlight_hotkey, hotkey_from_live_key_extended, hotkey_vk, parse_hotkey_extended,
    HotkeyBindingSet, HotkeyManager, HotkeySlot, DEFAULT_SPOTLIGHT_HOTKEY,
};
use bluefeather_translator::platform::theme::scale_px;
use bluefeather_translator::ui::palette::Palette;
use bluefeather_translator::ui::spotlight::{
    compute_spotlight_layout, format_latency_pill, SpotlightBar, SpotlightEvent,
    SPOTLIGHT_COMPACT_HEIGHT_DIP, SPOTLIGHT_FOOTER_HEIGHT_DIP, SPOTLIGHT_MAX_INPUT_HEIGHT_DIP,
    SPOTLIGHT_MAX_TOTAL_HEIGHT_DIP, SPOTLIGHT_WIDTH_DIP,
};
use std::cell::RefCell;
use std::rc::Rc;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN, VK_SPACE};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetWindowRect, IsWindow, PeekMessageW, SendMessageW, TranslateMessage, MSG,
    PM_REMOVE, WA_INACTIVE, WM_ACTIVATE, WM_KEYDOWN,
};

fn make_f_hotkey(mods: &[&str], key: &str) -> Hotkey {
    Hotkey {
        modifiers: mods.iter().map(|s| (*s).to_string()).collect(),
        key: key.to_string(),
    }
}

fn pump_win32_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn window_size(hwnd: HWND) -> (i32, i32) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rc);
    }
    ((rc.right - rc.left).max(0), (rc.bottom - rc.top).max(0))
}

#[test]
fn five_slot_hotkey_manager_suspend_resume_reconfigure_and_conflict_isolation() {
    // 1. Default Spotlight constant & Space VK parsing/live recording
    assert_eq!(DEFAULT_SPOTLIGHT_HOTKEY, "Ctrl+Alt+Space");
    let def_sp = default_spotlight_hotkey();
    assert_eq!(def_sp.label(), "Ctrl + Alt + Space");
    assert_eq!(hotkey_vk(&def_sp), VK_SPACE.0 as u32);
    assert_eq!(
        parse_hotkey_extended(DEFAULT_SPOTLIGHT_HOTKEY).expect("parse Ctrl+Alt+Space"),
        def_sp
    );
    assert_eq!(
        hotkey_from_live_key_extended(true, true, false, false, VK_SPACE.0 as u32),
        Some(def_sp.clone())
    );
    assert!(hotkey_from_live_key_extended(false, false, false, false, VK_SPACE.0 as u32).is_none());

    // 2. Live 5-slot Win32 HotkeyManager using safe F20-F24 combos
    let settings_a = InteractionSettings {
        selection: make_f_hotkey(&["Ctrl", "Alt", "Shift"], "F20"),
        screenshot: make_f_hotkey(&["Ctrl", "Alt", "Shift"], "F21"),
        replace_selection: make_f_hotkey(&["Ctrl", "Alt", "Shift"], "F22"),
        ocr_only: make_f_hotkey(&["Ctrl", "Alt", "Shift"], "F23"),
        ..Default::default()
    };
    let spotlight_a = make_f_hotkey(&["Ctrl", "Alt", "Shift"], "F24");

    let bindings_a = HotkeyBindingSet::with_spotlight(settings_a.clone(), spotlight_a.clone());
    assert!(!bindings_a.has_duplicate_hotkeys());

    let (mgr_a, report_a) = HotkeyManager::start_with_spotlight(
        settings_a.clone(),
        Some(spotlight_a.clone()),
        |_act| {},
    )
    .expect("5-slot HotkeyManager should start cleanly");
    assert_eq!(
        report_a.registered.len() + report_a.conflicts.len(),
        5,
        "expected all 5 slots accounted for: {report_a:?}"
    );
    assert!(
        report_a.registered.contains(&HotkeySlot::Spotlight),
        "expected F24 Spotlight slot to register: {report_a:?}"
    );
    assert!(!mgr_a.is_suspended());

    // 3. Real OS-level conflict isolation: a 2nd manager reusing ONLY F24 on Spotlight
    //    must still register its other 4 non-conflicting slots cleanly!
    let settings_b = InteractionSettings {
        selection: make_f_hotkey(&["Ctrl", "Shift"], "F20"),
        screenshot: make_f_hotkey(&["Ctrl", "Shift"], "F21"),
        replace_selection: make_f_hotkey(&["Ctrl", "Shift"], "F22"),
        ocr_only: make_f_hotkey(&["Ctrl", "Shift"], "F23"),
        ..Default::default()
    };

    {
        let (_mgr_b, report_b) = HotkeyManager::start_with_spotlight(
            settings_b,
            Some(spotlight_a.clone()),
            |_act| {},
        )
        .expect("conflicting 2nd HotkeyManager should still start");
        assert!(
            report_b
                .conflicts
                .iter()
                .any(|c| c.slot == HotkeySlot::Spotlight),
            "expected Spotlight F24 conflict against mgr_a: {report_b:?}"
        );
        assert!(
            report_b.registered.len() >= 4,
            "conflict on Spotlight must never disable the other 4 slots: {report_b:?}"
        );
        let summary = report_b.conflict_summary().expect("expected conflict summary");
        assert!(summary.contains("聚光灯快译"));
    }

    // 4. Suspend unregisters all 5 slots (including Spotlight) and resume restores all 5
    mgr_a.suspend().expect("suspend should succeed");
    assert!(mgr_a.is_suspended());

    {
        // While mgr_a is suspended, another manager can temporarily claim F24 cleanly
        let settings_c = InteractionSettings {
            selection: make_f_hotkey(&["Alt", "Shift"], "F20"),
            screenshot: make_f_hotkey(&["Alt", "Shift"], "F21"),
            replace_selection: make_f_hotkey(&["Alt", "Shift"], "F22"),
            ocr_only: make_f_hotkey(&["Alt", "Shift"], "F23"),
            ..Default::default()
        };
        let (_mgr_c, report_c) = HotkeyManager::start_with_spotlight(
            settings_c,
            Some(spotlight_a.clone()),
            |_act| {},
        )
        .expect("mgr_c should claim suspended F24");
        assert!(
            report_c.registered.contains(&HotkeySlot::Spotlight),
            "suspended F24 should be free for mgr_c: {report_c:?}"
        );
    }

    let resumed = mgr_a.resume().expect("resume should succeed");
    assert!(!mgr_a.is_suspended());
    assert_eq!(resumed.registered.len() + resumed.conflicts.len(), 5);
    assert!(resumed.registered.contains(&HotkeySlot::Spotlight));

    // 5. Reconfigure: disable Spotlight (4 slots) -> re-enable Spotlight (5 slots)
    let four_only = mgr_a
        .reconfigure_with_spotlight(settings_a.clone(), None)
        .expect("reconfigure to 4 slots");
    assert_eq!(four_only.registered.len() + four_only.conflicts.len(), 4);
    assert!(!four_only.registered.contains(&HotkeySlot::Spotlight));

    let five_again = mgr_a
        .reconfigure_with_spotlight(settings_a, Some(spotlight_a))
        .expect("reconfigure back to 5 slots");
    assert_eq!(five_again.registered.len() + five_again.conflicts.len(), 5);
    assert!(five_again.registered.contains(&HotkeySlot::Spotlight));
    assert_eq!(mgr_a.last_report(), five_again);
}

#[test]
fn spotlight_layout_geometry_across_96_144_192_dpi_and_multimonitor_clamping() {
    // 1. Exact DPI scaling at 96 / 144 / 192 DPI on spacious monitors
    for (dpi, work) in [
        (
            96u32,
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
        ),
        (
            144u32,
            RECT {
                left: 0,
                top: 0,
                right: 2560,
                bottom: 1400,
            },
        ),
        (
            192u32,
            RECT {
                left: 0,
                top: 0,
                right: 3840,
                bottom: 2100,
            },
        ),
    ] {
        let compact = compute_spotlight_layout(work, dpi, None, None, false);
        let cw = compact.window_rect.right - compact.window_rect.left;
        let ch = compact.window_rect.bottom - compact.window_rect.top;
        assert_eq!(cw, scale_px(SPOTLIGHT_WIDTH_DIP, dpi), "width at {dpi} DPI");
        assert_eq!(
            ch,
            scale_px(SPOTLIGHT_COMPACT_HEIGHT_DIP, dpi),
            "compact height at {dpi} DPI"
        );
        assert_eq!(compact.result_area_h, 0);
        assert_eq!(compact.footer_h, 0);
        assert!(!compact.expanded);

        // Centered horizontally and placed in upper-third
        let expected_left = work.left + ((work.right - work.left) - cw) / 2;
        assert_eq!(compact.window_rect.left, expected_left);
        assert!(
            compact.window_rect.top >= work.top
                && compact.window_rect.top <= work.top + (work.bottom - work.top) / 3,
            "compact bar should sit in upper third at {dpi} DPI: {compact:?}"
        );

        // Multiline input auto-grows cleanly up to SPOTLIGHT_MAX_INPUT_HEIGHT_DIP
        let tall_input = compute_spotlight_layout(work, dpi, Some(scale_px(240, dpi)), None, false);
        assert_eq!(
            tall_input.input_bar_h,
            scale_px(SPOTLIGHT_MAX_INPUT_HEIGHT_DIP, dpi)
        );

        // Expanded mode clamps cleanly at SPOTLIGHT_MAX_TOTAL_HEIGHT_DIP
        let expanded_short =
            compute_spotlight_layout(work, dpi, Some(scale_px(24, dpi)), Some(scale_px(40, dpi)), true);
        let expanded_long = compute_spotlight_layout(
            work,
            dpi,
            Some(scale_px(24, dpi)),
            Some(scale_px(1200, dpi)),
            true,
        );
        let h_short = expanded_short.window_rect.bottom - expanded_short.window_rect.top;
        let h_long = expanded_long.window_rect.bottom - expanded_long.window_rect.top;
        assert!(h_short > ch, "expanded short ({h_short}) must exceed compact ({ch})");
        assert!(h_long > h_short, "long result ({h_long}) must grow past short ({h_short})");
        assert_eq!(
            h_long,
            scale_px(SPOTLIGHT_MAX_TOTAL_HEIGHT_DIP, dpi),
            "max expanded height at {dpi} DPI"
        );
        assert_eq!(
            expanded_long.footer_h,
            scale_px(SPOTLIGHT_FOOTER_HEIGHT_DIP, dpi)
        );
    }

    // 2. Multi-monitor negative coordinates & cramped display clamping
    let monitors = [
        // Left-of-primary monitor (negative X) at 144 DPI
        (
            144u32,
            RECT {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1040,
            },
        ),
        // Above-primary monitor (negative Y) at 96 DPI
        (
            96u32,
            RECT {
                left: 0,
                top: -1080,
                right: 1920,
                bottom: -40,
            },
        ),
        // Small cramped laptop/tablet display at 192 DPI (requires clamping both W & H)
        (
            192u32,
            RECT {
                left: 1920,
                top: 0,
                right: 2920,
                bottom: 620,
            },
        ),
    ];

    for (dpi, work) in monitors {
        for expanded in [false, true] {
            let m = compute_spotlight_layout(work, dpi, Some(80), Some(1500), expanded);
            assert!(
                m.window_rect.left >= work.left
                    && m.window_rect.right <= work.right
                    && m.window_rect.top >= work.top
                    && m.window_rect.bottom <= work.bottom,
                "Spotlight bounds {:?} escaped work area {:?} (dpi={dpi}, expanded={expanded})",
                m.window_rect,
                work
            );
            assert!(m.window_rect.right > m.window_rect.left);
            assert!(m.window_rect.bottom > m.window_rect.top);
        }
    }

    assert_eq!(format_latency_pill(120), "120 ms");
    assert_eq!(format_latency_pill(1250), "1.3 s");
    assert_eq!(format_latency_pill(1249), "1.2 s");
}

#[test]
fn live_win32_spotlight_bar_smoke_streaming_expansion_palette_and_clean_drop() {
    let events: Rc<RefCell<Vec<SpotlightEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let events_cb = Rc::clone(&events);

    let mut bar = SpotlightBar::create(
        Palette::for_dark(false),
        DisplaySettings::default(),
        move |ev| {
            events_cb.borrow_mut().push(ev);
        },
    )
    .expect("SpotlightBar::create should succeed");

    let root_hwnd = bar.hwnd();
    let input_hwnd = bar.input_hwnd();
    let result_hwnd = bar.result_hwnd();

    assert!(!root_hwnd.0.is_null());
    assert!(!bar.is_visible());
    assert!(!bar.is_expanded());
    assert!(bar.contains_hwnd(root_hwnd));
    assert!(bar.contains_hwnd(input_hwnd));
    assert!(bar.contains_hwnd(result_hwnd));
    assert!(!bar.contains_hwnd(HWND::default()));

    // 1. Show + prefill in compact mode
    bar.show_and_focus(
        Some("serendipity"),
        "zh",
        &["zh".into(), "en".into(), "ja".into()],
        Palette::for_dark(false),
    );
    pump_win32_messages();
    assert!(bar.is_visible());
    assert!(!bar.is_expanded());
    assert_eq!(bar.input_text(), "serendipity");
    assert_eq!(bar.target_code(), "zh");

    let (compact_w, compact_h) = window_size(root_hwnd);
    assert!(compact_w >= 300, "unexpected compact width: {compact_w}");
    assert!(compact_h >= 48, "unexpected compact height: {compact_h}");

    // 2. Pressing Enter inside input RichEdit triggers SpotlightEvent::Translate immediately
    unsafe {
        let _ = SendMessageW(input_hwnd, WM_KEYDOWN, WPARAM(VK_RETURN.0 as usize), LPARAM(0));
    }
    pump_win32_messages();
    assert!(
        events.borrow().iter().any(|ev| matches!(
            ev,
            SpotlightEvent::Translate { text, target } if text == "serendipity" && target == "zh"
        )),
        "expected Translate event on Enter, got: {:?}",
        events.borrow()
    );

    // 3. Transition: set_loading -> set_streaming_text -> set_result_rich
    bar.set_loading("翻译中…");
    pump_win32_messages();
    assert!(bar.is_expanded());
    let (_, loading_h) = window_size(root_hwnd);
    assert!(
        loading_h > compact_h,
        "loading height ({loading_h}) must expand past compact height ({compact_h})"
    );

    bar.set_streaming_text(&RichText::plain(
        "意外发现珍奇事物的运气；机缘巧合。\n\n例句 1：Finding that tiny bookshop was pure serendipity.\n例句 2：这是一场令人惊喜的偶遇。\n例句 3：很多科学发现都源于机缘巧合。",
    ));
    pump_win32_messages();
    let (_, streaming_h) = window_size(root_hwnd);
    assert!(
        streaming_h >= loading_h,
        "streaming height ({streaming_h}) should grow >= loading height ({loading_h})"
    );

    let rich_final = RichText::new(
        "意外发现珍奇事物的运气；机缘巧合\n\n• 词性：n. 名词\n• 例句：Meeting you here was pure serendipity.\n• 译文：在这里遇见你真是意外的惊喜。\n• 近义词：fortuity, happy chance, fluke",
        vec![
            StyleSpan::new(0, 16, InlineStyle::BOLD.union(InlineStyle::ACCENT)),
            StyleSpan::new(18, 28, InlineStyle::MUTED),
        ],
    );
    bar.set_result_rich(&rich_final, 120, true);
    pump_win32_messages();
    let (_, expanded_h) = window_size(root_hwnd);
    assert!(
        expanded_h > compact_h,
        "expanded result height ({expanded_h}) must exceed compact height ({compact_h})"
    );
    assert_eq!(bar.result_rich(), rich_final);

    // 4. Error & theme/display updates work cleanly without panicking
    bar.set_error("测试错误提示：服务暂时不可用");
    pump_win32_messages();
    assert!(bar.is_expanded());

    bar.update_palette(Palette::for_dark(true));
    let custom_display = DisplaySettings {
        font_size: 13,
        ..Default::default()
    };
    bar.update_display_settings(custom_display);
    pump_win32_messages();

    // 5. Pressing Esc while loading emits BOTH Cancel and Hidden and hides Spotlight cleanly
    bar.set_loading("翻译中…");
    pump_win32_messages();
    events.borrow_mut().clear();
    unsafe {
        let _ = SendMessageW(input_hwnd, WM_KEYDOWN, WPARAM(VK_ESCAPE.0 as usize), LPARAM(0));
    }
    pump_win32_messages();
    assert!(!bar.is_visible());
    assert!(
        events
            .borrow()
            .iter()
            .any(|ev| matches!(ev, SpotlightEvent::Cancel)),
        "expected Cancel event on Esc while loading, got: {:?}",
        events.borrow()
    );
    assert!(
        events
            .borrow()
            .iter()
            .any(|ev| matches!(ev, SpotlightEvent::Hidden)),
        "expected Hidden event on Esc, got: {:?}",
        events.borrow()
    );

    // 6. WM_ACTIVATE(WA_INACTIVE) auto-hides cleanly when losing focus to an external window
    assert!(bar.toggle(Some("hello"), "zh", &[], Palette::for_dark(true)));
    pump_win32_messages();
    assert!(bar.is_visible());
    events.borrow_mut().clear();
    unsafe {
        let _ = SendMessageW(root_hwnd, WM_ACTIVATE, WPARAM(WA_INACTIVE as usize), LPARAM(0));
    }
    pump_win32_messages();
    assert!(!bar.is_visible());
    assert!(
        events
            .borrow()
            .iter()
            .any(|ev| matches!(ev, SpotlightEvent::Hidden)),
        "expected Hidden event on WA_INACTIVE, got: {:?}",
        events.borrow()
    );

    // 7. Toggle shows -> hides cleanly
    assert!(bar.toggle(Some("world"), "zh", &[], Palette::for_dark(true)));
    pump_win32_messages();
    assert!(bar.is_visible());
    assert!(!bar.toggle(None, "zh", &[], Palette::for_dark(true)));
    pump_win32_messages();
    assert!(!bar.is_visible());

    // 8. Explicit hide + clean Drop destroys Win32 HWND with zero leaked windows
    bar.hide();
    drop(bar);
    pump_win32_messages();
    assert!(
        unsafe { !IsWindow(root_hwnd).as_bool() },
        "SpotlightBar Drop must destroy Win32 HWND cleanly"
    );
}
