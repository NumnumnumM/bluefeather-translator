//! Feature #5 tests:
//! 1. Multi-Popup Pin & Fork (`SelectionPopup` multi-HWND map, auto-fork, cascade offset,
//!    cap eviction, per-window Esc/Close, live theme/display sync, `contains_hwnd`).
//! 2. Screenshot Overlay「贴图」button layout, hit-testing, and `P`/`T` keyboard shortcuts.
//! 3. Snipaste-style `SnipPinManager` pure zoom/opacity/aspect math + live Win32 lifecycle,
//!    wheel zoom, Ctrl+wheel opacity, double-click & Esc close, and cap enforcement.

use bluefeather_translator::core::config::DisplaySettings;
use bluefeather_translator::core::rich_text::RichText;
use bluefeather_translator::platform::screenshot::MonitorSnapshot;
use bluefeather_translator::platform::theme::MonitorMetrics;
use bluefeather_translator::ui::overlay::{
    compute_action_bar_layout, resolve_confirm_key_for_kind, ActionBarButton, ConfirmKeyOutcome,
    OverlayCaptureKind,
};
use bluefeather_translator::ui::palette::{DARK_PALETTE, LIGHT_PALETTE};
use bluefeather_translator::ui::popup::{
    cascade_avoid_overlap, PopupAction, SelectionPopup, MAX_PINNED_POPUPS,
};
use bluefeather_translator::ui::snip_pin::{
    aspect_preserving_size, clamp_opacity, clamp_zoom, compute_zoomed_window_rect,
    crop_snapshots_to_bgra, opacity_to_alpha, step_opacity, step_zoom, PinnedImage, SnipPinEvent,
    SnipPinManager, MAX_OPACITY, MAX_SNIP_PINS, MAX_ZOOM, MIN_OPACITY, MIN_ZOOM,
};
use std::cell::RefCell;
use std::rc::Rc;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::UpdateWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetLayeredWindowAttributes, GetWindowRect, IsWindow, IsWindowVisible,
    PeekMessageW, SendMessageW, TranslateMessage, LAYERED_WINDOW_ATTRIBUTES_FLAGS, MSG, PM_REMOVE,
    WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_MOUSEWHEEL,
};

fn pump_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn make_gradient_bgra(width: u32, height: u32, tint_r: u8) -> PinnedImage {
    let mut bgra = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let b = ((x * 255) / width.max(1)) as u8;
            let g = ((y * 255) / height.max(1)) as u8;
            bgra.extend_from_slice(&[b, g, tint_r, 255]);
        }
    }
    PinnedImage::new(width, height, bgra).expect("valid gradient BGRA")
}

// ---------------------------------------------------------------------------
// 1. Multi-Popup Pin & Fork Tests (`src/ui/popup.rs`)
// ---------------------------------------------------------------------------

#[test]
fn popup_cascade_avoid_overlap_shifts_and_clamps_inside_work_area() {
    let work = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    let card1 = RECT {
        left: 200,
        top: 200,
        right: 636,
        bottom: 380,
    };

    // Empty pinned list leaves candidate untouched
    assert_eq!(cascade_avoid_overlap(card1, &[], work, 28, 20), card1);

    // Overlapping candidate shifts diagonally by step_px
    let shifted = cascade_avoid_overlap(card1, &[card1], work, 28, 20);
    assert_eq!(shifted.left, 228);
    assert_eq!(shifted.top, 228);
    assert_eq!(shifted.right - shifted.left, card1.right - card1.left);
    assert_eq!(shifted.bottom - shifted.top, card1.bottom - card1.top);

    // Chained cascade avoids all existing pinned cards and stays inside work area
    let shifted2 = cascade_avoid_overlap(card1, &[card1, shifted], work, 28, 20);
    assert_eq!(shifted2.left, 256);
    assert_eq!(shifted2.top, 256);
    assert!(shifted2.left >= work.left && shifted2.right <= work.right);
    assert!(shifted2.top >= work.top && shifted2.bottom <= work.bottom);
}

