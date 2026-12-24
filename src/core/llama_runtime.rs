//! Shared managed `runtime\llama-server.exe` process runtime for local GGUF inference
//! (`LocalEngine` translation & `LocalOcrEngine` PaddleOCR-VL-1.8):
//! - Shared runtime & `ggml-vulkan.dll` discovery + env-scrubbed `Command` builder
//! - Process-wide cached Vulkan device probing (`--list-devices` with timeout + Job Object)
//! - Win32 `KillOnCloseJob` RAII guard preventing orphaned child processes
//! - Ephemeral loopback port allocation, Vulkan offload log confirmation, readiness polling,
//!   GPU -> CPU automatic fallback, and clean process teardown.

use crate::core::cloud::CloudClientPool;
use crate::core::crypto::sha256_hex;
use crate::platform::winhttp::{HttpClient, ParsedUrl};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const VULKAN_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROBE_STDOUT_BYTES: usize = 256 * 1024;

static API_KEY_SEQ: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Win32 Job Object RAII guard (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
// Ensures spawned llama-server.exe never leaks as an orphan on crash/abort/kill.
// ---------------------------------------------------------------------------

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(lp_job_attributes: *const c_void, lp_name: *const u16) -> *mut c_void;
    fn SetInformationJobObject(
        h_job: *mut c_void,
        job_object_information_class: u32,
        lp_job_object_information: *const c_void,
        cb_job_object_information_length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
}

pub(crate) struct KillOnCloseJob(*mut c_void);

unsafe impl Send for KillOnCloseJob {}
unsafe impl Sync for KillOnCloseJob {}

impl KillOnCloseJob {
    pub(crate) fn assign(process: &Child) -> Option<Self> {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let guard = Self(job);
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                guard.0,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &info as *const JobObjectExtendedLimitInformation as *const c_void,
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                return None;
            }
            let proc_handle = process.as_raw_handle();
            if AssignProcessToJobObject(guard.0, proc_handle) == 0 {
                return None;
            }
            Some(guard)
        }
    }
}

impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

// ---------------------------------------------------------------------------
// Shared Loopback HttpClient (reuses HttpClient's built-in loopback NO_PROXY routing)
// ---------------------------------------------------------------------------

/// Acquire the process-wide shared `HttpClient`, which automatically routes loopback
/// hosts (`127.0.0.1`, `localhost`, `::1`) via its direct `WINHTTP_ACCESS_TYPE_NO_PROXY`
/// session without needing a separate pool wrapper.
pub(crate) fn shared_local_http_client() -> Result<Arc<HttpClient>, String> {
    CloudClientPool::shared().client()
}

/// Zero-sized compatibility shim preserved for callers outside this stage (e.g. `local_ocr_engine.rs`)
/// that still reference `DirectHttpPool`; delegates directly to [`shared_local_http_client`].
#[derive(Default, Clone, Copy)]
pub(crate) struct DirectHttpPool;

impl DirectHttpPool {
    pub(crate) const fn new() -> Self {
        Self
    }

    pub(crate) fn get(&self) -> Result<Arc<HttpClient>, String> {
        shared_local_http_client()
    }
}

/// Exponential backoff schedule for local `llama-server` `/health` readiness polling:
/// `10ms -> 20ms -> 40ms -> 100ms` (capped at 100ms).
#[inline]
pub(crate) fn next_health_backoff_ms(current_ms: u64) -> u64 {
    match current_ms {
        0..=10 => 20,
        11..=20 => 40,
        _ => 100,
    }
}

/// Lightweight `/health` readiness probe (~15 B response) avoiding repeated 2 MiB `/props`
/// fetches while `llama-server` is still loading GGUF weights.
pub(crate) fn probe_health(client: &HttpClient, port: u16, api_key: &str) -> bool {
    let url = ParsedUrl {
        https: false,
        host: "127.0.0.1".into(),
        port,
        path: "/health".into(),
    };
    let headers = vec![("Authorization", format!("Bearer {api_key}"))];
    let Ok(mut resp) = client.get_stream(&url, &headers, 400) else {
        return false;
    };
    if resp.status != 200 {
        return false;
    }
    let Ok(body) = resp.read_bounded(8192, None) else {
        return false;
    };
    body.is_empty() || {
        let text = String::from_utf8_lossy(&body);
        text.contains("\"ok\"") || text.contains("\"status\":\"ok\"")
    }
}

