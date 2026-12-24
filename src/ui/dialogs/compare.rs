//! Multi-Engine Side-by-Side Review Compare Dialog (`多引擎精翻复核对照`) — Item #7.
//! Fluent Direct2D modal dialog with collapsible source preview, secondary profile picker,
//! live streaming review polled every 40ms with latency badge, Fluent pill scrollbars,
//! clean cancellation on profile switch or close, copy, and adopt action.

use super::host::{
    draw_dropdown_pill, rect_contains, run_fluent_dialog, show_dropdown_menu, FluentDialogModel,
};
use crate::core::config::DisplaySettings;
use crate::core::diff::{render_side_by_side_diff_rich, DiffSummary};
use crate::core::markdown::{
    has_markdown_syntax, render_translation_markdown, DocFeatures, IncrementalMarkdownState,
};
use crate::core::rich_text::RichText;
use crate::platform::clipboard::copy_formatted_text;
use crate::platform::theme::{open_shell_target, scale_px};
use crate::ui::d2d::{BtnStyle, Canvas, HitBox, IconKind};
use crate::ui::palette::Palette;
use crate::ui::preview_pane::InlinePreviewPane;
use crate::ui::richedit::{RichEditBox, StreamRevealer};
use crate::ui::webview_preview::{
    is_allowed_external_url, AssetResolver, PreviewHostEvent, WebViewEnvHub,
};
use crate::ui::win32_util::drag_richedit_scroll;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{InvalidateRect, HFONT};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GetClientRect, IsWindow, IsWindowVisible, KillTimer,
    PostMessageW, SetTimer, SetWindowLongPtrW, GWLP_WNDPROC, WM_APP, WM_COMMAND, WM_NCDESTROY,
    WNDPROC,
};

const COMPARE_TIMER_ID: usize = 93;
/// 30 Hz animation cadence used ONLY while `StreamRevealer` / fade cohorts are actively
/// animating; zero `WM_TIMER` runs while idle or waiting for network TTFB.
const ANIM_INTERVAL_MS: u32 = 33;
/// Custom Win32 message posted by the background review forwarder and preview events to
/// wake the compare dialog immediately with 0% idle polling.
const WM_APP_COMPARE_WAKE: u32 = WM_APP + 0x51;
/// Synthetic `WM_COMMAND` control ID used by `compare_wake_subclass_proc` to forward
/// `WM_APP_COMPARE_WAKE` into `FluentDialogModel::on_command` cleanly.
const ID_COMPARE_WAKE_CMD: u16 = 0x7F51;

thread_local! {
    static COMPARE_WAKE_ORIG_PROCS: RefCell<HashMap<isize, isize>> = RefCell::new(HashMap::new());
}

unsafe extern "system" fn compare_wake_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let orig_proc = COMPARE_WAKE_ORIG_PROCS.with(|m| {
        m.try_borrow()
            .ok()
            .and_then(|map| map.get(&(hwnd.0 as isize)).copied())
    });
    let Some(orig_addr) = orig_proc else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    let orig: WNDPROC = Some(std::mem::transmute::<
        isize,
        unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    >(orig_addr));

    if msg == WM_NCDESTROY {
        COMPARE_WAKE_ORIG_PROCS.with(|m| {
            if let Ok(mut map) = m.try_borrow_mut() {
                map.remove(&(hwnd.0 as isize));
            }
        });
        return CallWindowProcW(orig, hwnd, msg, wparam, lparam);
    }

    if msg == WM_APP_COMPARE_WAKE {
        return CallWindowProcW(
            orig,
            hwnd,
            WM_COMMAND,
            WPARAM(ID_COMPARE_WAKE_CMD as usize),
            LPARAM(0),
        );
    }

    CallWindowProcW(orig, hwnd, msg, wparam, lparam)
}

fn install_compare_wake_subclass(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    let key = hwnd.0 as isize;
    let already = COMPARE_WAKE_ORIG_PROCS.with(|m| {
        m.try_borrow()
            .ok()
            .is_some_and(|map| map.contains_key(&key))
    });
    if already {
        return;
    }
    unsafe {
        let prev = SetWindowLongPtrW(
            hwnd,
            GWLP_WNDPROC,
            compare_wake_subclass_proc as *const () as isize,
        );
        if prev != 0 {
            COMPARE_WAKE_ORIG_PROCS.with(|m| {
                if let Ok(mut map) = m.try_borrow_mut() {
                    map.insert(key, prev);
                }
            });
        }
    }
}

/// Shared event-driven queue bridging background review updates to `PostMessageW` wakeups
/// so the compare dialog consumes 0% CPU and zero `WM_TIMER` ticks while waiting for TTFB.
struct CompareWakeChannel {
    queue: Mutex<VecDeque<CompareUpdate>>,
    wake_pending: AtomicBool,
    disconnected: AtomicBool,
    alive: AtomicBool,
}

