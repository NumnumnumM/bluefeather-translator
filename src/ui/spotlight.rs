//! Apple Spotlight / Raycast-inspired floating quick translation bar
//! (`聚光灯快捷翻译栏`): borderless DWM-rounded top-most card with keyboard-first
//! input, inline target-language quick switcher, streaming `RichEditBox` output
//! with Fluent overlay scrollbar, and compact bottom action chips.

use crate::core::config::DisplaySettings;
use crate::core::markdown::{
    has_markdown_syntax, render_translation_markdown, DocFeatures, IncrementalMarkdownState,
};
use crate::core::rich_text::RichText;
use crate::platform::theme::{
    decorate_window, monitor_at, rgb_to_colorref, scale_px, set_window_border_color, window_dpi,
    MonitorMetrics,
};
use crate::ui::d2d::{BtnStyle, Canvas, D2dSurface, HitBox, IconKind};
use crate::ui::lang_menu::{short_lang_pill, show_target_lang_menu};
use crate::ui::palette::Palette;
use crate::ui::preview_pane::InlinePreviewPane;
use crate::ui::richedit::{handle_request_resize_notify, RichEditBox};
use crate::ui::webview_preview::{AssetResolver, PreviewHostEvent, WebViewEnvHub};
use crate::ui::win32_util::{
    drag_richedit_scroll, is_placing_window, track_mouse_leave, CellGuard, PlacingGuard,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Instant;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, DeleteObject, DrawTextW, EndPaint, GetDC, InvalidateRect,
    RedrawWindow, ReleaseDC, SelectObject, SetBkMode, SetTextColor, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, FW_NORMAL, HDC, HFONT, HGDIOBJ, PAINTSTRUCT, RDW_ALLCHILDREN,
    RDW_INVALIDATE, RDW_UPDATENOW, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Controls::RichEdit::{
    EM_GETTEXTLENGTHEX, GETTEXTLENGTHEX, GTL_DEFAULT, GTL_NUMCHARS,
};
use windows::Win32::UI::Controls::{EM_GETLINECOUNT, WM_MOUSELEAVE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_CONTROL, VK_ESCAPE, VK_MENU, VK_RETURN,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
    IsChild, IsWindow, IsWindowVisible, KillTimer, LoadCursorW, RegisterClassExW, SendMessageW,
    SetCursor, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    GWLP_WNDPROC, HWND_TOPMOST, IDC_ARROW, IDC_HAND, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_HIDE, WA_INACTIVE, WM_ACTIVATE, WM_CAPTURECHANGED, WM_COMMAND, WM_DESTROY, WM_DPICHANGED,
    WM_ERASEBKGND, WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KILLFOCUS,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_MOVE, WM_NCDESTROY, WM_NOTIFY,
    WM_PAINT, WM_PRINTCLIENT, WM_SETCURSOR, WM_SETFOCUS, WM_SIZE, WM_TIMER, WM_WINDOWPOSCHANGED,
    WNDCLASSEXW, WNDPROC, WS_CLIPCHILDREN, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

/// Default Spotlight card logical width at 96 DPI.
pub const SPOTLIGHT_WIDTH_DIP: i32 = 620;
/// Compact single-line input bar logical height at 96 DPI.
pub const SPOTLIGHT_COMPACT_HEIGHT_DIP: i32 = 64;
/// Maximum auto-growing multiline input bar logical height at 96 DPI.
pub const SPOTLIGHT_MAX_INPUT_HEIGHT_DIP: i32 = 112;
/// Maximum expanded Spotlight total logical height at 96 DPI.
pub const SPOTLIGHT_MAX_TOTAL_HEIGHT_DIP: i32 = 440;
/// Bottom action bar logical height at 96 DPI when expanded.
pub const SPOTLIGHT_FOOTER_HEIGHT_DIP: i32 = 44;

const ID_INPUT_BOX: usize = 301;
const ID_RESULT_BOX: usize = 302;
const EN_CHANGE_CODE: u16 = 0x0300;
const PLACEHOLDER_TEXT: &str = "输入或粘贴要翻译的内容，Enter 立即翻译，Esc 关闭";

const TIMER_ANIM: usize = 701;
const TIMER_COPY_FEEDBACK: usize = 702;
const COPY_FEEDBACK_MS: u32 = 1500;

/// Events emitted by [`SpotlightBar`] to the application controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpotlightEvent {
    /// User pressed `Enter` / `Ctrl+Enter` (or clicked the Enter button, or changed target
    /// language while text is present, or debounced auto-translate fired).
    Translate { text: String, target: String },
    /// User pressed `Esc` or clicked Cancel while a translation was running.
    Cancel,
    /// User selected a new target language from the quick-switch pill.
    TargetChanged(String),
    /// User clicked `复制` or pressed `Ctrl+Shift+C`.
    CopyResult(RichText),
    /// User clicked `钉住到桌面` to hand off source + result to `SelectionPopup` / Pin.
    PinToDesktop {
        source: String,
        result: RichText,
        target: String,
    },
    /// User clicked `在主窗口打开` to promote source + result into `MainWindow`.
    OpenInMain {
        source: String,
        result: RichText,
        target: String,
    },
    /// User clicked `词卡` (shown when translating a single word).
    OpenWordCard { word: String, target: String },
    /// User clicked `朗读` / `停止` to toggle translation TTS playback.
    ToggleSpeak { text: String },
    /// User clicked `读原文` / `停止` to toggle source-text TTS playback.
    ToggleSpeakSource { text: String },
    /// User clicked an external `http(s)/mailto:` link inside the in-place preview pane.
    OpenExternalUrl(String),
    /// User clicked a code-block copy button inside the in-place preview pane.
    PreviewCopyText(String),
    /// Spotlight window closed (via `Esc`, focus loss, or toggle-hide).
    Hidden,
}

/// Pure physical-pixel geometry computed by [`compute_spotlight_layout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpotlightLayoutMetrics {
    pub window_rect: RECT,
    pub input_bar_h: i32,
    pub result_area_h: i32,
    pub footer_h: i32,
    pub expanded: bool,
}

/// Compute exact physical-pixel bounds and section heights for the Spotlight bar
/// centered horizontally in the upper-third of `work_area` at `dpi`, cleanly clamped
/// inside `work_area` across arbitrary DPIs and multi-monitor topologies.
pub fn compute_spotlight_layout(
    work_area: RECT,
    dpi: u32,
    input_content_px: Option<i32>,
    result_content_px: Option<i32>,
    expanded: bool,
) -> SpotlightLayoutMetrics {
    let eff_dpi = dpi.max(72);
    let px = |logical: i32| scale_px(logical, eff_dpi);

    let work_w = (work_area.right - work_area.left).max(1);
    let work_h = (work_area.bottom - work_area.top).max(1);
    let margin = px(16);

    let min_w = px(320).min(work_w);
    let max_w = (work_w - margin * 2).max(min_w).min(work_w);
    let w = px(SPOTLIGHT_WIDTH_DIP).clamp(min_w, max_w);

    let min_input_h = px(SPOTLIGHT_COMPACT_HEIGHT_DIP);
    let max_input_h = px(SPOTLIGHT_MAX_INPUT_HEIGHT_DIP).max(min_input_h);
    let raw_input_h = input_content_px
        .map(|h| h + px(30))
        .unwrap_or(min_input_h)
        .clamp(min_input_h, max_input_h);

    let max_work_h = (work_h - margin * 2).max(px(48).min(work_h)).min(work_h);
    let input_bar_h = raw_input_h.min(max_work_h);

    let (result_area_h, footer_h, total_h) = if expanded {
        let foot_h = px(SPOTLIGHT_FOOTER_HEIGHT_DIP);
        let max_total_h = px(SPOTLIGHT_MAX_TOTAL_HEIGHT_DIP)
            .min(max_work_h)
            .max(input_bar_h);
        let avail_after_input = (max_total_h - input_bar_h).max(0);
        let eff_foot = foot_h.min(avail_after_input);
        let max_res_h = (avail_after_input - eff_foot).max(0);
        let min_res_h = px(64).min(max_res_h);
        let res_vpad = px(24);
        let desired_res = result_content_px
            .map(|h| h + res_vpad)
            .unwrap_or(min_res_h)
            .clamp(min_res_h, max_res_h);
        let total = (input_bar_h + desired_res + eff_foot).min(max_total_h);
        (desired_res, eff_foot, total)
    } else {
        (0, 0, input_bar_h)
    };

    let pad_x = margin.min((work_w - w).max(0) / 2);
    let min_x = work_area.left + pad_x;
    let max_x = (work_area.right - w - pad_x).max(min_x);
    let x = (work_area.left + (work_w - w) / 2).clamp(min_x, max_x);

    let pad_y = margin.min((work_h - total_h).max(0) / 2);
    let min_y = work_area.top + pad_y;
    let max_y = (work_area.bottom - total_h - pad_y).max(min_y);
    // Anchor at ~22% down the work area so compact mode sits in the upper-third
    // and expansion down to 440 DIP stays comfortably anchored without jumping upward.
    let preferred_top = work_area.top + ((work_h as f64) * 0.22).round() as i32;
    let y = preferred_top.clamp(min_y, max_y);

    SpotlightLayoutMetrics {
        window_rect: RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + total_h,
        },
        input_bar_h,
        result_area_h,
        footer_h,
        expanded,
    }
}

/// Format elapsed translation duration for the Spotlight status/latency pill.
pub fn format_latency_pill(elapsed_ms: u64) -> String {
    if elapsed_ms < 1000 {
        format!("{elapsed_ms} ms")
    } else {
        let tenths = (elapsed_ms + 50) / 100;
        format!("{}.{} s", tenths / 10, tenths % 10)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpotlightHit {
    DragBar,
    TargetLang,
    SubmitOrCancel,
    Copy,
    Preview,
    Pin,
    OpenMain,
    WordCard,
    Speak,
    SpeakSource,
    CancelFooter,
    ResultScroll,
}

#[derive(Clone, Copy)]
enum ChildRole {
    Input,
    Result,
}

struct SpotlightChildSubclass {
    parent_hwnd: HWND,
    role: ChildRole,
    orig_proc: isize,
    composing: bool,
    placeholder_rgb: u32,
    placeholder_font: HFONT,
    placeholder_dpi: u32,
    placeholder_pt: i32,
}

impl SpotlightChildSubclass {
    fn ensure_placeholder_font(&mut self, dpi: u32, pt: i32) -> HFONT {
        let eff_dpi = dpi.max(72);
        let eff_pt = pt.clamp(8, 24);
        if !self.placeholder_font.0.is_null()
            && self.placeholder_dpi == eff_dpi
            && self.placeholder_pt == eff_pt
        {
            return self.placeholder_font;
        }
        self.free_font();
        let height = -((eff_pt as f64) * (eff_dpi as f64) / 72.0).round() as i32;
        self.placeholder_font = unsafe {
            CreateFontW(
                height,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                w!("Microsoft YaHei UI"),
            )
        };
        self.placeholder_dpi = eff_dpi;
        self.placeholder_pt = eff_pt;
        self.placeholder_font
    }

    fn free_font(&mut self) {
        if !self.placeholder_font.0.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.placeholder_font.0));
            }
            self.placeholder_font = HFONT::default();
        }
    }
}

