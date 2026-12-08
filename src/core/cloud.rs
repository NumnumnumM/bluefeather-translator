//! OpenAI-compatible Chat Completions backend over native WinHTTP with
//! connection pooling, SSE streaming, Qwen-MT cumulative snapshots,
//! provider presets, model discovery, and automatic non-streaming fallback on 400/422/501.

use crate::core::backend::{
    check_cancelled, clean_translation_text, PartialThrottler, TranslationEngine, TranslationError,
    MAX_RESPONSE_BYTES,
};
use crate::core::config::{
    cloud_completion_url, normalize_base_url, validate_cloud_settings, CloudSettings,
};
use crate::platform::winhttp::{HttpClient, HttpError, ParsedUrl};
use std::io::BufRead;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};

/// Cumulative streams resend prior content in every SSE event; transport limit
/// is larger while the decoded result remains bounded by `MAX_RESPONSE_BYTES`.
pub const MAX_CUMULATIVE_STREAM_BYTES: usize = 64 * MAX_RESPONSE_BYTES;

/// Built-in OpenAI-compatible cloud / local provider preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub requires_key: bool,
}

/// Curated list of popular cloud and local OpenAI-compatible translation providers.
pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "dashscope",
        name: "阿里云百炼 (Qwen-MT)",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        default_model: "qwen-mt-turbo",
        requires_key: true,
    },
    ProviderPreset {
        id: "deepseek",
        name: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        default_model: "deepseek-chat",
        requires_key: true,
    },
    ProviderPreset {
        id: "openai",
        name: "OpenAI",
        base_url: "https://api.openai.com/v1",
        default_model: "gpt-4o-mini",
        requires_key: true,
    },
    ProviderPreset {
        id: "zhipu",
        name: "智谱 GLM",
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        default_model: "glm-4-flash",
        requires_key: true,
    },
    ProviderPreset {
        id: "ollama",
        name: "Ollama (本地)",
        base_url: "http://127.0.0.1:11434/v1",
        default_model: "qwen2.5:7b",
        requires_key: false,
    },
    ProviderPreset {
        id: "lmstudio",
        name: "LM Studio (本地)",
        base_url: "http://127.0.0.1:1234/v1",
        default_model: "local-model",
        requires_key: false,
    },
];

/// Look up a built-in provider preset by its identifier (case-insensitive).
pub fn find_provider_preset(id: &str) -> Option<&'static ProviderPreset> {
    let key = id.trim();
    PROVIDER_PRESETS
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(key))
}

/// Returns `true` for Qwen-MT models whose OpenAI-compatible SSE streams resend
/// full cumulative snapshots in each `delta.content` frame instead of deltas.
pub fn is_cumulative_stream_model(model: &str) -> bool {
    let family = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    family == "qwen-mt-plus"
        || family.starts_with("qwen-mt-plus-")
        || family == "qwen-mt-turbo"
        || family.starts_with("qwen-mt-turbo-")
}

/// Thread-safe WinHTTP session pool that reuses a single `Arc<HttpClient>`
/// across requests so repeated cloud translations avoid re-creating WinHTTP
/// sessions and re-doing TCP/TLS handshakes.
#[derive(Default)]
pub struct CloudClientPool {
    client: Mutex<Option<Arc<HttpClient>>>,
}

impl CloudClientPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Process-wide shared pool for callers that do not own a dedicated pool.
    pub fn shared() -> &'static Self {
        static SHARED: OnceLock<CloudClientPool> = OnceLock::new();
        SHARED.get_or_init(CloudClientPool::new)
    }

    /// Acquire the pooled `Arc<HttpClient>`, lazily creating it on first use.
    pub fn client(&self) -> Result<Arc<HttpClient>, String> {
        let mut guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }
        let created = Arc::new(HttpClient::new()?);
        *guard = Some(Arc::clone(&created));
        Ok(created)
    }

    /// Construct a `CloudBackend` backed by this pool's shared `Arc<HttpClient>`.
    pub fn backend(
        &self,
        base_url: &str,
        model: &str,
        api_key: &str,
        timeout_secs: u32,
    ) -> Result<CloudBackend, TranslationError> {
        let client = self.client().map_err(TranslationError::Other)?;
        CloudBackend::new_with_client(base_url, model, api_key, timeout_secs, client)
    }
}

