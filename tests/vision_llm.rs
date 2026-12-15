//! Integration tests for Feature #1: Multimodal Vision-LLM direct screenshot translation.
//!
//! Covers BGRA -> PNG encoding (alpha compositing over white, area downscaling, IHDR &
//! WinRT round-trip decoding, base64 data URI), Vision-LLM model/mode detection matrix,
//! OpenAI-compatible multimodal SSE streaming payload structure, tone + glossary prompting,
//! cancellation, transient 429 & reasoning temperature retries, HTTP 400/422
//! `VisionUnsupported` fallback classification, and `TranslationBackend` / `TranslationEngine`
//! local-vs-cloud facade dispatch.

use bluefeather_translator::core::backend::{
    TranslationBackend, TranslationEngine, TranslationError, VisionMode,
};
use bluefeather_translator::core::cloud::{
    is_likely_vision_model, is_vision_unsupported_error, should_use_vision, CloudBackend,
    CloudClient, CloudClientPool,
};
use bluefeather_translator::core::config::{CloudSettings, ModelSettings};
use bluefeather_translator::core::crypto::base64_decode;
use bluefeather_translator::core::glossary::{Glossary, GlossaryEntry};
use bluefeather_translator::core::local_engine::LlamaCppBackend;
use bluefeather_translator::platform::screenshot::{
    composite_bgra_over_white_to_gray, crop_snapshots_bgra, decode_image_bytes_bgra,
    decode_image_file_bgra, encode_bgra_to_png_bytes, encode_png_data_uri, MonitorSnapshotBgra,
    DEFAULT_VISION_MAX_EDGE, PNG_SIGNATURE,
};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::RECT;

