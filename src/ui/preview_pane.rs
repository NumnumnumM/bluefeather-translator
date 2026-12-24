//! Shared inline WebView2 KaTeX / Markdown preview pane controller.
//!
//! Encapsulates host lifecycle (`ensure_host`, `prewarm`, `sync_theme`, 55ms throttled
//! `push_content`, `deactivate`/`suspend`/`resume`, `set_bounds_and_visible`, and
//! `PreviewHostEvent` state transitions) so Spotlight, CompareDialog, Popup, and
//! MainWindow (source + result) all share one implementation.

use crate::core::config::DisplaySettings;
use crate::core::preview_html::build_patch_or_render_message_json;
use crate::ui::palette::Palette;
use crate::ui::webview_preview::{
    build_preview_theme_json_compact, build_preview_theme_json_with_bg, detect_webview2_version,
    AssetResolver, PreviewHostEvent, WebViewEnvHub, WebViewPreviewHost,
};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};

/// Minimum interval between consecutive streaming preview DOM pushes (~18 Hz).
pub const PREVIEW_STREAM_THROTTLE_MS: u64 = 55;

/// Outcome of [`InlinePreviewPane::push_content`], allowing callers like `MainWindow`
/// to schedule a deferred flush timer when a streaming update is throttled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewPushStatus {
    Sent,
    Throttled,
    Unchanged,
    Skipped,
}

/// Reusable inline WebView2 preview pane state machine.
pub struct InlinePreviewPane {
    env: Option<WebViewEnvHub>,
    resolver: Option<AssetResolver>,
    host: Option<WebViewPreviewHost>,
    active: bool,
    ready: bool,
    failed: Option<String>,
    user_override: Option<bool>,
    css_height: Option<f32>,
    last_rect: Option<RECT>,
    last_push_at: Option<Instant>,
    last_pushed_raw: String,
    last_pushed_streaming: bool,
    last_sent_keys: Vec<String>,
    compact_theme: bool,
}

impl Drop for InlinePreviewPane {
    fn drop(&mut self) {
        self.close();
    }
}

impl InlinePreviewPane {
    /// Create a new idle preview pane. Set `compact_theme = true` for compact cards
    /// (Popup / Spotlight) and `false` for full document cards (MainWindow / CompareDialog).
    pub fn new(compact_theme: bool) -> Self {
        Self {
            env: None,
            resolver: None,
            host: None,
            active: false,
            ready: false,
            failed: None,
            user_override: None,
            css_height: None,
            last_rect: None,
            last_push_at: None,
            last_pushed_raw: String::new(),
            last_pushed_streaming: false,
            last_sent_keys: Vec::new(),
            compact_theme,
        }
    }

    pub fn set_context(&mut self, env: WebViewEnvHub, resolver: AssetResolver) {
        self.env = Some(env);
        self.resolver = Some(resolver);
    }