impl CompareWakeChannel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            wake_pending: AtomicBool::new(false),
            disconnected: AtomicBool::new(false),
            alive: AtomicBool::new(true),
        })
    }

    fn post_wake_if_needed(&self, target_hwnd: isize) {
        if !self.alive.load(Ordering::Acquire) || target_hwnd == 0 {
            return;
        }
        if !self.wake_pending.swap(true, Ordering::AcqRel) {
            unsafe {
                let hwnd = HWND(target_hwnd as _);
                if IsWindow(hwnd).as_bool() {
                    let _ = PostMessageW(hwnd, WM_APP_COMPARE_WAKE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    fn push_and_wake(&self, upd: CompareUpdate, target_hwnd: isize) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut q) = self.queue.lock() {
            // Coalesce consecutive Partial snapshots while the UI thread is busy.
            if matches!(upd, CompareUpdate::Partial(_))
                && matches!(q.back(), Some(CompareUpdate::Partial(_)))
            {
                let _ = q.pop_back();
            }
            q.push_back(upd);
        }
        self.post_wake_if_needed(target_hwnd);
    }

    fn mark_disconnected_and_wake(&self, target_hwnd: isize) {
        self.disconnected.store(true, Ordering::Release);
        self.post_wake_if_needed(target_hwnd);
    }

    fn drain(&self) -> (Vec<CompareUpdate>, bool) {
        self.wake_pending.store(false, Ordering::Release);
        let items = self
            .queue
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default();
        let disc = self.disconnected.load(Ordering::Acquire);
        (items, disc)
    }

    fn shutdown(&self) {
        self.alive.store(false, Ordering::Release);
    }
}

fn spawn_compare_wake_bridge(
    worker_rx: mpsc::Receiver<CompareUpdate>,
    channel: Arc<CompareWakeChannel>,
    target_hwnd: isize,
) {
    let _ = std::thread::Builder::new()
        .name("bf-compare-wake".into())
        .spawn(move || {
            while let Ok(upd) = worker_rx.recv() {
                if !channel.alive.load(Ordering::Acquire) {
                    return;
                }
                let is_terminal = matches!(upd, CompareUpdate::Done { .. } | CompareUpdate::Error(_));
                channel.push_and_wake(upd, target_hwnd);
                if is_terminal {
                    return;
                }
            }
            channel.mark_disconnected_and_wake(target_hwnd);
        });
}

const ID_ADOPT: u32 = 1;
const ID_CLOSE: u32 = 2;
const ID_TOGGLE_SOURCE: u32 = 10;
const ID_PROFILE_PICKER: u32 = 11;
const ID_RERUN: u32 = 12;
const ID_TOGGLE_DIFF: u32 = 13;
const ID_COPY: u32 = 20;
const ID_PREVIEW: u32 = 21;

#[derive(Debug, Clone)]
pub enum CompareUpdate {
    Partial(String),
    Done { text: String, elapsed_ms: u64 },
    Error(String),
}

#[derive(Clone, Copy)]
enum CompareDrag {
    Source,
    Primary,
    Review,
}

type ReviewRunner = Box<dyn Fn(String, Arc<AtomicBool>, mpsc::Sender<CompareUpdate>)>;

struct CompareModel {
    hwnd: HWND,
    dpi: u32,
    palette: Palette,
    display: DisplaySettings,
    source_flat: String,
    source_chars: usize,
    source_expanded: bool,
    primary_label: String,
    primary_text: String,
    primary_chars: usize,
    profiles: Vec<String>,
    selected_profile: usize,
    review_text: String,
    primary_doc_features: DocFeatures,
    review_md_state: IncrementalMarkdownState,
    review_doc_features: DocFeatures,
    show_diff: bool,
    diff_summary: Option<DiffSummary>,
    running: bool,
    started_at: Option<Instant>,
    elapsed_ms: Option<u64>,
    error_msg: Option<String>,
    active_cancel: Option<Arc<AtomicBool>>,
    wake_channel: Option<Arc<CompareWakeChannel>>,
    anim_timer_active: bool,
    run_review: ReviewRunner,
    source_box: RichEditBox,
    primary_box: RichEditBox,
    review_box: RichEditBox,
    review_revealer: StreamRevealer,
    preview_pane: InlinePreviewPane,
    preview_events: Rc<RefCell<Vec<PreviewHostEvent>>>,
    last_timer_tick: Option<Instant>,
    last_painted_tenths: Option<u64>,
    source_track: Option<D2D_RECT_F>,
    primary_track: Option<D2D_RECT_F>,
    review_track: Option<D2D_RECT_F>,
    source_card: D2D_RECT_F,
    left_card: D2D_RECT_F,
    right_card: D2D_RECT_F,
    active_drag: Option<CompareDrag>,
    status: String,
    status_is_error: bool,
    out: Rc<RefCell<Option<String>>>,
}

impl Drop for CompareModel {
    fn drop(&mut self) {
        self.preview_pane.close();
        if let Some(cancel) = self.active_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(ch) = self.wake_channel.take() {
            ch.shutdown();
        }
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(self.hwnd, COMPARE_TIMER_ID);
            }
        }
    }
}

impl CompareModel {
    fn current_profile(&self) -> Option<&str> {
        self.profiles.get(self.selected_profile).map(|s| s.as_str())
    }

    fn preview_source_text(&self) -> &str {
        if !self.review_text.trim().is_empty() && self.error_msg.is_none() {
            self.review_text.as_str()
        } else {
            self.primary_text.as_str()
        }
    }

