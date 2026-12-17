//! Local llama.cpp engine manager and HTTP client:
//! - Single shared `runtime\llama-server.exe` + `GGML_BACKEND_PATH` for `ggml-vulkan.dll`
//!   (eliminates 46.13 MB of duplicate CPU/Vulkan runtime DLLs).
//! - `--ctx-size 4096` (halves KV cache RAM/VRAM vs legacy 8192).
//! - Cached Vulkan GPU probe + automatic CPU fallback + idle model unload.

use crate::core::backend::{
    check_cancelled, clean_translation_text, PartialThrottler, TranslationEngine, TranslationError,
    MAX_PROMPT_TOKENS, MAX_RESPONSE_BYTES,
};
use crate::core::cloud::read_line_bounded;
use crate::core::llama_runtime::{
    launch_with_fallback, DirectHttpPool, LlamaLaunchSpec, ManagedLlamaProcess,
};
use crate::platform::winhttp::{HttpClient, HttpError, ParsedUrl, ProxyMode};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const MODEL_FILE: &str = "Hy-MT2-1.8B-Q4_K_M.gguf";

const BEGIN_SENTENCE: u64 = 120000;
const USER_ROLE: u64 = 120006;
const ASSISTANT_ROLE: u64 = 120007;
const TURN_END_MARKERS: &[&str] = &[
    "<｜hy_place▁holder▁no▁2｜>",
    "<｜hy_end▁of▁sentence｜>",
    "<｜hy_EOT｜>",
    "<｜hy_User｜>",
    "<｜hy_Assistant｜>",
];
const TEMPLATE_BOUNDARY: &str = "BLUEFEATHER-TRANSLATION-PLACEHOLDER-8f31ca64b902";
const MAX_SERVER_PROPERTIES_BYTES: usize = 2 * 1024 * 1024;
const MAX_LOCAL_STREAM_WIRE_BYTES: usize = 16 * MAX_RESPONSE_BYTES;

/// Returns `true` for Hy-MT2 family GGUF filenames (e.g. `Hy-MT2-1.8B-*`, `Hy-MT2-7B-*`)
/// regardless of which directory they were downloaded into.
pub fn is_hy_mt2_model_path(model: &Path) -> bool {
    let Some(name) = model.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.contains("hy-mt2") || lower.contains("hy_mt2") || lower.contains("hymt2")
}

/// Returns `true` specifically for Hy-MT2-1.8B GGUF filenames whose chat wrapper token IDs
/// (`BEGIN_SENTENCE`, `USER_ROLE`, `ASSISTANT_ROLE`) are statically known.
pub fn is_hy_mt2_1_8b_model_path(model: &Path) -> bool {
    let Some(name) = model.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    (lower.contains("hy-mt2") || lower.contains("hy_mt2") || lower.contains("hymt2"))
        && lower.contains("1.8b")
}

pub fn app_directory() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // If running from cargo target/debug or target/release during dev, check if runtime exists
            if dir.join("runtime").is_dir() || dir.join("model").is_dir() {
                return dir.to_path_buf();
            }
            // Check standard installed dirs for seamless dev runs
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                for folder in ["Bluefeather-Translator", "HyMT-Translate"] {
                    let installed = PathBuf::from(&local).join("Programs").join(folder);
                    if installed.join("runtime").is_dir() {
                        return installed;
                    }
                }
            }
            return dir.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

// ---------------------------------------------------------------------------
// LlamaCppBackend (HTTP client for local llama-server)
// ---------------------------------------------------------------------------

pub struct LlamaCppBackend {
    client: Arc<HttpClient>,
    host: String,
    port: u16,
    api_key: Option<String>,
    timeout_ms: u32,
    chat_tokens: Mutex<Option<(Vec<u64>, Vec<u64>)>>,
    stop_markers: Vec<&'static str>,
}

impl LlamaCppBackend {
    pub fn new(
        base_url: &str,
        api_key: Option<String>,
        bundled_hy_mt18: bool,
        timeout_secs: u32,
    ) -> Result<Self, TranslationError> {
        Self::new_with_options(base_url, api_key, bundled_hy_mt18, bundled_hy_mt18, timeout_secs)
    }

