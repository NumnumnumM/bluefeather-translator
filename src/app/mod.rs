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
}