/// Parse big-endian `(width, height)` directly from a PNG's mandatory IHDR chunk.
fn parse_png_ihdr_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || !png.starts_with(&PNG_SIGNATURE) {
        return None;
    }
    if &png[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    Some((w, h))
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request(conn: &mut TcpStream) -> Option<RecordedRequest> {
    let mut reader = BufReader::new(conn.try_clone().ok()?);
    let mut first = String::new();
    if reader.read_line(&mut first).ok()? == 0 {
        return None;
    }
    let mut headers = HashMap::new();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let t = line.trim();
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':') {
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
    Some(RecordedRequest { headers, body })
}

fn write_http_response(conn: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = conn.write_all(hdr.as_bytes());
    let _ = conn.write_all(body);
    let _ = conn.flush();
}

// ---------------------------------------------------------------------------
// 1. BGRA -> PNG Encoding, Downscaling, Alpha Compositing, and Data URI
// ---------------------------------------------------------------------------

#[test]
fn bgra_to_png_encoding_header_roundtrip_downscaling_and_validation() {
    // 1. Straight-alpha 4x2 BGRA test pattern:
    //    row 0: opaque black, fully transparent black (-> white), 50% black (-> ~127), opaque white
    //    row 1: pure red (B=0,G=0,R=255,A=255 -> luma 76), pure green (-> 149), pure blue (-> 28), solid gray
    let bgra = vec![
        // Row 0
        0, 0, 0, 255,
        0, 0, 0, 0,
        0, 0, 0, 128,
        255, 255, 255, 255,
        // Row 1
        0, 0, 255, 255,
        0, 255, 0, 255,
        255, 0, 0, 255,
        120, 120, 120, 255,
    ];
    let png = encode_bgra_to_png_bytes(4, 2, &bgra, DEFAULT_VISION_MAX_EDGE)
        .expect("encode 4x2 BGRA to PNG");
    assert!(png.starts_with(&PNG_SIGNATURE), "missing PNG magic signature");
    assert_eq!(parse_png_ihdr_dimensions(&png), Some((4, 2)));

    // Write to a temporary PNG file and round-trip decode via `decode_image_file_bgra`
    let tmp_path = std::env::temp_dir().join(format!(
        "bluefeather-vision-test-{}.png",
        std::process::id()
    ));
    std::fs::write(&tmp_path, &png).expect("write temp PNG");
    let decoded = decode_image_file_bgra(&tmp_path);
    let _ = std::fs::remove_file(&tmp_path);
    let (w, h, dec_bgra) = decoded.expect("round-trip decode PNG via WinRT BitmapDecoder");
    assert_eq!((w, h), (4, 2));
    let gray = composite_bgra_over_white_to_gray(&dec_bgra, false);
    assert_eq!(gray[0], 0, "opaque black must stay 0");
    assert_eq!(gray[1], 255, "transparent pixel must composite over white");
    assert!(
        (gray[2] as i32 - 127).abs() <= 2,
        "50% alpha black should composite near 127, got {}",
        gray[2]
    );
    assert_eq!(gray[3], 255, "opaque white must stay 255");
    assert!((gray[4] as i32 - 76).abs() <= 2, "red luma got {}", gray[4]);
    assert!(
        (gray[5] as i32 - 149).abs() <= 2,
        "green luma got {}",
        gray[5]
    );
    assert!(
        (gray[6] as i32 - 28).abs() <= 2,
        "blue luma got {}",
        gray[6]
    );
    assert!(
        (gray[7] as i32 - 120).abs() <= 2,
        "gray luma got {}",
        gray[7]
    );

    // 2. Data URI helper + base64 round-trip
    let uri = encode_png_data_uri(&png);
    let b64 = uri
        .strip_prefix("data:image/png;base64,")
        .expect("expected data:image/png;base64, prefix");
    let decoded_png = base64_decode(b64).expect("valid base64 payload");
    assert_eq!(decoded_png, png);

    // 3. Downscale large landscape (2400x1200 -> 800x400) preserving aspect ratio
    let landscape = [30u8, 120, 210, 255].repeat(2400 * 1200);
    let scaled_land =
        encode_bgra_to_png_bytes(2400, 1200, &landscape, 800).expect("downscale landscape");
    assert!(scaled_land.starts_with(&PNG_SIGNATURE));
    assert_eq!(parse_png_ihdr_dimensions(&scaled_land), Some((800, 400)));
    let (lw, lh, lbgra) = decode_image_bytes_bgra(&scaled_land).expect("decode landscape PNG");
    assert_eq!((lw, lh), (800, 400));
    let lgray = composite_bgra_over_white_to_gray(&lbgra, false);
    let expected_luma = ((29u32 * 30 + 150 * 120 + 77 * 210) >> 8) as i32;
    assert!((lgray[0] as i32 - expected_luma).abs() <= 2);
    assert!((lgray[lgray.len() - 1] as i32 - expected_luma).abs() <= 2);

    // 4. Downscale portrait (900x1800 -> 300x600) preserving aspect ratio
    let portrait = [200u8, 60, 40, 255].repeat(900 * 1800);
    let scaled_port =
        encode_bgra_to_png_bytes(900, 1800, &portrait, 600).expect("downscale portrait");
    assert_eq!(parse_png_ihdr_dimensions(&scaled_port), Some((300, 600)));

    // 5. No upscaling when already <= max_edge, and max_edge == 0 disables scaling
    let small = [10u8, 20, 30, 255].repeat(120 * 80);
    let unchanged = encode_bgra_to_png_bytes(120, 80, &small, 1600).unwrap();
    assert_eq!(parse_png_ihdr_dimensions(&unchanged), Some((120, 80)));
    let unscaled = encode_bgra_to_png_bytes(120, 80, &small, 0).unwrap();
    assert_eq!(parse_png_ihdr_dimensions(&unscaled), Some((120, 80)));

    // 6. Reject invalid dimensions and mismatched buffer lengths
    assert!(encode_bgra_to_png_bytes(0, 10, &[], 1600).is_err());
    assert!(encode_bgra_to_png_bytes(10, 0, &[], 1600).is_err());
    assert!(encode_bgra_to_png_bytes(4, 4, &[0u8; 4 * 4 * 4 - 1], 1600).is_err());
    assert!(encode_bgra_to_png_bytes(4, 4, &[0u8; 4 * 4 * 4 + 4], 1600).is_err());

    // 7. Multi-monitor full-color BGRA crop normalizes GDI alpha=0 to opaque 255
    let m1 = MonitorSnapshotBgra {
        bounds: RECT {
            left: 0,
            top: 0,
            right: 2,
            bottom: 2,
        },
        width: 2,
        height: 2,
        gray: Vec::new(),
        bgra: [5u8, 15, 25, 0].repeat(4),
    };
    let m2 = MonitorSnapshotBgra {
        bounds: RECT {
            left: 2,
            top: 0,
            right: 4,
            bottom: 2,
        },
        width: 2,
        height: 2,
        gray: Vec::new(),
        bgra: [50u8, 60, 70, 0].repeat(4),
    };
    let (cw, ch, cbgra) = crop_snapshots_bgra(
        &[m1, m2],
        RECT {
            left: 1,
            top: 0,
            right: 3,
            bottom: 1,
        },
    )
    .expect("crop multi-monitor BGRA");
    assert_eq!((cw, ch), (2, 1));
    assert_eq!(cbgra, vec![5, 15, 25, 255, 50, 60, 70, 255]);
    assert!(crop_snapshots_bgra(
        &[],
        RECT {
            left: 0,
            top: 0,
            right: 10,
            bottom: 10
        }
    )
    .is_err());
}

// ---------------------------------------------------------------------------
// 2. Vision Model Detection & VisionMode Matrix
// ---------------------------------------------------------------------------

#[test]
fn vision_model_detection_and_mode_matrix() {
    assert_eq!(VisionMode::default(), VisionMode::Auto);
    assert_eq!(VisionMode::from_pref("auto"), VisionMode::Auto);
    assert_eq!(VisionMode::from_pref("always"), VisionMode::Always);
    assert_eq!(VisionMode::from_pref("off"), VisionMode::Off);
    assert_eq!(VisionMode::from_pref("  ALWAYS "), VisionMode::Always);
    assert_eq!(VisionMode::from_pref("invalid-value"), VisionMode::Auto);
    assert_eq!(VisionMode::Auto.as_pref(), "auto");
    assert_eq!(VisionMode::Always.as_pref(), "always");
    assert_eq!(VisionMode::Off.as_pref(), "off");
    assert!(!VisionMode::Auto.label().is_empty());
    assert!(!VisionMode::Always.label().is_empty());
    assert!(!VisionMode::Off.label().is_empty());

    let vision_models = [
        "gpt-4o",
        "gpt-4o-mini",
        "openai/gpt-4o-2024-11-20",
        "gpt-4.1",
        "gpt-4.1-mini",
        "gpt-4.1-nano",
        "gpt-5",
        "gpt-5-mini",
        "o1",
        "o1-2024-12-17",
        "o3",
        "o3-mini",
        "o4-mini",
        "qwen-vl",
        "qwen-vl-plus",
        "qwen-vl-max",
        "qwen2-vl-7b-instruct",
        "qwen2.5-vl-72b-instruct",
        "Pro/Qwen/Qwen2.5-VL-7B-Instruct",
        "qwen2.5vl:7b",
        "qwen3-vl-plus",
        "qwen3-vl-32b-instruct",
        "qvq-max",
        "qvq-72b-preview",
        "gemini-1.5-pro",
        "gemini-2.0-flash",
        "models/gemini-2.5-pro",
        "claude-3-5-sonnet-20241022",
        "claude-3.7-sonnet",
        "anthropic/claude-4-sonnet",
        "claude-sonnet-4-20250514",
        "claude-opus-4-6",
        "glm-4v",
        "glm-4v-plus",
        "glm-4.1v",
        "glm-4.1v-thinking",
        "glm-4.5v",
        "glm-4.6v",
        "kimi-k2.5",
        "moonshot/kimi-k2.5",
        "pixtral-12b-2409",
        "pixtral-large-latest",
        "llava",
        "llava:13b",
        "internvl2-8b",
        "internvl2.5-78b",
        "minicpm-v",
        "minicpm-v:8b",
        "llama-3.2-11b-vision-instruct",
        "llama3.2-vision:11b",
        "grok-2-vision-1212",
        "gpt-4-vision-preview",
        "vl-chat-7b",
        "deepseek-vl",
        "deepseek-vl2",
        "phi-4-multimodal-instruct",
    ];
    for model in vision_models {
        assert!(
            is_likely_vision_model(model),
            "expected `{model}` to be recognized as vision-capable"
        );
        assert!(should_use_vision(VisionMode::Auto, model));
        assert!(should_use_vision(VisionMode::Always, model));
        assert!(!should_use_vision(VisionMode::Off, model));
    }

    let text_only_models = [
        "",
        "   ",
        "qwen-mt-plus",
        "qwen-mt-turbo",
        "qwen-mt-flash",
        "deepseek-chat",
        "deepseek-r1",
        "deepseek-reasoner",
        "deepseek-v3",
        "gpt-3.5-turbo",
        "gpt-4",
        "gpt-4-0613",
        "qwen2.5-7b-instruct",
        "qwen2.5-72b-instruct",
        "qwen2.5:7b",
        "qwen3-32b",
        "qwq-32b",
        "glm-4",
        "glm-4-flash",
        "glm-4-plus",
        "glm-4.5",
        "glm-4.6",
        "kimi-k2",
        "moonshot-v1-8k",
        "claude-2.1",
        "llama-3.3-70b-versatile",
        "local-model",
        "gemini-embedding-001",
        "text-embedding-3-large",
        "whisper-1",
        "my-eval-model",
        "travel-chat",
        "o100-chat",
        "o365-assistant",
    ];
    for model in text_only_models {
        assert!(
            !is_likely_vision_model(model),
            "expected `{model}` to be rejected as text-only"
        );
        assert!(!should_use_vision(VisionMode::Auto, model));
        assert!(!should_use_vision(VisionMode::Off, model));
        if model.trim().is_empty() {
            assert!(!should_use_vision(VisionMode::Always, model));
        } else {
            assert!(should_use_vision(VisionMode::Always, model));
        }
    }
}

// ---------------------------------------------------------------------------
// 3. End-to-End Mock Loopback SSE Streaming, Payload Inspection & Retries
// ---------------------------------------------------------------------------

#[test]
fn vision_llm_e2e_sse_streaming_payload_structure_and_non_streaming() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let seen_bg = Arc::clone(&seen);
    let retry_hits = Arc::new(AtomicUsize::new(0));
    let retry_bg = Arc::clone(&retry_hits);

    // Server serves 5 requests:
    //  Req 1: SSE streaming vision request with tone + glossary -> streams 3 chunks + <think> + [DONE]
    //  Req 2: Non-streaming `translate_image` -> returns array-of-text-parts content JSON
    //  Req 3 & 4: Reasoning vision model (`o3`) rejects temperature on first hit -> retries without temperature
    //  Req 5: Transient HTTP 429 on first hit -> Req 6 succeeds
    let srv = thread::spawn(move || {
        for req_idx in 0..6 {
            let Ok((mut conn, _)) = listener.accept() else {
                break;
            };
            let Some(req) = read_http_request(&mut conn) else {
                continue;
            };
            let accept = req.headers.get("accept").cloned().unwrap_or_default();
            let json: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            seen_bg.lock().unwrap().push((accept, json.clone()));

            match req_idx {
                0 => {
                    // Progressive SSE streaming response
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nConnection: close\r\n\r\n";
                    let _ = conn.write_all(hdr.as_bytes());
                    let _ = conn.flush();

                    let frames = [
                        "data: {\"choices\":[{\"delta\":{\"content\":\"<think>ocr</think>\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"零拷贝\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"截屏\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"直译成功\"},\"finish_reason\":\"stop\"}]}\n\n",
                    ];
                    for frame in frames {
                        let _ = conn.write_all(frame.as_bytes());
                        let _ = conn.flush();
                        thread::sleep(Duration::from_millis(65));
                    }
                }
                1 => {
                    // Non-streaming multipart content array response
                    let ok = br#"{"choices":[{"message":{"content":[{"type":"text","text":"Direct "},{"type":"text","text":"translation"}]},"finish_reason":"stop"}]}"#;
                    write_http_response(&mut conn, "200 OK", "application/json", ok);
                }
                2 => {
                    // Reasoning model rejects `temperature`
                    let err = br#"{"error":{"message":"Unsupported value: 'temperature' does not support 0.2 with this model.","param":"temperature","code":"unsupported_value"}}"#;
                    write_http_response(&mut conn, "400 Bad Request", "application/json", err);
                }
                3 => {
                    // Retry without `temperature` succeeds
                    let sse = b"data: {\"choices\":[{\"delta\":{\"content\":\"o3-vision-ok\"},\"finish_reason\":\"stop\"}]}\n\n";
                    write_http_response(&mut conn, "200 OK", "text/event-stream", sse);
                }
                4 => {
                    // Transient HTTP 429
                    retry_bg.fetch_add(1, Ordering::Relaxed);
                    let err = br#"{"error":{"message":"Rate limit"},"retry_after":0}"#;
                    let hdr = format!(
                        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        err.len()
                    );
                    let _ = conn.write_all(hdr.as_bytes());
                    let _ = conn.write_all(err);
                    let _ = conn.flush();
                }
                _ => {
                    // Recovery after 429
                    let sse = b"data: {\"choices\":[{\"delta\":{\"content\":\"after-429-ok\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";
                    write_http_response(&mut conn, "200 OK", "text/event-stream", sse);
                }
            }
        }
    });

    // Encode a real 16x12 BGRA image into valid PNG bytes
    let bgra = [20u8, 100, 220, 255].repeat(16 * 12);
    let png = encode_bgra_to_png_bytes(16, 12, &bgra, DEFAULT_VISION_MAX_EDGE).unwrap();
    let expected_uri = encode_png_data_uri(&png);

    let glossary = Glossary {
        entries: vec![
            GlossaryEntry {
                source: "Zero-Copy".into(),
                translation: "零拷贝".into(),
                target: "zh".into(),
            },
            GlossaryEntry {
                source: "Bluefeather".into(),
                translation: String::new(),
                target: String::new(),
            },
        ],
        protect_literals: true,
    };

    let base_url = format!("http://127.0.0.1:{port}/v1");
    let pool = CloudClientPool::new();
    let client: CloudClient = pool.backend(&base_url, "gpt-4o-mini", "sk-test", 15).unwrap();
    assert_eq!(client.model(), "gpt-4o-mini");
    assert!(client.supports_vision(VisionMode::Auto));

    // 1. Streaming SSE vision translation via CloudClient
    let mut partials: Vec<String> = Vec::new();
    let streamed = client
        .stream_translate_image(
            &png,
            "zh",
            Some("technical"),
            Some(&glossary),
            None,
            Some(&mut |p| partials.push(p.to_string())),
        )
        .expect("streaming vision translation should succeed");
    assert_eq!(streamed, "零拷贝截屏直译成功");
    assert!(
        partials.len() >= 2,
        "expected multiple progressive streaming chunks, got: {partials:?}"
    );
    assert_eq!(partials.last().map(String::as_str), Some("零拷贝截屏直译成功"));
    assert!(
        partials.iter().all(|p| !p.contains("<think>")),
        "streaming partials must strip <think> wrappers: {partials:?}"
    );

    // 2. Non-streaming `translate_image`
    let non_stream = client
        .translate_image(&png, "en", None, None, None)
        .expect("non-streaming translate_image should succeed");
    assert_eq!(non_stream, "Direct translation");

    // 3. Reasoning model (`o3`) retries without `temperature` on HTTP 400
    let o3_client = pool.backend(&base_url, "o3", "", 15).unwrap();
    let o3_res = o3_client
        .stream_translate_image(&png, "auto", None, None, None, None)
        .expect("o3 vision should recover after omitting temperature");
    assert_eq!(o3_res, "o3-vision-ok");

    // 4. Transient HTTP 429 retries and recovers
    let retry_res = client
        .stream_translate_image(&png, "zh", None, None, None, None)
        .expect("429 should retry and succeed");
    assert_eq!(retry_res, "after-429-ok");
    assert_eq!(retry_hits.load(Ordering::Relaxed), 1);

    let _ = srv.join();

    // Verify exact captured HTTP wire payloads
    let reqs = seen.lock().unwrap();
    assert_eq!(reqs.len(), 6);

    // Request 0: streaming multimodal JSON payload
    assert_eq!(reqs[0].0.to_ascii_lowercase(), "text/event-stream");
    let p0 = &reqs[0].1;
    assert_eq!(p0["model"], "gpt-4o-mini");
    assert_eq!(p0["stream"], true);
    assert_eq!(p0["messages"][0]["role"], "system");
    let sys_prompt = p0["messages"][0]["content"].as_str().unwrap();
    assert!(sys_prompt.contains("简体中文"));
    assert!(sys_prompt.contains("技术文档"));
    assert!(sys_prompt.contains("Zero-Copy"));
    assert!(sys_prompt.contains("零拷贝"));
    assert!(sys_prompt.contains("Bluefeather"));
    assert_eq!(p0["messages"][1]["role"], "user");
    assert_eq!(p0["messages"][1]["content"][0]["type"], "text");
    assert!(p0["messages"][1]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("简体中文"));
    assert_eq!(p0["messages"][1]["content"][1]["type"], "image_url");
    assert_eq!(p0["messages"][1]["content"][1]["image_url"]["detail"], "auto");
    let sent_uri = p0["messages"][1]["content"][1]["image_url"]["url"]
        .as_str()
        .unwrap();
    assert_eq!(sent_uri, expected_uri);
    let sent_png = base64_decode(sent_uri.strip_prefix("data:image/png;base64,").unwrap()).unwrap();
    assert_eq!(sent_png, png);

    // Request 1: non-streaming request
    assert_eq!(reqs[1].0.to_ascii_lowercase(), "application/json");
    assert_eq!(reqs[1].1["stream"], false);

    // Requests 2 & 3: reasoning temperature retry omitted `temperature` on retry
    assert!(reqs[2].1.get("temperature").is_some());
    assert!(reqs[3].1.get("temperature").is_none());
}

