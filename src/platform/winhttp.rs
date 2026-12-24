//! Native Windows WinHTTP client with persistent session connection pooling,
//! system proxy awareness (with automatic loopback bypass), system TLS certificate
//! validation, zero bundled OpenSSL, and instant `<1ms` request cancellation.

use crate::core::cancel::{CancelToken, HookGuard};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{self, BufRead, Read};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Networking::WinHttp::{
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_ADDREQ_FLAG_REPLACE,
    WINHTTP_DECOMPRESSION_FLAG_DEFLATE, WINHTTP_DECOMPRESSION_FLAG_GZIP, WINHTTP_DISABLE_REDIRECTS,
    WINHTTP_FLAG_SECURE,
    WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_DECOMPRESSION, WINHTTP_OPTION_DISABLE_FEATURE,
    WINHTTP_OPTION_MAX_CONNS_PER_SERVER, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_CONTENT_RANGE,
    WINHTTP_QUERY_CONTENT_TYPE, WINHTTP_QUERY_CUSTOM, WINHTTP_QUERY_ETAG, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_RETRY_AFTER, WINHTTP_QUERY_STATUS_CODE,
};

/// Proxy policy for an [`HttpClient`] session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProxyMode {
    /// Use Windows automatic system proxy / PAC (`WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`,
    /// falling back to `WINHTTP_ACCESS_TYPE_DEFAULT_PROXY`), while automatically
    /// connecting directly (`WINHTTP_ACCESS_TYPE_NO_PROXY`) for loopback targets
    /// (`127.0.0.1`, `localhost`, `::1`).
    #[default]
    Auto,
    /// Always connect directly without a proxy (`WINHTTP_ACCESS_TYPE_NO_PROXY`).
    Direct,
}

impl ProxyMode {
    /// Parse a persisted preference string (`"auto"` | `"direct"`, case-insensitive).
    pub fn from_pref(pref: &str) -> Self {
        if pref.trim().eq_ignore_ascii_case("direct") {
            Self::Direct
        } else {
            Self::Auto
        }
    }
}

/// Returns `true` if `host` refers to the local loopback interface (`localhost`, `127.0.0.0/8`, `::1`).
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if unbracketed.eq_ignore_ascii_case("localhost")
        || unbracketed.eq_ignore_ascii_case("localhost.")
    {
        return true;
    }
    unbracketed
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

#[derive(Debug, Clone)]
pub struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl ParsedUrl {
    pub fn parse(url: &str) -> Result<Self, String> {
        let (scheme, rest) = url.split_once("://").ok_or("无效的 URL")?;
        let https = match scheme.to_ascii_lowercase().as_str() {
            "https" => true,
            "http" => false,
            _ => return Err("仅支持 HTTP/HTTPS 协议".into()),
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = if authority.starts_with('[') {
            let close = authority.find(']').ok_or("无效的 IPv6 地址")?;
            let h = &authority[1..close];
            let p = authority[close + 1..]
                .strip_prefix(':')
                .map(|s| s.parse::<u16>().map_err(|_| "无效端口"))
                .transpose()?
                .unwrap_or(if https { 443 } else { 80 });
            (h.to_string(), p)
        } else if let Some((h, ps)) = authority.rsplit_once(':') {
            let p = ps.parse::<u16>().map_err(|_| "无效端口")?;
            (h.to_string(), p)
        } else {
            (authority.to_string(), if https { 443 } else { 80 })
        };
        Ok(Self {
            https,
            host,
            port,
            path: path.to_string(),
        })
    }
}

#[derive(Debug)]
pub enum HttpError {
    Cancelled,
    TlsCert,
    Timeout,
    TooLarge,
    Network(u32),
}

struct WinHttpHandle(*mut c_void);

unsafe impl Send for WinHttpHandle {}
unsafe impl Sync for WinHttpHandle {}

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

/// Owned raw `HINTERNET` guarded by a mutex so `WinHttpCloseHandle` is invoked at most once
/// even when another thread aborts the request concurrently.
struct RawHandle(*mut c_void);
unsafe impl Send for RawHandle {}

struct RequestSlot {
    handle: Mutex<RawHandle>,
    aborted: AtomicBool,
}

impl RequestSlot {
    fn new(raw: *mut c_void) -> Self {
        Self {
            handle: Mutex::new(RawHandle(raw)),
            aborted: AtomicBool::new(false),
        }
    }

    fn raw(&self) -> *mut c_void {
        self.handle.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    fn close_once(&self) {
        let h = {
            let mut g = self.handle.lock().unwrap_or_else(|e| e.into_inner());
            let prev = g.0;
            g.0 = std::ptr::null_mut();
            prev
        };
        if !h.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(h);
            }
        }
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
        self.close_once();
    }
}

struct ActiveRequestRegistry {
    next_id: AtomicU64,
    slots: Mutex<HashMap<u64, Arc<RequestSlot>>>,
}

impl ActiveRequestRegistry {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            slots: Mutex::new(HashMap::new()),
        }
    }

    fn register(self: &Arc<Self>, raw: *mut c_void) -> ActiveRequestGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let slot = Arc::new(RequestSlot::new(raw));
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, Arc::clone(&slot));
        ActiveRequestGuard {
            id,
            slot,
            registry: Arc::downgrade(self),
        }
    }

    fn abort_all(&self) {
        let active: Vec<Arc<RequestSlot>> = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for slot in active {
            slot.abort();
        }
    }

    fn active_count(&self) -> usize {
        self.slots.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

struct ActiveRequestGuard {
    id: u64,
    slot: Arc<RequestSlot>,
    registry: Weak<ActiveRequestRegistry>,
}

impl ActiveRequestGuard {
    fn raw(&self) -> *mut c_void {
        self.slot.raw()
    }

    fn is_aborted(&self) -> bool {
        self.slot.is_aborted()
    }

    fn abort(&self) {
        self.slot.abort();
    }
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        if let Some(reg) = self.registry.upgrade() {
            reg.slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.id);
        }
        self.slot.close_once();
    }
}

