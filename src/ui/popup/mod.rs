//! 方案 A · 晴空流体 (Fluent Mica) floating selection popup:
//! - Stage 1 (`Badge`): Non-activating crisp Direct2D Bluefeather hover trigger icon
//! - Stage 2 (`Card`): Elevated Fluent card with header (Pin / Original / Copy / Close),
//!   animated progress bar during OCR/streaming, seamless RichEdit result & collapsible
//!   original box, inline WebView2 KaTeX/Markdown preview, contextual footer chips
//!   (校正原文 / 词卡 / 对照 / 收藏 / 朗读), and smooth drag/resize grips.

mod footer;
mod layout;
mod paint;
mod wndproc;

pub use layout::cascade_avoid_overlap;

use crate::core::config::DisplaySettings;
use crate::core::document::format_popup_rich;
use crate::core::languages::is_word;
use crate::core::markdown::{
    has_complex_formula_or_table, has_markdown_syntax, render_translation_markdown, DocFeatures,
    IncrementalMarkdownState,
};
use crate::core::rich_text::RichText;
use crate::core::word_card::{
    extract_drill_chips, format_word_card_plain_copy, format_word_card_rich, DrillChip,
    WordCardData,
};
use crate::platform::theme::{
    decorate_window, monitor_at, scale_px, set_window_border_color, MonitorMetrics,
};
use crate::ui::d2d::{D2dSurface, HitBox};
use crate::ui::palette::Palette;
use crate::ui::preview_pane::InlinePreviewPane;
use crate::ui::richedit::{RichEditBox, StreamRevealer};
use crate::ui::webview_preview::{AssetResolver, WebViewEnvHub};
use crate::ui::win32_util::{PlacingGuard, SpringRect, DEFAULT_SPRING_OMEGA};
use layout::{place_popup_window, relayout_popup_in_place};
use paint::create_popup_tooltip_window;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
#[cfg(test)]
use std::time::Duration;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    InvalidateRect, RedrawWindow, RDW_ALLCHILDREN, RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetAncestor, GetWindowLongPtrW, GetWindowRect, IsWindow,
    IsWindowVisible, KillTimer, LoadCursorW, RegisterClassExW, SetLayeredWindowAttributes,
    SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, GA_ROOT, GWL_EXSTYLE, HWND_TOPMOST,
    IDC_ARROW, LWA_ALPHA, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, WNDCLASSEXW, WS_CLIPCHILDREN,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use wndproc::{handle_popup_preview_host_event, popup_wnd_proc};

#[inline]
pub(super) const fn d2d_rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F { left, top, right, bottom }
}

pub(super) const MA_NOACTIVATE: isize = 3;
pub(super) const TIMER_ANIM: usize = 901;
pub(super) const TIMER_FADE: usize = 902;
pub(super) const TIMER_BADGE_HIDE: usize = 2;
pub(super) const TIMER_TOOLTIP: usize = 3;
pub(super) const TIMER_COPY_FEEDBACK: usize = 4;
pub(super) const TIMER_SRC_COPY_FEEDBACK: usize = 5;
pub(super) const BADGE_IDLE_INITIAL_MS: u32 = 4500;
pub(super) const BADGE_IDLE_LEAVE_MS: u32 = 2500;
pub(super) const TOOLTIP_DELAY_MS: u32 = 400;
pub(super) const FORKED_COPY_FEEDBACK_MS: u32 = 1600;
pub(super) const POPUP_FADE_SECS: f32 = 0.11;

/// Maximum number of concurrent forked pinned translation popups kept alive.
/// When exceeded, the oldest pinned popup is cleanly closed to keep memory & desktop tidy.
pub const MAX_PINNED_POPUPS: usize = 8;

/// Handle tracking a forked pinned popup window and its owned child/tooltip HWNDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinnedPopupHandle {
    pub hwnd: HWND,
    pub result_hwnd: HWND,
    pub orig_hwnd: HWND,
    pub tooltip_hwnd: HWND,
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
    TriggerDragOcr(RECT),
    ChangeTarget(String),
    Copy,
    CopySource,
    Close,
    BadgeAutoDismissed,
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
    ToggleSpeakSource,
    CompareReview,
    Polish(String),
    OpenExternalUrl(String),
    PreviewCopyText(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PopupHit {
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
    SpeakSource,
    Compare,
    Polish,
    Preview,
    MoreMenu,
    GripBR,
    GripTL,
    GripTR,
    GripBL,
    GripL,
    GripR,
    GripT,
    GripB,
    DragHeader,
    ResultScroll,
    OrigScroll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PopupMode {
    Hidden,
    Badge,
    Card,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamMeasureKey {
    pub(super) line_count: i32,
    pub(super) inner_w: i32,
    pub(super) chrome_base: i32,
    pub(super) span_count: usize,
}

pub(super) struct PopupInner {
    pub(super) hwnd: HWND,
    pub(super) tooltip_hwnd: HWND,
    pub(super) surface: D2dSurface,
    pub(super) result_box: RichEditBox,
    pub(super) orig_box: RichEditBox,
    pub(super) palette: Palette,
    pub(super) display: DisplaySettings,
    pub(super) dpi: u32,
    pub(super) monitor: MonitorMetrics,
    pub(super) mode: PopupMode,
    pub(super) anchor: POINT,
    pub(super) ocr_badge_rect: Option<RECT>,
    pub source_hwnd: isize,
    pub dismiss_on_focus_loss: bool,
    pub pinned: bool,
    pub(super) is_forked: bool,
    pub(super) pinned_pool: Weak<RefCell<Vec<PinnedPopupHandle>>>,
    pub(super) show_original: bool,
    pub selection: RichText,
    pub result: RichText,
    pub(super) raw_result: String,
    pub(super) md_state: IncrementalMarkdownState,
    pub(super) doc_features: DocFeatures,
    pub(super) heading: String,
    pub(super) status: String,
    pub(super) status_error: bool,
    pub(super) result_is_error: bool,
    pub(super) running: bool,
    pub(super) anim_start: Instant,
    pub(super) fade_start: Option<Instant>,
    pub(super) latency_badge: String,
    pub(super) target_code: String,
    pub(super) recent_target_languages: Vec<String>,
    pub(super) copy_feedback: bool,
    pub(super) source_copied_feedback: bool,
    pub(super) menu_open: bool,
    pub(super) is_screenshot: bool,
    pub(super) is_word_card: bool,
    pub(super) word_card_can_back: bool,
    pub(super) word_card_deep_loading: bool,
    pub(super) word_card_raw: String,
    pub(super) word_card_data: Option<WordCardData>,
    pub(super) word_card_drill_chips: Vec<DrillChip>,
    pub(super) has_segments: bool,
    pub(super) is_favourite: bool,
    pub(super) speaking: bool,
    pub(super) speaking_source: bool,
    pub(super) has_rich_preview: bool,
    pub(super) is_word_selection: bool,
    pub(super) manual_bounds: Option<RECT>,
    pub(super) auto_orig_box_h: i32,
    pub(super) revealer: StreamRevealer,
    pub(super) last_anim_tick: Option<Instant>,
    pub(super) anim_running: bool,
    pub(super) anim_spring: Option<SpringRect>,
    pub(super) last_applied_bounds: Option<RECT>,
    pub(super) target_bounds: Option<RECT>,
    pub(super) bounds_gliding: bool,
    pub(super) stream_measure_key: Option<StreamMeasureKey>,
    pub(super) drag_kind: Option<(PopupHit, POINT, RECT)>,
    pub(super) res_scroll_track: Option<D2D_RECT_F>,
    pub(super) orig_scroll_track: Option<D2D_RECT_F>,
    pub(super) overflow_chips: Vec<PopupHit>,
    pub(super) hits: Vec<HitBox<PopupHit>>,
    pub(super) hover: Option<PopupHit>,
    pub(super) pressed: Option<PopupHit>,
    pub(super) tooltip_ready: bool,
    pub(super) preview: InlinePreviewPane,
    pub(super) auto_preview_formula: bool,
    #[cfg(test)]
    pub(super) test_clock_advance: Duration,
    pub(super) on_action: Rc<dyn Fn(PopupAction)>,
}

thread_local! {
    pub(super) static POPUP_MAP: RefCell<HashMap<isize, Rc<RefCell<PopupInner>>>> =
        RefCell::new(HashMap::new());
    static PENDING_DPI_DISCARD_HWND: Cell<isize> = const { Cell::new(0) };
}

static POPUP_CLASS: OnceLock<()> = OnceLock::new();

pub(super) fn set_pending_dpi_discard(hwnd: HWND) {
    PENDING_DPI_DISCARD_HWND.with(|f| f.set(hwnd.0 as isize));
}

pub(super) fn clear_pending_dpi_discard(hwnd: HWND) {
    let key = hwnd.0 as isize;
    PENDING_DPI_DISCARD_HWND.with(|f| {
        if f.get() == key {
            f.set(0);
        }
    });
}

pub(super) fn take_pending_dpi_discard(hwnd: HWND) -> bool {
    let key = hwnd.0 as isize;
    PENDING_DPI_DISCARD_HWND.with(|f| {
        if f.get() == key && key != 0 {
            f.set(0);
            true
        } else {
            false
        }
    })
}

pub(super) fn popup_rc(hwnd: HWND) -> Option<Rc<RefCell<PopupInner>>> {
    let key = hwnd.0 as isize;
    if key == 0 {
        return None;
    }
    POPUP_MAP.with(|m| m.try_borrow().ok().and_then(|map| map.get(&key).cloned()))
}

pub(super) fn destroy_popup_window_cleanly(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        if IsWindow(hwnd).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
    }
    let key = hwnd.0 as isize;
    POPUP_MAP.with(|m| {
        if let Ok(mut map) = m.try_borrow_mut() {
            map.remove(&key);
        }
    });
}

/// Commit parent Direct2D canvas + child RichEdit synchronously in one message turn
/// so DWM never composites a half-resized frame with an unpainted bottom edge.
/// Must be called ONLY after any `POPUP_MAP` borrow has been dropped.
pub(super) fn sync_redraw_popup(hwnd: HWND) {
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

pub(super) fn dispatch_popup_action(inst: &Rc<RefCell<PopupInner>>, act: PopupAction) {
    let cb = inst.try_borrow().ok().map(|p| Rc::clone(&p.on_action));
    if let Some(f) = cb {
        f(act);
    }
}

#[allow(clippy::too_many_arguments)]
fn create_popup_window(
    palette: Palette,
    display: DisplaySettings,
    target_code: String,
    recent_target_languages: Vec<String>,
    preview_env: Option<WebViewEnvHub>,
    preview_resolver: Option<AssetResolver>,
    auto_preview_formula: bool,
    on_action: Rc<dyn Fn(PopupAction)>,
    pinned_pool: Weak<RefCell<Vec<PinnedPopupHandle>>>,
) -> Result<(HWND, PinnedPopupHandle), String> {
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
    let result_box = match RichEditBox::create_with_scrollbar(
        hwnd,
        201,
        true,
        palette.card,
        palette.ink,
        &display.font_family,
        display.font_size,
        display.spacing,
        false,
    ) {
        Ok(b) => b,
        Err(e) => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err(e);
        }
    };
    let orig_box = match RichEditBox::create_with_scrollbar(
        hwnd,
        202,
        true,
        palette.subtle,
        palette.muted,
        &display.font_family,
        (display.font_size - 1).max(9),
        (display.spacing / 2).clamp(0, 12),
        false,
    ) {
        Ok(b) => b,
        Err(e) => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err(e);
        }
    };
    result_box.set_visible(false);
    orig_box.set_visible(false);
    let tooltip_hwnd = create_popup_tooltip_window(hwnd, palette, mon.dpi);
    let handle = PinnedPopupHandle {
        hwnd,
        result_hwnd: result_box.hwnd,
        orig_hwnd: orig_box.hwnd,
        tooltip_hwnd,
    };

    let mut preview = InlinePreviewPane::new(true);
    if let (Some(env), Some(resolver)) = (preview_env, preview_resolver) {
        preview.set_context(env, resolver);
    }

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
        ocr_badge_rect: None,
        source_hwnd: 0,
        dismiss_on_focus_loss: true,
        pinned: false,
        is_forked: false,
        pinned_pool,
        show_original: false,
        selection: RichText::default(),
        result: RichText::default(),
        raw_result: String::new(),
        md_state: IncrementalMarkdownState::new(),
        doc_features: DocFeatures::NONE,
        heading: "译文".into(),
        status: String::new(),
        status_error: false,
        result_is_error: false,
        running: false,
        anim_start: Instant::now(),
        fade_start: None,
        latency_badge: String::new(),
        target_code,
        recent_target_languages,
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
        speaking_source: false,
        has_rich_preview: false,
        is_word_selection: false,
        manual_bounds: None,
        auto_orig_box_h: 0,
        revealer: StreamRevealer::new(),
        last_anim_tick: None,
        anim_running: false,
        anim_spring: None,
        last_applied_bounds: None,
        target_bounds: None,
        bounds_gliding: false,
        stream_measure_key: None,
        drag_kind: None,
        res_scroll_track: None,
        orig_scroll_track: None,
        overflow_chips: Vec::new(),
        hits: Vec::new(),
        hover: None,
        pressed: None,
        tooltip_ready: false,
        preview,
        auto_preview_formula,
        #[cfg(test)]
        test_clock_advance: Duration::ZERO,
        on_action,
    };
    POPUP_MAP.with(|m| {
        m.borrow_mut()
            .insert(hwnd.0 as isize, Rc::new(RefCell::new(inner)));
    });
    Ok((hwnd, handle))
}

