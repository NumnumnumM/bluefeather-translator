//! Core application types, event bus, unified Quick Access helpers,
//! `App` controller state, and shared view/formatting helpers.

use crate::app::workers::{DocTranslationWorker, TranslationWorker, UiaWorker, WorkerCmd};
use crate::core::cancel::CancelToken;
use crate::core::cloud::{reset_endpoint_caps, CloudClientPool};
use crate::core::config::{
    cloud_provider_origin, save_preferences, CloudSettings, DisplaySettings, InteractionSettings,
    ModelProfile, ModelProfilesStore, ModelSettings, Preferences,
};
use crate::core::diff::render_inline_diff_rich;
use crate::core::glossary::Glossary;
use crate::core::history::{now_unix_secs, HistoryStore};
use crate::core::languages::is_single_word;
use crate::core::local_engine::{LocalEngine, MODEL_FILE};
use crate::core::local_ocr_engine::LocalOcrEngine;
use crate::core::markdown::{
    has_complex_formula_or_table, render_translation_markdown_if_needed,
};
use crate::core::offline_dict::OfflineDictEntry;
use crate::core::prompt::{compose_effective_prompt, PolishMode};
use crate::core::rich_text::RichText;
use crate::core::updater::ReleaseInfo;
use crate::core::PRODUCT_NAME;
use crate::platform::double_tap::DoubleTapHook;
use crate::platform::fullscreen::is_foreground_fullscreen;
use crate::platform::hotkeys::{HotkeyAction, HotkeyManager};
use crate::platform::lifecycle::StartupRegistration;
use crate::platform::mouse_hook::{
    set_foreground_fullscreen, set_popup_dispatch_active, set_popup_or_probe_active, MouseEvent,
    MouseHook,
};
use crate::platform::screenshot::SharedMonitorSnapshot;
use crate::platform::speech::{Speech, SpeechConfig};
use crate::platform::winhttp::ProxyMode;
use crate::platform::theme::is_system_dark_mode;
use crate::platform::tray::{TrayEvent, TrayIcon, TrayQuickEvent};
use crate::ui::dialogs::open_vocab_review_dialog;
use crate::ui::main_window::{MainAction, MainWindow, WM_APP_EVENT};
use crate::ui::overlay::OverlayCaptureKind;
use crate::ui::palette::Palette;
use crate::ui::popup::{PopupAction, SelectionPopup};
use crate::ui::quick_bar::{
    DockEdge, QuickBar, QuickBarAction, QuickBarEvent, QuickBarPlacement,
};
use crate::ui::snip_pin::{SnipPinEvent, SnipPinManager};
use crate::ui::spotlight::{SpotlightBar, SpotlightEvent};
use crate::ui::webview_preview::{AssetResolver, WebViewEnvHub};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{mpsc, Arc};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindowVisible, KillTimer, PostMessageW, SetTimer,
};

pub(super) const TIMER_IDLE_UNLOAD: usize = 1001;
pub(super) const TIMER_MAIN_COPY_FEEDBACK: usize = 1002;
pub(super) const TIMER_POPUP_COPY_FEEDBACK: usize = 1003;
pub(super) const TIMER_GEOM_SAVE: usize = 1004;
pub(super) const TIMER_POPUP_SRC_COPY_FEEDBACK: usize = 1005;
pub(super) const TIMER_AUTO_UPDATE_CHECK: usize = 1006;
pub(super) const TIMER_SPOTLIGHT_COPY_FEEDBACK: usize = 1007;

// ---------------------------------------------------------------------------
// Cross-thread Event Bus (strictly push-based, zero polling)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JobOrigin {
    Main,
    MainWordCard,
    MainBackTranslate,
    MainPolish(PolishMode),
    Popup,
    PopupWordCard,
    PopupWordCardDeep,
    PopupPolish(PolishMode),
    Screenshot,
    Replace,
    Spotlight,
}

impl JobOrigin {
    pub(super) fn is_main(self) -> bool {
        matches!(
            self,
            Self::Main | Self::MainWordCard | Self::MainBackTranslate | Self::MainPolish(_)
        )
    }

    pub(super) fn is_spotlight(self) -> bool {
        self == Self::Spotlight
    }

    pub(super) fn is_word_card(self) -> bool {
        matches!(self, Self::MainWordCard | Self::PopupWordCard)
    }

    pub(super) fn is_word_card_deep(self) -> bool {
        self == Self::PopupWordCardDeep
    }

    pub(super) fn polish_mode(self) -> Option<PolishMode> {
        match self {
            Self::MainPolish(m) | Self::PopupPolish(m) => Some(m),
            _ => None,
        }
    }

    pub(super) fn history_kind(self) -> &'static str {
        match self {
            Self::Main => "window",
            Self::MainWordCard | Self::PopupWordCard | Self::PopupWordCardDeep => "word",
            Self::MainBackTranslate => "back_translate",
            Self::MainPolish(_) | Self::PopupPolish(_) => "polish",
            Self::Popup => "selection",
            Self::Screenshot => "screenshot",
            Self::Replace => "replace",
            Self::Spotlight => "spotlight",
        }
    }
}

pub(super) fn resolve_dark_mode(theme_mode: &str) -> bool {
    match theme_mode {
        "dark" => true,
        "light" => false,
        _ => is_system_dark_mode(),
    }
}

// ---------------------------------------------------------------------------
// Unified Quick Access Action Dispatch & Persistence Helpers
// ---------------------------------------------------------------------------

/// Unified quick-access action shared by the floating Quick Bar, system tray
/// left/middle click, double-tap modifier trigger, and mouse side buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickAction {
    Screenshot,
    OcrFormula,
    OcrOnly,
    PinScreenshot,
    Spotlight,
    OpenMain,
    None,
}

