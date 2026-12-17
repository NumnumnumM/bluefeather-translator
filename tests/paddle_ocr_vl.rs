//! Integration tests for offline formula/document OCR via `PaddleOCR-VL-1.8` GGUF (`llama.cpp` + `mtmd`):
//! - 2-file paired GGUF + mmproj resumable download with SHA-256 & GGUF magic verification
//! - `scan_local_models` exclusion of OCR / mmproj GGUF files
//! - Official `PaddleOCR-VL-1.8` image-first multimodal JSON payload & task prompts
//! - Loopback `llama-server` endpoint client with Bearer auth, LaTeX normalization & cancellation
//! - Automatic LaTeX formula placeholder protection in `glossary.rs` (preserving currency untouched)
//! - `Preferences::ocr_engine = "paddle_vl"` persistence roundtrip.

use bluefeather_translator::core::config::{load_preferences, save_preferences, Preferences};
use bluefeather_translator::core::crypto::sha256_hex;
use bluefeather_translator::core::glossary::{protect_literals, Glossary};
use bluefeather_translator::core::local_ocr_engine::{
    build_paddle_ocr_request_json, call_local_ocr_endpoint, clean_paddle_ocr_output,
    LocalOcrTask,
};
use bluefeather_translator::core::model_manager::{
    download_local_ocr_model_with_proxy, inspect_local_ocr_model_in_dir, scan_local_models,
    LocalOcrModelSpec, PADDLE_OCR_VL_SPEC,
};
use bluefeather_translator::core::rich_text::RichText;
use bluefeather_translator::platform::winhttp::ProxyMode;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let d = std::env::temp_dir().join(format!("bf-paddle-vl-{tag}-{}-{nanos}", std::process::id()));
    let _ = fs::create_dir_all(&d);
    d
}

#[test]
fn paddle_ocr_vl_spec_has_verified_modelscope_urls_and_sha256() {
    assert_eq!(PADDLE_OCR_VL_SPEC.id, "paddleocr-vl-1.8");
    assert!(PADDLE_OCR_VL_SPEC.model_url.starts_with("https://modelscope.cn/"));
    assert!(PADDLE_OCR_VL_SPEC.mmproj_url.starts_with("https://modelscope.cn/"));
    assert_eq!(PADDLE_OCR_VL_SPEC.model_sha256.len(), 64);
    assert_eq!(PADDLE_OCR_VL_SPEC.mmproj_sha256.len(), 64);
    assert!(PADDLE_OCR_VL_SPEC.total_size_bytes() > 1_500_000_000);
}

