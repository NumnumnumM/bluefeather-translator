//! Offline math-formula & document OCR engine powered by `PaddleOCR-VL-1.8` (0.9B GGUF + `mmproj`)
//! running on the already-bundled `runtime\llama-server.exe` + `mtmd.dll` + Vulkan runtime.
//!
//! - Zero Python, zero ONNX Runtime, zero extra installer DLLs.
//! - Runs on its own ephemeral loopback port, bound to a Win32 `KillOnCloseJob` so it can never
//!   leak an orphan process, with automatic Vulkan -> CPU fallback and idle auto-unload.
//! - Uses the official `PaddleOCR-VL-1.8` task prompts (`"OCR:"`, `"Formula Recognition:"`,
//!   `"Table Recognition:"`) with image-first multimodal content ordering and deterministic
//!   `temperature = 0.0` decoding.

use crate::core::crypto::sha256_hex;
use crate::core::local_engine::{
    drain_vulkan_confirmation, run_command_with_timeout, KillOnCloseJob,
};
use crate::core::model_manager::{inspect_local_ocr_model, LocalOcrModelStatus};
use crate::platform::screenshot::encode_png_data_uri;
use crate::platform::winhttp::{HttpClient, HttpError, ParsedUrl, ProxyMode};
use std::io::Read;
use std::net::TcpListener;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Optimal max edge for PaddleOCR-VL-1.8 (`1280 * 28 * 28` dynamic-resolution pixel budget):
/// preserves fine mathematical subscripts/superscripts while keeping visual encoding fast.
pub const LOCAL_OCR_MAX_EDGE: u32 = 1280;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const VULKAN_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_OCR_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const OCR_REQUEST_TIMEOUT_MS: u32 = 90_000;

/// Official task prompt modes trained into `PaddleOCR-VL-1.5 / 1.6 / 1.8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LocalOcrTask {
    /// Mixed text + inline/display formulas + multilingual paragraphs.
    #[default]
    Ocr,
    /// Pure mathematical expression -> LaTeX formula string.
    Formula,
    /// Structured table recognition.
    Table,
}

impl LocalOcrTask {
    /// Exact official PaddleOCR-VL task prompt string.
    pub const fn prompt(self) -> &'static str {
        match self {
            Self::Ocr => "OCR:",
            Self::Formula => "Formula Recognition:",
            Self::Table => "Table Recognition:",
        }
    }
}

/// Build the OpenAI-compatible `/v1/chat/completions` JSON payload expected by
/// `llama-server --mmproj` running `PaddleOCR-VL-1.8` (image block first, task prompt second,
/// deterministic `temperature = 0.0`).
pub fn build_paddle_ocr_request_json(png_bytes: &[u8], task: LocalOcrTask) -> Vec<u8> {
    let data_uri = encode_png_data_uri(png_bytes);
    let payload = serde_json::json!({
        "messages": [
            {
                "role": "user",
                "content": [
                    {
                        "type": "image_url",
                        "image_url": {
                            "url": data_uri
                        }
                    },
                    {
                        "type": "text",
                        "text": task.prompt()
                    }
                ]
            }
        ],
        "temperature": 0.0,
        "max_tokens": 2048,
        "stream": false
    });
    serde_json::to_vec(&payload).unwrap_or_default()
}

/// Normalize raw `PaddleOCR-VL` output into clean text/LaTeX:
/// - Normalizes CRLF -> LF and trims outer whitespace.
/// - Strips accidental wrapping markdown code fences (e.g. ```` ```latex ... ``` ````) on Formula task.
/// - Converts standalone `\(` / `\)` and `\[` / `\]` delimiters into `$` / `$$` for consistent
///   downstream LaTeX placeholder protection and readability.
pub fn clean_paddle_ocr_output(raw: &str, task: LocalOcrTask) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut s = normalized.trim().to_string();

    if task == LocalOcrTask::Formula && s.starts_with("```") {
        if let Some(first_nl) = s.find('\n') {
            let inner = &s[first_nl + 1..];
            if let Some(stripped) = inner.trim_end().strip_suffix("```") {
                s = stripped.trim().to_string();
            }
        }
    }

    // Normalize LaTeX bracket delimiters to standard $/$$ so glossary formula protection
    // and user copy/paste work uniformly across Markdown & LaTeX editors.
    if s.contains("\\[") || s.contains("\\(") {
        s = s
            .replace("\\[", "$$")
            .replace("\\]", "$$")
            .replace("\\(", "$")
            .replace("\\)", "$");
    }

    // For pure Formula task, strip outer $$ / $ if the entire string is a single wrapped formula
    // only when keeping raw LaTeX is cleaner? Keeping standard `$...$` / `$$...$$` or raw formula:
    // PaddleOCR-VL Formula Recognition returns raw LaTeX (e.g. `\frac{a}{b}`), which we return trimmed.
    s.trim().to_string()
}