// ---------------------------------------------------------------------------
// Runtime Paths, Env-Scrubbed Command & Shared Vulkan Probe Cache
// ---------------------------------------------------------------------------

pub(crate) fn runtime_exe(app_dir: &Path) -> PathBuf {
    app_dir.join("runtime").join("llama-server.exe")
}

/// Locate `ggml-vulkan.dll` in either `runtime-vulkan\` (shared deduplicated layout)
/// or `runtime\` (flat merged layout).
pub(crate) fn vulkan_backend_dll(app_dir: &Path) -> Option<PathBuf> {
    let dedicated = app_dir.join("runtime-vulkan").join("ggml-vulkan.dll");
    if dedicated.is_file() {
        return Some(dedicated);
    }
    let inline = app_dir.join("runtime").join("ggml-vulkan.dll");
    if inline.is_file() {
        return Some(inline);
    }
    None
}

pub(crate) fn build_command(
    app_dir: &Path,
    use_vulkan: bool,
    api_key: Option<&str>,
    missing_runtime_err: &str,
) -> Result<Command, String> {
    let exe = runtime_exe(app_dir);
    if !exe.is_file() {
        return Err(missing_runtime_err.to_string());
    }
    let mut cmd = Command::new(&exe);
    cmd.current_dir(exe.parent().unwrap());
    cmd.creation_flags(CREATE_NO_WINDOW);
    // Strip inherited LLAMA_* and GGML_BACKEND_PATH env vars for deterministic loading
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
        if let Some(vk_dll) = vulkan_backend_dll(app_dir) {
            cmd.env("GGML_BACKEND_PATH", vk_dll);
        }
    }
    Ok(cmd)
}

fn shared_vulkan_cache() -> &'static Mutex<HashMap<PathBuf, Result<String, String>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Result<String, String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Probe `llama-server.exe --list-devices` for a Vulkan GPU, sharing the cached result
/// across both `LocalEngine` and `LocalOcrEngine` for the same `app_dir`.
pub(crate) fn probe_vulkan(
    app_dir: &Path,
    closed: &AtomicBool,
    missing_runtime_err: &str,
) -> Result<String, String> {
    if let Some(cached) = shared_vulkan_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(app_dir)
        .cloned()
    {
        return cached;
    }

    let result = (|| -> Result<String, String> {
        if vulkan_backend_dll(app_dir).is_none() {
            return Err("缺少 Vulkan 推理组件。".into());
        }
        let mut cmd = build_command(app_dir, true, None, missing_runtime_err)?;
        cmd.arg("--list-devices");
        let (status, stdout_bytes) =
            run_command_with_timeout(&mut cmd, VULKAN_PROBE_TIMEOUT, Some(closed))?;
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

    if !closed.load(Ordering::SeqCst) {
        shared_vulkan_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(app_dir.to_path_buf(), result.clone());
    }
    result
}

pub(crate) fn generate_api_key(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let seq = API_KEY_SEQ.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{prefix}-{nanos}-{pid}-{seq}-{:p}", &nanos);
    sha256_hex(seed.as_bytes())[..32].to_string()
}

pub(crate) fn bind_ephemeral_port(err_msg: &str) -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|_| err_msg.to_string())?;
    let port = listener
        .local_addr()
        .map_err(|_| err_msg.to_string())?
        .port();
    drop(listener);
    Ok(port)
}

pub(crate) fn recommended_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(1, 8))
        .unwrap_or(4)
}

// ---------------------------------------------------------------------------
// Managed llama-server Process Spawn, Readiness Loop & GPU -> CPU Fallback
// ---------------------------------------------------------------------------

pub(crate) struct ManagedLlamaProcess {
    pub(crate) process: Child,
    pub(crate) _job: Option<KillOnCloseJob>,
    pub(crate) port: u16,
    pub(crate) api_key: String,
    pub(crate) backend: String,
    pub(crate) fallback_reason: Option<String>,
}

impl ManagedLlamaProcess {
    pub(crate) fn is_alive(&mut self) -> bool {
        matches!(self.process.try_wait(), Ok(None))
    }

