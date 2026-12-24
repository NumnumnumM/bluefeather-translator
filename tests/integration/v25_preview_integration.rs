//! End-to-end integration tests for Bluefeather Translator v2.5 Hybrid Markdown & LaTeX Preview
//! (Layer 1 Native RichEdit Math Prettier + Layer 2 Offline KaTeX WebView2 Host).

use bluefeather_translator::core::config::{
    load_preferences, save_preferences, DisplaySettings, Preferences,
};
use bluefeather_translator::core::local_ocr_engine::{clean_paddle_ocr_output, LocalOcrTask};
use bluefeather_translator::core::markdown::{
    has_complex_formula_or_table, has_markdown_syntax, has_rich_preview_content,
    render_translation_markdown,
};
use bluefeather_translator::core::preview_html::{
    build_render_message_json, lookup_preview_asset, render_markdown_blocks, PREVIEW_ORIGIN,
};
use bluefeather_translator::core::rich_text::{InlineStyle, RichText};
use bluefeather_translator::ui::palette::Palette;
use bluefeather_translator::ui::popup::SelectionPopup;
use bluefeather_translator::ui::spotlight::SpotlightBar;
use bluefeather_translator::ui::webview_preview::{
    build_embedded_asset_resolver, build_preview_theme_json, detect_webview2_version,
    PreviewHostEvent, WebViewPreviewHost,
};
use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "bluefeather-v25-{tag}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn preferences_auto_preview_formula_defaults_true_and_roundtrips() {
    // Legacy v2.4 JSON lacking `auto_preview_formula` must default to `true`.
    let legacy_json = r#"{
        "target": "zh",
        "popup_enabled": true,
        "window_width": 920,
        "window_height": 540,
        "window_x": null,
        "window_y": null,
        "maximized": false,
        "history_enabled": true,
        "cache_enabled": true,
        "idle_minutes": 10,
        "ocr_layout": "auto",
        "ocr_engine": "auto",
        "tone": "standard",
        "markdown_render_enabled": true,
        "tm_enabled": true
    }"#;
    let parsed: Preferences = serde_json::from_str(legacy_json).expect("deserialize legacy prefs");
    assert!(parsed.auto_preview_formula);

    let tmp = TempDir::new("prefs");
    let path = tmp.0.join("preferences.json");

    // Legacy file loaded via load_preferences also defaults to true
    fs::write(&path, legacy_json).expect("write legacy json");
    let loaded_legacy = load_preferences(Some(&path));
    assert!(loaded_legacy.auto_preview_formula);

    // Explicit false roundtrip
    let off = Preferences {
        auto_preview_formula: false,
        ..Preferences::default()
    };
    save_preferences(&off, Some(&path)).expect("save false");
    let loaded_off = load_preferences(Some(&path));
    assert!(!loaded_off.auto_preview_formula);

    // Explicit true roundtrip
    let on = Preferences {
        auto_preview_formula: true,
        ..Preferences::default()
    };
    save_preferences(&on, Some(&path)).expect("save true");
    let loaded_on = load_preferences(Some(&path));
    assert!(loaded_on.auto_preview_formula);
}

