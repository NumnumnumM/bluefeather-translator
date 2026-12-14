//! 方案 A · 晴空流体 (Fluent Mica) floating selection popup:
//! - Stage 1 (`Badge`): Non-activating crisp Direct2D Bluefeather hover trigger icon
//! - Stage 2 (`Card`): Elevated Fluent card with header (Pin / Original / Copy / Close),
//!   animated progress bar during OCR/streaming, seamless RichEdit result & collapsible
//!   original box, contextual footer chips (校正原文 / 词卡 / 对照 / 收藏 / 朗读),
//!   and smooth bottom-right & top-left drag resize grips.

use crate::core::config::DisplaySettings;
use crate::core::document::format_popup_rich;
use crate::core::languages::{is_word, language_label, TARGET_LANGUAGES};
use crate::core::prompt::POLISH_CHOICES;
use crate::core::rich_text::RichText;
use crate::core::word_card::{
    extract_drill_chips, format_word_card_plain_copy, format_word_card_rich, DrillChip,
    DrillChipKind, WordCardData,
};
use crate::platform::theme::{
    decorate_window, monitor_at, scale_px, set_window_border_color, MonitorMetrics,
};
use crate::ui::d2d::{
    compute_tooltip_rect, pos_badge_colors, BtnStyle, Canvas, D2dSurface, HitBox, IconKind,
};
use crate::ui::palette::Palette;
use crate::ui::richedit::{handle_request_resize_notify, RichEditBox, StreamRevealer};
use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use std::time::Instant;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, EndPaint, InvalidateRect, RedrawWindow, ScreenToClient,
    UpdateWindow, HDC, PAINTSTRUCT, RDW_ALLCHILDREN, RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetClientRect, GetCursorPos, GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible,
    KillTimer, LoadCursorW, RegisterClassExW, SetCursor, SetForegroundWindow,
    SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    TrackPopupMenuEx, GWL_EXSTYLE, HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_SIZENWSE,
    LWA_ALPHA, MF_CHECKED, MF_SEPARATOR, MF_STRING, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_HIDE, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_TOPALIGN, WM_CAPTURECHANGED,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_NOTIFY, WM_PAINT,
    WM_PRINTCLIENT, WM_SETCURSOR, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CLIPCHILDREN, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const MA_NOACTIVATE: isize = 3;
const TIMER_ANIM: usize = 901;
const TIMER_FADE: usize = 902;
const TIMER_BADGE_HIDE: usize = 2;
const TIMER_TOOLTIP: usize = 3;
const BADGE_IDLE_INITIAL_MS: u32 = 4500;
const BADGE_IDLE_LEAVE_MS: u32 = 2500;
const TOOLTIP_DELAY_MS: u32 = 400;
const POPUP_FADE_SECS: f32 = 0.11;

/// Natural angular frequency (rad/s) for critically damped popup height/width elongation.
/// Settles ~98% in ~240ms with silky ease-in/out acceleration and mathematically zero overshoot.
const BOUNDS_SPRING_OMEGA: f32 = 22.0;

#[derive(Debug, Clone, Copy)]
struct SpringAxis {
    pos: f32,
    vel: f32,
}

impl SpringAxis {
    fn new(pos: f32) -> Self {
        Self { pos, vel: 0.0 }
    }

    /// Exact analytical step of a critically damped spring (`x'' + 2ω x' + ω² (x - target) = 0`)
    /// with forward velocity clamping so arbitrary mid-flight retargeting never overshoots.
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

/// Critically damped spring animating `(left, top, width, height)` in float space so
/// window elongation never suffers integer stair-stepping or ±1px height jitter.
#[derive(Debug, Clone, Copy)]
struct SpringBounds {
    left: SpringAxis,
    top: SpringAxis,
    width: SpringAxis,
    height: SpringAxis,
}

impl SpringBounds {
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
        let m_l = self.left.step(target.left as f32, dt, omega);
        let m_t = self.top.step(target.top as f32, dt, omega);
        let m_w = self.width.step(tw, dt, omega);
        let m_h = self.height.step(th, dt, omega);
        let moving = m_l || m_t || m_w || m_h;
        let rect = if moving {
            self.current_rect()
        } else {
            target
        };
        (rect, moving)
    }
}

/// Commit parent Direct2D canvas + child RichEdit synchronously in one message turn
/// so DWM never composites a half-resized frame with an unpainted bottom edge.
/// Must be called ONLY after any `POPUP_INST` borrow has been dropped.
fn sync_redraw_popup(hwnd: HWND) {
    unsafe {
        if !hwnd.0.is_null() && IsWindow(hwnd).as_bool() && IsWindowVisible(hwnd).as_bool() {
            let _ = RedrawWindow(
                hwnd,
                None,
                None,
                RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN,
            );
        }
    }
}

/// Default logical width (at 96 DPI) of a standard translation SelectionPopup card.
pub const POPUP_CARD_BASE_W: i32 = 436;

/// Safe minimum logical width (at 96 DPI) for a SelectionPopup card so header action
/// pills (including `"已复制"` and target language pill) never collide with the heading
/// or collapse the draggable header area to 0px.
pub const POPUP_CARD_MIN_W: i32 = 340;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PopupAction {
    TriggerTranslate,
    ChangeTarget(String),
    Copy,
    CopySource,
    Close,
    Cancel,
    EditSource,
    WordCard,
    BackToTranslation,
    WordCardDeep,
    WordCardRefresh,
    WordCardDrill(String),
    WordCardBack,
    SpeakText(String),
    AlignedReading,
    ToggleFavourite,
    ToggleSpeech,
    CompareReview,
    Polish(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupHit {
    Badge,
    TargetLang,
    Pin,
    Original,
    Copy,
    CopySource,
    Close,
    Cancel,
    EditSource,
    WordCard,
    BackToTranslation,
    WordCardDeep,
    WordCardRefresh,
    WordCardBack,
    WordSpeakHead,
    WordSpeakExample,
    DrillChip(u8),
    Aligned,
    Favourite,
    Speech,
    Compare,
    Polish,
    MoreMenu,
    GripBR,
    GripTL,
    DragHeader,
    ResultScroll,
    OrigScroll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupMode {
    Hidden,
    Badge,
    Card,
}

struct PopupInner {
    hwnd: HWND,
    tooltip_hwnd: HWND,
    surface: D2dSurface,
    result_box: RichEditBox,
    orig_box: RichEditBox,
    palette: Palette,
    display: DisplaySettings,
    dpi: u32,
    monitor: MonitorMetrics,
    mode: PopupMode,
    anchor: POINT,
    pub source_hwnd: isize,
    pub dismiss_on_focus_loss: bool,
    pub pinned: bool,
    show_original: bool,
    pub selection: RichText,
    pub result: RichText,
    heading: String,
    status: String,
    status_error: bool,
    result_is_error: bool,
    running: bool,
    anim_start: Instant,
    fade_start: Option<Instant>,
    latency_badge: String,
    target_code: String,
    recent_target_languages: Vec<String>,
    copy_feedback: bool,
    source_copied_feedback: bool,
    menu_open: bool,
    is_screenshot: bool,
    is_word_card: bool,
    word_card_can_back: bool,
    word_card_deep_loading: bool,
    word_card_raw: String,
    word_card_data: Option<WordCardData>,
    word_card_drill_chips: Vec<DrillChip>,
    has_segments: bool,
    is_favourite: bool,
    speaking: bool,
    manual_bounds: Option<RECT>,
    auto_orig_box_h: i32,
    revealer: StreamRevealer,
    last_anim_tick: Option<Instant>,
    anim_running: bool,
    anim_spring: Option<SpringBounds>,
    last_applied_bounds: Option<RECT>,
    target_bounds: Option<RECT>,
    bounds_gliding: bool,
    drag_kind: Option<(PopupHit, POINT, RECT)>,
    res_scroll_track: Option<D2D_RECT_F>,
    orig_scroll_track: Option<D2D_RECT_F>,
    overflow_chips: Vec<PopupHit>,
    hits: Vec<HitBox<PopupHit>>,
    hover: Option<PopupHit>,
    pressed: Option<PopupHit>,
    tooltip_ready: bool,
    on_action: Option<Box<dyn Fn(PopupAction)>>,
}

struct PopupTooltipState {
    hwnd: HWND,
    surface: D2dSurface,
    text: String,
    palette: Palette,
    dpi: u32,
    visible: bool,
}

impl PopupTooltipState {
    fn paint(&mut self, hdc: HDC) {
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
        let text = self.text.clone();
        self.surface.paint_hdc(hdc, |c: &mut Canvas<'_>| {
            c.clear(pal.card);
            let inner = D2D_RECT_F {
                left: 0.5,
                top: 0.5,
                right: (w - 0.5).max(1.0),
                bottom: (h - 0.5).max(1.0),
            };
            c.stroke_round_rect(
                inner,
                5.0 * sc,
                if pal.dark { 0xFFFFFF } else { 0x000000 },
                if pal.dark { 0.14 } else { 0.10 },
                1.0,
            );
            c.draw_text(
                &text,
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
    static POPUP_INST: RefCell<Option<PopupInner>> = const { RefCell::new(None) };
    static POPUP_TOOLTIP: RefCell<Option<PopupTooltipState>> = const { RefCell::new(None) };
    static PLACING_POPUP: Cell<bool> = const { Cell::new(false) };
    static PENDING_DPI_DISCARD: Cell<bool> = const { Cell::new(false) };
}

struct PlacingGuard(bool);

impl PlacingGuard {
    fn enter() -> Self {
        let prev = PLACING_POPUP.with(|f| f.replace(true));
        Self(prev)
    }
}

impl Drop for PlacingGuard {
    fn drop(&mut self) {
        PLACING_POPUP.with(|f| f.set(self.0));
    }
}

static POPUP_CLASS: OnceLock<()> = OnceLock::new();
static POPUP_TOOLTIP_CLASS: OnceLock<()> = OnceLock::new();

fn create_popup_tooltip_window(owner: HWND, palette: Palette, dpi: u32) -> HWND {
    POPUP_TOOLTIP_CLASS.get_or_init(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(popup_tooltip_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("BluefeatherPopupTooltip"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    });

    // Clean up any stale tooltip window from an un-destroyed previous instance.
    let stale_hwnd = POPUP_TOOLTIP.with(|c| {
        c.try_borrow_mut()
            .ok()
            .and_then(|mut b| b.take())
            .map(|mut old| {
                old.surface.discard();
                old.hwnd
            })
    });
    if let Some(old_h) = stale_hwnd {
        unsafe {
            if !old_h.0.is_null() && IsWindow(old_h).as_bool() {
                let _ = DestroyWindow(old_h);
            }
        }
    }

    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            w!("BluefeatherPopupTooltip"),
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
        POPUP_TOOLTIP.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                *b = Some(PopupTooltipState {
                    hwnd,
                    surface: D2dSurface::new(hwnd),
                    text: String::new(),
                    palette,
                    dpi,
                    visible: false,
                });
            }
        });
    }
    hwnd
}

unsafe extern "system" fn popup_tooltip_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE),
        WM_NOTIFY => {
            if handle_request_resize_notify(lparam) {
                return LRESULT(0);
            }
        }
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => return LRESULT(1),
        WM_DPICHANGED => {
            POPUP_TOOLTIP.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(t) = b.as_mut() {
                        if t.hwnd == hwnd {
                            t.surface.discard();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            POPUP_TOOLTIP.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(t) = b.as_mut() {
                        if t.hwnd == hwnd {
                            t.surface.resize(w, h);
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_PRINTCLIENT => {
            let hdc = HDC(wparam.0 as _);
            if !hdc.0.is_null() {
                POPUP_TOOLTIP.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(t) = b.as_mut() {
                            if t.hwnd == hwnd {
                                t.paint(hdc);
                            }
                        }
                    }
                });
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            POPUP_TOOLTIP.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(t) = b.as_mut() {
                        if t.hwnd == hwnd {
                            t.paint(hdc);
                        }
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_DESTROY => {
            POPUP_TOOLTIP.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if b.as_ref().is_some_and(|t| t.hwnd == hwnd) {
                        if let Some(mut old) = b.take() {
                            old.surface.discard();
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

pub struct SelectionPopup {
    hwnd: HWND,
}

impl SelectionPopup {
    pub fn create<F>(palette: Palette, display: DisplaySettings, on_action: F) -> Result<Self, String>
    where
        F: Fn(PopupAction) + 'static,
    {
        POPUP_CLASS.get_or_init(|| unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(popup_wnd_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("BluefeatherSelectionPopup"),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });

        let mon = monitor_at(0, 0);
        let init_sz = scale_px(display.button_px(), mon.dpi).max(1);
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("BluefeatherSelectionPopup"),
                w!("划词翻译浮窗"),
                WS_POPUP | WS_CLIPCHILDREN,
                mon.work.left,
                mon.work.top,
                init_sz,
                init_sz,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .map_err(|_| "无法创建划词浮窗。".to_string())?
        };
        let result_box = RichEditBox::create_with_scrollbar(
            hwnd,
            201,
            true,
            palette.card,
            palette.ink,
            &display.font_family,
            display.font_size,
            display.spacing,
            false,
        )?;
        let orig_box = RichEditBox::create_with_scrollbar(
            hwnd,
            202,
            true,
            palette.subtle,
            palette.muted,
            &display.font_family,
            (display.font_size - 1).max(9),
            (display.spacing / 2).clamp(0, 12),
            false,
        )?;
        result_box.set_visible(false);
        orig_box.set_visible(false);
        let tooltip_hwnd = create_popup_tooltip_window(hwnd, palette, mon.dpi);

        let inner = PopupInner {
            hwnd,
            tooltip_hwnd,
            surface: D2dSurface::new(hwnd),
            result_box,
            orig_box,
            palette,
            display,
            dpi: mon.dpi,
            monitor: mon,
            mode: PopupMode::Hidden,
            anchor: POINT { x: 0, y: 0 },
            source_hwnd: 0,
            dismiss_on_focus_loss: true,
            pinned: false,
            show_original: false,
            selection: RichText::default(),
            result: RichText::default(),
            heading: "译文".into(),
            status: String::new(),
            status_error: false,
            result_is_error: false,
            running: false,
            anim_start: Instant::now(),
            fade_start: None,
            latency_badge: String::new(),
            target_code: "auto".into(),
            recent_target_languages: Vec::new(),
            copy_feedback: false,
            source_copied_feedback: false,
            menu_open: false,
            is_screenshot: false,
            is_word_card: false,
            word_card_can_back: false,
            word_card_deep_loading: false,
            word_card_raw: String::new(),
            word_card_data: None,
            word_card_drill_chips: Vec::new(),
            has_segments: false,
            is_favourite: false,
            speaking: false,
            manual_bounds: None,
            auto_orig_box_h: 0,
            revealer: StreamRevealer::new(),
            last_anim_tick: None,
            anim_running: false,
            anim_spring: None,
            last_applied_bounds: None,
            target_bounds: None,
            bounds_gliding: false,
            drag_kind: None,
            res_scroll_track: None,
            orig_scroll_track: None,
            overflow_chips: Vec::new(),
            hits: Vec::new(),
            hover: None,
            pressed: None,
            tooltip_ready: false,
            on_action: Some(Box::new(on_action)),
        };
        POPUP_INST.with(|c| *c.borrow_mut() = Some(inner));
        Ok(Self { hwnd })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn tooltip_hwnd(&self) -> HWND {
        POPUP_INST.with(|c| {
            c.try_borrow()
                .ok()
                .and_then(|b| b.as_ref().map(|p| p.tooltip_hwnd))
                .unwrap_or_default()
        })
    }

    pub fn is_visible(&self) -> bool {
        POPUP_INST.with(|c| {
            c.borrow()
                .as_ref()
                .is_some_and(|p| p.mode != PopupMode::Hidden)
        })
    }

    pub fn is_pinned(&self) -> bool {
        POPUP_INST.with(|c| c.borrow().as_ref().is_some_and(|p| p.pinned))
    }

    pub fn source_hwnd(&self) -> isize {
        POPUP_INST.with(|c| c.borrow().as_ref().map_or(0, |p| p.source_hwnd))
    }

    pub fn dismiss_on_focus_loss(&self) -> bool {
        POPUP_INST.with(|c| {
            c.borrow()
                .as_ref()
                .is_some_and(|p| p.dismiss_on_focus_loss)
        })
    }

    pub fn is_dragging(&self) -> bool {
        POPUP_INST.with(|c| {
            c.borrow()
                .as_ref()
                .is_some_and(|p| p.drag_kind.is_some() || p.menu_open)
        })
    }

    pub fn set_target_code(&self, code: &str) {
        POPUP_INST.with(|c| {
            if let Some(p) = c.borrow_mut().as_mut() {
                p.target_code = code.to_string();
                p.repaint();
            }
        });
    }

    pub fn target_code(&self) -> String {
        POPUP_INST.with(|c| {
            c.borrow()
                .as_ref()
                .map(|p| p.target_code.clone())
                .unwrap_or_else(|| "auto".into())
        })
    }

    pub fn set_recent_target_languages(&self, recent: Vec<String>) {
        POPUP_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(p) = b.as_mut() {
                    p.recent_target_languages = recent;
                }
            }
        });
    }

    pub fn set_source_copied_feedback(&self, active: bool) {
        POPUP_INST.with(|c| {
            if let Some(p) = c.borrow_mut().as_mut() {
                p.source_copied_feedback = active;
                p.repaint();
            }
        });
    }

    pub fn contains_point(&self, x: i32, y: i32) -> bool {
        if !self.is_visible() {
            return false;
        }
        let mut rc = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut rc) }.is_err() {
            return false;
        }
        x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
    }

    pub fn selection(&self) -> RichText {
        POPUP_INST.with(|c| {
            c.borrow()
                .as_ref()
                .map(|p| p.selection.clone())
                .unwrap_or_default()
        })
    }

    pub fn result(&self) -> RichText {
        POPUP_INST.with(|c| {
            c.borrow()
                .as_ref()
                .map(|p| {
                    if p.is_word_card && !p.word_card_raw.is_empty() {
                        RichText::plain(format_word_card_plain_copy(
                            &p.selection.text,
                            &p.word_card_raw,
                        ))
                    } else {
                        p.result.clone()
                    }
                })
                .unwrap_or_default()
        })
    }

    pub fn is_word_card(&self) -> bool {
        POPUP_INST.with(|c| c.borrow().as_ref().is_some_and(|p| p.is_word_card))
    }

    pub fn word_card_raw(&self) -> String {
        POPUP_INST.with(|c| {
            c.borrow()
                .as_ref()
                .map(|p| p.word_card_raw.clone())
                .unwrap_or_default()
        })
    }

    pub fn word_card_data(&self) -> Option<WordCardData> {
        POPUP_INST.with(|c| {
            c.borrow()
                .as_ref()
                .and_then(|p| p.word_card_data.clone())
        })
    }

    pub fn set_word_card_mode(&self, enabled: bool, can_back: bool) {
        let should_redraw = POPUP_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(p) = b.as_mut() {
                    p.is_word_card = enabled;
                    p.word_card_can_back = can_back;
                    p.word_card_deep_loading = false;
                    if !enabled {
                        p.word_card_raw.clear();
                        p.word_card_data = None;
                        p.word_card_drill_chips.clear();
                    } else if p.word_card_data.is_none() && !p.selection.text.trim().is_empty() {
                        p.word_card_data = Some(WordCardData {
                            headword: p.selection.text.trim().to_string(),
                            raw_fallback: true,
                            ..Default::default()
                        });
                    }
                    p.result_box.set_compact_spacing(enabled);
                    if p.mode == PopupMode::Card {
                        p.place_window();
                        return true;
                    }
                }
            }
            false
        });
        if should_redraw {
            sync_redraw_popup(self.hwnd);
        }
    }

    pub fn set_word_card_can_back(&self, can_back: bool) {
        POPUP_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(p) = b.as_mut() {
                    if p.word_card_can_back != can_back {
                        p.word_card_can_back = can_back;
                        p.repaint();
                    }
                }
            }
        });
    }

    pub fn set_word_card_deep_loading(&self, loading: bool, status: &str) {
        let should_redraw = POPUP_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(p) = b.as_mut() {
                    p.word_card_deep_loading = loading;
                    p.running = loading;
                    if loading {
                        p.anim_start = Instant::now();
                        p.status = status.to_string();
                        p.status_error = false;
                        p.start_anim();
                    } else {
                        p.stop_anim();
                        if !status.is_empty() {
                            p.status = status.to_string();
                        } else {
                            p.status.clear();
                        }
                    }
                    p.place_window();
                    return true;
                }
            }
            false
        });
        if should_redraw {
            sync_redraw_popup(self.hwnd);
        }
    }

    pub fn anchor(&self) -> POINT {
        POPUP_INST.with(|c| {
            c.borrow()
                .as_ref()
                .map_or(POINT::default(), |p| p.anchor)
        })
    }

    pub fn offer_badge(&self, text: RichText, source_hwnd: isize, x: i32, y: i32) {
        let should_redraw = POPUP_INST.with(|c| {
            let mut borrow = c.borrow_mut();
            let Some(p) = borrow.as_mut() else {
                return false;
            };
            p.reset_state();
            let _ = p.stop_fade_in();
            p.selection = text;
            p.source_hwnd = source_hwnd;
            p.anchor = POINT { x, y };
            p.monitor = monitor_at(x, y);
            p.dpi = p.monitor.dpi;
            p.mode = PopupMode::Badge;
            p.result_box.set_visible(false);
            p.orig_box.set_visible(false);
            p.place_window();
            p.start_badge_hide_timer(BADGE_IDLE_INITIAL_MS);
            true
        });
        if should_redraw {
            sync_redraw_popup(self.hwnd);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_card(
        &self,
        selection: RichText,
        source_hwnd: isize,
        x: i32,
        y: i32,
        heading: &str,
        status: &str,
        is_screenshot: bool,
        dismiss_on_focus_loss: bool,
    ) {
        let should_redraw = POPUP_INST.with(|c| {
            let mut borrow = c.borrow_mut();
            let Some(p) = borrow.as_mut() else {
                return false;
            };
            let was_card = p.mode == PopupMode::Card;
            p.stop_anim();
            p.stop_badge_hide_timer();
            p.hide_tooltip();
            p.overflow_chips.clear();
            p.selection = selection;
            p.source_hwnd = source_hwnd;
            p.anchor = POINT { x, y };
            p.monitor = monitor_at(x, y);
            p.dpi = p.monitor.dpi;
            p.mode = PopupMode::Card;
            p.heading = heading.to_string();
            p.status = status.to_string();
            p.status_error = false;
            p.result_is_error = false;
            p.running = true;
            p.anim_start = Instant::now();
            p.result = RichText::default();
            p.latency_badge.clear();
            p.copy_feedback = false;
            p.source_copied_feedback = false;
            p.is_screenshot = is_screenshot;
            p.is_word_card = false;
            p.word_card_deep_loading = false;
            p.word_card_raw.clear();
            p.word_card_data = None;
            p.word_card_drill_chips.clear();
            p.has_segments = false;
            p.is_favourite = false;
            p.speaking = false;
            p.dismiss_on_focus_loss = dismiss_on_focus_loss;
            p.show_original = false;
            p.manual_bounds = None;
            p.revealer.reset();
            p.result_box.clear_fade();
            p.anim_spring = None;
            p.last_applied_bounds = None;
            p.target_bounds = None;
            p.bounds_gliding = false;
            p.result_box.set_compact_spacing(false);
            p.sync_editors();
            p.result_box.set_text_color(p.palette.muted);
            p.result_box.set_plain(status);
            p.result_box.set_visible(true);
            p.orig_box.set_visible(false);
            if !was_card {
                p.start_fade_in();
            }
            p.start_anim();
            p.place_window();
            true
        });
        if should_redraw {
            sync_redraw_popup(self.hwnd);
        }
    }

    pub fn update_waiting(&self, status: &str) {
        POPUP_INST.with(|c| {
            let mut borrow = c.borrow_mut();
            let Some(p) = borrow.as_mut() else { return };
            p.status = status.to_string();
            if p.result.text.is_empty() {
                p.result_box.set_plain(status);
            }
            p.repaint();
        });
    }

    pub fn update_progress(&self, partial: &RichText, status: &str) {
        POPUP_INST.with(|c| {
            let mut borrow = c.borrow_mut();
            let Some(p) = borrow.as_mut() else { return };
            p.status = status.to_string();
            p.status_error = false;
            p.result_is_error = false;
            let formatted = if p.is_word_card {
                p.word_card_raw = partial.text.clone();
                let (data, formatted) =
                    format_word_card_rich(&p.selection.text, &partial.text, false, true);
                p.word_card_data = Some(data);
                p.result = formatted.clone();
                formatted
            } else {
                p.result = partial.clone();
                format_popup_rich(partial)
            };
            if !p.revealer.is_active() {
                p.result_box.set_text_color(p.palette.ink);
                p.result_box.set_plain("");
            } else {
                p.result_box.set_text_color(p.palette.ink);
            }
            p.revealer.push_partial(&formatted);
            let follow_bottom = !p.auto_fit_without_scroll();
            if let Some(first_slice) = p.revealer.advance(0.016) {
                p.result_box
                    .set_rich_text_animated(&first_slice, 0.0, follow_bottom);
            }
            p.update_stream_target_bounds();
            p.start_anim();
            p.repaint();
        });
    }

    pub fn complete(
        &self,
        result: &RichText,
        error: bool,
        latency_label: &str,
        has_segments: bool,
        heading_override: Option<&str>,
    ) {
        let should_sync_redraw = POPUP_INST.with(|c| {
            let mut borrow = c.borrow_mut();
            let Some(p) = borrow.as_mut() else {
                return false;
            };
            let was_streaming = p.revealer.is_active();
            p.running = false;
            p.word_card_deep_loading = false;
            if let Some(h) = heading_override {
                p.heading = h.to_string();
            }
            if error {
                p.revealer.reset();
                p.result_box.clear_fade();
                p.anim_spring = None;
                p.target_bounds = None;
                p.bounds_gliding = false;
                p.stop_anim();
                if p.result.text.is_empty() {
                    p.status.clear();
                    p.status_error = false;
                    p.result_is_error = true;
                    p.result_box.set_text_color(p.palette.error);
                    p.result_box.set_plain(&result.text);
                } else {
                    p.status = result.text.clone();
                    p.status_error = true;
                    p.result_is_error = false;
                }
                p.place_window();
                true
            } else {
                p.status.clear();
                p.status_error = false;
                p.result_is_error = false;
                p.latency_badge = latency_label.to_string();
                p.has_segments = has_segments;
                let formatted = if p.is_word_card {
                    p.word_card_raw = result.text.clone();
                    let (data, formatted) =
                        format_word_card_rich(&p.selection.text, &result.text, false, false);
                    p.word_card_drill_chips = extract_drill_chips(&data);
                    p.word_card_data = Some(data);
                    p.result = formatted.clone();
                    formatted
                } else {
                    p.result = result.clone();
                    format_popup_rich(result)
                };
                if !was_streaming {
                    // Replace "正在翻译…" placeholder cleanly before fading in the final result
                    p.result_box.set_text_color(p.palette.ink);
                    p.result_box.set_plain("");
                } else {
                    p.result_box.set_text_color(p.palette.ink);
                }
                p.revealer.finish(&formatted);
                let stagger = if was_streaming { 14.0 } else { 10.0 };
                p.result_box.set_rich_text_animated(&formatted, stagger, false);

                if was_streaming && p.manual_bounds.is_none() && p.anim_spring.is_some() {
                    // Seamlessly glide any remaining height/footer delta (e.g. +6px action footer
                    // or trailing line wrap) instead of snapping abruptly when streaming completes.
                    let final_target = p.compute_card_bounds();
                    p.target_bounds = Some(final_target);
                    let cur = p
                        .last_applied_bounds
                        .unwrap_or_else(|| p.anim_spring.unwrap().current_rect());
                    let cur_w = (cur.right - cur.left).max(1);
                    let cur_h = (cur.bottom - cur.top).max(1);
                    p.layout_children_opts(cur_w, cur_h, true);
                    if cur != final_target {
                        p.bounds_gliding = true;
                        p.start_anim();
                    } else {
                        p.bounds_gliding = false;
                        if p.result_box.has_active_fade() {
                            p.start_anim();
                        } else {
                            p.stop_anim();
                        }
                    }
                    true
                } else {
                    p.anim_spring = None;
                    p.target_bounds = None;
                    p.bounds_gliding = false;
                    if p.result_box.has_active_fade() {
                        p.start_anim();
                    } else {
                        p.stop_anim();
                    }
                    p.place_window();
                    true
                }
            }
        });
        if should_sync_redraw {
            sync_redraw_popup(self.hwnd);
        }
    }

    pub fn set_cancelled(&self) {
        let should_redraw = POPUP_INST.with(|c| {
            let mut borrow = c.borrow_mut();
            let Some(p) = borrow.as_mut() else {
                return false;
            };
            p.stop_anim();
            p.running = false;
            p.revealer.reset();
            p.result_box.clear_fade();
            p.anim_spring = None;
            p.last_applied_bounds = None;
            p.target_bounds = None;
            p.bounds_gliding = false;
            if p.result.text.is_empty() {
                p.status.clear();
                p.status_error = false;
                p.result_is_error = false;
                p.result_box.set_text_color(p.palette.muted);
                p.result_box.set_plain("已取消翻译。");
            } else {
                p.status = "已取消翻译。".into();
                p.status_error = false;
                p.result_is_error = false;
            }
            p.place_window();
            true
        });
        if should_redraw {
            sync_redraw_popup(self.hwnd);
        }
    }

    pub fn set_copied_feedback(&self, active: bool) {
        POPUP_INST.with(|c| {
            if let Some(p) = c.borrow_mut().as_mut() {
                p.copy_feedback = active;
                p.repaint();
            }
        });
    }

    pub fn set_favourite_state(&self, fav: bool) {
        POPUP_INST.with(|c| {
            if let Some(p) = c.borrow_mut().as_mut() {
                p.is_favourite = fav;
                p.repaint();
            }
        });
    }

    pub fn set_speaking_state(&self, speaking: bool) {
        POPUP_INST.with(|c| {
            if let Some(p) = c.borrow_mut().as_mut() {
                p.speaking = speaking;
                p.repaint();
            }
        });
    }

    pub fn set_theme(&self, palette: Palette) {
        POPUP_INST.with(|c| {
            if let Some(p) = c.borrow_mut().as_mut() {
                p.hide_tooltip();
                p.palette = palette;
                p.sync_editors();
                if p.mode != PopupMode::Hidden {
                    let is_badge = p.mode == PopupMode::Badge;
                    decorate_window(p.hwnd, palette.dark, None, None, false, false);
                    set_window_border_color(
                        p.hwnd,
                        if is_badge {
                            None
                        } else {
                            Some(palette.border)
                        },
                    );
                    p.repaint();
                }
            }
        });
    }

    pub fn set_display(&self, display: DisplaySettings) {
        let should_redraw = POPUP_INST.with(|c| {
            if let Some(p) = c.borrow_mut().as_mut() {
                p.hide_tooltip();
                p.display = display;
                p.sync_editors();
                if p.mode != PopupMode::Hidden {
                    p.place_window();
                    return true;
                }
            }
            false
        });
        if should_redraw {
            sync_redraw_popup(self.hwnd);
        }
    }

    pub fn dismiss(&self) {
        POPUP_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(p) = b.as_mut() {
                    p.dismiss_internal();
                }
            }
        });
    }
}