impl QuickAction {
    /// Map a floating Quick Bar button action into the unified [`QuickAction`].
    pub const fn from_quick_bar(action: QuickBarAction) -> Self {
        match action {
            QuickBarAction::OpenMain => Self::OpenMain,
            QuickBarAction::ScreenshotTranslate => Self::Screenshot,
            QuickBarAction::OcrFormula => Self::OcrFormula,
            QuickBarAction::PinScreenshot => Self::PinScreenshot,
            QuickBarAction::Spotlight => Self::Spotlight,
        }
    }

    /// Canonical config code string stored in `preferences.json`.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Screenshot => "screenshot",
            Self::OcrFormula => "ocr_formula",
            Self::OcrOnly => "ocr_only",
            Self::PinScreenshot => "pin_screenshot",
            Self::Spotlight => "spotlight",
            Self::OpenMain => "open",
            Self::None => "none",
        }
    }

    /// Concise localized label used in tray tooltips and status banners.
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Screenshot => "截屏翻译",
            Self::OcrFormula => "公式识别",
            Self::OcrOnly => "截屏识字",
            Self::PinScreenshot => "截屏贴图",
            Self::Spotlight => "聚光灯",
            Self::OpenMain => "打开主窗口",
            Self::None => "无操作",
        }
    }

    /// Returns `true` when this action performs work (everything except [`Self::None`]).
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Parse any persisted quick-action code string into a unified [`QuickAction`].
///
/// Accepts both `"open"` and `"open_main"` for opening the main window, and maps
/// `"none"` or unrecognized values cleanly to [`QuickAction::None`].
pub fn parse_quick_action(code: &str) -> QuickAction {
    match code.trim().to_ascii_lowercase().as_str() {
        "screenshot" => QuickAction::Screenshot,
        "ocr_formula" => QuickAction::OcrFormula,
        "ocr_only" => QuickAction::OcrOnly,
        "pin_screenshot" => QuickAction::PinScreenshot,
        "spotlight" => QuickAction::Spotlight,
        "open" | "open_main" => QuickAction::OpenMain,
        _ => QuickAction::None,
    }
}

/// Returns `true` iff a mouse side button configured with `action_code` should
/// be intercepted (`false` guarantees 100% pass-through for browser Back/Forward).
pub fn side_button_enabled(action_code: &str) -> bool {
    parse_quick_action(action_code).is_enabled()
}

/// Construct a [`QuickBarPlacement`] from persisted [`Preferences`].
pub fn quick_bar_placement_from_preferences(pref: &Preferences) -> QuickBarPlacement {
    QuickBarPlacement {
        edge: DockEdge::from_str_code(&pref.quick_bar_edge),
        auto_hide: pref.quick_bar_auto_hide,
        collapsed: pref.quick_bar_collapsed,
        monitor_id: pref.quick_bar_monitor_id.clone(),
        ratio_x: if pref.quick_bar_ratio_x.is_finite() {
            pref.quick_bar_ratio_x.clamp(0.0, 1.0)
        } else {
            0.92
        },
        ratio_y: if pref.quick_bar_ratio_y.is_finite() {
            pref.quick_bar_ratio_y.clamp(0.0, 1.0)
        } else {
            0.94
        },
    }
}

/// Persist a live [`QuickBarPlacement`] back into [`Preferences`].
pub fn apply_quick_bar_placement_to_preferences(
    pref: &mut Preferences,
    placement: &QuickBarPlacement,
) {
    pref.quick_bar_edge = placement.edge.as_str_code().to_string();
    pref.quick_bar_auto_hide = placement.auto_hide;
    pref.quick_bar_collapsed = placement.collapsed;
    pref.quick_bar_monitor_id = placement.monitor_id.clone();
    pref.quick_bar_ratio_x = if placement.ratio_x.is_finite() {
        placement.ratio_x.clamp(0.0, 1.0)
    } else {
        0.92
    };
    pref.quick_bar_ratio_y = if placement.ratio_y.is_finite() {
        placement.ratio_y.clamp(0.0, 1.0)
    } else {
        0.94
    };
}

/// Ensure raw recognized LaTeX formula text is wrapped in display math delimiters
/// (`$$...$$`) for in-place KaTeX WebView2 rendering when the OCR model returned
/// bare TeX without delimiters.
pub fn format_formula_preview_markdown(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains('$')
        || trimmed.contains("\\[")
        || trimmed.contains("\\(")
        || trimmed.contains("\\begin{")
    {
        trimmed.to_string()
    } else {
        format!("$$\n{trimmed}\n$$")
    }
}

/// Build the dynamic notification-area tooltip summarizing configured tray left/middle
/// click shortcuts alongside the active engine.
pub fn format_tray_tooltip_with_clicks(
    settings: &ModelSettings,
    default_model_path: &std::path::Path,
    tray_left_click: &str,
    tray_middle_click: &str,
) -> String {
    let left_act = match parse_quick_action(tray_left_click) {
        QuickAction::None => QuickAction::OpenMain,
        other => other,
    };
    let mid_act = parse_quick_action(tray_middle_click);
    let click_line = if mid_act.is_enabled() {
        format!(
            "{PRODUCT_NAME} · 左键{} / 中键{}",
            left_act.short_label(),
            mid_act.short_label()
        )
    } else {
        format!("{PRODUCT_NAME} · 左键{}", left_act.short_label())
    };
    let engine_full = format_tray_tooltip(settings, default_model_path);
    let engine_part = engine_full
        .strip_prefix(&format!("{PRODUCT_NAME} · "))
        .unwrap_or(&engine_full);
    format!("{click_line}\n{engine_part}")
}