    pub fn new_with_options(
        base_url: &str,
        api_key: Option<String>,
        use_hy_mt18_tokens: bool,
        use_hy_mt2_stop_markers: bool,
        timeout_secs: u32,
    ) -> Result<Self, TranslationError> {
        let client = Arc::new(
            HttpClient::new_with_proxy(ProxyMode::Direct).map_err(TranslationError::Other)?,
        );
        Self::new_with_client(
            base_url,
            api_key,
            use_hy_mt18_tokens,
            use_hy_mt2_stop_markers,
            timeout_secs,
            client,
        )
    }

    fn new_with_client(
        base_url: &str,
        api_key: Option<String>,
        use_hy_mt18_tokens: bool,
        use_hy_mt2_stop_markers: bool,
        timeout_secs: u32,
        client: Arc<HttpClient>,
    ) -> Result<Self, TranslationError> {
        let parsed = ParsedUrl::parse(base_url)
            .map_err(|_| TranslationError::Other("本地模型服务地址无效。".into()))?;
        if parsed.https
            || !matches!(parsed.host.as_str(), "127.0.0.1" | "::1" | "localhost")
            || !matches!(parsed.path.as_str(), "" | "/")
        {
            return Err(TranslationError::Other("本地模型服务地址无效。".into()));
        }
        let initial_tokens = if use_hy_mt18_tokens {
            Some((vec![BEGIN_SENTENCE, USER_ROLE], vec![ASSISTANT_ROLE]))
        } else {
            None
        };
        let stop_markers = if use_hy_mt2_stop_markers {
            TURN_END_MARKERS.to_vec()
        } else {
            Vec::new()
        };
        Ok(Self {
            client,
            host: parsed.host,
            port: parsed.port,
            api_key,
            timeout_ms: timeout_secs.saturating_mul(1000).max(10_000),
            chat_tokens: Mutex::new(initial_tokens),
            stop_markers,
        })
    }

    pub fn stop_markers(&self) -> &[&'static str] {
        &self.stop_markers
    }

    fn post_local(
        &self,
        path: &str,
        payload: &serde_json::Value,
        stream: bool,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<serde_json::Value, TranslationError> {
        check_cancelled(cancel)?;
        let url = ParsedUrl {
            https: false,
            host: self.host.clone(),
            port: self.port,
            path: path.to_string(),
        };
        let mut headers = vec![
            ("Content-Type", "application/json".to_string()),
            (
                "Accept",
                if stream {
                    "text/event-stream".to_string()
                } else {
                    "application/json".to_string()
                },
            ),
        ];
        if let Some(ref key) = self.api_key {
            headers.push(("Authorization", format!("Bearer {key}")));
        }
        let body = serde_json::to_vec(payload).unwrap();
        let mut resp = self
            .client
            .post_stream(&url, &headers, &body, self.timeout_ms, cancel)
            .map_err(map_local_http_error)?;
        check_cancelled(cancel)?;
        match resp.status {
            503 => return Err(TranslationError::Other("本地模型正在加载或忙碌，请稍后再试。".into())),
            401 | 403 => return Err(TranslationError::Other("本地模型服务验证失败。请重新启动软件。".into())),
            200 => {}
            s => return Err(TranslationError::Other(format!("本地模型请求失败（HTTP {s}）。请重试。"))),
        }
        if stream {
            return resp
                .with_cancel_watcher(cancel, |s| read_completion_stream(s, cancel, on_partial));
        }
        let raw = resp
            .read_bounded(MAX_RESPONSE_BYTES, cancel)
            .map_err(map_local_http_error)?;
        check_cancelled(cancel)?;
        parse_local_json(&raw)
    }

    fn tokenize(
        &self,
        content: &str,
        parse_special: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<u64>, TranslationError> {
        if content.is_empty() {
            return Ok(Vec::new());
        }
        let data = self.post_local(
            "/tokenize",
            &serde_json::json!({
                "content": content,
                "add_special": false,
                "parse_special": parse_special,
            }),
            false,
            cancel,
            None,
        )?;
        let arr = data
            .get("tokens")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                TranslationError::Other("本地模型返回了无效的分词结果。请重新启动软件。".into())
            })?;
        let mut tokens = Vec::with_capacity(arr.len());
        for v in arr {
            let t = v.as_u64().ok_or_else(|| {
                TranslationError::Other("本地模型返回了无效的分词结果。请重新启动软件。".into())
            })?;
            tokens.push(t);
        }
        Ok(tokens)
    }

