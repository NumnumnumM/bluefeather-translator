//! Full in-app online updater over native WinHTTP:
//! - Checks GitHub Releases `/repos/{owner}/{repo}/releases/latest` (with optional mirror prefix)
//! - Extracts both standalone hot-swap `Bluefeather-Translator.exe` (~1.5 MB) and full Inno Setup installer
//! - Verifies SHA-256 integrity via GitHub asset `digest` or `SHA256SUMS.txt` + PE `MZ` header check
//! - Supports 2-second `.exe` hot-swap restart (`exe -> exe.old`) with atomic rollback AND silent Inno Setup upgrade.

use crate::core::crypto::Sha256Hasher;
use crate::platform::winhttp::{is_loopback_host, HttpClient, HttpError, ParsedUrl, ProxyMode};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

pub const DEFAULT_GITHUB_REPO: &str = "NumnumnumM/bluefeather-translator";
pub const AUTO_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
const UPDATE_CHECK_TIMEOUT_MS: u32 = 12_000;
const UPDATE_DOWNLOAD_TIMEOUT_MS: u32 = 45_000;
const MAX_CHECKSUM_BYTES: usize = 256 * 1024;
const MAX_HTML_FRAGMENT_BYTES: usize = 512 * 1024;
const MAX_UPDATE_BYTES: u64 = 256 * 1024 * 1024;

