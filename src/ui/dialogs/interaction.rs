//! Interactive Shortcut Recorder & Shortcut-Only Application Rules dialog
//! (`快捷键与应用规则`) supporting all 5 global hotkeys (including Spotlight Quick
//! Translation Bar) with live key-combo recording, conflict detection, and defaults.

use super::host::{draw_input_shell, pick_exe_files, rect_contains, run_fluent_dialog, FluentDialogModel};
use crate::core::config::{is_valid_exe_name, Hotkey, InteractionSettings};
use crate::platform::hotkeys::{
    default_spotlight_hotkey, hotkey_from_live_key_extended, hotkeys_equal,
};
use crate::platform::theme::scale_px;
use crate::ui::d2d::{BtnStyle, Canvas, HitBox, IconKind};
use crate::ui::palette::Palette;
use crate::ui::richedit::RichEditBox;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

struct InteractionModel {
    hotkeys: [Hotkey; 5],
    recording: Option<usize>,
    apps_box: RichEditBox,
    apps_track: Option<D2D_RECT_F>,
    error: String,
    out: Rc<RefCell<Option<(InteractionSettings, Hotkey)>>>,
}

const HOTKEY_LABELS: [&str; 5] = [
    "划词翻译",
    "截屏翻译",
    "原地替换翻译",
    "截屏识字（仅复制）",
    "聚光灯快译",
];

/// Hint displayed inside an active shortcut slot while recording a live key press.
pub const HOTKEY_RECORDER_HINT: &str =
    "按下新快捷键（支持 F1–F11 单键或 Ctrl/Alt 组合键），Esc 取消";

/// Error returned when a user tries to bind bare `F12` (reserved by Windows for debugging).
pub const F12_RESERVED_ERROR: &str = "F12 为 Windows 系统保留键，请改用 F1–F11 单键或组合键";

const INVALID_HOTKEY_ERROR: &str =
    "请按 F1–F11 单键，或使用 Ctrl / Alt / Win 搭配字母、数字、Space 或 F1–F12。";

/// Validate and construct a [`Hotkey`] from live Win32 key-down state.
///
/// - Bare function keys `VK_F1..=VK_F11` (`0x70..=0x7A`) are accepted with zero modifiers.
/// - Bare `VK_F12` (`0x7B`, or `Shift+F12` without `Ctrl`/`Alt`/`Win`) is rejected with
///   [`F12_RESERVED_ERROR`].
/// - Letters (`A–Z`), digits (`0–9`), `Space`, and modified `F1–F12` require at least one
///   of `Ctrl`, `Alt`, or `Win`.
pub fn record_live_hotkey(
    vk: u32,
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
) -> Result<Hotkey, String> {
    const VK_F1: u32 = 0x70;
    const VK_F11: u32 = 0x7A;
    const VK_F12: u32 = 0x7B;

    let has_primary_mod = ctrl || alt || win;
    let any_mod = has_primary_mod || shift;

    if (VK_F1..=VK_F11).contains(&vk) && !any_mod {
        return Ok(Hotkey {
            modifiers: Vec::new(),
            key: format!("F{}", vk - 0x6F),
        });
    }
    if vk == VK_F12 && !has_primary_mod {
        return Err(F12_RESERVED_ERROR.into());
    }
    if !has_primary_mod {
        return Err(INVALID_HOTKEY_ERROR.into());
    }
    hotkey_from_live_key_extended(ctrl, alt, shift, win, vk)
        .ok_or_else(|| INVALID_HOTKEY_ERROR.into())
}

fn default_five_hotkeys() -> [Hotkey; 5] {
    let def = InteractionSettings::default();
    [
        def.selection,
        def.screenshot,
        def.replace_selection,
        def.ocr_only,
        default_spotlight_hotkey(),
    ]
}

fn has_duplicate_hotkeys_5(hotkeys: &[Hotkey; 5]) -> bool {
    for i in 0..hotkeys.len() {
        for j in (i + 1)..hotkeys.len() {
            if hotkeys_equal(&hotkeys[i], &hotkeys[j]) {
                return true;
            }
        }
    }
    false
}

