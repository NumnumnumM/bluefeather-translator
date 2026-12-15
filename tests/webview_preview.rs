use bluefeather_translator::core::config::DisplaySettings;
use bluefeather_translator::core::rich_text::RichText;
use bluefeather_translator::ui::dialogs::preview::{
    build_default_theme_json, compute_preview_layout, PreviewDialog,
};
use bluefeather_translator::ui::palette::{DARK_PALETTE, LIGHT_PALETTE};
use bluefeather_translator::ui::webview_preview::{
    build_csp_header, classify_accelerator_key, detect_webview2_version, extract_preview_path,
    is_allowed_external_url, is_safe_preview_url, parse_web_message, AcceleratorAction,
    AssetResolver, PendingPreviewQueue, PreviewHostEvent, ResolvedAsset, WebViewEnvHub,
    PREVIEW_ORIGIN,
};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, RECT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG,
    PM_REMOVE, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
};

#[test]
fn safe_preview_url_allows_only_local_origin_and_blocks_traversal() {
    assert!(is_safe_preview_url(PREVIEW_ORIGIN));
    assert!(is_safe_preview_url("https://bluefeather.local/index.html"));
    assert!(is_safe_preview_url(
        "https://bluefeather.local/fonts/KaTeX_Main-Regular.woff2"
    ));
    assert!(is_safe_preview_url(
        "https://bluefeather.local/preview.css?v=1#top"
    ));
    assert!(is_safe_preview_url("HTTPS://Bluefeather.Local/katex.min.js"));

    assert_eq!(extract_preview_path("https://bluefeather.local/"), Some("/"));
    assert_eq!(
        extract_preview_path("https://bluefeather.local/preview.js?bust=42#sec"),
        Some("/preview.js")
    );

    // Must block all external origins, look-alikes, unsafe schemes, and traversal tricks
    let unsafe_urls = [
        "",
        "https://bluefeather.local",
        "http://bluefeather.local/",
        "https://bluefeather.local.evil.com/",
        "https://bluefeather.local@evil.com/index.html",
        "https://example.com/",
        "file:///C:/Windows/win.ini",
        "javascript:alert(1)",
        "data:text/html,<h1>hi</h1>",
        "about:blank",
        "https://bluefeather.local/../secret.txt",
        "https://bluefeather.local/fonts/../../etc/passwd",
        "https://bluefeather.local/%2e%2e/secret",
        "https://bluefeather.local/.%2e/secret",
        "https://bluefeather.local/a\\b",
        "https://bluefeather.local/\nindex.html",
    ];
    for url in unsafe_urls {
        assert!(!is_safe_preview_url(url), "expected unsafe url to be rejected: {url:?}");
        assert_eq!(
            extract_preview_path(url),
            None,
            "expected extract_preview_path to reject: {url:?}"
        );
    }
}

#[test]
fn csp_header_enforces_strict_offline_sandbox() {
    let csp = build_csp_header();
    assert_eq!(
        csp,
        "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'"
    );
    assert!(!csp.contains("unsafe-eval"));
    assert!(!csp.contains("http:"));
    assert!(!csp.contains("https:"));
}