    fn preview_should_display(&self) -> bool {
        self.preview_pane.is_ready_to_display()
            && !self.hwnd.0.is_null()
            && unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    fn toggle_inline_preview(&mut self, hwnd: HWND) {
        if self.preview_pane.is_active() {
            self.preview_pane.deactivate(false, true);
            self.review_box.set_visible(true);
            self.status = "已切回原生译文视图。".into();
            self.status_is_error = false;
            return;
        }
        let raw = self.preview_source_text().to_string();
        if raw.trim().is_empty() {
            return;
        }
        if !self.preview_pane.can_activate() {
            self.status = "未检测到 Edge WebView2 运行时，当前使用内置基础渲染。".into();
            self.status_is_error = false;
            return;
        }
        let default_bounds = self.review_pane_rect(hwnd, self.dpi);
        let events_q = Rc::clone(&self.preview_events);
        let notify_hwnd = hwnd;
        self.preview_pane.set_active(true);
        if let Err(err) = self.preview_pane.ensure_host(
            hwnd,
            default_bounds,
            self.palette.card_result,
            self.palette,
            &self.display,
            move |ev| {
                if let Ok(mut q) = events_q.try_borrow_mut() {
                    q.push(ev);
                }
                unsafe {
                    if IsWindow(notify_hwnd).as_bool() {
                        let _ = PostMessageW(notify_hwnd, WM_APP_COMPARE_WAKE, WPARAM(0), LPARAM(0));
                        let _ = InvalidateRect(notify_hwnd, None, false);
                    }
                }
            },
        ) {
            self.preview_pane.deactivate(false, true);
            self.review_box.set_visible(true);
            self.status = err;
            self.status_is_error = false;
            return;
        }
        self.preview_pane
            .sync_theme(self.palette, &self.display, self.palette.card_result);
        let _ = self.preview_pane.push_content(&raw, self.running, true);
        if self.preview_pane.is_host_ready() {
            self.preview_pane.resume();
        }
        self.layout_children(hwnd, self.dpi);
    }

    fn drain_preview_events(&mut self, hwnd: HWND) -> bool {
        let events: Vec<PreviewHostEvent> = self
            .preview_events
            .try_borrow_mut()
            .ok()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        if events.is_empty() {
            return false;
        }
        let mut need_repaint = false;
        for ev in events {
            match ev {
                PreviewHostEvent::Ready => {
                    let parent_vis =
                        !hwnd.0.is_null() && unsafe { IsWindowVisible(hwnd).as_bool() };
                    if self.preview_pane.handle_ready(parent_vis, false) {
                        self.preview_pane.sync_theme(
                            self.palette,
                            &self.display,
                            self.palette.card_result,
                        );
                        let raw = self.preview_source_text().to_string();
                        let _ = self.preview_pane.push_content(&raw, self.running, true);
                        self.layout_children(hwnd, self.dpi);
                        need_repaint = true;
                    }
                }
                PreviewHostEvent::InitFailed(msg) => {
                    if self.preview_pane.handle_init_failed(msg.clone()) {
                        self.review_box.set_visible(true);
                        self.layout_children(hwnd, self.dpi);
                        self.status = msg;
                        self.status_is_error = false;
                        need_repaint = true;
                    }
                }
                PreviewHostEvent::CopyText(text) => {
                    match copy_formatted_text(hwnd, &RichText::plain(&text)) {
                        Ok(()) => {
                            self.status = "已复制预览内容到剪贴板。".into();
                            self.status_is_error = false;
                        }
                        Err(e) => {
                            self.status = e;
                            self.status_is_error = true;
                        }
                    }
                    need_repaint = true;
                }
                PreviewHostEvent::OpenExternalUrl(url) => {
                    if is_allowed_external_url(&url) {
                        let _ = open_shell_target(&url);
                    }
                }
                PreviewHostEvent::EscapePressed => {
                    if self.preview_pane.is_active() {
                        self.preview_pane.deactivate(false, true);
                        self.review_box.set_visible(true);
                        unsafe {
                            let _ = SetFocus(hwnd);
                        }
                        self.status = "已切回源码视图。".into();
                        self.status_is_error = false;
                        need_repaint = true;
                    }
                }
                PreviewHostEvent::HeightChanged(_) | PreviewHostEvent::SubmitShortcut => {}
            }
        }
        need_repaint
    }

    fn review_pane_rect(&self, hwnd: HWND, dpi: u32) -> RECT {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        let body_top = if self.source_expanded {
            px(198)
        } else {
            px(114)
        };
        let body_bot = ch - px(74);
        let gap = px(16);
        let card_w = ((cw - px(48) - gap) / 2).max(180);
        let box_y = body_top + px(52);
        let box_h = (body_bot - box_y - px(14)).max(80);
        let right_x = px(24) + card_w + gap + px(18);
        let right_w = (cw - px(24) - right_x - px(18)).max(120);
        RECT {
            left: right_x,
            top: box_y,
            right: right_x + right_w,
            bottom: box_y + box_h,
        }
    }

    fn layout_children(&mut self, hwnd: HWND, dpi: u32) {
        let px = |v| scale_px(v, dpi);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;

        if self.source_expanded {
            let sx = px(42);
            let sy = px(62 + 48);
            let sw = (cw - px(84)).max(160);
            let sh = px(64);
            self.source_box.set_bounds(sx, sy, sw, sh);
        }

        let body_top = if self.source_expanded {
            px(198)
        } else {
            px(114)
        };
        let body_bot = ch - px(74);
        let gap = px(16);
        let card_w = ((cw - px(48) - gap) / 2).max(180);
        let box_y = body_top + px(52);
        let box_h = (body_bot - box_y - px(14)).max(80);
        let left_x = px(24) + px(18);
        let right_x = px(24) + card_w + gap + px(18);
        let left_w = (card_w - px(36)).max(120);
        let right_w = (cw - px(24) - right_x - px(18)).max(120);

        self.primary_box.set_bounds(left_x, box_y, left_w, box_h);
        self.review_box.set_bounds(right_x, box_y, right_w, box_h);
        let review_rect = RECT {
            left: right_x,
            top: box_y,
            right: right_x + right_w,
            bottom: box_y + box_h,
        };
        let show_preview = self.preview_should_display();
        self.preview_pane
            .set_bounds_and_visible(review_rect, show_preview);
        self.review_box.set_visible(!show_preview);
    }

    fn sync_anim_timer(&mut self, hwnd: HWND) {
        let need_anim = self.review_revealer.has_pending() || self.review_box.has_active_fade();
        if need_anim && !self.anim_timer_active {
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = SetTimer(hwnd, COMPARE_TIMER_ID, ANIM_INTERVAL_MS, None);
                }
                self.anim_timer_active = true;
                self.last_timer_tick = Some(Instant::now());
            }
        } else if !need_anim && self.anim_timer_active {
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = KillTimer(hwnd, COMPARE_TIMER_ID);
                }
            }
            self.anim_timer_active = false;
        }
    }

    fn cancel_active(&mut self, hwnd: HWND) {
        if let Some(cancel) = self.active_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(ch) = self.wake_channel.take() {
            ch.shutdown();
        }
        self.running = false;
        self.last_painted_tenths = None;
        self.anim_timer_active = false;
        if !hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(hwnd, COMPARE_TIMER_ID);
            }
        }
    }

    fn start_review(&mut self, hwnd: HWND) {
        self.cancel_active(hwnd);
        if self.preview_pane.is_active() {
            self.preview_pane.deactivate(false, true);
            self.review_box.set_visible(true);
        }
        let Some(profile) = self.current_profile().map(|s| s.to_string()) else {
            self.error_msg = Some("暂无可用的复核配置。".into());
            self.review_text.clear();
            self.review_md_state.reset();
            self.review_doc_features = DocFeatures::NONE;
            self.review_box
                .set_plain("暂无可用复核配置，请先在设置中配置云端或本地引擎。");
            self.status = "暂无可用复核配置。".into();
            self.status_is_error = true;
            return;
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, worker_rx) = mpsc::channel();
        let wake_channel = CompareWakeChannel::new();
        self.running = true;
        self.started_at = Some(Instant::now());
        self.elapsed_ms = None;
        self.error_msg = None;
        self.review_text.clear();
        self.review_md_state.reset();
        self.review_doc_features = DocFeatures::NONE;
        self.diff_summary = None;
        self.primary_box
            .set_rich_text(&render_compare_clean(&self.primary_text, false));
        self.review_revealer.reset();
        self.review_box.clear_fade();
        self.last_timer_tick = Some(Instant::now());
        self.last_painted_tenths = None;
        self.review_box
            .set_plain(&format!("正在使用「{profile}」精翻复核…"));
        self.status = format!("正在向「{profile}」请求复核译文…");
        self.status_is_error = false;
        self.active_cancel = Some(Arc::clone(&cancel));
        self.wake_channel = Some(Arc::clone(&wake_channel));

        // Event-driven wakeup via PostMessageW(WM_APP_COMPARE_WAKE): zero 16ms WM_TIMER
        // polling while waiting for network TTFB or idle.
        spawn_compare_wake_bridge(worker_rx, wake_channel, hwnd.0 as isize);
        (self.run_review)(profile, cancel, tx);
    }

    fn apply_diff_mode_to_panes(&mut self) {
        let has_valid_review =
            !self.running && !self.review_text.trim().is_empty() && self.error_msg.is_none();
        if !has_valid_review {
            self.primary_box
                .set_rich_text(&render_compare_clean(&self.primary_text, false));
            return;
        }
        if self.show_diff {
            let (left_rt, right_rt, summary) =
                render_side_by_side_diff_rich(&self.primary_text, &self.review_text);
            self.diff_summary = Some(summary);
            self.primary_box.set_rich_text(&left_rt);
            self.review_box.set_rich_text(&right_rt);
        } else {
            self.primary_box
                .set_rich_text(&render_compare_clean(&self.primary_text, false));
            self.review_box
                .set_rich_text(&render_compare_clean(&self.review_text, false));
        }
    }

    fn apply_drag(&mut self, which: CompareDrag, y: f32) -> bool {
        let (track, box_ref) = match which {
            CompareDrag::Source => (self.source_track, &self.source_box),
            CompareDrag::Primary => (self.primary_track, &self.primary_box),
            CompareDrag::Review => (self.review_track, &self.review_box),
        };
        drag_richedit_scroll(track, y, box_ref)
    }

    fn process_updates_and_anim(&mut self, hwnd: HWND, from_wake: bool) -> bool {
        let preview_changed = self.drain_preview_events(hwnd);
        let now = Instant::now();
        let dt = self
            .last_timer_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(0.033)
            .clamp(0.004, 0.05);
        self.last_timer_tick = Some(now);

        let mut latest_partial: Option<String> = None;
        let mut finished: Option<Result<(String, u64), String>> = None;
        let mut disconnected = false;

        if let Some(ref ch) = self.wake_channel {
            let (items, disc) = ch.drain();
            disconnected = disc;
            for upd in items {
                match upd {
                    CompareUpdate::Partial(txt) => {
                        latest_partial = Some(txt);
                    }
                    CompareUpdate::Done { text, elapsed_ms } => {
                        finished = Some(Ok((text, elapsed_ms)));
                        break;
                    }
                    CompareUpdate::Error(err) => {
                        finished = Some(Err(err));
                        break;
                    }
                }
            }
        }

        if let Some(res) = finished {
            if let Some(ch) = self.wake_channel.take() {
                ch.shutdown();
            }
            self.active_cancel = None;
            self.running = false;
            match res {
                Ok((text, elapsed_ms)) => {
                    let was_streaming = self.review_revealer.is_active();
                    if !was_streaming {
                        self.review_box.clear_fade();
                        self.review_box.set_plain("");
                    }
                    self.review_text = text;
                    self.elapsed_ms = Some(elapsed_ms);
                    self.error_msg = None;
                    let (rendered_clean, feats) =
                        self.review_md_state.update(&self.review_text, false);
                    self.review_doc_features = feats;
                    let (left_diff, right_diff, summary) =
                        render_side_by_side_diff_rich(&self.primary_text, &self.review_text);
                    self.diff_summary = Some(summary);
                    let rt = if self.show_diff {
                        self.primary_box.set_rich_text(&left_diff);
                        right_diff
                    } else {
                        self.primary_box
                            .set_rich_text(&render_compare_clean(&self.primary_text, false));
                        rendered_clean
                    };
                    self.review_revealer.finish(&rt);
                    self.review_box
                        .set_rich_text_animated(&rt, if was_streaming { 14.0 } else { 10.0 }, false);
                    if self.preview_pane.is_active() {
                        let _ = self.preview_pane.push_content(&self.review_text, false, true);
                    }
                    let rev_chars = self.review_text.chars().count();
                    self.status = format!(
                        "复核完成（{} 字，耗时 {}），可对比后点击「采用复核译文」。",
                        rev_chars,
                        format_latency(elapsed_ms)
                    );
                    self.status_is_error = false;
                }
                Err(err) => {
                    self.review_revealer.reset();
                    self.review_box.clear_fade();
                    self.review_md_state.reset();
                    self.review_doc_features = DocFeatures::NONE;
                    if self.preview_pane.is_active() {
                        self.preview_pane.deactivate(false, true);
                        self.review_box.set_visible(true);
                    }
                    self.diff_summary = None;
                    self.primary_box
                        .set_rich_text(&render_compare_clean(&self.primary_text, false));
                    self.error_msg = Some(err.clone());
                    self.review_box.set_plain(&format!("复核失败：{err}"));
                    self.status = format!("复核失败：{err}");
                    self.status_is_error = true;
                }
            }
            self.sync_anim_timer(hwnd);
            return true;
        }

        let prev_has_review = !self.review_text.trim().is_empty() && self.error_msg.is_none();

        if let Some(partial) = latest_partial {
            if !self.review_revealer.is_active() {
                self.review_box.clear_fade();
                self.review_box.set_plain("");
            }
            self.review_text = partial;
            let (rendered_partial, feats) = self.review_md_state.update(&self.review_text, true);
            self.review_doc_features = feats;
            self.review_revealer.push_partial(&rendered_partial);
            if self.preview_pane.is_active() {
                let _ = self.preview_pane.push_content(&self.review_text, true, false);
            }
        }

        let mut revealed_more = false;
        let _fading = if self.review_revealer.has_pending() {
            if let Some(delta) = self.review_revealer.advance_delta(dt) {
                revealed_more = true;
                self.review_box.apply_reveal_delta(delta, true, true)
            } else {
                self.review_box.tick_fade()
            }
        } else {
            self.review_box.tick_fade()
        };
        let cur_has_review = !self.review_text.trim().is_empty() && self.error_msg.is_none();
        let state_changed = cur_has_review != prev_has_review;

        if disconnected && self.running {
            if let Some(ch) = self.wake_channel.take() {
                ch.shutdown();
            }
            self.active_cancel = None;
            self.running = false;
            self.last_painted_tenths = None;
            if self.review_text.trim().is_empty() {
                self.review_revealer.reset();
                self.review_box.clear_fade();
                self.review_md_state.reset();
                self.review_doc_features = DocFeatures::NONE;
                if self.preview_pane.is_active() {
                    self.preview_pane.deactivate(false, true);
                    self.review_box.set_visible(true);
                }
                self.diff_summary = None;
                self.primary_box
                    .set_rich_text(&render_compare_clean(&self.primary_text, false));
                let msg = "复核任务意外中断，请点击「重新复核」重试。".to_string();
                self.error_msg = Some(msg.clone());
                self.review_box.set_plain(&msg);
                self.status = msg;
                self.status_is_error = true;
            } else {
                let (rendered_clean, feats) =
                    self.review_md_state.update(&self.review_text, false);
                self.review_doc_features = feats;
                let (left_diff, right_diff, summary) =
                    render_side_by_side_diff_rich(&self.primary_text, &self.review_text);
                self.diff_summary = Some(summary);
                let rt = if self.show_diff {
                    self.primary_box.set_rich_text(&left_diff);
                    right_diff
                } else {
                    self.primary_box
                        .set_rich_text(&render_compare_clean(&self.primary_text, false));
                    rendered_clean
                };
                self.review_revealer.finish(&rt);
                self.review_box.set_rich_text_animated(&rt, 12.0, false);
                if self.preview_pane.is_active() {
                    let _ = self.preview_pane.push_content(&self.review_text, false, true);
                }
                let ms = self
                    .started_at
                    .map(|t| t.elapsed().as_millis() as u64)
                    .unwrap_or(0);
                self.elapsed_ms = Some(ms);
                self.status = format!("复核已结束（耗时 {}）。", format_latency(ms));
                self.status_is_error = false;
            }
            self.sync_anim_timer(hwnd);
            return true;
        }

        self.sync_anim_timer(hwnd);
        let elapsed_ms = self.started_at.map(|t| t.elapsed().as_millis() as u64);
        let (need_repaint, next_tenths) = should_repaint_compare_tick(
            self.running,
            elapsed_ms,
            self.last_painted_tenths,
            revealed_more || preview_changed || from_wake,
            state_changed,
        );
        if need_repaint {
            self.last_painted_tenths = next_tenths;
        }
        need_repaint || preview_changed
    }
}

