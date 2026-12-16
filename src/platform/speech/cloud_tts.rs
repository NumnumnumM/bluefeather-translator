//! OpenAI-compatible Cloud TTS client (`/v1/audio/speech`) over native WinHTTP.
//!
//! Supports OpenAI (`gpt-4o-mini-tts` / `tts-1`), SiliconFlow, Fish Audio, Qwen/CosyVoice
//! OpenAI-compatible gateways, and self-hosted Kokoro-FastAPI / Edge-TTS proxies.

use crate::platform::speech::preprocess::rate_code_to_float;
use crate::platform::winhttp::{HttpClient, HttpError, ParsedUrl, ProxyMode};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

static CLOUD_TTS_CLIENT_AUTO: OnceLock<Result<HttpClient, String>> = OnceLock::new();
static CLOUD_TTS_CLIENT_DIRECT: OnceLock<Result<HttpClient, String>> = OnceLock::new();

fn shared_cloud_tts_client(proxy_mode: ProxyMode) -> Result<&'static HttpClient, String> {
    let slot = match proxy_mode {
        ProxyMode::Auto => &CLOUD_TTS_CLIENT_AUTO,
        ProxyMode::Direct => &CLOUD_TTS_CLIENT_DIRECT,
    };
    slot.get_or_init(|| HttpClient::new_with_proxy(proxy_mode))
        .as_ref()
        .map_err(|e| e.clone())
}

const MAX_CLOUD_AUDIO_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;

#[derive(Serialize)]
struct CloudSpeechRequest<'a> {
    model: &'a str,
    input: &'a str,
    voice: &'a str,
    response_format: &'a str,
    speed: f32,
}

/// Normalize a user-supplied base URL into an OpenAI-compatible `/audio/speech` endpoint.
pub fn cloud_speech_url(base_url: &str) -> Result<String, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("未配置云端 TTS 接口地址，请在设置中填写或先配置云端翻译接口。".into());
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err("云端 TTS 接口地址必须以 http:// 或 https:// 开头。".into());
    }
    if trimmed.ends_with("/audio/speech") {
        return Ok(trimmed.to_string());
    }
    if let Some(prefix) = trimmed.strip_suffix("/chat/completions") {
        return Ok(format!("{prefix}/audio/speech"));
    }
    if trimmed.ends_with("/v1")
        || trimmed.ends_with("/v2")
        || trimmed.ends_with("/v3")
        || trimmed.ends_with("/v4")
    {
        return Ok(format!("{trimmed}/audio/speech"));
    }
    Ok(format!("{trimmed}/v1/audio/speech"))
}

fn extract_error_detail(body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(|v| v.as_str())
        {
            return Some(msg.chars().take(180).collect());
        }
        if let Some(msg) = val.get("message").and_then(|v| v.as_str()) {
            return Some(msg.chars().take(180).collect());
        }
    }
    Some(trimmed.chars().take(180).collect())
}

