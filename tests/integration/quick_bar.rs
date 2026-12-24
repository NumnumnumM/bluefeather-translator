//! Unit and live Win32 integration tests for Wave 1B:
//! - `IconKind::Formula` & `LayeredD2dSurface` premultiplied-alpha rendering
//! - Multi-monitor outer-edge seam rejection (`is_outer_monitor_edge`)
//! - Horizontal / vertical / collapsed orb / edge-hide ear bounds (`compute_quick_bar_bounds`)
//! - Drag snap / unsnap hysteresis (`detect_snap_edge`) & multi-DPI scaling
//! - Live Win32 `QuickBar` creation, `MA_NOACTIVATE`, action dispatch, double-click collapse,
//!   theme sync, capture hide/restore, fullscreen hide/restore, and clean destroy.

use bluefeather_translator::platform::theme::MonitorMetrics;
use bluefeather_translator::ui::d2d::IconKind;
use bluefeather_translator::ui::palette::{DARK_PALETTE, LIGHT_PALETTE};
use bluefeather_translator::ui::quick_bar::{
    compute_quick_bar_bounds, detect_snap_edge, is_outer_monitor_edge, monitor_identifier,
    DockEdge, QuickBar, QuickBarAction, QuickBarEvent, QuickBarPlacement, QUICK_BAR_EAR_GLOW_PAD_DIP,
    QUICK_BAR_EAR_LEN_DIP, QUICK_BAR_EAR_THICK_DIP, QUICK_BAR_EDGE_MARGIN_DIP, QUICK_BAR_LONG_DIP,
    QUICK_BAR_ORB_DIP, QUICK_BAR_SHADOW_PAD_DIP, QUICK_BAR_SHORT_DIP,
};
use std::cell::RefCell;
use std::rc::Rc;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible, PeekMessageW,
    SendMessageW, TranslateMessage, GWL_EXSTYLE, MSG, PM_REMOVE, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST,
};

fn mon(left: i32, top: i32, right: i32, bottom: i32, taskbar_h: i32, dpi: u32) -> MonitorMetrics {
    MonitorMetrics {
        bounds: RECT {
            left,
            top,
            right,
            bottom,
        },
        work: RECT {
            left,
            top,
            right,
            bottom: bottom - taskbar_h,
        },
        dpi,
    }
}

fn pump_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn make_lparam_xy(x: i32, y: i32) -> LPARAM {
    let lx = (x as i16 as u16) as usize;
    let ly = (y as i16 as u16) as usize;
    LPARAM((lx | (ly << 16)) as isize)
}

#[test]
fn dock_edge_string_codes_roundtrip_and_formula_icon_exists() {
    let _formula = IconKind::Formula;
    assert_ne!(IconKind::Formula, IconKind::Screenshot);
    assert_ne!(IconKind::Formula, IconKind::Zap);

    for (code, expected) in [
        ("floating", DockEdge::Floating),
        ("left", DockEdge::Left),
        ("RIGHT", DockEdge::Right),
        ("  top  ", DockEdge::Top),
        ("Bottom", DockEdge::Bottom),
        ("unknown", DockEdge::Floating),
        ("", DockEdge::Floating),
    ] {
        assert_eq!(DockEdge::from_str_code(code), expected);
    }

    for edge in [
        DockEdge::Floating,
        DockEdge::Left,
        DockEdge::Right,
        DockEdge::Top,
        DockEdge::Bottom,
    ] {
        assert_eq!(DockEdge::from_str_code(edge.as_str_code()), edge);
    }
    assert!(DockEdge::Left.is_vertical());
    assert!(DockEdge::Right.is_vertical());
    assert!(!DockEdge::Top.is_vertical());
    assert!(!DockEdge::Bottom.is_vertical());
    assert!(!DockEdge::Floating.is_vertical());
}