#[test]
fn selection_popup_pin_and_fork_lifecycle_esc_theme_cap_and_cleanup() {
    let _ui_guard = crate::lock_win32_ui();
    let actions: Rc<RefCell<Vec<PopupAction>>> = Rc::new(RefCell::new(Vec::new()));
    let actions_cb = Rc::clone(&actions);

    let popup = SelectionPopup::create(DARK_PALETTE, DisplaySettings::default(), move |act| {
        actions_cb.borrow_mut().push(act);
    })
    .expect("create SelectionPopup");

    // 1. Show Card 1
    popup.start_card(
        RichText::plain("Hello world"),
        0,
        200,
        200,
        "译文",
        "正在翻译…",
        false,
        false,
    );
    popup.complete(&RichText::plain("你好，世界"), false, "120 ms", false, None);
    let hwnd1 = popup.hwnd();
    unsafe {
        let _ = UpdateWindow(hwnd1);
    }
    pump_messages();
    assert_eq!(popup.pinned_count(), 0);
    assert!(popup.contains_hwnd(hwnd1));

    // 2. Pin Card 1 -> show Card 2 at identical anchor -> Card 1 forks cleanly!
    popup.set_pinned(true);
    assert!(popup.is_pinned());
    assert_eq!(popup.pinned_count(), 0);

    let mut rc1 = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd1, &mut rc1);
    }

    popup.start_card(
        RichText::plain("Second selection"),
        0,
        200,
        200,
        "译文",
        "正在翻译…",
        false,
        false,
    );
    popup.complete(&RichText::plain("第二段译文"), false, "95 ms", false, None);
    let hwnd2 = popup.hwnd();
    unsafe {
        let _ = UpdateWindow(hwnd2);
    }
    pump_messages();

    assert_eq!(popup.pinned_count(), 1, "pinned Card 1 must be forked into pool");
    assert_ne!(hwnd2, hwnd1, "active HWND must be freshly created after fork");
    assert!(!popup.is_pinned(), "new active card starts unpinned");
    assert!(
        unsafe { IsWindow(hwnd1).as_bool() && IsWindowVisible(hwnd1).as_bool() },
        "forked pinned Card 1 must remain alive and visible"
    );
    assert!(popup.contains_hwnd(hwnd1), "contains_hwnd must cover pinned Card 1");
    assert!(popup.contains_hwnd(hwnd2), "contains_hwnd must cover active Card 2");
    assert!(
        popup.contains_point((rc1.left + rc1.right) / 2, (rc1.top + rc1.bottom) / 2),
        "contains_point must cover pinned Card 1 so click auto-dismiss doesn't misfire"
    );

    // Card 2 must be cascade-offset away from pinned Card 1's top-left corner
    let mut rc2 = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd2, &mut rc2);
    }
    assert!(
        rc2.left != rc1.left || rc2.top != rc1.top,
        "new card should cascade-offset away from overlapping pinned card: rc1={rc1:?}, rc2={rc2:?}"
    );

    // 3. Theme & display updates propagate to BOTH active and pinned cards without panicking
    popup.update_theme(LIGHT_PALETTE);
    let disp = DisplaySettings {
        spacing: 8,
        ..DisplaySettings::default()
    };
    popup.update_display_settings(disp);
    pump_messages();
    assert_eq!(popup.pinned_count(), 1);

    // 4. Esc on forked pinned Card 1 destroys ONLY Card 1 and does NOT emit PopupAction::Close
    actions.borrow_mut().clear();
    unsafe {
        SendMessageW(hwnd1, WM_KEYDOWN, WPARAM(VK_ESCAPE.0 as usize), LPARAM(0));
    }
    pump_messages();
    assert_eq!(popup.pinned_count(), 0, "Esc on forked card must remove it from pool");
    assert!(
        !unsafe { IsWindow(hwnd1).as_bool() },
        "forked pinned Card 1 HWND must be destroyed on Esc"
    );
    assert!(
        unsafe { IsWindow(hwnd2).as_bool() } && popup.is_visible(),
        "active Card 2 must remain open when forked Card 1 closes"
    );
    assert!(
        actions.borrow().is_empty(),
        "closing a forked card must not emit active PopupAction::Close"
    );

    // 5. Pool cap enforcement (MAX_PINNED_POPUPS = 8) evicts oldest cleanly
    let mut forked_hwnds = Vec::new();
    for idx in 0..(MAX_PINNED_POPUPS + 2) {
        popup.start_card(
            RichText::plain(format!("Source {idx}")),
            0,
            180,
            180,
            "译文",
            "…",
            false,
            false,
        );
        popup.complete(&RichText::plain(format!("译文 {idx}")), false, "80 ms", false, None);
        forked_hwnds.push(popup.hwnd());
        popup.set_pinned(true);
        assert!(popup.fork_pinned_if_needed());
    }
    pump_messages();
    assert_eq!(popup.pinned_count(), MAX_PINNED_POPUPS);
    assert!(
        !unsafe { IsWindow(forked_hwnds[0]).as_bool() },
        "oldest pinned popup should be evicted and destroyed when exceeding cap"
    );
    assert!(
        !unsafe { IsWindow(forked_hwnds[1]).as_bool() },
        "second oldest pinned popup should be evicted and destroyed when exceeding cap"
    );
    assert!(
        unsafe { IsWindow(*forked_hwnds.last().unwrap()).as_bool() },
        "newest pinned popup must remain alive"
    );

    // 6. close_all_pinned cleans up every pinned window while leaving active popup usable
    let live_before_close = popup.pinned_hwnds();
    popup.close_all_pinned();
    pump_messages();
    assert_eq!(popup.pinned_count(), 0);
    for h in live_before_close {
        assert!(!unsafe { IsWindow(h).as_bool() }, "pinned HWND leaked after close_all_pinned");
    }

    popup.dismiss();
    pump_messages();
}

