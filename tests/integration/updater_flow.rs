//! End-to-end integration tests for the in-app online updater engine:
//! - Mock WinHTTP streaming download with real-time progress callbacks
//! - SHA-256 integrity verification via `SHA256SUMS.txt` and GitHub asset `digest`
//! - Rejection of SHA-256 mismatch and non-PE (`MZ`) proxy-intercepted payloads
//! - Cancellation cleanup of `.part` temporary files
//! - Atomic `.exe` hot-swap replacement, `.exe.old` backup, and stale file cleanup
//! - Preferences persistence for auto-check, skipped version, and mirror URL validation.

use bluefeather_translator::core::config::{load_preferences, save_preferences, Preferences};
use bluefeather_translator::core::crypto::Sha256Hasher;
use bluefeather_translator::core::updater::{
    apply_hot_swap_exe, apply_mirror_url, can_hot_swap_exe, check_latest_release_pipeline,
    cleanup_stale_update_files, download_update_asset, parse_github_release_json,
    should_auto_check_updates, validate_update_mirror, UpdateAsset, UpdateAssetKind,
    AUTO_CHECK_INTERVAL_SECS,
};
use bluefeather_translator::platform::winhttp::HttpClient;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "bf-updater-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn spawn_mock_http_server(
    routes: Vec<(String, Vec<u8>)>,
    max_requests: usize,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock server");
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for _ in 0..max_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut req_buf = [0u8; 4096];
            let n = stream.read(&mut req_buf).unwrap_or(0);
            let req_text = String::from_utf8_lossy(&req_buf[..n]);
            let req_path = req_text
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            if let Some((_, body)) = routes.iter().find(|(p, _)| p == req_path) {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
                );
            }
            let _ = stream.flush();
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

#[test]
fn download_update_asset_verifies_sha256_sums_reports_progress_and_accepts_pe() {
    let mut pe_payload = vec![0x4Du8, 0x5A, 0x90, 0x00]; // "MZ" PE magic
    for i in 0..98_304u32 {
        pe_payload.push((i % 251) as u8);
    }
    let mut hasher = Sha256Hasher::new();
    hasher.update(&pe_payload);
    let expected_sha = hasher.finalize_hex();
    let sums_body = format!("{expected_sha}  Bluefeather-Translator.exe\n").into_bytes();

    let (base, server) = spawn_mock_http_server(
        vec![
            ("/releases/SHA256SUMS.txt".into(), sums_body),
            ("/releases/Bluefeather-Translator.exe".into(), pe_payload.clone()),
        ],
        2,
    );

    let asset = UpdateAsset {
        kind: UpdateAssetKind::HotSwapExe,
        name: "Bluefeather-Translator.exe".into(),
        url: format!("{base}/releases/Bluefeather-Translator.exe"),
        size_bytes: Some(pe_payload.len() as u64),
        expected_sha256: None,
    };
    let dest_dir = temp_test_dir("sha-ok");
    let cancel = AtomicBool::new(false);
    let client = HttpClient::new().expect("WinHTTP client");
    let mut progress_events = Vec::new();

    let downloaded = download_update_asset(
        &asset,
        Some(&format!("{base}/releases/SHA256SUMS.txt")),
        "",
        &dest_dir,
        &cancel,
        &client,
        |p| progress_events.push(p),
    )
    .expect("valid PE + matching SHA256SUMS.txt must succeed");

    let _ = server.join();
    assert_eq!(downloaded.kind, UpdateAssetKind::HotSwapExe);
    assert!(downloaded.verified_sha256);
    assert_eq!(downloaded.sha256, expected_sha);
    assert_eq!(downloaded.size_bytes, pe_payload.len() as u64);
    assert!(
        progress_events
            .iter()
            .any(|p| p.downloaded == pe_payload.len() as u64),
        "expected final progress event with full byte count"
    );
    assert_eq!(fs::read(&downloaded.path).unwrap(), pe_payload);
    assert!(
        !dest_dir.join("Bluefeather-Translator.exe.part").exists(),
        ".part temp file must be moved away after completion"
    );

    let _ = fs::remove_dir_all(&dest_dir);
}

