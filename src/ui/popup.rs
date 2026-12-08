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
use crate::platform::theme::{
    decorate_window, monitor_at, scale_px, set_window_border_color, MonitorMetrics,
};
use crate::ui::d2d::{BtnStyle, Canvas, D2dSurface, HitBox, IconKind};
use crate::ui::palette::Palette;
use crate::ui::richedit::RichEditBox;
use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use std::time::Instant;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, EndPaint, InvalidateRect, HDC, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, GetClientRect,
    GetCursorPos, GetWindowRect, KillTimer, LoadCursorW, RegisterClassExW, SetCursor,
    SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, TrackPopupMenuEx, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, IDC_SIZENWSE, MF_CHECKED, MF_STRING, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SW_HIDE, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_TOPALIGN, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WM_PRINTCLIENT, WM_SETCURSOR, WM_SIZE, WM_TIMER,
    WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const MA_NOACTIVATE: isize = 3;
const TIMER_ANIM: usize = 901;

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
    Aligned,
    Favourite,
    Speech,
    Compare,
    Polish,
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
    running: bool,
    anim_start: Instant,
    latency_badge: String,
    target_code: String,
    copy_feedback: bool,
    source_copied_feedback: bool,
    menu_open: bool,
    is_screenshot: bool,
    has_segments: bool,
    is_favourite: bool,
    speaking: bool,
    manual_bounds: Option<RECT>,
    drag_kind: Option<(PopupHit, POINT, RECT)>,
    res_scroll_track: Option<D2D_RECT_F>,
    orig_scroll_track: Option<D2D_RECT_F>,
    hits: Vec<HitBox<PopupHit>>,
    hover: Option<PopupHit>,
    pressed: Option<PopupHit>,
    on_action: Option<Box<dyn Fn(PopupAction)>>,
}

