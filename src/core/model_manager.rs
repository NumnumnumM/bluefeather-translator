//! In-app local GGUF model catalog, disk scanner, and resumable WinHTTP SHA-256 downloader.

use crate::core::config::app_data_dir;
use crate::core::crypto::Sha256Hasher;
use crate::platform::lifecycle::rename_with_retry;
use crate::platform::winhttp::{HttpClient, HttpError, ParsedUrl, ProxyMode};
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const PROGRESS_THROTTLE: Duration = Duration::from_millis(60);
const DOWNLOAD_IO_BUF_BYTES: usize = 256 * 1024;
const FILE_HASH_BUF_BYTES: usize = 256 * 1024;

#[cfg(test)]
thread_local! {
    static SHA256_FILE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Clone, Copy)]
pub struct CatalogModel {
    pub id: &'static str,
    pub display_name: &'static str,
    pub file_name: &'static str,
    pub description: &'static str,
    pub approx_size_mb: u64,
    /// Primary backward-compatible download URL (first entry of `download_urls`).
    pub download_url: &'static str,
    /// Ordered candidate download URLs (domestic-friendly mirrors first, official HuggingFace fallback).
    pub download_urls: &'static [&'static str],
    pub expected_sha256: Option<&'static str>,
}

impl CatalogModel {
    /// Return the ordered list of candidate mirror URLs for this model.
    pub const fn candidate_urls(&self) -> &'static [&'static str] {
        self.download_urls
    }
}

const HY_MT2_1_8B_URLS: &[&str] = &[
    "https://www.modelscope.cn/models/Tencent-Hunyuan/Hy-MT2-1.8B-GGUF/resolve/ef1d40b8b315575d30d1eb6579996130b8fc0bb2/Hy-MT2-1.8B-Q4_K_M.gguf",
    "https://hf-mirror.com/tencent/Hy-MT2-1.8B-GGUF/resolve/main/Hy-MT2-1.8B-Q4_K_M.gguf?download=true",
    "https://huggingface.co/tencent/Hy-MT2-1.8B-GGUF/resolve/main/Hy-MT2-1.8B-Q4_K_M.gguf?download=true",
];

const HY_MT2_7B_URLS: &[&str] = &[
    "https://www.modelscope.cn/models/Tencent-Hunyuan/Hy-MT2-7B-GGUF/resolve/master/Hy-MT2-7B-Q4_K_M.gguf",
    "https://hf-mirror.com/tencent/Hy-MT2-7B-GGUF/resolve/main/Hy-MT2-7B-Q4_K_M.gguf?download=true",
    "https://huggingface.co/tencent/Hy-MT2-7B-GGUF/resolve/main/Hy-MT2-7B-Q4_K_M.gguf?download=true",
];

pub const MODEL_CATALOG: &[CatalogModel] = &[
    CatalogModel {
        id: "hy-mt2-1.8b",
        display_name: "Hy-MT2-1.8B · 极速推荐",
        file_name: "Hy-MT2-1.8B-Q4_K_M.gguf",
        description: "约 1.13 GB · 低显存占用、响应极快，适合日常划词与文档翻译",
        approx_size_mb: 1157,
        download_url: HY_MT2_1_8B_URLS[0],
        download_urls: HY_MT2_1_8B_URLS,
        expected_sha256: Some("dc5f44fcf1fa496ee7ad725982c0c8c553a4de00259b53af84c4b89fb0c06699"),
    },
    CatalogModel {
        id: "hy-mt2-7b",
        display_name: "Hy-MT2-7B · 高精度精翻",
        file_name: "Hy-MT2-7B-Q4_K_M.gguf",
        description: "约 4.45 GB · 学术与长文质量更高，建议 8 GB 以上显存",
        approx_size_mb: 4557,
        download_url: HY_MT2_7B_URLS[0],
        download_urls: HY_MT2_7B_URLS,
        expected_sha256: None,
    },
];

/// Paired GGUF + multimodal projector specification for offline formula/document OCR
/// powered by the bundled `llama-server.exe` + `mtmd.dll` + Vulkan runtime.
#[derive(Debug, Clone, Copy)]
pub struct LocalOcrModelSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    pub model_file: &'static str,
    pub model_size_bytes: u64,
    pub model_url: &'static str,
    pub model_sha256: &'static str,
    pub mmproj_file: &'static str,
    pub mmproj_size_bytes: u64,
    pub mmproj_url: &'static str,
    pub mmproj_sha256: &'static str,
}

impl LocalOcrModelSpec {
    pub const fn total_size_bytes(&self) -> u64 {
        self.model_size_bytes + self.mmproj_size_bytes
    }
}

pub const PADDLE_OCR_VL_SPEC: LocalOcrModelSpec = LocalOcrModelSpec {
    id: "paddleocr-vl-1.8",
    display_name: "PaddleOCR-VL-1.8 · 离线公式/文档 OCR",
    description: "约 1.69 GB（0.9B）· 复用内置 llama.cpp，离线高精度识别数学公式 LaTeX 与图文混排",
    model_file: "PaddleOCR-VL-1.8-GGUF.gguf",
    model_size_bytes: 935_768_736,
    model_url: "https://modelscope.cn/models/PaddlePaddle/PaddleOCR-VL-1.8-GGUF/resolve/master/PaddleOCR-VL-1.8-GGUF.gguf",
    model_sha256: "01583c92c074f87c87b6b79f40097848fdc79c752eb312dd77dfed4af61414ac",
    mmproj_file: "PaddleOCR-VL-1.8-GGUF-mmproj.gguf",
    mmproj_size_bytes: 881_770_560,
    mmproj_url: "https://modelscope.cn/models/PaddlePaddle/PaddleOCR-VL-1.8-GGUF/resolve/master/PaddleOCR-VL-1.8-GGUF-mmproj.gguf",
    mmproj_sha256: "7562bdda11508e21e988791409a01b2e65a7e7dd97d8ecd5baec475ec76ab567",
};

#[derive(Debug, Clone)]
pub struct LocalOcrModelStatus {
    pub installed: bool,
    pub model_path: PathBuf,
    pub mmproj_path: PathBuf,
    pub total_size_bytes: u64,
}

pub fn user_ocr_models_dir() -> PathBuf {
    user_models_dir().join("ocr")
}