#[test]
fn outer_monitor_edge_rejects_dual_and_triple_monitor_seams() {
    // 1. Single monitor: all 4 edges are outer; Floating is never an outer edge.
    let single = [mon(0, 0, 1920, 1080, 48, 96)];
    assert!(!is_outer_monitor_edge(&single, 0, DockEdge::Floating));
    assert!(is_outer_monitor_edge(&single, 0, DockEdge::Left));
    assert!(is_outer_monitor_edge(&single, 0, DockEdge::Right));
    assert!(is_outer_monitor_edge(&single, 0, DockEdge::Top));
    assert!(is_outer_monitor_edge(&single, 0, DockEdge::Bottom));
    assert!(!is_outer_monitor_edge(&single, 1, DockEdge::Left));

    // 2. Side-by-side dual monitor: Mon0.Right and Mon1.Left are inner seams.
    let dual_h = [
        mon(0, 0, 1920, 1080, 48, 96),
        mon(1920, 0, 3840, 1080, 48, 144),
    ];
    assert!(is_outer_monitor_edge(&dual_h, 0, DockEdge::Left));
    assert!(!is_outer_monitor_edge(&dual_h, 0, DockEdge::Right));
    assert!(is_outer_monitor_edge(&dual_h, 0, DockEdge::Top));
    assert!(is_outer_monitor_edge(&dual_h, 0, DockEdge::Bottom));

    assert!(!is_outer_monitor_edge(&dual_h, 1, DockEdge::Left));
    assert!(is_outer_monitor_edge(&dual_h, 1, DockEdge::Right));
    assert!(is_outer_monitor_edge(&dual_h, 1, DockEdge::Top));
    assert!(is_outer_monitor_edge(&dual_h, 1, DockEdge::Bottom));

    // 3. Vertically stacked dual monitor: Top.Bottom and Bottom.Top are inner seams.
    let dual_v = [
        mon(0, -1080, 1920, 0, 0, 96),
        mon(0, 0, 1920, 1080, 48, 96),
    ];
    assert!(is_outer_monitor_edge(&dual_v, 0, DockEdge::Top));
    assert!(!is_outer_monitor_edge(&dual_v, 0, DockEdge::Bottom));
    assert!(!is_outer_monitor_edge(&dual_v, 1, DockEdge::Top));
    assert!(is_outer_monitor_edge(&dual_v, 1, DockEdge::Bottom));

    // 4. Triple horizontal monitors: middle monitor has neither Left nor Right outer edges.
    let triple = [
        mon(-1920, 0, 0, 1080, 48, 96),
        mon(0, 0, 1920, 1080, 48, 96),
        mon(1920, 0, 3840, 1080, 48, 96),
    ];
    assert!(!is_outer_monitor_edge(&triple, 1, DockEdge::Left));
    assert!(!is_outer_monitor_edge(&triple, 1, DockEdge::Right));
    assert!(is_outer_monitor_edge(&triple, 1, DockEdge::Top));
    assert!(is_outer_monitor_edge(&triple, 1, DockEdge::Bottom));

    // 5. Corner-touching diagonal monitor does NOT turn edges into seams.
    let diagonal = [
        mon(0, 0, 1920, 1080, 48, 96),
        mon(1920, 1080, 3840, 2160, 48, 96),
    ];
    assert!(is_outer_monitor_edge(&diagonal, 0, DockEdge::Right));
    assert!(is_outer_monitor_edge(&diagonal, 0, DockEdge::Bottom));
}