    fn chat_wrapper(&self, cancel: Option<&AtomicBool>) -> Result<(Vec<u64>, Vec<u64>), TranslationError> {
        if let Some(pair) = self.chat_tokens.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Ok(pair);
        }
        let data = self
            .post_local(
                "/apply-template",
                &serde_json::json!({
                    "messages": [{"role": "user", "content": TEMPLATE_BOUNDARY}],
                    "chat_template_kwargs": {"enable_thinking": false},
                }),
                false,
                cancel,
                None,
            )
            .map_err(|e| match e {
                TranslationError::Cancelled => e,
                other => TranslationError::Other(format!("无法应用此模型的对话模板。{other}")),
            })?;
        let rendered = data.get("prompt").and_then(|v| v.as_str()).ok_or_else(|| {
            TranslationError::Other("此模型的对话模板无法封装一轮翻译。请选择兼容的对话 GGUF 模型。".into())
        })?;
        if rendered.matches(TEMPLATE_BOUNDARY).count() != 1 {
            return Err(TranslationError::Other(
                "此模型的对话模板无法封装一轮翻译。请选择兼容的对话 GGUF 模型。".into(),
            ));
        }
        let (before, after) = rendered.split_once(TEMPLATE_BOUNDARY).unwrap();
        let prefix = self.tokenize(before, true, cancel)?;
        let suffix = self.tokenize(after, true, cancel)?;
        if prefix.len() + suffix.len() >= MAX_PROMPT_TOKENS {
            return Err(TranslationError::Other("模型内置的对话模板超出单次翻译长度。".into()));
        }
        *self.chat_tokens.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((prefix.clone(), suffix.clone()));
        Ok((prefix, suffix))
    }
}

impl TranslationEngine for LlamaCppBackend {
    fn complete_instruction(
        &self,
        instruction: &str,
        temperature: f32,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        let (prefix, suffix) = self.chat_wrapper(cancel)?;
        let tokens = self.tokenize(instruction, false, cancel)?;
        if tokens.is_empty() {
            return Err(TranslationError::Other("本地模型返回了空的提示词分词结果。".into()));
        }
        if prefix.len() + tokens.len() + suffix.len() > MAX_PROMPT_TOKENS {
            return Err(TranslationError::Limit(
                "超出单次翻译长度，请缩短选区或翻译提示词后再试。".into(),
            ));
        }
        let mut prompt_tokens = Vec::with_capacity(prefix.len() + tokens.len() + suffix.len());
        prompt_tokens.extend_from_slice(&prefix);
        prompt_tokens.extend_from_slice(&tokens);
        prompt_tokens.extend_from_slice(&suffix);

        let stream = cancel.is_some() || on_partial.is_some();
        let n_predict = 2048usize.min(tokens.len() * 2 + 128);
        let completion = self.post_local(
            "/completion",
            &serde_json::json!({
                "prompt": prompt_tokens,
                "n_predict": n_predict,
                "temperature": temperature,
                "top_k": 20,
                "top_p": 0.6,
                "min_p": 0.0,
                "repeat_penalty": 1.05,
                "stop": self.stop_markers,
                "stream": stream,
            }),
            stream,
            cancel,
            on_partial,
        )?;
        if completion.get("truncated").and_then(|v| v.as_bool()) == Some(true)
            || completion.get("stop_type").and_then(|v| v.as_str()) == Some("limit")
        {
            return Err(TranslationError::Limit("译文超出单次长度，请缩短选区后再试。".into()));
        }
        let content = completion
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| TranslationError::Content("本地模型返回了无效的译文。请重试。".into()))?;
        clean_translation_text(content)
    }
}

fn parse_local_json(raw: &[u8]) -> Result<serde_json::Value, TranslationError> {
    let v: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|_| TranslationError::Other("本地模型返回了无效的响应。请重试。".into()))?;
    if !v.is_object() {
        return Err(TranslationError::Other("本地模型返回了无效的响应。请重试。".into()));
    }
    Ok(v)
}