impl Drop for SpotlightChildSubclass {
    fn drop(&mut self) {
        self.free_font();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpotlightStreamMeasureKey {
    line_count: i32,
    res_w: i32,
    span_count: usize,
    input_bar_h: i32,
}

struct SpotlightInner {
    hwnd: HWND,
    surface: D2dSurface,
    input_box: RichEditBox,
    result_box: RichEditBox,
    palette: Palette,
    display: DisplaySettings,
    dpi: u32,
    monitor: MonitorMetrics,
    visible: bool,
    expanded: bool,
    loading: bool,
    is_error: bool,
    is_single_word: bool,
    copied_feedback: bool,
    speaking: bool,
    speaking_source: bool,
    menu_open: bool,
    target_code: String,
    recent_targets: Vec<String>,
    result: RichText,
    raw_result: String,
    md_state: IncrementalMarkdownState,
    doc_features: DocFeatures,
    has_rich_preview: bool,
    status_pill: String,
    status_is_error: bool,
    anim_start: Instant,
    anim_running: bool,
    has_input: bool,
    cached_input_measure: Option<(i32, Option<i32>)>,
    stream_measure_key: Option<SpotlightStreamMeasureKey>,
    suppress_en_change: bool,
    manual_origin: Option<POINT>,
    drag_state: Option<(SpotlightHit, POINT, RECT)>,
    last_layout: SpotlightLayoutMetrics,
    result_scroll_track: Option<D2D_RECT_F>,
    hits: Vec<HitBox<SpotlightHit>>,
    hover: Option<SpotlightHit>,
    pressed: Option<SpotlightHit>,
    preview: InlinePreviewPane,
    auto_preview_formula: bool,
    on_event: Rc<dyn Fn(SpotlightEvent)>,
}

thread_local! {
    static SPOTLIGHT_INSTANCES: RefCell<HashMap<isize, SpotlightInner>> = RefCell::new(HashMap::new());
    static SPOTLIGHT_CHILD_SUBCLASSES: RefCell<HashMap<isize, SpotlightChildSubclass>> =
        RefCell::new(HashMap::new());
    static SUPPRESS_DEACTIVATE: Cell<bool> = const { Cell::new(false) };
}

static SPOTLIGHT_CLASS: OnceLock<()> = OnceLock::new();

fn suppress_deactivate_guard() -> CellGuard<bool> {
    CellGuard::enter(&SUPPRESS_DEACTIVATE, true)
}

/// Floating Apple Spotlight / Raycast-inspired quick translation bar.
pub struct SpotlightBar {
    hwnd: HWND,
}

impl SpotlightBar {
    /// Create a hidden Spotlight bar window ready for instant [`Self::show_and_focus`] or [`Self::toggle`].
    pub fn create<F>(palette: Palette, display: DisplaySettings, on_event: F) -> Result<Self, String>
    where
        F: Fn(SpotlightEvent) + 'static,
    {
        SPOTLIGHT_CLASS.get_or_init(|| unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(spotlight_wnd_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("BluefeatherSpotlightBar"),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });

        let mon = monitor_at(0, 0);
        let init_layout = compute_spotlight_layout(mon.work, mon.dpi, None, None, false);
        let init_w = (init_layout.window_rect.right - init_layout.window_rect.left).max(1);
        let init_h = (init_layout.window_rect.bottom - init_layout.window_rect.top).max(1);
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("BluefeatherSpotlightBar"),
                w!("蓝羽聚光灯快译"),
                WS_POPUP | WS_CLIPCHILDREN,
                init_layout.window_rect.left,
                init_layout.window_rect.top,
                init_w,
                init_h,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .map_err(|_| "无法创建聚光灯快捷翻译栏。".to_string())?
        };

        let input_font_pt = (display.font_size + 1).clamp(11, 20);
        let input_box = RichEditBox::create_with_scrollbar(
            hwnd,
            ID_INPUT_BOX,
            false,
            palette.card,
            palette.ink,
            &display.font_family,
            input_font_pt,
            2,
            false,
        )?;
        let result_box = RichEditBox::create_with_scrollbar(
            hwnd,
            ID_RESULT_BOX,
            true,
            palette.card,
            palette.ink,
            &display.font_family,
            display.font_size.clamp(10, 22),
            display.spacing.clamp(2, 16),
            false,
        )?;
        result_box.set_visible(false);

        install_child_subclass(
            input_box.hwnd,
            hwnd,
            ChildRole::Input,
            palette.muted,
            mon.dpi,
            input_font_pt,
        );
        install_child_subclass(
            result_box.hwnd,
            hwnd,
            ChildRole::Result,
            palette.muted,
            mon.dpi,
            display.font_size,
        );

        decorate_window(hwnd, palette.dark, None, None, false, false);
        set_window_border_color(hwnd, Some(palette.border));

        let inner = SpotlightInner {
            hwnd,
            surface: D2dSurface::new(hwnd),
            input_box,
            result_box,
            palette,
            display,
            dpi: mon.dpi,
            monitor: mon,
            visible: false,
            expanded: false,
            loading: false,
            is_error: false,
            is_single_word: false,
            copied_feedback: false,
            speaking: false,
            speaking_source: false,
            menu_open: false,
            target_code: "auto".into(),
            recent_targets: Vec::new(),
            result: RichText::default(),
            raw_result: String::new(),
            md_state: IncrementalMarkdownState::new(),
            doc_features: DocFeatures::NONE,
            has_rich_preview: false,
            status_pill: String::new(),
            status_is_error: false,
            anim_start: Instant::now(),
            anim_running: false,
            has_input: false,
            cached_input_measure: None,
            stream_measure_key: None,
            suppress_en_change: false,
            manual_origin: None,
            drag_state: None,
            last_layout: init_layout,
            result_scroll_track: None,
            hits: Vec::new(),
            hover: None,
            pressed: None,
            preview: InlinePreviewPane::new(true),
            auto_preview_formula: true,
            on_event: Rc::new(on_event),
        };

        SPOTLIGHT_INSTANCES.with(|m| {
            m.borrow_mut().insert(hwnd.0 as isize, inner);
        });
        layout_children_for(hwnd, init_w, init_h, true);
        Ok(Self { hwnd })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Attach the shared lazy WebView2 environment and embedded asset resolver so formulas
    /// and Markdown render in-place inside Spotlight's result pane.
    pub fn attach_webview_runtime(&self, env: WebViewEnvHub, resolver: AssetResolver) {
        with_inner_mut(self.hwnd, |s| {
            s.preview.set_context(env, resolver);
        });
    }

    /// Configure whether formulas/tables automatically switch to in-place KaTeX preview.
    pub fn set_auto_preview_formula(&self, enabled: bool) {
        with_inner_mut(self.hwnd, |s| {
            s.auto_preview_formula = enabled;
        });
    }

    pub fn input_hwnd(&self) -> HWND {
        with_inner(self.hwnd, |s| s.input_box.hwnd).unwrap_or_default()
    }

    pub fn result_hwnd(&self) -> HWND {
        with_inner(self.hwnd, |s| s.result_box.hwnd).unwrap_or_default()
    }

    /// Show the Spotlight bar centered horizontally in the upper-third of the monitor
    /// currently under the mouse cursor, grab foreground focus cleanly, and prefill/select
    /// any initial text.
    pub fn show_and_focus(
        &mut self,
        prefill: Option<&str>,
        target: &str,
        recent_targets: &[String],
        palette: Palette,
    ) {
        let mut cursor = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cursor);
        }
        let mon = monitor_at(cursor.x, cursor.y);
        let mut input_hwnd = HWND::default();

        with_inner_mut(self.hwnd, |s| {
            s.monitor = mon;
            s.dpi = mon.dpi;
            s.palette = palette;
            s.target_code = if target.is_empty() {
                "auto".into()
            } else {
                target.to_string()
            };
            s.recent_targets = recent_targets.to_vec();
            s.visible = true;
            s.expanded = false;
            s.loading = false;
            s.is_error = false;
            s.is_single_word = false;
            s.copied_feedback = false;
            s.speaking = false;
            s.menu_open = false;
            s.manual_origin = None;
            s.drag_state = None;
            s.hover = None;
            s.pressed = None;
            s.result = RichText::default();
            s.raw_result.clear();
            s.md_state.reset();
            s.doc_features = DocFeatures::NONE;
            s.has_rich_preview = false;
            s.cached_input_measure = None;
            s.stream_measure_key = None;
            s.status_pill.clear();
            s.status_is_error = false;
            s.anim_running = false;
            s.sync_editor_themes();

            s.suppress_en_change = true;
            let text = prefill.unwrap_or("");
            s.input_box.set_plain(text);
            s.has_input = !text.trim().is_empty();
            if !text.is_empty() {
                s.input_box.select_all();
            }
            s.suppress_en_change = false;

            s.result_box.set_plain("");
            s.result_box.set_visible(false);
            s.preview.deactivate(true, true);
            s.surface.discard();
            input_hwnd = s.input_box.hwnd;
        });

        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_ANIM);
            let _ = KillTimer(self.hwnd, TIMER_COPY_FEEDBACK);
        }

        let _guard = suppress_deactivate_guard();
        apply_layout_and_bounds(self.hwnd, true);
        focus_spotlight_input(self.hwnd, input_hwnd);
    }

    /// Hide the Spotlight bar if visible, or show and focus it if hidden.
    /// Returns `true` if now visible, `false` if hidden.
    pub fn toggle(
        &mut self,
        prefill: Option<&str>,
        target: &str,
        recent_targets: &[String],
        palette: Palette,
    ) -> bool {
        if self.is_visible() {
            let was_loading = with_inner(self.hwnd, |s| s.loading).unwrap_or(false);
            let cb = with_inner(self.hwnd, |s| Rc::clone(&s.on_event));
            self.hide();
            if let Some(cb) = cb {
                if was_loading {
                    cb(SpotlightEvent::Cancel);
                }
                cb(SpotlightEvent::Hidden);
            }
            false
        } else {
            self.show_and_focus(prefill, target, recent_targets, palette);
            true
        }
    }

    /// Enter expanded loading state with an animated cobalt sweep and muted status placeholder.
    pub fn set_loading(&mut self, status: &str) {
        let status_label = if status.trim().is_empty() {
            "翻译中…".to_string()
        } else {
            status.trim().to_string()
        };
        let should_resize = with_inner_mut(self.hwnd, |s| {
            s.expanded = true;
            s.loading = true;
            s.is_error = false;
            s.copied_feedback = false;
            s.result = RichText::default();
            s.raw_result.clear();
            s.md_state.reset();
            s.doc_features = DocFeatures::NONE;
            s.has_rich_preview = false;
            s.stream_measure_key = None;
            s.status_pill = status_label.clone();
            s.status_is_error = false;
            s.anim_start = Instant::now();
            s.anim_running = true;
            s.result_box.set_text_color(s.palette.muted);
            s.result_box.set_plain(&status_label);
            s.result_box.set_visible(true);
            s.result_box.scroll_to_top();
            s.preview.deactivate(true, true);
            true
        })
        .unwrap_or(false);

        if should_resize {
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_ANIM, 16, None);
            }
            apply_layout_and_bounds(self.hwnd, false);
        }
    }

    /// Stream incremental translation text into the expanded result box and smoothly grow
    /// the card height up to [`SPOTLIGHT_MAX_TOTAL_HEIGHT_DIP`].
    pub fn set_streaming_text(&mut self, partial: &RichText) {
        self.set_streaming_text_with_raw(partial, &partial.text);
    }

    pub fn set_streaming_text_with_raw(&mut self, partial: &RichText, raw_markdown: &str) {
        let should_resize = with_inner_mut(self.hwnd, |s| {
            let was_expanded = s.expanded;
            s.expanded = true;
            s.loading = true;
            s.is_error = false;
            s.result = partial.clone();
            s.raw_result.clear();
            s.raw_result.push_str(raw_markdown);
            s.refresh_rich_preview_flag();
            if s.status_pill.is_empty() {
                s.status_pill = "翻译中…".into();
            }
            s.status_is_error = false;
            s.result_box.set_text_color(s.palette.ink);
            if s.preview.user_override() == Some(false) {
                s.result_box.set_plain(raw_markdown);
            } else {
                s.result_box.set_rich_text(partial);
            }
            s.result_box.set_visible(true);
            s.maybe_auto_activate_preview(true);
            if s.preview.is_active() {
                let raw = s.raw_preview_text();
                let _ = s.preview.push_content(&raw, true, false);
            }
            if !s.anim_running {
                s.anim_start = Instant::now();
                s.anim_running = true;
            }
            // Fast path: when already expanded at the current width/line/span count (and not
            // displaying WebView2 preview), skip `EM_REQUESTRESIZE` and `SetWindowPos`.
            if was_expanded && !s.preview_should_display() {
                let cur_w = (s.last_layout.window_rect.right - s.last_layout.window_rect.left).max(1);
                let res_w = (cur_w - s.px(44)).max(120);
                let line_count = s.result_box_line_count();
                let key = SpotlightStreamMeasureKey {
                    line_count,
                    res_w,
                    span_count: s.result.spans.len(),
                    input_bar_h: s.last_layout.input_bar_h,
                };
                if line_count > 0 && s.stream_measure_key == Some(key) {
                    return false;
                }
                s.stream_measure_key = Some(key);
            } else {
                s.stream_measure_key = None;
            }
            true
        })
        .unwrap_or(false);

        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_ANIM, 16, None);
        }
        if should_resize {
            apply_streaming_layout_and_bounds(self.hwnd);
        }
    }

    /// Display the final rich-text translation result with elapsed latency badge and
    /// optional single-word `词卡` action chip.
    pub fn set_result_rich(&mut self, rich: &RichText, elapsed_ms: u64, is_single_word: bool) {
        self.set_result_rich_with_raw(rich, &rich.text, elapsed_ms, is_single_word);
    }

    pub fn set_result_rich_with_raw(
        &mut self,
        rich: &RichText,
        raw_markdown: &str,
        elapsed_ms: u64,
        is_single_word: bool,
    ) {
        let should_resize = with_inner_mut(self.hwnd, |s| {
            s.expanded = true;
            s.loading = false;
            s.is_error = false;
            s.anim_running = false;
            s.is_single_word = is_single_word;
            s.stream_measure_key = None;
            s.result = rich.clone();
            s.raw_result = raw_markdown.to_string();
            s.refresh_rich_preview_flag();
            s.status_pill = format_latency_pill(elapsed_ms);
            s.status_is_error = false;
            s.result_box.set_text_color(s.palette.ink);
            if s.preview.user_override() == Some(false) {
                s.result_box.set_plain(raw_markdown);
            } else {
                s.result_box.set_rich_text(rich);
            }
            s.result_box.set_visible(true);
            s.maybe_auto_activate_preview(false);
            if s.preview.is_active() {
                let raw = s.raw_preview_text();
                let _ = s.preview.push_content(&raw, false, true);
            }
            true
        })
        .unwrap_or(false);

        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_ANIM);
        }
        if should_resize {
            apply_layout_and_bounds(self.hwnd, false);
        }
    }

    /// Re-render the visible Spotlight result when `markdown_render_enabled` is toggled.
    pub fn refresh_markdown_render(&self, enabled: bool) {
        let should_resize = with_inner_mut(self.hwnd, |s| {
            if !s.visible || !s.expanded || s.loading || s.is_error || s.raw_result.is_empty() {
                return false;
            }
            let display = if s.preview.user_override() == Some(false) {
                RichText::plain(&s.raw_result)
            } else if enabled && has_markdown_syntax(&s.raw_result) {
                render_translation_markdown(&s.raw_result, false)
            } else {
                RichText::plain(&s.raw_result)
            };
            s.result = display.clone();
            s.refresh_rich_preview_flag();
            s.result_box.set_text_color(s.palette.ink);
            if s.preview.user_override() == Some(false) {
                s.result_box.set_plain(&s.raw_result);
            } else {
                s.result_box.set_rich_text(&display);
            }
            true
        })
        .unwrap_or(false);
        if should_resize {
            apply_layout_and_bounds(self.hwnd, false);
        }
    }

    /// Show an error message cleanly in the expanded result pane.
    pub fn set_error(&mut self, msg: &str) {
        let should_resize = with_inner_mut(self.hwnd, |s| {
            s.expanded = true;
            s.loading = false;
            s.is_error = true;
            s.anim_running = false;
            s.is_single_word = false;
            s.result = RichText::default();
            s.raw_result.clear();
            s.md_state.reset();
            s.doc_features = DocFeatures::NONE;
            s.has_rich_preview = false;
            s.stream_measure_key = None;
            s.status_pill = "翻译失败".into();
            s.status_is_error = true;
            s.result_box.set_text_color(s.palette.error);
            s.result_box.set_plain(msg);
            s.result_box.set_visible(true);
            s.result_box.scroll_to_top();
            s.preview.deactivate(true, true);
            true
        })
        .unwrap_or(false);

        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_ANIM);
        }
        if should_resize {
            apply_layout_and_bounds(self.hwnd, false);
        }
    }

    /// Flash or clear the `已复制` visual confirmation on the copy chip.
    pub fn set_copied_feedback(&mut self, active: bool) {
        with_inner_mut(self.hwnd, |s| {
            s.copied_feedback = active;
        });
        if active {
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_COPY_FEEDBACK, COPY_FEEDBACK_MS, None);
            }
        } else {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_COPY_FEEDBACK);
            }
        }
        invalidate_spotlight(self.hwnd);
    }

    /// Update active TTS speech chip state (`朗读` / `停止`).
    pub fn set_speaking_state(&mut self, speaking: bool) {
        with_inner_mut(self.hwnd, |s| {
            s.speaking = speaking;
            if !speaking {
                s.speaking_source = false;
            }
        });
        invalidate_spotlight(self.hwnd);
    }

    /// Update active source-TTS chip state (`读原文` / `停止`).
    pub fn set_speaking_source_state(&mut self, speaking_source: bool) {
        with_inner_mut(self.hwnd, |s| {
            s.speaking_source = speaking_source;
            if speaking_source {
                s.speaking = false;
            }
        });
        invalidate_spotlight(self.hwnd);
    }

    /// Update the selected target language code (e.g. `"auto"`, `"zh"`, `"en"`).
    pub fn set_target_code(&mut self, target: &str) {
        with_inner_mut(self.hwnd, |s| {
            s.target_code = target.to_string();
        });
        invalidate_spotlight(self.hwnd);
    }

    pub fn target_code(&self) -> String {
        with_inner(self.hwnd, |s| s.target_code.clone()).unwrap_or_else(|| "auto".into())
    }

    pub fn input_text(&self) -> String {
        with_inner(self.hwnd, |s| s.input_box.get_text()).unwrap_or_default()
    }

    pub fn result_rich(&self) -> RichText {
        with_inner(self.hwnd, |s| s.result.clone()).unwrap_or_default()
    }

    /// Apply a new light/dark [`Palette`] immediately across Direct2D, DWM chrome, and child RichEdits.
    pub fn update_palette(&mut self, palette: Palette) {
        let is_vis = with_inner_mut(self.hwnd, |s| {
            s.palette = palette;
            s.sync_editor_themes();
            s.sync_preview_theme();
            s.visible
        })
        .unwrap_or(false);
        decorate_window(self.hwnd, palette.dark, None, None, false, false);
        set_window_border_color(self.hwnd, Some(palette.border));
        if is_vis {
            sync_redraw_spotlight(self.hwnd);
        } else {
            invalidate_spotlight(self.hwnd);
        }
    }

    /// Apply updated font/spacing [`DisplaySettings`] and re-measure layout if visible.
    pub fn update_display_settings(&mut self, display: DisplaySettings) {
        let is_vis = with_inner_mut(self.hwnd, |s| {
            s.display = display;
            s.cached_input_measure = None;
            s.stream_measure_key = None;
            s.sync_editor_themes();
            s.sync_preview_theme();
            s.visible
        })
        .unwrap_or(false);
        if is_vis {
            apply_layout_and_bounds(self.hwnd, false);
        }
    }

    /// Hide the Spotlight bar cleanly without leaking timers or focus state.
    pub fn hide(&mut self) {
        hide_spotlight_internal(self.hwnd);
    }

    pub fn is_visible(&self) -> bool {
        with_inner(self.hwnd, |s| s.visible).unwrap_or(false)
    }

    pub fn is_expanded(&self) -> bool {
        with_inner(self.hwnd, |s| s.expanded).unwrap_or(false)
    }

    /// Return `true` if `hwnd` is the Spotlight window itself or any of its child controls.
    pub fn contains_hwnd(&self, hwnd: HWND) -> bool {
        if hwnd.0.is_null() || self.hwnd.0.is_null() {
            return false;
        }
        if hwnd == self.hwnd {
            return true;
        }
        let child_match = with_inner(self.hwnd, |s| {
            hwnd == s.input_box.hwnd || hwnd == s.result_box.hwnd
        })
        .unwrap_or(false);
        if child_match {
            return true;
        }
        unsafe { IsChild(self.hwnd, hwnd).as_bool() }
    }
}

