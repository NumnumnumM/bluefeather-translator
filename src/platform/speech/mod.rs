//! Multi-engine neural + local text-to-speech subsystem for Bluefeather Translator.
//!
//! Architecture:
//! - [`preprocess`]: Cleans Markdown/URLs/code/dense LaTeX, merges OCR soft line wraps,
//!   detects 13+ spoken languages, and plans natural sentence/clause segments with breath pauses.
//! - [`edge_tts`]: Default free Microsoft Edge Neural TTS over native WinHTTP WebSockets
//!   (v2 `Sec-MS-GEC` with automatic clock-skew correction, zero external crates).
//! - [`cloud_tts`]: Custom OpenAI-compatible `/v1/audio/speech` client over WinHTTP.
//! - [`audio_player`]: Native Windows Media Foundation in-memory MP3/WAV/AAC/FLAC decoder
//!   and `<10ms`-cancellable double-buffered `waveOut` audio playback.
//! - [`local_sapi`]: Enhanced offline Windows OneCore (`Yaoyao`/`Kangkang`/Win11 Natural) +
//!   SAPI5 (`Huihui`/`Zira`) SSML engine, also serving as automatic zero-error fallback when
//!   Edge Neural TTS is unreachable.

pub mod audio_player;
pub mod cloud_tts;
pub mod edge_tts;
pub mod local_sapi;
pub mod preprocess;

pub use edge_tts::{is_edge_offline_circuit_open, reset_edge_offline_breaker};
pub use preprocess::detect_speech_lang;

use crate::core::cancel::CancelToken;
use crate::platform::winhttp::ProxyMode;
use audio_player::{DecodedPcm, StreamingMp3Decoder, WaveOutStream};
use cloud_tts::CloudAudioFormat;
use local_sapi::LocalSapiSession;
use preprocess::{plan_speech_segments, SpeechSegment};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

/// Supported UI speech rate options `(code, display_label)`.
pub const SPEECH_RATES: &[(&str, &str)] = &[
    ("0.8x", "0.8× 较慢"),
    ("1.0x", "1.0× 标准"),
    ("1.25x", "1.25× 较快"),
    ("1.5x", "1.5× 快速"),
];

/// Supported TTS engines `(code, display_label)`.
pub const SPEECH_ENGINES: &[(&str, &str)] = &[
    ("edge", "Edge 神经语音"),
    ("cloud", "自定义云端"),
    ("local", "系统本地"),
];

/// Live-verified Microsoft Edge Chinese Neural voices `(short_name, display_label)`.
pub const EDGE_ZH_VOICES: &[(&str, &str)] = &[
    ("zh-CN-XiaoxiaoNeural", "晓晓 · 温暖自然女声"),
    ("zh-CN-YunxiNeural", "云希 · 清朗自然男声"),
    ("zh-CN-YunyangNeural", "云扬 · 沉稳播音男声"),
    ("zh-CN-XiaoyiNeural", "晓伊 · 轻快活泼女声"),
    ("zh-CN-YunjianNeural", "云健 · 浑厚磁性男声"),
    ("zh-TW-HsiaoChenNeural", "曉臻 · 台湾温和女声"),
    ("zh-HK-HiuMaanNeural", "曉曼 · 粤语自然女声"),
];

/// Live-verified Microsoft Edge English & Multilingual Neural voices `(short_name, display_label)`.
pub const EDGE_EN_VOICES: &[(&str, &str)] = &[
    ("en-US-AvaMultilingualNeural", "Ava · 美式自然多语女声"),
    ("en-US-EmmaMultilingualNeural", "Emma · 美式温和多语女声"),
    ("en-US-AndrewMultilingualNeural", "Andrew · 美式醇厚多语男声"),
    ("en-US-AriaNeural", "Aria · 美式清亮女声"),
    ("en-US-GuyNeural", "Guy · 美式稳重男声"),
    ("en-GB-HollieNeural", "Hollie · 英式自然女声"),
    ("en-GB-OliverNeural", "Oliver · 英式绅士男声"),
];