pub struct CloudBackend {
    client: Arc<HttpClient>,
    url: ParsedUrl,
    model: String,
    api_key: String,
    cumulative_stream: bool,
    timeout_ms: u32,
}

impl CloudBackend {
    pub fn new(
        base_url: &str,
        model: &str,
        api_key: &str,
        timeout_secs: u32,
    ) -> Result<Self, TranslationError> {
        let client = Arc::new(HttpClient::new().map_err(TranslationError::Other)?);
        Self::new_with_client(base_url, model, api_key, timeout_secs, client)
    }

    pub fn new_with_client(
        base_url: &str,
        model: &str,
        api_key: &str,
        timeout_secs: u32,
        client: Arc<HttpClient>,
    ) -> Result<Self, TranslationError> {
        let settings = validate_cloud_settings(&CloudSettings {
            base_url: base_url.to_string(),
            model: model.to_string(),
            api_key: api_key.to_string(),
            ..Default::default()
        })
        .map_err(TranslationError::Other)?;
        let full_url = cloud_completion_url(&settings.base_url).map_err(TranslationError::Other)?;
        let url = ParsedUrl::parse(&full_url).map_err(TranslationError::Other)?;
        let cumulative_stream = is_cumulative_stream_model(&settings.model);
        Ok(Self {
            client,
            url,
            model: settings.model,
            api_key: settings.api_key,
            cumulative_stream,
            timeout_ms: timeout_secs.saturating_mul(1000).max(5000),
        })
    }

    pub fn http_client(&self) -> &Arc<HttpClient> {
        &self.client
    }

    pub fn is_cumulative_stream(&self) -> bool {
        self.cumulative_stream
    }

    pub fn test_connection(&self, cancel: Option<&AtomicBool>) -> Result<(), TranslationError> {
        self.complete_instruction("Reply with OK.", 0.0, cancel, None)?;
        Ok(())
    }

    fn post_chat(
        &self,
        body: &[u8],
        stream_requested: bool,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<serde_json::Value, CloudPostError> {
        check_cancelled(cancel).map_err(CloudPostError::Translation)?;
        let mut headers = vec![
            ("Content-Type", "application/json".to_string()),
            ("Accept", "application/json".to_string()),
        ];
        if !self.api_key.is_empty() {
            headers.push(("Authorization", format!("Bearer {}", self.api_key)));
        }

        let mut resp = self
            .client
            .post_stream(&self.url, &headers, body, self.timeout_ms, cancel)
            .map_err(|e| CloudPostError::Translation(map_http_error(e)))?;

        check_cancelled(cancel).map_err(CloudPostError::Translation)?;
        if stream_requested && matches!(resp.status, 400 | 422 | 501) {
            return Err(CloudPostError::StreamingUnavailable);
        }
        if resp.status != 200 {
            return Err(CloudPostError::Translation(TranslationError::Other(
                status_error(resp.status),
            )));
        }
        let media = resp
            .content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if stream_requested && media == "text/event-stream" {
            let content = read_chat_stream(
                &mut resp,
                cancel,
                on_partial,
                self.cumulative_stream,
                if self.cumulative_stream {
                    MAX_CUMULATIVE_STREAM_BYTES
                } else {
                    MAX_RESPONSE_BYTES
                },
            )
            .map_err(CloudPostError::Translation)?;
            return Ok(content);
        }

        let raw = resp
            .read_bounded(MAX_RESPONSE_BYTES, cancel)
            .map_err(|e| CloudPostError::Translation(map_http_error(e)))?;
        check_cancelled(cancel).map_err(CloudPostError::Translation)?;
        let data: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| {
            CloudPostError::Translation(TranslationError::Other(
                "云端 API 返回了无法读取的响应。".into(),
            ))
        })?;
        if !data.is_object() || data.get("error").is_some() {
            return Err(CloudPostError::Translation(TranslationError::Other(
                "云端 API 未完成请求，请检查模型配置后重试。".into(),
            )));
        }
        Ok(data)
    }
}

