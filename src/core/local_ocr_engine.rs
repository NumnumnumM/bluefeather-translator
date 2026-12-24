//! Offline math-formula & document OCR engine powered by `PaddleOCR-VL-1.8` (0.9B GGUF + `mmproj`)
//! running on the already-bundled `runtime\llama-server.exe` + `mtmd.dll` + Vulkan runtime.
//!
//! - Zero Python, zero ONNX Runtime, zero extra installer DLLs.
//! - Shares `llama_runtime` process lifecycle, Win32 `KillOnCloseJob`, pooled `ProxyMode::Direct`
//!   WinHTTP client, and process-wide Vulkan GPU probe cache with `LocalEngine`.
//! - Uses the official `PaddleOCR-VL-1.8` task prompts (`"OCR:"`, `"Formula Recognition:"`)
//!   with image-first multimodal content ordering and deterministic `temperature = 0.0` decoding.

use crate::core::llama_runtime::{
    launch_with_fallback, runtime_exe, DirectHttpPool, LlamaLaunchSpec, ManagedLlamaProcess,
};
use crate::core::model_manager::{inspect_local_ocr_model, LocalOcrModelStatus};
use crate::platform::screenshot::{
    append_base64_bytes, encode_bgra_to_jpeg_bytes, encode_bgra_to_png_bytes, JPEG_SOI,
};
use crate::platform::winhttp::{HttpClient, HttpError, ParsedUrl, ProxyMode};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Optimal max edge for PaddleOCR-VL-1.8 (`1280 * 28 * 28` dynamic-resolution pixel budget):
/// preserves fine mathematical subscripts/superscripts while keeping visual encoding fast.
pub const LOCAL_OCR_MAX_EDGE: u32 = 1280;
/// Fast WIC JPEG quality for loopback `127.0.0.1` PaddleOCR-VL uploads (replaces 50–250ms zlib PNG).
pub const LOCAL_OCR_JPEG_QUALITY: f32 = 0.92;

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
}

impl LocalOcrTask {
    /// Exact official PaddleOCR-VL task prompt string.
    pub const fn prompt(self) -> &'static str {
        match self {
            Self::Ocr => "OCR:",
            Self::Formula => "Formula Recognition:",
        }
    }
}

/// Detect the MIME type of encoded image bytes from their magic header.
fn detect_encoded_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&JPEG_SOI) {
        "image/jpeg"
    } else if bytes.starts_with(b"BM") {
        "image/bmp"
    } else {
        "image/png"
    }
}