pub const DEFAULT_SPEECH_ENGINE: &str = "edge";
pub const DEFAULT_EDGE_ZH_VOICE: &str = "zh-CN-XiaoxiaoNeural";
pub const DEFAULT_EDGE_EN_VOICE: &str = "en-US-AvaMultilingualNeural";
pub const DEFAULT_CLOUD_TTS_MODEL: &str = "gpt-4o-mini-tts";
pub const DEFAULT_CLOUD_TTS_VOICE: &str = "alloy";
pub const EDGE_FALLBACK_LOCAL_NOTICE: &str = "在线神经语音暂不可用，已自动使用本地语音朗读";

/// Runtime speech engine & voice configuration pushed from `Preferences`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechConfig {
    /// `"edge"` | `"cloud"` | `"local"`
    pub engine: String,
    /// `"0.8x"` | `"1.0x"` | `"1.25x"` | `"1.5x"`
    pub rate_code: String,
    /// Edge neural voice ShortName for Chinese segments
    pub zh_voice: String,
    /// Edge neural voice ShortName for English / fallback segments
    pub en_voice: String,
    /// OpenAI-compatible Cloud TTS base URL (already resolved with active cloud profile fallback)
    pub cloud_base_url: String,
    /// OpenAI-compatible Cloud TTS Bearer key
    pub cloud_api_key: String,
    /// OpenAI-compatible Cloud TTS model name (e.g. `"gpt-4o-mini-tts"`)
    pub cloud_model: String,
    /// OpenAI-compatible Cloud TTS voice name (e.g. `"alloy"`, `"nova"`)
    pub cloud_voice: String,
    /// Proxy policy inherited from `Preferences::proxy_mode`
    pub proxy_mode: ProxyMode,
}

impl Default for SpeechConfig {
    fn default() -> Self {
        Self {
            engine: DEFAULT_SPEECH_ENGINE.to_string(),
            rate_code: "1.0x".to_string(),
            zh_voice: DEFAULT_EDGE_ZH_VOICE.to_string(),
            en_voice: DEFAULT_EDGE_EN_VOICE.to_string(),
            cloud_base_url: String::new(),
            cloud_api_key: String::new(),
            cloud_model: DEFAULT_CLOUD_TTS_MODEL.to_string(),
            cloud_voice: DEFAULT_CLOUD_TTS_VOICE.to_string(),
            proxy_mode: ProxyMode::Auto,
        }
    }
}

/// Map a UI speech rate code (`"0.8x"`, `"1.0x"`, `"1.25x"`, `"1.5x"`) to a SAPI5
/// `ISpVoice::SetRate` value in `[-10, 10]`.
pub fn rate_code_to_sapi(rate: &str) -> i32 {
    match rate.trim().to_ascii_lowercase().as_str() {
        "0.8x" => -2,
        "1.0x" => 0,
        "1.25x" => 2,
        "1.5x" => 4,
        _ => 0,
    }
}

/// Choose the live-verified Microsoft Edge Neural voice ShortName for a detected segment language.
pub fn select_edge_voice_for_lang<'a>(lang: &str, zh_voice: &'a str, en_voice: &'a str) -> &'a str {
    match lang {
        "zh" => {
            if zh_voice.trim().is_empty() {
                DEFAULT_EDGE_ZH_VOICE
            } else {
                zh_voice
            }
        }
        "ja" => "ja-JP-NanamiNeural",
        "ko" => "ko-KR-SunHiNeural",
        "es" => "es-ES-ElviraNeural",
        "fr" => "fr-FR-YvetteNeural",
        "de" => "de-DE-TanjaNeural",
        "ru" => "ru-RU-SvetlanaNeural",
        "it" => "it-IT-IsabellaNeural",
        "pt" => "pt-BR-FranciscaNeural",
        "ar" => "ar-SA-ZariyahNeural",
        "th" => "th-TH-PremwadeeNeural",
        "vi" => "vi-VN-HoaiMyNeural",
        _ => {
            if en_voice.trim().is_empty() {
                DEFAULT_EDGE_EN_VOICE
            } else {
                en_voice
            }
        }
    }
}

