//! Unified atomic configuration persistence for
//! `%LOCALAPPDATA%\Bluefeather-Translator` JSON files and DPAPI-protected API keys
//! (with automatic legacy migration from `%LOCALAPPDATA%\HyMT-Translate`).

use crate::core::crypto::{base64_decode, base64_encode, sha256_hex};
use crate::core::glossary::Glossary;
use crate::core::languages::{language_label, TARGET_LANGUAGES};
use crate::core::prompt::validate_prompt_template;
use crate::platform::credentials::{protect_dpapi, unprotect_dpapi};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const MIN_FONT_SIZE: i32 = 6;
pub const MAX_FONT_SIZE: i32 = 32;
pub const MIN_SPACING: i32 = 0;
pub const MAX_SPACING: i32 = 24;
pub const MAX_PROFILES: usize = 50;
pub const MAX_PROFILE_NAME: usize = 40;
pub const MAX_RECENT_TARGET_LANGUAGES: usize = 5;
pub const CONFIG_DEBOUNCE_MS: u64 = 150;
const MAX_PROFILES_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROTECTED_KEY: usize = 64 * 1024;
const MAX_DPAPI_CACHE_ENTRIES: usize = 128;
const CHAT_PATH: &str = "/chat/completions";

type DpapiCacheMap = HashMap<(Vec<u8>, String), String>;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static MIGRATED_ONCE: std::sync::Once = std::sync::Once::new();
static DPAPI_BINDING_CACHE: OnceLock<Mutex<DpapiCacheMap>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_DPAPI_PROTECT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn dpapi_cache() -> &'static Mutex<DpapiCacheMap> {
    DPAPI_BINDING_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn secret_digest(plain: &str) -> String {
    sha256_hex(plain.as_bytes())
}

fn remember_dpapi_binding(entropy: &[u8], plain: &str, encoded_ciphertext: &str) {
    if plain.is_empty()
        || encoded_ciphertext.is_empty()
        || encoded_ciphertext.len() > MAX_PROTECTED_KEY
    {
        return;
    }
    let key = (entropy.to_vec(), secret_digest(plain));
    let mut cache = dpapi_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= MAX_DPAPI_CACHE_ENTRIES && !cache.contains_key(&key) {
        cache.clear();
    }
    cache.insert(key, encoded_ciphertext.to_string());
}

fn protect_or_reuse_dpapi(
    entropy: &[u8],
    plain: &str,
    existing_ciphertext: &str,
) -> Result<String, u32> {
    let key = (entropy.to_vec(), secret_digest(plain));
    {
        let cache = dpapi_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = cache.get(&key) {
            if !existing_ciphertext.is_empty() && cached == existing_ciphertext {
                return Ok(existing_ciphertext.to_string());
            }
            return Ok(cached.clone());
        }
    }
    #[cfg(test)]
    TEST_DPAPI_PROTECT_CALLS.with(|c| c.set(c.get() + 1));
    let encrypted = protect_dpapi(plain.as_bytes(), entropy)?;
    let encoded = base64_encode(&encrypted);
    remember_dpapi_binding(entropy, plain, &encoded);
    Ok(encoded)
}

fn base_local_app_data() -> Option<PathBuf> {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.is_empty() {
            return Some(PathBuf::from(local));
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        if !home.is_empty() {
            return Some(PathBuf::from(home).join("AppData").join("Local"));
        }
    }
    None
}

fn migrate_legacy_data_dir(new_dir: &Path, legacy_dir: &Path) {
    if new_dir.exists() || !legacy_dir.is_dir() {
        return;
    }
    if fs::create_dir_all(new_dir).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(legacy_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        let dest = new_dir.join(name);
        if !dest.exists() {
            let _ = fs::copy(&path, &dest);
        }
    }
}

pub fn app_data_dir() -> PathBuf {
    if let Some(base) = base_local_app_data() {
        let dir = base.join("Bluefeather-Translator");
        let legacy = base.join("HyMT-Translate");
        MIGRATED_ONCE.call_once(|| migrate_legacy_data_dir(&dir, &legacy));
        return dir;
    }
    PathBuf::from("Bluefeather-Translator")
}

/// Atomically write UTF-8 text via temp file + `sync_all` + rename, cleaning up on failure.
pub fn atomic_write_bytes(destination: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = match destination.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)?;
            p
        }
        _ => Path::new("."),
    };
    let stem = destination
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("config");
    let pid = std::process::id();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(".{stem}-{pid}-{seq}.tmp"));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&temp)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }

    let mut last_err = None;
    for attempt in 0..4u32 {
        match fs::rename(&temp, destination) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let retryable = matches!(e.raw_os_error(), Some(5 | 32 | 33))
                    || e.kind() == std::io::ErrorKind::PermissionDenied;
                last_err = Some(e);
                if !retryable || attempt == 3 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(
                    25 * u64::from(attempt + 1),
                ));
            }
        }
    }
    let _ = fs::remove_file(&temp);
    Err(last_err.unwrap())
}

fn encode_pretty_json<T: Serialize>(value: &T) -> std::io::Result<Vec<u8>> {
    let mut json = serde_json::to_string_pretty(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    json.push('\n');
    Ok(json.into_bytes())
}

fn save_json_atomic<T: Serialize>(value: &T, destination: &Path) -> std::io::Result<()> {
    let bytes = encode_pretty_json(value)?;
    atomic_write_bytes(destination, &bytes)
}

// ---------------------------------------------------------------------------
// Async Debounced ConfigPersister (150ms coalesced background disk writes)
// ---------------------------------------------------------------------------

static LIVE_DEBOUNCE_ENABLED: AtomicBool = AtomicBool::new(false);
static GLOBAL_CONFIG_PERSISTER: OnceLock<ConfigPersister> = OnceLock::new();

#[derive(Default)]
struct PersisterState {
    pending: Vec<(PathBuf, Vec<u8>)>,
    last_enqueue: Option<Instant>,
    enqueue_gen: u64,
    completed_gen: u64,
    flush_requested: bool,
    shutdown: bool,
    write_count: u64,
}

struct PersisterShared {
    state: Mutex<PersisterState>,
    cvar: Condvar,
    debounce: Duration,
}

/// Lightweight single-thread debounced atomic config writer (150ms coalescing window)
/// that keeps `File::sync_all()` and antivirus rename retries off the Win32 UI thread.
pub struct ConfigPersister {
    shared: Arc<PersisterShared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Default for ConfigPersister {
    fn default() -> Self {
        Self::new()
    }
}

impl ConfigPersister {
    pub fn new() -> Self {
        Self::with_debounce(Duration::from_millis(CONFIG_DEBOUNCE_MS))
    }

    pub fn with_debounce(debounce: Duration) -> Self {
        Self {
            shared: Arc::new(PersisterShared {
                state: Mutex::new(PersisterState::default()),
                cvar: Condvar::new(),
                debounce,
            }),
            worker: Mutex::new(None),
        }
    }

    /// Global singleton persister used by the live UI runtime.
    pub fn global() -> &'static Self {
        GLOBAL_CONFIG_PERSISTER.get_or_init(Self::new)
    }

    /// Enable or disable routing default `save_preferences(..., None)` calls through
    /// the global debounced background persister during live `runtime::run()`.
    pub fn set_live_debounce_enabled(enabled: bool) {
        LIVE_DEBOUNCE_ENABLED.store(enabled, Ordering::Release);
    }

    pub fn is_live_debounce_enabled() -> bool {
        LIVE_DEBOUNCE_ENABLED.load(Ordering::Acquire)
    }

    fn ensure_worker(&self) {
        let mut slot = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let handle = thread::Builder::new()
            .name("config-persister".into())
            .spawn(move || Self::worker_loop(shared))
            .ok();
        *slot = handle;
    }

    fn worker_loop(shared: Arc<PersisterShared>) {
        let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if guard.pending.is_empty() {
                if guard.shutdown {
                    break;
                }
                guard = shared.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let ready = guard.flush_requested
                || guard.shutdown
                || guard
                    .last_enqueue
                    .is_none_or(|t| t.elapsed() >= shared.debounce);
            if !ready {
                let elapsed = guard
                    .last_enqueue
                    .map(|t| t.elapsed())
                    .unwrap_or(shared.debounce);
                let rem = shared.debounce.saturating_sub(elapsed);
                let (next_guard, _) = shared
                    .cvar
                    .wait_timeout(guard, rem)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
                continue;
            }

            let target_gen = guard.enqueue_gen;
            guard.flush_requested = false;
            let batch = std::mem::take(&mut guard.pending);
            drop(guard);

            for (path, bytes) in &batch {
                let _ = atomic_write_bytes(path, bytes);
            }

            guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.completed_gen = target_gen;
            guard.write_count += batch.len() as u64;
            shared.cvar.notify_all();
        }
    }

    /// Queue `data` for debounced atomic persistence to `destination` (coalescing rapid
    /// intermediate updates to the same path so only the latest snapshot hits disk).
    pub fn save_debounced(&self, destination: PathBuf, data: Vec<u8>) {
        self.ensure_worker();
        let worker_alive = self
            .worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if !worker_alive {
            let _ = atomic_write_bytes(&destination, &data);
            return;
        }
        let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.enqueue_gen += 1;
        if let Some(existing) = guard.pending.iter_mut().find(|(p, _)| *p == destination) {
            existing.1 = data;
        } else {
            guard.pending.push((destination, data));
        }
        guard.last_enqueue = Some(Instant::now());
        self.shared.cvar.notify_all();
    }

    /// Serialize `Preferences` (reusing cached DPAPI ciphertext) and schedule a debounced write.
    pub fn save_preferences_debounced(
        &self,
        pref: &Preferences,
        path: Option<&Path>,
    ) -> std::io::Result<()> {
        let p = path
            .map(PathBuf::from)
            .unwrap_or_else(|| app_data_dir().join("preferences.json"));
        let bytes = encode_preferences_bytes(pref)?;
        self.save_debounced(p, bytes);
        Ok(())
    }

    /// Synchronously flush all queued or in-flight writes to disk before returning.
    /// Zero-cost no-op when no writes are pending.
    pub fn flush(&self) {
        let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.pending.is_empty() && guard.completed_gen >= guard.enqueue_gen {
            return;
        }
        let wait_gen = guard.enqueue_gen;
        guard.flush_requested = true;
        self.shared.cvar.notify_all();
        while guard.completed_gen < wait_gen {
            guard = self
                .shared
                .cvar
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Number of completed atomic file writes executed by the background worker.
    pub fn write_count(&self) -> u64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_count
    }
}

impl Drop for ConfigPersister {
    fn drop(&mut self) {
        {
            let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            guard.flush_requested = true;
            self.shared.cvar.notify_all();
        }
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Fault-Tolerant Serde Field Helpers (`ok_or_default` + `deser_or`)
// ---------------------------------------------------------------------------

fn deser_or<'de, D, T>(d: D, fallback: fn() -> T) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let val = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(val).unwrap_or_else(|_| fallback()))
}

fn ok_or_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    deser_or(d, T::default)
}

fn ok_or_true<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    deser_or(d, || true)
}

fn ok_or_idle_minutes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    deser_or(d, || 10)
}