fn read_completion_stream<R: BufRead>(
    reader: &mut R,
    cancel: Option<&AtomicBool>,
    on_partial: Option<&mut dyn FnMut(&str)>,
) -> Result<serde_json::Value, TranslationError> {
    let mut accumulated = String::new();
    let mut throttler = PartialThrottler::new(on_partial);
    let mut remaining_wire = MAX_LOCAL_STREAM_WIRE_BYTES;
    let mut line_buf = Vec::new();

    loop {
        check_cancelled(cancel)?;
        line_buf.clear();
        let n = read_line_bounded(reader, &mut line_buf, remaining_wire + 1)?;
        if n == 0 {
            break;
        }
        if n > remaining_wire {
            return Err(TranslationError::Other("本地模型响应过长，请选择较短的文字后重试。".into()));
        }
        remaining_wire -= n;
        let Some(rest) = line_buf.strip_prefix(b"data:") else {
            continue;
        };
        let trimmed = trim_ascii_bytes(rest);
        let mut event = parse_local_json(trimmed)?;
        let Some(obj) = event.as_object_mut() else {
            return Err(TranslationError::Other("本地模型返回了无效的响应。请重试。".into()));
        };
        if obj.contains_key("error") {
            return Err(TranslationError::Other("本地模型返回了无效的响应。请重试。".into()));
        }
        let content = match obj.get("content") {
            None => "",
            Some(v) => v.as_str().ok_or_else(|| {
                TranslationError::Other("本地模型返回了无效的响应。请重试。".into())
            })?,
        };
        if !content.is_empty() {
            if accumulated.len().saturating_add(content.len()) > MAX_RESPONSE_BYTES {
                return Err(TranslationError::Other(
                    "本地模型响应过长，请选择较短的文字后重试。".into(),
                ));
            }
            accumulated.push_str(content);
            throttler.push(&accumulated, false);
        }
        if obj.get("stop").and_then(|v| v.as_bool()) == Some(true) {
            throttler.push(&accumulated, true);
            obj.insert("content".into(), serde_json::Value::String(accumulated));
            return Ok(event);
        }
    }
    check_cancelled(cancel)?;
    Err(TranslationError::Other("本地模型未完整返回译文，请重试。".into()))
}

