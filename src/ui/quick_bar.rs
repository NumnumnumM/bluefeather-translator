//! Apple-style translucent floating Quick Bar & Edge-Snap Auto-Hide Capsule.
//!
//! Renders a per-pixel premultiplied-alpha (`D2D1_ALPHA_MODE_PREMULTIPLIED` +
//! `UpdateLayeredWindow(..., ULW_ALPHA)`) full-stadium glass pill (`WS_EX_TOPMOST |
//! WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED`) that never steals focus from
//! the user's active document, supports 3 visual morphs (horizontal pill, vertical pill,
//! collapsed feather orb) plus a glowing feather-blue single-sided half-pill edge ear
//! on outer monitor edges, and runs at 0% idle CPU via critically damped springs (`ω = 22.0`).

use crate::platform::theme::{all_monitors, set_window_border_color, window_dpi, MonitorMetrics};
use crate::ui::d2d::{compute_tooltip_rect, IconKind, LayeredD2dSurface};
use crate::ui::palette::{blend_rgb, darken_rgb, lighten_rgb, Palette};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Instant;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetAncestor, GetCursorPos, IsWindow, IsWindowVisible, KillTimer, LoadCursorW, PostMessageW,
    RegisterClassExW, SetCursor, SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow,
    TrackPopupMenuEx, CS_DBLCLKS, GA_ROOT, HTCLIENT, HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW,
    IDC_HAND, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, TPM_LEFTALIGN, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_TOPALIGN, WM_CAPTURECHANGED, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED,
    WM_ERASEBKGND, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_NCHITTEST, WM_NULL, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

// ---------------------------------------------------------------------------
// Geometry & Timing Constants (Logical DIPs at 96 DPI)
// ---------------------------------------------------------------------------

/// Long axis of the expanded 5-button stadium capsule (DIPs).
pub const QUICK_BAR_LONG_DIP: i32 = 208;
/// Short axis of the expanded 5-button stadium capsule (DIPs).
pub const QUICK_BAR_SHORT_DIP: i32 = 40;
/// Diameter of the collapsed mini feather orb (DIPs).
pub const QUICK_BAR_ORB_DIP: i32 = 40;
/// Thickness of the edge-snap auto-hide glowing ear (DIPs).
pub const QUICK_BAR_EAR_THICK_DIP: i32 = 7;
/// Length of the edge-snap auto-hide glowing ear (DIPs).
pub const QUICK_BAR_EAR_LEN_DIP: i32 = 56;
/// Transparent shadow margin around expanded capsule / orb (DIPs).
pub const QUICK_BAR_SHADOW_PAD_DIP: i32 = 10;
/// Transparent glow margin around non-docked sides of the edge ear (DIPs).
pub const QUICK_BAR_EAR_GLOW_PAD_DIP: i32 = 6;
/// Breathing margin between expanded bar and work-area edges (DIPs).
pub const QUICK_BAR_EDGE_MARGIN_DIP: i32 = 8;
/// Distance threshold within which dragging snaps to an outer monitor edge (DIPs).
pub const QUICK_BAR_SNAP_ENTER_DIP: i32 = 14;
/// Distance threshold beyond which dragging unsnaps back to `DockEdge::Floating` (DIPs).
pub const QUICK_BAR_SNAP_EXIT_DIP: i32 = 28;

const MA_NOACTIVATE: isize = 3;
const SPRING_OMEGA: f32 = 22.0;
const HOVER_FADE_SECS: f32 = 0.11;
const BTN_HOVER_FADE_SECS: f32 = 0.09;
const EAR_MORPH_SECS: f32 = 0.14;
const IDLE_OPACITY_LIGHT: f32 = 0.76;
const IDLE_OPACITY_DARK: f32 = 0.72;
const HOVER_OPACITY: f32 = 0.98;
const EAR_IDLE_OPACITY: f32 = 0.88;
const EAR_HOVER_OPACITY: f32 = 1.0;

const TIMER_ANIM: usize = 701;
const TIMER_EDGE_HIDE: usize = 702;
const TIMER_EAR_PEEK: usize = 703;
const TIMER_TOOLTIP: usize = 704;
const TIMER_LOGO_CLICK: usize = 705;

const ANIM_INTERVAL_MS: u32 = 16;
const EDGE_HIDE_DELAY_MS: u32 = 400;
const EAR_PEEK_DELAY_MS: u32 = 90;
const TOOLTIP_DELAY_MS: u32 = 260;
const LOGO_SINGLE_CLICK_DELAY_MS: u32 = 190;
const DRAG_THRESHOLD_DIP: i32 = 5;

const CMD_AUTO_HIDE: usize = 101;
const CMD_COLLAPSED: usize = 102;
const CMD_RESET_POS: usize = 103;
const CMD_OPEN_SETTINGS: usize = 104;
const CMD_HIDE: usize = 105;

// ---------------------------------------------------------------------------
// Public API Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockEdge {
    Floating,
    Left,
    Right,
    Top,
    Bottom,
}

impl DockEdge {
    pub fn from_str_code(code: &str) -> Self {
        match code.trim().to_ascii_lowercase().as_str() {
            "left" => Self::Left,
            "right" => Self::Right,
            "top" => Self::Top,
            "bottom" => Self::Bottom,
            _ => Self::Floating,
        }
    }