/// Inspect a specific directory for both files of `spec` (validating `GGUF` magic on each).
pub fn inspect_local_ocr_model_in_dir(dir: &Path, spec: &LocalOcrModelSpec) -> LocalOcrModelStatus {
    let model_path = dir.join(spec.model_file);
    let mmproj_path = dir.join(spec.mmproj_file);
    let model_ok = model_path.is_file() && verify_gguf_magic(&model_path).is_ok();
    let mmproj_ok = mmproj_path.is_file() && verify_gguf_magic(&mmproj_path).is_ok();
    let total_size_bytes = if model_ok && mmproj_ok {
        fs::metadata(&model_path).map(|m| m.len()).unwrap_or(0)
            + fs::metadata(&mmproj_path).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };
    LocalOcrModelStatus {
        installed: model_ok && mmproj_ok,
        model_path,
        mmproj_path,
        total_size_bytes,
    }
}

/// Inspect standard OCR model directories (`%LOCALAPPDATA%\Bluefeather-Translator\models\ocr`
/// and `<app_dir>/model/ocr`) for installed `PaddleOCR-VL-1.8` paired GGUF + mmproj weights.
pub fn inspect_local_ocr_model(app_dir: &Path) -> LocalOcrModelStatus {
    let user_dir = user_ocr_models_dir();
    let user_status = inspect_local_ocr_model_in_dir(&user_dir, &PADDLE_OCR_VL_SPEC);
    if user_status.installed {
        return user_status;
    }
    let bundled_dir = app_dir.join("model").join("ocr");
    let bundled_status = inspect_local_ocr_model_in_dir(&bundled_dir, &PADDLE_OCR_VL_SPEC);
    if bundled_status.installed {
        return bundled_status;
    }
    user_status
}

#[derive(Debug, Clone)]
pub struct LocalModelInfo {
    pub file_name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub catalog_id: Option<&'static str>,
    pub display_name: String,
}

pub fn user_models_dir() -> PathBuf {
    app_data_dir().join("models")
}

/// Scan `<app_dir>/model` and `%LOCALAPPDATA%\Bluefeather-Translator\models` for `.gguf` files.
pub fn scan_local_models(app_dir: &Path) -> Vec<LocalModelInfo> {
    let mut dirs = vec![app_dir.join("model"), user_models_dir()];
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.is_empty() {
            let p1 = PathBuf::from(&local)
                .join("Programs")
                .join("Bluefeather-Translator")
                .join("model");
            let p2 = PathBuf::from(&local)
                .join("Programs")
                .join("HyMT-Translate")
                .join("model");
            for d in [p1, p2] {
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();

    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let is_gguf = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("gguf"));
            if !is_gguf {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
                continue;
            };
            let key = fname.to_ascii_lowercase();
            // Never list multimodal projectors or dedicated PaddleOCR-VL OCR weights as translation models.
            if key.contains("mmproj") || key.starts_with("paddleocr-vl") {
                continue;
            }
            if !seen_names.insert(key) {
                continue;
            }
            let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let cat = MODEL_CATALOG
                .iter()
                .find(|c| c.file_name.eq_ignore_ascii_case(&fname));
            let display_name = cat
                .map(|c| c.display_name.to_string())
                .unwrap_or_else(|| fname.clone());
            out.push(LocalModelInfo {
                file_name: fname,
                path,
                size_bytes,
                catalog_id: cat.map(|c| c.id),
                display_name,
            });
        }
    }
    out.sort_by_key(|a| a.file_name.to_lowercase());
    out
}

pub fn format_size_human(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GB {
        format!("{:.2} GB", bytes as f64 / GB)
    } else if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

/// Parse an HTTP `Content-Range` header (`bytes <start>-<end>/<total|*>`)
/// into `(start, end, optional_total)`.
pub fn parse_content_range(header: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = header.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes ") {
        return None;
    }
    let rest = trimmed[6..].trim();
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.trim().split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total_str = total_part.trim();
    let total = if total_str == "*" {
        None
    } else {
        let t = total_str.parse::<u64>().ok()?;
        if end >= t {
            return None;
        }
        Some(t)
    };
    Some((start, end, total))
}

/// Validate an optional `Content-Range` header on an HTTP 206 resume response.
/// Returns `Ok(Option<total_bytes>)` when valid (or absent on legacy servers),
/// and `Err(...)` when malformed or mismatched with `expected_offset`.
pub fn validate_resume_content_range(
    content_range: Option<&str>,
    expected_offset: u64,
) -> Result<Option<u64>, String> {
    let Some(raw) = content_range.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let (start, _end, total) = parse_content_range(raw)
        .ok_or_else(|| format!("模型服务器返回了无效的 Content-Range 头：{raw}"))?;
    if start != expected_offset {
        return Err(format!(
            "断点续传偏移不匹配（期望 {expected_offset}，服务器返回 {start}）。"
        ));
    }
    Ok(total)
}

const GGUF_HEADER_BYTES: usize = 24;
const GGUF_MAX_TENSOR_COUNT: u64 = 1_000_000;
const GGUF_MAX_METADATA_KV_COUNT: u64 = 1_000_000;

/// Extract a 64-character lowercase hex SHA-256 digest from HuggingFace / LFS mirror
/// response headers (`X-Linked-Etag` preferred, falling back to `ETag`).
/// Ignores non-SHA-256 ETags (such as 32-hex MD5 or multipart ETags like `"abc-12"`).
pub fn extract_lfs_sha256_from_headers(
    linked_etag: Option<&str>,
    etag: Option<&str>,
) -> Option<String> {
    let parse_one = |raw: &str| -> Option<String> {
        let mut s = raw.trim();
        if let Some(rest) = s.strip_prefix("W/").or_else(|| s.strip_prefix("w/")) {
            s = rest.trim();
        }
        let unquoted = s.trim_matches('"').trim();
        if unquoted.len() == 64 && unquoted.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some(unquoted.to_ascii_lowercase())
        } else {
            None
        }
    };
    linked_etag
        .and_then(parse_one)
        .or_else(|| etag.and_then(parse_one))
}

fn is_html_content_type(content_type: &str) -> bool {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(media.as_str(), "text/html" | "application/xhtml+xml")
}

