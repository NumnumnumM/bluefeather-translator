//! Dual-toolchain-safe Win32 WebView2 preview host (`WebViewEnvHub` + `WebViewPreviewHost`).
//!
//! - **MSVC (`x86_64-pc-windows-msvc`, CI & Release)**: uses Microsoft's official
//!   `WebView2LoaderStatic.lib` via `webview2-com-sys` (`CreateCoreWebView2EnvironmentWithOptions`)
//!   — zero external `WebView2Loader.dll` required at runtime.
//! - **GNU (`x86_64-pc-windows-gnu`, local dev & tests)**: NEVER references `webview2-com-sys`'s
//!   dynamic DLL import thunks (avoiding `STATUS_DLL_NOT_FOUND` on test binaries); instead loads
//!   `WebView2Loader.dll` dynamically if present and falls back directly to the system-installed
//!   Edge WebView2 Runtime's `EmbeddedBrowserWebView.dll` discovered from the Windows registry.
//! - **Zero idle overhead**: `WebViewEnvHub::new` does 0 ms / 0 MB work until the first host is
//!   created, shares one `ICoreWebView2Environment` across all hosts, and calls `TrySuspend`
//!   whenever a preview pane is hidden.
//! - **Offline sandbox**: intercepts `*` via `WebResourceRequested`, serving ONLY
//!   `https://bluefeather.local/*` from an injected [`AssetResolver`] with a strict CSP, returning
//!   403 for all external origins, cancelling external navigations, blocking new windows, and
//!   routing `Esc` / `Ctrl+Enter` back to Win32.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use webview2_com_sys::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, ICoreWebView2AcceleratorKeyPressedEventArgs,
    ICoreWebView2AcceleratorKeyPressedEventHandler,
    ICoreWebView2AcceleratorKeyPressedEventHandler_Impl, ICoreWebView2Controller,
    ICoreWebView2Controller2, ICoreWebView2CreateCoreWebView2ControllerCompletedHandler,
    ICoreWebView2CreateCoreWebView2ControllerCompletedHandler_Impl,
    ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler,
    ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler_Impl, ICoreWebView2Environment,
    ICoreWebView2NavigationStartingEventArgs, ICoreWebView2NavigationStartingEventHandler,
    ICoreWebView2NavigationStartingEventHandler_Impl, ICoreWebView2NewWindowRequestedEventArgs,
    ICoreWebView2NewWindowRequestedEventHandler, ICoreWebView2NewWindowRequestedEventHandler_Impl,
    ICoreWebView2TrySuspendCompletedHandler, ICoreWebView2TrySuspendCompletedHandler_Impl,
    ICoreWebView2WebMessageReceivedEventArgs, ICoreWebView2WebMessageReceivedEventHandler,
    ICoreWebView2WebMessageReceivedEventHandler_Impl, ICoreWebView2WebResourceRequestedEventArgs,
    ICoreWebView2WebResourceRequestedEventHandler,
    ICoreWebView2WebResourceRequestedEventHandler_Impl, ICoreWebView2_13, ICoreWebView2_3,
    COREWEBVIEW2_COLOR, COREWEBVIEW2_KEY_EVENT_KIND, COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
    COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN, COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK,
    COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
};
use windows::core::{implement, w, HSTRING, HRESULT, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{BOOL, HWND, RECT};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    KEY_READ, KEY_WOW64_32KEY, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::WinRT::EventRegistrationToken;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_ESCAPE, VK_MENU, VK_RETURN, VK_SHIFT,
};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

/// Virtual offline origin served exclusively from embedded assets.
pub const PREVIEW_ORIGIN: &str = "https://bluefeather.local/";

/// Default idle timeout (seconds) after all WebView2 hosts become hidden/inactive before
/// closing idle controllers and releasing the shared `ICoreWebView2Environment`.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 180;

/// Official Microsoft Evergreen WebView2 Runtime bootstrapper download link.
pub const WEBVIEW2_DOWNLOAD_URL: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";

const PREVIEW_ORIGIN_NO_SLASH: &str = "https://bluefeather.local";

const EDGE_WEBVIEW_CHANNELS: &[&str] = &[
    "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}", // Evergreen Stable
    "{2CD8A007-E189-409D-A2C8-9AF4EF3C72AA}", // Beta
    "{0D50BFEC-CD6A-4F9A-964C-C7416E3ACB10}", // Dev
    "{65C35B14-6C1D-4122-AC46-7148CC9D6497}", // Canary
];

const MIN_WEBVIEW2_VERSION: [u32; 4] = [86, 0, 616, 0];

/// Static embedded asset payload returned by [`AssetResolver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedAsset {
    pub bytes: &'static [u8],
    pub content_type: &'static str,
    pub content_encoding: Option<&'static str>,
}

/// Decoupled asset lookup function injected by the application layer
/// (e.g. `preview_html::lookup_preview_asset`).
pub type AssetResolver = Arc<dyn Fn(&str) -> Option<ResolvedAsset> + Send + Sync>;

/// Build the shared offline [`AssetResolver`] backed by embedded `assets/preview/` bytes.
pub fn build_embedded_asset_resolver() -> AssetResolver {
    Arc::new(|url_or_path: &str| {
        crate::core::preview_html::lookup_preview_asset(url_or_path).map(|a| ResolvedAsset {
            bytes: a.bytes,
            content_type: a.content_type,
            content_encoding: a.content_encoding,
        })
    })
}

/// Build the WebView2 `theme` JSON message from [`crate::ui::palette::Palette`] and
/// [`crate::core::config::DisplaySettings`] with a caller-specified card background `bg_rgb`.
pub fn build_preview_theme_json_with_bg(
    palette: crate::ui::palette::Palette,
    display: &crate::core::config::DisplaySettings,
    bg_rgb: u32,
) -> String {
    build_preview_theme_json_compact(palette, display, bg_rgb, false)
}

/// Build the WebView2 `theme` JSON message with explicit card background and `compact` mode
/// (tight margins matching inline Popup / Spotlight cards).
pub fn build_preview_theme_json_compact(
    palette: crate::ui::palette::Palette,
    display: &crate::core::config::DisplaySettings,
    bg_rgb: u32,
    compact: bool,
) -> String {
    let hex = |rgb: u32| format!("#{:06X}", rgb & 0x00FF_FFFF);
    let font_size_pt = display.font_size.clamp(8, 32) as f32;
    let line_height = (1.58 + (display.spacing.clamp(0, 24) as f32) * 0.035).clamp(1.38, 2.4);
    crate::core::preview_html::build_theme_message_json_compact(
        palette.dark,
        &hex(bg_rgb),
        &hex(palette.ink),
        &hex(palette.muted),
        &hex(palette.accent),
        &hex(palette.accent_soft),
        &hex(palette.subtle),
        &hex(palette.border),
        &display.font_family,
        font_size_pt,
        line_height,
        compact,
    )
}

/// Build the WebView2 `theme` JSON message for Result cards / inline preview panes.
pub fn build_preview_theme_json(
    palette: crate::ui::palette::Palette,
    display: &crate::core::config::DisplaySettings,
) -> String {
    build_preview_theme_json_with_bg(palette, display, palette.card_result)
}

/// Events emitted from [`WebViewPreviewHost`] back to Win32 UI surfaces.
#[derive(Debug, Clone, PartialEq)]
pub enum PreviewHostEvent {
    Ready,
    HeightChanged(f32),
    OpenExternalUrl(String),
    CopyText(String),
    EscapePressed,
    SubmitShortcut,
    InitFailed(String),
}

/// Classification for intercepted Chromium accelerator keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceleratorAction {
    Allow,
    Suppress,
    EmitEscape,
    EmitSubmitShortcut,
}

/// Strict Content-Security-Policy header attached to every local preview response.
pub fn build_csp_header() -> &'static str {
    "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'"
}

/// Return `true` ONLY for safe local URLs under `https://bluefeather.local/*`.
///
/// Rejects external hosts, look-alike subdomains (`https://bluefeather.local.evil.com/`),
/// userinfo tricks (`https://bluefeather.local@evil.com/`), non-HTTPS schemes,
/// backslashes, control characters, and `..` path traversal segments.
pub fn is_safe_preview_url(url: &str) -> bool {
    if url.is_empty()
        || url.len() > 2048
        || url.chars().any(|c| (c as u32) < 0x20 || c == '\x7F' || c == '\\')
    {
        return false;
    }
    let Some(prefix) = url.get(..PREVIEW_ORIGIN.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(PREVIEW_ORIGIN) {
        return false;
    }
    let rest = &url[PREVIEW_ORIGIN.len()..];
    let path_only = rest.split(['?', '#']).next().unwrap_or("");
    for seg in path_only.split('/') {
        if seg == ".." {
            return false;
        }
        let lower = seg.to_ascii_lowercase();
        if lower == "%2e%2e" || lower == ".%2e" || lower == "%2e." {
            return false;
        }
    }
    true
}

/// Extract the leading-slash path (without query/fragment) from a safe preview URL.
pub fn extract_preview_path(url: &str) -> Option<&str> {
    if !is_safe_preview_url(url) {
        return None;
    }
    let after_host = &url[PREVIEW_ORIGIN_NO_SLASH.len()..];
    let path = after_host.split(['?', '#']).next().unwrap_or("/");
    if path.is_empty() {
        Some("/")
    } else {
        Some(path)
    }
}

/// Validate an external URL requested by a clicked link inside the preview page.
///
/// Allows ONLY `http://`, `https://`, and `mailto:` with non-empty targets and no
/// control characters.
pub fn is_allowed_external_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.len() > 2048
        || trimmed
            .chars()
            .any(|c| (c as u32) < 0x20 || c == '\x7F' || c.is_whitespace())
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("https://") {
        return !rest.is_empty();
    }
    if let Some(rest) = lower.strip_prefix("http://") {
        return !rest.is_empty();
    }
    if let Some(rest) = lower.strip_prefix("mailto:") {
        return !rest.is_empty();
    }
    false
}

