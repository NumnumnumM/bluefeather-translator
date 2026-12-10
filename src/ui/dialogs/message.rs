//! Fluent Direct2D message & confirmation dialogs (`show_info`, `show_error`, `confirm_yes_no`)
//! replacing classic Win32 `MessageBoxW` so alerts stay seamlessly themed in Dark & Light mode.

use super::host::{run_fluent_dialog, FluentDialogModel};
use crate::platform::theme::is_effective_dark_mode;
use crate::ui::d2d::{BtnStyle, Canvas, HitBox, IconKind};
use crate::ui::palette::{DARK_PALETTE, LIGHT_PALETTE, Palette};
use std::cell::RefCell;
use std::sync::Arc;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MsgKind {
    Info,
    Error,
    Confirm,
}

struct MessageDialogModel {
    kind: MsgKind,
    title: String,
    body: String,
    confirmed: Arc<RefCell<bool>>,
}

impl FluentDialogModel for MessageDialogModel {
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
        let footer_h = 56.0 * sc;
        let fy = h - footer_h;

        // Clean Fluent ContentDialog body (no clunky box-in-a-box)
        let badge = D2D_RECT_F {
            left: 22.0 * sc,
            top: 22.0 * sc,
            right: 54.0 * sc,
            bottom: 54.0 * sc,
        };
        let (badge_bg, badge_fg, icon) = match self.kind {
            MsgKind::Info => (pal.accent_soft, pal.accent, IconKind::Info),
            MsgKind::Error => (
                if pal.dark { 0x3B1D24 } else { 0xFEE2E2 },
                pal.error,
                IconKind::Close,
            ),
            MsgKind::Confirm => (pal.accent_soft, pal.accent, IconKind::Info),
        };
        c.fill_round_rect(badge, 10.0 * sc, badge_bg, 1.0);
        c.draw_icon(
            icon,
            D2D_RECT_F {
                left: badge.left + 7.0 * sc,
                top: badge.top + 7.0 * sc,
                right: badge.right - 7.0 * sc,
                bottom: badge.bottom - 7.0 * sc,
            },
            badge_fg,
        );

        c.draw_text(
            &self.title,
            D2D_RECT_F {
                left: badge.right + 14.0 * sc,
                top: 20.0 * sc,
                right: w - 22.0 * sc,
                bottom: 44.0 * sc,
            },
            14.5 * sc,
            2,
            0,
            pal.ink,
            false,
        );
        c.draw_text(
            &self.body,
            D2D_RECT_F {
                left: badge.right + 14.0 * sc,
                top: 48.0 * sc,
                right: w - 22.0 * sc,
                bottom: fy - 14.0 * sc,
            },
            12.0 * sc,
            0,
            0,
            pal.muted,
            true,
        );

        // Elevated Win11 ContentDialog footer strip
        c.fill_rect(
            D2D_RECT_F {
                left: 0.0,
                top: fy,
                right: w,
                bottom: h,
            },
            pal.header,
            1.0,
        );
        c.draw_line(0.0, fy, w, fy, pal.border, 0.75, 1.0);

        let bh = 32.0 * sc;
        let by = fy + (footer_h - bh) * 0.5;
        match self.kind {
            MsgKind::Info | MsgKind::Error => {
                let ok_r = D2D_RECT_F {
                    left: w - 20.0 * sc - 86.0 * sc,
                    top: by,
                    right: w - 20.0 * sc,
                    bottom: by + bh,
                };
                c.draw_pill_button(
                    ok_r,
                    "确定",
                    None,
                    BtnStyle::Primary,
                    hover == Some(1),
                    pressed == Some(1),
                    false,
                    dpi,
                    &pal,
                );
                hits.push(HitBox {
                    id: 1,
                    rect: ok_r,
                    enabled: true,
                });
            }
            MsgKind::Confirm => {
                let ok_r = D2D_RECT_F {
                    left: w - 18.0 * sc - 88.0 * sc,
                    top: by,
                    right: w - 18.0 * sc,
                    bottom: by + bh,
                };
                let cancel_r = D2D_RECT_F {
                    left: ok_r.left - 8.0 * sc - 82.0 * sc,
                    top: by,
                    right: ok_r.left - 8.0 * sc,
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
                    ok_r,
                    "确定",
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
                    rect: ok_r,
                    enabled: true,
                });
            }
        }
    }

    fn on_click(&mut self, _hwnd: HWND, id: u32, _anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            1 => {
                *self.confirmed.borrow_mut() = true;
                true
            }
            2 => {
                *self.confirmed.borrow_mut() = false;
                true
            }
            _ => false,
        }
    }

    fn on_enter_key(&mut self, _hwnd: HWND) -> bool {
        *self.confirmed.borrow_mut() = true;
        true
    }
}

fn open_fluent_message(owner: HWND, kind: MsgKind, title: &str, msg: &str) -> bool {
    let palette = if is_effective_dark_mode() {
        DARK_PALETTE
    } else {
        LIGHT_PALETTE
    };
    let line_est = msg
        .lines()
        .map(|l| (l.chars().count() / 24) + 1)
        .sum::<usize>()
        .clamp(1, 10) as i32;
    let logical_h = (138 + line_est * 20).clamp(172, 340);
    let confirmed = Arc::new(RefCell::new(false));
    let out = Arc::clone(&confirmed);
    let t = title.to_string();
    let b = msg.to_string();
    run_fluent_dialog(owner, title, 430, logical_h, palette, move |_hwnd, _dpi, _font| {
        Box::new(MessageDialogModel {
            kind,
            title: t,
            body: b,
            confirmed: out,
        })
    });
    let res = *confirmed.borrow();
    res
}

pub fn show_info(owner: HWND, title: &str, msg: &str) {
    let _ = open_fluent_message(owner, MsgKind::Info, title, msg);
}

pub fn show_error(owner: HWND, title: &str, msg: &str) {
    let _ = open_fluent_message(owner, MsgKind::Error, title, msg);
}

pub fn confirm_yes_no(owner: HWND, title: &str, msg: &str) -> bool {
    open_fluent_message(owner, MsgKind::Confirm, title, msg)
}