#[test]
fn paddle_ocr_formula_and_vision_llm_table_render_across_both_layers() {
    // 1. PaddleOCR-VL Formula output (fenced LaTeX normalized to $$...$$)
    let raw_ocr = "```latex\n\\[\n\\mathcal{L}(\\theta) = -\\frac{1}{N} \\sum_{i=1}^{N} y_i \\log \\hat{y}_i\n\\]\n```";
    let cleaned_formula = clean_paddle_ocr_output(raw_ocr, LocalOcrTask::Formula);
    assert!(cleaned_formula.contains("$$"));
    assert!(has_markdown_syntax(&cleaned_formula));
    assert!(has_rich_preview_content(&cleaned_formula));
    assert!(has_complex_formula_or_table(&cleaned_formula));

    // Layer 1 native RichEdit output
    let layer1_formula = render_translation_markdown(&cleaned_formula, false);
    assert!(layer1_formula.text.contains('∑') || layer1_formula.text.contains('θ'));
    assert!(
        layer1_formula
            .spans
            .iter()
            .any(|s| s.styles.contains(InlineStyle::MATH)),
        "Layer 1 should style LaTeX formulas with MATH span"
    );

    // Layer 2 sanitized HTML blocks + JSON payload
    let blocks_formula = render_markdown_blocks(&cleaned_formula, false);
    assert!(!blocks_formula.is_empty());
    let joined_formula_html: String = blocks_formula.iter().map(|b| b.html.as_str()).collect();
    assert!(
        joined_formula_html.contains("class=\"bf-math\"")
            && joined_formula_html.contains("data-display=\"1\""),
        "expected display math container, got: {joined_formula_html}"
    );
    assert!(joined_formula_html.contains("\\frac{1}{N}"));

    // 2. Vision-LLM structured Markdown + GFM table + inline math + PaddleOCR HTML table
    let vision_output = "\
## 实验对比结果

注意损失函数满足 $f^*(x) * g^*(x) \\le \\alpha_1 + \\beta_2$。

| 模型 | BLEU | 延迟 |
| --- | ---: | ---: |
| Hy-MT2-1.8B | 38.4 | 120 ms |
| **Cloud VLM** | 42.1 | 640 ms |

<table><thead><tr><th colspan=\"2\">汇总</th></tr></thead><tbody><tr><td>准确率</td><td>98.5%</td></tr></tbody></table>";

    assert!(has_markdown_syntax(vision_output));
    assert!(has_rich_preview_content(vision_output));
    assert!(has_complex_formula_or_table(vision_output));

    // Layer 1 preserves `*` inside $f^*(x) * g^*(x)$ without corrupting it into italics
    let layer1_vision = render_translation_markdown(vision_output, false);
    assert!(layer1_vision.text.contains('≤'));
    assert!(layer1_vision.text.contains('α'));
    assert!(layer1_vision.text.contains('│'));

    // Layer 2 produces deterministic blocks + valid render JSON + embedded offline assets
    let blocks_vision = render_markdown_blocks(vision_output, false);
    assert!(blocks_vision.len() >= 4);
    let html_all: String = blocks_vision.iter().map(|b| b.html.as_str()).collect();
    assert!(html_all.contains("<h2"));
    assert!(
        html_all.contains("class=\"bf-math\"") && html_all.contains("data-display=\"0\""),
        "expected inline math span, got: {html_all}"
    );
    assert!(html_all.contains("f^*(x) * g^*(x)"));
    assert!(html_all.contains("<table"));
    assert!(html_all.contains("colspan=\"2\""));

    let render_json = build_render_message_json(vision_output, false);
    let parsed_msg: serde_json::Value =
        serde_json::from_str(&render_json).expect("valid render JSON");
    assert_eq!(parsed_msg["type"], "render");
    assert_eq!(parsed_msg["streaming"], false);
    assert!(parsed_msg["blocks"].as_array().unwrap().len() >= 4);

    // Embedded offline asset resolver serves index.html, katex, and WOFF2 fonts with zero CDN
    let resolver = build_embedded_asset_resolver();
    let idx = resolver(&format!("{PREVIEW_ORIGIN}/index.html")).expect("index.html");
    assert!(idx.content_type.starts_with("text/html"));
    let katex_js = lookup_preview_asset("/katex.min.js").expect("katex.min.js");
    assert_eq!(katex_js.content_encoding, None);
    let font = resolver("https://bluefeather.local/fonts/KaTeX_Main-Regular.woff2")
        .expect("KaTeX_Main-Regular.woff2");
    assert_eq!(font.content_type, "font/woff2");
    assert!(resolver("https://cdn.jsdelivr.net/npm/katex/katex.min.js").is_none());

    // Theme message builder emits all required CSS vars for both Light and Dark palettes
    let dark_theme_json =
        build_preview_theme_json(Palette::for_dark(true), &DisplaySettings::default());
    let dark_val: serde_json::Value =
        serde_json::from_str(&dark_theme_json).expect("valid dark theme json");
    assert_eq!(dark_val["type"], "theme");
    assert_eq!(dark_val["dark"], true);
    assert_eq!(dark_val["vars"]["--bg"], "#27272B");
}

