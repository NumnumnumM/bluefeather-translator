//! Comprehensive Rust regression test suite porting 100% of all 4 Python probe suites
//! (`probe_cloud_cumulative`, `probe_streaming_translation`, `probe_history_cache`,
//! `probe_model_profiles`) plus platform/document/glossary/OCR helper verification.

use bluefeather_translator::core::backend::{
    IncrementalCallbacks, PartialThrottler, TranslationEngine, TranslationError, MAX_RESPONSE_BYTES,
};
use bluefeather_translator::core::cloud::{
    read_chat_stream, CloudBackend, MAX_CUMULATIVE_STREAM_BYTES,
};
use bluefeather_translator::core::config::{
    load_interaction_settings, save_interaction_settings, CloudSettings, Hotkey,
    InteractionSettings, ModelProfilesStore, ModelSettings,
};
use bluefeather_translator::core::crypto::{sha256_hex, Sha256Hasher};
use bluefeather_translator::core::doc_file::{
    default_output_path, parse_srt, translate_document_file, DocFileFormat, DocOutputMode,
};
use bluefeather_translator::core::document::merge_soft_lines;
use bluefeather_translator::core::glossary::{
    Glossary, GlossaryEntry, MAX_ENTRIES, MAX_GLOSSARY_IMPORT_BYTES,
};
use bluefeather_translator::core::history::{cache_key, export_records, HistoryStore};
use bluefeather_translator::core::local_engine::LlamaCppBackend;
use bluefeather_translator::core::model_manager::{
    download_model_resumable_with_proxy, format_size_human, scan_local_models,
};
use bluefeather_translator::core::prompt::{compose_effective_prompt, TranslationTone};
use bluefeather_translator::core::rich_text::{InlineStyle, RichText, StyleSpan};
use bluefeather_translator::platform::clipboard::{decode_cf_html, encode_cf_html};
use bluefeather_translator::platform::screenshot::{
    encode_grayscale_bmp, strip_cjk_ocr_spaces, winrt_ocr_available,
};
use bluefeather_translator::platform::winhttp::ProxyMode;
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "bluefeather-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sse_event(content: Option<&str>, finish: Option<&str>) -> Vec<u8> {
    let delta = match content {
        Some(c) => serde_json::json!({ "content": c }),
        None => serde_json::json!({}),
    };
    let payload = serde_json::json!({
        "choices": [{
            "delta": delta,
            "finish_reason": finish,
        }]
    });
    format!("data: {payload}\n\n").into_bytes()
}

fn build_sse_stream(values: &[&str], finish_content: Option<&str>) -> Vec<u8> {
    let mut out = Vec::new();
    for v in values {
        out.extend_from_slice(&sse_event(Some(v), None));
    }
    out.extend_from_slice(&sse_event(finish_content, Some("stop")));
    out.extend_from_slice(b"data: [DONE]\n\n");
    out
}

fn parse_sse(
    values: &[&str],
    cumulative: bool,
    finish_content: Option<&str>,
) -> (String, Vec<String>) {
    let data = build_sse_stream(values, finish_content);
    let mut partials = Vec::new();
    let limit = if cumulative {
        MAX_CUMULATIVE_STREAM_BYTES
    } else {
        MAX_RESPONSE_BYTES
    };
    let mut cursor = Cursor::new(data);
    let res = read_chat_stream(
        &mut cursor,
        None,
        Some(&mut |p: &str| partials.push(p.to_string())),
        cumulative,
        limit,
    )
    .unwrap();
    let content = res["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .to_string();
    (content, partials)
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).ok()? == 0 {
        return None;
    }
    let path = first_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string();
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
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some((path, body))
}