/// Look up the short display label for a voice ShortName.
pub fn voice_display_label<'a>(voices: &'a [(&'a str, &'a str)], id: &'a str) -> &'a str {
    voices
        .iter()
        .find(|(v, _)| v.eq_ignore_ascii_case(id))
        .map(|(_, label)| *label)
        .unwrap_or(id)
}

/// Per-job thread-safe cancellation signal combining [`CancelToken`] (`<0.05ms` synchronous
/// abort hooks for Edge WebSocket & Cloud WinHTTP handles), an `AtomicBool` flag, and a
/// manual-reset Win32 event `HANDLE` so `WaveOutStream` and SAPI5 wake in `<1ms`.
struct CancelSignal {
    token: CancelToken,
    flag: Arc<AtomicBool>,
    event: HANDLE,
}

unsafe impl Send for CancelSignal {}
unsafe impl Sync for CancelSignal {}

impl CancelSignal {
    fn new() -> Self {
        let event = unsafe { CreateEventW(None, true, false, None) }.unwrap_or(HANDLE::default());
        Self {
            token: CancelToken::new(),
            flag: Arc::new(AtomicBool::new(false)),
            event,
        }
    }

    fn trigger(&self) {
        self.flag.store(true, Ordering::Release);
        self.token.cancel();
        if !self.event.is_invalid() && !self.event.0.is_null() {
            unsafe {
                let _ = SetEvent(self.event);
            }
        }
    }

    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire) || self.token.is_cancelled()
    }
}

impl Drop for CancelSignal {
    fn drop(&mut self) {
        if !self.event.is_invalid() && !self.event.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.event);
            }
        }
    }
}

enum SpeechCmd {
    Speak {
        gen_id: u64,
        text: String,
        config: Box<SpeechConfig>,
        cancel: Arc<CancelSignal>,
    },
    Shutdown,
}

type ErrorCallback = Box<dyn Fn(String) + Send + 'static>;
type FinishedCallback = Box<dyn Fn() + Send + 'static>;
type NoticeCallback = Box<dyn Fn(String) + Send + 'static>;

struct SpeechWorker {
    tx: mpsc::Sender<SpeechCmd>,
    handle: Option<JoinHandle<()>>,
}

struct SpeechState {
    worker: Option<SpeechWorker>,
    callbacks: Option<(ErrorCallback, FinishedCallback, NoticeCallback)>,
    config: SpeechConfig,
    active_cancel: Option<Arc<CancelSignal>>,
}

enum PipelineItem {
    CachedAudio {
        pcm: Arc<DecodedPcm>,
        pause_after_ms: u32,
    },
    PcmChunk {
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        data: Vec<u8>,
    },
    SegmentPause {
        pause_after_ms: u32,
    },
    Error {
        seg_idx: usize,
        message: String,
    },
}

const PCM_CACHE_MAX_ENTRIES: usize = 32;
const PCM_CACHE_MAX_BYTES: usize = 12 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PcmCacheKey {
    engine: String,
    voice: String,
    rate_code: String,
    text: String,
}

#[derive(Default)]
struct PcmLruCache {
    entries: VecDeque<(PcmCacheKey, Arc<DecodedPcm>)>,
    total_bytes: usize,
}

impl PcmLruCache {
    fn get(&mut self, key: &PcmCacheKey) -> Option<Arc<DecodedPcm>> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(pos)?;
        let pcm = Arc::clone(&entry.1);
        self.entries.push_back(entry);
        Some(pcm)
    }

    fn insert(&mut self, key: PcmCacheKey, pcm: Arc<DecodedPcm>) {
        let bytes = pcm.data.len();
        if bytes > PCM_CACHE_MAX_BYTES / 2 {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            if let Some((_, old)) = self.entries.remove(pos) {
                self.total_bytes = self.total_bytes.saturating_sub(old.data.len());
            }
        }
        while self.entries.len() >= PCM_CACHE_MAX_ENTRIES
            || self.total_bytes.saturating_add(bytes) > PCM_CACHE_MAX_BYTES
        {
            if let Some((_, evicted)) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.data.len());
            } else {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.push_back((key, pcm));
    }
}

