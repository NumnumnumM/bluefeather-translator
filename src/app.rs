//! Zero-polling event-driven application controller wiring Direct2D UI,
//! local/cloud streaming translation engines, SQLite history/cache,
//! native Win32 hooks (hotkeys, WH_MOUSE_LL, UIA, SetWinEventHook),
//! SAPI5 speech, Tesseract OCR, and system tray.

use crate::core::backend::{
    IncrementalCallbacks, TranslationBackend, TranslationEngine, TranslationError, VisionMode,
    MAX_SOURCE_CHARS,
};
use crate::core::cloud::{
    cloud_models_url, fetch_cloud_models_with_client, is_qwen_mt_model, CloudBackend,
    CloudClientPool,
};
use crate::core::config::{
    app_data_dir, cloud_provider_origin, load_display_settings, load_glossary,
    load_interaction_settings, load_legacy_model_settings, load_preferences, save_display_settings,
    save_glossary, save_interaction_settings, save_preferences, validate_cloud_settings,
    DisplaySettings, InteractionSettings, ModelProfile, ModelProfilesStore, ModelSettings,
    Preferences,
};
use crate::core::diff::render_inline_diff_rich;
use crate::core::doc_file::{
    default_output_path, translate_document_file, DocFileFormat, DocOutputMode,
};
use crate::core::glossary::Glossary;
use crate::core::history::{cache_key, now_unix_secs, HistoryRecord, HistoryStore};
use crate::core::languages::{
    is_single_word, is_word, language_label, looks_like_wrong_target_language,
    resolve_document_target, resolve_target,
};
use crate::core::local_engine::{app_directory, LocalEngine, MODEL_FILE};
use crate::core::local_ocr_engine::{
    clean_paddle_ocr_output, LocalOcrEngine, LocalOcrTask, LOCAL_OCR_MAX_EDGE,
};
use crate::core::markdown::{
    has_complex_formula_or_table, has_markdown_syntax, render_translation_markdown,
};
use crate::core::preview_html::build_render_message_json;
use crate::core::prompt::{
    build_polish_instruction, build_word_card_prompt_template, build_word_deep_prompt_template,
    compose_effective_prompt, compose_prompt_with_tm_hints, polish_prompt_template, PolishMode,
    TranslationTone, WORD_PROMPT,
};
use crate::core::rich_text::RichText;
use crate::core::tm::{format_tm_prompt_hints, is_exact_tm_hit, split_sentences, TmMatch};
use crate::core::updater::{self, ReleaseInfo, DEFAULT_GITHUB_REPO};
use crate::core::word_card::{format_word_card_rich, merge_deep_analysis};
use crate::core::{APP_VERSION, CONTACT_EMAIL, PRODUCT_NAME};
use crate::platform::clipboard::{
    clipboard_has_unicode_text, copy_formatted_text, paste_replacement_to_foreground,
    read_clipboard_image_bgra,
};
use crate::platform::double_tap::{DoubleTapHook, DoubleTapModifier};
use crate::platform::fullscreen::is_foreground_fullscreen;
use crate::platform::hotkeys::{HotkeyAction, HotkeyManager};
use crate::platform::lifecycle::{SingleInstance, StartupRegistration};
use crate::platform::mouse_hook::{MouseEvent, MouseHook};
use crate::platform::screenshot::{
    capture_region_bgra, capture_region_gray, check_tesseract_available,
    composite_bgra_over_white_to_gray, crop_snapshots_bgra, crop_snapshots_bgra_to_gray,
    decode_image_file_bgra, effective_dpi_for_rect, encode_bgra_to_png_bytes,
    is_supported_image_file, run_ocr_with_engine, run_ocr_with_engine_and_dpi,
    snapshot_all_monitors_bgra, winrt_ocr_available, MonitorSnapshotBgra, DEFAULT_VISION_MAX_EDGE,
};
use crate::platform::speech::Speech;
use crate::platform::theme::{
    application_name, is_system_dark_mode, open_shell_target, sync_app_theme_mode,
};
use crate::platform::tray::{TrayEvent, TrayIcon, TrayQuickEvent};
use crate::platform::uia::UiaReader;
use crate::platform::winhttp::ProxyMode;
use crate::ui::dialogs::{
    confirm_yes_no, open_aligned_reading, open_cloud_model_picker_dialog,
    open_compare_dialog_with_events, open_glossary_dialog, open_history_dialog,
    open_interaction_dialog_with_spotlight, open_model_manager_dialog, open_profile_name_dialog,
    open_prompt_dialog, open_source_editor, open_update_dialog, open_update_mirror_dialog,
    open_update_status_dialog, open_vocab_review_dialog, pick_gguf_file, pick_image_or_doc_file,
    show_error, show_info, CompareEvent, CompareUpdate, PreviewDialog, UpdateDialogOutcome,
    UpdateStatusAction, UpdateStatusKind,
};
use crate::ui::main_window::{MainAction, MainViewState, MainWindow, SettingsSection, WM_APP_EVENT};
use crate::ui::overlay::{
    close_screen_overlay, is_overlay_active, open_screen_overlay_for_kind, OverlayCaptureKind,
};
use crate::ui::palette::Palette;
use crate::ui::popup::{PopupAction, SelectionPopup};
use crate::ui::quick_bar::{
    DockEdge, QuickBar, QuickBarAction, QuickBarEvent, QuickBarPlacement,
};
use crate::ui::snip_pin::{
    copy_bgra_to_clipboard, crop_snapshots_to_bgra, PinnedImage, SnipPinEvent, SnipPinManager,
};
use crate::ui::spotlight::{SpotlightBar, SpotlightEvent};
use crate::ui::webview_preview::{
    build_embedded_asset_resolver, build_preview_theme_json, detect_webview2_version,
    is_allowed_external_url, AssetResolver, WebViewEnvHub,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, POINT, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::UI::Accessibility::{
    SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_ESCAPE, VK_MENU, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetAncestor, GetCursorPos, IsWindowVisible, KillTimer,
    MsgWaitForMultipleObjects, PeekMessageW, PostMessageW, PostQuitMessage, SetTimer,
    TranslateMessage, WindowFromPoint, EVENT_SYSTEM_FOREGROUND, GA_ROOT, MSG, PM_REMOVE,
    QS_ALLINPUT, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_KEYDOWN, WM_QUIT,
};

const TIMER_IDLE_UNLOAD: usize = 1001;
const TIMER_MAIN_COPY_FEEDBACK: usize = 1002;
const TIMER_POPUP_COPY_FEEDBACK: usize = 1003;
const TIMER_GEOM_SAVE: usize = 1004;
const TIMER_POPUP_SRC_COPY_FEEDBACK: usize = 1005;
const TIMER_AUTO_UPDATE_CHECK: usize = 1006;
const TIMER_SPOTLIGHT_COPY_FEEDBACK: usize = 1007;

// ---------------------------------------------------------------------------
// Cross-thread Event Bus (strictly push-based, zero polling)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobOrigin {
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
    fn is_main(self) -> bool {
        matches!(
            self,
            Self::Main | Self::MainWordCard | Self::MainBackTranslate | Self::MainPolish(_)
        )
    }

    fn is_spotlight(self) -> bool {
        self == Self::Spotlight
    }

    fn is_word_card(self) -> bool {
        matches!(self, Self::MainWordCard | Self::PopupWordCard)
    }

    fn is_word_card_deep(self) -> bool {
        self == Self::PopupWordCardDeep
    }

    fn polish_mode(self) -> Option<PolishMode> {
        match self {
            Self::MainPolish(m) | Self::PopupPolish(m) => Some(m),
            _ => None,
        }
    }

    fn history_kind(self) -> &'static str {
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

fn resolve_dark_mode(theme_mode: &str) -> bool {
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

enum AppEvent {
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
    SpeechFinished,
    UiaHoverResult {
        serial: u64,
        hwnd: isize,
        x: i32,
        y: i32,
        text: Option<RichText>,
    },
    UiaRichResult {
        job_id: u64,
        text: RichText,
    },
    OverlayCaptureFinished(Option<(OverlayCaptureKind, RECT, POINT, Arc<Vec<MonitorSnapshotBgra>>)>),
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
struct EventBridge {
    tx: mpsc::Sender<AppEvent>,
    hwnd: Arc<AtomicIsize>,
}

impl EventBridge {
    fn new(tx: mpsc::Sender<AppEvent>) -> Self {
        Self {
            tx,
            hwnd: Arc::new(AtomicIsize::new(0)),
        }
    }

    fn attach_hwnd(&self, hwnd: HWND) {
        self.hwnd.store(hwnd.0 as isize, Ordering::Release);
    }

    fn send(&self, ev: AppEvent) {
        let _ = self.tx.send(ev);
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as _), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Foreground Window Change WinEvent Hook (replaces 35ms focus polling)
// ---------------------------------------------------------------------------

thread_local! {
    static FG_BRIDGE: RefCell<Option<EventBridge>> = const { RefCell::new(None) };
}

unsafe extern "system" fn fg_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    FG_BRIDGE.with(|cell| {
        if let Some(ref b) = *cell.borrow() {
            b.send(AppEvent::ForegroundChanged(hwnd.0 as isize));
        }
    });
}

// ---------------------------------------------------------------------------
// Latest-Only UIA Background Worker
// ---------------------------------------------------------------------------

enum UiaTask {
    Hover {
        serial: u64,
        hwnd: isize,
        x: i32,
        y: i32,
    },
    Rich {
        job_id: u64,
        hwnd: isize,
        x: i32,
        y: i32,
        fallback: RichText,
    },
    Shutdown,
}

struct UiaWorker {
    bridge: EventBridge,
    slot: Arc<(Mutex<Option<UiaTask>>, Condvar)>,
    latest_serial: Arc<Mutex<u64>>,
    handle: Option<JoinHandle<()>>,
}

impl UiaWorker {
    fn start(bridge: EventBridge) -> Self {
        let slot = Arc::new((Mutex::new(None::<UiaTask>), Condvar::new()));
        let latest_serial = Arc::new(Mutex::new(0u64));
        let slot_bg = Arc::clone(&slot);
        let serial_bg = Arc::clone(&latest_serial);
        let bridge_bg = bridge.clone();

        let handle = thread::Builder::new()
            .name("uia-worker".into())
            .spawn(move || {
                // Keep the worker loop alive in graceful fallback mode even if UIA/COM init fails
                // so `upgrade_rich` and `probe_hover` always reply and never hang the UI.
                let reader = UiaReader::new().ok();
                loop {
                    let task = {
                        let (lock, cv) = &*slot_bg;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.is_none() {
                            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        guard.take().unwrap()
                    };
                    match task {
                        UiaTask::Shutdown => break,
                        UiaTask::Hover { serial, hwnd, x, y } => {
                            let Some(ref reader) = reader else {
                                bridge_bg.send(AppEvent::UiaHoverResult {
                                    serial,
                                    hwnd,
                                    x,
                                    y,
                                    text: None,
                                });
                                continue;
                            };
                            // Brief settle window so target app finishes updating UIA selection range
                            thread::sleep(Duration::from_millis(25));
                            if *serial_bg.lock().unwrap_or_else(|e| e.into_inner()) != serial {
                                continue;
                            }
                            let mut found = reader.read(hwnd, x, y, false);
                            if found.is_none() {
                                thread::sleep(Duration::from_millis(55));
                                if *serial_bg.lock().unwrap_or_else(|e| e.into_inner()) != serial {
                                    continue;
                                }
                                found = reader.read(hwnd, x, y, false);
                            }
                            if *serial_bg.lock().unwrap_or_else(|e| e.into_inner()) != serial {
                                continue;
                            }
                            bridge_bg.send(AppEvent::UiaHoverResult {
                                serial,
                                hwnd,
                                x,
                                y,
                                text: found,
                            });
                        }
                        UiaTask::Rich {
                            job_id,
                            hwnd,
                            x,
                            y,
                            fallback,
                        } => {
                            let upgraded = match reader {
                                Some(ref reader) => reader
                                    .read(hwnd, x, y, true)
                                    .filter(|r| r.text.trim() == fallback.text.trim())
                                    .unwrap_or(fallback),
                                None => fallback,
                            };
                            bridge_bg.send(AppEvent::UiaRichResult {
                                job_id,
                                text: upgraded,
                            });
                        }
                    }
                }
            })
            .ok();

        Self {
            bridge,
            slot,
            latest_serial,
            handle,
        }
    }

    fn note_serial(&self, serial: u64) {
        *self.latest_serial.lock().unwrap_or_else(|e| e.into_inner()) = serial;
    }

    fn probe_hover(&self, serial: u64, hwnd: isize, x: i32, y: i32) {
        *self.latest_serial.lock().unwrap_or_else(|e| e.into_inner()) = serial;
        if self.handle.is_none() {
            self.bridge.send(AppEvent::UiaHoverResult {
                serial,
                hwnd,
                x,
                y,
                text: None,
            });
            return;
        }
        let (lock, cv) = &*self.slot;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(UiaTask::Hover { serial, hwnd, x, y });
        cv.notify_one();
    }

    fn upgrade_rich(&self, job_id: u64, hwnd: isize, x: i32, y: i32, fallback: RichText) {
        if self.handle.is_none() {
            self.bridge.send(AppEvent::UiaRichResult {
                job_id,
                text: fallback,
            });
            return;
        }
        let (lock, cv) = &*self.slot;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(UiaTask::Rich {
            job_id,
            hwnd,
            x,
            y,
            fallback,
        });
        cv.notify_one();
    }

    fn stop(&mut self) {
        let (lock, cv) = &*self.slot;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(UiaTask::Shutdown);
        cv.notify_one();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Translation & Local Engine Background Worker
// ---------------------------------------------------------------------------

struct TranslateJob {
    id: u64,
    origin: JobOrigin,
    source: RichText,
    target_code: String,
    glossary: Glossary,
    prompt_template: Option<String>,
    deep_base: Option<(String, Option<i64>)>,
    model_settings: ModelSettings,
    inference_device: String,
    use_cache: bool,
    save_history: bool,
    tm_enabled: bool,
    tone: String,
    cancel: Arc<AtomicBool>,
}

struct DocJob {
    id: u64,
    input_path: PathBuf,
    output_path: PathBuf,
    mode: DocOutputMode,
    target_code: String,
    glossary: Glossary,
    prompt_template: Option<String>,
    model_settings: ModelSettings,
    inference_device: String,
    cancel: Arc<AtomicBool>,
}

enum WorkerCmd {
    LoadLocal {
        model_path: Option<PathBuf>,
        inference_device: String,
        force_reload: bool,
    },
    UnloadLocal,
    IdleUnload,
    Translate(TranslateJob),
    TranslateDoc(DocJob),
    Shutdown,
}

struct TranslationWorker {
    tx: mpsc::Sender<WorkerCmd>,
    handle: Option<JoinHandle<()>>,
}

impl TranslationWorker {
    fn start(
        engine: Arc<LocalEngine>,
        ocr_vl_engine: Arc<LocalOcrEngine>,
        cloud_pool: Arc<CloudClientPool>,
        history: Arc<HistoryStore>,
        bridge: EventBridge,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<WorkerCmd>();
        let handle = thread::Builder::new()
            .name("translation-worker".into())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        WorkerCmd::Shutdown => {
                            engine.close();
                            ocr_vl_engine.close();
                            break;
                        }
                        WorkerCmd::UnloadLocal => {
                            engine.unload();
                            ocr_vl_engine.unload();
                            bridge.send(AppEvent::ModelStatus {
                                state: "idle".into(),
                                message: Some("已卸载本地模型并释放内存。".into()),
                                is_error: false,
                            });
                        }
                        WorkerCmd::IdleUnload => {
                            ocr_vl_engine.unload();
                            if engine.is_ready() {
                                engine.unload();
                                bridge.send(AppEvent::ModelStatus {
                                    state: "idle".into(),
                                    message: Some("本地模型空闲已自动释放，下次翻译按需重新加载。".into()),
                                    is_error: false,
                                });
                            }
                        }
                        WorkerCmd::LoadLocal {
                            model_path,
                            inference_device,
                            force_reload,
                        } => {
                            engine.set_model(model_path);
                            engine.set_preference(&inference_device);
                            bridge.send(AppEvent::ModelStatus {
                                state: "loading".into(),
                                message: Some("正在加载本地模型…".into()),
                                is_error: false,
                            });
                            match engine.warm_up(force_reload) {
                                Ok(_) => {
                                    let (_, backend, fallback) = engine.active_info();
                                    let msg = match (backend.as_deref(), fallback) {
                                        (Some("vulkan"), _) => "本地模型已就绪（Vulkan GPU 加速）。".into(),
                                        (_, Some(reason)) => format!("本地模型已就绪（CPU 回退：{reason}）。"),
                                        _ => "本地模型已就绪（CPU 推理）。".into(),
                                    };
                                    bridge.send(AppEvent::ModelStatus {
                                        state: "ready".into(),
                                        message: Some(msg),
                                        is_error: false,
                                    });
                                }
                                Err(e) => {
                                    bridge.send(AppEvent::ModelStatus {
                                        state: "failed".into(),
                                        message: Some(e.message().to_string()),
                                        is_error: true,
                                    });
                                }
                            }
                        }
                        WorkerCmd::Translate(job) => {
                            run_translation_job(&engine, &cloud_pool, &history, &bridge, job);
                        }
                        WorkerCmd::TranslateDoc(job) => {
                            run_doc_job(&engine, &cloud_pool, &bridge, job);
                        }
                    }
                }
            })
            .ok();

        Self { tx, handle }
    }

    fn send(&self, cmd: WorkerCmd) {
        let _ = self.tx.send(cmd);
    }

    fn stop(&mut self) {
        let _ = self.tx.send(WorkerCmd::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_polish_streaming(
    engine_ref: &dyn TranslationEngine,
    text: &str,
    mode: PolishMode,
    cancel: &AtomicBool,
    bridge: &EventBridge,
    job_id: u64,
    origin: JobOrigin,
) -> Result<RichText, TranslationError> {
    let status = format!("正在{}…", mode.label());
    if text.chars().count() <= MAX_SOURCE_CHARS {
        let instruction = build_polish_instruction(mode, text);
        let mut on_part = |partial_str: &str| {
            bridge.send(AppEvent::TranslatePartial {
                id: job_id,
                origin,
                partial: RichText::plain(partial_str),
                status: status.clone(),
            });
        };
        return engine_ref
            .complete_instruction(&instruction, 0.5, Some(cancel), Some(&mut on_part))
            .map(RichText::plain);
    }

    let chunks: Vec<&str> = text
        .split("\n\n")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let total = chunks.len().max(1);
    let mut done_parts: Vec<String> = Vec::with_capacity(total);
    for (idx, chunk) in chunks.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(TranslationError::Cancelled);
        }
        let instruction = build_polish_instruction(mode, chunk);
        let prefix = if done_parts.is_empty() {
            String::new()
        } else {
            format!("{}\n\n", done_parts.join("\n\n"))
        };
        let mut on_part = |partial_str: &str| {
            let combined = format!("{prefix}{partial_str}");
            bridge.send(AppEvent::TranslatePartial {
                id: job_id,
                origin,
                partial: RichText::plain(combined),
                status: format!("正在{}（{}/{total}）…", mode.label(), idx + 1),
            });
        };
        let revised = engine_ref.complete_instruction(
            &instruction,
            0.5,
            Some(cancel),
            Some(&mut on_part),
        )?;
        done_parts.push(revised);
        bridge.send(AppEvent::TranslateProgress {
            id: job_id,
            origin,
            partial: RichText::plain(done_parts.join("\n\n")),
            done: idx + 1,
            total,
        });
    }
    Ok(RichText::plain(done_parts.join("\n\n")))
}

fn join_tm_targets(source_text: &str, matches: &[(String, TmMatch)], target_lang: &str) -> String {
    if matches.len() == 1 {
        return matches[0].1.target.clone();
    }
    let sep = if source_text.contains('\n')
        && source_text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count()
            == matches.len()
    {
        "\n"
    } else if matches!(target_lang, "zh" | "zh-Hant" | "ja") {
        ""
    } else {
        " "
    };
    matches
        .iter()
        .map(|(_, m)| m.target.trim())
        .collect::<Vec<_>>()
        .join(sep)
}

fn run_translation_job(
    engine: &LocalEngine,
    cloud_pool: &CloudClientPool,
    history: &HistoryStore,
    bridge: &EventBridge,
    job: TranslateJob,
) {
    let started = Instant::now();
    if job.cancel.load(Ordering::Relaxed) {
        bridge.send(AppEvent::TranslateCancelled {
            id: job.id,
            origin: job.origin,
        });
        return;
    }

    let source = job.source.strip();
    if source.text.trim().is_empty() {
        bridge.send(AppEvent::TranslateError {
            id: job.id,
            origin: job.origin,
            message: "请先输入或选中要翻译的文字。".into(),
        });
        return;
    }

    let is_wc = job.origin.is_word_card();
    let is_wc_deep = job.origin.is_word_card_deep();
    let polish_mode = job.origin.polish_mode();
    let effective_target = if let Some(pm) = polish_mode {
        format!("polish:{}", pm.code())
    } else if is_wc || is_wc_deep {
        match resolve_target(&source.text, &job.target_code) {
            Ok(c) => c,
            Err(e) => {
                bridge.send(AppEvent::TranslateError {
                    id: job.id,
                    origin: job.origin,
                    message: e,
                });
                return;
            }
        }
    } else {
        match resolve_document_target(&source.text, &job.target_code) {
            Ok(c) => c,
            Err(e) => {
                bridge.send(AppEvent::TranslateError {
                    id: job.id,
                    origin: job.origin,
                    message: e,
                });
                return;
            }
        }
    };

    let backend_name = job.model_settings.backend.as_str();
    let is_cloud_qwen_mt =
        backend_name == "cloud" && is_qwen_mt_model(&job.model_settings.cloud.model);
    let (model_identity, model_label) = if backend_name == "cloud" {
        let mut id = serde_json::json!({
            "backend": "cloud",
            "base_url": job.model_settings.cloud.base_url,
            "model": job.model_settings.cloud.model,
        });
        if is_cloud_qwen_mt {
            id["qwen_mt_protocol"] = serde_json::Value::String("translation_options_v1".into());
        }
        (id, format!("云端 · {}", job.model_settings.cloud.model))
    } else {
        let mp = job
            .model_settings
            .model_path
            .clone()
            .unwrap_or_else(|| engine.directory.join("model").join(MODEL_FILE));
        let label = mp
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| MODEL_FILE.into());
        (
            serde_json::json!({
                "backend": "local",
                "path": mp.to_string_lossy().to_lowercase(),
            }),
            label,
        )
    };
    let glossary_opt = if polish_mode.is_some()
        || (job.glossary.entries.is_empty() && !job.glossary.protect_literals)
    {
        None
    } else {
        Some(&job.glossary)
    };
    let prompt_for_cache = if is_wc {
        Some(WORD_PROMPT)
    } else if let Some(pm) = polish_mode {
        Some(polish_prompt_template(pm))
    } else {
        job.prompt_template.as_deref()
    };

    // 1. Check SQLite persistent cache (including 0ms cached Word Cards unless force-refreshed)
    if job.use_cache && is_wc {
        if let Ok(Some((rec_id, cached_raw, _fav))) =
            history.find_cached_word_card(&source.text, &effective_target)
        {
            bridge.send(AppEvent::TranslateDone {
                id: job.id,
                origin: job.origin,
                source,
                result: RichText::plain(cached_raw),
                segments: Vec::new(),
                target_code: effective_target,
                record_id: Some(rec_id),
                elapsed_ms: started.elapsed().as_millis() as u64,
                cached: true,
                tm_hit: false,
                vision_used: false,
            });
            return;
        }
    }
    let ckey = cache_key(
        &source,
        &effective_target,
        &model_identity,
        prompt_for_cache,
        glossary_opt,
    );
    if job.use_cache && !is_wc && !is_wc_deep {
        if let Ok(Some((cached_rt, cached_segs))) = history.cache_get_full(&ckey) {
            let poisoned_cache = polish_mode.is_none()
                && looks_like_wrong_target_language(
                    &source.text,
                    &cached_rt.text,
                    &effective_target,
                );
            if !poisoned_cache {
                let record_id = if job.save_history {
                    history
                        .record(
                            &source,
                            &cached_rt,
                            &effective_target,
                            &model_label,
                            job.origin.history_kind(),
                            &cached_segs,
                        )
                        .ok()
                        .flatten()
                } else {
                    None
                };
                bridge.send(AppEvent::TranslateDone {
                    id: job.id,
                    origin: job.origin,
                    source,
                    result: cached_rt,
                    segments: cached_segs,
                    target_code: effective_target,
                    record_id,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    cached: true,
                    tm_hit: false,
                    vision_used: false,
                });
                return;
            }
        }
    }

    // 1b. Sentence-level Translation Memory (TM) exact fast-path & fuzzy hints for regular translations
    let is_regular = !is_wc && !is_wc_deep && polish_mode.is_none();
    let mut effective_prompt_for_regular = job.prompt_template.clone();
    if job.tm_enabled && is_regular {
        let sentences = split_sentences(&source.text);
        let matches = history.lookup_sentence_tm(&source.text, &effective_target, &job.tone, 0.78);
        let all_exact = is_exact_tm_hit(&source.text, &sentences, &matches, !source.spans.is_empty());
        if all_exact {
            let joined = join_tm_targets(&source.text, &matches, &effective_target);
            let tm_rt = RichText::plain(joined);
            let record_id = if job.save_history {
                history
                    .record(
                        &source,
                        &tm_rt,
                        &effective_target,
                        &model_label,
                        job.origin.history_kind(),
                        &[],
                    )
                    .ok()
                    .flatten()
            } else {
                None
            };
            bridge.send(AppEvent::TranslateDone {
                id: job.id,
                origin: job.origin,
                source,
                result: tm_rt,
                segments: Vec::new(),
                target_code: effective_target,
                record_id,
                elapsed_ms: started.elapsed().as_millis() as u64,
                cached: false,
                tm_hit: true,
                vision_used: false,
            });
            return;
        }
        let fuzzy: Vec<TmMatch> = matches.into_iter().map(|(_, m)| m).collect();
        if !fuzzy.is_empty() && !is_cloud_qwen_mt {
            let hints = format_tm_prompt_hints(&fuzzy, 3);
            if !hints.is_empty() {
                effective_prompt_for_regular =
                    compose_prompt_with_tm_hints(job.prompt_template.as_deref(), &hints);
            }
        }
    }

    // 2. Acquire active engine (cloud via persistent WinHTTP pool, or local)
    let cloud_backend: Option<CloudBackend>;
    let local_backend: Option<Arc<crate::core::local_engine::LlamaCppBackend>>;

    if backend_name == "cloud" {
        let validated = match validate_cloud_settings(&job.model_settings.cloud) {
            Ok(v) => v,
            Err(e) => {
                bridge.send(AppEvent::TranslateError {
                    id: job.id,
                    origin: job.origin,
                    message: e,
                });
                return;
            }
        };
        match cloud_pool.backend(&validated.base_url, &validated.model, &validated.api_key, 120) {
            Ok(cb) => {
                cloud_backend = Some(cb);
                local_backend = None;
            }
            Err(e) => {
                bridge.send(AppEvent::TranslateError {
                    id: job.id,
                    origin: job.origin,
                    message: e.message().to_string(),
                });
                return;
            }
        }
    } else {
        engine.set_model(job.model_settings.model_path.clone());
        engine.set_preference(&job.inference_device);
        if engine.needs_load() {
            bridge.send(AppEvent::ModelStatus {
                state: "loading".into(),
                message: Some("正在加载本地模型…".into()),
                is_error: false,
            });
            bridge.send(AppEvent::TranslateWaiting {
                id: job.id,
                origin: job.origin,
                status: "正在加载本地模型，请稍候…".into(),
            });
        }
        match engine.warm_up(false) {
            Ok(lb) => {
                bridge.send(AppEvent::ModelStatus {
                    state: "ready".into(),
                    message: None,
                    is_error: false,
                });
                local_backend = Some(lb);
                cloud_backend = None;
            }
            Err(e) => {
                bridge.send(AppEvent::ModelStatus {
                    state: "failed".into(),
                    message: Some(e.message().to_string()),
                    is_error: true,
                });
                bridge.send(AppEvent::TranslateError {
                    id: job.id,
                    origin: job.origin,
                    message: e.message().to_string(),
                });
                return;
            }
        }
    }

    if job.cancel.load(Ordering::Relaxed) {
        bridge.send(AppEvent::TranslateCancelled {
            id: job.id,
            origin: job.origin,
        });
        return;
    }

    // 3. Execute streaming translation / polish / word card
    let engine_ref: &dyn TranslationEngine = if let Some(ref cb) = cloud_backend {
        cb
    } else {
        local_backend.as_deref().unwrap()
    };

    let mut segments: Vec<(RichText, RichText)> = Vec::new();
    let res: Result<RichText, TranslationError> = if let Some(pm) = polish_mode {
        run_polish_streaming(
            engine_ref,
            &source.text,
            pm,
            &job.cancel,
            bridge,
            job.id,
            job.origin,
        )
    } else if is_wc_deep {
        let base_raw = job
            .deep_base
            .as_ref()
            .map(|(b, _)| b.clone())
            .unwrap_or_default();
        let prompt_tpl = job
            .prompt_template
            .clone()
            .unwrap_or_else(|| build_word_deep_prompt_template(None));
        let base_for_stream = base_raw.clone();
        let mut on_part = |partial_str: &str| {
            let merged = merge_deep_analysis(&base_for_stream, partial_str);
            bridge.send(AppEvent::TranslatePartial {
                id: job.id,
                origin: job.origin,
                partial: RichText::plain(merged),
                status: "正在深度解析词根与近义辨析…".into(),
            });
        };
        engine_ref
            .translate_plain(
                &source.text,
                &effective_target,
                Some(prompt_tpl.as_str()),
                "",
                Some(&job.cancel),
                Some(&mut on_part),
            )
            .map(|deep| RichText::plain(merge_deep_analysis(&base_raw, &deep)))
    } else if is_wc {
        let prompt_tpl = job
            .prompt_template
            .as_deref()
            .unwrap_or(WORD_PROMPT);
        let mut on_part = |partial_str: &str| {
            bridge.send(AppEvent::TranslatePartial {
                id: job.id,
                origin: job.origin,
                partial: RichText::plain(partial_str),
                status: "正在生成词卡…".into(),
            });
        };
        engine_ref
            .translate_plain(
                &source.text,
                &effective_target,
                Some(prompt_tpl),
                "",
                Some(&job.cancel),
                Some(&mut on_part),
            )
            .map(RichText::plain)
    } else {
        let glossary_opt = if job.glossary.entries.is_empty() {
            None
        } else {
            Some(&job.glossary)
        };
        let mut on_partial = |partial: RichText| {
            bridge.send(AppEvent::TranslatePartial {
                id: job.id,
                origin: job.origin,
                partial,
                status: "正在流式翻译…".into(),
            });
        };
        let mut on_progress = |partial: RichText, done: usize, total: usize| {
            bridge.send(AppEvent::TranslateProgress {
                id: job.id,
                origin: job.origin,
                partial,
                done,
                total,
            });
        };
        let mut on_segment = |src: RichText, tr: RichText| {
            segments.push((src, tr));
        };
        engine_ref.translate_incrementally(
            &source,
            &effective_target,
            glossary_opt,
            effective_prompt_for_regular.as_deref(),
            Some(&job.cancel),
            IncrementalCallbacks {
                on_partial: Some(&mut on_partial),
                on_progress: Some(&mut on_progress),
                on_segment: Some(&mut on_segment),
            },
        )
    };

    match res {
        Ok(translated) => {
            if job.cancel.load(Ordering::Relaxed) {
                bridge.send(AppEvent::TranslateCancelled {
                    id: job.id,
                    origin: job.origin,
                });
                return;
            }
            let wrong_lang = is_regular
                && looks_like_wrong_target_language(
                    &source.text,
                    &translated.text,
                    &effective_target,
                );
            if job.use_cache && !is_wc && !is_wc_deep && !wrong_lang {
                let _ = history.cache_put(&ckey, &translated, &segments);
            }
            if job.tm_enabled && is_regular && !wrong_lang {
                let _ = history.record_sentence_tm(
                    &source.text,
                    &translated.text,
                    &effective_target,
                    &job.tone,
                );
            }
            let record_id = if is_wc_deep {
                if let Some((_, Some(existing_id))) = job.deep_base {
                    let _ = history.update_record_result(existing_id, &translated);
                    Some(existing_id)
                } else if job.save_history {
                    history
                        .record(
                            &source,
                            &translated,
                            &effective_target,
                            &model_label,
                            job.origin.history_kind(),
                            &segments,
                        )
                        .ok()
                        .flatten()
                } else {
                    None
                }
            } else if job.save_history {
                history
                    .record(
                        &source,
                        &translated,
                        &effective_target,
                        &model_label,
                        job.origin.history_kind(),
                        &segments,
                    )
                    .ok()
                    .flatten()
            } else {
                None
            };
            bridge.send(AppEvent::TranslateDone {
                id: job.id,
                origin: job.origin,
                source,
                result: translated,
                segments,
                target_code: effective_target,
                record_id,
                elapsed_ms: started.elapsed().as_millis() as u64,
                cached: false,
                tm_hit: false,
                vision_used: false,
            });
        }
        Err(e) => {
            if e.is_cancelled() || job.cancel.load(Ordering::Relaxed) {
                bridge.send(AppEvent::TranslateCancelled {
                    id: job.id,
                    origin: job.origin,
                });
            } else {
                bridge.send(AppEvent::TranslateError {
                    id: job.id,
                    origin: job.origin,
                    message: e.message().to_string(),
                });
            }
        }
    }
}

fn run_doc_job(
    engine: &LocalEngine,
    cloud_pool: &CloudClientPool,
    bridge: &EventBridge,
    job: DocJob,
) {
    if job.cancel.load(Ordering::Relaxed) {
        bridge.send(AppEvent::DocFinished {
            id: job.id,
            output_path: job.output_path,
            result: Ok(0),
            cancelled: true,
        });
        return;
    }

    let cloud_backend: Option<CloudBackend>;
    let local_backend: Option<Arc<crate::core::local_engine::LlamaCppBackend>>;

    if job.model_settings.backend == "cloud" {
        let validated = match validate_cloud_settings(&job.model_settings.cloud) {
            Ok(v) => v,
            Err(e) => {
                bridge.send(AppEvent::DocFinished {
                    id: job.id,
                    output_path: job.output_path,
                    result: Err(e),
                    cancelled: false,
                });
                return;
            }
        };
        match cloud_pool.backend(&validated.base_url, &validated.model, &validated.api_key, 120) {
            Ok(cb) => {
                cloud_backend = Some(cb);
                local_backend = None;
            }
            Err(e) => {
                bridge.send(AppEvent::DocFinished {
                    id: job.id,
                    output_path: job.output_path,
                    result: Err(e.message().to_string()),
                    cancelled: false,
                });
                return;
            }
        }
    } else {
        engine.set_model(job.model_settings.model_path.clone());
        engine.set_preference(&job.inference_device);
        if engine.needs_load() {
            bridge.send(AppEvent::ModelStatus {
                state: "loading".into(),
                message: Some("正在加载本地模型以翻译文档…".into()),
                is_error: false,
            });
        }
        match engine.warm_up(false) {
            Ok(lb) => {
                bridge.send(AppEvent::ModelStatus {
                    state: "ready".into(),
                    message: None,
                    is_error: false,
                });
                local_backend = Some(lb);
                cloud_backend = None;
            }
            Err(e) => {
                bridge.send(AppEvent::ModelStatus {
                    state: "failed".into(),
                    message: Some(e.message().to_string()),
                    is_error: true,
                });
                bridge.send(AppEvent::DocFinished {
                    id: job.id,
                    output_path: job.output_path,
                    result: Err(e.message().to_string()),
                    cancelled: false,
                });
                return;
            }
        }
    }

    let engine_ref: &dyn TranslationEngine = if let Some(ref cb) = cloud_backend {
        cb
    } else {
        local_backend.as_deref().unwrap()
    };
    let glossary_opt = if job.glossary.entries.is_empty() && !job.glossary.protect_literals {
        None
    } else {
        Some(&job.glossary)
    };
    let mut on_progress = |done: usize, total: usize| {
        bridge.send(AppEvent::DocProgress {
            id: job.id,
            done,
            total,
        });
    };

    match translate_document_file(
        &job.input_path,
        &job.output_path,
        job.mode,
        engine_ref,
        &job.target_code,
        glossary_opt,
        job.prompt_template.as_deref(),
        Some(&job.cancel),
        &mut on_progress,
    ) {
        Ok(count) => bridge.send(AppEvent::DocFinished {
            id: job.id,
            output_path: job.output_path,
            result: Ok(count),
            cancelled: false,
        }),
        Err(e) => bridge.send(AppEvent::DocFinished {
            id: job.id,
            output_path: job.output_path,
            result: Err(e.message().to_string()),
            cancelled: e.is_cancelled() || job.cancel.load(Ordering::Relaxed),
        }),
    }
}

// ---------------------------------------------------------------------------
// Main Application Controller State
// ---------------------------------------------------------------------------

struct ActiveJob {
    id: u64,
    cancel: Arc<AtomicBool>,
}

struct PendingPopupTrigger {
    job_id: u64,
    source_hwnd: isize,
    anchor: POINT,
}

#[derive(Clone)]
struct WordCardSnapshot {
    selection: RichText,
    raw_result: String,
    target_code: String,
    record_id: Option<i64>,
    favourite: bool,
    badge: String,
}

struct App {
    app_dir: PathBuf,
    bridge: EventBridge,
    main_win: MainWindow,
    popup: SelectionPopup,
    spotlight: SpotlightBar,
    snip_pins: SnipPinManager,
    quick_bar: Option<QuickBar>,
    webview_env_hub: WebViewEnvHub,
    preview_asset_resolver: AssetResolver,
    webview2_version: Option<String>,
    preview_dialog: Rc<RefCell<Option<PreviewDialog>>>,
    main_result_preview_user_override: Option<bool>,
    tray: Option<TrayIcon>,
    hotkeys: Option<HotkeyManager>,
    double_tap: Option<DoubleTapHook>,
    mouse_hook: Option<MouseHook>,
    uia: UiaWorker,
    worker: TranslationWorker,
    engine: Arc<LocalEngine>,
    ocr_vl_engine: Arc<LocalOcrEngine>,
    cloud_pool: Arc<CloudClientPool>,
    history: Arc<HistoryStore>,
    profiles: ModelProfilesStore,
    speech: Rc<Speech>,
    startup: StartupRegistration,
    fg_hook: HWINEVENTHOOK,

    // Persisted configs
    palette: Palette,
    preferences: Preferences,
    display: DisplaySettings,
    interaction: InteractionSettings,
    glossary: Glossary,
    target_code: String,

    // Model & update UI state
    model_state: String,
    cloud_test_seq: u64,
    cloud_models_seq: u64,
    checking_update: bool,
    pending_update: Option<ReleaseInfo>,

    // Job tracking
    next_job_id: u64,
    main_job: Option<ActiveJob>,
    popup_job: Option<ActiveJob>,
    spotlight_job: Option<ActiveJob>,
    ocr_job: Option<ActiveJob>,
    pending_rich_trigger: Option<PendingPopupTrigger>,
    pending_replace: Option<(u64, isize, POINT)>,
    popup_is_screenshot: bool,

    // Current results (for Copy / Favourite / Aligned / Speech / BackTranslate / Compare)
    main_source: RichText,
    main_result: RichText,
    main_last_target: String,
    main_segments: Vec<(RichText, RichText)>,
    main_record_id: Option<i64>,
    main_favourite: bool,
    main_is_polish: bool,
    main_is_word_card: bool,
    polish_diff_enabled: bool,

    popup_segments: Vec<(RichText, RichText)>,
    popup_record_id: Option<i64>,
    popup_favourite: bool,
    popup_speaking: bool,
    spotlight_speaking: bool,
    popup_last_badge: String,
    popup_word_card_stack: Vec<WordCardSnapshot>,
    last_context_sentence: Option<String>,

    // Latest mouse serial to ignore stale UIA results
    latest_mouse_serial: u64,

    // Debounced window geometry
    pending_geom: Option<(i32, i32, i32, i32, bool)>,
    compare_review_open: bool,
    exiting: bool,
}

enum PopupImageSource {
    Snapshots {
        snapshots: Arc<Vec<MonitorSnapshotBgra>>,
        bounds: RECT,
    },
    Pinned(PinnedImage),
}

enum MainImageSource {
    File(PathBuf),
    Bgra {
        width: i32,
        height: i32,
        bgra: Vec<u8>,
    },
}

impl App {
    fn visible_modal_owner(&self) -> HWND {
        let hwnd = self.main_win.hwnd();
        if unsafe { IsWindowVisible(hwnd).as_bool() } {
            hwnd
        } else {
            HWND::default()
        }
    }

    fn alloc_job(&mut self) -> (u64, Arc<AtomicBool>) {
        self.next_job_id += 1;
        (self.next_job_id, Arc::new(AtomicBool::new(false)))
    }

    fn cancel_main_job(&mut self) {
        if let Some(j) = self.main_job.take() {
            j.cancel.store(true, Ordering::Relaxed);
            if self.popup_job.is_none() && self.spotlight_job.is_none() {
                self.cloud_pool.abort_active_requests();
            }
        }
    }

    fn cancel_popup_job(&mut self) {
        self.pending_rich_trigger = None;
        self.pending_replace = None;
        if let Some(j) = self.popup_job.take() {
            j.cancel.store(true, Ordering::Relaxed);
            if self.main_job.is_none() && self.spotlight_job.is_none() {
                self.cloud_pool.abort_active_requests();
            }
        }
        if let Some(j) = self.ocr_job.take() {
            j.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn cancel_spotlight_job(&mut self) {
        if let Some(j) = self.spotlight_job.take() {
            j.cancel.store(true, Ordering::Relaxed);
            if self.main_job.is_none() && self.popup_job.is_none() {
                self.cloud_pool.abort_active_requests();
            }
        }
    }

    fn format_regular_result(&self, raw: &RichText, is_streaming: bool) -> RichText {
        format_regular_markdown(raw, self.preferences.markdown_render_enabled, is_streaming)
    }

    fn preview_dialog_contains_hwnd(&self, hwnd: HWND) -> bool {
        self.preview_dialog
            .try_borrow()
            .ok()
            .is_some_and(|slot| slot.as_ref().is_some_and(|dlg| dlg.contains_hwnd(hwnd)))
    }

    fn quick_bar_contains_hwnd(&self, hwnd: HWND) -> bool {
        self.quick_bar
            .as_ref()
            .is_some_and(|qb| qb.contains_hwnd(hwnd))
    }

    fn quick_bar_contains_point(&self, x: i32, y: i32) -> bool {
        self.quick_bar
            .as_ref()
            .is_some_and(|qb| qb.contains_point(x, y))
    }

    fn own_window_hwnds(&self) -> Vec<HWND> {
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
        if let Ok(slot) = self.preview_dialog.try_borrow() {
            if let Some(ref dlg) = *slot {
                push_non_null(dlg.hwnd());
            }
        }
        out
    }

    fn refresh_quick_bar_fullscreen(&self) {
        if let Some(ref qb) = self.quick_bar {
            let own = self.own_window_hwnds();
            qb.set_fullscreen_hidden(is_foreground_fullscreen(&own));
        }
    }

    fn sync_side_button_hook(&self) {
        if let Some(ref mh) = self.mouse_hook {
            mh.set_side_button_enabled(
                side_button_enabled(&self.preferences.mouse_xbutton1_action),
                side_button_enabled(&self.preferences.mouse_xbutton2_action),
            );
        }
    }

    fn set_quick_bar_enabled(&mut self, enabled: bool) {
        self.preferences.quick_bar_enabled = enabled;
        let _ = save_preferences(&self.preferences, None);
        if let Some(ref qb) = self.quick_bar {
            qb.set_enabled(enabled);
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

    fn dispatch_quick_action(&mut self, action: QuickAction) {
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
            QuickAction::OpenMain => {
                self.main_win.show(self.preferences.maximized);
                self.refresh_quick_bar_fullscreen();
            }
            QuickAction::None => {}
        }
    }

    fn dispatch_quick_action_code(&mut self, code: &str) {
        self.dispatch_quick_action(parse_quick_action(code));
    }

    fn open_standalone_preview(&self, title: &str, raw_markdown: &str, streaming: bool) {
        open_standalone_preview_shared(
            &self.preview_dialog,
            self.main_win.hwnd(),
            &self.webview_env_hub,
            &self.preview_asset_resolver,
            self.palette,
            &self.display,
            title,
            raw_markdown,
            streaming,
        );
    }

    fn sync_preview_dialog_theme(&self) {
        if let Ok(slot) = self.preview_dialog.try_borrow() {
            if let Some(ref dlg) = *slot {
                let theme_json = build_preview_theme_json(self.palette, &self.display);
                dlg.set_theme(self.palette, &theme_json);
            }
        }
    }

    fn sync_preview_dialog_display(&self) {
        if let Ok(slot) = self.preview_dialog.try_borrow() {
            if let Some(ref dlg) = *slot {
                let theme_json = build_preview_theme_json(self.palette, &self.display);
                dlg.set_display(self.display.clone(), &theme_json);
            }
        }
    }

    fn reset_main_result_preview(&mut self) {
        self.main_result_preview_user_override = None;
        let _ = self.main_win.set_result_preview_active(false);
        self.main_win.set_result_preview_raw("", false);
    }

    fn prepare_main_result_preview_for_job(&mut self, likely_formula: bool) {
        self.main_result_preview_user_override = None;
        let prewarm = !self.main_is_word_card
            && self.preferences.auto_preview_formula
            && self.webview2_version.is_some()
            && likely_formula;
        self.main_win.prepare_result_preview_for_new_job(prewarm);
    }

    fn maybe_auto_preview_main_result(&mut self, raw: &str, streaming: bool) {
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

    fn refresh_live_counts(&self) {
        let due = self.history.vocab_srs_stats(now_unix_secs()).due_now;
        let tm_count = self.history.tm_entry_count();
        self.main_win.with_state(|s| {
            s.vocab_due_count = due;
            s.tm_entry_count = tm_count;
        });
    }

    fn refresh_main_result_display(&self) {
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
        if self.main_is_polish {
            if self.polish_diff_enabled {
                let (diff_rt, _) =
                    render_inline_diff_rich(&self.main_source.text, &self.main_result.text);
                self.main_win.set_result_rich(&diff_rt);
            } else {
                let rendered = self.format_regular_result(&self.main_result, false);
                self.main_win.set_result_rich(&rendered);
            }
        } else {
            let rendered = self.format_regular_result(&self.main_result, false);
            self.main_win.set_result_rich(&rendered);
        }
    }

    fn toggle_spotlight(&mut self) {
        let target = self.target_code.clone();
        let recent = self.preferences.recent_target_languages.clone();
        let shown = self.spotlight.toggle(None, &target, &recent, self.palette);
        if !shown {
            self.cancel_spotlight_job();
        }
    }

    fn effective_prompt(&self, custom: Option<&str>) -> Option<String> {
        compose_effective_prompt(custom, &self.preferences.tone)
    }

    fn arm_idle_timer(&self) {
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

    fn resolved_local_model_path(&self, settings: &ModelSettings) -> PathBuf {
        settings
            .model_path
            .clone()
            .unwrap_or_else(|| self.app_dir.join("model").join(MODEL_FILE))
    }

    fn compute_model_labels(&self) -> (String, String, String, String) {
        let profile = self.profiles.current();
        let s = &profile.settings;
        if s.backend == "cloud" {
            let configured = !s.cloud.base_url.trim().is_empty()
                && !s.cloud.model.trim().is_empty();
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

    fn compute_tray_tooltip(&self) -> String {
        let profile = self.profiles.current();
        let default_model = self.app_dir.join("model").join(MODEL_FILE);
        format_tray_tooltip_with_clicks(
            &profile.settings,
            &default_model,
            &self.preferences.tray_left_click,
            &self.preferences.tray_middle_click,
        )
    }

    fn open_vocab_review(&self, owner: HWND) {
        let speech = Rc::clone(&self.speech);
        open_vocab_review_dialog(
            owner,
            &self.history,
            self.palette,
            move |text| speech.speak(text),
        );
        self.refresh_live_counts();
    }

    fn start_update_check(&mut self, silent: bool) {
        if self.checking_update {
            return;
        }
        self.checking_update = true;
        if !silent {
            self.main_win.with_state(|s| s.checking_update = true);
        }
        let bridge = self.bridge.clone();
        let proxy_mode = ProxyMode::from_pref(&self.preferences.proxy_mode);
        let update_mirror = self.preferences.update_mirror.clone();
        let _ = thread::Builder::new().name("update-check".into()).spawn(move || {
            let res = updater::check_latest_release_with_options(
                DEFAULT_GITHUB_REPO,
                APP_VERSION,
                &update_mirror,
                proxy_mode,
            );
            bridge.send(AppEvent::UpdateChecked {
                result: res,
                silent,
            });
        });
    }

    fn present_update_dialog(&mut self, info: ReleaseInfo) {
        let can_hot_swap = std::env::current_exe()
            .ok()
            .is_some_and(|p| updater::can_hot_swap_exe(&p));
        let owner = self.visible_modal_owner();
        let outcome = open_update_dialog(
            owner,
            APP_VERSION,
            &info,
            &self.preferences.update_mirror,
            can_hot_swap,
            self.palette,
        );
        match outcome {
            UpdateDialogOutcome::LaunchHotSwap(exe_path) => {
                match updater::launch_after_hot_swap(&exe_path) {
                    Ok(()) => self.shutdown(),
                    Err(e) => show_error(self.main_win.hwnd(), "重启更新失败", &e),
                }
            }
            UpdateDialogOutcome::LaunchInstaller(installer_path) => {
                match updater::launch_silent_installer(&installer_path) {
                    Ok(()) => self.shutdown(),
                    Err(e) => show_error(self.main_win.hwnd(), "启动安装包失败", &e),
                }
            }
            UpdateDialogOutcome::SkippedVersion(ver) => {
                self.preferences.skipped_update_version = ver;
                let _ = save_preferences(&self.preferences, None);
                self.pending_update = None;
                self.sync_main_view();
            }
            UpdateDialogOutcome::OpenedBrowser => {
                let _ = open_shell_target(&info.html_url);
            }
            UpdateDialogOutcome::Later => {}
        }
    }

    fn sync_main_view(&self) {
        let profile = self.profiles.current();
        let (state, pill, detail_name, detail_dev) = self.compute_model_labels();
        let tray_tip = self.compute_tray_tooltip();
        let profiles_list = self.profiles.names();
        let active_name = self.profiles.active_name();
        let startup_en = self.startup.enabled();
        let selection_en = self.preferences.popup_enabled;
        let display = self.display.clone();
        let interaction = self.interaction.clone();
        let preferences = self.preferences.clone();
        let recent_langs = self.preferences.recent_target_languages.clone();
        let glossary = self.glossary.clone();
        let target_code = self.target_code.clone();
        let palette = self.palette;
        let available_update = self.pending_update.as_ref().map(|r| r.version.clone());
        let vocab_due_count = self.history.vocab_srs_stats(now_unix_secs()).due_now;
        let tm_entry_count = self.history.tm_entry_count();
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
            s.glossary = glossary;
            s.startup_enabled = startup_en;
            s.vocab_due_count = vocab_due_count;
            s.tm_entry_count = tm_entry_count;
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

    fn set_main_status(&self, text: &str, is_error: bool, is_success: bool) {
        let t = text.to_string();
        self.main_win.with_state(|s| {
            s.status_text = t;
            s.status_is_error = is_error;
            s.status_is_success = is_success;
        });
    }

    fn start_main_translation(&mut self, word_card: bool) {
        let plain = self.main_win.get_source_text();
        if plain.trim().is_empty() {
            self.set_main_status("请先在左侧输入要翻译的内容。", true, false);
            return;
        }
        if word_card && !is_word(&plain) {
            self.set_main_status("词卡仅适用于单个词或短词组。", true, false);
            return;
        }
        let source = RichText::plain(plain);
        let src_lower = source.text.to_lowercase();
        let hits = self
            .glossary
            .active_entries(&self.target_code)
            .iter()
            .filter(|e| src_lower.contains(&e.source.to_lowercase()))
            .count();
        self.cancel_main_job();
        let (id, cancel) = self.alloc_job();
        self.main_job = Some(ActiveJob {
            id,
            cancel: Arc::clone(&cancel),
        });
        self.main_source = source.clone();
        self.main_result = RichText::default();
        self.main_segments.clear();
        self.main_record_id = None;
        self.main_favourite = false;
        self.main_is_polish = false;
        self.main_is_word_card = word_card;
        let likely_formula = !word_card && has_complex_formula_or_table(&source.text);
        self.prepare_main_result_preview_for_job(likely_formula);

        let profile = self.profiles.current();
        self.main_win.with_state(|s| {
            s.translating = true;
            s.has_result = false;
            s.has_segments = false;
            s.is_polish_result = false;
            s.result_can_preview = !word_card;
            s.is_favourite = false;
            s.result_badge.clear();
            s.glossary_hits = hits;
            s.status_text = if word_card {
                "正在生成词卡…".into()
            } else {
                "正在翻译…".into()
            };
            s.status_is_error = false;
            s.status_is_success = false;
        });
        self.main_win.set_result_compact(word_card);
        self.main_win.set_result_rich(&RichText::default());
        if !word_card {
            self.remember_context(&source.text);
        }

        let effective_tpl = if word_card {
            let ctx = self.context_for_word(&source.text);
            Some(build_word_card_prompt_template(ctx.as_deref()))
        } else {
            self.effective_prompt(profile.settings.prompt_template.as_deref())
        };
        self.worker.send(WorkerCmd::Translate(TranslateJob {
            id,
            origin: if word_card {
                JobOrigin::MainWordCard
            } else {
                JobOrigin::Main
            },
            source,
            target_code: self.target_code.clone(),
            glossary: self.glossary.clone(),
            prompt_template: effective_tpl,
            deep_base: None,
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            use_cache: self.preferences.cache_enabled,
            save_history: self.preferences.history_enabled,
            tm_enabled: self.preferences.tm_enabled && !word_card,
            tone: self.preferences.tone.clone(),
            cancel,
        }));
    }

    fn start_main_polish(&mut self, mode: PolishMode) {
        let plain = self.main_win.get_source_text();
        if plain.trim().is_empty() {
            self.set_main_status("请先在左侧输入要润色的内容。", true, false);
            return;
        }
        let source = RichText::plain(plain);
        self.cancel_main_job();
        let (id, cancel) = self.alloc_job();
        self.main_job = Some(ActiveJob {
            id,
            cancel: Arc::clone(&cancel),
        });
        self.main_source = source.clone();
        self.main_result = RichText::default();
        self.main_segments.clear();
        self.main_record_id = None;
        self.main_favourite = false;
        self.main_is_polish = true;
        self.main_is_word_card = false;
        self.reset_main_result_preview();

        let profile = self.profiles.current();
        self.main_win.with_state(|s| {
            s.translating = true;
            s.has_result = false;
            s.has_segments = false;
            s.is_polish_result = false;
            s.result_can_preview = true;
            s.is_favourite = false;
            s.result_badge.clear();
            s.glossary_hits = 0;
            s.status_text = format!("正在{}…", mode.label());
            s.status_is_error = false;
            s.status_is_success = false;
        });
        self.main_win.set_result_compact(false);
        self.main_win.set_result_rich(&RichText::default());

        self.worker.send(WorkerCmd::Translate(TranslateJob {
            id,
            origin: JobOrigin::MainPolish(mode),
            source,
            target_code: format!("polish:{}", mode.code()),
            glossary: Glossary::default(),
            prompt_template: None,
            deep_base: None,
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            use_cache: self.preferences.cache_enabled,
            save_history: self.preferences.history_enabled,
            tm_enabled: false,
            tone: self.preferences.tone.clone(),
            cancel,
        }));
    }

    fn start_main_back_translate(&mut self) {
        if self.main_result.text.trim().is_empty() {
            self.set_main_status("暂无可回译校验的译文。", true, false);
            return;
        }
        let back_source = self.main_result.clone();
        let back_target = if self.main_last_target == "zh" || self.main_last_target == "zh-Hant" {
            "en".to_string()
        } else if !self.main_last_target.is_empty() && !self.main_last_target.starts_with("polish:") {
            "zh".to_string()
        } else {
            resolve_document_target(&back_source.text, "auto").unwrap_or_else(|_| "zh".into())
        };

        self.cancel_main_job();
        let (id, cancel) = self.alloc_job();
        self.main_job = Some(ActiveJob {
            id,
            cancel: Arc::clone(&cancel),
        });
        self.main_segments.clear();
        self.main_record_id = None;
        self.main_favourite = false;
        self.main_is_polish = false;
        self.main_is_word_card = false;
        self.reset_main_result_preview();

        let profile = self.profiles.current();
        let lang_lbl = language_label(&back_target).unwrap_or("原文语言");
        self.main_win.with_state(|s| {
            s.translating = true;
            s.has_result = false;
            s.has_segments = false;
            s.is_polish_result = false;
            s.result_can_preview = true;
            s.is_favourite = false;
            s.result_badge.clear();
            s.status_text = format!("正在回译校验为{lang_lbl}…");
            s.status_is_error = false;
            s.status_is_success = false;
        });
        self.main_win.set_result_compact(false);
        self.main_win.set_result_rich(&RichText::default());

        let effective_tpl = self.effective_prompt(profile.settings.prompt_template.as_deref());
        self.worker.send(WorkerCmd::Translate(TranslateJob {
            id,
            origin: JobOrigin::MainBackTranslate,
            source: back_source,
            target_code: back_target,
            glossary: self.glossary.clone(),
            prompt_template: effective_tpl,
            deep_base: None,
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            use_cache: self.preferences.cache_enabled,
            save_history: false,
            tm_enabled: false,
            tone: self.preferences.tone.clone(),
            cancel,
        }));
    }

    fn remember_context(&mut self, text: &str) {
        let trimmed = text.trim();
        let len = trimmed.chars().count();
        if (12..=420).contains(&len) && !is_single_word(trimmed) {
            self.last_context_sentence = Some(trimmed.to_string());
        }
    }

    fn context_for_word(&self, word: &str) -> Option<String> {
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

    #[allow(clippy::too_many_arguments)]
    fn start_popup_translation(
        &mut self,
        source: RichText,
        source_hwnd: isize,
        anchor: POINT,
        origin: JobOrigin,
        dismiss_on_focus_loss: bool,
        target_override: Option<String>,
    ) {
        self.start_popup_translation_ex(
            source,
            source_hwnd,
            anchor,
            origin,
            dismiss_on_focus_loss,
            target_override,
            false,
            false,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn start_popup_translation_ex(
        &mut self,
        source: RichText,
        source_hwnd: isize,
        anchor: POINT,
        origin: JobOrigin,
        dismiss_on_focus_loss: bool,
        target_override: Option<String>,
        force_refresh: bool,
        preserve_wc_stack: bool,
    ) {
        self.cancel_popup_job();
        if !preserve_wc_stack {
            self.popup_word_card_stack.clear();
        }
        let (id, cancel) = self.alloc_job();
        self.popup_job = Some(ActiveJob {
            id,
            cancel: Arc::clone(&cancel),
        });
        self.popup_segments.clear();
        self.popup_record_id = None;
        self.popup_favourite = false;
        self.popup_speaking = false;
        self.popup_last_badge.clear();
        self.popup.set_speaking_state(false);
        self.popup_is_screenshot = origin == JobOrigin::Screenshot;

        if !origin.is_word_card() && !origin.is_word_card_deep() {
            self.remember_context(&source.text);
        }

        let effective_target = target_override.unwrap_or_else(|| self.target_code.clone());

        let heading_owned: String;
        let heading: &str = match origin {
            JobOrigin::Screenshot => "截屏翻译",
            JobOrigin::PopupWordCard | JobOrigin::PopupWordCardDeep => "词卡释义",
            JobOrigin::Replace => "原地替换",
            JobOrigin::PopupPolish(pm) => {
                heading_owned = format!("润色 · {}", pm.label());
                &heading_owned
            }
            _ => "译文",
        };
        let status_owned: String;
        let status: &str = if let Some(pm) = origin.polish_mode() {
            status_owned = format!("正在{}…", pm.label());
            &status_owned
        } else if origin.is_word_card() {
            "正在生成词卡…"
        } else if origin == JobOrigin::Replace {
            "正在翻译并原地替换…"
        } else {
            "正在翻译…"
        };
        self.popup.start_card(
            source.clone(),
            source_hwnd,
            anchor.x,
            anchor.y,
            heading,
            status,
            origin == JobOrigin::Screenshot,
            dismiss_on_focus_loss,
        );
        if origin.polish_mode().is_none() {
            self.popup.set_target_code(&effective_target);
        }
        if origin.is_word_card() {
            self.popup
                .set_word_card_mode(true, !self.popup_word_card_stack.is_empty());
        }
        if origin == JobOrigin::Replace {
            self.pending_replace = Some((id, source_hwnd, anchor));
        }

        let profile = self.profiles.current();
        let effective_tpl = if origin.is_word_card() {
            let ctx = self.context_for_word(&source.text);
            Some(build_word_card_prompt_template(ctx.as_deref()))
        } else {
            self.effective_prompt(profile.settings.prompt_template.as_deref())
        };
        self.worker.send(WorkerCmd::Translate(TranslateJob {
            id,
            origin,
            source,
            target_code: effective_target,
            glossary: self.glossary.clone(),
            prompt_template: effective_tpl,
            deep_base: None,
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            use_cache: self.preferences.cache_enabled && !force_refresh,
            save_history: self.preferences.history_enabled,
            tm_enabled: self.preferences.tm_enabled
                && !origin.is_word_card()
                && !origin.is_word_card_deep()
                && origin.polish_mode().is_none(),
            tone: self.preferences.tone.clone(),
            cancel,
        }));
    }

    fn start_popup_word_card_deep(&mut self) {
        if !self.popup.is_word_card() {
            return;
        }
        let sel = self.popup.selection();
        let base_raw = self.popup.word_card_raw();
        if sel.text.trim().is_empty() || base_raw.trim().is_empty() {
            return;
        }
        let hint = self
            .popup
            .word_card_data()
            .map(|d| d.brief_summary())
            .filter(|s| !s.is_empty());
        self.cancel_popup_job();
        let (id, cancel) = self.alloc_job();
        self.popup_job = Some(ActiveJob {
            id,
            cancel: Arc::clone(&cancel),
        });
        self.popup
            .set_word_card_deep_loading(true, "正在深度解析词根与近义辨析…");

        let profile = self.profiles.current();
        let target_code = self.popup.target_code();
        self.worker.send(WorkerCmd::Translate(TranslateJob {
            id,
            origin: JobOrigin::PopupWordCardDeep,
            source: sel,
            target_code,
            glossary: Glossary::default(),
            prompt_template: Some(build_word_deep_prompt_template(hint.as_deref())),
            deep_base: Some((base_raw, self.popup_record_id)),
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            use_cache: false,
            save_history: self.preferences.history_enabled,
            tm_enabled: false,
            tone: self.preferences.tone.clone(),
            cancel,
        }));
    }

    fn check_ocr_available(&self) -> Result<(), String> {
        match self.preferences.ocr_engine.as_str() {
            "paddle_vl" => self.ocr_vl_engine.check_ready().map(|_| ()),
            "tesseract" => check_tesseract_available(&self.app_dir),
            "winrt" => {
                if winrt_ocr_available() {
                    Ok(())
                } else {
                    Err("当前系统未检测到可用的 Windows OCR 语言包，请在设置中切换为「自动」或「Tesseract」。".into())
                }
            }
            _ => {
                if winrt_ocr_available() {
                    Ok(())
                } else {
                    check_tesseract_available(&self.app_dir)
                }
            }
        }
    }

    fn begin_screenshot(&mut self, from_main_window: bool, ocr_only: bool) {
        let kind = if ocr_only {
            OverlayCaptureKind::OcrOnly
        } else {
            OverlayCaptureKind::Translate
        };
        self.begin_screenshot_for_kind(from_main_window, kind);
    }

    fn begin_screenshot_for_kind(&mut self, from_main_window: bool, kind: OverlayCaptureKind) {
        if is_overlay_active() {
            return;
        }
        self.cancel_popup_job();
        let popup_was_visible = self.popup.is_visible();
        self.popup.dismiss();
        let quick_bar_was_visible = self
            .quick_bar
            .as_ref()
            .is_some_and(|qb| qb.is_visible());
        if let Some(ref qb) = self.quick_bar {
            qb.set_capture_hidden(true);
        }
        if from_main_window {
            self.main_win.hide();
            thread::sleep(Duration::from_millis(160));
        } else if quick_bar_was_visible || popup_was_visible {
            // Wait one DWM composition frame so hidden layered windows never ghost into BitBlt.
            unsafe {
                let _ = DwmFlush();
            }
        }

        let snapshots = Arc::new(snapshot_all_monitors_bgra());
        let bridge = self.bridge.clone();

        let overlay_res = open_screen_overlay_for_kind(kind, Some(snapshots), move |outcome| {
            bridge.send(AppEvent::OverlayCaptureFinished(outcome));
        });

        if let Err(e) = overlay_res {
            if let Some(ref qb) = self.quick_bar {
                qb.set_capture_hidden(false);
            }
            show_error(self.visible_modal_owner(), PRODUCT_NAME, &e);
        }
    }

    fn handle_overlay_capture_finished(
        &mut self,
        outcome: Option<(OverlayCaptureKind, RECT, POINT, Arc<Vec<MonitorSnapshotBgra>>)>,
    ) {
        if let Some(ref qb) = self.quick_bar {
            qb.set_capture_hidden(false);
        }
        let Some((kind, bounds, cursor, snapshots)) = outcome else {
            return;
        };
        match kind {
            OverlayCaptureKind::PinImage => {
                let cropped = crop_snapshots_to_bgra(&snapshots, bounds)
                    .or_else(|_| PinnedImage::from_snapshots(&snapshots, bounds));
                match cropped {
                    Ok(img) => {
                        if let Err(e) =
                            self.snip_pins
                                .pin_image(img, bounds.left, bounds.top, self.palette)
                        {
                            self.set_main_status(&e, true, false);
                        }
                    }
                    Err(e) => self.set_main_status(&e, true, false),
                }
            }
            OverlayCaptureKind::OcrFormula => {
                self.start_popup_formula_ocr(
                    PopupImageSource::Snapshots { snapshots, bounds },
                    cursor,
                );
            }
            OverlayCaptureKind::OcrOnly => {
                if let Err(e) = self.check_ocr_available() {
                    self.popup.start_card(
                        RichText::default(),
                        0,
                        cursor.x,
                        cursor.y,
                        "截屏识字",
                        "",
                        false,
                        false,
                    );
                    self.popup
                        .complete(&RichText::plain(e), true, "", false, Some("截屏识字"));
                    return;
                }
                self.cancel_popup_job();
                let (ocr_id, ocr_cancel) = self.alloc_job();
                self.ocr_job = Some(ActiveJob {
                    id: ocr_id,
                    cancel: Arc::clone(&ocr_cancel),
                });
                let eng = self.preferences.ocr_engine.clone();
                let layout = self.preferences.ocr_layout.clone();
                let ocr_vl = Arc::clone(&self.ocr_vl_engine);
                self.popup.start_card(
                    RichText::default(),
                    0,
                    cursor.x,
                    cursor.y,
                    "截屏识字",
                    if eng == "paddle_vl" {
                        "正在离线公式 OCR 识别…"
                    } else {
                        "正在识别文字…"
                    },
                    false,
                    false,
                );
                let bridge = self.bridge.clone();
                let app_dir = self.app_dir.clone();
                let _ = thread::Builder::new().name("ocr-worker".into()).spawn(move || {
                    let result = if eng == "paddle_vl" {
                        run_paddle_vl_ocr_snapshots(&ocr_vl, &snapshots, bounds, LocalOcrTask::Ocr, &ocr_cancel)
                    } else {
                        run_ocr_pipeline(&app_dir, &snapshots, bounds, &eng, &layout, &ocr_cancel)
                    };
                    bridge.send(AppEvent::OcrFinished {
                        ocr_id,
                        cursor,
                        ocr_only: true,
                        is_formula: false,
                        result,
                    });
                });
                if self.preferences.ocr_engine == "paddle_vl" {
                    self.arm_idle_timer();
                }
            }
            OverlayCaptureKind::Translate => {
                let dpi = effective_dpi_for_rect(bounds);
                self.start_popup_image_translation(
                    PopupImageSource::Snapshots { snapshots, bounds },
                    cursor,
                    dpi,
                );
            }
        }
    }

    fn start_popup_image_translation(
        &mut self,
        source: PopupImageSource,
        cursor: POINT,
        dpi_hint: u32,
    ) {
        let profile = self.profiles.current();
        let vision_mode = VisionMode::from_pref(&self.preferences.vision_mode);
        let prefer_paddle_vl =
            self.preferences.ocr_engine == "paddle_vl" && vision_mode != VisionMode::Always;
        let try_vision = !prefer_paddle_vl
            && TranslationBackend::new(&profile.settings, &self.cloud_pool)
                .supports_vision(vision_mode);

        if !try_vision {
            if let Err(e) = self.check_ocr_available() {
                self.popup.start_card(
                    RichText::default(),
                    0,
                    cursor.x,
                    cursor.y,
                    "截屏翻译",
                    "",
                    false,
                    false,
                );
                self.popup
                    .complete(&RichText::plain(e), true, "", false, Some("截屏翻译"));
                return;
            }
        }

        self.cancel_popup_job();
        self.popup_word_card_stack.clear();
        let (id, cancel) = self.alloc_job();
        self.popup_job = Some(ActiveJob {
            id,
            cancel: Arc::clone(&cancel),
        });
        self.popup_segments.clear();
        self.popup_record_id = None;
        self.popup_favourite = false;
        self.popup_speaking = false;
        self.popup_last_badge.clear();
        self.popup.set_speaking_state(false);
        self.popup_is_screenshot = true;
        self.popup.start_card(
            RichText::default(),
            0,
            cursor.x,
            cursor.y,
            if try_vision {
                "截屏视觉直译"
            } else if self.preferences.ocr_engine == "paddle_vl" {
                "截屏公式翻译"
            } else {
                "截屏翻译"
            },
            if try_vision {
                "正在视觉直译…"
            } else if self.preferences.ocr_engine == "paddle_vl" {
                "正在离线公式 OCR 识别…"
            } else {
                "正在识别文字…"
            },
            true,
            false,
        );
        self.popup.set_target_code(&self.target_code);
        if self.preferences.ocr_engine == "paddle_vl" {
            self.arm_idle_timer();
        }

        let bridge = self.bridge.clone();
        let app_dir = self.app_dir.clone();
        let ocr_engine = self.preferences.ocr_engine.clone();
        let ocr_layout = self.preferences.ocr_layout.clone();
        let ocr_vl = Arc::clone(&self.ocr_vl_engine);
        let target_code = self.target_code.clone();
        let tone = self.preferences.tone.clone();
        let glossary = self.glossary.clone();
        let model_settings = profile.settings;
        let cloud_pool = Arc::clone(&self.cloud_pool);
        let history = Arc::clone(&self.history);
        let save_history = self.preferences.history_enabled;

        let _ = thread::Builder::new().name("img-popup-worker".into()).spawn(move || {
            let started = Instant::now();
            if cancel.load(Ordering::Relaxed) {
                bridge.send(AppEvent::TranslateCancelled {
                    id,
                    origin: JobOrigin::Screenshot,
                });
                return;
            }
            let bgra_res: Result<(i32, i32, Vec<u8>), String> = match source {
                PopupImageSource::Snapshots { snapshots, bounds } => {
                    crop_snapshots_bgra(&snapshots, bounds).or_else(|_| capture_region_bgra(bounds))
                }
                PopupImageSource::Pinned(img) => Ok((img.width as i32, img.height as i32, img.bgra)),
            };
            let (w, h, bgra) = match bgra_res {
                Ok(v) => v,
                Err(e) => {
                    bridge.send(AppEvent::TranslateError {
                        id,
                        origin: JobOrigin::Screenshot,
                        message: e,
                    });
                    return;
                }
            };

            if try_vision {
                if let Ok(png) =
                    encode_bgra_to_png_bytes(w as u32, h as u32, &bgra, DEFAULT_VISION_MAX_EDGE)
                {
                    let backend = TranslationBackend::new(&model_settings, &cloud_pool);
                    let glossary_opt = if glossary.entries.is_empty() && !glossary.protect_literals {
                        None
                    } else {
                        Some(&glossary)
                    };
                    let mut on_partial = |partial_str: &str| {
                        bridge.send(AppEvent::TranslatePartial {
                            id,
                            origin: JobOrigin::Screenshot,
                            partial: RichText::plain(partial_str),
                            status: "正在视觉直译…".into(),
                        });
                    };
                    match backend.stream_translate_image(
                        vision_mode,
                        &png,
                        &target_code,
                        Some(&tone),
                        glossary_opt,
                        Some(&cancel),
                        Some(&mut on_partial),
                    ) {
                        Ok(translated) => {
                            if cancel.load(Ordering::Relaxed) {
                                bridge.send(AppEvent::TranslateCancelled {
                                    id,
                                    origin: JobOrigin::Screenshot,
                                });
                                return;
                            }
                            let res_rt = RichText::plain(translated);
                            let model_label = format!("云端视觉 · {}", model_settings.cloud.model);
                            let record_id = if save_history {
                                history
                                    .record(
                                        &RichText::plain("[截屏视觉直译]"),
                                        &res_rt,
                                        &target_code,
                                        &model_label,
                                        "screenshot",
                                        &[],
                                    )
                                    .ok()
                                    .flatten()
                            } else {
                                None
                            };
                            bridge.send(AppEvent::TranslateDone {
                                id,
                                origin: JobOrigin::Screenshot,
                                source: RichText::default(),
                                result: res_rt,
                                segments: Vec::new(),
                                target_code,
                                record_id,
                                elapsed_ms: started.elapsed().as_millis() as u64,
                                cached: false,
                                tm_hit: false,
                                vision_used: true,
                            });
                            return;
                        }
                        Err(e) if e.is_cancelled() || cancel.load(Ordering::Relaxed) => {
                            bridge.send(AppEvent::TranslateCancelled {
                                id,
                                origin: JobOrigin::Screenshot,
                            });
                            return;
                        }
                        Err(e) if e.is_vision_unsupported() => {
                            // Seamless silent fallback to OCR -> text translation
                            bridge.send(AppEvent::TranslateWaiting {
                                id,
                                origin: JobOrigin::Screenshot,
                                status: "正在识别文字…".into(),
                            });
                        }
                        Err(e) => {
                            bridge.send(AppEvent::TranslateError {
                                id,
                                origin: JobOrigin::Screenshot,
                                message: e.message().to_string(),
                            });
                            return;
                        }
                    }
                }
            }

            if cancel.load(Ordering::Relaxed) {
                bridge.send(AppEvent::TranslateCancelled {
                    id,
                    origin: JobOrigin::Screenshot,
                });
                return;
            }
            let ocr_res = if ocr_engine == "paddle_vl" {
                run_paddle_vl_ocr_bgra(&ocr_vl, w as u32, h as u32, &bgra, LocalOcrTask::Ocr, &cancel)
            } else {
                let gray = composite_bgra_over_white_to_gray(&bgra, false);
                run_ocr_with_engine_and_dpi(
                    &app_dir,
                    w,
                    h,
                    &gray,
                    &ocr_engine,
                    &ocr_layout,
                    dpi_hint,
                    Some(&cancel),
                )
            };
            bridge.send(AppEvent::OcrFallbackReady {
                id,
                cursor,
                result: ocr_res,
            });
        });
    }

    fn start_popup_ocr_copy_image(&mut self, img: PinnedImage, cursor: POINT) {
        if let Err(e) = self.check_ocr_available() {
            self.popup.start_card(
                RichText::default(),
                0,
                cursor.x,
                cursor.y,
                "贴图识字",
                "",
                false,
                false,
            );
            self.popup
                .complete(&RichText::plain(e), true, "", false, Some("贴图识字"));
            return;
        }
        self.cancel_popup_job();
        let (ocr_id, ocr_cancel) = self.alloc_job();
        self.ocr_job = Some(ActiveJob {
            id: ocr_id,
            cancel: Arc::clone(&ocr_cancel),
        });
        let eng = self.preferences.ocr_engine.clone();
        self.popup.start_card(
            RichText::default(),
            0,
            cursor.x,
            cursor.y,
            "贴图识字",
            if eng == "paddle_vl" {
                "正在离线公式 OCR 识别…"
            } else {
                "正在识别文字…"
            },
            false,
            false,
        );
        let bridge = self.bridge.clone();
        let app_dir = self.app_dir.clone();
        let layout = self.preferences.ocr_layout.clone();
        let ocr_vl = Arc::clone(&self.ocr_vl_engine);
        if eng == "paddle_vl" {
            self.arm_idle_timer();
        }
        let _ = thread::Builder::new().name("snip-ocr-copy".into()).spawn(move || {
            let result = if ocr_cancel.load(Ordering::Relaxed) {
                Err("__cancelled__".into())
            } else if eng == "paddle_vl" {
                run_paddle_vl_ocr_bgra(
                    &ocr_vl,
                    img.width,
                    img.height,
                    &img.bgra,
                    LocalOcrTask::Ocr,
                    &ocr_cancel,
                )
            } else {
                let gray = img.to_gray();
                run_ocr_with_engine(
                    &app_dir,
                    img.width as i32,
                    img.height as i32,
                    &gray,
                    &eng,
                    &layout,
                    Some(&ocr_cancel),
                )
            };
            bridge.send(AppEvent::OcrFinished {
                ocr_id,
                cursor,
                ocr_only: true,
                is_formula: false,
                result,
            });
        });
    }

    fn start_popup_formula_ocr(&mut self, source: PopupImageSource, cursor: POINT) {
        let local_ready = self.ocr_vl_engine.check_ready();
        let profile = self.profiles.current();
        let vision_mode = VisionMode::from_pref(&self.preferences.vision_mode);
        let use_local = local_ready.is_ok();
        let use_cloud_vision = !use_local
            && TranslationBackend::new(&profile.settings, &self.cloud_pool)
                .supports_vision(vision_mode);

        if !use_local && !use_cloud_vision {
            self.cancel_popup_job();
            let base_err = local_ready.err().unwrap_or_default();
            let hint = if base_err.is_empty() {
                "尚未配置公式识别引擎。\n请前往「设置 → 模型与提示词 → 管理本地模型」下载离线公式引擎（PaddleOCR-VL-1.8），或切换到支持视觉的云端模型后再试。"
                    .to_string()
            } else {
                format!("{base_err}\n（或切换到支持视觉的云端模型以直接识别公式。）")
            };
            self.popup.start_card(
                RichText::default(),
                0,
                cursor.x,
                cursor.y,
                "公式识别 (LaTeX)",
                "",
                false,
                false,
            );
            self.popup.complete(
                &RichText::plain(hint),
                true,
                "",
                false,
                Some("公式识别 (LaTeX)"),
            );
            return;
        }

        self.cancel_popup_job();
        let (ocr_id, ocr_cancel) = self.alloc_job();
        self.ocr_job = Some(ActiveJob {
            id: ocr_id,
            cancel: Arc::clone(&ocr_cancel),
        });
        // Heading contains "公式", which immediately pre-warms WebView2 in parallel with OCR
        // so KaTeX renders in-place on Frame 0 without RichEdit flash.
        self.popup.start_card(
            RichText::default(),
            0,
            cursor.x,
            cursor.y,
            "公式识别 (LaTeX)",
            if use_local {
                "正在离线识别数学公式…"
            } else {
                "正在通过云端视觉识别数学公式…"
            },
            false,
            false,
        );
        if use_local {
            self.arm_idle_timer();
        }
        let bridge = self.bridge.clone();
        let ocr_vl = Arc::clone(&self.ocr_vl_engine);
        let model_settings = profile.settings;
        let cloud_pool = Arc::clone(&self.cloud_pool);
        let _ = thread::Builder::new().name("formula-ocr".into()).spawn(move || {
            let result = if ocr_cancel.load(Ordering::Relaxed) {
                Err("__cancelled__".into())
            } else {
                let bgra_res: Result<(u32, u32, Vec<u8>), String> = match source {
                    PopupImageSource::Snapshots { snapshots, bounds } => {
                        crop_snapshots_bgra(&snapshots, bounds)
                            .or_else(|_| capture_region_bgra(bounds))
                            .map(|(w, h, b)| (w.max(0) as u32, h.max(0) as u32, b))
                    }
                    PopupImageSource::Pinned(img) => Ok((img.width, img.height, img.bgra)),
                };
                match bgra_res {
                    Ok((w, h, bgra)) if use_local => run_paddle_vl_ocr_bgra(
                        &ocr_vl,
                        w,
                        h,
                        &bgra,
                        LocalOcrTask::Formula,
                        &ocr_cancel,
                    ),
                    Ok((w, h, bgra)) => {
                        match encode_bgra_to_png_bytes(w, h, &bgra, DEFAULT_VISION_MAX_EDGE) {
                            Ok(png) => {
                                let backend = TranslationBackend::new(&model_settings, &cloud_pool);
                                match backend.recognize_formula_image(
                                    vision_mode,
                                    &png,
                                    Some(&ocr_cancel),
                                ) {
                                    Ok(raw) => {
                                        let cleaned =
                                            clean_paddle_ocr_output(&raw, LocalOcrTask::Formula);
                                        if cleaned.is_empty() {
                                            Err("未在截图中识别到数学公式。".into())
                                        } else {
                                            Ok(cleaned)
                                        }
                                    }
                                    Err(e) if e.is_cancelled() || ocr_cancel.load(Ordering::Relaxed) => {
                                        Err("__cancelled__".into())
                                    }
                                    Err(e) if e.is_vision_unsupported() => Err(
                                        "当前云端模型不支持视觉公式识别。\n请前往「设置 → 模型与提示词 → 管理本地模型」下载离线公式引擎（PaddleOCR-VL-1.8），或切换支持视觉的云端模型。"
                                            .into(),
                                    ),
                                    Err(e) => Err(e.message().to_string()),
                                }
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(e),
                }
            };
            bridge.send(AppEvent::OcrFinished {
                ocr_id,
                cursor,
                ocr_only: true,
                is_formula: true,
                result,
            });
        });
    }

    fn begin_image_file_ocr(&mut self, image_path: PathBuf) {
        let file_name = image_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| image_path.to_string_lossy().into_owned());
        self.start_main_image_translation(MainImageSource::File(image_path), file_name);
    }

    fn begin_clipboard_image_ocr(&mut self, width: i32, height: i32, bgra: Vec<u8>) {
        self.start_main_image_translation(
            MainImageSource::Bgra {
                width,
                height,
                bgra,
            },
            format!("剪贴板图片（{width}×{height}）"),
        );
    }

    fn start_main_image_translation(&mut self, source: MainImageSource, label: String) {
        let profile = self.profiles.current();
        let vision_mode = VisionMode::from_pref(&self.preferences.vision_mode);
        let prefer_paddle_vl =
            self.preferences.ocr_engine == "paddle_vl" && vision_mode != VisionMode::Always;
        let try_vision = !prefer_paddle_vl
            && TranslationBackend::new(&profile.settings, &self.cloud_pool)
                .supports_vision(vision_mode);

        if !try_vision {
            if let Err(e) = self.check_ocr_available() {
                self.set_main_status(&e, true, false);
                return;
            }
        }

        self.cancel_main_job();
        let (id, cancel) = self.alloc_job();
        self.main_job = Some(ActiveJob {
            id,
            cancel: Arc::clone(&cancel),
        });
        self.main_is_polish = false;
        self.main_is_word_card = false;
        self.main_segments.clear();
        self.main_record_id = None;
        self.main_favourite = false;
        let ocr_is_paddle = self.preferences.ocr_engine == "paddle_vl";
        self.main_win.with_state(|s| {
            s.settings_open = false;
            s.translating = true;
            s.is_polish_result = false;
            s.result_badge.clear();
            s.status_text = if try_vision {
                format!("正在视觉直译图片：{label}…")
            } else if ocr_is_paddle {
                format!("正在离线公式 OCR 识别：{label}…")
            } else {
                format!("正在识别图片文字：{label}…")
            };
            s.status_is_error = false;
            s.status_is_success = false;
        });
        if try_vision {
            self.prepare_main_result_preview_for_job(true);
            self.main_win.with_state(|s| s.result_can_preview = true);
            self.main_win.set_result_compact(false);
            self.main_win.set_result_rich(&RichText::default());
        }
        if ocr_is_paddle {
            self.arm_idle_timer();
        }

        let bridge = self.bridge.clone();
        let app_dir = self.app_dir.clone();
        let ocr_engine = self.preferences.ocr_engine.clone();
        let ocr_layout = self.preferences.ocr_layout.clone();
        let ocr_vl = Arc::clone(&self.ocr_vl_engine);
        let target_code = self.target_code.clone();
        let tone = self.preferences.tone.clone();
        let glossary = self.glossary.clone();
        let model_settings = profile.settings;
        let cloud_pool = Arc::clone(&self.cloud_pool);
        let history = Arc::clone(&self.history);
        let save_history = self.preferences.history_enabled;

        let _ = thread::Builder::new().name("img-main-worker".into()).spawn(move || {
            let started = Instant::now();
            if cancel.load(Ordering::Relaxed) {
                bridge.send(AppEvent::TranslateCancelled {
                    id,
                    origin: JobOrigin::Main,
                });
                return;
            }
            let bgra_res = match source {
                MainImageSource::File(path) => decode_image_file_bgra(&path),
                MainImageSource::Bgra {
                    width,
                    height,
                    bgra,
                } => Ok((width, height, bgra)),
            };
            let (w, h, bgra) = match bgra_res {
                Ok(v) => v,
                Err(e) => {
                    bridge.send(AppEvent::ImageOcrFinished { id, result: Err(e) });
                    return;
                }
            };

            if try_vision {
                if let Ok(png) =
                    encode_bgra_to_png_bytes(w as u32, h as u32, &bgra, DEFAULT_VISION_MAX_EDGE)
                {
                    let backend = TranslationBackend::new(&model_settings, &cloud_pool);
                    let glossary_opt = if glossary.entries.is_empty() && !glossary.protect_literals {
                        None
                    } else {
                        Some(&glossary)
                    };
                    let mut on_partial = |partial_str: &str| {
                        bridge.send(AppEvent::TranslatePartial {
                            id,
                            origin: JobOrigin::Main,
                            partial: RichText::plain(partial_str),
                            status: format!("正在视觉直译：{label}…"),
                        });
                    };
                    match backend.stream_translate_image(
                        vision_mode,
                        &png,
                        &target_code,
                        Some(&tone),
                        glossary_opt,
                        Some(&cancel),
                        Some(&mut on_partial),
                    ) {
                        Ok(translated) => {
                            if cancel.load(Ordering::Relaxed) {
                                bridge.send(AppEvent::TranslateCancelled {
                                    id,
                                    origin: JobOrigin::Main,
                                });
                                return;
                            }
                            let src_rt = RichText::plain(format!("[图片视觉直译] {label}"));
                            let res_rt = RichText::plain(translated);
                            let model_label = format!("云端视觉 · {}", model_settings.cloud.model);
                            let record_id = if save_history {
                                history
                                    .record(
                                        &src_rt,
                                        &res_rt,
                                        &target_code,
                                        &model_label,
                                        "window",
                                        &[],
                                    )
                                    .ok()
                                    .flatten()
                            } else {
                                None
                            };
                            bridge.send(AppEvent::TranslateDone {
                                id,
                                origin: JobOrigin::Main,
                                source: src_rt,
                                result: res_rt,
                                segments: Vec::new(),
                                target_code,
                                record_id,
                                elapsed_ms: started.elapsed().as_millis() as u64,
                                cached: false,
                                tm_hit: false,
                                vision_used: true,
                            });
                            return;
                        }
                        Err(e) if e.is_cancelled() || cancel.load(Ordering::Relaxed) => {
                            bridge.send(AppEvent::TranslateCancelled {
                                id,
                                origin: JobOrigin::Main,
                            });
                            return;
                        }
                        Err(e) if e.is_vision_unsupported() => {
                            bridge.send(AppEvent::TranslateWaiting {
                                id,
                                origin: JobOrigin::Main,
                                status: format!("正在识别图片文字：{label}…"),
                            });
                        }
                        Err(e) => {
                            bridge.send(AppEvent::TranslateError {
                                id,
                                origin: JobOrigin::Main,
                                message: e.message().to_string(),
                            });
                            return;
                        }
                    }
                }
            }

            if cancel.load(Ordering::Relaxed) {
                bridge.send(AppEvent::ImageOcrFinished {
                    id,
                    result: Err("__cancelled__".into()),
                });
                return;
            }
            let res = if ocr_engine == "paddle_vl" {
                run_paddle_vl_ocr_bgra(&ocr_vl, w as u32, h as u32, &bgra, LocalOcrTask::Ocr, &cancel)
            } else {
                let gray = composite_bgra_over_white_to_gray(&bgra, false);
                run_ocr_with_engine(
                    &app_dir,
                    w,
                    h,
                    &gray,
                    &ocr_engine,
                    &ocr_layout,
                    Some(&cancel),
                )
            };
            bridge.send(AppEvent::ImageOcrFinished { id, result: res });
        });
    }

    fn begin_doc_translation(&mut self, opt_path: Option<PathBuf>) {
        let Some(input_path) = opt_path.or_else(|| pick_image_or_doc_file(self.main_win.hwnd())) else {
            return;
        };
        if is_supported_image_file(&input_path) {
            self.begin_image_file_ocr(input_path);
            return;
        }
        if let Err(e) = DocFileFormat::from_path(&input_path) {
            show_error(self.main_win.hwnd(), "文档翻译", &e);
            return;
        }
        let file_name = input_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| input_path.to_string_lossy().into_owned());
        let bilingual = confirm_yes_no(
            self.main_win.hwnd(),
            "文档翻译模式",
            &format!(
                "即将翻译：{file_name}\n\n是否生成「原文 + 译文」双语对照文件？\n• 点击「确定」：生成双语对照版本\n• 点击「取消」：仅输出纯译文版本"
            ),
        );
        let mode = if bilingual {
            DocOutputMode::Bilingual
        } else {
            DocOutputMode::TranslatedOnly
        };
        let target_tag = if self.target_code == "auto" {
            "translated"
        } else {
            self.target_code.as_str()
        };
        let output_path = default_output_path(&input_path, target_tag, mode);

        self.cancel_main_job();
        let (id, cancel) = self.alloc_job();
        self.main_job = Some(ActiveJob {
            id,
            cancel: Arc::clone(&cancel),
        });
        let profile = self.profiles.current();
        let effective_tpl = self.effective_prompt(profile.settings.prompt_template.as_deref());
        self.main_win.with_state(|s| {
            s.translating = true;
            s.status_text = format!("正在准备翻译文档：{file_name}…");
            s.status_is_error = false;
            s.status_is_success = false;
        });

        self.worker.send(WorkerCmd::TranslateDoc(DocJob {
            id,
            input_path,
            output_path,
            mode,
            target_code: self.target_code.clone(),
            glossary: self.glossary.clone(),
            prompt_template: effective_tpl,
            model_settings: profile.settings,
            inference_device: profile.inference_device,
            cancel,
        }));
    }

    fn open_compare_review(&mut self, from_popup: bool) {
        let (source_text, primary_result, target_code) = if from_popup {
            (
                self.popup.selection().text,
                self.popup.result().text,
                self.popup.target_code(),
            )
        } else {
            let src = if self.main_source.text.trim().is_empty() {
                self.main_win.get_source_text()
            } else {
                self.main_source.text.clone()
            };
            (src, self.main_result.text.clone(), self.target_code.clone())
        };
        if source_text.trim().is_empty() || primary_result.trim().is_empty() {
            self.set_main_status("请先完成一次翻译后再进行多引擎复核。", true, false);
            return;
        }

        let all_profiles = self.profiles.names();
        let active_name = self.profiles.active_name();
        let mut profiles_map: HashMap<String, ModelProfile> = HashMap::new();
        for name in &all_profiles {
            if let Ok(p) = self.profiles.get(name) {
                profiles_map.insert(name.clone(), p);
            }
        }
        let initial_review_profile = if !self.preferences.review_profile.is_empty()
            && all_profiles.contains(&self.preferences.review_profile)
        {
            self.preferences.review_profile.clone()
        } else {
            all_profiles
                .iter()
                .find(|n| **n != active_name)
                .cloned()
                .unwrap_or_else(|| active_name.clone())
        };

        let profiles_arc = Arc::new(profiles_map);
        let cloud_pool = Arc::clone(&self.cloud_pool);
        let local_engine = Arc::clone(&self.engine);
        let glossary = self.glossary.clone();
        let tone = self.preferences.tone.clone();
        let src_rt = RichText::plain(source_text.clone());
        let last_selected = Arc::new(Mutex::new(initial_review_profile.clone()));
        let last_selected_cb = Arc::clone(&last_selected);

        let owner = self.visible_modal_owner();
        let preview_slot_cb = Rc::clone(&self.preview_dialog);
        let preview_main_hwnd = self.main_win.hwnd();
        let preview_hub_cb = self.webview_env_hub.clone();
        let preview_resolver_cb = Arc::clone(&self.preview_asset_resolver);
        let preview_palette_cb = self.palette;
        let preview_display_cb = self.display.clone();

        self.compare_review_open = true;
        unsafe {
            let _ = KillTimer(self.main_win.hwnd(), TIMER_IDLE_UNLOAD);
        }
        let adopted = open_compare_dialog_with_events(
            owner,
            &source_text,
            &active_name,
            &primary_result,
            &all_profiles,
            &initial_review_profile,
            self.palette,
            move |profile_name, cancel, tx| {
                if let Ok(mut g) = last_selected_cb.lock() {
                    *g = profile_name.clone();
                }
                let Some(profile) = profiles_arc.get(&profile_name).cloned() else {
                    let _ = tx.send(CompareUpdate::Error(format!("未找到配置：{profile_name}")));
                    return;
                };
                let pool = Arc::clone(&cloud_pool);
                let eng = Arc::clone(&local_engine);
                let glos = glossary.clone();
                let tone_c = tone.clone();
                let src = src_rt.clone();
                let tgt = target_code.clone();
                let _ = thread::Builder::new().name("compare-review".into()).spawn(move || {
                    let started = Instant::now();
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let effective_target = match resolve_document_target(&src.text, &tgt) {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = tx.send(CompareUpdate::Error(e));
                            return;
                        }
                    };
                    let effective_tpl =
                        compose_effective_prompt(profile.settings.prompt_template.as_deref(), &tone_c);
                    let cloud_backend: Option<CloudBackend>;
                    let local_backend: Option<Arc<crate::core::local_engine::LlamaCppBackend>>;

                    if profile.settings.backend == "cloud" {
                        let validated = match validate_cloud_settings(&profile.settings.cloud) {
                            Ok(v) => v,
                            Err(e) => {
                                let _ = tx.send(CompareUpdate::Error(e));
                                return;
                            }
                        };
                        match pool.backend(&validated.base_url, &validated.model, &validated.api_key, 120) {
                            Ok(cb) => {
                                cloud_backend = Some(cb);
                                local_backend = None;
                            }
                            Err(e) => {
                                let _ = tx.send(CompareUpdate::Error(e.message().to_string()));
                                return;
                            }
                        }
                    } else {
                        eng.set_model(profile.settings.model_path.clone());
                        eng.set_preference(&profile.inference_device);
                        match eng.warm_up(false) {
                            Ok(lb) => {
                                local_backend = Some(lb);
                                cloud_backend = None;
                            }
                            Err(e) => {
                                let _ = tx.send(CompareUpdate::Error(e.message().to_string()));
                                return;
                            }
                        }
                    }

                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let engine_ref: &dyn TranslationEngine = if let Some(ref cb) = cloud_backend {
                        cb
                    } else {
                        local_backend.as_deref().unwrap()
                    };
                    let glos_opt = if glos.entries.is_empty() && !glos.protect_literals {
                        None
                    } else {
                        Some(&glos)
                    };
                    let tx_part = tx.clone();
                    let tx_prog = tx.clone();
                    let mut on_partial = |p: RichText| {
                        let _ = tx_part.send(CompareUpdate::Partial(p.text));
                    };
                    let mut on_progress = |p: RichText, _done: usize, _total: usize| {
                        let _ = tx_prog.send(CompareUpdate::Partial(p.text));
                    };
                    let res = engine_ref.translate_incrementally(
                        &src,
                        &effective_target,
                        glos_opt,
                        effective_tpl.as_deref(),
                        Some(&cancel),
                        IncrementalCallbacks {
                            on_partial: Some(&mut on_partial),
                            on_progress: Some(&mut on_progress),
                            on_segment: None,
                        },
                    );
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    match res {
                        Ok(tr) => {
                            let _ = tx.send(CompareUpdate::Done {
                                text: tr.text,
                                elapsed_ms: started.elapsed().as_millis() as u64,
                            });
                        }
                        Err(e) => {
                            if !e.is_cancelled() {
                                let _ = tx.send(CompareUpdate::Error(e.message().to_string()));
                            }
                        }
                    }
                });
            },
            move |cev| match cev {
                CompareEvent::OpenPreview {
                    title,
                    raw_markdown,
                } => {
                    open_standalone_preview_shared(
                        &preview_slot_cb,
                        preview_main_hwnd,
                        &preview_hub_cb,
                        &preview_resolver_cb,
                        preview_palette_cb,
                        &preview_display_cb,
                        &title,
                        &raw_markdown,
                        false,
                    );
                }
            },
        );

        // Restore active local engine model preference if compare switched local models
        self.compare_review_open = false;
        let cur_profile = self.profiles.current();
        self.engine.set_model(cur_profile.settings.model_path);
        self.engine.set_preference(&cur_profile.inference_device);
        self.arm_idle_timer();

        // Persist user's preferred review profile when switched to another profile
        if let Ok(chosen) = last_selected.lock() {
            if !chosen.is_empty()
                && *chosen != active_name
                && *chosen != self.preferences.review_profile
            {
                self.preferences.review_profile = chosen.clone();
                let _ = save_preferences(&self.preferences, None);
            }
        }

        if let Some(adopted_text) = adopted {
            let rt = RichText::plain(adopted_text);
            if from_popup {
                let _ = copy_formatted_text(self.popup.hwnd(), &rt);
                let display = self.format_regular_result(&rt, false);
                self.popup.complete_with_raw(
                    &display,
                    &rt.text,
                    false,
                    "已采用复核",
                    false,
                    None,
                );
            } else {
                self.main_is_polish = false;
                self.main_is_word_card = false;
                self.reset_main_result_preview();
                self.main_result = rt.clone();
                let display = self.format_regular_result(&rt, false);
                self.main_win.set_result_compact(false);
                self.main_win.set_result_rich(&display);
                self.main_win.with_state(|s| {
                    s.has_result = !rt.text.is_empty();
                    s.result_can_preview = !rt.text.is_empty();
                    s.is_polish_result = false;
                    s.result_badge = "已采用复核译文".into();
                    s.status_text = "已采用复核译文。".into();
                    s.status_is_error = false;
                    s.status_is_success = true;
                });
                self.maybe_auto_preview_main_result(&rt.text, false);
            }
        }
    }

    fn apply_profile_change(&mut self, profile: ModelProfile, reload_if_local: bool) {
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

    fn handle_event(&mut self, ev: AppEvent) {
        if self.exiting {
            return;
        }
        match ev {
            AppEvent::Main(act) => self.handle_main_action(act),
            AppEvent::Popup(act) => self.handle_popup_action(act),
            AppEvent::Spotlight(sev) => self.handle_spotlight_event(sev),
            AppEvent::SnipPin(spev) => self.handle_snip_pin_event(spev),
            AppEvent::QuickBar(qev) => self.handle_quick_bar_event(qev),
            AppEvent::Tray(te) => self.handle_tray_event(te),
            AppEvent::TrayQuick(tqev) => self.handle_tray_quick_event(tqev),
            AppEvent::Hotkey(he) => self.handle_hotkey_event(he),
            AppEvent::DoubleTapTriggered => {
                if !is_overlay_active() && self.preferences.double_tap_modifier != "none" {
                    let act = self.preferences.double_tap_action.clone();
                    self.dispatch_quick_action_code(&act);
                }
            }
            AppEvent::MouseSideButton(btn) => {
                if !is_overlay_active() {
                    let act = match btn {
                        1 => self.preferences.mouse_xbutton1_action.clone(),
                        2 => self.preferences.mouse_xbutton2_action.clone(),
                        _ => String::new(),
                    };
                    self.dispatch_quick_action_code(&act);
                }
            }
            AppEvent::Mouse(me) => self.handle_mouse_event(me),
            AppEvent::OverlayCaptureFinished(outcome) => {
                self.handle_overlay_capture_finished(outcome);
            }
            AppEvent::ForegroundChanged(fg) => {
                self.refresh_quick_bar_fullscreen();
                if self.popup.is_visible()
                    && !self.popup.is_pinned()
                    && self.popup.dismiss_on_focus_loss()
                    && !self.popup.is_dragging()
                {
                    let fg_hwnd = HWND(fg as _);
                    let pop_h = self.popup.hwnd().0 as isize;
                    let main_h = self.main_win.hwnd().0 as isize;
                    let src_h = self.popup.source_hwnd();
                    if fg != 0
                        && fg != pop_h
                        && fg != main_h
                        && (src_h == 0 || fg != src_h)
                        && !self.popup.contains_hwnd(fg_hwnd)
                        && !self.snip_pins.contains_hwnd(fg_hwnd)
                        && !self.spotlight.contains_hwnd(fg_hwnd)
                        && !self.quick_bar_contains_hwnd(fg_hwnd)
                        && !self.preview_dialog_contains_hwnd(fg_hwnd)
                    {
                        self.cancel_popup_job();
                        self.popup.dismiss();
                    }
                }
            }
            AppEvent::SpeechError(msg) => {
                self.popup_speaking = false;
                self.popup.set_speaking_state(false);
                self.spotlight_speaking = false;
                self.spotlight.set_speaking_state(false);
                self.set_main_status(&msg, true, false);
            }
            AppEvent::SpeechFinished => {
                self.popup_speaking = false;
                self.popup.set_speaking_state(false);
                self.spotlight_speaking = false;
                self.spotlight.set_speaking_state(false);
                self.main_win.with_state(|s| {
                    if s.status_text.starts_with("正在朗读") {
                        s.status_text.clear();
                        s.status_is_error = false;
                        s.status_is_success = false;
                    }
                });
            }
            AppEvent::UiaHoverResult {
                serial,
                hwnd,
                x,
                y,
                text,
            } => {
                if serial != self.latest_mouse_serial || !self.preferences.popup_enabled {
                    return;
                }
                if let Some(rt) = text {
                    if !rt.text.trim().is_empty() {
                        self.popup.offer_badge(rt, hwnd, x, y);
                    }
                }
            }
            AppEvent::UiaRichResult { job_id, text } => {
                let Some(pending) = self.pending_rich_trigger.take() else {
                    return;
                };
                if pending.job_id != job_id {
                    return;
                }
                let origin = if self.preferences.auto_word_card_on_single_word
                    && is_single_word(&text.text)
                {
                    JobOrigin::PopupWordCard
                } else {
                    JobOrigin::Popup
                };
                self.start_popup_translation(
                    text,
                    pending.source_hwnd,
                    pending.anchor,
                    origin,
                    true,
                    None,
                );
            }
            AppEvent::OcrFinished {
                ocr_id,
                cursor,
                ocr_only,
                is_formula,
                result,
            } => {
                let is_active = self.ocr_job.as_ref().is_some_and(|j| j.id == ocr_id);
                if !is_active {
                    return;
                }
                self.ocr_job = None;
                match result {
                    Ok(text) => {
                        if ocr_only {
                            let raw_rt = RichText::plain(text);
                            let copied_ok =
                                copy_formatted_text(self.main_win.hwnd(), &raw_rt).is_ok();
                            let chars = raw_rt.text.chars().count();
                            let heading = if is_formula {
                                if copied_ok {
                                    "公式识别 (LaTeX · 已复制)"
                                } else {
                                    "公式识别 (LaTeX)"
                                }
                            } else if copied_ok {
                                "截屏识字（已复制）"
                            } else {
                                "截屏识字"
                            };
                            let preview_raw = if is_formula {
                                format_formula_preview_markdown(&raw_rt.text)
                            } else {
                                raw_rt.text.clone()
                            };
                            let display_rt = self.format_regular_result(&raw_rt, false);
                            self.popup_is_screenshot = false;
                            self.popup.start_card(
                                raw_rt.clone(),
                                0,
                                cursor.x,
                                cursor.y,
                                heading,
                                "",
                                false,
                                false,
                            );
                            self.popup.complete_with_raw(
                                &display_rt,
                                &preview_raw,
                                false,
                                &format!("{chars} 字"),
                                false,
                                Some(heading),
                            );
                            if copied_ok {
                                self.popup.set_copied_feedback(true);
                                unsafe {
                                    let _ = SetTimer(
                                        self.main_win.hwnd(),
                                        TIMER_POPUP_COPY_FEEDBACK,
                                        1800,
                                        None,
                                    );
                                }
                            }
                        } else {
                            self.start_popup_translation(
                                RichText::plain(text),
                                0,
                                cursor,
                                JobOrigin::Screenshot,
                                false,
                                None,
                            );
                        }
                    }
                    Err(msg) if msg == "__cancelled__" => {}
                    Err(msg) => {
                        self.popup
                            .complete(&RichText::plain(msg), true, "", false, None);
                    }
                }
            }
            AppEvent::OcrFallbackReady { id, cursor, result } => {
                if !self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                    return;
                }
                match result {
                    Ok(text) => {
                        self.start_popup_translation(
                            RichText::plain(text),
                            0,
                            cursor,
                            JobOrigin::Screenshot,
                            false,
                            None,
                        );
                    }
                    Err(msg) if msg == "__cancelled__" => {
                        self.popup_job = None;
                        self.popup.set_cancelled();
                    }
                    Err(msg) => {
                        self.popup_job = None;
                        self.popup
                            .complete(&RichText::plain(msg), true, "", false, None);
                    }
                }
            }
            AppEvent::ImageOcrFinished { id, result } => {
                if !self.main_job.as_ref().is_some_and(|j| j.id == id) {
                    return;
                }
                self.main_job = None;
                match result {
                    Ok(text) => {
                        if text.trim().is_empty() {
                            self.main_win.with_state(|s| {
                                s.translating = false;
                                s.status_text = "未在图片中识别到文字。".into();
                                s.status_is_error = true;
                                s.status_is_success = false;
                            });
                        } else {
                            self.main_win.set_source_text(&text);
                            self.start_main_translation(false);
                        }
                    }
                    Err(msg) if msg == "__cancelled__" => {
                        self.main_win.with_state(|s| {
                            s.translating = false;
                            s.status_text = "已取消图片识别。".into();
                            s.status_is_error = false;
                            s.status_is_success = false;
                        });
                    }
                    Err(msg) => {
                        self.main_win.with_state(|s| {
                            s.translating = false;
                            s.status_text = msg;
                            s.status_is_error = true;
                            s.status_is_success = false;
                        });
                    }
                }
            }
            AppEvent::ReplacePasteFinished {
                anchor,
                source,
                translated,
                result,
            } => match result {
                Ok(()) => {
                    self.set_main_status("已完成原地翻译并替换。", false, true);
                }
                Err(msg) => {
                    self.popup.start_card(
                        source,
                        0,
                        anchor.x,
                        anchor.y,
                        "原地替换（已复制）",
                        "",
                        false,
                        false,
                    );
                    let display = self.format_regular_result(&translated, false);
                    self.popup.complete_with_raw(
                        &display,
                        &translated.text,
                        false,
                        "已复制",
                        false,
                        Some("原地替换（已复制）"),
                    );
                    self.popup.update_waiting(&msg);
                }
            },
            AppEvent::DocProgress { id, done, total } => {
                if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                    self.set_main_status(
                        &format!("文档翻译中：第 {done}/{total} 段…"),
                        false,
                        false,
                    );
                }
            }
            AppEvent::DocFinished {
                id,
                output_path,
                result,
                cancelled,
            } => {
                if !self.main_job.as_ref().is_some_and(|j| j.id == id) {
                    return;
                }
                self.main_job = None;
                self.arm_idle_timer();
                if cancelled {
                    self.main_win.with_state(|s| {
                        s.translating = false;
                        s.status_text = "已取消文档翻译。".into();
                        s.status_is_error = false;
                        s.status_is_success = false;
                    });
                    return;
                }
                match result {
                    Ok(count) => {
                        let out_name = output_path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| output_path.to_string_lossy().into_owned());
                        self.main_win.with_state(|s| {
                            s.translating = false;
                            s.status_text = format!("文档翻译完成（共 {count} 段）：{out_name}");
                            s.status_is_error = false;
                            s.status_is_success = true;
                        });
                        if confirm_yes_no(
                            self.main_win.hwnd(),
                            "文档翻译完成",
                            &format!(
                                "已完成共 {count} 段翻译并保存至：\n{}\n\n是否立即打开译文文件？",
                                output_path.display()
                            ),
                        ) {
                            let _ = open_shell_target(&output_path.to_string_lossy());
                        }
                    }
                    Err(msg) => {
                        self.main_win.with_state(|s| {
                            s.translating = false;
                            s.status_text = msg.clone();
                            s.status_is_error = true;
                            s.status_is_success = false;
                        });
                        show_error(self.main_win.hwnd(), "文档翻译失败", &msg);
                    }
                }
            }
            AppEvent::ModelStatus {
                state,
                message,
                is_error,
            } => {
                self.model_state = state;
                self.sync_main_view();
                self.arm_idle_timer();
                if let Some(msg) = message {
                    self.set_main_status(&msg, is_error, !is_error && self.model_state == "ready");
                }
            }
            AppEvent::TranslateWaiting { id, origin, status } => {
                if origin.is_main() {
                    if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                        self.set_main_status(&status, false, false);
                    }
                } else if origin.is_spotlight() {
                    if self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                        self.spotlight.set_loading(&status);
                    }
                } else if self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                    self.popup.update_waiting(&status);
                }
            }
            AppEvent::TranslatePartial {
                id,
                origin,
                partial,
                status,
            } => {
                if origin.is_main() {
                    if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                        if origin.is_word_card() {
                            let (_, formatted) =
                                format_word_card_rich(&self.main_source.text, &partial.text, true, true);
                            self.main_win.stream_result_rich(&formatted);
                            self.main_win.set_result_preview_raw("", false);
                        } else {
                            self.maybe_auto_preview_main_result(&partial.text, true);
                            if !self.main_win.is_result_preview_active() {
                                let rendered = if self.main_result_preview_user_override == Some(false)
                                {
                                    RichText::plain(&partial.text)
                                } else {
                                    self.format_regular_result(&partial, true)
                                };
                                self.main_win.stream_result_rich(&rendered);
                            }
                        }
                        self.set_main_status(&status, false, false);
                    }
                } else if origin.is_spotlight() {
                    if self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                        let rendered = self.format_regular_result(&partial, true);
                        self.spotlight
                            .set_streaming_text_with_raw(&rendered, &partial.text);
                    }
                } else if self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                    if !origin.is_word_card() && !origin.is_word_card_deep() {
                        let rendered = self.format_regular_result(&partial, true);
                        self.popup
                            .update_progress_with_raw(&rendered, &partial.text, &status);
                    } else {
                        self.popup.update_progress(&partial, &status);
                    }
                }
            }
            AppEvent::TranslateProgress {
                id,
                origin,
                partial,
                done,
                total,
            } => {
                let status = format!("正在翻译第 {done}/{total} 段…");
                if origin.is_main() {
                    if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                        let rendered = if self.main_result_preview_user_override == Some(false) {
                            RichText::plain(&partial.text)
                        } else {
                            self.format_regular_result(&partial, true)
                        };
                        self.main_win.stream_result_rich(&rendered);
                        self.maybe_auto_preview_main_result(&partial.text, true);
                        self.set_main_status(&status, false, false);
                    }
                } else if origin.is_spotlight() {
                    if self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                        let rendered = self.format_regular_result(&partial, true);
                        self.spotlight
                            .set_streaming_text_with_raw(&rendered, &partial.text);
                    }
                } else if self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                    let rendered = self.format_regular_result(&partial, true);
                    self.popup
                        .update_progress_with_raw(&rendered, &partial.text, &status);
                }
            }
            AppEvent::TranslateDone {
                id,
                origin,
                source,
                result,
                segments,
                target_code,
                record_id,
                elapsed_ms,
                cached,
                tm_hit,
                vision_used,
            } => {
                let badge = if tm_hit {
                    "TM 命中".into()
                } else if cached {
                    "缓存命中".into()
                } else if elapsed_ms < 1000 {
                    format!("{elapsed_ms} ms")
                } else {
                    format!("{:.1} s", elapsed_ms as f64 / 1000.0)
                };
                let lang_name = language_label(&target_code).unwrap_or("译文");
                let has_segs = segments.len() > 1;
                self.arm_idle_timer();
                self.refresh_live_counts();

                if origin.is_main() {
                    if !self.main_job.as_ref().is_some_and(|j| j.id == id) {
                        return;
                    }
                    self.main_job = None;
                    if origin != JobOrigin::MainBackTranslate {
                        if vision_used && !source.text.is_empty() {
                            self.main_win.set_source_text(&source.text);
                        }
                        self.main_source = source;
                        self.main_last_target = target_code.clone();
                    }
                    let is_polish = origin.polish_mode().is_some();
                    self.main_is_polish = is_polish;
                    self.main_is_word_card = origin.is_word_card();

                    let (stored_result, display_result, polish_summary) = if origin.is_word_card() {
                        let (_, wc_rt) =
                            format_word_card_rich(&self.main_source.text, &result.text, true, false);
                        (wc_rt.clone(), wc_rt, None)
                    } else if is_polish {
                        let (diff_rt, summary) =
                            render_inline_diff_rich(&self.main_source.text, &result.text);
                        let shown = if self.polish_diff_enabled {
                            diff_rt
                        } else {
                            if self.main_result_preview_user_override == Some(false) {
                                RichText::plain(&result.text)
                            } else {
                                self.format_regular_result(&result, false)
                            }
                        };
                        (result.clone(), shown, Some(summary))
                    } else {
                        let rendered = if self.main_result_preview_user_override == Some(false) {
                            RichText::plain(&result.text)
                        } else {
                            self.format_regular_result(&result, false)
                        };
                        (result.clone(), rendered, None)
                    };

                    self.main_result = stored_result;
                    self.main_segments = segments;
                    self.main_record_id = record_id;
                    self.main_favourite = record_id
                        .and_then(|rid| self.history.get(rid).ok().flatten())
                        .is_some_and(|r| r.favourite);
                    self.main_win.finish_result_rich(&display_result);
                    let result_badge = if let Some(pm) = origin.polish_mode() {
                        format!("润色 · {}", pm.label())
                    } else if origin == JobOrigin::MainBackTranslate {
                        format!("回译校验 · {lang_name}")
                    } else if origin.is_word_card() {
                        format!("词卡 · {badge}")
                    } else if vision_used {
                        format!("{lang_name} · 视觉直译 · {badge}")
                    } else {
                        format!("{lang_name} · {badge}")
                    };
                    let status_text = if tm_hit {
                        "已命中句级翻译记忆（0ms）".into()
                    } else if cached {
                        if origin.is_word_card() {
                            "已秒开本地缓存词卡".into()
                        } else {
                            "已命中本地翻译缓存".into()
                        }
                    } else if let Some(pm) = origin.polish_mode() {
                        if let Some(sum) = polish_summary {
                            if sum.identical {
                                format!("{}完成 · 原文表达已很流畅（{badge}）", pm.label())
                            } else {
                                format!(
                                    "{}完成（+{} / -{} · {badge}）",
                                    pm.label(),
                                    sum.added_tokens,
                                    sum.deleted_tokens
                                )
                            }
                        } else {
                            format!("{}完成（{badge}）", pm.label())
                        }
                    } else if origin == JobOrigin::MainBackTranslate {
                        format!("回译校验完成（{badge}）")
                    } else if origin.is_word_card() {
                        format!("词卡生成完成（{badge}）")
                    } else if vision_used {
                        format!("视觉直译完成（{badge}）")
                    } else {
                        format!("翻译完成（{badge}）")
                    };
                    let is_fav = self.main_favourite;
                    let diff_on = self.polish_diff_enabled;
                    let can_preview = !self.main_is_word_card && !self.main_result.text.is_empty();
                    self.main_win.with_state(|s| {
                        s.translating = false;
                        s.has_result = !self.main_result.text.is_empty();
                        s.has_segments = has_segs;
                        s.is_polish_result = is_polish;
                        s.polish_diff_enabled = diff_on;
                        s.result_can_preview = can_preview;
                        s.is_favourite = is_fav;
                        s.result_badge = result_badge;
                        s.status_text = status_text;
                        s.status_is_error = false;
                        s.status_is_success = true;
                    });
                    let final_raw = self.main_result.text.clone();
                    self.maybe_auto_preview_main_result(&final_raw, false);
                } else if origin.is_spotlight() {
                    if !self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                        return;
                    }
                    self.spotlight_job = None;
                    let rendered = self.format_regular_result(&result, false);
                    let single_word = is_word(&source.text);
                    self.spotlight.set_result_rich_with_raw(
                        &rendered,
                        &result.text,
                        elapsed_ms,
                        single_word,
                    );
                } else if origin == JobOrigin::Replace {
                    if !self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                        return;
                    }
                    self.popup_job = None;
                    let target_info = self.pending_replace.take();
                    self.popup.dismiss();
                    if let Some((_rid, target_hwnd, anchor)) = target_info {
                        let owner_raw = self.main_win.hwnd().0 as isize;
                        let bridge = self.bridge.clone();
                        let _ = thread::Builder::new().name("replace-paste".into()).spawn(move || {
                            let res = paste_replacement_to_foreground(
                                HWND(owner_raw as _),
                                HWND(target_hwnd as _),
                                &result.text,
                            );
                            bridge.send(AppEvent::ReplacePasteFinished {
                                anchor,
                                source,
                                translated: result,
                                result: res,
                            });
                        });
                    }
                } else {
                    if !self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                        return;
                    }
                    self.popup_job = None;
                    self.popup_segments = segments;
                    self.popup_record_id = record_id;
                    self.popup_favourite = record_id
                        .and_then(|rid| self.history.get(rid).ok().flatten())
                        .is_some_and(|r| r.favourite);
                    let popup_badge = if vision_used {
                        format!("视觉 · {badge}")
                    } else {
                        badge.clone()
                    };
                    self.popup_last_badge = popup_badge.clone();
                    let polish_heading: String;
                    let heading = if let Some(pm) = origin.polish_mode() {
                        polish_heading = format!("润色 · {}", pm.label());
                        Some(polish_heading.as_str())
                    } else if origin.is_word_card() || origin.is_word_card_deep() {
                        Some("词卡释义")
                    } else if origin == JobOrigin::Screenshot {
                        if vision_used {
                            Some("截屏视觉直译")
                        } else {
                            Some("截屏翻译")
                        }
                    } else {
                        None
                    };
                    let is_wc = origin.is_word_card() || origin.is_word_card_deep();
                    self.popup.set_favourite_state(self.popup_favourite);
                    if is_wc {
                        self.popup
                            .complete(&result, false, &popup_badge, has_segs, heading);
                    } else {
                        let display_result = self.format_regular_result(&result, false);
                        self.popup.complete_with_raw(
                            &display_result,
                            &result.text,
                            false,
                            &popup_badge,
                            has_segs,
                            heading,
                        );
                    }
                }
            }
            AppEvent::TranslateCancelled { id, origin } => {
                if origin.is_main() {
                    if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                        self.main_job = None;
                        self.main_win.with_state(|s| {
                            s.translating = false;
                            s.status_text = "已取消翻译。".into();
                            s.status_is_error = false;
                            s.status_is_success = false;
                        });
                    }
                } else if origin.is_spotlight() {
                    if self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                        self.spotlight_job = None;
                    }
                } else if self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                    self.popup_job = None;
                    self.popup.set_cancelled();
                }
            }
            AppEvent::TranslateError {
                id,
                origin,
                message,
            } => {
                if origin.is_main() {
                    if self.main_job.as_ref().is_some_and(|j| j.id == id) {
                        self.main_job = None;
                        self.main_win.with_state(|s| {
                            s.translating = false;
                            s.status_text = message;
                            s.status_is_error = true;
                            s.status_is_success = false;
                        });
                    }
                } else if origin.is_spotlight() {
                    if self.spotlight_job.as_ref().is_some_and(|j| j.id == id) {
                        self.spotlight_job = None;
                        self.spotlight.set_error(&message);
                    }
                } else if self.popup_job.as_ref().is_some_and(|j| j.id == id) {
                    self.popup_job = None;
                    self.popup
                        .complete(&RichText::plain(message), true, "", false, None);
                }
            }
            AppEvent::CloudTestFinished { req_id, result } => {
                if req_id != self.cloud_test_seq {
                    return;
                }
                self.main_win.with_state(|s| {
                    s.cloud_testing = false;
                    match result {
                        Ok(()) => {
                            s.cloud_feedback = "连接成功！接口与模型响应正常。".into();
                            s.cloud_feedback_error = false;
                        }
                        Err(e) => {
                            s.cloud_feedback = e;
                            s.cloud_feedback_error = true;
                        }
                    }
                });
            }
            AppEvent::CloudModelsFetched { req_id, result } => {
                if req_id != self.cloud_models_seq {
                    return;
                }
                match result {
                    Ok(models) if models.is_empty() => {
                        self.main_win.with_state(|s| {
                            s.cloud_fetching_models = false;
                            s.cloud_feedback = "接口未返回可用模型，请手动填写模型名称。".into();
                            s.cloud_feedback_error = true;
                        });
                    }
                    Ok(models) => {
                        let count = models.len();
                        self.main_win.with_state(|s| {
                            s.cloud_fetching_models = false;
                            s.cloud_feedback = format!("已获取 {count} 个可用模型，请在列表中选择。");
                            s.cloud_feedback_error = false;
                        });
                        if let Some(current_model) = self.main_win.active_cloud_model_text() {
                            if let Some(chosen) = open_cloud_model_picker_dialog(
                                self.main_win.hwnd(),
                                &models,
                                &current_model,
                                self.palette,
                            ) {
                                self.main_win.set_cloud_model_text(&chosen);
                                self.main_win.with_state(|s| {
                                    s.cloud_feedback = format!("已选择模型：{chosen}，点击「保存配置」生效。");
                                    s.cloud_feedback_error = false;
                                });
                            }
                        }
                    }
                    Err(e) => {
                        self.main_win.with_state(|s| {
                            s.cloud_fetching_models = false;
                            s.cloud_feedback = e;
                            s.cloud_feedback_error = true;
                        });
                    }
                }
            }
            AppEvent::UpdateChecked { result, silent } => {
                self.checking_update = false;
                self.main_win.with_state(|s| s.checking_update = false);
                match result {
                    Ok(None) => {
                        self.preferences.last_update_check_epoch = updater::now_unix_secs();
                        let _ = save_preferences(&self.preferences, None);
                        self.pending_update = None;
                        self.sync_main_view();
                        if !silent {
                            let act = open_update_status_dialog(
                                self.main_win.hwnd(),
                                UpdateStatusKind::UpToDate,
                                APP_VERSION,
                                &self.preferences.update_mirror,
                                self.preferences.auto_check_updates,
                                self.palette,
                            );
                            if act == UpdateStatusAction::OpenReleases {
                                let url = format!("https://github.com/{DEFAULT_GITHUB_REPO}/releases");
                                let _ = open_shell_target(&url);
                            }
                        }
                    }
                    Ok(Some(info)) => {
                        self.preferences.last_update_check_epoch = updater::now_unix_secs();
                        let _ = save_preferences(&self.preferences, None);
                        if silent
                            && !self.preferences.skipped_update_version.is_empty()
                            && self.preferences.skipped_update_version == info.version
                        {
                            return;
                        }
                        let ver = info.version.clone();
                        self.pending_update = Some(info.clone());
                        self.sync_main_view();
                        if silent {
                            self.set_main_status(
                                &format!(
                                    "发现新版本 v{ver}，点击右上角「新版 v{ver}」可一键在线更新。"
                                ),
                                false,
                                true,
                            );
                        } else {
                            if self.preferences.skipped_update_version == ver {
                                self.preferences.skipped_update_version.clear();
                                let _ = save_preferences(&self.preferences, None);
                            }
                            self.present_update_dialog(info);
                        }
                    }
                    Err(err) => {
                        if !silent {
                            let act = open_update_status_dialog(
                                self.main_win.hwnd(),
                                UpdateStatusKind::CheckFailed(err),
                                APP_VERSION,
                                &self.preferences.update_mirror,
                                self.preferences.auto_check_updates,
                                self.palette,
                            );
                            match act {
                                UpdateStatusAction::Retry => self.start_update_check(false),
                                UpdateStatusAction::OpenReleases => {
                                    let url = format!("https://github.com/{DEFAULT_GITHUB_REPO}/releases");
                                    let _ = open_shell_target(&url);
                                }
                                UpdateStatusAction::Close => {}
                            }
                        }
                    }
                }
            }
        }
    }

    fn handle_main_action(&mut self, act: MainAction) {
        match act {
            MainAction::DrainAppEvents => {}
            MainAction::Translate => self.start_main_translation(false),
            MainAction::WordCard => self.start_main_translation(true),
            MainAction::CancelTranslation => {
                self.cancel_main_job();
                self.main_win.with_state(|s| {
                    s.translating = false;
                    s.status_text = "已取消翻译。".into();
                    s.status_is_error = false;
                    s.status_is_success = false;
                });
            }
            MainAction::ChangeTarget(code) => {
                self.target_code = code.clone();
                self.preferences.target = code.clone();
                self.preferences.record_recent_target_language(&code);
                let _ = save_preferences(&self.preferences, None);
                let recent = self.preferences.recent_target_languages.clone();
                self.popup.set_target_code(&code);
                self.popup.set_recent_target_languages(recent.clone());
                self.main_win.with_state(|s| {
                    s.target_code = code;
                    s.recent_target_languages = recent.clone();
                    s.preferences.recent_target_languages = recent;
                });
            }
            MainAction::SelectTone(code) => {
                let parsed = TranslationTone::from_code(&code);
                self.preferences.tone = parsed.code().to_string();
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
                self.set_main_status(&format!("已切换译文风格：{}", parsed.label()), false, true);
            }
            MainAction::Screenshot => self.begin_screenshot(true, false),
            MainAction::TranslateDocument(opt_path) => self.begin_doc_translation(opt_path),
            MainAction::AlignedReading => {
                if !self.main_segments.is_empty() {
                    open_aligned_reading(self.main_win.hwnd(), &self.main_segments, self.palette);
                }
            }
            MainAction::SpeakTranslation => {
                if !self.main_result.text.trim().is_empty() {
                    self.speech.speak(&self.main_result.text);
                    self.set_main_status("正在朗读译文…", false, false);
                }
            }
            MainAction::SpeakSource => {
                let src = self.main_win.get_source_text();
                if !src.trim().is_empty() {
                    self.speech.speak(&src);
                    self.set_main_status("正在朗读原文…", false, false);
                }
            }
            MainAction::StopSpeech => {
                self.speech.stop();
                self.popup_speaking = false;
                self.popup.set_speaking_state(false);
                self.spotlight_speaking = false;
                self.spotlight.set_speaking_state(false);
                self.set_main_status("已停止朗读。", false, false);
            }
            MainAction::CopyResult => {
                if !self.main_result.text.is_empty() {
                    let payload = if self.main_is_polish {
                        RichText::plain(&self.main_result.text)
                    } else {
                        self.main_result.clone()
                    };
                    if let Err(e) = copy_formatted_text(self.main_win.hwnd(), &payload) {
                        self.set_main_status(&e, true, false);
                    } else {
                        self.main_win.with_state(|s| s.copied_feedback = true);
                        unsafe {
                            let _ = SetTimer(
                                self.main_win.hwnd(),
                                TIMER_MAIN_COPY_FEEDBACK,
                                1600,
                                None,
                            );
                        }
                    }
                }
            }
            MainAction::ToggleFavourite => {
                let Some(rid) = self.main_record_id else {
                    self.set_main_status("当前结果未保存历史记录，无法收藏。", true, false);
                    return;
                };
                let next = !self.main_favourite;
                if self.history.set_favourite(rid, next).is_ok() {
                    self.main_favourite = next;
                    self.main_win.with_state(|s| s.is_favourite = next);
                    self.refresh_live_counts();
                }
            }
            MainAction::EditMainSource => {
                let current = self.main_win.get_source_text();
                if let Some(edited) =
                    open_source_editor(self.main_win.hwnd(), &current, self.palette)
                {
                    self.main_win.set_source_text(&edited);
                    self.start_main_translation(false);
                }
            }
            MainAction::ClearSource => {
                self.cancel_main_job();
                self.main_source = RichText::default();
                self.main_result = RichText::default();
                self.main_last_target.clear();
                self.main_segments.clear();
                self.main_record_id = None;
                self.main_favourite = false;
                self.main_is_polish = false;
                self.main_is_word_card = false;
                self.reset_main_result_preview();
                self.main_win.set_source_text("");
                self.main_win.set_result_compact(false);
                self.main_win.set_result_rich(&RichText::default());
                self.main_win.with_state(|s| {
                    s.translating = false;
                    s.has_result = false;
                    s.has_segments = false;
                    s.is_polish_result = false;
                    s.result_can_preview = false;
                    s.is_favourite = false;
                    s.result_badge.clear();
                    s.glossary_hits = 0;
                    s.status_text.clear();
                    s.status_is_error = false;
                    s.status_is_success = false;
                });
            }
            MainAction::SwapSourceResult => {
                if self.main_result.text.trim().is_empty() {
                    return;
                }
                let next_src = self.main_result.text.clone();
                self.cancel_main_job();
                self.main_source = RichText::plain(next_src.clone());
                self.main_result = RichText::default();
                self.main_segments.clear();
                self.main_record_id = None;
                self.main_favourite = false;
                self.main_is_polish = false;
                self.main_is_word_card = false;
                self.reset_main_result_preview();
                self.main_win.set_source_text(&next_src);
                self.main_win.set_result_compact(false);
                self.main_win.set_result_rich(&RichText::default());
                self.main_win.with_state(|s| {
                    s.translating = false;
                    s.has_result = false;
                    s.has_segments = false;
                    s.is_polish_result = false;
                    s.result_can_preview = false;
                    s.is_favourite = false;
                    s.result_badge.clear();
                    s.status_text = "已将译文互换至原文框，按 Ctrl+Enter 即可重新翻译或润色。".into();
                    s.status_is_error = false;
                    s.status_is_success = true;
                });
            }
            MainAction::BackTranslate => self.start_main_back_translate(),
            MainAction::PolishText(code) => {
                let mode = PolishMode::from_code(&code);
                self.start_main_polish(mode);
            }
            MainAction::TogglePolishDiff => {
                self.polish_diff_enabled = !self.polish_diff_enabled;
                let on = self.polish_diff_enabled;
                if on && self.main_win.is_result_preview_active() {
                    self.main_result_preview_user_override = Some(false);
                    let _ = self.main_win.set_result_preview_active(false);
                }
                self.main_win.with_state(|s| s.polish_diff_enabled = on);
                self.refresh_main_result_display();
                if !on {
                    let raw = self.main_result.text.clone();
                    self.maybe_auto_preview_main_result(&raw, false);
                }
            }
            MainAction::CompareReview => self.open_compare_review(false),
            MainAction::OpenHistory => {
                if let Some(rec) =
                    open_history_dialog(self.main_win.hwnd(), &self.history, self.palette)
                {
                    self.apply_history_record(rec);
                }
                self.refresh_live_counts();
            }
            MainAction::OpenVocabReview => {
                self.open_vocab_review(self.main_win.hwnd());
            }
            MainAction::OcrClipboardImage {
                width,
                height,
                bgra,
            } => {
                self.begin_clipboard_image_ocr(width, height, bgra);
            }
            MainAction::ModelLoadOrReload => {
                let p = self.profiles.current();
                if p.settings.backend == "local" {
                    self.worker.send(WorkerCmd::LoadLocal {
                        model_path: p.settings.model_path,
                        inference_device: p.inference_device,
                        force_reload: true,
                    });
                }
            }
            MainAction::ModelUnload => {
                self.worker.send(WorkerCmd::UnloadLocal);
            }
            MainAction::SelectProfile(name) => {
                match self.profiles.get(&name) {
                    Ok(p) => {
                        match self
                            .profiles
                            .commit(p.settings.clone(), &p.inference_device, Some(&p.name))
                        {
                            Ok(saved) => self.apply_profile_change(saved, true),
                            Err(e) => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
                        }
                    }
                    Err(e) => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
                }
            }
            MainAction::SaveAsProfile => {
                if let Some(name) =
                    open_profile_name_dialog(self.main_win.hwnd(), "另存为配置", "", self.palette)
                {
                    let cur = self.profiles.current();
                    match self
                        .profiles
                        .commit(cur.settings, &cur.inference_device, Some(&name))
                    {
                        Ok(saved) => self.apply_profile_change(saved, false),
                        Err(e) => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
                    }
                }
            }
            MainAction::RenameProfile => {
                let cur_name = self.profiles.active_name();
                if let Some(new_name) = open_profile_name_dialog(
                    self.main_win.hwnd(),
                    "重命名配置",
                    &cur_name,
                    self.palette,
                ) {
                    if let Err(e) = self.profiles.rename(&new_name) {
                        show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
                    } else {
                        self.sync_main_view();
                    }
                }
            }
            MainAction::DeleteProfile => {
                let cur_name = self.profiles.active_name();
                if self.profiles.names().len() <= 1 {
                    show_info(self.main_win.hwnd(), PRODUCT_NAME, "至少需要保留一套模型配置。");
                    return;
                }
                if confirm_yes_no(
                    self.main_win.hwnd(),
                    "删除配置",
                    &format!("确定要删除配置“{cur_name}”吗？"),
                ) {
                    if let Err(e) = self.profiles.delete(&cur_name) {
                        show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
                    } else {
                        let next = self.profiles.current();
                        self.apply_profile_change(next, true);
                    }
                }
            }
            MainAction::BrowseLocalModel => {
                let cur = self.profiles.current();
                let init_dir = cur
                    .settings
                    .model_path
                    .as_ref()
                    .and_then(|p| p.parent())
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| self.app_dir.join("model"));
                if let Some(chosen) = pick_gguf_file(self.main_win.hwnd(), Some(&init_dir)) {
                    let mut next = cur.settings;
                    next.model_path = Some(chosen);
                    next.backend = "local".into();
                    match self.profiles.commit(next, &cur.inference_device, None) {
                        Ok(saved) => self.apply_profile_change(saved, true),
                        Err(e) => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
                    }
                }
            }
            MainAction::OpenModelManager => {
                let cur = self.profiles.current();
                let active_path = self.resolved_local_model_path(&cur.settings);
                if let Some(chosen) = open_model_manager_dialog(
                    self.main_win.hwnd(),
                    &self.app_dir,
                    Some(&active_path),
                    self.palette,
                ) {
                    let mut next = cur.settings;
                    next.model_path = Some(chosen);
                    next.backend = "local".into();
                    match self.profiles.commit(next, &cur.inference_device, None) {
                        Ok(saved) => self.apply_profile_change(saved, true),
                        Err(e) => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
                    }
                } else {
                    self.sync_main_view();
                }
            }
            MainAction::SelectBackend(backend) => {
                let mut cur = self.profiles.current();
                if cur.settings.backend == backend {
                    return;
                }
                cur.settings.backend = backend.clone();
                if backend == "cloud" {
                    // Only commit immediately if cloud is already valid; otherwise update view for user editing
                    if validate_cloud_settings(&cur.settings.cloud).is_ok() {
                        if let Ok(saved) =
                            self.profiles.commit(cur.settings, &cur.inference_device, None)
                        {
                            self.apply_profile_change(saved, false);
                            return;
                        }
                    }
                    self.main_win.with_state(|s| {
                        s.model_settings.backend = "cloud".into();
                        s.cloud_feedback = "请填写接口地址、模型名称和 API Key 后点击保存。".into();
                        s.cloud_feedback_error = false;
                    });
                } else {
                    match self.profiles.commit(cur.settings, &cur.inference_device, None) {
                        Ok(saved) => self.apply_profile_change(saved, false),
                        Err(e) => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
                    }
                }
            }
            MainAction::SelectInferenceDevice(dev) => {
                let cur = self.profiles.current();
                if cur.inference_device == dev {
                    return;
                }
                match self.profiles.commit(cur.settings, &dev, None) {
                    Ok(saved) => self.apply_profile_change(saved, true),
                    Err(e) => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
                }
            }
            MainAction::SaveCloud {
                base_url,
                model,
                api_key,
            } => {
                let mut cur = self.profiles.current();
                cur.settings.backend = "cloud".into();
                cur.settings.cloud.base_url = base_url;
                cur.settings.cloud.model = model;
                // Keep existing key if user left password box unchanged or typed new one
                if !api_key.is_empty() {
                    cur.settings.cloud.api_key = api_key;
                    cur.settings.cloud.credential_unavailable = false;
                    cur.settings.cloud.protected_key.clear();
                }
                match self.profiles.commit(cur.settings, &cur.inference_device, None) {
                    Ok(saved) => {
                        self.apply_profile_change(saved, false);
                        self.main_win.with_state(|s| {
                            s.cloud_feedback = "云端模型配置已通过 Windows DPAPI 加密保存。".into();
                            s.cloud_feedback_error = false;
                        });
                    }
                    Err(e) => {
                        self.main_win.with_state(|s| {
                            s.cloud_feedback = e;
                            s.cloud_feedback_error = true;
                        });
                    }
                }
            }
            MainAction::TestCloud {
                base_url,
                model,
                api_key,
            } => {
                let mut test_cloud = self.profiles.current().settings.cloud;
                test_cloud.base_url = base_url;
                test_cloud.model = model;
                if !api_key.is_empty() {
                    test_cloud.api_key = api_key;
                    test_cloud.credential_unavailable = false;
                }
                let validated = match validate_cloud_settings(&test_cloud) {
                    Ok(v) => v,
                    Err(e) => {
                        self.main_win.with_state(|s| {
                            s.cloud_feedback = e;
                            s.cloud_feedback_error = true;
                        });
                        return;
                    }
                };
                self.cloud_test_seq += 1;
                let req_id = self.cloud_test_seq;
                self.main_win.with_state(|s| {
                    s.cloud_testing = true;
                    s.cloud_feedback = "正在测试云端接口连通性…".into();
                    s.cloud_feedback_error = false;
                });
                let bridge = self.bridge.clone();
                let pool = Arc::clone(&self.cloud_pool);
                let _ = thread::Builder::new().name("cloud-test".into()).spawn(move || {
                    let res = pool
                        .backend(
                            &validated.base_url,
                            &validated.model,
                            &validated.api_key,
                            25,
                        )
                        .and_then(|cb| cb.test_connection(None))
                        .map_err(|e| e.message().to_string());
                    bridge.send(AppEvent::CloudTestFinished { req_id, result: res });
                });
            }
            MainAction::FetchCloudModels { base_url, api_key } => {
                let cur_cloud = self.profiles.current().settings.cloud;
                let eff_key = if !api_key.is_empty() {
                    api_key
                } else if !cur_cloud.credential_unavailable {
                    cur_cloud.api_key
                } else {
                    String::new()
                };
                if let Err(e) = cloud_models_url(&base_url) {
                    self.main_win.with_state(|s| {
                        s.cloud_feedback = e;
                        s.cloud_feedback_error = true;
                    });
                    return;
                }
                self.cloud_models_seq += 1;
                let req_id = self.cloud_models_seq;
                self.main_win.with_state(|s| {
                    s.cloud_fetching_models = true;
                    s.cloud_feedback = "正在拉取云端可用模型列表…".into();
                    s.cloud_feedback_error = false;
                });
                let bridge = self.bridge.clone();
                let pool = Arc::clone(&self.cloud_pool);
                let _ = thread::Builder::new().name("cloud-models".into()).spawn(move || {
                    let res = pool.client().and_then(|client| {
                        fetch_cloud_models_with_client(&base_url, &eff_key, 20, &client, None)
                    });
                    bridge.send(AppEvent::CloudModelsFetched { req_id, result: res });
                });
            }
            MainAction::EditPrompt => {
                let cur = self.profiles.current();
                if let Some(new_tpl) = open_prompt_dialog(
                    self.main_win.hwnd(),
                    cur.settings.prompt_template.as_deref(),
                    self.palette,
                ) {
                    let mut next = cur.settings;
                    next.prompt_template = new_tpl;
                    match self.profiles.commit(next, &cur.inference_device, None) {
                        Ok(_) => self.sync_main_view(),
                        Err(e) => show_error(self.main_win.hwnd(), PRODUCT_NAME, &e),
                    }
                }
            }
            MainAction::EditGlossary => {
                if let Some(next) = open_glossary_dialog(
                    self.main_win.hwnd(),
                    &self.glossary,
                    &self.preferences.recent_target_languages,
                    self.palette,
                ) {
                    if let Err(e) = save_glossary(&next, None) {
                        show_error(self.main_win.hwnd(), PRODUCT_NAME, &format!("保存术语表失败：{e}"));
                    } else {
                        self.glossary = next;
                        self.sync_main_view();
                    }
                }
            }
            MainAction::UpdateDisplay(next) => {
                self.display = next.clone();
                let _ = save_display_settings(&self.display, None);
                self.popup.update_display_settings(next.clone());
                self.spotlight.update_display_settings(next);
                self.sync_preview_dialog_display();
                self.sync_main_view();
            }
            MainAction::ToggleMarkdownRender => {
                self.preferences.markdown_render_enabled = !self.preferences.markdown_render_enabled;
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
                self.refresh_main_result_display();
                self.popup
                    .refresh_markdown_render(self.preferences.markdown_render_enabled);
                self.spotlight
                    .refresh_markdown_render(self.preferences.markdown_render_enabled);
            }
            MainAction::ToggleAutoPreviewFormula => {
                self.preferences.auto_preview_formula = !self.preferences.auto_preview_formula;
                let _ = save_preferences(&self.preferences, None);
                self.popup
                    .set_auto_preview_formula(self.preferences.auto_preview_formula);
                self.spotlight
                    .set_auto_preview_formula(self.preferences.auto_preview_formula);
                self.sync_main_view();
            }
            MainAction::ToggleResultPreview => {
                let next = !self.main_win.is_result_preview_active();
                self.main_result_preview_user_override = Some(next);
                if let Err(hint) = self.main_win.set_result_preview_active(next) {
                    self.set_main_status(&hint, false, false);
                }
                if !next {
                    self.refresh_main_result_display();
                }
            }
            MainAction::ToggleSourcePreview => {
                let next = !self.main_win.is_source_preview_active();
                if let Err(hint) = self.main_win.set_source_preview_active(next) {
                    self.set_main_status(&hint, false, false);
                }
            }
            MainAction::PreviewCopyText(text) => {
                if !text.is_empty()
                    && copy_formatted_text(self.main_win.hwnd(), &RichText::plain(&text)).is_ok()
                {
                    self.main_win.with_state(|s| s.copied_feedback = true);
                    self.set_main_status("已复制选中内容到剪贴板。", false, true);
                    unsafe {
                        let _ = SetTimer(
                            self.main_win.hwnd(),
                            TIMER_MAIN_COPY_FEEDBACK,
                            1600,
                            None,
                        );
                    }
                }
            }
            MainAction::PreviewFallbackHint(msg) => {
                self.set_main_status(&msg, false, false);
            }
            MainAction::SetThemeMode(mode) => {
                let normalized = match mode.as_str() {
                    "light" => "light",
                    "dark" => "dark",
                    _ => "system",
                };
                self.preferences.theme_mode = normalized.to_string();
                let _ = save_preferences(&self.preferences, None);
                sync_app_theme_mode(&self.preferences.theme_mode);
                let dark = resolve_dark_mode(&self.preferences.theme_mode);
                self.palette = Palette::for_dark(dark);
                self.popup.update_theme(self.palette);
                self.spotlight.update_palette(self.palette);
                self.snip_pins.update_palette(self.palette);
                if let Some(ref qb) = self.quick_bar {
                    qb.set_theme(self.palette);
                }
                self.sync_preview_dialog_theme();
                self.sync_main_view();
            }
            MainAction::SetSpeechRate(rate) => {
                let normalized = match rate.as_str() {
                    "0.8x" | "1.0x" | "1.25x" | "1.5x" => rate,
                    _ => "1.0x".into(),
                };
                self.preferences.speech_rate = normalized.clone();
                let _ = save_preferences(&self.preferences, None);
                self.speech.set_rate(&normalized);
                self.sync_main_view();
            }
            MainAction::CheckUpdate => {
                if let Some(info) = self.pending_update.clone() {
                    self.present_update_dialog(info);
                } else {
                    self.start_update_check(false);
                }
            }
            MainAction::OpenAvailableUpdate => {
                if let Some(info) = self.pending_update.clone() {
                    self.present_update_dialog(info);
                } else {
                    self.start_update_check(false);
                }
            }
            MainAction::ToggleAutoCheckUpdates => {
                self.preferences.auto_check_updates = !self.preferences.auto_check_updates;
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
            }
            MainAction::SetUpdateMirror(mirror) => {
                match updater::validate_update_mirror(&mirror) {
                    Ok(normalized) => {
                        self.preferences.update_mirror = normalized;
                        let _ = save_preferences(&self.preferences, None);
                        self.sync_main_view();
                    }
                    Err(e) => show_error(self.main_win.hwnd(), "更新镜像配置", &e),
                }
            }
            MainAction::EditCustomUpdateMirror => {
                if let Some(next_mirror) = open_update_mirror_dialog(
                    self.main_win.hwnd(),
                    &self.preferences.update_mirror,
                    self.palette,
                ) {
                    self.preferences.update_mirror = next_mirror;
                    let _ = save_preferences(&self.preferences, None);
                    self.sync_main_view();
                }
            }
            MainAction::EditInteraction => {
                let suspended_hk = self.hotkeys.as_ref().is_some_and(|hk| hk.suspend().is_ok());
                let edited = open_interaction_dialog_with_spotlight(
                    self.main_win.hwnd(),
                    &self.interaction,
                    &self.interaction.spotlight_hotkey,
                    self.palette,
                );
                if let Some((mut next, next_spotlight)) = edited {
                    next.spotlight_hotkey = next_spotlight.clone();
                    let mut conflict_msg: Option<String> = None;
                    if let Some(ref hk) = self.hotkeys {
                        let report_res = if suspended_hk {
                            match hk.reconfigure_with_spotlight(next.clone(), Some(next_spotlight)) {
                                Ok(_) => hk.resume(),
                                Err(e) => {
                                    let _ = hk.resume();
                                    Err(e)
                                }
                            }
                        } else {
                            hk.reconfigure_with_spotlight(next.clone(), Some(next_spotlight))
                        };
                        match report_res {
                            Ok(report) => {
                                conflict_msg = report.conflict_summary();
                            }
                            Err(e) => {
                                show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
                                return;
                            }
                        }
                    }
                    if let Err(e) = save_interaction_settings(&next, None) {
                        show_error(
                            self.main_win.hwnd(),
                            PRODUCT_NAME,
                            &format!("保存快捷键配置失败：{e}"),
                        );
                    } else {
                        self.interaction = next;
                        self.sync_main_view();
                        if let Some(warn) = conflict_msg {
                            self.set_main_status(&warn, true, false);
                        } else {
                            self.set_main_status("全局快捷键已更新并生效。", false, true);
                        }
                    }
                } else if suspended_hk {
                    if let Some(ref hk) = self.hotkeys {
                        if let Ok(report) = hk.resume() {
                            if let Some(warn) = report.conflict_summary() {
                                self.set_main_status(&warn, true, false);
                            }
                        }
                    }
                }
            }
            MainAction::ToggleQuickBar => {
                self.set_quick_bar_enabled(!self.preferences.quick_bar_enabled);
            }
            MainAction::ToggleQuickBarAutoHide => {
                self.preferences.quick_bar_auto_hide = !self.preferences.quick_bar_auto_hide;
                let _ = save_preferences(&self.preferences, None);
                if let Some(ref qb) = self.quick_bar {
                    qb.set_auto_hide(self.preferences.quick_bar_auto_hide);
                }
                self.sync_main_view();
                let status = if self.preferences.quick_bar_auto_hide {
                    "已开启悬浮快捷栏贴边自动隐身。"
                } else {
                    "已关闭悬浮快捷栏贴边自动隐身。"
                };
                self.set_main_status(status, false, self.preferences.quick_bar_auto_hide);
            }
            MainAction::ResetQuickBarPosition => {
                let next_placement = if let Some(ref qb) = self.quick_bar {
                    qb.reset_position();
                    qb.placement()
                } else {
                    QuickBarPlacement::default()
                };
                apply_quick_bar_placement_to_preferences(&mut self.preferences, &next_placement);
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
                self.set_main_status("悬浮快捷栏位置已重置。", false, true);
            }
            MainAction::SetTrayLeftClick(code) => {
                let normalized = match code.as_str() {
                    "open" | "open_main" => "open",
                    "screenshot" => "screenshot",
                    "ocr_formula" => "ocr_formula",
                    "pin_screenshot" => "pin_screenshot",
                    "spotlight" => "spotlight",
                    "ocr_only" => "ocr_only",
                    _ => "open",
                };
                self.preferences.tray_left_click = normalized.to_string();
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
                self.set_main_status(
                    &format!(
                        "托盘左键单击已设为：{}。",
                        parse_quick_action(normalized).short_label()
                    ),
                    false,
                    true,
                );
            }
            MainAction::SetTrayMiddleClick(code) => {
                let normalized = match code.as_str() {
                    "open" | "open_main" => "open",
                    "screenshot" => "screenshot",
                    "ocr_formula" => "ocr_formula",
                    "pin_screenshot" => "pin_screenshot",
                    "spotlight" => "spotlight",
                    "ocr_only" => "ocr_only",
                    _ => "none",
                };
                self.preferences.tray_middle_click = normalized.to_string();
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
                self.set_main_status(
                    &format!(
                        "托盘中键单击已设为：{}。",
                        parse_quick_action(normalized).short_label()
                    ),
                    false,
                    true,
                );
            }
            MainAction::SetDoubleTapModifier(code) => {
                let modifier = DoubleTapModifier::from_code(&code);
                let prev_code = self.preferences.double_tap_modifier.clone();
                let update_res = if let Some(ref dt) = self.double_tap {
                    dt.set_modifier(modifier)
                } else if modifier != DoubleTapModifier::None {
                    let bridge_dt = self.bridge.clone();
                    match DoubleTapHook::new(modifier, move || {
                        bridge_dt.send(AppEvent::DoubleTapTriggered);
                    }) {
                        Ok(hook) => {
                            self.double_tap = Some(hook);
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    Ok(())
                };
                match update_res {
                    Ok(()) => {
                        self.preferences.double_tap_modifier = modifier.code().to_string();
                        let _ = save_preferences(&self.preferences, None);
                        self.sync_main_view();
                        let msg = match modifier {
                            DoubleTapModifier::None => "已关闭双击修饰键触发（零键盘钩子占用）。".to_string(),
                            DoubleTapModifier::Alt => "已开启双击触发：Alt × 2。".to_string(),
                            DoubleTapModifier::Ctrl => "已开启双击触发：Ctrl × 2。".to_string(),
                            DoubleTapModifier::Shift => "已开启双击触发：Shift × 2。".to_string(),
                        };
                        self.set_main_status(&msg, false, modifier != DoubleTapModifier::None);
                    }
                    Err(e) => {
                        self.preferences.double_tap_modifier = prev_code;
                        self.sync_main_view();
                        self.set_main_status(&e, true, false);
                    }
                }
            }
            MainAction::SetDoubleTapAction(code) => {
                let normalized = match code.as_str() {
                    "screenshot" => "screenshot",
                    "ocr_formula" => "ocr_formula",
                    "pin_screenshot" => "pin_screenshot",
                    "spotlight" => "spotlight",
                    _ => "screenshot",
                };
                self.preferences.double_tap_action = normalized.to_string();
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
                self.set_main_status(
                    &format!(
                        "双击触发动作已设为：{}。",
                        parse_quick_action(normalized).short_label()
                    ),
                    false,
                    true,
                );
            }
            MainAction::SetMouseXButton1Action(code) => {
                let normalized = match code.as_str() {
                    "screenshot" => "screenshot",
                    "ocr_formula" => "ocr_formula",
                    "pin_screenshot" => "pin_screenshot",
                    "spotlight" => "spotlight",
                    _ => "none",
                };
                self.preferences.mouse_xbutton1_action = normalized.to_string();
                let _ = save_preferences(&self.preferences, None);
                self.sync_side_button_hook();
                self.sync_main_view();
                self.set_main_status(
                    &format!(
                        "鼠标侧键 1 (X1) 已设为：{}。",
                        parse_quick_action(normalized).short_label()
                    ),
                    false,
                    normalized != "none",
                );
            }
            MainAction::SetMouseXButton2Action(code) => {
                let normalized = match code.as_str() {
                    "screenshot" => "screenshot",
                    "ocr_formula" => "ocr_formula",
                    "pin_screenshot" => "pin_screenshot",
                    "spotlight" => "spotlight",
                    _ => "none",
                };
                self.preferences.mouse_xbutton2_action = normalized.to_string();
                let _ = save_preferences(&self.preferences, None);
                self.sync_side_button_hook();
                self.sync_main_view();
                self.set_main_status(
                    &format!(
                        "鼠标侧键 2 (X2) 已设为：{}。",
                        parse_quick_action(normalized).short_label()
                    ),
                    false,
                    normalized != "none",
                );
            }
            MainAction::TogglePopupEnabled => {
                self.preferences.popup_enabled = !self.preferences.popup_enabled;
                let _ = save_preferences(&self.preferences, None);
                if !self.preferences.popup_enabled {
                    self.cancel_popup_job();
                    self.popup.dismiss();
                }
                self.sync_main_view();
                let status = if self.preferences.popup_enabled {
                    "已开启划词浮窗翻译。"
                } else {
                    "已暂停划词浮窗翻译。"
                };
                self.set_main_status(status, false, self.preferences.popup_enabled);
            }
            MainAction::ToggleAutoWordCard => {
                self.preferences.auto_word_card_on_single_word =
                    !self.preferences.auto_word_card_on_single_word;
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
                let status = if self.preferences.auto_word_card_on_single_word {
                    "已开启：划选单个词时直接展示词卡。"
                } else {
                    "已关闭划词直出词卡，将先展示译文。"
                };
                self.set_main_status(status, false, self.preferences.auto_word_card_on_single_word);
            }
            MainAction::ToggleStartup => {
                let target = !self.startup.enabled();
                if let Err(e) = self.startup.set_enabled(target) {
                    show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
                }
                self.sync_main_view();
            }
            MainAction::ToggleHistoryEnabled => {
                self.preferences.history_enabled = !self.preferences.history_enabled;
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
            }
            MainAction::ToggleCacheEnabled => {
                self.preferences.cache_enabled = !self.preferences.cache_enabled;
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
            }
            MainAction::ToggleTm => {
                self.preferences.tm_enabled = !self.preferences.tm_enabled;
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
                let status = if self.preferences.tm_enabled {
                    "已开启句级翻译记忆（TM）。"
                } else {
                    "已关闭句级翻译记忆（TM）。"
                };
                self.set_main_status(status, false, self.preferences.tm_enabled);
            }
            MainAction::ClearCache => {
                if confirm_yes_no(
                    self.main_win.hwnd(),
                    "清理翻译缓存",
                    "确定要清空所有本地翻译缓存吗？（历史记录和收藏不受影响）",
                ) {
                    if let Err(e) = self.history.clear_cache() {
                        show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
                    } else {
                        show_info(self.main_win.hwnd(), PRODUCT_NAME, "已清空翻译缓存。");
                    }
                }
            }
            MainAction::ClearTm => {
                if confirm_yes_no(
                    self.main_win.hwnd(),
                    "清空句级翻译记忆",
                    "确定要清空所有句级翻译记忆（TM）句对吗？（历史记录和生词本不受影响）",
                ) {
                    if let Err(e) = self.history.clear_tm() {
                        show_error(self.main_win.hwnd(), PRODUCT_NAME, &e);
                    } else {
                        self.refresh_live_counts();
                        show_info(self.main_win.hwnd(), PRODUCT_NAME, "已清空句级翻译记忆。");
                    }
                }
            }
            MainAction::SetIdleMinutes(mins) => {
                self.preferences.idle_minutes = mins;
                let _ = save_preferences(&self.preferences, None);
                self.arm_idle_timer();
                self.sync_main_view();
            }
            MainAction::SetVisionMode(mode) => {
                let normalized = VisionMode::from_pref(&mode).as_pref();
                self.preferences.vision_mode = normalized.to_string();
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
            }
            MainAction::SetOcrEngine(engine) => {
                let want_paddle = engine == "paddle_vl";
                self.preferences.ocr_engine = engine;
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
                if want_paddle
                    && !self.ocr_vl_engine.is_available()
                    && confirm_yes_no(
                        self.main_win.hwnd(),
                        "下载离线公式 OCR 模型",
                        "尚未下载离线公式 OCR 模型（PaddleOCR-VL-1.8，约 1.69 GB）。\n是否立即打开「本地模型管理」从 ModelScope 一键下载？",
                    )
                {
                    let cur = self.profiles.current();
                    let active_path = self.resolved_local_model_path(&cur.settings);
                    if let Some(chosen) = open_model_manager_dialog(
                        self.main_win.hwnd(),
                        &self.app_dir,
                        Some(&active_path),
                        self.palette,
                    ) {
                        let mut next = cur.settings;
                        next.model_path = Some(chosen);
                        next.backend = "local".into();
                        if let Ok(saved) = self.profiles.commit(next, &cur.inference_device, None) {
                            self.apply_profile_change(saved, true);
                        }
                    } else {
                        self.sync_main_view();
                    }
                }
            }
            MainAction::SetOcrLayout(layout) => {
                self.preferences.ocr_layout = layout;
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
            }
            MainAction::CopyContactEmail => {
                let _ = copy_formatted_text(self.main_win.hwnd(), &RichText::plain(CONTACT_EMAIL));
                show_info(
                    self.main_win.hwnd(),
                    PRODUCT_NAME,
                    &format!("已复制联系邮箱：{CONTACT_EMAIL}"),
                );
            }
            MainAction::OpenExternal(url) => {
                let _ = open_shell_target(&url);
            }
            MainAction::OpenLicenses(ocr) => {
                let target = if ocr {
                    self.app_dir.join("ocr").join("licenses")
                } else {
                    self.app_dir.join("licenses")
                };
                if target.exists() {
                    let _ = open_shell_target(&target.to_string_lossy());
                } else {
                    let fallback = self.app_dir.join("THIRD_PARTY_NOTICES.md");
                    if fallback.exists() {
                        let _ = open_shell_target(&fallback.to_string_lossy());
                    } else {
                        show_info(
                            self.main_win.hwnd(),
                            PRODUCT_NAME,
                            "当前目录未找到开源许可证文件夹。",
                        );
                    }
                }
            }
            MainAction::WindowGeometryChanged {
                x,
                y,
                width_logical,
                height_logical,
                maximized,
            } => {
                self.pending_geom = Some((x, y, width_logical, height_logical, maximized));
                unsafe {
                    let _ = SetTimer(self.main_win.hwnd(), TIMER_GEOM_SAVE, 500, None);
                }
            }
            MainAction::ThemeChanged => {
                if self.preferences.theme_mode == "system" {
                    sync_app_theme_mode("system");
                }
                let dark = resolve_dark_mode(&self.preferences.theme_mode);
                if dark != self.palette.dark {
                    self.palette = Palette::for_dark(dark);
                    self.popup.update_theme(self.palette);
                    self.spotlight.update_palette(self.palette);
                    self.snip_pins.update_palette(self.palette);
                    if let Some(ref qb) = self.quick_bar {
                        qb.set_theme(self.palette);
                    }
                    self.sync_preview_dialog_theme();
                    self.sync_main_view();
                }
            }
            MainAction::WindowActivated => {
                self.refresh_quick_bar_fullscreen();
            }
            MainAction::HideToTray => {
                self.main_win.hide();
            }
            MainAction::ExitApp | MainAction::SessionEnding => {
                self.shutdown();
            }
            MainAction::Timer(id) => match id {
                TIMER_IDLE_UNLOAD => {
                    unsafe {
                        let _ = KillTimer(self.main_win.hwnd(), TIMER_IDLE_UNLOAD);
                    }
                    if self.main_job.is_none()
                        && self.popup_job.is_none()
                        && self.spotlight_job.is_none()
                        && !self.compare_review_open
                    {
                        self.worker.send(WorkerCmd::IdleUnload);
                    } else {
                        self.arm_idle_timer();
                    }
                }
                TIMER_MAIN_COPY_FEEDBACK => {
                    unsafe {
                        let _ = KillTimer(self.main_win.hwnd(), TIMER_MAIN_COPY_FEEDBACK);
                    }
                    self.main_win.with_state(|s| s.copied_feedback = false);
                }
                TIMER_POPUP_COPY_FEEDBACK => {
                    unsafe {
                        let _ = KillTimer(self.main_win.hwnd(), TIMER_POPUP_COPY_FEEDBACK);
                    }
                    self.popup.set_copied_feedback(false);
                }
                TIMER_POPUP_SRC_COPY_FEEDBACK => {
                    unsafe {
                        let _ = KillTimer(self.main_win.hwnd(), TIMER_POPUP_SRC_COPY_FEEDBACK);
                    }
                    self.popup.set_source_copied_feedback(false);
                }
                TIMER_SPOTLIGHT_COPY_FEEDBACK => {
                    unsafe {
                        let _ = KillTimer(self.main_win.hwnd(), TIMER_SPOTLIGHT_COPY_FEEDBACK);
                    }
                    self.spotlight.set_copied_feedback(false);
                }
                TIMER_GEOM_SAVE => {
                    unsafe {
                        let _ = KillTimer(self.main_win.hwnd(), TIMER_GEOM_SAVE);
                    }
                    self.flush_pending_geom();
                }
                TIMER_AUTO_UPDATE_CHECK => {
                    unsafe {
                        let _ = KillTimer(self.main_win.hwnd(), TIMER_AUTO_UPDATE_CHECK);
                    }
                    if updater::should_auto_check_updates(
                        self.preferences.auto_check_updates,
                        self.preferences.last_update_check_epoch,
                        updater::now_unix_secs(),
                    ) {
                        self.start_update_check(true);
                    }
                }
                _ => {}
            },
        }
    }

    fn handle_popup_action(&mut self, act: PopupAction) {
        match act {
            PopupAction::TriggerTranslate => {
                let sel = self.popup.selection();
                let src_hwnd = self.popup.source_hwnd();
                let anchor = self.popup.anchor();
                if sel.text.trim().is_empty() {
                    self.popup.dismiss();
                    return;
                }
                // Upgrade selection with rich-text spans via UIA before starting translation
                let (job_id, _) = self.alloc_job();
                self.pending_rich_trigger = Some(PendingPopupTrigger {
                    job_id,
                    source_hwnd: src_hwnd,
                    anchor,
                });
                let auto_wc = self.preferences.auto_word_card_on_single_word
                    && is_single_word(&sel.text);
                self.popup.start_card(
                    sel.clone(),
                    src_hwnd,
                    anchor.x,
                    anchor.y,
                    if auto_wc { "词卡释义" } else { "译文" },
                    if auto_wc { "正在准备词卡…" } else { "正在准备翻译…" },
                    false,
                    true,
                );
                if auto_wc {
                    self.popup.set_word_card_mode(true, false);
                }
                if src_hwnd != 0 {
                    self.uia
                        .upgrade_rich(job_id, src_hwnd, anchor.x, anchor.y, sel);
                } else {
                    self.pending_rich_trigger = None;
                    let origin = if auto_wc {
                        JobOrigin::PopupWordCard
                    } else {
                        JobOrigin::Popup
                    };
                    self.start_popup_translation(sel, src_hwnd, anchor, origin, true, None);
                }
            }
            PopupAction::ChangeTarget(code) => {
                self.preferences.record_recent_target_language(&code);
                let _ = save_preferences(&self.preferences, None);
                let recent = self.preferences.recent_target_languages.clone();
                self.popup.set_target_code(&code);
                self.popup.set_recent_target_languages(recent.clone());
                self.main_win.with_state(|s| {
                    s.recent_target_languages = recent.clone();
                    s.preferences.recent_target_languages = recent;
                });
                let sel = self.popup.selection();
                if !sel.text.trim().is_empty() {
                    let src_hwnd = self.popup.source_hwnd();
                    let anchor = self.popup.anchor();
                    let was_wc = self.popup.is_word_card();
                    let origin = if was_wc {
                        JobOrigin::PopupWordCard
                    } else if self.popup_is_screenshot {
                        JobOrigin::Screenshot
                    } else {
                        JobOrigin::Popup
                    };
                    self.start_popup_translation_ex(
                        sel,
                        src_hwnd,
                        anchor,
                        origin,
                        false,
                        Some(code),
                        false,
                        was_wc,
                    );
                }
            }
            PopupAction::CopySource => {
                let sel = self.popup.selection();
                if !sel.text.is_empty()
                    && copy_formatted_text(self.popup.hwnd(), &sel).is_ok() {
                        self.popup.set_source_copied_feedback(true);
                        unsafe {
                            let _ = SetTimer(
                                self.main_win.hwnd(),
                                TIMER_POPUP_SRC_COPY_FEEDBACK,
                                1600,
                                None,
                            );
                        }
                    }
            }
            PopupAction::Copy => {
                let res = self.popup.result();
                if !res.text.is_empty()
                    && copy_formatted_text(self.popup.hwnd(), &res).is_ok() {
                        self.popup.set_copied_feedback(true);
                        unsafe {
                            let _ = SetTimer(
                                self.main_win.hwnd(),
                                TIMER_POPUP_COPY_FEEDBACK,
                                1600,
                                None,
                            );
                        }
                    }
            }
            PopupAction::Close => {
                self.cancel_popup_job();
                self.popup_word_card_stack.clear();
                self.speech.stop();
                self.popup_speaking = false;
                self.popup.set_speaking_state(false);
                self.popup.dismiss();
            }
            PopupAction::Cancel => {
                self.cancel_popup_job();
                self.popup.set_cancelled();
            }
            PopupAction::EditSource => {
                let sel = self.popup.selection();
                let src_hwnd = self.popup.source_hwnd();
                let anchor = self.popup.anchor();
                if let Some(edited) =
                    open_source_editor(self.visible_modal_owner(), &sel.text, self.palette)
                {
                    self.start_popup_translation(
                        RichText::plain(edited),
                        src_hwnd,
                        anchor,
                        JobOrigin::Popup,
                        false,
                        Some(self.popup.target_code()),
                    );
                }
            }
            PopupAction::WordCard => {
                let sel = self.popup.selection();
                let src_hwnd = self.popup.source_hwnd();
                let anchor = self.popup.anchor();
                if is_word(&sel.text) {
                    self.start_popup_translation(
                        sel,
                        src_hwnd,
                        anchor,
                        JobOrigin::PopupWordCard,
                        false,
                        Some(self.popup.target_code()),
                    );
                }
            }
            PopupAction::BackToTranslation => {
                let sel = self.popup.selection();
                if !sel.text.trim().is_empty() {
                    let src_hwnd = self.popup.source_hwnd();
                    let anchor = self.popup.anchor();
                    self.start_popup_translation(
                        sel,
                        src_hwnd,
                        anchor,
                        JobOrigin::Popup,
                        false,
                        Some(self.popup.target_code()),
                    );
                }
            }
            PopupAction::WordCardDeep => {
                self.start_popup_word_card_deep();
            }
            PopupAction::WordCardRefresh => {
                let sel = self.popup.selection();
                if !sel.text.trim().is_empty() {
                    let src_hwnd = self.popup.source_hwnd();
                    let anchor = self.popup.anchor();
                    self.start_popup_translation_ex(
                        sel,
                        src_hwnd,
                        anchor,
                        JobOrigin::PopupWordCard,
                        false,
                        Some(self.popup.target_code()),
                        true,
                        true,
                    );
                }
            }
            PopupAction::WordCardDrill(term) => {
                let clean = term.trim();
                if clean.is_empty() {
                    return;
                }
                let cur_raw = self.popup.word_card_raw();
                if !cur_raw.is_empty() {
                    if self.popup_word_card_stack.len() >= 16 {
                        self.popup_word_card_stack.remove(0);
                    }
                    self.popup_word_card_stack.push(WordCardSnapshot {
                        selection: self.popup.selection(),
                        raw_result: cur_raw,
                        target_code: self.popup.target_code(),
                        record_id: self.popup_record_id,
                        favourite: self.popup_favourite,
                        badge: self.popup_last_badge.clone(),
                    });
                }
                let src_hwnd = self.popup.source_hwnd();
                let anchor = self.popup.anchor();
                let target = self.popup.target_code();
                self.start_popup_translation_ex(
                    RichText::plain(clean),
                    src_hwnd,
                    anchor,
                    JobOrigin::PopupWordCard,
                    false,
                    Some(target),
                    false,
                    true,
                );
            }
            PopupAction::WordCardBack => {
                let Some(snap) = self.popup_word_card_stack.pop() else {
                    self.popup.set_word_card_can_back(false);
                    return;
                };
                self.cancel_popup_job();
                let src_hwnd = self.popup.source_hwnd();
                let anchor = self.popup.anchor();
                let can_back = !self.popup_word_card_stack.is_empty();
                self.popup_record_id = snap.record_id;
                self.popup_favourite = snap.favourite;
                self.popup_last_badge = snap.badge.clone();
                self.popup.set_target_code(&snap.target_code);
                self.popup.start_card(
                    snap.selection,
                    src_hwnd,
                    anchor.x,
                    anchor.y,
                    "词卡释义",
                    "",
                    false,
                    false,
                );
                self.popup.set_word_card_mode(true, can_back);
                self.popup.set_favourite_state(snap.favourite);
                self.popup.complete(
                    &RichText::plain(snap.raw_result),
                    false,
                    &snap.badge,
                    false,
                    Some("词卡释义"),
                );
            }
            PopupAction::SpeakText(text) => {
                let clean = text.trim();
                if !clean.is_empty() {
                    self.speech.stop();
                    self.speech.speak(clean);
                    self.popup_speaking = true;
                    self.popup.set_speaking_state(true);
                }
            }
            PopupAction::AlignedReading => {
                if !self.popup_segments.is_empty() {
                    open_aligned_reading(
                        self.visible_modal_owner(),
                        &self.popup_segments,
                        self.palette,
                    );
                }
            }
            PopupAction::ToggleFavourite => {
                if let Some(rid) = self.popup_record_id {
                    let next = !self.popup_favourite;
                    if self.history.set_favourite(rid, next).is_ok() {
                        self.popup_favourite = next;
                        self.popup.set_favourite_state(next);
                        self.refresh_live_counts();
                    }
                }
            }
            PopupAction::ToggleSpeech => {
                if self.popup_speaking {
                    self.speech.stop();
                    self.popup_speaking = false;
                    self.popup.set_speaking_state(false);
                } else {
                    let speak_txt = if self.popup.is_word_card() {
                        self.popup
                            .word_card_data()
                            .map(|d| d.headword)
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| self.popup.selection().text)
                    } else {
                        self.popup.result().text
                    };
                    if !speak_txt.trim().is_empty() {
                        self.speech.speak(speak_txt.trim());
                        self.popup_speaking = true;
                        self.popup.set_speaking_state(true);
                    }
                }
            }
            PopupAction::CompareReview => {
                self.open_compare_review(true);
            }
            PopupAction::Polish(code) => {
                let sel = self.popup.selection();
                if !sel.text.trim().is_empty() {
                    let mode = PolishMode::from_code(&code);
                    let src_hwnd = self.popup.source_hwnd();
                    let anchor = self.popup.anchor();
                    self.start_popup_translation(
                        sel,
                        src_hwnd,
                        anchor,
                        JobOrigin::PopupPolish(mode),
                        false,
                        Some(format!("polish:{}", mode.code())),
                    );
                }
            }
            PopupAction::OpenPreview {
                title,
                raw_markdown,
            } => {
                self.open_standalone_preview(&title, &raw_markdown, false);
            }
            PopupAction::OpenExternalUrl(url) => {
                let _ = open_shell_target(&url);
            }
            PopupAction::PreviewCopyText(text) => {
                if !text.is_empty()
                    && copy_formatted_text(self.popup.hwnd(), &RichText::plain(&text)).is_ok()
                {
                    self.popup.set_copied_feedback(true);
                    unsafe {
                        let _ = SetTimer(
                            self.main_win.hwnd(),
                            TIMER_POPUP_COPY_FEEDBACK,
                            1600,
                            None,
                        );
                    }
                }
            }
        }
    }

    fn handle_spotlight_event(&mut self, ev: SpotlightEvent) {
        match ev {
            SpotlightEvent::Translate { text, target } => {
                let clean = text.trim();
                if clean.is_empty() {
                    return;
                }
                self.cancel_spotlight_job();
                let (id, cancel) = self.alloc_job();
                self.spotlight_job = Some(ActiveJob {
                    id,
                    cancel: Arc::clone(&cancel),
                });
                self.remember_context(clean);
                self.spotlight.set_loading("正在翻译…");

                let profile = self.profiles.current();
                let effective_tpl =
                    self.effective_prompt(profile.settings.prompt_template.as_deref());
                self.worker.send(WorkerCmd::Translate(TranslateJob {
                    id,
                    origin: JobOrigin::Spotlight,
                    source: RichText::plain(clean),
                    target_code: target,
                    glossary: self.glossary.clone(),
                    prompt_template: effective_tpl,
                    deep_base: None,
                    model_settings: profile.settings,
                    inference_device: profile.inference_device,
                    use_cache: self.preferences.cache_enabled,
                    save_history: self.preferences.history_enabled,
                    tm_enabled: self.preferences.tm_enabled,
                    tone: self.preferences.tone.clone(),
                    cancel,
                }));
            }
            SpotlightEvent::Cancel => {
                self.cancel_spotlight_job();
            }
            SpotlightEvent::TargetChanged(code) => {
                self.preferences.record_recent_target_language(&code);
                let _ = save_preferences(&self.preferences, None);
                let recent = self.preferences.recent_target_languages.clone();
                self.popup.set_recent_target_languages(recent.clone());
                self.main_win.with_state(|s| {
                    s.recent_target_languages = recent.clone();
                    s.preferences.recent_target_languages = recent;
                });
            }
            SpotlightEvent::CopyResult(rich) => {
                if !rich.text.is_empty()
                    && copy_formatted_text(self.spotlight.hwnd(), &RichText::plain(&rich.text))
                        .is_ok()
                {
                    self.spotlight.set_copied_feedback(true);
                    unsafe {
                        let _ = SetTimer(
                            self.main_win.hwnd(),
                            TIMER_SPOTLIGHT_COPY_FEEDBACK,
                            1600,
                            None,
                        );
                    }
                }
            }
            SpotlightEvent::PinToDesktop {
                source,
                result,
                target,
            } => {
                self.cancel_spotlight_job();
                self.spotlight.hide();
                self.cancel_popup_job();
                self.popup_word_card_stack.clear();
                self.popup_segments.clear();
                self.popup_record_id = None;
                self.popup_favourite = false;
                self.popup_speaking = false;
                self.popup_is_screenshot = false;
                self.popup_last_badge = "已固定".into();
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                self.popup.start_card(
                    RichText::plain(&source),
                    0,
                    pt.x,
                    pt.y,
                    "译文",
                    "",
                    false,
                    false,
                );
                self.popup.set_target_code(&target);
                self.popup.set_favourite_state(false);
                self.popup.set_speaking_state(false);
                self.popup.set_pinned(true);
                let display = self.format_regular_result(&result, false);
                self.popup.complete_with_raw(
                    &display,
                    &result.text,
                    false,
                    "已固定",
                    false,
                    Some("译文"),
                );
            }
            SpotlightEvent::OpenInMain {
                source,
                result,
                target,
            } => {
                self.cancel_spotlight_job();
                self.spotlight.hide();
                self.cancel_main_job();
                self.main_source = RichText::plain(&source);
                self.main_result = RichText::plain(&result.text);
                self.main_last_target = target.clone();
                self.main_segments.clear();
                self.main_record_id = None;
                self.main_favourite = false;
                self.main_is_polish = false;
                self.main_is_word_card = false;
                self.reset_main_result_preview();
                self.main_win.set_source_text(&source);
                self.main_win.set_result_compact(false);
                let display = self.format_regular_result(&self.main_result, false);
                self.main_win.set_result_rich(&display);
                let lang_name = language_label(&target).unwrap_or("译文");
                let has_res = !self.main_result.text.is_empty();
                self.main_win.with_state(|s| {
                    s.settings_open = false;
                    s.translating = false;
                    s.has_result = has_res;
                    s.has_segments = false;
                    s.is_polish_result = false;
                    s.result_can_preview = has_res;
                    s.is_favourite = false;
                    s.result_badge = format!("{lang_name} · 聚光灯");
                    s.status_text = "已从聚光灯快译载入。".into();
                    s.status_is_error = false;
                    s.status_is_success = true;
                });
                let final_raw = self.main_result.text.clone();
                self.maybe_auto_preview_main_result(&final_raw, false);
                self.main_win.show(self.preferences.maximized);
            }
            SpotlightEvent::OpenWordCard { word, target } => {
                self.cancel_spotlight_job();
                self.spotlight.hide();
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                self.start_popup_translation(
                    RichText::plain(word),
                    0,
                    pt,
                    JobOrigin::PopupWordCard,
                    false,
                    Some(target),
                );
            }
            SpotlightEvent::ToggleSpeak { text } => {
                if self.spotlight_speaking {
                    self.speech.stop();
                    self.spotlight_speaking = false;
                    self.spotlight.set_speaking_state(false);
                } else {
                    let clean = text.trim();
                    if !clean.is_empty() {
                        self.speech.stop();
                        self.popup_speaking = false;
                        self.popup.set_speaking_state(false);
                        self.speech.speak(clean);
                        self.spotlight_speaking = true;
                        self.spotlight.set_speaking_state(true);
                    }
                }
            }
            SpotlightEvent::OpenPreview { raw_markdown } => {
                self.spotlight.hide();
                self.open_standalone_preview("聚光灯快译 · 预览", &raw_markdown, false);
            }
            SpotlightEvent::OpenExternalUrl(url) => {
                let _ = open_shell_target(&url);
            }
            SpotlightEvent::PreviewCopyText(text) => {
                if !text.is_empty()
                    && copy_formatted_text(self.spotlight.hwnd(), &RichText::plain(&text)).is_ok()
                {
                    self.spotlight.set_copied_feedback(true);
                }
            }
            SpotlightEvent::Hidden => {
                self.cancel_spotlight_job();
                if self.spotlight_speaking {
                    self.speech.stop();
                    self.spotlight_speaking = false;
                    self.spotlight.set_speaking_state(false);
                }
            }
        }
    }

    fn handle_snip_pin_event(&mut self, ev: SnipPinEvent) {
        match ev {
            SnipPinEvent::CopyImage(img) => {
                if let Err(e) = copy_bgra_to_clipboard(self.main_win.hwnd(), &img) {
                    self.set_main_status(&e, true, false);
                }
            }
            SnipPinEvent::OcrTranslate(img) => {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                let dpi = crate::platform::theme::monitor_at(pt.x, pt.y).dpi;
                self.start_popup_image_translation(PopupImageSource::Pinned(img), pt, dpi);
            }
            SnipPinEvent::OcrCopy(img) => {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                self.start_popup_ocr_copy_image(img, pt);
            }
            SnipPinEvent::OcrFormula(img) => {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                self.start_popup_formula_ocr(PopupImageSource::Pinned(img), pt);
            }
            SnipPinEvent::Closed(_hwnd_id) => {}
        }
    }

    fn handle_quick_bar_event(&mut self, ev: QuickBarEvent) {
        match ev {
            QuickBarEvent::Action(act) => {
                self.dispatch_quick_action(QuickAction::from_quick_bar(act));
            }
            QuickBarEvent::PlacementChanged(placement) => {
                apply_quick_bar_placement_to_preferences(&mut self.preferences, &placement);
                let _ = save_preferences(&self.preferences, None);
                self.sync_main_view();
            }
            QuickBarEvent::HideRequested => {
                self.set_quick_bar_enabled(false);
            }
            QuickBarEvent::OpenSettings => {
                self.main_win.open_settings(SettingsSection::Interaction);
                self.main_win.show(self.preferences.maximized);
                self.refresh_quick_bar_fullscreen();
            }
        }
    }

    fn handle_tray_quick_event(&mut self, ev: TrayQuickEvent) {
        match ev {
            TrayQuickEvent::LeftClick => {
                let code = self.preferences.tray_left_click.clone();
                self.dispatch_quick_action_code(&code);
            }
            TrayQuickEvent::MiddleClick => {
                let code = self.preferences.tray_middle_click.clone();
                self.dispatch_quick_action_code(&code);
            }
            TrayQuickEvent::OcrFormula => {
                self.begin_screenshot_for_kind(false, OverlayCaptureKind::OcrFormula);
            }
            TrayQuickEvent::ToggleQuickBar => {
                self.set_quick_bar_enabled(!self.preferences.quick_bar_enabled);
            }
        }
    }

    fn handle_tray_event(&mut self, ev: TrayEvent) {
        match ev {
            TrayEvent::Open => self.dispatch_quick_action(QuickAction::OpenMain),
            TrayEvent::Spotlight => self.toggle_spotlight(),
            TrayEvent::Screenshot => self.begin_screenshot(false, false),
            TrayEvent::OcrOnly => self.begin_screenshot(false, true),
            TrayEvent::OpenVocab => {
                let owner = self.visible_modal_owner();
                self.open_vocab_review(owner);
            }
            TrayEvent::ToggleSelectionEnabled => {
                self.handle_main_action(MainAction::TogglePopupEnabled);
            }
            TrayEvent::ToggleStartup => self.handle_main_action(MainAction::ToggleStartup),
            TrayEvent::Exit => self.shutdown(),
        }
    }

    fn handle_hotkey_event(&mut self, ev: HotkeyAction) {
        match ev {
            HotkeyAction::Spotlight { .. } => self.toggle_spotlight(),
            HotkeyAction::Screenshot => self.begin_screenshot(false, false),
            HotkeyAction::OcrOnly => self.begin_screenshot(false, true),
            HotkeyAction::Selection { text, x, y } => {
                let origin = if self.preferences.auto_word_card_on_single_word
                    && is_single_word(&text.text)
                {
                    JobOrigin::PopupWordCard
                } else {
                    JobOrigin::Popup
                };
                self.start_popup_translation(
                    text,
                    0,
                    POINT { x, y },
                    origin,
                    false,
                    None,
                );
            }
            HotkeyAction::SelectionError { message, x, y } => {
                self.popup.start_card(
                    RichText::default(),
                    0,
                    x,
                    y,
                    "划词翻译",
                    "",
                    false,
                    false,
                );
                self.popup
                    .complete(&RichText::plain(message), true, "", false, None);
            }
            HotkeyAction::ReplaceSelection {
                text,
                target_hwnd,
                x,
                y,
            } => {
                self.start_popup_translation(
                    text,
                    target_hwnd,
                    POINT { x, y },
                    JobOrigin::Replace,
                    false,
                    None,
                );
            }
            HotkeyAction::ReplaceError { message, x, y } => {
                self.popup.start_card(
                    RichText::default(),
                    0,
                    x,
                    y,
                    "原地翻译替换",
                    "",
                    false,
                    false,
                );
                self.popup
                    .complete(&RichText::plain(message), true, "", false, None);
            }
        }
    }

    fn handle_mouse_event(&mut self, ev: MouseEvent) {
        match ev {
            MouseEvent::Press { serial, x, y } => {
                self.latest_mouse_serial = serial;
                self.uia.note_serial(serial);
                let pt_hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
                if self.popup.is_visible()
                    && !self.popup.is_pinned()
                    && !self.popup.is_dragging()
                    && self.popup.dismiss_on_focus_loss()
                    && !self.popup.contains_point(x, y)
                    && !self.popup.contains_hwnd(pt_hwnd)
                    && !self.snip_pins.contains_point(x, y)
                    && !self.snip_pins.contains_hwnd(pt_hwnd)
                    && !self.spotlight.contains_hwnd(pt_hwnd)
                    && !self.quick_bar_contains_point(x, y)
                    && !self.quick_bar_contains_hwnd(pt_hwnd)
                    && !self.preview_dialog_contains_hwnd(pt_hwnd)
                {
                    self.cancel_popup_job();
                    self.popup.dismiss();
                }
            }
            MouseEvent::Gesture { serial, hwnd, x, y } => {
                self.latest_mouse_serial = serial;
                if !self.preferences.popup_enabled {
                    return;
                }
                let app_name = application_name(HWND(hwnd as _));
                if !app_name.is_empty() && self.interaction.shortcut_only.contains(&app_name) {
                    return;
                }
                self.uia.probe_hover(serial, hwnd, x, y);
            }
        }
    }

    fn apply_history_record(&mut self, rec: HistoryRecord) {
        self.cancel_main_job();
        self.main_source = rec.source.clone();
        self.main_result = rec.result.clone();
        self.main_last_target = rec.target.clone();
        self.main_segments = rec.segments.clone();
        self.main_record_id = Some(rec.id);
        self.main_favourite = rec.favourite;
        self.main_is_polish = false;
        self.main_is_word_card = false;
        self.reset_main_result_preview();
        self.target_code = rec.target.clone();

        self.main_win.set_source_text(&rec.source.text);
        self.main_win.set_result_compact(false);
        let display = self.format_regular_result(&rec.result, false);
        self.main_win.set_result_rich(&display);
        let lang_name = language_label(&rec.target).unwrap_or("译文");
        let has_res = !rec.result.text.is_empty();
        self.main_win.with_state(|s| {
            s.settings_open = false;
            s.target_code = rec.target;
            s.translating = false;
            s.has_result = has_res;
            s.has_segments = rec.segments.len() > 1;
            s.is_polish_result = false;
            s.result_can_preview = has_res;
            s.is_favourite = rec.favourite;
            s.result_badge = format!("{lang_name} · 历史回填");
            s.status_text = "已从历史记录载入。".into();
            s.status_is_error = false;
            s.status_is_success = true;
        });
        let raw_hist = rec.result.text;
        self.maybe_auto_preview_main_result(&raw_hist, false);
    }

    fn flush_pending_geom(&mut self) {
        if let Some((x, y, w, h, max)) = self.pending_geom.take() {
            self.preferences.window_x = Some(x);
            self.preferences.window_y = Some(y);
            self.preferences.window_width = w;
            self.preferences.window_height = h;
            self.preferences.maximized = max;
            let _ = save_preferences(&self.preferences, None);
        }
    }

    fn shutdown(&mut self) {
        if self.exiting {
            return;
        }
        self.exiting = true;
        close_screen_overlay();
        self.cancel_main_job();
        self.cancel_popup_job();
        self.cancel_spotlight_job();
        self.cloud_pool.abort_active_requests();
        self.flush_pending_geom();
        let hwnd = self.main_win.hwnd();
        unsafe {
            let _ = KillTimer(hwnd, TIMER_IDLE_UNLOAD);
            let _ = KillTimer(hwnd, TIMER_MAIN_COPY_FEEDBACK);
            let _ = KillTimer(hwnd, TIMER_POPUP_COPY_FEEDBACK);
            let _ = KillTimer(hwnd, TIMER_POPUP_SRC_COPY_FEEDBACK);
            let _ = KillTimer(hwnd, TIMER_SPOTLIGHT_COPY_FEEDBACK);
            let _ = KillTimer(hwnd, TIMER_GEOM_SAVE);
            let _ = KillTimer(hwnd, TIMER_AUTO_UPDATE_CHECK);
            if !self.fg_hook.0.is_null() {
                let _ = UnhookWinEvent(self.fg_hook);
            }
        }
        FG_BRIDGE.with(|c| *c.borrow_mut() = None);
        self.spotlight.hide();
        self.popup.close_all_pinned();
        self.popup.dismiss();
        self.snip_pins.close_all();
        if let Some(qb) = self.quick_bar.take() {
            qb.destroy();
        }
        if let Ok(mut slot) = self.preview_dialog.try_borrow_mut() {
            if let Some(dlg) = slot.take() {
                dlg.destroy();
            }
        }
        self.main_win.destroy_previews();
        self.main_win.hide();
        self.speech.stop();
        self.double_tap.take();
        self.mouse_hook.take();
        self.hotkeys.take();
        self.tray.take();
        self.uia.stop();
        self.engine.close();
        self.ocr_vl_engine.close();
        self.worker.stop();
        unsafe {
            PostQuitMessage(0);
        }
    }
}