/// Parse an OpenAI-compatible `/v1/chat/completions` JSON response from `llama-server`
/// and return the cleaned recognized text/LaTeX.
pub fn parse_paddle_ocr_response(raw: &[u8], task: LocalOcrTask) -> Result<String, String> {
    let val: serde_json::Value =
        serde_json::from_slice(raw).map_err(|_| "无法解析本地公式 OCR 服务返回结果。".to_string())?;
    let content_val = val
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|first| first.get("message"))
        .and_then(|msg| msg.get("content"));

    let raw_text = match content_val {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(parts)) => {
            let mut joined = String::new();
            for part in parts {
                if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                    joined.push_str(t);
                }
            }
            joined
        }
        _ => {
            if let Some(err_msg) = val
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
            {
                return Err(format!("本地公式 OCR 推理失败：{err_msg}"));
            }
            return Err("本地公式 OCR 未返回有效内容。".into());
        }
    };

    let cleaned = clean_paddle_ocr_output(&raw_text, task);
    if cleaned.is_empty() {
        return Err("未识别到文字或数学公式。".into());
    }
    Ok(cleaned)
}

/// Send one OCR request to a loopback `llama-server` base URL (`http://127.0.0.1:<port>`).
pub fn call_local_ocr_endpoint(
    base_url: &str,
    api_key: Option<&str>,
    png_bytes: &[u8],
    task: LocalOcrTask,
    timeout_ms: u32,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("已取消本地公式 OCR 识别。".into());
    }
    let trimmed = base_url.trim().trim_end_matches('/');
    let endpoint = format!("{trimmed}/v1/chat/completions");
    let parsed = ParsedUrl::parse(&endpoint)?;
    if parsed.https || !matches!(parsed.host.as_str(), "127.0.0.1" | "::1" | "localhost") {
        return Err("本地公式 OCR 服务仅允许访问本机回环地址。".into());
    }

    let body = build_paddle_ocr_request_json(png_bytes, task);
    let mut headers = vec![("Content-Type", "application/json".to_string())];
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        headers.push(("Authorization", format!("Bearer {key}")));
    }

    let client = HttpClient::new_with_proxy(ProxyMode::Direct)?;
    let mut stream = client
        .post_stream(&parsed, &headers, &body, timeout_ms, cancel)
        .map_err(|e| match e {
            HttpError::Cancelled => "已取消本地公式 OCR 识别。".to_string(),
            HttpError::Timeout => "本地公式 OCR 识别超时，请重试或缩小截屏范围。".to_string(),
            _ => "无法连接本地公式 OCR 服务，请重试。".to_string(),
        })?;
    let resp_bytes = stream
        .read_bounded(MAX_OCR_RESPONSE_BYTES, cancel)
        .map_err(|e| match e {
            HttpError::Cancelled => "已取消本地公式 OCR 识别。".to_string(),
            HttpError::Timeout => "读取本地公式 OCR 结果超时。".to_string(),
            HttpError::TooLarge => "本地公式 OCR 输出过长，已中止读取。".to_string(),
            _ => "读取本地公式 OCR 响应中断。".to_string(),
        })?;
    if stream.status != 200 {
        if let Ok(err) = parse_paddle_ocr_response(&resp_bytes, task) {
            return Ok(err);
        }
        return Err(format!("本地公式 OCR 服务返回异常状态（HTTP {}）。", stream.status));
    }
    parse_paddle_ocr_response(&resp_bytes, task)
}

struct ActiveOcrService {
    process: Child,
    _job: Option<KillOnCloseJob>,
    port: u16,
    api_key: String,
    model_path: PathBuf,
    mmproj_path: PathBuf,
    preference: String,
    backend: String,
    last_used: Instant,
}