#[test]
fn two_file_ocr_model_download_verifies_gguf_sha256_and_skips_in_translation_scan() {
    let make_gguf = |tensors: u64, kvs: u64, fill: u8, payload_len: usize| -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + payload_len);
        out.extend_from_slice(b"GGUF");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&tensors.to_le_bytes());
        out.extend_from_slice(&kvs.to_le_bytes());
        out.resize(24 + payload_len, fill);
        out
    };
    let model_bytes = make_gguf(128, 32, 0xAB, 4096);
    let mmproj_bytes = make_gguf(64, 16, 0xCD, 2048);

    let model_sha: &'static str = Box::leak(sha256_hex(&model_bytes).into_boxed_str());
    let mmproj_sha: &'static str = Box::leak(sha256_hex(&mmproj_bytes).into_boxed_str());

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock model server");
    let port = listener.local_addr().unwrap().port();
    let m_srv = model_bytes.clone();
    let p_srv = mmproj_bytes.clone();
    let srv = thread::spawn(move || {
        for _ in 0..2 {
            let Ok((mut s, _)) = listener.accept() else {
                break;
            };
            let mut req_buf = [0u8; 4096];
            let n = s.read(&mut req_buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&req_buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let payload = if path.ends_with("model.gguf") {
                Some(&m_srv)
            } else if path.ends_with("mmproj.gguf") {
                Some(&p_srv)
            } else {
                None
            };
            if let Some(body) = payload {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(body);
            } else {
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
            let _ = s.flush();
        }
    });

    let model_url: &'static str =
        Box::leak(format!("http://127.0.0.1:{port}/model.gguf").into_boxed_str());
    let mmproj_url: &'static str =
        Box::leak(format!("http://127.0.0.1:{port}/mmproj.gguf").into_boxed_str());
    let spec = LocalOcrModelSpec {
        id: "test-paddle-vl",
        display_name: "Test",
        description: "Test",
        model_file: "PaddleOCR-VL-1.8-GGUF.gguf",
        model_size_bytes: model_bytes.len() as u64,
        model_url,
        model_sha256: model_sha,
        mmproj_file: "PaddleOCR-VL-1.8-GGUF-mmproj.gguf",
        mmproj_size_bytes: mmproj_bytes.len() as u64,
        mmproj_url,
        mmproj_sha256: mmproj_sha,
    };

    let dir = temp_dir("dl2");
    assert!(!inspect_local_ocr_model_in_dir(&dir, &spec).installed);

    let cancel = AtomicBool::new(false);
    let mut progress_samples = Vec::new();
    let (mp, pp) = download_local_ocr_model_with_proxy(
        &dir,
        &spec,
        ProxyMode::Direct,
        &cancel,
        &mut |dl, tot| progress_samples.push((dl, tot)),
    )
    .expect("2-file OCR model download must succeed");
    let _ = srv.join();

    assert_eq!(fs::read(&mp).unwrap(), model_bytes);
    assert_eq!(fs::read(&pp).unwrap(), mmproj_bytes);
    let status = inspect_local_ocr_model_in_dir(&dir, &spec);
    assert!(status.installed);
    assert_eq!(
        status.total_size_bytes,
        (model_bytes.len() + mmproj_bytes.len()) as u64
    );
    assert!(
        progress_samples
            .last()
            .is_some_and(|&(dl, tot)| dl == status.total_size_bytes && tot == status.total_size_bytes)
    );

    // Ensure PaddleOCR-VL and mmproj files are never exposed as translation models if placed in model/
    let fake_app = temp_dir("scan-filter");
    let fake_model_dir = fake_app.join("model");
    fs::create_dir_all(&fake_model_dir).unwrap();
    fs::write(fake_model_dir.join("PaddleOCR-VL-1.8-GGUF.gguf"), &model_bytes).unwrap();
    fs::write(
        fake_model_dir.join("PaddleOCR-VL-1.8-GGUF-mmproj.gguf"),
        &mmproj_bytes,
    )
    .unwrap();
    fs::write(fake_model_dir.join("Hy-MT2-1.8B-Q4_K_M.gguf"), &model_bytes).unwrap();
    let scanned = scan_local_models(&fake_app);
    assert!(
        !scanned
            .iter()
            .any(|m| m.file_name.to_ascii_lowercase().contains("paddleocr")
                || m.file_name.to_ascii_lowercase().contains("mmproj")),
        "OCR / mmproj files must be excluded from translation model scan: {scanned:?}"
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&fake_app);
}

#[test]
fn paddle_ocr_request_json_uses_official_image_first_layout_and_task_prompts() {
    let fake_png = b"\x89PNG\r\n\x1a\nPAYLOAD";
    for (task, expected_prompt) in [
        (LocalOcrTask::Ocr, "OCR:"),
        (LocalOcrTask::Formula, "Formula Recognition:"),
    ] {
        let bytes = build_paddle_ocr_request_json(fake_png, task);
        let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(val["temperature"].as_f64(), Some(0.0));
        assert_eq!(val["stream"].as_bool(), Some(false));
        let content = val["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"].as_str(), Some("image_url"));
        assert!(content[0]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        assert_eq!(content[1]["type"].as_str(), Some("text"));
        assert_eq!(content[1]["text"].as_str(), Some(expected_prompt));
    }
}

#[test]
fn local_ocr_endpoint_client_verifies_auth_normalizes_latex_and_blocks_remote_hosts() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock llama-server");
    let port = listener.local_addr().unwrap().port();
    let srv = thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let mut raw = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            loop {
                let n = s.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&tmp[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr_end = pos + 4;
                        let hdr_str = String::from_utf8_lossy(&raw[..hdr_end]);
                        let cl = hdr_str
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(hdr_end + cl);
                    }
                }
                if let Some(tot) = expected_total {
                    if raw.len() >= tot {
                        break;
                    }
                }
            }
            let req = String::from_utf8_lossy(&raw);
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: bearer secret-ocr-key"),
                "expected Bearer auth header, got: {req}"
            );
            let resp_json = serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "```latex\n\\[\n\\sum_{i=1}^{n} x_i = \\frac{n(n+1)}{2}\n\\]\n```"
                    }
                }]
            })
            .to_string();
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_json.len()
            );
            let _ = s.write_all(hdr.as_bytes());
            let _ = s.write_all(resp_json.as_bytes());
            let _ = s.flush();
            let _ = s.shutdown(std::net::Shutdown::Write);
        }
    });

    let cancel = AtomicBool::new(false);
    let out = call_local_ocr_endpoint(
        &format!("http://127.0.0.1:{port}"),
        Some("secret-ocr-key"),
        b"\x89PNG\r\n\x1a\nTEST",
        LocalOcrTask::Formula,
        5000,
        Some(&cancel),
    )
    .expect("mock llama-server OCR call must succeed");
    let _ = srv.join();

    assert!(out.contains("\\sum_{i=1}^{n} x_i = \\frac{n(n+1)}{2}"));
    assert!(out.starts_with("$$") && out.ends_with("$$"), "got: {out}");
    assert!(!out.contains("```"));

    assert_eq!(
        clean_paddle_ocr_output("Let \\(E=mc^2\\) hold.", LocalOcrTask::Ocr),
        "Let $E=mc^2$ hold."
    );

    // Reject non-loopback host
    let err = call_local_ocr_endpoint(
        "https://example.com",
        None,
        b"\x89PNG",
        LocalOcrTask::Ocr,
        2000,
        None,
    )
    .expect_err("remote host must be rejected");
    assert!(err.contains("本机回环"));
}