#[test]
fn xss_sanitization_and_currency_safety_hold_end_to_end() {
    let hostile = "Price is $50 to $80 and $100 total.\n\n\
<script>alert(1)</script>\n\n\
<img src=x onerror=alert(2)>\n\n\
[bad](javascript:alert(3)) and [good](https://example.com/paper)\n\n\
<table><tr><td onclick=\"evil()\" colspan=\"2\">safe</td></tr></table>";

    // Pure currency text must NOT trigger math detection
    let pure_currency = "The ticket costs $50 to $80, or $100 for VIP.";
    assert!(!has_markdown_syntax(pure_currency));
    assert!(!has_complex_formula_or_table(pure_currency));
    let layer1_currency = render_translation_markdown(pure_currency, false);
    assert_eq!(layer1_currency.text, pure_currency);

    // Layer 2 must neutralize all XSS vectors while allowing https:// links & safe table attrs
    let blocks = render_markdown_blocks(hostile, false);
    let html: String = blocks.iter().map(|b| b.html.as_str()).collect();
    assert!(!html.contains("<script>"), "raw script tag leaked: {html}");
    assert!(html.contains("&lt;script&gt;"), "script should be escaped as literal text: {html}");
    assert!(!html.contains("<img"), "raw img tag leaked: {html}");
    assert!(html.contains("&lt;img"), "img should be escaped as literal text: {html}");
    assert!(!html.contains("javascript:"), "javascript URL leaked: {html}");
    assert!(!html.contains("onclick="), "onclick leaked: {html}");
    assert!(html.contains("https://example.com/paper"));
    assert!(html.contains("colspan=\"2\""));
    assert!(html.contains("$50 to $80"));
}

#[test]
fn popup_and_spotlight_preserve_verbatim_raw_latex_for_copy_and_live_refresh() {
    let _ui_guard = crate::lock_win32_ui();
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    let pump = || unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    };

    let raw_latex = "**定理**：$\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}$";
    let rendered = render_translation_markdown(raw_latex, false);
    assert_ne!(
        rendered.text, raw_latex,
        "Layer 1 rendering should transform Markdown/LaTeX for display"
    );

    // 1. SelectionPopup preserves raw_result separately from rendered display
    let popup = SelectionPopup::create(
        Palette::for_dark(false),
        DisplaySettings::default(),
        |_| {},
    )
    .expect("create popup");
    let popup_hwnd = popup.hwnd();
    popup.start_card(
        RichText::plain("Theorem"),
        0,
        240,
        240,
        "公式识别 (LaTeX)",
        "",
        false,
        false,
    );
    popup.complete_with_raw(&rendered, raw_latex, false, "120 ms", false, None);
    pump();

    assert_eq!(
        popup.result().text,
        raw_latex,
        "Popup Copy result() must return verbatim raw LaTeX/Markdown"
    );
    assert_eq!(popup.raw_result(), raw_latex);

    // Toggling Markdown render off/on must keep raw_result intact
    popup.refresh_markdown_render(false);
    pump();
    assert_eq!(popup.result().text, raw_latex);
    popup.refresh_markdown_render(true);
    pump();
    assert_eq!(popup.result().text, raw_latex);

    popup.dismiss();
    unsafe {
        let _ = DestroyWindow(popup_hwnd);
    }
    pump();

    // 2. SpotlightBar stores raw_result separately and refreshes cleanly
    let mut spotlight = SpotlightBar::create(
        Palette::for_dark(true),
        DisplaySettings::default(),
        |_| {},
    )
    .expect("create spotlight");
    let spot_hwnd = spotlight.hwnd();
    spotlight.set_result_rich_with_raw(&rendered, raw_latex, 95, false);
    spotlight.refresh_markdown_render(false);
    spotlight.refresh_markdown_render(true);
    spotlight.hide();
    unsafe {
        let _ = DestroyWindow(spot_hwnd);
    }
    pump();
}