pub struct SelectionPopup {
    active_hwnd: Cell<HWND>,
    pinned_windows: Rc<RefCell<Vec<PinnedPopupHandle>>>,
    preview_env: RefCell<Option<WebViewEnvHub>>,
    preview_resolver: RefCell<Option<AssetResolver>>,
    auto_preview_formula: Cell<bool>,
    on_action: Rc<dyn Fn(PopupAction)>,
}

impl Drop for SelectionPopup {
    fn drop(&mut self) {
        self.close_all_pinned();
        destroy_popup_window_cleanly(self.active_hwnd.get());
    }
}

impl SelectionPopup {
    pub fn create<F>(palette: Palette, display: DisplaySettings, on_action: F) -> Result<Self, String>
    where
        F: Fn(PopupAction) + 'static,
    {
        let on_action: Rc<dyn Fn(PopupAction)> = Rc::new(on_action);
        let pinned_windows = Rc::new(RefCell::new(Vec::new()));
        let (hwnd, _) = create_popup_window(
            palette,
            display,
            "auto".into(),
            Vec::new(),
            None,
            None,
            true,
            Rc::clone(&on_action),
            Rc::downgrade(&pinned_windows),
        )?;
        Ok(Self {
            active_hwnd: Cell::new(hwnd),
            pinned_windows,
            preview_env: RefCell::new(None),
            preview_resolver: RefCell::new(None),
            auto_preview_formula: Cell::new(true),
            on_action,
        })
    }

    fn active_rc(&self) -> Option<Rc<RefCell<PopupInner>>> {
        popup_rc(self.active_hwnd.get())
    }

    fn with_active<R>(&self, f: impl FnOnce(&PopupInner) -> R) -> Option<R> {
        self.active_rc().and_then(|rc| rc.try_borrow().ok().map(|p| f(&p)))
    }

    fn with_active_mut<R>(&self, f: impl FnOnce(&mut PopupInner) -> R) -> Option<R> {
        self.active_rc().and_then(|rc| rc.try_borrow_mut().ok().map(|mut p| f(&mut p)))
    }

    fn prune_closed_pinned(&self) {
        if let Ok(mut pool) = self.pinned_windows.try_borrow_mut() {
            pool.retain(|h| {
                !h.hwnd.0.is_null()
                    && unsafe { IsWindow(h.hwnd).as_bool() }
                    && popup_rc(h.hwnd).is_some()
            });
        }
    }

    fn all_window_hwnds(&self) -> Vec<HWND> {
        self.prune_closed_pinned();
        let mut all = vec![self.active_hwnd.get()];
        all.extend(self.pinned_windows.borrow().iter().map(|h| h.hwnd));
        all
    }

    /// Attach the shared lazy WebView2 environment and embedded offline asset resolver so
    /// formulas and Markdown render in-place inside active & forked popup cards.
    pub fn attach_webview_runtime(&self, env: WebViewEnvHub, resolver: AssetResolver) {
        *self.preview_env.borrow_mut() = Some(env.clone());
        *self.preview_resolver.borrow_mut() = Some(Arc::clone(&resolver));
        for hwnd in self.all_window_hwnds() {
            if let Some(rc) = popup_rc(hwnd) {
                if let Ok(mut p) = rc.try_borrow_mut() {
                    p.preview.set_context(env.clone(), Arc::clone(&resolver));
                }
            }
        }
    }

    /// Configure whether formulas/tables automatically switch to in-place KaTeX preview.
    pub fn set_auto_preview_formula(&self, enabled: bool) {
        self.auto_preview_formula.set(enabled);
        for hwnd in self.all_window_hwnds() {
            if let Some(rc) = popup_rc(hwnd) {
                if let Ok(mut p) = rc.try_borrow_mut() {
                    p.auto_preview_formula = enabled;
                }
            }
        }
    }

    pub fn is_preview_active(&self) -> bool {
        self.with_active(|p| p.preview.is_active()).unwrap_or(false)
    }

    /// Return the current text inside the active popup's RichEdit result box (for testing).
    pub fn visible_result_box_text(&self) -> String {
        self.with_active(|p| p.result_box.get_text()).unwrap_or_default()
    }

    pub fn set_preview_active(&self, active: bool) -> bool {
        let Some(rc) = self.active_rc() else {
            return false;
        };
        let changed = {
            let Ok(mut p) = rc.try_borrow_mut() else {
                return false;
            };
            if p.preview.is_active() == active {
                return true;
            }
            p.toggle_inline_preview()
        };
        if changed {
            relayout_popup_in_place(&rc, self.active_hwnd.get());
        }
        changed
    }

    /// If the active popup is currently showing a pinned card, detach it into the independent
    /// pinned window pool (capped at [`MAX_PINNED_POPUPS`], evicting the oldest if full) and
    /// create a brand-new active popup window inheriting theme/display/target settings.
    ///
    /// Returns `true` if a fork occurred, `false` otherwise.
    pub fn fork_pinned_if_needed(&self) -> bool {
        let old_hwnd = self.active_hwnd.get();
        let Some(old_rc) = popup_rc(old_hwnd) else {
            return false;
        };
        let snapshot = {
            let Ok(p) = old_rc.try_borrow() else {
                return false;
            };
            if p.mode != PopupMode::Card || !p.pinned {
                return false;
            }
            (
                p.palette,
                p.display.clone(),
                p.target_code.clone(),
                p.recent_target_languages.clone(),
                PinnedPopupHandle {
                    hwnd: p.hwnd,
                    result_hwnd: p.result_box.hwnd,
                    orig_hwnd: p.orig_box.hwnd,
                    tooltip_hwnd: p.tooltip_hwnd,
                },
            )
        };
        let (palette, display, target_code, recent_langs, old_handle) = snapshot;

        // Create the replacement active popup BEFORE detaching the pinned card so any rare
        // Win32 creation failure leaves the existing card completely intact.
        let Ok((new_hwnd, _)) = create_popup_window(
            palette,
            display,
            target_code,
            recent_langs,
            self.preview_env.borrow().clone(),
            self.preview_resolver.borrow().clone(),
            self.auto_preview_formula.get(),
            Rc::clone(&self.on_action),
            Rc::downgrade(&self.pinned_windows),
        ) else {
            return false;
        };

        // Mark the old window as an independent forked pinned card.
        if let Ok(mut old_p) = old_rc.try_borrow_mut() {
            old_p.is_forked = true;
            old_p.pinned = true;
            old_p.dismiss_on_focus_loss = false;
            old_p.running = false;
            old_p.stop_anim();
            old_p.hide_tooltip();
        }
        set_window_border_color(old_hwnd, Some(palette.accent));
        unsafe {
            let _ = InvalidateRect(old_hwnd, None, false);
        }

        self.prune_closed_pinned();
        let evicted = {
            let mut pool = self.pinned_windows.borrow_mut();
            pool.push(old_handle);
            if pool.len() > MAX_PINNED_POPUPS {
                Some(pool.remove(0))
            } else {
                None
            }
        };
        if let Some(oldest) = evicted {
            destroy_popup_window_cleanly(oldest.hwnd);
        }

        self.active_hwnd.set(new_hwnd);
        true
    }

    /// Number of currently live forked pinned popups.
    pub fn pinned_count(&self) -> usize {
        self.prune_closed_pinned();
        self.pinned_windows.borrow().len()
    }

    /// Snapshot of live forked pinned popup HWNDs (oldest to newest).
    pub fn pinned_hwnds(&self) -> Vec<HWND> {
        self.prune_closed_pinned();
        self.pinned_windows.borrow().iter().map(|h| h.hwnd).collect()
    }