// ---------------------------------------------------------------------------
// 2. Screenshot Overlay「贴图」Button & Shortcut Tests (`src/ui/overlay.rs`)
// ---------------------------------------------------------------------------

#[test]
fn overlay_action_bar_pin_image_button_layout_hit_test_and_shortcuts() {
    for dpi in [96u32, 144u32] {
        let mon = MonitorMetrics {
            bounds: RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            work: RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            dpi,
        };
        let sel = RECT {
            left: 300,
            top: 220,
            right: 880,
            bottom: 520,
        };
        let lay = compute_action_bar_layout(sel, &mon);

        // Strict left-to-right non-overlapping button sequence inside bar
        assert!(lay.bar.left <= lay.translate_btn.left);
        assert!(lay.translate_btn.right < lay.ocr_only_btn.left);
        assert!(lay.ocr_only_btn.right < lay.pin_image_btn.left);
        assert!(lay.pin_image_btn.right < lay.cancel_btn.left);
        assert!(lay.cancel_btn.right <= lay.bar.right);
        assert!(lay.bar.left >= mon.bounds.left && lay.bar.right <= mon.bounds.right);
        assert!(lay.bar.top >= mon.bounds.top && lay.bar.bottom <= mon.bounds.bottom);

        // Exact hit testing for all 4 buttons including the new「贴图」pill
        let center = |r: RECT| POINT {
            x: (r.left + r.right) / 2,
            y: (r.top + r.bottom) / 2,
        };
        assert_eq!(lay.hit_test(center(lay.translate_btn)), Some(ActionBarButton::Translate));
        assert_eq!(lay.hit_test(center(lay.ocr_only_btn)), Some(ActionBarButton::OcrOnly));
        assert_eq!(lay.hit_test(center(lay.pin_image_btn)), Some(ActionBarButton::PinImage));
        assert_eq!(lay.hit_test(center(lay.cancel_btn)), Some(ActionBarButton::Cancel));
    }

    // Keyboard shortcuts: P / T -> PinImage, Enter -> default kind, Esc -> Cancel
    assert_eq!(
        resolve_confirm_key_for_kind(b'P' as usize, OverlayCaptureKind::Translate),
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
    );
    assert_eq!(
        resolve_confirm_key_for_kind(b'P' as usize, OverlayCaptureKind::OcrOnly),
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
    );
    assert_eq!(
        resolve_confirm_key_for_kind(b'T' as usize, OverlayCaptureKind::Translate),
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
    );
    assert_eq!(
        resolve_confirm_key_for_kind(b'T' as usize, OverlayCaptureKind::OcrOnly),
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage))
    );
    assert_eq!(
        resolve_confirm_key_for_kind(VK_RETURN.0 as usize, OverlayCaptureKind::Translate),
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::Translate))
    );
    assert_eq!(
        resolve_confirm_key_for_kind(VK_RETURN.0 as usize, OverlayCaptureKind::OcrOnly),
        Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrOnly))
    );
    assert_eq!(
        resolve_confirm_key_for_kind(VK_ESCAPE.0 as usize, OverlayCaptureKind::Translate),
        Some(ConfirmKeyOutcome::Cancel)
    );
}