/// Parse a `WebMessageReceived` JSON payload emitted by `preview.js` into a
/// validated [`PreviewHostEvent`].
pub fn parse_web_message(raw_json: &str) -> Option<PreviewHostEvent> {
    let parsed: serde_json::Value = serde_json::from_str(raw_json).ok()?;
    let val = match parsed {
        serde_json::Value::String(inner) => serde_json::from_str::<serde_json::Value>(&inner).ok()?,
        other => other,
    };
    let obj = val.as_object()?;
    let msg_type = obj.get("type")?.as_str()?;
    match msg_type {
        "ready" => Some(PreviewHostEvent::Ready),
        "height" => {
            let h = obj
                .get("cssHeight")
                .or_else(|| obj.get("height"))
                .and_then(|v| v.as_f64())?;
            if !h.is_finite() || !(0.0..=100_000.0).contains(&h) {
                return None;
            }
            Some(PreviewHostEvent::HeightChanged(h as f32))
        }
        "open_link" => {
            let url = obj.get("url")?.as_str()?.trim();
            if !is_allowed_external_url(url) {
                return None;
            }
            Some(PreviewHostEvent::OpenExternalUrl(url.to_string()))
        }
        "copy_text" => {
            let text = obj.get("text")?.as_str()?;
            Some(PreviewHostEvent::CopyText(text.to_string()))
        }
        _ => None,
    }
}

fn is_resync_web_message(raw_json: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return false;
    };
    let val = match parsed {
        serde_json::Value::String(inner) => match serde_json::from_str::<serde_json::Value>(&inner) {
            Ok(v) => v,
            Err(_) => return false,
        },
        other => other,
    };
    val.as_object()
        .and_then(|obj| obj.get("type"))
        .and_then(|v| v.as_str())
        == Some("resync")
}

fn parse_web_message_diagnostics(raw_json: &str) -> Option<(Option<bool>, Option<usize>)> {
    let parsed: serde_json::Value = serde_json::from_str(raw_json).ok()?;
    let val = match parsed {
        serde_json::Value::String(inner) => serde_json::from_str::<serde_json::Value>(&inner).ok()?,
        other => other,
    };
    let obj = val.as_object()?;
    let katex_loaded = obj.get("katexLoaded").and_then(|v| v.as_bool());
    let rendered_math = obj
        .get("renderedMath")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    if katex_loaded.is_some() || rendered_math.is_some() {
        Some((katex_loaded, rendered_math))
    } else {
        None
    }
}

/// Classify a WebView2 accelerator key press to forward app shortcuts and block
/// unwanted browser navigation/devtools keys.
pub fn classify_accelerator_key(
    vk: u32,
    ctrl: bool,
    shift: bool,
    alt: bool,
) -> AcceleratorAction {
    const VK_F3: u32 = 0x72;
    const VK_F5: u32 = 0x74;
    const VK_F12: u32 = 0x7B;
    const VK_LEFT: u32 = 0x25;
    const VK_RIGHT: u32 = 0x27;
    const VK_BROWSER_BACK: u32 = 0xA6;
    const VK_BROWSER_FORWARD: u32 = 0xA7;
    const VK_BROWSER_REFRESH: u32 = 0xA8;

    if vk == u32::from(VK_ESCAPE.0) && !ctrl && !alt {
        return AcceleratorAction::EmitEscape;
    }
    if vk == u32::from(VK_RETURN.0) && ctrl && !alt {
        return AcceleratorAction::EmitSubmitShortcut;
    }
    if matches!(
        vk,
        VK_F3 | VK_F5 | VK_F12 | VK_BROWSER_BACK | VK_BROWSER_FORWARD | VK_BROWSER_REFRESH
    ) {
        return AcceleratorAction::Suppress;
    }
    if alt && matches!(vk, VK_LEFT | VK_RIGHT) {
        return AcceleratorAction::Suppress;
    }
    if ctrl && !alt {
        // Suppress reload (R), print (P), save (S), open (O), view-source (U),
        // close/new tab/window (W/T/N), and DevTools (Ctrl+Shift+I / J).
        if matches!(
            vk,
            0x52 /* R */ | 0x50 /* P */ | 0x53 /* S */ | 0x4F /* O */
                | 0x55 /* U */ | 0x57 /* W */ | 0x4E /* N */ | 0x54 /* T */
        ) {
            return AcceleratorAction::Suppress;
        }
        if shift && matches!(vk, 0x49 /* I */ | 0x4A /* J */) {
            return AcceleratorAction::Suppress;
        }
    }
    AcceleratorAction::Allow
}

/// Coalescing pending-message queue flushed in strict order (`theme` first, then `render`)
/// when the preview page becomes ready or resumes from suspension.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PendingPreviewQueue {
    pending_theme: Option<String>,
    pending_render: Option<String>,
}

impl PendingPreviewQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_theme(&mut self, json: String) {
        self.pending_theme = Some(json);
    }

    pub fn set_render(&mut self, json: String) {
        self.pending_render = Some(json);
    }

    pub fn pending_theme(&self) -> Option<&str> {
        self.pending_theme.as_deref()
    }

    pub fn pending_render(&self) -> Option<&str> {
        self.pending_render.as_deref()
    }

    pub fn has_pending(&self) -> bool {
        self.pending_theme.is_some() || self.pending_render.is_some()
    }

    pub fn clear(&mut self) {
        self.pending_theme = None;
        self.pending_render = None;
    }

    /// Drain pending messages in deterministic order: theme before render.
    pub fn take_ordered(&mut self) -> Vec<String> {
        let mut out = Vec::with_capacity(2);
        if let Some(theme) = self.pending_theme.take() {
            out.push(theme);
        }
        if let Some(render) = self.pending_render.take() {
            out.push(render);
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Runtime Detection & Dual-Toolchain Environment Creation
// ---------------------------------------------------------------------------

fn parse_webview2_version(raw: &str) -> Option<[u32; 4]> {
    let mut parts = raw.trim().split('.').map(str::parse::<u32>);
    Some([
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    ])
}

fn embedded_dll_subpath() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        "EBWebView\\x64\\EmbeddedBrowserWebView.dll"
    }
    #[cfg(target_arch = "x86")]
    {
        "EBWebView\\x86\\EmbeddedBrowserWebView.dll"
    }
    #[cfg(target_arch = "aarch64")]
    {
        "EBWebView\\arm64\\EmbeddedBrowserWebView.dll"
    }
}

fn read_registry_string(root: HKEY, subkey: &str, value_name: &str, wow64_32: bool) -> Option<String> {
    let subkey_w = HSTRING::from(subkey);
    let val_w = HSTRING::from(value_name);
    let access = if wow64_32 {
        KEY_READ | KEY_WOW64_32KEY
    } else {
        KEY_READ
    };
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(root, &subkey_w, 0, access, &mut hkey).is_err() {
            return None;
        }
        let mut kind = REG_VALUE_TYPE::default();
        let mut byte_len = 0u32;
        let query_len = RegQueryValueExW(
            hkey,
            &val_w,
            None,
            Some(&mut kind),
            None,
            Some(&mut byte_len),
        );
        if query_len.is_err()
            || byte_len == 0
            || (kind != REG_SZ && kind != REG_EXPAND_SZ)
        {
            let _ = RegCloseKey(hkey);
            return None;
        }
        let u16_len = (byte_len as usize).div_ceil(2);
        let mut buf = vec![0u16; u16_len];
        let ok = RegQueryValueExW(
            hkey,
            &val_w,
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut byte_len),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if !ok {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

static CACHED_INSTALLED_WEBVIEW2: OnceLock<Option<(PathBuf, String)>> = OnceLock::new();
static CACHED_WEBVIEW2_VERSION: OnceLock<Option<String>> = OnceLock::new();

fn probe_installed_webview2() -> Option<(PathBuf, String)> {
    let roots = [
        (HKEY_CURRENT_USER, false),
        (HKEY_LOCAL_MACHINE, true),
        (HKEY_LOCAL_MACHINE, false),
    ];
    let dll_rel = embedded_dll_subpath();

    for guid in EDGE_WEBVIEW_CHANNELS {
        let state_key = format!("SOFTWARE\\Microsoft\\EdgeUpdate\\ClientState\\{guid}");
        for &(root, wow32) in &roots {
            if let Some(eb_folder) = read_registry_string(root, &state_key, "EBWebView", wow32) {
                let folder = PathBuf::from(&eb_folder);
                let version_str = read_registry_string(root, &state_key, "pv", wow32).or_else(
                    || {
                        folder
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(|s| s.to_string())
                    },
                );
                if let Some(ver_str) = version_str {
                    if let Some(ver) = parse_webview2_version(&ver_str) {
                        if ver >= MIN_WEBVIEW2_VERSION {
                            let dll_path = folder.join(dll_rel);
                            if dll_path.is_file() {
                                return Some((dll_path, ver_str));
                            }
                        }
                    }
                }
            }
        }

        let clients_key = format!("SOFTWARE\\Microsoft\\EdgeUpdate\\Clients\\{guid}");
        for &(root, wow32) in &roots {
            if let Some(ver_str) = read_registry_string(root, &clients_key, "pv", wow32) {
                let Some(ver) = parse_webview2_version(&ver_str) else {
                    continue;
                };
                if ver < MIN_WEBVIEW2_VERSION {
                    continue;
                }
                if let Some(loc) = read_registry_string(root, &clients_key, "location", wow32) {
                    let dll_path = PathBuf::from(loc).join(&ver_str).join(dll_rel);
                    if dll_path.is_file() {
                        return Some((dll_path, ver_str));
                    }
                }
            }
        }
    }
    None
}

fn find_installed_webview2() -> Option<&'static (PathBuf, String)> {
    CACHED_INSTALLED_WEBVIEW2
        .get_or_init(probe_installed_webview2)
        .as_ref()
}

/// Detect an installed Microsoft Edge WebView2 Runtime version string (e.g. `"131.0.2903.86"`).
///
/// Fast, side-effect-free, cached in a process-wide [`OnceLock`] so repeated streaming/UI checks
/// perform zero registry or filesystem syscalls, and safe on both `x86_64-pc-windows-gnu` and
/// `x86_64-pc-windows-msvc` (zero link-time dependency on `WebView2Loader.dll`).
pub fn detect_webview2_version() -> Option<String> {
    CACHED_WEBVIEW2_VERSION
        .get_or_init(|| {
            if let Some((_, version)) = find_installed_webview2() {
                return Some(version.clone());
            }
            detect_version_via_loader_dll()
        })
        .clone()
}

fn detect_version_via_loader_dll() -> Option<String> {
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    type GetVersionFn = unsafe extern "system" fn(PCWSTR, *mut PWSTR) -> HRESULT;
    unsafe {
        let Ok(hmod) = LoadLibraryW(w!("WebView2Loader.dll")) else {
            return None;
        };
        let result = (|| {
            let proc_addr =
                GetProcAddress(hmod, windows::core::s!("GetAvailableCoreWebView2BrowserVersionString"))?;
            let func: GetVersionFn = std::mem::transmute(proc_addr);
            let mut out = PWSTR::null();
            if func(PCWSTR::null(), &mut out).is_ok() {
                take_cotaskmem_string(out).filter(|s| !s.trim().is_empty())
            } else {
                None
            }
        })();
        let _ = FreeLibrary(hmod);
        result
    }
}

#[cfg(target_env = "msvc")]
fn create_environment_with_options(
    user_data_folder: &Path,
    handler: &ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler,
) -> Result<(), String> {
    let folder_w = HSTRING::from(user_data_folder.as_os_str());
    unsafe {
        webview2_com_sys::Microsoft::Web::WebView2::Win32::CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            &folder_w,
            None,
            handler,
        )
        .map_err(|e| format!("初始化 WebView2 环境失败：{e}"))
    }
}