static PCM_CACHE: Mutex<Option<PcmLruCache>> = Mutex::new(None);

fn pcm_cache_get(key: &PcmCacheKey) -> Option<Arc<DecodedPcm>> {
    let mut g = PCM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    g.as_mut()?.get(key)
}

fn pcm_cache_put(key: PcmCacheKey, pcm: Arc<DecodedPcm>) {
    let mut g = PCM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(PcmLruCache::default).insert(key, pcm);
}

fn synthesize_and_play_pipelined(
    segments: &[SpeechSegment],
    config: &SpeechConfig,
    cancel: &Arc<CancelSignal>,
    local_sapi: &mut LocalSapiSession,
    on_notice: &NoticeCallback,
) -> Result<(), String> {
    let is_cloud = config.engine.eq_ignore_ascii_case("cloud");

    // Fast path when Edge TTS is in its 60s offline circuit-breaker window and the leading
    // segment is not already cached in PCM_CACHE: skip spawning a prefetch thread and fall
    // back to local OneCore/SAPI5 immediately (<1ms).
    if !is_cloud && edge_tts::is_edge_offline_circuit_open() {
        let first_cached = segments.first().is_some_and(|seg| {
            let voice = select_edge_voice_for_lang(seg.lang, &config.zh_voice, &config.en_voice);
            let key = PcmCacheKey {
                engine: "edge".into(),
                voice: voice.to_string(),
                rate_code: config.rate_code.clone(),
                text: seg.text.clone(),
            };
            pcm_cache_get(&key).is_some()
        });
        if !first_cached {
            on_notice(EDGE_FALLBACK_LOCAL_NOTICE.to_string());
            return local_sapi.speak_segments(
                segments,
                rate_code_to_sapi(&config.rate_code),
                &cancel.flag,
                cancel.event,
            );
        }
    }

    let seg_owned: Vec<SpeechSegment> = segments.to_vec();
    let cfg_owned = config.clone();
    let cancel_prod = Arc::clone(cancel);

    // Bounded 24-slot chunk channel (~1.4s of 60ms streaming PCM frames) keeps decoding/network
    // ahead of playback while streaming the very first frame immediately into `WaveOutStream`.
    let (tx, rx) = mpsc::sync_channel::<PipelineItem>(24);

    let producer = thread::Builder::new()
        .name("tts-prefetch".into())
        .spawn(move || {
            for (seg_idx, seg) in seg_owned.iter().enumerate() {
                if cancel_prod.is_cancelled() {
                    return;
                }
                let voice_key = if is_cloud {
                    format!(
                        "{}|{}|{}",
                        cfg_owned.cloud_base_url, cfg_owned.cloud_model, cfg_owned.cloud_voice
                    )
                } else {
                    select_edge_voice_for_lang(seg.lang, &cfg_owned.zh_voice, &cfg_owned.en_voice)
                        .to_string()
                };
                let cache_key = PcmCacheKey {
                    engine: if is_cloud { "cloud".into() } else { "edge".into() },
                    voice: voice_key.clone(),
                    rate_code: cfg_owned.rate_code.clone(),
                    text: seg.text.clone(),
                };

                // <5ms instant playback when re-speaking recent text/words!
                if let Some(cached_pcm) = pcm_cache_get(&cache_key) {
                    if tx
                        .send(PipelineItem::CachedAudio {
                            pcm: cached_pcm,
                            pause_after_ms: seg.pause_after_ms,
                        })
                        .is_err()
                    {
                        return;
                    }
                    continue;
                }

                let mut cache_accum = Vec::<u8>::with_capacity(32 * 1024);
                let mut cache_fmt: Option<(u32, u16, u16)> = None;
                let mut stream_res: Result<(), String> = Ok(());

                let mut emit_pcm = |sr: u32, ch: u16, bps: u16, pcm: &[u8]| -> Result<(), String> {
                    if cancel_prod.is_cancelled() {
                        return Err("cancelled".into());
                    }
                    if pcm.is_empty() {
                        return Ok(());
                    }
                    cache_fmt = Some((sr, ch, bps));
                    if cache_accum.len() + pcm.len() <= PCM_CACHE_MAX_BYTES / 2 {
                        cache_accum.extend_from_slice(pcm);
                    }
                    tx.send(PipelineItem::PcmChunk {
                        sample_rate: sr,
                        channels: ch,
                        bits_per_sample: bps,
                        data: pcm.to_vec(),
                    })
                    .map_err(|_| "cancelled".to_string())
                };

                if is_cloud {
                    let mut mp3_dec: Option<StreamingMp3Decoder> = None;
                    let cloud_res = cloud_tts::synthesize_cloud_streaming(
                        &cfg_owned.cloud_base_url,
                        &cfg_owned.cloud_api_key,
                        &cfg_owned.cloud_model,
                        &cfg_owned.cloud_voice,
                        &seg.text,
                        &cfg_owned.rate_code,
                        cfg_owned.proxy_mode,
                        &cancel_prod.token,
                        |fmt, chunk| match fmt {
                            CloudAudioFormat::Pcm24kMono16 => emit_pcm(24_000, 1, 16, chunk),
                            CloudAudioFormat::Compressed => {
                                let dec = mp3_dec.get_or_insert_with(StreamingMp3Decoder::new);
                                dec.push_chunk(chunk, &mut emit_pcm)
                            }
                        },
                    );
                    match cloud_res {
                        Ok(CloudAudioFormat::Pcm24kMono16) => {}
                        Ok(CloudAudioFormat::Compressed) => {
                            if let Some(ref mut dec) = mp3_dec {
                                stream_res = dec.finish(&mut emit_pcm);
                            }
                        }
                        Err(e) => stream_res = Err(e),
                    }
                } else {
                    let mut mp3_dec = StreamingMp3Decoder::new();
                    let edge_res = edge_tts::synthesize_edge_mp3_streaming(
                        &seg.text,
                        &voice_key,
                        &cfg_owned.rate_code,
                        cfg_owned.proxy_mode,
                        &cancel_prod.token,
                        |mp3_chunk| mp3_dec.push_chunk(mp3_chunk, &mut emit_pcm),
                    );
                    match edge_res {
                        Ok(()) => {
                            stream_res = mp3_dec.finish(&mut emit_pcm);
                        }
                        Err(e) => stream_res = Err(e),
                    }
                }

                if cancel_prod.is_cancelled() {
                    return;
                }

                match stream_res {
                    Ok(()) => {
                        if let Some((sr, ch, bps)) = cache_fmt {
                            if !cache_accum.is_empty() {
                                pcm_cache_put(
                                    cache_key,
                                    Arc::new(DecodedPcm {
                                        sample_rate: sr,
                                        channels: ch,
                                        bits_per_sample: bps,
                                        data: cache_accum,
                                    }),
                                );
                            }
                        }
                        if seg.pause_after_ms > 0
                            && tx
                                .send(PipelineItem::SegmentPause {
                                    pause_after_ms: seg.pause_after_ms,
                                })
                                .is_err()
                        {
                            return;
                        }
                    }
                    Err(message) => {
                        if !cancel_prod.is_cancelled() && message != "cancelled" {
                            let _ = tx.send(PipelineItem::Error { seg_idx, message });
                        }
                        return;
                    }
                }
            }
        });

    let producer_handle = match producer {
        Ok(h) => h,
        Err(_) => {
            if !is_cloud {
                on_notice(EDGE_FALLBACK_LOCAL_NOTICE.to_string());
                return local_sapi.speak_segments(
                    segments,
                    rate_code_to_sapi(&config.rate_code),
                    &cancel.flag,
                    cancel.event,
                );
            }
            return Err("无法启动语音合成线程。".into());
        }
    };

    let mut fallback_from: Option<usize> = None;
    let mut hard_error: Option<String> = None;
    // Single persistent HWAVEOUT stream reused across all sentences in this utterance.
    let mut wave_stream = WaveOutStream::new();

    for item in rx {
        if cancel.is_cancelled() {
            wave_stream.reset_and_clear();
            break;
        }
        match item {
            PipelineItem::CachedAudio {
                pcm,
                pause_after_ms,
            } => {
                if let Err(e) = wave_stream.write_pcm(
                    pcm.sample_rate,
                    pcm.channels,
                    pcm.bits_per_sample,
                    &pcm.data,
                    &cancel.flag,
                    cancel.event,
                ) {
                    hard_error = Some(e);
                    cancel.trigger();
                    break;
                }
                if pause_after_ms > 0 && !cancel.is_cancelled() {
                    if let Err(e) =
                        wave_stream.write_silence_ms(pause_after_ms, &cancel.flag, cancel.event)
                    {
                        hard_error = Some(e);
                        cancel.trigger();
                        break;
                    }
                }
            }
            PipelineItem::PcmChunk {
                sample_rate,
                channels,
                bits_per_sample,
                data,
            } => {
                if let Err(e) = wave_stream.write_pcm(
                    sample_rate,
                    channels,
                    bits_per_sample,
                    &data,
                    &cancel.flag,
                    cancel.event,
                ) {
                    hard_error = Some(e);
                    cancel.trigger();
                    break;
                }
            }
            PipelineItem::SegmentPause { pause_after_ms } => {
                if let Err(e) =
                    wave_stream.write_silence_ms(pause_after_ms, &cancel.flag, cancel.event)
                {
                    hard_error = Some(e);
                    cancel.trigger();
                    break;
                }
            }
            PipelineItem::Error { seg_idx, message } => {
                if !is_cloud {
                    // Edge Neural TTS offline/blocked -> seamless automatic fallback to local OneCore/SAPI5
                    fallback_from = Some(seg_idx);
                } else {
                    hard_error = Some(message);
                }
                break;
            }
        }
    }

    if !cancel.is_cancelled() && hard_error.is_none() {
        if let Err(e) = wave_stream.finish(&cancel.flag, cancel.event) {
            hard_error = Some(e);
        }
    } else {
        wave_stream.reset_and_clear();
    }
    drop(wave_stream);

    let _ = producer_handle.join();

    if cancel.is_cancelled() {
        return Ok(());
    }
    if let Some(err) = hard_error {
        return Err(err);
    }
    if let Some(start_idx) = fallback_from {
        if start_idx < segments.len() {
            on_notice(EDGE_FALLBACK_LOCAL_NOTICE.to_string());
            return local_sapi.speak_segments(
                &segments[start_idx..],
                rate_code_to_sapi(&config.rate_code),
                &cancel.flag,
                cancel.event,
            );
        }
    }
    Ok(())
}

