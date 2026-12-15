//! Integration tests for Wave 1C:
//! - Direct `OverlayCaptureKind::{Translate, OcrOnly, PinImage, OcrFormula}` overlay modes,
//!   5-pill action bar layout (`翻译`, `识字`, `公式`, `贴图`, `取消`) at 100%/150%/200% DPI
//!   and narrow selections, primary highlights, guide hints, and keyboard resolution.
//! - Single-key `F1`–`F11` live hotkey recording (`record_live_hotkey`), bare `F12` rejection,
//!   modifier enforcement for letters/digits/Space, and standard combo acceptance.

use bluefeather_translator::platform::hotkeys::hotkeys_equal;
use bluefeather_translator::platform::theme::MonitorMetrics;
use bluefeather_translator::ui::dialogs::{
    record_live_hotkey, F12_RESERVED_ERROR, HOTKEY_RECORDER_HINT,
};
use bluefeather_translator::ui::overlay::{
    compute_action_bar_layout, resolve_confirm_key, resolve_confirm_key_for_kind, ActionBarButton,
    CaptureMode, ConfirmKeyOutcome, OverlayCaptureKind,
};
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};

fn make_monitor(left: i32, top: i32, right: i32, bottom: i32, dpi: u32) -> MonitorMetrics {
    let bounds = RECT {
        left,
        top,
        right,
        bottom,
    };
    MonitorMetrics {
        bounds,
        work: RECT {
            left,
            top,
            right,
            bottom: bottom - 40,
        },
        dpi,
    }
}

fn rect_center(r: RECT) -> POINT {
    POINT {
        x: (r.left + r.right) / 2,
        y: (r.top + r.bottom) / 2,
    }
}

fn assert_valid_five_button_layout(sel: RECT, mon: &MonitorMetrics, context: &str) {
    let lay = compute_action_bar_layout(sel, mon);

    // Bar fits completely inside monitor bounds
    assert!(
        lay.bar.left >= mon.bounds.left
            && lay.bar.right <= mon.bounds.right
            && lay.bar.top >= mon.bounds.top
            && lay.bar.bottom <= mon.bounds.bottom,
        "{context}: bar {:?} clipped outside monitor {:?}",
        lay.bar,
        mon.bounds
    );

    let buttons = [
        (ActionBarButton::Translate, lay.translate_btn, "Translate"),
        (ActionBarButton::OcrOnly, lay.ocr_only_btn, "OcrOnly"),
        (ActionBarButton::Formula, lay.formula_btn, "Formula"),
        (ActionBarButton::PinImage, lay.pin_image_btn, "PinImage"),
        (ActionBarButton::Cancel, lay.cancel_btn, "Cancel"),
    ];

    // Strict left-to-right non-overlapping geometry with positive area and aligned row
    for (idx, (_, rect, name)) in buttons.iter().enumerate() {
        assert!(
            rect.right > rect.left && rect.bottom > rect.top,
            "{context}: button {name} has non-positive dimensions: {rect:?}"
        );
        assert!(
            rect.left >= lay.bar.left
                && rect.right <= lay.bar.right
                && rect.top >= lay.bar.top
                && rect.bottom <= lay.bar.bottom,
            "{context}: button {name} {rect:?} exceeds bar {:?}",
            lay.bar
        );
        if idx > 0 {
            let prev = buttons[idx - 1].1;
            assert_eq!(rect.top, prev.top, "{context}: row top misaligned at {name}");
            assert_eq!(
                rect.bottom, prev.bottom,
                "{context}: row bottom misaligned at {name}"
            );
            assert!(
                prev.right < rect.left,
                "{context}: button {name} overlaps previous button ({prev:?} vs {rect:?})"
            );
            // Midpoint inside gap between adjacent buttons must NOT hit any button
            let gap_pt = POINT {
                x: (prev.right + rect.left) / 2,
                y: (rect.top + rect.bottom) / 2,
            };
            if gap_pt.x >= prev.right && gap_pt.x < rect.left {
                assert_eq!(
                    lay.hit_test(gap_pt),
                    None,
                    "{context}: gap before {name} should not hit any button"
                );
            }
        }
    }

    // Symmetric outer horizontal padding
    assert_eq!(
        lay.translate_btn.left - lay.bar.left,
        lay.bar.right - lay.cancel_btn.right,
        "{context}: asymmetric outer padding"
    );

    // Exact hit-testing at center and inner corners for all 5 pills
    for (expected, rect, name) in buttons {
        assert_eq!(
            lay.hit_test(rect_center(rect)),
            Some(expected),
            "{context}: center hit-test failed for {name}"
        );
        assert_eq!(
            lay.hit_test(POINT {
                x: rect.left,
                y: rect.top,
            }),
            Some(expected),
            "{context}: top-left inclusive hit-test failed for {name}"
        );
        assert_eq!(
            lay.hit_test(POINT {
                x: rect.right - 1,
                y: rect.bottom - 1,
            }),
            Some(expected),
            "{context}: bottom-right inclusive hit-test failed for {name}"
        );
    }

    // Outside the bar returns None
    assert_eq!(
        lay.hit_test(POINT {
            x: lay.bar.left - 2,
            y: lay.bar.top - 2,
        }),
        None,
        "{context}: point outside bar must miss"
    );
}