    pub fn as_str_code(self) -> &'static str {
        match self {
            Self::Floating => "floating",
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    pub fn is_vertical(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    pub fn is_docked(self) -> bool {
        !matches!(self, Self::Floating)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuickBarPlacement {
    pub edge: DockEdge,
    pub auto_hide: bool,
    pub collapsed: bool,
    pub monitor_id: String,
    pub ratio_x: f32,
    pub ratio_y: f32,
}

impl Default for QuickBarPlacement {
    fn default() -> Self {
        Self {
            edge: DockEdge::Bottom,
            auto_hide: false,
            collapsed: false,
            monitor_id: String::new(),
            ratio_x: 0.92,
            ratio_y: 0.96,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickBarAction {
    OpenMain,
    ScreenshotTranslate,
    OcrFormula,
    PinScreenshot,
    Spotlight,
}

const ALL_ACTIONS: [QuickBarAction; 5] = [
    QuickBarAction::OpenMain,
    QuickBarAction::ScreenshotTranslate,
    QuickBarAction::OcrFormula,
    QuickBarAction::PinScreenshot,
    QuickBarAction::Spotlight,
];

impl QuickBarAction {
    fn index(self) -> usize {
        match self {
            Self::OpenMain => 0,
            Self::ScreenshotTranslate => 1,
            Self::OcrFormula => 2,
            Self::PinScreenshot => 3,
            Self::Spotlight => 4,
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            Self::OpenMain => "蓝羽翻译 · 拖拽移动 / 双击折叠 / 右键菜单",
            Self::ScreenshotTranslate => "截屏翻译",
            Self::OcrFormula => "公式识别 (LaTeX)",
            Self::PinScreenshot => "截屏贴图",
            Self::Spotlight => "聚光灯快译",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum QuickBarEvent {
    Action(QuickBarAction),
    PlacementChanged(QuickBarPlacement),
    HideRequested,
    OpenSettings,
}

/// Resolved pixel geometry of the Quick Bar on a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuickBarBounds {
    /// Full layered HWND rect in screen pixels (includes transparent shadow/glow padding).
    pub window_rect: RECT,
    /// Visual capsule / orb / ear body rect in screen pixels.
    pub body_rect: RECT,
    /// True when the expanded capsule is laid out vertically (`Left` / `Right` dock).
    pub vertical: bool,
    /// True when tucked into the glowing single-sided edge-snap ear.
    pub is_ear: bool,
}

// ---------------------------------------------------------------------------
// Pure Testable Geometry & Multi-Monitor Edge Safety Helpers
// ---------------------------------------------------------------------------

/// Deterministic monitor identifier derived from physical virtual-desktop bounds.
pub fn monitor_identifier(mon: &MonitorMetrics) -> String {
    let w = (mon.bounds.right - mon.bounds.left).max(0);
    let h = (mon.bounds.bottom - mon.bounds.top).max(0);
    format!("{},{},{}x{}", mon.bounds.left, mon.bounds.top, w, h)
}

fn fallback_monitor() -> MonitorMetrics {
    MonitorMetrics {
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
            bottom: 1032,
        },
        dpi: 96,
    }
}

fn resolve_monitor_index(monitors: &[MonitorMetrics], monitor_id: &str) -> usize {
    if !monitor_id.is_empty() {
        if let Some(idx) = monitors
            .iter()
            .position(|m| monitor_identifier(m) == monitor_id)
        {
            return idx;
        }
    }
    if let Some(idx) = monitors.iter().position(|m| {
        m.bounds.left <= 0 && m.bounds.right > 0 && m.bounds.top <= 0 && m.bounds.bottom > 0
    }) {
        return idx;
    }
    0
}

fn monitor_index_for_point(monitors: &[MonitorMetrics], pt: POINT) -> usize {
    if let Some(idx) = monitors.iter().position(|m| {
        pt.x >= m.bounds.left
            && pt.x < m.bounds.right
            && pt.y >= m.bounds.top
            && pt.y < m.bounds.bottom
    }) {
        return idx;
    }
    monitors
        .iter()
        .enumerate()
        .min_by_key(|(_, m)| {
            let cx = (m.bounds.left + m.bounds.right) / 2;
            let cy = (m.bounds.top + m.bounds.bottom) / 2;
            let dx = (pt.x - cx) as i64;
            let dy = (pt.y - cy) as i64;
            dx * dx + dy * dy
        })
        .map(|(idx, _)| idx)
        .unwrap_or(0)
}

/// Returns `true` iff `edge` of `monitors[mon_idx]` is a physical **outer** edge with
/// no adjacent monitor sitting on the other side of the seam. Prevents dual-monitor
/// seam traps where an edge-snap auto-hide bar would block cross-screen cursor motion.
pub fn is_outer_monitor_edge(monitors: &[MonitorMetrics], mon_idx: usize, edge: DockEdge) -> bool {
    if edge == DockEdge::Floating || mon_idx >= monitors.len() {
        return false;
    }
    const SEAM_TOL: i32 = 16;
    const MIN_OVERLAP: i32 = 16;
    let m = monitors[mon_idx].bounds;

    for (idx, other) in monitors.iter().enumerate() {
        if idx == mon_idx {
            continue;
        }
        let o = other.bounds;
        let v_overlap = m.bottom.min(o.bottom) - m.top.max(o.top);
        let h_overlap = m.right.min(o.right) - m.left.max(o.left);
        let adjacent = match edge {
            DockEdge::Left => {
                v_overlap >= MIN_OVERLAP && o.left < m.left && o.right >= m.left - SEAM_TOL
            }
            DockEdge::Right => {
                v_overlap >= MIN_OVERLAP && o.right > m.right && o.left <= m.right + SEAM_TOL
            }
            DockEdge::Top => {
                h_overlap >= MIN_OVERLAP && o.top < m.top && o.bottom >= m.top - SEAM_TOL
            }
            DockEdge::Bottom => {
                h_overlap >= MIN_OVERLAP && o.bottom > m.bottom && o.top <= m.bottom + SEAM_TOL
            }
            DockEdge::Floating => false,
        };
        if adjacent {
            return false;
        }
    }
    true
}

/// Compute exact DPI-scaled screen bounds (`window_rect` + `body_rect`) for the Quick Bar
/// given the monitor list, persisted [`QuickBarPlacement`], and whether edge-hide ear mode
/// is currently active.
pub fn compute_quick_bar_bounds(
    monitors: &[MonitorMetrics],
    placement: &QuickBarPlacement,
    edge_hidden: bool,
) -> QuickBarBounds {
    let fallback = [fallback_monitor()];
    let list = if monitors.is_empty() {
        &fallback[..]
    } else {
        monitors
    };
    let mon_idx = resolve_monitor_index(list, &placement.monitor_id);
    let mon = list[mon_idx];
    let work = mon.work;

    let outer_edge = is_outer_monitor_edge(list, mon_idx, placement.edge);
    let is_ear = placement.auto_hide && edge_hidden && outer_edge;
    let vertical = !placement.collapsed && placement.edge.is_vertical();

    let long_px = mon.px(QUICK_BAR_LONG_DIP).max(120);
    let short_px = mon.px(QUICK_BAR_SHORT_DIP).max(28);
    let orb_px = mon.px(QUICK_BAR_ORB_DIP).max(28);
    let ear_thick_px = mon.px(QUICK_BAR_EAR_THICK_DIP).max(5);
    let ear_len_px = mon.px(QUICK_BAR_EAR_LEN_DIP).max(32);
    let shadow_pad = mon.px(QUICK_BAR_SHADOW_PAD_DIP).max(4);
    let ear_glow = mon.px(QUICK_BAR_EAR_GLOW_PAD_DIP).max(3);
    let margin = mon.px(QUICK_BAR_EDGE_MARGIN_DIP).max(4);

    let (body_w, body_h) = if is_ear {
        match placement.edge {
            DockEdge::Left | DockEdge::Right => (ear_thick_px, ear_len_px),
            DockEdge::Top | DockEdge::Bottom => (ear_len_px, ear_thick_px),
            DockEdge::Floating => (long_px, short_px),
        }
    } else if placement.collapsed {
        (orb_px, orb_px)
    } else if vertical {
        (short_px, long_px)
    } else {
        (long_px, short_px)
    };

    let rx = placement.ratio_x.clamp(0.0, 1.0);
    let ry = placement.ratio_y.clamp(0.0, 1.0);

    let min_x = work.left + margin;
    let max_x = (work.right - margin - body_w).max(min_x);
    let min_y = work.top + margin;
    let max_y = (work.bottom - margin - body_h).max(min_y);

    let lerp_i32 = |lo: i32, hi: i32, t: f32| -> i32 { lo + ((hi - lo) as f32 * t).round() as i32 };

    let (left, top) = match placement.edge {
        DockEdge::Floating => (lerp_i32(min_x, max_x, rx), lerp_i32(min_y, max_y, ry)),
        DockEdge::Left => (
            if is_ear { work.left } else { work.left + margin },
            lerp_i32(min_y, max_y, ry),
        ),
        DockEdge::Right => (
            if is_ear {
                work.right - body_w
            } else {
                work.right - margin - body_w
            },
            lerp_i32(min_y, max_y, ry),
        ),
        DockEdge::Top => (
            lerp_i32(min_x, max_x, rx),
            if is_ear { work.top } else { work.top + margin },
        ),
        DockEdge::Bottom => (
            lerp_i32(min_x, max_x, rx),
            if is_ear {
                work.bottom - body_h
            } else {
                work.bottom - margin - body_h
            },
        ),
    };

    let body_rect = RECT {
        left,
        top,
        right: left + body_w,
        bottom: top + body_h,
    };

    let window_rect = if is_ear {
        match placement.edge {
            DockEdge::Left => RECT {
                left: body_rect.left,
                top: body_rect.top - ear_glow,
                right: body_rect.right + ear_glow,
                bottom: body_rect.bottom + ear_glow,
            },
            DockEdge::Right => RECT {
                left: body_rect.left - ear_glow,
                top: body_rect.top - ear_glow,
                right: body_rect.right,
                bottom: body_rect.bottom + ear_glow,
            },
            DockEdge::Top => RECT {
                left: body_rect.left - ear_glow,
                top: body_rect.top,
                right: body_rect.right + ear_glow,
                bottom: body_rect.bottom + ear_glow,
            },
            DockEdge::Bottom => RECT {
                left: body_rect.left - ear_glow,
                top: body_rect.top - ear_glow,
                right: body_rect.right + ear_glow,
                bottom: body_rect.bottom,
            },
            DockEdge::Floating => RECT {
                left: body_rect.left - shadow_pad,
                top: body_rect.top - shadow_pad,
                right: body_rect.right + shadow_pad,
                bottom: body_rect.bottom + shadow_pad,
            },
        }
    } else {
        RECT {
            left: body_rect.left - shadow_pad,
            top: body_rect.top - shadow_pad,
            right: body_rect.right + shadow_pad,
            bottom: body_rect.bottom + shadow_pad,
        }
    };

    QuickBarBounds {
        window_rect,
        body_rect,
        vertical,
        is_ear,
    }
}

/// Detect whether dragging `body_rect` on `monitors[mon_idx]` should snap to an outer
/// monitor edge (`<= 14 DIP`) or stay snapped within the hysteresis band (`<= 28 DIP`),
/// unsnapping back to [`DockEdge::Floating`] once pulled `> 28 DIP` away.
pub fn detect_snap_edge(
    monitors: &[MonitorMetrics],
    mon_idx: usize,
    body_rect: RECT,
    current_edge: DockEdge,
) -> DockEdge {
    if mon_idx >= monitors.len() {
        return DockEdge::Floating;
    }
    let mon = monitors[mon_idx];
    let work = mon.work;
    let enter_px = mon.px(QUICK_BAR_SNAP_ENTER_DIP);
    let exit_px = mon.px(QUICK_BAR_SNAP_EXIT_DIP);

    let dist_to = |edge: DockEdge| -> i32 {
        match edge {
            DockEdge::Left => (body_rect.left - work.left).max(0),
            DockEdge::Right => (work.right - body_rect.right).max(0),
            DockEdge::Top => (body_rect.top - work.top).max(0),
            DockEdge::Bottom => (work.bottom - body_rect.bottom).max(0),
            DockEdge::Floating => i32::MAX,
        }
    };

    // 1. Check snap-enter against all valid outer monitor edges (closest wins).
    let edges = [
        DockEdge::Left,
        DockEdge::Right,
        DockEdge::Top,
        DockEdge::Bottom,
    ];
    let mut best: Option<(DockEdge, i32)> = None;
    for edge in edges {
        if !is_outer_monitor_edge(monitors, mon_idx, edge) {
            continue;
        }
        let d = dist_to(edge);
        if d <= enter_px {
            let take = match best {
                None => true,
                Some((prev_edge, prev_d)) => {
                    d < prev_d || (d == prev_d && edge == current_edge && prev_edge != current_edge)
                }
            };
            if take {
                best = Some((edge, d));
            }
        }
    }
    if let Some((edge, _)) = best {
        return edge;
    }

    // 2. Hysteresis band: stay snapped while within `exit_px` (28 DIP) of current outer edge.
    if current_edge.is_docked()
        && is_outer_monitor_edge(monitors, mon_idx, current_edge)
        && dist_to(current_edge) <= exit_px
    {
        return current_edge;
    }

    DockEdge::Floating
}

fn ratios_from_body(mon: &MonitorMetrics, body_rect: RECT) -> (f32, f32) {
    let margin = mon.px(QUICK_BAR_EDGE_MARGIN_DIP).max(4);
    let bw = (body_rect.right - body_rect.left).max(1);
    let bh = (body_rect.bottom - body_rect.top).max(1);
    let min_x = mon.work.left + margin;
    let max_x = (mon.work.right - margin - bw).max(min_x);
    let min_y = mon.work.top + margin;
    let max_y = (mon.work.bottom - margin - bh).max(min_y);
    let span_x = (max_x - min_x).max(1) as f32;
    let span_y = (max_y - min_y).max(1) as f32;
    let rx = ((body_rect.left - min_x) as f32 / span_x).clamp(0.0, 1.0);
    let ry = ((body_rect.top - min_y) as f32 / span_y).clamp(0.0, 1.0);
    (rx, ry)
}

// ---------------------------------------------------------------------------
// Critically Damped Spring (`ω = 22.0`, 0% Idle CPU)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct SpringAxis {
    pos: f32,
    vel: f32,
}

impl SpringAxis {
    fn new(pos: f32) -> Self {
        Self { pos, vel: 0.0 }
    }

    fn step(&mut self, target: f32, dt: f32, omega: f32) -> bool {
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

#[derive(Debug, Clone, Copy)]
struct SpringRect {
    left: SpringAxis,
    top: SpringAxis,
    width: SpringAxis,
    height: SpringAxis,
}

impl SpringRect {
    fn from_rect(r: RECT) -> Self {
        Self {
            left: SpringAxis::new(r.left as f32),
            top: SpringAxis::new(r.top as f32),
            width: SpringAxis::new((r.right - r.left).max(1) as f32),
            height: SpringAxis::new((r.bottom - r.top).max(1) as f32),
        }
    }

    fn current_rect(&self) -> RECT {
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

    fn step_toward(&mut self, target: RECT, dt: f32, omega: f32) -> (RECT, bool) {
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

fn step_linear(cur: &mut f32, target: f32, dt: f32, duration: f32) -> bool {
    let diff = target - *cur;
    if diff.abs() < 0.004 {
        *cur = target;
        return false;
    }
    let step = (dt / duration.max(0.01)).min(1.0);
    if diff.abs() <= step {
        *cur = target;
        false
    } else {
        *cur += diff.signum() * step;
        true
    }
}

// ---------------------------------------------------------------------------
// Button Layout & Hit-Testing inside Local Body Rect
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuickBarHit {
    Button(QuickBarAction),
    CollapsedOrb,
    Ear,
    BodyBg,
}

#[derive(Debug, Clone, Copy)]
struct ButtonSlot {
    action: QuickBarAction,
    rect: D2D_RECT_F,
}

#[derive(Debug, Clone)]
struct CapsuleLayout {
    buttons: [ButtonSlot; 5],
    divider: (f32, f32, f32, f32),
}

fn compute_capsule_layout(body: D2D_RECT_F, vertical: bool, sc: f32) -> CapsuleLayout {
    let pad_end = 6.0 * sc;
    let pad_side = 4.0 * sc;
    let logo_len = 32.0 * sc;
    let divider_slot = 10.0 * sc;
    let btn_len = 34.0 * sc;
    let gap = 6.0 * sc;
    let div_inset = 11.0 * sc;

    let make_slot = |action: QuickBarAction, offset: f32, len: f32| -> ButtonSlot {
        let rect = if vertical {
            D2D_RECT_F {
                left: body.left + pad_side,
                top: body.top + offset,
                right: body.right - pad_side,
                bottom: body.top + offset + len,
            }
        } else {
            D2D_RECT_F {
                left: body.left + offset,
                top: body.top + pad_side,
                right: body.left + offset + len,
                bottom: body.bottom - pad_side,
            }
        };
        ButtonSlot { action, rect }
    };

    let o0 = pad_end;
    let div_pos = o0 + logo_len + divider_slot * 0.5;
    let o1 = o0 + logo_len + divider_slot;
    let o2 = o1 + btn_len + gap;
    let o3 = o2 + btn_len + gap;
    let o4 = o3 + btn_len + gap;

    let divider = if vertical {
        (
            body.left + div_inset,
            body.top + div_pos,
            body.right - div_inset,
            body.top + div_pos,
        )
    } else {
        (
            body.left + div_pos,
            body.top + div_inset,
            body.left + div_pos,
            body.bottom - div_inset,
        )
    };

    CapsuleLayout {
        buttons: [
            make_slot(QuickBarAction::OpenMain, o0, logo_len),
            make_slot(QuickBarAction::ScreenshotTranslate, o1, btn_len),
            make_slot(QuickBarAction::OcrFormula, o2, btn_len),
            make_slot(QuickBarAction::PinScreenshot, o3, btn_len),
            make_slot(QuickBarAction::Spotlight, o4, btn_len),
        ],
        divider,
    }
}

fn rect_f_contains(r: D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

// ---------------------------------------------------------------------------
// Premultiplied-Alpha Layered Tooltip Window
// ---------------------------------------------------------------------------

struct TooltipOverlay {
    hwnd: HWND,
    surface: LayeredD2dSurface,
    visible: bool,
}

impl TooltipOverlay {
    fn create(owner: HWND) -> Self {
        let hwnd = create_tooltip_hwnd(owner);
        Self {
            hwnd,
            surface: LayeredD2dSurface::new(),
            visible: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show(
        &mut self,
        anchor_screen: D2D_RECT_F,
        body_screen: RECT,
        mon_work: RECT,
        vertical_bar: bool,
        dock_edge: DockEdge,
        text: &str,
        dpi: u32,
        pal: &Palette,
    ) {
        if self.hwnd.0.is_null() || text.is_empty() {
            return;
        }
        let sc = (dpi as f32 / 96.0).max(0.5);
        let bounds_f = D2D_RECT_F {
            left: mon_work.left as f32,
            top: mon_work.top as f32,
            right: mon_work.right as f32,
            bottom: mon_work.bottom as f32,
        };
        let mut pill = compute_tooltip_rect(anchor_screen, bounds_f, text, sc);
        let pw = (pill.right - pill.left).max(24.0 * sc);
        let ph = (pill.bottom - pill.top).max(20.0 * sc);

        // When the bar is vertical along a side edge, position tooltip neatly to the
        // desktop-facing side so it never covers adjacent vertical buttons.
        if vertical_bar {
            let side_gap = 8.0 * sc;
            let margin = 6.0 * sc;
            let anchor_cy = (anchor_screen.top + anchor_screen.bottom) * 0.5;
            let min_y = bounds_f.top + margin;
            let max_y = (bounds_f.bottom - margin - ph).max(min_y);
            let top = (anchor_cy - ph * 0.5).clamp(min_y, max_y);
            let min_x = bounds_f.left + margin;
            let max_x = (bounds_f.right - margin - pw).max(min_x);
            let left = match dock_edge {
                DockEdge::Right => (body_screen.left as f32 - side_gap - pw).clamp(min_x, max_x),
                _ => (body_screen.right as f32 + side_gap).clamp(min_x, max_x),
            };
            pill = D2D_RECT_F {
                left,
                top,
                right: left + pw,
                bottom: top + ph,
            };
        }

        let pad = 6.0 * sc;
        let pad_bottom = 10.0 * sc;
        let win_w = (pw + pad * 2.0).ceil().max(16.0) as i32;
        let win_h = (ph + pad + pad_bottom).ceil().max(16.0) as i32;
        let dst_x = (pill.left - pad).round() as i32;
        let dst_y = (pill.top - pad).round() as i32;

        let local_bounds = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: win_w as f32,
            bottom: win_h as f32,
        };
        // Synthetic top anchor so `draw_tooltip_pill` / `compute_tooltip_rect` places the pill
        // at `(pad, pad)` inside the layered tooltip canvas with full shadow headroom below.
        let local_anchor = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: win_w as f32,
            bottom: 0.0,
        };
        let pal_copy = *pal;
        let text_owned = text.to_string();
        let ok = self
            .surface
            .commit_layered(self.hwnd, dst_x, dst_y, win_w, win_h, 245, |c| {
                c.draw_tooltip_pill(local_anchor, local_bounds, &text_owned, sc, &pal_copy);
            });
        if ok && !self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            self.visible = true;
        }
    }

    fn hide(&mut self) {
        if self.visible && !self.hwnd.0.is_null() {
            unsafe {
                if IsWindow(self.hwnd).as_bool() {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            self.visible = false;
        }
    }

    fn destroy(&mut self) {
        self.hide();
        self.surface.discard();
        if !self.hwnd.0.is_null() {
            unsafe {
                if IsWindow(self.hwnd).as_bool() {
                    let _ = DestroyWindow(self.hwnd);
                }
            }
            self.hwnd = HWND::default();
        }
    }
}

// ---------------------------------------------------------------------------
// Internal QuickBar State & Drag Session
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct DragSession {
    press_pt: POINT,
    grab_offset_x: i32,
    grab_offset_y: i32,
    started: bool,
    live_vertical: bool,
    live_edge: DockEdge,
}

struct QuickBarInner {
    hwnd: HWND,
    tooltip: TooltipOverlay,
    surface: LayeredD2dSurface,
    palette: Palette,
    placement: QuickBarPlacement,
    dpi: u32,
    enabled: bool,
    fullscreen_hidden: bool,
    capture_hidden: bool,
    visible: bool,
    destroyed: bool,
    edge_hidden: bool,
    hovered: bool,
    menu_open: bool,
    hover_hit: Option<QuickBarHit>,
    pressed_hit: Option<QuickBarHit>,
    drag: Option<DragSession>,

    // Animated geometry & micro-interaction state (all settle to 0% idle CPU)
    target_bounds: QuickBarBounds,
    win_spring: SpringRect,
    body_spring: SpringRect,
    cur_window_rect: RECT,
    cur_body_rect: RECT,
    opacity: f32,
    ear_t: f32,
    btn_hover: [f32; 5],
    anim_running: bool,
    last_anim_tick: Instant,
    tooltip_armed: bool,
    logo_click_pending: bool,

    on_event: Rc<dyn Fn(QuickBarEvent)>,
}

impl QuickBarInner {
    fn should_be_visible(&self) -> bool {
        !self.destroyed && self.enabled && !self.fullscreen_hidden && !self.capture_hidden
    }

    fn idle_opacity(&self) -> f32 {
        if self.palette.dark {
            IDLE_OPACITY_DARK
        } else {
            IDLE_OPACITY_LIGHT
        }
    }

    fn target_opacity(&self) -> f32 {
        if self.target_bounds.is_ear {
            if self.hovered || self.menu_open {
                EAR_HOVER_OPACITY
            } else {
                EAR_IDLE_OPACITY
            }
        } else if self.hovered || self.menu_open || self.drag.is_some() {
            HOVER_OPACITY
        } else {
            self.idle_opacity()
        }
    }

    fn local_body_rect(&self) -> D2D_RECT_F {
        let w = (self.cur_window_rect.right - self.cur_window_rect.left).max(1) as f32;
        let h = (self.cur_window_rect.bottom - self.cur_window_rect.top).max(1) as f32;
        D2D_RECT_F {
            left: ((self.cur_body_rect.left - self.cur_window_rect.left) as f32).clamp(0.0, w),
            top: ((self.cur_body_rect.top - self.cur_window_rect.top) as f32).clamp(0.0, h),
            right: ((self.cur_body_rect.right - self.cur_window_rect.left) as f32).clamp(0.0, w),
            bottom: ((self.cur_body_rect.bottom - self.cur_window_rect.top) as f32).clamp(0.0, h),
        }
    }

    fn hit_test(&self, lx: f32, ly: f32) -> Option<QuickBarHit> {
        let body = self.local_body_rect();
        let sc = (self.dpi as f32 / 96.0).max(0.5);
        if self.target_bounds.is_ear || self.ear_t > 0.55 {
            let tol = 4.0 * sc;
            let expanded = D2D_RECT_F {
                left: (body.left - tol).max(0.0),
                top: (body.top - tol).max(0.0),
                right: body.right + tol,
                bottom: body.bottom + tol,
            };
            return if rect_f_contains(expanded, lx, ly) {
                Some(QuickBarHit::Ear)
            } else {
                None
            };
        }
        if !rect_f_contains(body, lx, ly) {
            return None;
        }
        if self.placement.collapsed {
            return Some(QuickBarHit::CollapsedOrb);
        }
        let layout = compute_capsule_layout(body, self.target_bounds.vertical, sc);
        for slot in &layout.buttons {
            if rect_f_contains(slot.rect, lx, ly) {
                return Some(QuickBarHit::Button(slot.action));
            }
        }
        Some(QuickBarHit::BodyBg)
    }

    fn kill_timer(&self, id: usize) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(self.hwnd, id);
            }
        }
    }

    fn kill_all_timers(&mut self) {
        self.kill_timer(TIMER_ANIM);
        self.kill_timer(TIMER_EDGE_HIDE);
        self.kill_timer(TIMER_EAR_PEEK);
        self.kill_timer(TIMER_TOOLTIP);
        self.kill_timer(TIMER_LOGO_CLICK);
        self.anim_running = false;
        self.tooltip_armed = false;
        self.logo_click_pending = false;
    }

    fn start_anim(&mut self) {
        if self.destroyed || !self.should_be_visible() || self.hwnd.0.is_null() {
            return;
        }
        self.last_anim_tick = Instant::now();
        if !self.anim_running {
            self.anim_running = true;
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_ANIM, ANIM_INTERVAL_MS, None);
            }
        }
    }

    fn arm_edge_hide_timer(&mut self) {
        if !self.should_be_visible() || self.menu_open || self.drag.is_some() || self.edge_hidden {
            return;
        }
        if !self.placement.auto_hide {
            return;
        }
        let monitors = all_monitors();
        let mon_idx = resolve_monitor_index(&monitors, &self.placement.monitor_id);
        if !is_outer_monitor_edge(&monitors, mon_idx, self.placement.edge) {
            return;
        }
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_EDGE_HIDE, EDGE_HIDE_DELAY_MS, None);
        }
    }

    fn cancel_edge_timers(&self) {
        self.kill_timer(TIMER_EDGE_HIDE);
        self.kill_timer(TIMER_EAR_PEEK);
    }

    fn hide_tooltip(&mut self) {
        self.kill_timer(TIMER_TOOLTIP);
        self.tooltip_armed = false;
        self.tooltip.hide();
    }

    fn arm_tooltip(&mut self) {
        if !self.should_be_visible()
            || self.target_bounds.is_ear
            || self.drag.is_some()
            || self.menu_open
        {
            self.hide_tooltip();
            return;
        }
        let showable = matches!(
            self.hover_hit,
            Some(QuickBarHit::Button(_)) | Some(QuickBarHit::CollapsedOrb)
        );
        if !showable {
            self.hide_tooltip();
            return;
        }
        self.tooltip.hide();
        self.tooltip_armed = true;
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_TOOLTIP, TOOLTIP_DELAY_MS, None);
        }
    }

    fn show_active_tooltip(&mut self) {
        self.kill_timer(TIMER_TOOLTIP);
        self.tooltip_armed = false;
        if !self.should_be_visible()
            || !self.hovered
            || self.target_bounds.is_ear
            || self.drag.is_some()
            || self.menu_open
        {
            return;
        }
        let sc = (self.dpi as f32 / 96.0).max(0.5);
        let body_local = self.local_body_rect();
        let (local_anchor, text) = match self.hover_hit {
            Some(QuickBarHit::Button(act)) if !self.placement.collapsed => {
                let layout = compute_capsule_layout(body_local, self.target_bounds.vertical, sc);
                (layout.buttons[act.index()].rect, act.tooltip())
            }
            Some(QuickBarHit::CollapsedOrb) if self.placement.collapsed => (
                body_local,
                "点击展开悬浮快捷栏 · 拖拽移动 · 右键菜单",
            ),
            _ => return,
        };
        let wx = self.cur_window_rect.left as f32;
        let wy = self.cur_window_rect.top as f32;
        let anchor_screen = D2D_RECT_F {
            left: wx + local_anchor.left,
            top: wy + local_anchor.top,
            right: wx + local_anchor.right,
            bottom: wy + local_anchor.bottom,
        };
        let monitors = all_monitors();
        let mon_idx = resolve_monitor_index(&monitors, &self.placement.monitor_id);
        let mon = monitors
            .get(mon_idx)
            .copied()
            .unwrap_or_else(fallback_monitor);
        self.tooltip.show(
            anchor_screen,
            self.cur_body_rect,
            mon.work,
            self.target_bounds.vertical && !self.placement.collapsed,
            self.placement.edge,
            text,
            self.dpi,
            &self.palette,
        );
    }

    fn recompute_target_bounds(&mut self, animate: bool) {
        let monitors = all_monitors();
        let mon_idx = resolve_monitor_index(&monitors, &self.placement.monitor_id);
        if let Some(mon) = monitors.get(mon_idx) {
            self.dpi = mon.dpi.max(72);
            if self.placement.monitor_id.is_empty() {
                self.placement.monitor_id = monitor_identifier(mon);
            }
        }
        let next = compute_quick_bar_bounds(&monitors, &self.placement, self.edge_hidden);
        if !next.is_ear {
            self.edge_hidden = false;
        }
        self.target_bounds = next;
        if animate && self.visible {
            self.start_anim();
        } else {
            self.win_spring = SpringRect::from_rect(next.window_rect);
            self.body_spring = SpringRect::from_rect(next.body_rect);
            self.cur_window_rect = next.window_rect;
            self.cur_body_rect = next.body_rect;
            self.ear_t = if next.is_ear { 1.0 } else { 0.0 };
            self.opacity = self.target_opacity();
            if self.should_be_visible() {
                self.render_layered();
            }
        }
    }

    fn sync_visibility(&mut self) {
        if self.destroyed || self.hwnd.0.is_null() {
            return;
        }
        let want = self.should_be_visible();
        if want && !self.visible {
            self.recompute_target_bounds(false);
            self.render_layered();
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            self.visible = true;
            if self.placement.auto_hide && !self.hovered {
                self.arm_edge_hide_timer();
            }
        } else if !want && self.visible {
            self.kill_all_timers();
            self.tooltip.hide();
            self.hovered = false;
            self.hover_hit = None;
            self.pressed_hit = None;
            self.drag = None;
            unsafe {
                if IsWindow(self.hwnd).as_bool() {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            self.visible = false;
        }
    }

    fn step_animation(&mut self) {
        if !self.should_be_visible() || self.drag.is_some() {
            self.kill_timer(TIMER_ANIM);
            self.anim_running = false;
            return;
        }
        let now = Instant::now();
        let dt = now
            .saturating_duration_since(self.last_anim_tick)
            .as_secs_f32()
            .clamp(0.004, 0.05);
        self.last_anim_tick = now;

        let (wr, m_win) = self
            .win_spring
            .step_toward(self.target_bounds.window_rect, dt, SPRING_OMEGA);
        let (br, m_body) =
            self.body_spring
                .step_toward(self.target_bounds.body_rect, dt, SPRING_OMEGA);
        self.cur_window_rect = wr;
        self.cur_body_rect = br;

        let target_op = self.target_opacity();
        let m_op = step_linear(&mut self.opacity, target_op, dt, HOVER_FADE_SECS);
        let target_ear = if self.target_bounds.is_ear { 1.0 } else { 0.0 };
        let m_ear = step_linear(&mut self.ear_t, target_ear, dt, EAR_MORPH_SECS);

        let mut m_btn = false;
        for act in ALL_ACTIONS {
            let idx = act.index();
            let active = self.hover_hit == Some(QuickBarHit::Button(act));
            let target = if active { 1.0 } else { 0.0 };
            if step_linear(&mut self.btn_hover[idx], target, dt, BTN_HOVER_FADE_SECS) {
                m_btn = true;
            }
        }

        self.render_layered();

        if !(m_win || m_body || m_op || m_ear || m_btn) {
            self.kill_timer(TIMER_ANIM);
            self.anim_running = false;
        }
    }

    fn render_layered(&mut self) {
        if self.destroyed || self.hwnd.0.is_null() {
            return;
        }
        let win_rc = self.cur_window_rect;
        let w = (win_rc.right - win_rc.left).max(1);
        let h = (win_rc.bottom - win_rc.top).max(1);
        let local_body = self.local_body_rect();
        let sc = (self.dpi as f32 / 96.0).max(0.5);
        let pal = self.palette;
        let vertical = self.target_bounds.vertical;
        let collapsed = self.placement.collapsed;
        let edge = self.placement.edge;
        let ear_t = self.ear_t.clamp(0.0, 1.0);
        let hovered = self.hovered;
        let pressed_hit = self.pressed_hit;
        let btn_hover = self.btn_hover;
        let const_alpha = (self.opacity.clamp(0.15, 1.0) * 255.0).round() as u8;

        self.surface.commit_layered(
            self.hwnd,
            win_rc.left,
            win_rc.top,
            w,
            h,
            const_alpha,
            |c| {
                // 1. Draw translucent Apple glass capsule / orb when not fully tucked into ear
                let capsule_alpha = (1.0 - ear_t).clamp(0.0, 1.0);
                if capsule_alpha > 0.02 {
                    let bw = (local_body.right - local_body.left).max(1.0);
                    let bh = (local_body.bottom - local_body.top).max(1.0);
                    let rad = bw.min(bh) * 0.5;

                    // Multi-tier diffused Apple ambient shadow
                    if pal.dark {
                        for (dy, ex, a) in [
                            (4.5 * sc, 3.2 * sc, 0.14f32),
                            (2.2 * sc, 1.4 * sc, 0.22),
                            (0.9 * sc, 0.3 * sc, 0.26),
                        ] {
                            let sh = D2D_RECT_F {
                                left: local_body.left - ex,
                                top: local_body.top + dy - ex * 0.25,
                                right: local_body.right + ex,
                                bottom: local_body.bottom + dy + ex * 0.45,
                            };
                            c.fill_round_rect(sh, rad + ex, 0x000000, a * capsule_alpha);
                        }
                    } else {
                        for (dy, ex, a) in [
                            (5.0 * sc, 3.4 * sc, 0.055f32),
                            (2.4 * sc, 1.4 * sc, 0.085),
                            (0.9 * sc, 0.2 * sc, 0.10),
                        ] {
                            let sh = D2D_RECT_F {
                                left: local_body.left - ex,
                                top: local_body.top + dy - ex * 0.2,
                                right: local_body.right + ex,
                                bottom: local_body.bottom + dy + ex * 0.4,
                            };
                            c.fill_round_rect(sh, rad + ex, 0x000000, a * capsule_alpha);
                        }
                    }

                    // Frosted Apple Porcelain / Graphite glass body
                    let (top_fill, bot_fill, fill_alpha) = if pal.dark {
                        (0x2D2D32, 0x1E1E22, 0.91 * capsule_alpha)
                    } else {
                        (0xFFFFFF, 0xF3F5FA, 0.94 * capsule_alpha)
                    };
                    c.fill_round_rect_vgrad(local_body, rad, top_fill, bot_fill, fill_alpha);

                    // Crisp 1px outer glass border + subtle inner specular rim
                    if pal.dark {
                        c.stroke_round_rect(
                            local_body,
                            rad,
                            0xFFFFFF,
                            0.16 * capsule_alpha,
                            1.0,
                        );
                        let inner = D2D_RECT_F {
                            left: local_body.left + 1.0,
                            top: local_body.top + 1.0,
                            right: local_body.right - 1.0,
                            bottom: local_body.bottom - 1.0,
                        };
                        c.stroke_round_rect(
                            inner,
                            (rad - 1.0).max(1.0),
                            0xFFFFFF,
                            0.055 * capsule_alpha,
                            1.0,
                        );
                    } else {
                        c.stroke_round_rect(
                            local_body,
                            rad,
                            0x000000,
                            0.11 * capsule_alpha,
                            1.0,
                        );
                        let inner = D2D_RECT_F {
                            left: local_body.left + 1.0,
                            top: local_body.top + 1.0,
                            right: local_body.right - 1.0,
                            bottom: local_body.bottom - 1.0,
                        };
                        c.stroke_round_rect(
                            inner,
                            (rad - 1.0).max(1.0),
                            0xFFFFFF,
                            0.72 * capsule_alpha,
                            1.0,
                        );
                    }

                    // Render contents clipped cleanly inside the pill
                    if capsule_alpha > 0.30 {
                        c.push_clip(local_body);
                        if collapsed {
                            let cx = (local_body.left + local_body.right) * 0.5;
                            let cy = (local_body.top + local_body.bottom) * 0.5;
                            let orb_pressed = pressed_hit == Some(QuickBarHit::CollapsedOrb);
                            if hovered || orb_pressed {
                                c.fill_circle(
                                    cx,
                                    cy,
                                    (bw.min(bh) * 0.5 - 1.5 * sc).max(2.0),
                                    pal.accent,
                                    if orb_pressed { 0.20 } else { 0.12 },
                                );
                            }
                            let logo_sz = (bw.min(bh) - 10.0 * sc).max(16.0 * sc);
                            let logo_rc = D2D_RECT_F {
                                left: cx - logo_sz * 0.5,
                                top: cy - logo_sz * 0.5,
                                right: cx + logo_sz * 0.5,
                                bottom: cy + logo_sz * 0.5,
                            };
                            c.draw_brand_circle(logo_rc);
                            if orb_pressed {
                                c.fill_circle(cx, cy, logo_sz * 0.5, 0x000000, 0.14);
                            }
                        } else if bw.max(bh) >= 110.0 * sc {
                            let layout = compute_capsule_layout(local_body, vertical, sc);

                            // Hairline separator between Logo handle and 4 action buttons
                            let (dx1, dy1, dx2, dy2) = layout.divider;
                            c.draw_line(
                                dx1,
                                dy1,
                                dx2,
                                dy2,
                                if pal.dark { 0xFFFFFF } else { 0x000000 },
                                if pal.dark { 0.13 } else { 0.09 },
                                1.0,
                            );

                            for slot in &layout.buttons {
                                let idx = slot.action.index();
                                let ht = btn_hover[idx].clamp(0.0, 1.0);
                                let pressed =
                                    pressed_hit == Some(QuickBarHit::Button(slot.action));
                                let r = slot.rect;
                                let cx = (r.left + r.right) * 0.5;
                                let cy = (r.top + r.bottom) * 0.5;
                                let btn_rad = ((r.right - r.left).min(r.bottom - r.top)) * 0.48;

                                match slot.action {
                                    QuickBarAction::OpenMain => {
                                        if ht > 0.01 || pressed {
                                            c.fill_circle(
                                                cx,
                                                cy,
                                                15.5 * sc,
                                                pal.accent,
                                                if pressed { 0.20 } else { 0.13 * ht },
                                            );
                                        }
                                        let lsz = 24.0 * sc;
                                        let lr = D2D_RECT_F {
                                            left: cx - lsz * 0.5,
                                            top: cy - lsz * 0.5,
                                            right: cx + lsz * 0.5,
                                            bottom: cy + lsz * 0.5,
                                        };
                                        c.draw_brand_circle(lr);
                                        if pressed {
                                            c.fill_circle(cx, cy, lsz * 0.5, 0x000000, 0.14);
                                        }
                                    }
                                    QuickBarAction::ScreenshotTranslate => {
                                        // Hero 1-click accent-tinted pill button
                                        if pressed || ht > 0.01 {
                                            let base = if pressed {
                                                pal.accent_press
                                            } else {
                                                blend_rgb(pal.accent, pal.accent_hover, ht)
                                            };
                                            let rest_tint = if pal.dark { 0.22 } else { 0.14 };
                                            let solid_a = if pressed { 0.96 } else { ht * 0.96 };
                                            if !pressed && ht < 0.99 {
                                                c.fill_round_rect(
                                                    r,
                                                    btn_rad,
                                                    pal.accent,
                                                    rest_tint * (1.0 - ht),
                                                );
                                            }
                                            c.fill_round_rect_vgrad(
                                                r,
                                                btn_rad,
                                                lighten_rgb(base, 0.08),
                                                darken_rgb(base, 0.06),
                                                solid_a,
                                            );
                                        } else {
                                            c.fill_round_rect(
                                                r,
                                                btn_rad,
                                                pal.accent,
                                                if pal.dark { 0.22 } else { 0.14 },
                                            );
                                            c.stroke_round_rect(
                                                r,
                                                btn_rad,
                                                pal.accent,
                                                if pal.dark { 0.36 } else { 0.26 },
                                                1.0,
                                            );
                                        }
                                        let icon_rgb = if pressed || ht > 0.38 {
                                            0xFFFFFF
                                        } else {
                                            pal.accent_text
                                        };
                                        let isz = 16.0 * sc;
                                        let ir = D2D_RECT_F {
                                            left: cx - isz * 0.5,
                                            top: cy - isz * 0.5,
                                            right: cx + isz * 0.5,
                                            bottom: cy + isz * 0.5,
                                        };
                                        c.draw_icon(IconKind::Screenshot, ir, icon_rgb);
                                    }
                                    QuickBarAction::OcrFormula
                                    | QuickBarAction::PinScreenshot
                                    | QuickBarAction::Spotlight => {
                                        if pressed {
                                            c.fill_round_rect(
                                                r,
                                                btn_rad,
                                                if pal.dark { 0xFFFFFF } else { 0x000000 },
                                                if pal.dark { 0.16 } else { 0.10 },
                                            );
                                        } else if ht > 0.01 {
                                            c.fill_round_rect(
                                                r,
                                                btn_rad,
                                                if pal.dark { 0xFFFFFF } else { 0x000000 },
                                                ht * if pal.dark { 0.11 } else { 0.065 },
                                            );
                                        }
                                        let rest_fg = blend_rgb(pal.muted, pal.ink, 0.72);
                                        let fg = if pressed {
                                            pal.accent_text
                                        } else {
                                            blend_rgb(rest_fg, pal.accent_text, ht)
                                        };
                                        let kind = match slot.action {
                                            QuickBarAction::OcrFormula => IconKind::Formula,
                                            QuickBarAction::PinScreenshot => IconKind::Pin,
                                            QuickBarAction::Spotlight => IconKind::Zap,
                                            _ => IconKind::Brand,
                                        };
                                        let isz = 15.5 * sc;
                                        let ir = D2D_RECT_F {
                                            left: cx - isz * 0.5,
                                            top: cy - isz * 0.5,
                                            right: cx + isz * 0.5,
                                            bottom: cy + isz * 0.5,
                                        };
                                        c.draw_icon(kind, ir, fg);
                                    }
                                }
                            }
                        }
                        c.pop_clip();
                    }
                }

                // 2. Draw single-sided glowing feather-blue half-pill ear when tucked to edge
                if ear_t > 0.02 {
                    let glow_rgb = if pal.dark { 0x0A84FF } else { 0x2563EB };
                    let top_rgb = if pal.dark { 0x339CFF } else { 0x3B82F6 };
                    let bot_rgb = if pal.dark { 0x0A84FF } else { 0x2563EB };
                    let ear_w = (local_body.right - local_body.left).max(2.0);
                    let ear_h = (local_body.bottom - local_body.top).max(2.0);
                    let thick = ear_w.min(ear_h);

                    // Compute outer-clipped bounding rect and shifted full-pill rect so the
                    // screen-touching edge stays 100% straight flush while the inner side
                    // forms a crisp rounded half-pill.
                    let (clip_glow, pill_rect) = match edge {
                        DockEdge::Left => (
                            D2D_RECT_F {
                                left: local_body.left,
                                top: 0.0,
                                right: w as f32,
                                bottom: h as f32,
                            },
                            D2D_RECT_F {
                                left: local_body.left - thick,
                                top: local_body.top,
                                right: local_body.right,
                                bottom: local_body.bottom,
                            },
                        ),
                        DockEdge::Right => (
                            D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: local_body.right,
                                bottom: h as f32,
                            },
                            D2D_RECT_F {
                                left: local_body.left,
                                top: local_body.top,
                                right: local_body.right + thick,
                                bottom: local_body.bottom,
                            },
                        ),
                        DockEdge::Top => (
                            D2D_RECT_F {
                                left: 0.0,
                                top: local_body.top,
                                right: w as f32,
                                bottom: h as f32,
                            },
                            D2D_RECT_F {
                                left: local_body.left,
                                top: local_body.top - thick,
                                right: local_body.right,
                                bottom: local_body.bottom,
                            },
                        ),
                        _ => (
                            D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: w as f32,
                                bottom: local_body.bottom,
                            },
                            D2D_RECT_F {
                                left: local_body.left,
                                top: local_body.top,
                                right: local_body.right,
                                bottom: local_body.bottom + thick,
                            },
                        ),
                    };

                    c.push_clip(clip_glow);
                    // Soft 2-tier feather-blue outer glow
                    let glow_boost = if hovered { 1.3 } else { 1.0 };
                    for (ex, a) in [(4.2 * sc, 0.14f32), (2.0 * sc, 0.26f32)] {
                        let gr = D2D_RECT_F {
                            left: pill_rect.left - ex,
                            top: pill_rect.top - ex,
                            right: pill_rect.right + ex,
                            bottom: pill_rect.bottom + ex,
                        };
                        c.fill_round_rect(
                            gr,
                            thick + ex,
                            glow_rgb,
                            (a * glow_boost * ear_t).min(0.45),
                        );
                    }
                    // Crisp half-pill body
                    c.fill_round_rect_vgrad(pill_rect, thick, top_rgb, bot_rgb, 0.93 * ear_t);
                    c.stroke_round_rect(pill_rect, thick, 0xFFFFFF, 0.28 * ear_t, 0.9);

                    // Subtle centered white specular grip bar inside the ear
                    let cx = (local_body.left + local_body.right) * 0.5;
                    let cy = (local_body.top + local_body.bottom) * 0.5;
                    let grip_thick = (1.6 * sc).max(1.2);
                    if matches!(edge, DockEdge::Left | DockEdge::Right) {
                        let half_len = (ear_h * 0.24).max(6.0 * sc);
                        c.draw_line(
                            cx,
                            cy - half_len,
                            cx,
                            cy + half_len,
                            0xFFFFFF,
                            0.68 * ear_t,
                            grip_thick,
                        );
                    } else {
                        let half_len = (ear_w * 0.24).max(6.0 * sc);
                        c.draw_line(
                            cx - half_len,
                            cy,
                            cx + half_len,
                            cy,
                            0xFFFFFF,
                            0.68 * ear_t,
                            grip_thick,
                        );
                    }
                    c.pop_clip();
                }
            },
        );
    }
}

// ---------------------------------------------------------------------------
// Public QuickBar Handle
// ---------------------------------------------------------------------------

pub struct QuickBar {
    hwnd: HWND,
    inner: Rc<RefCell<QuickBarInner>>,
}

impl Drop for QuickBar {
    fn drop(&mut self) {
        self.destroy();
    }
}

impl QuickBar {
    pub fn create<F: Fn(QuickBarEvent) + 'static>(
        palette: Palette,
        placement: QuickBarPlacement,
        enabled: bool,
        on_event: F,
    ) -> Result<Self, String> {
        register_quick_bar_classes();

        let monitors = all_monitors();
        let mon_idx = resolve_monitor_index(&monitors, &placement.monitor_id);
        let mon = monitors
            .get(mon_idx)
            .copied()
            .unwrap_or_else(fallback_monitor);
        let mut init_placement = placement;
        if init_placement.monitor_id.is_empty() {
            init_placement.monitor_id = monitor_identifier(&mon);
        }
        let init_bounds = compute_quick_bar_bounds(&monitors, &init_placement, false);
        let init_win = init_bounds.window_rect;

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                w!("BluefeatherQuickBar"),
                w!("蓝羽快捷栏"),
                WS_POPUP,
                init_win.left,
                init_win.top,
                (init_win.right - init_win.left).max(1),
                (init_win.bottom - init_win.top).max(1),
                None,
                None,
                hinst,
                None,
            )
            .map_err(|e| format!("CreateWindowExW(BluefeatherQuickBar) failed: {e}"))?
        };
        disable_dwm_frame_artifacts(hwnd);

        let tooltip = TooltipOverlay::create(hwnd);
        let init_opacity = if palette.dark {
            IDLE_OPACITY_DARK
        } else {
            IDLE_OPACITY_LIGHT
        };

        let inner = Rc::new(RefCell::new(QuickBarInner {
            hwnd,
            tooltip,
            surface: LayeredD2dSurface::new(),
            palette,
            placement: init_placement,
            dpi: mon.dpi.max(72),
            enabled,
            fullscreen_hidden: false,
            capture_hidden: false,
            visible: false,
            destroyed: false,
            edge_hidden: false,
            hovered: false,
            menu_open: false,
            hover_hit: None,
            pressed_hit: None,
            drag: None,
            target_bounds: init_bounds,
            win_spring: SpringRect::from_rect(init_bounds.window_rect),
            body_spring: SpringRect::from_rect(init_bounds.body_rect),
            cur_window_rect: init_bounds.window_rect,
            cur_body_rect: init_bounds.body_rect,
            opacity: init_opacity,
            ear_t: 0.0,
            btn_hover: [0.0; 5],
            anim_running: false,
            last_anim_tick: Instant::now(),
            tooltip_armed: false,
            logo_click_pending: false,
            on_event: Rc::new(on_event),
        }));

        QUICK_BARS.with(|map| {
            map.borrow_mut().insert(hwnd.0 as isize, Rc::clone(&inner));
        });

        {
            let mut st = inner.borrow_mut();
            if enabled {
                st.sync_visibility();
            } else {
                // Commit an initial transparent layered surface while hidden so DPI/size are primed.
                st.render_layered();
            }
        }

        Ok(Self { hwnd, inner })
    }

    pub fn set_enabled(&self, enabled: bool) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            if st.enabled != enabled {
                st.enabled = enabled;
                st.sync_visibility();
            }
        }
    }