impl Drop for SpotlightBar {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_ANIM);
                let _ = KillTimer(self.hwnd, TIMER_COPY_FEEDBACK);
                if IsWindow(self.hwnd).as_bool() {
                    let _guard = suppress_deactivate_guard();
                    let _ = DestroyWindow(self.hwnd);
                }
            }
            SPOTLIGHT_INSTANCES.with(|m| {
                if let Ok(mut map) = m.try_borrow_mut() {
                    if let Some(mut inner) = map.remove(&(self.hwnd.0 as isize)) {
                        inner.preview.close();
                        inner.surface.discard();
                    }
                }
            });
            self.hwnd = HWND::default();
        }
    }
}

impl SpotlightInner {
    fn px(&self, logical: i32) -> i32 {
        scale_px(logical, self.dpi)
    }

    fn refresh_has_input(&mut self) {
        let len = unsafe { richedit_text_len(self.input_box.hwnd) };
        self.has_input = if len <= 0 {
            false
        } else {
            !self.input_box.get_text().trim().is_empty()
        };
    }

    fn raw_preview_text(&self) -> String {
        if !self.raw_result.is_empty() {
            self.raw_result.clone()
        } else {
            self.result.text.clone()
        }
    }

    fn result_box_line_count(&self) -> i32 {
        unsafe { SendMessageW(self.result_box.hwnd, EM_GETLINECOUNT, WPARAM(0), LPARAM(0)).0 as i32 }
    }

    fn refresh_rich_preview_flag(&mut self) {
        let raw = if !self.raw_result.is_empty() {
            self.raw_result.as_str()
        } else {
            self.result.text.as_str()
        };
        if self.result.text.is_empty() || raw.trim().is_empty() {
            self.md_state.reset();
            self.doc_features = DocFeatures::NONE;
            self.has_rich_preview = false;
            return;
        }
        let feats = self.md_state.update_features(raw);
        self.doc_features = feats;
        self.has_rich_preview = feats.has_rich_preview();
    }

