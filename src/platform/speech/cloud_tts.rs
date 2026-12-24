//! OpenAI-compatible Cloud TTS client (`/v1/audio/speech`) over native WinHTTP.
//!
//! Supports OpenAI (`gpt-4o-mini-tts` / `tts-1`), SiliconFlow, Fish Audio, Qwen/CosyVoice
//! OpenAI-compatible gateways, and self-hosted Kokoro-FastAPI / Edge-TTS proxies.
//!
//! Streaming fast path: prefers `response_format: "pcm"` (24kHz 16-bit signed LE mono) for
//! zero-decode real-time playback (`3x–10x` lower TTFA), automatically falling back to
//! streaming `"mp3"` on HTTP 400 and caching `(base_url, model)` in `NO_PCM` to skip
//! repeated 400 round-trips.

use crate::core::cancel::CancelToken;
use crate::platform::speech::preprocess::rate_code_to_float;
use crate::platform::winhttp::{HttpClient, HttpError, ParsedUrl, ProxyMode};
use serde::Serialize;
use std::collections::HashSet;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

static CLOUD_TTS_CLIENT_AUTO: OnceLock<Result<HttpClient, String>> = OnceLock::new();
static CLOUD_TTS_CLIENT_DIRECT: OnceLock<Result<HttpClient, String>> = OnceLock::new();

/// In-memory `(normalized_base_url, normalized_model)` cache of endpoints that returned
/// HTTP 400 (or non-PCM audio) for `response_format: "pcm"`, avoiding repeated 400 RTTs.
static CLOUD_NO_PCM_CACHE: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();

fn no_pcm_cache() -> &'static Mutex<HashSet<(String, String)>> {
    CLOUD_NO_PCM_CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn no_pcm_key(base_url: &str, model: &str) -> (String, String) {
    (
        base_url.trim().trim_end_matches('/').to_ascii_lowercase(),
        model.trim().to_ascii_lowercase(),
    )
}

pub fn is_cloud_pcm_unsupported(base_url: &str, model: &str) -> bool {
    let key = no_pcm_key(base_url, model);
    no_pcm_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&key)
}

fn mark_cloud_pcm_unsupported(base_url: &str, model: &str) {
    let key = no_pcm_key(base_url, model);
    no_pcm_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key);
}

#[cfg(test)]
pub(crate) fn clear_cloud_no_pcm_cache() {
    no_pcm_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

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

/// Format of audio chunks yielded by [`synthesize_cloud_streaming`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudAudioFormat {
    /// Raw 24kHz 16-bit signed little-endian mono PCM (zero decode overhead, 2-byte aligned chunks).
    Pcm24kMono16,
    /// Compressed container/stream (MP3/WAV/AAC/FLAC) to feed into `StreamingMp3Decoder`.
    Compressed,
}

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

fn looks_like_compressed_audio_response(content_type: &str, first_chunk: &[u8]) -> bool {
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("mpeg")
        || ct.contains("mp3")
        || ct.contains("wav")
        || ct.contains("ogg")
        || ct.contains("flac")
        || ct.contains("aac")
        || ct.contains("mp4")
    {
        return true;
    }
    if first_chunk.len() >= 4
        && (&first_chunk[0..3] == b"ID3"
            || &first_chunk[0..4] == b"RIFF"
            || &first_chunk[0..4] == b"fLaC"
            || &first_chunk[0..4] == b"OggS")
    {
        return true;
    }
    false
}

fn map_http_error(e: HttpError) -> String {
    match e {
        HttpError::Cancelled => "cancelled".to_string(),
        HttpError::Timeout => "云端 TTS 请求超时，请检查网络或代理设置。".to_string(),
        HttpError::TlsCert => "云端 TTS TLS 证书校验失败。".to_string(),
        HttpError::TooLarge => "云端 TTS 返回数据过大。".to_string(),
        HttpError::Network(code) => format!("无法连接云端 TTS 接口 (WinHTTP {code})。"),
    }
}

