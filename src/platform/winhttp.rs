//! Native Windows WinHTTP client with persistent session connection pooling,
//! system TLS certificate validation, zero bundled OpenSSL, and responsive cancellation.

use std::ffi::c_void;
use std::io::{self, BufRead, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Networking::WinHttp::{
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_NO_PROXY,
    WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_ADDREQ_FLAG_REPLACE, WINHTTP_DISABLE_REDIRECTS,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_OPEN_REQUEST_FLAGS,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_CONTENT_TYPE, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE,
};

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

/// Upper bound for JSON responses read by `HttpClient::get_json` (4 MiB).
const MAX_JSON_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Thread-safe native WinHTTP session wrapper.
///
/// An `HINTERNET` session handle returned by `WinHttpOpen` is thread-safe for
/// concurrent `WinHttpConnect` calls and maintains an internal HTTP/1.1 & HTTP/2
/// keep-alive connection pool. Sharing a single `Arc<HttpClient>` across requests
/// lets repeated calls reuse TCP connections and TLS sessions.
pub struct HttpClient {
    session: WinHttpHandle,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<HttpClient>();
};

impl HttpClient {
    pub fn new() -> Result<Self, String> {
        let handle = unsafe {
            WinHttpOpen(
                w!("BluefeatherTranslator/2.0"),
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        };
        if handle.is_null() {
            return Err("无法初始化 Windows WinHTTP 网络组件。".into());
        }
        Ok(Self {
            session: WinHttpHandle(handle),
        })
    }

    pub fn get_stream(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        timeout_ms: u32,
    ) -> Result<HttpResponseStream<'_>, HttpError> {
        self.send_request("GET", url, headers, None, timeout_ms, None, false)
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
        self.send_request("GET", url, headers, None, timeout_ms, cancel, true)
    }

    pub fn post_stream<'c>(
        &self,
        url: &ParsedUrl,
        headers: &[(&str, String)],
        body: &[u8],
        timeout_ms: u32,
        cancel: Option<&'c AtomicBool>,
    ) -> Result<HttpResponseStream<'c>, HttpError> {
        self.send_request("POST", url, headers, Some(body), timeout_ms, cancel, false)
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
        allow_redirects: bool,
    ) -> Result<HttpResponseStream<'c>, HttpError> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(HttpError::Cancelled);
        }
        let host_w = HSTRING::from(url.host.as_str());
        let conn = unsafe { WinHttpConnect(self.session.0, &host_w, url.port, 0) };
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
        let req = unsafe {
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
        if req.is_null() {
            return Err(classify_winhttp_error());
        }
        let req = WinHttpHandle(req);

        // Configure timeouts (connect capped at 10s, send/recv per caller)
        let connect_ms = timeout_ms.min(10_000) as i32;
        let rw_ms = timeout_ms as i32;
        unsafe {
            let _ = WinHttpSetTimeouts(req.0, connect_ms, connect_ms, rw_ms, rw_ms);
            if !allow_redirects {
                // Disable redirects to avoid leaking Bearer credentials across origins.
                let opt = WINHTTP_DISABLE_REDIRECTS;
                let _ = WinHttpSetOption(
                    Some(req.0),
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
        for (k, v) in headers {
            if k.contains(['\r', '\n', '\0']) || v.contains(['\r', '\n', '\0']) {
                return Err(HttpError::Network(87));
            }
            let line = format!("{k}: {v}\r\n");
            let hdr_w: Vec<u16> = line.encode_utf16().collect();
            unsafe {
                let _ = WinHttpAddRequestHeaders(
                    req.0,
                    &hdr_w,
                    WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
                );
            }
        }

        let (body_ptr, body_len) = match body {
            Some(b) if !b.is_empty() => (Some(b.as_ptr() as *const c_void), b.len() as u32),
            _ => (None, 0),
        };
        if unsafe { WinHttpSendRequest(req.0, None, body_ptr, body_len, body_len, 0) }.is_err() {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(HttpError::Cancelled);
            }
            return Err(classify_winhttp_error());
        }
        if unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err() {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(HttpError::Cancelled);
            }
            return Err(classify_winhttp_error());
        }

        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        unsafe {
            let _ = WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut c_void),
                &mut status_len,
                std::ptr::null_mut(),
            );
        }

        let mut ct_buf = [0u16; 256];
        let mut ct_bytes = (ct_buf.len() * 2) as u32;
        let content_type = if unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_CONTENT_TYPE,
                PCWSTR::null(),
                Some(ct_buf.as_mut_ptr() as *mut c_void),
                &mut ct_bytes,
                std::ptr::null_mut(),
            )
        }
        .is_ok()
        {
            String::from_utf16_lossy(&ct_buf[..(ct_bytes as usize / 2)])
        } else {
            String::new()
        };

        let mut cl_buf = [0u16; 64];
        let mut cl_bytes = (cl_buf.len() * 2) as u32;
        let content_length = if unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_CONTENT_LENGTH,
                PCWSTR::null(),
                Some(cl_buf.as_mut_ptr() as *mut c_void),
                &mut cl_bytes,
                std::ptr::null_mut(),
            )
        }
        .is_ok()
        {
            String::from_utf16_lossy(&cl_buf[..(cl_bytes as usize / 2)])
                .trim()
                .parse::<u64>()
                .ok()
        } else {
            None
        };

        Ok(HttpResponseStream {
            _conn: conn,
            req,
            status: status as u16,
            content_type,
            content_length,
            cancel,
            buf: [0u8; 4096],
            pos: 0,
            cap: 0,
        })
    }
}