#[test]
fn download_update_asset_rejects_sha256_mismatch_and_non_pe_payload() {
    let client = HttpClient::new().expect("WinHTTP client");
    let cancel = AtomicBool::new(false);

    // 1. Valid PE header, wrong expected SHA-256
    let pe_bytes = b"MZ\x90\x00BluefeatherTestPayload".to_vec();
    let (base1, srv1) = spawn_mock_http_server(vec![("/app.exe".into(), pe_bytes)], 1);
    let dest1 = temp_test_dir("sha-bad");
    let asset1 = UpdateAsset {
        kind: UpdateAssetKind::HotSwapExe,
        name: "Bluefeather-Translator.exe".into(),
        url: format!("{base1}/app.exe"),
        size_bytes: None,
        expected_sha256: Some("0".repeat(64)),
    };
    let err1 = download_update_asset(&asset1, None, "", &dest1, &cancel, &client, |_| {})
        .expect_err("SHA-256 mismatch must be rejected");
    let _ = srv1.join();
    assert!(
        err1.contains("SHA-256"),
        "expected SHA-256 error message, got: {err1}"
    );
    assert!(!dest1.join("Bluefeather-Translator.exe").exists());
    assert!(!dest1.join("Bluefeather-Translator.exe.part").exists());
    let _ = fs::remove_dir_all(&dest1);

    // 2. HTML error page masquerading as HTTP 200 (proxy interception) -> fails PE MZ check
    let html_bytes = b"<!DOCTYPE html><html>Blocked by captive portal</html>".to_vec();
    let (base2, srv2) = spawn_mock_http_server(vec![("/fake.exe".into(), html_bytes)], 1);
    let dest2 = temp_test_dir("non-pe");
    let asset2 = UpdateAsset {
        kind: UpdateAssetKind::InstallerExe,
        name: "Bluefeather-Translator-Setup-2.3.0.exe".into(),
        url: format!("{base2}/fake.exe"),
        size_bytes: None,
        expected_sha256: None,
    };
    let err2 = download_update_asset(&asset2, None, "", &dest2, &cancel, &client, |_| {})
        .expect_err("non-PE HTML payload must be rejected");
    let _ = srv2.join();
    assert!(
        err2.contains("可执行程序"),
        "expected PE validation error, got: {err2}"
    );
    assert!(!dest2.join("Bluefeather-Translator-Setup-2.3.0.exe").exists());
    assert!(!dest2.join("Bluefeather-Translator-Setup-2.3.0.exe.part").exists());
    let _ = fs::remove_dir_all(&dest2);
}

#[test]
fn download_update_asset_respects_cancellation_and_leaves_no_partial_files() {
    let client = HttpClient::new().expect("WinHTTP client");
    let cancel = AtomicBool::new(true);
    let dest = temp_test_dir("cancel");
    let asset = UpdateAsset {
        kind: UpdateAssetKind::HotSwapExe,
        name: "Bluefeather-Translator.exe".into(),
        url: "http://127.0.0.1:9/unused.exe".into(),
        size_bytes: None,
        expected_sha256: None,
    };
    let err = download_update_asset(&asset, None, "", &dest, &cancel, &client, |_| {})
        .expect_err("pre-cancelled download must fail immediately");
    assert!(
        err.contains("取消"),
        "expected cancellation error message, got: {err}"
    );
    assert!(!dest.join("Bluefeather-Translator.exe.part").exists());
    assert!(!dest.join("Bluefeather-Translator.exe").exists());
    let _ = fs::remove_dir_all(&dest);
}