#[cfg(not(target_env = "msvc"))]
fn create_environment_with_options(
    user_data_folder: &Path,
    handler: &ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler,
) -> Result<(), String> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    type LoaderCreateEnvFn =
        unsafe extern "system" fn(PCWSTR, PCWSTR, *mut c_void, *mut c_void) -> HRESULT;
    type InternalCreateEnvFn =
        unsafe extern "system" fn(bool, i32, PCWSTR, *mut c_void, *mut c_void) -> HRESULT;

    static CACHED_LOADER_MOD: OnceLock<Option<isize>> = OnceLock::new();
    static CACHED_EMBEDDED_MOD: OnceLock<Option<isize>> = OnceLock::new();

    let folder_w = HSTRING::from(user_data_folder.as_os_str());

    // 1. Prefer WebView2Loader.dll if present alongside executable or on PATH.
    let loader_handle = *CACHED_LOADER_MOD.get_or_init(|| unsafe {
        LoadLibraryW(w!("WebView2Loader.dll"))
            .ok()
            .map(|h| h.0 as isize)
    });
    if let Some(raw_hmod) = loader_handle {
        unsafe {
            let hmod = HMODULE(raw_hmod as *mut c_void);
            if let Some(proc_addr) = GetProcAddress(
                hmod,
                windows::core::s!("CreateCoreWebView2EnvironmentWithOptions"),
            ) {
                let func: LoaderCreateEnvFn = std::mem::transmute(proc_addr);
                let hr = func(
                    PCWSTR::null(),
                    PCWSTR(folder_w.as_ptr()),
                    std::ptr::null_mut(),
                    handler.as_raw(),
                );
                return hr
                    .ok()
                    .map_err(|e| format!("WebView2Loader 初始化失败：{e}"));
            }
        }
    }

    // 2. Direct zero-DLL load of the system Evergreen WebView2 Runtime's EmbeddedBrowserWebView.dll.
    let embedded_handle = *CACHED_EMBEDDED_MOD.get_or_init(|| {
        let (dll_path, _) = find_installed_webview2()?;
        let dll_w = HSTRING::from(dll_path.as_os_str());
        unsafe { LoadLibraryW(&dll_w).ok().map(|h| h.0 as isize) }
    });
    let Some(raw_hmod) = embedded_handle else {
        return Err("未检测到 Microsoft Edge WebView2 运行时。".into());
    };
    unsafe {
        let hmod = HMODULE(raw_hmod as *mut c_void);
        let Some(proc_addr) = GetProcAddress(
            hmod,
            windows::core::s!("CreateWebViewEnvironmentWithOptionsInternal"),
        ) else {
            return Err("WebView2 运行时缺少所需入口函数。".into());
        };
        let func: InternalCreateEnvFn = std::mem::transmute(proc_addr);
        let hr = func(
            true,
            0, // WebView2RunTimeType::Installed
            PCWSTR(folder_w.as_ptr()),
            std::ptr::null_mut(),
            handler.as_raw(),
        );
        hr.ok()
            .map_err(|e| format!("初始化 WebView2 运行时失败：{e}"))
    }
}

// ---------------------------------------------------------------------------
// STA COM Init & Memory Helpers
// ---------------------------------------------------------------------------

thread_local! {
    static STA_COM_INITIALIZED: Cell<bool> = const { Cell::new(false) };
}

fn ensure_sta_com_initialized() {
    STA_COM_INITIALIZED.with(|done| {
        if !done.get() {
            unsafe {
                // Accept S_OK, S_FALSE, or RPC_E_CHANGED_MODE gracefully.
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            }
            done.set(true);
        }
    });
}

unsafe fn take_cotaskmem_string(ptr: PWSTR) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let text = ptr.to_string().ok();
    CoTaskMemFree(Some(ptr.0.cast()));
    text
}

fn rgb_to_webview_color(rgb: u32) -> COREWEBVIEW2_COLOR {
    COREWEBVIEW2_COLOR {
        A: 255,
        R: ((rgb >> 16) & 0xFF) as u8,
        G: ((rgb >> 8) & 0xFF) as u8,
        B: (rgb & 0xFF) as u8,
    }
}

fn is_dark_rgb(rgb: u32) -> bool {
    let r = (rgb >> 16) & 0xFF;
    let g = (rgb >> 8) & 0xFF;
    let b = rgb & 0xFF;
    (r * 299 + g * 587 + b * 114) < 128_000
}

fn build_asset_response_headers(asset: &ResolvedAsset) -> String {
    let mut headers = format!(
        "Content-Type: {}\r\nContent-Security-Policy: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: public, max-age=31536000, immutable",
        asset.content_type,
        build_csp_header(),
    );
    if let Some(enc) = asset.content_encoding {
        headers.push_str("\r\nContent-Encoding: ");
        headers.push_str(enc);
    }
    headers
}

fn build_empty_error_headers() -> String {
    format!(
        "Content-Type: text/plain; charset=utf-8\r\nContent-Security-Policy: {}\r\nX-Content-Type-Options: nosniff",
        build_csp_header(),
    )
}

// ---------------------------------------------------------------------------
// Lazy Shared WebViewEnvHub
// ---------------------------------------------------------------------------

type EnvWaiter = Box<dyn FnOnce(Result<ICoreWebView2Environment, String>)>;

enum EnvPhase {
    Idle,
    Initializing { waiters: Vec<EnvWaiter> },
    Ready(ICoreWebView2Environment),
    #[cfg(test)]
    ReadyMock,
    Failed(String),
}

struct EnvHubInner {
    user_data_folder: PathBuf,
    phase: EnvPhase,
    hosts: Vec<Weak<RefCell<HostInner>>>,
    idle_timeout: Duration,
    idle_since: Option<Instant>,
    idle_timer_id: usize,
}

impl EnvHubInner {
    fn is_ready(&self) -> bool {
        #[cfg(test)]
        if matches!(self.phase, EnvPhase::ReadyMock) {
            return true;
        }
        matches!(self.phase, EnvPhase::Ready(_))
    }
}

impl Drop for EnvHubInner {
    fn drop(&mut self) {
        disarm_idle_timer_locked(self);
    }
}

thread_local! {
    static ENV_IDLE_TIMERS: RefCell<HashMap<usize, Weak<RefCell<EnvHubInner>>>> =
        RefCell::new(HashMap::new());
}

fn disarm_idle_timer_locked(st: &mut EnvHubInner) {
    let tid = st.idle_timer_id;
    if tid != 0 {
        st.idle_timer_id = 0;
        ENV_IDLE_TIMERS.with(|m| {
            if let Ok(mut map) = m.try_borrow_mut() {
                map.remove(&tid);
            }
        });
        unsafe {
            let _ = KillTimer(HWND::default(), tid);
        }
    }
}

fn arm_idle_timer_locked(hub: &Rc<RefCell<EnvHubInner>>, st: &mut EnvHubInner, delay: Duration) {
    disarm_idle_timer_locked(st);
    let delay_ms = delay.as_millis().clamp(16, u32::MAX as u128) as u32;
    let tid = unsafe { SetTimer(HWND::default(), 0, delay_ms, Some(env_idle_timer_proc)) };
    if tid != 0 {
        st.idle_timer_id = tid;
        ENV_IDLE_TIMERS.with(|m| {
            if let Ok(mut map) = m.try_borrow_mut() {
                map.insert(tid, Rc::downgrade(hub));
            }
        });
    }
}

unsafe extern "system" fn env_idle_timer_proc(
    _hwnd: HWND,
    _msg: u32,
    timer_id: usize,
    _time: u32,
) {
    let hub_rc = ENV_IDLE_TIMERS.with(|m| {
        m.try_borrow()
            .ok()
            .and_then(|map| map.get(&timer_id).and_then(Weak::upgrade))
    });
    let Some(hub) = hub_rc else {
        ENV_IDLE_TIMERS.with(|m| {
            if let Ok(mut map) = m.try_borrow_mut() {
                map.remove(&timer_id);
            }
        });
        let _ = KillTimer(HWND::default(), timer_id);
        return;
    };
    let _ = reclaim_idle_hosts_at(&hub, Instant::now());
}