fn ok_or_spacing<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    deser_or(d, || 6)
}

fn ok_or_ratio_x<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    deser_or(d, || 0.92)
}

fn ok_or_ratio_y<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    deser_or(d, || 0.94)
}

fn ok_or_string_vec<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let val = serde_json::Value::deserialize(d)?;
    Ok(match val {
        serde_json::Value::Array(arr) => arr
            .into_iter()
            .filter_map(|v| match v {
                serde_json::Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

fn is_json_object_text(raw: &str) -> bool {
    raw.trim_start_matches('\u{FEFF}')
        .trim_start()
        .starts_with('{')
}

// ---------------------------------------------------------------------------
// Preferences (`preferences.json`)
// ---------------------------------------------------------------------------

const SPEECH_CLOUD_KEY_ENTROPY: &[u8] = b"Bluefeather-Translator/CloudTTS/ApiKey";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    #[serde(deserialize_with = "ok_or_default")]
    pub target: String,
    #[serde(deserialize_with = "ok_or_true")]
    pub popup_enabled: bool,
    #[serde(deserialize_with = "ok_or_default")]
    pub window_width: i32,
    #[serde(deserialize_with = "ok_or_default")]
    pub window_height: i32,
    #[serde(deserialize_with = "ok_or_default")]
    pub window_x: Option<i32>,
    #[serde(deserialize_with = "ok_or_default")]
    pub window_y: Option<i32>,
    #[serde(deserialize_with = "ok_or_default")]
    pub maximized: bool,
    #[serde(deserialize_with = "ok_or_true")]
    pub history_enabled: bool,
    #[serde(deserialize_with = "ok_or_true")]
    pub cache_enabled: bool,
    #[serde(deserialize_with = "ok_or_idle_minutes")]
    pub idle_minutes: i32,
    #[serde(deserialize_with = "ok_or_default")]
    pub ocr_layout: String,
    #[serde(deserialize_with = "ok_or_default")]
    pub ocr_engine: String, // "auto" | "winrt" | "tesseract" | "paddle_vl"
    #[serde(deserialize_with = "ok_or_default")]
    pub tone: String, // "standard" | "academic" | "technical" | "concise"
    #[serde(deserialize_with = "ok_or_default")]
    pub theme_mode: String, // "system" | "light" | "dark"
    #[serde(deserialize_with = "ok_or_default")]
    pub speech_rate: String, // "0.8x" | "1.0x" | "1.25x" | "1.5x"
    #[serde(deserialize_with = "ok_or_default")]
    pub speech_engine: String, // "edge" | "cloud" | "local"
    #[serde(deserialize_with = "ok_or_default")]
    pub speech_zh_voice: String,
    #[serde(deserialize_with = "ok_or_default")]
    pub speech_en_voice: String,
    #[serde(deserialize_with = "ok_or_default")]
    pub speech_cloud_base_url: String,
    #[serde(deserialize_with = "ok_or_default")]
    pub speech_cloud_model: String,
    #[serde(deserialize_with = "ok_or_default")]
    pub speech_cloud_voice: String,
    #[serde(skip)]
    pub speech_cloud_api_key: String,
    #[serde(deserialize_with = "ok_or_default")]
    pub speech_cloud_api_key_dpapi: String,
    #[serde(deserialize_with = "ok_or_default")]
    pub review_profile: String, // "" = auto-pick first other profile
    #[serde(deserialize_with = "ok_or_string_vec")]
    pub recent_target_languages: Vec<String>,
    #[serde(deserialize_with = "ok_or_default")]
    pub auto_word_card_on_single_word: bool,
    #[serde(deserialize_with = "ok_or_true")]
    pub auto_check_updates: bool,
    #[serde(deserialize_with = "ok_or_default")]
    pub skipped_update_version: String,
    #[serde(deserialize_with = "ok_or_default")]
    pub last_update_check_epoch: u64,
    #[serde(deserialize_with = "ok_or_default")]
    pub update_mirror: String,
    #[serde(deserialize_with = "ok_or_default")]
    pub proxy_mode: String, // "auto" | "direct"
    #[serde(deserialize_with = "ok_or_default")]
    pub vision_mode: String, // "auto" | "always" | "off"
    #[serde(deserialize_with = "ok_or_true")]
    pub markdown_render_enabled: bool,
    #[serde(deserialize_with = "ok_or_true")]
    pub auto_preview_formula: bool,
    #[serde(deserialize_with = "ok_or_true")]
    pub tm_enabled: bool,
    #[serde(deserialize_with = "ok_or_default")]
    pub tray_left_click: String, // "open" | "screenshot" | "ocr_formula" | "ocr_only" | "spotlight"
    #[serde(deserialize_with = "ok_or_default")]
    pub tray_middle_click: String, // "open" | "screenshot" | "ocr_formula" | "ocr_only" | "spotlight" | "none"
    #[serde(deserialize_with = "ok_or_default")]
    pub double_tap_modifier: String, // "none" | "alt" | "ctrl" | "shift"
    #[serde(deserialize_with = "ok_or_default")]
    pub double_tap_action: String, // "screenshot" | "ocr_formula" | "spotlight"
    #[serde(deserialize_with = "ok_or_default")]
    pub mouse_xbutton1_action: String, // "none" | "screenshot" | "ocr_formula" | "spotlight"
    #[serde(deserialize_with = "ok_or_default")]
    pub mouse_xbutton2_action: String, // "none" | "screenshot" | "ocr_formula" | "spotlight"
    #[serde(deserialize_with = "ok_or_true")]
    pub quick_bar_enabled: bool,
    #[serde(deserialize_with = "ok_or_default")]
    pub quick_bar_auto_hide: bool,
    #[serde(deserialize_with = "ok_or_default")]
    pub quick_bar_collapsed: bool,
    #[serde(deserialize_with = "ok_or_default")]
    pub quick_bar_edge: String, // "floating" | "left" | "right" | "top" | "bottom"
    #[serde(deserialize_with = "ok_or_default")]
    pub quick_bar_monitor_id: String,
    #[serde(deserialize_with = "ok_or_ratio_x")]
    pub quick_bar_ratio_x: f32,
    #[serde(deserialize_with = "ok_or_ratio_y")]
    pub quick_bar_ratio_y: f32,
    #[serde(deserialize_with = "ok_or_default")]
    pub uia_clipboard_fallback: bool,
    #[serde(deserialize_with = "ok_or_true")]
    pub drag_ocr_badge_enabled: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            target: "auto".into(),
            popup_enabled: true,
            window_width: 920,
            window_height: 540,
            window_x: None,
            window_y: None,
            maximized: false,
            history_enabled: true,
            cache_enabled: true,
            idle_minutes: 10,
            ocr_layout: "auto".into(),
            ocr_engine: "auto".into(),
            tone: "standard".into(),
            theme_mode: "system".into(),
            speech_rate: "1.0x".into(),
            speech_engine: "edge".into(),
            speech_zh_voice: "zh-CN-XiaoxiaoNeural".into(),
            speech_en_voice: "en-US-AvaMultilingualNeural".into(),
            speech_cloud_base_url: String::new(),
            speech_cloud_model: "gpt-4o-mini-tts".into(),
            speech_cloud_voice: "alloy".into(),
            speech_cloud_api_key: String::new(),
            speech_cloud_api_key_dpapi: String::new(),
            review_profile: String::new(),
            recent_target_languages: Vec::new(),
            auto_word_card_on_single_word: false,
            auto_check_updates: true,
            skipped_update_version: String::new(),
            last_update_check_epoch: 0,
            update_mirror: String::new(),
            proxy_mode: "auto".into(),
            vision_mode: "auto".into(),
            markdown_render_enabled: true,
            auto_preview_formula: true,
            tm_enabled: true,
            tray_left_click: "open".into(),
            tray_middle_click: "screenshot".into(),
            double_tap_modifier: "none".into(),
            double_tap_action: "screenshot".into(),
            mouse_xbutton1_action: "none".into(),
            mouse_xbutton2_action: "none".into(),
            quick_bar_enabled: true,
            quick_bar_auto_hide: false,
            quick_bar_collapsed: false,
            quick_bar_edge: "bottom".into(),
            quick_bar_monitor_id: String::new(),
            quick_bar_ratio_x: 0.92,
            quick_bar_ratio_y: 0.94,
            uia_clipboard_fallback: false,
            drag_ocr_badge_enabled: true,
        }
    }
}

impl Preferences {
    /// Record `code` as the most recently used target language (index 0,
    /// deduplicated, capped at [`MAX_RECENT_TARGET_LANGUAGES`]). Codes not in
    /// `TARGET_LANGUAGES` are ignored.
    pub fn record_recent_target_language(&mut self, code: &str) {
        if language_label(code).is_none() {
            return;
        }
        self.recent_target_languages.retain(|c| c != code);
        self.recent_target_languages.insert(0, code.to_string());
        self.recent_target_languages = recent_target_language_items(&self.recent_target_languages)
            .into_iter()
            .map(|(c, _)| c.to_string())
            .collect();
    }
}

/// Filter `recent` to valid `TARGET_LANGUAGES` codes (max 5), preserving MRU
/// order and removing duplicates.
pub fn recent_target_language_items(recent: &[String]) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::with_capacity(MAX_RECENT_TARGET_LANGUAGES);
    for code in recent {
        if let Some(&(c, label)) = TARGET_LANGUAGES.iter().find(|(c, _)| *c == code.as_str()) {
            if !out.iter().any(|(existing, _)| *existing == c) {
                out.push((c, label));
                if out.len() >= MAX_RECENT_TARGET_LANGUAGES {
                    break;
                }
            }
        }
    }
    out
}

fn is_valid_edge_voice_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn sanitize_choice(field: &mut String, allowed: &[&str], fallback: &str) {
    if !allowed.contains(&field.as_str()) {
        *field = fallback.to_string();
    }
}

fn sanitize_bounded_str(raw: &str, max_bytes_or_chars: usize, by_chars: bool) -> String {
    let trimmed = raw.trim();
    let len = if by_chars {
        trimmed.chars().count()
    } else {
        trimmed.len()
    };
    if !trimmed.contains('\0') && len <= max_bytes_or_chars {
        trimmed.to_string()
    } else {
        String::new()
    }
}