    fn preview_can_activate(&self) -> bool {
        self.expanded
            && !self.is_error
            && !self.raw_preview_text().trim().is_empty()
            && self.preview.can_activate()
    }

    fn preview_should_display(&self) -> bool {
        self.visible
            && self.expanded
            && !self.is_error
            && self.preview.is_ready_to_display()
            && unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    fn sync_preview_theme(&mut self) {
        self.preview
            .sync_theme(self.palette, &self.display, self.palette.card);
    }

    fn ensure_preview_host(&mut self) {
        let default_bounds = RECT {
            left: 0,
            top: 0,
            right: self.px(560),
            bottom: self.px(180),
        };
        let hwnd = self.hwnd;
        let _ = self.preview.ensure_host(
            hwnd,
            default_bounds,
            self.palette.card,
            self.palette,
            &self.display,
            move |ev| handle_spotlight_preview_host_event(hwnd, ev),
        );
    }

    fn maybe_auto_activate_preview(&mut self, streaming: bool) {
        if self.is_error
            || !self.auto_preview_formula
            || self.preview.user_override() == Some(false)
        {
            return;
        }
        let raw = self.raw_preview_text();
        if raw.trim().is_empty()
            || !self.doc_features.has_complex_formula_or_table()
            || !self.preview_can_activate()
        {
            return;
        }
        let was_active = self.preview.is_active();
        self.preview.set_active(true);
        self.ensure_preview_host();
        if !was_active && self.preview.is_host_ready() {
            self.preview.resume();
        }
        let _ = self
            .preview
            .push_content(&raw, streaming, !streaming || !was_active);
    }

    fn toggle_inline_preview(&mut self) -> bool {
        if self.preview.is_active() {
            self.preview.set_user_override(Some(false));
            self.preview.deactivate(false, true);
            let raw = self.raw_preview_text();
            let ink = self.palette.ink;
            self.result_box.set_text_color(ink);
            self.result_box.set_plain(&raw);
            self.result_box.scroll_to_top();
            self.result_box.set_visible(self.expanded);
            return true;
        }
        if !self.preview_can_activate() {
            self.status_pill = "无 WebView2".into();
            self.status_is_error = false;
            return false;
        }
        self.preview.set_active(true);
        self.preview.set_user_override(Some(true));
        self.ensure_preview_host();
        self.sync_preview_theme();
        let raw = self.raw_preview_text();
        let _ = self.preview.push_content(&raw, self.loading, true);
        if self.preview.is_host_ready() {
            self.preview.resume();
        }
        true
    }

    fn sync_editor_themes(&mut self) {
        let input_font_pt = (self.display.font_size + 1).clamp(11, 20);
        let result_font_pt = self.display.font_size.clamp(10, 22);
        let result_fg = if self.is_error {
            self.palette.error
        } else if self.loading && self.result.text.is_empty() {
            self.palette.muted
        } else {
            self.palette.ink
        };
        self.input_box.update_appearance(
            self.palette.card,
            self.palette.ink,
            &self.display.font_family,
            input_font_pt,
            2,
        );
        self.result_box.set_semantic_colors(
            self.palette.accent_text,
            self.palette.muted,
            self.palette.code_accent(),
        );
        self.result_box.update_appearance(
            self.palette.card,
            result_fg,
            &self.display.font_family,
            result_font_pt,
            self.display.spacing.clamp(2, 16),
        );
        let input_hwnd = self.input_box.hwnd;
        let muted = self.palette.muted;
        let dpi = self.dpi;
        SPOTLIGHT_CHILD_SUBCLASSES.with(|m| {
            if let Ok(mut map) = m.try_borrow_mut() {
                if let Some(sub) = map.get_mut(&(input_hwnd.0 as isize)) {
                    sub.placeholder_rgb = muted;
                    sub.ensure_placeholder_font(dpi, input_font_pt);
                }
            }
        });
    }

    fn compute_current_layout(&mut self) -> SpotlightLayoutMetrics {
        let base_w = {
            let prelim = compute_spotlight_layout(self.monitor.work, self.dpi, None, None, false);
            (prelim.window_rect.right - prelim.window_rect.left).max(1)
        };
        let input_w = self.compute_input_box_width(base_w);
        let input_content_px = match self.cached_input_measure {
            Some((w, cached)) if w == input_w => cached,
            _ => {
                let measured = self.input_box.measure_content_height(input_w);
                self.cached_input_measure = Some((input_w, measured));
                measured
            }
        };
        let res_w = (base_w - self.px(44)).max(120);
        let result_content_px = if self.expanded {
            if self.preview_should_display() {
                self.preview
                    .css_height()
                    .map(|css_h| (css_h * (self.dpi as f32 / 96.0)).ceil() as i32 + self.px(8))
                    .or_else(|| self.result_box.measure_content_height(res_w))
            } else {
                self.result_box.measure_content_height(res_w)
            }
        } else {
            None
        };
        let mut layout = compute_spotlight_layout(
            self.monitor.work,
            self.dpi,
            input_content_px,
            result_content_px,
            self.expanded,
        );
        if let Some(origin) = self.manual_origin {
            let w = (layout.window_rect.right - layout.window_rect.left).max(1);
            let h = (layout.window_rect.bottom - layout.window_rect.top).max(1);
            let work = self.monitor.work;
            let x = origin
                .x
                .clamp(work.left, (work.right - w).max(work.left));
            let y = origin
                .y
                .clamp(work.top, (work.bottom - h).max(work.top));
            layout.window_rect = RECT {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            };
        }
        layout
    }

    fn compute_input_box_width(&self, card_w: i32) -> i32 {
        let left = self.px(54);
        let right_controls = self.px(164);
        (card_w - left - right_controls).max(120)
    }

    fn layout_children(&mut self, w: i32, h: i32, silent_redraw: bool) {
        let sc = (self.dpi as f32 / 96.0).max(0.5);
        let compact_h = self.px(SPOTLIGHT_COMPACT_HEIGHT_DIP);
        let input_bar_h = self.last_layout.input_bar_h.clamp(compact_h.min(h), h);

        let right_controls = self.right_input_controls_width(sc).round() as i32;
        let in_left = self.px(54);
        let in_right = (w - right_controls - self.px(10)).max(in_left + self.px(80));
        let in_w = (in_right - in_left).max(60);

        let (in_top, in_bot) = if input_bar_h <= compact_h + 2 {
            let single_h = self.px(28).min((input_bar_h - self.px(12)).max(18));
            let top = ((input_bar_h - single_h) / 2).max(self.px(8));
            (top, (top + single_h).min(input_bar_h - self.px(6)))
        } else {
            let pad = self.px(14);
            (pad, (input_bar_h - pad).max(pad + self.px(24)))
        };

        let _ = self.input_box.reposition_noactivate_opts(
            RECT {
                left: in_left,
                top: in_top,
                right: in_left + in_w,
                bottom: in_bot,
            },
            silent_redraw,
        );
        self.input_box.set_visible(true);

        if self.expanded && h > input_bar_h + self.px(24) {
            let foot_h = self.last_layout.footer_h.min((h - input_bar_h).max(0));
            let res_top = input_bar_h + self.px(12);
            let res_bot = (h - foot_h - self.px(10)).max(res_top + self.px(20));
            let res_left = self.px(18);
            let res_right = (w - self.px(22)).max(res_left + self.px(80));
            let res_rect = RECT {
                left: res_left,
                top: res_top,
                right: res_right,
                bottom: res_bot,
            };
            let _ = self
                .result_box
                .reposition_noactivate_opts(res_rect, silent_redraw);
            let show_preview = self.preview_should_display();
            self.preview.set_bounds_and_visible(res_rect, show_preview);
            self.result_box.set_visible(!show_preview);
        } else {
            self.result_box.set_visible(false);
            self.preview.set_visible(false);
        }
    }

    fn right_input_controls_width(&self, sc: f32) -> f32 {
        let lang_pill = short_lang_pill(&self.target_code);
        let lang_w = ((lang_pill.chars().count() as f32) * 11.5 + 28.0).clamp(58.0, 86.0) * sc;
        let submit_w = 66.0 * sc;
        14.0 * sc + submit_w + 8.0 * sc + lang_w + 8.0 * sc
    }

    fn paint(&mut self, hdc: HDC) {
        self.paint_clipped(hdc, None);
    }

    fn paint_clipped(&mut self, hdc: HDC, dirty_rc: Option<RECT>) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = (rc.right - rc.left) as f32;
        let h = (rc.bottom - rc.top) as f32;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let sc = (self.dpi as f32 / 96.0).max(0.5);
        let dpi = self.dpi;
        let pal = self.palette;
        let hover = self.hover;
        let pressed = self.pressed;
        let expanded = self.expanded;
        let loading = self.loading;
        let is_error = self.is_error;
        let is_single_word = self.is_single_word;
        let copied = self.copied_feedback;
        let speaking = self.speaking;
        let speaking_source = self.speaking_source;
        let has_result = !self.result.text.is_empty();
        let has_rich_preview = self.has_rich_preview;
        let has_input = self.has_input;
        let target_label = format!("{} ▾", short_lang_pill(&self.target_code));
        let status_pill = self.status_pill.clone();
        let status_is_error = self.status_is_error;
        let elapsed_s = self.anim_start.elapsed().as_secs_f32();
        let compact_h = (SPOTLIGHT_COMPACT_HEIGHT_DIP as f32) * sc;
        let input_bar_h = (self.last_layout.input_bar_h as f32).clamp(compact_h.min(h), h);
        let foot_h = if expanded {
            (self.last_layout.footer_h as f32).min((h - input_bar_h).max(0.0))
        } else {
            0.0
        };
        let preview_active = self.preview.is_active();
        let preview_showing = self.preview_should_display();
        let res_scroll = if expanded && !preview_showing {
            self.result_box.scroll_state()
        } else {
            None
        };

        let mut new_hits = std::mem::take(&mut self.hits);
        new_hits.clear();
        let mut next_scroll_track: Option<D2D_RECT_F> = None;

        self.surface.paint_hdc_clipped(hdc, dirty_rc, |c: &mut Canvas<'_>| {
            c.clear(pal.card);
            let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
            let hairline_alpha = if pal.dark { 0.08 } else { 0.07 };

            // Top-left Bluefeather Spotlight brand glyph (centered in top 64 DIP row)
            let row_center_y = (compact_h * 0.5).min(input_bar_h * 0.5);
            let logo_sz = 26.0 * sc;
            let logo_r = D2D_RECT_F {
                left: 16.0 * sc,
                top: row_center_y - logo_sz * 0.5,
                right: 16.0 * sc + logo_sz,
                bottom: row_center_y + logo_sz * 0.5,
            };
            c.draw_brand_logo(logo_r);

            // Right-side controls inside the input bar: [Target Lang ▾] [Enter ↵ / 取消]
            let btn_h = 30.0 * sc;
            let btn_y = row_center_y - btn_h * 0.5;
            let mut rx = w - 14.0 * sc;

            let submit_w = 66.0 * sc;
            let submit_r = D2D_RECT_F {
                left: rx - submit_w,
                top: btn_y,
                right: rx,
                bottom: btn_y + btn_h,
            };
            if loading {
                c.draw_pill_button(
                    submit_r,
                    "取消",
                    None,
                    BtnStyle::Secondary,
                    hover == Some(SpotlightHit::SubmitOrCancel),
                    pressed == Some(SpotlightHit::SubmitOrCancel),
                    false,
                    dpi,
                    &pal,
                );
            } else {
                c.draw_pill_button(
                    submit_r,
                    "Enter ↵",
                    None,
                    if has_input {
                        BtnStyle::Primary
                    } else {
                        BtnStyle::Secondary
                    },
                    hover == Some(SpotlightHit::SubmitOrCancel),
                    pressed == Some(SpotlightHit::SubmitOrCancel),
                    !has_input,
                    dpi,
                    &pal,
                );
            }
            new_hits.push(HitBox {
                id: SpotlightHit::SubmitOrCancel,
                rect: submit_r,
                enabled: loading || has_input,
            });
            rx = submit_r.left - 8.0 * sc;

            let lang_pill = short_lang_pill(&self.target_code);
            let lang_w =
                ((lang_pill.chars().count() as f32) * 11.5 + 28.0).clamp(58.0, 86.0) * sc;
            let lang_r = D2D_RECT_F {
                left: rx - lang_w,
                top: btn_y,
                right: rx,
                bottom: btn_y + btn_h,
            };
            c.draw_pill_button(
                lang_r,
                &target_label,
                None,
                BtnStyle::Secondary,
                hover == Some(SpotlightHit::TargetLang),
                pressed == Some(SpotlightHit::TargetLang),
                false,
                dpi,
                &pal,
            );
            new_hits.push(HitBox {
                id: SpotlightHit::TargetLang,
                rect: lang_r,
                enabled: true,
            });

            // Draggable region covering left brand/margin area of input bar
            new_hits.push(HitBox {
                id: SpotlightHit::DragBar,
                rect: D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: 52.0 * sc,
                    bottom: input_bar_h,
                },
                enabled: true,
            });
            new_hits.push(HitBox {
                id: SpotlightHit::DragBar,
                rect: D2D_RECT_F {
                    left: 52.0 * sc,
                    top: 0.0,
                    right: lang_r.left,
                    bottom: 12.0 * sc,
                },
                enabled: true,
            });

            if expanded && h > input_bar_h + 10.0 * sc {
                // Hairline divider separating input bar and streaming result area
                c.draw_line(
                    0.0,
                    input_bar_h,
                    w,
                    input_bar_h,
                    hairline_rgb,
                    hairline_alpha,
                    1.0,
                );

                // Animated cobalt progress sweep along the hairline while loading/streaming
                if loading {
                    let sweep = (1.0 - (elapsed_s * std::f32::consts::TAU / 1.35).cos()) * 0.5;
                    let seg_w = w * 0.32;
                    let sx = (w - seg_w) * sweep;
                    c.fill_rect(
                        D2D_RECT_F {
                            left: sx,
                            top: input_bar_h - 1.0 * sc,
                            right: sx + seg_w,
                            bottom: input_bar_h + 1.5 * sc,
                        },
                        pal.accent,
                        1.0,
                    );
                }

                // Fluent overlay scrollbar on right edge of streaming result box
                if let Some(ss) = res_scroll {
                    let tr = D2D_RECT_F {
                        left: w - 12.0 * sc,
                        top: input_bar_h + 10.0 * sc,
                        right: w - 4.0 * sc,
                        bottom: (h - foot_h - 10.0 * sc).max(input_bar_h + 26.0 * sc),
                    };
                    next_scroll_track = Some(tr);
                    let sb_hover = hover == Some(SpotlightHit::ResultScroll);
                    let sb_press = pressed == Some(SpotlightHit::ResultScroll);
                    c.draw_fluent_scrollbar(tr, ss.ratio_top, ss.ratio_size, sb_hover, sb_press, sc, &pal);
                    new_hits.push(HitBox {
                        id: SpotlightHit::ResultScroll,
                        rect: D2D_RECT_F {
                            left: tr.left - 4.0 * sc,
                            top: tr.top,
                            right: w,
                            bottom: tr.bottom,
                        },
                        enabled: true,
                    });
                }

                // Bottom compact action bar
                if foot_h >= 24.0 * sc {
                    let foot_top = h - foot_h;
                    c.fill_rect(
                        D2D_RECT_F {
                            left: 0.0,
                            top: foot_top,
                            right: w,
                            bottom: h,
                        },
                        pal.header,
                        1.0,
                    );
                    c.draw_line(
                        0.0,
                        foot_top,
                        w,
                        foot_top,
                        hairline_rgb,
                        hairline_alpha,
                        1.0,
                    );

                    // Right-aligned latency/status pill
                    let mut right_limit = w - 14.0 * sc;
                    if !status_pill.is_empty() {
                        let pill_w = ((status_pill.chars().count() as f32) * 8.2 + 20.0)
                            .clamp(54.0, 136.0)
                            * sc;
                        let pill_h = 22.0 * sc;
                        let pill_r = D2D_RECT_F {
                            left: right_limit - pill_w,
                            top: foot_top + (foot_h - pill_h) * 0.5,
                            right: right_limit,
                            bottom: foot_top + (foot_h + pill_h) * 0.5,
                        };
                        let (bg, fg) = if status_is_error {
                            (pal.subtle, pal.error)
                        } else if loading {
                            (pal.accent_soft, pal.accent_text)
                        } else {
                            (pal.subtle, pal.muted)
                        };
                        c.draw_tag_pill(
                            pill_r,
                            &status_pill,
                            bg,
                            Some(pal.border),
                            fg,
                            10.5 * sc,
                            false,
                            6.0 * sc,
                        );
                        right_limit = pill_r.left - 10.0 * sc;
                    }

                    // Left-to-right action chips
                    let chip_h = 26.0 * sc;
                    let chip_y = foot_top + (foot_h - chip_h) * 0.5;
                    let mut cx = 14.0 * sc;
                    let gap = 6.0 * sc;

                    let mut add_chip =
                        |id: SpotlightHit,
                         label: &str,
                         icon: Option<IconKind>,
                         style: BtnStyle,
                         enabled: bool| {
                            let cw = ((label.chars().count() as f32) * 11.2
                                + if icon.is_some() { 32.0 } else { 20.0 })
                            .clamp(54.0, 128.0)
                                * sc;
                            if cx + cw > right_limit {
                                return;
                            }
                            let cr = D2D_RECT_F {
                                left: cx,
                                top: chip_y,
                                right: cx + cw,
                                bottom: chip_y + chip_h,
                            };
                            c.draw_pill_button(
                                cr,
                                label,
                                icon,
                                style,
                                hover == Some(id),
                                pressed == Some(id),
                                !enabled,
                                dpi,
                                &pal,
                            );
                            new_hits.push(HitBox {
                                id,
                                rect: cr,
                                enabled,
                            });
                            cx = cr.right + gap;
                        };

                    if has_result {
                        add_chip(
                            SpotlightHit::Copy,
                            if copied { "已复制" } else { "复制" },
                            Some(IconKind::Copy),
                            if copied {
                                BtnStyle::SoftAccent
                            } else {
                                BtnStyle::Secondary
                            },
                            true,
                        );
                        if has_rich_preview || preview_active {
                            add_chip(
                                SpotlightHit::Preview,
                                if preview_active { "源码" } else { "预览" },
                                Some(IconKind::Eye),
                                if preview_active {
                                    BtnStyle::SoftAccent
                                } else {
                                    BtnStyle::Borderless
                                },
                                true,
                            );
                        }
                        add_chip(
                            SpotlightHit::Pin,
                            "钉住到桌面",
                            Some(IconKind::Pin),
                            BtnStyle::Borderless,
                            true,
                        );
                        add_chip(
                            SpotlightHit::OpenMain,
                            "在主窗口打开",
                            Some(IconKind::Columns),
                            BtnStyle::Borderless,
                            true,
                        );
                        if is_single_word {
                            add_chip(
                                SpotlightHit::WordCard,
                                "词卡",
                                Some(IconKind::Book),
                                BtnStyle::SoftAccent,
                                true,
                            );
                        }
                        add_chip(
                            SpotlightHit::Speak,
                            if speaking { "停止" } else { "朗读" },
                            Some(IconKind::Speaker),
                            if speaking {
                                BtnStyle::SoftAccent
                            } else {
                                BtnStyle::Borderless
                            },
                            true,
                        );
                        if has_input {
                            add_chip(
                                SpotlightHit::SpeakSource,
                                if speaking_source { "停止" } else { "读原文" },
                                Some(IconKind::Speaker),
                                if speaking_source {
                                    BtnStyle::SoftAccent
                                } else {
                                    BtnStyle::Borderless
                                },
                                true,
                            );
                        }
                    } else if loading {
                        add_chip(
                            SpotlightHit::CancelFooter,
                            "停止生成",
                            Some(IconKind::Close),
                            BtnStyle::Secondary,
                            true,
                        );
                    } else if is_error {
                        add_chip(
                            SpotlightHit::SubmitOrCancel,
                            "重试",
                            Some(IconKind::Reload),
                            BtnStyle::Secondary,
                            has_input,
                        );
                    }
                }
            }

            // Crisp Apple outer rim + subtle dark specular top edge
            let card_bounds = D2D_RECT_F {
                left: 0.5,
                top: 0.5,
                right: (w - 0.5).max(1.0),
                bottom: (h - 0.5).max(1.0),
            };
            c.stroke_round_rect(
                card_bounds,
                10.0 * sc,
                if pal.dark { 0xFFFFFF } else { 0x000000 },
                if pal.dark { 0.13 } else { 0.09 },
                1.0,
            );
            if pal.dark && w > 24.0 * sc {
                c.draw_line(
                    10.0 * sc,
                    0.8,
                    w - 10.0 * sc,
                    0.8,
                    0xFFFFFF,
                    0.10,
                    1.0,
                );
            }
        });

        self.result_scroll_track = next_scroll_track;
        self.hits = new_hits;
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<SpotlightHit> {
        for hb in &self.hits {
            if hb.id != SpotlightHit::DragBar && hb.contains(x, y) {
                return Some(hb.id);
            }
        }
        for hb in &self.hits {
            if hb.id == SpotlightHit::DragBar && hb.contains(x, y) {
                return Some(hb.id);
            }
        }
        None
    }
}