fn prune_hosts_and_check_visible(hosts: &mut Vec<Weak<RefCell<HostInner>>>) -> bool {
    let mut any_visible = false;
    hosts.retain(|w| {
        let Some(rc) = w.upgrade() else {
            return false;
        };
        let keep = match rc.try_borrow() {
            Ok(hs) => {
                if hs.closed {
                    false
                } else {
                    if hs.desired_visible {
                        any_visible = true;
                    }
                    true
                }
            }
            // Conservatively keep a currently borrowed host alive and treat it as active.
            Err(_) => {
                any_visible = true;
                true
            }
        };
        keep
    });
    any_visible
}

fn refresh_hub_idle_state(hub: &Rc<RefCell<EnvHubInner>>, now: Instant, reset_idle_clock: bool) {
    let Ok(mut st) = hub.try_borrow_mut() else {
        return;
    };
    let any_visible = prune_hosts_and_check_visible(&mut st.hosts);
    if any_visible {
        st.idle_since = None;
        disarm_idle_timer_locked(&mut st);
        return;
    }
    if !st.hosts.is_empty() || st.is_ready() {
        if reset_idle_clock || st.idle_since.is_none() {
            st.idle_since = Some(now);
        }
        let since = st.idle_since.unwrap_or(now);
        let remaining = st
            .idle_timeout
            .saturating_sub(now.saturating_duration_since(since));
        arm_idle_timer_locked(hub, &mut st, remaining);
    } else {
        st.idle_since = None;
        disarm_idle_timer_locked(&mut st);
    }
}

fn reclaim_idle_hosts_at(hub: &Rc<RefCell<EnvHubInner>>, now: Instant) -> usize {
    let to_close: Vec<Rc<RefCell<HostInner>>> = {
        let Ok(mut st) = hub.try_borrow_mut() else {
            return 0;
        };
        let any_visible = prune_hosts_and_check_visible(&mut st.hosts);
        if any_visible {
            st.idle_since = None;
            disarm_idle_timer_locked(&mut st);
            return 0;
        }
        if st.hosts.is_empty() && !st.is_ready() {
            st.idle_since = None;
            disarm_idle_timer_locked(&mut st);
            return 0;
        }
        let Some(since) = st.idle_since else {
            st.idle_since = Some(now);
            let timeout = st.idle_timeout;
            arm_idle_timer_locked(hub, &mut st, timeout);
            return 0;
        };
        let elapsed = now.saturating_duration_since(since);
        if elapsed < st.idle_timeout {
            let remaining = st.idle_timeout.saturating_sub(elapsed);
            arm_idle_timer_locked(hub, &mut st, remaining);
            return 0;
        }
        disarm_idle_timer_locked(&mut st);
        st.hosts.iter().filter_map(Weak::upgrade).collect()
    };

    let mut closed_count = 0usize;
    for host_rc in to_close {
        if close_host_inner(&host_rc, false) {
            closed_count += 1;
        }
    }

    // Drop any released `ICoreWebView2Environment` OUTSIDE the RefCell borrow.
    let dropped_phase: Option<EnvPhase> = {
        let Ok(mut st) = hub.try_borrow_mut() else {
            return closed_count;
        };
        let any_visible = prune_hosts_and_check_visible(&mut st.hosts);
        if st.hosts.is_empty() && st.is_ready() {
            st.idle_since = None;
            disarm_idle_timer_locked(&mut st);
            Some(std::mem::replace(&mut st.phase, EnvPhase::Idle))
        } else if any_visible {
            st.idle_since = None;
            disarm_idle_timer_locked(&mut st);
            None
        } else if !st.hosts.is_empty() {
            st.idle_since = Some(now);
            let timeout = st.idle_timeout;
            arm_idle_timer_locked(hub, &mut st, timeout);
            None
        } else {
            st.idle_since = None;
            disarm_idle_timer_locked(&mut st);
            None
        }
    };
    drop(dropped_phase);
    closed_count
}

/// Lazy shared `ICoreWebView2Environment` hub for the UI thread.
///
/// Cheaply cloneable via internal `Rc<RefCell<_>>` so the main window and standalone
/// preview window share a single Chromium browser process while incurring 0 ms / 0 MB
/// startup overhead until the first preview host is actually opened, and automatically
/// closing idle hosts + releasing `ICoreWebView2Environment` after [`DEFAULT_IDLE_TIMEOUT_SECS`]
/// of inactivity so Chromium child processes exit cleanly.
#[derive(Clone)]
pub struct WebViewEnvHub {
    inner: Rc<RefCell<EnvHubInner>>,
}

impl WebViewEnvHub {
    /// Construct a new lazy hub targeting `user_data_folder` (e.g.
    /// `%LOCALAPPDATA%\Bluefeather-Translator\webview2`). Performs zero I/O or COM work.
    pub fn new(user_data_folder: PathBuf) -> Self {
        Self {
            inner: Rc::new(RefCell::new(EnvHubInner {
                user_data_folder,
                phase: EnvPhase::Idle,
                hosts: Vec::new(),
                idle_timeout: Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
                idle_since: None,
                idle_timer_id: 0,
            })),
        }
    }

    pub fn user_data_folder(&self) -> PathBuf {
        self.inner
            .try_borrow()
            .ok()
            .map(|st| st.user_data_folder.clone())
            .unwrap_or_default()
    }

    pub fn is_ready(&self) -> bool {
        self.inner
            .try_borrow()
            .ok()
            .is_some_and(|st| st.is_ready())
    }

    pub fn has_failed(&self) -> bool {
        self.inner
            .try_borrow()
            .ok()
            .is_some_and(|st| matches!(st.phase, EnvPhase::Failed(_)))
    }

    pub fn failure_reason(&self) -> Option<String> {
        self.inner.try_borrow().ok().and_then(|st| match &st.phase {
            EnvPhase::Failed(msg) => Some(msg.clone()),
            _ => None,
        })
    }

    /// Configure the inactivity duration after which hidden/idle WebView2 hosts and the shared
    /// `ICoreWebView2Environment` are automatically released (default: 180 seconds).
    pub fn set_idle_timeout(&self, timeout: Duration) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            st.idle_timeout = timeout;
        }
        refresh_hub_idle_state(&self.inner, Instant::now(), false);
    }

    pub fn idle_timeout(&self) -> Duration {
        self.inner
            .try_borrow()
            .ok()
            .map(|st| st.idle_timeout)
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS))
    }

    /// Number of currently registered non-closed hosts attached to this hub.
    pub fn active_host_count(&self) -> usize {
        let Ok(mut st) = self.inner.try_borrow_mut() else {
            return 0;
        };
        let _ = prune_hosts_and_check_visible(&mut st.hosts);
        st.hosts.len()
    }

    /// Number of currently registered non-closed hosts marked visible (`desired_visible == true`).
    pub fn visible_host_count(&self) -> usize {
        let Ok(mut st) = self.inner.try_borrow_mut() else {
            return 0;
        };
        let _ = prune_hosts_and_check_visible(&mut st.hosts);
        st.hosts
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|h| h.try_borrow().ok().is_some_and(|hs| !hs.closed && hs.desired_visible))
            .count()
    }

    /// Timestamp when all live hosts became hidden/inactive (or when the last host closed while
    /// the environment was still ready), or `None` when any host is visible or hub is idle.
    pub fn idle_since(&self) -> Option<Instant> {
        self.inner.try_borrow().ok().and_then(|st| st.idle_since)
    }

    /// Reclaim all idle hidden hosts and release the shared `ICoreWebView2Environment` when
    /// inactivity at `now` meets or exceeds [`Self::idle_timeout`]. Returns closed host count.
    pub fn reclaim_idle_if_expired(&self, now: Instant) -> usize {
        reclaim_idle_hosts_at(&self.inner, now)
    }

    #[cfg(test)]
    pub(crate) fn set_mock_ready_for_test(&self) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            st.phase = EnvPhase::ReadyMock;
        }
        refresh_hub_idle_state(&self.inner, Instant::now(), false);
    }

    #[cfg(test)]
    pub(crate) fn create_mock_host_for_test(
        &self,
        visible: bool,
        page_ready: bool,
    ) -> WebViewPreviewHost {
        let inner = Rc::new(RefCell::new(HostInner {
            parent: HWND::default(),
            bounds: RECT::default(),
            bg_rgb: 0xFFFFFF,
            desired_visible: visible,
            page_ready,
            katex_loaded: false,
            rendered_math_count: 0,
            suspended: false,
            suspending_in_flight: false,
            resume_requested: false,
            pending_suspend: false,
            closed: false,
            failed: None,
            pending: PendingPreviewQueue::new(),
            last_resync_snapshot: None,
            resolver: Arc::new(|_| None),
            on_event: Rc::new(|_| {}),
            env_hub: Rc::downgrade(&self.inner),
            env: None,
            controller: None,
            webview: None,
            tokens: EventTokens::default(),
        }));
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            st.hosts.push(Rc::downgrade(&inner));
        }
        refresh_hub_idle_state(&self.inner, Instant::now(), true);
        WebViewPreviewHost { inner }
    }

    /// Ensure the shared `ICoreWebView2Environment` is created and invoke `on_ready`
    /// once available (synchronously if already ready/failed, asynchronously on first init).
    pub fn ensure_environment(
        &self,
        on_ready: impl FnOnce(Result<ICoreWebView2Environment, String>) + 'static,
    ) {
        let immediate: Option<(Result<ICoreWebView2Environment, String>, EnvWaiter)> = {
            let Ok(mut st) = self.inner.try_borrow_mut() else {
                return;
            };
            match &mut st.phase {
                EnvPhase::Ready(env) => Some((Ok(env.clone()), Box::new(on_ready))),
                #[cfg(test)]
                EnvPhase::ReadyMock => {
                    return;
                }
                EnvPhase::Failed(msg) => Some((Err(msg.clone()), Box::new(on_ready))),
                EnvPhase::Initializing { waiters } => {
                    waiters.push(Box::new(on_ready));
                    return;
                }
                EnvPhase::Idle => {
                    st.phase = EnvPhase::Initializing {
                        waiters: vec![Box::new(on_ready)],
                    };
                    None
                }
            }
        };

        if let Some((res, cb)) = immediate {
            cb(res);
            return;
        }

        let folder = self.user_data_folder();
        if let Err(e) = std::fs::create_dir_all(&folder) {
            self.finish_init(Err(format!("无法创建 WebView2 数据目录：{e}")));
            return;
        }

        ensure_sta_com_initialized();

        let handler: ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler =
            EnvCompletedHandler {
                hub: Rc::clone(&self.inner),
            }
            .into();

        if let Err(err) = create_environment_with_options(&folder, &handler) {
            self.finish_init(Err(err));
        }
    }

    fn finish_init(&self, result: Result<ICoreWebView2Environment, String>) {
        finish_env_hub(&self.inner, result);
    }

    /// Lazily create a [`WebViewPreviewHost`] attached to `parent` using this shared environment.
    pub fn create_host(
        &self,
        parent: HWND,
        initial_bounds: RECT,
        bg_rgb: u32,
        resolver: AssetResolver,
        on_event: impl Fn(PreviewHostEvent) + 'static,
    ) -> WebViewPreviewHost {
        WebViewPreviewHost::create(self, parent, initial_bounds, bg_rgb, resolver, on_event)
    }
}