pub const UPDATE_MIRROR_PRESETS: &[(&str, &str)] = &[
    ("", "直连 GitHub（默认）"),
    ("https://gh-proxy.com/", "gh-proxy 加速镜像"),
    ("https://ghfast.top/", "ghfast 加速镜像"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAssetKind {
    HotSwapExe,
    InstallerExe,
}

impl UpdateAssetKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::HotSwapExe => "极速增量更新（仅替换主程序）",
            Self::InstallerExe => "完整安装包静默覆盖升级",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateAsset {
    pub kind: UpdateAssetKind,
    pub name: String,
    pub url: String,
    pub size_bytes: Option<u64>,
    pub expected_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
    pub bytes_per_sec: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedUpdate {
    pub kind: UpdateAssetKind,
    pub path: PathBuf,
    pub sha256: String,
    pub verified_sha256: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub html_url: String,
    pub notes: String,
    pub installer_url: Option<String>,
    pub installer_name: Option<String>,
    pub installer_size: Option<u64>,
    pub installer_sha256: Option<String>,
    pub hot_swap_url: Option<String>,
    pub hot_swap_name: Option<String>,
    pub hot_swap_size: Option<u64>,
    pub hot_swap_sha256: Option<String>,
    pub checksums_url: Option<String>,
}

impl ReleaseInfo {
    /// Return the best update asset: prefers fast ~1.5 MB `.exe` hot-swap when available
    /// and current install directory is writable; falls back cleanly to full installer.
    /// When `can_hot_swap` is `false`, only a genuine installer asset is returned.
    pub fn preferred_asset(&self, can_hot_swap: bool) -> Option<UpdateAsset> {
        let hot = self.hot_swap_asset();
        let inst = self.installer_asset();
        if can_hot_swap {
            hot.or(inst)
        } else {
            inst
        }
    }

    pub fn hot_swap_asset(&self) -> Option<UpdateAsset> {
        let url = self.hot_swap_url.clone()?;
        let name = self
            .hot_swap_name
            .clone()
            .unwrap_or_else(|| "Bluefeather-Translator.exe".into());
        Some(UpdateAsset {
            kind: UpdateAssetKind::HotSwapExe,
            name,
            url,
            size_bytes: self.hot_swap_size,
            expected_sha256: self.hot_swap_sha256.clone(),
        })
    }

    pub fn installer_asset(&self) -> Option<UpdateAsset> {
        let url = self.installer_url.clone()?;
        let name = self
            .installer_name
            .clone()
            .unwrap_or_else(|| format!("Bluefeather-Translator-Setup-{}.exe", self.version));
        Some(UpdateAsset {
            kind: UpdateAssetKind::InstallerExe,
            name,
            url,
            size_bytes: self.installer_size,
            expected_sha256: self.installer_sha256.clone(),
        })
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn should_auto_check_updates(enabled: bool, last_check_epoch: u64, now_epoch: u64) -> bool {
    if !enabled {
        return false;
    }
    if last_check_epoch == 0 || now_epoch < last_check_epoch {
        return true;
    }
    now_epoch.saturating_sub(last_check_epoch) >= AUTO_CHECK_INTERVAL_SECS
}

/// Validate and normalize an optional HTTPS GitHub mirror/proxy prefix.
/// Empty string means direct GitHub connection.
pub fn validate_update_mirror(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let normalized = if trimmed.ends_with('/') {
        trimmed.to_string()
    } else {
        format!("{trimmed}/")
    };
    if !is_safe_https_url(&normalized) {
        return Err("更新镜像必须为有效的 HTTPS 地址（如 https://gh-proxy.com/），或留空直连 GitHub。".into());
    }
    Ok(normalized)
}

/// Apply an optional mirror prefix to GitHub download URLs.
pub fn apply_mirror_url(url: &str, mirror_prefix: &str) -> String {
    let prefix = mirror_prefix.trim();
    if prefix.is_empty() {
        return url.to_string();
    }
    let lower = url.to_ascii_lowercase();
    let is_github = lower.starts_with("https://github.com/")
        || lower.starts_with("https://objects.githubusercontent.com/")
        || lower.starts_with("https://raw.githubusercontent.com/");
    if !is_github {
        return url.to_string();
    }
    let clean_prefix = if prefix.ends_with('/') {
        prefix.to_string()
    } else {
        format!("{prefix}/")
    };
    format!("{clean_prefix}{url}")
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

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_github_digest(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    let hex = s
        .strip_prefix("sha256:")
        .or_else(|| s.strip_prefix("SHA256:"))
        .unwrap_or(s)
        .trim();
    if is_valid_sha256_hex(hex) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

/// Parse standard `SHA256SUMS.txt` (`<64-hex>  <filename>` or `<64-hex> *<filename>`)
/// and return the matching lowercase 64-char SHA-256 hex for `target_filename`.
pub fn parse_sha256_sums(raw: &str, target_filename: &str) -> Option<String> {
    let want = Path::new(target_filename)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(target_filename)
        .trim();
    if want.is_empty() {
        return None;
    }
    for line in raw.trim_start_matches('\u{FEFF}').lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, |c: char| c.is_whitespace());
        let Some(hash) = parts.next().map(str::trim) else {
            continue;
        };
        let Some(rest) = parts
            .next()
            .map(|s| s.trim().trim_start_matches('*').trim())
        else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let base = Path::new(rest)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(rest);
        if is_valid_sha256_hex(hash) && base.eq_ignore_ascii_case(want) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Candidate URLs for fetching `SHA256SUMS.txt`: always prefer direct GitHub first
/// so a third-party mirror cannot forge both the binary and its checksum file,
/// falling back to the mirror only on transport/HTTP error.
pub fn sha256_sums_candidate_urls(sums_url: &str, mirror: &str) -> Vec<String> {
    let mut urls = vec![sums_url.to_string()];
    if !mirror.trim().is_empty() {
        let mirrored = apply_mirror_url(sums_url, mirror);
        if mirrored != sums_url {
            urls.push(mirrored);
        }
    }
    urls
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

struct AssetCandidate {
    name: String,
    url: String,
    size: Option<u64>,
    sha256: Option<String>,
}

fn build_release_info(
    tag: &str,
    html_url: &str,
    notes: String,
    candidates: Vec<AssetCandidate>,
    explicit_checksums_url: Option<String>,
) -> Result<ReleaseInfo, String> {
    let tag = tag.trim();
    if tag.is_empty() {
        return Err("发布信息缺少版本号标签。".into());
    }
    let (maj, min, pat) =
        parse_semver(tag).ok_or_else(|| format!("发布标签不是有效的版本号：{tag}"))?;
    let version = format!("{maj}.{min}.{pat}");

    let html_url = html_url.trim();
    if !is_safe_https_url(html_url) {
        return Err("发布信息缺少有效的 HTTPS 页面地址。".into());
    }

    let mut preferred_installer: Option<AssetCandidate> = None;
    let mut fallback_msi: Option<AssetCandidate> = None;
    let mut hot_swap_exe: Option<AssetCandidate> = None;
    let mut checksums_url: Option<String> = explicit_checksums_url.filter(|u| is_safe_https_url(u));

    for c in candidates {
        if !is_safe_https_url(&c.url) {
            continue;
        }
        let lower = c.name.to_ascii_lowercase();

        if (lower == "sha256sums.txt"
            || lower == "sha256sums"
            || lower.contains("sha256")
            || lower.contains("checksum"))
            && lower.ends_with(".txt")
        {
            if checksums_url.is_none() {
                checksums_url = Some(c.url);
            }
            continue;
        }

        let is_exe = lower.ends_with(".exe");
        let is_msi = lower.ends_with(".msi");
        let is_setup = lower.contains("setup") || lower.contains("installer");
        if (is_exe || is_msi) && is_setup {
            if preferred_installer.is_none() {
                preferred_installer = Some(c);
            }
        } else if is_exe {
            // Only standalone app binaries go into hot_swap_exe; never promote a
            // non-Setup executable (like `Bluefeather-Translator.exe`) into installer_asset.
            if hot_swap_exe.is_none()
                && (lower == "bluefeather-translator.exe"
                    || (lower.contains("bluefeather") && !is_setup))
            {
                hot_swap_exe = Some(c);
            }
        } else if is_msi && fallback_msi.is_none() {
            fallback_msi = Some(c);
        }
    }

    let chosen_inst = preferred_installer.or(fallback_msi);
    let (installer_url, installer_name, installer_size, installer_sha256) = match chosen_inst {
        Some(c) => (Some(c.url), Some(c.name), c.size, c.sha256),
        None => (None, None, None, None),
    };
    let (hot_swap_url, hot_swap_name, hot_swap_size, hot_swap_sha256) = match hot_swap_exe {
        Some(c) => (Some(c.url), Some(c.name), c.size, c.sha256),
        None => (None, None, None, None),
    };

    Ok(ReleaseInfo {
        version,
        tag: tag.to_string(),
        html_url: html_url.to_string(),
        notes,
        installer_url,
        installer_name,
        installer_size,
        installer_sha256,
        hot_swap_url,
        hot_swap_name,
        hot_swap_size,
        hot_swap_sha256,
        checksums_url,
    })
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

    let mut candidates = Vec::new();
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
            candidates.push(AssetCandidate {
                name: name.to_string(),
                url: url.to_string(),
                size: asset.get("size").and_then(|v| v.as_u64()),
                sha256: parse_github_digest(asset.get("digest").and_then(|v| v.as_str())),
            });
        }
    }

    build_release_info(tag, html_url, notes, candidates, None)
}

/// Extract a SemVer release tag from a `Location` redirect URL pointing at
/// `.../{slug}/releases/tag/<tag>` (supports direct GitHub, relative paths,
/// and mirror-prefixed redirects such as `https://ghfast.top/https://github.com/...`).
pub fn parse_release_tag_from_location(location: &str, slug: &str) -> Option<String> {
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return None;
    }
    let needle = format!("/{}/releases/tag/", slug.trim().to_ascii_lowercase());
    let lower = trimmed.to_ascii_lowercase();
    let idx = lower.find(&needle)?;
    let after = &trimmed[idx + needle.len()..];
    let raw_tag = after
        .split(['/', '?', '#'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let decoded = percent_decode_segment(raw_tag);
    parse_semver(&decoded)?;
    Some(decoded)
}

/// Parse the lightweight JSON returned by `GET https://github.com/{slug}/releases/latest`
/// with `Accept: application/json` (which is exempt from the 60 req/hr REST API limit).
pub fn parse_github_web_latest_tag(raw: &[u8]) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let tag = val.get("tag_name").and_then(|v| v.as_str())?.trim();
    parse_semver(tag)?;
    Some(tag.to_string())
}

/// Parse GitHub's `https://github.com/{slug}/releases/expanded_assets/{tag}` HTML fragment
/// into a `ReleaseInfo` complete with asset download URLs, inline `sha256:` digests, and
/// human-readable file sizes (exempt from the GitHub REST API rate limit).
pub fn parse_github_expanded_assets_html(
    slug: &str,
    tag: &str,
    html: &str,
) -> Result<ReleaseInfo, String> {
    let slug = validate_github_repo(slug)?;
    let tag = tag.trim();
    parse_semver(tag).ok_or_else(|| format!("发布标签不是有效的版本号：{tag}"))?;

    let prefix_lower = format!(
        "/{}/releases/download/{}/",
        slug.to_ascii_lowercase(),
        tag.to_ascii_lowercase()
    );
    let mut candidates = Vec::new();
    for segment in html.split("<li").skip(1) {
        let li_body = segment.split("</li>").next().unwrap_or(segment);
        let Some(href) = find_release_download_href(li_body, &prefix_lower) else {
            continue;
        };
        let full_url = if href.starts_with('/') {
            format!("https://github.com{href}")
        } else {
            href.to_string()
        };
        let tail = href
            .rsplit('/')
            .next()
            .unwrap_or("")
            .split(['?', '#'])
            .next()
            .unwrap_or("");
        let name = percent_decode_segment(tail);
        if name.is_empty() {
            continue;
        }
        let sha256 = find_inline_sha256(li_body);
        let size = find_human_size_in_html(li_body);
        candidates.push(AssetCandidate {
            name,
            url: full_url,
            size,
            sha256,
        });
    }

    let html_url = format!("https://github.com/{slug}/releases/tag/{tag}");
    let notes = format!(
        "检测到新版本 {tag}，点击下方「立即更新」即可自动校验 SHA-256 并完成升级；如需浏览完整更新说明可点击「查看发布页」。"
    );
    build_release_info(tag, &html_url, notes, candidates, None)
}

/// Build a verified `ReleaseInfo` directly from a release tag and its `SHA256SUMS.txt`
/// manifest (used as a last-resort fallback when GitHub REST API and `expanded_assets`
/// are unreachable, e.g. mirror-only networks). Every discovered asset carries its exact
/// expected SHA-256 hash.
pub fn parse_release_from_sha256_sums(
    slug: &str,
    tag: &str,
    raw: &str,
) -> Result<ReleaseInfo, String> {
    let slug = validate_github_repo(slug)?;
    let tag = tag.trim();
    parse_semver(tag).ok_or_else(|| format!("发布标签不是有效的版本号：{tag}"))?;

    let mut candidates = Vec::new();
    for line in raw.trim_start_matches('\u{FEFF}').lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, |c: char| c.is_whitespace());
        let Some(hash) = parts.next().map(str::trim) else {
            continue;
        };
        let Some(rest) = parts
            .next()
            .map(|s| s.trim().trim_start_matches('*').trim())
        else {
            continue;
        };
        if !is_valid_sha256_hex(hash) || rest.is_empty() {
            continue;
        }
        let base = Path::new(rest)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(rest)
            .trim();
        if base.is_empty()
            || !base
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            continue;
        }
        candidates.push(AssetCandidate {
            name: base.to_string(),
            url: format!("https://github.com/{slug}/releases/download/{tag}/{base}"),
            size: None,
            sha256: Some(hash.to_ascii_lowercase()),
        });
    }

    let html_url = format!("https://github.com/{slug}/releases/tag/{tag}");
    let checksums_url = format!("https://github.com/{slug}/releases/download/{tag}/SHA256SUMS.txt");
    let notes = format!(
        "检测到新版本 {tag}（已通过 SHA256SUMS 校验清单解析），点击下方「立即更新」即可安全升级，或点击「查看发布页」浏览完整更新日志。"
    );
    let info = build_release_info(tag, &html_url, notes, candidates, Some(checksums_url))?;
    if info.hot_swap_url.is_none() && info.installer_url.is_none() {
        return Err("发布校验清单中未包含可用的 Windows 更新文件。".into());
    }
    Ok(info)
}

fn percent_decode_segment(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn find_release_download_href<'a>(html: &'a str, prefix_lower: &str) -> Option<&'a str> {
    let lower = html.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(pos) = lower[offset..].find("href=\"") {
        let start = offset + pos + 6;
        let Some(end_rel) = html[start..].find('"') else {
            break;
        };
        let end = start + end_rel;
        let href = html[start..end].trim();
        let href_lower = &lower[start..end];
        if href_lower.contains(prefix_lower) {
            return Some(href);
        }
        offset = end + 1;
    }
    None
}

fn find_inline_sha256(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(pos) = lower[offset..].find("sha256:") {
        let start = offset + pos + 7;
        if let Some(hex) = lower.get(start..start + 64) {
            if is_valid_sha256_hex(hex) {
                return Some(hex.to_string());
            }
        }
        offset = start;
    }
    None
}

fn find_human_size_in_html(html: &str) -> Option<u64> {
    for chunk in html.split('>') {
        let text = chunk.split('<').next().unwrap_or("").trim();
        if text.is_empty() || text.len() > 24 {
            continue;
        }
        let mut parts = text.split_whitespace();
        let (Some(num_s), Some(unit), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let Ok(val) = num_s.parse::<f64>() else {
            continue;
        };
        if !val.is_finite() || val <= 0.0 {
            continue;
        }
        let mult: f64 = match unit.to_ascii_lowercase().as_str() {
            "bytes" | "byte" | "b" => 1.0,
            "kb" | "kib" => 1024.0,
            "mb" | "mib" => 1024.0 * 1024.0,
            "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
            _ => continue,
        };
        let bytes = (val * mult).round() as u64;
        if bytes > 0 {
            return Some(bytes);
        }
    }
    None
}

#[derive(Debug)]
enum ApiCheckError {
    RateLimited(u16),
    NotFound,
    HttpStatus(u16),
    Transport(HttpError),
    Parse(String),
}

impl ApiCheckError {
    fn to_user_message(&self) -> String {
        match self {
            Self::RateLimited(status) => format!(
                "GitHub 更新检查频率受限（HTTP {status}），请稍后重试或切换加速镜像。"
            ),
            Self::NotFound => "未找到可用的发布版本（HTTP 404）。".into(),
            Self::HttpStatus(status) => {
                format!("检查更新失败（HTTP {status}），请稍后重试。")
            }
            Self::Transport(err) => map_update_http_error(err),
            Self::Parse(msg) => msg.clone(),
        }
    }

    fn is_fallback_eligible(&self) -> bool {
        matches!(
            self,
            Self::RateLimited(_) | Self::Transport(_) | Self::HttpStatus(_)
        )
    }
}

fn fetch_api_release(endpoint_url: &str, client: &HttpClient) -> Result<ReleaseInfo, ApiCheckError> {
    let parsed = ParsedUrl::parse(endpoint_url).map_err(ApiCheckError::Parse)?;
    let headers = [
        ("Accept", "application/vnd.github+json".to_string()),
        ("User-Agent", "Bluefeather-Translator".to_string()),
        ("X-GitHub-Api-Version", "2022-11-28".to_string()),
    ];
    let (status, raw) = client
        .get_json(&parsed, &headers, UPDATE_CHECK_TIMEOUT_MS, None)
        .map_err(ApiCheckError::Transport)?;
    match status {
        200 => parse_github_release_json(&raw).map_err(ApiCheckError::Parse),
        403 | 429 => Err(ApiCheckError::RateLimited(status)),
        404 => Err(ApiCheckError::NotFound),
        _ => Err(ApiCheckError::HttpStatus(status)),
    }
}

fn fetch_web_latest_tag(latest_url: &str, slug: &str, client: &HttpClient) -> Option<String> {
    let parsed = ParsedUrl::parse(latest_url).ok()?;
    let headers = [
        ("Accept", "application/json".to_string()),
        ("User-Agent", "Bluefeather-Translator".to_string()),
    ];
    let mut resp = client
        .get_no_redirect(&parsed, &headers, UPDATE_CHECK_TIMEOUT_MS, None)
        .ok()?;
    if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
        if let Some(ref loc) = resp.location {
            if let Some(tag) = parse_release_tag_from_location(loc, slug) {
                return Some(tag);
            }
        }
        return None;
    }
    if resp.status == 200 {
        let body = resp.read_bounded(MAX_CHECKSUM_BYTES, None).ok()?;
        return parse_github_web_latest_tag(&body);
    }
    None
}

fn fetch_text_with_clients(url: &str, clients: &[&HttpClient], max_bytes: usize) -> Option<String> {
    let parsed = ParsedUrl::parse(url).ok()?;
    let headers = [("User-Agent", "Bluefeather-Translator".to_string())];
    for client in clients {
        let Ok(mut stream) =
            client.get_download_stream(&parsed, &headers, UPDATE_CHECK_TIMEOUT_MS, None)
        else {
            continue;
        };
        if stream.status != 200 {
            continue;
        }
        if let Ok(bytes) = stream.read_bounded(max_bytes, None) {
            return Some(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    None
}

/// Multi-path GitHub Release update check pipeline:
/// 1. GitHub REST API (`{api_base}/repos/{slug}/releases/latest`) across `clients` (rich Markdown notes + digests).
///    If primary `Auto` proxy hits `403/429` rate limit or transport error, automatically retries `Direct` client.
/// 2. GitHub Web Releases (`{web_base}/{slug}/releases/latest` + `expanded_assets/{tag}`), exempt from the
///    60 req/hr unauthenticated REST API rate limit and still providing exact GitHub `sha256:` digests.
/// 3. Optional `SHA256SUMS.txt` / configured mirror redirect fallback so mirror-only networks can also check updates.
#[allow(clippy::too_many_arguments)]
pub fn check_latest_release_pipeline(
    slug: &str,
    current_version: &str,
    api_base: &str,
    web_base: &str,
    mirror: &str,
    primary: &HttpClient,
    direct_fallback: Option<&HttpClient>,
) -> Result<Option<ReleaseInfo>, String> {
    let slug = validate_github_repo(slug)?;
    let api_base = api_base.trim_end_matches('/');
    let web_base = web_base.trim_end_matches('/');
    let api_endpoint = format!("{api_base}/repos/{slug}/releases/latest");

    let mut clients: Vec<&HttpClient> = vec![primary];
    if let Some(fb) = direct_fallback {
        clients.push(fb);
    }

    // Tier 1: GitHub REST API (try primary, then optional direct fallback on 403/429/transport)
    let mut primary_err: Option<ApiCheckError> = None;
    for (idx, client) in clients.iter().enumerate() {
        match fetch_api_release(&api_endpoint, client) {
            Ok(info) => {
                return if is_newer_version(current_version, &info.tag) {
                    Ok(Some(info))
                } else {
                    Ok(None)
                };
            }
            Err(err) => {
                if matches!(err, ApiCheckError::NotFound) {
                    return Err(err.to_user_message());
                }
                let can_fallback = err.is_fallback_eligible();
                if idx == 0 {
                    primary_err = Some(err);
                }
                if !can_fallback {
                    break;
                }
            }
        }
    }

    // Tier 2: GitHub Web Releases (no 60/hr API rate limit)
    let web_latest_url = format!("{web_base}/{slug}/releases/latest");
    let mut resolved_tag: Option<(String, usize)> = None;
    for (idx, client) in clients.iter().enumerate() {
        if let Some(tag) = fetch_web_latest_tag(&web_latest_url, slug, client) {
            resolved_tag = Some((tag, idx));
            break;
        }
    }

    // Tier 3: Configured mirror redirect check (when direct & proxy web endpoints were unreachable)
    let trimmed_mirror = mirror.trim();
    if resolved_tag.is_none() && !trimmed_mirror.is_empty() {
        let canonical_latest = format!("https://github.com/{slug}/releases/latest");
        let mirrored_latest = apply_mirror_url(&canonical_latest, trimmed_mirror);
        if mirrored_latest != canonical_latest {
            for (idx, client) in clients.iter().enumerate() {
                if let Some(tag) = fetch_web_latest_tag(&mirrored_latest, slug, client) {
                    resolved_tag = Some((tag, idx));
                    break;
                }
            }
        }
    }

    if let Some((tag, winning_idx)) = resolved_tag {
        if !is_newer_version(current_version, &tag) {
            return Ok(None);
        }
        // Prefer the client that already succeeded for the follow-up asset listing
        let mut ordered_clients: Vec<&HttpClient> = Vec::with_capacity(clients.len());
        ordered_clients.push(clients[winning_idx]);
        for (i, c) in clients.iter().enumerate() {
            if i != winning_idx {
                ordered_clients.push(c);
            }
        }

        // 2a. GitHub expanded_assets HTML fragment (includes asset URLs + inline sha256 digests)
        let expanded_url = format!("{web_base}/{slug}/releases/expanded_assets/{tag}");
        if let Some(html) =
            fetch_text_with_clients(&expanded_url, &ordered_clients, MAX_HTML_FRAGMENT_BYTES)
        {
            if let Ok(info) = parse_github_expanded_assets_html(slug, &tag, &html) {
                if info.hot_swap_url.is_some() || info.installer_url.is_some() {
                    return Ok(Some(info));
                }
            }
        }

        // 2b. Fallback to SHA256SUMS.txt manifest (direct GitHub first, then optional mirror)
        let sums_url = format!("{web_base}/{slug}/releases/download/{tag}/SHA256SUMS.txt");
        let mut sums_candidates = vec![sums_url];
        if !trimmed_mirror.is_empty() {
            let canonical_sums =
                format!("https://github.com/{slug}/releases/download/{tag}/SHA256SUMS.txt");
            let mirrored_sums = apply_mirror_url(&canonical_sums, trimmed_mirror);
            if mirrored_sums != canonical_sums {
                sums_candidates.push(mirrored_sums);
            }
        }
        for candidate in &sums_candidates {
            if let Some(text) =
                fetch_text_with_clients(candidate, &ordered_clients, MAX_CHECKSUM_BYTES)
            {
                if let Ok(info) = parse_release_from_sha256_sums(slug, &tag, &text) {
                    return Ok(Some(info));
                }
            }
        }
    }

    Err(primary_err
        .map(|e| e.to_user_message())
        .unwrap_or_else(|| "无法连接到更新服务器，请检查网络或尝试切换加速镜像。".into()))
}

/// Check GitHub Releases for a newer version of `repo` (defaults to
/// `NumnumnumM/bluefeather-translator` when `repo` is empty) using [`ProxyMode::Auto`].
pub fn check_latest_release(
    repo: &str,
    current_version: &str,
) -> Result<Option<ReleaseInfo>, String> {
    check_latest_release_with_options(repo, current_version, "", ProxyMode::Auto)
}

/// Check GitHub Releases for a newer version of `repo` using an explicit [`ProxyMode`].
pub fn check_latest_release_with_proxy(
    repo: &str,
    current_version: &str,
    proxy_mode: ProxyMode,
) -> Result<Option<ReleaseInfo>, String> {
    check_latest_release_with_options(repo, current_version, "", proxy_mode)
}

/// Check GitHub Releases for a newer version of `repo` with full resilience across
/// system proxy, direct fallback, rate-limit-free GitHub web releases, and optional mirror.
pub fn check_latest_release_with_options(
    repo: &str,
    current_version: &str,
    mirror: &str,
    proxy_mode: ProxyMode,
) -> Result<Option<ReleaseInfo>, String> {
    let slug = validate_github_repo(repo)?;
    let primary = HttpClient::new_with_proxy(proxy_mode)?;
    let direct_fallback = if proxy_mode == ProxyMode::Auto {
        HttpClient::new_with_proxy(ProxyMode::Direct).ok()
    } else {
        None
    };
    check_latest_release_pipeline(
        slug,
        current_version,
        "https://api.github.com",
        "https://github.com",
        mirror,
        &primary,
        direct_fallback.as_ref(),
    )
}

/// Fetch and compare the latest GitHub release JSON from an explicit endpoint URL
/// using a caller-provided `HttpClient`.
pub fn check_latest_release_from_url(
    endpoint_url: &str,
    current_version: &str,
    client: &HttpClient,
) -> Result<Option<ReleaseInfo>, String> {
    match fetch_api_release(endpoint_url, client) {
        Ok(info) => {
            if is_newer_version(current_version, &info.tag) {
                Ok(Some(info))
            } else {
                Ok(None)
            }
        }
        Err(err) => Err(err.to_user_message()),
    }
}

/// Stream-download an update binary with real-time progress, cancellation, PE header sanity,
/// proxy/direct resilience, and SHA-256 verification (via asset digest or `SHA256SUMS.txt`).
pub fn download_update_asset<F>(
    asset: &UpdateAsset,
    checksums_url: Option<&str>,
    mirror: &str,
    dest_dir: &Path,
    cancel: &AtomicBool,
    client: &HttpClient,
    mut on_progress: F,
) -> Result<DownloadedUpdate, String>
where
    F: FnMut(DownloadProgress),
{
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消更新下载。".into());
    }
    fs::create_dir_all(dest_dir).map_err(|e| format!("无法创建更新缓存目录：{e}"))?;

    // Resolve expected SHA-256: prefer GitHub asset digest; if absent and the release publishes
    // SHA256SUMS.txt, fetch direct GitHub first (mirror fallback only on error) and fail closed
    // if lookup/verification cannot be completed.
    let expected_sha = if let Some(ref digest) = asset.expected_sha256 {
        Some(digest.clone())
    } else if let Some(sums_url) = checksums_url {
        Some(fetch_expected_sha256(
            sums_url,
            &asset.name,
            mirror,
            cancel,
            client,
        )?)
    } else {
        None
    };

    let safe_name = sanitize_update_filename(&asset.name);
    let final_path = dest_dir.join(&safe_name);
    let part_path = dest_dir.join(format!("{safe_name}.part"));
    let _ = fs::remove_file(&part_path);

    let mirrored = apply_mirror_url(&asset.url, mirror);
    let mut candidate_urls = vec![mirrored.clone()];
    if mirrored != asset.url {
        candidate_urls.push(asset.url.clone());
    }

    let mut direct_client: Option<HttpClient> = None;
    let mut first_err: Option<String> = None;
    let mut last_err: Option<String> = None;
    let mut downloaded_ok: Option<(u64, String)> = None;

    for candidate_url in &candidate_urls {
        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&part_path);
            return Err("已取消更新下载。".into());
        }
        let _ = fs::remove_file(&part_path);
        match stream_download_file(
            candidate_url,
            &part_path,
            asset.size_bytes,
            cancel,
            client,
            &mut on_progress,
        ) {
            Ok(ok) => {
                downloaded_ok = Some(ok);
                break;
            }
            Err(DownloadAttemptErr::Cancelled) => {
                let _ = fs::remove_file(&part_path);
                return Err("已取消更新下载。".into());
            }
            Err(DownloadAttemptErr::Transport(msg)) => {
                let _ = fs::remove_file(&part_path);
                if first_err.is_none() {
                    first_err = Some(msg.clone());
                }
                last_err = Some(msg);
                // If `ProxyMode::Auto` hit a transport/timeout failure on a non-loopback host
                // (e.g. broken/stale system proxy or domestic mirror slowed by overseas proxy),
                // retry the exact same URL once via `ProxyMode::Direct`.
                let allow_direct = client.proxy_mode() == ProxyMode::Auto
                    && ParsedUrl::parse(candidate_url)
                        .is_ok_and(|u| !is_loopback_host(&u.host));
                if allow_direct && !cancel.load(Ordering::Relaxed) {
                    if direct_client.is_none() {
                        direct_client = HttpClient::new_with_proxy(ProxyMode::Direct).ok();
                    }
                    if let Some(ref dc) = direct_client {
                        match stream_download_file(
                            candidate_url,
                            &part_path,
                            asset.size_bytes,
                            cancel,
                            dc,
                            &mut on_progress,
                        ) {
                            Ok(ok) => {
                                downloaded_ok = Some(ok);
                                break;
                            }
                            Err(DownloadAttemptErr::Cancelled) => {
                                let _ = fs::remove_file(&part_path);
                                return Err("已取消更新下载。".into());
                            }
                            Err(
                                DownloadAttemptErr::Transport(e2) | DownloadAttemptErr::Fatal(e2),
                            ) => {
                                let _ = fs::remove_file(&part_path);
                                last_err = Some(e2);
                            }
                        }
                    }
                }
            }
            Err(DownloadAttemptErr::Fatal(msg)) => {
                let _ = fs::remove_file(&part_path);
                if first_err.is_none() {
                    first_err = Some(msg.clone());
                }
                last_err = Some(msg);
            }
        }
    }

    let (size_bytes, actual_sha) = match downloaded_ok {
        Some(ok) => ok,
        None => {
            let _ = fs::remove_file(&part_path);
            if mirrored != asset.url {
                let e1 = first_err.unwrap_or_default();
                let e2 = last_err.unwrap_or_default();
                return Err(format!("镜像下载失败（{e1}），直连重试也失败：{e2}"));
            }
            return Err(last_err
                .or(first_err)
                .unwrap_or_else(|| "下载更新失败，请稍后重试。".into()));
        }
    };

    // Sanity-check PE MZ header
    let mut magic = [0u8; 2];
    let pe_ok = File::open(&part_path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"MZ";
    if !pe_ok {
        let _ = fs::remove_file(&part_path);
        return Err("下载的更新文件不是有效的 Windows 可执行程序（可能被代理拦截）。".into());
    }

    let verified_sha256 = if let Some(ref exp) = expected_sha {
        if !actual_sha.eq_ignore_ascii_case(exp) {
            let _ = fs::remove_file(&part_path);
            return Err(format!(
                "SHA-256 校验失败，已中止更新！\n期望：{}\n实际：{}",
                exp.get(..16).unwrap_or(exp),
                actual_sha.get(..16).unwrap_or(&actual_sha)
            ));
        }
        true
    } else {
        false
    };

    let _ = fs::remove_file(&final_path);
    fs::rename(&part_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("保存更新文件失败：{e}")
    })?;

    Ok(DownloadedUpdate {
        kind: asset.kind,
        path: final_path,
        sha256: actual_sha,
        verified_sha256,
        size_bytes,
    })
}

fn fetch_expected_sha256(
    sums_url: &str,
    asset_name: &str,
    mirror: &str,
    cancel: &AtomicBool,
    client: &HttpClient,
) -> Result<String, String> {
    let urls = sha256_sums_candidate_urls(sums_url, mirror);
    let headers = [("User-Agent", "Bluefeather-Translator".to_string())];
    let mut direct_client: Option<HttpClient> = None;

    for (idx, candidate) in urls.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消更新下载。".into());
        }
        let Ok(parsed) = ParsedUrl::parse(candidate) else {
            continue;
        };
        let mut try_clients: Vec<&HttpClient> = vec![client];
        let allow_direct =
            client.proxy_mode() == ProxyMode::Auto && !is_loopback_host(&parsed.host);
        if allow_direct && direct_client.is_none() {
            direct_client = HttpClient::new_with_proxy(ProxyMode::Direct).ok();
        }
        if allow_direct {
            if let Some(ref dc) = direct_client {
                try_clients.push(dc);
            }
        }

        for try_client in try_clients {
            if cancel.load(Ordering::Relaxed) {
                return Err("已取消更新下载。".into());
            }
            let stream_res = try_client.get_download_stream(
                &parsed,
                &headers,
                UPDATE_CHECK_TIMEOUT_MS,
                Some(cancel),
            );
            let mut stream = match stream_res {
                Ok(s) => s,
                Err(HttpError::Cancelled) => return Err("已取消更新下载。".into()),
                Err(HttpError::Timeout | HttpError::Network(_)) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("已取消更新下载。".into());
                    }
                    continue;
                }
                Err(_) => break,
            };
            if stream.status != 200 {
                // Server responded cleanly with non-200 HTTP status; no need to retry direct on same URL.
                break;
            }
            let Ok(bytes) = stream.read_bounded(MAX_CHECKSUM_BYTES, Some(cancel)) else {
                if cancel.load(Ordering::Relaxed) {
                    return Err("已取消更新下载。".into());
                }
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            if let Some(hex) = parse_sha256_sums(&text, asset_name) {
                return Ok(hex);
            }
            if idx == 0 {
                // Direct GitHub returned HTTP 200 for SHA256SUMS.txt without an entry for this asset:
                // fail closed immediately rather than trusting a third-party mirror to supply one.
                return Err(format!(
                    "发布校验文件 SHA256SUMS.txt 中未找到 {asset_name} 的 SHA-256 哈希，已中止更新。"
                ));
            }
            break;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        Err("已取消更新下载。".into())
    } else {
        Err("无法获取发布校验文件 SHA256SUMS.txt，为确保安全已中止更新。".into())
    }
}