fn map_status_error(status: u16, err_body: &[u8]) -> String {
    let detail = extract_error_detail(err_body);
    match (status, detail) {
        (401 | 403, Some(d)) => format!("云端 TTS 鉴权失败 (HTTP {status}): {d}"),
        (401 | 403, None) => format!("云端 TTS 鉴权失败 (HTTP {status})，请检查 API 密钥。"),
        (404, _) => "云端接口不支持 /audio/speech（HTTP 404），请确认模型与地址。".into(),
        (code, Some(d)) => format!("云端 TTS 返回 HTTP {code}: {d}"),
        (code, None) => format!("云端 TTS 返回错误状态 HTTP {code}。"),
    }
}

/// Stream audio chunks from an OpenAI-compatible `/v1/audio/speech` endpoint using `CancelToken`.
///
/// - Prefers `response_format: "pcm"` (24kHz 16-bit mono) unless `(base_url, model)` is cached in
///   `NO_PCM`.
/// - On HTTP 400 for `"pcm"`, records `(base_url, model)` in `NO_PCM` and automatically retries
///   with `response_format: "mp3"`.
/// - Invokes `on_chunk(format, bytes)` incrementally as HTTP body chunks arrive (2-byte aligned for PCM).
#[allow(clippy::too_many_arguments)]
pub fn synthesize_cloud_streaming<F>(
    base_url: &str,
    api_key: &str,
    model: &str,
    voice: &str,
    text: &str,
    rate_code: &str,
    proxy_mode: ProxyMode,
    cancel: &CancelToken,
    mut on_chunk: F,
) -> Result<CloudAudioFormat, String>
where
    F: FnMut(CloudAudioFormat, &[u8]) -> Result<(), String>,
{
    if cancel.is_cancelled() {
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

    let client = shared_cloud_tts_client(proxy_mode)?;
    let try_pcm = !is_cloud_pcm_unsupported(base_url, model_name);
    let formats: &[&str] = if try_pcm { &["pcm", "mp3"] } else { &["mp3"] };

    for (attempt_idx, &resp_fmt) in formats.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }

        let payload = CloudSpeechRequest {
            model: model_name,
            input: text,
            voice: voice_name,
            response_format: resp_fmt,
            speed: rate_code_to_float(rate_code),
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|e| format!("构造云端 TTS 请求失败: {e}"))?;

        let accept = if resp_fmt == "pcm" {
            "audio/pcm, audio/L16, application/octet-stream, audio/*"
        } else {
            "audio/mpeg, audio/wav, audio/*"
        };
        let mut headers = vec![
            ("Content-Type", "application/json".to_string()),
            ("Accept", accept.to_string()),
            ("Accept-Encoding", "identity".to_string()),
        ];
        let key_trimmed = api_key.trim();
        if !key_trimmed.is_empty() {
            headers.push(("Authorization", format!("Bearer {key_trimmed}")));
        }

        let mut resp = client
            .post_stream_with_token(&parsed, &headers, &body, 25_000, Some(cancel))
            .map_err(map_http_error)?;

        if !(200..300).contains(&resp.status) {
            let err_body = resp.read_bounded(MAX_ERROR_BODY_BYTES, None).unwrap_or_default();
            if resp.status == 400 && resp_fmt == "pcm" && attempt_idx + 1 < formats.len() {
                mark_cloud_pcm_unsupported(base_url, model_name);
                continue;
            }
            return Err(map_status_error(resp.status, &err_body));
        }

        if resp
            .content_type
            .to_ascii_lowercase()
            .contains("application/json")
        {
            let json_body = resp.read_bounded(MAX_ERROR_BODY_BYTES, None).unwrap_or_default();
            let detail = extract_error_detail(&json_body)
                .unwrap_or_else(|| "接口返回了 JSON 而非音频".into());
            return Err(format!("云端 TTS 返回异常: {detail}"));
        }

        let content_type = resp.content_type.clone();
        let mut resolved_format: Option<CloudAudioFormat> = None;
        let mut total_bytes: usize = 0;
        let mut odd_pcm_byte: Option<u8> = None;
        let mut scratch = [0u8; 4096];
        let mut aligned_buf = Vec::with_capacity(4098);

        loop {
            if cancel.is_cancelled() {
                return Err("cancelled".into());
            }
            let n = resp.read(&mut scratch).map_err(|e| {
                if cancel.is_cancelled() || e.kind() == io::ErrorKind::Interrupted {
                    "cancelled".to_string()
                } else if e.kind() == io::ErrorKind::TimedOut {
                    "读取云端 TTS 音频流超时。".to_string()
                } else {
                    "读取云端 TTS 音频失败。".to_string()
                }
            })?;
            if n == 0 {
                break;
            }
            total_bytes += n;
            if total_bytes > MAX_CLOUD_AUDIO_BYTES {
                return Err("云端 TTS 音频体积超过 16 MB 上限。".into());
            }

            let chunk = &scratch[..n];
            let fmt = match resolved_format {
                Some(f) => f,
                None => {
                    let f = if resp_fmt == "pcm"
                        && !looks_like_compressed_audio_response(&content_type, chunk)
                    {
                        CloudAudioFormat::Pcm24kMono16
                    } else {
                        if resp_fmt == "pcm" {
                            // Server ignored `response_format: "pcm"` and returned compressed audio.
                            mark_cloud_pcm_unsupported(base_url, model_name);
                        }
                        CloudAudioFormat::Compressed
                    };
                    resolved_format = Some(f);
                    f
                }
            };

            if fmt == CloudAudioFormat::Pcm24kMono16 {
                aligned_buf.clear();
                if let Some(prev) = odd_pcm_byte.take() {
                    aligned_buf.push(prev);
                }
                aligned_buf.extend_from_slice(chunk);
                if aligned_buf.len() % 2 == 1 {
                    odd_pcm_byte = aligned_buf.pop();
                }
                if !aligned_buf.is_empty() {
                    on_chunk(fmt, &aligned_buf)?;
                }
            } else {
                on_chunk(fmt, chunk)?;
            }
        }

        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        if total_bytes == 0 {
            return Err("云端 TTS 返回了空音频数据。".into());
        }
        return Ok(resolved_format.unwrap_or(CloudAudioFormat::Compressed));
    }

    Err("云端 TTS 合成失败。".into())
}