fn spawn_speech_worker(
    speaking_bg: Arc<AtomicBool>,
    current_gen: Arc<AtomicU64>,
    on_error: ErrorCallback,
    on_finished: FinishedCallback,
    on_notice: NoticeCallback,
) -> Option<SpeechWorker> {
    let (tx, rx) = mpsc::channel::<SpeechCmd>();
    let handle = thread::Builder::new()
        .name("neural-speech".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            }
            let mut local_sapi = LocalSapiSession::new();

            while let Ok(cmd) = rx.recv() {
                match cmd {
                    SpeechCmd::Shutdown => {
                        local_sapi.purge();
                        speaking_bg.store(false, Ordering::Relaxed);
                        break;
                    }
                    SpeechCmd::Speak {
                        gen_id,
                        text,
                        config,
                        cancel,
                    } => {
                        // Skip superseded requests immediately
                        if gen_id != current_gen.load(Ordering::Acquire) || cancel.is_cancelled() {
                            continue;
                        }

                        let segments = plan_speech_segments(&text);
                        if segments.is_empty() {
                            if gen_id == current_gen.load(Ordering::Acquire)
                                && !cancel.is_cancelled()
                            {
                                speaking_bg.store(false, Ordering::Relaxed);
                                on_finished();
                            }
                            continue;
                        }

                        let res = if config.engine.eq_ignore_ascii_case("local") {
                            local_sapi.speak_segments(
                                &segments,
                                rate_code_to_sapi(&config.rate_code),
                                &cancel.flag,
                                cancel.event,
                            )
                        } else {
                            synthesize_and_play_pipelined(
                                &segments,
                                &config,
                                &cancel,
                                &mut local_sapi,
                                &on_notice,
                            )
                        };

                        let still_current = gen_id == current_gen.load(Ordering::Acquire)
                            && !cancel.is_cancelled();
                        if still_current {
                            speaking_bg.store(false, Ordering::Relaxed);
                            match res {
                                Ok(()) => on_finished(),
                                Err(msg) => {
                                    on_error(msg);
                                    on_finished();
                                }
                            }
                        }
                    }
                }
            }

            local_sapi.purge();
            drop(local_sapi);
            unsafe {
                CoUninitialize();
            }
        })
        .ok()?;
    Some(SpeechWorker {
        tx,
        handle: Some(handle),
    })
}