enum CloudPostError {
    StreamingUnavailable,
    Translation(TranslationError),
}

impl TranslationEngine for CloudBackend {
    fn complete_instruction(
        &self,
        instruction: &str,
        _temperature: f32,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        let want_stream = on_partial.is_some();
        let make_payload = |stream: bool| {
            serde_json::to_vec(&serde_json::json!({
                "model": self.model,
                "messages": [{"role": "user", "content": instruction}],
                "stream": stream,
            }))
            .unwrap()
        };

        let response = match self.post_chat(&make_payload(want_stream), want_stream, cancel, on_partial) {
            Ok(v) => v,
            Err(CloudPostError::StreamingUnavailable) => self
                .post_chat(&make_payload(false), false, cancel, None)
                .map_err(|e| match e {
                    CloudPostError::Translation(t) => t,
                    CloudPostError::StreamingUnavailable => {
                        TranslationError::Other("云端 API 未接受请求。".into())
                    }
                })?,
            Err(CloudPostError::Translation(t)) => return Err(t),
        };

        let choice = response
            .get("choices")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_object())
            .ok_or_else(|| {
                TranslationError::Other("云端 API 返回了不兼容的响应。请检查 API 地址和模型名称。".into())
            })?;
        match choice.get("finish_reason").and_then(|v| v.as_str()) {
            Some("length") => {
                return Err(TranslationError::Limit(
                    "云端模型达到单次输出上限，请缩短原文后重试。".into(),
                ))
            }
            Some("content_filter") => {
                return Err(TranslationError::Other(
                    "云端模型未返回译文，服务限制了本次请求。".into(),
                ))
            }
            _ => {}
        }
        let message = choice
            .get("message")
            .and_then(|v| v.as_object())
            .ok_or_else(|| TranslationError::Other("云端模型未返回可用的译文。".into()))?;
        if message
            .get("refusal")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        {
            return Err(TranslationError::Other("云端模型未返回可用的译文。".into()));
        }
        let content = message
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| TranslationError::Content("云端模型未返回可用的译文。".into()))?;
        clean_translation_text(content)
            .map_err(|_| TranslationError::Content("云端模型未返回可用的译文。".into()))
    }
}

