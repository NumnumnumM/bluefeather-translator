//! GitHub Releases update checker over native WinHTTP.
//!
//! Fetches `/repos/{owner}/{repo}/releases/latest`, validates SemVer tags and
//! HTTPS release/installer URLs, and compares against the running app version.

use crate::platform::winhttp::{HttpClient, HttpError, ParsedUrl};

pub const DEFAULT_GITHUB_REPO: &str = "NumnumnumM/bluefeather-translator";
const UPDATE_CHECK_TIMEOUT_MS: u32 = 15_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub html_url: String,
    pub notes: String,
    pub installer_url: Option<String>,
}

/// Parse a SemVer `MAJOR.MINOR.PATCH` string (with optional leading `v`/`V`
/// and optional `-prerelease` / `+build` suffix) into `(major, minor, patch)`.
pub fn parse_semver(s: &str) -> Option<(u32, u32, u32)> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);

    let core = match stripped.find(['-', '+']) {
        Some(idx) => {
            let suffix = &stripped[idx + 1..];
            if suffix.is_empty()
                || suffix
                    .chars()
                    .any(|c| c.is_whitespace() || (c as u32) < 32 || (c as u32) == 127)
            {
                return None;
            }
            &stripped[..idx]
        }
        None => stripped,
    };

    let mut parts = core.split('.');
    let major = parse_numeric_part(parts.next()?)?;
    let minor = parse_numeric_part(parts.next()?)?;
    let patch = parse_numeric_part(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_numeric_part(part: &str) -> Option<u32> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u32>().ok()
}

fn is_prerelease(s: &str) -> bool {
    let trimmed = s.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let without_build = stripped.split('+').next().unwrap_or(stripped);
    without_build.contains('-')
}

/// Return `true` when `latest` represents a strictly newer SemVer version than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => {
            lat > cur || (lat == cur && is_prerelease(current) && !is_prerelease(latest))
        }
        _ => false,
    }
}

fn is_safe_https_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("https://")
        && url.len() <= 2048
        && !url
            .chars()
            .any(|c| c.is_whitespace() || (c as u32) < 32 || (c as u32) == 127)
        && ParsedUrl::parse(url).is_ok_and(|u| u.https && !u.host.is_empty())
}

fn validate_github_repo(repo: &str) -> Result<&str, String> {
    let trimmed = repo.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_GITHUB_REPO);
    }
    let mut parts = trimmed.split('/');
    let Some(owner) = parts.next() else {
        return Err("无效的 GitHub 仓库地址。".into());
    };
    let Some(name) = parts.next() else {
        return Err("无效的 GitHub 仓库地址。".into());
    };
    if parts.next().is_some() {
        return Err("无效的 GitHub 仓库地址。".into());
    }
    let segment_ok = |seg: &str| {
        !seg.is_empty()
            && seg.len() <= 100
            && seg != "."
            && seg != ".."
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !segment_ok(owner) || !segment_ok(name) {
        return Err("无效的 GitHub 仓库地址。".into());
    }
    Ok(trimmed)
}

