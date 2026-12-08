//! In-app local GGUF model catalog, disk scanner, and resumable WinHTTP SHA-256 downloader.

use crate::core::config::app_data_dir;
use crate::core::crypto::Sha256Hasher;
use crate::platform::winhttp::{HttpClient, HttpError, ParsedUrl};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy)]
pub struct CatalogModel {
    pub id: &'static str,
    pub display_name: &'static str,
    pub file_name: &'static str,
    pub description: &'static str,
    pub approx_size_mb: u64,
    pub download_url: &'static str,
    pub expected_sha256: Option<&'static str>,
}

pub const MODEL_CATALOG: &[CatalogModel] = &[
    CatalogModel {
        id: "hy-mt2-1.8b",
        display_name: "Hy-MT2-1.8B · 极速推荐",
        file_name: "Hy-MT2-1.8B-Q4_K_M.gguf",
        description: "约 1.13 GB · 低显存占用、响应极快，适合日常划词与文档翻译",
        approx_size_mb: 1157,
        download_url: "https://huggingface.co/tencent/Hy-MT2-1.8B-GGUF/resolve/main/Hy-MT2-1.8B-Q4_K_M.gguf?download=true",
        expected_sha256: None,
    },
    CatalogModel {
        id: "hy-mt2-7b",
        display_name: "Hy-MT2-7B · 高精度精翻",
        file_name: "Hy-MT2-7B-Q4_K_M.gguf",
        description: "约 4.45 GB · 学术与长文质量更高，建议 8 GB 以上显存",
        approx_size_mb: 4557,
        download_url: "https://huggingface.co/tencent/Hy-MT2-7B-GGUF/resolve/main/Hy-MT2-7B-Q4_K_M.gguf?download=true",
        expected_sha256: None,
    },
];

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
    out.sort_by(|a, b| a.file_name.to_lowercase().cmp(&b.file_name.to_lowercase()));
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
        format!("{} KB", (bytes + 1023) / 1024)
    }
}

/// Download a GGUF file into `dest_dir` with HTTP `Range` resume support on a `.part` file,
/// streaming progress callbacks `(downloaded, total)`, cancellation, and optional SHA-256 check.
pub fn download_model_resumable(
    url_str: &str,
    file_name: &str,
    dest_dir: &Path,
    expected_sha256: Option<&str>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消下载。".into());
    }
    fs::create_dir_all(dest_dir).map_err(|e| format!("无法创建模型目录：{e}"))?;
    let final_path = dest_dir.join(file_name);
    let part_path = dest_dir.join(format!("{file_name}.part"));

    let existing_len = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
    let parsed = ParsedUrl::parse(url_str)?;
    let client = HttpClient::new()?;

    let mut headers = Vec::new();
    if existing_len > 0 {
        headers.push(("Range", format!("bytes={existing_len}-")));
    }
    let mut stream = client
        .get_download_stream(&parsed, &headers, 60_000, Some(cancel))
        .map_err(|e| match e {
            HttpError::Cancelled => "已取消下载。".to_string(),
            HttpError::Timeout => "下载超时，请检查网络后重试（已保留断点）。".to_string(),
            HttpError::TlsCert => "TLS 证书验证失败。".to_string(),
            _ => "无法连接模型下载服务器，请检查网络或代理设置。".to_string(),
        })?;

    let (start_offset, total_bytes) = match stream.status {
        206 => (
            existing_len,
            stream.content_length.map(|n| existing_len + n).unwrap_or(0),
        ),
        200 => (0, stream.content_length.unwrap_or(0)),
        416 if existing_len > 0 => {
            // Range not satisfiable: truncate and restart cleanly
            drop(stream);
            let _ = fs::remove_file(&part_path);
            return download_model_resumable(
                url_str,
                file_name,
                dest_dir,
                expected_sha256,
                cancel,
                on_progress,
            );
        }
        code => return Err(format!("模型服务器返回错误状态码 HTTP {code}。")),
    };

    let mut file = if start_offset > 0 {
        let mut f = OpenOptions::new()
            .create(true)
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

    let mut downloaded = start_offset;
    on_progress(downloaded, total_bytes);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = file.flush();
            return Err("已取消下载（已保留断点，下次可续传）。".into());
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                file.write_all(&buf[..n])
                    .map_err(|e| format!("写入模型文件失败（磁盘空间不足？）：{e}"))?;
                downloaded += n as u64;
                on_progress(downloaded, total_bytes.max(downloaded));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                let _ = file.flush();
                return Err("已取消下载（已保留断点，下次可续传）。".into());
            }
            Err(e) => {
                let _ = file.flush();
                return Err(format!("下载中断（已保留断点）：{e}"));
            }
        }
    }
    file.sync_all()
        .map_err(|e| format!("同步模型文件到磁盘失败：{e}"))?;
    drop(file);

    if let Some(expected) = expected_sha256 {
        let actual = sha256_file(&part_path)?;
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = fs::remove_file(&part_path);
            return Err(format!(
                "模型文件 SHA-256 校验失败（期望 {expected}，实际 {actual}），已清理损坏文件。"
            ));
        }
    }

    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&part_path, &final_path).map_err(|e| format!("保存模型文件失败：{e}"))?;
    Ok(final_path)
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("校验打开失败：{e}"))?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("校验读取失败：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}