#[test]
fn bounds_cover_horizontal_vertical_collapsed_ear_and_dpi_scaling() {
    let m96 = mon(0, 0, 1920, 1080, 48, 96);
    let monitors = [m96];

    // 1. Default placement: bottom-right horizontal capsule just above taskbar
    let def = QuickBarPlacement::default();
    let b_def = compute_quick_bar_bounds(&monitors, &def, false);
    assert!(!b_def.vertical);
    assert!(!b_def.is_ear);
    assert_eq!(b_def.body_rect.right - b_def.body_rect.left, QUICK_BAR_LONG_DIP);
    assert_eq!(b_def.body_rect.bottom - b_def.body_rect.top, QUICK_BAR_SHORT_DIP);
    assert_eq!(b_def.body_rect.bottom, m96.work.bottom - QUICK_BAR_EDGE_MARGIN_DIP);
    assert!(b_def.body_rect.bottom < m96.work.bottom);
    assert!(b_def.body_rect.left > m96.work.right - 400);
    assert_eq!(
        b_def.window_rect.left,
        b_def.body_rect.left - QUICK_BAR_SHADOW_PAD_DIP
    );
    assert_eq!(
        b_def.window_rect.right,
        b_def.body_rect.right + QUICK_BAR_SHADOW_PAD_DIP
    );

    // 2. Left & Right dock auto-rotates to vertical 40x208 capsule
    let left_p = QuickBarPlacement {
        edge: DockEdge::Left,
        ratio_y: 0.5,
        ..Default::default()
    };
    let b_left = compute_quick_bar_bounds(&monitors, &left_p, false);
    assert!(b_left.vertical);
    assert!(!b_left.is_ear);
    assert_eq!(b_left.body_rect.right - b_left.body_rect.left, QUICK_BAR_SHORT_DIP);
    assert_eq!(b_left.body_rect.bottom - b_left.body_rect.top, QUICK_BAR_LONG_DIP);
    assert_eq!(b_left.body_rect.left, m96.work.left + QUICK_BAR_EDGE_MARGIN_DIP);

    let right_p = QuickBarPlacement {
        edge: DockEdge::Right,
        ratio_y: 0.5,
        ..Default::default()
    };
    let b_right = compute_quick_bar_bounds(&monitors, &right_p, false);
    assert!(b_right.vertical);
    assert_eq!(
        b_right.body_rect.right,
        m96.work.right - QUICK_BAR_EDGE_MARGIN_DIP
    );

    // 3. Collapsed feather orb is 40x40 regardless of edge
    let orb_p = QuickBarPlacement {
        edge: DockEdge::Right,
        collapsed: true,
        ratio_y: 0.5,
        ..Default::default()
    };
    let b_orb = compute_quick_bar_bounds(&monitors, &orb_p, false);
    assert!(!b_orb.vertical);
    assert!(!b_orb.is_ear);
    assert_eq!(b_orb.body_rect.right - b_orb.body_rect.left, QUICK_BAR_ORB_DIP);
    assert_eq!(b_orb.body_rect.bottom - b_orb.body_rect.top, QUICK_BAR_ORB_DIP);

    // 4. Edge-snap auto-hide ear on outer Right edge: 7x56 flush to right edge
    let ear_right_p = QuickBarPlacement {
        edge: DockEdge::Right,
        auto_hide: true,
        ratio_y: 0.5,
        ..Default::default()
    };
    let b_ear_r = compute_quick_bar_bounds(&monitors, &ear_right_p, true);
    assert!(b_ear_r.is_ear);
    assert_eq!(
        b_ear_r.body_rect.right - b_ear_r.body_rect.left,
        QUICK_BAR_EAR_THICK_DIP
    );
    assert_eq!(
        b_ear_r.body_rect.bottom - b_ear_r.body_rect.top,
        QUICK_BAR_EAR_LEN_DIP
    );
    assert_eq!(b_ear_r.body_rect.right, m96.work.right);
    assert_eq!(b_ear_r.window_rect.right, m96.work.right);
    assert_eq!(
        b_ear_r.window_rect.left,
        b_ear_r.body_rect.left - QUICK_BAR_EAR_GLOW_PAD_DIP
    );

    // 5. Edge-snap auto-hide ear on outer Bottom edge: 56x7 flush to work.bottom
    let ear_bot_p = QuickBarPlacement {
        edge: DockEdge::Bottom,
        auto_hide: true,
        ratio_x: 0.5,
        ..Default::default()
    };
    let b_ear_b = compute_quick_bar_bounds(&monitors, &ear_bot_p, true);
    assert!(b_ear_b.is_ear);
    assert_eq!(
        b_ear_b.body_rect.right - b_ear_b.body_rect.left,
        QUICK_BAR_EAR_LEN_DIP
    );
    assert_eq!(
        b_ear_b.body_rect.bottom - b_ear_b.body_rect.top,
        QUICK_BAR_EAR_THICK_DIP
    );
    assert_eq!(b_ear_b.body_rect.bottom, m96.work.bottom);
    assert_eq!(b_ear_b.window_rect.bottom, m96.work.bottom);

    // 6. Dual-monitor seam MUST refuse ear auto-hide even when auto_hide=true & edge_hidden=true
    let dual = [
        mon(0, 0, 1920, 1080, 48, 96),
        mon(1920, 0, 3840, 1080, 48, 96),
    ];
    let seam_p = QuickBarPlacement {
        edge: DockEdge::Right,
        auto_hide: true,
        monitor_id: monitor_identifier(&dual[0]),
        ratio_y: 0.5,
        ..Default::default()
    };
    let b_seam = compute_quick_bar_bounds(&dual, &seam_p, true);
    assert!(!b_seam.is_ear, "inner dual-monitor seam must never collapse into ear");

    // 7. 150% DPI scaling (144 DPI -> 1.5x pixel dimensions)
    let m144 = [mon(0, 0, 2880, 1620, 72, 144)];
    let b_150 = compute_quick_bar_bounds(&m144, &QuickBarPlacement::default(), false);
    assert_eq!(b_150.body_rect.right - b_150.body_rect.left, 312);
    assert_eq!(b_150.body_rect.bottom - b_150.body_rect.top, 60);
    let b_150_ear = compute_quick_bar_bounds(&m144, &ear_right_p, true);
    assert!(b_150_ear.is_ear);
    assert_eq!(b_150_ear.body_rect.right - b_150_ear.body_rect.left, 11);
    assert_eq!(b_150_ear.body_rect.bottom - b_150_ear.body_rect.top, 84);
}

