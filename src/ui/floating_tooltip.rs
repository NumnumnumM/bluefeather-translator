//! Reusable Direct2D rounded floating tooltip primitive (`FloatingTooltip`).
//!
//! Provides a click-through topmost popup tooltip window with:
//! - Software Direct2D rounded-card rendering and `ps.rcPaint` dirty-rect clipping
//! - Automatic Light/Dark theme synchronization via `is_effective_dark_mode()`
//!   (or explicit `Palette` overrides)
//! - Screen work-area boundary clamping (auto-flipping above near bottom edge,
//!   horizontal edge clamping, and optional side placement for vertical toolbars)
//! - Re-entrancy-safe `WndProc` using strictly `try_borrow()` / `try_borrow_mut()`

use crate::platform::theme::{
    decorate_window, is_effective_dark_mode, monitor_at, set_window_border_color,
};
use crate::ui::d2d::{compute_tooltip_rect, Canvas, D2dSurface};
use crate::ui::palette::Palette;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, EndPaint, GetClipBox, InvalidateRect, UpdateWindow, HDC,
    PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, IsWindow, LoadCursorW,
    RegisterClassExW, SetWindowPos, ShowWindow, HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WM_DESTROY, WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT,
    WM_PRINTCLIENT, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

/// Preferred placement strategy relative to an anchor rectangle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TooltipPlacement {
    /// Center below anchor; flip above if bottom work-area margin would be exceeded.
    AutoVertical,
    /// Place vertically centered to the left of the anchor (useful for right-docked bars).
    PreferLeft { side_gap_px: f32 },
    /// Place vertically centered to the right of the anchor (useful for left-docked bars).
    PreferRight { side_gap_px: f32 },
}

/// Compute the clamped screen-space `RECT` for a floating tooltip anchored to `anchor_screen`
/// inside monitor `work_rect` at `dpi`.
pub fn compute_floating_tooltip_rect(
    anchor_screen: D2D_RECT_F,
    work_rect: RECT,
    text: &str,
    dpi: u32,
    placement: TooltipPlacement,
) -> RECT {
    let sc = (dpi as f32 / 96.0).max(0.5);
    let work_bounds = D2D_RECT_F {
        left: work_rect.left as f32,
        top: work_rect.top as f32,
        right: work_rect.right as f32,
        bottom: work_rect.bottom as f32,
    };
    let mut r = compute_tooltip_rect(anchor_screen, work_bounds, text, sc);
    let pw = (r.right - r.left).max(24.0 * sc);
    let ph = (r.bottom - r.top).max(18.0 * sc);

    match placement {
        TooltipPlacement::AutoVertical => {}
        TooltipPlacement::PreferLeft { side_gap_px } => {
            let margin = 6.0 * sc;
            let gap = side_gap_px.max(0.0) * sc;
            let min_x = work_bounds.left + margin;
            let max_x = (work_bounds.right - margin - pw).max(min_x);
            let min_y = work_bounds.top + margin;
            let max_y = (work_bounds.bottom - margin - ph).max(min_y);
            let left = (anchor_screen.left - gap - pw).clamp(min_x, max_x);
            let top = ((anchor_screen.top + anchor_screen.bottom - ph) * 0.5).clamp(min_y, max_y);
            r = D2D_RECT_F {
                left,
                top,
                right: left + pw,
                bottom: top + ph,
            };
        }
        TooltipPlacement::PreferRight { side_gap_px } => {
            let margin = 6.0 * sc;
            let gap = side_gap_px.max(0.0) * sc;
            let min_x = work_bounds.left + margin;
            let max_x = (work_bounds.right - margin - pw).max(min_x);
            let min_y = work_bounds.top + margin;
            let max_y = (work_bounds.bottom - margin - ph).max(min_y);
            let left = (anchor_screen.right + gap).clamp(min_x, max_x);
            let top = ((anchor_screen.top + anchor_screen.bottom - ph) * 0.5).clamp(min_y, max_y);
            r = D2D_RECT_F {
                left,
                top,
                right: left + pw,
                bottom: top + ph,
            };
        }
    }

    let left = r.left.round() as i32;
    let top = r.top.round() as i32;
    let w = (r.right - r.left).round().max(24.0) as i32;
    let h = (r.bottom - r.top).round().max(18.0) as i32;
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

struct FloatingTooltipInner {
    hwnd: HWND,
    surface: D2dSurface,
    text: String,
    palette: Palette,
    dpi: u32,
    visible: bool,
    last_rect: RECT,
}

impl FloatingTooltipInner {
    fn paint(&mut self, hdc: HDC, dirty_rc: Option<RECT>) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left) as f32;
        let h = (rc.bottom - rc.top) as f32;
        if w <= 0.0 || h <= 0.0 || self.text.is_empty() {
            return;
        }
        let sc = (self.dpi as f32 / 96.0).max(0.5);
        let pal = self.palette;
        let text = self.text.as_str();
        self.surface
            .paint_hdc_clipped(hdc, dirty_rc, |c: &mut Canvas<'_>| {
                c.clear(pal.card);
                let inner = D2D_RECT_F {
                    left: 0.5,
                    top: 0.5,
                    right: (w - 0.5).max(1.0),
                    bottom: (h - 0.5).max(1.0),
                };
                c.stroke_round_rect(
                    inner,
                    5.5 * sc,
                    if pal.dark { 0xFFFFFF } else { 0x000000 },
                    if pal.dark { 0.14 } else { 0.10 },
                    1.0,
                );
                c.draw_text(
                    text,
                    D2D_RECT_F {
                        left: 0.0,
                        top: 0.0,
                        right: w,
                        bottom: h,
                    },
                    11.0 * sc,
                    0,
                    1,
                    pal.ink,
                    false,
                );
            });
    }
}

