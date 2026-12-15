//! Standalone pinnable「Markdown / 公式预览」floating window.
//!
//! Reusable single `WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN` Apple-style Direct2D tool card
//! hosting a lazy [`WebViewPreviewHost`] (backed by the app's shared [`WebViewEnvHub`])
//! alongside an instant native [`RichEditBox`] fallback / raw-source viewer:
//! - Default `680 × 520` DIP, resizable (`min 420 × 300` DIP), Per-Monitor DPI aware
//! - Custom Direct2D header toolbar: dynamic title, Pin (`HWND_TOPMOST`), Source/Preview
//!   mode toggle, Copy Raw Source (with 1.4 s confirmation pill), and Close (`Esc`)
//! - Zero blank flash during WebView2 cold init (RichEdit shows Layer 1 preview until
//!   `PreviewHostEvent::Ready` arrives, then swaps instantaneously)
//! - Graceful non-intrusive notice banner + official Evergreen bootstrapper download link
//!   when WebView2 Runtime is unavailable
//! - Calls `WebViewPreviewHost::suspend()` on hide / close to reclaim renderer memory.

use crate::core::config::DisplaySettings;
use crate::core::rich_text::RichText;
use crate::platform::theme::{
    decorate_window, monitor_at, scale_px, set_window_border_color, window_dpi,
};
use crate::ui::d2d::{BtnStyle, Canvas, D2dSurface, HitBox, IconKind};
use crate::ui::palette::{blend_rgb, Palette};
use crate::ui::richedit::RichEditBox;
use crate::ui::webview_preview::{
    detect_webview2_version, AssetResolver, PreviewHostEvent, WebViewEnvHub, WebViewPreviewHost,
    WEBVIEW2_DOWNLOAD_URL,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::OnceLock;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetAncestor, GetClientRect, GetCursorPos,
    GetSystemMetrics, IsIconic, IsWindow, IsWindowVisible, KillTimer, LoadCursorW, LoadImageW,
    RegisterClassExW, SetCursor, SetForegroundWindow, SetTimer, SetWindowPos, SetWindowTextW,
    ShowWindow, GA_ROOT, HICON, HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IMAGE_ICON,
    LR_DEFAULTCOLOR, LR_DEFAULTSIZE, MINMAXINFO, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_RESTORE, SW_SHOW,
    WINDOW_EX_STYLE, WM_CAPTURECHANGED, WM_CLOSE, WM_DPICHANGED, WM_ERASEBKGND,
    WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_MOVE, WM_NCDESTROY, WM_PAINT, WM_SETCURSOR, WM_SIZE, WM_TIMER, WM_WINDOWPOSCHANGED,
    WNDCLASSEXW, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
};

const DEFAULT_TITLE: &str = "Markdown / 公式预览";
const DEFAULT_WIDTH_DIP: i32 = 680;
const DEFAULT_HEIGHT_DIP: i32 = 520;
const MIN_WIDTH_DIP: i32 = 420;
const MIN_HEIGHT_DIP: i32 = 300;
const HEADER_HEIGHT_DIP: i32 = 50;
const NOTICE_HEIGHT_DIP: i32 = 36;
const CONTENT_MARGIN_DIP: i32 = 14;
const CONTENT_TOP_GAP_DIP: i32 = 10;

const ID_RICHEDIT: usize = 501;

const HIT_PIN: u32 = 1;
const HIT_TOGGLE_MODE: u32 = 2;
const HIT_COPY_RAW: u32 = 3;
const HIT_CLOSE: u32 = 4;
const HIT_DOWNLOAD_WV2: u32 = 5;

const TIMER_COPY_FEEDBACK: usize = 811;
const COPY_FEEDBACK_MS: u32 = 1400;

static PREVIEW_CLASS: OnceLock<()> = OnceLock::new();

thread_local! {
    static PREVIEW_WINDOWS: RefCell<HashMap<isize, Rc<RefCell<PreviewInner>>>> =
        RefCell::new(HashMap::new());
}

type StrCallback = Rc<dyn Fn(&str)>;

struct PreviewInner {
    hwnd: HWND,
    dpi: u32,
    palette: Palette,
    display: DisplaySettings,
    surface: D2dSurface,
    env_hub: WebViewEnvHub,
    asset_resolver: AssetResolver,
    on_copy_raw: StrCallback,
    on_open_url: StrCallback,

    title: String,
    raw_markdown: String,
    last_render_json: String,
    last_theme_json: String,
    fallback_rich: RichText,
    streaming: bool,

    pinned: bool,
    show_source: bool,
    window_shown: bool,
    positioned: bool,
    copied_feedback: bool,

    runtime_detected: bool,
    webview_ready: bool,
    webview_failed: Option<String>,
    webview: Option<WebViewPreviewHost>,
    fallback_box: RichEditBox,

    hits: Vec<HitBox<u32>>,
    hover: Option<u32>,
    pressed: Option<u32>,
    scroll_track: Option<D2D_RECT_F>,
    content_card: D2D_RECT_F,
    dragging_scroll: bool,
}

/// Reusable standalone pinnable「Markdown / 公式预览」floating window.
pub struct PreviewDialog {
    hwnd: HWND,
    inner: Rc<RefCell<PreviewInner>>,
}

impl Drop for PreviewDialog {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// Pure layout metrics for the preview window content regions at physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewLayoutRects {
    pub card_rect: RECT,
    pub webview_rect: RECT,
    pub richedit_rect: RECT,
    pub notice_rect: Option<RECT>,
}