fn format_latency(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.2} s", ms as f64 / 1000.0)
    } else {
        format!("{ms} ms")
    }
}

fn render_compare_clean(text: &str, streaming: bool) -> RichText {
    if has_markdown_syntax(text)
        || (streaming
            && (text.contains("```")
                || text.contains("**")
                || text.contains('`')
                || text.contains('$')
                || text.contains("\\[")
                || text.contains("\\(")))
    {
        render_translation_markdown(text, streaming)
    } else {
        RichText::plain(text)
    }
}

fn format_diff_summary_pill(summary: DiffSummary) -> String {
    if summary.identical {
        "两版译文完全一致".into()
    } else if summary.added_tokens == 0 && summary.deleted_tokens == 0 {
        "差异：仅空白/排版微调".into()
    } else {
        format!(
            "差异：+{} 处新增 · -{} 处删改",
            summary.added_tokens, summary.deleted_tokens
        )
    }
}

fn should_repaint_compare_tick(
    running: bool,
    elapsed_ms: Option<u64>,
    last_painted_tenths: Option<u64>,
    revealed_more: bool,
    state_changed: bool,
) -> (bool, Option<u64>) {
    let cur_tenths = if running {
        elapsed_ms.map(|ms| ms / 100)
    } else {
        None
    };
    let tenth_changed = running && cur_tenths != last_painted_tenths;
    let next_tenths = if running { cur_tenths } else { None };
    (tenth_changed || revealed_more || state_changed, next_tenths)
}

