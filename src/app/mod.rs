//! Zero-polling event-driven application controller wiring Direct2D UI,
//! local/cloud streaming translation engines, SQLite history/cache,
//! native Win32 hooks (hotkeys, WH_MOUSE_LL, UIA, SetWinEventHook),
//! SAPI5 speech, Tesseract/WinRT/PaddleOCR-VL OCR, and system tray.

mod actions_main;
mod actions_popup;
mod events;
mod image_jobs;
mod runtime;
mod types;
mod workers;

pub use runtime::run;
pub use types::{
    apply_quick_bar_placement_to_preferences, build_speech_config, format_formula_preview_markdown,
    format_tray_tooltip_with_clicks, parse_quick_action, quick_bar_placement_from_preferences,
    side_button_enabled, QuickAction,
};

#[cfg(test)]
mod tests {
    use super::runtime::{should_hijack_ctrl_v_as_image_ocr, should_intercept_popup_escape};
    use super::types::{format_regular_markdown, format_tray_tooltip, AppEvent, EventBridge};
    use super::workers::UiaWorker;
    use crate::core::config::{CloudSettings, ModelSettings};
    use crate::core::markdown::has_markdown_syntax;
    use crate::core::rich_text::RichText;
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::time::Duration;
    use windows::Win32::Foundation::HWND;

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
        assert!(should_intercept_popup_escape(
            true, false, true, false, false, false
        ));
        assert!(should_intercept_popup_escape(
            true, false, true, true, false, false
        ));
        assert!(!should_intercept_popup_escape(
            true, false, true, false, true, false
        ));
        assert!(!should_intercept_popup_escape(
            true, false, true, false, false, true
        ));

        // MainWindow focused (including child RichEdit): closes unpinned popup, leaves pinned popup alone
        assert!(should_intercept_popup_escape(
            false, true, true, false, false, false
        ));
        assert!(!should_intercept_popup_escape(
            false, true, true, true, false, false
        ));
        assert!(!should_intercept_popup_escape(
            false, true, false, false, false, false
        ));
        assert!(!should_intercept_popup_escape(
            false, true, true, false, true, false
        ));
        assert!(!should_intercept_popup_escape(
            false, true, true, false, false, true
        ));