/// Compute exact physical-pixel rectangles for the optional notice banner, card container,
/// WebView2 host, and fallback RichEditBox inside a `(client_w, client_h)` window at `dpi`.
pub fn compute_preview_layout(
    client_w: i32,
    client_h: i32,
    dpi: u32,
    show_notice: bool,
) -> PreviewLayoutRects {
    let px = |v: i32| scale_px(v, dpi);
    let cw = client_w.max(1);
    let ch = client_h.max(1);
    let margin = px(CONTENT_MARGIN_DIP);
    let header_h = px(HEADER_HEIGHT_DIP);
    let top_gap = px(CONTENT_TOP_GAP_DIP);

    let (notice_rect, card_top) = if show_notice {
        let nh = px(NOTICE_HEIGHT_DIP);
        let nr = RECT {
            left: margin,
            top: header_h + top_gap,
            right: (cw - margin).max(margin + 1),
            bottom: header_h + top_gap + nh,
        };
        (Some(nr), nr.bottom + px(8))
    } else {
        (None, header_h + top_gap)
    };

    let card_rect = RECT {
        left: margin,
        top: card_top,
        right: (cw - margin).max(margin + 1),
        bottom: (ch - margin).max(card_top + 1),
    };

    let inset_wv = px(2).max(1);
    let webview_rect = RECT {
        left: card_rect.left + inset_wv,
        top: card_rect.top + inset_wv,
        right: (card_rect.right - inset_wv).max(card_rect.left + inset_wv + 1),
        bottom: (card_rect.bottom - inset_wv).max(card_rect.top + inset_wv + 1),
    };

    let pad_re_x = px(16);
    let pad_re_y = px(12);
    let scroll_gutter = px(14);
    let richedit_rect = RECT {
        left: card_rect.left + pad_re_x,
        top: card_rect.top + pad_re_y,
        right: (card_rect.right - pad_re_x - scroll_gutter).max(card_rect.left + pad_re_x + 1),
        bottom: (card_rect.bottom - pad_re_y).max(card_rect.top + pad_re_y + 1),
    };

    PreviewLayoutRects {
        card_rect,
        webview_rect,
        richedit_rect,
        notice_rect,
    }
}

fn hex_rgb(rgb: u32) -> String {
    format!("#{:06X}", rgb & 0x00FF_FFFF)
}

/// Build a fallback `theme` JSON payload matching `preview.js` from [`Palette`] + [`DisplaySettings`].
pub fn build_default_theme_json(palette: Palette, display: &DisplaySettings) -> String {
    let font_family = if display.font_family.trim().is_empty() {
        "Segoe UI Variable Text, Microsoft YaHei UI, sans-serif"
    } else {
        display.font_family.trim()
    };
    let font_size_px = ((display.font_size.clamp(8, 32) as f32) * (96.0 / 72.0)).round();
    let line_height = (1.55 + (display.spacing.clamp(0, 24) as f32) * 0.035).clamp(1.35, 2.4);
    let stripe = blend_rgb(
        palette.card_result,
        palette.subtle,
        if palette.dark { 0.55 } else { 0.65 },
    );

    serde_json::json!({
        "type": "theme",
        "dark": palette.dark,
        "vars": {
            "--bg": hex_rgb(palette.card_result),
            "--ink": hex_rgb(palette.ink),
            "--muted": hex_rgb(palette.muted),
            "--accent": hex_rgb(palette.accent),
            "--accent-soft": hex_rgb(palette.accent_soft),
            "--code-bg": hex_rgb(palette.subtle),
            "--border": hex_rgb(palette.border),
            "--table-stripe": hex_rgb(stripe),
            "--quote-bar": hex_rgb(palette.accent),
            "--font-family": font_family,
            "--font-size": format!("{font_size_px:.0}px"),
            "--line-height": format!("{line_height:.2}"),
        }
    })
    .to_string()
}