enum DownloadAttemptErr {
    Cancelled,
    Transport(String),
    Fatal(String),
}

fn stream_download_file<F>(
    url: &str,
    part_path: &Path,
    hint_size: Option<u64>,
    cancel: &AtomicBool,
    client: &HttpClient,
    on_progress: &mut F,
) -> Result<(u64, String), DownloadAttemptErr>
where
    F: FnMut(DownloadProgress),
{
    let parsed = ParsedUrl::parse(url).map_err(DownloadAttemptErr::Fatal)?;
    let headers = [("User-Agent", "Bluefeather-Translator".to_string())];
    let mut stream = client
        .get_download_stream(&parsed, &headers, UPDATE_DOWNLOAD_TIMEOUT_MS, Some(cancel))
        .map_err(|e| match e {
            HttpError::Cancelled => DownloadAttemptErr::Cancelled,
            HttpError::Timeout | HttpError::Network(_) => {
                DownloadAttemptErr::Transport(map_update_http_error(&e))
            }
            _ => DownloadAttemptErr::Fatal(map_update_http_error(&e)),
        })?;
    if stream.status != 200 {
        return Err(DownloadAttemptErr::Fatal(format!(
            "下载服务器返回异常状态（HTTP {}）。",
            stream.status
        )));
    }
    let total = stream.content_length.or(hint_size);
    if let Some(tot) = total {
        if tot > MAX_UPDATE_BYTES {
            return Err(DownloadAttemptErr::Fatal(
                "更新文件体积异常过大，已中止下载。".into(),
            ));
        }
    }

    let mut file = File::create(part_path)
        .map_err(|e| DownloadAttemptErr::Fatal(format!("无法写入更新临时文件：{e}")))?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; 32 * 1024];
    let mut downloaded = 0u64;
    let started = Instant::now();
    let mut last_emit = Instant::now();

    on_progress(DownloadProgress {
        downloaded: 0,
        total,
        bytes_per_sec: 0,
    });

    stream.with_cancel_watcher(Some(cancel), |stream| -> Result<(), DownloadAttemptErr> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(DownloadAttemptErr::Cancelled);
            }
            let n = stream.read(&mut buf).map_err(|e| {
                if cancel.load(Ordering::Relaxed) || e.kind() == std::io::ErrorKind::Interrupted {
                    DownloadAttemptErr::Cancelled
                } else if e.kind() == std::io::ErrorKind::TimedOut {
                    DownloadAttemptErr::Transport(
                        "下载更新超时，请检查网络或尝试切换加速镜像。".to_string(),
                    )
                } else {
                    DownloadAttemptErr::Transport(format!("下载更新中断：{e}"))
                }
            })?;
            if n == 0 {
                return Ok(());
            }
            downloaded = downloaded.saturating_add(n as u64);
            if downloaded > MAX_UPDATE_BYTES {
                return Err(DownloadAttemptErr::Fatal(
                    "更新文件体积超出安全上限，已中止下载。".into(),
                ));
            }
            file.write_all(&buf[..n])
                .map_err(|e| DownloadAttemptErr::Fatal(format!("写入更新文件失败：{e}")))?;
            hasher.update(&buf[..n]);

            if last_emit.elapsed().as_millis() >= 60 {
                let secs = started.elapsed().as_secs_f64().max(0.05);
                on_progress(DownloadProgress {
                    downloaded,
                    total,
                    bytes_per_sec: (downloaded as f64 / secs) as u64,
                });
                last_emit = Instant::now();
            }
        }
    })?;
    file.sync_all()
        .map_err(|e| DownloadAttemptErr::Fatal(format!("刷新更新文件到磁盘失败：{e}")))?;

    let secs = started.elapsed().as_secs_f64().max(0.05);
    on_progress(DownloadProgress {
        downloaded,
        total: total.or(Some(downloaded)),
        bytes_per_sec: (downloaded as f64 / secs) as u64,
    });

    Ok((downloaded, hasher.finalize_hex()))
}