impl InteractionModel {
    fn layout_children(&self, hwnd: HWND, dpi: u32) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        let card2_top = px(304);
        let box_top = card2_top + px(74);
        let box_bot = ch - px(106);
        let box_h = (box_bot - box_top).max(px(48));
        self.apps_box
            .set_bounds(px(56), box_top, (cw - px(112)).max(120), box_h);
    }

    fn validate_duplicates(&mut self) -> bool {
        if has_duplicate_hotkeys_5(&self.hotkeys) {
            self.error = "5 组全局快捷键不能重复，请为冲突项录制其他按键。".into();
            false
        } else {
            self.error.clear();
            true
        }
    }

    fn submit(&mut self) -> bool {
        if !self.validate_duplicates() {
            return false;
        }
        let mut set = BTreeSet::new();
        for line in self.apps_box.get_text().lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if !is_valid_exe_name(t) {
                self.error = "应用规则中请填写 .exe 文件名，例如 msedge.exe。".into();
                return false;
            }
            set.insert(t.to_lowercase());
        }
        let spotlight = self.hotkeys[4].clone();
        let settings = InteractionSettings {
            selection: self.hotkeys[0].clone(),
            screenshot: self.hotkeys[1].clone(),
            replace_selection: self.hotkeys[2].clone(),
            ocr_only: self.hotkeys[3].clone(),
            spotlight_hotkey: spotlight.clone(),
            shortcut_only: set,
        };
        *self.out.borrow_mut() = Some((settings, spotlight));
        true
    }
}