fn ensure_preview_window_class(hinstance: HINSTANCE) {
    PREVIEW_CLASS.get_or_init(|| unsafe {
        let hinst = if hinstance.0.is_null() {
            GetModuleHandleW(None).unwrap_or_default().into()
        } else {
            hinstance
        };
        let res_id_1 = PCWSTR(std::ptr::without_provenance::<u16>(1));
        let big_w = GetSystemMetrics(SM_CXICON).max(32);
        let big_h = GetSystemMetrics(SM_CYICON).max(32);
        let sm_w = GetSystemMetrics(SM_CXSMICON).max(16);
        let sm_h = GetSystemMetrics(SM_CYSMICON).max(16);
        let icon_big = LoadImageW(hinst, res_id_1, IMAGE_ICON, big_w, big_h, LR_DEFAULTCOLOR)
            .or_else(|_| LoadImageW(hinst, res_id_1, IMAGE_ICON, 0, 0, LR_DEFAULTSIZE))
            .ok()
            .map(|h| HICON(h.0))
            .unwrap_or_default();
        let icon_sm = LoadImageW(hinst, res_id_1, IMAGE_ICON, sm_w, sm_h, LR_DEFAULTCOLOR)
            .ok()
            .map(|h| HICON(h.0))
            .unwrap_or(icon_big);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(preview_wnd_proc),
            hInstance: hinst,
            hIcon: icon_big,
            hIconSm: icon_sm,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("BluefeatherPreviewWindow"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    });
}

impl PreviewDialog {
    /// Create a hidden, reusable standalone「Markdown / 公式预览」floating window.
    ///
    /// Performs **zero** WebView2 initialization until [`Self::open_or_update`] is first called.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        hinstance: HINSTANCE,
        env_hub: WebViewEnvHub,
        asset_resolver: AssetResolver,
        palette: Palette,
        display: DisplaySettings,
        on_copy_raw: Box<dyn Fn(&str)>,
        on_open_url: Box<dyn Fn(&str)>,
    ) -> Result<Self, String> {
        ensure_preview_window_class(hinstance);

        let hinst = if hinstance.0.is_null() {
            unsafe { GetModuleHandleW(None).unwrap_or_default().into() }
        } else {
            hinstance
        };

        let mon = monitor_at(0, 0);
        let dpi = mon.dpi;
        let w = scale_px(DEFAULT_WIDTH_DIP, dpi).min((mon.work.right - mon.work.left - 32).max(420));
        let h =
            scale_px(DEFAULT_HEIGHT_DIP, dpi).min((mon.work.bottom - mon.work.top - 48).max(300));
        let x = mon.work.left + (mon.work.right - mon.work.left - w) / 2;
        let y = mon.work.top + (mon.work.bottom - mon.work.top - h) / 3;

        let title_w = HSTRING::from(DEFAULT_TITLE);
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BluefeatherPreviewWindow"),
                &title_w,
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                x,
                y,
                w,
                h,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .map_err(|_| "无法创建公式预览窗口。".to_string())?
        };

        decorate_window(
            hwnd,
            palette.dark,
            Some(palette.header),
            Some(palette.ink),
            false,
            false,
        );
        set_window_border_color(hwnd, Some(palette.border));

        let mut fallback_box = RichEditBox::create_with_scrollbar(
            hwnd,
            ID_RICHEDIT,
            true,
            palette.card_result,
            palette.ink,
            &display.font_family,
            display.font_size,
            display.spacing,
            false,
        )?;
        fallback_box.set_semantic_colors(palette.accent_text, palette.muted, palette.subtle);
        fallback_box.set_visible(true);

        let runtime_detected = detect_webview2_version().is_some();
        let initial_theme_json = build_default_theme_json(palette, &display);

        let inner = Rc::new(RefCell::new(PreviewInner {
            hwnd,
            dpi: window_dpi(hwnd),
            palette,
            display,
            surface: D2dSurface::new(hwnd),
            env_hub,
            asset_resolver,
            on_copy_raw: Rc::from(on_copy_raw),
            on_open_url: Rc::from(on_open_url),
            title: DEFAULT_TITLE.to_string(),
            raw_markdown: String::new(),
            last_render_json: String::new(),
            last_theme_json: initial_theme_json,
            fallback_rich: RichText::default(),
            streaming: false,
            pinned: false,
            show_source: false,
            window_shown: false,
            positioned: false,
            copied_feedback: false,
            runtime_detected,
            webview_ready: false,
            webview_failed: None,
            webview: None,
            fallback_box,
            hits: Vec::new(),
            hover: None,
            pressed: None,
            scroll_track: None,
            content_card: D2D_RECT_F::default(),
            dragging_scroll: false,
        }));

        PREVIEW_WINDOWS.with(|map| {
            map.borrow_mut().insert(hwnd.0 as isize, Rc::clone(&inner));
        });

        inner.borrow_mut().layout_children();

        Ok(Self { hwnd, inner })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Return `true` if `target` is this preview window or any nested child HWND
    /// (including WebView2 `Chrome_WidgetWin_*` or RichEdit children).
    pub fn contains_hwnd(&self, target: HWND) -> bool {
        if target.0.is_null() || self.hwnd.0.is_null() {
            return false;
        }
        if target == self.hwnd {
            return true;
        }
        let root = unsafe { GetAncestor(target, GA_ROOT) };
        root == self.hwnd
    }

    pub fn is_pinned(&self) -> bool {
        self.inner.borrow().pinned
    }

    pub fn set_pinned(&self, pinned: bool) {
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            st.pinned = pinned;
            st.hwnd
        };
        apply_window_topmost(hwnd, pinned);
        repaint(hwnd);
    }

    /// Show (or bring to front) the floating preview window and update its content.
    pub fn open_or_update(
        &self,
        title: &str,
        raw_markdown: &str,
        render_json: &str,
        fallback_rich: &RichText,
        streaming: bool,
    ) {
        if !is_valid_hwnd(self.hwnd) {
            return;
        }
        let effective_title = if title.trim().is_empty() {
            DEFAULT_TITLE
        } else {
            title.trim()
        };

        let (need_initial_pos, pinned, hwnd) = {
            let mut st = self.inner.borrow_mut();
            st.title = effective_title.to_string();
            st.raw_markdown = raw_markdown.to_string();
            st.last_render_json = render_json.to_string();
            st.fallback_rich = fallback_rich.clone();
            st.streaming = streaming;
            st.window_shown = true;
            st.sync_fallback_content();

            let need_pos = !st.positioned;
            st.positioned = true;
            (need_pos, st.pinned, st.hwnd)
        };

        unsafe {
            let title_w = HSTRING::from(effective_title);
            let _ = SetWindowTextW(hwnd, &title_w);
        }

        if need_initial_pos {
            position_near_cursor(hwnd);
        }

        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            apply_window_topmost(hwnd, pinned);
            let _ = SetForegroundWindow(hwnd);
        }

        // Lazily initialize WebView2 on first open (if Runtime detected) and push theme + render.
        ensure_webview_created(&self.inner);

        {
            let mut st = self.inner.borrow_mut();
            let theme_json = st.last_theme_json.clone();
            let render_payload = st.last_render_json.clone();
            if let Some(ref mut wv) = st.webview {
                wv.resume();
                if !theme_json.is_empty() {
                    wv.post_theme_json(theme_json);
                }
                if !render_payload.is_empty() {
                    wv.post_render_json(render_payload);
                }
            }
            st.layout_children();
            st.sync_pane_visibility();
        }
        repaint(hwnd);
    }

    /// Incrementally update content during LLM streaming without stealing focus or repositioning.
    pub fn update_streaming(
        &self,
        raw_markdown: &str,
        render_json: &str,
        fallback_rich: &RichText,
        streaming: bool,
    ) {
        if !is_valid_hwnd(self.hwnd) {
            return;
        }
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            let streaming_changed = st.streaming != streaming;
            st.raw_markdown = raw_markdown.to_string();
            st.last_render_json = render_json.to_string();
            st.fallback_rich = fallback_rich.clone();
            st.streaming = streaming;
            st.sync_fallback_content();

            if let Some(ref mut wv) = st.webview {
                if !render_json.is_empty() {
                    wv.post_render_json(render_json.to_string());
                }
            }
            if streaming_changed || !st.is_showing_webview() {
                Some(st.hwnd)
            } else {
                None
            }
        };
        if let Some(hwnd) = hwnd {
            repaint(hwnd);
        }
    }

    /// Live-update Light/Dark palette and forward `theme_json` to the WebView2 page.
    pub fn set_theme(&self, palette: Palette, theme_json: &str) {
        if !is_valid_hwnd(self.hwnd) {
            return;
        }
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            st.palette = palette;
            let effective_json = if theme_json.trim().is_empty() {
                build_default_theme_json(palette, &st.display)
            } else {
                theme_json.to_string()
            };
            st.last_theme_json = effective_json.clone();
            st.fallback_box
                .set_semantic_colors(palette.accent_text, palette.muted, palette.subtle);
            let disp = st.display.clone();
            st.fallback_box.update_appearance(
                palette.card_result,
                palette.ink,
                &disp.font_family,
                disp.font_size,
                disp.spacing,
            );
            if let Some(ref mut wv) = st.webview {
                wv.set_background_color(palette.card_result);
                wv.post_theme_json(effective_json);
            }
            st.hwnd
        };
        decorate_window(
            hwnd,
            palette.dark,
            Some(palette.header),
            Some(palette.ink),
            false,
            false,
        );
        set_window_border_color(hwnd, Some(palette.border));
        repaint(hwnd);
    }

    /// Live-update typography/spacing settings and forward `theme_json` to the WebView2 page.
    pub fn set_display(&self, display: DisplaySettings, theme_json: &str) {
        if !is_valid_hwnd(self.hwnd) {
            return;
        }
        let hwnd = {
            let mut st = self.inner.borrow_mut();
            st.display = display.clone();
            let effective_json = if theme_json.trim().is_empty() {
                build_default_theme_json(st.palette, &display)
            } else {
                theme_json.to_string()
            };
            st.last_theme_json = effective_json.clone();
            let pal = st.palette;
            st.fallback_box.update_appearance(
                pal.card_result,
                pal.ink,
                &display.font_family,
                display.font_size,
                display.spacing,
            );
            if let Some(ref mut wv) = st.webview {
                wv.post_theme_json(effective_json);
            }
            st.hwnd
        };
        repaint(hwnd);
    }

    pub fn is_visible(&self) -> bool {
        if !is_valid_hwnd(self.hwnd) {
            return false;
        }
        unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    /// Hide the preview window and suspend its WebView2 renderer to reclaim memory.
    pub fn hide(&self) {
        hide_preview_window(&self.inner);
    }

    /// Hide this preview window if it is visible and `target` belongs to it (including
    /// `fallback_box` RichEdit or nested WebView2 children). Returns `true` if handled.
    pub fn handle_escape_for_hwnd(&self, target: HWND) -> bool {
        if self.is_visible() && self.contains_hwnd(target) {
            self.hide();
            true
        } else {
            false
        }
    }

    /// Permanently close WebView2 and destroy the underlying Win32 window.
    pub fn destroy(&self) {
        if self.hwnd.0.is_null() {
            return;
        }
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            st.window_shown = false;
            if let Some(ref mut wv) = st.webview {
                wv.close();
            }
            st.webview = None;
        }
        PREVIEW_WINDOWS.with(|map| {
            if let Ok(mut m) = map.try_borrow_mut() {
                m.remove(&(self.hwnd.0 as isize));
            }
        });
        if is_valid_hwnd(self.hwnd) {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_COPY_FEEDBACK);
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Internal Window & WebView2 Coordination
// ---------------------------------------------------------------------------

impl PreviewInner {
    fn webview_available(&self) -> bool {
        self.runtime_detected && self.webview_failed.is_none()
    }

    fn show_missing_notice(&self) -> bool {
        !self.webview_available()
    }

    fn is_showing_webview(&self) -> bool {
        self.window_shown
            && is_valid_hwnd(self.hwnd)
            && unsafe { IsWindowVisible(self.hwnd).as_bool() }
            && self.webview_available()
            && !self.show_source
            && self.webview_ready
            && self.webview.is_some()
    }

    fn current_layout(&self) -> PreviewLayoutRects {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        compute_preview_layout(
            rc.right - rc.left,
            rc.bottom - rc.top,
            self.dpi,
            self.show_missing_notice(),
        )
    }

    fn layout_children(&mut self) {
        let lay = self.current_layout();
        self.content_card = D2D_RECT_F {
            left: lay.card_rect.left as f32,
            top: lay.card_rect.top as f32,
            right: lay.card_rect.right as f32,
            bottom: lay.card_rect.bottom as f32,
        };
        self.fallback_box.set_bounds(
            lay.richedit_rect.left,
            lay.richedit_rect.top,
            lay.richedit_rect.right - lay.richedit_rect.left,
            lay.richedit_rect.bottom - lay.richedit_rect.top,
        );
        if let Some(ref mut wv) = self.webview {
            wv.set_bounds(lay.webview_rect);
        }
    }

    fn sync_pane_visibility(&mut self) {
        let use_wv = self.is_showing_webview();
        if let Some(ref mut wv) = self.webview {
            wv.set_visible(use_wv);
        }
        self.fallback_box.set_visible(!use_wv);
    }

    fn sync_fallback_content(&mut self) {
        if self.show_source {
            self.fallback_box.set_plain(&self.raw_markdown);
        } else if !self.fallback_rich.text.is_empty() {
            self.fallback_box.set_rich_text(&self.fallback_rich);
        } else {
            self.fallback_box.set_plain(&self.raw_markdown);
        }
    }

    fn paint(&mut self, hdc: windows::Win32::Graphics::Gdi::HDC) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let cw = (rc.right - rc.left).max(1) as f32;
        let ch = (rc.bottom - rc.top).max(1) as f32;
        let dpi = self.dpi;
        let sc = dpi as f32 / 96.0;
        let pal = self.palette;
        let hover = self.hover;
        let pressed = self.pressed;
        let pinned = self.pinned;
        let show_source = self.show_source;
        let copied = self.copied_feedback;
        let streaming = self.streaming;
        let wv_avail = self.webview_available();
        let show_wv = self.is_showing_webview();
        let show_notice = self.show_missing_notice();
        let title = self.title.clone();
        let lay = compute_preview_layout(rc.right - rc.left, rc.bottom - rc.top, self.dpi, show_notice);
        let scroll_state = if show_wv {
            None
        } else {
            self.fallback_box.scroll_state()
        };
        let dragging_scroll = self.dragging_scroll;

        let mut new_hits = Vec::with_capacity(6);
        let mut new_track = None;

        self.surface.paint_hdc(hdc, |c: &mut Canvas<'_>| {
            c.clear(pal.canvas);

            let header_h = HEADER_HEIGHT_DIP as f32 * sc;
            let header_rect = D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: cw,
                bottom: header_h,
            };
            c.fill_rect(header_rect, pal.header, 1.0);
            c.draw_line(
                0.0,
                header_h - 0.5,
                cw,
                header_h - 0.5,
                if pal.dark { 0xFFFFFF } else { 0x000000 },
                if pal.dark { 0.08 } else { 0.07 },
                1.0,
            );

            // Right-to-left toolbar pills
            let pad_x = CONTENT_MARGIN_DIP as f32 * sc;
            let btn_h = 28.0 * sc;
            let btn_y = (header_h - btn_h) * 0.5;
            let btn_gap = 6.0 * sc;
            let mut cursor_r = cw - pad_x;

            // 1. Close icon button
            let close_r = D2D_RECT_F {
                left: cursor_r - btn_h,
                top: btn_y,
                right: cursor_r,
                bottom: btn_y + btn_h,
            };
            c.draw_pill_button(
                close_r,
                "",
                Some(IconKind::Close),
                BtnStyle::Borderless,
                hover == Some(HIT_CLOSE),
                pressed == Some(HIT_CLOSE),
                false,
                dpi,
                &pal,
            );
            new_hits.push(HitBox {
                id: HIT_CLOSE,
                rect: close_r,
                enabled: true,
            });
            cursor_r = close_r.left - btn_gap;

            // 2. Copy Raw Source button
            let copy_label = if copied { "已复制" } else { "复制源码" };
            let copy_w = (c.measure_text_width(copy_label, 11.5 * sc, 0) + 34.0 * sc).max(76.0 * sc);
            let copy_r = D2D_RECT_F {
                left: cursor_r - copy_w,
                top: btn_y,
                right: cursor_r,
                bottom: btn_y + btn_h,
            };
            c.draw_pill_button(
                copy_r,
                copy_label,
                Some(IconKind::Copy),
                if copied {
                    BtnStyle::SoftAccent
                } else {
                    BtnStyle::Secondary
                },
                hover == Some(HIT_COPY_RAW),
                pressed == Some(HIT_COPY_RAW),
                false,
                dpi,
                &pal,
            );
            new_hits.push(HitBox {
                id: HIT_COPY_RAW,
                rect: copy_r,
                enabled: true,
            });
            cursor_r = copy_r.left - btn_gap;

            // 3. Source / Preview toggle button
            let (mode_label, mode_icon, mode_style) = if !wv_avail {
                ("源码", IconKind::EyeOff, BtnStyle::Secondary)
            } else if show_source {
                ("预览", IconKind::Eye, BtnStyle::SoftAccent)
            } else {
                ("源码", IconKind::EyeOff, BtnStyle::Secondary)
            };
            let mode_w = (c.measure_text_width(mode_label, 11.5 * sc, 0) + 34.0 * sc).max(64.0 * sc);
            let mode_r = D2D_RECT_F {
                left: cursor_r - mode_w,
                top: btn_y,
                right: cursor_r,
                bottom: btn_y + btn_h,
            };
            c.draw_pill_button(
                mode_r,
                mode_label,
                Some(mode_icon),
                mode_style,
                wv_avail && hover == Some(HIT_TOGGLE_MODE),
                wv_avail && pressed == Some(HIT_TOGGLE_MODE),
                !wv_avail,
                dpi,
                &pal,
            );
            new_hits.push(HitBox {
                id: HIT_TOGGLE_MODE,
                rect: mode_r,
                enabled: wv_avail,
            });
            cursor_r = mode_r.left - btn_gap;

            // 4. Pin toggle button
            let pin_label = if pinned { "已置顶" } else { "置顶" };
            let pin_w = (c.measure_text_width(pin_label, 11.5 * sc, 0) + 34.0 * sc).max(64.0 * sc);
            let pin_r = D2D_RECT_F {
                left: cursor_r - pin_w,
                top: btn_y,
                right: cursor_r,
                bottom: btn_y + btn_h,
            };
            c.draw_pill_button(
                pin_r,
                pin_label,
                Some(IconKind::Pin),
                if pinned {
                    BtnStyle::SoftAccent
                } else {
                    BtnStyle::Secondary
                },
                hover == Some(HIT_PIN),
                pressed == Some(HIT_PIN),
                false,
                dpi,
                &pal,
            );
            new_hits.push(HitBox {
                id: HIT_PIN,
                rect: pin_r,
                enabled: true,
            });
            cursor_r = pin_r.left - 12.0 * sc;

            // Left: Brand logo + Title + optional streaming badge
            let logo_sz = 20.0 * sc;
            let logo_r = D2D_RECT_F {
                left: pad_x,
                top: (header_h - logo_sz) * 0.5,
                right: pad_x + logo_sz,
                bottom: (header_h + logo_sz) * 0.5,
            };
            c.draw_brand_logo(logo_r);

            let title_left = logo_r.right + 9.0 * sc;
            let mut title_right = cursor_r.max(title_left + 40.0 * sc);
            if streaming && title_right - title_left > 140.0 * sc {
                let badge_w = 56.0 * sc;
                let badge_h = 20.0 * sc;
                let badge_r = D2D_RECT_F {
                    left: title_right - badge_w,
                    top: (header_h - badge_h) * 0.5,
                    right: title_right,
                    bottom: (header_h + badge_h) * 0.5,
                };
                c.fill_round_rect(badge_r, badge_h * 0.5, pal.accent_soft, 1.0);
                c.draw_text("生成中…", badge_r, 10.5 * sc, 1, 1, pal.accent_text, false);
                title_right = badge_r.left - 8.0 * sc;
            }
            c.draw_text(
                &title,
                D2D_RECT_F {
                    left: title_left,
                    top: 0.0,
                    right: title_right,
                    bottom: header_h,
                },
                14.0 * sc,
                2,
                0,
                pal.ink,
                false,
            );

            // Optional subtle WebView2 missing notice bar
            if let Some(nr) = lay.notice_rect {
                let nrf = D2D_RECT_F {
                    left: nr.left as f32,
                    top: nr.top as f32,
                    right: nr.right as f32,
                    bottom: nr.bottom as f32,
                };
                c.fill_round_rect(nrf, 9.0 * sc, pal.accent_soft, 1.0);
                c.stroke_round_rect(nrf, 9.0 * sc, pal.border_accent, 0.85, 1.0);

                let dl_w = 104.0 * sc;
                let dl_h = 24.0 * sc;
                let dl_r = D2D_RECT_F {
                    left: (nrf.right - 8.0 * sc - dl_w).max(nrf.left + 8.0 * sc),
                    top: nrf.top + ((nrf.bottom - nrf.top) - dl_h) * 0.5,
                    right: nrf.right - 8.0 * sc,
                    bottom: nrf.top + ((nrf.bottom - nrf.top) + dl_h) * 0.5,
                };
                c.draw_pill_button(
                    dl_r,
                    "下载 WebView2",
                    None,
                    BtnStyle::SoftAccent,
                    hover == Some(HIT_DOWNLOAD_WV2),
                    pressed == Some(HIT_DOWNLOAD_WV2),
                    false,
                    dpi,
                    &pal,
                );
                new_hits.push(HitBox {
                    id: HIT_DOWNLOAD_WV2,
                    rect: dl_r,
                    enabled: true,
                });

                c.draw_text(
                    "未检测到 Edge WebView2 运行时，当前显示轻量本地预览",
                    D2D_RECT_F {
                        left: nrf.left + 12.0 * sc,
                        top: nrf.top,
                        right: (dl_r.left - 8.0 * sc).max(nrf.left + 12.0 * sc),
                        bottom: nrf.bottom,
                    },
                    11.5 * sc,
                    0,
                    0,
                    pal.ink,
                    false,
                );
            }

            // Main content card
            let card_f = D2D_RECT_F {
                left: lay.card_rect.left as f32,
                top: lay.card_rect.top as f32,
                right: lay.card_rect.right as f32,
                bottom: lay.card_rect.bottom as f32,
            };
            c.draw_card(card_f, 12.0 * sc, pal.card_result, pal.border, pal.dark);

            // Fluent overlay scrollbar when RichEdit fallback/source view is active
            if let Some(st) = scroll_state {
                let tr = D2D_RECT_F {
                    left: card_f.right - 12.0 * sc,
                    top: card_f.top + 10.0 * sc,
                    right: card_f.right - 3.0 * sc,
                    bottom: card_f.bottom - 10.0 * sc,
                };
                new_track = Some(tr);
                c.draw_fluent_scrollbar(
                    tr,
                    st.ratio_top,
                    st.ratio_size,
                    false,
                    dragging_scroll,
                    sc,
                    &pal,
                );
            }

            let _ = ch;
        });

        self.hits = new_hits;
        self.scroll_track = new_track;
    }
}