    pub fn set_auto_hide(&self, auto_hide: bool) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            if st.placement.auto_hide == auto_hide {
                return;
            }
            st.placement.auto_hide = auto_hide;
            if !auto_hide {
                st.cancel_edge_timers();
                if st.edge_hidden {
                    st.edge_hidden = false;
                    st.recompute_target_bounds(true);
                }
            } else if !st.hovered {
                st.arm_edge_hide_timer();
            }
        }
    }

    pub fn set_collapsed(&self, collapsed: bool) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            if st.placement.collapsed == collapsed {
                return;
            }
            st.placement.collapsed = collapsed;
            st.edge_hidden = false;
            st.cancel_edge_timers();
            st.hide_tooltip();
            st.recompute_target_bounds(true);
        }
    }

    pub fn set_fullscreen_hidden(&self, hidden: bool) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            if st.fullscreen_hidden != hidden {
                st.fullscreen_hidden = hidden;
                st.sync_visibility();
            }
        }
    }

    /// Synchronously `SW_HIDE` before screenshot capture and restore cleanly afterward.
    pub fn set_capture_hidden(&self, hidden: bool) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            if st.capture_hidden != hidden {
                st.capture_hidden = hidden;
                st.sync_visibility();
            }
        }
    }

    pub fn set_theme(&self, palette: Palette) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            st.palette = palette;
            if !st.hovered && !st.target_bounds.is_ear {
                st.opacity = st.idle_opacity();
            }
            if st.should_be_visible() {
                st.render_layered();
            }
        }
    }

    pub fn reset_position(&self) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            st.placement = QuickBarPlacement::default();
            st.edge_hidden = false;
            st.cancel_edge_timers();
            st.hide_tooltip();
            st.recompute_target_bounds(true);
        }
    }

    pub fn placement(&self) -> QuickBarPlacement {
        self.inner
            .try_borrow()
            .map(|st| st.placement.clone())
            .unwrap_or_default()
    }

    pub fn is_visible(&self) -> bool {
        self.inner
            .try_borrow()
            .map(|st| {
                st.visible
                    && !st.destroyed
                    && !st.hwnd.0.is_null()
                    && unsafe { IsWindowVisible(st.hwnd).as_bool() }
            })
            .unwrap_or(false)
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.try_borrow().map(|st| st.enabled).unwrap_or(false)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn contains_hwnd(&self, hwnd: HWND) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        let Ok(st) = self.inner.try_borrow() else {
            return false;
        };
        if st.destroyed {
            return false;
        }
        let matches = |target: HWND| {
            !target.0.is_null() && (hwnd == target || (!root.0.is_null() && root == target))
        };
        matches(st.hwnd) || matches(st.tooltip.hwnd)
    }

    pub fn contains_point(&self, x: i32, y: i32) -> bool {
        let Ok(st) = self.inner.try_borrow() else {
            return false;
        };
        if !st.visible || st.destroyed || st.hwnd.0.is_null() {
            return false;
        }
        let pad = if st.target_bounds.is_ear { 4 } else { 2 };
        let r = st.cur_body_rect;
        x >= r.left - pad && x <= r.right + pad && y >= r.top - pad && y <= r.bottom + pad
    }

    pub fn destroy(&self) {
        let key = self.hwnd.0 as isize;
        let hwnd_to_destroy = if let Ok(mut st) = self.inner.try_borrow_mut() {
            if st.destroyed {
                HWND::default()
            } else {
                st.destroyed = true;
                st.visible = false;
                st.kill_all_timers();
                st.tooltip.destroy();
                st.surface.discard();
                let h = st.hwnd;
                st.hwnd = HWND::default();
                h
            }
        } else {
            HWND::default()
        };

        QUICK_BARS.with(|map| {
            if let Ok(mut m) = map.try_borrow_mut() {
                m.remove(&key);
            }
        });

        if !hwnd_to_destroy.0.is_null() {
            unsafe {
                if IsWindow(hwnd_to_destroy).as_bool() {
                    let _ = DestroyWindow(hwnd_to_destroy);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Win32 Class Registration, Context Menu & WndProcs
// ---------------------------------------------------------------------------

thread_local! {
    static QUICK_BARS: RefCell<HashMap<isize, Rc<RefCell<QuickBarInner>>>> =
        RefCell::new(HashMap::new());
}

static QUICK_BAR_CLASSES: OnceLock<()> = OnceLock::new();

fn register_quick_bar_classes() {
    QUICK_BAR_CLASSES.get_or_init(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc_main = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(quick_bar_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("BluefeatherQuickBar"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc_main);

        let wc_tip = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(quick_bar_tooltip_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("BluefeatherQuickBarTooltip"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc_tip);
    });
}

fn disable_dwm_frame_artifacts(hwnd: HWND) {
    set_window_border_color(hwnd, None);
    let corner: u32 = 1; // DWMWCP_DONOTROUND
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

fn create_tooltip_hwnd(owner: HWND) -> HWND {
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT,
            w!("BluefeatherQuickBarTooltip"),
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
        .unwrap_or_default()
    };
    if !hwnd.0.is_null() {
        disable_dwm_frame_artifacts(hwnd);
    }
    hwnd
}

fn quick_bar_rc(hwnd: HWND) -> Option<Rc<RefCell<QuickBarInner>>> {
    let key = hwnd.0 as isize;
    if key == 0 {
        return None;
    }
    QUICK_BARS.with(|map| {
        map.try_borrow()
            .ok()
            .and_then(|m| m.get(&key).cloned())
    })
}

fn emit_event(rc: &Rc<RefCell<QuickBarInner>>, event: QuickBarEvent) {
    let cb = rc.try_borrow().ok().map(|st| Rc::clone(&st.on_event));
    if let Some(cb) = cb {
        cb(event);
    }
}

fn show_context_menu(hwnd: HWND, auto_hide: bool, collapsed: bool) -> usize {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return 0;
        };
        let ah_flags = MF_STRING | if auto_hide { MF_CHECKED } else { MF_UNCHECKED };
        let col_flags = MF_STRING | if collapsed { MF_CHECKED } else { MF_UNCHECKED };

        let _ = AppendMenuW(menu, ah_flags, CMD_AUTO_HIDE, &HSTRING::from("贴边自动隐藏"));
        let _ = AppendMenuW(menu, col_flags, CMD_COLLAPSED, &HSTRING::from("折叠为悬浮球"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_RESET_POS,
            &HSTRING::from("重置到默认位置"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_OPEN_SETTINGS,
            &HSTRING::from("快捷键与外观设置…"),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_HIDE,
            &HSTRING::from("隐藏悬浮快捷栏"),
        );

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        cmd.0.max(0) as usize
    }
}

unsafe extern "system" fn quick_bar_tooltip_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn quick_bar_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE),
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            if let Some(rc) = quick_bar_rc(hwnd) {
                if let Ok(st) = rc.try_borrow() {
                    let sx = (lparam.0 & 0xFFFF) as i16 as i32;
                    let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let lx = (sx - st.cur_window_rect.left) as f32;
                    let ly = (sy - st.cur_window_rect.top) as f32;
                    if st.drag.is_some() || st.hit_test(lx, ly).is_some() {
                        return LRESULT(HTCLIENT as isize);
                    }
                    return LRESULT(HTTRANSPARENT as isize);
                }
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_SETCURSOR => {
            if let Some(rc) = quick_bar_rc(hwnd) {
                let use_hand = rc
                    .try_borrow()
                    .ok()
                    .map(|st| {
                        st.drag.is_none()
                            && matches!(
                                st.hover_hit,
                                Some(QuickBarHit::Button(_))
                                    | Some(QuickBarHit::CollapsedOrb)
                                    | Some(QuickBarHit::Ear)
                            )
                    })
                    .unwrap_or(false);
                let cur = if use_hand { IDC_HAND } else { IDC_ARROW };
                if let Ok(hcur) = LoadCursorW(None, cur) {
                    let _ = SetCursor(hcur);
                }
                return LRESULT(1);
            }
        }
        WM_MOUSEMOVE => {
            let lx = (lparam.0 & 0xFFFF) as i16 as f32;
            let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tme);

            if let Some(rc) = quick_bar_rc(hwnd) {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    let mut cur = POINT::default();
                    let _ = GetCursorPos(&mut cur);

                    // Active drag session?
                    if let Some(mut drag) = st.drag {
                        let thresh = (DRAG_THRESHOLD_DIP as f32 * (st.dpi as f32 / 96.0)).round()
                            as i32;
                        if !drag.started
                            && ((cur.x - drag.press_pt.x).abs() >= thresh
                                || (cur.y - drag.press_pt.y).abs() >= thresh)
                        {
                            drag.started = true;
                            st.pressed_hit = None;
                            st.logo_click_pending = false;
                            st.kill_timer(TIMER_LOGO_CLICK);
                            st.hide_tooltip();
                            st.cancel_edge_timers();
                            st.edge_hidden = false;
                            st.ear_t = 0.0;
                            st.kill_timer(TIMER_ANIM);
                            st.anim_running = false;
                        }
                        if drag.started {
                            let monitors = all_monitors();
                            let mon_idx = monitor_index_for_point(&monitors, cur);
                            let mon = monitors
                                .get(mon_idx)
                                .copied()
                                .unwrap_or_else(fallback_monitor);
                            st.dpi = mon.dpi.max(72);

                            let long_px = mon.px(QUICK_BAR_LONG_DIP).max(120);
                            let short_px = mon.px(QUICK_BAR_SHORT_DIP).max(28);
                            let orb_px = mon.px(QUICK_BAR_ORB_DIP).max(28);
                            let shadow_pad = mon.px(QUICK_BAR_SHADOW_PAD_DIP).max(4);
                            let margin = mon.px(QUICK_BAR_EDGE_MARGIN_DIP).max(4);
                            let exit_px = mon.px(QUICK_BAR_SNAP_EXIT_DIP);

                            let (bw, bh) = if st.placement.collapsed {
                                (orb_px, orb_px)
                            } else if drag.live_vertical {
                                (short_px, long_px)
                            } else {
                                (long_px, short_px)
                            };

                            let cand_left = (cur.x - drag.grab_offset_x)
                                .clamp(mon.work.left, (mon.work.right - bw).max(mon.work.left));
                            let cand_top = (cur.y - drag.grab_offset_y)
                                .clamp(mon.work.top, (mon.work.bottom - bh).max(mon.work.top));
                            let mut body = RECT {
                                left: cand_left,
                                top: cand_top,
                                right: cand_left + bw,
                                bottom: cand_top + bh,
                            };

                            let next_edge =
                                detect_snap_edge(&monitors, mon_idx, body, drag.live_edge);
                            let next_vertical =
                                !st.placement.collapsed && next_edge.is_vertical();

                            if next_vertical != drag.live_vertical {
                                let (nw, nh) = if next_vertical {
                                    (short_px, long_px)
                                } else {
                                    (long_px, short_px)
                                };
                                let nl = match next_edge {
                                    DockEdge::Left => mon.work.left + margin,
                                    DockEdge::Right => mon.work.right - margin - nw,
                                    _ => {
                                        // Leaving a vertical side edge -> keep clearly outside snap-exit
                                        // zone to prevent immediate re-snap oscillation.
                                        let centered = cur.x - nw / 2;
                                        match drag.live_edge {
                                            DockEdge::Left => centered
                                                .max(mon.work.left + exit_px + 4)
                                                .min((mon.work.right - nw).max(mon.work.left)),
                                            DockEdge::Right => centered
                                                .min(mon.work.right - exit_px - 4 - nw)
                                                .max(mon.work.left),
                                            _ => centered.clamp(
                                                mon.work.left,
                                                (mon.work.right - nw).max(mon.work.left),
                                            ),
                                        }
                                    }
                                };
                                let nt = (cur.y - nh / 2)
                                    .clamp(mon.work.top, (mon.work.bottom - nh).max(mon.work.top));
                                body = RECT {
                                    left: nl,
                                    top: nt,
                                    right: nl + nw,
                                    bottom: nt + nh,
                                };
                                drag.grab_offset_x = (cur.x - body.left).clamp(0, nw);
                                drag.grab_offset_y = (cur.y - body.top).clamp(0, nh);
                                drag.live_vertical = next_vertical;
                            }
                            drag.live_edge = next_edge;

                            let (rx, ry) = ratios_from_body(&mon, body);
                            st.placement.edge = next_edge;
                            st.placement.monitor_id = monitor_identifier(&mon);
                            st.placement.ratio_x = rx;
                            st.placement.ratio_y = ry;

                            let win = RECT {
                                left: body.left - shadow_pad,
                                top: body.top - shadow_pad,
                                right: body.right + shadow_pad,
                                bottom: body.bottom + shadow_pad,
                            };
                            st.target_bounds = QuickBarBounds {
                                window_rect: win,
                                body_rect: body,
                                vertical: next_vertical,
                                is_ear: false,
                            };
                            st.cur_window_rect = win;
                            st.cur_body_rect = body;
                            st.win_spring = SpringRect::from_rect(win);
                            st.body_spring = SpringRect::from_rect(body);
                            st.opacity = HOVER_OPACITY;
                            st.hovered = true;
                            st.drag = Some(drag);
                            st.render_layered();
                            return LRESULT(0);
                        }
                        st.drag = Some(drag);
                        return LRESULT(0);
                    }

                    // Normal hover tracking
                    let was_hovered = st.hovered;
                    let prev_hit = st.hover_hit;
                    st.hovered = true;
                    st.hover_hit = st.hit_test(lx, ly);

                    if st.target_bounds.is_ear {
                        // Start 90ms ear-peek timer to avoid accidental mouse sweep pops
                        if !was_hovered {
                            let _ = SetTimer(hwnd, TIMER_EAR_PEEK, EAR_PEEK_DELAY_MS, None);
                            st.start_anim();
                        }
                    } else {
                        st.kill_timer(TIMER_EDGE_HIDE);
                        if !was_hovered || prev_hit != st.hover_hit {
                            st.start_anim();
                            if prev_hit != st.hover_hit {
                                st.arm_tooltip();
                            }
                        }
                    }
                }
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            if let Some(rc) = quick_bar_rc(hwnd) {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    st.hovered = false;
                    st.hover_hit = None;
                    st.hide_tooltip();
                    st.kill_timer(TIMER_EAR_PEEK);
                    if st.drag.is_none() {
                        st.start_anim();
                        st.arm_edge_hide_timer();
                    }
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let lx = (lparam.0 & 0xFFFF) as i16 as f32;
            let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut cur = POINT::default();
            let _ = GetCursorPos(&mut cur);

            let capture = if let Some(rc) = quick_bar_rc(hwnd) {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    st.hide_tooltip();
                    st.kill_timer(TIMER_EDGE_HIDE);
                    let hit = st.hit_test(lx, ly);
                    st.pressed_hit = hit;
                    if hit.is_some() {
                        let grab_offset_x = cur.x - st.cur_body_rect.left;
                        let grab_offset_y = cur.y - st.cur_body_rect.top;
                        st.drag = Some(DragSession {
                            press_pt: cur,
                            grab_offset_x,
                            grab_offset_y,
                            started: false,
                            live_vertical: st.target_bounds.vertical,
                            live_edge: st.placement.edge,
                        });
                        st.render_layered();
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if capture {
                SetCapture(hwnd);
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let lx = (lparam.0 & 0xFFFF) as i16 as f32;
            let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let Some(rc) = quick_bar_rc(hwnd) else {
                return LRESULT(0);
            };
            let _ = ReleaseCapture();

            let event_to_emit = if let Ok(mut st) = rc.try_borrow_mut() {
                let drag = st.drag.take();
                let pressed = st.pressed_hit.take();
                if drag.is_some_and(|d| d.started) {
                    // Finalize snapped/clamped placement and glide smoothly into settled margin
                    st.recompute_target_bounds(true);
                    Some(QuickBarEvent::PlacementChanged(st.placement.clone()))
                } else {
                    let hit = st.hit_test(lx, ly);
                    if st.target_bounds.is_ear {
                        // Direct click on ear immediately springs full bar out
                        st.cancel_edge_timers();
                        st.edge_hidden = false;
                        st.recompute_target_bounds(true);
                        None
                    } else if pressed.is_some() && pressed == hit {
                        match hit.unwrap() {
                            QuickBarHit::CollapsedOrb => {
                                st.placement.collapsed = false;
                                st.hide_tooltip();
                                st.recompute_target_bounds(true);
                                Some(QuickBarEvent::PlacementChanged(st.placement.clone()))
                            }
                            QuickBarHit::Button(QuickBarAction::OpenMain) => {
                                // Brief double-click disambiguation for Logo handle only
                                st.logo_click_pending = true;
                                let _ =
                                    SetTimer(hwnd, TIMER_LOGO_CLICK, LOGO_SINGLE_CLICK_DELAY_MS, None);
                                st.render_layered();
                                None
                            }
                            QuickBarHit::Button(act) => {
                                st.render_layered();
                                Some(QuickBarEvent::Action(act))
                            }
                            QuickBarHit::Ear | QuickBarHit::BodyBg => {
                                st.render_layered();
                                None
                            }
                        }
                    } else {
                        st.render_layered();
                        None
                    }
                }
            } else {
                None
            };

            if let Some(ev) = event_to_emit {
                emit_event(&rc, ev);
            }
            return LRESULT(0);
        }
        WM_LBUTTONDBLCLK => {
            let lx = (lparam.0 & 0xFFFF) as i16 as f32;
            let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let Some(rc) = quick_bar_rc(hwnd) else {
                return LRESULT(0);
            };
            let placement_ev = if let Ok(mut st) = rc.try_borrow_mut() {
                st.kill_timer(TIMER_LOGO_CLICK);
                st.logo_click_pending = false;
                st.pressed_hit = None;
                st.drag = None;
                let hit = st.hit_test(lx, ly);
                if matches!(
                    hit,
                    Some(QuickBarHit::Button(QuickBarAction::OpenMain))
                        | Some(QuickBarHit::CollapsedOrb)
                ) {
                    st.placement.collapsed = !st.placement.collapsed;
                    st.edge_hidden = false;
                    st.cancel_edge_timers();
                    st.hide_tooltip();
                    st.recompute_target_bounds(true);
                    Some(QuickBarEvent::PlacementChanged(st.placement.clone()))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(ev) = placement_ev {
                emit_event(&rc, ev);
            }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            if let Some(rc) = quick_bar_rc(hwnd) {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    let had = st.drag.take().is_some() || st.pressed_hit.take().is_some();
                    if had && st.should_be_visible() {
                        st.render_layered();
                    }
                }
            }
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            let Some(rc) = quick_bar_rc(hwnd) else {
                return LRESULT(0);
            };
            let (auto_hide, collapsed) = {
                let Ok(mut st) = rc.try_borrow_mut() else {
                    return LRESULT(0);
                };
                st.hide_tooltip();
                st.cancel_edge_timers();
                st.menu_open = true;
                (st.placement.auto_hide, st.placement.collapsed)
            };

            // RefCell borrow dropped BEFORE modal TrackPopupMenuEx loop!
            let cmd = show_context_menu(hwnd, auto_hide, collapsed);

            let event_to_emit = if let Ok(mut st) = rc.try_borrow_mut() {
                st.menu_open = false;
                match cmd {
                    CMD_AUTO_HIDE => {
                        st.placement.auto_hide = !st.placement.auto_hide;
                        if !st.placement.auto_hide && st.edge_hidden {
                            st.edge_hidden = false;
                            st.recompute_target_bounds(true);
                        } else if st.placement.auto_hide && !st.hovered {
                            st.arm_edge_hide_timer();
                        }
                        if !st.hovered && st.should_be_visible() {
                            st.start_anim();
                        }
                        Some(QuickBarEvent::PlacementChanged(st.placement.clone()))
                    }
                    CMD_COLLAPSED => {
                        st.placement.collapsed = !st.placement.collapsed;
                        st.edge_hidden = false;
                        st.cancel_edge_timers();
                        st.recompute_target_bounds(true);
                        Some(QuickBarEvent::PlacementChanged(st.placement.clone()))
                    }
                    CMD_RESET_POS => {
                        st.placement = QuickBarPlacement::default();
                        st.edge_hidden = false;
                        st.cancel_edge_timers();
                        st.recompute_target_bounds(true);
                        Some(QuickBarEvent::PlacementChanged(st.placement.clone()))
                    }
                    CMD_OPEN_SETTINGS => Some(QuickBarEvent::OpenSettings),
                    CMD_HIDE => {
                        st.enabled = false;
                        st.sync_visibility();
                        Some(QuickBarEvent::HideRequested)
                    }
                    _ => {
                        if !st.hovered {
                            st.start_anim();
                            st.arm_edge_hide_timer();
                        }
                        None
                    }
                }
            } else {
                None
            };

            if let Some(ev) = event_to_emit {
                emit_event(&rc, ev);
            }
            return LRESULT(0);
        }
        WM_TIMER => {
            let Some(rc) = quick_bar_rc(hwnd) else {
                return LRESULT(0);
            };
            match wparam.0 {
                TIMER_ANIM => {
                    if let Ok(mut st) = rc.try_borrow_mut() {
                        st.step_animation();
                    }
                }
                TIMER_EDGE_HIDE => {
                    if let Ok(mut st) = rc.try_borrow_mut() {
                        st.kill_timer(TIMER_EDGE_HIDE);
                        if st.should_be_visible()
                            && st.placement.auto_hide
                            && !st.hovered
                            && !st.menu_open
                            && st.drag.is_none()
                        {
                            st.edge_hidden = true;
                            st.hide_tooltip();
                            st.recompute_target_bounds(true);
                        }
                    }
                }
                TIMER_EAR_PEEK => {
                    if let Ok(mut st) = rc.try_borrow_mut() {
                        st.kill_timer(TIMER_EAR_PEEK);
                        if st.should_be_visible() && st.hovered && st.edge_hidden {
                            st.edge_hidden = false;
                            st.recompute_target_bounds(true);
                        }
                    }
                }
                TIMER_TOOLTIP => {
                    if let Ok(mut st) = rc.try_borrow_mut() {
                        st.show_active_tooltip();
                    }
                }
                TIMER_LOGO_CLICK => {
                    let fire = if let Ok(mut st) = rc.try_borrow_mut() {
                        st.kill_timer(TIMER_LOGO_CLICK);
                        let pending = st.logo_click_pending;
                        st.logo_click_pending = false;
                        pending && !st.destroyed
                    } else {
                        false
                    };
                    if fire {
                        emit_event(&rc, QuickBarEvent::Action(QuickBarAction::OpenMain));
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            if let Some(rc) = quick_bar_rc(hwnd) {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    let new_dpi = ((wparam.0 >> 16) & 0xFFFF) as u32;
                    st.dpi = if new_dpi >= 72 {
                        new_dpi
                    } else {
                        window_dpi(hwnd)
                    };
                    st.surface.discard();
                    st.tooltip.surface.discard();
                    st.recompute_target_bounds(false);
                }
            }
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE => {
            if let Some(rc) = quick_bar_rc(hwnd) {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    st.hide_tooltip();
                    st.recompute_target_bounds(false);
                }
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            let key = hwnd.0 as isize;
            QUICK_BARS.with(|map| {
                if let Ok(mut m) = map.try_borrow_mut() {
                    if let Some(rc) = m.remove(&key) {
                        if let Ok(mut st) = rc.try_borrow_mut() {
                            st.destroyed = true;
                            st.visible = false;
                            st.surface.discard();
                            st.tooltip.surface.discard();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