    /// Programmatically pin or unpin the active popup (updates DWM accent rim + visual badge).
    pub fn set_pinned(&self, pinned: bool) {
        let Some(rc) = self.active_rc() else {
            return;
        };
        let chrome = {
            let Ok(mut p) = rc.try_borrow_mut() else {
                return;
            };
            p.pinned = pinned;
            Some((p.hwnd, p.mode != PopupMode::Hidden, p.border_color()))
        };
        if let Some((hwnd, visible, border)) = chrome {
            if visible {
                set_window_border_color(hwnd, border);
            }
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
    }

    /// Close a specific forked pinned popup by HWND. Returns `true` if found and destroyed.
    pub fn close_pinned(&self, hwnd: HWND) -> bool {
        let found = {
            let mut pool = self.pinned_windows.borrow_mut();
            if let Some(pos) = pool.iter().position(|h| h.hwnd == hwnd) {
                pool.remove(pos);
                true
            } else {
                false
            }
        };
        if found {
            destroy_popup_window_cleanly(hwnd);
        }
        found
    }

    /// Close and destroy every forked pinned popup cleanly.
    pub fn close_all_pinned(&self) {
        let handles: Vec<PinnedPopupHandle> = {
            let mut pool = self.pinned_windows.borrow_mut();
            std::mem::take(&mut *pool)
        };
        for h in handles {
            destroy_popup_window_cleanly(h.hwnd);
        }
    }

    /// Returns `true` if `hwnd` belongs to the active popup or any forked pinned popup
    /// (including their child `RichEditBox`es and floating tooltip windows).
    pub fn contains_hwnd(&self, hwnd: HWND) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        let root = unsafe {
            let anc = GetAncestor(hwnd, GA_ROOT);
            if anc.0.is_null() {
                hwnd
            } else {
                anc
            }
        };
        let active = self.active_hwnd.get();
        if !active.0.is_null() {
            if hwnd == active || root == active {
                return true;
            }
            if let Some(rc) = popup_rc(active) {
                if let Ok(p) = rc.try_borrow() {
                    if hwnd == p.result_box.hwnd
                        || hwnd == p.orig_box.hwnd
                        || hwnd == p.tooltip_hwnd
                    {
                        return true;
                    }
                }
            }
        }
        self.prune_closed_pinned();
        let handles: Vec<PinnedPopupHandle> = self.pinned_windows.borrow().clone();
        handles.iter().any(|h| {
            hwnd == h.hwnd
                || root == h.hwnd
                || hwnd == h.result_hwnd
                || hwnd == h.orig_hwnd
                || hwnd == h.tooltip_hwnd
        })
    }

    /// Handle `Esc` pressed while `focused_hwnd` (or a child RichEdit inside it) has focus.
    /// If it belongs to a forked pinned popup, closes ONLY that pinned window and returns `true`.
    pub fn handle_escape_for_hwnd(&self, focused_hwnd: HWND) -> bool {
        if focused_hwnd.0.is_null() {
            return false;
        }
        let root = unsafe {
            let anc = GetAncestor(focused_hwnd, GA_ROOT);
            if anc.0.is_null() {
                focused_hwnd
            } else {
                anc
            }
        };
        self.prune_closed_pinned();
        let target = {
            let pool = self.pinned_windows.borrow();
            pool.iter()
                .find(|h| {
                    focused_hwnd == h.hwnd
                        || root == h.hwnd
                        || focused_hwnd == h.result_hwnd
                        || focused_hwnd == h.orig_hwnd
                })
                .map(|h| h.hwnd)
        };
        if let Some(h) = target {
            self.close_pinned(h);
            true
        } else {
            false
        }
    }

    /// Update theme palette on BOTH the active popup and all forked pinned popups.
    pub fn update_theme(&self, palette: Palette) { self.set_theme(palette); }

    /// Update display typography/spacing settings on BOTH the active popup and all forked pinned popups.
    pub fn update_display_settings(&self, display: DisplaySettings) { self.set_display(display); }

    pub fn hwnd(&self) -> HWND { self.active_hwnd.get() }
    pub fn tooltip_hwnd(&self) -> HWND { self.with_active(|p| p.tooltip_hwnd).unwrap_or_default() }
    pub fn is_visible(&self) -> bool { self.with_active(|p| p.mode != PopupMode::Hidden).unwrap_or(false) }
    pub fn is_pinned(&self) -> bool { self.with_active(|p| p.pinned).unwrap_or(false) }
    pub fn source_hwnd(&self) -> isize { self.with_active(|p| p.source_hwnd).unwrap_or(0) }
    pub fn dismiss_on_focus_loss(&self) -> bool { self.with_active(|p| p.dismiss_on_focus_loss).unwrap_or(false) }

    pub fn is_dragging(&self) -> bool {
        self.all_window_hwnds().into_iter().any(|hwnd| {
            popup_rc(hwnd)
                .and_then(|rc| rc.try_borrow().ok().map(|p| p.drag_kind.is_some() || p.menu_open))
                .unwrap_or(false)
        })
    }

    pub fn set_target_code(&self, code: &str) {
        self.with_active_mut(|p| { p.target_code = code.to_string(); p.repaint(); });
    }

    pub fn target_code(&self) -> String {
        self.with_active(|p| p.target_code.clone()).unwrap_or_else(|| "auto".into())
    }

    pub fn set_recent_target_languages(&self, recent: Vec<String>) {
        self.with_active_mut(|p| p.recent_target_languages = recent);
    }

    pub fn set_source_copied_feedback(&self, active: bool) {
        self.with_active_mut(|p| { p.source_copied_feedback = active; p.repaint(); });
    }

    pub fn contains_point(&self, x: i32, y: i32) -> bool {
        let rect_contains = |hwnd: HWND| -> bool {
            let mut rc = RECT::default();
            unsafe { GetWindowRect(hwnd, &mut rc) }.is_ok()
                && x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
        };
        if self.is_visible() && rect_contains(self.active_hwnd.get()) {
            return true;
        }
        self.prune_closed_pinned();
        let hwnds: Vec<HWND> = self.pinned_windows.borrow().iter().map(|h| h.hwnd).collect();
        hwnds.into_iter().any(|h| unsafe { IsWindowVisible(h).as_bool() } && rect_contains(h))
    }

    pub fn selection(&self) -> RichText { self.with_active(|p| p.selection.clone()).unwrap_or_default() }
    pub fn result(&self) -> RichText { self.with_active(|p| p.effective_result()).unwrap_or_default() }
    pub fn raw_result(&self) -> String { self.with_active(|p| p.raw_preview_text()).unwrap_or_default() }
    pub fn is_word_card(&self) -> bool { self.with_active(|p| p.is_word_card).unwrap_or(false) }
    pub fn word_card_raw(&self) -> String { self.with_active(|p| p.word_card_raw.clone()).unwrap_or_default() }
    pub fn word_card_data(&self) -> Option<WordCardData> { self.with_active(|p| p.word_card_data.clone()).flatten() }

    pub fn set_word_card_mode(&self, enabled: bool, can_back: bool) {
        let Some(rc) = self.active_rc() else {
            return;
        };
        let should_place = {
            let Ok(mut p) = rc.try_borrow_mut() else {
                return;
            };
            p.is_word_card = enabled;
            p.word_card_can_back = can_back;
            p.word_card_deep_loading = false;
            p.stream_measure_key = None;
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
            p.mode == PopupMode::Card
        };
        if should_place {
            place_popup_window(&rc);
            sync_redraw_popup(self.active_hwnd.get());
        }
    }

    pub fn set_word_card_can_back(&self, can_back: bool) {
        self.with_active_mut(|p| {
            if p.word_card_can_back != can_back {
                p.word_card_can_back = can_back;
                p.repaint();
            }
        });
    }

    pub fn set_word_card_deep_loading(&self, loading: bool, status: &str) {
        let Some(rc) = self.active_rc() else {
            return;
        };
        let updated = {
            let Ok(mut p) = rc.try_borrow_mut() else {
                return;
            };
            p.word_card_deep_loading = loading;
            p.running = loading;
            p.stream_measure_key = None;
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
            true
        };
        if updated {
            place_popup_window(&rc);
            sync_redraw_popup(self.active_hwnd.get());
        }
    }

    pub fn anchor(&self) -> POINT {
        self.with_active(|p| p.anchor).unwrap_or_default()
    }

    pub fn offer_badge(&self, text: RichText, source_hwnd: isize, x: i32, y: i32) {
        let _ = self.fork_pinned_if_needed();
        let Some(rc) = self.active_rc() else {
            return;
        };
        let ok = {
            let Ok(mut p) = rc.try_borrow_mut() else {
                return;
            };
            p.reset_state();
            let _ = p.stop_fade_in();
            p.is_word_selection = is_word(&text.text);
            p.selection = text;
            p.ocr_badge_rect = None;
            p.source_hwnd = source_hwnd;
            p.anchor = POINT { x, y };
            p.monitor = monitor_at(x, y);
            p.dpi = p.monitor.dpi;
            p.mode = PopupMode::Badge;
            p.result_box.set_visible(false);
            p.orig_box.set_visible(false);
            p.start_badge_hide_timer(BADGE_IDLE_INITIAL_MS);
            true
        };
        if ok {
            place_popup_window(&rc);
            sync_redraw_popup(self.active_hwnd.get());
        }
    }

    /// Show a lightweight one-click "识图翻译" (Drag-Rect OCR) badge near `(x, y)` for a
    /// screen drag rectangle where UIA / clipboard text selection returned empty (e.g., scanned
    /// PDFs, image text, or custom-painted non-UIA surfaces).
    pub fn offer_ocr_badge(&self, drag_rect: RECT, source_hwnd: isize, x: i32, y: i32) {
        let _ = self.fork_pinned_if_needed();
        let Some(rc) = self.active_rc() else {
            return;
        };
        let ok = {
            let Ok(mut p) = rc.try_borrow_mut() else {
                return;
            };
            p.reset_state();
            let _ = p.stop_fade_in();
            p.is_word_selection = false;
            p.selection = RichText::default();
            p.ocr_badge_rect = Some(drag_rect);
            p.source_hwnd = source_hwnd;
            p.anchor = POINT { x, y };
            p.monitor = monitor_at(x, y);
            p.dpi = p.monitor.dpi;
            p.mode = PopupMode::Badge;
            p.result_box.set_visible(false);
            p.orig_box.set_visible(false);
            p.start_badge_hide_timer(BADGE_IDLE_INITIAL_MS);
            true
        };
        if ok {
            place_popup_window(&rc);
            sync_redraw_popup(self.active_hwnd.get());
        }
    }