/// Parse an OpenAI Chat Completions SSE stream, supporting both standard incremental
/// deltas and Qwen-MT-Plus cumulative snapshots.
pub fn read_chat_stream<R: BufRead>(
    reader: &mut R,
    cancel: Option<&AtomicBool>,
    on_partial: Option<&mut dyn FnMut(&str)>,
    cumulative: bool,
    max_stream_bytes: usize,
) -> Result<serde_json::Value, TranslationError> {
    let mut accumulated = String::new();
    let mut throttler = PartialThrottler::new(on_partial);
    let mut remaining = max_stream_bytes;
    let mut data_lines: Vec<Vec<u8>> = Vec::new();
    let mut line_buf: Vec<u8> = Vec::new();

    loop {
        check_cancelled(cancel)?;
        line_buf.clear();
        let n = read_line_bounded(reader, &mut line_buf, remaining + 1)?;
        if n == 0 {
            break;
        }
        if n > remaining {
            return Err(TranslationError::Other("云端 API 响应过长，请缩短原文后重试。".into()));
        }
        remaining -= n;

        while matches!(line_buf.last(), Some(b'\n' | b'\r')) {
            line_buf.pop();
        }
        if let Some(rest) = line_buf.strip_prefix(b"data:") {
            let trimmed = rest
                .iter()
                .position(|&b| b != b' ')
                .map_or(&rest[rest.len()..], |i| &rest[i..]);
            data_lines.push(trimmed.to_vec());
        } else if line_buf.is_empty() && !data_lines.is_empty() {
            let payload = data_lines.join(&b'\n');
            data_lines.clear();
            if payload == b"[DONE]" {
                break;
            }
            let event: serde_json::Value = serde_json::from_slice(&payload).map_err(|_| {
                TranslationError::Other("云端 API 返回了无法读取的流式响应。".into())
            })?;
            let Some(obj) = event.as_object() else {
                return Err(TranslationError::Other("云端 API 未完成请求，请稍后重试。".into()));
            };
            if obj.contains_key("error") {
                return Err(TranslationError::Other("云端 API 未完成请求，请稍后重试。".into()));
            }
            let Some(choices) = obj.get("choices").and_then(|v| v.as_array()) else {
                return Err(TranslationError::Other("云端 API 返回了不兼容的流式响应。".into()));
            };
            if choices.is_empty() {
                continue;
            }
            let Some(choice) = choices[0].as_object() else {
                return Err(TranslationError::Other("云端 API 返回了不兼容的流式响应。".into()));
            };
            let Some(delta) = choice.get("delta").and_then(|v| v.as_object()) else {
                return Err(TranslationError::Other("云端模型未返回可用的译文。".into()));
            };
            if delta
                .get("refusal")
                .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
            {
                return Err(TranslationError::Other("云端模型未返回可用的译文。".into()));
            }
            if let Some(tok_val) = delta.get("content") {
                if !tok_val.is_null() {
                    let Some(token) = tok_val.as_str() else {
                        return Err(TranslationError::Other(
                            "云端 API 返回了不兼容的流式内容。".into(),
                        ));
                    };
                    if token.len() > MAX_RESPONSE_BYTES {
                        return Err(TranslationError::Other(
                            "云端 API 响应过长，请缩短原文后重试。".into(),
                        ));
                    }
                    if cumulative {
                        if !token.is_empty() {
                            accumulated.clear();
                            accumulated.push_str(token);
                        }
                    } else {
                        if accumulated.len() + token.len() > MAX_RESPONSE_BYTES {
                            return Err(TranslationError::Other(
                                "云端 API 响应过长，请缩短原文后重试。".into(),
                            ));
                        }
                        accumulated.push_str(token);
                    }
                    if !token.is_empty() {
                        throttler.push(&accumulated, false);
                    }
                }
            }
            if let Some(finish) = choice.get("finish_reason") {
                if !finish.is_null() {
                    throttler.push(&accumulated, true);
                    return Ok(serde_json::json!({
                        "choices": [{
                            "message": { "content": accumulated },
                            "finish_reason": finish,
                        }]
                    }));
                }
            }
        }
    }
    check_cancelled(cancel)?;
    Err(TranslationError::Other("云端 API 未完整返回译文，请重试。".into()))
}

pub fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, TranslationError> {
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf().map_err(|e| {
            if e.kind() == std::io::ErrorKind::Interrupted {
                TranslationError::Cancelled
            } else if e.kind() == std::io::ErrorKind::TimedOut {
                TranslationError::Other("请求超时，请稍后重试。".into())
            } else {
                TranslationError::Other("网络读取中断，请重试。".into())
            }
        })?;
        if avail.is_empty() {
            return Ok(total);
        }
        let (consume, done) = match avail.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (avail.len(), false),
        };
        let to_take = consume.min(max_bytes.saturating_sub(total));
        buf.extend_from_slice(&avail[..to_take]);
        reader.consume(to_take);
        total += to_take;
        if done || total >= max_bytes {
            return Ok(total);
        }
    }
}

fn map_http_error(err: HttpError) -> TranslationError {
    match err {
        HttpError::Cancelled => TranslationError::Cancelled,
        HttpError::TlsCert => TranslationError::Other(
            "云端 API 的 HTTPS 证书校验失败，请检查服务地址和系统时间。".into(),
        ),
        HttpError::Timeout => {
            TranslationError::Other("云端 API 请求超时，请检查网络后重试。".into())
        }
        HttpError::TooLarge => {
            TranslationError::Other("云端 API 响应过长，请缩短原文后重试。".into())
        }
        HttpError::Network(_) => {
            TranslationError::Other("无法连接到云端 API，请检查服务地址和网络。".into())
        }
    }
}