/// Call an OpenAI-compatible `/v1/audio/speech` endpoint and return raw compressed audio bytes (MP3/WAV).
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
        .map_err(map_http_error)?;

    if !(200..300).contains(&resp.status) {
        let err_body = resp
            .read_bounded(MAX_ERROR_BODY_BYTES, Some(cancel))
            .unwrap_or_default();
        return Err(map_status_error(resp.status, &err_body));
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
    use std::sync::Arc;

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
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
        String::from_utf8_lossy(&raw).into_owned()
    }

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
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_bg = Arc::clone(&captured);

        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                *captured_bg.lock().unwrap() = read_http_request(&mut stream);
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

    #[test]
    fn cloud_streaming_prefers_pcm_and_caches_no_pcm_on_http_400_fallback() {
        clear_cloud_no_pcm_cache();

        // Part 1: Endpoint supports streaming PCM -> receives 2-byte-aligned PCM directly
        let pcm_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let pcm_port = pcm_listener.local_addr().unwrap().port();
        let pcm_reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let pcm_reqs_bg = Arc::clone(&pcm_reqs);
        let pcm_server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = pcm_listener.accept() {
                pcm_reqs_bg.lock().unwrap().push(read_http_request(&mut stream));
                let payload = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(&payload[..3]); // odd boundary split
                let _ = stream.flush();
                let _ = stream.write_all(&payload[3..]);
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });

        let pcm_url = format!("http://127.0.0.1:{pcm_port}/v1");
        let token = CancelToken::new();
        let mut received_pcm = Vec::new();
        let fmt = synthesize_cloud_streaming(
            &pcm_url,
            "sk-pcm",
            "gpt-4o-mini-tts",
            "alloy",
            "Stream PCM test",
            "1.0x",
            ProxyMode::Direct,
            &token,
            |f, chunk| {
                assert_eq!(f, CloudAudioFormat::Pcm24kMono16);
                assert_eq!(chunk.len() % 2, 0, "PCM chunks must be 2-byte aligned");
                received_pcm.extend_from_slice(chunk);
                Ok(())
            },
        )
        .unwrap();
        let _ = pcm_server.join();
        assert_eq!(fmt, CloudAudioFormat::Pcm24kMono16);
        assert_eq!(received_pcm, vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        assert!(pcm_reqs.lock().unwrap()[0].contains("\"response_format\":\"pcm\""));
        assert!(!is_cloud_pcm_unsupported(&pcm_url, "gpt-4o-mini-tts"));

        // Part 2: Endpoint rejects `pcm` with HTTP 400 -> auto-falls back to `mp3` & caches NO_PCM
        // so the 2nd call sends ONLY 1 request (`mp3`), never repeating HTTP 400!
        let fb_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fb_port = fb_listener.local_addr().unwrap().port();
        let fb_reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let fb_reqs_bg = Arc::clone(&fb_reqs);
        let fb_server = std::thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = fb_listener.accept() else {
                    break;
                };
                let req = read_http_request(&mut stream);
                let is_pcm = req.contains("\"response_format\":\"pcm\"");
                fb_reqs_bg.lock().unwrap().push(req);
                if is_pcm {
                    let body = b"{\"error\":{\"message\":\"pcm unsupported\"}}";
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(body);
                } else {
                    let body = b"ID3\x03\x00\x00\x00\x00\x00\x00MP3FALLBACK";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(body);
                }
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });

        let fb_url = format!("http://127.0.0.1:{fb_port}/v1");
        let mut call1_bytes = Vec::new();
        let f1 = synthesize_cloud_streaming(
            &fb_url,
            "sk-fb",
            "legacy-tts-1",
            "nova",
            "First call",
            "1.0x",
            ProxyMode::Direct,
            &token,
            |f, c| {
                assert_eq!(f, CloudAudioFormat::Compressed);
                call1_bytes.extend_from_slice(c);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(f1, CloudAudioFormat::Compressed);
        assert!(call1_bytes.starts_with(b"ID3"));
        assert!(
            is_cloud_pcm_unsupported(&fb_url, "legacy-tts-1"),
            "(base_url, model) must be cached in NO_PCM after HTTP 400"
        );
        // Different model on same base_url is NOT poisoned
        assert!(!is_cloud_pcm_unsupported(&fb_url, "other-model"));

        // Second call must skip `pcm` directly and go straight to `mp3` (total requests == 3, not 4!)
        let mut call2_bytes = Vec::new();
        let f2 = synthesize_cloud_streaming(
            &fb_url,
            "sk-fb",
            "legacy-tts-1",
            "nova",
            "Second call",
            "1.0x",
            ProxyMode::Direct,
            &token,
            |_, c| {
                call2_bytes.extend_from_slice(c);
                Ok(())
            },
        )
        .unwrap();
        let _ = fb_server.join();
        assert_eq!(f2, CloudAudioFormat::Compressed);
        assert!(call2_bytes.starts_with(b"ID3"));

        let recorded = fb_reqs.lock().unwrap();
        assert_eq!(recorded.len(), 3, "expected pcm(400) + mp3(200) + cached mp3(200)");
        assert!(recorded[0].contains("\"response_format\":\"pcm\""));
        assert!(recorded[1].contains("\"response_format\":\"mp3\""));
        assert!(recorded[2].contains("\"response_format\":\"mp3\""));
    }
}