impl PopupInner {
    fn px(&self, logical: i32) -> i32 {
        scale_px(logical, self.dpi)
    }

    fn dismiss_internal(&mut self) {
        self.reset_state();
        self.surface.discard();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    fn reset_state(&mut self) {
        self.stop_anim();
        let _ = self.stop_fade_in();
        self.stop_badge_hide_timer();
        self.hide_tooltip();
        self.mode = PopupMode::Hidden;
        self.dismiss_on_focus_loss = true;
        self.pinned = false;
        self.show_original = false;
        self.running = false;
        self.source_hwnd = 0;
        self.manual_bounds = None;
        self.auto_orig_box_h = 0;
        self.revealer.reset();
        self.result_box.clear_fade();
        self.anim_spring = None;
        self.last_applied_bounds = None;
        self.target_bounds = None;
        self.bounds_gliding = false;
        self.drag_kind = None;
        self.overflow_chips.clear();
        self.hover = None;
        self.pressed = None;
        self.copy_feedback = false;
        self.source_copied_feedback = false;
        self.speaking = false;
        self.menu_open = false;
        self.status.clear();
        self.status_error = false;
        self.result_is_error = false;
        self.latency_badge.clear();
        self.is_screenshot = false;
        self.is_word_card = false;
        self.word_card_can_back = false;
        self.word_card_deep_loading = false;
        self.word_card_raw.clear();
        self.word_card_data = None;
        self.word_card_drill_chips.clear();
        self.result_box.set_compact_spacing(false);
        self.result_box.set_visible(false);
        self.orig_box.set_visible(false);
    }

    fn sync_editors(&mut self) {
        let code_rgb = if self.palette.dark { 0x7DD3FC } else { 0x0369A1 };
        let result_fg = if self.result_is_error && self.result.text.is_empty() {
            self.palette.error
        } else if self.running && self.result.text.is_empty() {
            self.palette.muted
        } else {
            self.palette.ink
        };
        self.result_box
            .set_semantic_colors(self.palette.accent_text, self.palette.muted, code_rgb);
        self.result_box.update_appearance(
            self.palette.card,
            result_fg,
            &self.display.font_family,
            self.display.font_size,
            self.display.spacing,
        );
        self.orig_box.update_appearance(
            self.palette.subtle,
            self.palette.muted,
            &self.display.font_family,
            (self.display.font_size - 1).max(9),
            (self.display.spacing / 2).clamp(0, 12),
        );
    }

    fn word_banner_height_px(&self) -> i32 {
        if self.is_word_card
            && self
                .word_card_data
                .as_ref()
                .is_some_and(|d| !d.headword.is_empty())
        {
            self.px(66)
        } else {
            0
        }
    }

    fn drill_strip_height_px(&self) -> i32 {
        if self.is_word_card
            && !self.running
            && !self.word_card_drill_chips.is_empty()
            && !self.show_original
        {
            self.px(36)
        } else {
            0
        }
    }

    fn start_anim(&mut self) {
        if !self.anim_running {
            self.anim_running = true;
            self.last_anim_tick = Some(Instant::now());
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_ANIM, 16, None);
            }
        }
    }

    fn stop_anim(&mut self) {
        if self.anim_running {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_ANIM);
            }
            self.anim_running = false;
        }
        self.last_anim_tick = None;
    }

    fn step_anim(&mut self) -> bool {
        let now = Instant::now();
        let raw_dt = self
            .last_anim_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(0.016);
        let dt = raw_dt.clamp(0.004, 0.05);
        let bounds_dt = raw_dt.clamp(0.004, 0.50);
        self.last_anim_tick = Some(now);

        let mut revealed_more = false;
        if self.revealer.has_pending() {
            let follow_bottom = !self.auto_fit_without_scroll();
            if let Some(next_slice) = self.revealer.advance(dt) {
                self.result_box
                    .set_rich_text_animated(&next_slice, 0.0, follow_bottom);
                revealed_more = true;
            }
        }
        if revealed_more {
            self.update_stream_target_bounds();
        }

        let fading = self.result_box.tick_fade();
        let mut bounds_moving = false;
        let mut bounds_applied = false;
        if self.mode == PopupMode::Card && self.manual_bounds.is_none() {
            if let (Some(mut spring), Some(tgt)) = (self.anim_spring, self.target_bounds) {
                let (next_rect, moving) = spring.step_toward(tgt, bounds_dt, BOUNDS_SPRING_OMEGA);
                self.anim_spring = Some(spring);
                bounds_moving = moving;
                self.bounds_gliding = moving;
                bounds_applied = self.apply_animated_card_bounds(next_rect);
            } else {
                self.bounds_gliding = false;
            }
        } else {
            self.bounds_gliding = false;
        }

        if !bounds_applied && (self.running || revealed_more || bounds_moving) {
            self.repaint();
        } else if !self.running && !fading && !self.revealer.has_pending() && !bounds_moving {
            self.stop_anim();
        }
        bounds_applied
    }

    fn set_layered_style(&self, enable: bool) -> bool {
        unsafe {
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let layered = WS_EX_LAYERED.0 as isize;
            let has = (ex & layered) != 0;
            if enable && !has {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex | layered);
                false
            } else if !enable && has {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex & !layered);
                IsWindowVisible(self.hwnd).as_bool()
            } else {
                false
            }
        }
    }

    fn set_alpha(&self, alpha: u8) {
        unsafe {
            let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), alpha, LWA_ALPHA);
        }
    }

    fn start_fade_in(&mut self) {
        let _ = self.set_layered_style(true);
        self.fade_start = Some(Instant::now());
        self.set_alpha(48);
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_FADE, 16, None);
        }
    }

    fn stop_fade_in(&mut self) -> bool {
        if self.fade_start.take().is_some() {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_FADE);
            }
        }
        let is_layered = unsafe {
            (GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) & (WS_EX_LAYERED.0 as isize)) != 0
        };
        if is_layered {
            self.set_alpha(255);
            self.set_layered_style(false)
        } else {
            false
        }
    }

    fn start_badge_hide_timer(&self, ms: u32) {
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_BADGE_HIDE, ms, None);
        }
    }

    fn stop_badge_hide_timer(&self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_BADGE_HIDE);
        }
    }

    fn start_tooltip_timer(&self) {
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_TOOLTIP, TOOLTIP_DELAY_MS, None);
        }
    }

    fn stop_tooltip_timer(&self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_TOOLTIP);
        }
    }

    fn hide_tooltip(&mut self) {
        self.stop_tooltip_timer();
        self.tooltip_ready = false;
        let tip_hwnd = self.tooltip_hwnd;
        if !tip_hwnd.0.is_null() {
            let was_visible = POPUP_TOOLTIP.with(|c| {
                c.try_borrow_mut()
                    .ok()
                    .and_then(|mut b| {
                        b.as_mut().map(|t| {
                            let v = t.visible;
                            t.visible = false;
                            v
                        })
                    })
                    .unwrap_or(false)
            });
            if was_visible {
                unsafe {
                    if IsWindow(tip_hwnd).as_bool() {
                        let _ = ShowWindow(tip_hwnd, SW_HIDE);
                    }
                }
            }
        }
    }

    fn show_tooltip_for_hover(&mut self) {
        if self.mode != PopupMode::Card || self.drag_kind.is_some() || self.menu_open {
            self.hide_tooltip();
            return;
        }
        let Some(hov) = self.hover else {
            self.hide_tooltip();
            return;
        };
        let Some(tip_text) = popup_hit_tooltip(hov, self.pinned, self.show_original, self.copy_feedback) else {
            self.hide_tooltip();
            return;
        };
        let Some(hb) = self.hits.iter().find(|hb| hb.id == hov && hb.enabled).copied() else {
            self.hide_tooltip();
            return;
        };
        let tip_hwnd = self.tooltip_hwnd;
        if tip_hwnd.0.is_null() || !unsafe { IsWindow(tip_hwnd).as_bool() } {
            return;
        }
        let mut origin = POINT { x: 0, y: 0 };
        unsafe {
            let _ = ClientToScreen(self.hwnd, &mut origin);
        }
        let anchor_cx = origin.x + ((hb.rect.left + hb.rect.right) * 0.5).round() as i32;
        let anchor_cy = origin.y + ((hb.rect.top + hb.rect.bottom) * 0.5).round() as i32;
        let mon = monitor_at(anchor_cx, anchor_cy);
        let screen_r = compute_popup_tooltip_screen_rect(
            hb.rect,
            origin,
            mon.work,
            tip_text,
            self.dpi,
        );
        let w = (screen_r.right - screen_r.left).max(1);
        let h = (screen_r.bottom - screen_r.top).max(1);

        self.tooltip_ready = true;
        POPUP_TOOLTIP.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(t) = b.as_mut() {
                    if t.dpi != self.dpi {
                        t.surface.discard();
                    }
                    t.dpi = self.dpi;
                    t.palette = self.palette;
                    t.text = tip_text.to_string();
                    t.visible = true;
                }
            }
        });
        decorate_window(tip_hwnd, self.palette.dark, None, None, true, false);
        set_window_border_color(tip_hwnd, Some(self.palette.border));
        unsafe {
            let _ = SetWindowPos(
                tip_hwnd,
                HWND_TOPMOST,
                screen_r.left,
                screen_r.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        POPUP_TOOLTIP.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(t) = b.as_mut() {
                    t.surface.resize(w as u32, h as u32);
                }
            }
        });
        unsafe {
            let _ = InvalidateRect(tip_hwnd, None, false);
            let _ = UpdateWindow(tip_hwnd);
        }
    }

    fn repaint(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    fn estimate_text_height(&self, text: &str, width_px: i32, font_pt: i32, spacing: i32) -> i32 {
        let chars_per_line = ((width_px as f32) / (font_pt as f32 * (self.dpi as f32 / 96.0) * 1.15))
            .max(12.0);
        let mut lines = 0i32;
        for raw in text.split('\n') {
            let mut units = 0.0f32;
            for ch in raw.chars() {
                units += if ch.is_ascii() { 0.58 } else { 1.05 };
            }
            lines += ((units / chars_per_line).ceil() as i32).max(1);
        }
        let line_h = ((font_pt as f32 * 1.65) + (spacing as f32 * 0.7)) * (self.dpi as f32 / 96.0);
        ((lines.max(1) as f32) * line_h).ceil() as i32 + self.px(12)
    }

    fn compute_card_bounds(&mut self) -> RECT {
        if let Some(mb) = self.manual_bounds {
            return mb;
        }
        let work = self.monitor.work;
        let gap = self.px(10);
        let base_w_log = if self.is_word_card {
            476
        } else if self.is_screenshot {
            464
        } else {
            POPUP_CARD_BASE_W
        };
        let max_w = (work.right - work.left - self.px(32)).max(self.px(POPUP_CARD_MIN_W));
        let max_popup_h = (work.bottom - work.top - gap * 2).max(self.px(180));
        let head_h = self.px(42);
        let banner_h = self.word_banner_height_px();
        let drill_h = self.drill_strip_height_px();
        let foot_h = self.px(popup_footer_height_logical(
            self.running,
            !self.result.text.is_empty(),
            !self.status.is_empty(),
        ));
        let chrome_base = head_h + banner_h + self.px(22) + drill_h + foot_h;
        let display_txt = if self.result.text.is_empty() {
            self.status.clone()
        } else {
            self.result.text.clone()
        };
        let body_spacing = self.display.spacing;

        let measure_body = |this: &Self, width_px: i32| -> i32 {
            let inner_w = (width_px - this.px(36)).max(this.px(120));
            this.result_box
                .measure_content_height(inner_w)
                .unwrap_or_else(|| {
                    this.estimate_text_height(
                        &display_txt,
                        inner_w,
                        this.display.font_size,
                        body_spacing,
                    )
                })
        };

        let mut w = self.px(base_w_log).min(max_w);
        let mut raw_body_h = measure_body(self, w);

        // Gently widen for long passages / expanded deep word cards so full content
        // stays comfortable to read and fits cleanly inside the monitor work area.
        let wide_1 = self.px(548).min(max_w);
        if wide_1 > w && raw_body_h + chrome_base > (max_popup_h * 58 / 100) {
            w = wide_1;
            raw_body_h = measure_body(self, w);
            let wide_2 = self.px(628).min(max_w);
            if wide_2 > w && raw_body_h + chrome_base > (max_popup_h * 82 / 100) {
                w = wide_2;
                raw_body_h = measure_body(self, w);
            }
        }

        let inner_w = (w - self.px(36)).max(self.px(120));
        let orig_h = if self.show_original && !self.selection.text.is_empty() {
            let max_orig_box = (max_popup_h / 3).clamp(self.px(80), self.px(240));
            let measured_orig = self
                .orig_box
                .measure_content_height(inner_w - self.px(16))
                .unwrap_or_else(|| {
                    self.estimate_text_height(
                        &self.selection.text,
                        inner_w - self.px(20),
                        (self.display.font_size - 1).max(9),
                        3,
                    )
                })
                .clamp(self.px(36), max_orig_box);
            self.auto_orig_box_h = measured_orig;
            measured_orig + self.px(36)
        } else {
            self.auto_orig_box_h = 0;
            0
        };

        let max_body = (max_popup_h - chrome_base - orig_h).max(self.px(64));
        let body_h = raw_body_h.clamp(self.px(44), max_body);
        let h = (chrome_base + body_h + orig_h).min(max_popup_h);
        let mut x = self.anchor.x + self.px(14);
        let mut y = self.anchor.y + self.px(16);
        x = x.clamp(work.left + gap, (work.right - w - gap).max(work.left));
        if y + h + gap > work.bottom {
            y = self.anchor.y - h - gap;
        }
        y = y.clamp(work.top + gap, (work.bottom - h - gap).max(work.top));
        RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        }
    }

    fn max_popup_height_px(&self) -> i32 {
        let work = self.monitor.work;
        let gap = self.px(10);
        (work.bottom - work.top - gap * 2).max(self.px(180))
    }

    fn auto_fit_without_scroll(&self) -> bool {
        if self.mode != PopupMode::Card || self.manual_bounds.is_some() {
            return false;
        }
        let max_h = self.max_popup_height_px();
        match self.target_bounds {
            Some(tgt) => (tgt.bottom - tgt.top) < max_h - self.px(4),
            None => true,
        }
    }

    fn update_stream_target_bounds(&mut self) {
        if self.mode != PopupMode::Card || self.manual_bounds.is_some() {
            return;
        }
        let mut next = self.compute_card_bounds();
        // Prevent downward height twitching mid-stream; card expands smoothly as text flows.
        let prev_ref = self
            .target_bounds
            .or_else(|| self.anim_spring.map(|s| s.current_rect()));
        if let Some(prev) = prev_ref {
            let prev_w = prev.right - prev.left;
            let prev_h = prev.bottom - prev.top;
            let next_w = (next.right - next.left).max(prev_w);
            let next_h = (next.bottom - next.top).max(prev_h);
            let work = self.monitor.work;
            let gap = self.px(10);
            let mut x = next.left.clamp(work.left + gap, (work.right - next_w - gap).max(work.left));
            let mut y = next.top;
            if y + next_h + gap > work.bottom {
                y = (work.bottom - next_h - gap).max(work.top + gap);
            }
            x = x.clamp(work.left + gap, (work.right - next_w - gap).max(work.left));
            next = RECT {
                left: x,
                top: y,
                right: x + next_w,
                bottom: y + next_h,
            };
        }
        if self.anim_spring.is_none() {
            let mut rc = RECT::default();
            let seed = if unsafe { GetWindowRect(self.hwnd, &mut rc) }.is_ok()
                && rc.right > rc.left
                && rc.bottom > rc.top
            {
                rc
            } else {
                next
            };
            self.anim_spring = Some(SpringBounds::from_rect(seed));
            self.last_applied_bounds = Some(seed);
        }
        self.target_bounds = Some(next);
    }

    fn apply_animated_card_bounds(&mut self, bounds: RECT) -> bool {
        if self.last_applied_bounds == Some(bounds) {
            return false;
        }
        // Never resize a WS_EX_LAYERED window with child HWNDs (causes DWM redirection
        // surface reallocation flicker). If elongation starts before the 110ms fade-in
        // finishes, promote cleanly to a native hardware-composited HWND first.
        if self.fade_start.is_some() {
            let _ = self.stop_fade_in();
        }
        let w = (bounds.right - bounds.left).max(1);
        let h = (bounds.bottom - bounds.top).max(1);
        self.last_applied_bounds = Some(bounds);
        {
            let _placing = PlacingGuard::enter();
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    bounds.left,
                    bounds.top,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
        }
        self.surface.resize(w as u32, h as u32);
        self.layout_children_opts(w, h, true);
        true
    }

    fn place_window(&mut self) {
        let work = self.monitor.work;
        let gap = self.px(10);

        let bounds = match self.mode {
            PopupMode::Hidden => return,
            PopupMode::Badge => {
                let sz = self.px(self.display.button_px());
                let mut x = self.anchor.x + self.px(12);
                let mut y = self.anchor.y + self.px(14);
                x = x.clamp(work.left + gap, (work.right - sz - gap).max(work.left));
                if y + sz + gap > work.bottom {
                    y = self.anchor.y - sz - gap;
                }
                y = y.clamp(work.top + gap, (work.bottom - sz - gap).max(work.top));
                let b = RECT {
                    left: x,
                    top: y,
                    right: x + sz,
                    bottom: y + sz,
                };
                self.last_applied_bounds = Some(b);
                b
            }
            PopupMode::Card => {
                let b = self.compute_card_bounds();
                self.anim_spring = Some(SpringBounds::from_rect(b));
                self.target_bounds = Some(b);
                self.last_applied_bounds = Some(b);
                self.bounds_gliding = false;
                b
            }
        };

        let w = (bounds.right - bounds.left).max(1);
        let h = (bounds.bottom - bounds.top).max(1);
        let is_badge = self.mode == PopupMode::Badge;
        let apply_chrome = || {
            decorate_window(self.hwnd, self.palette.dark, None, None, false, false);
            set_window_border_color(
                self.hwnd,
                if is_badge {
                    None
                } else {
                    Some(self.palette.border)
                },
            );
        };
        apply_chrome();
        PENDING_DPI_DISCARD.with(|f| f.set(false));
        {
            let _placing = PlacingGuard::enter();
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    bounds.left,
                    bounds.top,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
        if PENDING_DPI_DISCARD.with(|f| f.replace(false)) {
            self.surface.discard();
            apply_chrome();
        }
        self.surface.resize(w as u32, h as u32);
        self.layout_children_opts(w, h, true);
        if self.mode == PopupMode::Card && self.manual_bounds.is_none() {
            if self.result_box.scroll_state().is_none() {
                self.result_box.scroll_to_top();
            }
            if self.show_original && self.orig_box.scroll_state().is_none() {
                self.orig_box.scroll_to_top();
            }
        }
    }

    fn layout_children(&mut self, w: i32, h: i32) {
        self.layout_children_opts(w, h, false);
    }

    fn layout_children_opts(&mut self, w: i32, h: i32, silent_redraw: bool) {
        if self.mode != PopupMode::Card {
            self.result_box.set_visible(false);
            self.orig_box.set_visible(false);
            return;
        }
        let head_h = self.px(42);
        let banner_h = self.word_banner_height_px();
        let drill_h = self.drill_strip_height_px();
        let foot_h = self.px(popup_footer_height_logical(
            self.running,
            !self.result.text.is_empty(),
            !self.status.is_empty(),
        ));
        let pad_x = self.px(18);
        let top = head_h + banner_h + self.px(12);
        let bottom = (h - foot_h - drill_h - self.px(10)).max(top + self.px(24));

        if self.show_original && !self.selection.text.is_empty() {
            let avail = (bottom - top).max(self.px(48));
            let orig_box_h = if self.auto_orig_box_h > 0 && self.manual_bounds.is_none() {
                self.auto_orig_box_h
                    .min((avail - self.px(56)).max(self.px(36)))
            } else {
                (avail / 3).clamp(self.px(44), self.px(220))
            };
            let res_bottom = (bottom - orig_box_h - self.px(36)).max(top + self.px(24));
            let _ = self.result_box.reposition_noactivate_opts(
                RECT {
                    left: pad_x,
                    top,
                    right: w - pad_x,
                    bottom: res_bottom,
                },
                silent_redraw,
            );
            self.result_box.set_visible(true);
            let orig_top = res_bottom + self.px(30);
            let _ = self.orig_box.reposition_noactivate_opts(
                RECT {
                    left: pad_x + self.px(8),
                    top: orig_top,
                    right: w - pad_x - self.px(8),
                    bottom: (bottom - self.px(6)).max(orig_top + self.px(20)),
                },
                silent_redraw,
            );
            self.orig_box.set_visible(true);
        } else {
            let _ = self.result_box.reposition_noactivate_opts(
                RECT {
                    left: pad_x,
                    top,
                    right: w - pad_x,
                    bottom,
                },
                silent_redraw,
            );
            self.result_box.set_visible(true);
            self.orig_box.set_visible(false);
        }
    }

    fn paint(&mut self, hdc: HDC) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left) as f32;
        let h = (rc.bottom - rc.top) as f32;
        let sc = self.dpi as f32 / 96.0;
        let pal = self.palette;
        let mode = self.mode;
        let hover = self.hover;
        let pressed = self.pressed;
        let pinned = self.pinned;
        let show_original = self.show_original;
        let heading = self.heading.clone();
        let status = self.status.clone();
        let status_error = self.status_error;
        let running = self.running;
        let elapsed_s = self.anim_start.elapsed().as_secs_f32();
        let has_result = !self.result.text.is_empty();
        let has_sel = !self.selection.text.is_empty();
        let is_scr = self.is_screenshot;
        let is_wc = self.is_word_card;
        let wc_can_back = self.word_card_can_back;
        let wc_deep_loading = self.word_card_deep_loading;
        let wc_data = self.word_card_data.clone();
        let wc_chips = self.word_card_drill_chips.clone();
        let banner_h = self.word_banner_height_px() as f32;
        let drill_h = self.drill_strip_height_px() as f32;
        let is_word_sel = is_word(&self.selection.text);
        let has_seg = self.has_segments;
        let fav = self.is_favourite;
        let speaking = self.speaking;
        let copied = self.copy_feedback;
        let src_copied = self.source_copied_feedback;
        let target_pill = short_lang_pill(&self.target_code);
        let latency = self.latency_badge.clone();
        let dpi = self.dpi;

        let res_scroll = if self.bounds_gliding && self.auto_fit_without_scroll() {
            None
        } else {
            self.result_box.scroll_state()
        };
        let orig_scroll = if show_original && has_sel {
            self.orig_box.scroll_state()
        } else {
            None
        };
        let mut wp_win = RECT::default();
        let mut rb_win = RECT::default();
        let mut ob_win = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut wp_win);
            let _ = GetWindowRect(self.result_box.hwnd, &mut rb_win);
            if show_original && has_sel {
                let _ = GetWindowRect(self.orig_box.hwnd, &mut ob_win);
            }
        }
        let mut next_res_track: Option<D2D_RECT_F> = None;
        let mut next_orig_track: Option<D2D_RECT_F> = None;
        let mut next_overflow_chips: Vec<PopupHit> = Vec::new();
        let mut new_hits: Vec<HitBox<PopupHit>> = Vec::new();

        self.surface.paint_hdc(hdc, |c: &mut Canvas<'_>| {
            if mode == PopupMode::Badge {
                let full = D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: w,
                    bottom: h,
                };
                let bg = if pressed == Some(PopupHit::Badge) {
                    0x1A47B0
                } else if hover == Some(PopupHit::Badge) {
                    0x2563EB
                } else {
                    0x2157CF
                };
                c.draw_brand_badge_full(full, bg);
                new_hits.push(HitBox {
                    id: PopupHit::Badge,
                    rect: full,
                    enabled: true,
                });
                return;
            }

            if mode != PopupMode::Card {
                return;
            }

            c.clear(pal.card);
            let head_h = 42.0 * sc;
            let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
            let hairline_alpha = if pal.dark { 0.065 } else { 0.06 };
            // Clean neutral Apple header bar
            c.fill_rect(
                D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: w,
                    bottom: head_h,
                },
                pal.header,
                1.0,
            );
            c.draw_line(0.0, head_h, w, head_h, hairline_rgb, hairline_alpha, 1.0);

            // Animated cobalt progress sweep during OCR/loading/streaming
            if running {
                let sweep = (1.0 - (elapsed_s * std::f32::consts::TAU / 1.4).cos()) * 0.5;
                let seg_w = w * 0.34;
                let sx = (w - seg_w) * sweep;
                c.fill_rect(
                    D2D_RECT_F {
                        left: sx,
                        top: head_h - 2.0 * sc,
                        right: sx + seg_w,
                        bottom: head_h,
                    },
                    pal.accent,
                    1.0,
                );
            }

            // Top-left brand badge & title
            let logo_sz = 18.0 * sc;
            let logo_r = D2D_RECT_F {
                left: 14.0 * sc,
                top: (head_h - logo_sz) * 0.5,
                right: 14.0 * sc + logo_sz,
                bottom: (head_h + logo_sz) * 0.5,
            };
            c.draw_brand_logo(logo_r);

            // Header action buttons (right to left)
            let btn_h = 26.0 * sc;
            let btn_y = (head_h - btn_h) * 0.5;
            let mut rx = w - 10.0 * sc;

            let close_r = D2D_RECT_F {
                left: rx - btn_h,
                top: btn_y,
                right: rx,
                bottom: btn_y + btn_h,
            };
            c.draw_pill_button(
                close_r,
                "",
                Some(IconKind::Close),
                BtnStyle::Borderless,
                hover == Some(PopupHit::Close),
                pressed == Some(PopupHit::Close),
                false,
                dpi,
                &pal,
            );
            new_hits.push(HitBox {
                id: PopupHit::Close,
                rect: close_r,
                enabled: true,
            });
            rx = close_r.left - 4.0 * sc;

            let copy_w = if copied { 52.0 * sc } else { btn_h };
            let copy_r = D2D_RECT_F {
                left: rx - copy_w,
                top: btn_y,
                right: rx,
                bottom: btn_y + btn_h,
            };
            c.draw_pill_button(
                copy_r,
                if copied { "已复制" } else { "" },
                if copied { None } else { Some(IconKind::Copy) },
                if copied { BtnStyle::SoftAccent } else { BtnStyle::Borderless },
                hover == Some(PopupHit::Copy),
                pressed == Some(PopupHit::Copy),
                !has_result,
                dpi,
                &pal,
            );
            new_hits.push(HitBox {
                id: PopupHit::Copy,
                rect: copy_r,
                enabled: has_result,
            });
            rx = copy_r.left - 4.0 * sc;

            let orig_w = 42.0 * sc;
            let orig_r = D2D_RECT_F {
                left: rx - orig_w,
                top: btn_y,
                right: rx,
                bottom: btn_y + btn_h,
            };
            c.draw_pill_button(
                orig_r,
                "原文",
                None,
                if show_original {
                    BtnStyle::SoftAccent
                } else {
                    BtnStyle::Borderless
                },
                hover == Some(PopupHit::Original),
                pressed == Some(PopupHit::Original),
                !has_sel,
                dpi,
                &pal,
            );
            new_hits.push(HitBox {
                id: PopupHit::Original,
                rect: orig_r,
                enabled: has_sel,
            });
            rx = orig_r.left - 4.0 * sc;

            let pin_w = 56.0 * sc;
            let pin_r = D2D_RECT_F {
                left: rx - pin_w,
                top: btn_y,
                right: rx,
                bottom: btn_y + btn_h,
            };
            c.draw_pill_button(
                pin_r,
                "固定",
                Some(IconKind::Pin),
                if pinned {
                    BtnStyle::SoftAccent
                } else {
                    BtnStyle::Borderless
                },
                hover == Some(PopupHit::Pin),
                pressed == Some(PopupHit::Pin),
                false,
                dpi,
                &pal,
            );
            new_hits.push(HitBox {
                id: PopupHit::Pin,
                rect: pin_r,
                enabled: true,
            });
            rx = pin_r.left - 4.0 * sc;

            // In-place target language switcher pill (`自动 ▾` / `简中 ▾` / `英语 ▾`)
            let lang_label = format!("{target_pill} ▾");
            let lang_w = ((target_pill.chars().count() as f32) * 11.5 + 24.0).clamp(52.0, 76.0) * sc;
            let lang_r = D2D_RECT_F {
                left: rx - lang_w,
                top: btn_y,
                right: rx,
                bottom: btn_y + btn_h,
            };
            c.draw_pill_button(
                lang_r,
                &lang_label,
                None,
                BtnStyle::Secondary,
                hover == Some(PopupHit::TargetLang),
                pressed == Some(PopupHit::TargetLang),
                false,
                dpi,
                &pal,
            );
            new_hits.push(HitBox {
                id: PopupHit::TargetLang,
                rect: lang_r,
                enabled: true,
            });

            // Heading text + optional Word Card back button + draggable header region
            let mut title_left = logo_r.right + 7.0 * sc;
            if is_wc && wc_can_back {
                let back_r = D2D_RECT_F {
                    left: logo_r.right + 5.0 * sc,
                    top: btn_y,
                    right: logo_r.right + 5.0 * sc + btn_h,
                    bottom: btn_y + btn_h,
                };
                c.draw_pill_button(
                    back_r,
                    "",
                    Some(IconKind::Back),
                    BtnStyle::Borderless,
                    hover == Some(PopupHit::WordCardBack),
                    pressed == Some(PopupHit::WordCardBack),
                    false,
                    dpi,
                    &pal,
                );
                new_hits.push(HitBox {
                    id: PopupHit::WordCardBack,
                    rect: back_r,
                    enabled: true,
                });
                title_left = back_r.right + 4.0 * sc;
            }
            let title_right = (lang_r.left - 6.0 * sc).max(title_left);
            if title_right - title_left >= 8.0 * sc {
                let title_r = D2D_RECT_F {
                    left: title_left,
                    top: 0.0,
                    right: title_right,
                    bottom: head_h,
                };
                c.draw_text(&heading, title_r, 12.5 * sc, 2, 0, pal.ink, false);
            }
            new_hits.push(HitBox {
                id: PopupHit::DragHeader,
                rect: D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: lang_r.left.max(title_left),
                    bottom: head_h,
                },
                enabled: true,
            });

            // Structured Direct2D Word Card Banner (headword + lemma + IPA + word TTS + POS pills)
            if banner_h > 0.0 {
                if let Some(ref wd) = wc_data {
                    let b_top = head_h;
                    let b_bot = head_h + banner_h;
                    c.fill_rect(
                        D2D_RECT_F {
                            left: 0.0,
                            top: b_top,
                            right: w,
                            bottom: b_bot,
                        },
                        pal.card_result,
                        1.0,
                    );
                    c.draw_line(0.0, b_bot, w, b_bot, hairline_rgb, hairline_alpha, 1.0);

                    // Row 1: Headword + optional `→ lemma` on left; `读词` + optional level pill on right
                    let r1_top = b_top + 9.0 * sc;
                    let r1_bot = b_top + 33.0 * sc;
                    let mut right_edge = w - 14.0 * sc;

                    let speak_hw_w = 62.0 * sc;
                    let speak_hw_r = D2D_RECT_F {
                        left: right_edge - speak_hw_w,
                        top: r1_top + 1.0 * sc,
                        right: right_edge,
                        bottom: r1_bot - 1.0 * sc,
                    };
                    c.draw_pill_button(
                        speak_hw_r,
                        "读词",
                        Some(IconKind::Speaker),
                        BtnStyle::SoftAccent,
                        hover == Some(PopupHit::WordSpeakHead),
                        pressed == Some(PopupHit::WordSpeakHead),
                        false,
                        dpi,
                        &pal,
                    );
                    new_hits.push(HitBox {
                        id: PopupHit::WordSpeakHead,
                        rect: speak_hw_r,
                        enabled: true,
                    });
                    right_edge = speak_hw_r.left - 6.0 * sc;

                    if !wd.level.is_empty() {
                        let lv_w = ((wd.level.chars().count() as f32) * 10.0 + 16.0)
                            .clamp(42.0, 108.0)
                            * sc;
                        if right_edge - lv_w > 160.0 * sc {
                            let lv_r = D2D_RECT_F {
                                left: right_edge - lv_w,
                                top: r1_top + 2.0 * sc,
                                right: right_edge,
                                bottom: r1_bot - 2.0 * sc,
                            };
                            c.draw_tag_pill(
                                lv_r,
                                &wd.level,
                                pal.subtle,
                                Some(pal.border),
                                pal.muted,
                                10.0 * sc,
                                false,
                                6.0 * sc,
                            );
                            right_edge = lv_r.left - 6.0 * sc;
                        }
                    }

                    let hw_display = if !wd.lemma.is_empty() {
                        format!("{}  → {}", wd.headword, wd.lemma)
                    } else {
                        wd.headword.clone()
                    };
                    c.draw_text(
                        &hw_display,
                        D2D_RECT_F {
                            left: 18.0 * sc,
                            top: r1_top,
                            right: right_edge.max(110.0 * sc),
                            bottom: r1_bot,
                        },
                        16.0 * sc,
                        2,
                        0,
                        pal.ink,
                        false,
                    );

                    // Row 2: IPA phonetic + colored POS capsules on left; optional `读例句` on right
                    let r2_top = b_top + 37.0 * sc;
                    let r2_bot = b_top + 57.0 * sc;
                    let mut r2_right = w - 14.0 * sc;

                    if !wd.examples.is_empty() {
                        let ex_w = 78.0 * sc;
                        let ex_r = D2D_RECT_F {
                            left: r2_right - ex_w,
                            top: r2_top,
                            right: r2_right,
                            bottom: r2_bot,
                        };
                        c.draw_pill_button(
                            ex_r,
                            "读例句",
                            Some(IconKind::Speaker),
                            BtnStyle::Borderless,
                            hover == Some(PopupHit::WordSpeakExample),
                            pressed == Some(PopupHit::WordSpeakExample),
                            false,
                            dpi,
                            &pal,
                        );
                        new_hits.push(HitBox {
                            id: PopupHit::WordSpeakExample,
                            rect: ex_r,
                            enabled: true,
                        });
                        r2_right = ex_r.left - 6.0 * sc;
                    }

                    let mut mx = 18.0 * sc;
                    if !wd.phonetic.is_empty() {
                        let ph_w = ((wd.phonetic.chars().count() as f32) * 6.5 + 10.0)
                            .clamp(44.0, 175.0)
                            * sc;
                        let ph_r = D2D_RECT_F {
                            left: mx,
                            top: r2_top,
                            right: (mx + ph_w).min(r2_right),
                            bottom: r2_bot,
                        };
                        c.draw_text(
                            &wd.phonetic,
                            ph_r,
                            11.5 * sc,
                            1,
                            0,
                            pal.accent_text,
                            false,
                        );
                        mx = ph_r.right + 6.0 * sc;
                    }

                    for pos in wd.unique_pos_tags() {
                        let pw = ((pos.chars().count() as f32) * 7.2 + 14.0).clamp(28.0, 62.0) * sc;
                        if mx + pw > r2_right {
                            break;
                        }
                        let (bg, br, fg) = pos_badge_colors(&pos, pal.dark);
                        let pr = D2D_RECT_F {
                            left: mx,
                            top: r2_top + 1.0 * sc,
                            right: mx + pw,
                            bottom: r2_bot - 1.0 * sc,
                        };
                        c.draw_tag_pill(pr, &pos, bg, Some(br), fg, 10.5 * sc, true, 5.0 * sc);
                        mx = pr.right + 5.0 * sc;
                    }
                }
            }

            // Original collapsed card frame
            let footer_mode = resolve_popup_footer_mode(running, has_result, !status.is_empty());
            let foot_h = (popup_footer_height_logical(running, has_result, !status.is_empty()) as f32) * sc;
            if show_original && has_sel {
                let mut ob = RECT::default();
                unsafe {
                    let _ = GetWindowRect(self.orig_box.hwnd, &mut ob);
                }
                let mut wp = RECT::default();
                unsafe {
                    let _ = GetWindowRect(self.hwnd, &mut wp);
                }
                let box_r = D2D_RECT_F {
                    left: 16.0 * sc,
                    top: (ob.top - wp.top) as f32 - 22.0 * sc,
                    right: w - 16.0 * sc,
                    bottom: (ob.bottom - wp.top) as f32 + 6.0 * sc,
                };
                c.fill_round_rect(box_r, 10.0 * sc, pal.subtle, 1.0);
                c.stroke_round_rect(box_r, 10.0 * sc, pal.border, 1.0, 1.0);
                c.draw_text(
                    "原文",
                    D2D_RECT_F {
                        left: box_r.left + 10.0 * sc,
                        top: box_r.top + 4.0 * sc,
                        right: box_r.right - 10.0 * sc,
                        bottom: box_r.top + 20.0 * sc,
                    },
                    10.5 * sc,
                    1,
                    0,
                    pal.muted,
                    false,
                );
            }

            // Footer area & optional Word Card interactive drill-down chip strip
            let fy = h - foot_h;
            if drill_h > 0.0 && !wc_chips.is_empty() {
                let d_top = fy - drill_h;
                c.draw_line(16.0 * sc, d_top, w - 16.0 * sc, d_top, hairline_rgb, hairline_alpha, 1.0);
                let ch = 24.0 * sc;
                let cy = d_top + (drill_h - ch) * 0.5;
                let mut dx = 16.0 * sc;
                let max_dx = w - 16.0 * sc;
                for (idx, chip) in wc_chips.iter().enumerate().take(8) {
                    let hit_id = PopupHit::DrillChip(idx as u8);
                    let display = if chip.kind == DrillChipKind::Lemma {
                        format!("原型 {}", chip.label)
                    } else {
                        chip.label.clone()
                    };
                    let est_units: f32 = display
                        .chars()
                        .map(|ch| if ch.is_ascii() { 6.6 } else { 11.0 })
                        .sum();
                    let cw = (est_units + 16.0) * sc;
                    if dx + cw > max_dx {
                        break;
                    }
                    let cr = D2D_RECT_F {
                        left: dx,
                        top: cy,
                        right: dx + cw,
                        bottom: cy + ch,
                    };
                    let is_hov = hover == Some(hit_id);
                    let is_pre = pressed == Some(hit_id);
                    let (bg, br, fg) = if is_pre {
                        (pal.pressed, pal.accent, pal.ink)
                    } else if is_hov {
                        (pal.accent_soft, pal.accent, pal.accent_text)
                    } else if chip.kind == DrillChipKind::Lemma {
                        (pal.accent_soft, pal.border_accent, pal.accent_text)
                    } else {
                        (pal.subtle, pal.border, pal.muted)
                    };
                    c.draw_tag_pill(cr, &display, bg, Some(br), fg, 10.5 * sc, false, 6.0 * sc);
                    new_hits.push(HitBox {
                        id: hit_id,
                        rect: cr,
                        enabled: true,
                    });
                    dx = cr.right + 6.0 * sc;
                }
            }

            match footer_mode {
                PopupFooterMode::Running => {
                    c.draw_line(0.0, fy, w, fy, hairline_rgb, hairline_alpha, 1.0);
                    let cw = 64.0 * sc;
                    let ch = 24.0 * sc;
                    let cr = D2D_RECT_F {
                        left: w - 18.0 * sc - cw,
                        top: fy + (foot_h - ch) * 0.5,
                        right: w - 18.0 * sc,
                        bottom: fy + (foot_h + ch) * 0.5,
                    };
                    c.draw_pill_button(
                        cr,
                        "取消",
                        None,
                        BtnStyle::Secondary,
                        hover == Some(PopupHit::Cancel),
                        pressed == Some(PopupHit::Cancel),
                        false,
                        dpi,
                        &pal,
                    );
                    new_hits.push(HitBox {
                        id: PopupHit::Cancel,
                        rect: cr,
                        enabled: true,
                    });
                    c.draw_text(
                        &status,
                        D2D_RECT_F {
                            left: 16.0 * sc,
                            top: fy,
                            right: (cr.left - 8.0 * sc).max(16.0 * sc),
                            bottom: h,
                        },
                        11.5 * sc,
                        0,
                        0,
                        if status_error { pal.error } else { pal.muted },
                        false,
                    );
                }
                PopupFooterMode::ResultActions => {
                    c.draw_line(0.0, fy, w, fy, hairline_rgb, hairline_alpha, 1.0);
                    let chip_h = 26.0 * sc;
                    let cy = fy + (foot_h - chip_h) * 0.5;
                    let eligible = if is_wc {
                        let has_deep = wc_data
                            .as_ref()
                            .is_some_and(WordCardData::has_deep_analysis);
                        collect_word_card_footer_chips(has_deep, wc_deep_loading, fav, speaking, has_sel)
                    } else {
                        collect_footer_chips(
                            is_scr,
                            has_sel,
                            is_word_sel,
                            has_seg,
                            src_copied,
                            fav,
                            speaking,
                        )
                    };
                    let right_text = if !status.is_empty() {
                        Some((status.as_str(), if status_error { pal.error } else { pal.muted }))
                    } else if !latency.is_empty() {
                        Some((latency.as_str(), pal.muted))
                    } else {
                        None
                    };
                    let max_right = if !status.is_empty() {
                        let reserve = ((status.chars().count() as f32) * 10.5 + 24.0)
                            .clamp(64.0, 128.0)
                            * sc;
                        (w - reserve).max(14.0 * sc + 32.0 * sc)
                    } else if !latency.is_empty() {
                        w - 58.0 * sc
                    } else {
                        w - 24.0 * sc
                    };
                    let chip_layout =
                        layout_footer_chips(&eligible, 14.0 * sc, cy, chip_h, max_right, sc);

                    for placed in &chip_layout.visible {
                        let spec = placed.spec;
                        c.draw_pill_button(
                            placed.rect,
                            spec.label,
                            Some(spec.icon),
                            if spec.active {
                                BtnStyle::SoftAccent
                            } else {
                                BtnStyle::Borderless
                            },
                            hover == Some(spec.id),
                            pressed == Some(spec.id),
                            false,
                            dpi,
                            &pal,
                        );
                        new_hits.push(HitBox {
                            id: spec.id,
                            rect: placed.rect,
                            enabled: true,
                        });
                    }

                    if let Some(more_r) = chip_layout.more_button {
                        c.draw_pill_button(
                            more_r,
                            "",
                            Some(IconKind::MoreHoriz),
                            BtnStyle::Borderless,
                            hover == Some(PopupHit::MoreMenu),
                            pressed == Some(PopupHit::MoreMenu),
                            false,
                            dpi,
                            &pal,
                        );
                        new_hits.push(HitBox {
                            id: PopupHit::MoreMenu,
                            rect: more_r,
                            enabled: true,
                        });
                    }
                    next_overflow_chips = chip_layout.overflow;

                    if let Some((txt, rgb)) = right_text {
                        let r_right = w - 16.0 * sc;
                        if r_right - chip_layout.end_x >= 16.0 * sc {
                            c.draw_text(
                                txt,
                                D2D_RECT_F {
                                    left: chip_layout.end_x,
                                    top: fy,
                                    right: r_right,
                                    bottom: h,
                                },
                                10.5 * sc,
                                1,
                                2,
                                rgb,
                                false,
                            );
                        }
                    }
                }
                PopupFooterMode::StatusOnly => {
                    c.draw_line(0.0, fy, w, fy, hairline_rgb, hairline_alpha, 1.0);
                    c.draw_text(
                        &status,
                        D2D_RECT_F {
                            left: 16.0 * sc,
                            top: fy,
                            right: (w - 20.0 * sc).max(16.0 * sc),
                            bottom: h,
                        },
                        11.5 * sc,
                        0,
                        0,
                        if status_error { pal.error } else { pal.muted },
                        false,
                    );
                }
                PopupFooterMode::Minimal => {}
            }

            // Always expose bottom-right and top-left resize grips in Card mode
            // (including loading, streaming, cancelled, and error states).
            let gsz = 14.0 * sc;
            let br = D2D_RECT_F {
                left: w - gsz,
                top: h - gsz,
                right: w,
                bottom: h,
            };
            c.draw_line(w - 4.0 * sc, h - 9.0 * sc, w - 9.0 * sc, h - 4.0 * sc, pal.muted, 0.55, 1.1);
            c.draw_line(w - 4.0 * sc, h - 5.0 * sc, w - 5.0 * sc, h - 4.0 * sc, pal.muted, 0.55, 1.1);
            new_hits.push(HitBox {
                id: PopupHit::GripBR,
                rect: br,
                enabled: true,
            });
            new_hits.push(HitBox {
                id: PopupHit::GripTL,
                rect: D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: 11.0 * sc,
                    bottom: 11.0 * sc,
                },
                enabled: true,
            });

            // Sleek Fluent overlay pill scrollbars (zero mismatched scrollbar gutter)
            if let Some(st) = res_scroll {
                let track = D2D_RECT_F {
                    left: w - 12.0 * sc,
                    top: ((rb_win.top - wp_win.top) as f32).max(head_h + banner_h + 8.0 * sc),
                    right: w - 3.0 * sc,
                    bottom: ((rb_win.bottom - wp_win.top) as f32).min(fy - 6.0 * sc),
                };
                if track.bottom - track.top > 18.0 * sc {
                    c.draw_fluent_scrollbar(
                        track,
                        st.ratio_top,
                        st.ratio_size,
                        hover == Some(PopupHit::ResultScroll),
                        pressed == Some(PopupHit::ResultScroll),
                        sc,
                        &pal,
                    );
                    next_res_track = Some(track);
                    new_hits.push(HitBox {
                        id: PopupHit::ResultScroll,
                        rect: track,
                        enabled: true,
                    });
                }
            }
            if let Some(st) = orig_scroll {
                let track = D2D_RECT_F {
                    left: w - 24.0 * sc,
                    top: ((ob_win.top - wp_win.top) as f32),
                    right: w - 16.0 * sc,
                    bottom: ((ob_win.bottom - wp_win.top) as f32),
                };
                if track.bottom - track.top > 16.0 * sc {
                    c.draw_fluent_scrollbar(
                        track,
                        st.ratio_top,
                        st.ratio_size,
                        hover == Some(PopupHit::OrigScroll),
                        pressed == Some(PopupHit::OrigScroll),
                        sc,
                        &pal,
                    );
                    next_orig_track = Some(track);
                    new_hits.push(HitBox {
                        id: PopupHit::OrigScroll,
                        rect: track,
                        enabled: true,
                    });
                }
            }

            // Crisp Apple neutral outer rim + subtle Dark specular top highlight
            let card_bounds = D2D_RECT_F {
                left: 0.5,
                top: 0.5,
                right: (w - 0.5).max(1.0),
                bottom: (h - 0.5).max(1.0),
            };
            c.stroke_round_rect(
                card_bounds,
                8.0 * sc,
                if pal.dark { 0xFFFFFF } else { 0x000000 },
                if pal.dark { 0.12 } else { 0.09 },
                1.0,
            );
            if pal.dark && w > 24.0 * sc {
                c.draw_line(
                    8.0 * sc,
                    0.8,
                    w - 8.0 * sc,
                    0.8,
                    0xFFFFFF,
                    0.09,
                    1.0,
                );
            }
        });

        self.res_scroll_track = next_res_track;
        self.orig_scroll_track = next_orig_track;
        self.overflow_chips = next_overflow_chips;
        self.hits = new_hits;
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<PopupHit> {
        // Test interactive controls before DragHeader
        for hb in &self.hits {
            if hb.id != PopupHit::DragHeader && hb.contains(x, y) {
                return Some(hb.id);
            }
        }
        for hb in &self.hits {
            if hb.id == PopupHit::DragHeader && hb.contains(x, y) {
                return Some(hb.id);
            }
        }
        None
    }
}

unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE),
        WM_NOTIFY => {
            if handle_request_resize_notify(lparam) {
                return LRESULT(0);
            }
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                let mut emit = None;
                POPUP_INST.with(|c| {
                    if let Ok(b) = c.try_borrow() {
                        if let Some(p) = b.as_ref() {
                            if p.on_action.is_some() {
                                emit = Some(PopupAction::Close);
                            }
                        }
                    }
                });
                if let Some(act) = emit {
                    dispatch_popup_action(act);
                }
                return LRESULT(0);
            }
        }
        WM_TIMER => {
            if wparam.0 == TIMER_FADE {
                let needs_sync_redraw = POPUP_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(p) = b.as_mut() {
                            if let Some(start) = p.fade_start {
                                let t = (start.elapsed().as_secs_f32() / POPUP_FADE_SECS)
                                    .clamp(0.0, 1.0);
                                if t >= 1.0 {
                                    return p.stop_fade_in();
                                } else {
                                    let eased = 1.0 - (1.0 - t).powi(3);
                                    let alpha = (48.0 + 207.0 * eased).round() as u8;
                                    p.set_alpha(alpha);
                                }
                            } else {
                                return p.stop_fade_in();
                            }
                        }
                    }
                    false
                });
                if needs_sync_redraw {
                    sync_redraw_popup(hwnd);
                }
                return LRESULT(0);
            }
            if wparam.0 == TIMER_ANIM {
                let needs_sync_redraw = POPUP_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(p) = b.as_mut() {
                            return p.step_anim();
                        }
                    }
                    false
                });
                if needs_sync_redraw {
                    sync_redraw_popup(hwnd);
                }
                return LRESULT(0);
            }
            if wparam.0 == TIMER_BADGE_HIDE {
                POPUP_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(p) = b.as_mut() {
                            p.stop_badge_hide_timer();
                            if p.mode == PopupMode::Badge
                                && p.hover != Some(PopupHit::Badge)
                                && p.pressed != Some(PopupHit::Badge)
                                && !p.menu_open
                            {
                                p.dismiss_internal();
                            }
                        }
                    }
                });
                return LRESULT(0);
            }
            if wparam.0 == TIMER_TOOLTIP {
                POPUP_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(p) = b.as_mut() {
                            p.stop_tooltip_timer();
                            p.show_tooltip_for_hover();
                        }
                    }
                });
                return LRESULT(0);
            }
        }
        WM_CAPTURECHANGED => {
            POPUP_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(p) = b.as_mut() {
                        let had_drag = p.drag_kind.take().is_some();
                        let had_pressed = p.pressed.take().is_some();
                        if had_drag || had_pressed {
                            p.repaint();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            let _ = ScreenToClient(hwnd, &mut pt);
            let handled = POPUP_INST.with(|c| {
                let Ok(mut b) = c.try_borrow_mut() else {
                    return false;
                };
                let Some(p) = b.as_mut() else {
                    return false;
                };
                if p.mode != PopupMode::Card {
                    return false;
                }
                p.hide_tooltip();
                let fx = pt.x as f32;
                let fy = pt.y as f32;
                let use_orig = if p.show_original && !p.selection.text.is_empty() {
                    let mut wp = RECT::default();
                    let mut ob = RECT::default();
                    let _ = GetWindowRect(hwnd, &mut wp);
                    let _ = GetWindowRect(p.orig_box.hwnd, &mut ob);
                    let sc = p.dpi as f32 / 96.0;
                    let orig_region = D2D_RECT_F {
                        left: 0.0,
                        top: (ob.top - wp.top) as f32 - 22.0 * sc,
                        right: (wp.right - wp.left) as f32,
                        bottom: (ob.bottom - wp.top) as f32 + 6.0 * sc,
                    };
                    wheel_target_is_orig(fx, fy, Some(orig_region), p.orig_scroll_track)
                } else {
                    false
                };
                let changed = if use_orig {
                    p.orig_box.scroll_by_wheel(delta)
                } else {
                    p.result_box.scroll_by_wheel(delta)
                };
                if changed {
                    p.repaint();
                }
                true
            });
            if handled {
                return LRESULT(0);
            }
        }
        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 & 0xFFFF) as u32).max(72);
            let suggested = *(lparam.0 as *const RECT);
            if PLACING_POPUP.with(|f| f.get()) {
                // Programmatic `place_window()` already computed exact physical bounds
                // for the destination monitor's DPI; never let Windows' stale `suggested`
                // rect overwrite it synchronously inside `SetWindowPos`.
                PENDING_DPI_DISCARD.with(|f| f.set(true));
                return LRESULT(0);
            }
            let should_sync_redraw = POPUP_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(p) = b.as_mut() {
                        p.hide_tooltip();
                        p.dpi = new_dpi;
                        p.surface.discard();
                        match p.mode {
                            PopupMode::Hidden => {}
                            PopupMode::Badge => {
                                p.monitor = monitor_at(p.anchor.x, p.anchor.y);
                                p.dpi = new_dpi;
                                p.place_window();
                                return true;
                            }
                            PopupMode::Card => {
                                let cx = (suggested.left + suggested.right) / 2;
                                let cy = (suggested.top + suggested.bottom) / 2;
                                p.monitor = monitor_at(cx, cy);
                                p.dpi = new_dpi;
                                if p.manual_bounds.is_some() {
                                    p.manual_bounds = Some(suggested);
                                }
                                p.place_window();
                                return true;
                            }
                        }
                    }
                }
                false
            });
            if should_sync_redraw {
                sync_redraw_popup(hwnd);
            }
            return LRESULT(0);
        }
        WM_SIZE => {
            if PLACING_POPUP.with(|f| f.get()) {
                return LRESULT(0);
            }
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            POPUP_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(p) = b.as_mut() {
                        p.surface.resize(w, h);
                        p.layout_children(w as i32, h as i32);
                    }
                }
            });
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PRINTCLIENT => {
            let hdc = HDC(wparam.0 as _);
            if !hdc.0.is_null() {
                POPUP_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(p) = b.as_mut() {
                            p.paint(hdc);
                        }
                    }
                });
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let painted = POPUP_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(p) = b.as_mut() {
                        p.paint(hdc);
                        return true;
                    }
                }
                false
            });
            let _ = EndPaint(hwnd, &ps);
            if !painted {
                // Never silently validate an unpainted surface if a reentrant borrow ever occurs
                let _ = InvalidateRect(hwnd, None, false);
            }
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let hit = POPUP_INST.with(|c| {
                c.try_borrow()
                    .ok()
                    .and_then(|b| b.as_ref().and_then(|p| p.hover))
            });
            let cursor_id = match hit {
                Some(PopupHit::GripBR | PopupHit::GripTL) => IDC_SIZENWSE,
                Some(PopupHit::DragHeader) | None => IDC_ARROW,
                Some(_) => IDC_HAND,
            };
            if let Ok(cur) = LoadCursorW(None, cursor_id) {
                SetCursor(cur);
            }
            return LRESULT(1);
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tme);

            let should_sync_redraw = POPUP_INST.with(|c| {
                let Ok(mut borrow) = c.try_borrow_mut() else {
                    return false;
                };
                let Some(p) = borrow.as_mut() else {
                    return false;
                };
                if let Some((kind, start_pt, orig_rc)) = p.drag_kind {
                    p.hide_tooltip();
                    if matches!(kind, PopupHit::ResultScroll | PopupHit::OrigScroll) {
                        let track_opt = if kind == PopupHit::ResultScroll {
                            p.res_scroll_track
                        } else {
                            p.orig_scroll_track
                        };
                        if let Some(tr) = track_opt {
                            let h_tr = (tr.bottom - tr.top).max(1.0);
                            let frac = ((y - tr.top) / h_tr).clamp(0.0, 1.0);
                            if kind == PopupHit::ResultScroll {
                                p.result_box.scroll_to_fraction(frac);
                            } else {
                                p.orig_box.scroll_to_fraction(frac);
                            }
                            p.repaint();
                        }
                        return false;
                    }
                    let mut cur = POINT::default();
                    let _ = GetCursorPos(&mut cur);
                    let dx = cur.x - start_pt.x;
                    let dy = cur.y - start_pt.y;
                    let work = p.monitor.work;
                    let min_w = p.px(POPUP_CARD_MIN_W);
                    let min_h = p.px(110);
                    let next = match kind {
                        PopupHit::DragHeader => RECT {
                            left: orig_rc.left + dx,
                            top: orig_rc.top + dy,
                            right: orig_rc.right + dx,
                            bottom: orig_rc.bottom + dy,
                        },
                        PopupHit::GripBR => RECT {
                            left: orig_rc.left,
                            top: orig_rc.top,
                            right: (orig_rc.right + dx).max(orig_rc.left + min_w).min(work.right - 8),
                            bottom: (orig_rc.bottom + dy).max(orig_rc.top + min_h).min(work.bottom - 8),
                        },
                        PopupHit::GripTL => RECT {
                            left: (orig_rc.left + dx).min(orig_rc.right - min_w).max(work.left + 8),
                            top: (orig_rc.top + dy).min(orig_rc.bottom - min_h).max(work.top + 8),
                            right: orig_rc.right,
                            bottom: orig_rc.bottom,
                        },
                        _ => orig_rc,
                    };
                    if kind == PopupHit::DragHeader {
                        let cx = (next.left + next.right) / 2;
                        let cy = (next.top + next.bottom) / 2;
                        let next_mon = monitor_at(cx, cy);
                        if next_mon.dpi != p.dpi {
                            let old_dpi = p.dpi.max(72) as f64;
                            let new_dpi = next_mon.dpi.max(72) as f64;
                            let ratio = new_dpi / old_dpi;
                            let new_w = (((next.right - next.left).max(1) as f64) * ratio)
                                .round() as i32;
                            let new_h = (((next.bottom - next.top).max(1) as f64) * ratio)
                                .round() as i32;
                            let rel_x = ((cur.x - next.left) as f64) * ratio;
                            let rel_y = ((cur.y - next.top) as f64) * ratio;
                            let left = ((cur.x as f64) - rel_x).round() as i32;
                            let top = ((cur.y as f64) - rel_y).round() as i32;
                            let scaled = RECT {
                                left,
                                top,
                                right: left + new_w.max(scale_px(POPUP_CARD_MIN_W, next_mon.dpi)),
                                bottom: top + new_h.max(scale_px(110, next_mon.dpi)),
                            };
                            p.monitor = next_mon;
                            p.dpi = next_mon.dpi;
                            p.surface.discard();
                            p.drag_kind = Some((kind, cur, scaled));
                            p.manual_bounds = Some(scaled);
                        } else {
                            p.monitor = next_mon;
                            p.manual_bounds = Some(next);
                        }
                    } else {
                        p.manual_bounds = Some(next);
                    }
                    p.place_window();
                    return true;
                }
                let next_hover = p.hit_test(x, y);
                if next_hover != p.hover {
                    p.hover = next_hover;
                    p.hide_tooltip();
                    if p.mode == PopupMode::Badge && next_hover == Some(PopupHit::Badge) {
                        p.stop_badge_hide_timer();
                    }
                    if p.mode == PopupMode::Card && p.drag_kind.is_none() && !p.menu_open {
                        if let Some(hit) = next_hover {
                            if popup_hit_tooltip(
                                hit,
                                p.pinned,
                                p.show_original,
                                p.copy_feedback,
                            )
                            .is_some()
                            {
                                p.start_tooltip_timer();
                            }
                        }
                    }
                    p.repaint();
                }
                false
            });
            if should_sync_redraw {
                sync_redraw_popup(hwnd);
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            POPUP_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(p) = b.as_mut() {
                        let need_repaint = p.hover.is_some();
                        p.hover = None;
                        p.hide_tooltip();
                        if p.mode == PopupMode::Badge {
                            p.start_badge_hide_timer(BADGE_IDLE_LEAVE_MS);
                        }
                        if need_repaint {
                            p.repaint();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            POPUP_INST.with(|c| {
                let Ok(mut borrow) = c.try_borrow_mut() else {
                    return;
                };
                let Some(p) = borrow.as_mut() else { return };
                p.hide_tooltip();
                if p.mode == PopupMode::Badge {
                    p.stop_badge_hide_timer();
                }
                let hit = p.hit_test(x, y);
                p.pressed = hit;
                if matches!(
                    hit,
                    Some(
                        PopupHit::DragHeader
                            | PopupHit::GripBR
                            | PopupHit::GripTL
                            | PopupHit::ResultScroll
                            | PopupHit::OrigScroll
                    )
                ) {
                    let kind = hit.unwrap();
                    if matches!(kind, PopupHit::ResultScroll | PopupHit::OrigScroll) {
                        let track_opt = if kind == PopupHit::ResultScroll {
                            p.res_scroll_track
                        } else {
                            p.orig_scroll_track
                        };
                        if let Some(tr) = track_opt {
                            let h_tr = (tr.bottom - tr.top).max(1.0);
                            let frac = ((y - tr.top) / h_tr).clamp(0.0, 1.0);
                            if kind == PopupHit::ResultScroll {
                                p.result_box.scroll_to_fraction(frac);
                            } else {
                                p.orig_box.scroll_to_fraction(frac);
                            }
                        }
                    }
                    let mut pt = POINT::default();
                    let mut rc = RECT::default();
                    let _ = GetCursorPos(&mut pt);
                    let _ = GetWindowRect(hwnd, &mut rc);
                    p.drag_kind = Some((kind, pt, rc));
                    SetCapture(hwnd);
                }
                p.repaint();
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut action: Option<PopupAction> = None;
            let mut pending_lang_menu: Option<(D2D_RECT_F, String, Vec<String>)> = None;
            let mut pending_more_menu: Option<(D2D_RECT_F, Vec<PopupHit>, bool, bool, bool)> = None;
            let mut pending_polish_menu: Option<D2D_RECT_F> = None;
            let mut sync_redraw_lbuttonup = false;
            let mut ended_drag = false;
            POPUP_INST.with(|c| {
                let Ok(mut borrow) = c.try_borrow_mut() else {
                    return;
                };
                let Some(p) = borrow.as_mut() else { return };
                if p.drag_kind.take().is_some() {
                    p.pressed = None;
                    p.repaint();
                    ended_drag = true;
                    return;
                }
                let prev = p.pressed.take();
                let hit = p.hit_test(x, y);
                if prev.is_some() && prev == hit {
                    match hit.unwrap() {
                        PopupHit::Badge => action = Some(PopupAction::TriggerTranslate),
                        PopupHit::TargetLang => {
                            if let Some(hb) = p.hits.iter().find(|h| h.id == PopupHit::TargetLang).copied() {
                                p.menu_open = true;
                                p.hide_tooltip();
                                pending_lang_menu = Some((
                                    hb.rect,
                                    p.target_code.clone(),
                                    p.recent_target_languages.clone(),
                                ));
                            }
                        }
                        PopupHit::Pin => {
                            p.pinned = !p.pinned;
                            if !p.pinned {
                                let fg = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
                                if !fg.0.is_null() {
                                    p.source_hwnd = fg.0 as isize;
                                }
                            }
                            p.repaint();
                        }
                        PopupHit::Original => {
                            if !p.selection.text.is_empty() {
                                p.show_original = !p.show_original;
                                if p.show_original {
                                    let formatted = format_popup_rich(&p.selection);
                                    p.orig_box.set_rich_text(&formatted);
                                }
                                p.place_window();
                                sync_redraw_lbuttonup = true;
                            }
                        }
                        PopupHit::Copy => action = Some(PopupAction::Copy),
                        PopupHit::CopySource => action = Some(PopupAction::CopySource),
                        PopupHit::Close => action = Some(PopupAction::Close),
                        PopupHit::Cancel => action = Some(PopupAction::Cancel),
                        PopupHit::EditSource => action = Some(PopupAction::EditSource),
                        PopupHit::WordCard => action = Some(PopupAction::WordCard),
                        PopupHit::BackToTranslation => {
                            action = Some(PopupAction::BackToTranslation)
                        }
                        PopupHit::WordCardDeep => action = Some(PopupAction::WordCardDeep),
                        PopupHit::WordCardRefresh => action = Some(PopupAction::WordCardRefresh),
                        PopupHit::WordCardBack => action = Some(PopupAction::WordCardBack),
                        PopupHit::WordSpeakHead => {
                            let term = p
                                .word_card_data
                                .as_ref()
                                .map(|d| d.headword.clone())
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| p.selection.text.trim().to_string());
                            if !term.is_empty() {
                                action = Some(PopupAction::SpeakText(term));
                            }
                        }
                        PopupHit::WordSpeakExample => {
                            if let Some(ex) = p
                                .word_card_data
                                .as_ref()
                                .and_then(|d| d.examples.first())
                                .map(|e| e.sentence.clone())
                                .filter(|s| !s.trim().is_empty())
                            {
                                action = Some(PopupAction::SpeakText(ex));
                            }
                        }
                        PopupHit::DrillChip(idx) => {
                            if let Some(chip) = p.word_card_drill_chips.get(idx as usize) {
                                action = Some(PopupAction::WordCardDrill(chip.term.clone()));
                            }
                        }
                        PopupHit::Aligned => action = Some(PopupAction::AlignedReading),
                        PopupHit::Favourite => action = Some(PopupAction::ToggleFavourite),
                        PopupHit::Speech => action = Some(PopupAction::ToggleSpeech),
                        PopupHit::Compare => action = Some(PopupAction::CompareReview),
                        PopupHit::Polish => {
                            if let Some(hb) = p.hits.iter().find(|h| h.id == PopupHit::Polish).copied() {
                                p.menu_open = true;
                                p.hide_tooltip();
                                pending_polish_menu = Some(hb.rect);
                            }
                        }
                        PopupHit::MoreMenu
                            if !p.overflow_chips.is_empty() => {
                                if let Some(hb) = p.hits.iter().find(|h| h.id == PopupHit::MoreMenu).copied()
                                {
                                    p.menu_open = true;
                                    p.hide_tooltip();
                                    pending_more_menu = Some((
                                        hb.rect,
                                        p.overflow_chips.clone(),
                                        p.source_copied_feedback,
                                        p.is_favourite,
                                        p.speaking,
                                    ));
                                }
                            }
                        _ => {}
                    }
                } else {
                    p.repaint();
                }
            });
            if ended_drag {
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            if sync_redraw_lbuttonup {
                sync_redraw_popup(hwnd);
            }

            if let Some((anchor, cur_code, recent)) = pending_lang_menu {
                let picked = show_target_lang_menu(hwnd, anchor, &cur_code, &recent);
                POPUP_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(p) = b.as_mut() {
                            p.menu_open = false;
                            if let Some(ref code) = picked {
                                p.target_code = code.clone();
                            }
                            p.repaint();
                        }
                    }
                });
                if let Some(code) = picked {
                    action = Some(PopupAction::ChangeTarget(code));
                }
            }

            if let Some((anchor, items, src_copied, is_fav, speaking)) = pending_more_menu {
                let picked =
                    show_overflow_menu(hwnd, anchor, &items, src_copied, is_fav, speaking);
                if picked == Some(PopupHit::Polish) {
                    pending_polish_menu = Some(anchor);
                } else {
                    POPUP_INST.with(|c| {
                        if let Ok(mut b) = c.try_borrow_mut() {
                            if let Some(p) = b.as_mut() {
                                p.menu_open = false;
                                p.repaint();
                            }
                        }
                    });
                    if let Some(chosen) = picked {
                        action = overflow_hit_to_action(chosen);
                    }
                }
            }

            if let Some(anchor) = pending_polish_menu {
                let picked = show_polish_menu(hwnd, anchor);
                POPUP_INST.with(|c| {
                    if let Ok(mut b) = c.try_borrow_mut() {
                        if let Some(p) = b.as_mut() {
                            p.menu_open = false;
                            p.repaint();
                        }
                    }
                });
                if let Some(code) = picked {
                    action = Some(PopupAction::Polish(code));
                }
            }

            if let Some(act) = action {
                dispatch_popup_action(act);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            let tip_hwnd = POPUP_INST.with(|c| {
                c.try_borrow_mut()
                    .ok()
                    .and_then(|mut b| {
                        b.as_mut().and_then(|p| {
                            if p.hwnd == hwnd {
                                p.hide_tooltip();
                                let h = p.tooltip_hwnd;
                                p.tooltip_hwnd = HWND::default();
                                Some(h)
                            } else {
                                None
                            }
                        })
                    })
                    .unwrap_or_default()
            });
            if !tip_hwnd.0.is_null() && IsWindow(tip_hwnd).as_bool() {
                let _ = DestroyWindow(tip_hwnd);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupFooterMode {
    Running,
    ResultActions,
    StatusOnly,
    Minimal,
}

fn resolve_popup_footer_mode(running: bool, has_result: bool, has_status: bool) -> PopupFooterMode {
    if running {
        PopupFooterMode::Running
    } else if has_result {
        PopupFooterMode::ResultActions
    } else if has_status {
        PopupFooterMode::StatusOnly
    } else {
        PopupFooterMode::Minimal
    }
}

fn popup_footer_height_logical(running: bool, has_result: bool, has_status: bool) -> i32 {
    match resolve_popup_footer_mode(running, has_result, has_status) {
        PopupFooterMode::ResultActions => 42,
        PopupFooterMode::Running | PopupFooterMode::StatusOnly => 36,
        PopupFooterMode::Minimal => 14,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FooterChipSpec {
    id: PopupHit,
    label: &'static str,
    icon: IconKind,
    active: bool,
}

#[derive(Debug, Clone, Copy)]
struct PlacedFooterChip {
    spec: FooterChipSpec,
    rect: D2D_RECT_F,
}

#[derive(Debug, Clone)]
struct FooterChipLayout {
    visible: Vec<PlacedFooterChip>,
    more_button: Option<D2D_RECT_F>,
    overflow: Vec<PopupHit>,
    end_x: f32,
}

fn chip_width(label: &str, sc: f32) -> f32 {
    (label.chars().count() as f32 * 11.5 + 32.0) * sc
}

#[allow(clippy::too_many_arguments)]
fn collect_footer_chips(
    is_scr: bool,
    has_sel: bool,
    is_word_sel: bool,
    has_seg: bool,
    src_copied: bool,
    fav: bool,
    speaking: bool,
) -> Vec<FooterChipSpec> {
    let mut chips = Vec::with_capacity(8);
    if is_scr {
        chips.push(FooterChipSpec {
            id: PopupHit::EditSource,
            label: "校正",
            icon: IconKind::Wand,
            active: false,
        });
        if has_sel {
            chips.push(FooterChipSpec {
                id: PopupHit::CopySource,
                label: if src_copied { "已复原文" } else { "复制原文" },
                icon: IconKind::Copy,
                active: src_copied,
            });
        }
    }
    if is_word_sel {
        chips.push(FooterChipSpec {
            id: PopupHit::WordCard,
            label: "词卡",
            icon: IconKind::Book,
            active: false,
        });
    }
    if has_seg {
        chips.push(FooterChipSpec {
            id: PopupHit::Aligned,
            label: "对照",
            icon: IconKind::Columns,
            active: false,
        });
    }
    chips.push(FooterChipSpec {
        id: PopupHit::Favourite,
        label: if fav { "已藏" } else { "收藏" },
        icon: if fav {
            IconKind::StarFilled
        } else {
            IconKind::Star
        },
        active: fav,
    });
    chips.push(FooterChipSpec {
        id: PopupHit::Speech,
        label: if speaking { "停止" } else { "朗读" },
        icon: IconKind::Speaker,
        active: speaking,
    });
    if has_sel {
        chips.push(FooterChipSpec {
            id: PopupHit::Compare,
            label: "复核",
            icon: IconKind::Zap,
            active: false,
        });
        chips.push(FooterChipSpec {
            id: PopupHit::Polish,
            label: "润色",
            icon: IconKind::Wand,
            active: false,
        });
    }
    chips
}

fn layout_footer_chips(
    chips: &[FooterChipSpec],
    start_x: f32,
    top_y: f32,
    chip_h: f32,
    max_right: f32,
    sc: f32,
) -> FooterChipLayout {
    let gap = 4.0 * sc;
    let more_w = 28.0 * sc;

    // Pass 1: if all eligible chips fit before `max_right`, render them all without `···`.
    let mut cx = start_x;
    let mut all_fit = true;
    for (idx, chip) in chips.iter().enumerate() {
        let cw = chip_width(chip.label, sc);
        if idx > 0 {
            cx += gap;
        }
        if cx + cw > max_right {
            all_fit = false;
            break;
        }
        cx += cw;
    }

    if all_fit {
        let mut visible = Vec::with_capacity(chips.len());
        let mut x = start_x;
        for chip in chips {
            let cw = chip_width(chip.label, sc);
            let rect = D2D_RECT_F {
                left: x,
                top: top_y,
                right: x + cw,
                bottom: top_y + chip_h,
            };
            visible.push(PlacedFooterChip { spec: *chip, rect });
            x = rect.right + gap;
        }
        return FooterChipLayout {
            visible,
            more_button: None,
            overflow: Vec::new(),
            end_x: x,
        };
    }

    // Pass 2: reserve room for compact `28 * sc` MoreMenu pill and collect overflow in order.
    let mut visible = Vec::new();
    let mut overflow = Vec::new();
    let mut x = start_x;
    let mut overflowed = false;
    for chip in chips {
        let cw = chip_width(chip.label, sc);
        if !overflowed && x + cw + gap + more_w <= max_right {
            let rect = D2D_RECT_F {
                left: x,
                top: top_y,
                right: x + cw,
                bottom: top_y + chip_h,
            };
            visible.push(PlacedFooterChip { spec: *chip, rect });
            x = rect.right + gap;
        } else {
            overflowed = true;
            overflow.push(chip.id);
        }
    }

    let more_left = x.min((max_right - more_w).max(start_x));
    let more_rect = D2D_RECT_F {
        left: more_left,
        top: top_y,
        right: more_left + more_w,
        bottom: top_y + chip_h,
    };

    FooterChipLayout {
        visible,
        more_button: if overflow.is_empty() {
            None
        } else {
            Some(more_rect)
        },
        overflow,
        end_x: more_rect.right + gap,
    }
}

fn collect_word_card_footer_chips(
    has_deep: bool,
    deep_loading: bool,
    fav: bool,
    speaking: bool,
    has_sel: bool,
) -> Vec<FooterChipSpec> {
    let mut chips = Vec::with_capacity(7);
    if has_sel {
        chips.push(FooterChipSpec {
            id: PopupHit::BackToTranslation,
            label: "译文",
            icon: IconKind::ArrowLR,
            active: false,
        });
    }
    chips.push(FooterChipSpec {
        id: PopupHit::WordCardDeep,
        label: if deep_loading {
            "解析中"
        } else if has_deep {
            "已深度"
        } else {
            "深度"
        },
        icon: IconKind::Wand,
        active: has_deep || deep_loading,
    });
    chips.push(FooterChipSpec {
        id: PopupHit::Favourite,
        label: if fav { "已藏" } else { "收藏" },
        icon: if fav {
            IconKind::StarFilled
        } else {
            IconKind::Star
        },
        active: fav,
    });
    chips.push(FooterChipSpec {
        id: PopupHit::Speech,
        label: if speaking { "停止" } else { "朗读" },
        icon: IconKind::Speaker,
        active: speaking,
    });
    chips.push(FooterChipSpec {
        id: PopupHit::WordCardRefresh,
        label: "刷新",
        icon: IconKind::Reload,
        active: false,
    });
    if has_sel {
        chips.push(FooterChipSpec {
            id: PopupHit::Compare,
            label: "复核",
            icon: IconKind::Zap,
            active: false,
        });
        chips.push(FooterChipSpec {
            id: PopupHit::Polish,
            label: "润色",
            icon: IconKind::Wand,
            active: false,
        });
    }
    chips
}

fn overflow_menu_label(
    hit: PopupHit,
    src_copied: bool,
    is_fav: bool,
    speaking: bool,
) -> Option<&'static str> {
    match hit {
        PopupHit::EditSource => Some("校正原文"),
        PopupHit::CopySource => Some(if src_copied { "已复制原文" } else { "复制原文" }),
        PopupHit::WordCard => Some("词卡"),
        PopupHit::BackToTranslation => Some("切回译文"),
        PopupHit::WordCardDeep => Some("深度解析（词根与辨析）"),
        PopupHit::WordCardRefresh => Some("重新生成词卡"),
        PopupHit::Aligned => Some("对照阅读"),
        PopupHit::Favourite => Some(if is_fav { "取消收藏" } else { "收藏" }),
        PopupHit::Speech => Some(if speaking { "停止朗读" } else { "朗读" }),
        PopupHit::Compare => Some("多引擎复核"),
        PopupHit::Polish => Some("润色…"),
        _ => None,
    }
}

fn overflow_hit_to_action(hit: PopupHit) -> Option<PopupAction> {
    match hit {
        PopupHit::EditSource => Some(PopupAction::EditSource),
        PopupHit::CopySource => Some(PopupAction::CopySource),
        PopupHit::WordCard => Some(PopupAction::WordCard),
        PopupHit::BackToTranslation => Some(PopupAction::BackToTranslation),
        PopupHit::WordCardDeep => Some(PopupAction::WordCardDeep),
        PopupHit::WordCardRefresh => Some(PopupAction::WordCardRefresh),
        PopupHit::Aligned => Some(PopupAction::AlignedReading),
        PopupHit::Favourite => Some(PopupAction::ToggleFavourite),
        PopupHit::Speech => Some(PopupAction::ToggleSpeech),
        PopupHit::Compare => Some(PopupAction::CompareReview),
        _ => None,
    }
}

fn wheel_target_is_orig(
    fx: f32,
    fy: f32,
    orig_region: Option<D2D_RECT_F>,
    orig_scroll_track: Option<D2D_RECT_F>,
) -> bool {
    let in_rect = |r: D2D_RECT_F| fx >= r.left && fx <= r.right && fy >= r.top && fy <= r.bottom;
    if orig_scroll_track.is_some_and(in_rect) {
        return true;
    }
    orig_region.is_some_and(in_rect)
}

fn popup_hit_tooltip(
    hit: PopupHit,
    pinned: bool,
    show_original: bool,
    copied: bool,
) -> Option<&'static str> {
    match hit {
        PopupHit::Pin => Some(if pinned { "取消置顶" } else { "置顶浮窗" }),
        PopupHit::Original => Some(if show_original { "隐藏原文" } else { "查看原文" }),
        PopupHit::Copy => Some(if copied { "已复制" } else { "复制译文" }),
        PopupHit::Close => Some("关闭 (Esc)"),
        PopupHit::MoreMenu => Some("更多操作"),
        PopupHit::TargetLang => Some("切换目标语言"),
        PopupHit::WordCardBack => Some("返回上一个词"),
        PopupHit::WordSpeakHead => Some("仅朗读词条发音"),
        PopupHit::WordSpeakExample => Some("朗读例句"),
        PopupHit::BackToTranslation => Some("切回简明译文"),
        PopupHit::WordCardDeep => Some("展开词根记忆与近义辨析"),
        PopupHit::WordCardRefresh => Some("忽略缓存重新生成"),
        PopupHit::DrillChip(_) => Some("点击下钻查词"),
        PopupHit::Badge => Some("点击翻译选中文本"),
        _ => None,
    }
}

fn compute_popup_tooltip_screen_rect(
    anchor_client: D2D_RECT_F,
    popup_origin_screen: POINT,
    work_rect: RECT,
    text: &str,
    dpi: u32,
) -> RECT {
    let sc = (dpi as f32 / 96.0).max(0.5);
    let anchor_screen = D2D_RECT_F {
        left: popup_origin_screen.x as f32 + anchor_client.left,
        top: popup_origin_screen.y as f32 + anchor_client.top,
        right: popup_origin_screen.x as f32 + anchor_client.right,
        bottom: popup_origin_screen.y as f32 + anchor_client.bottom,
    };
    let work_bounds = D2D_RECT_F {
        left: work_rect.left as f32,
        top: work_rect.top as f32,
        right: work_rect.right as f32,
        bottom: work_rect.bottom as f32,
    };
    let r = compute_tooltip_rect(anchor_screen, work_bounds, text, sc);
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum LangMenuEntry {
    Item {
        code: &'static str,
        label: &'static str,
        cmd_id: usize,
    },
    Separator,
}

fn build_target_lang_menu_entries(recent: &[String]) -> Vec<LangMenuEntry> {
    let mut entries = Vec::with_capacity(TARGET_LANGUAGES.len() + 6);
    let mut seen_recent: Vec<&'static str> = Vec::new();
    let mut next_id: usize = 1;

    for raw in recent {
        if seen_recent.len() >= 5 {
            break;
        }
        if let Some(label) = language_label(raw.as_str()) {
            if let Some(&(code, _)) = TARGET_LANGUAGES.iter().find(|&&(c, _)| c == raw.as_str()) {
                if !seen_recent.contains(&code) {
                    seen_recent.push(code);
                    entries.push(LangMenuEntry::Item {
                        code,
                        label,
                        cmd_id: next_id,
                    });
                    next_id += 1;
                }
            }
        }
    }

    if !seen_recent.is_empty() {
        entries.push(LangMenuEntry::Separator);
    }

    for &(code, label) in TARGET_LANGUAGES {
        entries.push(LangMenuEntry::Item {
            code,
            label,
            cmd_id: next_id,
        });
        next_id += 1;
    }

    entries
}

fn resolve_lang_menu_cmd(entries: &[LangMenuEntry], cmd_id: usize) -> Option<&'static str> {
    entries.iter().find_map(|entry| match *entry {
        LangMenuEntry::Item { code, cmd_id: id, .. } if id == cmd_id => Some(code),
        _ => None,
    })
}

fn short_lang_pill(code: &str) -> &'static str {
    match code {
        "auto" => "自动",
        "zh" => "简中",
        "zh-Hant" => "繁中",
        "en" => "英语",
        "ja" => "日语",
        "ko" => "韩语",
        "fr" => "法语",
        "de" => "德语",
        "es" => "西语",
        "ru" => "俄语",
        _ => language_label(code).unwrap_or("简中"),
    }
}

fn show_target_lang_menu(
    hwnd: HWND,
    anchor: D2D_RECT_F,
    current_code: &str,
    recent: &[String],
) -> Option<String> {
    let entries = build_target_lang_menu_entries(recent);
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for entry in &entries {
            match *entry {
                LangMenuEntry::Item {
                    code,
                    label,
                    cmd_id,
                } => {
                    let wlabel = HSTRING::from(label);
                    let flags = if code == current_code {
                        MF_STRING | MF_CHECKED
                    } else {
                        MF_STRING
                    };
                    let _ = AppendMenuW(menu, flags, cmd_id, &wlabel);
                }
                LangMenuEntry::Separator => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
            }
        }
        let mut pt = POINT {
            x: anchor.left as i32,
            y: anchor.bottom as i32 + 2,
        };
        let _ = ClientToScreen(hwnd, &mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        if cmd.0 > 0 {
            resolve_lang_menu_cmd(&entries, cmd.0 as usize).map(str::to_string)
        } else {
            None
        }
    }
}

fn show_overflow_menu(
    hwnd: HWND,
    anchor: D2D_RECT_F,
    items: &[PopupHit],
    src_copied: bool,
    is_fav: bool,
    speaking: bool,
) -> Option<PopupHit> {
    let mut mapped: Vec<PopupHit> = Vec::with_capacity(items.len());
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for &hit in items {
            if let Some(label) = overflow_menu_label(hit, src_copied, is_fav, speaking) {
                mapped.push(hit);
                let wlabel = HSTRING::from(label);
                let _ = AppendMenuW(menu, MF_STRING, mapped.len(), &wlabel);
            }
        }
        if mapped.is_empty() {
            let _ = DestroyMenu(menu);
            return None;
        }
        let mut pt = POINT {
            x: anchor.left as i32,
            y: anchor.bottom as i32 + 2,
        };
        let _ = ClientToScreen(hwnd, &mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        if cmd.0 > 0 {
            mapped.get((cmd.0 as usize) - 1).copied()
        } else {
            None
        }
    }
}

fn show_polish_menu(hwnd: HWND, anchor: D2D_RECT_F) -> Option<String> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for (i, &(_code, label)) in POLISH_CHOICES.iter().enumerate() {
            let wlabel = HSTRING::from(label);
            let _ = AppendMenuW(menu, MF_STRING, i + 1, &wlabel);
        }
        let mut pt = POINT {
            x: anchor.left as i32,
            y: anchor.bottom as i32 + 2,
        };
        let _ = ClientToScreen(hwnd, &mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        if cmd.0 > 0 {
            POLISH_CHOICES
                .get((cmd.0 as usize) - 1)
                .map(|&(code, _)| code.to_string())
        } else {
            None
        }
    }
}

fn dispatch_popup_action(act: PopupAction) {
    let cb = POPUP_INST.with(|c| {
        c.try_borrow_mut()
            .ok()
            .and_then(|mut b| b.as_mut().and_then(|p| p.on_action.take()))
    });
    if let Some(f) = cb {
        f(act);
        POPUP_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(p) = b.as_mut() {
                    if p.on_action.is_none() {
                        p.on_action = Some(f);
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

    fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
        D2D_RECT_F {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn footer_chips_360px_zero_chips_lost_and_more_menu_shown() {
        let sc = 1.0;
        let w = 360.0;
        let max_right = w - 54.0 * sc;

        // 8 eligible chips (all flags enabled)
        let eligible_all = collect_footer_chips(true, true, true, true, false, false, false);
        assert_eq!(eligible_all.len(), 8);
        let layout_all = layout_footer_chips(&eligible_all, 10.0, 100.0, 24.0, max_right, sc);
        assert!(layout_all.more_button.is_some());
        assert!(!layout_all.overflow.is_empty());
        assert_eq!(
            layout_all.visible.len() + layout_all.overflow.len(),
            eligible_all.len()
        );
        let combined: Vec<PopupHit> = layout_all
            .visible
            .iter()
            .map(|p| p.spec.id)
            .chain(layout_all.overflow.iter().copied())
            .collect();
        let expected: Vec<PopupHit> = eligible_all.iter().map(|c| c.id).collect();
        assert_eq!(combined, expected);

        let more_r = layout_all.more_button.unwrap();
        assert!((more_r.right - more_r.left - 28.0).abs() < 0.01);
        assert!(more_r.right <= max_right + 0.01);
        if let Some(last_vis) = layout_all.visible.last() {
            assert!(last_vis.rect.right + 4.0 <= more_r.left + 0.01);
        }

        // 7 eligible chips (is_scr=true, has_sel=true, is_word_sel=true, has_seg=false)
        let eligible_7 = collect_footer_chips(true, true, true, false, false, true, true);
        assert_eq!(eligible_7.len(), 7);
        let layout_7 = layout_footer_chips(&eligible_7, 10.0, 100.0, 24.0, max_right, sc);
        assert!(layout_7.more_button.is_some());
        assert_eq!(
            layout_7.visible.len() + layout_7.overflow.len(),
            eligible_7.len()
        );

        // 6 eligible chips (is_scr=true, has_sel=true, is_word_sel=false, has_seg=false)
        let eligible_6 = collect_footer_chips(true, true, false, false, false, false, false);
        assert_eq!(eligible_6.len(), 6);
        let layout_6 = layout_footer_chips(&eligible_6, 10.0, 100.0, 24.0, max_right, sc);
        assert!(layout_6.more_button.is_some());
        assert_eq!(
            layout_6.visible.len() + layout_6.overflow.len(),
            eligible_6.len()
        );

        // Every overflow chip has a label and maps to an action or Polish menu
        for &hit in &layout_all.overflow {
            assert!(overflow_menu_label(hit, false, false, false).is_some());
            assert!(hit == PopupHit::Polish || overflow_hit_to_action(hit).is_some());
        }
    }

    #[test]
    fn footer_chips_fit_cleanly_without_more_button_when_wide() {
        let eligible = collect_footer_chips(false, true, false, false, false, false, false);
        assert_eq!(eligible.len(), 4);
        let layout = layout_footer_chips(&eligible, 10.0, 100.0, 24.0, 420.0 - 54.0, 1.0);
        assert!(layout.more_button.is_none());
        assert!(layout.overflow.is_empty());
        assert_eq!(layout.visible.len(), 4);
    }

    #[test]
    fn footer_chips_extremely_narrow_still_keeps_all_items_in_overflow() {
        let eligible = collect_footer_chips(true, true, true, true, false, false, false);
        let layout = layout_footer_chips(&eligible, 10.0, 100.0, 24.0, 60.0, 1.0);
        assert!(layout.more_button.is_some());
        assert_eq!(layout.visible.len() + layout.overflow.len(), eligible.len());
    }

    #[test]
    fn target_lang_menu_pins_recent_deduped_capped_at_5_with_separator() {
        let empty = build_target_lang_menu_entries(&[]);
        assert_eq!(empty.len(), TARGET_LANGUAGES.len());
        assert!(!empty.iter().any(|e| matches!(e, LangMenuEntry::Separator)));
        assert_eq!(resolve_lang_menu_cmd(&empty, 1), Some(TARGET_LANGUAGES[0].0));
        assert_eq!(
            resolve_lang_menu_cmd(&empty, TARGET_LANGUAGES.len()),
            Some(TARGET_LANGUAGES[TARGET_LANGUAGES.len() - 1].0)
        );

        let recent: Vec<String> = ["ja", "invalid_xyz", "en", "ja", "fr", "de", "ko", "ru"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let entries = build_target_lang_menu_entries(&recent);
        assert_eq!(entries.len(), 5 + 1 + TARGET_LANGUAGES.len());
        assert_eq!(entries[5], LangMenuEntry::Separator);

        let top_codes: Vec<&str> = entries[..5]
            .iter()
            .filter_map(|e| match *e {
                LangMenuEntry::Item { code, .. } => Some(code),
                LangMenuEntry::Separator => None,
            })
            .collect();
        assert_eq!(top_codes, vec!["ja", "en", "fr", "de", "ko"]);

        // Every Item command ID maps cleanly back to its exact code
        for entry in &entries {
            if let LangMenuEntry::Item { code, cmd_id, .. } = *entry {
                assert_eq!(resolve_lang_menu_cmd(&entries, cmd_id), Some(code));
            }
        }
        assert_eq!(resolve_lang_menu_cmd(&entries, 0), None);
    }

    #[test]
    fn wheel_target_distinguishes_orig_region_and_defaults_to_result() {
        let orig_region = rect(0.0, 140.0, 420.0, 220.0);
        let orig_track = rect(400.0, 158.0, 408.0, 216.0);
        assert!(wheel_target_is_orig(200.0, 180.0, Some(orig_region), Some(orig_track)));
        assert!(wheel_target_is_orig(404.0, 170.0, Some(orig_region), Some(orig_track)));
        assert!(!wheel_target_is_orig(200.0, 80.0, Some(orig_region), Some(orig_track)));
        assert!(!wheel_target_is_orig(200.0, 180.0, None, None));
    }

    #[test]
    fn popup_tooltips_and_overflow_labels_reflect_active_state() {
        assert_eq!(popup_hit_tooltip(PopupHit::Pin, false, false, false), Some("置顶浮窗"));
        assert_eq!(popup_hit_tooltip(PopupHit::Pin, true, false, false), Some("取消置顶"));
        assert_eq!(popup_hit_tooltip(PopupHit::Original, false, false, false), Some("查看原文"));
        assert_eq!(popup_hit_tooltip(PopupHit::Original, false, true, false), Some("隐藏原文"));
        assert_eq!(popup_hit_tooltip(PopupHit::Copy, false, false, false), Some("复制译文"));
        assert_eq!(popup_hit_tooltip(PopupHit::Copy, false, false, true), Some("已复制"));
        assert_eq!(popup_hit_tooltip(PopupHit::Close, false, false, false), Some("关闭 (Esc)"));
        assert_eq!(popup_hit_tooltip(PopupHit::MoreMenu, false, false, false), Some("更多操作"));
        assert_eq!(popup_hit_tooltip(PopupHit::TargetLang, false, false, false), Some("切换目标语言"));
        assert_eq!(popup_hit_tooltip(PopupHit::Badge, false, false, false), Some("点击翻译选中文本"));
        assert_eq!(popup_hit_tooltip(PopupHit::DragHeader, false, false, false), None);

        assert_eq!(overflow_menu_label(PopupHit::Favourite, false, false, false), Some("收藏"));
        assert_eq!(overflow_menu_label(PopupHit::Favourite, false, true, false), Some("取消收藏"));
        assert_eq!(overflow_menu_label(PopupHit::Speech, false, false, false), Some("朗读"));
        assert_eq!(overflow_menu_label(PopupHit::Speech, false, false, true), Some("停止朗读"));
        assert_eq!(overflow_menu_label(PopupHit::CopySource, false, false, false), Some("复制原文"));
        assert_eq!(overflow_menu_label(PopupHit::CopySource, true, false, false), Some("已复制原文"));
    }

    #[test]
    fn badge_idle_timer_and_hover_guard_live_win32() {
        use windows::Win32::Graphics::Gdi::UpdateWindow;
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        };

        let pump = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };

        let popup = SelectionPopup::create(Palette::for_dark(false), DisplaySettings::default(), |_| {})
            .expect("create popup");
        let hwnd = popup.hwnd();

        popup.set_recent_target_languages(vec!["ja".into(), "en".into()]);
        POPUP_INST.with(|c| {
            let b = c.borrow();
            let p = b.as_ref().unwrap();
            assert_eq!(p.recent_target_languages, vec!["ja".to_string(), "en".to_string()]);
        });

        popup.offer_badge(RichText::plain("hello"), 0, 200, 200);
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        pump();
        assert!(popup.is_visible());

        // Hover over badge interior -> must cancel auto-dismiss so TIMER_BADGE_HIDE does not hide it
        let center_lp = LPARAM((12isize << 16) | 12isize);
        unsafe {
            SendMessageW(hwnd, WM_MOUSEMOVE, WPARAM(0), center_lp);
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_BADGE_HIDE), LPARAM(0));
        }
        pump();
        assert!(popup.is_visible(), "badge must not auto-dismiss while hovered");

        // Badge is 36x36, so tooltip must never activate in Badge mode
        unsafe {
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_TOOLTIP), LPARAM(0));
        }
        POPUP_INST.with(|c| {
            assert!(!c.borrow().as_ref().unwrap().tooltip_ready);
        });

        // Mouse leave clears hover -> TIMER_BADGE_HIDE now auto-dismisses cleanly
        unsafe {
            SendMessageW(hwnd, WM_MOUSELEAVE, WPARAM(0), LPARAM(0));
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_BADGE_HIDE), LPARAM(0));
        }
        pump();
        assert!(!popup.is_visible(), "badge must auto-dismiss after mouse leave + idle timer");

        // Card mode must ignore TIMER_BADGE_HIDE
        popup.start_card(
            RichText::plain("hello"),
            0,
            200,
            200,
            "译文",
            "正在翻译…",
            false,
            true,
        );
        pump();
        assert!(popup.is_visible());
        unsafe {
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_BADGE_HIDE), LPARAM(0));
        }
        pump();
        assert!(popup.is_visible(), "card mode must never be dismissed by TIMER_BADGE_HIDE");

        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump();
    }

    #[test]
    fn floating_popup_tooltip_hwnd_shows_unoccluded_click_through_and_cleans_up() {
        use windows::Win32::Graphics::Gdi::UpdateWindow;
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, IsWindowVisible, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        };

        // Pure screen-space positioning + monitor work clamping check
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let r_below = compute_popup_tooltip_screen_rect(
            rect(300.0, 7.0, 324.0, 31.0),
            POINT { x: 400, y: 200 },
            work,
            "复制译文",
            96,
        );
        assert_eq!(r_below.top, 237);
        assert_eq!(r_below.bottom - r_below.top, 24);
        assert!(r_below.left >= work.left + 6 && r_below.right <= work.right - 6);

        // Near bottom of monitor work area -> flips cleanly above anchor
        let r_flip = compute_popup_tooltip_screen_rect(
            rect(260.0, 170.0, 288.0, 194.0),
            POINT { x: 400, y: 840 },
            work,
            "更多操作",
            96,
        );
        assert!(r_flip.bottom <= 840 + 170 - 5);
        assert!(r_flip.top >= work.top + 6);

        let pump = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };

        let popup = SelectionPopup::create(Palette::for_dark(true), DisplaySettings::default(), |_| {})
            .expect("create popup");
        let hwnd = popup.hwnd();
        let tip_hwnd = popup.tooltip_hwnd();
        assert!(!tip_hwnd.0.is_null(), "expected floating tooltip HWND");

        // Click-through check: WM_NCHITTEST must return HTTRANSPARENT
        let ht = unsafe { SendMessageW(tip_hwnd, WM_NCHITTEST, WPARAM(0), LPARAM(0)).0 };
        assert_eq!(ht, HTTRANSPARENT as isize);

        popup.start_card(
            RichText::plain("serendipity"),
            0,
            240,
            240,
            "截屏翻译",
            "正在翻译…",
            true,
            false,
        );
        popup.complete(
            &RichText::plain("意外发现珍奇事物的运气；机缘巧合。"),
            false,
            "0.4 s",
            true,
            None,
        );
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        pump();

        // Find the rendered Copy button HitBox and hover it -> fire TIMER_TOOLTIP
        let copy_pt = POPUP_INST.with(|c| {
            let b = c.borrow();
            let p = b.as_ref().unwrap();
            let hb = p.hits.iter().find(|h| h.id == PopupHit::Copy && h.enabled).unwrap();
            (
                ((hb.rect.left + hb.rect.right) * 0.5) as i32,
                ((hb.rect.top + hb.rect.bottom) * 0.5) as i32,
            )
        });
        let lp = LPARAM(((copy_pt.1 as isize) << 16) | (copy_pt.0 as isize & 0xFFFF));
        unsafe {
            SendMessageW(hwnd, WM_MOUSEMOVE, WPARAM(0), lp);
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_TOOLTIP), LPARAM(0));
        }
        // Assert before pumping the queue (TrackMouseEvent posts WM_MOUSELEAVE when the physical
        // cursor isn't over the synthetic window).
        assert!(
            unsafe { IsWindowVisible(tip_hwnd).as_bool() },
            "floating tooltip HWND should become visible after TIMER_TOOLTIP"
        );
        let mut tip_rc = RECT::default();
        unsafe {
            let _ = GetWindowRect(tip_hwnd, &mut tip_rc);
        }
        assert!(tip_rc.right - tip_rc.left >= 60, "tooltip width too small: {tip_rc:?}");
        assert!(tip_rc.bottom - tip_rc.top >= 20, "tooltip height too small: {tip_rc:?}");

        // WM_MOUSELEAVE hides floating tooltip cleanly
        unsafe {
            SendMessageW(hwnd, WM_MOUSELEAVE, WPARAM(0), LPARAM(0));
        }
        pump();
        assert!(
            !unsafe { IsWindowVisible(tip_hwnd).as_bool() },
            "floating tooltip HWND must hide on WM_MOUSELEAVE"
        );

        // Destroying popup must destroy its tooltip HWND cleanly
        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump();
        assert!(
            !unsafe { IsWindow(tip_hwnd).as_bool() },
            "tooltip HWND must be destroyed on popup WM_DESTROY"
        );
    }

    #[test]
    fn selection_popup_applies_display_spacing_live_for_translations_and_word_cards() {
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, DispatchMessageW, GetWindowRect, PeekMessageW, TranslateMessage, MSG,
            PM_REMOVE,
        };

        let pump = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };

        let mut disp = DisplaySettings {
            spacing: 0,
            ..DisplaySettings::default()
        };
        let popup = SelectionPopup::create(Palette::for_dark(true), disp.clone(), |_| {})
            .expect("create popup");
        let hwnd = popup.hwnd();

        let multi_line = "第一段较长译文用于验证划词浮窗在折成多行时严格按照用户设置的译文间距渲染行高，避免高间距被截断或忽略。\n第二段译文用于验证段落之间同样跟随间距变化。";
        popup.start_card(RichText::plain("src"), 0, 140, 140, "译文", "…", false, false);
        popup.complete(&RichText::plain(multi_line), false, "100 ms", false, None);
        pump();

        let height_now = || unsafe {
            let mut rc = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rc);
            rc.bottom - rc.top
        };

        let h0 = height_now();
        disp.spacing = 6;
        popup.set_display(disp.clone());
        let h6 = height_now();
        disp.spacing = 16;
        popup.set_display(disp.clone());
        let h16 = height_now();
        disp.spacing = 24;
        popup.set_display(disp.clone());
        let h24 = height_now();
        assert!(
            h0 < h6 && h6 < h16 && h16 < h24,
            "normal popup height must strictly grow across spacing 0..24: h0={h0}, h6={h6}, h16={h16}, h24={h24}"
        );

        // Word Card mode must also honor display.spacing (previously hardcoded dyLineSpacing = 22).
        let wc = r#"{"headword":"alignment","phonetic":"/əˈlaɪn.mənt/","senses":[{"pos":"n.","meaning":"排列，对齐；一致性，协调"}],"examples":[{"en":"The alignments of the stars were believed to influence human destiny.","zh":"星星的排列被认为会影响人类的命运。"}]}"#;
        disp.spacing = 0;
        popup.set_display(disp.clone());
        popup.start_card(RichText::plain("alignment"), 0, 140, 140, "词卡释义", "…", false, false);
        popup.set_word_card_mode(true, false);
        popup.complete(&RichText::plain(wc), false, "120 ms", false, None);
        pump();
        let wc0 = height_now();
        disp.spacing = 12;
        popup.set_display(disp.clone());
        let wc12 = height_now();
        disp.spacing = 24;
        popup.set_display(disp.clone());
        let wc24 = height_now();
        assert!(
            wc0 + 20 < wc12 && wc12 + 20 < wc24,
            "word card popup height must visibly scale across spacing 0..24: wc0={wc0}, wc12={wc12}, wc24={wc24}"
        );

        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump();
    }

    #[test]
    fn smooth_stream_reveal_and_liquid_ink_fade_settles_to_full_ink_and_stops_timer() {
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        };

        let pump = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };

        let popup = SelectionPopup::create(
            Palette::for_dark(true),
            DisplaySettings::default(),
            |_| {},
        )
        .expect("create popup");
        let hwnd = popup.hwnd();

        popup.start_card(
            RichText::plain("Streaming smoothness test"),
            0,
            180,
            180,
            "划词翻译",
            "正在翻译…",
            false,
            false,
        );
        let burst = "这是一段用于验证六十帧丝滑渐显与高度缓动动画的流式译文内容，确保在不同性能设备上都能平滑逐字展开而不会一次性突兀刷屏。";
        popup.update_progress(&RichText::plain(burst), "正在生成译文…");

        // Inspect synchronously before pumping OS WM_TIMER messages (which may already have
        // queued on busy CI runners): revealer must pace gradually and start soft ink fade-in.
        let (initial_shown, has_fade, is_running_timer) = POPUP_INST.with(|c| {
            let b = c.borrow();
            let p = b.as_ref().unwrap();
            (
                p.result_box.get_text().chars().count(),
                p.result_box.has_active_fade(),
                p.anim_running,
            )
        });
        pump();
        assert!(
            initial_shown > 0 && initial_shown < burst.chars().count(),
            "expected smooth paced reveal (< {} chars), got {initial_shown}",
            burst.chars().count()
        );
        assert!(has_fade, "newly revealed streaming chars should start soft ink fade-in");
        assert!(is_running_timer, "60fps TIMER_ANIM must be active during streaming");

        // Advance several 60fps ticks -> shown length grows monotonically
        for _ in 0..4 {
            std::thread::sleep(std::time::Duration::from_millis(16));
            unsafe {
                SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
            }
            pump();
        }
        let mid_shown = POPUP_INST.with(|c| c.borrow().as_ref().unwrap().result_box.get_text().chars().count());
        assert!(
            mid_shown > initial_shown,
            "stream revealer must advance smoothly on TIMER_ANIM: initial={initial_shown}, mid={mid_shown}"
        );

        // Complete immediately exposes 100% of final text in result_box while gliding trailing fade
        let final_txt = format!("{burst}最终完成。");
        popup.complete(&RichText::plain(&final_txt), false, "260 ms", false, None);
        pump();
        let shown_on_complete = POPUP_INST.with(|c| c.borrow().as_ref().unwrap().result_box.get_text());
        assert_eq!(shown_on_complete, final_txt);

        // Wait past fade + stagger window and tick TIMER_ANIM -> fade must finish and stop timer (0% idle CPU)
        std::thread::sleep(std::time::Duration::from_millis(450));
        unsafe {
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
        }
        pump();
        let (fade_after, timer_after) = POPUP_INST.with(|c| {
            let b = c.borrow();
            let p = b.as_ref().unwrap();
            (p.result_box.has_active_fade(), p.anim_running)
        });
        assert!(!fade_after, "all fade cohorts must settle cleanly to full ink");
        assert!(!timer_after, "TIMER_ANIM must auto-stop at 0% idle CPU once fade settles");

        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump();
    }

    #[test]
    fn spring_bounds_glides_smoothly_without_overshoot_and_retargets_cleanly() {
        let start = RECT {
            left: 200,
            top: 200,
            right: 636,
            bottom: 350,
        };
        let target_line2 = RECT {
            left: 200,
            top: 200,
            right: 636,
            bottom: 384,
        };
        let target_line3 = RECT {
            left: 200,
            top: 180,
            right: 636,
            bottom: 416,
        };
        let mut spring = SpringBounds::from_rect(start);
        let mut heights = vec![start.bottom - start.top];

        // 5 frames toward line 2 -> smooth ease-in (first step smaller than peak step) & no overshoot
        for _ in 0..5 {
            let (r, moving) = spring.step_toward(target_line2, 0.016, BOUNDS_SPRING_OMEGA);
            assert!(moving);
            let h = r.bottom - r.top;
            assert!(h >= *heights.last().unwrap(), "height must not dip mid-growth");
            assert!(h <= target_line2.bottom - target_line2.top, "must not overshoot line 2");
            heights.push(h);
        }
        let first_delta = heights[1] - heights[0];
        let peak_delta = heights.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(
            peak_delta >= first_delta && first_delta > 0,
            "critically damped spring should accelerate smoothly: deltas={:?}",
            heights.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>()
        );

        // Retarget mid-flight to line 3 (including upward top shift near screen bottom) ->
        // strictly monotonic height growth, zero overshoot, settles cleanly within 45 frames
        let final_h = target_line3.bottom - target_line3.top;
        let mut settled = false;
        let mut last_r = spring.current_rect();
        for _ in 0..45 {
            let (r, moving) = spring.step_toward(target_line3, 0.016, BOUNDS_SPRING_OMEGA);
            let h = r.bottom - r.top;
            assert!(h >= last_r.bottom - last_r.top, "retarget must stay monotonic");
            assert!(h <= final_h, "retarget must never overshoot: h={h}, target={final_h}");
            last_r = r;
            if !moving {
                settled = true;
                break;
            }
        }
        assert!(settled, "spring must settle cleanly within ~720ms");
        assert_eq!(last_r, target_line3);
    }

    #[test]
    fn selection_popup_elongates_without_flicker_scroll_bounce_layered_style_or_width_drift() {
        use windows::Win32::UI::Controls::RichEdit::EM_GETSCROLLPOS;
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, DispatchMessageW, GetWindowLongPtrW, GetWindowRect, PeekMessageW,
            TranslateMessage, GWL_EXSTYLE, GWL_STYLE, MSG, PM_REMOVE, WS_CLIPCHILDREN,
            WS_EX_LAYERED,
        };

        let pump = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };

        let popup = SelectionPopup::create(
            Palette::for_dark(true),
            DisplaySettings::default(),
            |_| {},
        )
        .expect("create popup");
        let hwnd = popup.hwnd();

        // 1. WS_CLIPCHILDREN must be enabled so parent D2D paints never wipe child RichEdit pixels,
        //    and WS_EX_LAYERED must NOT be enabled permanently on creation.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
        let ex_init = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        assert_ne!(
            style & (WS_CLIPCHILDREN.0 as isize),
            0,
            "SelectionPopup must carry WS_CLIPCHILDREN to prevent child text flicker"
        );
        assert_eq!(
            ex_init & (WS_EX_LAYERED.0 as isize),
            0,
            "SelectionPopup should only enable WS_EX_LAYERED transiently during fade-in"
        );

        popup.start_card(
            RichText::plain("Multi-line elongation smoothness verification"),
            0,
            180,
            180,
            "划词翻译",
            "正在翻译…",
            false,
            false,
        );
        pump();

        let rect_now = || unsafe {
            let mut rc = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rc);
            rc
        };
        let initial_rc = rect_now();
        let initial_h = initial_rc.bottom - initial_rc.top;

        // Stream a multi-line paragraph that wraps across 4+ lines
        let multi = "这是一段用于验证划词翻译窗口在流式输出自动换行拉长时，能够保持零闪烁、无滚动条跳动、无分层表面撕裂，并以苹果式临界阻尼弹簧丝滑伸展的多行测试译文。\n第二段继续追加多行文本以确认高度连续平滑增长且首行始终稳固不动。";
        popup.update_progress(&RichText::plain(multi), "正在生成译文…");

        let mut observed_heights = vec![initial_h];
        let mut saw_intermediate_height = false;
        // Silence OS 16ms TIMER_ANIM during synthetic frame stepping so a slow D2D paint
        // under heavy parallel test load cannot cause `pump()` to drain 25+ OS timer ticks
        // in one iteration (leaving `p.anim_running` intact to verify `stop_anim()` at end).
        unsafe {
            let _ = KillTimer(hwnd, TIMER_ANIM);
        }
        for _ in 0..40 {
            POPUP_INST.with(|c| {
                if let Some(p) = c.borrow_mut().as_mut() {
                    p.last_anim_tick = Some(Instant::now() - std::time::Duration::from_millis(16));
                }
            });
            unsafe {
                SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
            }
            pump();

            let r = rect_now();
            let h = r.bottom - r.top;
            let prev_h = *observed_heights.last().unwrap();
            assert!(
                h >= prev_h,
                "streaming elongation height regressed: prev={prev_h}, cur={h}"
            );
            if h > initial_h {
                // Once elongating, WS_EX_LAYERED must have been stripped for tear-free DWM resizing
                let ex_now = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
                assert_eq!(
                    ex_now & (WS_EX_LAYERED.0 as isize),
                    0,
                    "WS_EX_LAYERED must be cleared before/during animated elongation"
                );
            }
            // Verify result_box stays pinned at scroll y == 0 (no vertical line-1 bounce)
            // and never drifts wider than the popup window during measurement probes.
            POPUP_INST.with(|c| {
                let b = c.borrow();
                let p = b.as_ref().unwrap();
                let mut sp = POINT::default();
                unsafe {
                    SendMessageW(
                        p.result_box.hwnd,
                        EM_GETSCROLLPOS,
                        WPARAM(0),
                        LPARAM(&mut sp as *mut POINT as isize),
                    );
                }
                assert_eq!(
                    sp.y, 0,
                    "result_box must stay pinned at scroll y=0 while auto-expanding (got y={})",
                    sp.y
                );
                let mut rb_rc = RECT::default();
                unsafe {
                    let _ = GetWindowRect(p.result_box.hwnd, &mut rb_rc);
                }
                assert!(
                    (rb_rc.right - rb_rc.left) < (r.right - r.left),
                    "result_box width ({}) must never exceed popup width ({})",
                    rb_rc.right - rb_rc.left,
                    r.right - r.left
                );
                if let Some(tgt) = p.target_bounds {
                    if h > initial_h && h < (tgt.bottom - tgt.top) {
                        saw_intermediate_height = true;
                    }
                }
            });
            observed_heights.push(h);
        }

        let grown_h = *observed_heights.last().unwrap();
        assert!(
            grown_h > initial_h + 40,
            "expected multi-line streaming popup to elongate substantially: initial={initial_h}, grown={grown_h}"
        );
        assert!(
            saw_intermediate_height,
            "expected smooth intermediate spring heights during elongation, got {:?}",
            observed_heights
        );

        // Complete seamlessly glides into final settled height and stops TIMER_ANIM cleanly
        popup.complete(&RichText::plain(multi), false, "320 ms", false, None);
        pump();
        std::thread::sleep(std::time::Duration::from_millis(450));
        unsafe {
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
        }
        pump();
        let (gliding_after, timer_after, ex_final) = POPUP_INST.with(|c| {
            let b = c.borrow();
            let p = b.as_ref().unwrap();
            (
                p.bounds_gliding,
                p.anim_running,
                unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) },
            )
        });
        assert!(!gliding_after, "spring glide must finish cleanly after completion");
        assert!(!timer_after, "TIMER_ANIM must auto-stop at 0% idle CPU");
        assert_eq!(ex_final & (WS_EX_LAYERED.0 as isize), 0);

        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump();
    }

    #[test]
    fn footer_mode_keeps_chips_on_cancel_and_partial_error() {
        assert_eq!(resolve_popup_footer_mode(true, false, true), PopupFooterMode::Running);
        assert_eq!(resolve_popup_footer_mode(true, true, true), PopupFooterMode::Running);
        assert_eq!(
            resolve_popup_footer_mode(false, true, true),
            PopupFooterMode::ResultActions
        );
        assert_eq!(
            resolve_popup_footer_mode(false, true, false),
            PopupFooterMode::ResultActions
        );
        assert_eq!(
            resolve_popup_footer_mode(false, false, true),
            PopupFooterMode::StatusOnly
        );
        assert_eq!(
            resolve_popup_footer_mode(false, false, false),
            PopupFooterMode::Minimal
        );
        assert_eq!(popup_footer_height_logical(false, true, true), 42);
        assert_eq!(popup_footer_height_logical(true, true, true), 36);
        assert_eq!(popup_footer_height_logical(false, false, false), 14);
        assert_eq!(POPUP_CARD_MIN_W, 340);
    }

    #[test]
    fn popup_cancel_partial_error_grips_narrow_header_and_capturechanged_live_win32() {
        use windows::Win32::Graphics::Gdi::UpdateWindow;
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        };

        let pump = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };

        let popup = SelectionPopup::create(
            Palette::for_dark(true),
            DisplaySettings::default(),
            |_| {},
        )
        .expect("create popup");
        let hwnd = popup.hwnd();

        // 1. Loading/running state must expose GripBR & GripTL
        popup.start_card(
            RichText::plain("hello world"),
            0,
            200,
            200,
            "划词翻译",
            "正在翻译…",
            false,
            false,
        );
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        pump();
        POPUP_INST.with(|c| {
            let b = c.borrow();
            let p = b.as_ref().unwrap();
            assert!(
                p.hits.iter().any(|h| h.id == PopupHit::GripBR),
                "GripBR must be emitted during loading state"
            );
            assert!(
                p.hits.iter().any(|h| h.id == PopupHit::GripTL),
                "GripTL must be emitted during loading state"
            );
            assert!(
                p.hits.iter().any(|h| h.id == PopupHit::Cancel),
                "Cancel button must be present while running"
            );
        });

        // 2. Cancel with partial result -> non-empty status MUST NOT suppress footer chips or grips!
        popup.update_progress(&RichText::plain("部分译文已生成"), "正在翻译…");
        popup.set_cancelled();
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        pump();
        POPUP_INST.with(|c| {
            let b = c.borrow();
            let p = b.as_ref().unwrap();
            assert!(!p.status.is_empty(), "status should show cancellation message");
            assert!(
                p.hits.iter().any(|h| h.id == PopupHit::Favourite),
                "Favourite footer chip vanished after cancel with partial result"
            );
            assert!(
                p.hits.iter().any(|h| h.id == PopupHit::Speech),
                "Speech footer chip vanished after cancel with partial result"
            );
            assert!(p.hits.iter().any(|h| h.id == PopupHit::GripBR));
            assert!(p.hits.iter().any(|h| h.id == PopupHit::GripTL));
        });

        // 3. Partial error with partial result -> chips & grips must stay available!
        popup.complete(
            &RichText::plain("网络连接中断"),
            true,
            "",
            false,
            None,
        );
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        pump();
        POPUP_INST.with(|c| {
            let b = c.borrow();
            let p = b.as_ref().unwrap();
            assert!(p.status_error);
            assert!(p.hits.iter().any(|h| h.id == PopupHit::Favourite));
            assert!(p.hits.iter().any(|h| h.id == PopupHit::GripBR));
            assert!(p.hits.iter().any(|h| h.id == PopupHit::GripTL));
        });

        // 4. Narrow min width (340 logical px) + "已复制" must preserve positive DragHeader width
        popup.set_copied_feedback(true);
        POPUP_INST.with(|c| {
            let mut b = c.borrow_mut();
            let p = b.as_mut().unwrap();
            let min_w = p.px(POPUP_CARD_MIN_W);
            let min_h = p.px(180);
            p.manual_bounds = Some(RECT {
                left: 100,
                top: 100,
                right: 100 + min_w,
                bottom: 100 + min_h,
            });
            p.place_window();
            p.repaint();
        });
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        pump();
        POPUP_INST.with(|c| {
            let b = c.borrow();
            let p = b.as_ref().unwrap();
            let drag = p
                .hits
                .iter()
                .find(|h| h.id == PopupHit::DragHeader)
                .expect("DragHeader hitbox missing");
            let lang = p
                .hits
                .iter()
                .find(|h| h.id == PopupHit::TargetLang)
                .expect("TargetLang hitbox missing");
            assert!(
                drag.rect.right - drag.rect.left >= 40.0,
                "DragHeader collapsed at min_w: {:?}",
                drag.rect
            );
            assert!(
                drag.rect.right <= lang.rect.left + 0.5,
                "DragHeader overlaps TargetLang: drag={:?}, lang={:?}",
                drag.rect,
                lang.rect
            );
        });

        // 5. WM_CAPTURECHANGED clears wedged drag_kind & pressed so is_dragging() recovers
        POPUP_INST.with(|c| {
            let mut b = c.borrow_mut();
            let p = b.as_mut().unwrap();
            p.drag_kind = Some((
                PopupHit::DragHeader,
                POINT { x: 120, y: 120 },
                RECT {
                    left: 100,
                    top: 100,
                    right: 440,
                    bottom: 280,
                },
            ));
            p.pressed = Some(PopupHit::DragHeader);
        });
        assert!(popup.is_dragging());
        unsafe {
            SendMessageW(hwnd, WM_CAPTURECHANGED, WPARAM(0), LPARAM(0));
        }
        pump();
        assert!(
            !popup.is_dragging(),
            "WM_CAPTURECHANGED must clear drag_kind so is_dragging() never wedges"
        );
        POPUP_INST.with(|c| {
            let b = c.borrow();
            let p = b.as_ref().unwrap();
            assert!(p.pressed.is_none(), "WM_CAPTURECHANGED must clear pressed");
        });

        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump();
    }
}