fn finish_env_hub(
    hub: &Rc<RefCell<EnvHubInner>>,
    result: Result<ICoreWebView2Environment, String>,
) {
    let waiters: Vec<EnvWaiter> = {
        let Ok(mut st) = hub.try_borrow_mut() else {
            return;
        };
        let old = std::mem::replace(
            &mut st.phase,
            match &result {
                Ok(env) => EnvPhase::Ready(env.clone()),
                Err(msg) => EnvPhase::Failed(msg.clone()),
            },
        );
        match old {
            EnvPhase::Initializing { waiters } => waiters,
            other => {
                st.phase = other;
                return;
            }
        }
    };
    for waiter in waiters {
        waiter(result.clone());
    }
    refresh_hub_idle_state(hub, Instant::now(), false);
}

#[implement(ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler)]
struct EnvCompletedHandler {
    hub: Rc<RefCell<EnvHubInner>>,
}

impl ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler_Impl for EnvCompletedHandler_Impl {
    fn Invoke(
        &self,
        errorcode: HRESULT,
        result: Option<&ICoreWebView2Environment>,
    ) -> windows::core::Result<()> {
        let outcome = if errorcode.is_err() {
            Err(format!("WebView2 环境创建失败 ({errorcode:?})"))
        } else if let Some(env) = result {
            Ok(env.clone())
        } else {
            Err("WebView2 环境对象为空。".into())
        };
        finish_env_hub(&self.hub, outcome);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// WebViewPreviewHost
// ---------------------------------------------------------------------------

#[derive(Default)]
struct EventTokens {
    web_resource: Option<EventRegistrationToken>,
    nav_starting: Option<EventRegistrationToken>,
    new_window: Option<EventRegistrationToken>,
    web_message: Option<EventRegistrationToken>,
    accel_key: Option<EventRegistrationToken>,
}

type EventCallback = Rc<dyn Fn(PreviewHostEvent)>;

struct HostInner {
    parent: HWND,
    bounds: RECT,
    bg_rgb: u32,
    desired_visible: bool,
    page_ready: bool,
    katex_loaded: bool,
    rendered_math_count: usize,
    suspended: bool,
    suspending_in_flight: bool,
    resume_requested: bool,
    pending_suspend: bool,
    closed: bool,
    failed: Option<String>,
    pending: PendingPreviewQueue,
    last_resync_snapshot: Option<(String, bool)>,
    resolver: AssetResolver,
    on_event: EventCallback,
    env_hub: Weak<RefCell<EnvHubInner>>,
    env: Option<ICoreWebView2Environment>,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    tokens: EventTokens,
}

/// Embedded sandboxed WebView2 host for offline Markdown + KaTeX preview.
pub struct WebViewPreviewHost {
    inner: Rc<RefCell<HostInner>>,
}

impl Drop for WebViewPreviewHost {
    fn drop(&mut self) {
        self.close();
    }
}

impl WebViewPreviewHost {
    /// Start asynchronous WebView2 creation attached to `parent`.
    pub fn create(
        env_hub: &WebViewEnvHub,
        parent: HWND,
        initial_bounds: RECT,
        bg_rgb: u32,
        resolver: AssetResolver,
        on_event: impl Fn(PreviewHostEvent) + 'static,
    ) -> Self {
        let inner = Rc::new(RefCell::new(HostInner {
            parent,
            bounds: initial_bounds,
            bg_rgb,
            desired_visible: true,
            page_ready: false,
            katex_loaded: false,
            rendered_math_count: 0,
            suspended: false,
            suspending_in_flight: false,
            resume_requested: false,
            pending_suspend: false,
            closed: false,
            failed: None,
            pending: PendingPreviewQueue::new(),
            last_resync_snapshot: None,
            resolver,
            on_event: Rc::new(on_event),
            env_hub: Rc::downgrade(&env_hub.inner),
            env: None,
            controller: None,
            webview: None,
            tokens: EventTokens::default(),
        }));

        if let Ok(mut hub_st) = env_hub.inner.try_borrow_mut() {
            hub_st.hosts.push(Rc::downgrade(&inner));
        }
        refresh_hub_idle_state(&env_hub.inner, Instant::now(), false);

        let weak_host = Rc::downgrade(&inner);
        env_hub.ensure_environment(move |env_res| {
            let Some(host_rc) = weak_host.upgrade() else {
                return;
            };
            match env_res {
                Ok(env) => {
                    let parent_hwnd = {
                        let Ok(mut st) = host_rc.try_borrow_mut() else {
                            return;
                        };
                        if st.closed {
                            return;
                        }
                        st.env = Some(env.clone());
                        st.parent
                    };
                    let ctrl_handler: ICoreWebView2CreateCoreWebView2ControllerCompletedHandler =
                        ControllerCompletedHandler {
                            host: Rc::downgrade(&host_rc),
                        }
                        .into();
                    let call_res = unsafe { env.CreateCoreWebView2Controller(parent_hwnd, &ctrl_handler) };
                    if let Err(e) = call_res {
                        mark_host_failed(&host_rc, format!("创建 WebView2 控制器失败：{e}"));
                    }
                }
                Err(msg) => {
                    mark_host_failed(&host_rc, msg);
                }
            }
        });

        Self { inner }
    }

    pub fn set_bounds(&mut self, rect: RECT) {
        let ctrl = {
            let Ok(mut st) = self.inner.try_borrow_mut() else {
                return;
            };
            st.bounds = rect;
            if st.closed {
                return;
            }
            st.controller.clone()
        };
        if let Some(ctrl) = ctrl {
            unsafe {
                let _ = ctrl.SetBounds(rect);
            }
        }
    }

    pub fn notify_parent_window_position_changed(&self) {
        let ctrl = self
            .inner
            .try_borrow()
            .ok()
            .and_then(|st| st.controller.clone());
        if let Some(ctrl) = ctrl {
            unsafe {
                let _ = ctrl.NotifyParentWindowPositionChanged();
            }
        }
    }

    pub fn set_visible(&mut self, visible: bool) {
        if visible {
            self.resume();
        }
        let (ctrl, hub_opt) = {
            let Ok(mut st) = self.inner.try_borrow_mut() else {
                return;
            };
            st.desired_visible = visible;
            if st.closed {
                return;
            }
            (st.controller.clone(), st.env_hub.upgrade())
        };
        if let Some(ctrl) = ctrl {
            unsafe {
                let _ = ctrl.SetIsVisible(BOOL::from(visible));
            }
        }
        if let Some(hub) = hub_opt {
            refresh_hub_idle_state(&hub, Instant::now(), !visible);
        }
    }

    pub fn set_background_color(&mut self, rgb: u32) {
        let (ctrl, wv) = {
            let Ok(mut st) = self.inner.try_borrow_mut() else {
                return;
            };
            st.bg_rgb = rgb;
            if st.closed {
                return;
            }
            (st.controller.clone(), st.webview.clone())
        };
        apply_background_and_scheme(ctrl.as_ref(), wv.as_ref(), rgb);
    }

    pub fn post_theme_json(&mut self, json: String) {
        let direct_wv = {
            let Ok(mut st) = self.inner.try_borrow_mut() else {
                return;
            };
            if st.closed || st.failed.is_some() {
                return;
            }
            if st.page_ready && !st.suspended && !st.suspending_in_flight {
                st.webview.clone()
            } else {
                st.pending.set_theme(json);
                return;
            }
        };
        if let Some(wv) = direct_wv {
            post_json_to_webview(&wv, &json);
        }
    }

    pub fn post_render_json(&mut self, json: String) {
        let direct_wv = {
            let Ok(mut st) = self.inner.try_borrow_mut() else {
                return;
            };
            if st.closed || st.failed.is_some() {
                return;
            }
            if st.page_ready && !st.suspended && !st.suspending_in_flight {
                st.webview.clone()
            } else {
                st.pending.set_render(json);
                return;
            }
        };
        if let Some(wv) = direct_wv {
            post_json_to_webview(&wv, &json);
        }
    }

    /// Record the latest raw Markdown snapshot so an incoming `{"type":"resync"}` from
    /// `preview.js` can immediately replay a full `render` message without extra caller wiring.
    pub fn set_resync_snapshot(&mut self, raw: &str, streaming: bool) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            if st.closed {
                return;
            }
            if let Some((ref mut buf, ref mut stream_flag)) = st.last_resync_snapshot {
                buf.clear();
                buf.push_str(raw);
                *stream_flag = streaming;
            } else {
                st.last_resync_snapshot = Some((raw.to_string(), streaming));
            }
        }
    }