fn with_inner<R>(hwnd: HWND, f: impl FnOnce(&SpotlightInner) -> R) -> Option<R> {
    SPOTLIGHT_INSTANCES.with(|m| {
        m.try_borrow()
            .ok()
            .and_then(|map| map.get(&(hwnd.0 as isize)).map(f))
    })
}

fn with_inner_mut<R>(hwnd: HWND, f: impl FnOnce(&mut SpotlightInner) -> R) -> Option<R> {
    SPOTLIGHT_INSTANCES.with(|m| {
        m.try_borrow_mut()
            .ok()
            .and_then(|mut map| map.get_mut(&(hwnd.0 as isize)).map(f))
    })
}

fn invalidate_spotlight(hwnd: HWND) {
    unsafe {
        if !hwnd.0.is_null() && IsWindow(hwnd).as_bool() {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

fn sync_redraw_spotlight(hwnd: HWND) {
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

fn layout_children_for(hwnd: HWND, w: i32, h: i32, silent_redraw: bool) {
    with_inner_mut(hwnd, |s| {
        s.surface.resize(w.max(1) as u32, h.max(1) as u32);
        s.layout_children(w, h, silent_redraw);
    });
}

fn invalidate_spotlight_rect(hwnd: HWND, rc: RECT) {
    unsafe {
        if !hwnd.0.is_null() && IsWindow(hwnd).as_bool() && rc.right > rc.left && rc.bottom > rc.top
        {
            let _ = InvalidateRect(hwnd, Some(&rc), false);
        }
    }
}

/// Lightweight streaming layout updater: skips redundant `decorate_window` / DWM border
/// updates and synchronous `RDW_UPDATENOW` flushes, only moving/resizing the window when
/// computed bounds actually grow.
fn apply_streaming_layout_and_bounds(hwnd: HWND) {
    let snapshot = with_inner_mut(hwnd, |s| {
        let prev = s.last_layout;
        let layout = s.compute_current_layout();
        let changed = layout.window_rect != prev.window_rect
            || layout.input_bar_h != prev.input_bar_h
            || layout.result_area_h != prev.result_area_h
            || layout.footer_h != prev.footer_h;
        s.last_layout = layout;
        (layout, changed)
    });
    let Some((layout, changed)) = snapshot else {
        return;
    };
    if !changed {
        return;
    }
    let w = (layout.window_rect.right - layout.window_rect.left).max(1);
    let h = (layout.window_rect.bottom - layout.window_rect.top).max(1);
    {
        let _placing = PlacingGuard::enter(hwnd);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                layout.window_rect.left,
                layout.window_rect.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }
    layout_children_for(hwnd, w, h, true);
    invalidate_spotlight(hwnd);
}

fn apply_layout_and_bounds(hwnd: HWND, show_and_activate: bool) {
    let snapshot = with_inner_mut(hwnd, |s| {
        let layout = s.compute_current_layout();
        s.last_layout = layout;
        (layout, s.palette.dark, s.palette.border, s.visible)
    });
    let Some((layout, dark, border, visible)) = snapshot else {
        return;
    };
    let w = (layout.window_rect.right - layout.window_rect.left).max(1);
    let h = (layout.window_rect.bottom - layout.window_rect.top).max(1);

    decorate_window(hwnd, dark, None, None, false, false);
    set_window_border_color(hwnd, Some(border));

    {
        let _placing = PlacingGuard::enter(hwnd);
        let flags = if show_and_activate {
            SWP_SHOWWINDOW
        } else {
            SWP_NOACTIVATE | SWP_NOZORDER
        };
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                layout.window_rect.left,
                layout.window_rect.top,
                w,
                h,
                flags,
            );
        }
    }

    layout_children_for(hwnd, w, h, true);
    if visible || show_and_activate {
        sync_redraw_spotlight(hwnd);
    }
}

/// Swap inline child view (KaTeX Preview <-> Markdown Source) in place without resizing
/// or shifting Spotlight's window bounds.
fn relayout_spotlight_in_place(hwnd: HWND) {
    let mut rc = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok()
        && rc.right > rc.left
        && rc.bottom > rc.top
    {
        layout_children_for(hwnd, rc.right - rc.left, rc.bottom - rc.top, true);
        sync_redraw_spotlight(hwnd);
    }
}

fn focus_spotlight_input(hwnd: HWND, input_hwnd: HWND) {
    unsafe {
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let attached = fg_tid != 0
            && fg_tid != cur_tid
            && AttachThreadInput(fg_tid, cur_tid, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if !input_hwnd.0.is_null() {
            let _ = SetFocus(input_hwnd);
        } else {
            let _ = SetFocus(hwnd);
        }
        if attached {
            let _ = AttachThreadInput(fg_tid, cur_tid, false);
        }
    }
}

fn hide_spotlight_internal(hwnd: HWND) {
    with_inner_mut(hwnd, |s| {
        s.visible = false;
        s.loading = false;
        s.anim_running = false;
        s.menu_open = false;
        s.drag_state = None;
        s.hover = None;
        s.pressed = None;
        s.preview.deactivate(true, true);
    });
    unsafe {
        if !hwnd.0.is_null() && IsWindow(hwnd).as_bool() {
            let _ = KillTimer(hwnd, TIMER_ANIM);
            let _ = KillTimer(hwnd, TIMER_COPY_FEEDBACK);
            let _guard = suppress_deactivate_guard();
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn handle_spotlight_preview_host_event(hwnd: HWND, ev: PreviewHostEvent) {
    match ev {
        PreviewHostEvent::Ready => {
            enum ReadyRelayout {
                None,
                FullBounds,
                InPlace,
            }
            let relayout = with_inner_mut(hwnd, |s| {
                let parent_vis = s.visible && unsafe { IsWindowVisible(s.hwnd).as_bool() };
                if !s.preview.handle_ready(parent_vis, false) {
                    ReadyRelayout::None
                } else {
                    let loading = s.loading;
                    s.sync_preview_theme();
                    let raw = s.raw_preview_text();
                    let _ = s.preview.push_content(&raw, loading, true);
                    if s.preview.user_override().is_some() {
                        ReadyRelayout::InPlace
                    } else {
                        ReadyRelayout::FullBounds
                    }
                }
            })
            .unwrap_or(ReadyRelayout::None);
            match relayout {
                ReadyRelayout::None => {}
                ReadyRelayout::FullBounds => apply_layout_and_bounds(hwnd, false),
                ReadyRelayout::InPlace => relayout_spotlight_in_place(hwnd),
            }
        }
        PreviewHostEvent::HeightChanged(css_h) => {
            let should_relayout = with_inner_mut(hwnd, |s| {
                s.preview.handle_height_changed(css_h)
                    && s.preview_should_display()
                    && s.preview.user_override().is_none()
            })
            .unwrap_or(false);
            if should_relayout {
                apply_layout_and_bounds(hwnd, false);
            }
        }
        PreviewHostEvent::EscapePressed => {
            handle_escape_dismiss(hwnd);
        }
        PreviewHostEvent::SubmitShortcut => {
            trigger_translate_from_input(hwnd);
        }
        PreviewHostEvent::OpenExternalUrl(url) => {
            emit_event_for(hwnd, SpotlightEvent::OpenExternalUrl(url));
        }
        PreviewHostEvent::CopyText(text) => {
            emit_event_for(hwnd, SpotlightEvent::PreviewCopyText(text));
        }
        PreviewHostEvent::InitFailed(msg) => {
            let need_relayout = with_inner_mut(hwnd, |s| {
                if s.preview.handle_init_failed(msg) {
                    s.result_box.set_visible(s.expanded);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if need_relayout {
                apply_layout_and_bounds(hwnd, false);
            }
        }
    }
}

fn emit_event_for(hwnd: HWND, event: SpotlightEvent) {
    let cb = with_inner(hwnd, |s| Rc::clone(&s.on_event));
    if let Some(cb) = cb {
        cb(event);
    }
}

fn trigger_translate_from_input(hwnd: HWND) {
    let payload = with_inner(hwnd, |s| {
        let text = s.input_box.get_text();
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some((trimmed, s.target_code.clone(), Rc::clone(&s.on_event)))
        }
    })
    .flatten();
    if let Some((text, target, cb)) = payload {
        cb(SpotlightEvent::Translate { text, target });
    }
}

fn trigger_copy_shortcut(hwnd: HWND) {
    let payload = with_inner_mut(hwnd, |s| {
        let raw_rt = if !s.raw_result.is_empty() {
            RichText::plain(&s.raw_result)
        } else {
            s.result.clone()
        };
        if raw_rt.text.is_empty() {
            None
        } else {
            s.copied_feedback = true;
            Some((raw_rt, Rc::clone(&s.on_event)))
        }
    })
    .flatten();
    if let Some((result, cb)) = payload {
        unsafe {
            let _ = SetTimer(hwnd, TIMER_COPY_FEEDBACK, COPY_FEEDBACK_MS, None);
        }
        invalidate_spotlight(hwnd);
        cb(SpotlightEvent::CopyResult(result));
    }
}

fn handle_escape_dismiss(hwnd: HWND) {
    let info = with_inner(hwnd, |s| {
        (s.visible, s.loading, Rc::clone(&s.on_event))
    });
    let Some((was_visible, was_loading, cb)) = info else {
        return;
    };
    if !was_visible {
        return;
    }
    hide_spotlight_internal(hwnd);
    if was_loading {
        cb(SpotlightEvent::Cancel);
    }
    cb(SpotlightEvent::Hidden);
}

fn install_child_subclass(
    child_hwnd: HWND,
    parent_hwnd: HWND,
    role: ChildRole,
    placeholder_rgb: u32,
    dpi: u32,
    font_pt: i32,
) {
    unsafe {
        let prev = SetWindowLongPtrW(
            child_hwnd,
            GWLP_WNDPROC,
            spotlight_child_subclass_proc as *const () as isize,
        );
        if prev != 0 {
            let mut sub = SpotlightChildSubclass {
                parent_hwnd,
                role,
                orig_proc: prev,
                composing: false,
                placeholder_rgb,
                placeholder_font: HFONT::default(),
                placeholder_dpi: 0,
                placeholder_pt: 0,
            };
            if matches!(role, ChildRole::Input) {
                sub.ensure_placeholder_font(dpi, font_pt);
            }
            SPOTLIGHT_CHILD_SUBCLASSES.with(|m| {
                m.borrow_mut().insert(child_hwnd.0 as isize, sub);
            });
        }
    }
}

unsafe fn richedit_text_len(hwnd: HWND) -> isize {
    let gtl = GETTEXTLENGTHEX {
        flags: GTL_NUMCHARS | GTL_DEFAULT,
        codepage: 1200,
    };
    SendMessageW(
        hwnd,
        EM_GETTEXTLENGTHEX,
        WPARAM(&gtl as *const GETTEXTLENGTHEX as usize),
        LPARAM(0),
    )
    .0
}

unsafe fn draw_input_placeholder(hwnd: HWND, rgb: u32, font: HFONT) {
    let hdc = GetDC(hwnd);
    if hdc.0.is_null() {
        return;
    }
    let mut rc = RECT::default();
    if GetClientRect(hwnd, &mut rc).is_ok() {
        let dpi = window_dpi(hwnd);
        rc.left += scale_px(4, dpi);
        let old_font = if !font.0.is_null() {
            Some(SelectObject(hdc, HGDIOBJ(font.0)))
        } else {
            None
        };
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(rgb_to_colorref(rgb)));
        let mut wide: Vec<u16> = PLACEHOLDER_TEXT.encode_utf16().collect();
        let _ = DrawTextW(
            hdc,
            &mut wide,
            &mut rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        if let Some(prev) = old_font {
            let _ = SelectObject(hdc, prev);
        }
    }
    let _ = ReleaseDC(hwnd, hdc);
}

unsafe extern "system" fn spotlight_child_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let meta = SPOTLIGHT_CHILD_SUBCLASSES.with(|m| {
        m.try_borrow()
            .ok()
            .and_then(|map| map.get(&(hwnd.0 as isize)).map(|s| (s.parent_hwnd, s.role, s.orig_proc)))
    });
    let Some((parent_hwnd, role, orig_proc)) = meta else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    let orig: WNDPROC = Some(std::mem::transmute::<
        isize,
        unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    >(orig_proc));

    match msg {
        WM_NCDESTROY => {
            SPOTLIGHT_CHILD_SUBCLASSES.with(|m| {
                if let Ok(mut map) = m.try_borrow_mut() {
                    map.remove(&(hwnd.0 as isize));
                }
            });
            return CallWindowProcW(orig, hwnd, msg, wparam, lparam);
        }
        WM_IME_STARTCOMPOSITION if matches!(role, ChildRole::Input) => {
            SPOTLIGHT_CHILD_SUBCLASSES.with(|m| {
                if let Ok(mut map) = m.try_borrow_mut() {
                    if let Some(sub) = map.get_mut(&(hwnd.0 as isize)) {
                        sub.composing = true;
                    }
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
        }
        WM_IME_ENDCOMPOSITION if matches!(role, ChildRole::Input) => {
            SPOTLIGHT_CHILD_SUBCLASSES.with(|m| {
                if let Ok(mut map) = m.try_borrow_mut() {
                    if let Some(sub) = map.get_mut(&(hwnd.0 as isize)) {
                        sub.composing = false;
                    }
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u32;
            let ctrl = ((GetKeyState(VK_CONTROL.0 as i32) as u16) & 0x8000) != 0;
            let shift = ((GetKeyState(VK_SHIFT.0 as i32) as u16) & 0x8000) != 0;
            let alt = ((GetKeyState(VK_MENU.0 as i32) as u16) & 0x8000) != 0;

            if vk == VK_ESCAPE.0 as u32 {
                handle_escape_dismiss(parent_hwnd);
                return LRESULT(0);
            }
            if ctrl && shift && !alt && vk == (b'C' as u32) {
                trigger_copy_shortcut(parent_hwnd);
                return LRESULT(0);
            }
            if matches!(role, ChildRole::Input)
                && vk == VK_RETURN.0 as u32
                && (!shift || ctrl)
            {
                trigger_translate_from_input(parent_hwnd);
                return LRESULT(0);
            }
        }
        WM_SETFOCUS | WM_KILLFOCUS if matches!(role, ChildRole::Input) => {
            let res = CallWindowProcW(orig, hwnd, msg, wparam, lparam);
            let _ = InvalidateRect(hwnd, None, false);
            return res;
        }
        WM_PAINT if matches!(role, ChildRole::Input) => {
            let res = CallWindowProcW(orig, hwnd, msg, wparam, lparam);
            if richedit_text_len(hwnd) <= 0 {
                let draw_info = SPOTLIGHT_CHILD_SUBCLASSES.with(|m| {
                    m.try_borrow_mut().ok().and_then(|mut map| {
                        map.get_mut(&(hwnd.0 as isize)).and_then(|sub| {
                            if sub.composing {
                                None
                            } else {
                                let dpi = window_dpi(hwnd);
                                let pt = sub.placeholder_pt.max(11);
                                let font = sub.ensure_placeholder_font(dpi, pt);
                                Some((sub.placeholder_rgb, font))
                            }
                        })
                    })
                });
                if let Some((rgb, font)) = draw_info {
                    draw_input_placeholder(hwnd, rgb, font);
                }
            }
            return res;
        }
        _ => {}
    }

    CallWindowProcW(orig, hwnd, msg, wparam, lparam)
}

unsafe extern "system" fn spotlight_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NOTIFY => {
            if handle_request_resize_notify(lparam) {
                return LRESULT(0);
            }
        }
        WM_COMMAND => {
            let ctrl_id = wparam.0 & 0xFFFF;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
            if ctrl_id == ID_INPUT_BOX && code == EN_CHANGE_CODE {
                let info = with_inner_mut(hwnd, |s| {
                    s.cached_input_measure = None;
                    s.stream_measure_key = None;
                    s.refresh_has_input();
                    (s.suppress_en_change, s.visible, s.last_layout.input_bar_h)
                });
                if let Some((suppressed, visible, prev_in_h)) = info {
                    if !suppressed && visible {
                        let new_in_h = with_inner_mut(hwnd, |s| s.compute_current_layout().input_bar_h)
                            .unwrap_or(prev_in_h);
                        if new_in_h != prev_in_h {
                            apply_layout_and_bounds(hwnd, false);
                        } else {
                            invalidate_spotlight(hwnd);
                        }
                    }
                }
                return LRESULT(0);
            }
        }
        WM_ACTIVATE => {
            let state = (wparam.0 & 0xFFFF) as u32;
            if state == WA_INACTIVE && !SUPPRESS_DEACTIVATE.with(|c| c.get()) {
                let activating = HWND(lparam.0 as _);
                let is_own_child = !activating.0.is_null()
                    && (activating == hwnd || IsChild(hwnd, activating).as_bool());
                if !is_own_child {
                    let should_hide = with_inner(hwnd, |s| {
                        s.visible && !s.menu_open && s.drag_state.is_none()
                    })
                    .unwrap_or(false);
                    if should_hide {
                        handle_escape_dismiss(hwnd);
                    }
                }
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u32;
            let ctrl = ((GetKeyState(VK_CONTROL.0 as i32) as u16) & 0x8000) != 0;
            let shift = ((GetKeyState(VK_SHIFT.0 as i32) as u16) & 0x8000) != 0;
            let alt = ((GetKeyState(VK_MENU.0 as i32) as u16) & 0x8000) != 0;
            if vk == VK_ESCAPE.0 as u32 {
                handle_escape_dismiss(hwnd);
                return LRESULT(0);
            }
            if ctrl && shift && !alt && vk == (b'C' as u32) {
                trigger_copy_shortcut(hwnd);
                return LRESULT(0);
            }
            if vk == VK_RETURN.0 as u32 && (!shift || ctrl) {
                trigger_translate_from_input(hwnd);
                return LRESULT(0);
            }
        }
        WM_TIMER => match wparam.0 {
            TIMER_ANIM => {
                let anim_bar = with_inner(hwnd, |s| {
                    if s.visible && s.anim_running && s.loading {
                        let w = (s.last_layout.window_rect.right - s.last_layout.window_rect.left)
                            .max(1);
                        let y = s.last_layout.input_bar_h;
                        let pad = s.px(4).max(3);
                        Some(RECT {
                            left: 0,
                            top: (y - pad).max(0),
                            right: w,
                            bottom: y + pad,
                        })
                    } else {
                        None
                    }
                })
                .flatten();
                if let Some(dirty_bar) = anim_bar {
                    invalidate_spotlight_rect(hwnd, dirty_bar);
                } else {
                    let _ = KillTimer(hwnd, TIMER_ANIM);
                }
                return LRESULT(0);
            }
            TIMER_COPY_FEEDBACK => {
                let _ = KillTimer(hwnd, TIMER_COPY_FEEDBACK);
                with_inner_mut(hwnd, |s| s.copied_feedback = false);
                invalidate_spotlight(hwnd);
                return LRESULT(0);
            }
            _ => {}
        },
        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 & 0xFFFF) as u32).max(72);
            if is_placing_window(hwnd) {
                with_inner_mut(hwnd, |s| {
                    s.dpi = new_dpi;
                    s.cached_input_measure = None;
                    s.stream_measure_key = None;
                    s.surface.discard();
                    s.sync_editor_themes();
                });
                return LRESULT(0);
            }
            let suggested = *(lparam.0 as *const RECT);
            let cx = (suggested.left + suggested.right) / 2;
            let cy = (suggested.top + suggested.bottom) / 2;
            let mon = monitor_at(cx, cy);
            with_inner_mut(hwnd, |s| {
                s.monitor = mon;
                s.dpi = new_dpi;
                s.cached_input_measure = None;
                s.stream_measure_key = None;
                s.surface.discard();
                s.sync_editor_themes();
            });
            apply_layout_and_bounds(hwnd, false);
            return LRESULT(0);
        }
        WM_MOVE | WM_WINDOWPOSCHANGED => {
            with_inner(hwnd, |s| {
                if s.preview_should_display() {
                    s.preview.notify_parent_moved();
                }
            });
        }
        WM_SIZE => {
            if is_placing_window(hwnd) {
                return LRESULT(0);
            }
            let w = (lparam.0 & 0xFFFF) as i32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as i32;
            layout_children_for(hwnd, w, h, false);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PRINTCLIENT => {
            let hdc = HDC(wparam.0 as _);
            if !hdc.0.is_null() {
                with_inner_mut(hwnd, |s| s.paint(hdc));
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let painted = with_inner_mut(hwnd, |s| {
                s.paint_clipped(hdc, Some(ps.rcPaint));
                true
            })
            .unwrap_or(false);
            let _ = EndPaint(hwnd, &ps);
            if !painted {
                let _ = InvalidateRect(hwnd, None, false);
            }
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let hit = with_inner(hwnd, |s| s.hover).flatten();
            let cursor_id = match hit {
                Some(SpotlightHit::DragBar) | None => IDC_ARROW,
                Some(_) => IDC_HAND,
            };
            if let Ok(cur) = LoadCursorW(None, cursor_id) {
                SetCursor(cur);
            }
            return LRESULT(1);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let changed = with_inner(hwnd, |s| {
                if s.expanded && !s.preview_should_display() {
                    s.result_box.scroll_by_wheel(delta)
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if changed {
                invalidate_spotlight(hwnd);
                return LRESULT(0);
            }
        }
        WM_CAPTURECHANGED => {
            let changed = with_inner_mut(hwnd, |s| {
                let had_drag = s.drag_state.take().is_some();
                let had_press = s.pressed.take().is_some();
                had_drag || had_press
            })
            .unwrap_or(false);
            if changed {
                invalidate_spotlight(hwnd);
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            track_mouse_leave(hwnd);

            let drag_info = with_inner(hwnd, |s| s.drag_state).flatten();
            if let Some((kind, start_pt, orig_rc)) = drag_info {
                match kind {
                    SpotlightHit::ResultScroll => {
                        let moved = with_inner(hwnd, |s| {
                            drag_richedit_scroll(s.result_scroll_track, y, &s.result_box)
                        })
                        .unwrap_or(false);
                        if moved {
                            invalidate_spotlight(hwnd);
                        }
                    }
                    SpotlightHit::DragBar => {
                        let mut cur = POINT::default();
                        let _ = GetCursorPos(&mut cur);
                        let nx = orig_rc.left + (cur.x - start_pt.x);
                        let ny = orig_rc.top + (cur.y - start_pt.y);
                        let w = (orig_rc.right - orig_rc.left).max(1);
                        let h = (orig_rc.bottom - orig_rc.top).max(1);
                        let mon = monitor_at(nx + w / 2, ny + h / 2);
                        with_inner_mut(hwnd, |s| {
                            s.monitor = mon;
                            s.dpi = mon.dpi;
                            s.manual_origin = Some(POINT { x: nx, y: ny });
                        });
                        apply_layout_and_bounds(hwnd, false);
                    }
                    _ => {}
                }
                return LRESULT(0);
            }

            let hover_dirty = with_inner_mut(hwnd, |s| {
                let next = s.hit_test(x, y);
                if next == s.hover {
                    return None;
                }
                let prev = s.hover;
                s.hover = next;
                let rect_for = |target: Option<SpotlightHit>| -> Option<RECT> {
                    let id = target?;
                    s.hits.iter().find(|h| h.id == id).map(|h| RECT {
                        left: (h.rect.left.floor() as i32) - 4,
                        top: (h.rect.top.floor() as i32) - 4,
                        right: (h.rect.right.ceil() as i32) + 4,
                        bottom: (h.rect.bottom.ceil() as i32) + 4,
                    })
                };
                let dirty = match (rect_for(prev), rect_for(next)) {
                    (Some(a), Some(b)) => Some(RECT {
                        left: a.left.min(b.left),
                        top: a.top.min(b.top),
                        right: a.right.max(b.right),
                        bottom: a.bottom.max(b.bottom),
                    }),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                };
                Some(dirty)
            })
            .flatten();
            if let Some(dirty_opt) = hover_dirty {
                if let Some(rc) = dirty_opt {
                    invalidate_spotlight_rect(hwnd, rc);
                } else {
                    invalidate_spotlight(hwnd);
                }
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            let leave_dirty = with_inner_mut(hwnd, |s| {
                let prev = s.hover.take()?;
                let rc = s.hits.iter().find(|h| h.id == prev).map(|h| RECT {
                    left: (h.rect.left.floor() as i32) - 4,
                    top: (h.rect.top.floor() as i32) - 4,
                    right: (h.rect.right.ceil() as i32) + 4,
                    bottom: (h.rect.bottom.ceil() as i32) + 4,
                });
                Some(rc)
            })
            .flatten();
            if let Some(dirty_opt) = leave_dirty {
                if let Some(rc) = dirty_opt {
                    invalidate_spotlight_rect(hwnd, rc);
                } else {
                    invalidate_spotlight(hwnd);
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut should_capture = false;
            with_inner_mut(hwnd, |s| {
                let hit = s.hit_test(x, y);
                s.pressed = hit;
                if matches!(hit, Some(SpotlightHit::DragBar | SpotlightHit::ResultScroll)) {
                    let kind = hit.unwrap();
                    if kind == SpotlightHit::ResultScroll {
                        let _ = drag_richedit_scroll(s.result_scroll_track, y, &s.result_box);
                    }
                    let mut pt = POINT::default();
                    let mut rc = RECT::default();
                    let _ = GetCursorPos(&mut pt);
                    let _ = GetWindowRect(hwnd, &mut rc);
                    s.drag_state = Some((kind, pt, rc));
                    should_capture = true;
                }
            });
            if should_capture {
                SetCapture(hwnd);
            }
            invalidate_spotlight(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;

            enum ClickOutcome {
                None,
                EndedDrag,
                OpenLangMenu(D2D_RECT_F, String, Vec<String>),
                Submit,
                Cancel,
                Copy,
                ToggleInlinePreview,
                Event(SpotlightEvent),
            }

            let outcome = with_inner_mut(hwnd, |s| {
                if s.drag_state.take().is_some() {
                    s.pressed = None;
                    return ClickOutcome::EndedDrag;
                }
                let prev = s.pressed.take();
                let hit = s.hit_test(x, y);
                if prev.is_none() || prev != hit {
                    return ClickOutcome::None;
                }
                match hit.unwrap() {
                    SpotlightHit::TargetLang => {
                        if let Some(hb) = s
                            .hits
                            .iter()
                            .find(|h| h.id == SpotlightHit::TargetLang)
                            .copied()
                        {
                            s.menu_open = true;
                            return ClickOutcome::OpenLangMenu(
                                hb.rect,
                                s.target_code.clone(),
                                s.recent_targets.clone(),
                            );
                        }
                        ClickOutcome::None
                    }
                    SpotlightHit::SubmitOrCancel => {
                        if s.loading {
                            ClickOutcome::Cancel
                        } else {
                            ClickOutcome::Submit
                        }
                    }
                    SpotlightHit::CancelFooter => ClickOutcome::Cancel,
                    SpotlightHit::Copy => ClickOutcome::Copy,
                    SpotlightHit::Preview
                        if !s.result.text.is_empty() || !s.raw_result.is_empty() =>
                    {
                        if s.toggle_inline_preview() {
                            ClickOutcome::ToggleInlinePreview
                        } else {
                            ClickOutcome::None
                        }
                    }
                    SpotlightHit::Pin if !s.result.text.is_empty() => {
                        let raw_rt = if !s.raw_result.is_empty() {
                            RichText::plain(&s.raw_result)
                        } else {
                            s.result.clone()
                        };
                        ClickOutcome::Event(SpotlightEvent::PinToDesktop {
                            source: s.input_box.get_text().trim().to_string(),
                            result: raw_rt,
                            target: s.target_code.clone(),
                        })
                    }
                    SpotlightHit::OpenMain if !s.result.text.is_empty() => {
                        let raw_rt = if !s.raw_result.is_empty() {
                            RichText::plain(&s.raw_result)
                        } else {
                            s.result.clone()
                        };
                        ClickOutcome::Event(SpotlightEvent::OpenInMain {
                            source: s.input_box.get_text().trim().to_string(),
                            result: raw_rt,
                            target: s.target_code.clone(),
                        })
                    }
                    SpotlightHit::WordCard if s.is_single_word => {
                        let word = s.input_box.get_text().trim().to_string();
                        if word.is_empty() {
                            ClickOutcome::None
                        } else {
                            ClickOutcome::Event(SpotlightEvent::OpenWordCard {
                                word,
                                target: s.target_code.clone(),
                            })
                        }
                    }
                    SpotlightHit::Speak if !s.result.text.is_empty() => {
                        ClickOutcome::Event(SpotlightEvent::ToggleSpeak {
                            text: s.result.text.clone(),
                        })
                    }
                    SpotlightHit::SpeakSource => {
                        let src = s.input_box.get_text().trim().to_string();
                        if src.is_empty() {
                            ClickOutcome::None
                        } else {
                            ClickOutcome::Event(SpotlightEvent::ToggleSpeakSource { text: src })
                        }
                    }
                    _ => ClickOutcome::None,
                }
            })
            .unwrap_or(ClickOutcome::None);

            match outcome {
                ClickOutcome::EndedDrag => {
                    let _ = ReleaseCapture();
                    invalidate_spotlight(hwnd);
                }
                ClickOutcome::OpenLangMenu(anchor, cur_code, recent) => {
                    let picked = show_target_lang_menu(hwnd, anchor, &cur_code, &recent);
                    let input_hwnd = with_inner_mut(hwnd, |s| {
                        s.menu_open = false;
                        if let Some(ref code) = picked {
                            s.target_code = code.clone();
                        }
                        s.input_box.hwnd
                    })
                    .unwrap_or_default();
                    invalidate_spotlight(hwnd);
                    if !input_hwnd.0.is_null() {
                        let _ = SetFocus(input_hwnd);
                    }
                    if let Some(code) = picked {
                        emit_event_for(hwnd, SpotlightEvent::TargetChanged(code));
                        trigger_translate_from_input(hwnd);
                    }
                }
                ClickOutcome::Submit => {
                    invalidate_spotlight(hwnd);
                    trigger_translate_from_input(hwnd);
                }
                ClickOutcome::Cancel => {
                    with_inner_mut(hwnd, |s| {
                        s.loading = false;
                        s.anim_running = false;
                        s.status_pill = "已取消".into();
                        s.status_is_error = false;
                    });
                    let _ = KillTimer(hwnd, TIMER_ANIM);
                    invalidate_spotlight(hwnd);
                    emit_event_for(hwnd, SpotlightEvent::Cancel);
                }
                ClickOutcome::Copy => {
                    trigger_copy_shortcut(hwnd);
                }
                ClickOutcome::ToggleInlinePreview => {
                    relayout_spotlight_in_place(hwnd);
                }
                ClickOutcome::Event(ev) => {
                    invalidate_spotlight(hwnd);
                    emit_event_for(hwnd, ev);
                }
                ClickOutcome::None => {
                    invalidate_spotlight(hwnd);
                }
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            let _ = KillTimer(hwnd, TIMER_ANIM);
            let _ = KillTimer(hwnd, TIMER_COPY_FEEDBACK);
            SPOTLIGHT_INSTANCES.with(|m| {
                if let Ok(mut map) = m.try_borrow_mut() {
                    if let Some(mut inner) = map.remove(&(hwnd.0 as isize)) {
                        inner.preview.close();
                        inner.surface.discard();
                    }
                }
            });
            return LRESULT(0);
        }
        _ => {}
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spotlight_layout_scales_and_clamps_across_dpis() {
        let work_1080p = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let compact = compute_spotlight_layout(work_1080p, 96, None, None, false);
        assert_eq!(compact.window_rect.right - compact.window_rect.left, 620);
        assert_eq!(compact.window_rect.bottom - compact.window_rect.top, 64);
        assert_eq!(compact.input_bar_h, 64);
        assert_eq!(compact.result_area_h, 0);
        assert_eq!(compact.footer_h, 0);
        // Horizontally centered
        assert_eq!(compact.window_rect.left, (1920 - 620) / 2);

        // Expanded result clamps cleanly at SPOTLIGHT_MAX_TOTAL_HEIGHT_DIP (440 DIP)
        let expanded = compute_spotlight_layout(work_1080p, 96, Some(24), Some(900), true);
        assert_eq!(expanded.window_rect.bottom - expanded.window_rect.top, 440);
        assert_eq!(expanded.footer_h, 44);
        assert!(expanded.result_area_h > 0);
        assert!(expanded.window_rect.bottom <= work_1080p.bottom);

        // 192 DPI (2.0x) on secondary monitor with negative coordinates
        let secondary_4k = RECT {
            left: -3840,
            top: 0,
            right: 0,
            bottom: 2100,
        };
        let hi_compact = compute_spotlight_layout(secondary_4k, 192, None, None, false);
        assert_eq!(hi_compact.window_rect.right - hi_compact.window_rect.left, 1240);
        assert_eq!(hi_compact.window_rect.bottom - hi_compact.window_rect.top, 128);
        assert!(hi_compact.window_rect.left >= secondary_4k.left);
        assert!(hi_compact.window_rect.right <= secondary_4k.right);
    }

    #[test]
    fn format_latency_pill_formats_ms_and_seconds() {
        assert_eq!(format_latency_pill(0), "0 ms");
        assert_eq!(format_latency_pill(120), "120 ms");
        assert_eq!(format_latency_pill(999), "999 ms");
        assert_eq!(format_latency_pill(1000), "1.0 s");
        assert_eq!(format_latency_pill(1450), "1.5 s");
    }

    #[test]
    fn spotlight_cached_has_input_tracks_prefill_and_en_change() {
        let mut bar = SpotlightBar::create(
            Palette::for_dark(true),
            DisplaySettings::default(),
            |_| {},
        )
        .expect("create spotlight");
        let hwnd = bar.hwnd();

        assert_eq!(with_inner(hwnd, |s| s.has_input), Some(false));

        bar.show_and_focus(Some("   "), "zh", &[], Palette::for_dark(true));
        assert_eq!(with_inner(hwnd, |s| s.has_input), Some(false));

        bar.show_and_focus(Some("hello"), "zh", &[], Palette::for_dark(true));
        assert_eq!(with_inner(hwnd, |s| s.has_input), Some(true));

        // Simulate programmatic/user clear followed by EN_CHANGE notification
        with_inner_mut(hwnd, |s| s.input_box.set_plain(""));
        let wp = WPARAM(((EN_CHANGE_CODE as usize) << 16) | ID_INPUT_BOX);
        unsafe {
            let _ = SendMessageW(hwnd, WM_COMMAND, wp, LPARAM(bar.input_hwnd().0 as isize));
        }
        assert_eq!(with_inner(hwnd, |s| s.has_input), Some(false));

        // Non-whitespace text + EN_CHANGE updates cached flag back to true
        with_inner_mut(hwnd, |s| s.input_box.set_plain("翻译测试"));
        unsafe {
            let _ = SendMessageW(hwnd, WM_COMMAND, wp, LPARAM(bar.input_hwnd().0 as isize));
        }
        assert_eq!(with_inner(hwnd, |s| s.has_input), Some(true));

        bar.hide();
    }
}
