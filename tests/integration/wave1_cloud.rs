//! Wave 1 Track A (Items #1, #5, #8) unit and mock-TcpListener integration tests
//! covering WinHTTP `get_json`, cloud provider presets, `CloudClientPool` reuse,
//! `qwen-mt-turbo` cumulative SSE, `fetch_cloud_models`, GitHub release `updater`,
//! and `PolishMode` prompt templates.

use bluefeather_translator::core::backend::{IncrementalCallbacks, TranslationEngine};
use bluefeather_translator::core::cloud::{
    cloud_models_url, fetch_cloud_models_with_client, is_cumulative_stream_model, CloudBackend,
    CloudClientPool, PROVIDER_PRESETS,
};
use bluefeather_translator::core::config::{cloud_completion_url, normalize_base_url};
use bluefeather_translator::core::prompt::{
    build_polish_instruction, polish_prompt_template, PolishMode, POLISH_CHOICES,
};
use bluefeather_translator::core::rich_text::RichText;
use bluefeather_translator::platform::winhttp::{HttpClient, HttpError, ParsedUrl, ProxyMode};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use bluefeather_translator::core::updater;

// ---------------------------------------------------------------------------
// Local Mock HTTP Server Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_request_from_reader(reader: &mut BufReader<TcpStream>) -> Option<RecordedRequest> {
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).ok()?;
    if n == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