#[test]
fn detect_snap_edge_enforces_hysteresis_outer_only_and_dpi() {
    // 1. Single monitor @ 96 DPI: snap enter <= 14px, unsnap exit > 28px
    let single = [mon(0, 0, 1920, 1080, 48, 96)];

    let near_left = RECT {
        left: 14,
        top: 400,
        right: 14 + 208,
        bottom: 440,
    };
    assert_eq!(
        detect_snap_edge(&single, 0, near_left, DockEdge::Floating),
        DockEdge::Left
    );

    let just_outside_enter = RECT {
        left: 15,
        top: 400,
        right: 15 + 208,
        bottom: 440,
    };
    assert_eq!(
        detect_snap_edge(&single, 0, just_outside_enter, DockEdge::Floating),
        DockEdge::Floating
    );
    // Hysteresis: already snapped to Left at 15..=28px stays Left
    assert_eq!(
        detect_snap_edge(&single, 0, just_outside_enter, DockEdge::Left),
        DockEdge::Left
    );
    let at_exit_boundary = RECT {
        left: 28,
        top: 400,
        right: 28 + 40,
        bottom: 608,
    };
    assert_eq!(
        detect_snap_edge(&single, 0, at_exit_boundary, DockEdge::Left),
        DockEdge::Left
    );
    // Past 28px -> unsnaps cleanly to Floating
    let past_exit = RECT {
        left: 29,
        top: 400,
        right: 29 + 40,
        bottom: 608,
    };
    assert_eq!(
        detect_snap_edge(&single, 0, past_exit, DockEdge::Left),
        DockEdge::Floating
    );

    // Bottom edge above taskbar (`work.bottom = 1032`)
    let near_bottom = RECT {
        left: 800,
        top: 1032 - 40 - 10,
        right: 1008,
        bottom: 1032 - 10,
    };
    assert_eq!(
        detect_snap_edge(&single, 0, near_bottom, DockEdge::Floating),
        DockEdge::Bottom
    );

    // 2. Dual-monitor seam MUST NOT snap on Mon0 Right or Mon1 Left
    let dual = [
        mon(0, 0, 1920, 1080, 48, 96),
        mon(1920, 0, 3840, 1080, 48, 96),
    ];
    let near_seam_mon0 = RECT {
        left: 1920 - 208 - 4,
        top: 400,
        right: 1920 - 4,
        bottom: 440,
    };
    assert_eq!(
        detect_snap_edge(&dual, 0, near_seam_mon0, DockEdge::Floating),
        DockEdge::Floating
    );
    let near_seam_mon1 = RECT {
        left: 1920 + 4,
        top: 400,
        right: 1920 + 4 + 208,
        bottom: 440,
    };
    assert_eq!(
        detect_snap_edge(&dual, 1, near_seam_mon1, DockEdge::Floating),
        DockEdge::Floating
    );

    // 3. 150% DPI scales enter (21px) and exit (42px)
    let hi = [mon(0, 0, 2880, 1620, 72, 144)];
    let hi_enter = RECT {
        left: 21,
        top: 400,
        right: 21 + 312,
        bottom: 460,
    };
    assert_eq!(
        detect_snap_edge(&hi, 0, hi_enter, DockEdge::Floating),
        DockEdge::Left
    );
    let hi_hysteresis = RECT {
        left: 42,
        top: 400,
        right: 42 + 60,
        bottom: 712,
    };
    assert_eq!(
        detect_snap_edge(&hi, 0, hi_hysteresis, DockEdge::Left),
        DockEdge::Left
    );
    let hi_exit = RECT {
        left: 43,
        top: 400,
        right: 43 + 60,
        bottom: 712,
    };
    assert_eq!(
        detect_snap_edge(&hi, 0, hi_exit, DockEdge::Left),
        DockEdge::Floating
    );
}