// ---------------------------------------------------------------------------
// 3. Snipaste-Style Pinned Image Manager Tests (`src/ui/snip_pin.rs`)
// ---------------------------------------------------------------------------

#[test]
fn snip_pin_zoom_opacity_aspect_and_crop_math() {
    // Zoom bounds & snapping to exact 100%
    assert_eq!(clamp_zoom(0.01), MIN_ZOOM);
    assert_eq!(clamp_zoom(10.0), MAX_ZOOM);
    let zoomed_in = step_zoom(1.0, 1.0);
    assert!((zoomed_in - 1.10).abs() < 0.001);
    let back_to_one = step_zoom(zoomed_in, -1.0);
    assert!((back_to_one - 1.0).abs() < 1e-5, "zooming back across 100% should snap cleanly");

    // Aspect ratio invariant across scales
    for z in [0.25f32, 0.5, 1.0, 1.75, 3.0, 4.0] {
        let (w, h) = aspect_preserving_size(320, 160, z);
        assert_eq!(w, h * 2, "aspect ratio 2:1 drifted at zoom {z}: {w}x{h}");
    }

    // Cursor-anchored zoom keeps pivot stationary & clamps reachable inside monitor work area
    let work = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    let cur = RECT {
        left: 400,
        top: 300,
        right: 720,
        bottom: 460,
    };
    let (z2, r2) = compute_zoomed_window_rect(cur, 320, 160, 1.0, 2.0, POINT { x: 560, y: 380 }, work);
    assert!(z2 > 1.18 && z2 < 1.25);
    assert!(((r2.left + r2.right) / 2 - 560).abs() <= 1);
    assert!(((r2.top + r2.bottom) / 2 - 380).abs() <= 1);

    // Opacity math & alpha byte mapping
    assert_eq!(clamp_opacity(0.05), MIN_OPACITY);
    assert_eq!(clamp_opacity(2.5), MAX_OPACITY);
    assert_eq!(opacity_to_alpha(1.0), 255);
    assert_eq!(opacity_to_alpha(0.30), 77);
    assert!((step_opacity(0.80, -2.0) - 0.70).abs() < 1e-5);
    assert!((step_opacity(0.30, -2.0) - MIN_OPACITY).abs() < 1e-5);

    // BGRA crop from MonitorSnapshot & grayscale conversion
    let img = make_gradient_bgra(8, 6, 180);
    let snap = MonitorSnapshot {
        bounds: RECT {
            left: 100,
            top: 50,
            right: 108,
            bottom: 56,
        },
        width: 8,
        height: 6,
        gray: Vec::new(),
        bgra: img.bgra.clone(),
    };
    let sub = crop_snapshots_to_bgra(
        &[snap],
        RECT {
            left: 102,
            top: 51,
            right: 106,
            bottom: 55,
        },
    )
    .expect("crop sub-rect");
    assert_eq!((sub.width, sub.height), (4, 4));
    assert_eq!(sub.to_gray().len(), 16);
}