#[test]
fn pending_message_queue_coalesces_and_flushes_theme_before_render() {
    let mut q = PendingPreviewQueue::new();
    assert!(!q.has_pending());
    assert!(q.take_ordered().is_empty());

    // Queue render FIRST, then multiple theme and render updates: latest wins & theme flushes first.
    q.set_render(r#"{"type":"render","blocks":[{"key":"1","html":"old"}]}"#.into());
    q.set_theme(r#"{"type":"theme","dark":false}"#.into());
    q.set_render(r#"{"type":"render","blocks":[{"key":"2","html":"new"}]}"#.into());
    q.set_theme(r#"{"type":"theme","dark":true}"#.into());

    assert!(q.has_pending());
    assert_eq!(q.pending_theme(), Some(r#"{"type":"theme","dark":true}"#));
    assert_eq!(
        q.pending_render(),
        Some(r#"{"type":"render","blocks":[{"key":"2","html":"new"}]}"#)
    );

    let drained = q.take_ordered();
    assert_eq!(
        drained,
        vec![
            r#"{"type":"theme","dark":true}"#.to_string(),
            r#"{"type":"render","blocks":[{"key":"2","html":"new"}]}"#.to_string(),
        ]
    );
    assert!(!q.has_pending());
    assert!(q.take_ordered().is_empty());

    // Single render-only flush works cleanly too.
    q.set_render(r#"{"type":"render","blocks":[]}"#.into());
    assert_eq!(q.take_ordered(), vec![r#"{"type":"render","blocks":[]}"#]);
}

#[test]
fn web_message_parsing_and_external_url_scheme_guard() {
    assert_eq!(
        parse_web_message(r#"{"type":"ready"}"#),
        Some(PreviewHostEvent::Ready)
    );
    // Double-encoded JSON string (e.g. postMessage(JSON.stringify(...))) also parses cleanly
    assert_eq!(
        parse_web_message(r#""{\"type\":\"ready\"}""#),
        Some(PreviewHostEvent::Ready)
    );
    assert_eq!(
        parse_web_message(r#"{"type":"height","cssHeight":248.5}"#),
        Some(PreviewHostEvent::HeightChanged(248.5))
    );
    assert_eq!(
        parse_web_message(r#"{"type":"height","height":120}"#),
        Some(PreviewHostEvent::HeightChanged(120.0))
    );
    assert_eq!(
        parse_web_message(r#"{"type":"height","cssHeight":-5}"#),
        None
    );
    assert_eq!(
        parse_web_message(r#"{"type":"height","cssHeight":9999999}"#),
        None
    );
    assert_eq!(
        parse_web_message(r#"{"type":"copy_text","text":"$$E = mc^2$$"}"#),
        Some(PreviewHostEvent::CopyText("$$E = mc^2$$".into()))
    );

    // Allowed external link schemes
    assert_eq!(
        parse_web_message(r#"{"type":"open_link","url":"https://katex.org/docs/supported.html"}"#),
        Some(PreviewHostEvent::OpenExternalUrl(
            "https://katex.org/docs/supported.html".into()
        ))
    );
    assert_eq!(
        parse_web_message(r#"{"type":"open_link","url":"http://example.org/a?b=1"}"#),
        Some(PreviewHostEvent::OpenExternalUrl(
            "http://example.org/a?b=1".into()
        ))
    );
    assert_eq!(
        parse_web_message(r#"{"type":"open_link","url":"mailto:support@example.com"}"#),
        Some(PreviewHostEvent::OpenExternalUrl(
            "mailto:support@example.com".into()
        ))
    );

    // Blocked dangerous schemes
    let blocked_links = [
        "javascript:alert(1)",
        "JAVASCRIPT:void(0)",
        "file:///C:/Windows/System32/cmd.exe",
        "data:text/html,<script>alert(1)</script>",
        "vbscript:msgbox(1)",
        "ms-msdt:/id",
        "https://",
        "http://",
        "mailto:",
        "https://example.com/a b",
        "https://example.com/\ncmd",
    ];
    for link in blocked_links {
        assert!(!is_allowed_external_url(link), "expected blocked url: {link:?}");
        let payload = serde_json::json!({ "type": "open_link", "url": link }).to_string();
        assert_eq!(
            parse_web_message(&payload),
            None,
            "expected open_link message to reject: {link:?}"
        );
    }

    assert_eq!(parse_web_message(r#"{"type":"unknown"}"#), None);
    assert_eq!(parse_web_message("not-json"), None);
}

#[test]
fn accelerator_key_classifier_forwards_app_shortcuts_and_suppresses_browser_keys() {
    assert_eq!(
        classify_accelerator_key(0x1B, false, false, false),
        AcceleratorAction::EmitEscape
    );
    assert_eq!(
        classify_accelerator_key(0x0D, true, false, false),
        AcceleratorAction::EmitSubmitShortcut
    );
    // Browser reload / print / devtools / history navigation must be suppressed
    assert_eq!(
        classify_accelerator_key(0x74, false, false, false), // F5
        AcceleratorAction::Suppress
    );
    assert_eq!(
        classify_accelerator_key(0x7B, false, false, false), // F12
        AcceleratorAction::Suppress
    );
    assert_eq!(
        classify_accelerator_key(0x52, true, false, false), // Ctrl+R
        AcceleratorAction::Suppress
    );
    assert_eq!(
        classify_accelerator_key(0x50, true, false, false), // Ctrl+P
        AcceleratorAction::Suppress
    );
    assert_eq!(
        classify_accelerator_key(0x49, true, true, false), // Ctrl+Shift+I
        AcceleratorAction::Suppress
    );
    assert_eq!(
        classify_accelerator_key(0x25, false, false, true), // Alt+Left
        AcceleratorAction::Suppress
    );
    assert_eq!(
        classify_accelerator_key(0x27, false, false, true), // Alt+Right
        AcceleratorAction::Suppress
    );

    // Normal copy / select-all / plain keys remain allowed
    assert_eq!(
        classify_accelerator_key(0x43, true, false, false), // Ctrl+C
        AcceleratorAction::Allow
    );
    assert_eq!(
        classify_accelerator_key(0x41, true, false, false), // Ctrl+A
        AcceleratorAction::Allow
    );
    assert_eq!(
        classify_accelerator_key(0x0D, false, false, false), // plain Enter
        AcceleratorAction::Allow
    );
}

#[test]
fn detect_webview2_version_smoke_and_lazy_hub_zero_cost() {
    // Must never panic or trigger STATUS_DLL_NOT_FOUND on GNU toolchains.
    let ver = detect_webview2_version();
    if let Some(ref v) = ver {
        let parts: Vec<u32> = v.split('.').filter_map(|p| p.parse::<u32>().ok()).collect();
        assert_eq!(
            parts.len(),
            4,
            "expected 4-component Edge WebView2 version string, got {v:?}"
        );
        assert!(parts[0] >= 86, "unexpected old WebView2 major version: {v:?}");
    }

    // WebViewEnvHub::new is strictly lazy: no COM init, no browser process, no failure.
    let folder = PathBuf::from(r"C:\Temp\bluefeather-webview2-test-lazy");
    let hub = WebViewEnvHub::new(folder.clone());
    assert_eq!(hub.user_data_folder(), folder);
    assert!(!hub.is_ready());
    assert!(!hub.has_failed());
    assert_eq!(hub.failure_reason(), None);
}

#[test]
fn preview_dialog_layout_and_theme_json_invariants() {
    for dpi in [96u32, 144u32] {
        let w = (680 * dpi / 96) as i32;
        let h = (520 * dpi / 96) as i32;

        let normal = compute_preview_layout(w, h, dpi, false);
        assert!(normal.notice_rect.is_none());
        assert!(normal.webview_rect.left > normal.card_rect.left);
        assert!(normal.webview_rect.right < normal.card_rect.right);
        assert!(normal.webview_rect.top > normal.card_rect.top);
        assert!(normal.webview_rect.bottom < normal.card_rect.bottom);
        assert!(normal.richedit_rect.right - normal.richedit_rect.left > 200);
        assert!(normal.richedit_rect.bottom - normal.richedit_rect.top > 200);

        let with_notice = compute_preview_layout(w, h, dpi, true);
        let nr = with_notice.notice_rect.expect("notice rect present");
        assert!(nr.bottom > nr.top);
        assert!(with_notice.card_rect.top > nr.bottom);
        assert!(with_notice.richedit_rect.bottom <= with_notice.card_rect.bottom);
    }

    let disp = DisplaySettings {
        font_family: "Microsoft YaHei UI".into(),
        font_size: 13,
        button_size: "medium".into(),
        spacing: 8,
    };
    let dark_json = build_default_theme_json(DARK_PALETTE, &disp);
    let dark_val: serde_json::Value = serde_json::from_str(&dark_json).expect("valid dark json");
    assert_eq!(dark_val["type"], "theme");
    assert_eq!(dark_val["dark"], true);
    assert_eq!(dark_val["vars"]["--bg"], "#27272B");
    assert_eq!(dark_val["vars"]["--font-family"], "Microsoft YaHei UI");

    let light_json = build_default_theme_json(LIGHT_PALETTE, &disp);
    let light_val: serde_json::Value = serde_json::from_str(&light_json).expect("valid light json");
    assert_eq!(light_val["type"], "theme");
    assert_eq!(light_val["dark"], false);
    assert_eq!(light_val["vars"]["--bg"], "#FFFFFF");
}

#[test]
fn preview_dialog_win32_lifecycle_stays_lazy_and_clean() {
    let hub = WebViewEnvHub::new(std::env::temp_dir().join("bf-preview-dialog-lazy-test"));
    let resolver: AssetResolver = Arc::new(|_| None);
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };

    let copied = Rc::new(RefCell::new(Vec::<String>::new()));
    let opened = Rc::new(RefCell::new(Vec::<String>::new()));
    let copied_cb = Rc::clone(&copied);
    let opened_cb = Rc::clone(&opened);

    let dlg = PreviewDialog::new(
        hinst,
        hub.clone(),
        resolver,
        DARK_PALETTE,
        DisplaySettings::default(),
        Box::new(move |text| copied_cb.borrow_mut().push(text.to_string())),
        Box::new(move |url| opened_cb.borrow_mut().push(url.to_string())),
    )
    .expect("PreviewDialog::new should succeed");

    assert!(!dlg.hwnd().0.is_null());
    assert!(dlg.contains_hwnd(dlg.hwnd()));
    assert!(!dlg.is_visible());
    assert!(!dlg.is_pinned());
    // Must remain strictly lazy until open_or_update is invoked.
    assert!(!hub.is_ready());
    assert!(!hub.has_failed());

    dlg.set_pinned(true);
    assert!(dlg.is_pinned());
    dlg.set_pinned(false);
    assert!(!dlg.is_pinned());

    dlg.set_theme(LIGHT_PALETTE, "");
    dlg.set_display(DisplaySettings::default(), "");
    dlg.update_streaming("$$E=mc^2$$", "", &RichText::plain("E=mc^2"), false);
    dlg.hide();
    assert!(!dlg.is_visible());
    dlg.destroy();
}

#[test]
fn live_webview2_host_boots_on_gnu_and_flushes_ordered_messages() {
    if std::env::var_os("CI").is_some() {
        return;
    }
    let Some(ver) = detect_webview2_version() else {
        return;
    };
    eprintln!("Detected Edge WebView2 Runtime version: {ver}");

    const TEST_HTML: &[u8] = br#"<!doctype html><html><head><meta charset="utf-8"><script src="/boot.js"></script></head><body>ok</body></html>"#;
    const TEST_JS: &[u8] = br#"
(function () {
  var seen = [];
  window.chrome.webview.addEventListener('message', function (ev) {
    var msg = typeof ev.data === 'string' ? JSON.parse(ev.data) : ev.data;
    if (msg && msg.type) {
      seen.push(msg.type);
      if (seen.length === 2) {
        window.chrome.webview.postMessage({ type: 'copy_text', text: seen.join(',') });
      }
    }
  });
  window.chrome.webview.postMessage({ type: 'ready' });
})();
"#;

    let resolver: AssetResolver = Arc::new(|path| match path {
        "/" | "/index.html" => Some(ResolvedAsset {
            bytes: TEST_HTML,
            content_type: "text/html; charset=utf-8",
            content_encoding: None,
        }),
        "/boot.js" => Some(ResolvedAsset {
            bytes: TEST_JS,
            content_type: "application/javascript; charset=utf-8",
            content_encoding: None,
        }),
        _ => None,
    });

    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("bf-wv2-test"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            400,
            300,
            HWND::default(),
            None,
            hinst,
            None,
        )
        .expect("create hidden test host window")
    };

    let data_dir = std::env::temp_dir().join(format!(
        "bf-wv2-smoke-{}",
        std::process::id()
    ));
    let hub = WebViewEnvHub::new(data_dir.clone());
    let events: Rc<RefCell<Vec<PreviewHostEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let events_cb = Rc::clone(&events);

    let mut host = hub.create_host(
        hwnd,
        RECT {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        },
        DARK_PALETTE.card_result,
        resolver,
        move |evt| {
            events_cb.borrow_mut().push(evt);
        },
    );

    // Queue render BEFORE theme prior to Ready — host must flush theme first, then render!
    host.post_render_json(r#"{"type":"render","blocks":[],"streaming":false}"#.into());
    host.post_theme_json(r#"{"type":"theme","dark":true,"vars":{}}"#.into());

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got_ready = false;
    let mut got_echo: Option<String> = None;
    let mut init_err: Option<String> = None;

    while Instant::now() < deadline {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        {
            let evs = events.borrow();
            for e in evs.iter() {
                match e {
                    PreviewHostEvent::Ready => got_ready = true,
                    PreviewHostEvent::CopyText(s) => got_echo = Some(s.clone()),
                    PreviewHostEvent::InitFailed(err) => init_err = Some(err.clone()),
                    _ => {}
                }
            }
        }
        if got_echo.is_some() || init_err.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    host.suspend();
    host.close();
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    let _ = std::fs::remove_dir_all(&data_dir);

    assert!(
        init_err.is_none(),
        "WebView2 host failed to initialize on GNU: {init_err:?}"
    );
    assert!(got_ready, "expected PreviewHostEvent::Ready from live WebView2 page");
    assert_eq!(
        got_echo.as_deref(),
        Some("theme,render"),
        "expected pending queue to flush theme BEFORE render to live WebView2 page"
    );
}