impl FluentDialogModel for CompareModel {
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
        let pad_x = 24.0 * sc;
        let hairline_rgb = if pal.dark { 0xFFFFFF } else { 0x000000 };
        let hairline_alpha = if pal.dark { 0.075 } else { 0.065 };

        // --- Header Strip: Title + Profile Selector + Diff Toggle + Rerun Button ---
        let rerun_r = D2D_RECT_F {
            left: w - pad_x - 102.0 * sc,
            top: 16.0 * sc,
            right: w - pad_x,
            bottom: 50.0 * sc,
        };
        let diff_r = D2D_RECT_F {
            left: rerun_r.left - 10.0 * sc - 104.0 * sc,
            top: 16.0 * sc,
            right: rerun_r.left - 10.0 * sc,
            bottom: 50.0 * sc,
        };
        let prof_w = 248.0 * sc;
        let prof_r = D2D_RECT_F {
            left: (diff_r.left - 10.0 * sc - prof_w).max(200.0 * sc),
            top: 16.0 * sc,
            right: diff_r.left - 10.0 * sc,
            bottom: 50.0 * sc,
        };
        c.draw_text(
            "多引擎精翻复核对照",
            D2D_RECT_F {
                left: pad_x,
                top: 16.0 * sc,
                right: (prof_r.left - 14.0 * sc).max(160.0 * sc),
                bottom: 50.0 * sc,
            },
            16.0 * sc,
            2,
            0,
            pal.ink,
            false,
        );

        let has_profiles = !self.profiles.is_empty();
        let prof_label = match self.current_profile() {
            Some(p) => format!("复核配置：{p}"),
            None => "复核配置：暂无可用配置".into(),
        };
        draw_dropdown_pill(
            c,
            prof_r,
            &prof_label,
            has_profiles && hover == Some(ID_PROFILE_PICKER),
            has_profiles && pressed == Some(ID_PROFILE_PICKER),
            sc,
            &pal,
        );
        hits.push(HitBox {
            id: ID_PROFILE_PICKER,
            rect: prof_r,
            enabled: has_profiles,
        });