#[test]
fn snip_pin_manager_live_win32_zoom_opacity_close_and_cap() {
    let _ui_guard = crate::lock_win32_ui();
    let events: Rc<RefCell<Vec<SnipPinEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let events_cb = Rc::clone(&events);

    let mut mgr = SnipPinManager::new(move |ev| {
        events_cb.borrow_mut().push(ev);
    });
    assert_eq!(mgr.count(), 0);

    // Reject invalid buffers cleanly
    assert!(mgr
        .pin_image(
            PinnedImage {
                width: 10,
                height: 10,
                bgra: vec![0; 8],
            },
            100,
            100,
            DARK_PALETTE,
        )
        .is_err());

    // 1. Pin image #1 (160x80 -> 2:1 aspect ratio)
    let id1 = mgr
        .pin_image(make_gradient_bgra(160, 80, 220), 220, 180, DARK_PALETTE)
        .expect("pin image 1");
    let hwnd1 = HWND(id1 as _);
    pump_messages();
    assert_eq!(mgr.count(), 1);
    assert!(mgr.contains_hwnd(hwnd1));
    assert!(unsafe { IsWindow(hwnd1).as_bool() && IsWindowVisible(hwnd1).as_bool() });

    let mut rc_init = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd1, &mut rc_init);
    }
    assert_eq!(rc_init.right - rc_init.left, 160);
    assert_eq!(rc_init.bottom - rc_init.top, 80);

    // 2. Mouse wheel zooms smoothly while preserving 2:1 aspect ratio
    let wheel_up = WPARAM(((240i16 as u16) as usize) << 16); // +2 notches
    let center_lp = LPARAM((((rc_init.top + 40) as isize) << 16) | ((rc_init.left + 80) as isize & 0xFFFF));
    unsafe {
        SendMessageW(hwnd1, WM_MOUSEWHEEL, wheel_up, center_lp);
    }
    pump_messages();
    let mut rc_zoomed = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd1, &mut rc_zoomed);
    }
    let zw = rc_zoomed.right - rc_zoomed.left;
    let zh = rc_zoomed.bottom - rc_zoomed.top;
    assert!(zw > 180, "wheel zoom-in should enlarge pinned image: got {zw}x{zh}");
    assert!((zw - zh * 2).abs() <= 2, "aspect ratio should stay 2:1: got {zw}x{zh}");

    // 3. Ctrl + Mouse Wheel reduces opacity via SetLayeredWindowAttributes
    const MK_CONTROL_BITS: usize = 0x0008;
    let ctrl_wheel_down = WPARAM(((((-240i16) as u16) as usize) << 16) | MK_CONTROL_BITS);
    unsafe {
        SendMessageW(hwnd1, WM_MOUSEWHEEL, ctrl_wheel_down, center_lp);
    }
    pump_messages();
    let mut alpha = 255u8;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    unsafe {
        let _ = GetLayeredWindowAttributes(hwnd1, None, Some(&mut alpha), Some(&mut flags));
    }
    assert!(
        (77..245).contains(&alpha),
        "Ctrl+Wheel down should reduce window alpha smoothly, got alpha={alpha}"
    );

    // 4. Pin image #2, update palette across all pins, double-click closes ONLY image #1
    let id2 = mgr
        .pin_image(make_gradient_bgra(120, 90, 90), 420, 220, DARK_PALETTE)
        .expect("pin image 2");
    let hwnd2 = HWND(id2 as _);
    assert_eq!(mgr.count(), 2);
    assert!(mgr.contains_hwnd(hwnd2));

    mgr.update_palette(LIGHT_PALETTE);
    pump_messages();

    unsafe {
        SendMessageW(hwnd1, WM_LBUTTONDBLCLK, WPARAM(0), LPARAM((20 << 16) | 20));
    }
    pump_messages();
    assert_eq!(mgr.count(), 1, "double-click should close only pinned image #1");
    assert!(!unsafe { IsWindow(hwnd1).as_bool() });
    assert!(unsafe { IsWindow(hwnd2).as_bool() });
    assert!(
        events
            .borrow()
            .iter()
            .any(|e| matches!(e, SnipPinEvent::Closed(id) if *id == id1)),
        "closing image #1 must emit SnipPinEvent::Closed(id1)"
    );

    // 5. Esc closes image #2 cleanly
    unsafe {
        SendMessageW(hwnd2, WM_KEYDOWN, WPARAM(VK_ESCAPE.0 as usize), LPARAM(0));
    }
    pump_messages();
    assert_eq!(mgr.count(), 0);
    assert!(!unsafe { IsWindow(hwnd2).as_bool() });

    // 6. Enforce MAX_SNIP_PINS cap & close_all with zero leaked handles
    let mut ids = Vec::new();
    for i in 0..(MAX_SNIP_PINS + 2) {
        let id = mgr
            .pin_image(
                make_gradient_bgra(64, 48, (i * 17) as u8),
                120 + (i as i32) * 16,
                120 + (i as i32) * 16,
                DARK_PALETTE,
            )
            .expect("pin cap test");
        ids.push(id);
    }
    pump_messages();
    assert_eq!(mgr.count(), MAX_SNIP_PINS);
    assert!(!unsafe { IsWindow(HWND(ids[0] as _)).as_bool() });
    assert!(!unsafe { IsWindow(HWND(ids[1] as _)).as_bool() });

    let remaining = mgr.hwnds();
    mgr.close_all();
    pump_messages();
    assert_eq!(mgr.count(), 0);
    for id in remaining {
        assert!(!unsafe { IsWindow(HWND(id as _)).as_bool() });
    }
}