/// Deep GGUF binary header verification:
/// - 4-byte `GGUF` magic
/// - Supported format `version` (`2` or `3`)
/// - Non-zero, bounded `tensor_count` (`1..=1_000_000`)
/// - Bounded `metadata_kv_count` (`<= 1_000_000`)
/// - File length strictly larger than the 24-byte header
pub fn verify_gguf_magic(path: &Path) -> Result<(), String> {
    let mut file = fs::File::open(path).map_err(|e| format!("无法校验模型文件：{e}"))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("无法读取模型文件大小：{e}"))?
        .len();
    if file_len <= GGUF_HEADER_BYTES as u64 {
        return Err("下载的模型文件不完整或已损坏（GGUF 文件头过短）。".into());
    }
    let mut header = [0u8; GGUF_HEADER_BYTES];
    file.read_exact(&mut header)
        .map_err(|_| "下载的模型文件不完整或已损坏（缺少 GGUF 文件头）。".to_string())?;
    if &header[0..4] != b"GGUF" {
        return Err("下载的文件不是有效的 GGUF 模型（可能被网络代理或错误页面拦截）。".into());
    }
    let version = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if !(2..=3).contains(&version) {
        return Err(format!(
            "下载的模型文件 GGUF 版本不受支持（version={version}，仅支持 v2/v3）。"
        ));
    }
    let tensor_count = u64::from_le_bytes([
        header[8], header[9], header[10], header[11], header[12], header[13], header[14],
        header[15],
    ]);
    if tensor_count == 0 || tensor_count > GGUF_MAX_TENSOR_COUNT {
        return Err(format!(
            "下载的 GGUF 模型张量数量异常（tensor_count={tensor_count}），文件可能已损坏。"
        ));
    }
    let metadata_kv_count = u64::from_le_bytes([
        header[16], header[17], header[18], header[19], header[20], header[21], header[22],
        header[23],
    ]);
    if metadata_kv_count > GGUF_MAX_METADATA_KV_COUNT {
        return Err(format!(
            "下载的 GGUF 模型元数据数量异常（metadata_kv_count={metadata_kv_count}），文件可能已损坏。"
        ));
    }
    Ok(())
}

/// Download a GGUF file into `dest_dir` with HTTP `Range` resume support on a `.part` file,
/// streaming progress callbacks `(downloaded, total)`, cancellation, size/GGUF/SHA-256 (pinned +
/// dynamic LFS `X-Linked-Etag`/`ETag`) verification, atomic replacement preserving any prior good
/// `.gguf` on failure, and an explicit WinHTTP [`ProxyMode`].
pub fn download_model_resumable_with_proxy(
    url_str: &str,
    file_name: &str,
    dest_dir: &Path,
    expected_sha256: Option<&str>,
    proxy_mode: ProxyMode,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    let mut known_total = None;
    download_model_resumable_inner(
        url_str,
        file_name,
        dest_dir,
        expected_sha256,
        &mut known_total,
        proxy_mode,
        cancel,
        on_progress,
    )
}

fn is_retryable_proxy_error(err: &str) -> bool {
    err.contains("超时")
        || err.contains("无法连接")
        || err.contains("下载中断")
        || err.contains("未完整")
}

/// Download a GGUF model trying each candidate URL in `urls` in order (e.g. domestic mirrors
/// first, then official fallback). On each source, when `proxy_mode == ProxyMode::Auto` hits a
/// network/proxy/timeout error on a non-loopback host, automatically retries `ProxyMode::Direct`.
///
/// Cross-mirror `.part` resume: if a previous mirror downloaded valid partial bytes and reported a
/// total file size `T`, the next mirror seamlessly continues via HTTP `Range` whenever its
/// `Content-Range` / total size matches `T`; HTML error pages or mismatched mirrors are safely
/// discarded/restarted without ever corrupting an existing `.gguf` file.
pub fn download_model_from_sources_with_proxy(
    urls: &[&str],
    file_name: &str,
    dest_dir: &Path,
    expected_sha256: Option<&str>,
    proxy_mode: ProxyMode,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    if urls.is_empty() {
        return Err("未配置有效的模型下载地址。".into());
    }
    let mut known_total: Option<u64> = None;
    let mut last_err = String::from("所有模型镜像源均下载失败，请检查网络或代理设置。");

    for &url in urls {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消下载（已保留断点，下次可续传）。".into());
        }
        match download_model_resumable_inner(
            url,
            file_name,
            dest_dir,
            expected_sha256,
            &mut known_total,
            proxy_mode,
            cancel,
            on_progress,
        ) {
            Ok(path) => return Ok(path),
            Err(first_err) => {
                if cancel.load(Ordering::Relaxed) || first_err.contains("已取消下载") {
                    return Err(first_err);
                }
                let is_non_loopback = ParsedUrl::parse(url)
                    .is_ok_and(|u| !crate::platform::winhttp::is_loopback_host(&u.host));
                if proxy_mode == ProxyMode::Auto
                    && is_non_loopback
                    && is_retryable_proxy_error(&first_err)
                {
                    match download_model_resumable_inner(
                        url,
                        file_name,
                        dest_dir,
                        expected_sha256,
                        &mut known_total,
                        ProxyMode::Direct,
                        cancel,
                        on_progress,
                    ) {
                        Ok(path) => return Ok(path),
                        Err(direct_err) => {
                            if cancel.load(Ordering::Relaxed) || direct_err.contains("已取消下载") {
                                return Err(direct_err);
                            }
                            last_err = direct_err;
                        }
                    }
                } else {
                    last_err = first_err;
                }
            }
        }
    }
    Err(last_err)
}