#[test]
fn hot_swap_exe_replaces_binary_creates_backup_and_cleans_up_stale_files() {
    let dir = temp_test_dir("hotswap");
    let cur_exe = dir.join("Bluefeather-Translator.exe");
    let new_exe = dir.join("staged-new.exe");
    fs::write(&cur_exe, b"MZ-old-v2.2.0").unwrap();
    fs::write(&new_exe, b"MZ-new-v2.3.0").unwrap();

    assert!(can_hot_swap_exe(&cur_exe));
    let placed = apply_hot_swap_exe(&cur_exe, &new_exe).expect("hot-swap should succeed");
    assert_eq!(placed, cur_exe);
    let backup = cur_exe.with_extension("exe.old");
    assert_eq!(fs::read(&cur_exe).unwrap(), b"MZ-new-v2.3.0");
    assert_eq!(fs::read(&backup).unwrap(), b"MZ-old-v2.2.0");

    cleanup_stale_update_files(&cur_exe);
    assert!(
        !backup.exists(),
        "cleanup_stale_update_files should remove .exe.old backup on next startup"
    );

    // Reject non-PE staged replacement without touching current exe
    let bad_staged = dir.join("bad-staged.exe");
    fs::write(&bad_staged, b"not-a-pe").unwrap();
    let err = apply_hot_swap_exe(&cur_exe, &bad_staged).expect_err("non-PE staged exe must fail");
    assert!(err.contains("无效"), "unexpected error: {err}");
    assert_eq!(fs::read(&cur_exe).unwrap(), b"MZ-new-v2.3.0");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn preferences_updater_fields_roundtrip_mirror_validation_and_release_asset_selection() {
    let dir = temp_test_dir("prefs");
    let pref_path = dir.join("preferences.json");

    let mut prefs = Preferences::default();
    assert!(prefs.auto_check_updates);
    assert_eq!(prefs.update_mirror, "");
    assert_eq!(prefs.skipped_update_version, "");
    assert_eq!(prefs.last_update_check_epoch, 0);

    prefs.auto_check_updates = false;
    prefs.skipped_update_version = "2.3.0".into();
    prefs.last_update_check_epoch = 1_750_000_000;
    prefs.update_mirror = validate_update_mirror("https://gh-proxy.com").unwrap();
    assert_eq!(prefs.update_mirror, "https://gh-proxy.com/");

    save_preferences(&prefs, Some(&pref_path)).unwrap();
    let loaded = load_preferences(Some(&pref_path));
    assert!(!loaded.auto_check_updates);
    assert_eq!(loaded.skipped_update_version, "2.3.0");
    assert_eq!(loaded.last_update_check_epoch, 1_750_000_000);
    assert_eq!(loaded.update_mirror, "https://gh-proxy.com/");

    assert!(validate_update_mirror("http://insecure.example.com/").is_err());
    assert_eq!(validate_update_mirror("  ").unwrap(), "");
    assert_eq!(
        apply_mirror_url(
            "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.0/Bluefeather-Translator.exe",
            "https://gh-proxy.com/"
        ),
        "https://gh-proxy.com/https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.0/Bluefeather-Translator.exe"
    );
    assert_eq!(
        apply_mirror_url("https://example.com/custom.exe", "https://gh-proxy.com/"),
        "https://example.com/custom.exe"
    );

    assert!(!should_auto_check_updates(false, 0, 1_750_000_000));
    assert!(should_auto_check_updates(true, 0, 1_750_000_000));
    assert!(!should_auto_check_updates(
        true,
        1_750_000_000,
        1_750_000_000 + AUTO_CHECK_INTERVAL_SECS - 1
    ));
    assert!(should_auto_check_updates(
        true,
        1_750_000_000,
        1_750_000_000 + AUTO_CHECK_INTERVAL_SECS
    ));

    // Verify dual-asset release selection: writable -> hot-swap, non-writable -> installer
    let json = r###"{
        "tag_name": "v2.3.0",
        "html_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.3.0",
        "body": "## ✨ 更新内容\n- **在线热更新**：2 秒完成升级",
        "assets": [
            {
                "name": "Bluefeather-Translator.exe",
                "size": 1600000,
                "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "browser_download_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.0/Bluefeather-Translator.exe"
            },
            {
                "name": "Bluefeather-Translator-Setup-2.3.0.exe",
                "size": 31000000,
                "browser_download_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.0/Bluefeather-Translator-Setup-2.3.0.exe"
            },
            {
                "name": "SHA256SUMS.txt",
                "size": 256,
                "browser_download_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.0/SHA256SUMS.txt"
            }
        ]
    }"###;
    let info = parse_github_release_json(json.as_bytes()).unwrap();
    assert_eq!(
        info.preferred_asset(true).unwrap().kind,
        UpdateAssetKind::HotSwapExe
    );
    assert_eq!(
        info.preferred_asset(false).unwrap().kind,
        UpdateAssetKind::InstallerExe
    );
    assert!(info.checksums_url.is_some());

    let _ = fs::remove_dir_all(&dir);
}