    /// Returns `true` when the popup is currently showing a Drag-Rect OCR fallback badge.
    pub fn is_ocr_badge(&self) -> bool {
        self.with_active(|p| p.mode == PopupMode::Badge && p.ocr_badge_rect.is_some())
            .unwrap_or(false)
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
        let _ = self.fork_pinned_if_needed();
        let Some(rc) = self.active_rc() else {
            return;
        };
        let ok = {
            let Ok(mut p) = rc.try_borrow_mut() else {
                return;
            };
            let was_card = p.mode == PopupMode::Card;
            p.stop_anim();
            p.stop_badge_hide_timer();
            p.hide_tooltip();
            p.reset_card_fields();
            p.is_word_selection = is_word(&selection.text);
            p.selection = selection;
            p.source_hwnd = source_hwnd;
            p.anchor = POINT { x, y };
            p.monitor = monitor_at(x, y);
            p.dpi = p.monitor.dpi;
            p.mode = PopupMode::Card;
            p.heading = heading.to_string();
            p.status = status.to_string();
            p.running = true;
            p.anim_start = Instant::now();
            p.result = RichText::default();
            p.is_screenshot = is_screenshot;
            p.dismiss_on_focus_loss = dismiss_on_focus_loss;
            p.preview.deactivate(true, false);
            p.prewarm_preview_if_likely();
            p.sync_editors();
            let muted = p.palette.muted;
            p.result_box.set_text_color(muted);
            p.result_box.set_plain(status);
            p.result_box.set_visible(true);
            p.orig_box.set_visible(false);
            if !was_card {
                p.start_fade_in();
            }
            p.start_anim();
            true
        };
        if ok {
            place_popup_window(&rc);
            sync_redraw_popup(self.active_hwnd.get());
        }
    }

    pub fn update_waiting(&self, status: &str) {
        self.with_active_mut(|p| {
            p.status = status.to_string();
            if p.result.text.is_empty() {
                p.result_box.set_plain(status);
            }
            p.repaint();
        });
    }

    pub fn update_progress(&self, partial: &RichText, status: &str) {
        self.update_progress_with_raw(partial, &partial.text, status);
    }

    pub fn update_progress_with_raw(&self, partial: &RichText, raw_markdown: &str, status: &str) {
        if let Some(rc) = self.active_rc() {
            if let Ok(mut p) = rc.try_borrow_mut() {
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
                    p.raw_result = raw_markdown.to_string();
                    p.result = partial.clone();
                    if p.preview.user_override() == Some(false) {
                        RichText::plain(raw_markdown)
                    } else {
                        format_popup_rich(partial)
                    }
                };
                p.refresh_rich_preview_flag();
                p.maybe_auto_activate_preview(true);
                if p.preview.is_active() {
                    p.push_preview_content(true, false);
                    if p.preview_should_display() {
                        p.revealer.reset();
                        p.result_box.clear_fade();
                        p.layout_children_current();
                    } else {
                        let muted = p.palette.muted;
                        p.revealer.reset();
                        p.result_box.clear_fade();
                        p.result_box.set_text_color(muted);
                        p.result_box.set_plain("正在渲染公式排版…");
                    }
                } else {
                    let ink = p.palette.ink;
                    if !p.revealer.is_active() {
                        p.result_box.set_text_color(ink);
                        p.result_box.set_plain("");
                    } else {
                        p.result_box.set_text_color(ink);
                    }
                    p.revealer.push_partial(&formatted);
                    let follow_bottom = !p.auto_fit_without_scroll();
                    let PopupInner {
                        revealer,
                        result_box,
                        ..
                    } = &mut *p;
                    if let Some(first_delta) = revealer.advance_delta(0.016) {
                        let _ = result_box.apply_reveal_delta(first_delta, follow_bottom, false);
                    }
                }
                p.update_stream_target_bounds();
                p.start_anim();
                p.repaint();
            }
        }
    }

    pub fn complete(
        &self,
        result: &RichText,
        error: bool,
        latency_label: &str,
        has_segments: bool,
        heading_override: Option<&str>,
    ) {
        self.complete_with_raw(
            result,
            &result.text,
            error,
            latency_label,
            has_segments,
            heading_override,
        );
    }

    pub fn complete_with_raw(
        &self,
        result: &RichText,
        raw_markdown: &str,
        error: bool,
        latency_label: &str,
        has_segments: bool,
        heading_override: Option<&str>,
    ) {
        let Some(rc) = self.active_rc() else {
            return;
        };
        let (should_place, should_sync_redraw) = {
            let Ok(mut p) = rc.try_borrow_mut() else {
                return;
            };
            let was_streaming = p.revealer.is_active();
            p.running = false;
            p.word_card_deep_loading = false;
            p.stream_measure_key = None;
            if let Some(h) = heading_override {
                p.heading = h.to_string();
            }
            if error {
                p.revealer.reset();
                p.result_box.finish_fade_immediately();
                p.anim_spring = None;
                p.target_bounds = None;
                p.bounds_gliding = false;
                p.stop_anim();
                if p.result.text.is_empty() {
                    p.status.clear();
                    p.status_error = false;
                    p.result_is_error = true;
                    let err_col = p.palette.error;
                    p.result_box.set_text_color(err_col);
                    p.result_box.set_plain(&result.text);
                } else {
                    p.status = result.text.clone();
                    p.status_error = true;
                    p.result_is_error = false;
                }
                p.refresh_rich_preview_flag();
                (true, true)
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
                    p.raw_result = raw_markdown.to_string();
                    p.result = result.clone();
                    if p.preview.user_override() == Some(false) {
                        RichText::plain(raw_markdown)
                    } else {
                        format_popup_rich(result)
                    }
                };
                p.refresh_rich_preview_flag();
                p.maybe_auto_activate_preview(false);
                if p.preview.is_active() {
                    p.revealer.reset();
                    p.result_box.clear_fade();
                    p.anim_spring = None;
                    p.target_bounds = None;
                    p.bounds_gliding = false;
                    p.stop_anim();
                    p.push_preview_content(false, false);
                    if !p.preview_should_display() {
                        let muted = p.palette.muted;
                        p.result_box.set_text_color(muted);
                        p.result_box.set_plain("正在渲染公式排版…");
                    }
                    (true, true)
                } else {
                    let ink = p.palette.ink;
                    if !was_streaming {
                        // Replace "正在翻译…" placeholder cleanly before fading in the final result
                        p.result_box.set_text_color(ink);
                        p.result_box.set_plain("");
                    } else {
                        p.result_box.set_text_color(ink);
                    }
                    p.revealer.finish(&formatted);
                    let stagger = if was_streaming { 14.0 } else { 10.0 };
                    p.result_box
                        .set_rich_text_animated(&formatted, stagger, false);

                    if was_streaming && p.manual_bounds.is_none() && p.anim_spring.is_some() {
                        // Seamlessly glide any remaining height/footer delta (e.g. +6px action footer
                        // or trailing line wrap) instead of snapping abruptly when streaming completes.
                        let prev_w = p
                            .target_bounds
                            .or_else(|| p.anim_spring.map(|s| s.current_rect()))
                            .map(|r| r.right - r.left)
                            .unwrap_or(0);
                        let final_target = p.compute_card_bounds_with_min_w(prev_w);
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
                        (false, true)
                    } else {
                        p.anim_spring = None;
                        p.target_bounds = None;
                        p.bounds_gliding = false;
                        if p.result_box.has_active_fade() {
                            p.start_anim();
                        } else {
                            p.stop_anim();
                        }
                        (true, true)
                    }
                }
            }
        };
        if should_place {
            place_popup_window(&rc);
        }
        if should_sync_redraw {
            sync_redraw_popup(self.active_hwnd.get());
        }
    }

    pub fn set_cancelled(&self) {
        let Some(rc) = self.active_rc() else {
            return;
        };
        let ok = {
            let Ok(mut p) = rc.try_borrow_mut() else {
                return;
            };
            p.stop_anim();
            p.running = false;
            p.revealer.reset();
            p.result_box.finish_fade_immediately();
            p.anim_spring = None;
            p.last_applied_bounds = None;
            p.target_bounds = None;
            p.bounds_gliding = false;
            p.stream_measure_key = None;
            if p.result.text.is_empty() {
                p.status.clear();
                p.status_error = false;
                p.result_is_error = false;
                let muted = p.palette.muted;
                p.result_box.set_text_color(muted);
                p.result_box.set_plain("已取消翻译。");
            } else {
                p.status = "已取消翻译。".into();
                p.status_error = false;
                p.result_is_error = false;
            }
            true
        };
        if ok {
            place_popup_window(&rc);
            sync_redraw_popup(self.active_hwnd.get());
        }
    }

    pub fn set_copied_feedback(&self, active: bool) {
        self.with_active_mut(|p| { p.copy_feedback = active; p.repaint(); });
    }

    pub fn set_favourite_state(&self, fav: bool) {
        self.with_active_mut(|p| { p.is_favourite = fav; p.repaint(); });
    }

    pub fn set_speaking_state(&self, speaking: bool) {
        self.with_active_mut(|p| {
            p.speaking = speaking;
            if !speaking {
                p.speaking_source = false;
            }
            p.repaint();
        });
    }

    pub fn set_speaking_source_state(&self, speaking_source: bool) {
        self.with_active_mut(|p| {
            p.speaking_source = speaking_source;
            if speaking_source {
                p.speaking = false;
            }
            p.repaint();
        });
    }

    pub fn set_theme(&self, palette: Palette) {
        for hwnd in self.all_window_hwnds() {
            let Some(rc) = popup_rc(hwnd) else {
                continue;
            };
            let chrome = {
                let Ok(mut p) = rc.try_borrow_mut() else {
                    continue;
                };
                p.hide_tooltip();
                p.palette = palette;
                p.sync_editors();
                p.sync_preview_theme();
                if p.mode != PopupMode::Hidden {
                    Some((p.hwnd, p.border_color()))
                } else {
                    None
                }
            };
            if let Some((h, border)) = chrome {
                decorate_window(h, palette.dark, None, None, false, false);
                set_window_border_color(h, border);
                unsafe {
                    let _ = InvalidateRect(h, None, false);
                }
            }
        }
    }

    pub fn set_display(&self, display: DisplaySettings) {
        for hwnd in self.all_window_hwnds() {
            let Some(rc) = popup_rc(hwnd) else {
                continue;
            };
            let should_place = {
                let Ok(mut p) = rc.try_borrow_mut() else {
                    continue;
                };
                p.hide_tooltip();
                p.display = display.clone();
                p.stream_measure_key = None;
                p.sync_editors();
                p.sync_preview_theme();
                p.mode != PopupMode::Hidden
            };
            if should_place {
                place_popup_window(&rc);
                sync_redraw_popup(hwnd);
            }
        }
    }

    /// Re-render visible active + pinned popups immediately when the user toggles
    /// `markdown_render_enabled`, preserving verbatim `raw_result` for Copy and Preview.
    pub fn refresh_markdown_render(&self, enabled: bool) {
        for hwnd in self.all_window_hwnds() {
            let Some(rc) = popup_rc(hwnd) else {
                continue;
            };
            let should_place = {
                let Ok(mut p) = rc.try_borrow_mut() else {
                    continue;
                };
                if p.mode != PopupMode::Card
                    || p.is_word_card
                    || p.running
                    || p.result_is_error
                    || p.raw_result.is_empty()
                {
                    false
                } else {
                    let display = if p.preview.user_override() == Some(false) {
                        RichText::plain(&p.raw_result)
                    } else if enabled && has_markdown_syntax(&p.raw_result) {
                        render_translation_markdown(&p.raw_result, false)
                    } else {
                        RichText::plain(&p.raw_result)
                    };
                    let formatted = if p.preview.user_override() == Some(false) {
                        RichText::plain(&p.raw_result)
                    } else {
                        format_popup_rich(&display)
                    };
                    p.result = display;
                    p.refresh_rich_preview_flag();
                    p.stream_measure_key = None;
                    p.revealer.reset();
                    p.result_box.clear_fade();
                    let ink = p.palette.ink;
                    p.result_box.set_text_color(ink);
                    p.result_box.set_rich_text(&formatted);
                    true
                }
            };
            if should_place {
                place_popup_window(&rc);
                sync_redraw_popup(hwnd);
            }
        }
    }

    pub fn dismiss(&self) {
        if let Some(rc) = self.active_rc() {
            dismiss_popup_rc(&rc);
        }
    }
}