fn sanitize_update_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Bluefeather-Update.exe");
    let clean: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if clean.is_empty() || !clean.to_ascii_lowercase().ends_with(".exe") {
        "Bluefeather-Update.exe".to_string()
    } else {
        clean
    }
}

/// Check whether the current executable directory allows in-place `.exe` hot-swap without UAC.
pub fn can_hot_swap_exe(current_exe: &Path) -> bool {
    let Some(dir) = current_exe.parent() else {
        return false;
    };
    if !current_exe
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        return false;
    }
    let probe = dir.join(format!(".bf-update-probe-{}.tmp", std::process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Atomically hot-swap a running Windows executable (`current.exe -> current.exe.old`,
/// `downloaded.exe -> current.exe`), rolling back cleanly if placement fails.
pub fn apply_hot_swap_exe(current_exe: &Path, downloaded_exe: &Path) -> Result<PathBuf, String> {
    let mut magic = [0u8; 2];
    File::open(downloaded_exe)
        .and_then(|mut f| f.read_exact(&mut magic))
        .map_err(|e| format!("无法读取新版本程序：{e}"))?;
    if &magic != b"MZ" {
        return Err("新版本程序校验失败（无效 PE 文件头）。".into());
    }

    let backup = current_exe.with_extension("exe.old");
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }

    fs::rename(current_exe, &backup)
        .map_err(|e| format!("无法备份当前程序文件（可能缺少目录写入权限）：{e}"))?;

    let place_res = fs::rename(downloaded_exe, current_exe).or_else(|_| {
        fs::copy(downloaded_exe, current_exe)?;
        let _ = fs::remove_file(downloaded_exe);
        Ok::<(), std::io::Error>(())
    });

    if let Err(e) = place_res {
        // Roll back immediately so the user's installation is never left broken
        let _ = fs::rename(&backup, current_exe);
        return Err(format!("替换新版本程序失败，已自动回滚：{e}"));
    }

    Ok(current_exe.to_path_buf())
}

/// Launch the newly hot-swapped executable with `--after-update` so it waits briefly for the
/// exiting old instance to release its `SingleInstance` mutex.
pub fn launch_after_hot_swap(exe_path: &Path) -> Result<(), String> {
    Command::new(exe_path)
        .arg("--after-update")
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法启动新版本程序：{e}"))
}

/// Launch a downloaded Inno Setup installer in silent upgrade mode with automatic restart.
pub fn launch_silent_installer(installer_path: &Path) -> Result<(), String> {
    let file_name = installer_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !file_name.ends_with(".exe")
        || (!file_name.contains("setup") && !file_name.contains("installer"))
    {
        return Err("更新文件不是有效的安装程序，已拒绝以静默安装模式启动。".into());
    }
    let args = [
        "/SILENT",
        "/CLOSEAPPLICATIONS",
        "/RESTARTAPPLICATIONS",
        "/SP-",
    ];
    match Command::new(installer_path).args(args).spawn() {
        Ok(_) => Ok(()),
        Err(e) if e.raw_os_error() == Some(740) => {
            // ERROR_ELEVATION_REQUIRED: shell-launch so Windows shows UAC cleanly
            let file_w = HSTRING::from(installer_path.as_os_str());
            let params_w = HSTRING::from(args.join(" "));
            let res = unsafe {
                ShellExecuteW(
                    HWND::default(),
                    w!("open"),
                    &file_w,
                    &params_w,
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            if (res.0 as isize) > 32 {
                Ok(())
            } else {
                Err("无法启动更新安装程序（需要管理员权限确认）。".into())
            }
        }
        Err(e) => Err(format!("无法启动更新安装程序：{e}")),
    }
}

/// Clean up leftover `.exe.old` backups from a prior hot-swap update.
pub fn cleanup_stale_update_files(current_exe: &Path) {
    let backup = current_exe.with_extension("exe.old");
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }
}

fn map_update_http_error(err: &HttpError) -> String {
    match err {
        HttpError::Cancelled => "已取消更新操作。".into(),
        HttpError::TlsCert => "HTTPS 证书校验失败，请检查系统时间或网络环境。".into(),
        HttpError::Timeout => "连接更新服务器超时，请检查网络、代理设置或切换加速镜像。".into(),
        HttpError::TooLarge => "更新响应过大，已中止读取。".into(),
        HttpError::Network(_) => "无法连接到更新服务器，请检查网络、代理设置或切换加速镜像。".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_sums_parser_and_mirror_helpers_work() {
        let h1 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let h2 = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let txt = format!(
            "# comment\n{h1}  dist/Bluefeather-Translator.exe\n{h2} *Bluefeather-Translator-Setup-2.3.0.exe\n"
        );
        assert_eq!(
            parse_sha256_sums(&txt, "Bluefeather-Translator.exe").as_deref(),
            Some(h1)
        );
        assert_eq!(
            parse_sha256_sums(&txt, "Bluefeather-Translator-Setup-2.3.0.exe").as_deref(),
            Some(h2)
        );
        assert!(parse_sha256_sums(&txt, "missing.exe").is_none());

        assert_eq!(validate_update_mirror("").unwrap(), "");
        assert_eq!(
            validate_update_mirror("https://gh-proxy.com").unwrap(),
            "https://gh-proxy.com/"
        );
        assert!(validate_update_mirror("http://insecure.example.com").is_err());

        let gh_url = "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.0/Bluefeather-Translator.exe";
        assert_eq!(
            apply_mirror_url(gh_url, "https://gh-proxy.com/"),
            format!("https://gh-proxy.com/{gh_url}")
        );
        assert_eq!(apply_mirror_url(gh_url, ""), gh_url);
        assert_eq!(
            apply_mirror_url("https://example.com/other.exe", "https://gh-proxy.com/"),
            "https://example.com/other.exe"
        );
    }

    #[test]
    fn release_json_extracts_both_hot_swap_and_installer_and_digests() {
        let h_exe = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let h_setup = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let payload = serde_json::json!({
            "tag_name": "v2.3.0",
            "html_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.3.0",
            "body": "## 更新\n- 词卡重构",
            "assets": [
                {
                    "name": "Bluefeather-Translator.exe",
                    "browser_download_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.0/Bluefeather-Translator.exe",
                    "size": 1_500_000,
                    "digest": format!("sha256:{h_exe}")
                },
                {
                    "name": "Bluefeather-Translator-Setup-2.3.0.exe",
                    "browser_download_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.0/Bluefeather-Translator-Setup-2.3.0.exe",
                    "size": 30_000_000,
                    "digest": format!("sha256:{h_setup}")
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.0/SHA256SUMS.txt",
                    "size": 256
                }
            ]
        });
        let info = parse_github_release_json(&serde_json::to_vec(&payload).unwrap()).unwrap();
        assert_eq!(info.version, "2.3.0");
        assert_eq!(info.hot_swap_sha256.as_deref(), Some(h_exe));
        assert_eq!(info.installer_sha256.as_deref(), Some(h_setup));
        assert!(info.checksums_url.is_some());

        let pref_hot = info.preferred_asset(true).unwrap();
        assert_eq!(pref_hot.kind, UpdateAssetKind::HotSwapExe);
        assert_eq!(pref_hot.expected_sha256.as_deref(), Some(h_exe));

        let pref_inst = info.preferred_asset(false).unwrap();
        assert_eq!(pref_inst.kind, UpdateAssetKind::InstallerExe);
        assert_eq!(pref_inst.expected_sha256.as_deref(), Some(h_setup));
    }

    #[test]
    fn hot_swap_replaces_exe_creates_backup_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("bf-hotswap-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cur = dir.join("Bluefeather-Translator.exe");
        let dl = dir.join("new.exe");
        fs::write(&cur, b"MZ-old-binary").unwrap();
        fs::write(&dl, b"MZ-new-binary").unwrap();

        assert!(can_hot_swap_exe(&cur));
        let swapped = apply_hot_swap_exe(&cur, &dl).unwrap();
        assert_eq!(swapped, cur);
        assert_eq!(fs::read(&cur).unwrap(), b"MZ-new-binary");
        assert_eq!(fs::read(cur.with_extension("exe.old")).unwrap(), b"MZ-old-binary");

        cleanup_stale_update_files(&cur);
        assert!(!cur.with_extension("exe.old").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_check_cooldown_respects_enabled_and_24h_interval() {
        assert!(!should_auto_check_updates(false, 0, 1000));
        assert!(should_auto_check_updates(true, 0, 1000));
        assert!(!should_auto_check_updates(true, 1000, 1000 + 3600));
        assert!(should_auto_check_updates(
            true,
            1000,
            1000 + AUTO_CHECK_INTERVAL_SECS
        ));
    }

    #[test]
    fn parse_sha256_sums_skips_malformed_lines_and_handles_bom() {
        let h1 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let txt = format!(
            "\u{FEFF}SHA256SUMS:\nmalformed_single_token_without_whitespace\n{h1}  Bluefeather-Translator.exe\n"
        );
        assert_eq!(
            parse_sha256_sums(&txt, "Bluefeather-Translator.exe").as_deref(),
            Some(h1)
        );
    }

    #[test]
    fn sha256_sums_prefers_direct_github_before_mirror() {
        let direct = "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/SHA256SUMS.txt";
        let urls = sha256_sums_candidate_urls(direct, "https://gh-proxy.com/");
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0], direct);
        assert_eq!(urls[1], format!("https://gh-proxy.com/{direct}"));
    }

    #[test]
    fn release_json_never_promotes_hot_swap_exe_into_installer_asset() {
        let payload = serde_json::json!({
            "tag_name": "v2.3.2",
            "html_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.3.2",
            "body": "hot-swap only release",
            "assets": [
                {
                    "name": "Bluefeather-Translator.exe",
                    "browser_download_url": "https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/Bluefeather-Translator.exe",
                    "size": 1_500_000
                }
            ]
        });
        let info = parse_github_release_json(&serde_json::to_vec(&payload).unwrap()).unwrap();
        assert!(info.hot_swap_asset().is_some());
        assert!(
            info.installer_asset().is_none(),
            "Bluefeather-Translator.exe must never be promoted into installer_asset"
        );
        assert_eq!(
            info.preferred_asset(true).map(|a| a.kind),
            Some(UpdateAssetKind::HotSwapExe)
        );
        assert!(
            info.preferred_asset(false).is_none(),
            "non-writable dir must not fall back to launching hot-swap exe as installer"
        );
        assert!(launch_silent_installer(Path::new("Bluefeather-Translator.exe")).is_err());
    }

    #[test]
    fn download_update_asset_fails_closed_when_checksums_url_cannot_verify() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;
        use std::thread;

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
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                match path {
                    "/sums-missing-entry" => {
                        let body = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  OtherFile.exe\n";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(body);
                    }
                    _ => {
                        let _ = conn.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
                let _ = conn.flush();
            }
        });

        let client = HttpClient::new().unwrap();
        let cancel = AtomicBool::new(false);
        let dir = std::env::temp_dir().join(format!("bf-upd-failclosed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let asset = UpdateAsset {
            kind: UpdateAssetKind::HotSwapExe,
            name: "Bluefeather-Translator.exe".into(),
            url: format!("http://127.0.0.1:{port}/Bluefeather-Translator.exe"),
            size_bytes: None,
            expected_sha256: None,
        };

        // 1. SHA256SUMS.txt returned 200 but omitted this asset -> must fail closed!
        let err1 = download_update_asset(
            &asset,
            Some(&format!("http://127.0.0.1:{port}/sums-missing-entry")),
            "",
            &dir,
            &cancel,
            &client,
            |_| {},
        )
        .expect_err("missing entry in published SHA256SUMS.txt must fail closed");
        assert!(err1.contains("SHA256SUMS.txt"), "got: {err1}");

        // 2. SHA256SUMS.txt returned 404 -> must fail closed!
        let err2 = download_update_asset(
            &asset,
            Some(&format!("http://127.0.0.1:{port}/sums-404")),
            "",
            &dir,
            &cancel,
            &client,
            |_| {},
        )
        .expect_err("unreachable published SHA256SUMS.txt must fail closed");
        assert!(err2.contains("SHA256SUMS.txt"), "got: {err2}");

        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_release_tag_from_location_handles_direct_relative_and_mirror_urls() {
        let slug = "NumnumnumM/bluefeather-translator";
        assert_eq!(
            parse_release_tag_from_location(
                "https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.3.2",
                slug
            )
            .as_deref(),
            Some("v2.3.2")
        );
        assert_eq!(
            parse_release_tag_from_location(
                "/numnumnumm/bluefeather-translator/releases/tag/v2.3.3?ref=1#top",
                slug
            )
            .as_deref(),
            Some("v2.3.3")
        );
        assert_eq!(
            parse_release_tag_from_location(
                "https://ghfast.top/https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.4.0",
                slug
            )
            .as_deref(),
            Some("v2.4.0")
        );
        assert!(parse_release_tag_from_location(
            "https://github.com/NumnumnumM/bluefeather-translator/releases",
            slug
        )
        .is_none());
        assert!(parse_release_tag_from_location(
            "https://github.com/NumnumnumM/bluefeather-translator/releases/tag/nightly",
            slug
        )
        .is_none());
    }

    #[test]
    fn parse_github_expanded_assets_html_extracts_urls_digests_and_sizes() {
        let h_setup = "771dcb21b38cb2295b4e8283838273bdaaaba4e724bc44aeadf7f1d94581755c";
        let h_exe = "cce04dd3590257f0f485249f66d89c8d45c68ec1c53b3a54d5fd4a426c6c24cf";
        let html = format!(
            r#"<div class="Box"><ul>
                <li class="Box-row">
                    <a href="/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/Bluefeather-Translator-Setup-2.3.2.exe"><span>Bluefeather-Translator-Setup-2.3.2.exe</span></a>
                    <span class="Truncate-text">sha256:{h_setup}</span>
                    <span>28.9 MB</span>
                </li>
                <li class="Box-row">
                    <a href="/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/Bluefeather-Translator.exe"><span>Bluefeather-Translator.exe</span></a>
                    <span class="Truncate-text">sha256:{h_exe}</span>
                    <span>1.49 MB</span>
                </li>
                <li class="Box-row">
                    <a href="/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/SHA256SUMS.txt"><span>SHA256SUMS.txt</span></a>
                    <span>198 Bytes</span>
                </li>
                <li class="Box-row">
                    <a href="/NumnumnumM/bluefeather-translator/archive/refs/tags/v2.3.2.zip"><span>Source code</span> (zip)</a>
                </li>
            </ul></div>"#
        );

        let info = parse_github_expanded_assets_html(
            "NumnumnumM/bluefeather-translator",
            "v2.3.2",
            &html,
        )
        .unwrap();
        assert_eq!(info.version, "2.3.2");
        assert_eq!(info.tag, "v2.3.2");
        assert_eq!(
            info.html_url,
            "https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.3.2"
        );
        assert_eq!(
            info.hot_swap_url.as_deref(),
            Some("https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/Bluefeather-Translator.exe")
        );
        assert_eq!(info.hot_swap_sha256.as_deref(), Some(h_exe));
        assert!(info.hot_swap_size.unwrap() > 1_400_000);
        assert_eq!(
            info.installer_url.as_deref(),
            Some("https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/Bluefeather-Translator-Setup-2.3.2.exe")
        );
        assert_eq!(info.installer_sha256.as_deref(), Some(h_setup));
        assert!(info.installer_size.unwrap() > 28_000_000);
        assert_eq!(
            info.checksums_url.as_deref(),
            Some("https://github.com/NumnumnumM/bluefeather-translator/releases/download/v2.3.2/SHA256SUMS.txt")
        );
    }

    #[test]
    fn parse_release_from_sha256_sums_builds_verified_assets_and_rejects_empty() {
        let h_exe = "cce04dd3590257f0f485249f66d89c8d45c68ec1c53b3a54d5fd4a426c6c24cf";
        let h_setup = "771dcb21b38cb2295b4e8283838273bdaaaba4e724bc44aeadf7f1d94581755c";
        let sums = format!(
            "\u{FEFF}{h_exe}  Bluefeather-Translator.exe\n{h_setup}  Bluefeather-Translator-Setup-2.3.2.exe\n"
        );
        let info = parse_release_from_sha256_sums(
            "NumnumnumM/bluefeather-translator",
            "v2.3.2",
            &sums,
        )
        .unwrap();
        assert_eq!(info.version, "2.3.2");
        assert_eq!(info.hot_swap_sha256.as_deref(), Some(h_exe));
        assert_eq!(info.installer_sha256.as_deref(), Some(h_setup));
        assert!(info.checksums_url.is_some());

        assert!(parse_release_from_sha256_sums(
            "NumnumnumM/bluefeather-translator",
            "v2.3.2",
            "# empty manifest\n"
        )
        .is_err());
    }
}