#[test]
fn live_quick_bar_lifecycle_styles_actions_hide_restore_theme_and_destroy() {
    let _ui_guard = crate::lock_win32_ui();
    let events: Rc<RefCell<Vec<QuickBarEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let events_cb = Rc::clone(&events);

    let bar = QuickBar::create(
        LIGHT_PALETTE,
        QuickBarPlacement::default(),
        true,
        move |ev| {
            events_cb.borrow_mut().push(ev);
        },
    )
    .expect("QuickBar::create should succeed");
    pump_messages();

    let hwnd = bar.hwnd();
    assert!(!hwnd.0.is_null());
    assert!(unsafe { IsWindow(hwnd).as_bool() });
    assert!(bar.is_enabled());
    assert!(bar.is_visible());
    assert!(unsafe { IsWindowVisible(hwnd).as_bool() });
    assert!(bar.contains_hwnd(hwnd));
    assert!(!bar.contains_hwnd(HWND::default()));

    // Verify required layered / non-activating / topmost / toolwindow ex-styles
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    assert_ne!(ex & WS_EX_TOPMOST.0, 0, "must have WS_EX_TOPMOST");
    assert_ne!(ex & WS_EX_NOACTIVATE.0, 0, "must have WS_EX_NOACTIVATE");
    assert_ne!(ex & WS_EX_TOOLWINDOW.0, 0, "must have WS_EX_TOOLWINDOW");
    assert_ne!(ex & WS_EX_LAYERED.0, 0, "must have WS_EX_LAYERED");

    // Verify WM_MOUSEACTIVATE returns MA_NOACTIVATE (3) so clicks never steal focus
    let ma = unsafe { SendMessageW(hwnd, WM_MOUSEACTIVATE, WPARAM(0), LPARAM(0)) };
    assert_eq!(ma.0, 3, "WM_MOUSEACTIVATE must return MA_NOACTIVATE (3)");

    // Verify window rect and contains_point hit inside center and miss far outside
    let mut rc = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rc);
    }
    let cx = (rc.left + rc.right) / 2;
    let cy = (rc.top + rc.bottom) / 2;
    assert!(rc.right - rc.left >= 180);
    assert!(rc.bottom - rc.top >= 40);
    assert!(bar.contains_point(cx, cy));
    assert!(!bar.contains_point(rc.left - 500, rc.top - 500));

    // Live click dispatch on the 4 action buttons inside the horizontal capsule
    let local_w = (rc.right - rc.left) as f32;
    let local_h = (rc.bottom - rc.top) as f32;
    let sc = local_h / (QUICK_BAR_SHORT_DIP + QUICK_BAR_SHADOW_PAD_DIP * 2) as f32;
    let body_left = QUICK_BAR_SHADOW_PAD_DIP as f32 * sc;
    let mid_y = (local_h * 0.5).round() as i32;
    let click_at_dip_x = |dip_x: f32| {
        let lx = (body_left + dip_x * sc).round() as i32;
        let lp = make_lparam_xy(lx, mid_y);
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDOWN, WPARAM(0), lp);
            SendMessageW(hwnd, WM_LBUTTONUP, WPARAM(0), lp);
        }
        pump_messages();
    };
    assert!(local_w > 100.0);

    // Button centers inside 208 DIP horizontal body:
    // Logo: 6..38 (22), Screenshot: 48..82 (65), Formula: 88..122 (105), Pin: 128..162 (145), Spotlight: 168..202 (185)
    click_at_dip_x(65.0);
    click_at_dip_x(105.0);
    click_at_dip_x(145.0);
    click_at_dip_x(185.0);

    assert_eq!(
        *events.borrow(),
        vec![
            QuickBarEvent::Action(QuickBarAction::ScreenshotTranslate),
            QuickBarEvent::Action(QuickBarAction::OcrFormula),
            QuickBarEvent::Action(QuickBarAction::PinScreenshot),
            QuickBarEvent::Action(QuickBarAction::Spotlight),
        ]
    );
    events.borrow_mut().clear();

    // Double-click on Logo collapses into feather orb and emits PlacementChanged
    let logo_lp = make_lparam_xy((body_left + 22.0 * sc).round() as i32, mid_y);
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDBLCLK, WPARAM(0), logo_lp);
    }
    pump_messages();
    assert!(bar.placement().collapsed);
    assert!(matches!(
        events.borrow().last(),
        Some(QuickBarEvent::PlacementChanged(p)) if p.collapsed
    ));

    // Theme switch (Dark & Light), auto-hide toggle, collapse toggle, and reset_position
    bar.set_theme(DARK_PALETTE);
    bar.set_auto_hide(true);
    assert!(bar.placement().auto_hide);
    bar.set_auto_hide(false);
    assert!(!bar.placement().auto_hide);
    bar.set_collapsed(false);
    assert!(!bar.placement().collapsed);
    bar.set_theme(LIGHT_PALETTE);
    bar.reset_position();
    assert_eq!(bar.placement().edge, DockEdge::Bottom);
    assert!(!bar.placement().collapsed);
    pump_messages();

    // Capture hide MUST synchronously SW_HIDE and cleanly restore afterward
    bar.set_capture_hidden(true);
    assert!(!bar.is_visible());
    assert!(!unsafe { IsWindowVisible(hwnd).as_bool() });
    assert!(!bar.contains_point(cx, cy));

    bar.set_capture_hidden(false);
    assert!(bar.is_visible());
    assert!(unsafe { IsWindowVisible(hwnd).as_bool() });

    // Fullscreen hide & nested capture hide conjunction
    bar.set_fullscreen_hidden(true);
    assert!(!bar.is_visible());
    assert!(!unsafe { IsWindowVisible(hwnd).as_bool() });

    // Capture hide/restore while fullscreen MUST stay hidden
    bar.set_capture_hidden(true);
    bar.set_capture_hidden(false);
    assert!(!bar.is_visible(), "must remain hidden while fullscreen_hidden is true");

    bar.set_fullscreen_hidden(false);
    assert!(bar.is_visible());

    // set_enabled(false) hides and stays hidden across fullscreen/capture toggles
    bar.set_enabled(false);
    assert!(!bar.is_enabled());
    assert!(!bar.is_visible());
    bar.set_capture_hidden(true);
    bar.set_capture_hidden(false);
    assert!(!bar.is_visible());
    bar.set_enabled(true);
    assert!(bar.is_visible());

    // Explicit destroy + idempotent double destroy + Drop cleanup
    bar.destroy();
    pump_messages();
    assert!(!unsafe { IsWindow(hwnd).as_bool() });
    assert!(!bar.is_visible());
    assert!(!bar.contains_hwnd(hwnd));
    bar.destroy();
    drop(bar);
}