        c.draw_pill_button(
            diff_r,
            "差异高亮",
            Some(if self.show_diff {
                IconKind::Eye
            } else {
                IconKind::EyeOff
            }),
            if self.show_diff {
                BtnStyle::SoftAccent
            } else {
                BtnStyle::Secondary
            },
            hover == Some(ID_TOGGLE_DIFF),
            pressed == Some(ID_TOGGLE_DIFF),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: ID_TOGGLE_DIFF,
            rect: diff_r,
            enabled: true,
        });

        c.draw_pill_button(
            rerun_r,
            "重新复核",
            Some(IconKind::Reload),
            BtnStyle::SoftAccent,
            hover == Some(ID_RERUN),
            pressed == Some(ID_RERUN),
            !has_profiles,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: ID_RERUN,
            rect: rerun_r,
            enabled: has_profiles,
        });

        // --- Compact Collapsible Source Preview Strip ---
        let src_h = if self.source_expanded {
            124.0 * sc
        } else {
            40.0 * sc
        };
        let src_card = D2D_RECT_F {
            left: pad_x,
            top: 62.0 * sc,
            right: w - pad_x,
            bottom: 62.0 * sc + src_h,
        };
        self.source_card = src_card;
        c.draw_card(src_card, 12.0 * sc, pal.card, pal.border, pal.dark);

        let tag_r = D2D_RECT_F {
            left: src_card.left + 16.0 * sc,
            top: src_card.top + 9.0 * sc,
            right: src_card.left + 58.0 * sc,
            bottom: src_card.top + 31.0 * sc,
        };
        c.fill_round_rect(tag_r, 11.0 * sc, pal.subtle, 1.0);
        c.draw_text("原文", tag_r, 11.0 * sc, 1, 1, pal.muted, false);

        let toggle_r = D2D_RECT_F {
            left: src_card.right - 12.0 * sc - 90.0 * sc,
            top: src_card.top + 7.0 * sc,
            right: src_card.right - 12.0 * sc,
            bottom: src_card.top + 33.0 * sc,
        };
        c.draw_pill_button(
            toggle_r,
            if self.source_expanded {
                "收起原文 ▴"
            } else {
                "展开原文 ▾"
            },
            None,
            BtnStyle::Borderless,
            hover == Some(ID_TOGGLE_SOURCE),
            pressed == Some(ID_TOGGLE_SOURCE),
            false,
            dpi,
            &pal,
        );
        hits.push(HitBox {
            id: ID_TOGGLE_SOURCE,
            rect: toggle_r,
            enabled: true,
        });

        if !self.source_expanded {
            self.source_track = None;
            c.draw_text(
                &self.source_flat,
                D2D_RECT_F {
                    left: tag_r.right + 12.0 * sc,
                    top: src_card.top + 4.0 * sc,
                    right: toggle_r.left - 12.0 * sc,
                    bottom: src_card.bottom - 4.0 * sc,
                },
                11.5 * sc,
                0,
                0,
                pal.muted,
                false,
            );
        } else {
            c.draw_text(
                &format!("共 {} 字", self.source_chars),
                D2D_RECT_F {
                    left: tag_r.right + 12.0 * sc,
                    top: src_card.top + 9.0 * sc,
                    right: toggle_r.left - 12.0 * sc,
                    bottom: src_card.top + 31.0 * sc,
                },
                11.0 * sc,
                0,
                0,
                pal.muted,
                false,
            );
            c.draw_line(
                src_card.left + 16.0 * sc,
                src_card.top + 38.0 * sc,
                src_card.right - 16.0 * sc,
                src_card.top + 38.0 * sc,
                hairline_rgb,
                hairline_alpha,
                1.0,
            );
            if let Some(ss) = self.source_box.scroll_state() {
                let tr = D2D_RECT_F {
                    left: src_card.right - 11.0 * sc,
                    top: src_card.top + 44.0 * sc,
                    right: src_card.right - 3.0 * sc,
                    bottom: src_card.bottom - 10.0 * sc,
                };
                self.source_track = Some(tr);
                c.draw_fluent_scrollbar(
                    tr,
                    ss.ratio_top,
                    ss.ratio_size,
                    false,
                    matches!(self.active_drag, Some(CompareDrag::Source)),
                    sc,
                    &pal,
                );
            } else {
                self.source_track = None;
            }
        }

        // --- Side-by-Side Dual Fluent Cards ---
        let body_top = if self.source_expanded {
            198.0 * sc
        } else {
            114.0 * sc
        };
        let body_bot = h - 74.0 * sc;
        let gap = 16.0 * sc;
        let card_w = (w - pad_x * 2.0 - gap) * 0.5;
        let left_card = D2D_RECT_F {
            left: pad_x,
            top: body_top,
            right: pad_x + card_w,
            bottom: body_bot,
        };
        let right_card = D2D_RECT_F {
            left: left_card.right + gap,
            top: body_top,
            right: w - pad_x,
            bottom: body_bot,
        };
        self.left_card = left_card;
        self.right_card = right_card;

        // Left card: Primary translation
        c.draw_card(left_card, 14.0 * sc, pal.card, pal.border, pal.dark);
        let p_badge = D2D_RECT_F {
            left: left_card.right - 16.0 * sc - 64.0 * sc,
            top: left_card.top + 9.0 * sc,
            right: left_card.right - 16.0 * sc,
            bottom: left_card.top + 31.0 * sc,
        };
        c.fill_round_rect(p_badge, 11.0 * sc, pal.subtle, 1.0);
        c.draw_text(
            &format!("{} 字", self.primary_chars),
            p_badge,
            10.5 * sc,
            0,
            1,
            pal.muted,
            false,
        );
        c.draw_text(
            &format!("主译文 · {}", self.primary_label),
            D2D_RECT_F {
                left: left_card.left + 18.0 * sc,
                top: left_card.top + 8.0 * sc,
                right: p_badge.left - 10.0 * sc,
                bottom: left_card.top + 34.0 * sc,
            },
            12.5 * sc,
            1,
            0,
            pal.ink,
            false,
        );
        c.draw_line(
            left_card.left + 16.0 * sc,
            left_card.top + 40.0 * sc,
            left_card.right - 16.0 * sc,
            left_card.top + 40.0 * sc,
            hairline_rgb,
            hairline_alpha,
            1.0,
        );
        if let Some(ss) = self.primary_box.scroll_state() {
            let tr = D2D_RECT_F {
                left: left_card.right - 11.0 * sc,
                top: left_card.top + 48.0 * sc,
                right: left_card.right - 3.0 * sc,
                bottom: left_card.bottom - 12.0 * sc,
            };
            self.primary_track = Some(tr);
            c.draw_fluent_scrollbar(
                tr,
                ss.ratio_top,
                ss.ratio_size,
                false,
                matches!(self.active_drag, Some(CompareDrag::Primary)),
                sc,
                &pal,
            );
        } else {
            self.primary_track = None;
        }

        // Right card: Secondary review translation
        let review_border = if self.error_msg.is_some() {
            pal.error
        } else {
            pal.border
        };
        c.draw_card(right_card, 14.0 * sc, pal.card_result, review_border, pal.dark);

        let (lat_txt, lat_bg, lat_fg) = if self.running {
            let ms = self
                .started_at
                .map(|t| t.elapsed().as_millis() as u64)
                .unwrap_or(0);
            let tenths = ms / 100;
            self.last_painted_tenths = Some(tenths);
            (
                format!("复核中 · {}.{}s", tenths / 10, tenths % 10),
                pal.accent_soft,
                pal.accent_text,
            )
        } else if self.error_msg.is_some() {
            (
                "复核失败".into(),
                if pal.dark { 0x3B1D24 } else { 0xFEE2E2 },
                pal.error,
            )
        } else if let Some(ms) = self.elapsed_ms {
            (
                format!("耗时 {}", format_latency(ms)),
                if pal.dark { 0x163327 } else { 0xDCFCE7 },
                pal.success,
            )
        } else {
            ("就绪".into(), pal.subtle, pal.muted)
        };
        let lat_w = (lat_txt.chars().count() as f32 * 8.5 + 24.0).clamp(64.0, 148.0) * sc;
        let lat_badge = D2D_RECT_F {
            left: right_card.right - 16.0 * sc - lat_w,
            top: right_card.top + 9.0 * sc,
            right: right_card.right - 16.0 * sc,
            bottom: right_card.top + 31.0 * sc,
        };
        c.fill_round_rect(lat_badge, 11.0 * sc, lat_bg, 1.0);
        c.draw_text(&lat_txt, lat_badge, 10.5 * sc, 1, 1, lat_fg, false);

        let rev_name = self.current_profile().unwrap_or("未选择");
        c.draw_text(
            &format!("精翻复核 · {rev_name}"),
            D2D_RECT_F {
                left: right_card.left + 18.0 * sc,
                top: right_card.top + 8.0 * sc,
                right: lat_badge.left - 10.0 * sc,
                bottom: right_card.top + 34.0 * sc,
            },
            12.5 * sc,
            1,
            0,
            pal.accent_text,
            false,
        );
        c.draw_line(
            right_card.left + 16.0 * sc,
            right_card.top + 40.0 * sc,
            right_card.right - 16.0 * sc,
            right_card.top + 40.0 * sc,
            hairline_rgb,
            hairline_alpha,
            1.0,
        );
        if !self.preview_should_display() {
            if let Some(ss) = self.review_box.scroll_state() {
                let tr = D2D_RECT_F {
                    left: right_card.right - 11.0 * sc,
                    top: right_card.top + 48.0 * sc,
                    right: right_card.right - 3.0 * sc,
                    bottom: right_card.bottom - 12.0 * sc,
                };
                self.review_track = Some(tr);
                c.draw_fluent_scrollbar(
                    tr,
                    ss.ratio_top,
                    ss.ratio_size,
                    false,
                    matches!(self.active_drag, Some(CompareDrag::Review)),
                    sc,
                    &pal,
                );
            } else {
                self.review_track = None;
            }
        } else {
            self.review_track = None;
        }

        // --- Footer Bar ---
        let by = h - 52.0 * sc;
        let bh = 34.0 * sc;
        let has_review = !self.review_text.trim().is_empty() && self.error_msg.is_none();
        let can_adopt = has_review && !self.running;

        let b_close = D2D_RECT_F {
            left: w - pad_x - 78.0 * sc,
            top: by,
            right: w - pad_x,
            bottom: by + bh,
        };
        let b_adopt = D2D_RECT_F {
            left: b_close.left - 10.0 * sc - 122.0 * sc,
            top: by,
            right: b_close.left - 10.0 * sc,
            bottom: by + bh,
        };
        let b_copy = D2D_RECT_F {
            left: b_adopt.left - 10.0 * sc - 128.0 * sc,
            top: by,
            right: b_adopt.left - 10.0 * sc,
            bottom: by + bh,
        };
        let can_preview = has_review || !self.primary_text.trim().is_empty();
        let preview_rich = if has_review {
            self.review_doc_features.has_rich_preview()
        } else {
            can_preview && self.primary_doc_features.has_rich_preview()
        };
        let b_preview = D2D_RECT_F {
            left: b_copy.left - 10.0 * sc - 76.0 * sc,
            top: by,
            right: b_copy.left - 10.0 * sc,
            bottom: by + bh,
        };

        let mut status_left = pad_x;
        let status_right = (b_preview.left - 14.0 * sc).max(160.0 * sc);
        if let Some(summary) = self.diff_summary {
            if !self.running && self.error_msg.is_none() {
                let badge_txt = format_diff_summary_pill(summary);
                let max_badge_w = (status_right - pad_x).min(248.0 * sc).max(120.0 * sc);
                let est_w = (badge_txt.chars().count() as f32 * 9.5 + 24.0) * sc;
                let badge_w = est_w.clamp(124.0 * sc, max_badge_w);
                let badge_r = D2D_RECT_F {
                    left: pad_x,
                    top: by + 4.0 * sc,
                    right: pad_x + badge_w,
                    bottom: by + bh - 4.0 * sc,
                };
                let (badge_bg, badge_fg) = if summary.identical {
                    (if pal.dark { 0x163327 } else { 0xDCFCE7 }, pal.success)
                } else if self.show_diff {
                    (pal.accent_soft, pal.accent_text)
                } else {
                    (pal.subtle, pal.muted)
                };
                c.fill_round_rect(badge_r, 13.0 * sc, badge_bg, 1.0);
                c.draw_text(&badge_txt, badge_r, 10.5 * sc, 1, 1, badge_fg, false);
                status_left = badge_r.right + 10.0 * sc;
            }
        }

        if status_right > status_left + 40.0 * sc {
            c.draw_text(
                &self.status,
                D2D_RECT_F {
                    left: status_left,
                    top: by,
                    right: status_right,
                    bottom: by + bh,
                },
                11.5 * sc,
                0,
                0,
                if self.status_is_error {
                    pal.error
                } else {
                    pal.muted
                },
                false,
            );
        }

        let preview_active = self.preview_pane.is_active();
        c.draw_pill_button(
            b_preview,
            if preview_active { "源码" } else { "预览" },
            Some(IconKind::Eye),
            if preview_active || preview_rich {
                BtnStyle::SoftAccent
            } else {
                BtnStyle::Secondary
            },
            hover == Some(ID_PREVIEW),
            pressed == Some(ID_PREVIEW),
            !can_preview && !preview_active,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            b_copy,
            "复制复核译文",
            Some(IconKind::Copy),
            BtnStyle::Secondary,
            hover == Some(ID_COPY),
            pressed == Some(ID_COPY),
            !has_review,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            b_adopt,
            "采用复核译文",
            None,
            BtnStyle::Primary,
            hover == Some(ID_ADOPT),
            pressed == Some(ID_ADOPT),
            !can_adopt,
            dpi,
            &pal,
        );
        c.draw_pill_button(
            b_close,
            "关闭",
            None,
            BtnStyle::Secondary,
            hover == Some(ID_CLOSE),
            pressed == Some(ID_CLOSE),
            false,
            dpi,
            &pal,
        );

        hits.push(HitBox {
            id: ID_PREVIEW,
            rect: b_preview,
            enabled: can_preview || preview_active,
        });
        hits.push(HitBox {
            id: ID_COPY,
            rect: b_copy,
            enabled: has_review,
        });
        hits.push(HitBox {
            id: ID_ADOPT,
            rect: b_adopt,
            enabled: can_adopt,
        });
        hits.push(HitBox {
            id: ID_CLOSE,
            rect: b_close,
            enabled: true,
        });
    }

    fn on_click(&mut self, hwnd: HWND, id: u32, anchor: D2D_RECT_F, _y: f32) -> bool {
        match id {
            ID_TOGGLE_SOURCE => {
                self.source_expanded = !self.source_expanded;
                self.source_box.set_visible(self.source_expanded);
                self.layout_children(hwnd, self.dpi);
                false
            }
            ID_PROFILE_PICKER => {
                let items: Vec<(String, bool)> = self
                    .profiles
                    .iter()
                    .enumerate()
                    .map(|(i, name)| (name.clone(), i == self.selected_profile))
                    .collect();
                if let Some(idx) = show_dropdown_menu(hwnd, anchor, &items) {
                    if idx != self.selected_profile {
                        self.selected_profile = idx;
                        self.start_review(hwnd);
                    }
                }
                false
            }
            ID_RERUN => {
                self.start_review(hwnd);
                false
            }
            ID_TOGGLE_DIFF => {
                self.show_diff = !self.show_diff;
                if self.running {
                    self.status = if self.show_diff {
                        "已开启差异高亮，复核完成后自动标注差异。".into()
                    } else {
                        "已关闭差异高亮，将显示纯净译文。".into()
                    };
                    self.status_is_error = false;
                } else {
                    self.apply_diff_mode_to_panes();
                }
                false
            }
            ID_PREVIEW => {
                self.toggle_inline_preview(hwnd);
                false
            }
            ID_COPY => {
                if !self.review_text.trim().is_empty() && self.error_msg.is_none() {
                    match copy_formatted_text(hwnd, &RichText::plain(&self.review_text)) {
                        Ok(()) => {
                            self.status = "已复制复核译文到剪贴板。".into();
                            self.status_is_error = false;
                        }
                        Err(e) => {
                            self.status = e;
                            self.status_is_error = true;
                        }
                    }
                }
                false
            }
            ID_ADOPT => {
                if !self.running && !self.review_text.trim().is_empty() && self.error_msg.is_none()
                {
                    if let Ok(mut out) = self.out.try_borrow_mut() {
                        *out = Some(self.review_text.clone());
                    }
                    self.cancel_active(hwnd);
                    return true;
                }
                false
            }
            ID_CLOSE => {
                self.cancel_active(hwnd);
                true
            }
            _ => false,
        }
    }

    fn on_command(&mut self, hwnd: HWND, ctrl_id: u16, _notify_code: u16) -> bool {
        if ctrl_id == ID_COMPARE_WAKE_CMD {
            return self.process_updates_and_anim(hwnd, true);
        }
        false
    }

    fn on_timer(&mut self, hwnd: HWND) -> bool {
        self.process_updates_and_anim(hwnd, false)
    }

    fn on_wheel(&mut self, delta: i32, x: f32, y: f32) -> bool {
        if self.source_expanded && rect_contains(self.source_card, x, y) {
            return self.source_box.scroll_by_wheel(delta);
        }
        if rect_contains(self.left_card, x, y) {
            return self.primary_box.scroll_by_wheel(delta);
        }
        if rect_contains(self.right_card, x, y) && !self.preview_should_display() {
            return self.review_box.scroll_by_wheel(delta);
        }
        false
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        for (which, track) in [
            (CompareDrag::Source, self.source_track),
            (CompareDrag::Primary, self.primary_track),
            (CompareDrag::Review, self.review_track),
        ] {
            if let Some(tr) = track {
                if rect_contains(tr, x, y) {
                    self.active_drag = Some(which);
                    let _ = self.apply_drag(which, y);
                    return true;
                }
            }
        }
        false
    }

    fn on_drag(&mut self, _x: f32, y: f32) -> bool {
        if let Some(which) = self.active_drag {
            return self.apply_drag(which, y);
        }
        false
    }

    fn on_drag_end(&mut self) {
        self.active_drag = None;
    }

    fn on_dpi_changed(&mut self, hwnd: HWND, dpi: u32, _font: HFONT) {
        self.dpi = dpi;
        self.layout_children(hwnd, dpi);
    }
}