impl Preferences {
    /// Normalize, clamp, and decrypt fields after serde deserialization so any single
    /// malformed/out-of-range value falls back cleanly to its default without dropping
    /// the rest of `preferences.json`.
    pub fn sanitize(mut self) -> Self {
        const TRAY_LEFT: &[&str] = &[
            "open",
            "screenshot",
            "ocr_formula",
            "pin_screenshot",
            "ocr_only",
            "spotlight",
        ];
        const TRAY_MID: &[&str] = &[
            "open",
            "screenshot",
            "ocr_formula",
            "pin_screenshot",
            "ocr_only",
            "spotlight",
            "none",
        ];
        const DT_ACT: &[&str] = &["screenshot", "ocr_formula", "pin_screenshot", "spotlight"];
        const XB_ACT: &[&str] = &[
            "none",
            "screenshot",
            "ocr_formula",
            "pin_screenshot",
            "spotlight",
        ];

        if self.target != "auto" && language_label(&self.target).is_none() {
            self.target = "auto".into();
        }
        if !(650..=10_000).contains(&self.window_width) {
            self.window_width = 920;
        }
        if !(360..=10_000).contains(&self.window_height) {
            self.window_height = 540;
        }
        self.window_x = self.window_x.filter(|n| (-100_000..=100_000).contains(n));
        self.window_y = self.window_y.filter(|n| (-100_000..=100_000).contains(n));
        if !matches!(self.idle_minutes, 0 | 5 | 10 | 15 | 30 | 60) {
            self.idle_minutes = 10;
        }
        sanitize_choice(&mut self.ocr_layout, &["auto", "block", "sparse"], "auto");
        sanitize_choice(
            &mut self.ocr_engine,
            &["auto", "winrt", "tesseract", "paddle_vl"],
            "auto",
        );
        sanitize_choice(
            &mut self.tone,
            &["standard", "academic", "technical", "concise"],
            "standard",
        );
        sanitize_choice(&mut self.theme_mode, &["system", "light", "dark"], "system");
        sanitize_choice(
            &mut self.speech_rate,
            &["0.8x", "1.0x", "1.25x", "1.5x"],
            "1.0x",
        );
        sanitize_choice(&mut self.speech_engine, &["edge", "cloud", "local"], "edge");

        let zh_v = self.speech_zh_voice.trim();
        self.speech_zh_voice = if is_valid_edge_voice_id(zh_v) {
            zh_v.to_string()
        } else {
            "zh-CN-XiaoxiaoNeural".into()
        };
        let en_v = self.speech_en_voice.trim();
        self.speech_en_voice = if is_valid_edge_voice_id(en_v) {
            en_v.to_string()
        } else {
            "en-US-AvaMultilingualNeural".into()
        };

        let cloud_url = self.speech_cloud_base_url.trim();
        self.speech_cloud_base_url = if cloud_url.is_empty() {
            String::new()
        } else {
            normalize_base_url(cloud_url).unwrap_or_default()
        };
        self.speech_cloud_model = validate_model_name(&self.speech_cloud_model)
            .ok()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "gpt-4o-mini-tts".into());

        let cloud_v = self.speech_cloud_voice.trim();
        self.speech_cloud_voice = if !cloud_v.is_empty()
            && cloud_v.chars().count() <= 128
            && !cloud_v.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            cloud_v.to_string()
        } else {
            "alloy".into()
        };

        self.speech_cloud_api_key.clear();
        let enc = std::mem::take(&mut self.speech_cloud_api_key_dpapi);
        if !enc.is_empty() && enc.len() <= MAX_PROTECTED_KEY {
            if let Ok(raw) = base64_decode(&enc) {
                if let Ok(plain) = unprotect_dpapi(&raw, SPEECH_CLOUD_KEY_ENTROPY) {
                    if let Ok(s) = String::from_utf8(plain) {
                        if let Ok(valid_key) = validate_api_key(&s) {
                            remember_dpapi_binding(SPEECH_CLOUD_KEY_ENTROPY, &valid_key, &enc);
                            self.speech_cloud_api_key = valid_key;
                            self.speech_cloud_api_key_dpapi = enc;
                        }
                    }
                }
            }
        }

        self.review_profile = sanitize_bounded_str(&self.review_profile, MAX_PROFILE_NAME, true);
        self.recent_target_languages = recent_target_language_items(&self.recent_target_languages)
            .into_iter()
            .map(|(c, _)| c.to_string())
            .collect();
        self.skipped_update_version =
            sanitize_bounded_str(&self.skipped_update_version, 32, false);

        let mir = self.update_mirror.trim();
        self.update_mirror = if mir.is_empty()
            || (mir.to_ascii_lowercase().starts_with("https://")
                && mir.len() <= 256
                && !mir.chars().any(|c| c.is_whitespace() || (c as u32) < 32))
        {
            mir.to_string()
        } else {
            String::new()
        };

        sanitize_choice(&mut self.proxy_mode, &["auto", "direct"], "auto");
        sanitize_choice(&mut self.vision_mode, &["auto", "always", "off"], "auto");
        if self.tray_left_click == "open_main" {
            self.tray_left_click = "open".into();
        } else {
            sanitize_choice(&mut self.tray_left_click, TRAY_LEFT, "open");
        }
        if self.tray_middle_click == "open_main" {
            self.tray_middle_click = "open".into();
        } else {
            sanitize_choice(&mut self.tray_middle_click, TRAY_MID, "screenshot");
        }
        sanitize_choice(
            &mut self.double_tap_modifier,
            &["none", "alt", "ctrl", "shift"],
            "none",
        );
        sanitize_choice(&mut self.double_tap_action, DT_ACT, "screenshot");
        sanitize_choice(&mut self.mouse_xbutton1_action, XB_ACT, "none");
        sanitize_choice(&mut self.mouse_xbutton2_action, XB_ACT, "none");
        sanitize_choice(
            &mut self.quick_bar_edge,
            &["floating", "left", "right", "top", "bottom"],
            "bottom",
        );
        self.quick_bar_monitor_id = sanitize_bounded_str(&self.quick_bar_monitor_id, 128, false);

        if !self.quick_bar_ratio_x.is_finite() || !(0.0..=1.0).contains(&self.quick_bar_ratio_x) {
            self.quick_bar_ratio_x = 0.92;
        }
        if !self.quick_bar_ratio_y.is_finite() || !(0.0..=1.0).contains(&self.quick_bar_ratio_y) {
            self.quick_bar_ratio_y = 0.94;
        }

        self
    }
}

pub fn load_preferences(path: Option<&Path>) -> Preferences {
    let p = path
        .map(PathBuf::from)
        .unwrap_or_else(|| app_data_dir().join("preferences.json"));
    let Ok(raw) = fs::read_to_string(&p) else {
        return Preferences::default();
    };
    if !is_json_object_text(&raw) {
        return Preferences::default();
    }
    serde_json::from_str::<Preferences>(&raw)
        .map(Preferences::sanitize)
        .unwrap_or_default()
}

fn encode_preferences_bytes(pref: &Preferences) -> std::io::Result<Vec<u8>> {
    let mut to_save = pref.clone();
    let trimmed_key = to_save.speech_cloud_api_key.trim();
    if trimmed_key.is_empty() {
        to_save.speech_cloud_api_key_dpapi.clear();
    } else if let Ok(enc) = protect_or_reuse_dpapi(
        SPEECH_CLOUD_KEY_ENTROPY,
        trimmed_key,
        &to_save.speech_cloud_api_key_dpapi,
    ) {
        to_save.speech_cloud_api_key_dpapi = enc;
    }
    encode_pretty_json(&to_save)
}

pub fn save_preferences_debounced(
    pref: &Preferences,
    path: Option<&Path>,
) -> std::io::Result<()> {
    ConfigPersister::global().save_preferences_debounced(pref, path)
}

pub fn save_preferences(pref: &Preferences, path: Option<&Path>) -> std::io::Result<()> {
    if path.is_none() && ConfigPersister::is_live_debounce_enabled() {
        return ConfigPersister::global().save_preferences_debounced(pref, None);
    }
    let p = path
        .map(PathBuf::from)
        .unwrap_or_else(|| app_data_dir().join("preferences.json"));
    let bytes = encode_preferences_bytes(pref)?;
    atomic_write_bytes(&p, &bytes)
}

// ---------------------------------------------------------------------------
// DisplaySettings (`display-settings.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplaySettings {
    #[serde(deserialize_with = "ok_or_default")]
    pub font_family: String,
    #[serde(deserialize_with = "ok_or_default")]
    pub font_size: i32,
    #[serde(deserialize_with = "ok_or_default")]
    pub button_size: String,
    #[serde(
        alias = "paragraph_gap",
        alias = "line_spacing",
        deserialize_with = "ok_or_spacing"
    )]
    pub spacing: i32,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            font_family: String::new(),
            font_size: 12,
            button_size: "medium".into(),
            spacing: 6,
        }
    }
}

impl DisplaySettings {
    pub fn button_px(&self) -> i32 {
        match self.button_size.as_str() {
            "small" => 28,
            "large" => 44,
            _ => 36,
        }
    }

    pub fn sanitize(mut self) -> Self {
        self.font_family = if self.font_family.contains('\0') {
            String::new()
        } else {
            self.font_family.trim().to_string()
        };
        if !(MIN_FONT_SIZE..=MAX_FONT_SIZE).contains(&self.font_size) {
            self.font_size = 12;
        }
        if !matches!(self.button_size.as_str(), "small" | "medium" | "large") {
            self.button_size = "medium".into();
        }
        if !(MIN_SPACING..=MAX_SPACING).contains(&self.spacing) {
            self.spacing = 6;
        }
        self
    }
}

pub fn load_display_settings(path: Option<&Path>) -> DisplaySettings {
    let p = path
        .map(PathBuf::from)
        .unwrap_or_else(|| app_data_dir().join("display-settings.json"));
    let Ok(raw) = fs::read_to_string(&p) else {
        return DisplaySettings::default();
    };
    if !is_json_object_text(&raw) {
        return DisplaySettings::default();
    }
    serde_json::from_str::<DisplaySettings>(&raw)
        .map(DisplaySettings::sanitize)
        .unwrap_or_default()
}

pub fn save_display_settings(d: &DisplaySettings, path: Option<&Path>) -> std::io::Result<()> {
    let p = path
        .map(PathBuf::from)
        .unwrap_or_else(|| app_data_dir().join("display-settings.json"));
    save_json_atomic(d, &p)
}

// ---------------------------------------------------------------------------
// Glossary (`glossary.json`)
// ---------------------------------------------------------------------------

pub fn load_glossary(path: Option<&Path>) -> Glossary {
    let p = path
        .map(PathBuf::from)
        .unwrap_or_else(|| app_data_dir().join("glossary.json"));
    let Ok(raw) = fs::read_to_string(&p) else {
        return Glossary::default();
    };
    serde_json::from_str::<Glossary>(&raw)
        .map(Glossary::sanitize)
        .unwrap_or_default()
}