fn trim_ascii_bytes(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

fn map_local_http_error(err: HttpError) -> TranslationError {
    match err {
        HttpError::Cancelled => TranslationError::Cancelled,
        HttpError::Timeout => TranslationError::Other("翻译超时，请选择较短的文字后重试。".into()),
        HttpError::TooLarge => {
            TranslationError::Other("本地模型响应过长，请选择较短的文字后重试。".into())
        }
        HttpError::TlsCert | HttpError::Network(_) => {
            TranslationError::Other("无法连接到本地模型服务。请重新启动软件。".into())
        }
    }
}

// ---------------------------------------------------------------------------
// LocalEngine: Managed llama-server process with shared CPU/Vulkan runtime
// ---------------------------------------------------------------------------

struct ActiveService {
    client: Arc<LlamaCppBackend>,
    model: PathBuf,
    preference: String, // "auto" | "cpu"
    managed: ManagedLlamaProcess,
}

pub struct LocalEngine {
    pub directory: PathBuf,
    bundled_model: PathBuf,
    closed: AtomicBool,
    config: Mutex<(PathBuf, String)>, // (model_path, preference)
    service: Mutex<Option<ActiveService>>,
    op_lock: Mutex<()>,
    http_pool: DirectHttpPool,
}

impl LocalEngine {
    pub fn new(directory: PathBuf) -> Self {
        let bundled = directory.join("model").join(MODEL_FILE);
        Self {
            directory,
            bundled_model: bundled.clone(),
            closed: AtomicBool::new(false),
            config: Mutex::new((bundled, "auto".into())),
            service: Mutex::new(None),
            op_lock: Mutex::new(()),
            http_pool: DirectHttpPool::new(),
        }
    }

    pub fn set_preference(&self, mode: &str) {
        let m = if mode == "cpu" { "cpu" } else { "auto" };
        self.config.lock().unwrap_or_else(|e| e.into_inner()).1 = m.to_string();
    }

    pub fn set_model(&self, path: Option<PathBuf>) {
        let model = path.unwrap_or_else(|| self.bundled_model.clone());
        self.config.lock().unwrap_or_else(|e| e.into_inner()).0 = model;
    }

    pub fn active_info(&self) -> (Option<PathBuf>, Option<String>, Option<String>) {
        let mut guard = self.service.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut svc) = *guard {
            if svc.managed.is_alive() {
                return (
                    Some(svc.model.clone()),
                    Some(svc.managed.backend.clone()),
                    svc.managed.fallback_reason.clone(),
                );
            }
            *guard = None;
        }
        (None, None, None)
    }

    pub fn is_ready(&self) -> bool {
        self.active_info().0.is_some()
    }

    pub fn needs_load(&self) -> bool {
        let (target_model, target_pref) = self.config.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut guard = self.service.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut svc) = *guard {
            if svc.managed.is_alive() {
                return svc.model != target_model || svc.preference != target_pref;
            }
            *guard = None;
        }
        true
    }

    fn validate_model(model: &Path) -> Result<u64, TranslationError> {
        let is_gguf = model
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gguf"));
        if !is_gguf {
            return Err(TranslationError::Other(format!(
                "请选择 GGUF 模型文件（{}）。",
                model.file_name().unwrap_or_default().to_string_lossy()
            )));
        }
        let f = std::fs::File::open(model).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                TranslationError::Other(format!("找不到模型文件。\n{}", model.display()))
            } else {
                TranslationError::Other(format!("无法读取模型文件。\n{}", model.display()))
            }
        })?;
        crate::core::model_manager::verify_gguf_magic(model).map_err(|_| {
            TranslationError::Other(format!(
                "文件不是有效的 GGUF 模型（{}）。",
                model.file_name().unwrap_or_default().to_string_lossy()
            ))
        })?;
        let size = f.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(size)
    }

    fn server_ready(client: &HttpClient, port: u16, api_key: &str, model: &Path) -> bool {
        let url = ParsedUrl {
            https: false,
            host: "127.0.0.1".into(),
            port,
            path: "/props".into(),
        };
        let headers = vec![("Authorization", format!("Bearer {api_key}"))];
        let Ok(mut resp) = client.get_stream(&url, &headers, 600) else {
            return false;
        };
        if resp.status != 200 {
            return false;
        }
        let Ok(body) = resp.read_bounded(MAX_SERVER_PROPERTIES_BYTES, None) else {
            return false;
        };
        let Ok(serde_json::Value::Object(props)) = serde_json::from_slice(&body) else {
            return false;
        };
        if props.get("is_sleeping").and_then(|v| v.as_bool()) == Some(true) {
            return false;
        }
        props
            .get("model_path")
            .and_then(|v| v.as_str())
            .is_some_and(|p| paths_match_loose(p, model))
    }

    pub fn warm_up(&self, force_reload: bool) -> Result<Arc<LlamaCppBackend>, TranslationError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TranslationError::Other("应用正在关闭。".into()));
        }
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            return Err(TranslationError::Other("应用正在关闭。".into()));
        }
        let (model, preference) = self.config.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if !force_reload {
            let mut guard = self.service.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut svc) = *guard {
                if svc.managed.is_alive() && svc.model == model && svc.preference == preference {
                    // Fast path: process alive & config unchanged — no redundant `/props` RTT!
                    return Ok(Arc::clone(&svc.client));
                }
            }
        }
        self.stop_locked();
        let size = Self::validate_model(&model)?;
        let http_client = self.http_pool.get().map_err(TranslationError::Other)?;
        let exit_prefix = format!(
            "模型启动失败（{}，",
            model.file_name().unwrap_or_default().to_string_lossy()
        );
        let size_secs = (size as f64) / (128.0 * 1024.0 * 1024.0);
        let spec = LlamaLaunchSpec {
            app_dir: &self.directory,
            model_path: &model,
            extra_common_args: &[],
            extra_gpu_args: &[],
            extra_cpu_args: &[],
            key_prefix: "tr",
            gpu_backend_label: "vulkan",
            gpu_timeout: Duration::from_secs_f64(size_secs.max(20.0)),
            cpu_timeout: Duration::from_secs_f64(size_secs.max(45.0)),
            offload_grace: Duration::from_secs(1),
            missing_runtime_err: "缺少推理组件。请确认安装目录中的 runtime 文件夹完整。",
            port_err: "无法分配本地模型端口，请重试。",
            spawn_err_prefix: "无法启动本地推理组件。",
            exit_err_prefix: &exit_prefix,
            offload_err: "未确认模型已加载到 Vulkan GPU。",
            timeout_err: "本地模型启动超时。请重试，并确认模型和推理组件文件完整。",
            cancel_err: "应用正在关闭。",
        };
        let managed = launch_with_fallback(
            &spec,
            &http_client,
            preference == "auto",
            &self.closed,
            None,
            |client, port, key| Self::server_ready(client, port, key, &model),
        )
        .map_err(TranslationError::Other)?;

        let base_url = format!("http://127.0.0.1:{}", managed.port);
        let use_hy_mt18_tokens =
            model == self.bundled_model || is_hy_mt2_1_8b_model_path(&model);
        let use_hy_mt2_stop_markers = use_hy_mt18_tokens || is_hy_mt2_model_path(&model);
        let client = Arc::new(LlamaCppBackend::new_with_client(
            &base_url,
            Some(managed.api_key.clone()),
            use_hy_mt18_tokens,
            use_hy_mt2_stop_markers,
            120,
            http_client,
        )?);
        let svc = ActiveService {
            client: Arc::clone(&client),
            model,
            preference,
            managed,
        };

        let mut guard = self.service.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            drop(guard);
            drop(svc);
            return Err(TranslationError::Other("应用正在关闭。".into()));
        }
        *guard = Some(svc);
        Ok(client)
    }

    fn stop_locked(&self) {
        if let Some(mut svc) = self.service.lock().unwrap_or_else(|e| e.into_inner()).take() {
            svc.managed.terminate();
        }
    }

    pub fn unload(&self) {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.stop_locked();
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.stop_locked();
    }
}