#[test]
fn glossary_protects_latex_formulas_while_leaving_currency_untouched() {
    let glossary = Glossary::default(); // protect_literals = true by default

    let math_text =
        "For any integer $x$, Einstein proved $E = mc^2$ and $$\\int_0^\\infty e^{-t}\\,dt = 1$$ with \\(\\alpha_i > 0\\).";
    let protected = protect_literals(&RichText::plain(math_text), Some(&glossary), "zh", true);
    assert!(
        protected.active(),
        "LaTeX expressions must be protected as placeholders"
    );
    assert!(!protected.content.text.contains("E = mc^2"));
    assert!(!protected.content.text.contains("\\int_0^\\infty"));
    assert!(!protected.content.text.contains("\\alpha_i"));

    // Simulate translation keeping placeholders intact
    let restored = protected
        .restore(&protected.content)
        .expect("restoring untouched placeholders must succeed");
    assert_eq!(restored.text, math_text);

    // Currency strings must NOT be misclassified as LaTeX math
    let currency = "The plan costs $100 per month and saves $50.50 on renewal.";
    let prot_currency = protect_literals(&RichText::plain(currency), Some(&glossary), "zh", true);
    assert!(
        !prot_currency.active(),
        "currency amounts must not trigger LaTeX protection, got: {:?}",
        prot_currency.literals
    );
}

#[test]
fn preferences_roundtrips_paddle_vl_ocr_engine() {
    let dir = temp_dir("pref");
    let path = dir.join("preferences.json");
    let prefs = Preferences {
        ocr_engine: "paddle_vl".into(),
        ..Preferences::default()
    };
    save_preferences(&prefs, Some(&path)).unwrap();
    let loaded = load_preferences(Some(&path));
    assert_eq!(loaded.ocr_engine, "paddle_vl");
    let _ = fs::remove_dir_all(&dir);
}