thread_local! {
    static FLOATING_TOOLTIPS: RefCell<HashMap<isize, FloatingTooltipInner>> =
        RefCell::new(HashMap::new());
}

static FLOATING_TOOLTIP_CLASS: OnceLock<()> = OnceLock::new();

unsafe extern "system" fn floating_tooltip_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        WM_PRINTCLIENT => {
            let hdc = HDC(wparam.0 as _);
            if !hdc.0.is_null() {
                let mut clip_rc = RECT::default();
                let dirty_opt = {
                    let clip_type = GetClipBox(hdc, &mut clip_rc);
                    if clip_type.0 > 1
                        && clip_rc.right > clip_rc.left
                        && clip_rc.bottom > clip_rc.top
                    {
                        Some(clip_rc)
                    } else {
                        None
                    }
                };
                FLOATING_TOOLTIPS.with(|c| {
                    if let Ok(mut map) = c.try_borrow_mut() {
                        if let Some(st) = map.get_mut(&(hwnd.0 as isize)) {
                            st.paint(hdc, dirty_opt);
                        }
                    }
                });
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let dirty_opt = if ps.rcPaint.right > ps.rcPaint.left
                && ps.rcPaint.bottom > ps.rcPaint.top
            {
                Some(ps.rcPaint)
            } else {
                None
            };
            FLOATING_TOOLTIPS.with(|c| {
                if let Ok(mut map) = c.try_borrow_mut() {
                    if let Some(st) = map.get_mut(&(hwnd.0 as isize)) {
                        st.paint(hdc, dirty_opt);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_DESTROY => {
            FLOATING_TOOLTIPS.with(|c| {
                if let Ok(mut map) = c.try_borrow_mut() {
                    if let Some(mut st) = map.remove(&(hwnd.0 as isize)) {
                        st.surface.discard();
                    }
                }
            });
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn ensure_floating_tooltip_class() {
    FLOATING_TOOLTIP_CLASS.get_or_init(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(floating_tooltip_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("BluefeatherFloatingTooltip"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    });
}

/// Reusable Direct2D rounded floating tooltip window handle.
///
/// Automatically cleans up its native Win32 HWND on drop.
pub struct FloatingTooltip {
    hwnd: HWND,
    palette: Palette,
    follow_effective_theme: bool,
    visible: bool,
}

impl Drop for FloatingTooltip {
    fn drop(&mut self) {
        self.destroy();
    }
}

impl FloatingTooltip {
    /// Create a hidden floating tooltip owned by `owner`.
    ///
    /// When `palette` is `None`, the tooltip automatically follows the application's
    /// effective Light/Dark theme (`Palette::for_dark(is_effective_dark_mode())`).
    pub fn create(owner: HWND, palette: Option<Palette>, dpi: u32) -> Result<Self, String> {
        ensure_floating_tooltip_class();
        let follow_effective_theme = palette.is_none();
        let pal = palette.unwrap_or_else(|| Palette::for_dark(is_effective_dark_mode()));
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
                w!("BluefeatherFloatingTooltip"),
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                owner,
                None,
                hinst,
                None,
            )
            .map_err(|_| "无法创建浮动提示窗口。".to_string())?
        };
        if hwnd.0.is_null() {
            return Err("浮动提示窗口句柄为空。".into());
        }
        decorate_window(hwnd, pal.dark, None, None, false, false);
        set_window_border_color(hwnd, None);
        FLOATING_TOOLTIPS.with(|c| {
            if let Ok(mut map) = c.try_borrow_mut() {
                map.insert(
                    hwnd.0 as isize,
                    FloatingTooltipInner {
                        hwnd,
                        surface: D2dSurface::new(hwnd),
                        text: String::new(),
                        palette: pal,
                        dpi: dpi.max(96),
                        visible: false,
                        last_rect: RECT::default(),
                    },
                );
            }
        });
        Ok(Self {
            hwnd,
            palette: pal,
            follow_effective_theme,
            visible: false,
        })
    }

    #[inline]
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    #[inline]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    #[inline]
    pub fn palette(&self) -> Palette {
        self.palette
    }

    /// Enable or disable automatic synchronization with `is_effective_dark_mode()`.
    pub fn set_follow_effective_theme(&mut self, follow: bool) {
        self.follow_effective_theme = follow;
        if follow {
            self.refresh_theme();
        }
    }

    /// Explicitly set the tooltip theme palette (disables automatic theme override until
    /// `set_follow_effective_theme(true)` is called).
    pub fn set_palette(&mut self, palette: Palette) {
        self.follow_effective_theme = false;
        self.apply_palette(palette);
    }

    /// Refresh the tooltip palette from `is_effective_dark_mode()` when auto-follow is enabled.
    pub fn refresh_theme(&mut self) {
        if self.follow_effective_theme {
            let next = Palette::for_dark(is_effective_dark_mode());
            self.apply_palette(next);
        }
    }

    fn apply_palette(&mut self, palette: Palette) {
        let dark_changed = self.palette.dark != palette.dark;
        let changed = dark_changed
            || self.palette.card != palette.card
            || self.palette.ink != palette.ink;
        self.palette = palette;
        if self.hwnd.0.is_null() || !unsafe { IsWindow(self.hwnd).as_bool() } {
            return;
        }
        if dark_changed {
            decorate_window(self.hwnd, palette.dark, None, None, false, false);
            set_window_border_color(self.hwnd, None);
        }
        FLOATING_TOOLTIPS.with(|c| {
            if let Ok(mut map) = c.try_borrow_mut() {
                if let Some(st) = map.get_mut(&(self.hwnd.0 as isize)) {
                    st.palette = palette;
                }
            }
        });
        if changed && self.visible {
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
        }
    }

    /// Show the tooltip anchored to a screen-coordinate rectangle, automatically clamping
    /// inside the containing monitor's work area.
    pub fn show_at_screen_anchor(
        &mut self,
        anchor_screen: D2D_RECT_F,
        text: &str,
        dpi: u32,
        placement: TooltipPlacement,
    ) -> bool {
        if text.is_empty() || self.hwnd.0.is_null() || !unsafe { IsWindow(self.hwnd).as_bool() } {
            self.hide();
            return false;
        }
        if self.follow_effective_theme {
            let effective = Palette::for_dark(is_effective_dark_mode());
            self.apply_palette(effective);
        }

        let dpi = dpi.max(96);
        let anchor_cx = ((anchor_screen.left + anchor_screen.right) * 0.5).round() as i32;
        let anchor_cy = ((anchor_screen.top + anchor_screen.bottom) * 0.5).round() as i32;
        let mon = monitor_at(anchor_cx, anchor_cy);
        let screen_r = compute_floating_tooltip_rect(anchor_screen, mon.work, text, dpi, placement);
        let w = (screen_r.right - screen_r.left).max(1);
        let h = (screen_r.bottom - screen_r.top).max(1);
        let pal = self.palette;

        let mut needs_move = !self.visible;
        let mut needs_paint = !self.visible;
        FLOATING_TOOLTIPS.with(|c| {
            if let Ok(mut map) = c.try_borrow_mut() {
                if let Some(st) = map.get_mut(&(self.hwnd.0 as isize)) {
                    if st.text != text || st.dpi != dpi || st.palette.dark != pal.dark {
                        st.text.clear();
                        st.text.push_str(text);
                        st.dpi = dpi;
                        st.palette = pal;
                        needs_paint = true;
                    }
                    if st.last_rect != screen_r {
                        st.last_rect = screen_r;
                        needs_move = true;
                        needs_paint = true;
                    }
                    st.visible = true;
                }
            }
        });

        if needs_move {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    screen_r.left,
                    screen_r.top,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
        if needs_paint {
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
                let _ = UpdateWindow(self.hwnd);
            }
        }
        self.visible = true;
        true
    }

    /// Show the tooltip anchored to a client-coordinate rectangle of `owner`.
    pub fn show_at_client_anchor(
        &mut self,
        owner: HWND,
        anchor_client: D2D_RECT_F,
        text: &str,
        dpi: u32,
        placement: TooltipPlacement,
    ) -> bool {
        let mut origin = POINT { x: 0, y: 0 };
        unsafe {
            let _ = ClientToScreen(owner, &mut origin);
        }
        let ox = origin.x as f32;
        let oy = origin.y as f32;
        let anchor_screen = D2D_RECT_F {
            left: ox + anchor_client.left,
            top: oy + anchor_client.top,
            right: ox + anchor_client.right,
            bottom: oy + anchor_client.bottom,
        };
        self.show_at_screen_anchor(anchor_screen, text, dpi, placement)
    }

    /// Hide the tooltip without destroying its HWND.
    pub fn hide(&mut self) {
        if !self.hwnd.0.is_null() && unsafe { IsWindow(self.hwnd).as_bool() } {
            if self.visible {
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            FLOATING_TOOLTIPS.with(|c| {
                if let Ok(mut map) = c.try_borrow_mut() {
                    if let Some(st) = map.get_mut(&(self.hwnd.0 as isize)) {
                        st.visible = false;
                    }
                }
            });
        }
        self.visible = false;
    }

    /// Destroy the native Win32 tooltip window and release its Direct2D resources.
    pub fn destroy(&mut self) {
        self.hide();
        if !self.hwnd.0.is_null() {
            let hwnd = self.hwnd;
            self.hwnd = HWND::default();
            if unsafe { IsWindow(hwnd).as_bool() } {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            FLOATING_TOOLTIPS.with(|c| {
                if let Ok(mut map) = c.try_borrow_mut() {
                    if let Some(mut st) = map.remove(&(hwnd.0 as isize)) {
                        st.surface.discard();
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::palette::{DARK_PALETTE, LIGHT_PALETTE};

    fn rect_f(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
        D2D_RECT_F {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn floating_tooltip_rect_clamps_to_screen_work_area_and_flips() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };

        // 1. Standard vertical placement centers below anchor
        let top_anchor = rect_f(900.0, 40.0, 940.0, 68.0);
        let r = compute_floating_tooltip_rect(
            top_anchor,
            work,
            "复制译文 (Ctrl+C)",
            96,
            TooltipPlacement::AutoVertical,
        );
        assert!(r.top >= 68 && r.bottom <= work.bottom);
        assert!(r.left >= work.left && r.right <= work.right);

        // 2. Near bottom edge flips above anchor and stays inside work area
        let bot_anchor = rect_f(900.0, 1008.0, 940.0, 1034.0);
        let rb = compute_floating_tooltip_rect(
            bot_anchor,
            work,
            "更多操作",
            96,
            TooltipPlacement::AutoVertical,
        );
        assert!(rb.bottom <= 1008, "should flip above bottom anchor: {rb:?}");
        assert!(rb.top >= work.top);

        // 3. Near right & left monitor edges clamps cleanly inside margins
        let right_anchor = rect_f(1896.0, 200.0, 1918.0, 224.0);
        let rr = compute_floating_tooltip_rect(
            right_anchor,
            work,
            "这是一个很长的工具提示文本用于验证越界钳位",
            144,
            TooltipPlacement::AutoVertical,
        );
        assert!(rr.right <= work.right && rr.left >= work.left);

        let left_anchor = rect_f(2.0, 200.0, 24.0, 224.0);
        let rl = compute_floating_tooltip_rect(
            left_anchor,
            work,
            "左侧按钮提示",
            96,
            TooltipPlacement::AutoVertical,
        );
        assert!(rl.left >= work.left && rl.right <= work.right);

        // 4. Side placements for docked vertical bars
        let side_anchor = rect_f(1880.0, 500.0, 1916.0, 536.0);
        let pl = compute_floating_tooltip_rect(
            side_anchor,
            work,
            "截图翻译",
            96,
            TooltipPlacement::PreferLeft { side_gap_px: 8.0 },
        );
        assert!(pl.right <= 1880);
        assert!(pl.left >= work.left);

        let left_bar_anchor = rect_f(4.0, 500.0, 40.0, 536.0);
        let pr = compute_floating_tooltip_rect(
            left_bar_anchor,
            work,
            "截图翻译",
            96,
            TooltipPlacement::PreferRight { side_gap_px: 8.0 },
        );
        assert!(pr.left >= 40);
        assert!(pr.right <= work.right);
    }

    #[test]
    fn floating_tooltip_win32_lifecycle_and_theme_sync() {
        let mut tip =
            FloatingTooltip::create(HWND::default(), None, 96).expect("create FloatingTooltip");
        let hwnd = tip.hwnd();
        assert!(!hwnd.0.is_null());
        assert!(unsafe { IsWindow(hwnd).as_bool() });
        assert!(!tip.is_visible());

        let shown = tip.show_at_screen_anchor(
            rect_f(200.0, 200.0, 240.0, 228.0),
            "圆角浮动提示",
            96,
            TooltipPlacement::AutoVertical,
        );
        assert!(shown);
        assert!(tip.is_visible());

        // Switching light/dark palettes repaints safely
        tip.set_palette(DARK_PALETTE);
        assert!(tip.palette().dark);
        tip.set_palette(LIGHT_PALETTE);
        assert!(!tip.palette().dark);
        tip.set_follow_effective_theme(true);
        tip.refresh_theme();

        // Empty text hides tooltip cleanly
        assert!(!tip.show_at_screen_anchor(
            rect_f(200.0, 200.0, 240.0, 228.0),
            "",
            96,
            TooltipPlacement::AutoVertical,
        ));
        assert!(!tip.is_visible());

        tip.destroy();
        assert!(!unsafe { IsWindow(hwnd).as_bool() });
    }
}