pub struct Speech {
    speaking: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    state: Mutex<SpeechState>,
}

impl Speech {
    pub fn new<F>(on_error: F) -> Self
    where
        F: Fn(String) + Send + 'static,
    {
        Self::new_with_callbacks(on_error, || {})
    }

    /// Create a lazily-initialized multi-engine speech controller.
    ///
    /// Zero background thread or COM apartment is created until the first non-empty
    /// [`Self::speak`] call, keeping cold startup lightweight.
    pub fn new_with_callbacks<F, G>(on_error: F, on_finished: G) -> Self
    where
        F: Fn(String) + Send + 'static,
        G: Fn() + Send + 'static,
    {
        Self::new_with_all_callbacks(on_error, on_finished, |_| {})
    }

    /// Create a lazily-initialized multi-engine speech controller with an additional non-blocking
    /// notice callback (e.g. when Edge online neural TTS gracefully falls back to local voice).
    pub fn new_with_all_callbacks<F, G, N>(on_error: F, on_finished: G, on_notice: N) -> Self
    where
        F: Fn(String) + Send + 'static,
        G: Fn() + Send + 'static,
        N: Fn(String) + Send + 'static,
    {
        Self {
            speaking: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            state: Mutex::new(SpeechState {
                worker: None,
                callbacks: Some((Box::new(on_error), Box::new(on_finished), Box::new(on_notice))),
                config: SpeechConfig::default(),
                active_cancel: None,
            }),
        }
    }