impl FluentDialogModel for InteractionModel {
    fn paint(
        &mut self,
        c: &mut Canvas<'_>,
        w: f32,
        h: f32,
        sc: f32,
        dpi: u32,
        pal: Palette,
        hover: Option<u32>,
        pressed: Option<u32>,
        hits: &mut Vec<HitBox<u32>>,
    ) {
        let pad_x = 24.0 * sc;

        // Card 1: Interactive Shortcut Recorder (5 global hotkeys)
        let c1 = D2D_RECT_F {
            left: pad_x,
            top: 18.0 * sc,
            right: w - pad_x,
            bottom: 290.0 * sc,
        };
        c.draw_card(c1, 12.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            "全局快捷键（支持 F1–F11 单键或组合键）",
            D2D_RECT_F {
                left: c1.left + 18.0 * sc,
                top: c1.top + 14.0 * sc,
                right: c1.right - 108.0 * sc,
                bottom: c1.top + 36.0 * sc,
            },
            13.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        let reset_r = D2D_RECT_F {
            left: c1.right - 18.0 * sc - 84.0 * sc,
            top: c1.top + 12.0 * sc,
            right: c1.right - 18.0 * sc,
            bottom: c1.top + 38.0 * sc,
        };
        c.draw_pill_button(
            reset_r,
            "恢复默认",
            None,
            BtnStyle::Borderless,
            hover == Some(4),
            pressed == Some(4),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: 4,
            rect: reset_r,
            enabled: true,
        });

        for i in 0..5 {
            let y = c1.top + 50.0 * sc + (i as f32) * 42.0 * sc;
            c.draw_text(
                HOTKEY_LABELS[i],
                D2D_RECT_F {
                    left: c1.left + 18.0 * sc,
                    top: y,
                    right: c1.left + 162.0 * sc,
                    bottom: y + 34.0 * sc,
                },
                12.5 * sc,
                0,
                0,
                pal.muted,
                false,
            );
            let pill = D2D_RECT_F {
                left: c1.left + 166.0 * sc,
                top: y,
                right: c1.right - 18.0 * sc,
                bottom: y + 34.0 * sc,
            };
            let id = 10 + i as u32;
            let is_rec = self.recording == Some(i);
            let is_dup = (0..5).any(|j| j != i && hotkeys_equal(&self.hotkeys[j], &self.hotkeys[i]));
            let bg = if is_rec {
                pal.accent_soft
            } else if hover == Some(id) {
                pal.hover
            } else {
                pal.subtle
            };
            let border = if is_rec {
                pal.accent
            } else if is_dup {
                pal.error
            } else {
                pal.border
            };
            c.fill_round_rect(pill, 8.0 * sc, bg, 1.0);
            c.stroke_round_rect(pill, 8.0 * sc, border, 1.0, if is_rec { 1.6 } else { 1.0 });
            c.draw_icon(
                IconKind::Keyboard,
                D2D_RECT_F {
                    left: pill.left + 12.0 * sc,
                    top: pill.top + 10.0 * sc,
                    right: pill.left + 26.0 * sc,
                    bottom: pill.bottom - 10.0 * sc,
                },
                if is_rec { pal.accent } else { pal.muted },
            );
            let text = if is_rec {
                HOTKEY_RECORDER_HINT.to_string()
            } else {
                self.hotkeys[i].label()
            };
            c.draw_text(
                &text,
                D2D_RECT_F {
                    left: pill.left + 32.0 * sc,
                    top: pill.top,
                    right: if is_rec {
                        pill.right - 10.0 * sc
                    } else {
                        pill.right - 78.0 * sc
                    },
                    bottom: pill.bottom,
                },
                if is_rec { 10.8 * sc } else { 12.0 * sc },
                if is_rec { 1 } else { 2 },
                0,
                if is_rec {
                    pal.accent_text
                } else if is_dup {
                    pal.error
                } else {
                    pal.ink
                },
                false,
            );
            if !is_rec {
                c.draw_text(
                    "点击修改",
                    D2D_RECT_F {
                        left: pill.right - 74.0 * sc,
                        top: pill.top,
                        right: pill.right - 12.0 * sc,
                        bottom: pill.bottom,
                    },
                    10.5 * sc,
                    0,
                    2,
                    pal.muted,
                    false,
                );
            }
            hits.push(HitBox {
                id,
                rect: pill,
                enabled: true,
            });
        }

        // Card 2: Shortcut-only apps
        let c2 = D2D_RECT_F {
            left: pad_x,
            top: 304.0 * sc,
            right: w - pad_x,
            bottom: h - 80.0 * sc,
        };
        c.draw_card(c2, 12.0 * sc, pal.card, pal.border, pal.dark);
        c.draw_text(
            "仅使用快捷键的应用",
            D2D_RECT_F {
                left: c2.left + 18.0 * sc,
                top: c2.top + 14.0 * sc,
                right: c2.right - 126.0 * sc,
                bottom: c2.top + 34.0 * sc,
            },
            13.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            "每行填写一个 .exe 文件名（在这些应用中不弹悬停图标）",
            D2D_RECT_F {
                left: c2.left + 18.0 * sc,
                top: c2.top + 36.0 * sc,
                right: c2.right - 126.0 * sc,
                bottom: c2.top + 54.0 * sc,
            },
            11.2 * sc,
            0,
            0,
            pal.muted,
            false,
        );
        let browse_r = D2D_RECT_F {
            left: c2.right - 18.0 * sc - 98.0 * sc,
            top: c2.top + 16.0 * sc,
            right: c2.right - 18.0 * sc,
            bottom: c2.top + 46.0 * sc,
        };
        c.draw_pill_button(
            browse_r,
            "浏览应用…",
            None,
            BtnStyle::Secondary,
            hover == Some(3),
            pressed == Some(3),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: 3,
            rect: browse_r,
            enabled: true,
        });

        let inner_box = D2D_RECT_F {
            left: c2.left + 18.0 * sc,
            top: c2.top + 64.0 * sc,
            right: c2.right - 18.0 * sc,
            bottom: c2.bottom - 16.0 * sc,
        };
        draw_input_shell(c, inner_box, sc, &pal);
        if let Some(ss) = self.apps_box.scroll_state() {
            let tr = D2D_RECT_F {
                left: inner_box.right - 11.0 * sc,
                top: inner_box.top + 8.0 * sc,
                right: inner_box.right - 3.0 * sc,
                bottom: inner_box.bottom - 8.0 * sc,
            };
            self.apps_track = Some(tr);
            c.draw_fluent_scrollbar(tr, ss.ratio_top, ss.ratio_size, false, false, sc, &pal);
        } else {
            self.apps_track = None;
        }