// ---------------------------------------------------------------------------
// 4. Streaming Cancellation
// ---------------------------------------------------------------------------

#[test]
fn vision_llm_streaming_cancellation_aborts_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let release_srv = Arc::new(AtomicBool::new(false));
    let release_bg = Arc::clone(&release_srv);

    let srv = thread::spawn(move || {
        if let Ok((mut conn, _)) = listener.accept() {
            let _ = read_http_request(&mut conn);
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = conn.write_all(hdr.as_bytes());
            let first_chunk =
                "data: {\"choices\":[{\"delta\":{\"content\":\"正在\"},\"finish_reason\":null}]}\n\n";
            let _ = conn.write_all(first_chunk.as_bytes());
            let _ = conn.flush();
            while !release_bg.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
            }
        }
    });

    let png = encode_bgra_to_png_bytes(4, 4, &[255u8; 4 * 4 * 4], 1600).unwrap();
    let client = CloudBackend::new(&format!("http://127.0.0.1:{port}/v1"), "gpt-4o", "", 30).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_in_cb = Arc::clone(&cancel);

    let started = Instant::now();
    let mut saw_first = false;
    let res = client.stream_translate_image(
        &png,
        "zh",
        None,
        None,
        Some(&cancel),
        Some(&mut |partial| {
            if partial.contains("正在") {
                saw_first = true;
                cancel_in_cb.store(true, Ordering::Relaxed);
            }
        }),
    );
    let elapsed = started.elapsed();

    release_srv.store(true, Ordering::Relaxed);
    let _ = srv.join();

    assert!(saw_first, "expected to observe first SSE chunk before cancellation");
    assert!(
        matches!(res, Err(TranslationError::Cancelled)),
        "expected Cancelled, got: {res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "cancellation took too long: {elapsed:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. HTTP 400 / 422 VisionUnsupported Classification (Zero Wasted Retries)
// ---------------------------------------------------------------------------

#[test]
fn vision_llm_http_400_and_422_classify_vision_unsupported_for_ocr_fallback() {
    let cases: &[(&str, &str, &[u8])] = &[
        (
            "400 Bad Request",
            "application/json",
            br#"{"error":{"message":"Invalid content type. image_url is only supported by certain models.","type":"invalid_request_error","param":"messages","code":"invalid_value"}}"#,
        ),
        (
            "422 Unprocessable Entity",
            "application/json",
            br#"{"error":{"message":"Failed to deserialize the JSON body into the target type: messages[1]: data did not match any variant of untagged enum ChatCompletionRequestContent"}}"#,
        ),
        (
            "400 Bad Request",
            "application/json",
            "{\"error\":{\"message\":\"当前模型不支持多模态图片输入\"}}".as_bytes(),
        ),
        (
            "400 Bad Request",
            "text/plain",
            b"this model does not support vision",
        ),
        (
            "401 Unauthorized",
            "application/json",
            br#"{"error":{"message":"Incorrect API key provided","code":"invalid_api_key"}}"#,
        ),
    ];

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hit_count = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hit_count);

    let srv_cases: Vec<(String, String, Vec<u8>)> = cases
        .iter()
        .map(|(s, ct, b)| ((*s).to_string(), (*ct).to_string(), b.to_vec()))
        .collect();
    let srv = thread::spawn(move || {
        for (status, ct, body) in srv_cases {
            let Ok((mut conn, _)) = listener.accept() else {
                break;
            };
            let _ = read_http_request(&mut conn);
            hits_bg.fetch_add(1, Ordering::Relaxed);
            write_http_response(&mut conn, &status, &ct, &body);
        }
    });

    let png = encode_bgra_to_png_bytes(4, 4, &[200u8; 4 * 4 * 4], 1600).unwrap();
    let client =
        CloudBackend::new(&format!("http://127.0.0.1:{port}/v1"), "deepseek-chat", "", 15).unwrap();

    // First 4 cases MUST classify directly as VisionUnsupported on the first request (no stream=false retry!)
    for idx in 0..4 {
        let err = client
            .stream_translate_image(&png, "zh", None, None, None, None)
            .unwrap_err();
        assert!(
            err.is_vision_unsupported(),
            "case {idx}: expected VisionUnsupported, got: {err:?}"
        );
        assert!(matches!(err, TranslationError::VisionUnsupported(_)));
    }

    // 5th case (HTTP 401 auth failure) MUST remain TranslationError::Other (not VisionUnsupported!)
    let auth_err = client
        .stream_translate_image(&png, "zh", None, None, None, None)
        .unwrap_err();
    assert!(
        !auth_err.is_vision_unsupported(),
        "HTTP 401 must not be classified as VisionUnsupported: {auth_err:?}"
    );
    assert!(matches!(auth_err, TranslationError::Other(_)));

    let _ = srv.join();
    assert_eq!(
        hit_count.load(Ordering::Relaxed),
        5,
        "VisionUnsupported must NOT trigger an extra stream=false retry"
    );

    // Direct classifier sanity checks
    assert!(is_vision_unsupported_error(
        Some("unsupported_content_type"),
        None,
        None
    ));
    assert!(!is_vision_unsupported_error(
        Some("invalid_request_error"),
        None,
        Some("Malformed JSON syntax")
    ));
}

// ---------------------------------------------------------------------------
// 6. Backend Facade (`TranslationBackend` & `TranslationEngine`) Dispatch
// ---------------------------------------------------------------------------

#[test]
fn backend_facade_supports_vision_and_local_engine_fallback() {
    let pool = CloudClientPool::new();
    let png = encode_bgra_to_png_bytes(4, 4, &[128u8; 4 * 4 * 4], 1600).unwrap();

    // 1. Local GGUF profile -> supports_vision is ALWAYS false, stream_translate_image -> VisionUnsupported
    let local_settings = ModelSettings {
        backend: "local".into(),
        ..Default::default()
    };
    let local_facade = TranslationBackend::new(&local_settings, &pool);
    assert!(!local_facade.supports_vision(VisionMode::Auto));
    assert!(!local_facade.supports_vision(VisionMode::Always));
    assert!(!local_facade.supports_vision(VisionMode::Off));
    let local_err = local_facade
        .stream_translate_image(VisionMode::Always, &png, "zh", None, None, None, None)
        .unwrap_err();
    assert!(local_err.is_vision_unsupported());

    // 2. LlamaCppBackend via `&dyn TranslationEngine` also reports false / VisionUnsupported
    let llama = LlamaCppBackend::new("http://127.0.0.1:18080", None, true, 10).unwrap();
    let local_dyn: &dyn TranslationEngine = &llama;
    assert!(!local_dyn.supports_vision(VisionMode::Auto));
    assert!(!local_dyn.supports_vision(VisionMode::Always));
    assert!(local_dyn
        .stream_translate_image(&png, "zh", None, None, None, None)
        .unwrap_err()
        .is_vision_unsupported());

    // 3. Cloud profile with text-only model (`deepseek-chat`)
    let text_cloud = ModelSettings {
        backend: "cloud".into(),
        cloud: CloudSettings {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "deepseek-chat".into(),
            api_key: String::new(),
            credential_unavailable: false,
            protected_key: String::new(),
        },
        ..Default::default()
    };
    let text_facade = TranslationBackend::new(&text_cloud, &pool);
    assert!(!text_facade.supports_vision(VisionMode::Auto));
    assert!(text_facade.supports_vision(VisionMode::Always));
    assert!(!text_facade.supports_vision(VisionMode::Off));
    // Under Auto, text-only model returns VisionUnsupported immediately without hitting the network
    let auto_err = text_facade
        .stream_translate_image(VisionMode::Auto, &png, "zh", None, None, None, None)
        .unwrap_err();
    assert!(auto_err.is_vision_unsupported());

    // 4. Cloud profile with unavailable DPAPI credentials -> supports_vision is false
    let bad_cred_cloud = ModelSettings {
        backend: "cloud".into(),
        cloud: CloudSettings {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o".into(),
            api_key: String::new(),
            credential_unavailable: true,
            protected_key: String::new(),
        },
        ..Default::default()
    };
    assert!(!TranslationBackend::new(&bad_cred_cloud, &pool).supports_vision(VisionMode::Always));

    // 5. Cloud profile with Vision-LLM model delegates through CloudClientPool & succeeds E2E
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((mut conn, _)) = listener.accept() {
                let _ = read_http_request(&mut conn);
                let sse = b"data: {\"choices\":[{\"delta\":{\"content\":\"Facade OK\"},\"finish_reason\":\"stop\"}]}\n\n";
                write_http_response(&mut conn, "200 OK", "text/event-stream", sse);
            }
        }
    });

    let vision_cloud = ModelSettings {
        backend: "cloud".into(),
        cloud: CloudSettings {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            model: "qwen2.5-vl-72b-instruct".into(),
            api_key: String::new(),
            credential_unavailable: false,
            protected_key: String::new(),
        },
        ..Default::default()
    };
    let vision_facade = TranslationBackend::new(&vision_cloud, &pool).with_timeout_secs(15);
    assert!(vision_facade.supports_vision(VisionMode::Auto));
    assert!(vision_facade.supports_vision(VisionMode::Always));
    assert!(!vision_facade.supports_vision(VisionMode::Off));

    // Mode::Off returns VisionUnsupported cleanly without hitting server
    assert!(vision_facade
        .stream_translate_image(VisionMode::Off, &png, "en", None, None, None, None)
        .unwrap_err()
        .is_vision_unsupported());

    // Mode::Auto streams through CloudClientPool
    let mut partial = String::new();
    let res = vision_facade
        .stream_translate_image(
            VisionMode::Auto,
            &png,
            "en",
            None,
            None,
            None,
            Some(&mut |p| partial = p.to_string()),
        )
        .expect("vision facade streaming should succeed");
    assert_eq!(res, "Facade OK");
    assert_eq!(partial, "Facade OK");

    // Also verify `&dyn TranslationEngine` dispatch on CloudBackend
    let cb = pool
        .backend(&vision_cloud.cloud.base_url, "qwen2.5-vl-72b-instruct", "", 15)
        .unwrap();
    let dyn_engine: &dyn TranslationEngine = &cb;
    assert!(dyn_engine.supports_vision(VisionMode::Auto));
    let dyn_res = dyn_engine
        .stream_translate_image(&png, "en", None, None, None, None)
        .expect("dyn TranslationEngine vision streaming should succeed");
    assert_eq!(dyn_res, "Facade OK");

    let _ = srv.join();
}