    /// Update only the speech rate code (`"0.8x"`, `"1.0x"`, `"1.25x"`, `"1.5x"`).
    pub fn set_rate(&self, rate_code: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.config.rate_code = rate_code.trim().to_string();
    }

    /// Update full engine/voice/cloud/proxy speech configuration (takes effect on next `speak`).
    /// Switching the speech engine or proxy mode also resets any open Edge offline breaker so
    /// network/proxy recovery takes effect immediately.
    pub fn set_config(&self, config: SpeechConfig) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let should_reset_breaker = !guard.config.engine.eq_ignore_ascii_case(&config.engine)
            || guard.config.proxy_mode != config.proxy_mode;
        guard.config = config;
        if should_reset_breaker {
            edge_tts::reset_edge_offline_breaker();
        }
    }

    /// Snapshot current `SpeechConfig`.
    pub fn config(&self) -> SpeechConfig {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .clone()
    }

    /// Proactively warm up the Edge Neural TTS WebSocket connection in the background
    /// (e.g. right as a translation finishes) so clicking「朗读」or「朗读原文」plays with
    /// minimal latency. No-op when using Cloud/Local engine or when already warm.
    pub fn prewarm(&self) {
        let (is_edge, proxy_mode) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.config.engine.eq_ignore_ascii_case("edge"),
                guard.config.proxy_mode,
            )
        };
        if is_edge {
            edge_tts::prewarm_edge_connection(proxy_mode);
        }
    }

    pub fn speak(&self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.worker.is_none() {
            let Some((on_error, on_finished, on_notice)) = guard.callbacks.take() else {
                return;
            };
            let Some(worker) = spawn_speech_worker(
                Arc::clone(&self.speaking),
                Arc::clone(&self.generation),
                on_error,
                on_finished,
                on_notice,
            ) else {
                return;
            };
            guard.worker = Some(worker);
        }

        // Immediately cancel any previous in-flight playback or network synthesis
        if let Some(prev) = guard.active_cancel.take() {
            prev.trigger();
        }
        let cancel = Arc::new(CancelSignal::new());
        guard.active_cancel = Some(Arc::clone(&cancel));
        let gen_id = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let config = guard.config.clone();

        self.speaking.store(true, Ordering::Relaxed);
        if let Some(ref worker) = guard.worker {
            let _ = worker.tx.send(SpeechCmd::Speak {
                gen_id,
                text: text.to_string(),
                config: Box::new(config),
                cancel,
            });
        }
    }

    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.speaking.store(false, Ordering::Relaxed);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.active_cancel.take() {
            prev.trigger();
        }
    }

    pub fn toggle(&self, text: &str) {
        if self.speaking.load(Ordering::Relaxed) {
            self.stop();
        } else {
            self.speak(text);
        }
    }

    #[cfg(test)]
    fn is_worker_spawned(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .worker
            .is_some()
    }
}