thread_local! {
    static POPUP_INST: RefCell<Option<PopupInner>> = const { RefCell::new(None) };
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
                WS_POPUP,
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
            3,
            false,
        )?;
        result_box.set_visible(false);
        orig_box.set_visible(false);

        let inner = PopupInner {
            hwnd,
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
            running: false,
            anim_start: Instant::now(),
            latency_badge: String::new(),
            target_code: "auto".into(),
            copy_feedback: false,
            source_copied_feedback: false,
            menu_open: false,
            is_screenshot: false,
            has_segments: false,
            is_favourite: false,
            speaking: false,
            manual_bounds: None,
            drag_kind: None,
            res_scroll_track: None,
            orig_scroll_track: None,
            hits: Vec::new(),
            hover: None,
            pressed: None,
            on_action: Some(Box::new(on_action)),
        };
        POPUP_INST.with(|c| *c.borrow_mut() = Some(inner));
        Ok(Self { hwnd })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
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
                .map(|p| p.result.clone())
                .unwrap_or_default()
        })
    }

    pub fn anchor(&self) -> POINT {
        POPUP_INST.with(|c| {
            c.borrow()
                .as_ref()
                .map_or(POINT::default(), |p| p.anchor)
        })
    }

    pub fn offer_badge(&self, text: RichText, source_hwnd: isize, x: i32, y: i32) {
        POPUP_INST.with(|c| {
            let mut borrow = c.borrow_mut();
            let Some(p) = borrow.as_mut() else { return };
            p.reset_state();
            p.selection = text;
            p.source_hwnd = source_hwnd;
            p.anchor = POINT { x, y };
            p.monitor = monitor_at(x, y);
            p.dpi = p.monitor.dpi;
            p.mode = PopupMode::Badge;
            p.result_box.set_visible(false);
            p.orig_box.set_visible(false);
            p.place_window();
            p.repaint();
        });
    }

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
        POPUP_INST.with(|c| {
            let mut borrow = c.borrow_mut();
            let Some(p) = borrow.as_mut() else { return };
            p.stop_anim();
            p.selection = selection;
            p.source_hwnd = source_hwnd;
            p.anchor = POINT { x, y };
            p.monitor = monitor_at(x, y);
            p.dpi = p.monitor.dpi;
            p.mode = PopupMode::Card;
            p.heading = heading.to_string();
            p.status = status.to_string();
            p.status_error = false;
            p.running = true;
            p.anim_start = Instant::now();
            p.result = RichText::default();
            p.latency_badge.clear();
            p.copy_feedback = false;
            p.source_copied_feedback = false;
            p.is_screenshot = is_screenshot;
            p.has_segments = false;
            p.is_favourite = false;
            p.speaking = false;
            p.dismiss_on_focus_loss = dismiss_on_focus_loss;
            p.show_original = false;
            p.manual_bounds = None;
            p.sync_editors();
            p.result_box.set_text_color(p.palette.muted);
            p.result_box.set_plain(status);
            p.result_box.set_visible(true);
            p.orig_box.set_visible(false);
            p.start_anim();
            p.place_window();
            p.repaint();
        });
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
            p.result = partial.clone();
            p.status = status.to_string();
            p.status_error = false;
            let formatted = format_popup_rich(partial);
            p.result_box.set_text_color(p.palette.ink);
            p.result_box.set_rich_text(&formatted);
            p.place_window();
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
        POPUP_INST.with(|c| {
            let mut borrow = c.borrow_mut();
            let Some(p) = borrow.as_mut() else { return };
            p.stop_anim();
            p.running = false;
            if let Some(h) = heading_override {
                p.heading = h.to_string();
            }
            if error {
                if p.result.text.is_empty() {
                    p.status.clear();
                    p.result_box.set_text_color(p.palette.error);
                    p.result_box.set_plain(&result.text);
                } else {
                    p.status = result.text.clone();
                    p.status_error = true;
                }
            } else {
                p.status.clear();
                p.status_error = false;
                p.result = result.clone();
                p.latency_badge = latency_label.to_string();
                p.has_segments = has_segments;
                let formatted = format_popup_rich(result);
                p.result_box.set_text_color(p.palette.ink);
                p.result_box.set_rich_text(&formatted);
            }
            p.place_window();
            p.repaint();
        });
    }

    pub fn set_cancelled(&self) {
        POPUP_INST.with(|c| {
            let mut borrow = c.borrow_mut();
            let Some(p) = borrow.as_mut() else { return };
            p.stop_anim();
            p.running = false;
            if p.result.text.is_empty() {
                p.status.clear();
                p.result_box.set_text_color(p.palette.muted);
                p.result_box.set_plain("已取消翻译。");
            } else {
                p.status = "已取消翻译。".into();
                p.status_error = false;
            }
            p.place_window();
            p.repaint();
        });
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
                p.palette = palette;
                p.sync_editors();
                if p.mode != PopupMode::Hidden {
                    let is_badge = p.mode == PopupMode::Badge;
                    decorate_window(p.hwnd, palette.dark, None, None, !is_badge, false);
                    set_window_border_color(
                        p.hwnd,
                        if is_badge {
                            None
                        } else {
                            Some(palette.border_accent)
                        },
                    );
                    p.repaint();
                }
            }
        });
    }

    pub fn set_display(&self, display: DisplaySettings) {
        POPUP_INST.with(|c| {
            if let Some(p) = c.borrow_mut().as_mut() {
                p.display = display;
                p.sync_editors();
                if p.mode != PopupMode::Hidden {
                    p.place_window();
                    p.repaint();
                }
            }
        });
    }

    pub fn dismiss(&self) {
        POPUP_INST.with(|c| {
            if let Ok(mut b) = c.try_borrow_mut() {
                if let Some(p) = b.as_mut() {
                    p.reset_state();
                    p.surface.discard();
                    unsafe {
                        let _ = ShowWindow(p.hwnd, SW_HIDE);
                    }
                }
            }
        });
    }
}

impl PopupInner {
    fn px(&self, logical: i32) -> i32 {
        scale_px(logical, self.dpi)
    }

    fn reset_state(&mut self) {
        self.stop_anim();
        self.mode = PopupMode::Hidden;
        self.pinned = false;
        self.show_original = false;
        self.running = false;
        self.source_hwnd = 0;
        self.manual_bounds = None;
        self.drag_kind = None;
        self.hover = None;
        self.pressed = None;
        self.copy_feedback = false;
        self.source_copied_feedback = false;
        self.speaking = false;
        self.menu_open = false;
        self.status.clear();
        self.latency_badge.clear();
        self.result_box.set_visible(false);
        self.orig_box.set_visible(false);
    }