// ---------------------------------------------------------------------------
// OCR Helper Pipeline
// ---------------------------------------------------------------------------

fn run_paddle_vl_ocr_bgra(
    ocr_vl: &LocalOcrEngine,
    width: u32,
    height: u32,
    bgra: &[u8],
    task: LocalOcrTask,
    cancel: &AtomicBool,
) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("__cancelled__".into());
    }
    let png = encode_bgra_to_png_bytes(width, height, bgra, LOCAL_OCR_MAX_EDGE)?;
    match ocr_vl.recognize_png(&png, task, Some(cancel)) {
        Err(_) if cancel.load(Ordering::Relaxed) => Err("__cancelled__".into()),
        other => other,
    }
}

fn run_paddle_vl_ocr_snapshots(
    ocr_vl: &LocalOcrEngine,
    snapshots: &[MonitorSnapshotBgra],
    bounds: RECT,
    task: LocalOcrTask,
    cancel: &AtomicBool,
) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("__cancelled__".into());
    }
    let (w, h, bgra) = crop_snapshots_bgra(snapshots, bounds).or_else(|_| capture_region_bgra(bounds))?;
    run_paddle_vl_ocr_bgra(ocr_vl, w as u32, h as u32, &bgra, task, cancel)
}

fn run_ocr_pipeline(
    app_dir: &std::path::Path,
    snapshots: &[MonitorSnapshotBgra],
    bounds: RECT,
    engine_pref: &str,
    layout: &str,
    cancel: &AtomicBool,
) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("__cancelled__".into());
    }
    let (w, h, gray) = match crop_snapshots_bgra_to_gray(snapshots, bounds) {
        Ok(v) => v,
        Err(_) => capture_region_gray(bounds)?,
    };
    if cancel.load(Ordering::Relaxed) {
        return Err("__cancelled__".into());
    }
    let dpi = effective_dpi_for_rect(bounds);
    run_ocr_with_engine_and_dpi(app_dir, w, h, &gray, engine_pref, layout, dpi, Some(cancel))
}