pub fn save_glossary(glossary: &Glossary, path: Option<&Path>) -> std::io::Result<()> {
    let p = path
        .map(PathBuf::from)
        .unwrap_or_else(|| app_data_dir().join("glossary.json"));
    save_json_atomic(glossary, &p)
}

// ---------------------------------------------------------------------------
// Hotkey & InteractionSettings (`interaction-settings.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hotkey {
    pub modifiers: Vec<String>,
    pub key: String,
}

impl Hotkey {
    pub fn parse(value: &str) -> Result<Self, String> {
        let parts: Vec<String> = value
            .split('+')
            .map(|p| p.trim().to_ascii_lowercase())
            .collect();
        if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
            return Err("快捷键需包含 Ctrl、Alt 或 Win，或使用单键 F1–F11（不含 F12）。".into());
        }
        if parts.len() == 1 {
            let key_upper = parts[0].to_ascii_uppercase();
            if key_upper == "F12" {
                return Err("F12 为 Windows 系统保留键，请改用 F1–F11 单键或组合键。".into());
            }
            if key_upper.starts_with('F')
                && key_upper[1..]
                    .parse::<u32>()
                    .is_ok_and(|n| (1..=11).contains(&n))
            {
                return Ok(Self {
                    modifiers: Vec::new(),
                    key: key_upper,
                });
            }
            return Err("快捷键需包含 Ctrl、Alt 或 Win，或使用单键 F1–F11（不含 F12）。".into());
        }
        let key_upper = parts.last().unwrap().to_ascii_uppercase();
        let (key_ok, key_canonical) = if key_upper == "SPACE" {
            (true, "Space".to_string())
        } else if (key_upper.len() == 1
            && (key_upper.as_bytes()[0].is_ascii_uppercase()
                || key_upper.as_bytes()[0].is_ascii_digit()))
            || (key_upper.starts_with('F')
                && key_upper[1..]
                    .parse::<u32>()
                    .is_ok_and(|n| (1..=12).contains(&n)))
        {
            (true, key_upper)
        } else {
            (false, String::new())
        };
        if !key_ok {
            return Err("快捷键需包含 Ctrl、Alt 或 Win，以及字母、数字、Space 或 F1–F12。".into());
        }

        let mod_parts = &parts[..parts.len() - 1];
        let mut seen = BTreeSet::new();
        for m in mod_parts {
            if !matches!(m.as_str(), "ctrl" | "alt" | "shift" | "win") || !seen.insert(m.as_str()) {
                return Err("快捷键需包含 Ctrl、Alt 或 Win，以及字母、数字、Space 或 F1–F12。".into());
            }
        }
        if !seen.contains("ctrl") && !seen.contains("alt") && !seen.contains("win") {
            return Err("快捷键需包含 Ctrl、Alt 或 Win，以及字母、数字、Space 或 F1–F12。".into());
        }
        let ordered = ["Ctrl", "Alt", "Shift", "Win"]
            .iter()
            .filter(|m| seen.contains(m.to_ascii_lowercase().as_str()))
            .map(|m| (*m).to_string())
            .collect();
        Ok(Self {
            modifiers: ordered,
            key: key_canonical,
        })
    }

    pub fn label(&self) -> String {
        let mut all = self.modifiers.clone();
        all.push(self.key.clone());
        all.join(" + ")
    }

    /// Human-readable hotkey representation (e.g. `"F4"` or `"Ctrl + Alt + O"`).
    pub fn display(&self) -> String {
        self.label()
    }

    pub fn win32_modifiers(&self) -> u32 {
        let mut flags = 0x4000u32; // MOD_NOREPEAT
        for m in &self.modifiers {
            flags |= match m.as_str() {
                "Alt" => 1,
                "Ctrl" => 2,
                "Shift" => 4,
                "Win" => 8,
                _ => 0,
            };
        }
        flags
    }

    pub fn vk(&self) -> u32 {
        if self.key.eq_ignore_ascii_case("Space") {
            0x20 // VK_SPACE
        } else if self.key.len() == 1 {
            self.key.as_bytes()[0] as u32
        } else {
            0x6F + self.key[1..].parse::<u32>().unwrap_or(1)
        }
    }

    /// Construct a validated `Hotkey` directly from live Win32 keyboard state
    /// (`ctrl`, `alt`, `shift`, `win` booleans + virtual-key code) for interactive recording.
    ///
    /// Allows bare single function keys `F1`–`F11` (`0x70..=0x7A`) without modifiers;
    /// rejects bare `F12` (`0x7B`, reserved by Windows kernel debugger) and requires
    /// `Ctrl`, `Alt`, or `Win` for all other keys (`A`–`Z`, `0`–`9`, `Space`, `F12`).
    pub fn from_live_key(ctrl: bool, alt: bool, shift: bool, win: bool, vk: u32) -> Option<Self> {
        if !ctrl && !alt && !win {
            if !shift && (0x70..=0x7A).contains(&vk) {
                return Some(Self {
                    modifiers: Vec::new(),
                    key: format!("F{}", vk - 0x6F),
                });
            }
            return None;
        }
        let key = if vk == 0x20 {
            "Space".to_string()
        } else if (0x41..=0x5A).contains(&vk) || (0x30..=0x39).contains(&vk) {
            (vk as u8 as char).to_string()
        } else if (0x70..=0x7B).contains(&vk) {
            format!("F{}", vk - 0x6F)
        } else {
            return None;
        };
        let mut modifiers = Vec::new();
        if ctrl {
            modifiers.push("Ctrl".into());
        }
        if alt {
            modifiers.push("Alt".into());
        }
        if shift {
            modifiers.push("Shift".into());
        }
        if win {
            modifiers.push("Win".into());
        }
        Some(Self { modifiers, key })
    }
}

pub fn default_spotlight_hotkey() -> Hotkey {
    Hotkey {
        modifiers: vec!["Ctrl".into(), "Alt".into()],
        key: "Space".into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionSettings {
    pub selection: Hotkey,
    pub screenshot: Hotkey,
    pub replace_selection: Hotkey,
    pub ocr_only: Hotkey,
    pub spotlight_hotkey: Hotkey,
    pub shortcut_only: BTreeSet<String>,
}

impl Default for InteractionSettings {
    fn default() -> Self {
        Self {
            selection: Hotkey {
                modifiers: vec!["Ctrl".into(), "Alt".into()],
                key: "T".into(),
            },
            screenshot: Hotkey {
                modifiers: vec!["Ctrl".into(), "Alt".into()],
                key: "O".into(),
            },
            replace_selection: Hotkey {
                modifiers: vec!["Ctrl".into(), "Alt".into()],
                key: "R".into(),
            },
            ocr_only: Hotkey {
                modifiers: vec!["Ctrl".into(), "Alt".into()],
                key: "S".into(),
            },
            spotlight_hotkey: default_spotlight_hotkey(),
            shortcut_only: BTreeSet::new(),
        }
    }
}

impl InteractionSettings {
    /// Validate that all 5 global hotkeys are mutually distinct.
    pub fn has_duplicate_hotkeys(&self) -> bool {
        let all = [
            &self.selection,
            &self.screenshot,
            &self.replace_selection,
            &self.ocr_only,
            &self.spotlight_hotkey,
        ];
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                if all[i] == all[j] {
                    return true;
                }
            }
        }
        false
    }
}

pub fn is_valid_exe_name(s: &str) -> bool {
    let t = s.trim();
    t.len() > 4
        && t.to_ascii_lowercase().ends_with(".exe")
        && !t
            .chars()
            .any(|c| (c as u32) < 32 || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
}

pub fn load_interaction_settings(path: Option<&Path>) -> InteractionSettings {
    let p = path
        .map(PathBuf::from)
        .unwrap_or_else(|| app_data_dir().join("interaction-settings.json"));
    let Ok(raw) = fs::read_to_string(&p) else {
        return InteractionSettings::default();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return InteractionSettings::default();
    };
    let Some(obj) = val.as_object() else {
        return InteractionSettings::default();
    };
    let Some(sel) = obj
        .get("selection")
        .and_then(|v| v.as_str())
        .and_then(|s| Hotkey::parse(s).ok())
    else {
        return InteractionSettings::default();
    };
    let Some(scr) = obj
        .get("screenshot")
        .and_then(|v| v.as_str())
        .and_then(|s| Hotkey::parse(s).ok())
    else {
        return InteractionSettings::default();
    };
    if sel == scr {
        return InteractionSettings::default();
    }
    let def = InteractionSettings::default();
    let rep = obj
        .get("replace_selection")
        .and_then(|v| v.as_str())
        .and_then(|s| Hotkey::parse(s).ok())
        .filter(|h| h != &sel && h != &scr)
        .unwrap_or_else(|| {
            if def.replace_selection != sel && def.replace_selection != scr {
                def.replace_selection.clone()
            } else {
                Hotkey {
                    modifiers: vec!["Ctrl".into(), "Alt".into(), "Shift".into()],
                    key: "R".into(),
                }
            }
        });
    let ocr = obj
        .get("ocr_only")
        .and_then(|v| v.as_str())
        .and_then(|s| Hotkey::parse(s).ok())
        .filter(|h| h != &sel && h != &scr && h != &rep)
        .unwrap_or_else(|| {
            if def.ocr_only != sel && def.ocr_only != scr && def.ocr_only != rep {
                def.ocr_only.clone()
            } else {
                Hotkey {
                    modifiers: vec!["Ctrl".into(), "Alt".into(), "Shift".into()],
                    key: "S".into(),
                }
            }
        });
    let spotlight = obj
        .get("spotlight_hotkey")
        .or_else(|| obj.get("spotlight"))
        .and_then(|v| v.as_str())
        .and_then(|s| Hotkey::parse(s).ok())
        .filter(|h| h != &sel && h != &scr && h != &rep && h != &ocr)
        .unwrap_or_else(|| {
            if def.spotlight_hotkey != sel
                && def.spotlight_hotkey != scr
                && def.spotlight_hotkey != rep
                && def.spotlight_hotkey != ocr
            {
                def.spotlight_hotkey.clone()
            } else {
                Hotkey {
                    modifiers: vec!["Ctrl".into(), "Alt".into(), "Shift".into()],
                    key: "Space".into(),
                }
            }
        });
    let mut names = BTreeSet::new();
    if let Some(arr) = obj.get("shortcut_only").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(s) = v.as_str() {
                if is_valid_exe_name(s) {
                    names.insert(s.trim().to_lowercase());
                }
            }
        }
    }
    InteractionSettings {
        selection: sel,
        screenshot: scr,
        replace_selection: rep,
        ocr_only: ocr,
        spotlight_hotkey: spotlight,
        shortcut_only: names,
    }
}