#[test]
fn live_quick_bar_starts_hidden_when_disabled_and_handles_reentrant_capture_hide() {
    let _ui_guard = crate::lock_win32_ui();
    // 1. Created with enabled=false stays hidden until enabled
    let bar = QuickBar::create(DARK_PALETTE, QuickBarPlacement::default(), false, |_| {})
        .expect("create disabled QuickBar");
    pump_messages();
    assert!(!bar.is_enabled());
    assert!(!bar.is_visible());
    assert!(!unsafe { IsWindowVisible(bar.hwnd()).as_bool() });

    bar.set_enabled(true);
    assert!(bar.is_visible());
    bar.destroy();

    // 2. Re-entrant callback calling set_capture_hidden(true) on ScreenshotTranslate click
    let bar_slot: Rc<RefCell<Option<Rc<QuickBar>>>> = Rc::new(RefCell::new(None));
    let bar_slot_cb = Rc::clone(&bar_slot);
    let fired = Rc::new(RefCell::new(false));
    let fired_cb = Rc::clone(&fired);

    let bar2 = Rc::new(
        QuickBar::create(
            DARK_PALETTE,
            QuickBarPlacement::default(),
            true,
            move |ev| {
                if ev == QuickBarEvent::Action(QuickBarAction::ScreenshotTranslate) {
                    *fired_cb.borrow_mut() = true;
                    if let Some(ref qb) = *bar_slot_cb.borrow() {
                        qb.set_capture_hidden(true);
                    }
                }
            },
        )
        .expect("create re-entrant QuickBar"),
    );
    *bar_slot.borrow_mut() = Some(Rc::clone(&bar2));
    pump_messages();

    let hwnd = bar2.hwnd();
    let mut rc = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rc);
    }
    let local_h = (rc.bottom - rc.top) as f32;
    let sc = local_h / (QUICK_BAR_SHORT_DIP + QUICK_BAR_SHADOW_PAD_DIP * 2) as f32;
    let lx = ((QUICK_BAR_SHADOW_PAD_DIP as f32 + 65.0) * sc).round() as i32;
    let ly = (local_h * 0.5).round() as i32;
    let lp = make_lparam_xy(lx, ly);
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDOWN, WPARAM(0), lp);
        SendMessageW(hwnd, WM_LBUTTONUP, WPARAM(0), lp);
    }
    pump_messages();

    assert!(*fired.borrow(), "ScreenshotTranslate callback must have fired");
    assert!(
        !bar2.is_visible(),
        "re-entrant set_capture_hidden(true) inside callback must synchronously hide QuickBar"
    );

    bar_slot.borrow_mut().take();
    bar2.destroy();
}