#[allow(clippy::too_many_arguments)]
fn download_model_resumable_inner(
    url_str: &str,
    file_name: &str,
    dest_dir: &Path,
    expected_sha256: Option<&str>,
    known_total: &mut Option<u64>,
    proxy_mode: ProxyMode,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消下载。".into());
    }
    fs::create_dir_all(dest_dir).map_err(|e| format!("无法创建模型目录：{e}"))?;
    let final_path = dest_dir.join(file_name);
    let part_path = dest_dir.join(format!("{file_name}.part"));

    let parsed = ParsedUrl::parse(url_str)?;
    let client = HttpClient::new_with_proxy(proxy_mode)?;

    // Bounded loop (at most 1 clean restart from offset 0 on HTTP 416, mismatched 206 Content-Range,
    // or cross-mirror total size mismatch).
    let mut force_restart = false;
    let (mut stream, start_offset, total_bytes, header_lfs_sha256) = 'attempt: {
        for attempt in 0..=1u8 {
            if cancel.load(Ordering::Relaxed) {
                return Err("已取消下载。".into());
            }
            let existing_len = if force_restart {
                0
            } else {
                fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0)
            };

            let mut headers = Vec::new();
            if existing_len > 0 {
                headers.push(("Range", format!("bytes={existing_len}-")));
            }
            let stream = client
                .get_download_stream(&parsed, &headers, 60_000, Some(cancel))
                .map_err(|e| match e {
                    HttpError::Cancelled => "已取消下载。".to_string(),
                    HttpError::Timeout => "下载超时，请检查网络后重试（已保留断点）。".to_string(),
                    HttpError::TlsCert => "TLS 证书验证失败。".to_string(),
                    _ => "无法连接模型下载服务器，请检查网络或代理设置。".to_string(),
                })?;

            // Immediately reject HTML proxy/CDN error pages without touching existing .gguf or valid .part.
            if matches!(stream.status, 200 | 206) && is_html_content_type(&stream.content_type) {
                return Err(
                    "下载的文件不是有效的 GGUF 模型（服务器返回了 HTML 错误页面）。".into(),
                );
            }

            let lfs_sha = extract_lfs_sha256_from_headers(
                stream.linked_etag.as_deref(),
                stream.etag.as_deref(),
            );
            // Cross-check pinned expected_sha256 against server's LFS SHA-256 before downloading gigabytes.
            if let (Some(pinned), Some(remote)) = (expected_sha256, lfs_sha.as_deref()) {
                if !pinned.eq_ignore_ascii_case(remote) {
                    return Err(format!(
                        "镜像源 LFS SHA-256 与官方校验和不匹配（期望 {pinned}，远端 {remote}）。"
                    ));
                }
            }

            match stream.status {
                206 => {
                    let content_range_header = stream.content_range.as_deref();
                    match validate_resume_content_range(content_range_header, existing_len) {
                        Ok(range_total) => {
                            let total = range_total
                                .or_else(|| {
                                    stream
                                        .content_length
                                        .map(|n| existing_len.saturating_add(n))
                                })
                                .unwrap_or(0);
                            // When resuming across mirrors, ensure the new mirror's total matches the prior mirror.
                            if let (Some(prev_total), true) = (*known_total, total > 0) {
                                if prev_total != total {
                                    drop(stream);
                                    let _ = fs::remove_file(&part_path);
                                    *known_total = None;
                                    if attempt == 0 {
                                        force_restart = true;
                                        continue;
                                    }
                                    return Err(format!(
                                        "跨镜像断点总大小不一致（先前 {prev_total}，当前 {total}）。"
                                    ));
                                }
                            }
                            if total > 0 {
                                *known_total = Some(total);
                            }
                            break 'attempt (stream, existing_len, total, lfs_sha);
                        }
                        Err(err) => {
                            drop(stream);
                            let _ = fs::remove_file(&part_path);
                            *known_total = None;
                            if attempt == 0 {
                                force_restart = true;
                                continue;
                            }
                            return Err(err);
                        }
                    }
                }
                200 => {
                    let total = stream.content_length.unwrap_or(0);
                    if total > 0 {
                        *known_total = Some(total);
                    }
                    break 'attempt (stream, 0, total, lfs_sha);
                }
                416 if existing_len > 0 && attempt == 0 => {
                    // Range not satisfiable: discard stale .part and restart cleanly once.
                    drop(stream);
                    let _ = fs::remove_file(&part_path);
                    *known_total = None;
                    force_restart = true;
                    continue;
                }
                code => return Err(format!("模型服务器返回错误状态码 HTTP {code}。")),
            }
        }
        return Err("模型下载断点重试失败，请稍后重试。".into());
    };

    let effective_sha = expected_sha256.or(header_lfs_sha256.as_deref());
    // When downloading from byte 0, compute CNG SHA-256 in-flight as chunks stream to `.part`
    // so multi-GB models finish verification in 0.00s with zero post-download disk re-read.
    let mut stream_hasher = (start_offset == 0 && effective_sha.is_some()).then(Sha256Hasher::new);

    let raw_file = if start_offset > 0 {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&part_path)
            .map_err(|e| format!("无法打开断点文件：{e}"))?;
        f.seek(SeekFrom::Start(start_offset))
            .map_err(|e| format!("无法定位断点位置：{e}"))?;
        f
    } else {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part_path)
            .map_err(|e| format!("无法创建下载临时文件：{e}"))?
    };
    let mut writer = BufWriter::with_capacity(DOWNLOAD_IO_BUF_BYTES, raw_file);

    let mut downloaded = start_offset;
    let mut last_emit_time = Instant::now();
    let mut last_emit_bytes = downloaded;
    on_progress(downloaded, total_bytes);
    let mut buf = vec![0u8; DOWNLOAD_IO_BUF_BYTES];
    stream.with_cancel_watcher(Some(cancel), |stream| -> Result<(), String> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = writer.flush();
                return Err("已取消下载（已保留断点，下次可续传）。".into());
            }
            match stream.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    writer
                        .write_all(&buf[..n])
                        .map_err(|e| format!("写入模型文件失败（磁盘空间不足？）：{e}"))?;
                    if let Some(ref mut hasher) = stream_hasher {
                        hasher.update(&buf[..n]);
                    }
                    downloaded = downloaded.saturating_add(n as u64);
                    if last_emit_time.elapsed() >= PROGRESS_THROTTLE {
                        on_progress(downloaded, total_bytes.max(downloaded));
                        last_emit_time = Instant::now();
                        last_emit_bytes = downloaded;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    let _ = writer.flush();
                    return Err("已取消下载（已保留断点，下次可续传）。".into());
                }
                Err(e) => {
                    let _ = writer.flush();
                    return Err(format!("下载中断（已保留断点）：{e}"));
                }
            }
        }
    })?;
    if downloaded != last_emit_bytes {
        on_progress(downloaded, total_bytes.max(downloaded));
    }
    writer
        .flush()
        .map_err(|e| format!("写入模型文件失败（磁盘空间不足？）：{e}"))?;
    let file = writer
        .into_inner()
        .map_err(|e| format!("写入模型文件失败（磁盘空间不足？）：{}", e.error()))?;
    file.sync_all()
        .map_err(|e| format!("同步模型文件到磁盘失败：{e}"))?;
    drop(file);

    // 1. Verify completeness BEFORE touching any existing valid model file.
    if downloaded == 0 {
        let _ = fs::remove_file(&part_path);
        *known_total = None;
        return Err("模型下载内容为空，未替换现有模型文件。".into());
    }
    if total_bytes > 0 && downloaded != total_bytes {
        if downloaded < total_bytes {
            return Err(format!(
                "模型下载未完整（已下载 {} / {}），已保留断点，请重试续传。",
                format_size_human(downloaded),
                format_size_human(total_bytes)
            ));
        }
        let _ = fs::remove_file(&part_path);
        *known_total = None;
        return Err(format!(
            "模型下载大小异常（期望 {}，实际 {}），已清理损坏文件。",
            format_size_human(total_bytes),
            format_size_human(downloaded)
        ));
    }

    // 2. Verify pinned SHA-256, dynamic LFS header SHA-256 (X-Linked-Etag / 64-hex ETag),
    // and deep GGUF v2/v3 header BEFORE replacing any existing valid model.
    if let Some(expected) = effective_sha {
        let actual = match stream_hasher.take() {
            Some(hasher) => hasher.finalize_hex(),
            None => sha256_file(&part_path)?,
        };
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = fs::remove_file(&part_path);
            *known_total = None;
            return Err(format!(
                "模型文件 SHA-256 校验失败（期望 {expected}，实际 {actual}），已清理损坏文件。"
            ));
        }
    }
    if expected_sha256.is_none() {
        if let Err(e) = verify_gguf_magic(&part_path) {
            let _ = fs::remove_file(&part_path);
            *known_total = None;
            return Err(e);
        }
    }

    // 3. Replace existing model safely with backup & rollback on rename failure.
    if final_path.exists() {
        let backup_path = dest_dir.join(format!("{file_name}.bak"));
        let _ = fs::remove_file(&backup_path);
        rename_with_retry(&final_path, &backup_path)
            .map_err(|e| format!("无法备份旧模型文件：{e}"))?;
        if let Err(e) = rename_with_retry(&part_path, &final_path) {
            let _ = rename_with_retry(&backup_path, &final_path);
            return Err(format!("保存模型文件失败：{e}"));
        }
        let _ = fs::remove_file(&backup_path);
    } else {
        rename_with_retry(&part_path, &final_path)
            .map_err(|e| format!("保存模型文件失败：{e}"))?;
    }
    Ok(final_path)
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    #[cfg(test)]
    SHA256_FILE_CALLS.with(|c| c.set(c.get() + 1));

    let mut file = fs::File::open(path).map_err(|e| format!("校验打开失败：{e}"))?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = vec![0u8; FILE_HASH_BUF_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("校验读取失败：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

fn is_valid_installed_file(path: &Path, expected_sha256: Option<&str>) -> bool {
    if !path.is_file() || verify_gguf_magic(path).is_err() {
        return false;
    }
    match expected_sha256 {
        Some(exp) if !exp.is_empty() => sha256_file(path)
            .map(|actual| actual.eq_ignore_ascii_case(exp))
            .unwrap_or(false),
        _ => true,
    }
}

/// Download both paired GGUF files (language decoder + `mmproj` vision projector) of a
/// [`LocalOcrModelSpec`] into `dest_dir` with HTTP `Range` resume, combined progress,
/// GGUF magic + SHA-256 verification, and automatic `Direct` retry when `ProxyMode::Auto`
/// hits a proxy/network error (helps China ModelScope downloads when an overseas proxy is active).
pub fn download_local_ocr_model_with_proxy(
    dest_dir: &Path,
    spec: &LocalOcrModelSpec,
    proxy_mode: ProxyMode,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<(PathBuf, PathBuf), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消下载。".into());
    }
    fs::create_dir_all(dest_dir).map_err(|e| format!("无法创建 OCR 模型目录：{e}"))?;

    let combined_total = spec.total_size_bytes();
    let model_dest = dest_dir.join(spec.model_file);
    let mmproj_dest = dest_dir.join(spec.mmproj_file);

    let download_one = |url: &str,
                        file_name: &str,
                        expected_sha: Option<&str>,
                        base_offset: u64,
                        fallback_file_size: u64,
                        on_progress: &mut dyn FnMut(u64, u64)|
     -> Result<PathBuf, String> {
        let mut cb = |dl: u64, tot: u64| {
            let eff_total = combined_total.max(base_offset.saturating_add(tot.max(fallback_file_size)));
            on_progress(base_offset.saturating_add(dl), eff_total);
        };
        match download_model_resumable_with_proxy(
            url,
            file_name,
            dest_dir,
            expected_sha,
            proxy_mode,
            cancel,
            &mut cb,
        ) {
            Ok(p) => Ok(p),
            Err(first_err) => {
                let is_non_loopback = ParsedUrl::parse(url)
                    .is_ok_and(|u| !crate::platform::winhttp::is_loopback_host(&u.host));
                if proxy_mode == ProxyMode::Auto
                    && is_non_loopback
                    && !cancel.load(Ordering::Relaxed)
                    && (first_err.contains("超时")
                        || first_err.contains("无法连接")
                        || first_err.contains("下载中断"))
                {
                    download_model_resumable_with_proxy(
                        url,
                        file_name,
                        dest_dir,
                        expected_sha,
                        ProxyMode::Direct,
                        cancel,
                        &mut cb,
                    )
                } else {
                    Err(first_err)
                }
            }
        }
    };

    let model_sha = (!spec.model_sha256.is_empty()).then_some(spec.model_sha256);
    let mmproj_sha = (!spec.mmproj_sha256.is_empty()).then_some(spec.mmproj_sha256);

    let model_path = if is_valid_installed_file(&model_dest, model_sha) {
        let sz = fs::metadata(&model_dest).map(|m| m.len()).unwrap_or(spec.model_size_bytes);
        on_progress(sz, combined_total.max(sz));
        model_dest
    } else {
        download_one(
            spec.model_url,
            spec.model_file,
            model_sha,
            0,
            spec.model_size_bytes,
            on_progress,
        )?
    };

    let model_actual = fs::metadata(&model_path)
        .map(|m| m.len())
        .unwrap_or(spec.model_size_bytes);
    let mmproj_path = if is_valid_installed_file(&mmproj_dest, mmproj_sha) {
        let sz = fs::metadata(&mmproj_dest).map(|m| m.len()).unwrap_or(spec.mmproj_size_bytes);
        on_progress(
            model_actual.saturating_add(sz),
            model_actual.saturating_add(sz),
        );
        mmproj_dest
    } else {
        download_one(
            spec.mmproj_url,
            spec.mmproj_file,
            mmproj_sha,
            model_actual,
            spec.mmproj_size_bytes,
            on_progress,
        )?
    };

    let final_total = fs::metadata(&model_path).map(|m| m.len()).unwrap_or(0)
        + fs::metadata(&mmproj_path).map(|m| m.len()).unwrap_or(0);
    on_progress(final_total, final_total.max(1));
    Ok((model_path, mmproj_path))
}

/// Remove installed `PaddleOCR-VL` paired GGUF + mmproj files (and any leftover `.part` files).
pub fn delete_local_ocr_model(app_dir: &Path) -> Result<(), String> {
    let dirs = [user_ocr_models_dir(), app_dir.join("model").join("ocr")];
    let names = [
        PADDLE_OCR_VL_SPEC.model_file.to_string(),
        format!("{}.part", PADDLE_OCR_VL_SPEC.model_file),
        PADDLE_OCR_VL_SPEC.mmproj_file.to_string(),
        format!("{}.part", PADDLE_OCR_VL_SPEC.mmproj_file),
    ];
    for dir in dirs {
        for name in &names {
            let p = dir.join(name);
            if p.exists() {
                fs::remove_file(&p)
                    .map_err(|e| format!("无法删除 OCR 模型文件（{}）：{e}", p.display()))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "bf-mm-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn parse_and_validate_content_range_checks_offset_and_total() {
        assert_eq!(
            parse_content_range("bytes 4096-8191/12345"),
            Some((4096, 8191, Some(12345)))
        );
        assert_eq!(parse_content_range("bytes 0-99/*"), Some((0, 99, None)));
        assert_eq!(parse_content_range("bytes 100-50/200"), None);
        assert_eq!(parse_content_range("bytes 0-200/200"), None);
        assert_eq!(parse_content_range("items 0-10/20"), None);

        assert_eq!(
            validate_resume_content_range(Some("bytes 4096-12344/12345"), 4096).unwrap(),
            Some(12345)
        );
        assert!(validate_resume_content_range(Some("bytes 0-12344/12345"), 4096).is_err());
        assert!(validate_resume_content_range(Some("invalid"), 4096).is_err());
        assert_eq!(validate_resume_content_range(None, 4096).unwrap(), None);
    }

    fn make_valid_gguf(version: u32, tensors: u64, kvs: u64, tail: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + tail.len());
        out.extend_from_slice(b"GGUF");
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&tensors.to_le_bytes());
        out.extend_from_slice(&kvs.to_le_bytes());
        out.extend_from_slice(tail);
        out
    }

    #[test]
    fn rejects_html_and_truncated_downloads_without_deleting_existing_gguf() {
        let valid_payload = make_valid_gguf(3, 32, 16, b"-new-valid-model-data");
        let valid_payload_srv = valid_payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                match path {
                    "/html" => {
                        let body = b"<!DOCTYPE html><html>Proxy error</html>";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(body);
                    }
                    "/truncated" => {
                        // Advertise 4096 bytes but close after only 128 bytes of GGUF data
                        let mut body = make_valid_gguf(3, 32, 16, &[]);
                        body.resize(128, 0xAB);
                        let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n";
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(&body);
                    }
                    "/valid" => {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            valid_payload_srv.len()
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(&valid_payload_srv);
                    }
                    _ => {}
                }
                let _ = conn.flush();
            }
        });

        let dir = tmp_dir("integrity");
        let existing = dir.join("Hy-MT2-1.8B-Q4_K_M.gguf");
        let existing_bytes = make_valid_gguf(3, 16, 8, b"-existing-working-model");
        fs::write(&existing, &existing_bytes).unwrap();
        let cancel = AtomicBool::new(false);

        // 1. HTML error page rejected -> existing .gguf preserved & .part cleaned up
        let err_html = download_model_resumable_with_proxy(
            &format!("http://127.0.0.1:{port}/html"),
            "Hy-MT2-1.8B-Q4_K_M.gguf",
            &dir,
            None,
            ProxyMode::Direct,
            &cancel,
            &mut |_, _| {},
        )
        .expect_err("HTML payload must be rejected");
        assert!(err_html.contains("GGUF"), "got: {err_html}");
        assert_eq!(fs::read(&existing).unwrap(), existing_bytes);
        assert!(!dir.join("Hy-MT2-1.8B-Q4_K_M.gguf.part").exists());

        // 2. Truncated GGUF rejected -> existing .gguf preserved & .part retained for resume
        let err_trunc = download_model_resumable_with_proxy(
            &format!("http://127.0.0.1:{port}/truncated"),
            "Hy-MT2-1.8B-Q4_K_M.gguf",
            &dir,
            None,
            ProxyMode::Direct,
            &cancel,
            &mut |_, _| {},
        )
        .expect_err("truncated download must be rejected");
        assert!(err_trunc.contains("未完整"), "got: {err_trunc}");
        assert_eq!(fs::read(&existing).unwrap(), existing_bytes);
        assert!(dir.join("Hy-MT2-1.8B-Q4_K_M.gguf.part").exists());
        let _ = fs::remove_file(dir.join("Hy-MT2-1.8B-Q4_K_M.gguf.part"));

        // 3. Complete valid GGUF replaces existing cleanly
        let ok = download_model_resumable_with_proxy(
            &format!("http://127.0.0.1:{port}/valid"),
            "Hy-MT2-1.8B-Q4_K_M.gguf",
            &dir,
            None,
            ProxyMode::Direct,
            &cancel,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(ok, existing);
        assert_eq!(fs::read(&existing).unwrap(), valid_payload);

        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_416_retries_at_most_once_and_progress_is_throttled() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);

        let mut big_gguf = make_valid_gguf(3, 64, 24, &[]);
        big_gguf.resize(1024 * 1024, 0x42); // 1 MiB (16 x 64 KB chunks)
        let big_clone = big_gguf.clone();

        let srv = thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let mut has_range = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("range:") {
                        has_range = true;
                    }
                }
                hits_bg.fetch_add(1, Ordering::Relaxed);
                match path {
                    "/recover-416" => {
                        if has_range {
                            let _ = conn.write_all(
                                b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        } else {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                big_clone.len()
                            );
                            let _ = conn.write_all(hdr.as_bytes());
                            let _ = conn.write_all(&big_clone);
                        }
                    }
                    "/always-416" => {
                        let _ = conn.write_all(
                            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    _ => {}
                }
                let _ = conn.flush();
            }
        });

        let dir = tmp_dir("416-throttle");
        let cancel = AtomicBool::new(false);

        // 1. Stale .part triggers 416 -> single bounded restart succeeds, and 1 MiB download throttles callbacks
        fs::write(dir.join("m.gguf.part"), b"stale-part").unwrap();
        let mut events = Vec::new();
        let path = download_model_resumable_with_proxy(
            &format!("http://127.0.0.1:{port}/recover-416"),
            "m.gguf",
            &dir,
            None,
            ProxyMode::Direct,
            &cancel,
            &mut |d, t| events.push((d, t)),
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap().len(), big_gguf.len());
        assert_eq!(events.last().copied(), Some((big_gguf.len() as u64, big_gguf.len() as u64)));
        assert!(
            events.len() <= 8,
            "expected throttled progress callbacks for 1 MiB localhost transfer, got {}",
            events.len()
        );

        // 2. Persistent 416 terminates after max 1 retry (2 requests total)
        let before = hits.load(Ordering::Relaxed);
        fs::write(dir.join("fail.gguf.part"), b"stale-part").unwrap();
        let err = download_model_resumable_with_proxy(
            &format!("http://127.0.0.1:{port}/always-416"),
            "fail.gguf",
            &dir,
            None,
            ProxyMode::Direct,
            &cancel,
            &mut |_, _| {},
        )
        .expect_err("persistent 416 must fail after bounded retry");
        assert!(err.contains("416"), "got: {err}");
        assert_eq!(hits.load(Ordering::Relaxed) - before, 2);

        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_206_mismatched_content_range_triggers_clean_restart() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let full_payload = make_valid_gguf(3, 16, 8, b"-clean-restarted-model-payload");
        let payload_bg = full_payload.clone();

        let srv = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let mut has_range = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("range:") {
                        has_range = true;
                    }
                }
                hits_bg.fetch_add(1, Ordering::Relaxed);
                if has_range {
                    // Intentionally lie about start offset (bytes 0-... instead of bytes 10-...)
                    let bad = b"corrupted-slice";
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bad.len() - 1,
                        payload_bg.len(),
                        bad.len()
                    );
                    let _ = conn.write_all(hdr.as_bytes());
                    let _ = conn.write_all(bad);
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_bg.len()
                    );
                    let _ = conn.write_all(hdr.as_bytes());
                    let _ = conn.write_all(&payload_bg);
                }
                let _ = conn.flush();
            }
        });

        let dir = tmp_dir("206-range");
        fs::write(dir.join("resume.gguf.part"), b"0123456789").unwrap();
        let cancel = AtomicBool::new(false);
        let path = download_model_resumable_with_proxy(
            &format!("http://127.0.0.1:{port}/resume.gguf"),
            "resume.gguf",
            &dir,
            None,
            ProxyMode::Direct,
            &cancel,
            &mut |_, _| {},
        )
        .expect("mismatched 206 Content-Range must cleanly restart and succeed");

        assert_eq!(hits.load(Ordering::Relaxed), 2);
        assert_eq!(fs::read(&path).unwrap(), full_payload);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_exposes_domestic_mirrors_and_pinned_sha256() {
        let m18 = MODEL_CATALOG
            .iter()
            .find(|m| m.id == "hy-mt2-1.8b")
            .expect("hy-mt2-1.8b present");
        assert!(m18.candidate_urls().len() >= 3);
        assert!(m18
            .candidate_urls()
            .iter()
            .any(|u| u.contains("modelscope.cn")));
        assert!(m18
            .candidate_urls()
            .iter()
            .any(|u| u.contains("hf-mirror.com")));
        assert!(m18
            .candidate_urls()
            .iter()
            .any(|u| u.contains("huggingface.co")));
        assert_eq!(m18.expected_sha256.map(str::len), Some(64));

        let m7 = MODEL_CATALOG
            .iter()
            .find(|m| m.id == "hy-mt2-7b")
            .expect("hy-mt2-7b present");
        assert!(m7.candidate_urls().len() >= 3);
        assert!(m7
            .candidate_urls()
            .iter()
            .any(|u| u.contains("hf-mirror.com")));
    }

    #[test]
    fn deep_gguf_header_verification_accepts_v2_v3_and_rejects_corrupt_headers() {
        let dir = tmp_dir("deep-gguf");

        let p_v2 = dir.join("v2.gguf");
        fs::write(&p_v2, make_valid_gguf(2, 12, 5, &[1, 2, 3, 4])).unwrap();
        assert!(verify_gguf_magic(&p_v2).is_ok());

        let p_v3 = dir.join("v3.gguf");
        fs::write(&p_v3, make_valid_gguf(3, 512, 64, &[0u8; 64])).unwrap();
        assert!(verify_gguf_magic(&p_v3).is_ok());

        // Unsupported version 1 and version 99
        let p_v1 = dir.join("v1.gguf");
        fs::write(&p_v1, make_valid_gguf(1, 12, 5, &[1, 2, 3, 4])).unwrap();
        assert!(verify_gguf_magic(&p_v1).is_err());

        let p_v99 = dir.join("v99.gguf");
        fs::write(&p_v99, make_valid_gguf(99, 12, 5, &[1, 2, 3, 4])).unwrap();
        assert!(verify_gguf_magic(&p_v99).is_err());

        // Zero tensors rejected
        let p_zero = dir.join("zero.gguf");
        fs::write(&p_zero, make_valid_gguf(3, 0, 10, &[1, 2, 3, 4])).unwrap();
        assert!(verify_gguf_magic(&p_zero).is_err());

        // Huge garbage tensor_count / metadata_kv_count rejected (e.g. GGUF magic + garbage ASCII)
        let p_garbage = dir.join("garbage.gguf");
        fs::write(&p_garbage, b"GGUF\x03\x00\x00\x00<html>gateway error</html>").unwrap();
        assert!(verify_gguf_magic(&p_garbage).is_err());

        // Header-only 24-byte file with zero payload rejected
        let p_short = dir.join("short.gguf");
        fs::write(&p_short, make_valid_gguf(3, 4, 2, &[])).unwrap();
        assert!(verify_gguf_magic(&p_short).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_lfs_sha256_parses_quoted_and_weak_headers_only_for_64_hex() {
        let h = "dc5f44fcf1fa496ee7ad725982c0c8c553a4de00259b53af84c4b89fb0c06699";
        assert_eq!(
            extract_lfs_sha256_from_headers(Some(&format!("\"{}\"", h.to_uppercase())), None),
            Some(h.to_string())
        );
        assert_eq!(
            extract_lfs_sha256_from_headers(None, Some(&format!("W/\"{h}\""))),
            Some(h.to_string())
        );
        // Short MD5 or multipart ETag ignored
        assert_eq!(
            extract_lfs_sha256_from_headers(None, Some("\"d41d8cd98f00b204e9800998ecf8427e\"")),
            None
        );
        assert_eq!(
            extract_lfs_sha256_from_headers(Some("\"abc-12\""), Some("\"not-hex\"")),
            None
        );
    }

    #[test]
    fn multi_mirror_failover_resumes_part_and_verifies_linked_etag_sha256() {
        use crate::core::crypto::sha256_hex;

        let mut payload = make_valid_gguf(3, 48, 12, &[]);
        payload.extend((0..8192usize).map(|i| ((i * 17 + 3) & 0xFF) as u8));
        let real_sha = sha256_hex(&payload);
        let payload_srv = payload.clone();
        let sha_srv = real_sha.clone();
        let saw_mirror2_range = Arc::new(AtomicBool::new(false));
        let saw_range_bg = Arc::clone(&saw_mirror2_range);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let mut range_start: Option<usize> = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.trim().split_once(':') {
                        if k.eq_ignore_ascii_case("range") {
                            if let Some(s) = v
                                .trim()
                                .strip_prefix("bytes=")
                                .and_then(|r| r.split('-').next())
                            {
                                range_start = s.parse().ok();
                            }
                        }
                    }
                }
                match path {
                    "/mirror1-html" => {
                        let body = b"<html>Blocked by captive portal</html>";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(body);
                    }
                    "/mirror2-partial" => {
                        // Send first 2048 bytes of valid payload then disconnect abruptly
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Linked-Etag: \"{}\"\r\nConnection: close\r\n\r\n",
                            payload_srv.len(),
                            sha_srv
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(&payload_srv[..2048]);
                    }
                    "/mirror3-resume-ok" => {
                        let start = range_start.unwrap_or(0).min(payload_srv.len());
                        if start > 0 {
                            saw_range_bg.store(true, Ordering::Relaxed);
                            let slice = &payload_srv[start..];
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nX-Linked-Etag: \"{}\"\r\nConnection: close\r\n\r\n",
                                start,
                                payload_srv.len() - 1,
                                payload_srv.len(),
                                slice.len(),
                                sha_srv
                            );
                            let _ = conn.write_all(hdr.as_bytes());
                            let _ = conn.write_all(slice);
                        } else {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Linked-Etag: \"{}\"\r\nConnection: close\r\n\r\n",
                                payload_srv.len(),
                                sha_srv
                            );
                            let _ = conn.write_all(hdr.as_bytes());
                            let _ = conn.write_all(&payload_srv);
                        }
                    }
                    "/bad-etag" => {
                        let wrong_sha =
                            "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Linked-Etag: \"{}\"\r\nConnection: close\r\n\r\n",
                            payload_srv.len(),
                            wrong_sha
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(&payload_srv);
                    }
                    _ => {}
                }
                let _ = conn.flush();
            }
        });

        let dir = tmp_dir("multi-mirror");
        let existing = dir.join("hy.gguf");
        let orig_bytes = make_valid_gguf(3, 8, 4, b"existing-safe-gguf");
        fs::write(&existing, &orig_bytes).unwrap();
        let cancel = AtomicBool::new(false);

        let u1 = format!("http://127.0.0.1:{port}/mirror1-html");
        let u2 = format!("http://127.0.0.1:{port}/mirror2-partial");
        let u3 = format!("http://127.0.0.1:{port}/mirror3-resume-ok");
        let out = download_model_from_sources_with_proxy(
            &[u1.as_str(), u2.as_str(), u3.as_str()],
            "hy.gguf",
            &dir,
            None,
            ProxyMode::Direct,
            &cancel,
            &mut |_, _| {},
        )
        .expect("multi-mirror failover with cross-mirror Range resume must succeed");
        assert_eq!(out, existing);
        assert!(
            saw_mirror2_range.load(Ordering::Relaxed),
            "mirror 3 should have resumed .part bytes downloaded by mirror 2"
        );
        assert_eq!(fs::read(&existing).unwrap(), payload);

        // Dynamic X-Linked-Etag SHA-256 mismatch must fail and preserve the existing .gguf
        let u_bad = format!("http://127.0.0.1:{port}/bad-etag");
        let err = download_model_from_sources_with_proxy(
            &[u_bad.as_str()],
            "hy.gguf",
            &dir,
            None,
            ProxyMode::Direct,
            &cancel,
            &mut |_, _| {},
        )
        .expect_err("mismatched X-Linked-Etag SHA-256 must be rejected");
        assert!(err.contains("SHA-256"), "got: {err}");
        assert_eq!(fs::read(&existing).unwrap(), payload);
        assert!(!dir.join("hy.gguf.part").exists());

        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_download_computes_streaming_cng_sha256_with_zero_disk_reread_and_resume_uses_cng_file_hash() {
        use crate::core::crypto::sha256_hex;

        let mut payload = make_valid_gguf(3, 64, 16, &[]);
        payload.extend((0..(512 * 1024 + 333)).map(|i| ((i * 31 + 11) & 0xFF) as u8));
        let expected_sha = sha256_hex(&payload);
        let payload_srv = payload.clone();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let mut range_start: Option<usize> = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.trim().split_once(':') {
                        if k.eq_ignore_ascii_case("range") {
                            range_start = v
                                .trim()
                                .strip_prefix("bytes=")
                                .and_then(|r| r.split('-').next())
                                .and_then(|s| s.parse().ok());
                        }
                    }
                }
                if let Some(start) = range_start.filter(|&s| s > 0 && s < payload_srv.len()) {
                    let slice = &payload_srv[start..];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        start,
                        payload_srv.len() - 1,
                        payload_srv.len(),
                        slice.len()
                    );
                    let _ = conn.write_all(hdr.as_bytes());
                    let _ = conn.write_all(slice);
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_srv.len()
                    );
                    let _ = conn.write_all(hdr.as_bytes());
                    let _ = conn.write_all(&payload_srv);
                }
                let _ = conn.flush();
            }
        });

        let dir = tmp_dir("streaming-cng-sha");
        let cancel = AtomicBool::new(false);

        // 1. Fresh download (start_offset == 0): streaming SHA-256 verifies digest with ZERO sha256_file disk re-reads!
        let calls_before_fresh = SHA256_FILE_CALLS.with(|c| c.get());
        let fresh_out = download_model_resumable_with_proxy(
            &format!("http://127.0.0.1:{port}/fresh.gguf"),
            "fresh.gguf",
            &dir,
            Some(&expected_sha),
            ProxyMode::Direct,
            &cancel,
            &mut |_, _| {},
        )
        .expect("fresh streaming SHA-256 download must succeed");
        let calls_after_fresh = SHA256_FILE_CALLS.with(|c| c.get());
        assert_eq!(
            calls_after_fresh, calls_before_fresh,
            "fresh download (start_offset == 0) must verify SHA-256 in-flight without re-reading disk"
        );
        assert_eq!(fs::read(&fresh_out).unwrap(), payload);

        // 2. Resumed download (start_offset > 0): verifies full .part via CNG 256 KB sha256_file
        fs::write(dir.join("resumed.gguf.part"), &payload[..128 * 1024]).unwrap();
        let calls_before_resume = SHA256_FILE_CALLS.with(|c| c.get());
        let resumed_out = download_model_resumable_with_proxy(
            &format!("http://127.0.0.1:{port}/resumed.gguf"),
            "resumed.gguf",
            &dir,
            Some(&expected_sha),
            ProxyMode::Direct,
            &cancel,
            &mut |_, _| {},
        )
        .expect("resumed download must verify via CNG sha256_file");
        let calls_after_resume = SHA256_FILE_CALLS.with(|c| c.get());
        assert_eq!(
            calls_after_resume,
            calls_before_resume + 1,
            "resumed download (start_offset > 0) must execute full CNG sha256_file check once"
        );
        assert_eq!(fs::read(&resumed_out).unwrap(), payload);
        assert!(is_valid_installed_file(&resumed_out, Some(&expected_sha)));
        assert!(!is_valid_installed_file(
            &resumed_out,
            Some("0000000000000000000000000000000000000000000000000000000000000000")
        ));

        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }
}