/// Parse a GitHub REST API `/releases/latest` JSON payload into `ReleaseInfo`.
pub fn parse_github_release_json(raw: &[u8]) -> Result<ReleaseInfo, String> {
    let val: serde_json::Value =
        serde_json::from_slice(raw).map_err(|_| "无法解析 GitHub 发布信息。".to_string())?;
    let obj = val
        .as_object()
        .ok_or_else(|| "GitHub 发布信息格式无效。".to_string())?;

    if obj.get("draft").and_then(|v| v.as_bool()) == Some(true) {
        return Err("该版本仍为草稿，暂不可用。".into());
    }

    let tag = obj
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "发布信息缺少版本号标签。".to_string())?;
    let (maj, min, pat) =
        parse_semver(tag).ok_or_else(|| format!("发布标签不是有效的版本号：{tag}"))?;
    let version = format!("{maj}.{min}.{pat}");

    let html_url = obj
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|u| is_safe_https_url(u))
        .ok_or_else(|| "发布信息缺少有效的 HTTPS 页面地址。".to_string())?;

    let notes = obj
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let mut preferred_installer: Option<String> = None;
    let mut fallback_exe: Option<String> = None;
    let mut fallback_msi: Option<String> = None;

    if let Some(assets) = obj.get("assets").and_then(|v| v.as_array()) {
        for asset in assets {
            let Some(name) = asset.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(url) = asset
                .get("browser_download_url")
                .and_then(|v| v.as_str())
                .map(str::trim)
            else {
                continue;
            };
            if !is_safe_https_url(url) {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            let is_exe = lower.ends_with(".exe");
            let is_msi = lower.ends_with(".msi");
            if (is_exe || is_msi) && (lower.contains("setup") || lower.contains("installer")) {
                if preferred_installer.is_none() {
                    preferred_installer = Some(url.to_string());
                }
            } else if is_exe && fallback_exe.is_none() {
                fallback_exe = Some(url.to_string());
            } else if is_msi && fallback_msi.is_none() {
                fallback_msi = Some(url.to_string());
            }
        }
    }

    let installer_url = preferred_installer.or(fallback_exe).or(fallback_msi);

    Ok(ReleaseInfo {
        version,
        tag: tag.to_string(),
        html_url: html_url.to_string(),
        notes,
        installer_url,
    })
}

/// Check GitHub Releases for a newer version of `repo` (defaults to
/// `NumnumnumM/bluefeather-translator` when `repo` is empty).
///
/// Returns `Ok(Some(info))` if a newer version is available, `Ok(None)` if
/// `current_version` is already up to date, or `Err(message)` on network/API error.
pub fn check_latest_release(
    repo: &str,
    current_version: &str,
) -> Result<Option<ReleaseInfo>, String> {
    let slug = validate_github_repo(repo)?;
    let endpoint = format!("https://api.github.com/repos/{slug}/releases/latest");
    let client = HttpClient::new()?;
    check_latest_release_from_url(&endpoint, current_version, &client)
}

/// Fetch and compare the latest GitHub release JSON from an explicit endpoint URL
/// using a caller-provided `HttpClient`.
pub fn check_latest_release_from_url(
    endpoint_url: &str,
    current_version: &str,
    client: &HttpClient,
) -> Result<Option<ReleaseInfo>, String> {
    let parsed = ParsedUrl::parse(endpoint_url)?;
    let headers = [
        ("Accept", "application/vnd.github+json".to_string()),
        ("User-Agent", "Bluefeather-Translator".to_string()),
        ("X-GitHub-Api-Version", "2022-11-28".to_string()),
    ];
    let (status, raw) = client
        .get_json(&parsed, &headers, UPDATE_CHECK_TIMEOUT_MS, None)
        .map_err(map_update_http_error)?;
    match status {
        200 => {
            let info = parse_github_release_json(&raw)?;
            if is_newer_version(current_version, &info.tag) {
                Ok(Some(info))
            } else {
                Ok(None)
            }
        }
        403 | 429 => Err(format!(
            "GitHub 更新检查频率受限（HTTP {status}），请稍后重试。"
        )),
        404 => Err("未找到可用的发布版本（HTTP 404）。".into()),
        _ => Err(format!("检查更新失败（HTTP {status}），请稍后重试。")),
    }
}

fn map_update_http_error(err: HttpError) -> String {
    match err {
        HttpError::Cancelled => "已取消检查更新。".into(),
        HttpError::TlsCert => "检查更新时 HTTPS 证书校验失败，请检查系统时间或网络环境。".into(),
        HttpError::Timeout => "检查更新超时，请稍后重试。".into(),
        HttpError::TooLarge => "更新响应过大，已中止读取。".into(),
        HttpError::Network(_) => "无法连接到 GitHub 更新服务器，请检查网络。".into(),
    }
}