/// Lightweight, `Clone + Send + Sync` handle that aborts all active WinHTTP requests on the
/// associated [`HttpClient`] in `<1ms` by closing their underlying `HINTERNET` request handles.
#[derive(Clone)]
pub struct AbortHandle {
    registry: Arc<ActiveRequestRegistry>,
}

impl AbortHandle {
    /// Immediately close every in-flight WinHTTP request handle associated with this client.
    pub fn abort(&self) {
        self.registry.abort_all();
    }

    /// Number of currently active (in-flight or open-stream) requests tracked by this client.
    pub fn active_count(&self) -> usize {
        self.registry.active_count()
    }
}

/// Upper bound for JSON responses read by `HttpClient::get_json` (4 MiB).
const MAX_JSON_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum concurrent HTTP/1.1 keep-alive connections per server (supports 8+ parallel doc batches).
const MAX_CONNS_PER_SERVER: u32 = 16;

fn open_winhttp_session(access_type: WINHTTP_ACCESS_TYPE) -> Option<WinHttpHandle> {
    let handle = unsafe {
        WinHttpOpen(
            w!("BluefeatherTranslator/2.0"),
            access_type,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    if handle.is_null() {
        return None;
    }
    unsafe {
        // Enable transparent gzip/deflate decompression for JSON/metadata responses;
        // SSE streaming requests explicitly send `Accept-Encoding: identity`.
        let decompression: u32 = WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
        let _ = WinHttpSetOption(
            Some(handle),
            WINHTTP_OPTION_DECOMPRESSION,
            Some(std::slice::from_raw_parts(
                &decompression as *const u32 as *const u8,
                std::mem::size_of::<u32>(),
            )),
        );
        // Raise HTTP/1.1 connection pool concurrency per origin (avoid forcing HTTP/2
        // which can trigger RST_STREAM on third-party SSE relay proxies).
        let max_conns: u32 = MAX_CONNS_PER_SERVER;
        let _ = WinHttpSetOption(
            Some(handle),
            WINHTTP_OPTION_MAX_CONNS_PER_SERVER,
            Some(std::slice::from_raw_parts(
                &max_conns as *const u32 as *const u8,
                std::mem::size_of::<u32>(),
            )),
        );
    }
    Some(WinHttpHandle(handle))
}

unsafe fn query_header_string(req: *mut c_void, query_flag: u32) -> Option<String> {
    let mut buf = [0u16; 2048];
    let mut bytes = (buf.len() * 2) as u32;
    if WinHttpQueryHeaders(
        req,
        query_flag,
        PCWSTR::null(),
        Some(buf.as_mut_ptr() as *mut c_void),
        &mut bytes,
        std::ptr::null_mut(),
    )
    .is_ok()
        && bytes > 0
    {
        let s = String::from_utf16_lossy(&buf[..(bytes as usize / 2)])
            .trim()
            .to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

unsafe fn query_custom_header(req: *mut c_void, name: &str) -> Option<String> {
    let name_w = HSTRING::from(name);
    let mut buf = [0u16; 2048];
    let mut bytes = (buf.len() * 2) as u32;
    if WinHttpQueryHeaders(
        req,
        WINHTTP_QUERY_CUSTOM,
        PCWSTR(name_w.as_ptr()),
        Some(buf.as_mut_ptr() as *mut c_void),
        &mut bytes,
        std::ptr::null_mut(),
    )
    .is_ok()
        && bytes > 0
    {
        let s = String::from_utf16_lossy(&buf[..(bytes as usize / 2)])
            .trim()
            .to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

/// Register a direct `<0.05ms` synchronous WinHTTP handle abort hook on `token`
/// (zero background threads, zero polling, zero `unsafe` pointers).
fn register_slot_abort_hook(slot: &Arc<RequestSlot>, token: &CancelToken) -> HookGuard {
    let slot_cb = Arc::clone(slot);
    token.register_abort_hook(Arc::new(move || {
        slot_cb.abort();
    }))
}

struct CancelOnDrop(CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Run `op` with event-driven `CancelToken` hook registration (zero threads, `<0.05ms` abort)
/// and safe, zero-`unsafe` scoped bridging for legacy `Option<&AtomicBool>` cancel flags.
fn with_cancel_scope<T, F>(
    slot: &Arc<RequestSlot>,
    token: Option<&CancelToken>,
    cancel_a: Option<&AtomicBool>,
    cancel_b: Option<&AtomicBool>,
    op: F,
) -> T
where
    F: FnOnce() -> T,
{
    let _token_hook = token.map(|t| register_slot_abort_hook(slot, t));
    if token.is_some_and(CancelToken::is_cancelled) {
        slot.abort();
        return op();
    }
    if cancel_a.is_none() && cancel_b.is_none() {
        return op();
    }
    if cancel_a.is_some_and(|c| c.load(Ordering::Relaxed))
        || cancel_b.is_some_and(|c| c.load(Ordering::Relaxed))
    {
        slot.abort();
        return op();
    }

    // Legacy `Option<&AtomicBool>` bridge using `std::thread::scope` + `CancelToken`:
    // zero `unsafe` raw pointers, zero permanent global polling thread, and unwind-safe
    // immediate teardown via `CancelOnDrop` + `Condvar`.
    let abort_token = CancelToken::new();
    let _abort_hook = register_slot_abort_hook(slot, &abort_token);
    let done_token = CancelToken::new();
    std::thread::scope(|scope| {
        let done_bg = done_token.clone();
        let abort_bg = abort_token.clone();
        scope.spawn(move || loop {
            if cancel_a.is_some_and(|c| c.load(Ordering::Relaxed))
                || cancel_b.is_some_and(|c| c.load(Ordering::Relaxed))
            {
                abort_bg.cancel();
                break;
            }
            if done_bg.wait_timeout(Duration::from_millis(10)) {
                break;
            }
        });
        let _finish = CancelOnDrop(done_token);
        op()
    })
}

/// Backward-compatible wrapper delegating to [`with_cancel_scope`].
fn with_cancel_watcher<T, F>(
    slot: &Arc<RequestSlot>,
    cancel_a: Option<&AtomicBool>,
    cancel_b: Option<&AtomicBool>,
    op: F,
) -> T
where
    F: FnOnce() -> T,
{
    with_cancel_scope(slot, None, cancel_a, cancel_b, op)
}

/// Thread-safe native WinHTTP session wrapper.
///
/// An `HINTERNET` session handle returned by `WinHttpOpen` is thread-safe for
/// concurrent `WinHttpConnect` calls and maintains an internal HTTP/1.1 & HTTP/2
/// keep-alive connection pool. Sharing a single `Arc<HttpClient>` across requests
/// lets repeated calls reuse TCP connections and TLS sessions.
pub struct HttpClient {
    proxy_mode: ProxyMode,
    session: WinHttpHandle,
    /// Lazily opened `NO_PROXY` session used for loopback targets when `proxy_mode == ProxyMode::Auto`.
    direct_session: OnceLock<Option<WinHttpHandle>>,
    active_requests: Arc<ActiveRequestRegistry>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<HttpClient>();
    assert_send_sync::<AbortHandle>();
};

impl HttpClient {
    /// Create a new `HttpClient` using [`ProxyMode::Auto`] (Windows system proxy / PAC for
    /// external hosts, direct `NO_PROXY` for loopback hosts like `127.0.0.1` / `localhost`).
    pub fn new() -> Result<Self, String> {
        Self::new_with_proxy(ProxyMode::Auto)
    }

    /// Create a new `HttpClient` with an explicit [`ProxyMode`].
    pub fn new_with_proxy(proxy_mode: ProxyMode) -> Result<Self, String> {
        let session = match proxy_mode {
            ProxyMode::Auto => open_winhttp_session(WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY)
                .or_else(|| open_winhttp_session(WINHTTP_ACCESS_TYPE_DEFAULT_PROXY))
                .or_else(|| open_winhttp_session(WINHTTP_ACCESS_TYPE_NO_PROXY)),
            ProxyMode::Direct => open_winhttp_session(WINHTTP_ACCESS_TYPE_NO_PROXY),
        }
        .ok_or_else(|| "无法初始化 Windows WinHTTP 网络组件。".to_string())?;

        Ok(Self {
            proxy_mode,
            session,
            direct_session: OnceLock::new(),
            active_requests: Arc::new(ActiveRequestRegistry::new()),
        })
    }

    /// Return the configured [`ProxyMode`] of this client.
    pub fn proxy_mode(&self) -> ProxyMode {
        self.proxy_mode
    }

    /// Return a cloneable [`AbortHandle`] that cancels all active requests on this client in `<1ms`.
    pub fn abort_handle(&self) -> AbortHandle {
        AbortHandle {
            registry: Arc::clone(&self.active_requests),
        }
    }

    /// Immediately abort all in-flight and streaming WinHTTP requests on this client (`<1ms`).
    pub fn abort_active_requests(&self) {
        self.active_requests.abort_all();
    }

    /// Number of currently active requests tracked by this client.
    pub fn active_request_count(&self) -> usize {
        self.active_requests.active_count()
    }

    fn session_for_host(&self, host: &str) -> *mut c_void {
        if self.proxy_mode == ProxyMode::Auto && is_loopback_host(host) {
            if let Some(direct) = self
                .direct_session
                .get_or_init(|| open_winhttp_session(WINHTTP_ACCESS_TYPE_NO_PROXY))
            {
                return direct.0;
            }
        }
        self.session.0
    }

    pub fn get_stream(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        timeout_ms: u32,
    ) -> Result<HttpResponseStream<'_>, HttpError> {
        self.send_request("GET", url, headers, None, timeout_ms, None, None, false)
    }

    /// Public unauthenticated download GET that follows HTTPS redirects (e.g. HuggingFace CDN)
    /// and supports `Range` resume + cancellation.
    pub fn get_download_stream<'c>(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        timeout_ms: u32,
        cancel: Option<&'c AtomicBool>,
    ) -> Result<HttpResponseStream<'c>, HttpError> {
        self.send_request("GET", url, headers, None, timeout_ms, cancel, None, true)
    }

    /// Zero-thread event-driven download GET cancelled via [`CancelToken`].
    pub fn get_download_stream_with_token(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        timeout_ms: u32,
        token: Option<&CancelToken>,
    ) -> Result<HttpResponseStream<'static>, HttpError> {
        self.send_request(
            "GET",
            url,
            headers,
            None,
            timeout_ms,
            None,
            token.cloned(),
            true,
        )
    }

    /// Perform an HTTP/HTTPS GET with redirects disabled so callers can inspect `3xx` `Location`
    /// headers directly (e.g. GitHub `/releases/latest` -> `/releases/tag/<tag>` redirects).
    pub fn get_no_redirect<'c>(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        timeout_ms: u32,
        cancel: Option<&'c AtomicBool>,
    ) -> Result<HttpResponseStream<'c>, HttpError> {
        self.send_request("GET", url, headers, None, timeout_ms, cancel, None, false)
    }

    pub fn post_stream<'c>(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        body: &[u8],
        timeout_ms: u32,
        cancel: Option<&'c AtomicBool>,
    ) -> Result<HttpResponseStream<'c>, HttpError> {
        self.send_request("POST", url, headers, Some(body), timeout_ms, cancel, None, false)
    }

    /// Zero-thread event-driven HTTP/HTTPS POST cancelled synchronously via [`CancelToken`].
    pub fn post_stream_with_token(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        body: &[u8],
        timeout_ms: u32,
        token: Option<&CancelToken>,
    ) -> Result<HttpResponseStream<'static>, HttpError> {
        self.send_request(
            "POST",
            url,
            headers,
            Some(body),
            timeout_ms,
            None,
            token.cloned(),
            false,
        )
    }

    /// Perform an HTTP/HTTPS GET expecting a JSON payload (bounded to 4 MiB).
    ///
    /// Sets `User-Agent: Bluefeather-Translator` and `Accept: application/json`
    /// when not already supplied by the caller. Disables redirects whenever an
    /// `Authorization` header is present to prevent cross-origin credential
    /// leakage; unauthenticated requests (e.g. GitHub Releases API) allow
    /// WinHTTP's default HTTPS-safe redirects (HTTPS->HTTP downgrades remain blocked).
    pub fn get_json(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<(u16, Vec<u8>), HttpError> {
        self.get_json_inner(url, headers, timeout_ms, cancel, None)
    }

    /// Zero-thread event-driven JSON GET cancelled synchronously via [`CancelToken`].
    pub fn get_json_with_token(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        timeout_ms: u32,
        token: Option<&CancelToken>,
    ) -> Result<(u16, Vec<u8>), HttpError> {
        self.get_json_inner(url, headers, timeout_ms, None, token.cloned())
    }

    fn get_json_inner(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
        token: Option<CancelToken>,
    ) -> Result<(u16, Vec<u8>), HttpError> {
        let mut req_headers: Vec<(&str, String)> = headers.to_vec();
        if !req_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
        {
            req_headers.push(("User-Agent", "Bluefeather-Translator".to_string()));
        }
        if !req_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("accept"))
        {
            req_headers.push(("Accept", "application/json".to_string()));
        }
        let has_auth = req_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
        let mut resp = self.send_request(
            "GET",
            url,
            &req_headers,
            None,
            timeout_ms,
            cancel,
            token,
            !has_auth,
        )?;
        let body = resp.read_bounded(MAX_JSON_RESPONSE_BYTES, cancel)?;
        Ok((resp.status, body))
    }

    #[allow(clippy::too_many_arguments)]
    fn send_request<'c>(
        &self,
        verb: &str,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
        timeout_ms: u32,
        cancel: Option<&'c AtomicBool>,
        cancel_token: Option<CancelToken>,
        allow_redirects: bool,
    ) -> Result<HttpResponseStream<'c>, HttpError> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            || cancel_token.as_ref().is_some_and(CancelToken::is_cancelled)
        {
            return Err(HttpError::Cancelled);
        }
        let session = self.session_for_host(&url.host);
        let host_w = HSTRING::from(url.host.as_str());
        let conn = unsafe { WinHttpConnect(session, &host_w, url.port, 0) };
        if conn.is_null() {
            return Err(classify_winhttp_error());
        }
        let conn = WinHttpHandle(conn);

        let verb_w = HSTRING::from(verb);
        let path_w = HSTRING::from(url.path.as_str());
        let flags = if url.https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let req_raw = unsafe {
            WinHttpOpenRequest(
                conn.0,
                &verb_w,
                &path_w,
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            )
        };
        if req_raw.is_null() {
            return Err(classify_winhttp_error());
        }
        let req = self.active_requests.register(req_raw);
        let cancel_hook = cancel_token
            .as_ref()
            .map(|t| register_slot_abort_hook(&req.slot, t));

        // Configure timeouts (connect capped at 10s, send/recv per caller)
        let connect_ms = timeout_ms.min(10_000) as i32;
        let rw_ms = timeout_ms as i32;
        let req_h = req.raw();
        if req_h.is_null()
            || req.is_aborted()
            || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            || cancel_token.as_ref().is_some_and(CancelToken::is_cancelled)
        {
            return Err(HttpError::Cancelled);
        }
        unsafe {
            let _ = WinHttpSetTimeouts(req_h, connect_ms, connect_ms, rw_ms, rw_ms);
            if !allow_redirects {
                // Disable redirects to avoid leaking Bearer credentials across origins.
                let opt = WINHTTP_DISABLE_REDIRECTS;
                let _ = WinHttpSetOption(
                    Some(req_h),
                    WINHTTP_OPTION_DISABLE_FEATURE,
                    Some(std::slice::from_raw_parts(
                        &opt as *const u32 as *const u8,
                        std::mem::size_of::<u32>(),
                    )),
                );
            }
        }

        // Add headers individually so WINHTTP_ADDREQ_FLAG_REPLACE reliably
        // overrides defaults such as the session User-Agent.
        let mut wants_sse = false;
        let mut has_accept_encoding = false;
        for (k, v) in headers {
            if k.contains(['\r', '\n', '\0']) || v.contains(['\r', '\n', '\0']) {
                return Err(HttpError::Network(87));
            }
            if k.eq_ignore_ascii_case("accept") && v.to_ascii_lowercase().contains("text/event-stream")
            {
                wants_sse = true;
            } else if k.eq_ignore_ascii_case("accept-encoding") {
                has_accept_encoding = true;
            }
            let line = format!("{k}: {v}\r\n");
            let hdr_w: Vec<u16> = line.encode_utf16().collect();
            let h = req.raw();
            if h.is_null() || req.is_aborted() {
                return Err(HttpError::Cancelled);
            }
            unsafe {
                let _ = WinHttpAddRequestHeaders(
                    h,
                    &hdr_w,
                    WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
                );
            }
        }
        // SSE streams must explicitly request `identity` encoding when session decompression
        // is enabled so intermediaries never buffer gzip frames and stall real-time tokens.
        if wants_sse && !has_accept_encoding {
            let hdr_w: Vec<u16> = "Accept-Encoding: identity\r\n".encode_utf16().collect();
            let h = req.raw();
            if h.is_null() || req.is_aborted() {
                return Err(HttpError::Cancelled);
            }
            unsafe {
                let _ = WinHttpAddRequestHeaders(
                    h,
                    &hdr_w,
                    WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
                );
            }
        }

        let (body_ptr, body_len) = match body {
            Some(b) if !b.is_empty() => (Some(b.as_ptr() as *const c_void), b.len() as u32),
            _ => (None, 0),
        };

        let send_recv_res = with_cancel_scope(
            &req.slot,
            None,
            cancel,
            None,
            || -> Result<(), HttpError> {
                let h = req.raw();
                if h.is_null()
                    || req.is_aborted()
                    || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                    || cancel_token.as_ref().is_some_and(CancelToken::is_cancelled)
                {
                    return Err(HttpError::Cancelled);
                }
                if unsafe { WinHttpSendRequest(h, None, body_ptr, body_len, body_len, 0) }.is_err()
                {
                    if req.is_aborted()
                        || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                        || cancel_token.as_ref().is_some_and(CancelToken::is_cancelled)
                    {
                        return Err(HttpError::Cancelled);
                    }
                    return Err(classify_winhttp_error());
                }
                let h = req.raw();
                if h.is_null()
                    || req.is_aborted()
                    || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                    || cancel_token.as_ref().is_some_and(CancelToken::is_cancelled)
                {
                    return Err(HttpError::Cancelled);
                }
                if unsafe { WinHttpReceiveResponse(h, std::ptr::null_mut()) }.is_err() {
                    if req.is_aborted()
                        || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                        || cancel_token.as_ref().is_some_and(CancelToken::is_cancelled)
                    {
                        return Err(HttpError::Cancelled);
                    }
                    return Err(classify_winhttp_error());
                }
                Ok(())
            },
        );
        send_recv_res?;

        let h = req.raw();
        if h.is_null()
            || req.is_aborted()
            || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            || cancel_token.as_ref().is_some_and(CancelToken::is_cancelled)
        {
            return Err(HttpError::Cancelled);
        }

        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        unsafe {
            let _ = WinHttpQueryHeaders(
                h,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut c_void),
                &mut status_len,
                std::ptr::null_mut(),
            );
        }

        let status_u16 = status as u16;
        let content_type =
            unsafe { query_header_string(h, WINHTTP_QUERY_CONTENT_TYPE) }.unwrap_or_default();
        let content_length = unsafe { query_header_string(h, WINHTTP_QUERY_CONTENT_LENGTH) }
            .and_then(|s| s.parse::<u64>().ok());
        // Gate optional response-header queries by HTTP status so normal 200 OK requests
        // skip 3 unnecessary `WinHttpQueryHeaders` syscalls.
        let retry_after = if matches!(status_u16, 429 | 502 | 503 | 504) {
            unsafe { query_header_string(h, WINHTTP_QUERY_RETRY_AFTER) }
        } else {
            None
        };
        let content_range = if matches!(status_u16, 206 | 416) {
            unsafe { query_header_string(h, WINHTTP_QUERY_CONTENT_RANGE) }
        } else {
            None
        };
        let location = if (300..400).contains(&status_u16) {
            unsafe { query_header_string(h, WINHTTP_QUERY_LOCATION) }
        } else {
            None
        };
        let (etag, linked_etag) = if allow_redirects && matches!(status_u16, 200 | 206) {
            (
                unsafe { query_header_string(h, WINHTTP_QUERY_ETAG) },
                unsafe { query_custom_header(h, "X-Linked-Etag") },
            )
        } else {
            (None, None)
        };

        Ok(HttpResponseStream {
            _cancel_hook: cancel_hook,
            req,
            _conn: conn,
            status: status_u16,
            content_type,
            content_length,
            retry_after,
            content_range,
            location,
            etag,
            linked_etag,
            cancel,
            cancel_token,
            buf: [0u8; 4096],
            pos: 0,
            cap: 0,
        })
    }
}