fn ensure_webview_created(inner: &Rc<RefCell<PreviewInner>>) {
    let setup = {
        let st = inner.borrow();
        if st.webview.is_some() || !st.webview_available() {
            return;
        }
        let lay = st.current_layout();
        (
            st.env_hub.clone(),
            st.hwnd,
            lay.webview_rect,
            st.palette.card_result,
            std::sync::Arc::clone(&st.asset_resolver),
        )
    };

    let weak_inner: Weak<RefCell<PreviewInner>> = Rc::downgrade(inner);
    let (env_hub, hwnd, bounds, bg_rgb, resolver) = setup;

    let mut host = env_hub.create_host(hwnd, bounds, bg_rgb, resolver, move |evt| {
        let Some(rc) = weak_inner.upgrade() else {
            return;
        };
        handle_webview_event(&rc, evt);
    });
    // Keep RichEdit visible until WebView2 posts `{ type: "ready" }` (zero cold-boot flash).
    host.set_visible(false);

    if let Ok(mut st) = inner.try_borrow_mut() {
        st.webview = Some(host);
    }
}

fn handle_webview_event(inner: &Rc<RefCell<PreviewInner>>, evt: PreviewHostEvent) {
    match evt {
        PreviewHostEvent::Ready => {
            let hwnd = {
                let Ok(mut st) = inner.try_borrow_mut() else {
                    return;
                };
                st.webview_ready = true;
                if !st.is_showing_webview() {
                    if let Some(ref mut wv) = st.webview {
                        wv.suspend();
                    }
                }
                st.layout_children();
                st.sync_pane_visibility();
                st.hwnd
            };
            repaint(hwnd);
        }
        PreviewHostEvent::HeightChanged(_) | PreviewHostEvent::SubmitShortcut => {}
        PreviewHostEvent::OpenExternalUrl(url) => {
            let cb = inner.borrow().on_open_url.clone();
            (cb)(&url);
        }
        PreviewHostEvent::CopyText(text) => {
            let (cb, hwnd) = {
                let st = inner.borrow();
                (st.on_copy_raw.clone(), st.hwnd)
            };
            (cb)(&text);
            trigger_copy_feedback(inner, hwnd);
        }
        PreviewHostEvent::EscapePressed => {
            hide_preview_window(inner);
        }
        PreviewHostEvent::InitFailed(reason) => {
            let hwnd = {
                let Ok(mut st) = inner.try_borrow_mut() else {
                    return;
                };
                st.webview_ready = false;
                st.webview_failed = Some(reason);
                st.layout_children();
                st.sync_pane_visibility();
                st.hwnd
            };
            repaint(hwnd);
        }
    }
}