pub fn save_interaction_settings(
    settings: &InteractionSettings,
    path: Option<&Path>,
) -> std::io::Result<()> {
    let p = path
        .map(PathBuf::from)
        .unwrap_or_else(|| app_data_dir().join("interaction-settings.json"));
    let data = serde_json::json!({
        "selection": settings.selection.label(),
        "screenshot": settings.screenshot.label(),
        "replace_selection": settings.replace_selection.label(),
        "ocr_only": settings.ocr_only.label(),
        "spotlight_hotkey": settings.spotlight_hotkey.label(),
        "shortcut_only": settings.shortcut_only.iter().cloned().collect::<Vec<_>>(),
    });
    save_json_atomic(&data, &p)
}

// ---------------------------------------------------------------------------
// CloudSettings, ModelSettings & ModelProfilesStore (`model-profiles.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CloudSettings {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub credential_unavailable: bool,
    pub protected_key: String,
    /// When `true` (default), inject provider-appropriate thinking-suppression parameters
    /// on compatible hybrid reasoning models (Qwen3, Doubao, GLM-4.5+, Gemini 2.5+, etc.)
    /// for lower translation latency; automatically stripped and retried if unsupported.
    pub suppress_thinking: bool,
}

impl Default for CloudSettings {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            model: String::new(),
            api_key: String::new(),
            credential_unavailable: false,
            protected_key: String::new(),
            suppress_thinking: true,
        }
    }
}

impl PartialEq for CloudSettings {
    fn eq(&self, other: &Self) -> bool {
        self.base_url == other.base_url
            && self.model == other.model
            && self.api_key == other.api_key
            && self.credential_unavailable == other.credential_unavailable
            && self.suppress_thinking == other.suppress_thinking
    }
}
impl Eq for CloudSettings {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSettings {
    pub model_path: Option<PathBuf>,
    pub prompt_template: Option<String>,
    pub backend: String, // "local" | "cloud"
    pub cloud: CloudSettings,
}

impl Default for ModelSettings {
    fn default() -> Self {
        Self {
            model_path: None,
            prompt_template: None,
            backend: "local".into(),
            cloud: CloudSettings::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProfile {
    pub name: String,
    pub settings: ModelSettings,
    pub inference_device: String, // "auto" | "cpu"
}

pub fn normalize_base_url(value: &str) -> Result<String, String> {
    let invalid = "请输入有效的 API 地址，例如 https://example.com/v1。";
    let value = value.trim_matches(' ');
    if value.is_empty()
        || value.len() > 2048
        || value
            .chars()
            .any(|c| c.is_whitespace() || (c as u32) < 32 || (c as u32) == 127)
        || value.contains(['?', '#', '\\'])
    {
        return Err(invalid.into());
    }
    let Some((scheme_raw, rest)) = value.split_once("://") else {
        return Err(invalid.into());
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    let (authority_raw, path_raw) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority_raw.is_empty() || authority_raw.contains('@') {
        return Err(invalid.into());
    }

    let (host_raw, port_opt): (&str, Option<u16>) = if authority_raw.starts_with('[') {
        let close = authority_raw.find(']').ok_or_else(|| invalid.to_string())?;
        let host = &authority_raw[1..close];
        let after = &authority_raw[close + 1..];
        if after.is_empty() {
            (host, None)
        } else if let Some(p) = after.strip_prefix(':') {
            let port = p.parse::<u16>().map_err(|_| invalid.to_string())?;
            (host, Some(port))
        } else {
            return Err(invalid.into());
        }
    } else if let Some((h, p)) = authority_raw.rsplit_once(':') {
        if h.contains(':') || h.contains('[') || h.contains(']') {
            return Err(invalid.into());
        }
        let port = p.parse::<u16>().map_err(|_| invalid.to_string())?;
        (h, Some(port))
    } else {
        if authority_raw.contains(['[', ']']) {
            return Err(invalid.into());
        }
        (authority_raw, None)
    };

    if host_raw.is_empty() || host_raw.contains('%') {
        return Err(invalid.into());
    }
    if port_opt == Some(0) {
        return Err(invalid.into());
    }

    let parsed_ip: Option<IpAddr> = host_raw.parse().ok();
    let normalized_host = if let Some(ip) = parsed_ip {
        match ip {
            IpAddr::V6(v6) => format!("[{v6}]"),
            IpAddr::V4(v4) => v4.to_string(),
        }
    } else {
        if authority_raw.starts_with('[') {
            return Err(invalid.into());
        }
        let lower = host_raw.to_ascii_lowercase();
        if lower.len() > 254 || !lower.is_ascii() {
            return Err(invalid.into());
        }
        let trimmed = lower.strip_suffix('.').unwrap_or(&lower);
        let valid_dns = !trimmed.is_empty()
            && trimmed.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && !label.starts_with('-')
                    && !label.ends_with('-')
            });
        if !valid_dns {
            return Err(invalid.into());
        }
        lower
    };

    let is_localhost = normalized_host == "localhost" || normalized_host == "localhost.";
    let is_loopback_http =
        scheme == "http" && (parsed_ip.is_some_and(|ip| ip.is_loopback()) || is_localhost);
    if scheme != "https" && !is_loopback_http {
        return Err(
            "云端 API 地址必须使用 HTTPS。HTTP 仅允许本机回环地址（localhost / 127.0.0.1 / [::1]）。"
                .into(),
        );
    }

    let default_port = if scheme == "https" { 443 } else { 80 };
    let mut authority = normalized_host;
    if let Some(port) = port_opt {
        if port != default_port {
            authority.push(':');
            authority.push_str(&port.to_string());
        }
    }

    let trimmed_path = path_raw.trim_end_matches('/');
    let path = if trimmed_path.is_empty() {
        "/v1".to_string()
    } else {
        percent_encode_path(trimmed_path)
    };
    let url = format!("{scheme}://{authority}{path}");
    if url.len() > 2048 {
        return Err(invalid.into());
    }
    Ok(url)
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        let safe = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'%' | b':' | b'@' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' | b'-' | b'.' | b'_' | b'~'
            );
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn cloud_completion_url(base_url: &str) -> Result<String, String> {
    let url = normalize_base_url(base_url)?;
    if url.to_ascii_lowercase().ends_with(CHAT_PATH) {
        Ok(url)
    } else {
        Ok(format!("{url}{CHAT_PATH}"))
    }
}

pub fn cloud_provider_origin(base_url: &str) -> Result<String, String> {
    let url = normalize_base_url(base_url)?;
    let (scheme, rest) = url.split_once("://").unwrap();
    let authority = rest.split('/').next().unwrap_or(rest);
    Ok(format!("{scheme}://{authority}"))
}

fn validate_model_name(value: &str) -> Result<String, String> {
    if value.chars().count() > 512
        || value
            .chars()
            .any(|c| (c as u32) < 32 || (c as u32) == 127)
    {
        return Err("请输入有效的云端模型名称。".into());
    }
    Ok(value.trim().to_string())
}

fn validate_api_key(value: &str) -> Result<String, String> {
    let trimmed = value.trim_matches(' ');
    if trimmed.len() > 4096 || !trimmed.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err("API 密钥包含无效字符。请重新复制服务商提供的密钥。".into());
    }
    Ok(trimmed.to_string())
}

pub fn validate_cloud_settings(cloud: &CloudSettings) -> Result<CloudSettings, String> {
    let base_url = normalize_base_url(&cloud.base_url)?;
    let model = validate_model_name(&cloud.model)?;
    if model.is_empty() {
        return Err("请输入服务商提供的模型名称。".into());
    }
    if cloud.credential_unavailable {
        return Err("无法读取已保存的 API 密钥，请重新填写。".into());
    }
    let api_key = validate_api_key(&cloud.api_key)?;
    let protected_key = if !api_key.is_empty() && !cloud.protected_key.is_empty() {
        let same_origin = cloud_provider_origin(&cloud.base_url)
            .ok()
            .zip(cloud_provider_origin(&base_url).ok())
            .is_some_and(|(a, b)| a == b);
        if same_origin {
            cloud.protected_key.clone()
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    Ok(CloudSettings {
        base_url,
        model,
        api_key,
        credential_unavailable: false,
        protected_key,
        suppress_thinking: cloud.suppress_thinking,
    })
}

fn credential_entropy(base_url: &str) -> Result<Vec<u8>, String> {
    let origin = cloud_provider_origin(base_url)?;
    Ok(format!("Bluefeather-Translator/ChatCompletions/{origin}").into_bytes())
}

fn legacy_credential_entropy(base_url: &str) -> Result<Vec<u8>, String> {
    let origin = cloud_provider_origin(base_url)?;
    Ok(format!("HyMT-Translate/ChatCompletions/{origin}").into_bytes())
}

fn read_cloud_json(val: Option<&serde_json::Value>) -> CloudSettings {
    let Some(obj) = val.and_then(|v| v.as_object()) else {
        return CloudSettings::default();
    };
    let base_url = obj
        .get("base_url")
        .and_then(|v| v.as_str())
        .and_then(|s| normalize_base_url(s).ok())
        .unwrap_or_default();
    let model = obj
        .get("model")
        .and_then(|v| v.as_str())
        .and_then(|s| validate_model_name(s).ok())
        .unwrap_or_default();
    let suppress_thinking = obj
        .get("suppress_thinking")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let Some(enc_val) = obj.get("api_key_dpapi") else {
        return CloudSettings {
            base_url,
            model,
            suppress_thinking,
            ..Default::default()
        };
    };
    if enc_val.is_null() {
        return CloudSettings {
            base_url,
            model,
            suppress_thinking,
            ..Default::default()
        };
    }
    let Some(encrypted) = enc_val.as_str() else {
        return CloudSettings {
            base_url,
            model,
            credential_unavailable: true,
            suppress_thinking,
            ..Default::default()
        };
    };
    if encrypted.is_empty() {
        return CloudSettings {
            base_url,
            model,
            suppress_thinking,
            ..Default::default()
        };
    }
    if encrypted.len() > MAX_PROTECTED_KEY || base_url.is_empty() {
        return CloudSettings {
            base_url,
            model,
            credential_unavailable: true,
            protected_key: encrypted.to_string(),
            suppress_thinking,
            ..Default::default()
        };
    }
    let decoded = (|| -> Result<(String, String), ()> {
        let raw = base64_decode(encrypted)?;
        let entropy = credential_entropy(&base_url).map_err(|_| ())?;
        let (plain, used_current_entropy) = match unprotect_dpapi(&raw, &entropy) {
            Ok(p) => (p, true),
            Err(_) => {
                let legacy = legacy_credential_entropy(&base_url).map_err(|_| ())?;
                let p = unprotect_dpapi(&raw, &legacy).map_err(|_| ())?;
                (p, false)
            }
        };
        let s = String::from_utf8(plain).map_err(|_| ())?;
        let key = validate_api_key(&s).map_err(|_| ())?;
        if key.is_empty() {
            return Err(());
        }
        let retained_protected = if used_current_entropy {
            remember_dpapi_binding(&entropy, &key, encrypted);
            encrypted.to_string()
        } else {
            // Re-encrypt legacy HyMT-Translate entropy ciphertext under current entropy on next save.
            String::new()
        };
        Ok((key, retained_protected))
    })();
    match decoded {
        Ok((api_key, protected_key)) => CloudSettings {
            base_url,
            model,
            api_key,
            credential_unavailable: false,
            protected_key,
            suppress_thinking,
        },
        Err(()) => CloudSettings {
            base_url,
            model,
            api_key: String::new(),
            credential_unavailable: true,
            protected_key: encrypted.to_string(),
            suppress_thinking,
        },
    }
}

fn serialize_cloud_json(cloud: &CloudSettings, active: bool) -> Result<serde_json::Value, String> {
    let checked;
    let c = if active {
        checked = validate_cloud_settings(cloud)?;
        &checked
    } else {
        cloud
    };
    let base_url = if c.base_url.is_empty() {
        String::new()
    } else {
        normalize_base_url(&c.base_url)?
    };
    let model = validate_model_name(&c.model)?;
    let api_key = validate_api_key(&c.api_key)?;
    let mut map = serde_json::Map::new();
    map.insert("base_url".into(), serde_json::Value::String(base_url.clone()));
    map.insert("model".into(), serde_json::Value::String(model));
    map.insert(
        "suppress_thinking".into(),
        serde_json::Value::Bool(c.suppress_thinking),
    );
    if !api_key.is_empty() {
        if base_url.is_empty() {
            return Err("请填写 API 地址后再保存密钥。".into());
        }
        let entropy = credential_entropy(&base_url)?;
        let encoded = protect_or_reuse_dpapi(&entropy, &api_key, &c.protected_key)
            .map_err(|_| "Windows 无法加密 API 密钥。")?;
        map.insert(
            "api_key_dpapi".into(),
            serde_json::Value::String(encoded),
        );
    } else if c.credential_unavailable && !c.protected_key.is_empty() {
        map.insert(
            "api_key_dpapi".into(),
            serde_json::Value::String(c.protected_key.clone()),
        );
    }
    Ok(serde_json::Value::Object(map))
}

fn read_model_path(val: Option<&serde_json::Value>, directory: Option<&Path>) -> Option<PathBuf> {
    let s = val?.as_str()?;
    if s.is_empty() || s.contains('\0') {
        return None;
    }
    let p = PathBuf::from(s);
    let ext = p.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("gguf") {
        return None;
    }
    if p.is_absolute() {
        return Some(p);
    }
    let dir = directory?;
    if p.components()
        .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_) | Component::RootDir))
    {
        return None;
    }
    Some(dir.join(p))
}

pub fn load_legacy_model_settings(directory: Option<&Path>) -> (ModelSettings, String) {
    let mut settings = ModelSettings::default();
    let settings_path = app_data_dir().join("model-settings.json");
    if let Ok(raw) = fs::read_to_string(&settings_path) {
        if let Ok(serde_json::Value::Object(obj)) = serde_json::from_str(&raw) {
            settings.model_path = read_model_path(obj.get("model_path"), directory);
            settings.prompt_template = obj
                .get("prompt_template")
                .and_then(|v| v.as_str())
                .and_then(|s| validate_prompt_template(s).ok());
            settings.backend = if obj.get("backend").and_then(|v| v.as_str()) == Some("cloud") {
                "cloud".into()
            } else {
                "local".into()
            };
            settings.cloud = read_cloud_json(obj.get("cloud"));
        }
    }
    let device_path = app_data_dir().join("inference-device.txt");
    let device = fs::read_to_string(&device_path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| matches!(s.as_str(), "auto" | "cpu"))
        .unwrap_or_else(|| "auto".into());
    (settings, device)
}

pub fn validate_profile_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_PROFILE_NAME
        || trimmed
            .chars()
            .any(|c| (c as u32) < 32 || (c as u32) == 127)
    {
        return Err(format!("配置名称需为 1–{MAX_PROFILE_NAME} 个字符。"));
    }
    Ok(trimmed.to_string())
}