impl Drop for Speech {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let (worker, cancel) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (guard.worker.take(), guard.active_cancel.take())
        };
        if let Some(c) = cancel {
            c.trigger();
        }
        if let Some(mut w) = worker {
            let _ = w.tx.send(SpeechCmd::Shutdown);
            if let Some(h) = w.handle.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_worker_is_lazy_until_first_non_empty_speak() {
        let speech = Speech::new_with_callbacks(|_| {}, || {});
        assert!(!speech.is_worker_spawned());

        speech.set_rate("1.25x");
        assert_eq!(rate_code_to_sapi(&speech.config().rate_code), 2);
        assert!(!speech.is_worker_spawned());

        speech.stop();
        assert!(!speech.is_worker_spawned());

        speech.speak("   \t\n  ");
        assert!(!speech.is_worker_spawned());
        assert!(!speech.speaking.load(Ordering::Relaxed));

        drop(speech);
    }

    #[test]
    fn select_edge_voice_routes_multilingual_segments() {
        assert_eq!(
            select_edge_voice_for_lang("zh", "zh-CN-YunxiNeural", "en-US-AriaNeural"),
            "zh-CN-YunxiNeural"
        );
        assert_eq!(
            select_edge_voice_for_lang("en", "zh-CN-YunxiNeural", "en-US-AriaNeural"),
            "en-US-AriaNeural"
        );
        assert_eq!(
            select_edge_voice_for_lang("ja", "zh-CN-YunxiNeural", "en-US-AriaNeural"),
            "ja-JP-NanamiNeural"
        );
        assert_eq!(
            select_edge_voice_for_lang("es", "zh-CN-YunxiNeural", "en-US-AriaNeural"),
            "es-ES-ElviraNeural"
        );
        assert_eq!(
            select_edge_voice_for_lang("fr", "zh-CN-YunxiNeural", "en-US-AriaNeural"),
            "fr-FR-YvetteNeural"
        );
    }

    #[test]
    fn speech_set_config_resets_edge_offline_breaker_on_proxy_or_engine_change() {
        let _guard = edge_tts::BREAKER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let speech = Speech::new_with_callbacks(|_| {}, || {});

        // Changing only rate/voice preserves an open offline breaker.
        edge_tts::trip_edge_offline_breaker_for_test();
        assert!(is_edge_offline_circuit_open());
        speech.set_config(SpeechConfig {
            rate_code: "1.25x".into(),
            ..Default::default()
        });
        assert!(is_edge_offline_circuit_open());

        // Changing proxy mode resets the offline breaker so new proxy route is probed immediately.
        speech.set_config(SpeechConfig {
            proxy_mode: ProxyMode::Direct,
            ..Default::default()
        });
        assert!(!is_edge_offline_circuit_open());

        // Changing speech engine also resets the offline breaker.
        edge_tts::trip_edge_offline_breaker_for_test();
        assert!(is_edge_offline_circuit_open());
        speech.set_config(SpeechConfig {
            engine: "local".into(),
            proxy_mode: ProxyMode::Direct,
            ..Default::default()
        });
        assert!(!is_edge_offline_circuit_open());
    }
}
