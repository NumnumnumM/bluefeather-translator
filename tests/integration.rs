//! Unified integration test binary entry point (`tests/integration.rs`).
//!
//! Consolidates the 23 functional integration test suites into a single linked test binary
//! (while keeping `tests/invariants.rs` standalone) to eliminate ~2.5 GiB of duplicate DWARF/PE
//! linking and Windows process-creation overhead, and provides a serialized persistent STA
//! runner for live WebView2 integration tests.

use std::sync::{Mutex, MutexGuard};

static WIN32_FOREGROUND_UI_LOCK: Mutex<()> = Mutex::new(());

/// Serialize live Win32 window tests that create/mutate shared RichEdit (`MSFTEDIT`),
/// `SelectionPopup`, `BluefeatherScreenOverlay`, `SpotlightBar`, `QuickBar`, `SnipPinManager`,
/// or desktop foreground/DPI state.
pub(crate) fn lock_win32_ui() -> MutexGuard<'static, ()> {
    WIN32_FOREGROUND_UI_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub(crate) mod webview_sta {
    use bluefeather_translator::ui::webview_preview::WebViewEnvHub;
    use std::any::Any;
    use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
    use std::sync::mpsc::{self, SyncSender};
    use std::sync::{Mutex, OnceLock};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    type StaTask = Box<dyn FnOnce(&WebViewEnvHub) + Send + 'static>;
    type PanicPayload = Box<dyn Any + Send + 'static>;
    type TaskPacket = (StaTask, SyncSender<Result<(), PanicPayload>>);

    static LIVE_WEBVIEW_SERIAL_LOCK: Mutex<()> = Mutex::new(());
    static STA_WORKER_TX: OnceLock<Mutex<mpsc::Sender<TaskPacket>>> = OnceLock::new();

    fn pump_pending_messages() {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn worker_sender() -> &'static Mutex<mpsc::Sender<TaskPacket>> {
        STA_WORKER_TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<TaskPacket>();
            std::thread::Builder::new()
                .name("bf-test-webview-sta".into())
                .spawn(move || {
                    let shared_dir = std::env::temp_dir().join(format!(
                        "bluefeather-wv2-shared-katex-{}",
                        std::process::id()
                    ));
                    let _ = std::fs::remove_dir_all(&shared_dir);
                    let shared_hub = WebViewEnvHub::new(shared_dir);
                    while let Ok((task, done_tx)) = rx.recv() {
                        let outcome = catch_unwind(AssertUnwindSafe(|| {
                            task(&shared_hub);
                        }));
                        pump_pending_messages();
                        let _ = done_tx.send(outcome);
                    }
                })
                .expect("spawn WebView2 STA test worker");
            Mutex::new(tx)
        })
    }

    /// Execute a live WebView2 test serialized on a persistent STA thread, sharing a single
    /// warm `WebViewEnvHub` configured for the embedded KaTeX assets.
    pub(crate) fn run_with_shared_katex_hub<F>(f: F)
    where
        F: FnOnce(&WebViewEnvHub) + Send + 'static,
    {
        let _ui_guard = super::lock_win32_ui();
        let _serial = LIVE_WEBVIEW_SERIAL_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        worker_sender()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send((Box::new(f), done_tx))
            .expect("send task to WebView2 STA worker");
        if let Err(payload) = done_rx.recv().expect("receive WebView2 STA worker outcome") {
            resume_unwind(payload);
        }
    }

    /// Execute an isolated-hub live WebView2 test serialized on the persistent STA thread.
    pub(crate) fn run_serialized_on_sta<F>(f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        run_with_shared_katex_hub(move |_shared_hub| f());
    }
}

#[path = "integration/markdown_diff.rs"]
mod markdown_diff;
#[path = "integration/markdown_preview_native.rs"]
mod markdown_preview_native;
#[path = "integration/milestone6_dict_and_formats.rs"]
mod milestone6_dict_and_formats;
#[path = "integration/overlay_formula_and_hotkeys.rs"]
mod overlay_formula_and_hotkeys;
#[path = "integration/paddle_ocr_vl.rs"]
mod paddle_ocr_vl;
#[path = "integration/pin_snipaste.rs"]
mod pin_snipaste;
#[path = "integration/preview_html.rs"]
mod preview_html;
#[path = "integration/quick_bar.rs"]
mod quick_bar;
#[path = "integration/quick_triggers.rs"]
mod quick_triggers;
#[path = "integration/regression.rs"]
mod regression;
#[path = "integration/speech_tts.rs"]
mod speech_tts;
#[path = "integration/spotlight.rs"]
mod spotlight;
#[path = "integration/srs_tm.rs"]
mod srs_tm;
#[path = "integration/updater_flow.rs"]
mod updater_flow;
#[path = "integration/v24_integration.rs"]
mod v24_integration;
#[path = "integration/v25_preview_integration.rs"]
mod v25_preview_integration;
#[path = "integration/v25_quick_access.rs"]
mod v25_quick_access;
#[path = "integration/vision_llm.rs"]
mod vision_llm;
#[path = "integration/wave1_cloud.rs"]
mod wave1_cloud;
#[path = "integration/wave1_media.rs"]
mod wave1_media;
#[path = "integration/wave1_vocab.rs"]
mod wave1_vocab;
#[path = "integration/webview_preview.rs"]
mod webview_preview;
#[path = "integration/word_card.rs"]
mod word_card;
