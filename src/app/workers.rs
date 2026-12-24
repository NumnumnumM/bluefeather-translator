//! Background workers: lazy UIA selection reader, streaming translation/polish/document
//! worker, engine acquisition, and TM/cache helpers.

use crate::app::types::{AppEvent, EventBridge, JobCancel, JobOrigin};
use crate::core::backend::{
    check_cancelled, IncrementalCallbacks, TranslationEngine, TranslationError, MAX_SOURCE_CHARS,
};
use crate::core::cancel::CancelToken;
use crate::core::cloud::{is_qwen_mt_model, CloudBackend, CloudClientPool};
use crate::core::config::{validate_cloud_settings, ModelProfile, ModelSettings};
use crate::core::doc_file::{
    translate_document_file, translate_document_file_cloud, DocOutputMode,
};
use crate::core::glossary::Glossary;
use crate::core::history::{cache_key, HistoryStore, TranslationCommit};
use crate::core::languages::{
    looks_like_wrong_target_language, resolve_document_target, resolve_target,
};
use crate::core::local_engine::{LlamaCppBackend, LocalEngine, MODEL_FILE};
use crate::core::local_ocr_engine::LocalOcrEngine;
use crate::core::prompt::{
    build_polish_instruction, build_word_deep_prompt_template, compose_effective_prompt,
    compose_prompt_with_tm_hints, polish_prompt_template, PolishMode, WORD_PROMPT,
};
use crate::core::rich_text::RichText;
use crate::core::tm::{format_tm_prompt_hints, is_exact_tm_hit, split_sentences, TmMatch};
use crate::core::word_card::merge_deep_analysis;
use crate::platform::clipboard::{any_modifier_key_down, capture_foreground_selection_silent};
use crate::platform::mouse_hook::qualify_drag_ocr_rect;
use crate::platform::theme::monitor_at;
use crate::platform::uia::UiaReader;
use crate::ui::dialogs::CompareUpdate;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};

const CLOUD_WORKER_THREADS: usize = 3;

// ---------------------------------------------------------------------------
// Lazy Latest-Only UIA Background Worker
// ---------------------------------------------------------------------------

