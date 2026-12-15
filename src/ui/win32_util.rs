//! Shared Win32 UI primitives: critically damped springs, `WM_MOUSELEAVE` tracking,
//! native popup menu builders, RAII thread-local placement guards, and scrollbar drag helpers.

use crate::ui::richedit::RichEditBox;
use std::cell::Cell;
use std::thread::LocalKey;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, PostMessageW, SetForegroundWindow,
    TrackPopupMenuEx, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, TPM_LEFTALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_TOPALIGN, WM_NULL,
};

/// Default angular frequency (rad/s) for critically damped window & capsule springs.
/// Settles ~98% in ~240ms with smooth acceleration and mathematically zero overshoot.
pub const DEFAULT_SPRING_OMEGA: f32 = 22.0;

// ---------------------------------------------------------------------------
// Critically Damped Spring Physics (`x'' + 2ω x' + ω²(x - target) = 0`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct SpringAxis {
    pub pos: f32,
    pub vel: f32,
}

impl SpringAxis {
    pub const fn new(pos: f32) -> Self {
        Self { pos, vel: 0.0 }
    }

    /// Exact analytical step of a critically damped spring with forward velocity clamping
    /// so arbitrary mid-flight retargeting never overshoots. Returns `true` while moving.
    pub fn step(&mut self, target: f32, dt: f32, omega: f32) -> bool {
        let d0 = self.pos - target;
        if d0.abs() < 0.35 && self.vel.abs() < 2.5 {
            self.pos = target;
            self.vel = 0.0;
            return false;
        }
        let max_v = omega * d0.abs();
        let v0 = if d0 < 0.0 {
            self.vel.clamp(0.0, max_v)
        } else {
            self.vel.clamp(-max_v, 0.0)
        };
        let exp = (-omega * dt).exp();
        let c = v0 + omega * d0;
        let d1 = (d0 + c * dt) * exp;
        let v1 = (v0 - omega * c * dt) * exp;
        if d1.abs() < 0.35 && v1.abs() < 2.5 {
            self.pos = target;
            self.vel = 0.0;
            return false;
        }
        self.pos = target + d1;
        self.vel = v1;
        true
    }
}

/// Critically damped 4-axis spring animating `(left, top, width, height)` in float space
/// without integer stair-stepping or ±1px height jitter.
#[derive(Debug, Clone, Copy)]
pub struct SpringRect {
    pub left: SpringAxis,
    pub top: SpringAxis,
    pub width: SpringAxis,
    pub height: SpringAxis,
}

impl SpringRect {
    pub fn from_rect(r: RECT) -> Self {
        Self {
            left: SpringAxis::new(r.left as f32),
            top: SpringAxis::new(r.top as f32),
            width: SpringAxis::new((r.right - r.left).max(1) as f32),
            height: SpringAxis::new((r.bottom - r.top).max(1) as f32),
        }
    }

    pub fn current_rect(&self) -> RECT {
        let l = self.left.pos.round() as i32;
        let t = self.top.pos.round() as i32;
        let w = self.width.pos.round().max(1.0) as i32;
        let h = self.height.pos.round().max(1.0) as i32;
        RECT {
            left: l,
            top: t,
            right: l + w,
            bottom: t + h,
        }
    }

    pub fn step_toward(&mut self, target: RECT, dt: f32, omega: f32) -> (RECT, bool) {
        let tw = (target.right - target.left).max(1) as f32;
        let th = (target.bottom - target.top).max(1) as f32;
        let ml = self.left.step(target.left as f32, dt, omega);
        let mt = self.top.step(target.top as f32, dt, omega);
        let mw = self.width.step(tw, dt, omega);
        let mh = self.height.step(th, dt, omega);
        let moving = ml || mt || mw || mh;
        let r = if moving { self.current_rect() } else { target };
        (r, moving)
    }
}

// ---------------------------------------------------------------------------
// Mouse Leave Tracking
// ---------------------------------------------------------------------------