pub struct HttpResponseStream<'c> {
    _conn: WinHttpHandle,
    req: WinHttpHandle,
    pub status: u16,
    pub content_type: String,
    pub content_length: Option<u64>,
    cancel: Option<&'c AtomicBool>,
    buf: [u8; 4096],
    pos: usize,
    cap: usize,
}

impl<'c> HttpResponseStream<'c> {
    /// Read immediately available bytes via `WinHttpQueryDataAvailable` + `WinHttpReadData`
    /// so SSE streaming tokens are delivered in real time without waiting to fill a 4KB buffer.
    fn read_chunk_unbuffered(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let mut avail: u32 = 0;
        let qok = unsafe { WinHttpQueryDataAvailable(self.req.0, &mut avail) };
        if qok.is_err() {
            if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let code = unsafe { GetLastError().0 };
            let kind = if code == 12002 {
                io::ErrorKind::TimedOut
            } else {
                io::ErrorKind::Other
            };
            return Err(io::Error::new(kind, format!("WinHTTP query error {code}")));
        }
        if avail == 0 {
            return Ok(0);
        }
        let to_read = (avail as usize).min(dst.len()) as u32;
        let mut bytes_read: u32 = 0;
        let ok = unsafe {
            WinHttpReadData(
                self.req.0,
                dst.as_mut_ptr() as *mut c_void,
                to_read,
                &mut bytes_read,
            )
        };
        if ok.is_err() {
            if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let code = unsafe { GetLastError().0 };
            let kind = if code == 12002 {
                io::ErrorKind::TimedOut
            } else {
                io::ErrorKind::Other
            };
            return Err(io::Error::new(kind, format!("WinHTTP read error {code}")));
        }
        Ok(bytes_read as usize)
    }

    pub fn read_bounded(
        &mut self,
        max_bytes: usize,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<u8>, HttpError> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                || self.cancel.is_some_and(|c| c.load(Ordering::Relaxed))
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
        self.read_chunk_unbuffered(dst)
    }
}

impl BufRead for HttpResponseStream<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos >= self.cap {
            let mut local = [0u8; 4096];
            let n = self.read_chunk_unbuffered(&mut local)?;
            self.buf[..n].copy_from_slice(&local[..n]);
            self.pos = 0;
            self.cap = n;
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
        12002 => HttpError::Timeout, // ERROR_WINHTTP_TIMEOUT
        12037 | 12038 | 12044 | 12045 | 12055 | 12057 | 12175 => HttpError::TlsCert,
        _ => HttpError::Network(code),
    }
}