fn trigger_copy_feedback(inner: &Rc<RefCell<PreviewInner>>, hwnd: HWND) {
    if let Ok(mut st) = inner.try_borrow_mut() {
        st.copied_feedback = true;
    }
    unsafe {
        let _ = SetTimer(hwnd, TIMER_COPY_FEEDBACK, COPY_FEEDBACK_MS, None);
    }
    repaint(hwnd);
}

/// Hide whichever live visible [`PreviewDialog`] owns `target` (root or child HWND such as
/// `fallback_box` RichEdit) when `Esc` is pressed. Returns `true` if a preview window was hidden.
pub fn handle_escape_for_any_preview_hwnd(target: HWND) -> bool {
    if target.0.is_null() {
        return false;
    }
    let root = unsafe {
        let anc = GetAncestor(target, GA_ROOT);
        if anc.0.is_null() { target } else { anc }
    };
    let found = PREVIEW_WINDOWS.with(|map| map.borrow().get(&(root.0 as isize)).cloned());
    let Some(inner) = found else {
        return false;
    };
    let visible = is_valid_hwnd(root) && unsafe { IsWindowVisible(root).as_bool() };
    if visible {
        hide_preview_window(&inner);
        true
    } else {
        false
    }
}

fn hide_preview_window(inner: &Rc<RefCell<PreviewInner>>) {
    let hwnd = {
        let Ok(mut st) = inner.try_borrow_mut() else {
            return;
        };
        st.window_shown = false;
        st.copied_feedback = false;
        st.hover = None;
        st.pressed = None;
        st.dragging_scroll = false;
        st.fallback_box.finish_fade_immediately();
        if let Some(ref mut wv) = st.webview {
            wv.suspend();
        }
        st.hwnd
    };
    if is_valid_hwnd(hwnd) {
        unsafe {
            let _ = KillTimer(hwnd, TIMER_COPY_FEEDBACK);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn handle_button_click(inner: &Rc<RefCell<PreviewInner>>, id: u32) {
    match id {
        HIT_PIN => {
            let (hwnd, pinned) = {
                let mut st = inner.borrow_mut();
                st.pinned = !st.pinned;
                (st.hwnd, st.pinned)
            };
            apply_window_topmost(hwnd, pinned);
            repaint(hwnd);
        }
        HIT_TOGGLE_MODE => {
            let hwnd = {
                let mut st = inner.borrow_mut();
                if !st.webview_available() {
                    return;
                }
                st.show_source = !st.show_source;
                if st.show_source {
                    if let Some(ref mut wv) = st.webview {
                        wv.suspend();
                    }
                }
                st.sync_fallback_content();
                st.sync_pane_visibility();
                st.hwnd
            };
            repaint(hwnd);
        }
        HIT_COPY_RAW => {
            let (cb, raw, hwnd) = {
                let st = inner.borrow();
                (st.on_copy_raw.clone(), st.raw_markdown.clone(), st.hwnd)
            };
            (cb)(&raw);
            trigger_copy_feedback(inner, hwnd);
        }
        HIT_CLOSE => {
            hide_preview_window(inner);
        }
        HIT_DOWNLOAD_WV2 => {
            let cb = inner.borrow().on_open_url.clone();
            (cb)(WEBVIEW2_DOWNLOAD_URL);
        }
        _ => {}
    }
}

fn position_near_cursor(hwnd: HWND) {
    unsafe {
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let mon = monitor_at(cursor.x, cursor.y);
        let dpi = mon.dpi;
        let w = scale_px(DEFAULT_WIDTH_DIP, dpi).min((mon.work.right - mon.work.left - 32).max(420));
        let h =
            scale_px(DEFAULT_HEIGHT_DIP, dpi).min((mon.work.bottom - mon.work.top - 48).max(300));
        let x = (mon.work.left + (mon.work.right - mon.work.left - w) / 2)
            .clamp(mon.work.left, (mon.work.right - w).max(mon.work.left));
        let y = (mon.work.top + (mon.work.bottom - mon.work.top - h) / 3)
            .clamp(mon.work.top, (mon.work.bottom - h).max(mon.work.top));
        let _ = SetWindowPos(hwnd, HWND::default(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn apply_window_topmost(hwnd: HWND, pinned: bool) {
    if !is_valid_hwnd(hwnd) {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            if pinned { HWND_TOPMOST } else { HWND_NOTOPMOST },
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

fn is_valid_hwnd(hwnd: HWND) -> bool {
    !hwnd.0.is_null() && unsafe { IsWindow(hwnd).as_bool() }
}

fn repaint(hwnd: HWND) {
    if is_valid_hwnd(hwnd) {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

fn lookup_preview_inner(hwnd: HWND) -> Option<Rc<RefCell<PreviewInner>>> {
    PREVIEW_WINDOWS.with(|map| {
        map.try_borrow()
            .ok()
            .and_then(|m| m.get(&(hwnd.0 as isize)).cloned())
    })
}

fn point_in_rect(r: D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

unsafe extern "system" fn preview_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLOSE => {
            if let Some(rc) = lookup_preview_inner(hwnd) {
                hide_preview_window(&rc);
            } else {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_GETMINMAXINFO => {
            if lparam.0 != 0 {
                let dpi = lookup_preview_inner(hwnd)
                    .map(|rc| rc.borrow().dpi)
                    .unwrap_or_else(|| window_dpi(hwnd));
                let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
                mmi.ptMinTrackSize.x = scale_px(MIN_WIDTH_DIP, dpi);
                mmi.ptMinTrackSize.y = scale_px(MIN_HEIGHT_DIP, dpi);
                return LRESULT(0);
            }
        }
        WM_SIZE => {
            if let Some(rc) = lookup_preview_inner(hwnd) {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    let w = (lparam.0 & 0xFFFF) as u32;
                    let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                    st.surface.resize(w, h);
                    st.layout_children();
                }
            }
            repaint(hwnd);
            return LRESULT(0);
        }
        WM_MOVE | WM_WINDOWPOSCHANGED => {
            if let Some(rc) = lookup_preview_inner(hwnd) {
                if let Ok(st) = rc.try_borrow() {
                    if let Some(ref wv) = st.webview {
                        wv.notify_parent_window_position_changed();
                    }
                }
            }
        }
        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 & 0xFFFF) as u32).max(96);
            if lparam.0 != 0 {
                let suggested = *(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    HWND::default(),
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if let Some(rc) = lookup_preview_inner(hwnd) {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    st.dpi = new_dpi;
                    st.surface.discard();
                    st.layout_children();
                }
            }
            repaint(hwnd);
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if let Some(rc) = lookup_preview_inner(hwnd) {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    st.paint(hdc);
                }
            }
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let is_hot = lookup_preview_inner(hwnd)
                .and_then(|rc| rc.try_borrow().ok().map(|st| st.hover.is_some()))
                .unwrap_or(false);
            if is_hot {
                if let Ok(cur) = LoadCursorW(None, IDC_HAND) {
                    SetCursor(cur);
                    return LRESULT(1);
                }
            }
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
            if let Some(rc) = lookup_preview_inner(hwnd) {
                let mut need_paint = false;
                if let Ok(mut st) = rc.try_borrow_mut() {
                    if st.dragging_scroll {
                        if let Some(tr) = st.scroll_track {
                            let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                            st.fallback_box.scroll_to_fraction(frac);
                            need_paint = true;
                        }
                    } else {
                        let next = st.hits.iter().rev().find(|hb| hb.contains(x, y)).map(|hb| hb.id);
                        if next != st.hover {
                            st.hover = next;
                            need_paint = true;
                        }
                    }
                }
                if need_paint {
                    repaint(hwnd);
                }
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            if let Some(rc) = lookup_preview_inner(hwnd) {
                let mut need_paint = false;
                if let Ok(mut st) = rc.try_borrow_mut() {
                    if st.hover.is_some() {
                        st.hover = None;
                        need_paint = true;
                    }
                }
                if need_paint {
                    repaint(hwnd);
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            if let Some(rc) = lookup_preview_inner(hwnd) {
                let mut started_drag = false;
                let mut need_paint = false;
                if let Ok(mut st) = rc.try_borrow_mut() {
                    if let Some(tr) = st.scroll_track {
                        let hit_tr = D2D_RECT_F {
                            left: tr.left - 4.0,
                            top: tr.top,
                            right: tr.right + 4.0,
                            bottom: tr.bottom,
                        };
                        if point_in_rect(hit_tr, x, y) {
                            st.dragging_scroll = true;
                            let frac = ((y - tr.top) / (tr.bottom - tr.top).max(1.0)).clamp(0.0, 1.0);
                            st.fallback_box.scroll_to_fraction(frac);
                            started_drag = true;
                            need_paint = true;
                        }
                    }
                    if !started_drag {
                        let hit = st.hits.iter().rev().find(|hb| hb.contains(x, y)).map(|hb| hb.id);
                        st.pressed = hit;
                        need_paint = hit.is_some();
                    }
                }
                if started_drag {
                    let _ = SetCapture(hwnd);
                }
                if need_paint {
                    repaint(hwnd);
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            if let Some(rc) = lookup_preview_inner(hwnd) {
                let mut was_drag = false;
                let mut clicked = None;
                if let Ok(mut st) = rc.try_borrow_mut() {
                    if st.dragging_scroll {
                        st.dragging_scroll = false;
                        was_drag = true;
                    } else {
                        let prev = st.pressed.take();
                        let now = st.hits.iter().rev().find(|hb| hb.contains(x, y)).map(|hb| hb.id);
                        if prev.is_some() && prev == now {
                            clicked = prev;
                        }
                    }
                }
                if was_drag {
                    let _ = ReleaseCapture();
                    repaint(hwnd);
                } else if let Some(id) = clicked {
                    handle_button_click(&rc, id);
                } else {
                    repaint(hwnd);
                }
            }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            if let Some(rc) = lookup_preview_inner(hwnd) {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    if st.dragging_scroll {
                        st.dragging_scroll = false;
                    }
                }
            }
            repaint(hwnd);
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            if let Some(rc) = lookup_preview_inner(hwnd) {
                let scrolled = rc
                    .try_borrow()
                    .ok()
                    .map(|st| !st.is_showing_webview() && st.fallback_box.scroll_by_wheel(delta))
                    .unwrap_or(false);
                if scrolled {
                    repaint(hwnd);
                    return LRESULT(0);
                }
            }
        }
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_ESCAPE.0 {
                if let Some(rc) = lookup_preview_inner(hwnd) {
                    hide_preview_window(&rc);
                }
                return LRESULT(0);
            }
        }
        WM_TIMER => {
            if wparam.0 == TIMER_COPY_FEEDBACK {
                let _ = KillTimer(hwnd, TIMER_COPY_FEEDBACK);
                if let Some(rc) = lookup_preview_inner(hwnd) {
                    if let Ok(mut st) = rc.try_borrow_mut() {
                        st.copied_feedback = false;
                    }
                }
                repaint(hwnd);
                return LRESULT(0);
            }
        }
        WM_NCDESTROY => {
            let removed = PREVIEW_WINDOWS.with(|map| {
                map.try_borrow_mut()
                    .ok()
                    .and_then(|mut m| m.remove(&(hwnd.0 as isize)))
            });
            if let Some(rc) = removed {
                if let Ok(mut st) = rc.try_borrow_mut() {
                    if let Some(ref mut wv) = st.webview {
                        wv.close();
                    }
                    st.webview = None;
                }
            }
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