#[test]
fn webview2_host_end_to_end_smoke_with_real_embedded_katex_assets() {
    if detect_webview2_version().is_none() {
        eprintln!("skipping WebView2 live smoke test: Edge WebView2 Runtime not installed");
        return;
    }

    crate::webview_sta::run_with_shared_katex_hub(|hub| {
        use windows::core::w;
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
            RegisterClassExW, TranslateMessage, MSG, PM_REMOVE, WINDOW_EX_STYLE, WNDCLASSEXW,
            WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
        };

        unsafe extern "system" fn smoke_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }

        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let class_name = w!("BluefeatherV25PreviewSmokeHost");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(smoke_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!("Preview Smoke"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                0,
                0,
                640,
                480,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .expect("create host hwnd")
        };

        let resolver = build_embedded_asset_resolver();
        let events: Rc<RefCell<Vec<PreviewHostEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_cb = Rc::clone(&events);

        let mut host = WebViewPreviewHost::create(
            hub,
            hwnd,
            RECT {
                left: 0,
                top: 0,
                right: 600,
                bottom: 420,
            },
            Palette::for_dark(true).card_result,
            resolver,
            move |ev| {
                ev_cb.borrow_mut().push(ev);
            },
        );

        let theme_json =
            build_preview_theme_json(Palette::for_dark(true), &DisplaySettings::default());
        let sample_md = "# 前向扩散过程\n\n给定数据点 $\\mathbf{x}_0 \\sim q(\\mathbf{x})$，方差调度 $\\{\\beta_t \\in (0,1)\\}_{t=1}^T$。\n\n$$q(\\mathbf{x}_t|\\mathbf{x}_{t-1}) = \\mathcal{N}(\\mathbf{x}_t; \\sqrt{1-\\beta_t}\\mathbf{x}_{t-1}, \\beta_t \\mathbf{I}) \\quad q(\\mathbf{x}_{1:T}|\\mathbf{x}_0) = \\prod_{t=1}^{T} q(\\mathbf{x}_t|\\mathbf{x}_{t-1})$$\n\n| 列A | 列B |\n|---|---|\n| $x^2$ | $\\sqrt{y}$ |";
        let render_json = build_render_message_json(sample_md, false);
        host.post_theme_json(theme_json);
        host.post_render_json(render_json);

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut ready = false;
        while Instant::now() < deadline {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if host.has_failed() {
                panic!("WebView2 host failed init: {:?}", host.failure_reason());
            }
            if host.is_ready() {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(
            ready,
            "WebView2 host did not reach Ready with embedded KaTeX assets; events={:?}",
            events.borrow()
        );
        assert!(
            host.katex_loaded(),
            "window.katex.render MUST be loaded inside WebView2 (regression check for gzip decoding)"
        );

        // Wait up to 10s for KaTeX to finish rendering `.katex-html` nodes and report height
        let math_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < math_deadline {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if host.rendered_math_count() >= 5 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(
            events
                .borrow()
                .iter()
                .any(|e| matches!(e, PreviewHostEvent::Ready)),
            "expected Ready event"
        );
        assert!(
            host.rendered_math_count() >= 5,
            "expected KaTeX to render >=5 math expressions into .katex-html DOM nodes, got {}",
            host.rendered_math_count()
        );

        // Also verify SelectionPopup activates in-place preview directly inside the original popup
        // without spawning any external popup action.
        let popup_actions = Rc::new(RefCell::new(Vec::new()));
        let act_cb = Rc::clone(&popup_actions);
        let popup = SelectionPopup::create(
            Palette::for_dark(true),
            DisplaySettings::default(),
            move |a| act_cb.borrow_mut().push(a),
        )
        .expect("create popup");
        popup.attach_webview_runtime(hub.clone(), build_embedded_asset_resolver());
        popup.set_auto_preview_formula(true);
        let pop_hwnd = popup.hwnd();
        popup.start_card(
            RichText::plain("Forward diffusion"),
            0,
            200,
            200,
            "截屏翻译",
            "",
            true,
            false,
        );
        let rendered_l1 = render_translation_markdown(sample_md, false);
        popup.complete_with_raw(&rendered_l1, sample_md, false, "1.2 s", false, None);
        assert!(
            popup.is_preview_active(),
            "Popup should auto-activate in-place KaTeX preview for formula results"
        );
        // Must never flash ugly Layer 1 Unicode-compiled formula text when auto-preview activates
        // (either WebView2 displays KaTeX directly or shows the clean rendering placeholder while warming).
        let pre_toggle_text = popup.visible_result_box_text();
        assert!(
            !pre_toggle_text.contains("∏"),
            "Popup should not flash Layer 1 Unicode formula before KaTeX displays, got: {pre_toggle_text}"
        );
        assert!(popup.set_preview_active(false));
        assert!(!popup.is_preview_active());
        let source_mode_text = popup.visible_result_box_text();
        assert!(
            source_mode_text.contains("# 前向扩散过程")
                && source_mode_text.contains(r"\mathbf{x}_0")
                && source_mode_text.contains(r"\mathcal{N}")
                && source_mode_text.contains("$$"),
            "Switching to 源码 mode must show verbatim raw Markdown & LaTeX source, got: {source_mode_text}"
        );
        assert!(popup.set_preview_active(true));
        assert!(popup.is_preview_active());
        assert!(
            popup_actions.borrow().is_empty(),
            "In-place popup preview toggle must not emit external popup actions"
        );
        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(pop_hwnd);
        }

        host.suspend();
        host.resume();
        host.close();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    });
}

#[test]
fn standalone_latex_math_environments_match_layer1_and_layer2() {
    let md = "推导过程如下：\n\n\
\\begin{align}\n\
f^*(x_1) * g^*(x_2) &= a_1 + b_2 \\\\\n\
A &= \\begin{pmatrix} 1 & 2 \\\\ 3 & 4 \\end{pmatrix}\n\
\\end{align}\n\n\
以及单行公式：\n\n\
\\begin{equation*} E = m c^2 \\end{equation*}";

    assert!(has_complex_formula_or_table(md));
    let blocks = render_markdown_blocks(md, false);
    assert!(blocks.len() >= 4, "expected 4 top-level blocks, got: {blocks:?}");

    let align_html = &blocks[1].html;
    assert!(
        align_html.contains("class=\"bf-math\"") && align_html.contains("data-display=\"1\""),
        "standalone align env must render as display math, got: {align_html}"
    );
    assert!(
        align_html.contains("f^*(x_1) * g^*(x_2)") && align_html.contains(r"\\"),
        "align body must keep `*`, `_`, and `\\\\` intact: {align_html}"
    );
    assert!(
        align_html.contains(r"\begin{pmatrix}") && align_html.contains(r"\end{align}"),
        "nested matrix inside align must remain intact: {align_html}"
    );
    assert!(!align_html.contains("<em>"), "pulldown-cmark must not mangle `*`/`_` into <em>");

    let eq_html = &blocks[3].html;
    assert!(
        eq_html.contains("class=\"bf-math\"")
            && eq_html.contains("data-display=\"1\"")
            && eq_html.contains(r"\begin{equation*} E = m c^2 \end{equation*}"),
        "single-line equation* must render as display math: {eq_html}"
    );

    // Unclosed streaming \begin{align} emits pending math instead of mangling LaTeX
    let streaming_partial = "\\begin{align}\nx_1 + y_2 \\\\\nz_3";
    let streaming_blocks = render_markdown_blocks(streaming_partial, true);
    let streaming_html: String = streaming_blocks.iter().map(|b| b.html.as_str()).collect();
    assert!(
        streaming_html.contains("bf-math-pending"),
        "streaming unclosed align should emit bf-math-pending: {streaming_html}"
    );

    // Non-math environment must NOT be treated as math
    let non_math = "\\begin{itemize}\n\\item one\n\\end{itemize}";
    let non_math_blocks = render_markdown_blocks(non_math, false);
    let non_math_html: String = non_math_blocks.iter().map(|b| b.html.as_str()).collect();
    assert!(
        !non_math_html.contains("bf-math"),
        "non-math env should not become bf-math: {non_math_html}"
    );
}

#[test]
fn main_window_streaming_auto_preview_activates_before_has_result_completes() {
    use bluefeather_translator::core::config::{InteractionSettings, ModelSettings};
    use bluefeather_translator::core::glossary::Glossary;
    use bluefeather_translator::ui::main_window::{MainViewState, MainWindow, SettingsSection};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    let pump = || unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    };

    let st = MainViewState {
        palette: Palette::for_dark(true),
        target_code: "zh".into(),
        recent_target_languages: Vec::new(),
        model_state: "ready".into(),
        model_pill_label: "Cloud".into(),
        model_detail_name: "Test".into(),
        model_detail_device: "API".into(),
        result_badge: String::new(),
        status_text: String::new(),
        status_is_error: false,
        status_is_success: false,
        translating: true,
        has_result: false,
        has_segments: false,
        is_polish_result: false,
        polish_diff_enabled: true,
        result_can_preview: true,
        result_preview_active: false,
        result_has_formula_or_table: false,
        source_preview_active: false,
        source_has_formula_or_table: false,
        webview2_version: Some("130.0.0.0".into()),
        is_favourite: false,
        speaking_source: false,
        speaking_translation: false,
        copied_feedback: false,
        source_chars: 12,
        glossary_hits: 0,
        vocab_due_count: 0,
        tm_entry_count: 0,
        settings_open: false,
        section: SettingsSection::Model,
        profiles: vec!["Default".into()],
        active_profile: "Default".into(),
        model_settings: ModelSettings::default(),
        inference_device: "auto".into(),
        cloud_feedback: String::new(),
        cloud_feedback_error: false,
        cloud_testing: false,
        cloud_fetching_models: false,
        checking_update: false,
        available_update: None,
        display: DisplaySettings::default(),
        interaction: InteractionSettings::default(),
        preferences: Preferences::default(),
        glossary: Glossary::default(),
        startup_enabled: false,
    };

    let win = MainWindow::create(st, |_| {}).expect("create MainWindow");
    let hwnd = win.hwnd();

    // Streaming partial arrives while `has_result == false` and window is hidden:
    // auto-preview activation must succeed (and defer Chromium boot until shown).
    win.set_result_preview_raw("公式：$$E = mc^2$$", true);
    win.set_result_preview_active(true)
        .expect("streaming auto-preview should activate even while has_result == false");
    assert!(
        win.is_result_preview_active(),
        "result_preview_active must be true during streaming"
    );

    // Turning off preview or clearing text deactivates cleanly
    win.set_result_preview_active(false).expect("deactivate");
    assert!(!win.is_result_preview_active());

    win.destroy_previews();
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    pump();
}