fn spawn_custom_http_server(
    handler: impl Fn(&str) -> String + Send + 'static,
    max_requests: usize,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for _ in 0..max_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut req_buf = [0u8; 4096];
            let n = stream.read(&mut req_buf).unwrap_or(0);
            let req_text = String::from_utf8_lossy(&req_buf[..n]);
            let req_path = req_text
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let resp = handler(req_path);
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

#[test]
fn check_latest_release_pipeline_falls_back_from_api_403_to_web_expanded_assets() {
    let h_exe = "cce04dd3590257f0f485249f66d89c8d45c68ec1c53b3a54d5fd4a426c6c24cf";
    let h_setup = "771dcb21b38cb2295b4e8283838273bdaaaba4e724bc44aeadf7f1d94581755c";
    let expanded_html = format!(
        r#"<ul>
            <li><a href="/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/Bluefeather-Translator.exe">exe</a><span>sha256:{h_exe}</span><span>1.49 MB</span></li>
            <li><a href="/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/Bluefeather-Translator-Setup-2.3.2.exe">setup</a><span>sha256:{h_setup}</span><span>28.9 MB</span></li>
            <li><a href="/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/SHA256SUMS.txt">sums</a><span>198 Bytes</span></li>
        </ul>"#
    );

    // 1) Older version (2.3.1): API returns 403 -> web 302 -> expanded_assets 200 -> returns v2.3.2
    // 2) Current version (2.3.2): API returns 403 -> web 302 -> short-circuits Ok(None) without expanded_assets
    let (base, srv) = spawn_custom_http_server(
        move |path| match path {
            "/api/repos/NumnumnumM/bluefeather-translator/releases/latest" => {
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 12\r\nConnection: close\r\n\r\nrate limited"
                    .to_string()
            }
            "/web/NumnumnumM/bluefeather-translator/releases/latest" => {
                "HTTP/1.1 302 Found\r\nLocation: https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.3.2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            }
            "/web/NumnumnumM/bluefeather-translator/releases/expanded_assets/v2.3.2" => format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                expanded_html.len(),
                expanded_html
            ),
            _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        },
        5,
    );

    let client = HttpClient::new().expect("WinHTTP client");
    let api_base = format!("{base}/api");
    let web_base = format!("{base}/web");

    let info = check_latest_release_pipeline(
        "NumnumnumM/bluefeather-translator",
        "2.3.1",
        &api_base,
        &web_base,
        "",
        &client,
        None,
    )
    .expect("web fallback must recover from API 403 rate limit")
    .expect("v2.3.2 must be detected as newer than 2.3.1");

    assert_eq!(info.version, "2.3.2");
    assert_eq!(info.hot_swap_sha256.as_deref(), Some(h_exe));
    assert_eq!(info.installer_sha256.as_deref(), Some(h_setup));
    assert!(info.checksums_url.is_some());

    let up_to_date = check_latest_release_pipeline(
        "NumnumnumM/bluefeather-translator",
        "2.3.2",
        &api_base,
        &web_base,
        "",
        &client,
        None,
    )
    .expect("same version via web fallback must succeed");
    assert!(up_to_date.is_none());

    let _ = srv.join();
}

#[test]
fn check_latest_release_pipeline_falls_back_to_mirror_redirect_and_sha256sums() {
    let h_exe = "cce04dd3590257f0f485249f66d89c8d45c68ec1c53b3a54d5fd4a426c6c24cf";
    let h_setup = "771dcb21b38cb2295b4e8283838273bdaaaba4e724bc44aeadf7f1d94581755c";
    let sums = format!(
        "{h_exe}  Bluefeather-Translator.exe\n{h_setup}  Bluefeather-Translator-Setup-2.3.2.exe\n"
    );

    let (base, srv) = spawn_custom_http_server(
        move |path| match path {
            "/mirror/https://github.com/NumnumnumM/bluefeather-translator/releases/latest" => {
                "HTTP/1.1 302 Found\r\nLocation: /mirror/https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.3.2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            }
            "/mirror/https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/SHA256SUMS.txt" => {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sums.len(),
                    sums
                )
            }
            _ => "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        },
        6,
    );

    let client = HttpClient::new().expect("WinHTTP client");
    let mirror = format!("{base}/mirror/");
    let info = check_latest_release_pipeline(
        "NumnumnumM/bluefeather-translator",
        "2.3.1",
        &format!("{base}/api"),
        &format!("{base}/web"),
        &mirror,
        &client,
        None,
    )
    .expect("mirror redirect + SHA256SUMS fallback must succeed when API and direct web fail")
    .expect("v2.3.2 must be detected via mirror");

    assert_eq!(info.version, "2.3.2");
    assert_eq!(info.hot_swap_sha256.as_deref(), Some(h_exe));
    assert_eq!(info.installer_sha256.as_deref(), Some(h_setup));

    let _ = srv.join();
}

#[test]
fn check_latest_release_pipeline_accepts_web_json_response_and_direct_sums_fallback() {
    let h_exe = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let sums = format!("{h_exe}  Bluefeather-Translator.exe\n");
    let web_json = r#"{"id":1,"tag_name":"v2.3.3"}"#;

    let (base, srv) = spawn_custom_http_server(
        move |path| match path {
            "/api/repos/NumnumnumM/bluefeather-translator/releases/latest" => {
                "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            }
            "/web/NumnumnumM/bluefeather-translator/releases/latest" => format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                web_json.len(),
                web_json
            ),
            "/web/NumnumnumM/bluefeather-translator/releases/expanded_assets/v2.3.3" => {
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            }
            "/web/NumnumnumM/bluefeather-translator/releases/download/v2.3.3/SHA256SUMS.txt" => {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sums.len(),
                    sums
                )
            }
            _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        },
        4,
    );

    let client = HttpClient::new().expect("WinHTTP client");
    let info = check_latest_release_pipeline(
        "NumnumnumM/bluefeather-translator",
        "2.3.2",
        &format!("{base}/api"),
        &format!("{base}/web"),
        "",
        &client,
        None,
    )
    .expect("web JSON + SHA256SUMS fallback must succeed")
    .expect("v2.3.3 must be detected");

    assert_eq!(info.version, "2.3.3");
    assert_eq!(info.hot_swap_sha256.as_deref(), Some(h_exe));
    assert!(info.installer_url.is_none());

    let _ = srv.join();
}