/// Request a `WM_MOUSELEAVE` notification when the cursor exits `hwnd`'s client area.
#[inline]
pub fn track_mouse_leave(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

/// Request a `WM_NCMOUSELEAVE` notification when the cursor exits `hwnd`'s non-client area.
#[inline]
pub fn track_mouse_leave_nonclient(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE | TME_NONCLIENT,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

// ---------------------------------------------------------------------------
// Unified Native Win32 Popup Menus (`TrackPopupMenuEx`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupMenuItem<'a> {
    Item {
        id: usize,
        label: &'a str,
        checked: bool,
    },
    Separator,
}

/// Show a modal Win32 popup menu at physical screen coordinates `screen_pt` and return
/// the selected item's command `id` (`> 0`), or `None` if dismissed.
pub fn show_popup_menu_entries(
    hwnd: HWND,
    screen_pt: POINT,
    entries: &[PopupMenuItem<'_>],
    post_null_after: bool,
) -> Option<usize> {
    if entries.is_empty() {
        return None;
    }
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let mut has_item = false;
        for entry in entries {
            match *entry {
                PopupMenuItem::Item { id, label, checked } => {
                    has_item = true;
                    let wlabel = HSTRING::from(label);
                    let flags = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
                    let _ = AppendMenuW(menu, flags, id, &wlabel);
                }
                PopupMenuItem::Separator => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
            }
        }
        if !has_item {
            let _ = DestroyMenu(menu);
            return None;
        }
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            screen_pt.x,
            screen_pt.y,
            hwnd,
            None,
        );
        if post_null_after {
            let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        }
        let _ = DestroyMenu(menu);
        if cmd.0 > 0 {
            Some(cmd.0 as usize)
        } else {
            None
        }
    }
}

/// Show a popup menu anchored just below `anchor` (in `hwnd`'s client coordinates),
/// returning the selected item's command `id`.
pub fn show_popup_menu_anchored(
    hwnd: HWND,
    anchor: D2D_RECT_F,
    y_offset: i32,
    entries: &[PopupMenuItem<'_>],
) -> Option<usize> {
    let mut pt = POINT {
        x: anchor.left.round() as i32,
        y: anchor.bottom.round() as i32 + y_offset,
    };
    unsafe {
        let _ = ClientToScreen(hwnd, &mut pt);
    }
    show_popup_menu_entries(hwnd, pt, entries, false)
}

/// Show a popup menu at the current mouse cursor position, returning the selected item's `id`.
pub fn show_popup_menu_at_cursor(
    hwnd: HWND,
    entries: &[PopupMenuItem<'_>],
    post_null_after: bool,
) -> Option<usize> {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    show_popup_menu_entries(hwnd, pt, entries, post_null_after)
}

/// Show a dropdown menu from `(label, checked)` pairs (where `"---"` inserts a separator)
/// anchored below `anchor` in client coordinates, returning the 0-based item index.
pub fn show_popup_menu(
    hwnd: HWND,
    anchor: D2D_RECT_F,
    items: &[(String, bool)],
) -> Option<usize> {
    let mut entries = Vec::with_capacity(items.len());
    for (i, (label, checked)) in items.iter().enumerate() {
        if label == "---" {
            entries.push(PopupMenuItem::Separator);
        } else {
            entries.push(PopupMenuItem::Item {
                id: i + 1,
                label: label.as_str(),
                checked: *checked,
            });
        }
    }
    show_popup_menu_anchored(hwnd, anchor, 2, &entries).map(|id| id - 1)
}

// ---------------------------------------------------------------------------
// RAII Thread-Local Guards (`CellGuard` & `PlacingGuard`)
// ---------------------------------------------------------------------------

/// RAII guard that replaces a thread-local `Cell<T>` value for the current scope
/// and restores its prior value unconditionally on drop (including early returns / unwinds).
pub struct CellGuard<T: Copy + 'static> {
    key: &'static LocalKey<Cell<T>>,
    prev: T,
}

impl<T: Copy + 'static> CellGuard<T> {
    pub fn enter(key: &'static LocalKey<Cell<T>>, value: T) -> Self {
        let prev = key.with(|c| c.replace(value));
        Self { key, prev }
    }
}

impl<T: Copy + 'static> Drop for CellGuard<T> {
    fn drop(&mut self) {
        self.key.with(|c| c.set(self.prev));
    }
}

thread_local! {
    static PLACING_WINDOW_HWND: Cell<isize> = const { Cell::new(0) };
}

/// RAII re-entrancy guard marking `hwnd` as currently undergoing programmatic window placement
/// (`SetWindowPos` / `MoveWindow`) so `WM_MOVE` / `WM_SIZE` handlers can distinguish
/// programmatic layouts from user drags.
pub struct PlacingGuard {
    _guard: CellGuard<isize>,
}

impl PlacingGuard {
    pub fn enter(hwnd: HWND) -> Self {
        Self {
            _guard: CellGuard::enter(&PLACING_WINDOW_HWND, hwnd.0 as isize),
        }
    }
}

/// Return `true` if `hwnd` is currently inside an active [`PlacingGuard`] scope on this thread.
#[inline]
pub fn is_placing_window(hwnd: HWND) -> bool {
    let key = hwnd.0 as isize;
    key != 0 && PLACING_WINDOW_HWND.with(|c| c.get() == key)
}

// ---------------------------------------------------------------------------
// Shared Dialog Scrollbar Drag Helpers
// ---------------------------------------------------------------------------