    pub(crate) fn terminate(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Drop for ManagedLlamaProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

pub(crate) struct LlamaLaunchSpec<'a> {
    pub(crate) app_dir: &'a Path,
    pub(crate) model_path: &'a Path,
    pub(crate) extra_common_args: &'a [&'a str],
    pub(crate) extra_gpu_args: &'a [&'a str],
    pub(crate) extra_cpu_args: &'a [&'a str],
    pub(crate) key_prefix: &'a str,
    pub(crate) gpu_backend_label: &'a str,
    pub(crate) gpu_timeout: Duration,
    pub(crate) cpu_timeout: Duration,
    pub(crate) offload_grace: Duration,
    pub(crate) missing_runtime_err: &'a str,
    pub(crate) port_err: &'a str,
    pub(crate) spawn_err_prefix: &'a str,
    pub(crate) exit_err_prefix: &'a str,
    pub(crate) offload_err: &'a str,
    pub(crate) timeout_err: &'a str,
    pub(crate) cancel_err: &'a str,
}

enum LaunchMode<'a> {
    Gpu { device: &'a str },
    Cpu { fallback_reason: Option<String> },
}

fn spawn_single_server<F>(
    spec: &LlamaLaunchSpec<'_>,
    probe_client: &HttpClient,
    mode: LaunchMode<'_>,
    closed: &AtomicBool,
    cancel: Option<&AtomicBool>,
    is_ready: &F,
) -> Result<ManagedLlamaProcess, String>
where
    F: Fn(&HttpClient, u16, &str) -> bool,
{
    let (backend_label, device, fallback_reason) = match mode {
        LaunchMode::Gpu { device } => (spec.gpu_backend_label, Some(device), None),
        LaunchMode::Cpu { fallback_reason } => ("cpu", None, fallback_reason),
    };
    let port = bind_ephemeral_port(spec.port_err)?;
    let api_key = generate_api_key(spec.key_prefix);
    let threads = recommended_threads();
    let use_vulkan = device.is_some();

    let mut cmd = build_command(spec.app_dir, use_vulkan, Some(&api_key), spec.missing_runtime_err)?;
    cmd.args([
        "--model",
        &spec.model_path.to_string_lossy(),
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
        "--no-webui",
        "--offline",
    ]);
    cmd.args(spec.extra_common_args);
    if let Some(dev) = device {
        cmd.args(["--device", dev, "--gpu-layers", "all", "--log-verbosity", "4"]);
        cmd.args(spec.extra_gpu_args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        cmd.args(["--gpu-layers", "0", "--log-disable"]);
        cmd.args(spec.extra_cpu_args);
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    cmd.stdin(Stdio::null());

    let mut process = cmd
        .spawn()
        .map_err(|e| format!("{}{e}", spec.spawn_err_prefix))?;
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

    let timeout = if use_vulkan {
        spec.gpu_timeout
    } else {
        spec.cpu_timeout
    };
    let deadline = Instant::now() + timeout;
    let mut offload_deadline: Option<Instant> = None;
    let mut health_ok = false;
    let mut ready_verified = false;
    let mut poll_delay_ms = 10u64;

    while !closed.load(Ordering::SeqCst) && Instant::now() < deadline {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = process.kill();
            let _ = process.wait();
            return Err(spec.cancel_err.to_string());
        }
        if let Ok(Some(status)) = process.try_wait() {
            return Err(format!("{}退出码 {:?}）。", spec.exit_err_prefix, status.code()));
        }
        if !health_ok && probe_health(probe_client, port, &api_key) {
            health_ok = true;
        }
        if health_ok && !ready_verified && is_ready(probe_client, port, &api_key) {
            ready_verified = true;
        }
        if ready_verified {
            if !use_vulkan || confirmed.load(Ordering::Relaxed) {
                return Ok(ManagedLlamaProcess {
                    process,
                    _job: job,
                    port,
                    api_key,
                    backend: backend_label.to_string(),
                    fallback_reason,
                });
            }
            let od = *offload_deadline.get_or_insert_with(|| Instant::now() + spec.offload_grace);
            if Instant::now() >= od {
                let _ = process.kill();
                let _ = process.wait();
                return Err(spec.offload_err.to_string());
            }
        }
        std::thread::sleep(Duration::from_millis(poll_delay_ms));
        poll_delay_ms = next_health_backoff_ms(poll_delay_ms);
    }

    let _ = process.kill();
    let _ = process.wait();
    if closed.load(Ordering::SeqCst) {
        Err("应用正在关闭。".into())
    } else {
        Err(spec.timeout_err.to_string())
    }
}

/// Launch `llama-server.exe` with optional Vulkan GPU acceleration and automatic CPU fallback.
pub(crate) fn launch_with_fallback<F>(
    spec: &LlamaLaunchSpec<'_>,
    probe_client: &HttpClient,
    want_gpu: bool,
    closed: &AtomicBool,
    cancel: Option<&AtomicBool>,
    is_ready: F,
) -> Result<ManagedLlamaProcess, String>
where
    F: Fn(&HttpClient, u16, &str) -> bool,
{
    if !want_gpu {
        return spawn_single_server(
            spec,
            probe_client,
            LaunchMode::Cpu {
                fallback_reason: None,
            },
            closed,
            cancel,
            &is_ready,
        );
    }

    match probe_vulkan(spec.app_dir, closed, spec.missing_runtime_err) {
        Ok(dev) => match spawn_single_server(
            spec,
            probe_client,
            LaunchMode::Gpu { device: &dev },
            closed,
            cancel,
            &is_ready,
        ) {
            Ok(proc) => Ok(proc),
            Err(e) => {
                if closed.load(Ordering::SeqCst) {
                    return Err("应用正在关闭。".into());
                }
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(e);
                }
                spawn_single_server(
                    spec,
                    probe_client,
                    LaunchMode::Cpu {
                        fallback_reason: Some(e),
                    },
                    closed,
                    cancel,
                    &is_ready,
                )
            }
        },
        Err(reason) => {
            if closed.load(Ordering::SeqCst) {
                return Err("应用正在关闭。".into());
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(spec.cancel_err.to_string());
            }
            spawn_single_server(
                spec,
                probe_client,
                LaunchMode::Cpu {
                    fallback_reason: Some(reason),
                },
                closed,
                cancel,
                &is_ready,
            )
        }
    }
}