/// Managed lifecycle wrapper for the offline `PaddleOCR-VL-1.8` `llama-server` process.
pub struct LocalOcrEngine {
    app_dir: PathBuf,
    preference: Mutex<String>,
    vulkan_probe_cache: Mutex<Option<Result<String, String>>>,
    service: Mutex<Option<ActiveOcrService>>,
    op_lock: Mutex<()>,
    closed: AtomicBool,
}

impl LocalOcrEngine {
    pub fn new(app_dir: PathBuf) -> Self {
        Self {
            app_dir,
            preference: Mutex::new("auto".into()),
            vulkan_probe_cache: Mutex::new(None),
            service: Mutex::new(None),
            op_lock: Mutex::new(()),
            closed: AtomicBool::new(false),
        }
    }

    pub fn set_preference(&self, pref: &str) {
        let normalized = match pref.trim().to_ascii_lowercase().as_str() {
            "gpu" | "cpu" => pref.trim().to_ascii_lowercase(),
            _ => "auto".to_string(),
        };
        let mut g = self.preference.lock().unwrap_or_else(|e| e.into_inner());
        if *g != normalized {
            *g = normalized;
            drop(g);
            self.unload();
        }
    }

    fn runtime_exe(&self) -> PathBuf {
        self.app_dir.join("runtime").join("llama-server.exe")
    }

    fn vulkan_backend_dll(&self) -> Option<PathBuf> {
        let dedicated = self
            .app_dir
            .join("runtime-vulkan")
            .join("ggml-vulkan.dll");
        if dedicated.is_file() {
            return Some(dedicated);
        }
        let inline = self.app_dir.join("runtime").join("ggml-vulkan.dll");
        if inline.is_file() {
            return Some(inline);
        }
        None
    }

    /// Check whether both `PaddleOCR-VL-1.8` GGUF files and `runtime\llama-server.exe` are present.
    pub fn check_ready(&self) -> Result<LocalOcrModelStatus, String> {
        if !self.runtime_exe().is_file() {
            return Err("缺少本地推理组件（runtime\\llama-server.exe），无法启动离线公式 OCR。".into());
        }
        let status = inspect_local_ocr_model(&self.app_dir);
        if !status.installed {
            return Err(
                "尚未下载离线公式 OCR 模型（PaddleOCR-VL-1.8）。\n请前往「设置 → 模型与提示词 → 管理本地模型」一键下载后再试。"
                    .into(),
            );
        }
        Ok(status)
    }

    pub fn is_available(&self) -> bool {
        self.check_ready().is_ok()
    }