fn spawn_mock_http<F>(handler: F) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>)
where
    F: Fn(&str, &[u8], &mut TcpStream) + Send + Sync + 'static,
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
                Ok((mut conn, _)) => {
                    let _ = conn.set_nonblocking(false);
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                    let h = Arc::clone(&handler);
                    thread::spawn(move || {
                        if let Some((path, body)) = read_http_request(&mut conn) {
                            h(&path, &body, &mut conn);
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

    (format!("http://127.0.0.1:{port}"), stop, handle)
}

// ---------------------------------------------------------------------------
// 1. Cloud Cumulative Stream (probe_cloud_cumulative.py)
// ---------------------------------------------------------------------------

#[test]
fn cloud_cumulative_protocols_and_limits() {
    let snapshots = [
        "最新",
        "最新消息",
        "最新消息：@",
        "最新消息：@InvoiceQsystem",
        "最新消息：@InvoiceQsystem，融资完成。",
    ];
    let expected = snapshots[snapshots.len() - 1];
    let (result, partials) = parse_sse(&snapshots, true, Some(expected));
    assert_eq!(result, expected);
    assert_eq!(partials.last().unwrap(), expected);
    assert!(partials.iter().all(|p| snapshots.contains(&p.as_str())));

    // Cumulative provider may repeat full snapshots or revise prior prefix
    let (result, partials) = parse_sse(&["这里", "这里显示", "这里展示内容", "这里展示内容"], true, None);
    assert_eq!(result, "这里展示内容");
    assert_eq!(partials.last().unwrap(), &result);

    let (result, _) = parse_sse(&["翻译", "翻译翻译", "翻译翻译"], true, None);
    assert_eq!(result, "翻译翻译");

    let (result, _) = parse_sse(&["完整译文"], true, Some(""));
    assert_eq!(result, "完整译文");

    // Repeated words and prefix-like tokens are real content in ordinary delta stream
    let (result, _) = parse_sse(&["哈", "哈", "！"], false, None);
    assert_eq!(result, "哈哈！");

    let (result, _) = parse_sse(&["哈", "哈哈"], false, Some("！"));
    assert_eq!(result, "哈哈哈！");

    let (result, _) = parse_sse(&["译文", "译文"], false, None);
    assert_eq!(result, "译文译文");

    // Cancellation mid-stream
    let cancel = AtomicBool::new(false);
    let data = build_sse_stream(&snapshots, None);
    let mut cur = Cursor::new(data);
    let err = read_chat_stream(
        &mut cur,
        Some(&cancel),
        Some(&mut |_v: &str| {
            cancel.store(true, Ordering::Relaxed);
        }),
        true,
        MAX_CUMULATIVE_STREAM_BYTES,
    )
    .unwrap_err();
    assert!(err.is_cancelled());

    // Transport payload larger than MAX_RESPONSE_BYTES is allowed for cumulative streams
    // as long as the final snapshot stays under MAX_RESPONSE_BYTES
    let final_text = "长译文。".repeat(5000);
    let repeated: Vec<&str> = vec![final_text.as_str(); 30];
    let big_data = build_sse_stream(&repeated, Some(&final_text));
    assert!(big_data.len() > MAX_RESPONSE_BYTES);
    assert!(final_text.len() < MAX_RESPONSE_BYTES);
    let mut big_cur = Cursor::new(big_data);
    let ok = read_chat_stream(
        &mut big_cur,
        None,
        Some(&mut |_: &str| {}),
        true,
        MAX_CUMULATIVE_STREAM_BYTES,
    )
    .unwrap();
    assert_eq!(ok["choices"][0]["message"]["content"].as_str().unwrap(), final_text);

    // Oversized single snapshot must fail with response-too-long error
    let huge = "x".repeat(MAX_RESPONSE_BYTES + 1);
    let huge_stream = build_sse_stream(&[huge.as_str()], None);
    let mut huge_cur = Cursor::new(huge_stream);
    let err = read_chat_stream(
        &mut huge_cur,
        None,
        Some(&mut |_: &str| {}),
        true,
        MAX_CUMULATIVE_STREAM_BYTES,
    )
    .unwrap_err();
    assert!(err.message().contains("响应过长"), "got: {}", err.message());

    // Cumulative transport byte budget enforcement
    let small_budget_stream = build_sse_stream(&["短译文"; 5], None);
    let mut sb_cur = Cursor::new(small_budget_stream);
    let err = read_chat_stream(
        &mut sb_cur,
        None,
        Some(&mut |_: &str| {}),
        true,
        200,
    )
    .unwrap_err();
    assert!(err.message().contains("响应过长"), "got: {}", err.message());
}

#[test]
fn cloud_qwen_mt_detection_segments_and_legacy_cache() {
    let requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let reqs_bg = Arc::clone(&requests);

    let (addr, stop, handle) = spawn_mock_http(move |_path, body, conn| {
        let req: serde_json::Value = serde_json::from_slice(body).unwrap();
        reqs_bg.lock().unwrap().push(req.clone());
        assert_eq!(req["stream"].as_bool(), Some(true));
        let model = req["model"].as_str().unwrap();
        let instruction = req["messages"][0]["content"].as_str().unwrap();
        let sse = if model
            .rsplit('/')
            .next()
            .unwrap()
            .to_lowercase()
            .starts_with("qwen-mt-plus")
        {
            let frames: &[&str] = if instruction.contains("First paragraph") {
                &["最", "最新", "最新消息。"]
            } else if instruction.contains("Second paragraph") {
                &["该公司", "该公司目前", "该公司目前提供服务。"]
            } else {
                &["监管", "监管安排", "监管安排已经更新。"]
            };
            build_sse_stream(frames, Some(frames[frames.len() - 1]))
        } else {
            build_sse_stream(&["哈", "哈哈"], Some("！"))
        };
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            sse.len()
        );
        let _ = conn.write_all(header.as_bytes());
        let _ = conn.write_all(&sse);
        let _ = conn.flush();
    });

    let base_url = format!("{addr}/v1");
    let client = CloudBackend::new(&base_url, "qwen-mt-plus", "", 15).unwrap();
    let mut partials = Vec::new();
    let mut segments = Vec::new();
    let result = client
        .translate_incrementally(
            &RichText::plain("First paragraph.\n\nSecond paragraph.\n\nThird paragraph."),
            "zh",
            None,
            None,
            None,
            IncrementalCallbacks {
                on_partial: Some(&mut |p| partials.push(p)),
                on_progress: None,
                on_segment: Some(&mut |s, t| segments.push((s, t))),
            },
        )
        .unwrap();

    let expected = "最新消息。\n\n该公司目前提供服务。\n\n监管安排已经更新。";
    assert_eq!(result, RichText::plain(expected));
    assert_eq!(partials.last().unwrap(), &result);
    let seg_texts: Vec<&str> = segments.iter().map(|(_, t)| t.text.as_str()).collect();
    assert_eq!(
        seg_texts,
        vec!["最新消息。", "该公司目前提供服务。", "监管安排已经更新。"]
    );
    assert_eq!(requests.lock().unwrap().len(), 3);

    for model in ["qwen-mt-plus-latest", "provider/qwen-mt-plus"] {
        let c = CloudBackend::new(&base_url, model, "", 15).unwrap();
        let res = c
            .translate_incrementally(
                &RichText::plain("First paragraph."),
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
        assert_eq!(res.text, "最新消息。");
    }

    // General Qwen chat model continues using incremental chunks
    let qwen_plus = CloudBackend::new(&base_url, "qwen-plus", "", 15).unwrap();
    let res = qwen_plus
        .translate_incrementally(
            &RichText::plain("Token repeats"),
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
    assert_eq!(res.text, "哈哈哈！");

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();

    // Legacy v1 vs v2 cache key isolation
    let tmp = TempDir::new("legacy-cache");
    let source = RichText::plain("Original");
    let identity = serde_json::json!(["cloud", "https://example.com/v1", "qwen-mt-plus"]);
    let legacy_json = r#"{"glossary":null,"model":["cloud","https://example.com/v1","qwen-mt-plus"],"prompt":null,"source":{"spans":[],"text":"Original"},"target":"zh","version":1}"#.to_string();
    let legacy_key = sha256_hex(legacy_json.as_bytes());
    let current_key = cache_key(&source, "zh", &identity, None, None);
    assert_ne!(legacy_key, current_key);

    let store = HistoryStore::open(Some(&tmp.0.join("history.sqlite3"))).unwrap();
    store
        .cache_put(&legacy_key, &RichText::plain("旧旧译文"), &[])
        .unwrap();
    assert!(store.cache_get_full(&current_key).unwrap().is_none());
    store
        .cache_put(&current_key, &RichText::plain("正常译文"), &[])
        .unwrap();
    assert_eq!(
        store.cache_get_full(&current_key).unwrap().unwrap().0.text,
        "正常译文"
    );
    assert_eq!(
        store.cache_get_full(&legacy_key).unwrap().unwrap().0.text,
        "旧旧译文"
    );
}

// ---------------------------------------------------------------------------
// 2. Streaming Arrival, Formatting, Glossary & Split (probe_streaming_translation.py)
// ---------------------------------------------------------------------------

fn verify_streaming_transport(cloud: bool) {
    let (vis_tx, vis_rx) = mpsc::channel::<()>();
    let vis_rx = Arc::new(Mutex::new(vis_rx));
    let requested = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let req_bg = Arc::clone(&requested);

    let (addr, stop, handle) = spawn_mock_http(move |path, body, conn| {
        let req: serde_json::Value = serde_json::from_slice(body).unwrap();
        req_bg.lock().unwrap().push(req.clone());
        if path == "/tokenize" {
            let resp = br#"{"tokens":[11,12]}"#;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp.len()
            );
            let _ = conn.write_all(hdr.as_bytes());
            let _ = conn.write_all(resp);
            return;
        }
        let instruction = if cloud {
            req["messages"][0]["content"].as_str().unwrap_or("")
        } else {
            ""
        };
        if instruction.contains("No stream") {
            if req["stream"].as_bool() == Some(true) {
                let _ = conn.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            } else {
                let resp = br#"{"choices":[{"message":{"content":"\u4f60\u597d"},"finish_reason":"stop"}]}"#;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.len()
                );
                let _ = conn.write_all(hdr.as_bytes());
                let _ = conn.write_all(resp);
            }
            return;
        }
        if instruction.contains("<mtf1>") {
            assert_eq!(req["stream"].as_bool(), Some(true));
            let _ = conn.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            for chunk in ["<mt", "f1>你", "好</mt", "f1>世界"] {
                let line = format!(
                    "data: {}\n\n",
                    serde_json::json!({"choices":[{"delta":{"content":chunk},"finish_reason":null}]})
                );
                let _ = conn.write_all(line.as_bytes());
                let _ = conn.flush();
                std::thread::sleep(Duration::from_millis(25));
            }
            let done = format!(
                "data: {}\n\n",
                serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}]})
            );
            let _ = conn.write_all(done.as_bytes());
            return;
        }
        if instruction.contains("⟦BFTL1⟧") {
            assert_eq!(req["stream"].as_bool(), Some(true));
            let _ = conn.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            for chunk in ["你好 ", "⟦BF", "TL1⟧", " 完成"] {
                let line = format!(
                    "data: {}\n\n",
                    serde_json::json!({"choices":[{"delta":{"content":chunk},"finish_reason":null}]})
                );
                let _ = conn.write_all(line.as_bytes());
                let _ = conn.flush();
                std::thread::sleep(Duration::from_millis(25));
            }
            let done = format!(
                "data: {}\n\n",
                serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}]})
            );
            let _ = conn.write_all(done.as_bytes());
            return;
        }

        assert_eq!(req["stream"].as_bool(), Some(true));
        let _ = conn.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        );
        let send_ev = |c: &mut TcpStream, val: serde_json::Value| {
            let line = format!("data: {val}\n\n");
            let _ = c.write_all(line.as_bytes());
            let _ = c.flush();
        };
        if cloud {
            send_ev(
                conn,
                serde_json::json!({"choices":[{"delta":{"role":"assistant"},"finish_reason":null}]}),
            );
            send_ev(
                conn,
                serde_json::json!({"choices":[{"delta":{"content":"你"},"finish_reason":null}]}),
            );
        } else {
            send_ev(conn, serde_json::json!({"content":"你","stop":false}));
        }
        // Prove first token reached client callback BEFORE completion is sent!
        vis_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(3))
            .expect("First SSE token was buffered until completion!");
        if cloud {
            send_ev(
                conn,
                serde_json::json!({"choices":[{"delta":{"content":"好"},"finish_reason":null}]}),
            );
            send_ev(
                conn,
                serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            );
        } else {
            send_ev(conn, serde_json::json!({"content":"好","stop":false}));
            send_ev(conn, serde_json::json!({"content":"","stop":true}));
        }
    });

    let mut partials = Vec::new();
    let mut segments = Vec::new();
    let result = if cloud {
        let client = CloudBackend::new(&addr, "fixture-model", "", 15).unwrap();
        let res = client
            .translate_incrementally(
                &RichText::plain("# Hello\n\nHello"),
                "zh",
                None,
                None,
                None,
                IncrementalCallbacks {
                    on_partial: Some(&mut |p| {
                        partials.push(p);
                        let _ = vis_tx.send(());
                    }),
                    on_progress: None,
                    on_segment: Some(&mut |s, t| segments.push((s, t))),
                },
            )
            .unwrap();

        // Rich style formatting (<mtf1>) streams cleanly without leaking partial tags
        let mut fmt_partials = Vec::new();
        let rich = RichText::new("Hello world", vec![StyleSpan::new(0, 5, InlineStyle::BOLD)]);
        let styled_res = client
            .translate_incrementally(
                &rich,
                "zh",
                None,
                None,
                None,
                IncrementalCallbacks {
                    on_partial: Some(&mut |p| fmt_partials.push(p)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(
            fmt_partials.len() >= 2,
            "rich <mtf1> translation should stream progressive partials, got {:?}",
            fmt_partials
        );
        assert!(fmt_partials
            .iter()
            .all(|p| !p.text.contains("<mtf") && !p.text.contains("</mtf") && !p.text.contains("<mt")));
        assert_eq!(styled_res.text, "你好世界");
        assert!(!styled_res.spans.is_empty());

        // Glossary / literal code protection streams cleanly with live placeholder restoration
        let mut lit_partials = Vec::new();
        let gl = Glossary::default();
        let lit_res = client
            .translate_incrementally(
                &RichText::plain("Hello `code`"),
                "zh",
                Some(&gl),
                None,
                None,
                IncrementalCallbacks {
                    on_partial: Some(&mut |p| lit_partials.push(p)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(
            lit_partials.len() >= 2,
            "protected literal translation should stream progressive partials, got {:?}",
            lit_partials
        );
        assert!(lit_partials
            .iter()
            .all(|p| !p.text.contains('⟦') && !p.text.contains('⟧') && !p.text.contains("BFTL")));
        assert!(lit_partials.iter().any(|p| p.text.contains("`code`")));
        assert!(lit_res.text.contains("`code`") && !lit_res.text.contains("BFTL"));

        // 400 non-stream fallback
        let mut fb_partials = Vec::new();
        let fb_res = client
            .translate_incrementally(
                &RichText::plain("No stream"),
                "zh",
                None,
                None,
                None,
                IncrementalCallbacks {
                    on_partial: Some(&mut |p| fb_partials.push(p)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(fb_res.text, "你好");
        assert!(fb_partials.is_empty());
        let reqs = requested.lock().unwrap();
        let n = reqs.len();
        assert_eq!(reqs[n - 2]["stream"].as_bool(), Some(true));
        assert_eq!(reqs[n - 1]["stream"].as_bool(), Some(false));
        res
    } else {
        let client = LlamaCppBackend::new(&addr, None, true, 15).unwrap();
        client
            .translate_incrementally(
                &RichText::plain("# Hello\n\nHello"),
                "zh",
                None,
                None,
                None,
                IncrementalCallbacks {
                    on_partial: Some(&mut |p| {
                        partials.push(p);
                        let _ = vis_tx.send(());
                    }),
                    on_progress: None,
                    on_segment: Some(&mut |s, t| segments.push((s, t))),
                },
            )
            .unwrap()
    };

    assert_eq!(result, RichText::plain("# 你好\n\n你好"));
    assert_eq!(partials[0].text, "# 你");
    assert_eq!(partials.last().unwrap(), &result);
    assert_eq!(
        segments,
        vec![
            (RichText::plain("Hello"), RichText::plain("你好")),
            (RichText::plain("Hello"), RichText::plain("你好")),
        ]
    );

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}

#[test]
fn streaming_cloud_and_local_sse() {
    verify_streaming_transport(true);
    verify_streaming_transport(false);
}

#[test]
fn recursive_splitting_and_partial_wrappers() {
    struct SplittingBackend;
    impl TranslationEngine for SplittingBackend {
        fn complete_instruction(
            &self,
            _instruction: &str,
            _temperature: f32,
            _cancel: Option<&AtomicBool>,
            _on_partial: Option<&mut dyn FnMut(&str)>,
        ) -> Result<String, TranslationError> {
            unreachable!()
        }

        fn translate_rich(
            &self,
            content: &RichText,
            _target: &str,
            _glossary: Option<&Glossary>,
            _prompt_template: Option<&str>,
            _cancel: Option<&AtomicBool>,
            mut on_partial: Option<&mut dyn FnMut(RichText)>,
        ) -> Result<RichText, TranslationError> {
            if content.text.len() > 7 {
                if let Some(cb) = on_partial.as_mut() {
                    cb(RichText::plain("discarded"));
                }
                return Err(TranslationError::Limit("Split fixture".into()));
            }
            let out = RichText::plain(content.text.to_uppercase());
            if let Some(cb) = on_partial.as_mut() {
                cb(out.clone());
            }
            Ok(out)
        }
    }

    let mut partials = Vec::new();
    let mut segments = Vec::new();
    let result = SplittingBackend
        .translate_incrementally(
            &RichText::plain("# one two three"),
            "en",
            None,
            None,
            None,
            IncrementalCallbacks {
                on_partial: Some(&mut |p| partials.push(p)),
                on_progress: None,
                on_segment: Some(&mut |s, t| segments.push((s, t))),
            },
        )
        .unwrap();
    assert_eq!(result.text, "# ONE TWO THREE");
    assert_eq!(partials[0].text, "# discarded");
    assert_eq!(partials[1], RichText::plain(""));
    assert_eq!(partials.last().unwrap(), &result);
    assert!(segments.len() >= 2);
    assert!(segments.iter().all(|(_, t)| !t.text.contains("discarded")));
    let joined: Vec<&str> = segments.iter().map(|(_, t)| t.text.as_str()).collect();
    assert_eq!(joined.join(" "), "ONE TWO THREE");

    // PartialThrottler <think>...</think><answer>...</answer> wrapper suppression
    let out = std::cell::RefCell::new(Vec::<String>::new());
    {
        let mut collect = |s: &str| out.borrow_mut().push(s.to_string());
        let mut emit = PartialThrottler::new(Some(&mut collect));
        for token in [
            "<",
            "<think>",
            "<think>hidden reasoning",
            "<think>hidden reasoning</think><ans",
        ] {
            emit.push(token, true);
        }
        assert!(out.borrow().is_empty());
        emit.push("<think>hidden reasoning</think><answer>visible", true);
        emit.push("<think>hidden reasoning</think><answer>visible</ans", true);
        emit.push("<think>hidden reasoning</think><answer>visible</answer>", true);
    }
    assert_eq!(*out.borrow(), vec!["visible".to_string()]);
}

// ---------------------------------------------------------------------------
// 3. History, Rich Cache, Concurrency & Exports (probe_history_cache.py)
// ---------------------------------------------------------------------------

#[test]
fn history_retention_cache_concurrency_and_exports() {
    let tmp = TempDir::new("history");
    let db_path = tmp.0.join("history.sqlite3");
    let store = HistoryStore::open(Some(&db_path)).unwrap();

    let source = RichText::new("bold original", vec![StyleSpan::new(0, 4, InlineStyle::BOLD)]);
    let result = RichText::new(
        "加粗译文",
        vec![StyleSpan::new(0, 2, InlineStyle::BOLD.union(InlineStyle::UNDERLINE))],
    );
    let glossary = Glossary {
        entries: vec![GlossaryEntry {
            source: "original".into(),
            translation: "原文".into(),
            target: "zh".into(),
        }],
        protect_literals: true,
    };
    let identity = serde_json::json!({"backend": "local", "model": "test.gguf", "size": 10, "modified": 20});
    let key = cache_key(&source, "zh", &identity, None, Some(&glossary));
    assert_eq!(key, cache_key(&source, "zh", &identity, None, Some(&glossary)));

    let mut alt_glossary = glossary.clone();
    alt_glossary.protect_literals = false;
    let alt_keys = [cache_key(&RichText::plain(&source.text), "zh", &identity, None, Some(&glossary)),
        cache_key(&source, "en", &identity, None, Some(&glossary)),
        cache_key(
            &source,
            "zh",
            &serde_json::json!({"backend": "local", "model": "test.gguf", "size": 10, "modified": 21}),
            None,
            Some(&glossary),
        ),
        cache_key(
            &source,
            "zh",
            &serde_json::json!({"backend": "cloud", "model": "same", "endpoint": "https://one.test"}),
            None,
            Some(&glossary),
        ),
        cache_key(
            &source,
            "zh",
            &identity,
            Some("Translate {text} to {target_language}."),
            Some(&glossary),
        ),
        cache_key(&source, "zh", &identity, None, Some(&alt_glossary))];
    let mut uniq: HashSet<String> = alt_keys.iter().cloned().collect();
    uniq.insert(key.clone());
    assert_eq!(uniq.len(), alt_keys.len() + 1);

    let segments = vec![
        (source.slice_chars(0, 4), result.slice_chars(0, 2)),
        (source.slice_chars(4, 13), result.slice_chars(2, 4)),
    ];
    let id = store
        .record(&source, &result, "zh", "Test model", "translation", &segments)
        .unwrap()
        .unwrap();
    let rec = store.get(id).unwrap().unwrap();
    assert_eq!(rec.source, source);
    assert_eq!(rec.result, result);
    assert!(!rec.favourite);
    assert_eq!(rec.segments, segments);

    store.set_favourite(id, true).unwrap();
    assert!(store.search("", true, None, 100).unwrap()[0].favourite);
    assert_eq!(store.search("original", false, None, 100).unwrap().len(), 1);
    assert_eq!(store.search("译文", false, None, 100).unwrap().len(), 1);

    // SQLite LIKE wildcard escaping (% and _)
    store
        .record(
            &RichText::plain("100%_literal"),
            &RichText::plain("test"),
            "en",
            "Test",
            "translation",
            &[],
        )
        .unwrap();
    assert_eq!(store.search("%_", false, None, 100).unwrap().len(), 1);
    assert!(store.search("%nonexistent", false, None, 100).unwrap().is_empty());

    // Cache & reload parity
    store.cache_put(&key, &result, &segments).unwrap();
    let (got_res, got_segs) = store.cache_get_full(&key).unwrap().unwrap();
    assert_eq!(got_res, result);
    assert_eq!(got_segs, segments);

    let reopened = HistoryStore::open(Some(&db_path)).unwrap();
    assert_eq!(reopened.get(id).unwrap().unwrap().source, source);
    assert_eq!(reopened.cache_get_full(&key).unwrap().unwrap(), (result.clone(), segments.clone()));
    drop(reopened);
    drop(store);

    // Retention limit (MAX_HISTORY=5, MAX_CACHE=3) + favourite & vocab protection:
    // favourites and vocab cards (`word`/`word_card`) live outside the non-favourite
    // translation retention cap so >= MAX_HISTORY favourites never drop new translations.
    let bounded = HistoryStore::open_with_limits(Some(&db_path), 5, 3).unwrap();
    let vocab_id = bounded
        .record(
            &RichText::plain("ephemeral"),
            &RichText::plain("adj. 短暂的"),
            "zh",
            "Test",
            "word",
            &[],
        )
        .unwrap()
        .unwrap();
    for i in 0..10 {
        bounded
            .record(
                &RichText::plain(format!("source {i}")),
                &RichText::plain(format!("result {i}")),
                "zh",
                "Test",
                "translation",
                &[],
            )
            .unwrap();
    }
    let all_rows = bounded.search("", false, None, 100).unwrap();
    let non_fav_translations = all_rows
        .iter()
        .filter(|r| !r.favourite && r.kind != "word" && r.kind != "word_card")
        .count();
    assert_eq!(non_fav_translations, 5);
    assert!(bounded.get(id).unwrap().unwrap().favourite);
    assert!(bounded.get(vocab_id).unwrap().is_some());

    for i in 0..5 {
        bounded
            .cache_put(&format!("cache-{i}"), &RichText::plain(format!("text {i}")), &[])
            .unwrap();
    }
    assert!(bounded.cache_get_full("cache-0").unwrap().is_none());
    assert_eq!(bounded.cache_get_full("cache-4").unwrap().unwrap().0.text, "text 4");
    // Touch cache-2 so cache-3 becomes LRU
    assert_eq!(bounded.cache_get_full("cache-2").unwrap().unwrap().0.text, "text 2");
    bounded
        .cache_put("newest", &RichText::plain("newest"), &[])
        .unwrap();
    assert!(bounded.cache_get_full("cache-3").unwrap().is_none());

    for row in bounded.search("", false, None, 100).unwrap() {
        bounded.set_favourite(row.id, true).unwrap();
    }
    let fav_count_before = bounded.search("", true, None, 100).unwrap().len();
    assert!(fav_count_before >= 5);
    // Even with >= MAX_HISTORY favourites, new non-favourite translations are still retained
    let retained_id = bounded
        .record(
            &RichText::plain("still has room"),
            &RichText::plain("new result"),
            "en",
            "Test",
            "translation",
            &[],
        )
        .unwrap()
        .expect("new translation must be retained despite >= max_history favourites");
    assert_eq!(
        bounded.get(retained_id).unwrap().unwrap().source.text,
        "still has room"
    );
    assert_eq!(
        bounded.search("", false, None, 100).unwrap().len(),
        fav_count_before + 1
    );
    drop(bounded);

    // Concurrent multi-thread writes (6 threads x 6 = 36 records) + JSON & CSV export
    let store = Arc::new(HistoryStore::open(Some(&db_path)).unwrap());
    store.clear().unwrap();
    let mut handles = Vec::new();
    for t in 0..6 {
        let s = Arc::clone(&store);
        let r = result.clone();
        handles.push(thread::spawn(move || {
            let mut ids = Vec::new();
            for j in 0..6 {
                let idx = t * 6 + j;
                let rid = s
                    .record(
                        &RichText::plain(format!("=parallel {idx}")),
                        &r,
                        "zh",
                        "Thread",
                        "translation",
                        &[],
                    )
                    .unwrap()
                    .unwrap();
                ids.push(rid);
            }
            ids
        }));
    }
    let mut all_ids = Vec::new();
    for h in handles {
        all_ids.extend(h.join().unwrap());
    }
    let id_set: HashSet<i64> = all_ids.iter().copied().collect();
    let rows = store.search("", false, None, 100).unwrap();
    assert_eq!(id_set.len(), 36);
    assert_eq!(rows.len(), 36);

    store.set_favourite(all_ids[0], true).unwrap();
    let rows = store.search("", false, None, 100).unwrap();

    let json_path = tmp.0.join("export.json");
    export_records(&json_path, &rows).unwrap();
    let exported: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&json_path).unwrap()).unwrap();
    assert_eq!(
        exported[0]["result"]["spans"][0]["styles"],
        serde_json::json!(["bold", "underline"])
    );

    let csv_path = tmp.0.join("export.csv");
    export_records(&csv_path, &rows).unwrap();
    let csv_bytes = fs::read(&csv_path).unwrap();
    assert!(csv_bytes.starts_with(&[0xEF, 0xBB, 0xBF])); // UTF-8 BOM
    let csv_text = String::from_utf8(csv_bytes[3..].to_vec()).unwrap();
    assert!(csv_text.contains("原文"));
    assert!(csv_text.contains("'=parallel")); // Formula-injection neutralized!

    store.clear_cache().unwrap();
    assert!(store.cache_get_full("newest").unwrap().is_none());
    store.delete(all_ids[0]).unwrap();
    assert!(store.get(all_ids[0]).unwrap().is_none());
    store.clear().unwrap();
    assert!(store.search("", false, None, 100).unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// 4. Model Profiles & DPAPI Secrets (probe_model_profiles.py)
// ---------------------------------------------------------------------------

#[test]
fn model_profiles_dpapi_crud_and_ciphertext_preservation() {
    let tmp = TempDir::new("profiles");
    let path = tmp.0.join("profiles.json");
    let local = ModelSettings {
        model_path: Some(tmp.0.join("custom.gguf")),
        prompt_template: Some("Translate {text} to {target_language}.".into()),
        backend: "local".into(),
        cloud: CloudSettings::default(),
    };
    let store = ModelProfilesStore::new(
        local.clone(),
        "cpu".into(),
        Some(tmp.0.clone()),
        Some(path.clone()),
    );
    assert_eq!(store.current().settings, local);
    assert_eq!(store.current().inference_device, "cpu");
    assert!(!path.exists());

    store.commit(local.clone(), "cpu", None).unwrap();
    let mut cloud = local.clone();
    cloud.backend = "cloud".into();
    cloud.cloud = CloudSettings {
        base_url: "https://example.com/v1".into(),
        model: "example-model".into(),
        api_key: "test-key".into(),
        ..Default::default()
    };
    store.commit(cloud.clone(), "auto", Some("论文翻译")).unwrap();

    // API key must be DPAPI-encrypted (never plaintext on disk)
    let raw_text = fs::read_to_string(&path).unwrap();
    assert!(!raw_text.contains("test-key"));

    let reloaded = ModelProfilesStore::new(
        ModelSettings::default(),
        "auto".into(),
        Some(tmp.0.clone()),
        Some(path.clone()),
    );
    assert_eq!(reloaded.active_name(), "论文翻译");
    assert_eq!(reloaded.current().settings, cloud);
    assert_eq!(reloaded.get("默认配置").unwrap().settings, local);

    let before = fs::read(&path).unwrap();
    for invalid in ["", &"a".repeat(41), "line\nbreak", "\0"] {
        assert!(store.commit(local.clone(), "cpu", Some(invalid)).is_err());
    }
    let mut incomplete = cloud.clone();
    incomplete.cloud = CloudSettings::default();
    assert!(store.commit(incomplete, "auto", None).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);

    store.rename("技术资料").unwrap();
    store.commit(local.clone(), "cpu", Some("默认配置")).unwrap();
    store.delete("技术资料").unwrap();
    assert_eq!(store.names(), vec!["默认配置".to_string()]);
    assert!(store.delete("默认配置").is_err());

    // Key encrypted for another origin stays editable and ciphertext is preserved
    store.commit(cloud.clone(), "auto", Some("暂不可用")).unwrap();
    let mut data: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let last_idx = data["profiles"].as_array().unwrap().len() - 1;
    data["profiles"][last_idx]["cloud"]["base_url"] =
        serde_json::json!("https://other.example/v1");
    let encrypted = data["profiles"][last_idx]["cloud"]["api_key_dpapi"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(&path, serde_json::to_string(&data).unwrap()).unwrap();

    let damaged = ModelProfilesStore::new(
        ModelSettings::default(),
        "auto".into(),
        Some(tmp.0.clone()),
        Some(path.clone()),
    );
    assert!(damaged.current().settings.cloud.credential_unavailable);
    damaged.commit(local, "cpu", Some("默认配置")).unwrap();

    let snapshot: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        snapshot["profiles"][last_idx]["cloud"]["api_key_dpapi"]
            .as_str()
            .unwrap(),
        encrypted
    );
}

// ---------------------------------------------------------------------------
// 5. Platform, Clipboard CF_HTML, OCR BMP & Document Helpers
// ---------------------------------------------------------------------------

#[test]
fn platform_cf_html_ocr_bmp_hotkey_and_soft_lines() {
    // CF_HTML round-trip with bold + italic spans
    let rt = RichText::new(
        "Hello bold italic",
        vec![
            StyleSpan::new(6, 10, InlineStyle::BOLD),
            StyleSpan::new(11, 17, InlineStyle::ITALIC),
        ],
    );
    let encoded = encode_cf_html(&rt);
    let decoded = decode_cf_html(&encoded, "Hello bold italic");
    assert_eq!(decoded.text, "Hello bold italic");
    assert!(!decoded.spans.is_empty());

    // PDF soft-line wrapping merge
    let merged = merge_soft_lines("This is a wrapped-\nline sentence\nthat continues.\n\nNext para.");
    assert!(merged.contains("wrappedline sentence that continues."));
    assert!(merged.contains("\n\nNext para."));

    // CJK OCR spurious space cleanup (preserving English spacing)
    assert_eq!(strip_cjk_ocr_spaces("你 好 世 界 Hello world"), "你好世界 Hello world");

    // 8-bit grayscale BMP encoder validity
    let bmp = encode_grayscale_bmp(5, 3, &[128u8; 15]);
    assert_eq!(&bmp[0..2], b"BM");
    // 14 (file hdr) + 40 (info hdr) + 1024 (256-entry grayscale palette) + 3 * 8 (padded stride)
    assert_eq!(bmp.len(), 14 + 40 + 1024 + 24);

    // Hotkey parser validation
    let hk = Hotkey::parse("Ctrl+Alt+T").unwrap();
    assert_eq!(hk.label(), "Ctrl + Alt + T");
    assert!(Hotkey::parse("A").is_err()); // requires modifier
}

// ---------------------------------------------------------------------------
// 6. v2.1.0 Features: Glossary I/O, Tones, 4-Hotkey Recorder, Doc/SRT, Model Manager
// ---------------------------------------------------------------------------

#[test]
fn glossary_json_and_csv_import_export_roundtrip_and_edge_cases() {
    let tmp = TempDir::new("glossary-io");
    let mut g = Glossary {
        protect_literals: false,
        ..Default::default()
    };
    g.entries.push(GlossaryEntry {
        source: "OpenAI, Inc.".into(),
        translation: "开放人工智能".into(),
        target: "zh".into(),
    });
    g.entries.push(GlossaryEntry {
        source: "=FORMULA".into(),
        translation: "+PLUS".into(),
        target: String::new(),
    });

    // CSV export: UTF-8 BOM + formula-injection neutralization + quoting
    let csv_path = tmp.0.join("terms.csv");
    g.export_file(&csv_path).unwrap();
    let raw_csv = fs::read_to_string(&csv_path).unwrap();
    assert!(raw_csv.starts_with('\u{FEFF}'));
    assert!(raw_csv.contains("'=FORMULA"));
    assert!(raw_csv.contains("'+PLUS"));

    // CSV round-trip un-guards formula prefix transparently
    let rep_csv_rt = Glossary::import_file(&csv_path, &Glossary::default()).unwrap();
    assert_eq!(rep_csv_rt.added, 2);
    assert_eq!(rep_csv_rt.glossary.entries[1].source, "=FORMULA");
    assert_eq!(rep_csv_rt.glossary.entries[1].translation, "+PLUS");

    // JSON export & round-trip import
    let json_path = tmp.0.join("terms.json");
    g.export_file(&json_path).unwrap();
    let base = Glossary::default();
    assert!(base.protect_literals);
    let rep = Glossary::import_file(&json_path, &base).unwrap();
    assert_eq!(rep.added, 2);
    assert_eq!(rep.updated, 0);
    assert!(!rep.glossary.protect_literals);
    assert_eq!(rep.glossary.entries.len(), 2);

    // Re-importing bare JSON array preserves existing protect_literals, updates existing,
    // and skips intra-file duplicates & invalid empty sources
    let bare_path = tmp.0.join("bare.json");
    fs::write(
        &bare_path,
        r#"[
            {"source":"OpenAI, Inc.","translation":"OpenAI 公司","target":"zh"},
            {"source":"OpenAI, Inc.","translation":"重复条目应跳过","target":"zh"},
            {"source":"Rust","translation":"Rust 语言","target":"EN"},
            {"source":"","translation":"invalid","target":""}
        ]"#,
    )
    .unwrap();
    let rep2 = Glossary::import_file(&bare_path, &rep.glossary).unwrap();
    assert!(!rep2.glossary.protect_literals);
    assert_eq!(rep2.added, 1);
    assert_eq!(rep2.updated, 1);
    assert_eq!(rep2.skipped, 2);
    let updated = rep2
        .glossary
        .entries
        .iter()
        .find(|e| e.source == "OpenAI, Inc.")
        .unwrap();
    assert_eq!(updated.translation, "OpenAI 公司");
    let rust_entry = rep2
        .glossary
        .entries
        .iter()
        .find(|e| e.source == "Rust")
        .unwrap();
    assert_eq!(rust_entry.target, "en");

    // CSV import handles RFC-4180 quotes and canonical target codes
    let csv_in = tmp.0.join("in.csv");
    fs::write(
        &csv_in,
        "\u{FEFF}source,translation,target\r\n\"A, \"\"B\"\"\",\"甲, 乙\",ZH-HANT\r\n",
    )
    .unwrap();
    let rep3 = Glossary::import_file(&csv_in, &Glossary::default()).unwrap();
    assert_eq!(rep3.added, 1);
    assert_eq!(rep3.glossary.entries[0].source, "A, \"B\"");
    assert_eq!(rep3.glossary.entries[0].translation, "甲, 乙");
    assert_eq!(rep3.glossary.entries[0].target, "zh-Hant");

    // Cap enforcement at MAX_ENTRIES and >2MB rejection
    let mut rows = String::from("source,translation\n");
    for i in 0..(MAX_ENTRIES + 15) {
        rows.push_str(&format!("term_{i},译_{i}\n"));
    }
    let big_csv = tmp.0.join("many.csv");
    fs::write(&big_csv, rows).unwrap();
    let rep_cap = Glossary::import_file(&big_csv, &Glossary::default()).unwrap();
    assert_eq!(rep_cap.glossary.entries.len(), MAX_ENTRIES);
    assert_eq!(rep_cap.added, MAX_ENTRIES);
    assert_eq!(rep_cap.skipped, 15);

    let huge = tmp.0.join("huge.json");
    fs::write(&huge, vec![b' '; MAX_GLOSSARY_IMPORT_BYTES + 16]).unwrap();
    assert!(Glossary::import_file(&huge, &Glossary::default()).is_err());
}

#[test]
fn tone_presets_compose_prompts_and_preserve_v2_cache_compatibility() {
    assert_eq!(compose_effective_prompt(None, "standard"), None);
    assert_eq!(compose_effective_prompt(None, "unknown-tone"), None);
    assert_eq!(
        compose_effective_prompt(Some("Custom {target_language}: {text}"), "standard").as_deref(),
        Some("Custom {target_language}: {text}")
    );

    let acad = compose_effective_prompt(None, "academic").unwrap();
    let tech = compose_effective_prompt(None, "technical").unwrap();
    let conc = compose_effective_prompt(None, "concise").unwrap();
    assert!(acad.contains("{text}") && acad.contains("学术"));
    assert!(tech.contains("{text}") && tech.contains("技术"));
    assert!(conc.contains("{text}") && conc.contains("简洁"));
    assert_eq!(TranslationTone::from_code("ACADEMIC"), TranslationTone::Academic);

    let id = serde_json::json!({"backend": "local", "path": "m.gguf"});
    let rt = RichText::plain("Hello world");
    let k_std = cache_key(&rt, "zh", &id, None, None);
    let k_acad = cache_key(&rt, "zh", &id, Some(&acad), None);
    let k_tech = cache_key(&rt, "zh", &id, Some(&tech), None);
    assert_ne!(k_std, k_acad);
    assert_ne!(k_acad, k_tech);
}

#[test]
fn four_hotkeys_live_capture_and_legacy_config_compat() {
    // Live key capture validation
    assert!(Hotkey::from_live_key(true, true, false, false, 0x11).is_none()); // Ctrl alone
    assert!(Hotkey::from_live_key(false, false, false, false, b'R' as u32).is_none()); // no mod
    let live = Hotkey::from_live_key(true, true, false, false, b'R' as u32).unwrap();
    assert_eq!(live.label(), "Ctrl + Alt + R");
    let f5 = Hotkey::from_live_key(true, false, true, false, 0x74).unwrap();
    assert_eq!(f5.label(), "Ctrl + Shift + F5");

    // Duplicate detection across 4 hotkeys
    let mut inter = InteractionSettings::default();
    assert!(!inter.has_duplicate_hotkeys());
    inter.ocr_only = inter.replace_selection.clone();
    assert!(inter.has_duplicate_hotkeys());

    // Legacy 2-hotkey JSON loads cleanly with defaults for new hotkeys
    let tmp = TempDir::new("legacy-inter");
    let cfg = tmp.0.join("interaction.json");
    fs::write(
        &cfg,
        r#"{"selection":"Ctrl+Shift+T","screenshot":"Ctrl+Shift+O","shortcut_only":["Code.exe"]}"#,
    )
    .unwrap();
    let loaded = load_interaction_settings(Some(&cfg));
    assert_eq!(loaded.selection.label(), "Ctrl + Shift + T");
    assert_eq!(loaded.screenshot.label(), "Ctrl + Shift + O");
    assert_eq!(loaded.replace_selection.label(), "Ctrl + Alt + R");
    assert_eq!(loaded.ocr_only.label(), "Ctrl + Alt + S");
    assert!(loaded.shortcut_only.contains("code.exe"));

    save_interaction_settings(&loaded, Some(&cfg)).unwrap();
    let reloaded = load_interaction_settings(Some(&cfg));
    assert_eq!(reloaded.replace_selection.label(), "Ctrl + Alt + R");
    assert_eq!(reloaded.ocr_only.label(), "Ctrl + Alt + S");
}

struct MockDocEngine;
impl TranslationEngine for MockDocEngine {
    fn complete_instruction(
        &self,
        instruction: &str,
        _temperature: f32,
        _cancel: Option<&AtomicBool>,
        _on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        Ok(instruction.to_string())
    }

    fn translate_plain(
        &self,
        text: &str,
        target: &str,
        _prompt_template: Option<&str>,
        _glossary_block: &str,
        _cancel: Option<&AtomicBool>,
        _on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        Ok(format!("[{target}] {}", text.trim()))
    }
}

#[test]
fn document_and_subtitle_translation_pure_and_bilingual() {
    let tmp = TempDir::new("doc-translate");
    assert_eq!(DocFileFormat::from_path(&tmp.0.join("a.srt")).unwrap(), DocFileFormat::Srt);
    assert_eq!(DocFileFormat::from_path(&tmp.0.join("a.md")).unwrap(), DocFileFormat::Md);
    assert!(DocFileFormat::from_path(&tmp.0.join("a.pdf")).is_err());

    // SRT bilingual translation preserves indices & timestamps identically
    let srt_in = tmp.0.join("movie.srt");
    fs::write(
        &srt_in,
        "1\n00:00:01,000 --> 00:00:03,500\nHello world.\n\n2\n00:00:04,000 --> 00:00:06,000\nGood night!\n",
    )
    .unwrap();
    let srt_out = default_output_path(&srt_in, "zh", DocOutputMode::Bilingual);
    let mut progress_hits = Vec::new();
    let count = translate_document_file(
        &srt_in,
        &srt_out,
        DocOutputMode::Bilingual,
        &MockDocEngine,
        "zh",
        None,
        None,
        None,
        &mut |d, t| progress_hits.push((d, t)),
    )
    .unwrap();
    assert_eq!(count, 2);
    assert_eq!(progress_hits, vec![(1, 2), (2, 2)]);
    let cues = parse_srt(&fs::read_to_string(&srt_out).unwrap()).unwrap();
    assert_eq!(cues.len(), 2);
    assert_eq!(cues[0].timing, "00:00:01,000 --> 00:00:03,500");
    assert_eq!(cues[0].text, "Hello world.\n[zh] Hello world.");
    assert_eq!(cues[1].text, "Good night!\n[zh] Good night!");

    // Markdown pure translation preserves fenced code blocks untouched
    let md_in = tmp.0.join("guide.md");
    fs::write(
        &md_in,
        "# Welcome\n\n```rust\nlet x = 42;\n```\n\nEnd paragraph.\n",
    )
    .unwrap();
    let md_out = default_output_path(&md_in, "zh", DocOutputMode::TranslatedOnly);
    translate_document_file(
        &md_in,
        &md_out,
        DocOutputMode::TranslatedOnly,
        &MockDocEngine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap();
    let md_res = fs::read_to_string(&md_out).unwrap();
    assert!(md_res.contains("let x = 42;"));
    assert!(md_res.contains("[zh]"));
}

#[test]
fn streaming_sha256_and_resumable_model_download_with_range_and_verification() {
    // 1. Streaming SHA-256 matches one-shot sha256_hex across arbitrary chunk sizes
    let payload: Vec<u8> = (0..12_345usize).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
    let expected_hash = sha256_hex(&payload);
    let mut hasher = Sha256Hasher::new();
    for chunk in payload.chunks(777) {
        hasher.update(chunk);
    }
    assert_eq!(hasher.finalize_hex(), expected_hash);

    // 2. Local HTTP server supporting Range: bytes=N- (206 Partial Content)
    let payload_arc = Arc::new(payload.clone());
    let saw_range = Arc::new(AtomicBool::new(false));
    let saw_range_bg = Arc::clone(&saw_range);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let server = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let _ = conn.set_nonblocking(false);
                    let mut reader = BufReader::new(conn.try_clone().unwrap());
                    let mut req_line = String::new();
                    let _ = reader.read_line(&mut req_line);
                    let mut range_start: Option<usize> = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let t = line.trim();
                        if t.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = t.split_once(':') {
                            if k.eq_ignore_ascii_case("range") {
                                if let Some(rest) = v.trim().strip_prefix("bytes=") {
                                    if let Some(s) = rest.split('-').next() {
                                        range_start = s.parse().ok();
                                    }
                                }
                            }
                        }
                    }
                    if let Some(start) = range_start {
                        saw_range_bg.store(true, Ordering::Relaxed);
                        let slice = &payload_arc[start.min(payload_arc.len())..];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            slice.len()
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(slice);
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload_arc.len()
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(&payload_arc);
                    }
                    let _ = conn.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let tmp = TempDir::new("model-dl");
    let url = format!("http://127.0.0.1:{port}/test.gguf");
    let cancel = AtomicBool::new(false);

    // Pre-seed partial .part file to verify HTTP Range resume
    let part = tmp.0.join("test-model.gguf.part");
    fs::write(&part, &payload[..4096]).unwrap();

    let mut last_bytes = 0u64;
    let final_path = download_model_resumable_with_proxy(
        &url,
        "test-model.gguf",
        &tmp.0,
        Some(&expected_hash),
        ProxyMode::Direct,
        &cancel,
        &mut |d, _t| {
            assert!(d >= last_bytes);
            last_bytes = d;
        },
    )
    .unwrap();
    assert!(saw_range.load(Ordering::Relaxed), "expected HTTP Range resume request");
    assert_eq!(fs::read(&final_path).unwrap(), payload);
    assert!(!part.exists());

    // SHA-256 mismatch must fail and remove bad file
    let bad_dir = tmp.0.join("bad");
    assert!(download_model_resumable_with_proxy(
        &url,
        "test-model.gguf",
        &bad_dir,
        Some("0000000000000000000000000000000000000000000000000000000000000000"),
        ProxyMode::Direct,
        &cancel,
        &mut |_, _| {},
    )
    .is_err());
    assert!(!bad_dir.join("test-model.gguf").exists());

    // Formatting & scanner smoke
    assert_eq!(format_size_human(1536 * 1024 * 1024), "1.50 GB");
    let scanned = scan_local_models(&tmp.0);
    assert!(scanned.iter().all(|m| m.file_name.to_lowercase().ends_with(".gguf")));

    // WinRT OCR probe must execute cleanly without panicking
    let _ = winrt_ocr_available();

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
}

#[test]
fn selection_popup_first_show_and_cross_dpi_badge_size_stays_exact() {
    let _ui_guard = crate::lock_win32_ui();
    use bluefeather_translator::core::config::DisplaySettings;
    use bluefeather_translator::platform::theme::{all_monitors, monitor_at, scale_px, window_dpi};
    use bluefeather_translator::ui::palette::Palette;
    use bluefeather_translator::ui::popup::SelectionPopup;
    use std::ffi::c_void;
    use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC, HGDIOBJ,
    };
    use windows::Win32::UI::HiDpi::{
        SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, DispatchMessageW, GetClientRect, GetWindowRect, PeekMessageW, SendMessageW,
        TranslateMessage, MSG, PM_REMOVE, WM_DPICHANGED,
    };

    extern "system" {
        fn PrintWindow(hwnd: HWND, hdc: HDC, flags: u32) -> i32;
    }

    struct ThreadDpiGuard(DPI_AWARENESS_CONTEXT);
    impl Drop for ThreadDpiGuard {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                unsafe {
                    let _ = SetThreadDpiAwarenessContext(self.0);
                }
            }
        }
    }
    let _dpi_guard = ThreadDpiGuard(unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    });

    let pump_messages = || unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    };

    let measure = |hwnd: HWND| -> (i32, i32, i32, i32, u32) {
        let mut wr = RECT::default();
        let mut cr = RECT::default();
        unsafe {
            let _ = GetWindowRect(hwnd, &mut wr);
            let _ = GetClientRect(hwnd, &mut cr);
        }
        (
            wr.right - wr.left,
            wr.bottom - wr.top,
            cr.right - cr.left,
            cr.bottom - cr.top,
            window_dpi(hwnd),
        )
    };

    // Capture rendered badge via PrintWindow (invoking WM_PRINTCLIENT -> p.paint) and assert
    // the white Bluefeather quill glyph spans >50% of both width and height (verifies D2D 96-DPI
    // pixel alignment and guards against any 0.5x DPI-shrink inside the client buffer).
    let capture_feather_bbox = |hwnd: HWND, expected: i32, label: &str| -> (i32, i32, i32, i32) {
        unsafe {
            let mem_dc = CreateCompatibleDC(HDC::default());
            assert!(!mem_dc.0.is_null(), "{label}: CreateCompatibleDC failed");
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: expected,
                    biHeight: -expected,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .expect("CreateDIBSection");
            let old = SelectObject(mem_dc, HGDIOBJ(bmp.0));
            let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
            let ok = PrintWindow(hwnd, mem_dc, 0) != 0;
            assert!(ok, "{label}: PrintWindow failed");

            let px =
                std::slice::from_raw_parts(bits as *const u8, (expected * expected * 4) as usize);
            let mut min_x = expected;
            let mut max_x = -1i32;
            let mut min_y = expected;
            let mut max_y = -1i32;
            for y in 0..expected {
                for x in 0..expected {
                    let off = ((y * expected + x) * 4) as usize;
                    let b = px[off];
                    let g = px[off + 1];
                    let r = px[off + 2];
                    // Feather glyph pixels are bright off-white (#F7FAFF) vs cobalt background (#2157CF)
                    if r > 200 && g > 200 && b > 200 {
                        min_x = min_x.min(x);
                        max_x = max_x.max(x);
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                    }
                }
            }
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(mem_dc);

            assert!(
                max_x > min_x && max_y > min_y,
                "{label}: no rendered feather glyph pixels found in {expected}x{expected} badge"
            );
            let span_x = max_x - min_x + 1;
            let span_y = max_y - min_y + 1;
            assert!(
                span_x * 2 >= expected && span_y * 2 >= expected,
                "{label}: feather glyph undersized ({span_x}x{span_y} inside {expected}x{expected}, bbox=({min_x},{min_y})..=({max_x},{max_y}))"
            );
            (min_x, min_y, max_x, max_y)
        }
    };

    let monitors = all_monitors();
    assert!(!monitors.is_empty(), "expected at least one display monitor");
    let display = DisplaySettings::default(); // medium -> 36 logical px
    let palette = Palette::for_dark(false);

    // 1. Fresh SelectionPopup::create -> immediate 1st offer_badge vs 2nd offer_badge after dismiss
    //    on EVERY connected monitor (catches Primary 200% -> Secondary 100% WM_DPICHANGED shrink).
    for (idx, mon) in monitors.iter().enumerate() {
        let ax = (mon.work.left + mon.work.right) / 2;
        let ay = (mon.work.top + mon.work.bottom) / 2;
        let resolved = monitor_at(ax, ay);
        let expected = scale_px(display.button_px(), resolved.dpi);

        let popup = SelectionPopup::create(palette, display.clone(), |_| {}).expect("create popup");
        let hwnd = popup.hwnd();

        // VERY FIRST offer_badge immediately after create
        popup.offer_badge(RichText::plain("Hello"), 0, ax, ay);
        pump_messages();
        let first_m = measure(hwnd);
        assert_eq!(
            (first_m.0, first_m.1, first_m.2, first_m.3),
            (expected, expected, expected, expected),
            "1st badge size on monitor[{idx}] (dpi={}) mismatch: got {first_m:?}, expected {expected}x{expected}",
            resolved.dpi
        );
        let bbox_1st = capture_feather_bbox(hwnd, expected, &format!("mon[{idx}]-1st"));

        popup.dismiss();
        pump_messages();

        // SECOND offer_badge on the same monitor after dismiss
        popup.offer_badge(RichText::plain("World"), 0, ax, ay);
        pump_messages();
        let second_m = measure(hwnd);
        assert_eq!(
            (second_m.0, second_m.1, second_m.2, second_m.3),
            (expected, expected, expected, expected),
            "2nd badge size on monitor[{idx}] (dpi={}) mismatch: got {second_m:?}, expected {expected}x{expected}",
            resolved.dpi
        );
        let bbox_2nd = capture_feather_bbox(hwnd, expected, &format!("mon[{idx}]-2nd"));
        assert_eq!(
            bbox_1st, bbox_2nd,
            "1st vs 2nd rendered feather glyph bounding box diverged on monitor[{idx}] (dpi={})",
            resolved.dpi
        );

        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump_messages();
    }

    // 2. Cross-monitor transitions back & forth on one persistent popup (both with and without
    //    dismiss, across badge sizes AND card mode).
    if monitors.len() >= 2 {
        let popup = SelectionPopup::create(palette, display.clone(), |_| {}).expect("create popup");
        let hwnd = popup.hwnd();
        for (size_name, with_dismiss) in [("small", true), ("medium", false), ("large", true)] {
            let mut d = display.clone();
            d.button_size = size_name.into();
            popup.set_display(d.clone());
            for mon in monitors.iter().rev().chain(monitors.iter()) {
                let ax = (mon.work.left + mon.work.right) / 2;
                let ay = (mon.work.top + mon.work.bottom) / 2;
                let expected = scale_px(d.button_px(), mon.dpi);
                popup.offer_badge(RichText::plain("Cross"), 0, ax, ay);
                pump_messages();
                let m = measure(hwnd);
                assert_eq!(
                    (m.0, m.1, m.2, m.3),
                    (expected, expected, expected, expected),
                    "cross-monitor badge ({size_name}, dismiss={with_dismiss}) mismatch on dpi={}: got {m:?}",
                    mon.dpi
                );
                if with_dismiss {
                    popup.dismiss();
                    pump_messages();
                }
            }
        }
        // Card mode cross-monitor transitions must also preserve exact DPI-scaled width
        for mon in monitors.iter().rev().chain(monitors.iter()) {
            let ax = (mon.work.left + mon.work.right) / 2;
            let ay = (mon.work.top + mon.work.bottom) / 2;
            let expected_w = scale_px(bluefeather_translator::ui::popup::POPUP_CARD_BASE_W, mon.dpi)
                .min((mon.work.right - mon.work.left - scale_px(32, mon.dpi)).max(scale_px(280, mon.dpi)));
            popup.start_card(
                RichText::plain("Cross card"),
                0,
                ax,
                ay,
                "译文",
                "正在翻译…",
                false,
                true,
            );
            pump_messages();
            let m = measure(hwnd);
            assert_eq!(
                m.0, expected_w,
                "cross-monitor card width mismatch on dpi={}: got {}, expected {expected_w}",
                mon.dpi, m.0
            );
            popup.dismiss();
            pump_messages();
        }
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump_messages();
    }

    // 3. Synthetic WM_DPICHANGED test (covers single-monitor CI environments too):
    //    even if Windows sends WM_DPICHANGED with a half-sized stale suggested rect in Badge mode,
    //    the badge must recompute its exact scale_px(button_px(), new_dpi) size, never shrink to suggested!
    {
        let popup = SelectionPopup::create(palette, display.clone(), |_| {}).expect("create popup");
        let hwnd = popup.hwnd();
        let mon = monitors[0];
        let ax = (mon.work.left + mon.work.right) / 2;
        let ay = (mon.work.top + mon.work.bottom) / 2;
        popup.offer_badge(RichText::plain("Synth"), 0, ax, ay);
        pump_messages();

        let target_dpi: u32 = 96;
        let bogus_half_suggested = RECT {
            left: ax,
            top: ay,
            right: ax + 18,
            bottom: ay + 18,
        };
        let wp = WPARAM(((target_dpi as usize) << 16) | (target_dpi as usize));
        unsafe {
            SendMessageW(
                hwnd,
                WM_DPICHANGED,
                wp,
                LPARAM(&bogus_half_suggested as *const RECT as isize),
            );
        }
        pump_messages();
        let m = measure(hwnd);
        let expected_96 = scale_px(display.button_px(), target_dpi);
        popup.dismiss();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        pump_messages();
        assert_eq!(
            (m.0, m.1),
            (expected_96, expected_96),
            "synthetic WM_DPICHANGED with half-sized suggested rect shrunk badge to {}x{} instead of {}x{}",
            m.0,
            m.1,
            expected_96,
            expected_96
        );
    }
}

#[test]
fn manual_theme_override_and_recent_target_languages_mru_regression() {
    use bluefeather_translator::core::config::{
        load_preferences, recent_target_language_items, save_preferences, Preferences,
        MAX_RECENT_TARGET_LANGUAGES,
    };
    use bluefeather_translator::platform::theme::{
        is_effective_dark_mode, is_system_dark_mode, sync_app_theme_mode,
    };

    // 1. Manual Light/Dark override syncs process-wide effective theme and restores "system" cleanly.
    sync_app_theme_mode("dark");
    assert!(is_effective_dark_mode(), "expected dark mode when overridden to dark");

    sync_app_theme_mode("light");
    assert!(!is_effective_dark_mode(), "expected light mode when overridden to light");

    sync_app_theme_mode("system");
    assert_eq!(
        is_effective_dark_mode(),
        is_system_dark_mode(),
        "restoring system mode should match OS theme"
    );

    // 2. MRU target languages preserve recency order, dedup, ignore invalid codes, cap at 5, and roundtrip on disk.
    let mut prefs = Preferences::default();
    for code in ["en", "ja", "fr", "bogus-xx", "de", "ko", "es", "ja"] {
        prefs.record_recent_target_language(code);
    }
    assert_eq!(prefs.recent_target_languages.len(), MAX_RECENT_TARGET_LANGUAGES);
    assert_eq!(prefs.recent_target_languages, vec!["ja", "es", "ko", "de", "fr"]);

    let items = recent_target_language_items(&[
        "ru".into(),
        "invalid".into(),
        "ru".into(),
        "en".into(),
        "zh".into(),
    ]);
    let codes: Vec<&str> = items.iter().map(|&(c, _)| c).collect();
    assert_eq!(codes, vec!["ru", "en", "zh"]);

    let tmp = TempDir::new("recent-langs");
    let pref_path = tmp.0.join("preferences.json");
    save_preferences(&prefs, Some(&pref_path)).expect("save preferences");
    let reloaded = load_preferences(Some(&pref_path));
    assert_eq!(reloaded.recent_target_languages, vec!["ja", "es", "ko", "de", "fr"]);
}