fn should_intercept_popup_escape(
    root_is_popup: bool,
    root_is_main: bool,
    popup_visible: bool,
    popup_pinned: bool,
    popup_dragging: bool,
    overlay_active: bool,
) -> bool {
    if overlay_active || !popup_visible || popup_dragging {
        return false;
    }
    if root_is_popup {
        true
    } else {
        root_is_main && !popup_pinned
    }
}

fn should_hijack_ctrl_v_as_image_ocr(settings_open: bool, clipboard_has_text: bool) -> bool {
    !settings_open && !clipboard_has_text
}

#[allow(clippy::too_many_arguments)]
fn open_standalone_preview_shared(
    slot: &Rc<RefCell<Option<PreviewDialog>>>,
    clipboard_owner_hwnd: HWND,
    env_hub: &WebViewEnvHub,
    asset_resolver: &AssetResolver,
    palette: Palette,
    display: &DisplaySettings,
    title: &str,
    raw_markdown: &str,
    streaming: bool,
) {
    let mut created_now = false;
    {
        let Ok(mut guard) = slot.try_borrow_mut() else {
            return;
        };
        if guard.is_none() {
            let owner_raw = clipboard_owner_hwnd.0 as isize;
            let on_copy: Box<dyn Fn(&str)> = Box::new(move |raw: &str| {
                let _ = copy_formatted_text(HWND(owner_raw as _), &RichText::plain(raw));
            });
            let on_url: Box<dyn Fn(&str)> = Box::new(|url: &str| {
                if is_allowed_external_url(url) {
                    let _ = open_shell_target(url);
                }
            });
            match PreviewDialog::new(
                windows::Win32::Foundation::HINSTANCE::default(),
                env_hub.clone(),
                Arc::clone(asset_resolver),
                palette,
                display.clone(),
                on_copy,
                on_url,
            ) {
                Ok(dlg) => {
                    *guard = Some(dlg);
                    created_now = true;
                }
                Err(_) => return,
            }
        }
    }

    let render_json = build_render_message_json(raw_markdown, streaming);
    let fallback_rich = if has_markdown_syntax(raw_markdown) {
        render_translation_markdown(raw_markdown, streaming)
    } else {
        RichText::plain(raw_markdown)
    };
    let theme_json = build_preview_theme_json(palette, display);
    if let Ok(guard) = slot.try_borrow() {
        if let Some(ref dlg) = *guard {
            if created_now {
                dlg.set_theme(palette, &theme_json);
            }
            dlg.open_or_update(title, raw_markdown, &render_json, &fallback_rich, streaming);
        }
    }
}