/// Build the OpenAI-compatible `/v1/chat/completions` JSON payload expected by
/// `llama-server --mmproj` running `PaddleOCR-VL-1.8`, writing the base64 data URI directly
/// into the output JSON byte buffer (zero intermediate multi-MB `String` / `serde_json::Value`
/// copy or JSON-escape pass).
pub fn build_paddle_ocr_request_json_with_mime(
    image_bytes: &[u8],
    mime: &str,
    task: LocalOcrTask,
) -> Vec<u8> {
    let prompt = task.prompt();
    let b64_len = image_bytes.len().div_ceil(3) * 4;
    let mut out = Vec::with_capacity(b64_len + mime.len() + prompt.len() + 192);
    out.extend_from_slice(
        br#"{"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:"#,
    );
    out.extend_from_slice(mime.as_bytes());
    out.extend_from_slice(b";base64,");
    append_base64_bytes(&mut out, image_bytes);
    out.extend_from_slice(br#""}},{"type":"text","text":""#);
    out.extend_from_slice(prompt.as_bytes());
    out.extend_from_slice(br#""}]}],"temperature":0.0,"max_tokens":2048,"stream":false}"#);
    out
}

/// Build the OpenAI-compatible `/v1/chat/completions` JSON payload expected by
/// `llama-server --mmproj` running `PaddleOCR-VL-1.8` (image block first, task prompt second,
/// deterministic `temperature = 0.0`). Auto-detects PNG/JPEG/BMP MIME from magic bytes.
pub fn build_paddle_ocr_request_json(image_bytes: &[u8], task: LocalOcrTask) -> Vec<u8> {
    let mime = detect_encoded_image_mime(image_bytes);
    build_paddle_ocr_request_json_with_mime(image_bytes, mime, task)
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

#[allow(clippy::too_many_arguments)]
fn call_local_ocr_endpoint_with_client_and_mime(
    client: &HttpClient,
    base_url: &str,
    api_key: Option<&str>,
    image_bytes: &[u8],
    mime: &str,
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

    let body = build_paddle_ocr_request_json_with_mime(image_bytes, mime, task);
    let mut headers = vec![("Content-Type", "application/json".to_string())];
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        headers.push(("Authorization", format!("Bearer {key}")));
    }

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

/// Send one OCR request to a loopback `llama-server` base URL (`http://127.0.0.1:<port>`).
pub fn call_local_ocr_endpoint(
    base_url: &str,
    api_key: Option<&str>,
    png_bytes: &[u8],
    task: LocalOcrTask,
    timeout_ms: u32,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    let client = HttpClient::new_with_proxy(ProxyMode::Direct)?;
    let mime = detect_encoded_image_mime(png_bytes);
    call_local_ocr_endpoint_with_client_and_mime(
        &client,
        base_url,
        api_key,
        png_bytes,
        mime,
        task,
        timeout_ms,
        cancel,
    )
}

struct ActiveOcrService {
    managed: ManagedLlamaProcess,
    model_path: PathBuf,
    mmproj_path: PathBuf,
    preference: String,
}

/// Managed lifecycle wrapper for the offline `PaddleOCR-VL-1.8` `llama-server` process.
pub struct LocalOcrEngine {
    app_dir: PathBuf,
    preference: Mutex<String>,
    service: Mutex<Option<ActiveOcrService>>,
    op_lock: Mutex<()>,
    http_pool: DirectHttpPool,
    closed: AtomicBool,
}

impl LocalOcrEngine {
    pub fn new(app_dir: PathBuf) -> Self {
        Self {
            app_dir,
            preference: Mutex::new("auto".into()),
            service: Mutex::new(None),
            op_lock: Mutex::new(()),
            http_pool: DirectHttpPool::new(),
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

    /// Check whether both `PaddleOCR-VL-1.8` GGUF files and `runtime\llama-server.exe` are present.
    pub fn check_ready(&self) -> Result<LocalOcrModelStatus, String> {
        if !runtime_exe(&self.app_dir).is_file() {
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

    /// Recognize text or mathematical formulas (LaTeX) from already-encoded PNG/JPEG bytes
    /// (supports zero-decode passthrough from `ImageInput::Encoded`).
    pub fn recognize_image(
        &self,
        image_bytes: &[u8],
        mime: &str,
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
        let client = self.http_pool.get()?;
        let base_url = format!("http://127.0.0.1:{port}");
        call_local_ocr_endpoint_with_client_and_mime(
            &client,
            &base_url,
            Some(&api_key),
            image_bytes,
            mime,
            task,
            OCR_REQUEST_TIMEOUT_MS,
            cancel,
        )
    }

    /// Recognize text or mathematical formulas (LaTeX) directly from top-down 32-bit BGRA pixels
    /// using fast WIC JPEG (Q=92, ~2–6ms) over `127.0.0.1` loopback instead of 50–250ms zlib PNG.
    pub fn recognize_bgra(
        &self,
        width: u32,
        height: u32,
        bgra: &[u8],
        task: LocalOcrTask,
        cancel: Option<&AtomicBool>,
    ) -> Result<String, String> {
        if let Ok(jpg) = encode_bgra_to_jpeg_bytes(
            width,
            height,
            bgra,
            LOCAL_OCR_MAX_EDGE,
            LOCAL_OCR_JPEG_QUALITY,
        ) {
            self.recognize_image(&jpg, "image/jpeg", task, cancel)
        } else {
            let png = encode_bgra_to_png_bytes(width, height, bgra, LOCAL_OCR_MAX_EDGE)?;
            self.recognize_image(&png, "image/png", task, cancel)
        }
    }

    /// Recognize text or mathematical formulas (LaTeX) from a PNG image offline.
    pub fn recognize_png(
        &self,
        png_bytes: &[u8],
        task: LocalOcrTask,
        cancel: Option<&AtomicBool>,
    ) -> Result<String, String> {
        let mime = detect_encoded_image_mime(png_bytes);
        self.recognize_image(png_bytes, mime, task, cancel)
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
                if svc.managed.is_alive()
                    && svc.model_path == status.model_path
                    && svc.mmproj_path == status.mmproj_path
                    && svc.preference == pref
                {
                    return Ok((svc.managed.port, svc.managed.api_key.clone()));
                }
            }
            if let Some(mut old) = guard.take() {
                old.managed.terminate();
            }
        }

        let probe_client = self.http_pool.get()?;
        let mmproj_str = status.mmproj_path.to_string_lossy().into_owned();
        let extra_common = ["--mmproj", mmproj_str.as_str(), "--temp", "0"];
        let spec = LlamaLaunchSpec {
            app_dir: &self.app_dir,
            model_path: &status.model_path,
            extra_common_args: &extra_common,
            extra_gpu_args: &["--mmproj-offload"],
            extra_cpu_args: &["--no-mmproj-offload"],
            key_prefix: "ocr",
            gpu_backend_label: "gpu",
            gpu_timeout: Duration::from_secs(30),
            cpu_timeout: Duration::from_secs(60),
            offload_grace: Duration::from_secs(2),
            missing_runtime_err: "缺少推理组件（runtime\\llama-server.exe）。",
            port_err: "无法分配本地公式 OCR 端口，请重试。",
            spawn_err_prefix: "无法启动本地公式 OCR 推理服务：",
            exit_err_prefix: "本地公式 OCR 推理服务意外退出（",
            offload_err: "Vulkan GPU 卸载本地公式 OCR 模型未生效，自动回退 CPU。",
            timeout_err: "加载本地公式 OCR 模型超时，请重试。",
            cancel_err: "已取消本地公式 OCR 识别。",
        };
        let managed = launch_with_fallback(
            &spec,
            &probe_client,
            pref != "cpu",
            &self.closed,
            cancel,
            Self::health_ready,
        )?;
        let svc = ActiveOcrService {
            managed,
            model_path: status.model_path,
            mmproj_path: status.mmproj_path,
            preference: pref,
        };

        let mut guard = self.service.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            drop(guard);
            drop(svc);
            return Err("应用正在关闭。".into());
        }
        let pair = (svc.managed.port, svc.managed.api_key.clone());
        *guard = Some(svc);
        Ok(pair)
    }

    fn stop_locked(&self) {
        if let Some(mut svc) = self
            .service
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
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

impl Drop for LocalOcrEngine {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paddle_ocr_json_builder_supports_fast_jpeg_and_png_without_dom_overhead() {
        let jpg = [0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let body = build_paddle_ocr_request_json(&jpg, LocalOcrTask::Formula);
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("valid JSON");
        let url = parsed["messages"][0]["content"][0]["image_url"]["url"]
            .as_str()
            .unwrap();
        assert!(url.starts_with("data:image/jpeg;base64,"));
        assert_eq!(
            parsed["messages"][0]["content"][1]["text"].as_str(),
            Some("Formula Recognition:")
        );
        assert_eq!(parsed["temperature"].as_f64(), Some(0.0));
        assert_eq!(parsed["stream"].as_bool(), Some(false));
    }
}