pub(super) enum UiaTask {
    Hover {
        serial: u64,
        hwnd: isize,
        x: i32,
        y: i32,
        drag_rect: Option<RECT>,
        clipboard_fallback_allowed: bool,
        drag_ocr_allowed: bool,
        target_exe: Option<String>,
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

pub(super) struct UiaWorker {
    pub(super) bridge: EventBridge,
    pub(super) slot: Arc<(Mutex<Option<UiaTask>>, Condvar)>,
    pub(super) latest_serial: Arc<(Mutex<u64>, Condvar)>,
    pub(super) handle: Option<JoinHandle<()>>,
    pub(super) spawn_attempted: bool,
}

/// Wait up to `timeout` while `latest_serial == expected`, returning `true` if the serial
/// is still unchanged after the wait or `false` immediately if interrupted by a newer serial.
fn wait_until_serial_changes_or_timeout(
    serial_state: &(Mutex<u64>, Condvar),
    expected: u64,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    let (lock, cv) = serial_state;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if *guard != expected {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let (next_guard, wait_res) = cv
            .wait_timeout(guard, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        guard = next_guard;
        if wait_res.timed_out() {
            return *guard == expected;
        }
    }
}

impl UiaWorker {
    /// Construct a lazy UIA worker without spawning an OS thread or loading
    /// `UIAutomationCore.dll` during cold `--background` startup. The worker
    /// thread and `UiaReader` COM instance are created on the first selection/UIA read.
    pub(super) fn new_lazy(bridge: EventBridge) -> Self {
        Self {
            bridge,
            slot: Arc::new((Mutex::new(None::<UiaTask>), Condvar::new())),
            latest_serial: Arc::new((Mutex::new(0u64), Condvar::new())),
            handle: None,
            spawn_attempted: false,
        }
    }

    #[cfg(test)]
    pub(super) fn is_started(&self) -> bool {
        self.handle.is_some()
    }

    fn ensure_started(&mut self) {
        if self.spawn_attempted {
            return;
        }
        self.spawn_attempted = true;
        let slot_bg = Arc::clone(&self.slot);
        let serial_bg = Arc::clone(&self.latest_serial);
        let bridge_bg = self.bridge.clone();

        self.handle = thread::Builder::new()
            .name("uia-worker".into())
            .spawn(move || {
                // Lazily initialize `UiaReader` on the first actual UIA read so
                // `UIAutomationCore.dll` and COM MTA are never loaded unless needed.
                // Keep the worker loop alive in graceful fallback mode even if init fails
                // so `upgrade_rich` and `probe_hover` always reply and never hang the UI.
                let mut uia_reader: Option<UiaReader> = None;
                let mut uia_init_attempted = false;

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
                        UiaTask::Hover {
                            serial,
                            hwnd,
                            x,
                            y,
                            drag_rect,
                            clipboard_fallback_allowed,
                            drag_ocr_allowed,
                            target_exe,
                        } => {
                            if !uia_init_attempted {
                                uia_init_attempted = true;
                                uia_reader = UiaReader::new().ok();
                            }
                            let mut found: Option<RichText> = None;
                            let mut is_password = false;
                            let mut suppress_drag_ocr = false;
                            let mut from_clipboard = false;

                            // 0ms immediate fast probe (no fixed blind sleep).
                            if *serial_bg.0.lock().unwrap_or_else(|e| e.into_inner()) != serial {
                                continue;
                            }
                            if let Some(ref reader) = uia_reader {
                                let out = reader.read_with_status_fast(
                                    hwnd,
                                    x,
                                    y,
                                    false,
                                    target_exe.as_deref(),
                                    drag_ocr_allowed,
                                );
                                found = out.text;
                                is_password = out.is_password;
                                suppress_drag_ocr |= out.suppress_drag_ocr;
                                // Only when the first probe returned empty (e.g., slow app still
                                // updating its UIA range), wait up to 20ms on an interruptible
                                // Condvar (immediately woken by any new mouse press/gesture) and retry once.
                                if found.is_none() && !is_password {
                                    if !wait_until_serial_changes_or_timeout(
                                        &serial_bg,
                                        serial,
                                        Duration::from_millis(20),
                                    ) {
                                        continue;
                                    }
                                    let out2 = reader.read_with_status_fast(
                                        hwnd,
                                        x,
                                        y,
                                        false,
                                        target_exe.as_deref(),
                                        drag_ocr_allowed,
                                    );
                                    found = out2.text;
                                    is_password = out2.is_password;
                                    suppress_drag_ocr |= out2.suppress_drag_ocr;
                                }
                            }
                            if *serial_bg.0.lock().unwrap_or_else(|e| e.into_inner()) != serial {
                                continue;
                            }

                            // Optional safe silent clipboard fallback when UIA yields nothing
                            // (strictly skips password inputs, terminals, shortcut_only, fullscreen, held modifiers).
                            if found.is_none()
                                && !is_password
                                && clipboard_fallback_allowed
                                && !any_modifier_key_down()
                            {
                                if let Some(rt) = capture_foreground_selection_silent(
                                    HWND::default(),
                                    HWND(hwnd as _),
                                ) {
                                    if !rt.text.trim().is_empty() {
                                        found = Some(rt);
                                        from_clipboard = true;
                                    }
                                }
                            }
                            if *serial_bg.0.lock().unwrap_or_else(|e| e.into_inner()) != serial {
                                continue;
                            }

                            // Drag-rect OCR fallback badge when both UIA & clipboard returned empty
                            // on a significant stationary drag area (e.g., scanned PDF / image text),
                            // while suppressing non-text UI chrome (scrollbars, sliders, tabs, etc.).
                            let ocr_rect = if found.is_none()
                                && !is_password
                                && !suppress_drag_ocr
                                && drag_ocr_allowed
                            {
                                drag_rect.and_then(|raw_rect| {
                                    let cx = (raw_rect.left + raw_rect.right) / 2;
                                    let cy = (raw_rect.top + raw_rect.bottom) / 2;
                                    let mon = monitor_at(cx, cy);
                                    qualify_drag_ocr_rect(raw_rect, mon.work, mon.dpi)
                                })
                            } else {
                                None
                            };

                            bridge_bg.send(AppEvent::UiaHoverResult {
                                serial,
                                hwnd,
                                x,
                                y,
                                text: found,
                                ocr_rect,
                                from_clipboard,
                            });
                        }
                        UiaTask::Rich {
                            job_id,
                            hwnd,
                            x,
                            y,
                            fallback,
                        } => {
                            if !uia_init_attempted {
                                uia_init_attempted = true;
                                uia_reader = UiaReader::new().ok();
                            }
                            let upgraded = match uia_reader {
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
    }

    pub(super) fn note_serial(&self, serial: u64) {
        let (lock, cv) = &*self.latest_serial;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = serial;
        cv.notify_all();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn probe_hover(
        &mut self,
        serial: u64,
        hwnd: isize,
        x: i32,
        y: i32,
        drag_rect: Option<RECT>,
        clipboard_fallback_allowed: bool,
        drag_ocr_allowed: bool,
        target_exe: Option<String>,
    ) {
        self.note_serial(serial);
        self.ensure_started();
        if self.handle.is_none() {
            self.bridge.send(AppEvent::UiaHoverResult {
                serial,
                hwnd,
                x,
                y,
                text: None,
                ocr_rect: None,
                from_clipboard: false,
            });
            return;
        }
        let (lock, cv) = &*self.slot;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(UiaTask::Hover {
            serial,
            hwnd,
            x,
            y,
            drag_rect,
            clipboard_fallback_allowed,
            drag_ocr_allowed,
            target_exe,
        });
        cv.notify_one();
    }

    pub(super) fn upgrade_rich(
        &mut self,
        job_id: u64,
        hwnd: isize,
        x: i32,
        y: i32,
        fallback: RichText,
    ) {
        self.ensure_started();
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

    pub(super) fn stop(&mut self) {
        if let Some(h) = self.handle.take() {
            // Bump serial to interrupt any in-flight 20ms Condvar retry immediately.
            {
                let (lock, cv) = &*self.latest_serial;
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                *g = g.wrapping_add(1);
                cv.notify_all();
            }
            let (lock, cv) = &*self.slot;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(UiaTask::Shutdown);
            cv.notify_one();
            let _ = h.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Active Translation Engine Acquisition (Shared by Worker & Compare Review)
// ---------------------------------------------------------------------------

pub(super) enum ActiveEngine {
    Cloud(CloudBackend),
    Local(Arc<LlamaCppBackend>),
}

impl ActiveEngine {
    pub(super) fn as_engine(&self) -> &dyn TranslationEngine {
        match self {
            Self::Cloud(cb) => cb,
            Self::Local(lb) => lb.as_ref(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn acquire_active_engine(
    model_settings: &ModelSettings,
    inference_device: &str,
    engine: &LocalEngine,
    cloud_pool: &CloudClientPool,
    bridge: Option<&EventBridge>,
    loading_msg: Option<&str>,
    waiting_ctx: Option<(u64, JobOrigin)>,
    cancel_token: Option<CancelToken>,
) -> Result<ActiveEngine, String> {
    if model_settings.backend == "cloud" {
        let validated = validate_cloud_settings(&model_settings.cloud)?;
        let mut backend = cloud_pool
            .backend_with_settings(&validated, 120)
            .map_err(|e| e.message().to_string())?;
        if let Some(tok) = cancel_token {
            backend = backend.with_cancel_token(tok);
        }
        if let (Some(b), Some((id, origin))) = (bridge, waiting_ctx) {
            let b_think = b.clone();
            backend = backend.with_thinking_callback(Arc::new(move || {
                b_think.send(AppEvent::TranslateWaiting {
                    id,
                    origin,
                    status: "模型正在思考…".into(),
                });
            }));
        }
        Ok(ActiveEngine::Cloud(backend))
    } else {
        engine.set_model(model_settings.model_path.clone());
        engine.set_preference(inference_device);
        if let Some(b) = bridge {
            if engine.needs_load() {
                if let Some(msg) = loading_msg {
                    b.send(AppEvent::ModelStatus {
                        state: "loading".into(),
                        message: Some(msg.into()),
                        is_error: false,
                    });
                }
                if let Some((id, origin)) = waiting_ctx {
                    b.send(AppEvent::TranslateWaiting {
                        id,
                        origin,
                        status: "正在加载本地模型，请稍候…".into(),
                    });
                }
            }
        }
        match engine.warm_up(false) {
            Ok(lb) => {
                if let Some(b) = bridge {
                    b.send(AppEvent::ModelStatus {
                        state: "ready".into(),
                        message: None,
                        is_error: false,
                    });
                }
                Ok(ActiveEngine::Local(lb))
            }
            Err(e) => {
                let msg = e.message().to_string();
                if let Some(b) = bridge {
                    b.send(AppEvent::ModelStatus {
                        state: "failed".into(),
                        message: Some(msg.clone()),
                        is_error: true,
                    });
                }
                Err(msg)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Interactive Priority Gate (Yields Local Document Batches to Interactive UI)
// ---------------------------------------------------------------------------

/// Lightweight counter + condition variable allowing a background [`DocTranslationWorker`]
/// sharing the same local `LocalEngine` to yield cleanly between document segments/batches
/// whenever an interactive translation (Main / Popup / Spotlight) is queued or running.
///
/// Cloud document jobs bypass this gate completely and run 100% concurrently.
#[derive(Clone, Default)]
pub(super) struct InteractivePriorityGate {
    state: Arc<(Mutex<usize>, Condvar)>,
}

impl InteractivePriorityGate {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn enter_interactive(&self) -> InteractivePriorityGuard {
        let (lock, _) = &*self.state;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
        InteractivePriorityGuard {
            state: Arc::clone(&self.state),
        }
    }

    /// Block the calling background document thread while at least one interactive translation
    /// is pending/active, waking immediately via `Condvar` when interactive jobs finish or
    /// `token` is cancelled (zero polling sleep!).
    pub(super) fn wait_while_interactive_pending_token(&self, token: Option<&CancelToken>) {
        if token.is_some_and(CancelToken::is_cancelled) {
            return;
        }
        let state_cb = Arc::clone(&self.state);
        let _hook = token.map(|t| {
            t.register_abort_hook(Arc::new(move || {
                let (lock, cv) = &*state_cb;
                let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                cv.notify_all();
            }))
        });
        let (lock, cv) = &*self.state;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            if token.is_some_and(CancelToken::is_cancelled) {
                return;
            }
            count = cv.wait(count).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Block the calling background document thread while at least one interactive translation
    /// is pending/active, honoring an optional legacy `AtomicBool` cancel flag.
    #[cfg(test)]
    pub(super) fn wait_while_interactive_pending(&self, cancel: Option<&AtomicBool>) {
        let (lock, cv) = &*self.state;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return;
            }
            let (guard, _) = cv
                .wait_timeout(count, Duration::from_millis(40))
                .unwrap_or_else(|e| e.into_inner());
            count = guard;
        }
    }

    #[cfg(test)]
    pub(super) fn pending_count(&self) -> usize {
        *self.state.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(super) struct InteractivePriorityGuard {
    state: Arc<(Mutex<usize>, Condvar)>,
}

impl Drop for InteractivePriorityGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.state;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            cv.notify_all();
        }
    }
}

/// Wrapper around a local `TranslationEngine` used by [`DocTranslationWorker`] so every
/// document chunk or subtitle batch politely yields to pending interactive translations first.
struct PriorityYieldingEngine<'a> {
    inner: &'a dyn TranslationEngine,
    gate: &'a InteractivePriorityGate,
    cancel_token: Option<&'a CancelToken>,
}

impl TranslationEngine for PriorityYieldingEngine<'_> {
    fn complete_instruction(
        &self,
        instruction: &str,
        temperature: f32,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        self.gate
            .wait_while_interactive_pending_token(self.cancel_token);
        check_cancelled(cancel)?;
        if self.cancel_token.is_some_and(CancelToken::is_cancelled) {
            return Err(TranslationError::Cancelled);
        }
        self.inner
            .complete_instruction(instruction, temperature, cancel, on_partial)
    }

    fn translate_plain(
        &self,
        text: &str,
        target: &str,
        template: Option<&str>,
        hints: &str,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        self.gate
            .wait_while_interactive_pending_token(self.cancel_token);
        check_cancelled(cancel)?;
        if self.cancel_token.is_some_and(CancelToken::is_cancelled) {
            return Err(TranslationError::Cancelled);
        }
        self.inner
            .translate_plain(text, target, template, hints, cancel, on_partial)
    }
}

// ---------------------------------------------------------------------------
// Translation & Local Engine Background Worker
// ---------------------------------------------------------------------------

pub(super) struct TranslateJob {
    pub(super) id: u64,
    pub(super) origin: JobOrigin,
    pub(super) source: RichText,
    pub(super) target_code: String,
    pub(super) glossary: Arc<Glossary>,
    pub(super) prompt_template: Option<String>,
    pub(super) deep_base: Option<(String, Option<i64>)>,
    pub(super) model_settings: ModelSettings,
    pub(super) inference_device: String,
    pub(super) use_cache: bool,
    pub(super) save_history: bool,
    pub(super) tm_enabled: bool,
    pub(super) tone: String,
    pub(super) cancel: JobCancel,
}

pub(super) struct DocJob {
    pub(super) id: u64,
    pub(super) input_path: PathBuf,
    pub(super) output_path: PathBuf,
    pub(super) mode: DocOutputMode,
    pub(super) target_code: String,
    pub(super) glossary: Arc<Glossary>,
    pub(super) prompt_template: Option<String>,
    pub(super) model_settings: ModelSettings,
    pub(super) inference_device: String,
    pub(super) cancel: JobCancel,
}

#[allow(clippy::large_enum_variant)]
pub(super) enum WorkerCmd {
    LoadLocal {
        model_path: Option<PathBuf>,
        inference_device: String,
        force_reload: bool,
    },
    UnloadLocal,
    IdleUnload,
    Translate(TranslateJob),
    Shutdown,
}

enum LocalWorkerCmd {
    Cmd(Box<WorkerCmd>),
    RunPrepared(Box<PreparedTranslationJob>, InteractivePriorityGuard),
}

struct CloudQueueState {
    queue: VecDeque<TranslateJob>,
    shutdown: bool,
}

/// Hybrid translation dispatcher:
/// - 0ms exact cache / cached word card / exact TM fast-path executes immediately on a
///   bounded 3-thread pool (never blocked behind slow local GGUF or slow Main cloud jobs).
/// - Cloud interactive jobs (`backend == "cloud"`) execute concurrently across the bounded
///   3-thread pool (eliminating single-thread head-of-line blocking between Main/Popup/Spotlight).
/// - Local GGUF inference & lifecycle commands (`LoadLocal`/`UnloadLocal`/`IdleUnload`) remain
///   strictly serialized on a dedicated single OS thread (`translation-local-worker`).
pub(super) struct TranslationWorker {
    local_tx: mpsc::Sender<LocalWorkerCmd>,
    cloud_queue: Arc<(Mutex<CloudQueueState>, Condvar)>,
    cloud_handles: Vec<JoinHandle<()>>,
    local_handle: Option<JoinHandle<()>>,
}

impl TranslationWorker {
    pub(super) fn start(
        engine: Arc<LocalEngine>,
        ocr_vl_engine: Arc<LocalOcrEngine>,
        cloud_pool: Arc<CloudClientPool>,
        history: Arc<HistoryStore>,
        bridge: EventBridge,
        priority_gate: InteractivePriorityGate,
    ) -> Self {
        let (local_tx, local_rx) = mpsc::channel::<LocalWorkerCmd>();
        let local_engine = Arc::clone(&engine);
        let local_cloud_pool = Arc::clone(&cloud_pool);
        let local_history = Arc::clone(&history);
        let local_bridge = bridge.clone();
        let local_handle = thread::Builder::new()
            .name("translation-local-worker".into())
            .spawn(move || {
                while let Ok(item) = local_rx.recv() {
                    match item {
                        LocalWorkerCmd::RunPrepared(prepared, _priority_guard) => {
                            execute_prepared_translation_job(
                                &local_engine,
                                &local_cloud_pool,
                                &local_history,
                                &local_bridge,
                                *prepared,
                            );
                        }
                        LocalWorkerCmd::Cmd(cmd) => match *cmd {
                            WorkerCmd::Shutdown => {
                                local_engine.close();
                                ocr_vl_engine.close();
                                break;
                            }
                            WorkerCmd::UnloadLocal => {
                                local_engine.unload();
                                ocr_vl_engine.unload();
                                local_bridge.send(AppEvent::ModelStatus {
                                    state: "idle".into(),
                                    message: Some("已卸载本地模型并释放内存。".into()),
                                    is_error: false,
                                });
                            }
                            WorkerCmd::IdleUnload => {
                                ocr_vl_engine.unload();
                                if local_engine.is_ready() {
                                    local_engine.unload();
                                    local_bridge.send(AppEvent::ModelStatus {
                                        state: "idle".into(),
                                        message: Some(
                                            "本地模型空闲已自动释放，下次翻译按需重新加载。".into(),
                                        ),
                                        is_error: false,
                                    });
                                }
                            }
                            WorkerCmd::LoadLocal {
                                model_path,
                                inference_device,
                                force_reload,
                            } => {
                                local_engine.set_model(model_path);
                                local_engine.set_preference(&inference_device);
                                local_bridge.send(AppEvent::ModelStatus {
                                    state: "loading".into(),
                                    message: Some("正在加载本地模型…".into()),
                                    is_error: false,
                                });
                                match local_engine.warm_up(force_reload) {
                                    Ok(_) => {
                                        let (_, backend, fallback) = local_engine.active_info();
                                        let msg = match (backend.as_deref(), fallback) {
                                            (Some("vulkan"), _) => {
                                                "本地模型已就绪（Vulkan GPU 加速）。".into()
                                            }
                                            (_, Some(reason)) => {
                                                format!("本地模型已就绪（CPU 回退：{reason}）。")
                                            }
                                            _ => "本地模型已就绪（CPU 推理）。".into(),
                                        };
                                        local_bridge.send(AppEvent::ModelStatus {
                                            state: "ready".into(),
                                            message: Some(msg),
                                            is_error: false,
                                        });
                                    }
                                    Err(e) => {
                                        local_bridge.send(AppEvent::ModelStatus {
                                            state: "failed".into(),
                                            message: Some(e.message().to_string()),
                                            is_error: true,
                                        });
                                    }
                                }
                            }
                            WorkerCmd::Translate(job) => {
                                if let Some(prepared) = prepare_and_try_fast_path(
                                    &local_engine,
                                    &local_history,
                                    &local_bridge,
                                    job,
                                ) {
                                    execute_prepared_translation_job(
                                        &local_engine,
                                        &local_cloud_pool,
                                        &local_history,
                                        &local_bridge,
                                        prepared,
                                    );
                                }
                            }
                        },
                    }
                }
            })
            .ok();

        let cloud_queue = Arc::new((
            Mutex::new(CloudQueueState {
                queue: VecDeque::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let mut cloud_handles = Vec::with_capacity(CLOUD_WORKER_THREADS);
        for idx in 0..CLOUD_WORKER_THREADS {
            let q = Arc::clone(&cloud_queue);
            let eng = Arc::clone(&engine);
            let cp = Arc::clone(&cloud_pool);
            let hist = Arc::clone(&history);
            let br = bridge.clone();
            let ltx = local_tx.clone();
            let gate = priority_gate.clone();
            if let Ok(h) = thread::Builder::new()
                .name(format!("translation-cloud-{idx}"))
                .spawn(move || loop {
                    let job = {
                        let (lock, cv) = &*q;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.queue.is_empty() && !guard.shutdown {
                            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        match guard.queue.pop_front() {
                            Some(j) => j,
                            None if guard.shutdown => break,
                            None => continue,
                        }
                    };
                    // 0ms fast path (exact cache / cached word card / exact TM hit) runs
                    // BEFORE engine acquisition or local-thread queuing!
                    let Some(prepared) = prepare_and_try_fast_path(&eng, &hist, &br, job) else {
                        continue;
                    };
                    if prepared.job.model_settings.backend == "cloud" {
                        execute_prepared_translation_job(&eng, &cp, &hist, &br, prepared);
                    } else {
                        // Local GGUF remains strictly single-threaded serialized; acquire
                        // interactive priority guard so any background local doc yields first.
                        let guard = gate.enter_interactive();
                        let _ = ltx.send(LocalWorkerCmd::RunPrepared(Box::new(prepared), guard));
                    }
                })
            {
                cloud_handles.push(h);
            }
        }

        Self {
            local_tx,
            cloud_queue,
            cloud_handles,
            local_handle,
        }
    }

    pub(super) fn send(&self, cmd: WorkerCmd) {
        match cmd {
            WorkerCmd::Translate(job) => {
                let (lock, cv) = &*self.cloud_queue;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if !guard.shutdown {
                    guard.queue.push_back(job);
                    cv.notify_one();
                }
            }
            other => {
                let _ = self.local_tx.send(LocalWorkerCmd::Cmd(Box::new(other)));
            }
        }
    }

    pub(super) fn stop(&mut self) {
        // Stop and join fast-path/cloud pool first so no new LocalWorkerCmd can be enqueued.
        {
            let (lock, cv) = &*self.cloud_queue;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            cv.notify_all();
        }
        for h in self.cloud_handles.drain(..) {
            let _ = h.join();
        }
        let _ = self
            .local_tx
            .send(LocalWorkerCmd::Cmd(Box::new(WorkerCmd::Shutdown)));
        if let Some(h) = self.local_handle.take() {
            let _ = h.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Dedicated Background Document Translation Worker
// ---------------------------------------------------------------------------

enum DocWorkerCmd {
    TranslateDoc(Box<DocJob>),
    Shutdown,
}

/// Independent background OS thread for file/subtitle translation so MainWindow,
/// SelectionPopup, and Spotlight translations never block behind long document jobs.
pub(super) struct DocTranslationWorker {
    tx: mpsc::Sender<DocWorkerCmd>,
    handle: Option<JoinHandle<()>>,
}

impl DocTranslationWorker {
    pub(super) fn start(
        engine: Arc<LocalEngine>,
        cloud_pool: Arc<CloudClientPool>,
        bridge: EventBridge,
        priority_gate: InteractivePriorityGate,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<DocWorkerCmd>();
        let handle = thread::Builder::new()
            .name("doc-translation-worker".into())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        DocWorkerCmd::Shutdown => break,
                        DocWorkerCmd::TranslateDoc(job) => {
                            run_doc_job(&engine, &cloud_pool, &bridge, &priority_gate, *job);
                        }
                    }
                }
            })
            .ok();
        Self { tx, handle }
    }

    pub(super) fn send(&self, job: DocJob) {
        let _ = self.tx.send(DocWorkerCmd::TranslateDoc(Box::new(job)));
    }

    pub(super) fn stop(&mut self) {
        let _ = self.tx.send(DocWorkerCmd::Shutdown);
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

struct PreparedTranslationJob {
    job: TranslateJob,
    started: Instant,
    source: RichText,
    effective_target: String,
    model_label: String,
    ckey: String,
    is_wc: bool,
    is_wc_deep: bool,
    is_regular: bool,
    polish_mode: Option<PolishMode>,
    effective_prompt_for_regular: Option<String>,
}

/// Execute the 0ms exact cache, cached word card, and exact TM fast path before acquiring
/// any engine or queueing behind a serialized local GGUF inference thread.
///
/// Returns `None` when the job was resolved (hit, error, or cancelled), or `Some(prepared)`
/// when engine inference is required.
fn prepare_and_try_fast_path(
    engine: &LocalEngine,
    history: &HistoryStore,
    bridge: &EventBridge,
    job: TranslateJob,
) -> Option<PreparedTranslationJob> {
    let started = Instant::now();
    if job.cancel.is_cancelled() {
        bridge.send(AppEvent::TranslateCancelled {
            id: job.id,
            origin: job.origin,
        });
        return None;
    }

    let source = job.source.strip();
    if source.text.trim().is_empty() {
        bridge.send(AppEvent::TranslateError {
            id: job.id,
            origin: job.origin,
            message: "请先输入或选中要翻译的文字。".into(),
        });
        return None;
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
                return None;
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
                return None;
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
        Some(job.glossary.as_ref())
    };
    let prompt_for_cache = if is_wc {
        Some(WORD_PROMPT)
    } else if let Some(pm) = polish_mode {
        Some(polish_prompt_template(pm))
    } else {
        job.prompt_template.as_deref()
    };

    let record_history = |result_rt: &RichText, segs: &[(RichText, RichText)]| -> Option<i64> {
        if job.save_history {
            history
                .record(
                    &source,
                    result_rt,
                    &effective_target,
                    &model_label,
                    job.origin.history_kind(),
                    segs,
                )
                .ok()
                .flatten()
        } else {
            None
        }
    };

    // 1. Check SQLite persistent cache (including 0ms cached Word Cards unless force-refreshed)
    if job.use_cache && is_wc {
        if let Ok(Some((rec_id, cached_raw, fav))) =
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
                favourite: fav,
                elapsed_ms: started.elapsed().as_millis() as u64,
                cached: true,
                tm_hit: false,
                vision_used: false,
            });
            return None;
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
                let record_id = record_history(&cached_rt, &cached_segs);
                bridge.send(AppEvent::TranslateDone {
                    id: job.id,
                    origin: job.origin,
                    source,
                    result: cached_rt,
                    segments: cached_segs,
                    target_code: effective_target,
                    record_id,
                    favourite: false,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    cached: true,
                    tm_hit: false,
                    vision_used: false,
                });
                return None;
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
            let record_id = record_history(&tm_rt, &[]);
            bridge.send(AppEvent::TranslateDone {
                id: job.id,
                origin: job.origin,
                source,
                result: tm_rt,
                segments: Vec::new(),
                target_code: effective_target,
                record_id,
                favourite: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                cached: false,
                tm_hit: true,
                vision_used: false,
            });
            return None;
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

    Some(PreparedTranslationJob {
        job,
        started,
        source,
        effective_target,
        model_label,
        ckey,
        is_wc,
        is_wc_deep,
        is_regular,
        polish_mode,
        effective_prompt_for_regular,
    })
}

fn execute_prepared_translation_job(
    engine: &LocalEngine,
    cloud_pool: &CloudClientPool,
    history: &HistoryStore,
    bridge: &EventBridge,
    prepared: PreparedTranslationJob,
) {
    let PreparedTranslationJob {
        job,
        started,
        source,
        effective_target,
        model_label,
        ckey,
        is_wc,
        is_wc_deep,
        is_regular,
        polish_mode,
        effective_prompt_for_regular,
    } = prepared;

    if job.cancel.is_cancelled() {
        bridge.send(AppEvent::TranslateCancelled {
            id: job.id,
            origin: job.origin,
        });
        return;
    }

    let record_history = |result_rt: &RichText, segs: &[(RichText, RichText)]| -> Option<i64> {
        if job.save_history {
            history
                .record(
                    &source,
                    result_rt,
                    &effective_target,
                    &model_label,
                    job.origin.history_kind(),
                    segs,
                )
                .ok()
                .flatten()
        } else {
            None
        }
    };

    // 2. Acquire active engine (cloud via persistent WinHTTP pool with per-job CancelToken, or local)
    let active_engine = match acquire_active_engine(
        &job.model_settings,
        &job.inference_device,
        engine,
        cloud_pool,
        Some(bridge),
        Some("正在加载本地模型…"),
        Some((job.id, job.origin)),
        Some(job.cancel.token.clone()),
    ) {
        Ok(eng) => eng,
        Err(msg) => {
            bridge.send(AppEvent::TranslateError {
                id: job.id,
                origin: job.origin,
                message: msg,
            });
            return;
        }
    };

    if job.cancel.is_cancelled() {
        bridge.send(AppEvent::TranslateCancelled {
            id: job.id,
            origin: job.origin,
        });
        return;
    }

    // 3. Execute streaming translation / polish / word card
    let engine_ref = active_engine.as_engine();
    let mut segments: Vec<(RichText, RichText)> = Vec::new();
    let res: Result<RichText, TranslationError> = if let Some(pm) = polish_mode {
        run_polish_streaming(
            engine_ref,
            &source.text,
            pm,
            &job.cancel.flag,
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
                Some(&job.cancel.flag),
                Some(&mut on_part),
            )
            .map(|deep| RichText::plain(merge_deep_analysis(&base_raw, &deep)))
    } else if is_wc {
        let prompt_tpl = job.prompt_template.as_deref().unwrap_or(WORD_PROMPT);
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
                Some(&job.cancel.flag),
                Some(&mut on_part),
            )
            .map(RichText::plain)
    } else {
        let glossary_opt = if job.glossary.entries.is_empty() {
            None
        } else {
            Some(job.glossary.as_ref())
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
            Some(&job.cancel.flag),
            IncrementalCallbacks {
                on_partial: Some(&mut on_partial),
                on_progress: Some(&mut on_progress),
                on_segment: Some(&mut on_segment),
            },
        )
    };

    match res {
        Ok(translated) => {
            if job.cancel.is_cancelled() {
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
            let (record_id, favourite) = if is_wc_deep {
                if let Some((_, Some(existing_id))) = job.deep_base {
                    let _ = history.update_record_result(existing_id, &translated);
                    let fav = history.is_favourite(existing_id).unwrap_or(false);
                    (Some(existing_id), fav)
                } else {
                    (record_history(&translated, &segments), false)
                }
            } else {
                let commit_cache_key = if job.use_cache && !is_wc && !wrong_lang {
                    Some(ckey.as_str())
                } else {
                    None
                };
                let outcome = history
                    .commit_translation_result(&TranslationCommit {
                        cache_key: commit_cache_key,
                        record_tm: job.tm_enabled && is_regular && !wrong_lang,
                        save_history: job.save_history,
                        source: &source,
                        result: &translated,
                        segments: &segments,
                        target: &effective_target,
                        tone: &job.tone,
                        model_label: &model_label,
                        kind: job.origin.history_kind(),
                    })
                    .unwrap_or_default();
                (outcome.record_id, false)
            };
            bridge.send(AppEvent::TranslateDone {
                id: job.id,
                origin: job.origin,
                source,
                result: translated,
                segments,
                target_code: effective_target,
                record_id,
                favourite,
                elapsed_ms: started.elapsed().as_millis() as u64,
                cached: false,
                tm_hit: false,
                vision_used: false,
            });
        }
        Err(e) => {
            if e.is_cancelled() || job.cancel.is_cancelled() {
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
    priority_gate: &InteractivePriorityGate,
    job: DocJob,
) {
    if job.cancel.is_cancelled() {
        bridge.send(AppEvent::DocFinished {
            id: job.id,
            output_path: job.output_path,
            result: Ok(0),
            cancelled: true,
        });
        return;
    }

    if job.model_settings.backend != "cloud" {
        priority_gate.wait_while_interactive_pending_token(Some(&job.cancel.token));
        if job.cancel.is_cancelled() {
            bridge.send(AppEvent::DocFinished {
                id: job.id,
                output_path: job.output_path,
                result: Ok(0),
                cancelled: true,
            });
            return;
        }
    }

    let active_engine = match acquire_active_engine(
        &job.model_settings,
        &job.inference_device,
        engine,
        cloud_pool,
        Some(bridge),
        Some("正在加载本地模型以翻译文档…"),
        None,
        Some(job.cancel.token.clone()),
    ) {
        Ok(eng) => eng,
        Err(msg) => {
            bridge.send(AppEvent::DocFinished {
                id: job.id,
                output_path: job.output_path,
                result: Err(msg),
                cancelled: false,
            });
            return;
        }
    };

    let glossary_opt = if job.glossary.entries.is_empty() && !job.glossary.protect_literals {
        None
    } else {
        Some(job.glossary.as_ref())
    };
    let mut on_progress = |done: usize, total: usize| {
        bridge.send(AppEvent::DocProgress {
            id: job.id,
            done,
            total,
        });
    };

    let result = match active_engine {
        ActiveEngine::Cloud(ref cb) => translate_document_file_cloud(
            &job.input_path,
            &job.output_path,
            job.mode,
            cb,
            &job.target_code,
            glossary_opt,
            job.prompt_template.as_deref(),
            Some(&job.cancel.flag),
            &mut on_progress,
        ),
        ActiveEngine::Local(ref lb) => {
            let yielding = PriorityYieldingEngine {
                inner: lb.as_ref(),
                gate: priority_gate,
                cancel_token: Some(&job.cancel.token),
            };
            translate_document_file(
                &job.input_path,
                &job.output_path,
                job.mode,
                &yielding,
                &job.target_code,
                glossary_opt,
                job.prompt_template.as_deref(),
                Some(&job.cancel.flag),
                &mut on_progress,
            )
        }
    };

    match result {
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
            cancelled: e.is_cancelled() || job.cancel.is_cancelled(),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_compare_worker(
    profile: ModelProfile,
    pool: Arc<CloudClientPool>,
    eng: Arc<LocalEngine>,
    glos: Arc<Glossary>,
    tone: String,
    src: RichText,
    target_code: String,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<CompareUpdate>,
) {
    let _ = thread::Builder::new().name("compare-review".into()).spawn(move || {
        let started = Instant::now();
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let effective_target = match resolve_document_target(&src.text, &target_code) {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(CompareUpdate::Error(e));
                return;
            }
        };
        let effective_tpl =
            compose_effective_prompt(profile.settings.prompt_template.as_deref(), &tone);
        let active_engine = match acquire_active_engine(
            &profile.settings,
            &profile.inference_device,
            &eng,
            &pool,
            None,
            None,
            None,
            None,
        ) {
            Ok(a) => a,
            Err(e) => {
                let _ = tx.send(CompareUpdate::Error(e));
                return;
            }
        };
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let glos_opt = if glos.entries.is_empty() && !glos.protect_literals {
            None
        } else {
            Some(glos.as_ref())
        };
        let tx_part = tx.clone();
        let tx_prog = tx.clone();
        let mut on_partial = |p: RichText| {
            let _ = tx_part.send(CompareUpdate::Partial(p.text));
        };
        let mut on_progress = |p: RichText, _done: usize, _total: usize| {
            let _ = tx_prog.send(CompareUpdate::Partial(p.text));
        };
        let res = active_engine.as_engine().translate_incrementally(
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
}