fn status_error(status: u16) -> String {
    match status {
        401 | 403 => format!("云端 API 验证失败（HTTP {status}），请检查密钥和模型权限。"),
        402 => "云端 API 账户余额或额度不足（HTTP 402）。".into(),
        404 => "云端 API 地址或模型不存在（HTTP 404），请检查配置。".into(),
        429 => "云端 API 达到请求频率或用量限制（HTTP 429），请稍后重试。".into(),
        500..=599 => format!("云端 API 暂时不可用（HTTP {status}），请稍后重试。"),
        _ => format!("云端 API 请求失败（HTTP {status}），请检查配置。"),
    }
}

/// Derive the OpenAI-compatible `GET {base_url}/models` endpoint URL from a
/// configured base URL, stripping a trailing `/chat/completions` suffix if present.
pub fn cloud_models_url(base_url: &str) -> Result<String, String> {
    let normalized = normalize_base_url(base_url)?;
    let lower = normalized.to_ascii_lowercase();
    let root = if lower.ends_with("/chat/completions") {
        &normalized[..normalized.len() - "/chat/completions".len()]
    } else {
        normalized.as_str()
    }
    .trim_end_matches('/');
    if root.to_ascii_lowercase().ends_with("/models") {
        Ok(root.to_string())
    } else {
        Ok(format!("{root}/models"))
    }
}

/// Query `GET {base_url}/models` (stripping trailing `/chat/completions` if present)
/// using the shared `CloudClientPool` and return sorted, deduplicated model IDs.
pub fn fetch_cloud_models(
    base_url: &str,
    api_key: &str,
    timeout_secs: u32,
) -> Result<Vec<String>, String> {
    let client = CloudClientPool::shared().client()?;
    fetch_cloud_models_with_client(base_url, api_key, timeout_secs, &client, None)
}

/// Query `GET {base_url}/models` with an explicit `HttpClient` and optional cancel flag.
pub fn fetch_cloud_models_with_client(
    base_url: &str,
    api_key: &str,
    timeout_secs: u32,
    client: &HttpClient,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<String>, String> {
    let models_url = cloud_models_url(base_url)?;
    let parsed_url = ParsedUrl::parse(&models_url)?;
    let trimmed_key = api_key.trim_matches(' ');
    if trimmed_key.len() > 4096 || !trimmed_key.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err("API 密钥包含无效字符。请重新复制服务商提供的密钥。".into());
    }
    let mut headers = Vec::new();
    if !trimmed_key.is_empty() {
        headers.push(("Authorization", format!("Bearer {trimmed_key}")));
    }
    let timeout_ms = timeout_secs.saturating_mul(1000).max(5000);
    let (status, raw) = client
        .get_json(&parsed_url, &headers, timeout_ms, cancel)
        .map_err(|e| map_http_error(e).message().to_string())?;
    if status != 200 {
        return Err(status_error(status));
    }
    let val: serde_json::Value = serde_json::from_slice(&raw)
        .map_err(|_| "云端 API 返回了无法读取的模型列表。".to_string())?;
    if val.get("error").is_some() {
        return Err("云端 API 未返回模型列表，请检查密钥和模型权限。".into());
    }
    let entries = val
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| val.get("models").and_then(|v| v.as_array()))
        .or_else(|| val.as_array())
        .ok_or_else(|| "云端 API 返回了不兼容的模型列表格式。".to_string())?;

    let mut models = Vec::with_capacity(entries.len());
    for item in entries {
        let id = item
            .get("id")
            .and_then(|v| v.as_str())
            .or_else(|| item.get("name").and_then(|v| v.as_str()))
            .or_else(|| item.as_str());
        if let Some(raw_id) = id {
            let clean = raw_id.trim();
            if !clean.is_empty()
                && clean.chars().count() <= 512
                && !clean.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
            {
                models.push(clean.to_string());
            }
        }
    }
    models.sort();
    models.dedup();
    Ok(models)
}