/// Call an OpenAI-compatible `/v1/audio/speech` endpoint and return raw audio bytes (MP3/WAV).
#[allow(clippy::too_many_arguments)]
pub fn synthesize_cloud_audio(
    base_url: &str,
    api_key: &str,
    model: &str,
    voice: &str,
    text: &str,
    rate_code: &str,
    proxy_mode: ProxyMode,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }

    let endpoint = cloud_speech_url(base_url)?;
    let parsed = ParsedUrl::parse(&endpoint)?;

    let model_name = if model.trim().is_empty() {
        "gpt-4o-mini-tts"
    } else {
        model.trim()
    };
    let voice_name = if voice.trim().is_empty() {
        "alloy"
    } else {
        voice.trim()
    };

    let payload = CloudSpeechRequest {
        model: model_name,
        input: text,
        voice: voice_name,
        response_format: "mp3",
        speed: rate_code_to_float(rate_code),
    };
    let body = serde_json::to_vec(&payload)
        .map_err(|e| format!("构造云端 TTS 请求失败: {e}"))?;

    let mut headers = vec![
        ("Content-Type", "application/json".to_string()),
        ("Accept", "audio/mpeg, audio/wav, audio/*".to_string()),
    ];
    let key_trimmed = api_key.trim();
    if !key_trimmed.is_empty() {
        headers.push(("Authorization", format!("Bearer {key_trimmed}")));
    }

    let client = shared_cloud_tts_client(proxy_mode)?;
    let mut resp = client
        .post_stream(&parsed, &headers, &body, 25_000, Some(cancel))
        .map_err(|e| match e {
            HttpError::Cancelled => "cancelled".to_string(),
            HttpError::Timeout => "云端 TTS 请求超时，请检查网络或代理设置。".to_string(),
            HttpError::TlsCert => "云端 TTS TLS 证书校验失败。".to_string(),
            HttpError::TooLarge => "云端 TTS 返回数据过大。".to_string(),
            HttpError::Network(code) => format!("无法连接云端 TTS 接口 (WinHTTP {code})。"),
        })?;

    if !(200..300).contains(&resp.status) {
        let err_body = resp
            .read_bounded(MAX_ERROR_BODY_BYTES, Some(cancel))
            .unwrap_or_default();
        let detail = extract_error_detail(&err_body);
        return Err(match (resp.status, detail) {
            (401 | 403, Some(d)) => format!("云端 TTS 鉴权失败 (HTTP {}): {d}", resp.status),
            (401 | 403, None) => format!("云端 TTS 鉴权失败 (HTTP {})，请检查 API 密钥。", resp.status),
            (404, _) => "云端接口不支持 /audio/speech（HTTP 404），请确认模型与地址。".into(),
            (code, Some(d)) => format!("云端 TTS 返回 HTTP {code}: {d}"),
            (code, None) => format!("云端 TTS 返回错误状态 HTTP {code}。"),
        });
    }

    let audio = resp
        .read_bounded(MAX_CLOUD_AUDIO_BYTES, Some(cancel))
        .map_err(|e| match e {
            HttpError::Cancelled => "cancelled".to_string(),
            HttpError::Timeout => "读取云端 TTS 音频流超时。".to_string(),
            HttpError::TooLarge => "云端 TTS 音频体积超过 16 MB 上限。".to_string(),
            _ => "读取云端 TTS 音频失败。".to_string(),
        })?;

    if audio.is_empty() {
        return Err("云端 TTS 返回了空音频数据。".into());
    }
    if resp.content_type.to_ascii_lowercase().contains("application/json") {
        let detail = extract_error_detail(&audio).unwrap_or_else(|| "接口返回了 JSON 而非音频".into());
        return Err(format!("云端 TTS 返回异常: {detail}"));
    }

    Ok(audio)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn cloud_speech_url_normalizes_common_base_urls() {
        assert_eq!(
            cloud_speech_url("https://api.openai.com/v1").unwrap(),
            "https://api.openai.com/v1/audio/speech"
        );
        assert_eq!(
            cloud_speech_url("https://api.openai.com").unwrap(),
            "https://api.openai.com/v1/audio/speech"
        );
        assert_eq!(
            cloud_speech_url("https://api.openai.com/v1/chat/completions").unwrap(),
            "https://api.openai.com/v1/audio/speech"
        );
        assert_eq!(
            cloud_speech_url("https://example.com/custom/audio/speech/").unwrap(),
            "https://example.com/custom/audio/speech"
        );
        assert!(cloud_speech_url("").is_err());
    }

    #[test]
    fn synthesize_cloud_audio_posts_openai_payload_and_returns_audio() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let captured_bg = std::sync::Arc::clone(&captured);

        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if expected_total.is_none() {
                        if let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw[..hdr_end]);
                            let cl = hdr
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            expected_total = Some(hdr_end + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total {
                        if raw.len() >= tot {
                            break;
                        }
                    }
                }
                *captured_bg.lock().unwrap() = String::from_utf8_lossy(&raw).into_owned();
                let fake_mp3 = b"ID3\x03\x00\x00\x00\x00\x00\x00FAKEAUDIO";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    fake_mp3.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(fake_mp3);
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });

        let cancel = AtomicBool::new(false);
        let audio = synthesize_cloud_audio(
            &format!("http://127.0.0.1:{port}/v1"),
            "sk-test-123",
            "gpt-4o-mini-tts",
            "nova",
            "Hello neural world",
            "1.25x",
            ProxyMode::Direct,
            &cancel,
        )
        .unwrap();

        let _ = server.join();
        assert!(audio.starts_with(b"ID3"));
        let req = captured.lock().unwrap().clone();
        assert!(req.contains("POST /v1/audio/speech HTTP/1.1"), "req: {req}");
        assert!(req.contains("Authorization: Bearer sk-test-123"), "req: {req}");
        assert!(req.contains("\"model\":\"gpt-4o-mini-tts\""), "req: {req}");
        assert!(req.contains("\"voice\":\"nova\""), "req: {req}");
        assert!(req.contains("\"speed\":1.25"), "req: {req}");
    }
}