    pub fn has_context(&self) -> bool {
        self.env.is_some() && self.resolver.is_some()
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    pub fn user_override(&self) -> Option<bool> {
        self.user_override
    }

    pub fn set_user_override(&mut self, ov: Option<bool>) {
        self.user_override = ov;
    }

    pub fn css_height(&self) -> Option<f32> {
        self.css_height
    }

    pub fn clear_css_height(&mut self) {
        self.css_height = None;
    }

    pub fn last_rect(&self) -> Option<RECT> {
        self.last_rect
    }

    pub fn set_last_rect(&mut self, rect: RECT) {
        self.last_rect = Some(rect);
    }

    pub fn failure_reason(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    pub fn clear_failed(&mut self) {
        self.failed = None;
    }

    pub fn has_host(&self) -> bool {
        self.host.as_ref().is_some_and(|wv| !wv.is_closed())
    }

    /// Return `true` when the underlying WebView2 host has completed initialization and not failed.
    pub fn is_host_ready(&self) -> bool {
        self.failed.is_none()
            && self.host.as_ref().is_some_and(|wv| {
                !wv.is_closed() && (self.ready || wv.is_ready()) && !wv.has_failed()
            })
    }

    /// Return `true` when this pane is active and its WebView2 host is ready to show onscreen.
    pub fn is_ready_to_display(&self) -> bool {
        self.active && self.is_host_ready()
    }

    /// Return `true` when context is attached and a WebView2 runtime is installed.
    pub fn can_activate(&self) -> bool {
        self.env.is_some() && self.resolver.is_some() && detect_webview2_version().is_some()
    }

    fn build_theme_json(&self, palette: Palette, display: &DisplaySettings, bg_rgb: u32) -> String {
        if self.compact_theme {
            build_preview_theme_json_compact(palette, display, bg_rgb, true)
        } else {
            build_preview_theme_json_with_bg(palette, display, bg_rgb)
        }
    }

    /// Ensure a live WebView2 host exists for `parent`, lazily creating one (hidden until Ready)
    /// and queueing the initial theme message.
    pub fn ensure_host<F>(
        &mut self,
        parent: HWND,
        default_bounds: RECT,
        bg_rgb: u32,
        palette: Palette,
        display: &DisplaySettings,
        on_event: F,
    ) -> Result<(), String>
    where
        F: Fn(PreviewHostEvent) + 'static,
    {
        if let Some(ref wv) = self.host {
            if !wv.has_failed() && !wv.is_closed() {
                return Ok(());
            }
        }
        if let Some(mut old) = self.host.take() {
            old.close();
        }
        self.ready = false;
        self.last_sent_keys.clear();
        if detect_webview2_version().is_none() {
            let msg = "未检测到 Edge WebView2 运行时，已保持原生轻量渲染（可在设置→显示中下载）。"
                .to_string();
            self.failed = Some(msg.clone());
            return Err(msg);
        }
        let (Some(env), Some(resolver)) = (self.env.clone(), self.resolver.clone()) else {
            return Err("WebView2 预览组件尚未挂载。".into());
        };
        let bounds = self.last_rect.unwrap_or(default_bounds);
        let mut host = env.create_host(parent, bounds, bg_rgb, resolver, on_event);
        host.set_visible(false);
        let theme_json = self.build_theme_json(palette, display, bg_rgb);
        host.post_theme_json(theme_json);
        self.failed = None;
        self.host = Some(host);
        Ok(())
    }

    /// Pre-warm (or wake) the hidden WebView2 host in parallel with OCR / translation
    /// ONLY when `likely == true` (formulas or tables are expected), never waking an
    /// already-suspended Chromium process for ordinary text or plain screenshots.
    #[allow(clippy::too_many_arguments)]
    pub fn prewarm<F>(
        &mut self,
        parent: HWND,
        default_bounds: RECT,
        bg_rgb: u32,
        palette: Palette,
        display: &DisplaySettings,
        likely: bool,
        on_event: F,
    ) where
        F: Fn(PreviewHostEvent) + 'static,
    {
        if !likely || !self.can_activate() {
            return;
        }
        if let Some(ref mut wv) = self.host {
            if !wv.has_failed() && !wv.is_closed() {
                wv.resume();
                self.sync_theme(palette, display, bg_rgb);
                return;
            }
        }
        let _ = self.ensure_host(parent, default_bounds, bg_rgb, palette, display, on_event);
    }

    /// Synchronize palette, display settings, and background fill color to the host.
    pub fn sync_theme(&mut self, palette: Palette, display: &DisplaySettings, bg_rgb: u32) {
        let theme_json = self.build_theme_json(palette, display, bg_rgb);
        if let Some(ref mut wv) = self.host {
            wv.set_background_color(bg_rgb);
            wv.post_theme_json(theme_json);
        }
    }

    /// Push raw Markdown/LaTeX content to the active WebView2 host, coalescing duplicate
    /// snapshots and throttling streaming updates to [`PREVIEW_STREAM_THROTTLE_MS`].
    pub fn push_content(&mut self, raw: &str, streaming: bool, force: bool) -> PreviewPushStatus {
        if !self.active || raw.trim().is_empty() {
            return PreviewPushStatus::Skipped;
        }
        if !force && self.last_pushed_streaming == streaming && self.last_pushed_raw == raw {
            return PreviewPushStatus::Unchanged;
        }
        if !force && streaming {
            if let Some(last) = self.last_push_at {
                if last.elapsed() < Duration::from_millis(PREVIEW_STREAM_THROTTLE_MS) {
                    return PreviewPushStatus::Throttled;
                }
            }
        }
        if let Some(ref mut wv) = self.host {
            if !wv.has_failed() {
                // Only emit incremental `patch` when the live page can receive immediately;
                // queued or forced updates always send a self-contained full `render`.
                let force_full = force || !wv.can_accept_patch_now();
                let payload_json = build_patch_or_render_message_json(
                    raw,
                    streaming,
                    &mut self.last_sent_keys,
                    force_full,
                );
                wv.set_resync_snapshot(raw, streaming);
                wv.post_render_json(payload_json);
                self.last_push_at = Some(Instant::now());
                self.last_pushed_raw.clear();
                self.last_pushed_raw.push_str(raw);
                self.last_pushed_streaming = streaming;
                return PreviewPushStatus::Sent;
            }
        }
        PreviewPushStatus::Skipped
    }

    /// Deactivate the preview pane, hiding its WebView2 host and either suspending it
    /// (zero idle CPU/GPU) or clearing its DOM for immediate reuse.
    pub fn deactivate(&mut self, clear_override: bool, suspend_host: bool) {
        self.active = false;
        if clear_override {
            self.user_override = None;
        }
        self.css_height = None;
        self.last_push_at = None;
        self.last_pushed_raw.clear();
        self.last_pushed_streaming = false;
        self.last_sent_keys.clear();
        if let Some(ref mut wv) = self.host {
            wv.set_visible(false);
            if suspend_host {
                wv.suspend();
            } else {
                wv.clear_content();
            }
        }
    }

    pub fn suspend(&mut self) {
        if let Some(ref mut wv) = self.host {
            wv.set_visible(false);
            wv.suspend();
        }
    }

    pub fn resume(&mut self) {
        if let Some(ref mut wv) = self.host {
            if !wv.has_failed() && !wv.is_closed() {
                wv.resume();
            }
        }
    }

    pub fn set_visible(&mut self, visible: bool) {
        if let Some(ref mut wv) = self.host {
            wv.set_visible(visible);
        }
    }

    /// Position and toggle visibility of the WebView2 child surface.
    /// While `self.active` is true, bounds are kept synced even before `Ready` arrives
    /// so KaTeX lays out at the exact card width on Frame 0.
    pub fn set_bounds_and_visible(&mut self, bounds: RECT, visible: bool) {
        self.last_rect = Some(bounds);
        if let Some(ref mut wv) = self.host {
            if visible {
                wv.set_bounds(bounds);
                wv.set_visible(true);
                wv.notify_parent_window_position_changed();
            } else {
                if self.active {
                    wv.set_bounds(bounds);
                }
                wv.set_visible(false);
            }
        }
    }

    pub fn notify_parent_moved(&self) {
        if let Some(ref wv) = self.host {
            wv.notify_parent_window_position_changed();
        }
    }

    /// Process [`PreviewHostEvent::Ready`].
    ///
    /// - If the pane is active and `parent_visible` is true, returns `true` so the owner
    ///   can sync theme, force-push content, and relayout.
    /// - Otherwise hides the host (and suspends it unless `keep_warm` is true) and returns `false`.
    pub fn handle_ready(&mut self, parent_visible: bool, keep_warm: bool) -> bool {
        self.ready = true;
        self.failed = None;
        self.last_sent_keys.clear();
        if !parent_visible || !self.active {
            if let Some(ref mut wv) = self.host {
                wv.set_visible(false);
                if !keep_warm {
                    wv.suspend();
                }
            }
            return false;
        }
        true
    }

    /// Process [`PreviewHostEvent::HeightChanged`]. Returns `true` when the reported CSS
    /// height changed by at least 3px from the previous measurement.
    pub fn handle_height_changed(&mut self, css_h: f32) -> bool {
        let prev = self.css_height.unwrap_or(-100.0);
        self.css_height = Some(css_h);
        (css_h - prev).abs() >= 3.0
    }

    /// Process [`PreviewHostEvent::InitFailed`]. Deactivates preview, stores the failure
    /// message, and returns `true` if the pane had been active (requiring RichEdit fallback).
    pub fn handle_init_failed(&mut self, msg: String) -> bool {
        self.failed = Some(msg);
        self.ready = false;
        self.css_height = None;
        let was_active = self.active;
        self.active = false;
        was_active
    }

    pub fn close(&mut self) {
        if let Some(mut wv) = self.host.take() {
            wv.close();
        }
        self.active = false;
        self.ready = false;
        self.css_height = None;
        self.last_push_at = None;
        self.last_pushed_raw.clear();
        self.last_pushed_streaming = false;
        self.last_sent_keys.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_pane_state_transitions_and_height_threshold() {
        let mut pane = InlinePreviewPane::new(true);
        assert!(!pane.is_active());
        assert!(!pane.is_ready_to_display());
        assert!(!pane.has_context());
        assert_eq!(
            pane.push_content("$$E=mc^2$$", false, true),
            PreviewPushStatus::Skipped
        );

        assert!(pane.handle_height_changed(120.0));
        assert_eq!(pane.css_height(), Some(120.0));
        assert!(!pane.handle_height_changed(122.0));
        assert!(pane.handle_height_changed(125.5));

        pane.set_active(true);
        pane.set_user_override(Some(true));
        assert!(pane.handle_init_failed("runtime missing".into()));
        assert!(!pane.is_active());
        assert_eq!(pane.failure_reason(), Some("runtime missing"));
        assert_eq!(pane.css_height(), None);

        pane.deactivate(true, true);
        assert_eq!(pane.user_override(), None);
    }

    #[test]
    fn prewarm_likely_false_never_wakes_suspended_host_or_creates_new_host() {
        use std::sync::Arc;

        let hub = WebViewEnvHub::new(std::env::temp_dir().join("bf-preview-pane-prewarm-test"));
        hub.set_mock_ready_for_test();
        let resolver: AssetResolver = Arc::new(|_| None);
        let pal = Palette::for_dark(true);
        let disp = DisplaySettings::default();
        let rect = RECT {
            left: 0,
            top: 0,
            right: 400,
            bottom: 200,
        };

        // 1. With no host yet, prewarm(likely = false) must never create one.
        let mut pane = InlinePreviewPane::new(true);
        pane.set_context(hub.clone(), Arc::clone(&resolver));
        pane.prewarm(HWND::default(), rect, pal.card, pal, &disp, false, |_| {});
        assert!(!pane.has_host(), "likely=false must not create a WebView2 host");

        // 2. With an existing suspended host, prewarm(likely = false) must NOT call resume().
        let mut host = hub.create_mock_host_for_test(false, true);
        host.suspend();
        assert!(host.is_suspended());
        pane.ready = true;
        pane.host = Some(host);
        assert!(pane.has_host());
        assert!(pane.is_host_ready());

        pane.prewarm(HWND::default(), rect, pal.card, pal, &disp, false, |_| {});
        assert!(
            pane.host.as_ref().is_some_and(|wv| wv.is_suspended()),
            "prewarm(likely = false) must NEVER wake a suspended WebView2 host"
        );

        // 3. When likely = true (and WebView2 runtime is present), prewarm wakes the host cleanly.
        if detect_webview2_version().is_some() {
            pane.prewarm(HWND::default(), rect, pal.card, pal, &disp, true, |_| {});
            assert!(
                pane.host.as_ref().is_some_and(|wv| !wv.is_suspended()),
                "prewarm(likely = true) should resume the existing suspended host"
            );
        }

        // 4. After hub idle reclamation closes the host, pane reports !has_host and !is_host_ready.
        pane.deactivate(true, true);
        let idle_start = hub.idle_since().expect("idle_since armed");
        let closed = hub.reclaim_idle_if_expired(idle_start + Duration::from_secs(180));
        assert_eq!(closed, 1);
        assert!(!pane.has_host());
        assert!(!pane.is_host_ready());
        assert!(!hub.is_ready());
    }
}
