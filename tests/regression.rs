//! Comprehensive Rust regression test suite porting 100% of all 4 Python probe suites
//! (`probe_cloud_cumulative`, `probe_streaming_translation`, `probe_history_cache`,
//! `probe_model_profiles`) plus platform/document/glossary/OCR helper verification.

use bluefeather_translator::core::backend::{
    IncrementalCallbacks, PartialThrottler, TranslationEngine, TranslationError, MAX_RESPONSE_BYTES,
};
use bluefeather_translator::core::cloud::{
    read_chat_stream, CloudBackend, MAX_CUMULATIVE_STREAM_BYTES,
};
use bluefeather_translator::core::config::{CloudSettings, Hotkey, ModelProfilesStore, ModelSettings};
use bluefeather_translator::core::crypto::sha256_hex;
use bluefeather_translator::core::document::merge_soft_lines;
use bluefeather_translator::core::glossary::{Glossary, GlossaryEntry};
use bluefeather_translator::core::history::{cache_key, export_records, HistoryStore};
use bluefeather_translator::core::local_engine::LlamaCppBackend;
use bluefeather_translator::core::rich_text::{InlineStyle, RichText, StyleSpan};
use bluefeather_translator::platform::clipboard::{decode_cf_html, encode_cf_html};
use bluefeather_translator::platform::screenshot::{encode_grayscale_bmp, strip_cjk_ocr_spaces};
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
    let legacy_json = format!(
        r#"{{"glossary":null,"model":["cloud","https://example.com/v1","qwen-mt-plus"],"prompt":null,"source":{{"spans":[],"text":"Original"}},"target":"zh","version":1}}"#
    );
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
            assert_eq!(req["stream"].as_bool(), Some(false));
            let resp = br#"{"choices":[{"message":{"content":"<mtf1>\u4f60\u597d</mtf1>\u4e16\u754c"},"finish_reason":"stop"}]}"#;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp.len()
            );
            let _ = conn.write_all(hdr.as_bytes());
            let _ = conn.write_all(resp);
            return;
        }
        if instruction.contains("⟦BFTL1⟧") {
            assert_eq!(req["stream"].as_bool(), Some(false));
            let resp = serde_json::json!({"choices":[{"message":{"content":"你好 ⟦BFTL1⟧"},"finish_reason":"stop"}]}).to_string();
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp.len()
            );
            let _ = conn.write_all(hdr.as_bytes());
            let _ = conn.write_all(resp.as_bytes());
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

        // Rich style formatting (<mtf1>)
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
        assert!(fmt_partials.is_empty());
        assert_eq!(styled_res.text, "你好世界");
        assert!(!styled_res.spans.is_empty());

        // Glossary / literal code protection
        let gl = Glossary::default();
        let lit_res = client
            .translate_incrementally(
                &RichText::plain("Hello `code`"),
                "zh",
                Some(&gl),
                None,
                None,
                IncrementalCallbacks {
                    on_partial: Some(&mut |p| fmt_partials.push(p)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(fmt_partials.is_empty());
        assert!(lit_res.text.contains("`code`") && !lit_res.text.contains("BFTL"));

        // 400 non-stream fallback
        let fb_res = client
            .translate_incrementally(
                &RichText::plain("No stream"),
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
        assert_eq!(fb_res.text, "你好");
        assert!(fmt_partials.is_empty());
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
    let alt_keys = vec![
        cache_key(&RichText::plain(&source.text), "zh", &identity, None, Some(&glossary)),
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
        cache_key(&source, "zh", &identity, None, Some(&alt_glossary)),
    ];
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

    // Retention limit (MAX_HISTORY=5, MAX_CACHE=3) + favourite protection
    let bounded = HistoryStore::open_with_limits(Some(&db_path), 5, 3).unwrap();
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
    assert_eq!(bounded.search("", false, None, 100).unwrap().len(), 5);
    assert!(bounded.get(id).unwrap().unwrap().favourite);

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
    // All 5 slots are favourites -> new non-favourite record returns None
    assert!(bounded
        .record(
            &RichText::plain("no room"),
            &RichText::plain("new result"),
            "en",
            "Test",
            "translation",
            &[],
        )
        .unwrap()
        .is_none());
    assert_eq!(bounded.search("", false, None, 100).unwrap().len(), 5);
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
        credential_unavailable: false,
        protected_key: String::new(),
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
    let bmp = encode_grayscale_bmp(5, 3, &vec![128u8; 15]);
    assert_eq!(&bmp[0..2], b"BM");
    // 14 (file hdr) + 40 (info hdr) + 1024 (256-entry grayscale palette) + 3 * 8 (padded stride)
    assert_eq!(bmp.len(), 14 + 40 + 1024 + 24);

    // Hotkey parser validation
    let hk = Hotkey::parse("Ctrl+Alt+T").unwrap();
    assert_eq!(hk.label(), "Ctrl + Alt + T");
    assert!(Hotkey::parse("A").is_err()); // requires modifier
}