pub(super) fn dismiss_popup_rc(inst: &Rc<RefCell<PopupInner>>) {
    let hwnd = {
        let Ok(mut p) = inst.try_borrow_mut() else {
            return;
        };
        p.reset_state();
        p.surface.discard();
        p.hwnd
    };
    unsafe {
        if !hwnd.0.is_null() && IsWindow(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub(super) fn step_anim_rc(inst: &Rc<RefCell<PopupInner>>) -> bool {
    let plan = {
        let Ok(mut p) = inst.try_borrow_mut() else {
            return false;
        };
        let now = p.anim_now();
        let raw_dt = p
            .last_anim_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(0.016);
        let dt = raw_dt.clamp(0.004, 0.05);
        let bounds_dt = raw_dt.clamp(0.004, 0.50);
        p.last_anim_tick = Some(now);

        let mut revealed_more = false;
        let fading = if p.revealer.has_pending() {
            let follow_bottom = !p.auto_fit_without_scroll();
            let PopupInner {
                revealer,
                result_box,
                ..
            } = &mut *p;
            if let Some(next_delta) = revealer.advance_delta(dt) {
                revealed_more = true;
                result_box.apply_reveal_delta(next_delta, follow_bottom, true)
            } else {
                result_box.tick_fade()
            }
        } else {
            p.result_box.tick_fade()
        };
        if revealed_more {
            p.update_stream_target_bounds();
        }

        let mut bounds_moving = false;
        let mut pending_bounds: Option<(HWND, RECT)> = None;
        if p.mode == PopupMode::Card && p.manual_bounds.is_none() {
            if let (Some(mut spring), Some(tgt)) = (p.anim_spring, p.target_bounds) {
                let (next_rect, moving) =
                    spring.step_toward(tgt, bounds_dt, DEFAULT_SPRING_OMEGA);
                p.anim_spring = Some(spring);
                bounds_moving = moving;
                p.bounds_gliding = moving;
                if p.last_applied_bounds != Some(next_rect) {
                    if p.fade_start.is_some() {
                        let _ = p.stop_fade_in();
                    }
                    p.last_applied_bounds = Some(next_rect);
                    pending_bounds = Some((p.hwnd, next_rect));
                }
            } else {
                p.bounds_gliding = false;
            }
        } else {
            p.bounds_gliding = false;
        }

        if pending_bounds.is_none() && (p.running || revealed_more || bounds_moving) {
            if p.running && !revealed_more && !bounds_moving && p.mode == PopupMode::Card {
                p.repaint_progress_bar();
            } else {
                p.repaint();
            }
        } else if !p.running && !fading && !p.revealer.has_pending() && !bounds_moving {
            p.stop_anim();
        }
        pending_bounds
    };

    let Some((hwnd, bounds)) = plan else {
        return false;
    };
    let w = (bounds.right - bounds.left).max(1);
    let h = (bounds.bottom - bounds.top).max(1);
    {
        let _placing = PlacingGuard::enter(hwnd);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                bounds.left,
                bounds.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }
    if let Ok(mut p) = inst.try_borrow_mut() {
        p.surface.resize(w as u32, h as u32);
        p.layout_children_opts(w, h, true);
    }
    true
}

impl PopupInner {
    pub(super) fn px(&self, logical: i32) -> i32 {
        scale_px(logical, self.dpi)
    }

    pub(super) fn border_color(&self) -> Option<u32> {
        if self.mode == PopupMode::Badge {
            None
        } else if self.pinned {
            Some(self.palette.accent)
        } else {
            Some(self.palette.border)
        }
    }

    pub(super) fn effective_result(&self) -> RichText {
        if self.is_word_card && !self.word_card_raw.is_empty() {
            RichText::plain(format_word_card_plain_copy(
                &self.selection.text,
                &self.word_card_raw,
            ))
        } else if !self.raw_result.is_empty() {
            if self.raw_result == self.result.text && !self.result.spans.is_empty() {
                self.result.clone()
            } else {
                RichText::plain(&self.raw_result)
            }
        } else {
            self.result.clone()
        }
    }

    pub(super) fn raw_preview_str(&self) -> &str {
        if !self.raw_result.is_empty() {
            self.raw_result.as_str()
        } else {
            self.result.text.as_str()
        }
    }

    pub(super) fn raw_preview_text(&self) -> String {
        if !self.raw_result.is_empty() {
            self.raw_result.clone()
        } else {
            self.effective_result().text
        }
    }

    pub(super) fn refresh_rich_preview_flag(&mut self) {
        let raw = if !self.raw_result.is_empty() {
            self.raw_result.as_str()
        } else {
            self.result.text.as_str()
        };
        if raw.trim().is_empty() {
            self.md_state.reset();
            self.doc_features = DocFeatures::NONE;
            self.has_rich_preview = false;
            return;
        }
        let feats = self.md_state.update_features(raw);
        self.doc_features = feats;
        self.has_rich_preview = feats.has_rich_preview() || self.heading.contains("公式");
    }

    /// Invalidate only the 2px animated header progress strip so 60fps running sweeps clip
    /// software D2D rasterization and `BitBlt` to a ~6px band instead of the whole card.
    pub(super) fn repaint_progress_bar(&self) {
        unsafe {
            if !self.hwnd.0.is_null() && IsWindow(self.hwnd).as_bool() {
                let mut rc = RECT::default();
                let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(self.hwnd, &mut rc);
                let head_h = self.px(42);
                let pad = self.px(3).max(2);
                let dirty = RECT {
                    left: 0,
                    top: (head_h - pad - self.px(2)).max(0),
                    right: rc.right,
                    bottom: (head_h + pad).min(rc.bottom),
                };
                if dirty.right > dirty.left && dirty.bottom > dirty.top {
                    let _ = InvalidateRect(self.hwnd, Some(&dirty), false);
                }
            }
        }
    }

    pub(super) fn speakable_text(&self) -> String {
        if self.is_word_card {
            self.word_card_data
                .as_ref()
                .map(|d| d.headword.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| self.selection.text.clone())
        } else {
            self.effective_result().text
        }
    }

    pub(super) fn reset_card_fields(&mut self) {
        self.show_original = false;
        self.manual_bounds = None;
        self.revealer.reset();
        self.result_box.clear_fade();
        self.anim_spring = None;
        self.last_applied_bounds = None;
        self.target_bounds = None;
        self.bounds_gliding = false;
        self.stream_measure_key = None;
        self.overflow_chips.clear();
        self.copy_feedback = false;
        self.source_copied_feedback = false;
        self.speaking = false;
        self.status_error = false;
        self.result_is_error = false;
        self.latency_badge.clear();
        self.is_screenshot = false;
        self.ocr_badge_rect = None;
        self.is_word_card = false;
        self.word_card_deep_loading = false;
        self.word_card_raw.clear();
        self.raw_result.clear();
        self.md_state.reset();
        self.doc_features = DocFeatures::NONE;
        self.has_rich_preview = false;
        self.word_card_data = None;
        self.word_card_drill_chips.clear();
        self.has_segments = false;
        self.is_favourite = false;
        self.result_box.set_compact_spacing(false);
    }

    pub(super) fn reset_state(&mut self) {
        self.stop_anim();
        let _ = self.stop_fade_in();
        self.stop_badge_hide_timer();
        self.hide_tooltip();
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_COPY_FEEDBACK);
            let _ = KillTimer(self.hwnd, TIMER_SRC_COPY_FEEDBACK);
        }
        self.reset_card_fields();
        self.mode = PopupMode::Hidden;
        self.dismiss_on_focus_loss = true;
        self.pinned = false;
        self.running = false;
        self.source_hwnd = 0;
        self.auto_orig_box_h = 0;
        self.drag_kind = None;
        self.hover = None;
        self.pressed = None;
        self.menu_open = false;
        self.status.clear();
        self.word_card_can_back = false;
        self.is_word_selection = false;
        self.preview.deactivate(true, true);
        self.result_box.set_visible(false);
        self.orig_box.set_visible(false);
    }

    fn default_preview_bounds(&self) -> RECT {
        RECT {
            left: 0,
            top: 0,
            right: self.px(420),
            bottom: self.px(180),
        }
    }

    pub(super) fn preview_can_activate(&self) -> bool {
        self.mode == PopupMode::Card
            && !self.is_word_card
            && !self.result_is_error
            && !self.raw_preview_str().trim().is_empty()
            && self.preview.can_activate()
    }

    pub(super) fn preview_should_display(&self) -> bool {
        self.mode == PopupMode::Card
            && !self.is_word_card
            && !self.result_is_error
            && self.fade_start.is_none()
            && self.preview.is_ready_to_display()
            && unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    /// Return `true` when formulas or tables are actually likely and warrant parallel
    /// WebView2 pre-warming. Plain screenshot translations must NOT launch Chromium.
    pub(super) fn should_prewarm_preview(&self) -> bool {
        if !self.auto_preview_formula || self.is_word_card {
            return false;
        }
        self.heading.contains("公式") || has_complex_formula_or_table(&self.selection.text)
    }

    /// Pre-warm (or wake) the hidden WebView2 host in parallel with OCR / LLM translation
    /// ONLY when formulas or tables are likely (formula OCR or LaTeX/table source),
    /// eliminating the post-translation delay before KaTeX appears without waking Chromium
    /// for ordinary text or plain screenshot translations.
    pub(super) fn prewarm_preview_if_likely(&mut self) {
        let likely = self.should_prewarm_preview();
        if !likely {
            return;
        }
        let default_bounds = self.default_preview_bounds();
        let hwnd = self.hwnd;
        self.preview.prewarm(
            hwnd,
            default_bounds,
            self.palette.card,
            self.palette,
            &self.display,
            likely,
            move |ev| handle_popup_preview_host_event(hwnd, ev),
        );
    }

    pub(super) fn sync_preview_theme(&mut self) {
        self.preview
            .sync_theme(self.palette, &self.display, self.palette.card);
    }

    pub(super) fn ensure_preview_host(&mut self) {
        let default_bounds = self.default_preview_bounds();
        let hwnd = self.hwnd;
        let _ = self.preview.ensure_host(
            hwnd,
            default_bounds,
            self.palette.card,
            self.palette,
            &self.display,
            move |ev| handle_popup_preview_host_event(hwnd, ev),
        );
    }

    pub(super) fn push_preview_content(&mut self, streaming: bool, force: bool) {
        if !self.preview.is_active() {
            return;
        }
        if !self.raw_result.is_empty() {
            let _ = self
                .preview
                .push_content(&self.raw_result, streaming, force);
        } else if !self.is_word_card {
            let _ = self
                .preview
                .push_content(&self.result.text, streaming, force);
        } else {
            let raw = self.effective_result().text;
            let _ = self.preview.push_content(&raw, streaming, force);
        }
    }

    pub(super) fn maybe_auto_activate_preview(&mut self, streaming: bool) {
        if self.is_word_card
            || self.result_is_error
            || !self.auto_preview_formula
            || self.preview.user_override() == Some(false)
        {
            return;
        }
        let raw = self.raw_preview_str();
        if raw.trim().is_empty() {
            return;
        }
        let has_math_or_table =
            self.doc_features.has_complex_formula_or_table() || self.heading.contains("公式");
        if !has_math_or_table || !self.preview_can_activate() {
            return;
        }
        let was_active = self.preview.is_active();
        self.preview.set_active(true);
        self.ensure_preview_host();
        if !was_active {
            self.preview.resume();
        }
        if self.preview.is_host_ready() {
            // Clear transient `WS_EX_LAYERED` fade-in immediately so KaTeX displays on Frame 0
            // without flashing RichEdit text first.
            let _ = self.stop_fade_in();
        }
        self.push_preview_content(streaming, !streaming || !was_active);
    }

    pub(super) fn toggle_inline_preview(&mut self) -> bool {
        self.bounds_gliding = false;
        self.stream_measure_key = None;
        if self.preview.is_active() {
            self.preview.set_user_override(Some(false));
            self.preview.deactivate(false, true);
            self.revealer.reset();
            self.result_box.clear_fade();
            let raw = self.raw_preview_text();
            let ink = self.palette.ink;
            self.result_box.set_text_color(ink);
            self.result_box.set_plain(&raw);
            self.result_box.scroll_to_top();
            self.result_box.set_visible(true);
            self.repaint();
            return true;
        }
        if !self.preview_can_activate() {
            self.status = "未检测到 WebView2 运行时，当前使用内置基础渲染。".into();
            self.status_error = false;
            self.repaint();
            return false;
        }
        let _ = self.stop_fade_in();
        self.preview.set_active(true);
        self.preview.set_user_override(Some(true));
        self.ensure_preview_host();
        self.sync_preview_theme();
        self.push_preview_content(self.running, true);
        if self.preview.is_host_ready() {
            self.preview.resume();
        }
        self.repaint();
        true
    }

    pub(super) fn notify_preview_moved(&self) {
        if self.preview_should_display() {
            self.preview.notify_parent_moved();
        }
    }

    pub(super) fn sync_editors(&mut self) {
        let code_rgb = self.palette.code_accent();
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

    pub(super) fn word_banner_height_px(&self) -> i32 {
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

    pub(super) fn drill_strip_height_px(&self) -> i32 {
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

    #[inline]
    pub(super) fn anim_now(&self) -> Instant {
        #[cfg(test)]
        {
            Instant::now() + self.test_clock_advance
        }
        #[cfg(not(test))]
        {
            Instant::now()
        }
    }

    #[cfg(test)]
    pub(super) fn advance_test_clock(&mut self, delta: Duration) {
        self.test_clock_advance += delta;
        self.result_box.advance_test_clock(delta);
    }

    pub(super) fn start_anim(&mut self) {
        if !self.anim_running {
            self.anim_running = true;
            self.last_anim_tick = Some(self.anim_now());
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_ANIM, 16, None);
            }
        }
    }

    pub(super) fn stop_anim(&mut self) {
        if self.anim_running {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_ANIM);
            }
            self.anim_running = false;
        }
        self.last_anim_tick = None;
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

    pub(super) fn set_alpha(&self, alpha: u8) {
        unsafe {
            let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), alpha, LWA_ALPHA);
        }
    }

    pub(super) fn start_fade_in(&mut self) {
        let _ = self.set_layered_style(true);
        self.fade_start = Some(Instant::now());
        self.set_alpha(48);
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_FADE, 16, None);
        }
    }

    pub(super) fn stop_fade_in(&mut self) -> bool {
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

    pub(super) fn start_badge_hide_timer(&self, ms: u32) {
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_BADGE_HIDE, ms, None);
        }
    }

    pub(super) fn stop_badge_hide_timer(&self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_BADGE_HIDE);
        }
    }

    pub(super) fn start_tooltip_timer(&self) {
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_TOOLTIP, TOOLTIP_DELAY_MS, None);
        }
    }

    pub(super) fn stop_tooltip_timer(&self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_TOOLTIP);
        }
    }

    pub(super) fn repaint(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::footer::{
        collect_footer_chips, layout_footer_chips, overflow_hit_to_action, overflow_menu_label,
        popup_footer_height_logical, resolve_popup_footer_mode, PopupFooterMode,
    };
    use super::paint::{compute_popup_tooltip_screen_rect, popup_hit_tooltip};
    use super::wndproc::wheel_target_is_orig;
    use super::*;
    use crate::core::languages::TARGET_LANGUAGES;
    use crate::ui::lang_menu::{
        build_target_lang_menu_entries, resolve_lang_menu_cmd, LangMenuEntry,
    };
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::Graphics::Gdi::UpdateWindow;
    use windows::Win32::UI::Controls::WM_MOUSELEAVE;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, SendMessageW, TranslateMessage, HTTRANSPARENT, MSG,
        PM_REMOVE, WM_CAPTURECHANGED, WM_MOUSEMOVE, WM_NCHITTEST, WM_TIMER,
    };

    fn with_popup<R>(hwnd: HWND, f: impl FnOnce(&PopupInner) -> R) -> R {
        let rc = popup_rc(hwnd).expect("popup HWND missing from POPUP_MAP");
        let b = rc.borrow();
        f(&b)
    }

    fn with_popup_mut<R>(hwnd: HWND, f: impl FnOnce(&mut PopupInner) -> R) -> R {
        let rc = popup_rc(hwnd).expect("popup HWND missing from POPUP_MAP");
        let mut b = rc.borrow_mut();
        f(&mut b)
    }

    fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
        d2d_rect(left, top, right, bottom)
    }

    fn cleanup_popup(popup: &SelectionPopup) {
        let hwnd = popup.hwnd();
        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump_messages();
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

    #[test]
    fn footer_chips_360px_zero_chips_lost_and_more_menu_shown() {
        let sc = 1.0;
        let w = 360.0;
        let max_right = w - 54.0 * sc;

        // 10 eligible chips (all flags enabled + SpeakSource + Preview chip)
        let eligible_all =
            collect_footer_chips(true, true, true, true, false, false, false, false, true, false);
        assert_eq!(eligible_all.len(), 10);
        assert_eq!(eligible_all[0].id, PopupHit::Preview);
        assert!(eligible_all.iter().any(|c| c.id == PopupHit::SpeakSource));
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

        // 9 eligible chips (is_scr=true, has_sel=true, is_word_sel=true, has_seg=false)
        let eligible_7 =
            collect_footer_chips(true, true, true, false, false, true, true, false, false, false);
        assert_eq!(eligible_7.len(), 9);
        let layout_7 = layout_footer_chips(&eligible_7, 10.0, 100.0, 24.0, max_right, sc);
        assert!(layout_7.more_button.is_some());
        assert_eq!(
            layout_7.visible.len() + layout_7.overflow.len(),
            eligible_7.len()
        );

        // 8 eligible chips (is_scr=true, has_sel=true, is_word_sel=false, has_seg=false)
        let eligible_6 =
            collect_footer_chips(true, true, false, false, false, false, false, false, false, false);
        assert_eq!(eligible_6.len(), 8);
        let layout_6 = layout_footer_chips(&eligible_6, 10.0, 100.0, 24.0, max_right, sc);
        assert!(layout_6.more_button.is_some());
        assert_eq!(
            layout_6.visible.len() + layout_6.overflow.len(),
            eligible_6.len()
        );

        // Every overflow chip has a label and maps to an action or menu
        for &hit in &layout_all.overflow {
            assert!(overflow_menu_label(hit, false, false, false, false, false).is_some());
            assert!(
                hit == PopupHit::Polish
                    || hit == PopupHit::Preview
                    || overflow_hit_to_action(hit).is_some()
            );
        }
    }

    #[test]
    fn footer_chips_fit_cleanly_without_more_button_when_wide() {
        let eligible =
            collect_footer_chips(false, true, false, false, false, false, false, false, false, false);
        assert_eq!(eligible.len(), 6);
        let layout = layout_footer_chips(&eligible, 10.0, 100.0, 24.0, 460.0 - 54.0, 1.0);
        assert!(layout.more_button.is_none());
        assert!(layout.overflow.is_empty());
        assert_eq!(layout.visible.len(), 6);
    }

    #[test]
    fn footer_chips_extremely_narrow_still_keeps_all_items_in_overflow() {
        let eligible =
            collect_footer_chips(true, true, true, true, false, false, false, false, true, false);
        let layout = layout_footer_chips(&eligible, 10.0, 100.0, 24.0, 60.0, 1.0);
        assert!(layout.more_button.is_some());
        assert_eq!(layout.visible.len() + layout.overflow.len(), eligible.len());
    }

    #[test]
    fn target_lang_menu_pins_recent_deduped_capped_at_5_with_separator() {
        let empty = build_target_lang_menu_entries(&[]);
        assert_eq!(empty.len(), TARGET_LANGUAGES.len());
        assert!(!empty.iter().any(|e| matches!(e, LangMenuEntry::Separator)));
        assert_eq!(
            resolve_lang_menu_cmd(&empty, 1),
            Some(TARGET_LANGUAGES[0].0)
        );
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
        assert_eq!(popup_hit_tooltip(PopupHit::Pin, false, false, false, false, false), Some("置顶浮窗"));
        assert_eq!(popup_hit_tooltip(PopupHit::Pin, true, false, false, false, false), Some("取消置顶"));
        assert_eq!(popup_hit_tooltip(PopupHit::Original, false, false, false, false, false), Some("查看原文"));
        assert_eq!(popup_hit_tooltip(PopupHit::Original, false, true, false, false, false), Some("隐藏原文"));
        assert_eq!(popup_hit_tooltip(PopupHit::Copy, false, false, false, false, false), Some("复制译文"));
        assert_eq!(popup_hit_tooltip(PopupHit::Copy, false, false, true, false, false), Some("已复制"));
        assert_eq!(popup_hit_tooltip(PopupHit::Close, false, false, false, false, false), Some("关闭 (Esc)"));
        assert_eq!(popup_hit_tooltip(PopupHit::MoreMenu, false, false, false, false, false), Some("更多操作"));
        assert_eq!(popup_hit_tooltip(PopupHit::TargetLang, false, false, false, false, false), Some("切换目标语言"));
        assert_eq!(popup_hit_tooltip(PopupHit::Badge, false, false, false, false, false), Some("点击翻译选中文本"));
        assert_eq!(popup_hit_tooltip(PopupHit::Badge, false, false, false, false, true), Some("识图翻译拖选区域"));
        assert_eq!(popup_hit_tooltip(PopupHit::Preview, false, false, false, false, false), Some("在当前窗口渲染公式与 Markdown"));
        assert_eq!(popup_hit_tooltip(PopupHit::Preview, false, false, false, true, false), Some("切回 Markdown / LaTeX 源码"));
        assert_eq!(popup_hit_tooltip(PopupHit::DragHeader, false, false, false, false, false), None);

        assert_eq!(overflow_menu_label(PopupHit::Favourite, false, false, false, false, false), Some("收藏"));
        assert_eq!(overflow_menu_label(PopupHit::Favourite, false, true, false, false, false), Some("取消收藏"));
        assert_eq!(overflow_menu_label(PopupHit::Speech, false, false, false, false, false), Some("朗读"));
        assert_eq!(overflow_menu_label(PopupHit::Speech, false, false, true, false, false), Some("停止朗读"));
        assert_eq!(overflow_menu_label(PopupHit::SpeakSource, false, false, false, false, false), Some("朗读原文"));
        assert_eq!(overflow_menu_label(PopupHit::SpeakSource, false, false, false, true, false), Some("停止朗读原文"));
        assert_eq!(overflow_menu_label(PopupHit::CopySource, false, false, false, false, false), Some("复制原文"));
        assert_eq!(overflow_menu_label(PopupHit::CopySource, true, false, false, false, false), Some("已复制原文"));
        assert_eq!(overflow_menu_label(PopupHit::Preview, false, false, false, false, true), Some("切回 Markdown / LaTeX 源码"));
    }

    #[test]
    fn badge_idle_timer_and_hover_guard_live_win32() {
        let popup = SelectionPopup::create(Palette::for_dark(false), DisplaySettings::default(), |_| {})
            .expect("create popup");
        let hwnd = popup.hwnd();

        popup.set_recent_target_languages(vec!["ja".into(), "en".into()]);
        with_popup(hwnd, |p| {
            assert_eq!(
                p.recent_target_languages,
                vec!["ja".to_string(), "en".to_string()]
            );
        });

        popup.offer_badge(RichText::plain("hello"), 0, 200, 200);
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        pump_messages();
        assert!(popup.is_visible());

        // Hover over badge interior -> must cancel auto-dismiss so TIMER_BADGE_HIDE does not hide it
        let center_lp = LPARAM((12isize << 16) | 12isize);
        unsafe {
            SendMessageW(hwnd, WM_MOUSEMOVE, WPARAM(0), center_lp);
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_BADGE_HIDE), LPARAM(0));
        }
        pump_messages();
        assert!(popup.is_visible(), "badge must not auto-dismiss while hovered");

        // Badge is 36x36, so tooltip must never activate in Badge mode
        unsafe {
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_TOOLTIP), LPARAM(0));
        }
        with_popup(hwnd, |p| {
            assert!(!p.tooltip_ready);
        });

        // Mouse leave clears hover -> TIMER_BADGE_HIDE now auto-dismisses cleanly
        unsafe {
            SendMessageW(hwnd, WM_MOUSELEAVE, WPARAM(0), LPARAM(0));
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_BADGE_HIDE), LPARAM(0));
        }
        pump_messages();
        assert!(
            !popup.is_visible(),
            "badge must auto-dismiss after mouse leave + idle timer"
        );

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
        pump_messages();
        assert!(popup.is_visible());
        unsafe {
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_BADGE_HIDE), LPARAM(0));
        }
        pump_messages();
        assert!(
            popup.is_visible(),
            "card mode must never be dismissed by TIMER_BADGE_HIDE"
        );

        cleanup_popup(&popup);
    }

    #[test]
    fn floating_popup_tooltip_hwnd_shows_unoccluded_click_through_and_cleans_up() {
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

        let r_flip = compute_popup_tooltip_screen_rect(
            rect(260.0, 170.0, 288.0, 194.0),
            POINT { x: 400, y: 840 },
            work,
            "更多操作",
            96,
        );
        assert!(r_flip.bottom <= 840 + 170 - 5);
        assert!(r_flip.top >= work.top + 6);

        let popup = SelectionPopup::create(Palette::for_dark(true), DisplaySettings::default(), |_| {})
            .expect("create popup");
        let hwnd = popup.hwnd();
        let tip_hwnd = popup.tooltip_hwnd();
        assert!(!tip_hwnd.0.is_null(), "expected floating tooltip HWND");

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
        pump_messages();

        let copy_pt = with_popup(hwnd, |p| {
            let hb = p
                .hits
                .iter()
                .find(|h| h.id == PopupHit::Copy && h.enabled)
                .unwrap();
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
        assert!(
            unsafe { IsWindowVisible(tip_hwnd).as_bool() },
            "floating tooltip HWND should become visible after TIMER_TOOLTIP"
        );
        let mut tip_rc = RECT::default();
        unsafe {
            let _ = GetWindowRect(tip_hwnd, &mut tip_rc);
        }
        assert!(
            tip_rc.right - tip_rc.left >= 60,
            "tooltip width too small: {tip_rc:?}"
        );
        assert!(
            tip_rc.bottom - tip_rc.top >= 20,
            "tooltip height too small: {tip_rc:?}"
        );

        unsafe {
            SendMessageW(hwnd, WM_MOUSELEAVE, WPARAM(0), LPARAM(0));
        }
        pump_messages();
        assert!(
            !unsafe { IsWindowVisible(tip_hwnd).as_bool() },
            "floating tooltip HWND must hide on WM_MOUSELEAVE"
        );

        cleanup_popup(&popup);
        assert!(
            !unsafe { IsWindow(tip_hwnd).as_bool() },
            "tooltip HWND must be destroyed on popup WM_DESTROY"
        );
    }

    #[test]
    fn selection_popup_applies_display_spacing_live_for_translations_and_word_cards() {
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
        pump_messages();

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

        let wc = r#"{"headword":"alignment","phonetic":"/əˈlaɪn.mənt/","senses":[{"pos":"n.","meaning":"排列，对齐；一致性，协调"}],"examples":[{"en":"The alignments of the stars were believed to influence human destiny.","zh":"星星的排列被认为会影响人类的命运。"}]}"#;
        disp.spacing = 0;
        popup.set_display(disp.clone());
        popup.start_card(
            RichText::plain("alignment"),
            0,
            140,
            140,
            "词卡释义",
            "…",
            false,
            false,
        );
        popup.set_word_card_mode(true, false);
        popup.complete(&RichText::plain(wc), false, "120 ms", false, None);
        pump_messages();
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

        cleanup_popup(&popup);
    }

    #[test]
    fn smooth_stream_reveal_and_liquid_ink_fade_settles_to_full_ink_and_stops_timer() {
        let popup = SelectionPopup::create(Palette::for_dark(true), DisplaySettings::default(), |_| {})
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

        let (initial_shown, has_fade, is_running_timer) = with_popup(hwnd, |p| {
            (
                p.result_box.get_text().chars().count(),
                p.result_box.has_active_fade(),
                p.anim_running,
            )
        });
        pump_messages();
        assert!(
            initial_shown > 0 && initial_shown < burst.chars().count(),
            "expected smooth paced reveal (< {} chars), got {initial_shown}",
            burst.chars().count()
        );
        assert!(
            has_fade,
            "newly revealed streaming chars should start soft ink fade-in"
        );
        assert!(
            is_running_timer,
            "60fps TIMER_ANIM must be active during streaming"
        );

        for _ in 0..4 {
            with_popup_mut(hwnd, |p| p.advance_test_clock(Duration::from_millis(16)));
            unsafe {
                SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
            }
            pump_messages();
        }
        let mid_shown = with_popup(hwnd, |p| p.result_box.get_text().chars().count());
        assert!(
            mid_shown > initial_shown,
            "stream revealer must advance smoothly on TIMER_ANIM: initial={initial_shown}, mid={mid_shown}"
        );

        let final_txt = format!("{burst}最终完成。");
        popup.complete(&RichText::plain(&final_txt), false, "260 ms", false, None);
        pump_messages();
        let shown_on_complete = with_popup(hwnd, |p| p.result_box.get_text());
        assert_eq!(shown_on_complete, final_txt);

        with_popup_mut(hwnd, |p| p.advance_test_clock(Duration::from_millis(450)));
        unsafe {
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
        }
        pump_messages();
        let (fade_after, timer_after) =
            with_popup(hwnd, |p| (p.result_box.has_active_fade(), p.anim_running));
        assert!(!fade_after, "all fade cohorts must settle cleanly to full ink");
        assert!(
            !timer_after,
            "TIMER_ANIM must auto-stop at 0% idle CPU once fade settles"
        );

        cleanup_popup(&popup);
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
        let mut spring = SpringRect::from_rect(start);
        let mut heights = vec![start.bottom - start.top];

        for _ in 0..5 {
            let (r, moving) = spring.step_toward(target_line2, 0.016, DEFAULT_SPRING_OMEGA);
            assert!(moving);
            let h = r.bottom - r.top;
            assert!(h >= *heights.last().unwrap(), "height must not dip mid-growth");
            assert!(
                h <= target_line2.bottom - target_line2.top,
                "must not overshoot line 2"
            );
            heights.push(h);
        }
        let first_delta = heights[1] - heights[0];
        let peak_delta = heights.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(
            peak_delta >= first_delta && first_delta > 0,
            "critically damped spring should accelerate smoothly: deltas={:?}",
            heights.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>()
        );

        let final_h = target_line3.bottom - target_line3.top;
        let mut settled = false;
        let mut last_r = spring.current_rect();
        for _ in 0..45 {
            let (r, moving) = spring.step_toward(target_line3, 0.016, DEFAULT_SPRING_OMEGA);
            let h = r.bottom - r.top;
            assert!(h >= last_r.bottom - last_r.top, "retarget must stay monotonic");
            assert!(
                h <= final_h,
                "retarget must never overshoot: h={h}, target={final_h}"
            );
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
        use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, WS_CLIPCHILDREN};

        let popup = SelectionPopup::create(Palette::for_dark(true), DisplaySettings::default(), |_| {})
            .expect("create popup");
        let hwnd = popup.hwnd();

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
        pump_messages();

        let rect_now = || unsafe {
            let mut rc = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rc);
            rc
        };
        let initial_rc = rect_now();
        let initial_h = initial_rc.bottom - initial_rc.top;

        let multi = "这是一段用于验证划词翻译窗口在流式输出自动换行拉长时，能够保持零闪烁、无滚动条跳动、无分层表面撕裂，并以苹果式临界阻尼弹簧丝滑伸展的多行测试译文。\n第二段继续追加多行文本以确认高度连续平滑增长且首行始终稳固不动。";
        popup.update_progress(&RichText::plain(multi), "正在生成译文…");

        let mut observed_heights = vec![initial_h];
        let mut saw_intermediate_height = false;
        unsafe {
            let _ = KillTimer(hwnd, TIMER_ANIM);
        }
        for _ in 0..40 {
            with_popup_mut(hwnd, |p| {
                p.advance_test_clock(Duration::from_millis(16));
            });
            unsafe {
                SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
            }
            pump_messages();

            let r = rect_now();
            let h = r.bottom - r.top;
            let prev_h = *observed_heights.last().unwrap();
            assert!(
                h >= prev_h,
                "streaming elongation height regressed: prev={prev_h}, cur={h}"
            );
            if h > initial_h {
                let ex_now = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
                assert_eq!(
                    ex_now & (WS_EX_LAYERED.0 as isize),
                    0,
                    "WS_EX_LAYERED must be cleared before/during animated elongation"
                );
            }
            with_popup(hwnd, |p| {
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

        popup.complete(&RichText::plain(multi), false, "320 ms", false, None);
        pump_messages();
        with_popup_mut(hwnd, |p| p.advance_test_clock(Duration::from_millis(450)));
        unsafe {
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
            SendMessageW(hwnd, WM_TIMER, WPARAM(TIMER_ANIM), LPARAM(0));
        }
        pump_messages();
        let (gliding_after, timer_after, ex_final) = with_popup(hwnd, |p| {
            (
                p.bounds_gliding,
                p.anim_running,
                unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) },
            )
        });
        assert!(!gliding_after, "spring glide must finish cleanly after completion");
        assert!(!timer_after, "TIMER_ANIM must auto-stop at 0% idle CPU");
        assert_eq!(ex_final & (WS_EX_LAYERED.0 as isize), 0);

        cleanup_popup(&popup);
    }

    #[test]
    fn footer_mode_keeps_chips_on_cancel_and_partial_error() {
        assert_eq!(resolve_popup_footer_mode(true, false, true), PopupFooterMode::Running);
        assert_eq!(resolve_popup_footer_mode(true, true, true), PopupFooterMode::Running);
        assert_eq!(resolve_popup_footer_mode(false, true, true), PopupFooterMode::ResultActions);
        assert_eq!(resolve_popup_footer_mode(false, true, false), PopupFooterMode::ResultActions);
        assert_eq!(resolve_popup_footer_mode(false, false, true), PopupFooterMode::StatusOnly);
        assert_eq!(resolve_popup_footer_mode(false, false, false), PopupFooterMode::Minimal);
        assert_eq!(popup_footer_height_logical(false, true, true), 42);
        assert_eq!(popup_footer_height_logical(true, true, true), 36);
        assert_eq!(popup_footer_height_logical(false, false, false), 14);
        assert_eq!(POPUP_CARD_MIN_W, 340);
    }

    #[test]
    fn popup_cancel_partial_error_grips_narrow_header_and_capturechanged_live_win32() {
        let popup = SelectionPopup::create(Palette::for_dark(true), DisplaySettings::default(), |_| {})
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
        pump_messages();
        with_popup(hwnd, |p| {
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
        pump_messages();
        with_popup(hwnd, |p| {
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
        pump_messages();
        with_popup(hwnd, |p| {
            assert!(p.status_error);
            assert!(p.hits.iter().any(|h| h.id == PopupHit::Favourite));
            assert!(p.hits.iter().any(|h| h.id == PopupHit::GripBR));
            assert!(p.hits.iter().any(|h| h.id == PopupHit::GripTL));
        });

        // 4. Narrow min width (340 logical px) + "已复制" must preserve positive DragHeader width
        popup.set_copied_feedback(true);
        let rc_inst = popup_rc(hwnd).unwrap();
        with_popup_mut(hwnd, |p| {
            let min_w = p.px(POPUP_CARD_MIN_W);
            let min_h = p.px(180);
            p.manual_bounds = Some(RECT {
                left: 100,
                top: 100,
                right: 100 + min_w,
                bottom: 100 + min_h,
            });
        });
        place_popup_window(&rc_inst);
        with_popup(hwnd, |p| p.repaint());
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        pump_messages();
        with_popup(hwnd, |p| {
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
        with_popup_mut(hwnd, |p| {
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
        pump_messages();
        assert!(
            !popup.is_dragging(),
            "WM_CAPTURECHANGED must clear drag_kind so is_dragging() never wedges"
        );
        with_popup(hwnd, |p| {
            assert!(p.pressed.is_none(), "WM_CAPTURECHANGED must clear pressed");
        });

        cleanup_popup(&popup);
    }

    #[test]
    fn cached_rich_preview_flag_and_min_width_hint_stay_synchronized() {
        let popup = SelectionPopup::create(Palette::for_dark(true), DisplaySettings::default(), |_| {})
            .expect("create popup");
        let hwnd = popup.hwnd();

        popup.start_card(
            RichText::plain("hello"),
            0,
            200,
            200,
            "划词翻译",
            "正在翻译…",
            false,
            false,
        );
        with_popup(hwnd, |p| {
            assert!(!p.has_rich_preview);
            assert!(p.is_word_selection);
        });

        popup.update_progress_with_raw(&RichText::plain("plain text"), "plain text", "正在翻译…");
        with_popup(hwnd, |p| {
            assert!(!p.has_rich_preview);
        });

        let latex = "结果：$$E = mc^2$$";
        popup.complete_with_raw(&RichText::plain("结果：E = mc²"), latex, false, "120 ms", false, None);
        with_popup_mut(hwnd, |p| {
            assert!(p.has_rich_preview);
            let base = p.compute_card_bounds_with_min_w(0);
            let wide_hint = p.px(548);
            let widened = p.compute_card_bounds_with_min_w(wide_hint);
            assert!(
                (widened.right - widened.left) >= (base.right - base.left),
                "min_w_hint must never shrink below base width"
            );
            assert!(
                (widened.right - widened.left) >= wide_hint.min((p.monitor.work.right - p.monitor.work.left - p.px(32)).max(p.px(POPUP_CARD_MIN_W))),
                "min_w_hint should start width search at least at prev_w"
            );
        });

        popup.dismiss();
        with_popup(hwnd, |p| {
            assert!(!p.has_rich_preview);
            assert!(!p.is_word_selection);
        });
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump_messages();
    }

    #[test]
    fn offer_ocr_badge_sets_drag_rect_and_click_dispatches_trigger_drag_ocr() {
        use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, WM_LBUTTONDOWN, WM_LBUTTONUP};

        let actions: Rc<RefCell<Vec<PopupAction>>> = Rc::new(RefCell::new(Vec::new()));
        let actions_cb = Rc::clone(&actions);
        let popup = SelectionPopup::create(
            Palette::for_dark(false),
            DisplaySettings::default(),
            move |act| {
                actions_cb.borrow_mut().push(act);
            },
        )
        .expect("create popup");
        let hwnd = popup.hwnd();
        let drag_rc = RECT {
            left: 120,
            top: 240,
            right: 420,
            bottom: 300,
        };
        popup.offer_ocr_badge(drag_rc, 0, 420, 300);
        pump_messages();
        assert!(popup.is_visible());
        assert!(popup.is_ocr_badge());

        // Simulate clicking the center of the badge -> must emit PopupAction::TriggerDragOcr(drag_rc)
        let mut client = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut client);
        }
        let cx = ((client.right - client.left) / 2).max(1) as u16;
        let cy = ((client.bottom - client.top) / 2).max(1) as u16;
        let lp = LPARAM(((cy as usize) << 16 | (cx as usize)) as isize);
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDOWN, WPARAM(1), lp);
            SendMessageW(hwnd, WM_LBUTTONUP, WPARAM(0), lp);
        }
        pump_messages();
        assert_eq!(
            actions.borrow().as_slice(),
            &[PopupAction::TriggerDragOcr(drag_rc)]
        );

        // Switching to normal text badge clears OCR badge mode
        popup.offer_badge(RichText::plain("hello"), 0, 420, 300);
        assert!(!popup.is_ocr_badge());
        cleanup_popup(&popup);
    }

    #[test]
    fn plain_screenshot_translation_never_prewarms_webview2_while_formula_does() {
        let popup = SelectionPopup::create(
            Palette::for_dark(true),
            DisplaySettings::default(),
            |_| {},
        )
        .expect("create popup");
        let hwnd = popup.hwnd();
        let hub = WebViewEnvHub::new(std::env::temp_dir().join("bf-popup-no-prewarm-test"));
        let resolver: AssetResolver = Arc::new(|_| None);
        popup.attach_webview_runtime(hub.clone(), resolver);
        popup.set_auto_preview_formula(true);

        // 1. Plain screenshot translation (`is_screenshot = true`, normal text) MUST NOT prewarm WebView2.
        popup.start_card(
            RichText::plain("Hello world from plain screenshot OCR"),
            0,
            200,
            200,
            "截图翻译",
            "正在翻译…",
            true,
            false,
        );
        pump_messages();
        with_popup(hwnd, |p| {
            assert!(p.is_screenshot);
            assert!(
                !p.should_prewarm_preview(),
                "plain screenshot must not trigger WebView2 prewarm"
            );
            assert!(
                !p.preview.has_host(),
                "plain screenshot must not create a WebView2 host"
            );
        });
        assert!(!hub.is_ready());
        assert_eq!(hub.active_host_count(), 0);

        // 2. Formula OCR heading and LaTeX/table selections DO qualify for parallel prewarm.
        with_popup_mut(hwnd, |p| {
            p.heading = "公式识别 (LaTeX)".into();
            p.selection = RichText::plain("");
            assert!(p.should_prewarm_preview());

            p.heading = "划词翻译".into();
            p.selection = RichText::plain("$$E = mc^2$$");
            assert!(p.should_prewarm_preview());

            // Word card or auto_preview_formula=false suppresses prewarm cleanly.
            p.is_word_card = true;
            assert!(!p.should_prewarm_preview());
            p.is_word_card = false;
            p.auto_preview_formula = false;
            assert!(!p.should_prewarm_preview());
        });

        cleanup_popup(&popup);
    }
}