/// Open the side-by-side multi-engine review dialog with an embedded inline WebView2 KaTeX
/// preview toggle inside the review pane.
#[allow(clippy::too_many_arguments)]
pub fn open_compare_dialog_with_preview<F>(
    owner: HWND,
    source: &str,
    primary_label: &str,
    primary_result: &str,
    profiles: &[String],
    initial_review_profile: &str,
    palette: Palette,
    display: DisplaySettings,
    preview_ctx: Option<(WebViewEnvHub, AssetResolver)>,
    run_review: F,
) -> Option<String>
where
    F: Fn(String, Arc<AtomicBool>, mpsc::Sender<CompareUpdate>) + 'static,
{
    let mut profile_list: Vec<String> = profiles
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if profile_list.is_empty() && !initial_review_profile.trim().is_empty() {
        profile_list.push(initial_review_profile.trim().to_string());
    }
    let selected_profile = profile_list
        .iter()
        .position(|p| p == initial_review_profile)
        .or_else(|| {
            profile_list
                .iter()
                .position(|p| !p.eq_ignore_ascii_case(primary_label))
        })
        .unwrap_or(0);

    let adopted = Rc::new(RefCell::new(None));
    let out = Rc::clone(&adopted);
    let src_owned = source.to_string();
    let src_flat_full = source.split_whitespace().collect::<Vec<_>>().join(" ");
    let src_flat = if src_flat_full.chars().count() > 200 {
        format!("{}…", src_flat_full.chars().take(199).collect::<String>())
    } else {
        src_flat_full
    };
    let src_chars = source.chars().count();
    let prim_lbl = if primary_label.trim().is_empty() {
        "当前引擎".to_string()
    } else {
        primary_label.to_string()
    };
    let prim_res = primary_result.to_string();
    let prim_chars = primary_result.chars().count();
    let runner: ReviewRunner = Box::new(run_review);

    run_fluent_dialog(
        owner,
        "多引擎精翻复核对照",
        920,
        630,
        palette,
        move |hwnd, dpi, _font| {
            let mut source_box = RichEditBox::create_with_scrollbar(
                hwnd,
                21,
                true,
                palette.card,
                palette.ink,
                "",
                10,
                4,
                false,
            )
            .unwrap();
            source_box.set_plain(&src_owned);
            source_box.set_visible(false);

            let mut primary_box = RichEditBox::create_with_scrollbar(
                hwnd,
                22,
                true,
                palette.card,
                palette.ink,
                "",
                11,
                5,
                false,
            )
            .unwrap();
            primary_box.set_rich_text(&render_compare_clean(&prim_res, false));

            let review_box = RichEditBox::create_with_scrollbar(
                hwnd,
                23,
                true,
                palette.card_result,
                palette.ink,
                "",
                11,
                5,
                false,
            )
            .unwrap();

            let mut preview_pane = InlinePreviewPane::new(false);
            if let Some((env, resolver)) = preview_ctx {
                preview_pane.set_context(env, resolver);
            }
            install_compare_wake_subclass(hwnd);
            let primary_doc_features = crate::core::markdown::analyze_doc_features(&prim_res);

            let mut model = CompareModel {
                hwnd,
                dpi,
                palette,
                display,
                source_flat: src_flat,
                source_chars: src_chars,
                source_expanded: false,
                primary_label: prim_lbl,
                primary_text: prim_res,
                primary_chars: prim_chars,
                profiles: profile_list,
                selected_profile,
                review_text: String::new(),
                primary_doc_features,
                review_md_state: IncrementalMarkdownState::new(),
                review_doc_features: DocFeatures::NONE,
                show_diff: true,
                diff_summary: None,
                running: false,
                started_at: None,
                elapsed_ms: None,
                error_msg: None,
                active_cancel: None,
                wake_channel: None,
                anim_timer_active: false,
                run_review: runner,
                source_box,
                primary_box,
                review_box,
                review_revealer: StreamRevealer::new(),
                preview_pane,
                preview_events: Rc::new(RefCell::new(Vec::new())),
                last_timer_tick: None,
                last_painted_tenths: None,
                source_track: None,
                primary_track: None,
                review_track: None,
                source_card: D2D_RECT_F::default(),
                left_card: D2D_RECT_F::default(),
                right_card: D2D_RECT_F::default(),
                active_drag: None,
                status: String::new(),
                status_is_error: false,
                out,
            };
            model.layout_children(hwnd, dpi);
            model.start_review(hwnd);
            Box::new(model)
        },
    );

    let val = adopted.borrow().clone();
    val
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_timer_skips_idle_60fps_repaints_within_same_tenth_second() {
        // Initial tick while waiting at 10ms -> tenth 0 != None -> paint once
        let (paint0, t0) = should_repaint_compare_tick(true, Some(10), None, false, false);
        assert!(paint0);
        assert_eq!(t0, Some(0));

        // Subsequent 16ms ticks within 0.0s (26ms, 42ms, 95ms) -> NO full-dialog repaint!
        for ms in [26, 42, 58, 74, 95] {
            let (paint, t) = should_repaint_compare_tick(true, Some(ms), t0, false, false);
            assert!(!paint, "idle tick at {ms}ms should not trigger full D2D repaint");
            assert_eq!(t, Some(0));
        }

        // Crossing into 0.1s (105ms) -> repaint once for elapsed label update
        let (paint1, t1) = should_repaint_compare_tick(true, Some(105), t0, false, false);
        assert!(paint1);
        assert_eq!(t1, Some(1));

        // New text revealed or status/button change within same tenth -> must repaint
        let (paint_rev, _) = should_repaint_compare_tick(true, Some(120), t1, true, false);
        assert!(paint_rev);
        let (paint_st, _) = should_repaint_compare_tick(true, Some(120), t1, false, true);
        assert!(paint_st);

        // Not running and nothing revealed -> no repaint
        let (paint_done, t_done) = should_repaint_compare_tick(false, Some(500), t1, false, false);
        assert!(!paint_done);
        assert_eq!(t_done, None);
    }

    #[test]
    fn diff_summary_pill_formats_identical_and_changed_counts() {
        assert_eq!(
            format_diff_summary_pill(DiffSummary {
                added_tokens: 0,
                deleted_tokens: 0,
                equal_tokens: 10,
                identical: true,
            }),
            "两版译文完全一致"
        );
        assert_eq!(
            format_diff_summary_pill(DiffSummary {
                added_tokens: 6,
                deleted_tokens: 4,
                equal_tokens: 20,
                identical: false,
            }),
            "差异：+6 处新增 · -4 处删改"
        );
        assert_eq!(
            format_diff_summary_pill(DiffSummary {
                added_tokens: 0,
                deleted_tokens: 0,
                equal_tokens: 8,
                identical: false,
            }),
            "差异：仅空白/排版微调"
        );
    }

    #[test]
    fn compare_wake_channel_coalesces_partials_and_posts_wm_app_without_timer() {
        use windows::core::w;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, PeekMessageW, MSG, PM_REMOVE, WINDOW_EX_STYLE,
            WS_POPUP,
        };

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                120,
                80,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create wake test window")
        };

        let ch = CompareWakeChannel::new();
        let (tx, rx) = mpsc::channel();
        spawn_compare_wake_bridge(rx, Arc::clone(&ch), hwnd.0 as isize);

        tx.send(CompareUpdate::Partial("第一段".into())).unwrap();
        tx.send(CompareUpdate::Partial("第一段第二段".into())).unwrap();
        tx.send(CompareUpdate::Done {
            text: "第一段第二段完成".into(),
            elapsed_ms: 88,
        })
        .unwrap();

        // Wait up to 500ms for the PostMessageW(WM_APP_COMPARE_WAKE) wakeup
        let deadline = Instant::now() + std::time::Duration::from_millis(500);
        let mut saw_wake = false;
        let mut saw_done = false;
        let mut msg = MSG::default();
        while Instant::now() < deadline && !saw_done {
            unsafe {
                while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_APP_COMPARE_WAKE {
                        saw_wake = true;
                        let (items, _) = ch.drain();
                        for it in items {
                            if let CompareUpdate::Done { text, elapsed_ms } = it {
                                assert_eq!(text, "第一段第二段完成");
                                assert_eq!(elapsed_ms, 88);
                                saw_done = true;
                            }
                        }
                    }
                }
            }
            if !saw_done {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        assert!(saw_wake, "background review must actively wake dialog via WM_APP_COMPARE_WAKE");
        assert!(saw_done, "Done payload must arrive via event-driven wake channel");

        ch.shutdown();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}