struct MockServer {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn spawn<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest, &mut TcpStream) -> bool + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let _ = conn.set_nonblocking(false);
                        let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                        let h = Arc::clone(&handler);
                        let stop_conn = Arc::clone(&stop_bg);
                        thread::spawn(move || {
                            let Ok(mut writer) = conn.try_clone() else {
                                return;
                            };
                            let mut reader = BufReader::new(conn);
                            while !stop_conn.load(Ordering::Relaxed) {
                                let Some(req) = read_request_from_reader(&mut reader) else {
                                    break;
                                };
                                let keep_alive = h(&req, &mut writer);
                                if !keep_alive {
                                    break;
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr: format!("http://127.0.0.1:{port}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn write_http_response(
    conn: &mut TcpStream,
    status_line: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
    keep_alive: bool,
) {
    let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
    let head = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n{extra_headers}\r\n",
        body.len()
    );
    let _ = conn.write_all(head.as_bytes());
    let _ = conn.write_all(body);
    let _ = conn.flush();
}

fn build_sse_stream(values: &[&str], finish_content: Option<&str>) -> Vec<u8> {
    let mut out = Vec::new();
    for v in values {
        let payload = serde_json::json!({
            "choices": [{
                "delta": { "content": v },
                "finish_reason": null
            }]
        });
        out.extend_from_slice(format!("data: {payload}\n\n").as_bytes());
    }
    let final_delta = match finish_content {
        Some(c) => serde_json::json!({ "content": c }),
        None => serde_json::json!({}),
    };
    let final_payload = serde_json::json!({
        "choices": [{
            "delta": final_delta,
            "finish_reason": "stop"
        }]
    });
    out.extend_from_slice(format!("data: {final_payload}\n\n").as_bytes());
    out.extend_from_slice(b"data: [DONE]\n\n");
    out
}

// ---------------------------------------------------------------------------
// 1. Provider Presets (Item #1)
// ---------------------------------------------------------------------------

#[test]
fn provider_presets_cover_all_ten_providers_and_validate_urls() {
    assert_eq!(PROVIDER_PRESETS.len(), 10);

    let names: Vec<&str> = PROVIDER_PRESETS.iter().map(|p| p.name).collect();
    for expected in [
        "阿里云百炼",
        "DeepSeek",
        "OpenAI",
        "智谱 GLM",
        "硅基流动",
        "OpenRouter",
        "火山方舟",
        "Google Gemini",
        "Ollama",
        "LM Studio",
    ] {
        assert!(
            names.iter().any(|n| n.contains(expected)),
            "missing required provider preset containing `{expected}` in {names:?}"
        );
    }

    let mut ids = HashSet::new();
    for preset in PROVIDER_PRESETS {
        assert!(!preset.id.is_empty());
        assert!(ids.insert(preset.id), "duplicate preset id: {}", preset.id);
        assert!(!preset.name.is_empty());
        assert!(!preset.default_model.is_empty());

        // Every preset URL must pass config URL normalization and WinHTTP URL parsing
        let norm = normalize_base_url(preset.base_url)
            .unwrap_or_else(|e| panic!("preset {} invalid base_url: {e}", preset.id));
        let comp = cloud_completion_url(&norm).unwrap();
        assert!(comp.ends_with("/chat/completions"));
        let models = cloud_models_url(&norm).unwrap();
        assert!(models.ends_with("/models"));
        assert!(ParsedUrl::parse(&comp).is_ok());
        assert!(ParsedUrl::parse(&models).is_ok());

        if preset.requires_key {
            assert!(
                preset.base_url.starts_with("https://"),
                "cloud preset {} must use HTTPS",
                preset.id
            );
        } else {
            assert!(
                preset.base_url.starts_with("http://127.0.0.1:"),
                "local preset {} must use loopback IPv4 HTTP",
                preset.id
            );
        }
    }

    let dashscope = PROVIDER_PRESETS
        .iter()
        .find(|p| p.id == "dashscope")
        .expect("dashscope preset must exist");
    assert!(is_cumulative_stream_model(dashscope.default_model));
}

// ---------------------------------------------------------------------------
// 2. CloudClientPool & WinHTTP Session Reuse (Item #1)
// ---------------------------------------------------------------------------

#[test]
fn cloud_client_pool_is_thread_safe_and_reuses_http_client() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<HttpClient>();
    assert_send_sync::<CloudClientPool>();
    assert_send_sync::<CloudBackend>();

    let pool = Arc::new(CloudClientPool::new());
    let first = pool.client().unwrap();
    let second = pool.client().unwrap();
    assert!(Arc::ptr_eq(&first, &second));

    // Concurrent acquisition across worker threads returns the exact same Arc<HttpClient>
    let mut handles = Vec::new();
    for _ in 0..4 {
        let p = Arc::clone(&pool);
        handles.push(thread::spawn(move || p.client().unwrap()));
    }
    for h in handles {
        let c = h.join().unwrap();
        assert!(Arc::ptr_eq(&first, &c));
    }

    // Backends created via pool share the same Arc<HttpClient>, and keep-alive requests work
    let request_count = Arc::new(AtomicUsize::new(0));
    let req_bg = Arc::clone(&request_count);
    let server = MockServer::spawn(move |req, conn| {
        req_bg.fetch_add(1, Ordering::Relaxed);
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/chat/completions");
        let resp = br#"{"choices":[{"message":{"content":"\u4f60\u597d"},"finish_reason":"stop"}]}"#;
        write_http_response(conn, "200 OK", "application/json", "", resp, true);
        true
    });

    let b1 = pool.backend(&server.addr, "deepseek-chat", "", 10).unwrap();
    let b2 = pool.backend(&server.addr, "deepseek-chat", "", 10).unwrap();
    assert!(Arc::ptr_eq(b1.http_client(), &first));
    assert!(Arc::ptr_eq(b1.http_client(), b2.http_client()));

    let r1 = b1
        .complete_instruction("Translate: Hello", 0.0, None, None)
        .unwrap();
    let r2 = b2
        .complete_instruction("Translate: Hello again", 0.0, None, None)
        .unwrap();
    assert_eq!(r1, "你好");
    assert_eq!(r2, "你好");
    assert_eq!(request_count.load(Ordering::Relaxed), 2);
}

// ---------------------------------------------------------------------------
// 3. WinHTTP `get_json` Behavior & Security
// ---------------------------------------------------------------------------

#[test]
fn winhttp_get_json_sets_user_agent_handles_cancel_and_guards_auth_redirects() {
    let seen = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let seen_bg = Arc::clone(&seen);

    let server = MockServer::spawn(move |req, conn| {
        seen_bg.lock().unwrap().push(req.clone());
        match req.path.as_str() {
            "/ok" => {
                write_http_response(
                    conn,
                    "200 OK",
                    "application/json",
                    "",
                    br#"{"hello":"world"}"#,
                    false,
                );
            }
            "/redirect-auth" => {
                write_http_response(
                    conn,
                    "302 Found",
                    "text/plain",
                    "Location: /secret-target\r\n",
                    b"",
                    false,
                );
            }
            "/redirect-public" => {
                write_http_response(
                    conn,
                    "302 Found",
                    "text/plain",
                    "Location: /ok\r\n",
                    b"",
                    false,
                );
            }
            "/secret-target" => {
                write_http_response(
                    conn,
                    "200 OK",
                    "application/json",
                    "",
                    br#"{"leaked":true}"#,
                    false,
                );
            }
            _ => {
                write_http_response(conn, "404 Not Found", "application/json", "", b"{}", false);
            }
        }
        false
    });

    let client = HttpClient::new().unwrap();

    // 1. Default headers include User-Agent: Bluefeather-Translator & Accept: application/json
    let ok_url = ParsedUrl::parse(&format!("{}/ok", server.addr)).unwrap();
    let (status, body) = client.get_json(&ok_url, &[], 5000, None).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, br#"{"hello":"world"}"#);

    {
        let reqs = seen.lock().unwrap();
        let last = reqs.last().unwrap();
        assert_eq!(last.method, "GET");
        assert_eq!(
            last.headers.get("user-agent").map(String::as_str),
            Some("Bluefeather-Translator")
        );
        assert_eq!(
            last.headers.get("accept").map(String::as_str),
            Some("application/json")
        );
    }

    // 2. Authenticated GET MUST NOT follow redirects (prevents Bearer token leakage)
    let auth_redir_url = ParsedUrl::parse(&format!("{}/redirect-auth", server.addr)).unwrap();
    let (status, _) = client
        .get_json(
            &auth_redir_url,
            &[("Authorization", "Bearer top-secret-token".to_string())],
            5000,
            None,
        )
        .unwrap();
    assert_eq!(status, 302);
    assert!(
        !seen.lock().unwrap().iter().any(|r| r.path == "/secret-target"),
        "authenticated get_json must not follow redirects"
    );

    // 3. Unauthenticated GET follows safe redirects
    let pub_redir_url = ParsedUrl::parse(&format!("{}/redirect-public", server.addr)).unwrap();
    let (status, body) = client.get_json(&pub_redir_url, &[], 5000, None).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, br#"{"hello":"world"}"#);

    // 4. Pre-cancelled request fails immediately with HttpError::Cancelled
    let cancel = AtomicBool::new(true);
    let err = client
        .get_json(&ok_url, &[], 5000, Some(&cancel))
        .unwrap_err();
    assert!(matches!(err, HttpError::Cancelled));
}

// ---------------------------------------------------------------------------
// 4. `fetch_cloud_models` (Item #1)
// ---------------------------------------------------------------------------

#[test]
fn fetch_cloud_models_strips_chat_completions_sorts_ids_and_handles_errors() {
    assert_eq!(
        cloud_models_url("https://api.openai.com/v1").unwrap(),
        "https://api.openai.com/v1/models"
    );
    assert_eq!(
        cloud_models_url("https://api.openai.com/v1/chat/completions").unwrap(),
        "https://api.openai.com/v1/models"
    );
    assert_eq!(
        cloud_models_url("https://api.openai.com/v1/chat/completions/").unwrap(),
        "https://api.openai.com/v1/models"
    );
    assert_eq!(
        cloud_models_url("https://api.openai.com").unwrap(),
        "https://api.openai.com/v1/models"
    );
    assert_eq!(
        cloud_models_url("https://open.bigmodel.cn/api/paas/v4/models").unwrap(),
        "https://open.bigmodel.cn/api/paas/v4/models"
    );

    let recorded = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let rec_bg = Arc::clone(&recorded);

    let server = MockServer::spawn(move |req, conn| {
        rec_bg.lock().unwrap().push(req.clone());
        match req.path.as_str() {
            "/v1/models" => {
                let payload = serde_json::json!({
                    "object": "list",
                    "data": [
                        { "id": "qwen-mt-turbo", "object": "model" },
                        { "id": "deepseek-chat", "object": "model" },
                        { "id": "qwen-mt-turbo", "object": "model" },
                        { "id": "  gpt-4o-mini  ", "object": "model" },
                        { "id": "", "object": "model" }
                    ]
                })
                .to_string();
                write_http_response(
                    conn,
                    "200 OK",
                    "application/json",
                    "",
                    payload.as_bytes(),
                    false,
                );
            }
            "/alt/models" => {
                let payload = serde_json::json!({
                    "models": [
                        { "name": "qwen2.5:7b" },
                        { "name": "llama3.1:8b" }
                    ]
                })
                .to_string();
                write_http_response(
                    conn,
                    "200 OK",
                    "application/json",
                    "",
                    payload.as_bytes(),
                    false,
                );
            }
            "/auth-fail/models" => {
                write_http_response(
                    conn,
                    "401 Unauthorized",
                    "application/json",
                    "",
                    br#"{"error":{"message":"bad key"}}"#,
                    false,
                );
            }
            "/bad-json/models" => {
                write_http_response(conn, "200 OK", "application/json", "", b"not-json", false);
            }
            _ => {
                write_http_response(conn, "404 Not Found", "application/json", "", b"{}", false);
            }
        }
        false
    });

    // Trailing /chat/completions is stripped -> GET /v1/models with Bearer key & User-Agent
    let client = HttpClient::new_with_proxy(ProxyMode::Direct).unwrap();
    let models = fetch_cloud_models_with_client(
        &format!("{}/v1/chat/completions", server.addr),
        "sk-test-key-123",
        10,
        &client,
        None,
    )
    .unwrap();
    assert_eq!(models, vec!["deepseek-chat", "gpt-4o-mini", "qwen-mt-turbo"]);

    {
        let reqs = recorded.lock().unwrap();
        let req = reqs.last().unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/models");
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer sk-test-key-123")
        );
        assert_eq!(
            req.headers.get("user-agent").map(String::as_str),
            Some("Bluefeather-Translator")
        );
    }

    // Empty API key omits Authorization header and supports alternate `models` array format
    let alt = fetch_cloud_models_with_client(&format!("{}/alt", server.addr), "", 10, &client, None)
        .unwrap();
    assert_eq!(alt, vec!["llama3.1:8b", "qwen2.5:7b"]);
    assert!(!recorded
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .headers
        .contains_key("authorization"));

    // HTTP 401 surfaces clear auth error
    let err_401 = fetch_cloud_models_with_client(
        &format!("{}/auth-fail", server.addr),
        "bad",
        10,
        &client,
        None,
    )
    .unwrap_err();
    assert!(err_401.contains("401"), "got: {err_401}");

    // HTTP 404 surfaces clear not-found error
    let err_404 = fetch_cloud_models_with_client(
        &format!("{}/missing", server.addr),
        "",
        10,
        &client,
        None,
    )
    .unwrap_err();
    assert!(err_404.contains("404"), "got: {err_404}");

    // Malformed JSON rejected cleanly
    assert!(fetch_cloud_models_with_client(
        &format!("{}/bad-json", server.addr),
        "",
        10,
        &client,
        None,
    )
    .is_err());

    // Security validations reject non-loopback HTTP and header-injection characters
    assert!(fetch_cloud_models_with_client("http://example.com/v1", "sk-1", 10, &client, None).is_err());
    assert!(fetch_cloud_models_with_client(
        &format!("{}/v1", server.addr),
        "sk-1\r\nX-Injected: 1",
        10,
        &client,
        None,
    )
    .is_err());
}

// ---------------------------------------------------------------------------
// 5. `qwen-mt-turbo` Cumulative SSE Detection & End-to-End Streaming (Item #1)
// ---------------------------------------------------------------------------

#[test]
fn qwen_mt_turbo_cumulative_sse_detection_and_streaming() {
    for cumulative_model in [
        "qwen-mt-plus",
        "qwen-mt-plus-latest",
        "qwen-mt-plus-2025-07-01",
        "provider/qwen-mt-plus",
        "qwen-mt-turbo",
        "qwen-mt-turbo-latest",
        "qwen-mt-turbo-2025-07-01",
        "dashscope/qwen-mt-turbo",
        "QWEN-MT-TURBO",
    ] {
        assert!(
            is_cumulative_stream_model(cumulative_model),
            "expected cumulative=true for {cumulative_model}"
        );
    }

    for delta_model in [
        "qwen-plus",
        "qwen-turbo",
        "qwen-mt-turbox",
        "qwen-mt-plusx",
        "deepseek-chat",
        "gpt-4o-mini",
    ] {
        assert!(
            !is_cumulative_stream_model(delta_model),
            "expected cumulative=false for {delta_model}"
        );
    }

    let server = MockServer::spawn(|req, conn| {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        let model = body["model"].as_str().unwrap_or("");
        let sse = if is_cumulative_stream_model(model) {
            build_sse_stream(&["蓝", "蓝羽", "蓝羽翻译。"], Some("蓝羽翻译。"))
        } else {
            build_sse_stream(&["蓝", "羽", "翻译。"], None)
        };
        write_http_response(
            conn,
            "200 OK",
            "text/event-stream; charset=utf-8",
            "",
            &sse,
            false,
        );
        false
    });

    let pool = CloudClientPool::new();
    for turbo in ["qwen-mt-turbo", "qwen-mt-turbo-latest"] {
        let backend = pool
            .backend(&format!("{}/v1", server.addr), turbo, "", 10)
            .unwrap();
        assert!(backend.is_cumulative_stream());
        let mut partials = Vec::new();
        let res = backend
            .translate_incrementally(
                &RichText::plain("Bluefeather Translator."),
                "zh",
                None,
                None,
                None,
                IncrementalCallbacks {
                    on_partial: Some(&mut |p| partials.push(p.text)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(res.text, "蓝羽翻译。");
        assert_eq!(partials.last().map(String::as_str), Some("蓝羽翻译。"));
    }

    // Ordinary `qwen-turbo` stays in incremental delta mode
    let regular = pool
        .backend(&format!("{}/v1", server.addr), "qwen-turbo", "", 10)
        .unwrap();
    assert!(!regular.is_cumulative_stream());
    let res = regular
        .translate_incrementally(
            &RichText::plain("Bluefeather Translator."),
            "zh",
            None,
            None,
            None,
            IncrementalCallbacks {
                on_partial: Some(&mut |_| {}),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(res.text, "蓝羽翻译。");
}

// ---------------------------------------------------------------------------
// 6. GitHub Release Updater (Item #5)
// ---------------------------------------------------------------------------

#[test]
fn updater_semver_parsing_comparison_json_and_mock_http() {
    assert_eq!(updater::DEFAULT_GITHUB_REPO, "NumnumnumM/bluefeather-translator");

    // SemVer parsing
    assert_eq!(updater::parse_semver("2.1.0"), Some((2, 1, 0)));
    assert_eq!(updater::parse_semver("v2.2.0"), Some((2, 2, 0)));
    assert_eq!(updater::parse_semver("V10.20.30"), Some((10, 20, 30)));
    assert_eq!(updater::parse_semver(" 2.2.1 "), Some((2, 2, 1)));
    assert_eq!(updater::parse_semver("v2.2.0-beta.1"), Some((2, 2, 0)));
    assert_eq!(updater::parse_semver("2.2.0+build.42"), Some((2, 2, 0)));

    for invalid in [
        "",
        "v",
        "2.2",
        "2.2.0.1",
        "vv2.2.0",
        "2.a.0",
        "-1.0.0",
        "+1.0.0",
        "2.2.0-",
        "2.2.0+",
        "999999999999.0.0",
    ] {
        assert_eq!(
            updater::parse_semver(invalid),
            None,
            "expected None for `{invalid}`"
        );
    }

    // SemVer comparison
    assert!(updater::is_newer_version("2.1.0", "2.1.1"));
    assert!(updater::is_newer_version("2.1.0", "v2.2.0"));
    assert!(updater::is_newer_version("v2.1.9", "3.0.0"));
    assert!(updater::is_newer_version("2.2.0-beta.1", "v2.2.0"));
    assert!(!updater::is_newer_version("2.1.0", "2.1.0"));
    assert!(!updater::is_newer_version("v2.2.0", "2.1.9"));
    assert!(!updater::is_newer_version("2.2.0", "2.2.0-rc.1"));
    assert!(!updater::is_newer_version("2.1.0", "invalid"));
    assert!(!updater::is_newer_version("invalid", "2.2.0"));

    // GitHub release JSON parsing
    let release_json = serde_json::json!({
        "tag_name": "v2.2.0",
        "html_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.2.0",
        "body": "## 更新亮点\n- 支持暗色模式\n- 新增生词复习",
        "draft": false,
        "prerelease": false,
        "assets": [
            {
                "name": "SHA256SUMS.txt",
                "browser_download_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.2.0/SHA256SUMS.txt"
            },
            {
                "name": "Bluefeather-Translator-Portable.exe",
                "browser_download_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.2.0/Bluefeather-Translator-Portable.exe"
            },
            {
                "name": "Bluefeather-Translator-Setup-2.2.0.exe",
                "browser_download_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.2.0/Bluefeather-Translator-Setup-2.2.0.exe"
            }
        ]
    });
    let parsed =
        updater::parse_github_release_json(&serde_json::to_vec(&release_json).unwrap()).unwrap();
    assert_eq!(parsed.version, "2.2.0");
    assert_eq!(parsed.tag, "v2.2.0");
    assert_eq!(
        parsed.html_url,
        "https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.2.0"
    );
    assert!(parsed.notes.contains("支持暗色模式"));
    assert_eq!(
        parsed.installer_url.as_deref(),
        Some("https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.2.0/Bluefeather-Translator-Setup-2.2.0.exe")
    );

    // Null body & no installer assets -> notes empty, installer_url None
    let minimal_json = br#"{"tag_name":"v2.2.1","html_url":"https://github.com/a/b/releases/tag/v2.2.1","body":null,"assets":[]}"#;
    let minimal = updater::parse_github_release_json(minimal_json).unwrap();
    assert_eq!(minimal.version, "2.2.1");
    assert_eq!(minimal.notes, "");
    assert_eq!(minimal.installer_url, None);

    // Draft release rejected
    let draft_json = br#"{"tag_name":"v2.3.0","html_url":"https://github.com/a/b","draft":true}"#;
    assert!(updater::parse_github_release_json(draft_json).is_err());

    // Non-HTTPS html_url rejected (ShellExecuteW safety)
    let unsafe_url = br#"{"tag_name":"v2.3.0","html_url":"javascript:alert(1)"}"#;
    assert!(updater::parse_github_release_json(unsafe_url).is_err());

    // Non-HTTPS asset download URL is ignored
    let unsafe_asset = serde_json::json!({
        "tag_name": "v2.3.0",
        "html_url": "https://github.com/a/b/releases/tag/v2.3.0",
        "assets": [{
            "name": "Setup.exe",
            "browser_download_url": "http://evil.example/Setup.exe"
        }]
    });
    let safe_only =
        updater::parse_github_release_json(&serde_json::to_vec(&unsafe_asset).unwrap()).unwrap();
    assert_eq!(safe_only.installer_url, None);

    // Repo slug validation in check_latest_release_with_options rejects traversal/invalid slugs before network
    assert!(updater::check_latest_release_with_options("../bad/repo", "2.1.0", "", ProxyMode::Direct).is_err());
    assert!(updater::check_latest_release_with_options("missing-slash", "2.1.0", "", ProxyMode::Direct).is_err());

    // Mock HTTP end-to-end test for check_latest_release_pipeline
    let seen = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let seen_bg = Arc::clone(&seen);
    let release_bytes = serde_json::to_vec(&release_json).unwrap();
    let server = MockServer::spawn(move |req, conn| {
        seen_bg.lock().unwrap().push(req.clone());
        match req.path.as_str() {
            "/repos/owner/latest/releases/latest" => {
                write_http_response(conn, "200 OK", "application/json", "", &release_bytes, false);
            }
            "/repos/owner/ratelimit/releases/latest" => {
                write_http_response(
                    conn,
                    "403 Forbidden",
                    "application/json",
                    "",
                    br#"{"message":"rate limit"}"#,
                    false,
                );
            }
            _ => {
                write_http_response(
                    conn,
                    "404 Not Found",
                    "application/json",
                    "",
                    br#"{"message":"Not Found"}"#,
                    false,
                );
            }
        }
        false
    });

    let client = HttpClient::new_with_proxy(ProxyMode::Direct).unwrap();

    // Running 2.1.0 -> sees v2.2.0 update
    let update = updater::check_latest_release_pipeline(
        "owner/latest",
        "2.1.0",
        &server.addr,
        &server.addr,
        "",
        &client,
        None,
    )
    .unwrap()
    .expect("expected newer release");
    assert_eq!(update.version, "2.2.0");
    assert_eq!(update.tag, "v2.2.0");

    {
        let reqs = seen.lock().unwrap();
        let last = reqs.last().unwrap();
        assert_eq!(
            last.headers.get("user-agent").map(String::as_str),
            Some("Bluefeather-Translator")
        );
        assert_eq!(
            last.headers.get("accept").map(String::as_str),
            Some("application/vnd.github+json")
        );
    }

    // Running 2.2.0 or 2.3.0 -> up to date (None)
    assert!(updater::check_latest_release_pipeline(
        "owner/latest",
        "2.2.0",
        &server.addr,
        &server.addr,
        "",
        &client,
        None,
    )
    .unwrap()
    .is_none());
    assert!(updater::check_latest_release_pipeline(
        "owner/latest",
        "2.3.0",
        &server.addr,
        &server.addr,
        "",
        &client,
        None,
    )
    .unwrap()
    .is_none());

    // Rate limit (when web fallback also 404s) & 404 return clear errors
    let err_403 = updater::check_latest_release_pipeline(
        "owner/ratelimit",
        "2.1.0",
        &server.addr,
        &server.addr,
        "",
        &client,
        None,
    )
    .unwrap_err();
    assert!(err_403.contains("403"), "got: {err_403}");

    let err_404 = updater::check_latest_release_pipeline(
        "owner/missing",
        "2.1.0",
        &server.addr,
        &server.addr,
        "",
        &client,
        None,
    )
    .unwrap_err();
    assert!(err_404.contains("404"), "got: {err_404}");
}

// ---------------------------------------------------------------------------
// 7. PolishMode & Writing Refinement Templates (Item #8)
// ---------------------------------------------------------------------------

#[test]
fn polish_mode_choices_roundtrip_and_templates() {
    assert_eq!(POLISH_CHOICES.len(), 4);

    let all_modes = [
        PolishMode::Polish,
        PolishMode::Grammar,
        PolishMode::Formal,
        PolishMode::Concise,
    ];
    let mut templates = HashSet::new();

    for (mode, &(choice_code, choice_label)) in all_modes.iter().zip(POLISH_CHOICES.iter()) {
        assert_eq!(mode.code(), choice_code);
        assert_eq!(mode.label(), choice_label);
        assert_eq!(PolishMode::from_code(choice_code), *mode);
        assert_eq!(
            PolishMode::from_code(&format!("  {}  ", choice_code.to_ascii_uppercase())),
            *mode
        );

        let tpl = polish_prompt_template(*mode);
        assert!(tpl.contains("{text}"), "template for {mode:?} missing {{text}}");
        assert!(
            !tpl.contains("{target_language}"),
            "polish template should stay in source language, not target_language"
        );
        assert!(
            tpl.contains("原文") && tpl.contains("只输出"),
            "template for {mode:?} should specify source-language output-only"
        );
        assert!(
            templates.insert(tpl),
            "polish template for {mode:?} must be distinct"
        );

        // Safe single-pass substitution even when user text contains placeholder syntax
        let src = "Please keep {text} and {target_language} literal.";
        let rendered = build_polish_instruction(*mode, src);
        assert!(rendered.ends_with(src));
        assert!(!rendered[..rendered.len() - src.len()].contains("{text}"));
    }

    // Unknown codes safely fall back to PolishMode::Polish
    assert_eq!(PolishMode::from_code(""), PolishMode::Polish);
    assert_eq!(PolishMode::from_code("unknown"), PolishMode::Polish);
}