    fn sync_editors(&mut self) {
        self.result_box.update_appearance(
            self.palette.card,
            if self.running && self.result.text.is_empty() {
                self.palette.muted
            } else {
                self.palette.ink
            },
            &self.display.font_family,
            self.display.font_size,
            self.display.spacing,
        );
        self.orig_box.update_appearance(
            self.palette.subtle,
            self.palette.muted,
            &self.display.font_family,
            (self.display.font_size - 1).max(9),
            3,
        );
    }

    fn start_anim(&self) {
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_ANIM, 24, None);
        }
    }

    fn stop_anim(&self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_ANIM);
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
                RECT {
                    left: x,
                    top: y,
                    right: x + sz,
                    bottom: y + sz,
                }
            }
            PopupMode::Card => {
                if let Some(mb) = self.manual_bounds {
                    mb
                } else {
                    let base_w = if self.is_screenshot { 456 } else { 420 };
                    let w = self
                        .px(base_w)
                        .min((work.right - work.left - self.px(32)).max(self.px(280)));
                    let head_h = self.px(38);
                    let foot_h = if !self.running && !self.result.text.is_empty() {
                        self.px(38)
                    } else if self.running || !self.status.is_empty() {
                        self.px(32)
                    } else {
                        self.px(10)
                    };
                    let inner_w = w - self.px(28);
                    let display_txt = if self.result.text.is_empty() {
                        &self.status
                    } else {
                        &self.result.text
                    };
                    let max_body = self
                        .px(240)
                        .min((work.bottom - work.top - self.px(150)).max(self.px(64)));
                    let body_h = self
                        .estimate_text_height(
                            display_txt,
                            inner_w,
                            self.display.font_size,
                            self.display.spacing,
                        )
                        .clamp(self.px(48), max_body);
                    let orig_h = if self.show_original && !self.selection.text.is_empty() {
                        self.estimate_text_height(
                            &self.selection.text,
                            inner_w - self.px(16),
                            (self.display.font_size - 1).max(9),
                            3,
                        )
                        .clamp(self.px(42), self.px(110))
                            + self.px(24)
                    } else {
                        0
                    };
                    let h = head_h + self.px(14) + body_h + orig_h + foot_h;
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
            }
        };

        let w = (bounds.right - bounds.left).max(1);
        let h = (bounds.bottom - bounds.top).max(1);
        let is_badge = self.mode == PopupMode::Badge;
        let apply_chrome = || {
            decorate_window(self.hwnd, self.palette.dark, None, None, !is_badge, false);
            set_window_border_color(
                self.hwnd,
                if is_badge {
                    None
                } else {
                    Some(self.palette.border_accent)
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
        self.layout_children(w, h);
    }

    fn layout_children(&mut self, w: i32, h: i32) {
        if self.mode != PopupMode::Card {
            self.result_box.set_visible(false);
            self.orig_box.set_visible(false);
            return;
        }
        let head_h = self.px(38);
        let foot_h = if !self.running && !self.result.text.is_empty() {
            self.px(38)
        } else if self.running || !self.status.is_empty() {
            self.px(32)
        } else {
            self.px(10)
        };
        let pad_x = self.px(14);
        let top = head_h + self.px(8);
        let bottom = (h - foot_h - self.px(6)).max(top + self.px(24));

        if self.show_original && !self.selection.text.is_empty() {
            let avail = bottom - top;
            let orig_box_h = (avail / 3).clamp(self.px(44), self.px(110));
            let res_bottom = (bottom - orig_box_h - self.px(26)).max(top + self.px(24));
            self.result_box.reposition_noactivate(RECT {
                left: pad_x,
                top,
                right: w - pad_x,
                bottom: res_bottom,
            });
            self.result_box.set_visible(true);
            let orig_top = res_bottom + self.px(22);
            self.orig_box.reposition_noactivate(RECT {
                left: pad_x + self.px(6),
                top: orig_top,
                right: w - pad_x - self.px(6),
                bottom: (bottom - self.px(4)).max(orig_top + self.px(20)),
            });
            self.orig_box.set_visible(true);
        } else {
            self.result_box.reposition_noactivate(RECT {
                left: pad_x,
                top,
                right: w - pad_x,
                bottom,
            });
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
        let is_word_sel = is_word(&self.selection.text);
        let has_seg = self.has_segments;
        let fav = self.is_favourite;
        let speaking = self.speaking;
        let copied = self.copy_feedback;
        let src_copied = self.source_copied_feedback;
        let target_pill = short_lang_pill(&self.target_code);
        let latency = self.latency_badge.clone();
        let dpi = self.dpi;

        let res_scroll = self.result_box.scroll_state();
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
            let head_h = 38.0 * sc;
            // Header surface (`#F5F8FD` / `#232B3A`)
            c.fill_rect(
                D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: w,
                    bottom: head_h,
                },
                pal.subtle,
                1.0,
            );
            c.draw_line(0.0, head_h, w, head_h, pal.border, 1.0, 1.0);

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
                left: 12.0 * sc,
                top: (head_h - logo_sz) * 0.5,
                right: 12.0 * sc + logo_sz,
                bottom: (head_h + logo_sz) * 0.5,
            };
            c.draw_brand_logo(logo_r);

            // Header action buttons (right to left)
            let btn_h = 24.0 * sc;
            let btn_y = (head_h - btn_h) * 0.5;
            let mut rx = w - 8.0 * sc;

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
                BtnStyle::Ghost,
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
                if copied { BtnStyle::SoftAccent } else { BtnStyle::Ghost },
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
                    BtnStyle::Ghost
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
                    BtnStyle::Ghost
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
            let lang_w = ((target_pill.chars().count() as f32) * 11.5 + 24.0).clamp(52.0, 82.0) * sc;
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

            // Heading text + draggable header region
            let title_r = D2D_RECT_F {
                left: logo_r.right + 7.0 * sc,
                top: 0.0,
                right: (lang_r.left - 6.0 * sc).max(logo_r.right + 20.0 * sc),
                bottom: head_h,
            };
            c.draw_text(&heading, title_r, 12.5 * sc, 2, 0, pal.ink, false);
            new_hits.push(HitBox {
                id: PopupHit::DragHeader,
                rect: D2D_RECT_F {
                    left: 12.0 * sc,
                    top: 0.0,
                    right: lang_r.left,
                    bottom: head_h,
                },
                enabled: true,
            });

            // Original collapsed card frame
            let foot_h = if !running && has_result {
                38.0 * sc
            } else if running || !status.is_empty() {
                32.0 * sc
            } else {
                10.0 * sc
            };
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
                    left: 12.0 * sc,
                    top: (ob.top - wp.top) as f32 - 18.0 * sc,
                    right: w - 12.0 * sc,
                    bottom: (ob.bottom - wp.top) as f32 + 4.0 * sc,
                };
                c.fill_round_rect(box_r, 8.0 * sc, pal.subtle, 1.0);
                c.stroke_round_rect(box_r, 8.0 * sc, pal.border, 1.0, 1.0);
                c.draw_text(
                    "原文",
                    D2D_RECT_F {
                        left: box_r.left + 8.0 * sc,
                        top: box_r.top + 2.0 * sc,
                        right: box_r.right - 8.0 * sc,
                        bottom: box_r.top + 18.0 * sc,
                    },
                    10.5 * sc,
                    1,
                    0,
                    pal.muted,
                    false,
                );
            }

            // Footer area
            let fy = h - foot_h;
            if running || !status.is_empty() {
                c.draw_line(0.0, fy, w, fy, pal.border, 1.0, 1.0);
                let mut text_right = w - 12.0 * sc;
                if running {
                    let cw = 64.0 * sc;
                    let ch = 22.0 * sc;
                    let cr = D2D_RECT_F {
                        left: w - 10.0 * sc - cw,
                        top: fy + (foot_h - ch) * 0.5,
                        right: w - 10.0 * sc,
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
                    text_right = cr.left - 8.0 * sc;
                }
                c.draw_text(
                    &status,
                    D2D_RECT_F {
                        left: 12.0 * sc,
                        top: fy,
                        right: text_right,
                        bottom: h,
                    },
                    11.5 * sc,
                    0,
                    0,
                    if status_error { pal.error } else { pal.muted },
                    false,
                );
            } else if has_result {
                c.draw_line(0.0, fy, w, fy, pal.border, 1.0, 1.0);
                let chip_h = 24.0 * sc;
                let cy = fy + (foot_h - chip_h) * 0.5;
                let mut cx = 10.0 * sc;

                let mut push_chip = |id: PopupHit, label: &str, ic: IconKind, active: bool| {
                    let cw = (label.chars().count() as f32 * 11.5 + 32.0) * sc;
                    let cr = D2D_RECT_F {
                        left: cx,
                        top: cy,
                        right: cx + cw,
                        bottom: cy + chip_h,
                    };
                    if cr.right < w - 54.0 * sc {
                        c.draw_pill_button(
                            cr,
                            label,
                            Some(ic),
                            if active {
                                BtnStyle::SoftAccent
                            } else {
                                BtnStyle::Secondary
                            },
                            hover == Some(id),
                            pressed == Some(id),
                            false,
                            dpi,
                            &pal,
                        );
                        new_hits.push(HitBox {
                            id,
                            rect: cr,
                            enabled: true,
                        });
                        cx = cr.right + 4.0 * sc;
                    }
                };

                if is_scr {
                    push_chip(PopupHit::EditSource, "校正", IconKind::Wand, false);
                    if has_sel {
                        push_chip(
                            PopupHit::CopySource,
                            if src_copied { "已复原文" } else { "复制原文" },
                            IconKind::Copy,
                            src_copied,
                        );
                    }
                }
                if is_word_sel {
                    push_chip(PopupHit::WordCard, "词卡", IconKind::Book, false);
                }
                if has_seg {
                    push_chip(PopupHit::Aligned, "对照", IconKind::Columns, false);
                }
                push_chip(
                    PopupHit::Favourite,
                    if fav { "已藏" } else { "收藏" },
                    if fav { IconKind::StarFilled } else { IconKind::Star },
                    fav,
                );
                push_chip(
                    PopupHit::Speech,
                    if speaking { "停止" } else { "朗读" },
                    IconKind::Speaker,
                    speaking,
                );
                if has_sel {
                    push_chip(PopupHit::Compare, "复核", IconKind::Zap, false);
                    push_chip(PopupHit::Polish, "润色", IconKind::Wand, false);
                }

                if !latency.is_empty() {
                    c.draw_text(
                        &latency,
                        D2D_RECT_F {
                            left: cx,
                            top: fy,
                            right: w - 16.0 * sc,
                            bottom: h,
                        },
                        10.5 * sc,
                        1,
                        2,
                        pal.accent_text,
                        false,
                    );
                }

                // Bottom-right resize grip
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
            }

            // Sleek Fluent overlay pill scrollbars (zero mismatched scrollbar gutter)
            if let Some(st) = res_scroll {
                let track = D2D_RECT_F {
                    left: w - 12.0 * sc,
                    top: ((rb_win.top - wp_win.top) as f32).max(head_h + 6.0 * sc),
                    right: w - 2.0 * sc,
                    bottom: ((rb_win.bottom - wp_win.top) as f32).min(fy - 4.0 * sc),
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
                    left: w - 20.0 * sc,
                    top: ((ob_win.top - wp_win.top) as f32),
                    right: w - 12.0 * sc,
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

            // Crisp outer 1px border
            c.stroke_round_rect(
                D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: w,
                    bottom: h,
                },
                8.0 * sc,
                pal.border_accent,
                1.0,
                1.2,
            );
        });

        self.res_scroll_track = next_res_track;
        self.orig_scroll_track = next_orig_track;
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
            if wparam.0 == TIMER_ANIM {
                POPUP_INST.with(|c| {
                    if let Ok(b) = c.try_borrow() {
                        if let Some(p) = b.as_ref() {
                            if p.running {
                                p.repaint();
                            }
                        }
                    }
                });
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
            POPUP_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(p) = b.as_mut() {
                        p.dpi = new_dpi;
                        p.surface.discard();
                        match p.mode {
                            PopupMode::Hidden => {}
                            PopupMode::Badge => {
                                p.monitor = monitor_at(p.anchor.x, p.anchor.y);
                                p.dpi = new_dpi;
                                p.place_window();
                                p.repaint();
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
                                p.repaint();
                            }
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_SIZE => {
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
            POPUP_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(p) = b.as_mut() {
                        p.paint(hdc);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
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

            POPUP_INST.with(|c| {
                let Ok(mut borrow) = c.try_borrow_mut() else {
                    return;
                };
                let Some(p) = borrow.as_mut() else { return };
                if let Some((kind, start_pt, orig_rc)) = p.drag_kind {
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
                        return;
                    }
                    let mut cur = POINT::default();
                    let _ = GetCursorPos(&mut cur);
                    let dx = cur.x - start_pt.x;
                    let dy = cur.y - start_pt.y;
                    let work = p.monitor.work;
                    let min_w = p.px(284);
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
                                right: left + new_w.max(scale_px(284, next_mon.dpi)),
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
                    p.repaint();
                    return;
                }
                let next_hover = p.hit_test(x, y);
                if next_hover != p.hover {
                    p.hover = next_hover;
                    p.repaint();
                }
            });
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            POPUP_INST.with(|c| {
                if let Ok(mut b) = c.try_borrow_mut() {
                    if let Some(p) = b.as_mut() {
                        if p.hover.is_some() {
                            p.hover = None;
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
            let mut pending_lang_menu: Option<(D2D_RECT_F, String)> = None;
            let mut pending_polish_menu: Option<D2D_RECT_F> = None;

            POPUP_INST.with(|c| {
                let Ok(mut borrow) = c.try_borrow_mut() else {
                    return;
                };
                let Some(p) = borrow.as_mut() else { return };
                if p.drag_kind.take().is_some() {
                    let _ = ReleaseCapture();
                    p.pressed = None;
                    p.repaint();
                    return;
                }
                let prev = p.pressed.take();
                let hit = p.hit_test(x, y);
                if prev.is_some() && prev == hit {
                    match hit.unwrap() {
                        PopupHit::Badge => action = Some(PopupAction::TriggerTranslate),
                        PopupHit::TargetLang => {
                            if let Some(hb) = p.hits.iter().find(|h| h.id == PopupHit::TargetLang) {
                                p.menu_open = true;
                                pending_lang_menu = Some((hb.rect, p.target_code.clone()));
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
                                p.repaint();
                            }
                        }
                        PopupHit::Copy => action = Some(PopupAction::Copy),
                        PopupHit::CopySource => action = Some(PopupAction::CopySource),
                        PopupHit::Close => action = Some(PopupAction::Close),
                        PopupHit::Cancel => action = Some(PopupAction::Cancel),
                        PopupHit::EditSource => action = Some(PopupAction::EditSource),
                        PopupHit::WordCard => action = Some(PopupAction::WordCard),
                        PopupHit::Aligned => action = Some(PopupAction::AlignedReading),
                        PopupHit::Favourite => action = Some(PopupAction::ToggleFavourite),
                        PopupHit::Speech => action = Some(PopupAction::ToggleSpeech),
                        PopupHit::Compare => action = Some(PopupAction::CompareReview),
                        PopupHit::Polish => {
                            if let Some(hb) = p.hits.iter().find(|h| h.id == PopupHit::Polish) {
                                p.menu_open = true;
                                pending_polish_menu = Some(hb.rect);
                            }
                        }
                        _ => {}
                    }
                } else {
                    p.repaint();
                }
            });

            if let Some((anchor, cur_code)) = pending_lang_menu {
                let picked = show_target_lang_menu(hwnd, anchor, &cur_code);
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
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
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

fn show_target_lang_menu(hwnd: HWND, anchor: D2D_RECT_F, current_code: &str) -> Option<String> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for (i, &(code, label)) in TARGET_LANGUAGES.iter().enumerate() {
            let wlabel = HSTRING::from(label);
            let flags = if code == current_code {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, i + 1, &wlabel);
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
            TARGET_LANGUAGES
                .get((cmd.0 as usize) - 1)
                .map(|&(code, _)| code.to_string())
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