fn format_regular_markdown(raw: &RichText, enabled: bool, is_streaming: bool) -> RichText {
    if !enabled {
        return raw.clone();
    }
    if has_markdown_syntax(&raw.text) || (is_streaming && raw.spans.is_empty()) {
        render_translation_markdown(&raw.text, is_streaming)
    } else {
        raw.clone()
    }
}

fn shorten_label(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = chars[..max_chars.saturating_sub(1)].iter().collect();
        out.push('…');
        out
    }
}

fn shorten_model_filename(name: &str) -> String {
    let base = name
        .strip_suffix(".gguf")
        .or_else(|| name.strip_suffix(".GGUF"))
        .unwrap_or(name);
    let compact = base.replace("-Q4_K_M", "").replace("-q4_k_m", "");
    shorten_label(&compact, 18)
}

fn format_tray_tooltip(settings: &ModelSettings, default_model_path: &std::path::Path) -> String {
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

// ---------------------------------------------------------------------------
// Public Application Entry Point (Zero-Polling MsgWaitForMultipleObjects Loop)
// ---------------------------------------------------------------------------

pub fn run(instance: SingleInstance, background: bool) -> Result<(), String> {
    let app_dir = app_directory();
    let preferences = load_preferences(None);
    sync_app_theme_mode(&preferences.theme_mode);
    let palette = Palette::for_dark(resolve_dark_mode(&preferences.theme_mode));
    let initial_target = preferences.target.clone();
    let display = load_display_settings(None);
    let interaction = load_interaction_settings(None);
    let glossary = load_glossary(None);
    let (legacy_settings, legacy_dev) = load_legacy_model_settings(Some(&app_dir));
    let profiles = ModelProfilesStore::new(legacy_settings, legacy_dev, Some(app_dir.clone()), None);
    let startup = StartupRegistration::current();
    let history = Arc::new(HistoryStore::open(None)?);
    let engine = Arc::new(LocalEngine::new(app_dir.clone()));
    let ocr_vl_engine = Arc::new(LocalOcrEngine::new(app_dir.clone()));
    let cloud_pool = Arc::new(CloudClientPool::new_with_proxy(ProxyMode::from_pref(
        &preferences.proxy_mode,
    )));

    let active_profile = profiles.current();
    engine.set_model(active_profile.settings.model_path.clone());
    engine.set_preference(&active_profile.inference_device);
    ocr_vl_engine.set_preference(&active_profile.inference_device);

    let (tx, rx) = mpsc::channel::<AppEvent>();
    let bridge = EventBridge::new(tx);

    let initial_view = MainViewState {
        palette,
        target_code: initial_target.clone(),
        recent_target_languages: preferences.recent_target_languages.clone(),
        model_state: "idle".into(),
        model_pill_label: "正在准备…".into(),
        model_detail_name: String::new(),
        model_detail_device: String::new(),
        result_badge: String::new(),
        status_text: "就绪 · 划词或输入文本开始翻译".into(),
        status_is_error: false,
        status_is_success: false,
        translating: false,
        has_result: false,
        has_segments: false,
        is_polish_result: false,
        polish_diff_enabled: true,
        result_can_preview: false,
        result_preview_active: false,
        result_has_formula_or_table: false,
        source_preview_active: false,
        source_has_formula_or_table: false,
        webview2_version: detect_webview2_version(),
        is_favourite: false,
        copied_feedback: false,
        source_chars: 0,
        glossary_hits: 0,
        vocab_due_count: history.vocab_srs_stats(now_unix_secs()).due_now,
        tm_entry_count: history.tm_entry_count(),
        settings_open: false,
        section: SettingsSection::Model,
        profiles: profiles.names(),
        active_profile: profiles.active_name(),
        model_settings: active_profile.settings.clone(),
        inference_device: active_profile.inference_device.clone(),
        cloud_feedback: String::new(),
        cloud_feedback_error: false,
        cloud_testing: false,
        cloud_fetching_models: false,
        checking_update: false,
        available_update: None,
        display: display.clone(),
        interaction: interaction.clone(),
        preferences: preferences.clone(),
        glossary: glossary.clone(),
        startup_enabled: startup.enabled(),
    };

    // Re-entrancy-safe event drain handle installed once App is constructed
    type DrainHandle = Rc<RefCell<Option<Box<dyn Fn()>>>>;
    let drain_fn: DrainHandle = Rc::new(RefCell::new(None));
    let drain_for_wnd = Rc::clone(&drain_fn);
    let bridge_main = bridge.clone();
    let engine_for_end = Arc::clone(&engine);
    let ocr_vl_for_end = Arc::clone(&ocr_vl_engine);
    let cloud_for_end = Arc::clone(&cloud_pool);
    let webview_env_hub = WebViewEnvHub::new(app_data_dir().join("webview2"));
    let preview_asset_resolver = build_embedded_asset_resolver();
    let webview2_version = initial_view.webview2_version.clone();
    let preview_dialog: Rc<RefCell<Option<PreviewDialog>>> = Rc::new(RefCell::new(None));

    let main_win = MainWindow::create(initial_view, move |act| {
        if matches!(act, MainAction::DrainAppEvents) {
            if let Some(ref f) = *drain_for_wnd.borrow() {
                f();
            }
        } else if matches!(act, MainAction::SessionEnding) {
            // WM_ENDSESSION is synchronous: abort WinHTTP and tear down llama-server
            // immediately, then drain shutdown cleanly if not re-entering a modal loop.
            cloud_for_end.abort_active_requests();
            engine_for_end.close();
            ocr_vl_for_end.close();
            bridge_main.send(AppEvent::Main(MainAction::SessionEnding));
            if let Some(ref f) = *drain_for_wnd.borrow() {
                f();
            }
        } else {
            bridge_main.send(AppEvent::Main(act));
        }
    })?;
    main_win.attach_webview_runtime(
        webview_env_hub.clone(),
        Arc::clone(&preview_asset_resolver),
    );
    bridge.attach_hwnd(main_win.hwnd());

    let bridge_popup = bridge.clone();
    let popup = SelectionPopup::create(palette, display.clone(), move |act| {
        bridge_popup.send(AppEvent::Popup(act));
    })?;
    popup.attach_webview_runtime(
        webview_env_hub.clone(),
        Arc::clone(&preview_asset_resolver),
    );
    popup.set_auto_preview_formula(preferences.auto_preview_formula);
    popup.set_target_code(&initial_target);
    popup.set_recent_target_languages(preferences.recent_target_languages.clone());

    let bridge_spotlight = bridge.clone();
    let spotlight = SpotlightBar::create(palette, display.clone(), move |ev| {
        bridge_spotlight.send(AppEvent::Spotlight(ev));
    })?;
    spotlight.attach_webview_runtime(
        webview_env_hub.clone(),
        Arc::clone(&preview_asset_resolver),
    );
    spotlight.set_auto_preview_formula(preferences.auto_preview_formula);

    let bridge_snip = bridge.clone();
    let snip_pins = SnipPinManager::new(move |ev| {
        bridge_snip.send(AppEvent::SnipPin(ev));
    });

    let bridge_qb = bridge.clone();
    let qb_placement = quick_bar_placement_from_preferences(&preferences);
    let quick_bar = QuickBar::create(
        palette,
        qb_placement,
        preferences.quick_bar_enabled,
        move |ev| {
            bridge_qb.send(AppEvent::QuickBar(ev));
        },
    )
    .ok();

    let bridge_speech_err = bridge.clone();
    let bridge_speech_done = bridge.clone();
    let speech = Rc::new(Speech::new_with_callbacks(
        move |msg| {
            bridge_speech_err.send(AppEvent::SpeechError(msg));
        },
        move || {
            bridge_speech_done.send(AppEvent::SpeechFinished);
        },
    ));
    speech.set_rate(&preferences.speech_rate);

    let icon_path = app_dir.join("assets").join("translator.ico");
    let icon_opt = if icon_path.is_file() {
        Some(icon_path)
    } else {
        None
    };
    let bridge_tray = bridge.clone();
    let tray = TrayIcon::start(icon_opt, startup.enabled(), move |te| {
        bridge_tray.send(AppEvent::Tray(te));
    })
    .ok();
    if let Some(ref tray_icon) = tray {
        let bridge_tq = bridge.clone();
        tray_icon.set_quick_event_handler(move |qev| {
            bridge_tq.send(AppEvent::TrayQuick(qev));
        });
        tray_icon.set_quick_bar_checked(preferences.quick_bar_enabled);
    }

    let bridge_hk = bridge.clone();
    let (hotkeys, hotkey_startup_warning) = match HotkeyManager::start_with_spotlight(
        interaction.clone(),
        Some(interaction.spotlight_hotkey.clone()),
        move |he| {
            bridge_hk.send(AppEvent::Hotkey(he));
        },
    ) {
        Ok((mgr, report)) => (Some(mgr), report.conflict_summary()),
        Err(err) => (None, Some(format!("全局快捷键启动失败：{err}"))),
    };

    let bridge_dt = bridge.clone();
    let dt_mod = DoubleTapModifier::from_code(&preferences.double_tap_modifier);
    let double_tap = DoubleTapHook::new(dt_mod, move || {
        bridge_dt.send(AppEvent::DoubleTapTriggered);
    })
    .ok();

    let bridge_mouse = bridge.clone();
    let mouse_hook = MouseHook::start(move |me| {
        bridge_mouse.send(AppEvent::Mouse(me));
    })
    .ok();
    if let Some(ref mh) = mouse_hook {
        let bridge_sb = bridge.clone();
        let xb1 = side_button_enabled(&preferences.mouse_xbutton1_action);
        let xb2 = side_button_enabled(&preferences.mouse_xbutton2_action);
        mh.set_side_button_handler(xb1, xb2, move |btn, _x, _y| {
            bridge_sb.send(AppEvent::MouseSideButton(btn));
        });
    }

    let uia = UiaWorker::start(bridge.clone());
    let worker = TranslationWorker::start(
        Arc::clone(&engine),
        Arc::clone(&ocr_vl_engine),
        Arc::clone(&cloud_pool),
        Arc::clone(&history),
        bridge.clone(),
    );

    FG_BRIDGE.with(|c| *c.borrow_mut() = Some(bridge.clone()));
    let fg_hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            HMODULE::default(),
            Some(fg_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };

    let main_hwnd = main_win.hwnd();
    let main_source_hwnd = main_win.source_hwnd();
    let show_maximized = preferences.maximized;

    let app = Rc::new(RefCell::new(App {
        app_dir,
        bridge: bridge.clone(),
        main_win,
        popup,
        spotlight,
        snip_pins,
        quick_bar,
        webview_env_hub,
        preview_asset_resolver,
        webview2_version,
        preview_dialog,
        main_result_preview_user_override: None,
        tray,
        hotkeys,
        double_tap,
        mouse_hook,
        uia,
        worker,
        engine,
        ocr_vl_engine,
        cloud_pool,
        history,
        profiles,
        speech,
        startup,
        fg_hook,
        palette,
        preferences,
        display,
        interaction,
        glossary,
        target_code: initial_target,
        model_state: "idle".into(),
        cloud_test_seq: 0,
        cloud_models_seq: 0,
        checking_update: false,
        pending_update: None,
        next_job_id: 0,
        main_job: None,
        popup_job: None,
        spotlight_job: None,
        ocr_job: None,
        pending_rich_trigger: None,
        pending_replace: None,
        popup_is_screenshot: false,
        main_source: RichText::default(),
        main_result: RichText::default(),
        main_last_target: String::new(),
        main_segments: Vec::new(),
        main_record_id: None,
        main_favourite: false,
        main_is_polish: false,
        main_is_word_card: false,
        polish_diff_enabled: true,
        popup_segments: Vec::new(),
        popup_record_id: None,
        popup_favourite: false,
        popup_speaking: false,
        spotlight_speaking: false,
        popup_last_badge: String::new(),
        popup_word_card_stack: Vec::new(),
        last_context_sentence: None,
        latest_mouse_serial: 0,
        pending_geom: None,
        compare_review_open: false,
        exiting: false,
    }));

    app.borrow().sync_main_view();
    app.borrow().refresh_quick_bar_fullscreen();
    if let Some(warn) = hotkey_startup_warning {
        app.borrow().set_main_status(&warn, true, false);
    }
    if !background {
        app.borrow().main_win.show(show_maximized);
    }
    if updater::should_auto_check_updates(
        app.borrow().preferences.auto_check_updates,
        app.borrow().preferences.last_update_check_epoch,
        updater::now_unix_secs(),
    ) {
        unsafe {
            let _ = SetTimer(main_hwnd, TIMER_AUTO_UPDATE_CHECK, 4_000, None);
        }
    }

    // Install re-entrancy-safe drain closure (never double-borrows across modal dialogs)
    let in_dispatch = Rc::new(Cell::new(false));
    let rx_rc = Rc::new(RefCell::new(rx));
    {
        let app_d = Rc::clone(&app);
        let in_d = Rc::clone(&in_dispatch);
        let rx_d = Rc::clone(&rx_rc);
        *drain_fn.borrow_mut() = Some(Box::new(move || {
            if in_d.get() {
                return;
            }
            in_d.set(true);
            loop {
                let next = rx_d.borrow().try_recv().ok();
                let Some(ev) = next else {
                    break;
                };
                app_d.borrow_mut().handle_event(ev);
            }
            in_d.set(false);
        }));
    }

    // Zero-polling Win32 main event loop with kernel single-instance event wakeup
    let show_handle = instance.show_event_handle();
    let handles = [show_handle];
    let mut msg = MSG::default();

    'main_loop: loop {
        while unsafe { PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                break 'main_loop;
            }
            // Intercept Esc to dismiss SelectionPopup reliably even when focus is inside
            // MainWindow or child RichEditBoxes, without stealing Esc from ScreenshotOverlay
            // or modal dialogs (which run in their own root HWND / nested modal loop).
            if msg.message == WM_KEYDOWN && msg.wParam.0 == VK_ESCAPE.0 as usize {
                let overlay_on = is_overlay_active();
                if !overlay_on
                    && crate::ui::dialogs::preview::handle_escape_for_any_preview_hwnd(msg.hwnd)
                {
                    continue;
                }
                if !overlay_on
                    && app
                        .try_borrow()
                        .ok()
                        .is_some_and(|a| a.popup.handle_escape_for_hwnd(msg.hwnd))
                {
                    continue;
                }
                let root = unsafe {
                    let anc = GetAncestor(msg.hwnd, GA_ROOT);
                    if anc.0.is_null() { msg.hwnd } else { anc }
                };
                let popup_flags = app.try_borrow().ok().map(|a| {
                    (
                        a.popup.hwnd(),
                        a.popup.is_visible(),
                        a.popup.is_pinned(),
                        a.popup.is_dragging(),
                    )
                });
                if let Some((active_popup_hwnd, pop_vis, pop_pin, pop_drag)) = popup_flags {
                    if should_intercept_popup_escape(
                        root == active_popup_hwnd,
                        root == main_hwnd,
                        pop_vis,
                        pop_pin,
                        pop_drag,
                        overlay_on,
                    ) {
                        bridge.send(AppEvent::Popup(PopupAction::Close));
                        continue;
                    }
                }
            }
            // Intercept Ctrl+Enter inside source RichEdit so it translates cleanly without inserting a newline
            if msg.message == WM_KEYDOWN
                && msg.hwnd == main_source_hwnd
                && msg.wParam.0 == VK_RETURN.0 as usize
                && ((unsafe { GetKeyState(VK_CONTROL.0 as i32) } as u16) & 0x8000) != 0
            {
                bridge.send(AppEvent::Main(MainAction::Translate));
                continue;
            }
            // Intercept Ctrl+V in main translation view when clipboard holds an image (and NOT text) -> Vision-LLM / OCR
            if msg.message == WM_KEYDOWN
                && (msg.hwnd == main_source_hwnd || msg.hwnd == main_hwnd)
                && msg.wParam.0 == (b'V' as usize)
                && ((unsafe { GetKeyState(VK_CONTROL.0 as i32) } as u16) & 0x8000) != 0
                && ((unsafe { GetKeyState(VK_MENU.0 as i32) } as u16) & 0x8000) == 0
                && should_hijack_ctrl_v_as_image_ocr(
                    app.borrow().main_win.is_settings_open(),
                    clipboard_has_unicode_text(),
                )
            {
                if let Ok(Some((width, height, bgra))) = read_clipboard_image_bgra(main_hwnd) {
                    bridge.send(AppEvent::Main(MainAction::OcrClipboardImage {
                        width,
                        height,
                        bgra,
                    }));
                    continue;
                }
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Block with 0.00% CPU until either a Win32 message OR second-instance Show event arrives
        let wait = unsafe {
            MsgWaitForMultipleObjects(Some(&handles), false, u32::MAX, QS_ALLINPUT)
        };
        if wait == WAIT_OBJECT_0 {
            let max = app.borrow().preferences.maximized;
            app.borrow().main_win.show(max);
            app.borrow().refresh_quick_bar_fullscreen();
        }
    }

    // Ensure clean teardown if loop exited via external WM_QUIT
    app.borrow_mut().shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::CloudSettings;
    use std::path::Path;

    #[test]
    fn format_tray_tooltip_describes_active_cloud_or_local_engine() {
        let default_model = Path::new("model/Hy-MT2-1.8B-Q4_K_M.gguf");
        let local = ModelSettings {
            backend: "local".into(),
            model_path: None,
            cloud: CloudSettings::default(),
            prompt_template: None,
        };
        assert_eq!(
            format_tray_tooltip(&local, default_model),
            "蓝羽翻译 · 本地 GGUF (Hy-MT2-1.8B-Q4_K_M)"
        );

        let cloud = ModelSettings {
            backend: "cloud".into(),
            model_path: None,
            cloud: CloudSettings {
                base_url: "https://api.openai.com/v1".into(),
                model: "gpt-4o-mini".into(),
                ..Default::default()
            },
            prompt_template: None,
        };
        assert_eq!(
            format_tray_tooltip(&cloud, default_model),
            "蓝羽翻译 · gpt-4o-mini"
        );

        let cloud_empty = ModelSettings {
            backend: "cloud".into(),
            model_path: None,
            cloud: CloudSettings::default(),
            prompt_template: None,
        };
        assert_eq!(
            format_tray_tooltip(&cloud_empty, default_model),
            "蓝羽翻译 · 云端未配置"
        );
    }

    #[test]
    fn event_bridge_is_lock_free_atomic_hwnd() {
        let (tx, rx) = mpsc::channel::<AppEvent>();
        let bridge = EventBridge::new(tx);
        assert_eq!(bridge.hwnd.load(Ordering::Acquire), 0);
        bridge.attach_hwnd(HWND(0x1234 as _));
        assert_eq!(bridge.hwnd.load(Ordering::Acquire), 0x1234);
        // Reset back to 0 so send does not post to a fake HWND
        bridge.attach_hwnd(HWND::default());
        bridge.send(AppEvent::SpeechFinished);
        assert!(matches!(rx.try_recv(), Ok(AppEvent::SpeechFinished)));
    }

    #[test]
    fn popup_escape_interception_respects_focus_pin_drag_and_overlay() {
        // Popup focused (including child RichEdit): closes even if pinned, unless dragging/menu or overlay active
        assert!(should_intercept_popup_escape(true, false, true, false, false, false));
        assert!(should_intercept_popup_escape(true, false, true, true, false, false));
        assert!(!should_intercept_popup_escape(true, false, true, false, true, false));
        assert!(!should_intercept_popup_escape(true, false, true, false, false, true));

        // MainWindow focused (including child RichEdit): closes unpinned popup, leaves pinned popup alone
        assert!(should_intercept_popup_escape(false, true, true, false, false, false));
        assert!(!should_intercept_popup_escape(false, true, true, true, false, false));
        assert!(!should_intercept_popup_escape(false, true, false, false, false, false));
        assert!(!should_intercept_popup_escape(false, true, true, false, true, false));
        assert!(!should_intercept_popup_escape(false, true, true, false, false, true));

        // Unrelated root HWND (e.g. modal dialog): never intercepts Escape
        assert!(!should_intercept_popup_escape(false, false, true, false, false, false));
    }

    #[test]
    fn ctrl_v_image_ocr_guard_skips_when_unicode_text_or_settings_present() {
        assert!(should_hijack_ctrl_v_as_image_ocr(false, false));
        assert!(!should_hijack_ctrl_v_as_image_ocr(false, true));
        assert!(!should_hijack_ctrl_v_as_image_ocr(true, false));
        assert!(!should_hijack_ctrl_v_as_image_ocr(true, true));
    }

    #[test]
    fn uia_worker_without_thread_replies_gracefully_without_hanging() {
        let (tx, rx) = mpsc::channel::<AppEvent>();
        let bridge = EventBridge::new(tx);
        let worker = UiaWorker {
            bridge,
            slot: Arc::new((Mutex::new(None), Condvar::new())),
            latest_serial: Arc::new(Mutex::new(0)),
            handle: None,
        };
        worker.probe_hover(7, 100, 10, 20);
        match rx.recv_timeout(Duration::from_millis(200)).unwrap() {
            AppEvent::UiaHoverResult { serial, text, .. } => {
                assert_eq!(serial, 7);
                assert!(text.is_none());
            }
            _ => panic!("expected UiaHoverResult"),
        }
        worker.upgrade_rich(9, 100, 10, 20, RichText::plain("fallback"));
        match rx.recv_timeout(Duration::from_millis(200)).unwrap() {
            AppEvent::UiaRichResult { job_id, text } => {
                assert_eq!(job_id, 9);
                assert_eq!(text.text, "fallback");
            }
            _ => panic!("expected UiaRichResult"),
        }
    }

    #[test]
    fn streaming_markdown_strips_dangling_markers_even_when_has_markdown_syntax_is_false() {
        let partial_bold = RichText::plain("Hello **wor");
        assert!(!has_markdown_syntax(&partial_bold.text));
        let rendered = format_regular_markdown(&partial_bold, true, true);
        assert_eq!(rendered.text, "Hello wor");

        let partial_code = RichText::plain("Run `cargo");
        assert!(!has_markdown_syntax(&partial_code.text));
        let rendered_code = format_regular_markdown(&partial_code, true, true);
        assert_eq!(rendered_code.text, "Run cargo");

        // Disabled flag preserves raw text untouched
        let disabled = format_regular_markdown(&partial_bold, false, true);
        assert_eq!(disabled.text, "Hello **wor");
    }

    #[test]
    fn format_regular_markdown_renders_markdown_and_latex_even_when_uia_spans_attached() {
        use crate::core::rich_text::{InlineStyle, StyleSpan};

        // UIA selection capture often attaches BOLD/ITALIC spans; Markdown/LaTeX must still render
        let with_uia_md = RichText::new(
            "公式 $E = mc^2$ 与 **加粗**",
            vec![StyleSpan {
                start: 0,
                end: 6,
                styles: InlineStyle::BOLD,
            }],
        );
        let rendered = format_regular_markdown(&with_uia_md, true, false);
        assert!(rendered.text.contains("E = mc2") || rendered.text.contains("E = mc²"));
        assert!(!rendered.text.contains("**"));
        assert!(rendered.spans.iter().any(|s| s.styles.contains(InlineStyle::MATH)));

        // Non-Markdown UIA plain text still preserves its original UIA spans untouched
        let plain_uia = RichText::new(
            "Price is $50 to $80.",
            vec![StyleSpan {
                start: 0,
                end: 5,
                styles: InlineStyle::BOLD,
            }],
        );
        let preserved = format_regular_markdown(&plain_uia, true, false);
        assert_eq!(preserved, plain_uia);
    }
}