struct ProfilesInner {
    profiles: Vec<ModelProfile>,
    active_name: String,
}

pub struct ModelProfilesStore {
    pub directory: Option<PathBuf>,
    pub path: PathBuf,
    inner: Mutex<ProfilesInner>,
}

impl ModelProfilesStore {
    pub fn new(
        initial_settings: ModelSettings,
        initial_device: String,
        directory: Option<PathBuf>,
        path: Option<PathBuf>,
    ) -> Self {
        let path = path.unwrap_or_else(|| app_data_dir().join("model-profiles.json"));
        let default_profile = ModelProfile {
            name: "默认配置".into(),
            settings: initial_settings,
            inference_device: if initial_device == "cpu" {
                "cpu".into()
            } else {
                "auto".into()
            },
        };
        let store = Self {
            directory,
            path,
            inner: Mutex::new(ProfilesInner {
                profiles: vec![default_profile],
                active_name: "默认配置".into(),
            }),
        };
        store.load_from_disk();
        store
    }

    fn load_from_disk(&self) {
        let Ok(raw) = fs::read(&self.path) else {
            return;
        };
        if raw.len() > MAX_PROFILES_BYTES {
            return;
        }
        let Ok(serde_json::Value::Object(obj)) = serde_json::from_slice(&raw) else {
            return;
        };
        let Some(arr) = obj.get("profiles").and_then(|v| v.as_array()) else {
            return;
        };
        let mut profiles = Vec::new();
        let mut seen = BTreeSet::new();
        for item in arr.iter().take(MAX_PROFILES) {
            let Some(pobj) = item.as_object() else {
                continue;
            };
            let Some(name) = pobj
                .get("name")
                .and_then(|v| v.as_str())
                .and_then(|s| validate_profile_name(s).ok())
            else {
                continue;
            };
            // Preserve the profile & its DPAPI API key even if `prompt_template` is corrupt;
            // reset only the invalid prompt template back to `None`.
            let prompt_template = match pobj.get("prompt_template") {
                Some(serde_json::Value::String(s)) => validate_prompt_template(s).ok(),
                _ => None,
            };
            let folded = name.to_lowercase();
            if !seen.insert(folded) {
                continue;
            }
            let backend = if pobj.get("backend").and_then(|v| v.as_str()) == Some("cloud") {
                "cloud".into()
            } else {
                "local".into()
            };
            let device = match pobj.get("inference_device").and_then(|v| v.as_str()) {
                Some("cpu") => "cpu".into(),
                _ => "auto".into(),
            };
            let settings = ModelSettings {
                model_path: read_model_path(pobj.get("model_path"), self.directory.as_deref()),
                prompt_template,
                backend,
                cloud: read_cloud_json(pobj.get("cloud")),
            };
            profiles.push(ModelProfile {
                name,
                settings,
                inference_device: device,
            });
        }
        if !profiles.is_empty() {
            let active_req = obj.get("active").and_then(|v| v.as_str());
            let active_name = profiles
                .iter()
                .find(|p| Some(p.name.as_str()) == active_req)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| profiles[0].name.clone());
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.profiles = profiles;
            guard.active_name = active_name;
        }
    }

    pub fn names(&self) -> Vec<String> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.profiles.iter().map(|p| p.name.clone()).collect()
    }

    pub fn active_name(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_name
            .clone()
    }

    pub fn current(&self) -> ModelProfile {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.profiles
            .iter()
            .find(|p| p.name == g.active_name)
            .cloned()
            .unwrap_or_else(|| g.profiles[0].clone())
    }

    pub fn get(&self, name: &str) -> Result<ModelProfile, String> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.profiles
            .iter()
            .find(|p| p.name == name)
            .cloned()
            .ok_or_else(|| "此配置已不存在，请重新选择。".into())
    }

    fn serialize_profile(&self, profile: &ModelProfile) -> Result<serde_json::Value, String> {
        let s = &profile.settings;
        if !matches!(s.backend.as_str(), "local" | "cloud") {
            return Err("请选择有效的模型来源。".into());
        }
        if !matches!(profile.inference_device.as_str(), "auto" | "cpu") {
            return Err("请选择有效的推理设备。".into());
        }
        let model_str: Option<String> = if let Some(ref mp) = s.model_path {
            let mp_str = mp.to_string_lossy();
            if !mp.is_absolute()
                || !mp
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
                || mp_str.contains('\0')
            {
                return Err("请选择本地 GGUF 模型文件。".into());
            }
            if let Some(ref dir) = self.directory {
                if let Ok(rel) = mp.strip_prefix(dir) {
                    if !rel.components().any(|c| matches!(c, Component::ParentDir)) {
                        Some(rel.to_string_lossy().into_owned())
                    } else {
                        Some(mp_str.into_owned())
                    }
                } else {
                    Some(mp_str.into_owned())
                }
            } else {
                Some(mp_str.into_owned())
            }
        } else {
            None
        };
        let prompt = match &s.prompt_template {
            Some(p) => Some(validate_prompt_template(p)?),
            None => None,
        };
        let name = validate_profile_name(&profile.name)?;
        let cloud = serialize_cloud_json(&s.cloud, false)?;
        Ok(serde_json::json!({
            "name": name,
            "inference_device": profile.inference_device,
            "model_path": model_str,
            "prompt_template": prompt,
            "backend": s.backend,
            "cloud": cloud,
        }))
    }

    fn write_locked(
        &self,
        g: &mut ProfilesInner,
        mut profiles: Vec<ModelProfile>,
        active_name: String,
    ) -> Result<(), String> {
        let mut arr = Vec::with_capacity(profiles.len());
        for p in &mut profiles {
            let serialized = self.serialize_profile(p)?;
            if let Some(enc) = serialized
                .get("cloud")
                .and_then(|c| c.get("api_key_dpapi"))
                .and_then(|v| v.as_str())
            {
                if !enc.is_empty() && !p.settings.cloud.credential_unavailable {
                    p.settings.cloud.protected_key = enc.to_string();
                }
            }
            arr.push(serialized);
        }
        let doc = serde_json::json!({
            "version": 1,
            "active": active_name,
            "profiles": arr,
        });
        let mut encoded = serde_json::to_string_pretty(&doc)
            .map_err(|_| "无法序列化模型配置。".to_string())?;
        encoded.push('\n');
        if encoded.len() > MAX_PROFILES_BYTES {
            return Err("保存的模型配置过大，请缩短提示词或减少配置。".into());
        }
        atomic_write_bytes(&self.path, encoded.as_bytes())
            .map_err(|_| "无法保存模型配置，请检查应用数据目录。".to_string())?;
        g.profiles = profiles;
        g.active_name = active_name;
        Ok(())
    }

    pub fn commit(
        &self,
        mut settings: ModelSettings,
        inference_device: &str,
        name: Option<&str>,
    ) -> Result<ModelProfile, String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let target_name = validate_profile_name(name.unwrap_or(&g.active_name))?;
        if settings.backend == "cloud" && !settings.cloud.credential_unavailable {
            settings.cloud = validate_cloud_settings(&settings.cloud)?;
        }
        if g.profiles
            .iter()
            .any(|p| p.name != target_name && p.name.to_lowercase() == target_name.to_lowercase())
        {
            return Err("已有同名配置，请使用其他名称。".into());
        }
        let profile = ModelProfile {
            name: target_name.clone(),
            settings,
            inference_device: inference_device.to_string(),
        };
        let mut next: Vec<ModelProfile> = g
            .profiles
            .iter()
            .map(|p| {
                if p.name == target_name {
                    profile.clone()
                } else {
                    p.clone()
                }
            })
            .collect();
        if !g.profiles.iter().any(|p| p.name == target_name) {
            if next.len() >= MAX_PROFILES {
                return Err(format!("最多保存 {MAX_PROFILES} 套模型配置。"));
            }
            next.push(profile.clone());
        }
        self.write_locked(&mut g, next, target_name)?;
        Ok(profile)
    }

    pub fn rename(&self, new_name: &str) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let new_name = validate_profile_name(new_name)?;
        if new_name == g.active_name {
            return Ok(());
        }
        if g.profiles
            .iter()
            .any(|p| p.name.to_lowercase() == new_name.to_lowercase())
        {
            return Err("已有同名配置，请使用其他名称。".into());
        }
        let next = g
            .profiles
            .iter()
            .map(|p| {
                if p.name == g.active_name {
                    let mut copy = p.clone();
                    copy.name = new_name.clone();
                    copy
                } else {
                    p.clone()
                }
            })
            .collect();
        self.write_locked(&mut g, next, new_name)
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.profiles.iter().any(|p| p.name == name) {
            return Err("此配置已不存在，请重新选择。".into());
        }
        if name == g.active_name {
            return Err("请先切换到其他配置，再删除此配置。".into());
        }
        let next = g
            .profiles
            .iter()
            .filter(|p| p.name != name)
            .cloned()
            .collect();
        let active = g.active_name.clone();
        self.write_locked(&mut g, next, active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_legacy_json_without_recent_target_languages_deserializes() {
        let legacy_json = r#"{
            "target": "zh",
            "popup_enabled": true,
            "window_width": 920,
            "window_height": 540,
            "window_x": null,
            "window_y": null,
            "maximized": false,
            "history_enabled": true,
            "cache_enabled": true,
            "idle_minutes": 10,
            "ocr_layout": "auto",
            "ocr_engine": "auto",
            "tone": "standard"
        }"#;
        let parsed: Preferences =
            serde_json::from_str(legacy_json).expect("legacy preferences serde");
        assert!(parsed.recent_target_languages.is_empty());

        let tmp = std::env::temp_dir().join(format!(
            "bf-pref-mru-{}.json",
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut pref = Preferences::default();
        pref.record_recent_target_language("ja");
        pref.record_recent_target_language("en");
        save_preferences(&pref, Some(&tmp)).expect("save preferences");
        let loaded = load_preferences(Some(&tmp));
        let _ = fs::remove_file(&tmp);
        assert_eq!(loaded.recent_target_languages, vec!["en", "ja"]);
    }

    #[test]
    fn record_recent_target_language_dedups_reorders_caps_and_ignores_invalid() {
        let mut pref = Preferences::default();
        for code in ["ja", "fr", "de", "ko", "es", "ru"] {
            pref.record_recent_target_language(code);
        }
        assert_eq!(
            pref.recent_target_languages,
            vec!["ru", "es", "ko", "de", "fr"]
        );

        // Re-selecting an existing language moves it to front without duplicates.
        pref.record_recent_target_language("de");
        assert_eq!(
            pref.recent_target_languages,
            vec!["de", "ru", "es", "ko", "fr"]
        );

        // Invalid language codes are ignored.
        pref.record_recent_target_language("xx-invalid");
        pref.record_recent_target_language("");
        assert_eq!(
            pref.recent_target_languages,
            vec!["de", "ru", "es", "ko", "fr"]
        );
    }

    #[test]
    fn recent_target_language_items_filters_dedups_and_caps_at_five() {
        let input: Vec<String> = [
            "not-a-lang",
            "ja",
            "zh",
            "ja",
            "en",
            "bogus",
            "ko",
            "fr",
            "de",
            "es",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let items = recent_target_language_items(&input);
        assert_eq!(
            items,
            vec![
                ("ja", "日语"),
                ("zh", "简体中文"),
                ("en", "英语"),
                ("ko", "韩语"),
                ("fr", "法语"),
            ]
        );
    }

    #[test]
    fn normalize_base_url_allows_http_localhost_and_rejects_remote_http() {
        assert_eq!(
            normalize_base_url("http://localhost:11434/v1").unwrap(),
            "http://localhost:11434/v1"
        );
        assert_eq!(
            normalize_base_url("http://LOCALHOST:1234").unwrap(),
            "http://localhost:1234/v1"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:11434/v1").unwrap(),
            "http://127.0.0.1:11434/v1"
        );
        assert!(normalize_base_url("http://example.com/v1").is_err());
        assert!(normalize_base_url("http://localhost.evil.com/v1").is_err());
        assert_eq!(
            cloud_completion_url("https://api.example.com/v1/Chat/Completions").unwrap(),
            "https://api.example.com/v1/Chat/Completions"
        );
    }

    #[test]
    fn preferences_proxy_mode_defaults_auto_and_roundtrips() {
        let def = Preferences::default();
        assert_eq!(def.proxy_mode, "auto");

        let legacy_json = r#"{
            "target": "zh",
            "popup_enabled": true,
            "window_width": 920,
            "window_height": 540,
            "window_x": null,
            "window_y": null,
            "maximized": false,
            "history_enabled": true,
            "cache_enabled": true,
            "idle_minutes": 10,
            "ocr_layout": "auto",
            "ocr_engine": "auto",
            "tone": "standard"
        }"#;
        let parsed: Preferences = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.proxy_mode, "auto");

        let tmp = std::env::temp_dir().join(format!(
            "bf-pref-proxy-{}.json",
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let pref = Preferences {
            proxy_mode: "direct".into(),
            ..Default::default()
        };
        save_preferences(&pref, Some(&tmp)).unwrap();
        let loaded = load_preferences(Some(&tmp));
        assert_eq!(loaded.proxy_mode, "direct");

        // Invalid proxy_mode falls back safely to "auto"
        fs::write(&tmp, r#"{"proxy_mode":"bogus","target":"not-a-lang"}"#).unwrap();
        let invalid_loaded = load_preferences(Some(&tmp));
        assert_eq!(invalid_loaded.proxy_mode, "auto");
        assert_eq!(invalid_loaded.target, "auto");
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn model_profiles_preserves_profile_and_dpapi_key_when_prompt_template_invalid() {
        let dir = std::env::temp_dir().join(format!(
            "bf-prof-corrupt-tpl-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("model-profiles.json");

        let store = ModelProfilesStore::new(
            ModelSettings::default(),
            "auto".into(),
            Some(dir.clone()),
            Some(path.clone()),
        );
        let cloud_settings = ModelSettings {
            model_path: None,
            prompt_template: Some("Translate {text} into {target_language}.".into()),
            backend: "cloud".into(),
            cloud: CloudSettings {
                base_url: "https://api.example.com/v1".into(),
                model: "gpt-4o-mini".into(),
                api_key: "sk-preserve-me-123".into(),
                credential_unavailable: false,
                protected_key: String::new(),
                suppress_thinking: true,
            },
        };
        store.commit(cloud_settings, "auto", Some("云端主力")).unwrap();

        // Corrupt only prompt_template on disk (missing {text} placeholder)
        let mut doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for p in doc["profiles"].as_array_mut().unwrap() {
            if p["name"].as_str() == Some("云端主力") {
                p["prompt_template"] = serde_json::json!("Broken template without placeholders");
            }
        }
        fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();

        // Reloading must KEEP the profile and its DPAPI API key, clearing only prompt_template to None
        let reloaded = ModelProfilesStore::new(
            ModelSettings::default(),
            "auto".into(),
            Some(dir.clone()),
            Some(path.clone()),
        );
        let prof = reloaded
            .get("云端主力")
            .expect("profile must not be dropped on invalid prompt_template");
        assert_eq!(prof.settings.prompt_template, None);
        assert_eq!(prof.settings.backend, "cloud");
        assert_eq!(prof.settings.cloud.api_key, "sk-preserve-me-123");
        assert!(!prof.settings.cloud.credential_unavailable);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preferences_uia_clipboard_and_drag_ocr_flags_default_safely_and_roundtrip() {
        let legacy: Preferences = serde_json::from_str(
            r#"{"target":"auto","popup_enabled":true,"window_width":920,"window_height":540,"window_x":null,"window_y":null,"maximized":false,"history_enabled":true,"cache_enabled":true,"idle_minutes":10,"ocr_layout":"auto","ocr_engine":"auto","tone":"standard"}"#,
        )
        .unwrap();
        assert!(!legacy.uia_clipboard_fallback);
        assert!(legacy.drag_ocr_badge_enabled);

        let tmp = std::env::temp_dir().join(format!(
            "bf-pref-uia-ocr-{}.json",
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let pref = Preferences {
            uia_clipboard_fallback: true,
            drag_ocr_badge_enabled: false,
            ..Default::default()
        };
        save_preferences(&pref, Some(&tmp)).unwrap();
        let loaded = load_preferences(Some(&tmp));
        assert!(loaded.uia_clipboard_fallback);
        assert!(!loaded.drag_ocr_badge_enabled);
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn cloud_settings_suppress_thinking_defaults_true_for_legacy_json_and_roundtrips() {
        let legacy_val = serde_json::json!({
            "base_url": "https://api.openai.com/v1",
            "model": "qwen3-8b"
        });
        let legacy = read_cloud_json(Some(&legacy_val));
        assert!(legacy.suppress_thinking);

        let custom = CloudSettings {
            base_url: "https://api.openai.com/v1".into(),
            model: "qwen3-8b".into(),
            suppress_thinking: false,
            ..Default::default()
        };
        let ser = serialize_cloud_json(&custom, true).unwrap();
        let reloaded = read_cloud_json(Some(&ser));
        assert!(!reloaded.suppress_thinking);
    }

    #[test]
    fn fifty_cloud_profiles_and_preferences_reuse_dpapi_ciphertext_without_reencrypting() {
        let dir = std::env::temp_dir().join(format!(
            "bf-dpapi-reuse-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("model-profiles.json");
        let salt = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);

        let store = ModelProfilesStore::new(
            ModelSettings::default(),
            "auto".into(),
            Some(dir.clone()),
            Some(path.clone()),
        );

        // Create 50 cloud profiles (MAX_PROFILES) with distinct origins & API keys
        TEST_DPAPI_PROTECT_CALLS.with(|c| c.set(0));
        for i in 0..MAX_PROFILES {
            let name = if i == 0 {
                "默认配置".to_string()
            } else {
                format!("云端配置-{i:02}")
            };
            let settings = ModelSettings {
                model_path: None,
                prompt_template: None,
                backend: "cloud".into(),
                cloud: CloudSettings {
                    base_url: format!("https://p{i}.example.com/v1"),
                    model: format!("model-{i}"),
                    api_key: format!("sk-key-{salt}-{i}"),
                    credential_unavailable: false,
                    protected_key: String::new(),
                    suppress_thinking: true,
                },
            };
            store.commit(settings, "auto", Some(&name)).unwrap();
        }
        // Even across 50 incremental commits (1+2+...+50 = 1,275 profile serializations),
        // protect_dpapi must only have been called once per unique profile (50 total, NOT 1,275!).
        let init_calls = TEST_DPAPI_PROTECT_CALLS.with(|c| c.get());
        assert_eq!(
            init_calls, MAX_PROFILES,
            "expected exactly 1 DPAPI encrypt per new profile across 50 commits, got {init_calls}"
        );

        // Reload fresh from disk (cold store) -> read_cloud_json must retain `protected_key`
        let reloaded = ModelProfilesStore::new(
            ModelSettings::default(),
            "auto".into(),
            Some(dir.clone()),
            Some(path.clone()),
        );
        assert_eq!(reloaded.names().len(), MAX_PROFILES);
        assert!(!reloaded.current().settings.cloud.protected_key.is_empty());

        // Switching active profile & renaming with 50 profiles must execute ZERO protect_dpapi calls!
        TEST_DPAPI_PROTECT_CALLS.with(|c| c.set(0));
        let p10 = reloaded.get("云端配置-10").unwrap();
        reloaded
            .commit(p10.settings.clone(), &p10.inference_device, Some(&p10.name))
            .unwrap();
        reloaded.rename("云端配置-10-改名").unwrap();
        assert_eq!(
            TEST_DPAPI_PROTECT_CALLS.with(|c| c.get()),
            0,
            "switching/renaming across 50 unchanged cloud profiles must invoke protect_dpapi 0 times"
        );

        // Modifying ONLY 1 profile's api_key invokes protect_dpapi exactly ONCE
        TEST_DPAPI_PROTECT_CALLS.with(|c| c.set(0));
        let mut p10_new_key = reloaded.current();
        p10_new_key.settings.cloud.api_key = format!("sk-rotated-{salt}");
        reloaded
            .commit(
                p10_new_key.settings.clone(),
                &p10_new_key.inference_device,
                None,
            )
            .unwrap();
        assert_eq!(TEST_DPAPI_PROTECT_CALLS.with(|c| c.get()), 1);

        // Modifying ONLY 1 profile's base_url origin (keeping same api_key & old protected_key)
        // MUST re-encrypt ONCE under the new origin's entropy!
        TEST_DPAPI_PROTECT_CALLS.with(|c| c.set(0));
        let mut p10_new_origin = reloaded.current();
        p10_new_origin.settings.cloud.base_url = "https://new-origin.example.com/v1".into();
        reloaded
            .commit(
                p10_new_origin.settings.clone(),
                &p10_new_origin.inference_device,
                None,
            )
            .unwrap();
        assert_eq!(TEST_DPAPI_PROTECT_CALLS.with(|c| c.get()), 1);

        // Verify disk reload decrypts cleanly under the new origin
        let verified = ModelProfilesStore::new(
            ModelSettings::default(),
            "auto".into(),
            Some(dir.clone()),
            Some(path.clone()),
        );
        assert_eq!(
            verified.current().settings.cloud.base_url,
            "https://new-origin.example.com/v1"
        );
        assert_eq!(
            verified.current().settings.cloud.api_key,
            format!("sk-rotated-{salt}")
        );

        // Preferences speech_cloud_api_key DPAPI reuse
        let pref_path = dir.join("preferences.json");
        TEST_DPAPI_PROTECT_CALLS.with(|c| c.set(0));
        let mut pref = Preferences {
            speech_cloud_api_key: format!("sk-tts-{salt}"),
            ..Default::default()
        };
        save_preferences(&pref, Some(&pref_path)).unwrap();
        assert_eq!(TEST_DPAPI_PROTECT_CALLS.with(|c| c.get()), 1);

        // Saving Preferences 10 times without changing speech key must do 0 DPAPI encrypts
        TEST_DPAPI_PROTECT_CALLS.with(|c| c.set(0));
        for w in 0..10 {
            pref.window_width = 920 + w;
            save_preferences(&pref, Some(&pref_path)).unwrap();
        }
        let loaded_pref = load_preferences(Some(&pref_path));
        save_preferences(&loaded_pref, Some(&pref_path)).unwrap();
        assert_eq!(TEST_DPAPI_PROTECT_CALLS.with(|c| c.get()), 0);
        assert_eq!(loaded_pref.speech_cloud_api_key, format!("sk-tts-{salt}"));

        // Changing speech key re-encrypts exactly once
        TEST_DPAPI_PROTECT_CALLS.with(|c| c.set(0));
        let mut updated_pref = loaded_pref;
        updated_pref.speech_cloud_api_key = format!("sk-tts-new-{salt}");
        save_preferences(&updated_pref, Some(&pref_path)).unwrap();
        assert_eq!(TEST_DPAPI_PROTECT_CALLS.with(|c| c.get()), 1);
        assert_eq!(
            load_preferences(Some(&pref_path)).speech_cloud_api_key,
            format!("sk-tts-new-{salt}")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_and_legacy_preferences_and_display_settings_sanitize_every_field_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "bf-pref-malformed-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let pref_path = dir.join("preferences.json");
        let disp_path = dir.join("display-settings.json");

        // 1. Wrong JSON types (objects/arrays/strings on bool/int/float fields) must NOT fail
        //    deserialization and must preserve true/10/0.92/0.94 defaults while keeping valid siblings.
        fs::write(
            &pref_path,
            r#"{
                "target": "ja",
                "popup_enabled": {"nested": [1, 2, 3]},
                "history_enabled": "yes",
                "cache_enabled": 123,
                "auto_check_updates": null,
                "markdown_render_enabled": [],
                "auto_preview_formula": "true",
                "tm_enabled": 0,
                "quick_bar_enabled": "off",
                "drag_ocr_badge_enabled": {},
                "idle_minutes": "never",
                "window_width": 999999999999999,
                "window_height": 120,
                "window_x": -500000,
                "window_y": 240,
                "tray_left_click": "open_main",
                "tray_middle_click": "open_main",
                "recent_target_languages": ["en", 42, null, "zh", "en", "bogus"],
                "quick_bar_ratio_x": "not-a-float",
                "quick_bar_ratio_y": 0.0,
                "update_mirror": "http://insecure.mirror/"
            }"#,
        )
        .unwrap();
        let p = load_preferences(Some(&pref_path));
        assert_eq!(p.target, "ja");
        assert!(p.popup_enabled);
        assert!(p.history_enabled);
        assert!(p.cache_enabled);
        assert!(p.auto_check_updates);
        assert!(p.markdown_render_enabled);
        assert!(p.auto_preview_formula);
        assert!(p.tm_enabled);
        assert!(p.quick_bar_enabled);
        assert!(p.drag_ocr_badge_enabled);
        assert_eq!(p.idle_minutes, 10);
        assert_eq!(p.window_width, 920);
        assert_eq!(p.window_height, 540);
        assert_eq!(p.window_x, None);
        assert_eq!(p.window_y, Some(240));
        assert_eq!(p.tray_left_click, "open");
        assert_eq!(p.tray_middle_click, "open");
        assert_eq!(p.recent_target_languages, vec!["en", "zh"]);
        assert!((p.quick_bar_ratio_x - 0.92).abs() < 1e-6);
        assert!((p.quick_bar_ratio_y - 0.0).abs() < 1e-6);
        assert_eq!(p.update_mirror, "");

        // Valid `idle_minutes = 0` must NOT be clobbered to 10.
        fs::write(&pref_path, r#"{"idle_minutes": 0, "quick_bar_ratio_x": 0.0}"#).unwrap();
        let p_zero = load_preferences(Some(&pref_path));
        assert_eq!(p_zero.idle_minutes, 0);
        assert!((p_zero.quick_bar_ratio_x - 0.0).abs() < 1e-6);

        // Non-object top-level JSON (`[...]`) safely falls back to defaults.
        fs::write(&pref_path, r#"["zh", false, 800]"#).unwrap();
        assert_eq!(load_preferences(Some(&pref_path)), Preferences::default());

        // Legacy DisplaySettings `paragraph_gap` alias & malformed field types sanitize cleanly.
        fs::write(
            &disp_path,
            r#"{"font_family": "  Microsoft YaHei  ", "font_size": "huge", "button_size": 99, "paragraph_gap": 10}"#,
        )
        .unwrap();
        let d = load_display_settings(Some(&disp_path));
        assert_eq!(d.font_family, "Microsoft YaHei");
        assert_eq!(d.font_size, 12);
        assert_eq!(d.button_size, "medium");
        assert_eq!(d.spacing, 10);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_persister_coalesces_rapid_debounced_writes_and_flushes_synchronously() {
        let dir = std::env::temp_dir().join(format!(
            "bf-persister-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let pref_path = dir.join("preferences.json");

        let persister = ConfigPersister::with_debounce(Duration::from_millis(180));
        assert_eq!(persister.write_count(), 0);
        // No-op flush when idle spawns nothing and writes nothing.
        persister.flush();
        assert_eq!(persister.write_count(), 0);

        // Enqueue 20 rapid updates to the same path inside the debounce window.
        for i in 0..20i32 {
            let pref = Preferences {
                window_width: 800 + i,
                tone: if i == 19 {
                    "academic".into()
                } else {
                    "standard".into()
                },
                ..Default::default()
            };
            persister
                .save_preferences_debounced(&pref, Some(&pref_path))
                .unwrap();
        }

        // Synchronous shutdown flush must immediately write the final (20th) snapshot once.
        persister.flush();
        assert_eq!(
            persister.write_count(),
            1,
            "20 rapid updates before flush must coalesce into a single disk write"
        );
        let loaded = load_preferences(Some(&pref_path));
        assert_eq!(loaded.window_width, 819);
        assert_eq!(loaded.tone, "academic");

        drop(persister);
        let _ = fs::remove_dir_all(&dir);
    }
}