#[test]
fn popup_toggle_source_and_preview_keeps_window_rect_unchanged() {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, DispatchMessageW, GetDlgItem, GetWindowRect, IsWindowVisible, PeekMessageW,
        TranslateMessage, MSG, PM_REMOVE,
    };

    if detect_webview2_version().is_none() {
        return;
    }

    crate::webview_sta::run_with_shared_katex_hub(|env_hub| {
        let pump = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };

        let popup = SelectionPopup::create(
            Palette::for_dark(true),
            DisplaySettings::default(),
            |_| {},
        )
        .expect("create popup");
        popup.attach_webview_runtime(env_hub.clone(), build_embedded_asset_resolver());
        popup.set_auto_preview_formula(true);
        let hwnd = popup.hwnd();

        // Long multi-paragraph LaTeX markdown whose raw text height differs from KaTeX rendered height
        let raw_md = "使用噪声条件得分网络（NCSN）的连接\n\n\
Song & Ermon (2019) 提出了基于分数的生成建模方法，其中梯度为 $\\nabla_{\\mathbf{x}} \\log q(\\mathbf{x})$。\n\n\
$$\\nabla_{\\mathbf{x}} \\log p(\\mathbf{x}) = \\nabla_{\\mathbf{x}} \\left(-\\frac{1}{2\\sigma^2}(\\mathbf{x}-\\mu)^2\\right) = -\\frac{\\mathbf{x}-\\mu}{\\sigma^2} = -\\frac{\\epsilon}{\\sigma}$$\n\n\
通过 $\\underline{\\text{Song & Ermon (2019)}}$ 的噪声水平调度，得到得分网络 $\\mathbf{s}_\\theta(\\mathbf{x}_t, t) \\approx \\nabla_{\\mathbf{x}_t} \\log q(\\mathbf{x}_t)$。";
        let rendered = render_translation_markdown(raw_md, false);

        popup.start_card(
            RichText::plain("Score-based generative modeling"),
            0,
            360,
            360,
            "截屏翻译",
            "auto",
            true,
            false,
        );
        popup.complete_with_raw(&rendered, raw_md, false, "1.2 s", false, None);

        // Wait up to 30s (cold CI safe) for WebView2 preview to reach Ready (hiding RichEdit
        // child ID 201) and settle its initial KaTeX HeightChanged auto-fit, exiting early once
        // settled rather than burning a fixed multi-second sleep.
        let result_hwnd = unsafe { GetDlgItem(hwnd, 201).unwrap_or_default() };
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut ready_since: Option<Instant> = None;
        let mut last_rect = RECT::default();
        let mut last_rect_change = Instant::now();
        unsafe {
            let _ = GetWindowRect(hwnd, &mut last_rect);
        }
        while Instant::now() < deadline {
            pump();
            let mut cur_rect = RECT::default();
            unsafe {
                let _ = GetWindowRect(hwnd, &mut cur_rect);
            }
            if cur_rect != last_rect {
                last_rect = cur_rect;
                last_rect_change = Instant::now();
            }
            let wv_displayed =
                !result_hwnd.0.is_null() && unsafe { !IsWindowVisible(result_hwnd).as_bool() };
            if wv_displayed {
                let since = *ready_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(300)
                    && last_rect_change.elapsed() >= Duration::from_millis(150)
                {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(16));
        }
        assert!(
            popup.is_preview_active(),
            "formula translation should auto-activate inline preview"
        );

        let mut rect_before = RECT::default();
        unsafe {
            GetWindowRect(hwnd, &mut rect_before).expect("GetWindowRect before toggle");
        }

        // 1. Click「源码」-> window MUST stay at exact same screen position and size!
        assert!(popup.set_preview_active(false));
        pump();
        assert!(!popup.is_preview_active());
        let mut rect_after_source = RECT::default();
        unsafe {
            GetWindowRect(hwnd, &mut rect_after_source).expect("GetWindowRect after source");
        }
        assert_eq!(
            rect_after_source, rect_before,
            "switching to「源码」must keep popup window bounds pixel-identical"
        );

        // 2. Click「预览」back -> window MUST still stay pixel-identical even after WebView2 pumps!
        assert!(popup.set_preview_active(true));
        let settle_until = Instant::now() + Duration::from_millis(250);
        while Instant::now() < settle_until {
            pump();
            std::thread::sleep(Duration::from_millis(16));
        }
        assert!(popup.is_preview_active());
        let mut rect_after_preview = RECT::default();
        unsafe {
            GetWindowRect(hwnd, &mut rect_after_preview).expect("GetWindowRect after preview");
        }
        assert_eq!(
            rect_after_preview, rect_before,
            "switching back to「预览」must keep popup window bounds pixel-identical"
        );

        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump();
    });
}