#[test]
fn action_bar_fits_all_five_buttons_across_dpis_and_narrow_selections() {
    let all_kinds = [
        OverlayCaptureKind::Translate,
        OverlayCaptureKind::OcrOnly,
        OverlayCaptureKind::PinImage,
        OverlayCaptureKind::OcrFormula,
    ];

    for dpi in [96u32, 144, 192] {
        let mon = make_monitor(0, 0, 1920, 1080, dpi);
        let selections = [
            (
                "standard centered selection",
                RECT {
                    left: 360,
                    top: 240,
                    right: 920,
                    bottom: 520,
                },
            ),
            (
                "narrow 12px formula line near left edge",
                RECT {
                    left: 8,
                    top: 200,
                    right: 20,
                    bottom: 228,
                },
            ),
            (
                "narrow 10px selection near right edge",
                RECT {
                    left: 1906,
                    top: 300,
                    right: 1916,
                    bottom: 324,
                },
            ),
            (
                "narrow 16px selection near bottom-left corner",
                RECT {
                    left: 4,
                    top: 1050,
                    right: 20,
                    bottom: 1074,
                },
            ),
            (
                "full-screen selection",
                mon.bounds,
            ),
        ];

        for (label, sel) in selections {
            let ctx = format!("dpi={dpi} ({label})");
            assert_valid_five_button_layout(sel, &mon, &ctx);
        }

        // Compact 800x600 monitor at 200% DPI must still fit all 5 buttons cleanly
        if dpi == 192 {
            let compact = make_monitor(0, 0, 800, 600, dpi);
            assert_valid_five_button_layout(
                RECT {
                    left: 100,
                    top: 120,
                    right: 220,
                    bottom: 200,
                },
                &compact,
                "800x600 @ 200% DPI",
            );
        }

        // Secondary HiDPI monitor with negative X coordinates
        let neg_mon = make_monitor(-2560, 0, 0, 1440, dpi);
        assert_valid_five_button_layout(
            RECT {
                left: -2540,
                top: 180,
                right: -2520,
                bottom: 210,
            },
            &neg_mon,
            &format!("negative-X monitor narrow selection dpi={dpi}"),
        );
    }

    // Verify every OverlayCaptureKind maps to a distinct primary action bar button
    let primaries: Vec<ActionBarButton> = all_kinds.iter().map(|k| k.primary_button()).collect();
    assert_eq!(
        primaries,
        vec![
            ActionBarButton::Translate,
            ActionBarButton::OcrOnly,
            ActionBarButton::PinImage,
            ActionBarButton::Formula,
        ]
    );
}

#[test]
fn overlay_guide_hints_match_direct_formula_and_pin_modes() {
    assert_eq!(
        OverlayCaptureKind::OcrFormula.guide_hint(),
        "拖拽框选数学公式 · 松开直接识别为 LaTeX 并预览（Esc 取消）"
    );
    assert_eq!(
        OverlayCaptureKind::PinImage.guide_hint(),
        "拖拽框选区域 · 松开直接置顶贴图（Esc 取消）"
    );
    assert!(OverlayCaptureKind::Translate.guide_hint().contains("F 公式"));
    assert!(OverlayCaptureKind::Translate.guide_hint().contains("P 贴图"));
    assert!(OverlayCaptureKind::OcrOnly.guide_hint().contains("F 公式"));
    assert!(OverlayCaptureKind::OcrOnly.guide_hint().contains("Esc"));
}