        // Unrelated root HWND (e.g. modal dialog): never intercepts Escape
        assert!(!should_intercept_popup_escape(
            false, false, true, false, false, false
        ));
    }

    #[test]
    fn ctrl_v_image_ocr_guard_skips_when_unicode_text_or_settings_present() {
        assert!(should_hijack_ctrl_v_as_image_ocr(false, false));
        assert!(!should_hijack_ctrl_v_as_image_ocr(false, true));
        assert!(!should_hijack_ctrl_v_as_image_ocr(true, false));
        assert!(!should_hijack_ctrl_v_as_image_ocr(true, true));
    }

    #[test]
    fn uia_worker_is_lazy_until_first_uia_read() {
        let (tx, _rx) = mpsc::channel::<AppEvent>();
        let bridge = EventBridge::new(tx);
        let mut worker = UiaWorker::new_lazy(bridge);
        assert!(
            !worker.is_started(),
            "UiaWorker::new_lazy must not spawn an OS thread at startup"
        );
        worker.note_serial(42);
        assert!(
            !worker.is_started(),
            "note_serial on mouse press must not eagerly spawn the UIA thread"
        );
        worker.stop();
        assert!(!worker.is_started());
    }

    #[test]
    fn uia_worker_without_thread_replies_gracefully_without_hanging() {
        let (tx, rx) = mpsc::channel::<AppEvent>();
        let bridge = EventBridge::new(tx);
        let mut worker = UiaWorker {
            bridge,
            slot: Arc::new((Mutex::new(None), Condvar::new())),
            latest_serial: Arc::new(Mutex::new(0)),
            handle: None,
            spawn_attempted: true,
        };
        worker.probe_hover(7, 100, 10, 20, None, false, false);
        match rx.recv_timeout(Duration::from_millis(200)).unwrap() {
            AppEvent::UiaHoverResult {
                serial,
                text,
                ocr_rect,
                ..
            } => {
                assert_eq!(serial, 7);
                assert!(text.is_none());
                assert!(ocr_rect.is_none());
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
        assert!(rendered
            .spans
            .iter()
            .any(|s| s.styles.contains(InlineStyle::MATH)));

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

        // Plain non-markdown text with empty spans passes through verbatim via single-pass path
        let plain = RichText::plain("Simple translated sentence.");
        assert_eq!(format_regular_markdown(&plain, true, false), plain);
        assert_eq!(format_regular_markdown(&plain, true, true), plain);
    }

    #[test]
    fn interactive_priority_gate_yields_background_doc_batches_and_honors_cancel() {
        use super::workers::InteractivePriorityGate;
        use std::sync::atomic::AtomicBool;
        use std::time::Instant;

        let gate = InteractivePriorityGate::new();
        assert_eq!(gate.pending_count(), 0);

        // Hold an interactive guard for 120ms; background doc waiter must yield until dropped
        let guard = gate.enter_interactive();
        assert_eq!(gate.pending_count(), 1);
        let gate_bg = gate.clone();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            gate_bg.wait_while_interactive_pending(None);
            started.elapsed()
        });
        std::thread::sleep(Duration::from_millis(120));
        drop(guard);
        assert_eq!(gate.pending_count(), 0);
        let waited = waiter.join().unwrap();
        assert!(
            waited >= Duration::from_millis(100),
            "background doc waiter should have yielded while interactive guard was held, waited {waited:?}"
        );

        // Cancellation wakes background waiter promptly even while interactive job stays active
        let _guard2 = gate.enter_interactive();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let gate_bg2 = gate.clone();
        let t0 = Instant::now();
        let cancel_waiter = std::thread::spawn(move || {
            gate_bg2.wait_while_interactive_pending(Some(&cancel_bg));
            t0.elapsed()
        });
        std::thread::sleep(Duration::from_millis(30));
        cancel.store(true, Ordering::Relaxed);
        let cancel_elapsed = cancel_waiter.join().unwrap();
        assert!(
            cancel_elapsed < Duration::from_millis(250),
            "cancelled doc waiter should wake promptly, took {cancel_elapsed:?}"
        );
    }

    #[test]
    fn doc_translation_worker_runs_in_parallel_with_interactive_cloud_worker() {
        use super::types::JobOrigin;
        use super::workers::{
            DocJob, DocTranslationWorker, InteractivePriorityGate, TranslateJob, TranslationWorker,
            WorkerCmd,
        };
        use crate::core::cloud::CloudClientPool;
        use crate::core::doc_file::DocOutputMode;
        use crate::core::glossary::Glossary;
        use crate::core::history::HistoryStore;
        use crate::core::local_engine::LocalEngine;
        use crate::core::local_ocr_engine::LocalOcrEngine;
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicBool;

        // Mock OpenAI server: blocks the doc request until the interactive popup request completes!
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (popup_done_tx, popup_done_rx) = mpsc::channel::<()>();
        let popup_done_rx = Arc::new(Mutex::new(popup_done_rx));
        let srv = std::thread::spawn(move || {
            let mut handlers = Vec::new();
            for _ in 0..2 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let tx = popup_done_tx.clone();
                let rx = Arc::clone(&popup_done_rx);
                handlers.push(std::thread::spawn(move || {
                    let mut reader = BufReader::new(conn.try_clone().unwrap());
                    let mut content_len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.trim().split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; content_len];
                    let _ = std::io::Read::read_exact(&mut reader, &mut body);
                    let body_str = String::from_utf8_lossy(&body);
                    let is_doc = body_str.contains("Long document test sentence");
                    if is_doc {
                        // Proves parallel execution: doc request waits until interactive popup request finishes!
                        rx.lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .expect("interactive popup translation was blocked behind doc worker!");
                    }
                    let reply_text = if is_doc { "文档译文" } else { "划词译文" };
                    let resp = serde_json::json!({
                        "choices": [{"message": {"content": reply_text}, "finish_reason": "stop"}]
                    })
                    .to_string();
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp.len()
                    );
                    let _ = conn.write_all(hdr.as_bytes());
                    let _ = conn.write_all(resp.as_bytes());
                    let _ = conn.flush();
                    if !is_doc {
                        let _ = tx.send(());
                    }
                }));
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "bf-doc-parallel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let doc_in = dir.join("book.txt");
        let doc_out = dir.join("book.zh.txt");
        std::fs::write(&doc_in, "Long document test sentence.").unwrap();

        let (tx, rx) = mpsc::channel::<AppEvent>();
        let bridge = EventBridge::new(tx);
        let engine = Arc::new(LocalEngine::new(dir.clone()));
        let ocr_vl = Arc::new(LocalOcrEngine::new(dir.clone()));
        let cloud_pool = Arc::new(CloudClientPool::new());
        let history = Arc::new(HistoryStore::open(Some(&dir.join("hist.db"))).unwrap());
        let gate = InteractivePriorityGate::new();

        let mut worker = TranslationWorker::start(
            Arc::clone(&engine),
            Arc::clone(&ocr_vl),
            Arc::clone(&cloud_pool),
            Arc::clone(&history),
            bridge.clone(),
            gate.clone(),
        );
        let mut doc_worker = DocTranslationWorker::start(
            Arc::clone(&engine),
            Arc::clone(&cloud_pool),
            bridge,
            gate,
        );

        let cloud_settings = ModelSettings {
            backend: "cloud".into(),
            model_path: None,
            cloud: CloudSettings {
                base_url: format!("http://127.0.0.1:{port}/v1"),
                model: "gpt-4o-mini".into(),
                ..Default::default()
            },
            prompt_template: None,
        };

        // 1. Launch slow doc translation first
        doc_worker.send(DocJob {
            id: 1,
            input_path: doc_in,
            output_path: doc_out.clone(),
            mode: DocOutputMode::TranslatedOnly,
            target_code: "zh".into(),
            glossary: Arc::new(Glossary {
                entries: Vec::new(),
                protect_literals: false,
            }),
            prompt_template: None,
            model_settings: cloud_settings.clone(),
            inference_device: "auto".into(),
            cancel: Arc::new(AtomicBool::new(false)),
        });

        // 2. Launch interactive popup translation while doc job is in-flight
        worker.send(WorkerCmd::Translate(TranslateJob {
            id: 2,
            origin: JobOrigin::Popup,
            source: RichText::plain("quick selection"),
            target_code: "zh".into(),
            glossary: Arc::new(Glossary::default()),
            prompt_template: None,
            deep_base: None,
            model_settings: cloud_settings,
            inference_device: "auto".into(),
            use_cache: false,
            save_history: false,
            tm_enabled: false,
            tone: "standard".into(),
            cancel: Arc::new(AtomicBool::new(false)),
        }));

        let mut saw_popup_done = false;
        let mut saw_doc_done = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        while !(saw_popup_done && saw_doc_done) && std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    AppEvent::TranslateDone { id: 2, result, .. } => {
                        assert_eq!(result.text, "划词译文");
                        saw_popup_done = true;
                    }
                    AppEvent::DocFinished {
                        id: 1,
                        result: Ok(_),
                        cancelled: false,
                        ..
                    } => {
                        saw_doc_done = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_popup_done, "interactive popup translation must complete in parallel");
        assert!(saw_doc_done, "background doc translation must complete");
        assert!(std::fs::read_to_string(&doc_out).unwrap().contains("文档译文"));

        doc_worker.stop();
        worker.stop();
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_word_card_propagates_favourite_flag_without_ui_db_get() {
        use super::types::JobOrigin;
        use super::workers::{InteractivePriorityGate, TranslateJob, TranslationWorker, WorkerCmd};
        use crate::core::cloud::CloudClientPool;
        use crate::core::glossary::Glossary;
        use crate::core::history::HistoryStore;
        use crate::core::local_engine::LocalEngine;
        use crate::core::local_ocr_engine::LocalOcrEngine;
        use std::sync::atomic::AtomicBool;

        let dir = std::env::temp_dir().join(format!(
            "bf-wc-fav-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let history = Arc::new(HistoryStore::open(Some(&dir.join("hist.db"))).unwrap());
        let rid = history
            .record(
                &RichText::plain("ephemeral"),
                &RichText::plain("[释义] adj. 短暂的"),
                "zh",
                "Cloud",
                "word",
                &[],
            )
            .unwrap()
            .unwrap();
        history.set_favourite(rid, true).unwrap();

        let (tx, rx) = mpsc::channel::<AppEvent>();
        let bridge = EventBridge::new(tx);
        let mut worker = TranslationWorker::start(
            Arc::new(LocalEngine::new(dir.clone())),
            Arc::new(LocalOcrEngine::new(dir.clone())),
            Arc::new(CloudClientPool::new()),
            Arc::clone(&history),
            bridge,
            InteractivePriorityGate::new(),
        );
        worker.send(WorkerCmd::Translate(TranslateJob {
            id: 42,
            origin: JobOrigin::PopupWordCard,
            source: RichText::plain("ephemeral"),
            target_code: "zh".into(),
            glossary: Arc::new(Glossary::default()),
            prompt_template: None,
            deep_base: None,
            model_settings: ModelSettings::default(),
            inference_device: "auto".into(),
            use_cache: true,
            save_history: true,
            tm_enabled: false,
            tone: "standard".into(),
            cancel: Arc::new(AtomicBool::new(false)),
        }));

        match rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            AppEvent::TranslateDone {
                id: 42,
                record_id,
                favourite,
                cached,
                ..
            } => {
                assert!(cached);
                assert_eq!(record_id, Some(rid));
                assert!(favourite, "cached word card must propagate favourite=true");
            }
            _ => panic!("expected TranslateDone for cached word card"),
        }
        worker.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