/// Build a resolved [`SpeechConfig`] from persisted [`Preferences`] and the active
/// cloud profile (automatically falling back to the active cloud translation URL/key
/// whenever custom Cloud TTS URL or API key fields are left blank).
pub fn build_speech_config(pref: &Preferences, active_cloud: &CloudSettings) -> SpeechConfig {
    let cloud_base_url = if !pref.speech_cloud_base_url.trim().is_empty() {
        pref.speech_cloud_base_url.trim().to_string()
    } else {
        active_cloud.base_url.trim().to_string()
    };
    let cloud_api_key = if !pref.speech_cloud_api_key.trim().is_empty() {
        pref.speech_cloud_api_key.trim().to_string()
    } else if !active_cloud.credential_unavailable {
        active_cloud.api_key.trim().to_string()
    } else {
        String::new()
    };
    SpeechConfig {
        engine: pref.speech_engine.clone(),
        rate_code: pref.speech_rate.clone(),
        zh_voice: pref.speech_zh_voice.clone(),
        en_voice: pref.speech_en_voice.clone(),
        cloud_base_url,
        cloud_api_key,
        cloud_model: pref.speech_cloud_model.clone(),
        cloud_voice: pref.speech_cloud_voice.clone(),
        proxy_mode: ProxyMode::from_pref(&pref.proxy_mode),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum SpeakingRole {
    #[default]
    None,
    MainSource,
    MainTranslation,
    PopupSource,
    PopupTranslation,
    SpotlightSource,
    SpotlightTranslation,
    Other,
}

pub(super) enum AppEvent {
    Main(MainAction),
    Popup(PopupAction),
    Spotlight(SpotlightEvent),
    SnipPin(SnipPinEvent),
    QuickBar(QuickBarEvent),
    Tray(TrayEvent),
    TrayQuick(TrayQuickEvent),
    Hotkey(HotkeyAction),
    DoubleTapTriggered,
    MouseSideButton(u8),
    Mouse(MouseEvent),
    ForegroundChanged(isize),
    SpeechError(String),
    SpeechNotice(String),
    SpeechFinished,
    UiaHoverResult {
        serial: u64,
        hwnd: isize,
        x: i32,
        y: i32,
        text: Option<RichText>,
        ocr_rect: Option<RECT>,
        from_clipboard: bool,
    },
    UiaRichResult {
        job_id: u64,
        text: RichText,
    },
    OverlayCaptureFinished(
        Option<(
            OverlayCaptureKind,
            RECT,
            POINT,
            Arc<Vec<SharedMonitorSnapshot>>,
        )>,
    ),
    OcrClipboardEncodedImage {
        bytes: Vec<u8>,
        mime: &'static str,
    },
    OcrFinished {
        ocr_id: u64,
        cursor: POINT,
        ocr_only: bool,
        is_formula: bool,
        result: Result<String, String>,
    },
    OcrFallbackReady {
        id: u64,
        cursor: POINT,
        result: Result<String, String>,
    },
    ImageOcrFinished {
        id: u64,
        result: Result<String, String>,
    },
    ReplacePasteFinished {
        anchor: POINT,
        source: RichText,
        translated: RichText,
        result: Result<(), String>,
    },
    DocProgress {
        id: u64,
        done: usize,
        total: usize,
    },
    DocFinished {
        id: u64,
        output_path: PathBuf,
        result: Result<usize, String>,
        cancelled: bool,
    },
    ModelStatus {
        state: String,
        message: Option<String>,
        is_error: bool,
    },
    TranslateWaiting {
        id: u64,
        origin: JobOrigin,
        status: String,
    },
    TranslatePartial {
        id: u64,
        origin: JobOrigin,
        partial: RichText,
        status: String,
    },
    TranslateProgress {
        id: u64,
        origin: JobOrigin,
        partial: RichText,
        done: usize,
        total: usize,
    },
    TranslateDone {
        id: u64,
        origin: JobOrigin,
        source: RichText,
        result: RichText,
        segments: Vec<(RichText, RichText)>,
        target_code: String,
        record_id: Option<i64>,
        favourite: bool,
        elapsed_ms: u64,
        cached: bool,
        tm_hit: bool,
        vision_used: bool,
    },
    TranslateCancelled {
        id: u64,
        origin: JobOrigin,
    },
    TranslateError {
        id: u64,
        origin: JobOrigin,
        message: String,
    },
    CloudTestFinished {
        req_id: u64,
        result: Result<(), String>,
    },
    CloudModelsFetched {
        req_id: u64,
        result: Result<Vec<String>, String>,
    },
    UpdateChecked {
        result: Result<Option<ReleaseInfo>, String>,
        silent: bool,
    },
}

#[derive(Clone)]
pub(super) struct EventBridge {
    tx: mpsc::Sender<AppEvent>,
    pub(super) hwnd: Arc<AtomicIsize>,
    wakeup_posted: Arc<AtomicBool>,
}

impl EventBridge {
    pub(super) fn new(tx: mpsc::Sender<AppEvent>) -> Self {
        Self {
            tx,
            hwnd: Arc::new(AtomicIsize::new(0)),
            wakeup_posted: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn attach_hwnd(&self, hwnd: HWND) {
        self.hwnd.store(hwnd.0 as isize, Ordering::Release);
    }

    pub(super) fn send(&self, ev: AppEvent) {
        let _ = self.tx.send(ev);
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 && !self.wakeup_posted.swap(true, Ordering::SeqCst) {
            unsafe {
                let _ = PostMessageW(HWND(h as _), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Drain all queued events, clear the coalesced `PostMessageW` wakeup flag
    /// before draining (preventing lost wakeups), and coalesce redundant
    /// `TranslatePartial` frames sharing `(id, origin)` without ever crossing
    /// `TranslateDone` / `TranslateError` / `TranslateCancelled` / `TranslateProgress` boundaries.
    pub(super) fn drain_coalesced(&self, rx: &mpsc::Receiver<AppEvent>) -> Vec<AppEvent> {
        self.wakeup_posted.store(false, Ordering::SeqCst);
        let mut raw = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            raw.push(ev);
        }
        coalesce_app_events(raw)
    }

    #[cfg(test)]
    pub(super) fn wakeup_posted(&self) -> bool {
        self.wakeup_posted.load(Ordering::Acquire)
    }
}

pub(super) fn coalesce_app_events(events: Vec<AppEvent>) -> Vec<AppEvent> {
    if events.len() <= 1 {
        return events;
    }
    let mut slots: Vec<Option<AppEvent>> = events.into_iter().map(Some).collect();
    // Tracks the latest non-crossed TranslatePartial slot index per (id, origin).
    let mut active_partial: Vec<((u64, JobOrigin), usize)> = Vec::new();

    for idx in 0..slots.len() {
        match slots[idx].as_ref() {
            Some(AppEvent::TranslatePartial { id, origin, .. }) => {
                let key = (*id, *origin);
                if let Some(entry) = active_partial.iter_mut().find(|(k, _)| *k == key) {
                    slots[entry.1] = None;
                    entry.1 = idx;
                } else {
                    active_partial.push((key, idx));
                }
            }
            Some(
                AppEvent::TranslateDone { id, origin, .. }
                | AppEvent::TranslateError { id, origin, .. }
                | AppEvent::TranslateCancelled { id, origin }
                | AppEvent::TranslateProgress { id, origin, .. },
            ) => {
                let key = (*id, *origin);
                if let Some(pos) = active_partial.iter().position(|(k, _)| *k == key) {
                    active_partial.swap_remove(pos);
                }
            }
            _ => {}
        }
    }

    slots.into_iter().flatten().collect()
}

// ---------------------------------------------------------------------------
// Main Application Controller State
// ---------------------------------------------------------------------------

/// Per-job cancellation handle pairing an event-driven [`CancelToken`] (for `<0.05ms`
/// targeted WinHTTP handle abort and Condvar wakeup) with an [`AtomicBool`] flag for
/// trait-level cooperative checks.
#[derive(Clone)]
pub(super) struct JobCancel {
    pub(super) token: CancelToken,
    pub(super) flag: Arc<AtomicBool>,
}

impl JobCancel {
    pub(super) fn new() -> Self {
        Self {
            token: CancelToken::new(),
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        self.token.cancel();
    }

    #[inline]
    pub(super) fn is_cancelled(&self) -> bool {
        self.token.is_cancelled() || self.flag.load(Ordering::Acquire)
    }
}

pub(super) struct ActiveJob {
    pub(super) id: u64,
    pub(super) cancel: JobCancel,
}

pub(super) struct PendingPopupTrigger {
    pub(super) job_id: u64,
    pub(super) source_hwnd: isize,
    pub(super) anchor: POINT,
}

#[derive(Clone)]
pub(super) struct WordCardSnapshot {
    pub(super) selection: RichText,
    pub(super) raw_result: String,
    pub(super) target_code: String,
    pub(super) record_id: Option<i64>,
    pub(super) favourite: bool,
    pub(super) badge: String,
}

pub(super) struct ActiveOfflineDict {
    pub(super) entry: OfflineDictEntry,
    pub(super) resolved_target: String,
}

impl ActiveOfflineDict {
    pub(super) fn is_zh_cn(&self) -> bool {
        crate::core::offline_dict::is_zh_cn_target(&self.resolved_target)
    }
}

pub(super) struct App {
    pub(super) app_dir: PathBuf,
    pub(super) bridge: EventBridge,
    pub(super) main_win: MainWindow,
    pub(super) popup: SelectionPopup,
    pub(super) spotlight: SpotlightBar,
    pub(super) snip_pins: SnipPinManager,
    pub(super) quick_bar: Option<QuickBar>,
    pub(super) webview_env_hub: WebViewEnvHub,
    pub(super) preview_asset_resolver: AssetResolver,
    pub(super) webview2_version: Option<String>,
    pub(super) main_result_preview_user_override: Option<bool>,
    pub(super) tray: Option<TrayIcon>,
    pub(super) hotkeys: Option<HotkeyManager>,
    pub(super) double_tap: Option<DoubleTapHook>,
    pub(super) mouse_hook: Option<MouseHook>,
    pub(super) uia: UiaWorker,
    pub(super) worker: TranslationWorker,
    pub(super) doc_worker: DocTranslationWorker,
    pub(super) engine: Arc<LocalEngine>,
    pub(super) ocr_vl_engine: Arc<LocalOcrEngine>,
    pub(super) cloud_pool: Arc<CloudClientPool>,
    pub(super) history: Arc<HistoryStore>,
    pub(super) profiles: ModelProfilesStore,
    pub(super) speech: Rc<Speech>,
    pub(super) speech_used_in_session: Rc<Cell<bool>>,
    pub(super) startup: StartupRegistration,
    pub(super) startup_enabled: bool,
    pub(super) fg_hook: HWINEVENTHOOK,

    // Persisted configs
    pub(super) palette: Palette,
    pub(super) preferences: Preferences,
    pub(super) display: DisplaySettings,
    pub(super) interaction: InteractionSettings,
    pub(super) glossary: Arc<Glossary>,
    pub(super) synced_glossary_ptr: Cell<usize>,
    pub(super) target_code: String,

    // Model & update UI state
    pub(super) model_state: String,
    pub(super) cloud_test_seq: u64,
    pub(super) cloud_models_seq: u64,
    pub(super) checking_update: bool,
    pub(super) pending_update: Option<ReleaseInfo>,

    // Job tracking
    pub(super) next_job_id: u64,
    pub(super) main_job: Option<ActiveJob>,
    pub(super) doc_job: Option<ActiveJob>,
    pub(super) doc_job_uses_local: bool,
    pub(super) popup_job: Option<ActiveJob>,
    pub(super) spotlight_job: Option<ActiveJob>,
    pub(super) ocr_job: Option<ActiveJob>,
    pub(super) pending_rich_trigger: Option<PendingPopupTrigger>,
    pub(super) pending_replace: Option<(u64, isize, POINT)>,
    pub(super) popup_is_screenshot: bool,
    pub(super) popup_badge_from_clipboard: bool,

    // Current results (for Copy / Favourite / Aligned / Speech / BackTranslate / Compare)
    pub(super) main_source: RichText,
    pub(super) main_result: RichText,
    pub(super) main_last_target: String,
    pub(super) main_segments: Vec<(RichText, RichText)>,
    pub(super) main_record_id: Option<i64>,
    pub(super) main_favourite: bool,
    pub(super) main_is_polish: bool,
    pub(super) main_is_word_card: bool,
    pub(super) main_offline_dict: Option<ActiveOfflineDict>,
    pub(super) polish_diff_enabled: bool,

    pub(super) popup_segments: Vec<(RichText, RichText)>,
    pub(super) popup_record_id: Option<i64>,
    pub(super) popup_favourite: bool,
    pub(super) speaking_role: SpeakingRole,
    pub(super) popup_last_badge: String,
    pub(super) popup_offline_dict: Option<ActiveOfflineDict>,
    pub(super) popup_word_card_stack: Vec<WordCardSnapshot>,
    pub(super) last_context_sentence: Option<String>,

    // Latest mouse serial to ignore stale UIA results, plus active hover probe tracking
    pub(super) latest_mouse_serial: u64,
    pub(super) uia_hover_probe_serial: Option<u64>,

    // Debounced window geometry
    pub(super) pending_geom: Option<(i32, i32, i32, i32, bool)>,
    pub(super) compare_review_open: bool,
    pub(super) exiting: bool,
}

impl App {
    pub(super) fn is_main_window_visible(&self) -> bool {
        unsafe { IsWindowVisible(self.main_win.hwnd()).as_bool() }
    }

    pub(super) fn show_main_window(&self) {
        self.refresh_live_counts_now();
        self.main_win.show(self.preferences.maximized);
        self.refresh_quick_bar_fullscreen();
    }

    /// Gently prewarm the speech transport only after the user has actively used
    /// speech at least once in this session (avoids unconditional handshake/retry storms).
    pub(super) fn prewarm_speech_if_used(&self) {
        if self.speech_used_in_session.get() {
            self.speech.prewarm();
        }
    }

    pub(super) fn visible_modal_owner(&self) -> HWND {
        if self.is_main_window_visible() {
            self.main_win.hwnd()
        } else {
            HWND::default()
        }
    }

    pub(super) fn alloc_job(&mut self) -> (u64, JobCancel) {
        self.next_job_id += 1;
        (self.next_job_id, JobCancel::new())
    }

    pub(super) fn cancel_main_job(&mut self) {
        if let Some(j) = self.main_job.take() {
            j.cancel.cancel();
        }
    }

    pub(super) fn cancel_doc_job(&mut self) {
        self.doc_job_uses_local = false;
        if let Some(j) = self.doc_job.take() {
            j.cancel.cancel();
        }
    }

    pub(super) fn cancel_popup_job(&mut self) {
        self.pending_rich_trigger = None;
        self.pending_replace = None;
        if let Some(j) = self.popup_job.take() {
            j.cancel.cancel();
        }
        if let Some(j) = self.ocr_job.take() {
            j.cancel.cancel();
        }
    }

    pub(super) fn cancel_spotlight_job(&mut self) {
        if let Some(j) = self.spotlight_job.take() {
            j.cancel.cancel();
        }
    }

    pub(super) fn format_regular_result(&self, raw: &RichText, is_streaming: bool) -> RichText {
        format_regular_markdown(raw, self.preferences.markdown_render_enabled, is_streaming)
    }

    pub(super) fn show_popup_error_card(&self, cursor: POINT, heading: &str, message: String) {
        self.popup.start_card(
            RichText::default(),
            0,
            cursor.x,
            cursor.y,
            heading,
            "",
            false,
            false,
        );
        self.popup
            .complete(&RichText::plain(message), true, "", false, Some(heading));
    }

    pub(super) fn quick_bar_contains_hwnd(&self, hwnd: HWND) -> bool {
        self.quick_bar
            .as_ref()
            .is_some_and(|qb| qb.contains_hwnd(hwnd))
    }

    pub(super) fn quick_bar_contains_point(&self, x: i32, y: i32) -> bool {
        self.quick_bar
            .as_ref()
            .is_some_and(|qb| qb.contains_point(x, y))
    }

    pub(super) fn own_window_hwnds(&self) -> Vec<HWND> {
        let mut out = Vec::with_capacity(12);
        let mut push_non_null = |h: HWND| {
            if !h.0.is_null() {
                out.push(h);
            }
        };
        push_non_null(self.main_win.hwnd());
        push_non_null(self.popup.hwnd());
        push_non_null(self.popup.tooltip_hwnd());
        for h in self.popup.pinned_hwnds() {
            push_non_null(h);
        }
        push_non_null(self.spotlight.hwnd());
        if let Some(ref qb) = self.quick_bar {
            push_non_null(qb.hwnd());
        }
        for raw in self.snip_pins.hwnds() {
            push_non_null(HWND(raw as _));
        }
        out
    }

    /// Refresh the cached foreground fullscreen state read in O(1) by `WH_MOUSE_LL`
    /// (avoiding Explorer RPC inside the low-level mouse hook) and update the floating
    /// Quick Bar visibility when enabled.
    pub(super) fn refresh_quick_bar_fullscreen(&self) {
        let own = self.own_window_hwnds();
        let fullscreen = is_foreground_fullscreen(&own);
        set_foreground_fullscreen(fullscreen);
        if !self.preferences.quick_bar_enabled {
            return;
        }
        if let Some(ref qb) = self.quick_bar {
            qb.set_fullscreen_hidden(fullscreen);
        }
    }

    pub(super) fn sync_side_button_hook(&self) {
        if let Some(ref mh) = self.mouse_hook {
            mh.set_side_button_enabled(
                side_button_enabled(&self.preferences.mouse_xbutton1_action),
                side_button_enabled(&self.preferences.mouse_xbutton2_action),
            );
        }
    }

    /// Gate low-level mouse-hook left-button dispatch so idle global clicks skip
    /// waking the main thread:
    /// - `POPUP_DISPATCH_ACTIVE` stays on whenever selection-popup is enabled or a popup is visible.
    /// - `POPUP_OR_PROBE_ACTIVE` is `true` ONLY while a popup/badge is visible or a UIA hover probe
    ///   is in flight, cutting idle global click UI wakeups by >98% while keeping click-outside
    ///   dismissal and stale-probe cancellation 100% reliable.
    pub(super) fn sync_popup_mouse_dispatch(&self) {
        let visible = self.popup.is_visible();
        let probe_active = self.uia_hover_probe_serial.is_some();
        set_popup_dispatch_active(self.preferences.popup_enabled || visible);
        set_popup_or_probe_active(visible || probe_active);
    }

    pub(super) fn set_quick_bar_enabled(&mut self, enabled: bool) {
        self.preferences.quick_bar_enabled = enabled;
        let _ = save_preferences(&self.preferences, None);
        if let Some(ref qb) = self.quick_bar {
            qb.set_enabled(enabled);
        }
        if enabled {
            self.refresh_quick_bar_fullscreen();
        }
        if let Some(ref tray) = self.tray {
            tray.set_quick_bar_checked(enabled);
        }
        self.sync_main_view();
        let status = if enabled {
            "已显示桌面悬浮快捷栏。"
        } else {
            "已隐藏桌面悬浮快捷栏（可随时在托盘菜单或设置中恢复）。"
        };
        self.set_main_status(status, false, enabled);
    }

    pub(super) fn dispatch_quick_action(&mut self, action: QuickAction) {
        match action {
            QuickAction::Screenshot => {
                self.begin_screenshot_for_kind(false, OverlayCaptureKind::Translate);
            }
            QuickAction::OcrFormula => {
                self.begin_screenshot_for_kind(false, OverlayCaptureKind::OcrFormula);
            }
            QuickAction::OcrOnly => {
                self.begin_screenshot_for_kind(false, OverlayCaptureKind::OcrOnly);
            }
            QuickAction::PinScreenshot => {
                self.begin_screenshot_for_kind(false, OverlayCaptureKind::PinImage);
            }
            QuickAction::Spotlight => self.toggle_spotlight(),
            QuickAction::OpenMain => self.show_main_window(),
            QuickAction::None => {}
        }
    }

    pub(super) fn dispatch_quick_action_code(&mut self, code: &str) {
        self.dispatch_quick_action(parse_quick_action(code));
    }

    pub(super) fn reset_main_result_preview(&mut self) {
        self.main_result_preview_user_override = None;
        let _ = self.main_win.set_result_preview_active(false);
        self.main_win.set_result_preview_raw("", false);
    }

    pub(super) fn prepare_main_result_preview_for_job(&mut self, likely_formula: bool) {
        self.main_result_preview_user_override = None;
        let prewarm = !self.main_is_word_card
            && self.preferences.auto_preview_formula
            && self.webview2_version.is_some()
            && likely_formula;
        self.main_win.prepare_result_preview_for_new_job(prewarm);
    }

    pub(super) fn maybe_auto_preview_main_result(&mut self, raw: &str, streaming: bool) {
        self.main_win.set_result_preview_raw(raw, streaming);
        if self.main_is_word_card || raw.trim().is_empty() {
            let _ = self.main_win.set_result_preview_active(false);
            return;
        }
        if self.main_is_polish
            && self.polish_diff_enabled
            && self.main_result_preview_user_override != Some(true)
        {
            let _ = self.main_win.set_result_preview_active(false);
            return;
        }
        if self.main_result_preview_user_override.is_none()
            && self.preferences.auto_preview_formula
            && self.webview2_version.is_some()
            && has_complex_formula_or_table(raw)
        {
            let _ = self.main_win.set_result_preview_active(true);
        }
    }

    pub(super) fn refresh_live_counts(&self) {
        if !self.is_main_window_visible() {
            return;
        }
        self.refresh_live_counts_now();
    }

    fn refresh_live_counts_now(&self) {
        let due = self.history.vocab_srs_stats(now_unix_secs()).due_now;
        let tm_count = self.history.tm_entry_count();
        self.main_win.with_state(|s| {
            s.vocab_due_count = due;
            s.tm_entry_count = tm_count;
        });
    }

    pub(super) fn refresh_main_result_display(&self) {
        if self.main_result.text.is_empty() || self.main_is_word_card {
            return;
        }
        if self.main_result_preview_user_override == Some(false)
            && !(self.main_is_polish && self.polish_diff_enabled)
        {
            self.main_win
                .set_result_rich(&RichText::plain(&self.main_result.text));
            return;
        }
        if self.main_is_polish && self.polish_diff_enabled {
            let (diff_rt, _) =
                render_inline_diff_rich(&self.main_source.text, &self.main_result.text);
            self.main_win.set_result_rich(&diff_rt);
        } else {
            let rendered = self.format_regular_result(&self.main_result, false);
            self.main_win.set_result_rich(&rendered);
        }
    }

    pub(super) fn effective_prompt(&self, custom: Option<&str>) -> Option<String> {
        compose_effective_prompt(custom, &self.preferences.tone)
    }

    pub(super) fn arm_idle_timer(&self) {
        let hwnd = self.main_win.hwnd();
        let mins = self.preferences.idle_minutes;
        if !self.compare_review_open
            && self.profiles.current().settings.backend == "local"
            && self.engine.is_ready()
            && mins > 0
        {
            let ms = (mins as u32).saturating_mul(60_000).max(60_000);
            unsafe {
                let _ = SetTimer(hwnd, TIMER_IDLE_UNLOAD, ms, None);
            }
        } else {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_IDLE_UNLOAD);
            }
        }
    }

    pub(super) fn resolved_local_model_path(&self, settings: &ModelSettings) -> PathBuf {
        settings
            .model_path
            .clone()
            .unwrap_or_else(|| self.app_dir.join("model").join(MODEL_FILE))
    }

    pub(super) fn compute_model_labels(&self) -> (String, String, String, String) {
        let profile = self.profiles.current();
        let s = &profile.settings;
        if s.backend == "cloud" {
            let configured =
                !s.cloud.base_url.trim().is_empty() && !s.cloud.model.trim().is_empty();
            if configured {
                let short_model = shorten_label(&s.cloud.model, 22);
                let host = cloud_provider_origin(&s.cloud.base_url)
                    .unwrap_or_else(|_| s.cloud.base_url.clone());
                let state = if s.cloud.credential_unavailable {
                    "cloud_unconfigured".into()
                } else {
                    "cloud".into()
                };
                let pill = if s.cloud.credential_unavailable {
                    "云端 · 需重填密钥".to_string()
                } else {
                    format!("云端 · {short_model}")
                };
                (state, pill, s.cloud.model.clone(), host)
            } else {
                (
                    "cloud_unconfigured".into(),
                    "云端 · 未配置".into(),
                    "未配置云端模型".into(),
                    "请在下方填写接口地址、模型名称和 API Key".into(),
                )
            }
        } else {
            let mp = self.resolved_local_model_path(s);
            let file_name = mp
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| MODEL_FILE.into());
            let short = shorten_model_filename(&file_name);
            let (_, active_backend, fallback) = self.engine.active_info();
            if !mp.is_file() {
                (
                    "missing".into(),
                    "本地模型缺失".into(),
                    file_name,
                    "请点击“浏览选择 GGUF 模型”或检查安装目录".into(),
                )
            } else if self.model_state == "loading" {
                (
                    "loading".into(),
                    "正在加载模型…".into(),
                    file_name,
                    "正在初始化本地推理进程…".into(),
                )
            } else if self.engine.is_ready() {
                let (tag, dev_desc) = match (active_backend.as_deref(), fallback) {
                    (Some("vulkan"), _) => ("GPU", "Vulkan GPU 加速运行中".into()),
                    (_, Some(r)) => ("CPU", format!("CPU 推理运行中（GPU 回退：{r}）")),
                    _ => ("CPU", "CPU 推理运行中".into()),
                };
                (
                    "ready".into(),
                    format!("{short} · {tag}"),
                    file_name,
                    dev_desc,
                )
            } else if self.model_state == "failed" {
                (
                    "failed".into(),
                    format!("{short} · 加载失败"),
                    file_name,
                    "点击“重新加载”或检查推理设备".into(),
                )
            } else {
                let pref_txt = if profile.inference_device == "cpu" {
                    "待机 · 将以 CPU 按需加载"
                } else {
                    "待机 · 将优先 Vulkan GPU 按需加载"
                };
                (
                    "idle".into(),
                    format!("{short} · 待机"),
                    file_name,
                    pref_txt.into(),
                )
            }
        }
    }

    pub(super) fn compute_tray_tooltip(&self) -> String {
        let profile = self.profiles.current();
        let default_model = self.app_dir.join("model").join(MODEL_FILE);
        format_tray_tooltip_with_clicks(
            &profile.settings,
            &default_model,
            &self.preferences.tray_left_click,
            &self.preferences.tray_middle_click,
        )
    }

    pub(super) fn open_vocab_review(&self, owner: HWND) {
        let speech = Rc::clone(&self.speech);
        let speech_used = Rc::clone(&self.speech_used_in_session);
        open_vocab_review_dialog(
            owner,
            &self.history,
            self.palette,
            move |text| {
                speech_used.set(true);
                speech.speak(text);
            },
        );
        self.refresh_live_counts();
    }

    pub(super) fn sync_speech_config(&self) {
        let profile = self.profiles.current();
        self.speech
            .set_config(build_speech_config(&self.preferences, &profile.settings.cloud));
    }

    pub(super) fn set_speaking_role(&mut self, role: SpeakingRole) {
        self.speaking_role = role;
        let main_src = role == SpeakingRole::MainSource;
        let main_tr = role == SpeakingRole::MainTranslation;
        self.main_win.with_state(|s| {
            s.speaking_source = main_src;
            s.speaking_translation = main_tr;
        });
        match role {
            SpeakingRole::PopupTranslation => self.popup.set_speaking_state(true),
            SpeakingRole::PopupSource => self.popup.set_speaking_source_state(true),
            _ => self.popup.set_speaking_state(false),
        }
        match role {
            SpeakingRole::SpotlightTranslation => self.spotlight.set_speaking_state(true),
            SpeakingRole::SpotlightSource => self.spotlight.set_speaking_source_state(true),
            _ => self.spotlight.set_speaking_state(false),
        }
    }

    pub(super) fn toggle_speech_for(
        &mut self,
        role: SpeakingRole,
        text: &str,
        status_msg: Option<&str>,
    ) {
        if self.speaking_role == role {
            self.speech.stop();
            self.set_speaking_role(SpeakingRole::None);
            if status_msg.is_some() {
                self.set_main_status("已停止朗读。", false, false);
            }
            return;
        }
        let clean = text.trim();
        if clean.is_empty() {
            return;
        }
        self.speech_used_in_session.set(true);
        self.speech.speak(clean);
        self.set_speaking_role(role);
        if let Some(msg) = status_msg {
            self.set_main_status(msg, false, false);
        }
    }

    pub(super) fn sync_main_view(&self) {
        self.sync_speech_config();
        let profile = self.profiles.current();
        let (state, pill, detail_name, detail_dev) = self.compute_model_labels();
        let tray_tip = self.compute_tray_tooltip();
        let profiles_list = self.profiles.names();
        let active_name = self.profiles.active_name();
        let startup_en = self.startup_enabled;
        let selection_en = self.preferences.popup_enabled;
        let display = self.display.clone();
        let interaction = self.interaction.clone();
        let preferences = self.preferences.clone();
        let recent_langs = self.preferences.recent_target_languages.clone();
        let glossary_ptr = Arc::as_ptr(&self.glossary) as usize;
        let glossary_update = if glossary_ptr != self.synced_glossary_ptr.get() {
            self.synced_glossary_ptr.set(glossary_ptr);
            Some((*self.glossary).clone())
        } else {
            None
        };
        let target_code = self.target_code.clone();
        let palette = self.palette;
        let available_update = self.pending_update.as_ref().map(|r| r.version.clone());
        let live_counts = if self.is_main_window_visible() {
            Some((
                self.history.vocab_srs_stats(now_unix_secs()).due_now,
                self.history.tm_entry_count(),
            ))
        } else {
            None
        };
        let polish_diff_enabled = self.polish_diff_enabled;
        let webview2_version = self.webview2_version.clone();

        self.main_win.with_state(|s| {
            s.palette = palette;
            s.target_code = target_code;
            s.recent_target_languages = recent_langs;
            s.model_state = state;
            s.model_pill_label = pill;
            s.model_detail_name = detail_name;
            s.model_detail_device = detail_dev;
            s.profiles = profiles_list;
            s.active_profile = active_name;
            s.model_settings = profile.settings;
            s.inference_device = profile.inference_device;
            s.available_update = available_update;
            s.display = display;
            s.interaction = interaction;
            s.preferences = preferences;
            if let Some(glossary) = glossary_update {
                s.glossary = glossary;
            }
            s.startup_enabled = startup_en;
            if let Some((due, tm_count)) = live_counts {
                s.vocab_due_count = due;
                s.tm_entry_count = tm_count;
            }
            s.polish_diff_enabled = polish_diff_enabled;
            s.webview2_version = webview2_version;
        });
        if let Some(ref tray) = self.tray {
            tray.set_startup_enabled(startup_en);
            tray.set_selection_enabled(selection_en);
            tray.set_quick_bar_checked(self.preferences.quick_bar_enabled);
            tray.set_tooltip(&tray_tip);
        }
    }

    pub(super) fn set_main_status(&self, text: &str, is_error: bool, is_success: bool) {
        let t = text.to_string();
        self.main_win.with_state(|s| {
            s.status_text = t;
            s.status_is_error = is_error;
            s.status_is_success = is_success;
        });
    }

    pub(super) fn remember_context(&mut self, text: &str) {
        let trimmed = text.trim();
        let len = trimmed.chars().count();
        if (12..=420).contains(&len) && !is_single_word(trimmed) {
            self.last_context_sentence = Some(trimmed.to_string());
        }
    }

    pub(super) fn context_for_word(&self, word: &str) -> Option<String> {
        let w = word.trim().to_lowercase();
        if w.chars().count() < 2 {
            return None;
        }
        self.last_context_sentence.as_ref().and_then(|ctx| {
            if ctx.to_lowercase().contains(&w) {
                Some(ctx.clone())
            } else {
                None
            }
        })
    }

    pub(super) fn apply_profile_change(&mut self, profile: ModelProfile, reload_if_local: bool) {
        reset_endpoint_caps();
        self.engine.set_model(profile.settings.model_path.clone());
        self.engine.set_preference(&profile.inference_device);
        self.ocr_vl_engine.set_preference(&profile.inference_device);
        if profile.settings.backend == "cloud" {
            self.engine.unload();
            self.model_state = "cloud".into();
            self.arm_idle_timer();
        } else if reload_if_local && self.engine.is_ready() {
            self.worker.send(WorkerCmd::LoadLocal {
                model_path: profile.settings.model_path.clone(),
                inference_device: profile.inference_device.clone(),
                force_reload: true,
            });
        } else {
            self.model_state = "idle".into();
        }
        self.sync_main_view();
    }

    pub(super) fn apply_theme_palette(&mut self, dark: bool) {
        self.palette = Palette::for_dark(dark);
        self.popup.update_theme(self.palette);
        self.spotlight.update_palette(self.palette);
        self.snip_pins.update_palette(self.palette);
        if let Some(ref qb) = self.quick_bar {
            qb.set_theme(self.palette);
        }
        self.sync_main_view();
    }

    pub(super) fn flush_pending_geom(&mut self) {
        if let Some((x, y, w, h, max)) = self.pending_geom.take() {
            self.preferences.window_x = Some(x);
            self.preferences.window_y = Some(y);
            self.preferences.window_width = w;
            self.preferences.window_height = h;
            self.preferences.maximized = max;
            let _ = save_preferences(&self.preferences, None);
        }
    }
}

// ---------------------------------------------------------------------------
// Formatting Helpers
// ---------------------------------------------------------------------------

pub(super) fn format_regular_markdown(
    raw: &RichText,
    enabled: bool,
    is_streaming: bool,
) -> RichText {
    if !enabled {
        return raw.clone();
    }
    render_translation_markdown_if_needed(&raw.text, is_streaming).unwrap_or_else(|| raw.clone())
}

pub(super) fn shorten_label(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = chars[..max_chars.saturating_sub(1)].iter().collect();
        out.push('…');
        out
    }
}

pub(super) fn shorten_model_filename(name: &str) -> String {
    let base = name
        .strip_suffix(".gguf")
        .or_else(|| name.strip_suffix(".GGUF"))
        .unwrap_or(name);
    let compact = base.replace("-Q4_K_M", "").replace("-q4_k_m", "");
    shorten_label(&compact, 18)
}

pub(super) fn format_tray_tooltip(
    settings: &ModelSettings,
    default_model_path: &std::path::Path,
) -> String {
    if settings.backend == "cloud" {
        let model = settings.cloud.model.trim();
        if model.is_empty() {
            format!("{PRODUCT_NAME} · 云端未配置")
        } else {
            format!("{PRODUCT_NAME} · {}", shorten_label(model, 40))
        }
    } else {
        let mp = settings.model_path.as_deref().unwrap_or(default_model_path);
        let stem = mp
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Hy-MT2".into());
        format!("{PRODUCT_NAME} · 本地 GGUF ({})", shorten_label(&stem, 36))
    }
}