#[test]
fn confirm_keyboard_resolution_covers_f_enter_p_t_o_esc_under_all_capture_kinds() {
    let all_kinds = [
        OverlayCaptureKind::Translate,
        OverlayCaptureKind::OcrOnly,
        OverlayCaptureKind::PinImage,
        OverlayCaptureKind::OcrFormula,
    ];

    for initial in all_kinds {
        // Enter always confirms with the initial launch kind
        assert_eq!(
            resolve_confirm_key_for_kind(VK_RETURN.0 as usize, initial),
            Some(ConfirmKeyOutcome::Confirm(initial)),
            "Enter should confirm initial kind {initial:?}"
        );

        // Direct action shortcuts override the initial kind regardless of launch mode
        assert_eq!(
            resolve_confirm_key_for_kind(b'F' as usize, initial),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrFormula)),
            "F should trigger Formula OCR from {initial:?}"
        );
        assert_eq!(
            resolve_confirm_key_for_kind(b'O' as usize, initial),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::OcrOnly)),
            "O should trigger OcrOnly from {initial:?}"
        );
        assert_eq!(
            resolve_confirm_key_for_kind(b'P' as usize, initial),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage)),
            "P should trigger PinImage from {initial:?}"
        );
        assert_eq!(
            resolve_confirm_key_for_kind(b'T' as usize, initial),
            Some(ConfirmKeyOutcome::Confirm(OverlayCaptureKind::PinImage)),
            "T should trigger PinImage from {initial:?}"
        );

        // Esc always cancels
        assert_eq!(
            resolve_confirm_key_for_kind(VK_ESCAPE.0 as usize, initial),
            Some(ConfirmKeyOutcome::Cancel),
            "Esc should cancel from {initial:?}"
        );

        // Unmapped virtual keys (including lowercase ASCII values like 0x66 = VK_NUMPAD6) return None
        for unused_vk in [b'A' as usize, b'X' as usize, b'f' as usize, 0x70usize] {
            assert_eq!(
                resolve_confirm_key_for_kind(unused_vk, initial),
                None,
                "unmapped vk {unused_vk:#x} should be ignored under {initial:?}"
            );
        }
    }

    // Legacy `resolve_confirm_key` wrapper stays backward-compatible
    assert_eq!(
        resolve_confirm_key(VK_RETURN.0 as usize, false),
        Some(CaptureMode::Translate)
    );
    assert_eq!(
        resolve_confirm_key(VK_RETURN.0 as usize, true),
        Some(CaptureMode::OcrOnly)
    );
    assert_eq!(
        resolve_confirm_key(b'O' as usize, false),
        Some(CaptureMode::OcrOnly)
    );
    assert_eq!(
        resolve_confirm_key(b'P' as usize, false),
        Some(CaptureMode::PinImage)
    );
    assert_eq!(
        resolve_confirm_key(b'T' as usize, true),
        Some(CaptureMode::PinImage)
    );
    assert_eq!(
        resolve_confirm_key(VK_ESCAPE.0 as usize, false),
        Some(CaptureMode::Cancelled)
    );
    assert_eq!(resolve_confirm_key(b'F' as usize, false), None);
}