/// Drain `llama-server.exe` stdout/stderr as raw bytes (`read_until(b'\n')` + `from_utf8_lossy`)
/// so non-UTF-8/GBK Windows paths never abort pipe draining or break Vulkan GPU offload detection.
pub(crate) fn drain_vulkan_confirmation<R: Read>(stream: R, confirmed: &AtomicBool) {
    let mut reader = BufReader::new(stream);
    let mut raw_line = Vec::new();
    loop {
        raw_line.clear();
        match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(_) => {
                if !confirmed.load(Ordering::Relaxed) {
                    let line = String::from_utf8_lossy(&raw_line);
                    if line.contains("model buffer size =") && line.contains("Vulkan") {
                        if let Some((_, rhs)) = line.split_once("model buffer size =") {
                            let num: String = rhs
                                .trim_start()
                                .chars()
                                .take_while(|c| c.is_ascii_digit() || *c == '.')
                                .collect();
                            if num.parse::<f64>().is_ok_and(|v| v > 0.0) {
                                confirmed.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// Spawn a short-lived probe command with a strict wall-clock timeout and Job Object cleanup,
/// draining both stdout (bounded) and stderr so pipes can never deadlock.
pub(crate) fn run_command_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<(ExitStatus, Vec<u8>), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "无法读取 Vulkan 设备检测结果。".to_string())?;
    let _job = KillOnCloseJob::assign(&child);

    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut collected = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match out.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let avail = MAX_PROBE_STDOUT_BYTES.saturating_sub(collected.len());
                        if avail > 0 {
                            collected.extend_from_slice(&buf[..n.min(avail)]);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            collected
        })
    });
    let stderr_handle = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut sink = [0u8; 4096];
            loop {
                match err.read(&mut sink) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("应用正在关闭。".into());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("Vulkan 设备检测超时。".into());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("无法读取 Vulkan 设备检测结果。".into());
            }
        }
    };

    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if let Some(h) = stderr_handle {
        let _ = h.join();
    }
    Ok((status, stdout_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn health_backoff_schedule_and_probe_work() {
        let mut d = 10u64;
        let mut seq = vec![d];
        for _ in 0..4 {
            d = next_health_backoff_ms(d);
            seq.push(d);
        }
        assert_eq!(seq, vec![10, 20, 40, 100, 100]);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 256];
                let _ = s.read(&mut buf);
                let resp = if idx == 0 {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 21\r\nConnection: close\r\n\r\n{\"status\":\"loading\"}"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}"
                };
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let client = shared_local_http_client().unwrap();
        assert!(!probe_health(&client, port, "k"));
        assert!(probe_health(&client, port, "k"));
        let _ = srv.join();
    }
}