        if !self.error.is_empty() {
            c.draw_text(
                &self.error,
                D2D_RECT_F {
                    left: pad_x,
                    top: c2.bottom + 6.0 * sc,
                    right: w - pad_x,
                    bottom: c2.bottom + 24.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.error,
                false,
            );
        }

        let by = h - 50.0 * sc;
        let bh = 34.0 * sc;
        let save_r = D2D_RECT_F {
            left: w - pad_x - 100.0 * sc,
            top: by,
            right: w - pad_x,
            bottom: by + bh,
        };
        let cancel_r = D2D_RECT_F {
            left: save_r.left - 10.0 * sc - 78.0 * sc,
            top: by,
            right: save_r.left - 10.0 * sc,
            bottom: by + bh,
        };
        c.draw_pill_button(
            cancel_r,
            "取消",
            None,
            BtnStyle::Secondary,
            hover == Some(2),
            pressed == Some(2),
            false,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            save_r,
            "保存规则",
            None,
            BtnStyle::Primary,
            hover == Some(1),
            pressed == Some(1),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: 2,
            rect: cancel_r,
            enabled: true,
        });
        hits.push(HitBox {
            id: 1,
            rect: save_r,
            enabled: true,
        });
    }

    fn on_click(&mut self, hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            10..=14 => {
                let idx = (id - 10) as usize;
                self.recording = if self.recording == Some(idx) {
                    None
                } else {
                    unsafe {
                        let _ = SetFocus(hwnd);
                    }
                    Some(idx)
                };
                false
            }
            4 => {
                self.hotkeys = default_five_hotkeys();
                self.recording = None;
                self.error.clear();
                false
            }
            3 => {
                self.recording = None;
                let picked = pick_exe_files(hwnd);
                if !picked.is_empty() {
                    let merged = merge_exe_lines(&self.apps_box.get_text(), &picked);
                    self.apps_box.set_plain(&merged);
                }
                false
            }
            1 => self.submit(),
            2 => true,
            _ => false,
        }
    }

    fn on_key_down(&mut self, _hwnd: HWND, vk: u32) -> (bool, bool) {
        let Some(idx) = self.recording else {
            return (false, false);
        };
        if vk == VK_ESCAPE.0 as u32 {
            self.recording = None;
            let _ = self.validate_duplicates();
            return (true, false);
        }
        // Ignore pure modifier presses while recording
        if matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5) {
            return (true, false);
        }
        let down = |k: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| unsafe {
            (GetKeyState(k.0 as i32) as u16) & 0x8000 != 0
        };
        let ctrl = down(VK_CONTROL);
        let alt = down(VK_MENU);
        let shift = down(VK_SHIFT);
        let win = down(VK_LWIN) || down(VK_RWIN);
        match record_live_hotkey(vk, ctrl, alt, shift, win) {
            Ok(hk) => {
                self.hotkeys[idx] = hk;
                self.recording = None;
                let _ = self.validate_duplicates();
            }
            Err(msg) => {
                self.error = msg;
            }
        }
        (true, false)
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        if let Some(tr) = self.apps_track {
            if rect_contains(tr, x, y) {
                let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                self.apps_box.scroll_to_fraction(frac);
                return true;
            }
        }
        false
    }

    fn on_drag(&mut self, _x: f32, y: f32) -> bool {
        if let Some(tr) = self.apps_track {
            let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
            self.apps_box.scroll_to_fraction(frac);
            return true;
        }
        false
    }

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        if self.recording.is_some() {
            return false;
        }
        self.submit()
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, _font: HFONT) {
        self.layout_children(hwnd, dpi);
    }
}

fn merge_exe_lines(existing: &str, picked: &[String]) -> String {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(trimmed.to_string());
        }
    }
    for name in picked {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        if seen.insert(key.clone()) {
            out.push(key);
        }
    }
    out.join("\n")
}