impl Drop for LocalEngine {
    fn drop(&mut self) {
        self.close();
    }
}

fn paths_match_loose(reported: &str, expected: &Path) -> bool {
    let normalize = |s: &str| {
        let t = s.trim();
        let t = t.strip_prefix(r"\\?\").unwrap_or(t);
        t.replace('/', "\\").to_ascii_lowercase()
    };
    if normalize(reported) == normalize(&expected.to_string_lossy()) {
        return true;
    }
    std::fs::canonicalize(reported)
        .ok()
        .zip(std::fs::canonicalize(expected).ok())
        .is_some_and(|(a, b)| a == b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::llama_runtime::{
        drain_vulkan_confirmation, run_command_with_timeout, KillOnCloseJob, CREATE_NO_WINDOW,
    };
    use std::io::Cursor;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    #[test]
    fn drain_vulkan_confirmation_handles_gbk_non_utf8_paths() {
        // Simulate Chinese Windows GBK path bytes (`张三` = D5 C5 C8 FD) before the Vulkan buffer line.
        let mut raw = Vec::new();
        raw.extend_from_slice(b"llm_load_model: loading C:\\Users\\");
        raw.extend_from_slice(&[0xD5, 0xC5, 0xC8, 0xFD]);
        raw.extend_from_slice(b"\\Hy-MT2-1.8B-Q4_K_M.gguf\r\n");
        raw.extend_from_slice(b"llama_model_loader: Vulkan0 model buffer size = 1152.30 MiB\r\n");

        let confirmed = AtomicBool::new(false);
        drain_vulkan_confirmation(Cursor::new(raw), &confirmed);
        assert!(
            confirmed.load(Ordering::Relaxed),
            "non-UTF-8 GBK log line must not break Vulkan offload confirmation"
        );

        // Zero buffer size must not falsely confirm Vulkan offload
        let zero_buf = b"Vulkan0 model buffer size = 0.00 MiB\n";
        let confirmed_zero = AtomicBool::new(false);
        drain_vulkan_confirmation(Cursor::new(zero_buf.as_slice()), &confirmed_zero);
        assert!(!confirmed_zero.load(Ordering::Relaxed));
    }

    #[test]
    fn hy_mt2_model_detection_covers_downloaded_1_8b_and_7b() {
        let p_18b_downloaded =
            Path::new(r"C:\Users\Test\AppData\Local\Bluefeather-Translator\models\Hy-MT2-1.8B-Q4_K_M.gguf");
        let p_7b_downloaded =
            Path::new(r"C:\Users\Test\AppData\Local\Bluefeather-Translator\models\Hy-MT2-7B-Q4_K_M.gguf");
        let p_other = Path::new(r"C:\Models\qwen2.5-7b-instruct-q4_k_m.gguf");

        assert!(is_hy_mt2_model_path(p_18b_downloaded));
        assert!(is_hy_mt2_1_8b_model_path(p_18b_downloaded));
        assert!(is_hy_mt2_model_path(p_7b_downloaded));
        assert!(!is_hy_mt2_1_8b_model_path(p_7b_downloaded));
        assert!(!is_hy_mt2_model_path(p_other));
        assert!(!is_hy_mt2_1_8b_model_path(p_other));

        let b_7b = LlamaCppBackend::new_with_options(
            "http://127.0.0.1:18080",
            None,
            false,
            is_hy_mt2_model_path(p_7b_downloaded),
            30,
        )
        .unwrap();
        assert_eq!(b_7b.stop_markers(), TURN_END_MARKERS);

        let b_other = LlamaCppBackend::new_with_options(
            "http://127.0.0.1:18080",
            None,
            false,
            is_hy_mt2_model_path(p_other),
            30,
        )
        .unwrap();
        assert!(b_other.stop_markers().is_empty());
    }

    const HANG_CHILD_ENV: &str = "BF_TEST_SLEEP_CHILD_SECS";

    /// Build a zero-network, zero-ICMP, zero-shell child process that sleeps in pure Rust
    /// by re-invoking the current test binary on `sleep_child_helper` with an env trigger.
    fn pure_rust_hanging_command(secs: u64) -> Command {
        let exe = std::env::current_exe().expect("resolve current test binary");
        let mut cmd = Command::new(exe);
        cmd.args([
            "--exact",
            "core::local_engine::tests::sleep_child_helper",
            "--nocapture",
        ])
        .env(HANG_CHILD_ENV, secs.to_string())
        .creation_flags(CREATE_NO_WINDOW);
        cmd
    }

    #[test]
    fn sleep_child_helper() {
        if let Ok(raw) = std::env::var(HANG_CHILD_ENV) {
            let secs = raw.parse::<u64>().unwrap_or(15).min(60);
            std::thread::sleep(Duration::from_secs(secs));
        }
    }

    #[test]
    fn kill_on_close_job_attaches_and_terminates_child_on_drop() {
        let mut cmd = pure_rust_hanging_command(15);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().expect("spawn pure-Rust sleeping child");
        let job = KillOnCloseJob::assign(&child);
        if let Some(job_guard) = job {
            drop(job_guard);
            // Job close should terminate the child process promptly without calling child.kill()
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut exited = false;
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    exited = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if !exited {
                let _ = child.kill();
            }
            let _ = child.wait();
            assert!(
                exited,
                "dropping KillOnCloseJob must terminate assigned child process"
            );
        } else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("KillOnCloseJob::assign returned None on Windows");
        }
    }

    #[test]
    fn run_command_with_timeout_kills_hanging_child() {
        let mut cmd = pure_rust_hanging_command(15);
        let started = Instant::now();
        let err = run_command_with_timeout(&mut cmd, Duration::from_millis(200), None)
            .expect_err("hanging command must time out");
        assert!(err.contains("超时"), "unexpected error: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timeout took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn closed_engine_refuses_warm_up() {
        let engine = LocalEngine::new(std::env::temp_dir());
        engine.close();
        let err = engine.warm_up(false).err().expect("closed engine must fail warm_up");
        assert!(err.message().contains("关闭"), "got: {}", err.message());
        assert!(!engine.is_ready());
    }

    #[test]
    fn read_completion_stream_allows_large_sse_wire_framing_for_small_text() {
        // Each SSE envelope has ~300 bytes of padding metadata while carrying 1 byte of content.
        let pad = "a".repeat(300);
        let mut wire = Vec::new();
        for _ in 0..4000 {
            let line = format!(
                "data: {{\"content\":\"x\",\"stop\":false,\"pad\":\"{pad}\"}}\n\n"
            );
            wire.extend_from_slice(line.as_bytes());
        }
        wire.extend_from_slice(b"data: {\"content\":\"\",\"stop\":true}\n\n");
        assert!(wire.len() > MAX_RESPONSE_BYTES);
        let mut cur = Cursor::new(wire);
        let res = read_completion_stream(&mut cur, None, None).unwrap();
        assert_eq!(res["content"].as_str().unwrap().len(), 4000);
    }
}