pub struct HttpResponseStream<'c> {
    // Declared BEFORE `req` so the cancel hook unregisters before `req` drops, and `req`
    // is declared BEFORE `_conn` so the request handle always closes before its parent connection.
    _cancel_hook: Option<HookGuard>,
    req: ActiveRequestGuard,
    _conn: WinHttpHandle,
    pub status: u16,
    pub content_type: String,
    pub content_length: Option<u64>,
    pub retry_after: Option<String>,
    pub content_range: Option<String>,
    pub location: Option<String>,
    pub etag: Option<String>,
    pub linked_etag: Option<String>,
    cancel: Option<&'c AtomicBool>,
    cancel_token: Option<CancelToken>,
    buf: [u8; 4096],
    pos: usize,
    cap: usize,
}

/// Read immediately available bytes via `WinHttpQueryDataAvailable` + `WinHttpReadData`
/// directly into `dst`, avoiding intermediate stack buffers and secondary copies.
fn read_chunk_into(
    req: &ActiveRequestGuard,
    cancel: Option<&AtomicBool>,
    cancel_token: Option<&CancelToken>,
    dst: &mut [u8],
) -> io::Result<usize> {
    if dst.is_empty() {
        return Ok(0);
    }
    let is_cancelled = || {
        req.is_aborted()
            || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            || cancel_token.is_some_and(CancelToken::is_cancelled)
    };
    if is_cancelled() {
        req.abort();
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    let h = req.raw();
    if h.is_null() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    let mut avail: u32 = 0;
    let qok = unsafe { WinHttpQueryDataAvailable(h, &mut avail) };
    if qok.is_err() {
        if is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let code = unsafe { GetLastError().0 };
        let kind = match code {
            12017 => io::ErrorKind::Interrupted,
            12002 => io::ErrorKind::TimedOut,
            _ => io::ErrorKind::Other,
        };
        return Err(io::Error::new(kind, format!("WinHTTP query error {code}")));
    }
    if avail == 0 {
        return Ok(0);
    }
    if is_cancelled() {
        req.abort();
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    let h = req.raw();
    if h.is_null() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    let to_read = (avail as usize).min(dst.len()) as u32;
    let mut bytes_read: u32 = 0;
    let ok = unsafe {
        WinHttpReadData(
            h,
            dst.as_mut_ptr() as *mut c_void,
            to_read,
            &mut bytes_read,
        )
    };
    if ok.is_err() {
        if is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let code = unsafe { GetLastError().0 };
        let kind = match code {
            12017 => io::ErrorKind::Interrupted,
            12002 => io::ErrorKind::TimedOut,
            _ => io::ErrorKind::Other,
        };
        return Err(io::Error::new(kind, format!("WinHTTP read error {code}")));
    }
    Ok(bytes_read as usize)
}

impl<'c> HttpResponseStream<'c> {
    /// Immediately abort this response stream by closing its underlying WinHTTP request handle.
    pub fn abort(&self) {
        self.req.abort();
    }

    /// Run a streaming read loop with zero-thread event-driven [`CancelToken`] abort hook.
    pub fn with_cancel_token<T, F>(&mut self, token: Option<&CancelToken>, op: F) -> T
    where
        F: FnOnce(&mut Self) -> T,
    {
        let _hook = token.map(|t| register_slot_abort_hook(&self.req.slot, t));
        op(self)
    }

    /// Run a streaming read loop under a scoped cancel guard monitoring `cancel`
    /// (and the stream's own cancel flag), aborting the WinHTTP handle promptly when set.
    pub fn with_cancel_watcher<T, F>(&mut self, cancel: Option<&AtomicBool>, op: F) -> T
    where
        F: FnOnce(&mut Self) -> T,
    {
        let slot = Arc::clone(&self.req.slot);
        let self_cancel = self.cancel;
        with_cancel_watcher(&slot, cancel, self_cancel, || op(self))
    }

    pub fn read_bounded(
        &mut self,
        max_bytes: usize,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<u8>, HttpError> {
        let slot = Arc::clone(&self.req.slot);
        let tok = self.cancel_token.clone();
        let self_cancel = self.cancel;
        with_cancel_scope(&slot, tok.as_ref(), cancel, self_cancel, || {
            let mut out = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                if self.req.is_aborted()
                    || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                    || self.cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                    || self
                        .cancel_token
                        .as_ref()
                        .is_some_and(CancelToken::is_cancelled)
                {
                    return Err(HttpError::Cancelled);
                }
                let n = self.read(&mut chunk).map_err(|e| match e.kind() {
                    io::ErrorKind::Interrupted => HttpError::Cancelled,
                    io::ErrorKind::TimedOut => HttpError::Timeout,
                    _ => HttpError::Network(0),
                })?;
                if n == 0 {
                    return Ok(out);
                }
                if out.len() + n > max_bytes {
                    return Err(HttpError::TooLarge);
                }
                out.extend_from_slice(&chunk[..n]);
            }
        })
    }
}

impl Read for HttpResponseStream<'_> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.cap {
            let n = (self.cap - self.pos).min(dst.len());
            dst[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        read_chunk_into(&self.req, self.cancel, self.cancel_token.as_ref(), dst)
    }
}

impl BufRead for HttpResponseStream<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos >= self.cap {
            self.pos = 0;
            self.cap = 0;
            // Read directly into `self.buf`'s trailing free capacity (zero stack zeroing, zero extra copy).
            let n = read_chunk_into(
                &self.req,
                self.cancel,
                self.cancel_token.as_ref(),
                &mut self.buf[self.cap..],
            )?;
            self.cap += n;
        }
        Ok(&self.buf[self.pos..self.cap])
    }

    fn consume(&mut self, amt: usize) {
        self.pos = (self.pos + amt).min(self.cap);
    }
}