/// Open the interactive shortcut & app-rules dialog editing all 5 global hotkeys
/// (including the 5th「聚光灯快译」Spotlight shortcut) with live conflict detection
/// and restore-default support.
pub fn open_interaction_dialog_with_spotlight(
    owner: HWND,
    current: &InteractionSettings,
    current_spotlight: &Hotkey,
    palette: Palette,
) -> Option<(InteractionSettings, Hotkey)> {
    let result = Rc::new(RefCell::new(None));
    let out = Rc::clone(&result);
    let init_hotkeys = [
        current.selection.clone(),
        current.screenshot.clone(),
        current.replace_selection.clone(),
        current.ocr_only.clone(),
        current_spotlight.clone(),
    ];
    let apps_init = current
        .shortcut_only
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");

    run_fluent_dialog(owner, "快捷键与应用规则", 610, 608, palette, move |hwnd, dpi, _font| {
        let mut apps_box = RichEditBox::create_with_scrollbar(
            hwnd,
            23,
            false,
            palette.card,
            palette.ink,
            "",
            10,
            3,
            false,
        )
        .unwrap();
        apps_box.set_plain(&apps_init);

        let model = InteractionModel {
            hotkeys: init_hotkeys,
            recording: None,
            apps_box,
            apps_track: None,
            error: String::new(),
            out,
        };
        model.layout_children(hwnd, dpi);
        Box::new(model)
    });
    let val = result.borrow().clone();
    val
}

/// Backwards-compatible 4-hotkey wrapper used by legacy callers.
pub fn open_interaction_dialog(
    owner: HWND,
    current: &InteractionSettings,
    palette: Palette,
) -> Option<InteractionSettings> {
    open_interaction_dialog_with_spotlight(owner, current, &current.spotlight_hotkey, palette)
        .map(|(settings, _)| settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_exe_lines_deduplicates_case_insensitively_and_preserves_order() {
        let merged = merge_exe_lines(
            "MsEdge.exe\n\nnotepad.exe\nMSEDGE.EXE\n",
            &[
                "msedge.exe".into(),
                "code.exe".into(),
                "CODE.EXE".into(),
                "  wt.exe  ".into(),
            ],
        );
        assert_eq!(merged, "MsEdge.exe\nnotepad.exe\ncode.exe\nwt.exe");
    }

    #[test]
    fn five_hotkey_defaults_and_duplicate_detection_cover_spotlight_slot() {
        assert_eq!(HOTKEY_LABELS[4], "聚光灯快译");
        let defaults = default_five_hotkeys();
        assert_eq!(defaults[4].label(), "Ctrl + Alt + Space");
        assert!(!has_duplicate_hotkeys_5(&defaults));

        // Colliding Spotlight with Selection is detected immediately
        let mut dup = defaults.clone();
        dup[4] = dup[0].clone();
        assert!(has_duplicate_hotkeys_5(&dup));

        // Case-insensitive Space collision detection
        let mut space_dup = defaults;
        space_dup[0] = Hotkey {
            modifiers: vec!["Alt".into(), "Ctrl".into()],
            key: "SPACE".into(),
        };
        assert!(has_duplicate_hotkeys_5(&space_dup));
    }

    #[test]
    fn bare_f_keys_participate_in_duplicate_detection_cleanly() {
        let mut slots = default_five_hotkeys();
        let f4 = record_live_hotkey(0x73, false, false, false, false).unwrap();
        let ctrl_f4 = record_live_hotkey(0x73, true, false, false, false).unwrap();
        assert_eq!(f4.label(), "F4");
        assert_eq!(ctrl_f4.label(), "Ctrl + F4");

        // Bare F4 and Ctrl+F4 are distinct bindings
        slots[1] = f4.clone();
        slots[3] = ctrl_f4;
        assert!(!has_duplicate_hotkeys_5(&slots));

        // Duplicate bare F4 across two slots is flagged immediately
        slots[3] = f4;
        assert!(has_duplicate_hotkeys_5(&slots));
    }
}