    pub fn active_backend_label(&self) -> Option<String> {
        let g = self.service.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|s| s.backend.clone())
    }

    /// Recognize text, mathematical formulas (LaTeX), or tables from a PNG image offline.
    pub fn recognize_png(
        &self,
        png_bytes: &[u8],
        task: LocalOcrTask,
        cancel: Option<&AtomicBool>,
    ) -> Result<String, String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("应用正在关闭。".into());
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("已取消本地公式 OCR 识别。".into());
        }
        let (port, api_key) = self.ensure_started(cancel)?;
        let base_url = format!("http://127.0.0.1:{port}");
        let res = call_local_ocr_endpoint(
            &base_url,
            Some(&api_key),
            png_bytes,
            task,
            OCR_REQUEST_TIMEOUT_MS,
            cancel,
        );
        if let Some(ref mut svc) = *self.service.lock().unwrap_or_else(|e| e.into_inner()) {
            svc.last_used = Instant::now();
        }
        res
    }

    fn build_command(&self, use_vulkan: bool, api_key: Option<&str>) -> Result<Command, String> {
        let exe = self.runtime_exe();
        if !exe.is_file() {
            return Err("缺少推理组件（runtime\\llama-server.exe）。".into());
        }
        let mut cmd = Command::new(&exe);
        cmd.current_dir(exe.parent().unwrap());
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.env_clear();
        for (k, v) in std::env::vars_os() {
            let upper = k.to_string_lossy().to_ascii_uppercase();
            if !upper.starts_with("LLAMA_") && upper != "GGML_BACKEND_PATH" {
                cmd.env(k, v);
            }
        }
        if let Some(key) = api_key {
            cmd.env("LLAMA_API_KEY", key);
        }
        if use_vulkan {
            if let Some(vk_dll) = self.vulkan_backend_dll() {
                cmd.env("GGML_BACKEND_PATH", vk_dll);
            }
        }
        Ok(cmd)
    }

    fn probe_vulkan(&self) -> Result<String, String> {
        if let Some(cached) = self
            .vulkan_probe_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return cached;
        }
        let result = (|| -> Result<String, String> {
            if self.vulkan_backend_dll().is_none() {
                return Err("缺少 Vulkan 推理组件。".into());
            }
            let mut cmd = self.build_command(true, None)?;
            cmd.arg("--list-devices");
            let (status, stdout_bytes) =
                run_command_with_timeout(&mut cmd, VULKAN_PROBE_TIMEOUT, Some(&self.closed))?;
            if !status.success() {
                return Err("未检测到可用的 Vulkan GPU。".into());
            }
            let stdout = String::from_utf8_lossy(&stdout_bytes);
            for line in stdout.lines() {
                let trimmed = line.trim_start();
                if let Some(rest) = trimmed.strip_prefix("Vulkan") {
                    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                    if digits_len > 0 && rest[digits_len..].trim_start().starts_with(':') {
                        return Ok(format!("Vulkan{}", &rest[..digits_len]));
                    }
                }
            }
            Err("未检测到可用的 Vulkan GPU。".into())
        })();
        if !self.closed.load(Ordering::SeqCst) {
            *self
                .vulkan_probe_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(result.clone());
        }
        result
    }

    fn generate_api_key() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid = std::process::id();
        let seed = format!("ocr-{nanos}-{pid}-{:p}", &nanos);
        sha256_hex(seed.as_bytes())[..32].to_string()
    }

    fn health_ready(client: &HttpClient, port: u16, api_key: &str) -> bool {
        let url = ParsedUrl {
            https: false,
            host: "127.0.0.1".into(),
            port,
            path: "/health".into(),
        };
        let headers = vec![("Authorization", format!("Bearer {api_key}"))];
        let Ok(mut resp) = client.get_stream(&url, &headers, 600) else {
            return false;
        };
        if resp.status != 200 {
            return false;
        }
        let Ok(body) = resp.read_bounded(8192, None) else {
            return false;
        };
        let text = String::from_utf8_lossy(&body);
        text.contains("\"ok\"") || text.contains("\"status\":\"ok\"")
    }

    fn start_server(
        &self,
        model_path: &Path,
        mmproj_path: &Path,
        preference: &str,
        backend: &str,
        device: Option<&str>,
        cancel: Option<&AtomicBool>,
    ) -> Result<ActiveOcrService, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|_| "无法分配本地公式 OCR 端口，请重试。".to_string())?;
        let port = listener
            .local_addr()
            .map_err(|_| "无法分配本地公式 OCR 端口，请重试。".to_string())?
            .port();
        drop(listener);

        let api_key = Self::generate_api_key();
        let threads = std::thread::available_parallelism()
            .map(|n| (n.get() / 2).clamp(1, 8))
            .unwrap_or(4);
        let use_vulkan = device.is_some();

        let mut cmd = self.build_command(use_vulkan, Some(&api_key))?;
        cmd.args([
            "--model",
            &model_path.to_string_lossy(),
            "--mmproj",
            &mmproj_path.to_string_lossy(),
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--threads",
            &threads.to_string(),
            "--ctx-size",
            "4096",
            "--parallel",
            "1",
            "--temp",
            "0",
            "--no-webui",
            "--offline",
        ]);
        if let Some(dev) = device {
            cmd.args([
                "--device",
                dev,
                "--gpu-layers",
                "all",
                "--mmproj-offload",
                "--log-verbosity",
                "4",
            ]);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        } else {
            cmd.args(["--gpu-layers", "0", "--no-mmproj-offload", "--log-disable"]);
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
        cmd.stdin(Stdio::null());

        let mut process = cmd
            .spawn()
            .map_err(|e| format!("无法启动本地公式 OCR 推理服务：{e}"))?;
        let job = KillOnCloseJob::assign(&process);

        let confirmed = Arc::new(AtomicBool::new(!use_vulkan));
        if use_vulkan {
            for stream in [
                process
                    .stdout
                    .take()
                    .map(|p| Box::new(p) as Box<dyn Read + Send>),
                process
                    .stderr
                    .take()
                    .map(|p| Box::new(p) as Box<dyn Read + Send>),
            ]
            .into_iter()
            .flatten()
            {
                let flag = Arc::clone(&confirmed);
                std::thread::spawn(move || {
                    drain_vulkan_confirmation(stream, &flag);
                });
            }
        }

        let probe_client = HttpClient::new_with_proxy(ProxyMode::Direct)?;
        let load_timeout = Duration::from_secs(if use_vulkan { 30 } else { 60 });
        let deadline = Instant::now() + load_timeout;
        let mut offload_deadline: Option<Instant> = None;

        while !self.closed.load(Ordering::SeqCst) && Instant::now() < deadline {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                let _ = process.kill();
                let _ = process.wait();
                return Err("已取消本地公式 OCR 识别。".into());
            }
            if let Ok(Some(status)) = process.try_wait() {
                return Err(format!(
                    "本地公式 OCR 推理服务意外退出（退出码 {:?}）。",
                    status.code()
                ));
            }
            if Self::health_ready(&probe_client, port, &api_key) {
                if !use_vulkan || confirmed.load(Ordering::Relaxed) {
                    return Ok(ActiveOcrService {
                        process,
                        _job: job,
                        port,
                        api_key,
                        model_path: model_path.to_path_buf(),
                        mmproj_path: mmproj_path.to_path_buf(),
                        preference: preference.to_string(),
                        backend: backend.to_string(),
                        last_used: Instant::now(),
                    });
                }
                let od = *offload_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                if Instant::now() >= od {
                    let _ = process.kill();
                    let _ = process.wait();
                    return Err("Vulkan GPU 卸载本地公式 OCR 模型未生效，自动回退 CPU。".into());
                }
            }
            std::thread::sleep(Duration::from_millis(120));
        }

        let _ = process.kill();
        let _ = process.wait();
        if self.closed.load(Ordering::SeqCst) {
            Err("应用正在关闭。".into())
        } else {
            Err("加载本地公式 OCR 模型超时，请重试。".into())
        }
    }

    fn ensure_started(&self, cancel: Option<&AtomicBool>) -> Result<(u16, String), String> {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            return Err("应用正在关闭。".into());
        }
        let status = self.check_ready()?;
        let pref = self
            .preference
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        {
            let mut guard = self.service.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut svc) = *guard {
                let alive = svc.process.try_wait().ok().flatten().is_none();
                if alive
                    && svc.model_path == status.model_path
                    && svc.mmproj_path == status.mmproj_path
                    && svc.preference == pref
                {
                    svc.last_used = Instant::now();
                    return Ok((svc.port, svc.api_key.clone()));
                }
            }
            if let Some(mut old) = guard.take() {
                let _ = old.process.kill();
                let _ = old.process.wait();
            }
        }

        let want_gpu = pref != "cpu";
        let svc = if want_gpu {
            match self.probe_vulkan() {
                Ok(dev) => match self.start_server(
                    &status.model_path,
                    &status.mmproj_path,
                    &pref,
                    "gpu",
                    Some(&dev),
                    cancel,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        if self.closed.load(Ordering::SeqCst)
                            || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                        {
                            return Err(e);
                        }
                        self.start_server(
                            &status.model_path,
                            &status.mmproj_path,
                            &pref,
                            "cpu",
                            None,
                            cancel,
                        )?
                    }
                },
                Err(_) => self.start_server(
                    &status.model_path,
                    &status.mmproj_path,
                    &pref,
                    "cpu",
                    None,
                    cancel,
                )?,
            }
        } else {
            self.start_server(
                &status.model_path,
                &status.mmproj_path,
                &pref,
                "cpu",
                None,
                cancel,
            )?
        };

        let mut guard = self.service.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            drop(guard);
            let mut svc = svc;
            let _ = svc.process.kill();
            let _ = svc.process.wait();
            return Err("应用正在关闭。".into());
        }
        let pair = (svc.port, svc.api_key.clone());
        *guard = Some(svc);
        Ok(pair)
    }

    /// Automatically unload the offline OCR server after `idle_minutes` of inactivity to free VRAM/RAM.
    pub fn unload_if_idle(&self, idle_minutes: i32) {
        if idle_minutes <= 0 {
            return;
        }
        let expired = {
            let guard = self.service.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .is_some_and(|svc| svc.last_used.elapsed() >= Duration::from_secs((idle_minutes as u64) * 60))
        };
        if expired {
            self.unload();
        }
    }

    fn stop_locked(&self) {
        if let Some(mut svc) = self
            .service
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = svc.process.kill();
            let _ = svc.process.wait();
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

impl Drop for LocalOcrEngine {
    fn drop(&mut self) {
        self.close();
    }
}