/// Convert a vertical cursor coordinate `y` within `track` to a normalized `0.0..=1.0` fraction.
#[inline]
pub fn scrollbar_track_fraction(track: D2D_RECT_F, y: f32) -> f32 {
    ((y - track.top) / (track.bottom - track.top).max(1.0)).clamp(0.0, 1.0)
}

/// Apply a direct scrollbar track drag to a pixel scroll offset (`0.0..=max_scroll`).
pub fn drag_scroll_px(
    track: Option<D2D_RECT_F>,
    y: f32,
    max_scroll: f32,
    scroll_px: &mut f32,
) -> bool {
    let Some(tr) = track else {
        return false;
    };
    *scroll_px = (scrollbar_track_fraction(tr, y) * max_scroll.max(0.0)).clamp(0.0, max_scroll.max(0.0));
    true
}

/// Apply a grab-offset scrollbar thumb drag (preserving cursor grab offset inside the thumb)
/// to a pixel scroll offset (`0.0..=max_scroll`).
pub fn drag_scroll_px_with_offset(
    track: Option<D2D_RECT_F>,
    y: f32,
    grab_offset: f32,
    travel: f32,
    max_scroll: f32,
    scroll_px: &mut f32,
) -> bool {
    let Some(tr) = track else {
        return false;
    };
    if max_scroll <= 0.0 || travel <= 0.0 {
        return false;
    }
    let next_top = (y - grab_offset - tr.top).clamp(0.0, travel);
    *scroll_px = ((next_top / travel) * max_scroll).clamp(0.0, max_scroll);
    true
}

/// Apply a scrollbar track drag directly to a [`RichEditBox`].
pub fn drag_richedit_scroll(track: Option<D2D_RECT_F>, y: f32, editor: &RichEditBox) -> bool {
    let Some(tr) = track else {
        return false;
    };
    editor.scroll_to_fraction(scrollbar_track_fraction(tr, y));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_rect_converges_without_overshoot() {
        let start = RECT {
            left: 100,
            top: 200,
            right: 400,
            bottom: 340,
        };
        let target = RECT {
            left: 100,
            top: 150,
            right: 520,
            bottom: 490,
        };
        let mut spring = SpringRect::from_rect(start);
        let mut settled = false;
        for _ in 0..80 {
            let (cur, moving) = spring.step_toward(target, 0.016, DEFAULT_SPRING_OMEGA);
            assert!(cur.bottom <= target.bottom, "vertical spring overshot: {:?}", cur);
            assert!(cur.right <= target.right, "horizontal spring overshot: {:?}", cur);
            assert!(cur.top >= target.top, "top spring overshot: {:?}", cur);
            if !moving {
                assert_eq!(cur, target);
                settled = true;
                break;
            }
        }
        assert!(settled, "spring failed to converge cleanly");
    }

    #[test]
    fn placing_guard_nests_and_restores_cleanly() {
        let h1 = HWND(0x1001 as _);
        let h2 = HWND(0x2002 as _);
        assert!(!is_placing_window(h1));
        assert!(!is_placing_window(h2));
        {
            let _g1 = PlacingGuard::enter(h1);
            assert!(is_placing_window(h1));
            assert!(!is_placing_window(h2));
            {
                let _g2 = PlacingGuard::enter(h2);
                assert!(!is_placing_window(h1));
                assert!(is_placing_window(h2));
            }
            assert!(is_placing_window(h1));
            assert!(!is_placing_window(h2));
        }
        assert!(!is_placing_window(h1));
        assert!(!is_placing_window(h2));
    }

    #[test]
    fn scrollbar_drag_helpers_clamp_and_scale() {
        let tr = D2D_RECT_F {
            left: 100.0,
            top: 50.0,
            right: 112.0,
            bottom: 250.0,
        };
        assert!((scrollbar_track_fraction(tr, 50.0) - 0.0).abs() < 1e-5);
        assert!((scrollbar_track_fraction(tr, 150.0) - 0.5).abs() < 1e-5);
        assert!((scrollbar_track_fraction(tr, 999.0) - 1.0).abs() < 1e-5);
        assert!((scrollbar_track_fraction(tr, -20.0) - 0.0).abs() < 1e-5);

        let mut scroll = 0.0;
        assert!(!drag_scroll_px(None, 150.0, 400.0, &mut scroll));
        assert!(drag_scroll_px(Some(tr), 150.0, 400.0, &mut scroll));
        assert!((scroll - 200.0).abs() < 1e-4);

        let mut offset_scroll = 0.0;
        assert!(drag_scroll_px_with_offset(
            Some(tr),
            110.0,
            10.0,
            100.0,
            500.0,
            &mut offset_scroll,
        ));
        assert!((offset_scroll - 250.0).abs() < 1e-4);
    }
}