    /// Return `true` when messages can be delivered immediately to the live JS page without
    /// queueing in `PendingPreviewQueue`.
    pub fn can_accept_patch_now(&self) -> bool {
        self.inner.try_borrow().ok().is_some_and(|st| {
            !st.closed
                && st.failed.is_none()
                && st.page_ready
                && !st.suspended
                && !st.suspending_in_flight
                && !st.pending_suspend
        })
    }

    /// Clear rendered blocks cleanly so stale content never flashes when reusing a warm host.
    pub fn clear_content(&mut self) {
        if let Ok(mut st) = self.inner.try_borrow_mut() {
            st.last_resync_snapshot = None;
        }
        self.post_render_json(r#"{"type":"render","streaming":false,"blocks":[]}"#.to_string());
    }

    /// Hide and call `ICoreWebView2_3::TrySuspend` to reclaim renderer memory when inactive.
    pub fn suspend(&mut self) {
        let (ctrl, wv, hub_opt) = {
            let Ok(mut st) = self.inner.try_borrow_mut() else {
                return;
            };
            if st.closed || st.failed.is_some() || st.suspended || st.suspending_in_flight {
                st.desired_visible = false;
                st.resume_requested = false;
                let hub = st.env_hub.upgrade();
                drop(st);
                if let Some(hub) = hub {
                    refresh_hub_idle_state(&hub, Instant::now(), false);
                }
                return;
            }
            st.desired_visible = false;
            st.resume_requested = false;
            if !st.page_ready {
                st.pending_suspend = true;
                let hub = st.env_hub.upgrade();
                drop(st);
                if let Some(hub) = hub {
                    refresh_hub_idle_state(&hub, Instant::now(), true);
                }
                return;
            }
            st.pending_suspend = false;
            if st.webview.is_some() {
                st.suspending_in_flight = true;
            } else {
                st.suspended = true;
            }
            (st.controller.clone(), st.webview.clone(), st.env_hub.upgrade())
        };
        if let Some(ctrl) = ctrl {
            unsafe {
                let _ = ctrl.SetIsVisible(BOOL(0));
            }
        }
        if let Some(wv) = wv {
            request_try_suspend(&self.inner, &wv);
        }
        if let Some(hub) = hub_opt {
            refresh_hub_idle_state(&hub, Instant::now(), true);
        }
    }

    /// Resume a previously suspended WebView2 instance and flush any queued messages.
    pub fn resume(&mut self) {
        let (wv_to_resume, queued, hub_opt) = {
            let Ok(mut st) = self.inner.try_borrow_mut() else {
                return;
            };
            st.pending_suspend = false;
            st.resume_requested = true;
            if st.closed || st.failed.is_some() {
                return;
            }
            let hub = st.env_hub.upgrade();
            if st.suspending_in_flight {
                // TrySuspendHandler::Invoke will observe `resume_requested == true` and
                // immediately call `Resume()` + flush queued messages once TrySuspend finishes.
                drop(st);
                if let Some(hub) = hub {
                    refresh_hub_idle_state(&hub, Instant::now(), true);
                }
                return;
            }
            let wv = if st.suspended {
                st.suspended = false;
                st.webview.clone()
            } else {
                None
            };
            let queued = if st.page_ready {
                st.pending.take_ordered()
            } else {
                Vec::new()
            };
            (
                wv.or_else(|| if !queued.is_empty() { st.webview.clone() } else { None }),
                queued,
                hub,
            )
        };
        if let Some(wv) = wv_to_resume {
            unsafe {
                if let Ok(wv3) = wv.cast::<ICoreWebView2_3>() {
                    let _ = wv3.Resume();
                }
            }
            for msg in queued {
                post_json_to_webview(&wv, &msg);
            }
        }
        if let Some(hub) = hub_opt {
            refresh_hub_idle_state(&hub, Instant::now(), true);
        }
    }

    pub fn is_ready(&self) -> bool {
        self.inner
            .try_borrow()
            .ok()
            .is_some_and(|st| st.page_ready && !st.closed && st.failed.is_none())
    }

    pub fn is_closed(&self) -> bool {
        self.inner.try_borrow().ok().is_some_and(|st| st.closed)
    }

    pub fn is_suspended(&self) -> bool {
        self.inner
            .try_borrow()
            .ok()
            .is_some_and(|st| st.suspended || st.pending_suspend || st.suspending_in_flight)
    }

    pub fn katex_loaded(&self) -> bool {
        self.inner
            .try_borrow()
            .ok()
            .is_some_and(|st| st.katex_loaded)
    }

    pub fn rendered_math_count(&self) -> usize {
        self.inner
            .try_borrow()
            .ok()
            .map_or(0, |st| st.rendered_math_count)
    }

    pub fn has_failed(&self) -> bool {
        self.inner
            .try_borrow()
            .ok()
            .is_some_and(|st| st.failed.is_some())
    }

    pub fn failure_reason(&self) -> Option<String> {
        self.inner
            .try_borrow()
            .ok()
            .and_then(|st| st.failed.clone())
    }

    /// Cleanly detach event handlers, close the WebView2 controller, and release COM objects.
    pub fn close(&mut self) {
        let _ = close_host_inner(&self.inner, true);
    }
}

fn close_host_inner(host: &Rc<RefCell<HostInner>>, notify_hub: bool) -> bool {
    let (ctrl, wv, tokens, env_opt, hub_opt) = {
        let Ok(mut st) = host.try_borrow_mut() else {
            return false;
        };
        if st.closed {
            return false;
        }
        st.closed = true;
        st.desired_visible = false;
        st.page_ready = false;
        st.suspended = false;
        st.suspending_in_flight = false;
        st.resume_requested = false;
        st.pending_suspend = false;
        st.pending.clear();
        (
            st.controller.take(),
            st.webview.take(),
            std::mem::take(&mut st.tokens),
            st.env.take(),
            st.env_hub.upgrade(),
        )
    };

    unsafe {
        if let Some(wv) = wv {
            if let Some(tok) = tokens.web_resource {
                let _ = wv.remove_WebResourceRequested(tok);
            }
            if let Some(tok) = tokens.nav_starting {
                let _ = wv.remove_NavigationStarting(tok);
            }
            if let Some(tok) = tokens.new_window {
                let _ = wv.remove_NewWindowRequested(tok);
            }
            if let Some(tok) = tokens.web_message {
                let _ = wv.remove_WebMessageReceived(tok);
            }
        }
        if let Some(ctrl) = ctrl {
            if let Some(tok) = tokens.accel_key {
                let _ = ctrl.remove_AcceleratorKeyPressed(tok);
            }
            let _ = ctrl.Close();
        }
    }
    drop(env_opt);

    if notify_hub {
        if let Some(hub) = hub_opt {
            refresh_hub_idle_state(&hub, Instant::now(), false);
        }
    }
    true
}

fn post_json_to_webview(wv: &ICoreWebView2, json: &str) {
    let payload = HSTRING::from(json);
    unsafe {
        let _ = wv.PostWebMessageAsJson(&payload);
    }
}

fn apply_background_and_scheme(
    ctrl: Option<&ICoreWebView2Controller>,
    wv: Option<&ICoreWebView2>,
    rgb: u32,
) {
    unsafe {
        if let Some(ctrl) = ctrl {
            if let Ok(ctrl2) = ctrl.cast::<ICoreWebView2Controller2>() {
                let _ = ctrl2.SetDefaultBackgroundColor(rgb_to_webview_color(rgb));
            }
        }
        if let Some(wv) = wv {
            if let Ok(wv13) = wv.cast::<ICoreWebView2_13>() {
                if let Ok(profile) = wv13.Profile() {
                    let scheme = if is_dark_rgb(rgb) {
                        COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK
                    } else {
                        COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT
                    };
                    let _ = profile.SetPreferredColorScheme(scheme);
                }
            }
        }
    }
}

fn emit_host_event(host: &Rc<RefCell<HostInner>>, event: PreviewHostEvent) {
    let cb = {
        let Ok(st) = host.try_borrow() else {
            return;
        };
        if st.closed {
            return;
        }
        Rc::clone(&st.on_event)
    };
    (cb)(event);
}

fn mark_host_failed(host: &Rc<RefCell<HostInner>>, reason: String) {
    let cb = {
        let Ok(mut st) = host.try_borrow_mut() else {
            return;
        };
        if st.closed || st.failed.is_some() {
            return;
        }
        st.failed = Some(reason.clone());
        Rc::clone(&st.on_event)
    };
    (cb)(PreviewHostEvent::InitFailed(reason));
}

fn request_try_suspend(host: &Rc<RefCell<HostInner>>, wv: &ICoreWebView2) {
    unsafe {
        if let Ok(wv3) = wv.cast::<ICoreWebView2_3>() {
            let handler: ICoreWebView2TrySuspendCompletedHandler = TrySuspendHandler {
                host: Rc::downgrade(host),
            }
            .into();
            let _ = wv3.TrySuspend(&handler);
        }
    }
}

fn attach_controller(host: &Rc<RefCell<HostInner>>, ctrl: ICoreWebView2Controller) {
    let webview = match unsafe { ctrl.CoreWebView2() } {
        Ok(wv) => wv,
        Err(e) => {
            unsafe {
                let _ = ctrl.Close();
            }
            mark_host_failed(host, format!("获取 CoreWebView2 实例失败：{e}"));
            return;
        }
    };

    let (env, bounds, bg_rgb, desired_visible, resolver) = {
        let Ok(st) = host.try_borrow() else {
            unsafe {
                let _ = ctrl.Close();
            }
            return;
        };
        if st.closed {
            unsafe {
                let _ = ctrl.Close();
            }
            return;
        }
        let Some(env) = st.env.clone() else {
            unsafe {
                let _ = ctrl.Close();
            }
            return;
        };
        (
            env,
            st.bounds,
            st.bg_rgb,
            st.desired_visible,
            Arc::clone(&st.resolver),
        )
    };

    // Set opaque theme-matched background & color scheme BEFORE showing or navigating.
    apply_background_and_scheme(Some(&ctrl), Some(&webview), bg_rgb);

    unsafe {
        let _ = ctrl.SetBounds(bounds);
        let _ = ctrl.SetIsVisible(BOOL::from(desired_visible));

        if let Ok(settings) = webview.Settings() {
            let _ = settings.SetIsScriptEnabled(BOOL(1));
            let _ = settings.SetIsWebMessageEnabled(BOOL(1));
            let _ = settings.SetAreDefaultScriptDialogsEnabled(BOOL(0));
            let _ = settings.SetIsStatusBarEnabled(BOOL(0));
            let _ = settings.SetAreDevToolsEnabled(BOOL(0));
            let _ = settings.SetAreDefaultContextMenusEnabled(BOOL(0));
            let _ = settings.SetAreHostObjectsAllowed(BOOL(0));
            let _ = settings.SetIsZoomControlEnabled(BOOL(0));
            let _ = settings.SetIsBuiltInErrorPageEnabled(BOOL(0));
        }
    }

    let mut tokens = EventTokens::default();

    // 1. Offline asset interceptor: serve ONLY https://bluefeather.local/*, 403 everything else.
    unsafe {
        let _ = webview.AddWebResourceRequestedFilter(
            w!("*"),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
        );
        let res_handler: ICoreWebView2WebResourceRequestedEventHandler =
            WebResourceHandler { env, resolver }.into();
        let mut tok = EventRegistrationToken::default();
        if webview
            .add_WebResourceRequested(&res_handler, &mut tok)
            .is_ok()
        {
            tokens.web_resource = Some(tok);
        }

        // 2. NavigationStarting: cancel any top-level navigation outside https://bluefeather.local/*.
        let nav_handler: ICoreWebView2NavigationStartingEventHandler =
            NavigationStartingHandler.into();
        let mut tok = EventRegistrationToken::default();
        if webview
            .add_NavigationStarting(&nav_handler, &mut tok)
            .is_ok()
        {
            tokens.nav_starting = Some(tok);
        }

        // 3. NewWindowRequested: block all popup/new-window attempts.
        let new_win_handler: ICoreWebView2NewWindowRequestedEventHandler =
            NewWindowRequestedHandler.into();
        let mut tok = EventRegistrationToken::default();
        if webview
            .add_NewWindowRequested(&new_win_handler, &mut tok)
            .is_ok()
        {
            tokens.new_window = Some(tok);
        }

        // 4. AcceleratorKeyPressed: route Esc & Ctrl+Enter to Win32, suppress browser shortcuts.
        let accel_handler: ICoreWebView2AcceleratorKeyPressedEventHandler =
            AcceleratorKeyHandler {
                host: Rc::downgrade(host),
            }
            .into();
        let mut tok = EventRegistrationToken::default();
        if ctrl
            .add_AcceleratorKeyPressed(&accel_handler, &mut tok)
            .is_ok()
        {
            tokens.accel_key = Some(tok);
        }

        // 5. WebMessageReceived: handle ready / height / open_link / copy_text JSON messages.
        let msg_handler: ICoreWebView2WebMessageReceivedEventHandler = WebMessageHandler {
            host: Rc::downgrade(host),
        }
        .into();
        let mut tok = EventRegistrationToken::default();
        if webview
            .add_WebMessageReceived(&msg_handler, &mut tok)
            .is_ok()
        {
            tokens.web_message = Some(tok);
        }
    }

    {
        let Ok(mut st) = host.try_borrow_mut() else {
            unsafe {
                let _ = ctrl.Close();
            }
            return;
        };
        if st.closed {
            unsafe {
                let _ = ctrl.Close();
            }
            return;
        }
        st.controller = Some(ctrl);
        st.webview = Some(webview.clone());
        st.tokens = tokens;
    }

    let origin_w = HSTRING::from(PREVIEW_ORIGIN);
    if let Err(e) = unsafe { webview.Navigate(&origin_w) } {
        mark_host_failed(host, format!("导航到本地预览页失败：{e}"));
    }
}

// ---------------------------------------------------------------------------
// COM Event & Completion Handlers
// ---------------------------------------------------------------------------

#[implement(ICoreWebView2CreateCoreWebView2ControllerCompletedHandler)]
struct ControllerCompletedHandler {
    host: Weak<RefCell<HostInner>>,
}

impl ICoreWebView2CreateCoreWebView2ControllerCompletedHandler_Impl
    for ControllerCompletedHandler_Impl
{
    fn Invoke(
        &self,
        errorcode: HRESULT,
        result: Option<&ICoreWebView2Controller>,
    ) -> windows::core::Result<()> {
        let Some(host_rc) = self.host.upgrade() else {
            if let Some(ctrl) = result {
                unsafe {
                    let _ = ctrl.Close();
                }
            }
            return Ok(());
        };
        if errorcode.is_err() {
            mark_host_failed(&host_rc, format!("创建 WebView2 控制器失败 ({errorcode:?})"));
            return Ok(());
        }
        let Some(ctrl) = result else {
            mark_host_failed(&host_rc, "WebView2 控制器对象为空。".into());
            return Ok(());
        };
        attach_controller(&host_rc, ctrl.clone());
        Ok(())
    }
}

#[implement(ICoreWebView2WebResourceRequestedEventHandler)]
struct WebResourceHandler {
    env: ICoreWebView2Environment,
    resolver: AssetResolver,
}

impl ICoreWebView2WebResourceRequestedEventHandler_Impl for WebResourceHandler_Impl {
    fn Invoke(
        &self,
        _sender: Option<&ICoreWebView2>,
        args: Option<&ICoreWebView2WebResourceRequestedEventArgs>,
    ) -> windows::core::Result<()> {
        let Some(args) = args else {
            return Ok(());
        };
        unsafe {
            let req = args.Request()?;
            let mut uri_ptr = PWSTR::null();
            req.Uri(&mut uri_ptr)?;
            let uri = take_cotaskmem_string(uri_ptr).unwrap_or_default();

            if let Some(path) = extract_preview_path(&uri) {
                let resolved = (self.resolver)(path).or_else(|| (self.resolver)(&uri));
                if let Some(asset) = resolved {
                    let stream = SHCreateMemStream(Some(asset.bytes));
                    let headers_w = HSTRING::from(build_asset_response_headers(&asset));
                    if let Ok(resp) = self.env.CreateWebResourceResponse(
                        stream.as_ref(),
                        200,
                        w!("OK"),
                        &headers_w,
                    ) {
                        let _ = args.SetResponse(&resp);
                    }
                    return Ok(());
                }
                let headers_w = HSTRING::from(build_empty_error_headers());
                if let Ok(resp) = self.env.CreateWebResourceResponse(
                    None,
                    404,
                    w!("Not Found"),
                    &headers_w,
                ) {
                    let _ = args.SetResponse(&resp);
                }
                return Ok(());
            }

            // Deny every external / unsafe origin with 403 Forbidden.
            let headers_w = HSTRING::from(build_empty_error_headers());
            if let Ok(resp) = self.env.CreateWebResourceResponse(
                None,
                403,
                w!("Forbidden"),
                &headers_w,
            ) {
                let _ = args.SetResponse(&resp);
            }
        }
        Ok(())
    }
}

#[implement(ICoreWebView2NavigationStartingEventHandler)]
struct NavigationStartingHandler;

impl ICoreWebView2NavigationStartingEventHandler_Impl for NavigationStartingHandler_Impl {
    fn Invoke(
        &self,
        _sender: Option<&ICoreWebView2>,
        args: Option<&ICoreWebView2NavigationStartingEventArgs>,
    ) -> windows::core::Result<()> {
        let Some(args) = args else {
            return Ok(());
        };
        unsafe {
            let mut uri_ptr = PWSTR::null();
            if args.Uri(&mut uri_ptr).is_ok() {
                let uri = take_cotaskmem_string(uri_ptr).unwrap_or_default();
                if !is_safe_preview_url(&uri) {
                    let _ = args.SetCancel(BOOL(1));
                }
            } else {
                let _ = args.SetCancel(BOOL(1));
            }
        }
        Ok(())
    }
}

#[implement(ICoreWebView2NewWindowRequestedEventHandler)]
struct NewWindowRequestedHandler;

impl ICoreWebView2NewWindowRequestedEventHandler_Impl for NewWindowRequestedHandler_Impl {
    fn Invoke(
        &self,
        _sender: Option<&ICoreWebView2>,
        args: Option<&ICoreWebView2NewWindowRequestedEventArgs>,
    ) -> windows::core::Result<()> {
        if let Some(args) = args {
            unsafe {
                let _ = args.SetHandled(BOOL(1));
            }
        }
        Ok(())
    }
}

#[implement(ICoreWebView2AcceleratorKeyPressedEventHandler)]
struct AcceleratorKeyHandler {
    host: Weak<RefCell<HostInner>>,
}

impl ICoreWebView2AcceleratorKeyPressedEventHandler_Impl for AcceleratorKeyHandler_Impl {
    fn Invoke(
        &self,
        _sender: Option<&ICoreWebView2Controller>,
        args: Option<&ICoreWebView2AcceleratorKeyPressedEventArgs>,
    ) -> windows::core::Result<()> {
        let Some(args) = args else {
            return Ok(());
        };
        unsafe {
            let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
            if args.KeyEventKind(&mut kind).is_err() {
                return Ok(());
            }
            if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
            {
                return Ok(());
            }
            let mut vk = 0u32;
            if args.VirtualKey(&mut vk).is_err() {
                return Ok(());
            }
            let ctrl = GetKeyState(i32::from(VK_CONTROL.0)) < 0;
            let shift = GetKeyState(i32::from(VK_SHIFT.0)) < 0;
            let alt = GetKeyState(i32::from(VK_MENU.0)) < 0;
            match classify_accelerator_key(vk, ctrl, shift, alt) {
                AcceleratorAction::Allow => {}
                AcceleratorAction::Suppress => {
                    let _ = args.SetHandled(BOOL(1));
                }
                AcceleratorAction::EmitEscape => {
                    let _ = args.SetHandled(BOOL(1));
                    if let Some(host_rc) = self.host.upgrade() {
                        emit_host_event(&host_rc, PreviewHostEvent::EscapePressed);
                    }
                }
                AcceleratorAction::EmitSubmitShortcut => {
                    let _ = args.SetHandled(BOOL(1));
                    if let Some(host_rc) = self.host.upgrade() {
                        emit_host_event(&host_rc, PreviewHostEvent::SubmitShortcut);
                    }
                }
            }
        }
        Ok(())
    }
}

#[implement(ICoreWebView2WebMessageReceivedEventHandler)]
struct WebMessageHandler {
    host: Weak<RefCell<HostInner>>,
}

impl ICoreWebView2WebMessageReceivedEventHandler_Impl for WebMessageHandler_Impl {
    fn Invoke(
        &self,
        _sender: Option<&ICoreWebView2>,
        args: Option<&ICoreWebView2WebMessageReceivedEventArgs>,
    ) -> windows::core::Result<()> {
        let Some(args) = args else {
            return Ok(());
        };
        let Some(host_rc) = self.host.upgrade() else {
            return Ok(());
        };
        let raw_msg = unsafe {
            let mut json_ptr = PWSTR::null();
            if args.WebMessageAsJson(&mut json_ptr).is_ok() {
                take_cotaskmem_string(json_ptr)
            } else {
                let mut str_ptr = PWSTR::null();
                if args.TryGetWebMessageAsString(&mut str_ptr).is_ok() {
                    take_cotaskmem_string(str_ptr)
                } else {
                    None
                }
            }
        };
        let Some(raw_msg) = raw_msg else {
            return Ok(());
        };
        if is_resync_web_message(&raw_msg) {
            let replay = host_rc.try_borrow().ok().and_then(|st| {
                if st.closed || st.failed.is_some() {
                    return None;
                }
                let wv = st.webview.clone()?;
                let (raw, streaming) = st.last_resync_snapshot.as_ref()?;
                Some((
                    wv,
                    crate::core::preview_html::build_render_message_json(raw, *streaming),
                ))
            });
            if let Some((wv, full_json)) = replay {
                post_json_to_webview(&wv, &full_json);
            }
            return Ok(());
        }
        let Some(event) = parse_web_message(&raw_msg) else {
            return Ok(());
        };

        if let Some((katex_opt, math_count_opt)) = parse_web_message_diagnostics(&raw_msg) {
            if let Ok(mut st) = host_rc.try_borrow_mut() {
                if let Some(k) = katex_opt {
                    st.katex_loaded = k;
                }
                if let Some(c) = math_count_opt {
                    st.rendered_math_count = c;
                }
            }
        }

        if matches!(event, PreviewHostEvent::Ready) {
            let (wv_for_flush, queued, should_suspend, ctrl_for_hide) = {
                let Ok(mut st) = host_rc.try_borrow_mut() else {
                    return Ok(());
                };
                if st.closed {
                    return Ok(());
                }
                st.page_ready = true;
                let wv = st.webview.clone();
                let queued = if !st.suspended && !st.pending_suspend {
                    st.pending.take_ordered()
                } else {
                    Vec::new()
                };
                let should_suspend = st.pending_suspend;
                st.pending_suspend = false;
                if should_suspend {
                    st.suspending_in_flight = true;
                }
                let ctrl = if should_suspend {
                    st.controller.clone()
                } else {
                    None
                };
                (wv, queued, should_suspend, ctrl)
            };
            if let Some(wv) = wv_for_flush {
                for msg in queued {
                    post_json_to_webview(&wv, &msg);
                }
                if should_suspend {
                    if let Some(ctrl) = ctrl_for_hide {
                        unsafe {
                            let _ = ctrl.SetIsVisible(BOOL(0));
                        }
                    }
                    request_try_suspend(&host_rc, &wv);
                }
            }
        }

        emit_host_event(&host_rc, event);
        Ok(())
    }
}

#[implement(ICoreWebView2TrySuspendCompletedHandler)]
struct TrySuspendHandler {
    host: Weak<RefCell<HostInner>>,
}

impl ICoreWebView2TrySuspendCompletedHandler_Impl for TrySuspendHandler_Impl {
    fn Invoke(&self, errorcode: HRESULT, result: BOOL) -> windows::core::Result<()> {
        let Some(host_rc) = self.host.upgrade() else {
            return Ok(());
        };
        let succeeded = errorcode.is_ok() && result.as_bool();
        let action: Option<(ICoreWebView2, bool, Vec<String>)> =
            if let Ok(mut st) = host_rc.try_borrow_mut() {
                st.suspending_in_flight = false;
                if st.closed {
                    None
                } else if succeeded {
                    if st.desired_visible || st.resume_requested {
                        // Re-shown or resumed while TrySuspend was still in flight:
                        // immediately resume and flush queued messages so WebView2 never stalls.
                        st.suspended = false;
                        st.resume_requested = false;
                        let queued = if st.page_ready {
                            st.pending.take_ordered()
                        } else {
                            Vec::new()
                        };
                        st.webview.clone().map(|wv| (wv, true, queued))
                    } else {
                        st.suspended = true;
                        None
                    }
                } else {
                    st.suspended = false;
                    let queued = if st.page_ready && (st.desired_visible || st.resume_requested) {
                        st.resume_requested = false;
                        st.pending.take_ordered()
                    } else {
                        Vec::new()
                    };
                    if queued.is_empty() {
                        None
                    } else {
                        st.webview.clone().map(|wv| (wv, false, queued))
                    }
                }
            } else {
                None
            };

        if let Some((wv, call_resume, queued)) = action {
            if call_resume {
                unsafe {
                    if let Ok(wv3) = wv.cast::<ICoreWebView2_3>() {
                        let _ = wv3.Resume();
                    }
                }
            }
            for msg in queued {
                post_json_to_webview(&wv, &msg);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_response_headers_use_immutable_long_lived_cache_control() {
        let asset = ResolvedAsset {
            bytes: b"body{}",
            content_type: "text/css; charset=utf-8",
            content_encoding: None,
        };
        let headers = build_asset_response_headers(&asset);
        assert!(
            headers.contains("Cache-Control: public, max-age=31536000, immutable"),
            "expected immutable Cache-Control header, got: {headers}"
        );
        assert!(!headers.contains("no-store"));
        assert!(headers.contains("Content-Security-Policy:"));
    }

    #[test]
    fn resync_web_message_detection_handles_object_and_double_encoded_json() {
        assert!(is_resync_web_message(r#"{"type":"resync"}"#));
        assert!(is_resync_web_message(r#""{\"type\":\"resync\"}""#));
        assert!(!is_resync_web_message(r#"{"type":"ready"}"#));
        assert!(!is_resync_web_message("not-json"));
    }

    #[test]
    fn webview_env_hub_idle_auto_reclaim_closes_hidden_hosts_and_releases_environment() {
        let hub = WebViewEnvHub::new(std::env::temp_dir().join("bf-wv2-idle-reclaim-test"));
        assert_eq!(hub.idle_timeout(), Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS));
        hub.set_idle_timeout(Duration::from_secs(180));
        hub.set_mock_ready_for_test();
        assert!(hub.is_ready());

        // Two hosts: one visible, one hidden -> idle timer must NOT start while any host is visible.
        let mut h1 = hub.create_mock_host_for_test(true, true);
        let h2 = hub.create_mock_host_for_test(false, true);
        assert_eq!(hub.active_host_count(), 2);
        assert_eq!(hub.visible_host_count(), 1);
        assert!(hub.idle_since().is_none());
        assert_eq!(
            hub.reclaim_idle_if_expired(Instant::now() + Duration::from_secs(600)),
            0,
            "visible host must block idle reclamation"
        );
        assert!(hub.is_ready());

        // Hide the last visible host -> idle countdown starts.
        h1.set_visible(false);
        assert_eq!(hub.visible_host_count(), 0);
        let idle_start = hub.idle_since().expect("idle_since set once all hosts hidden");

        // Just before threshold (179s): hosts & environment stay warm.
        assert_eq!(
            hub.reclaim_idle_if_expired(idle_start + Duration::from_secs(179)),
            0
        );
        assert_eq!(hub.active_host_count(), 2);
        assert!(!h1.is_closed());
        assert!(!h2.is_closed());
        assert!(hub.is_ready());

        // Showing h1 again cancels idle countdown.
        h1.set_visible(true);
        assert!(hub.idle_since().is_none());
        assert_eq!(
            hub.reclaim_idle_if_expired(idle_start + Duration::from_secs(300)),
            0
        );

        // Hide again and let 180s elapse -> closes all idle hosts and releases environment.
        h1.suspend();
        assert!(h1.is_suspended());
        let idle_start_2 = hub.idle_since().expect("idle_since set after suspend");
        let closed = hub.reclaim_idle_if_expired(idle_start_2 + Duration::from_secs(180));
        assert_eq!(closed, 2, "both hidden hosts should be closed on idle expiry");
        assert!(h1.is_closed());
        assert!(h2.is_closed());
        assert_eq!(hub.active_host_count(), 0);
        assert!(!hub.is_ready(), "environment must drop back to Idle once active host count reaches 0");
        assert!(hub.idle_since().is_none());
    }
}