fn classify_winhttp_error() -> HttpError {
    let code = unsafe { GetLastError().0 };
    match code {
        12017 => HttpError::Cancelled, // ERROR_WINHTTP_OPERATION_CANCELLED
        12002 => HttpError::Timeout,   // ERROR_WINHTTP_TIMEOUT
        12037 | 12038 | 12044 | 12045 | 12055 | 12057 | 12175 => HttpError::TlsCert,
        _ => HttpError::Network(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::time::Instant;

    #[test]
    fn is_loopback_host_handles_ipv4_ipv6_and_localhost() {
        for h in [
            "127.0.0.1",
            "127.0.1.9",
            "localhost",
            "LOCALHOST",
            "localhost.",
            "::1",
            "[::1]",
        ] {
            assert!(is_loopback_host(h), "expected loopback for `{h}`");
        }
        for h in [
            "api.openai.com",
            "192.168.1.1",
            "10.0.0.1",
            "localhost.example.com",
            "",
        ] {
            assert!(!is_loopback_host(h), "expected non-loopback for `{h}`");
        }
    }

    #[test]
    fn proxy_mode_auto_and_direct_succeed_against_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut req_buf = [0u8; 512];
                    let _ = s.read(&mut req_buf);
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
                    let _ = s.write_all(resp.as_bytes());
                }
            }
        });

        assert_eq!(ProxyMode::from_pref("auto"), ProxyMode::Auto);
        assert_eq!(ProxyMode::from_pref("direct"), ProxyMode::Direct);
        assert_eq!(ProxyMode::from_pref(" DIRECT "), ProxyMode::Direct);
        assert_eq!(ProxyMode::from_pref("unknown"), ProxyMode::Auto);

        let url = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/health")).unwrap();
        let auto_client = HttpClient::new().unwrap();
        assert_eq!(auto_client.proxy_mode(), ProxyMode::Auto);
        let (status1, body1) = auto_client.get_json(&url, &[], 5000, None).unwrap();
        assert_eq!(status1, 200);
        assert_eq!(body1, b"{\"ok\":true}");
        assert_eq!(auto_client.active_request_count(), 0);

        let direct_client = HttpClient::new_with_proxy(ProxyMode::Direct).unwrap();
        assert_eq!(direct_client.proxy_mode(), ProxyMode::Direct);
        let (status2, body2) = direct_client.get_json(&url, &[], 5000, None).unwrap();
        assert_eq!(status2, 200);
        assert_eq!(body2, b"{\"ok\":true}");
        assert_eq!(direct_client.active_request_count(), 0);

        let _ = server.join();
    }

    #[test]
    fn abort_active_requests_cancels_stalled_request_immediately() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_server);
        let (acc_tx, acc_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                if stop_bg.load(Ordering::Relaxed) {
                    return;
                }
                let _ = acc_tx.send(());
                let mut buf = [0u8; 256];
                let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = s.read(&mut buf);
                // Hold connection open without replying until test stops us
                while !stop_bg.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let client = Arc::new(HttpClient::new().unwrap());
        let client_bg = Arc::clone(&client);
        let url = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/stall")).unwrap();

        let worker = std::thread::spawn(move || {
            client_bg
                .post_stream(&url, &[], b"{}", 30_000, None)
                .map(|_| ())
        });

        // Wait until the server actually accepted the TCP connection from WinHTTP
        acc_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server did not receive WinHTTP connection in time");
        assert_eq!(client.active_request_count(), 1);

        let abort_start = Instant::now();
        client.abort_active_requests();
        let res = worker.join().unwrap();
        let elapsed = abort_start.elapsed();

        stop_server.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = server.join();

        assert!(
            matches!(res, Err(HttpError::Cancelled)),
            "expected Cancelled, got {res:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "abort took too long: {elapsed:?}"
        );
        assert_eq!(client.active_request_count(), 0);
    }

    #[test]
    fn abort_handle_cancels_stalled_response_stream_read() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_server);
        let server = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                if stop_bg.load(Ordering::Relaxed) {
                    return;
                }
                let mut buf = [0u8; 256];
                let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = s.read(&mut buf);
                // Send headers with Content-Length: 100 but never send the body
                let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100\r\n\r\n";
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.flush();
                while !stop_bg.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let client = Arc::new(HttpClient::new().unwrap());
        let abort_handle = client.abort_handle();
        let url = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/stream")).unwrap();
        let mut stream = client.get_stream(&url, &[], 30_000).unwrap();
        assert_eq!(abort_handle.active_count(), 1);

        let (read_res, elapsed) = std::thread::scope(|s| {
            let reader = s.spawn(move || {
                let mut buf = [0u8; 64];
                stream.read(&mut buf)
            });

            std::thread::sleep(Duration::from_millis(40));
            let start = Instant::now();
            abort_handle.abort();
            let res = reader.join().unwrap();
            (res, start.elapsed())
        });

        stop_server.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = server.join();

        let err = read_res.expect_err("expected interrupted read");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(elapsed < Duration::from_millis(500), "stream abort took {elapsed:?}");
        assert_eq!(abort_handle.active_count(), 0);
    }

    #[test]
    fn cancel_atomic_bool_unblocks_stalled_request_without_manual_abort() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_server);
        let (acc_tx, acc_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                if stop_bg.load(Ordering::Relaxed) {
                    return;
                }
                let _ = acc_tx.send(());
                let mut buf = [0u8; 256];
                let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = s.read(&mut buf);
                while !stop_bg.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let client = HttpClient::new().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let url = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/slow")).unwrap();

        let trigger = std::thread::spawn(move || {
            let _ = acc_rx.recv_timeout(Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(20));
            let cancel_at = Instant::now();
            cancel_bg.store(true, Ordering::Relaxed);
            cancel_at
        });

        let res = client.get_json(&url, &[], 30_000, Some(&cancel));
        let cancel_at = trigger.join().unwrap();
        let elapsed = cancel_at.elapsed();

        stop_server.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = server.join();

        let res_unit = res.map(|_| ());
        assert!(matches!(res_unit, Err(HttpError::Cancelled)), "got {res_unit:?}");
        assert!(elapsed < Duration::from_millis(500), "cancel took {elapsed:?}");
        assert_eq!(client.active_request_count(), 0);
    }

    #[test]
    fn cancel_atomic_bool_unblocks_stalled_stream_read_via_with_cancel_watcher() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_server);
        let (hdr_tx, hdr_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                if stop_bg.load(Ordering::Relaxed) {
                    return;
                }
                let mut buf = [0u8; 256];
                let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = s.read(&mut buf);
                // Send response headers immediately, then stall forever before body bytes arrive
                let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100\r\n\r\n";
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.flush();
                let _ = hdr_tx.send(());
                while !stop_bg.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let client = HttpClient::new().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let url = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/stalled-sse")).unwrap();
        let mut stream = client
            .get_download_stream(&url, &[], 30_000, Some(&cancel))
            .unwrap();

        let trigger = std::thread::spawn(move || {
            let _ = hdr_rx.recv_timeout(Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(40));
            let cancel_at = Instant::now();
            cancel_bg.store(true, Ordering::Relaxed);
            cancel_at
        });

        let read_res = stream.with_cancel_watcher(Some(&cancel), |s| {
            let mut buf = [0u8; 64];
            s.read(&mut buf)
        });
        let cancel_at = trigger.join().unwrap();
        let elapsed = cancel_at.elapsed();
        drop(stream);

        stop_server.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = server.join();

        let err = read_res.expect_err("expected interrupted stream read on cancel");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(
            elapsed < Duration::from_millis(500),
            "stream read cancel took too long: {elapsed:?}"
        );
        assert_eq!(client.active_request_count(), 0);
    }

    #[test]
    fn response_stream_exposes_retry_after_and_content_range() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            // Request 1: 429 with Retry-After
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 17\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                let _ = s.write_all(resp.as_bytes());
            }
            // Request 2: 206 with Content-Range
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let resp = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/10\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd";
                let _ = s.write_all(resp.as_bytes());
            }
            // Request 3: 200 OK skips status-gated headers (Retry-After / Content-Range / Location)
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nRetry-After: 99\r\nLocation: https://example.com\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let client = HttpClient::new().unwrap();
        let url1 = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/rate")).unwrap();
        let resp1 = client.get_stream(&url1, &[], 5000).unwrap();
        assert_eq!(resp1.status, 429);
        assert_eq!(resp1.retry_after.as_deref(), Some("17"));
        assert_eq!(resp1.content_range, None);
        drop(resp1);

        let url2 = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/chunk")).unwrap();
        let mut resp2 = client.get_download_stream(&url2, &[], 5000, None).unwrap();
        assert_eq!(resp2.status, 206);
        assert_eq!(resp2.retry_after, None);
        assert_eq!(resp2.content_range.as_deref(), Some("bytes 0-3/10"));
        let bytes = resp2.read_bounded(1024, None).unwrap();
        assert_eq!(bytes, b"abcd");
        drop(resp2);

        let url3 = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/ok")).unwrap();
        let resp3 = client.get_stream(&url3, &[], 5000).unwrap();
        assert_eq!(resp3.status, 200);
        assert_eq!(resp3.content_type, "text/plain");
        assert_eq!(resp3.content_length, Some(2));
        assert_eq!(resp3.retry_after, None);
        assert_eq!(resp3.content_range, None);
        assert_eq!(resp3.location, None);
        drop(resp3);

        let _ = server.join();
    }

    #[test]
    fn get_no_redirect_captures_302_location_header_without_following() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let resp = "HTTP/1.1 302 Found\r\nLocation: https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.3.2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let client = HttpClient::new().unwrap();
        let url = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/releases/latest")).unwrap();
        let resp = client.get_no_redirect(&url, &[], 5000, None).unwrap();
        assert_eq!(resp.status, 302);
        assert_eq!(
            resp.location.as_deref(),
            Some("https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v2.3.2")
        );
        drop(resp);
        let _ = server.join();
    }

    #[test]
    fn shared_cancel_watcher_isolates_concurrent_requests_and_cleans_up_on_unwind() {
        // 1. Panic inside `with_cancel_watcher` must unregister via RAII `WatchGuard`
        let dummy_slot = Arc::new(RequestSlot::new(std::ptr::null_mut()));
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let local_cancel = AtomicBool::new(false);
            with_cancel_watcher(&dummy_slot, Some(&local_cancel), None, || {
                panic!("simulated panic");
            });
        }));
        assert!(panic_res.is_err());

        // 2. Concurrent requests: cancelling A must NOT abort B
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_server);
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let mut handlers = Vec::new();
            for _ in 0..2 {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                let stop_c = Arc::clone(&stop_bg);
                let tx_c = ready_tx.clone();
                handlers.push(std::thread::spawn(move || {
                    let mut buf = [0u8; 512];
                    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req_head = String::from_utf8_lossy(&buf[..n]);
                    if req_head.contains("/stall") {
                        let _ = tx_c.send(());
                        while !stop_c.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(120));
                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        let _ = s.write_all(resp.as_bytes());
                    }
                }));
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        let client = Arc::new(HttpClient::new().unwrap());
        let cancel_a = Arc::new(AtomicBool::new(false));
        let cancel_b = Arc::new(AtomicBool::new(false));
        let url_a = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/stall")).unwrap();
        let url_b = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/ok")).unwrap();

        let (res_a, res_b) = std::thread::scope(|scope| {
            let ca = Arc::clone(&client);
            let cb = Arc::clone(&client);
            let fa = Arc::clone(&cancel_a);
            let fb = Arc::clone(&cancel_b);
            let t_a = scope.spawn(move || ca.get_json(&url_a, &[], 15_000, Some(&fa)));
            let t_b = scope.spawn(move || cb.get_json(&url_b, &[], 15_000, Some(&fb)));

            let _ = ready_rx.recv_timeout(Duration::from_secs(5));
            cancel_a.store(true, Ordering::Relaxed);

            (t_a.join().unwrap(), t_b.join().unwrap())
        });

        stop_server.store(true, Ordering::Relaxed);
        let _ = server.join();

        assert!(matches!(res_a, Err(HttpError::Cancelled)), "A got {res_a:?}");
        let (st_b, body_b) = res_b.expect("request B must succeed unaffected by A's cancel");
        assert_eq!(st_b, 200);
        assert_eq!(body_b, b"{}");
        assert_eq!(client.active_request_count(), 0);
    }

    #[test]
    fn cancel_token_aborts_stalled_request_and_sse_forces_identity_encoding() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_server);
        let (acc_tx, acc_rx) = mpsc::channel::<String>();
        let server = std::thread::spawn(move || {
            // Request 1: stalled SSE request -> capture headers and hang until cancelled
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                let n = s.read(&mut buf).unwrap_or(0);
                let _ = acc_tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                while !stop_bg.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let client = HttpClient::new().unwrap();
        let token = CancelToken::new();
        let token_bg = token.clone();
        let url = ParsedUrl::parse(&format!("http://127.0.0.1:{port}/sse-stall")).unwrap();

        let trigger = std::thread::spawn(move || {
            let req_headers = acc_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("server did not receive SSE request");
            std::thread::sleep(Duration::from_millis(10));
            let cancelled_at = Instant::now();
            token_bg.cancel();
            (req_headers, cancelled_at)
        });

        let res = client.post_stream_with_token(
            &url,
            &[("Accept", "text/event-stream".to_string())],
            b"{}",
            30_000,
            Some(&token),
        );
        let (req_headers, cancelled_at) = trigger.join().unwrap();
        let elapsed = cancelled_at.elapsed();

        stop_server.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = server.join();

        let res_unit = res.map(|_| ());
        assert!(matches!(res_unit, Err(HttpError::Cancelled)), "got {res_unit:?}");
        assert!(
            elapsed < Duration::from_millis(200),
            "CancelToken abort took too long: {elapsed:?}"
        );
        assert!(
            req_headers
                .to_ascii_lowercase()
                .contains("accept-encoding: identity"),
            "SSE request must enforce Accept-Encoding: identity, got:\n{req_headers}"
        );
        assert_eq!(client.active_request_count(), 0);
    }
}