#[test]
fn record_live_hotkey_accepts_bare_f1_to_f11_and_rejects_bare_f12_and_unmodified_keys() {
    // 1. Bare F1..=F11 (0x70..=0x7A) accepted with zero modifiers
    for n in 1u32..=11 {
        let vk = 0x6F + n;
        let hk = record_live_hotkey(vk, false, false, false, false)
            .unwrap_or_else(|e| panic!("bare F{n} (vk={vk:#x}) should be accepted, got err: {e}"));
        assert!(
            hk.modifiers.is_empty(),
            "bare F{n} must have no modifiers, got {:?}",
            hk.modifiers
        );
        assert_eq!(hk.key, format!("F{n}"));
        assert_eq!(hk.label(), format!("F{n}"));
        assert_eq!(hk.vk(), vk);
        // MOD_NOREPEAT (0x4000) with zero Ctrl/Alt/Shift/Win flags
        assert_eq!(hk.win32_modifiers(), 0x4000);
    }

    // Distinct single-key F bindings vs modified F bindings
    let f1 = record_live_hotkey(0x70, false, false, false, false).unwrap();
    let f4 = record_live_hotkey(0x73, false, false, false, false).unwrap();
    let ctrl_f4 = record_live_hotkey(0x73, true, false, false, false).unwrap();
    assert!(!hotkeys_equal(&f1, &f4));
    assert!(!hotkeys_equal(&f4, &ctrl_f4));

    // 2. Bare F12 (0x7B) rejected with exact helpful Windows reserved-key message
    let f12_err = record_live_hotkey(0x7B, false, false, false, false)
        .expect_err("bare F12 must be rejected");
    assert_eq!(f12_err, F12_RESERVED_ERROR);
    assert_eq!(
        f12_err,
        "F12 为 Windows 系统保留键，请改用 F1–F11 单键或组合键"
    );

    // Shift + F12 (still no Ctrl/Alt/Win) also rejected with the F12 reserved message
    let shift_f12_err = record_live_hotkey(0x7B, false, false, true, false)
        .expect_err("Shift+F12 without Ctrl/Alt/Win must be rejected");
    assert_eq!(shift_f12_err, F12_RESERVED_ERROR);

    // Shift + F1 (without Ctrl/Alt/Win) rejected to prevent unsafe modifier-less-primary combos
    assert!(record_live_hotkey(0x70, false, false, true, false).is_err());

    // 3. Bare letters, digits, Space, and Shift-only letters/Space must still be rejected
    for (vk, shift, label) in [
        (b'A' as u32, false, "bare A"),
        (b'Z' as u32, false, "bare Z"),
        (b'0' as u32, false, "bare 0"),
        (0x20u32, false, "bare Space"),
        (b'A' as u32, true, "Shift+A"),
        (0x20u32, true, "Shift+Space"),
        (0x09u32, false, "bare Tab"),
    ] {
        assert!(
            record_live_hotkey(vk, false, false, shift, false).is_err(),
            "{label} must be rejected"
        );
    }

    // Unsupported keys rejected even with modifiers (e.g., Ctrl+Tab, Ctrl+F13)
    assert!(record_live_hotkey(0x09, true, false, false, false).is_err());
    assert!(record_live_hotkey(0x7C, true, false, false, false).is_err());

    // 4. Standard modifier combinations accepted cleanly
    let ctrl_alt_o = record_live_hotkey(b'O' as u32, true, true, false, false).unwrap();
    assert_eq!(ctrl_alt_o.label(), "Ctrl + Alt + O");
    assert_eq!(ctrl_alt_o.vk(), b'O' as u32);

    let ctrl_alt_space = record_live_hotkey(0x20, true, true, false, false).unwrap();
    assert_eq!(ctrl_alt_space.label(), "Ctrl + Alt + Space");
    assert_eq!(ctrl_alt_space.vk(), 0x20);

    let alt_f12 = record_live_hotkey(0x7B, false, true, false, false).unwrap();
    assert_eq!(alt_f12.label(), "Alt + F12");
    assert_eq!(alt_f12.vk(), 0x7B);

    let ctrl_shift_f11 = record_live_hotkey(0x7A, true, false, true, false).unwrap();
    assert_eq!(ctrl_shift_f11.label(), "Ctrl + Shift + F11");
    assert_eq!(ctrl_shift_f11.vk(), 0x7A);

    let win_5 = record_live_hotkey(b'5' as u32, false, false, false, true).unwrap();
    assert_eq!(win_5.label(), "Win + 5");

    // 5. Recorder hint matches expected UX copy
    assert_eq!(
        HOTKEY_RECORDER_HINT,
        "按下新快捷键（支持 F1–F11 单键或 Ctrl/Alt 组合键），Esc 取消"
    );
}
