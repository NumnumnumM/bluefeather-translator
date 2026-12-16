//! Zero-crate Windows audio decoder (fast-path PCM WAV + Media Foundation in-memory
//! MP3/AAC/FLAC/OGG decoder) and `<10ms`-cancellable double-buffered `waveOut` player.

use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader,
    waveOutWrite, CALLBACK_EVENT, HWAVEOUT, WAVEFORMATEX, WAVEHDR, WAVE_FORMAT_PCM, WAVE_MAPPER,
    WHDR_DONE,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFSample, MFCreateMFByteStreamOnStream, MFCreateMediaType,
    MFCreateSourceReaderFromByteStream, MFShutdown, MFStartup, MFAudioFormat_PCM,
    MFMediaType_Audio, MFSTARTUP_LITE, MF_BYTESTREAM_CONTENT_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    CreateEventW, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::Shell::SHCreateMemStream;

const MAX_DECODED_PCM_BYTES: usize = 64 * 1024 * 1024;
const MMSYSERR_NOERROR: u32 = 0;

/// Decoded uncompressed 16-bit signed linear PCM audio ready for `waveOut`.
#[derive(Debug, Clone)]
pub struct DecodedPcm {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub data: Vec<u8>,
}

/// Fast-path RIFF/WAVE uncompressed 16-bit PCM parser (zero COM/MF overhead for WAV).
pub fn parse_pcm_wav(bytes: &[u8]) -> Option<DecodedPcm> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut audio_format = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut pcm_data: Option<Vec<u8>> = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(chunk_size).min(bytes.len());

        if chunk_id == b"fmt " && data_end - data_start >= 16 {
            let f = &bytes[data_start..data_end];
            audio_format = u16::from_le_bytes([f[0], f[1]]);
            channels = u16::from_le_bytes([f[2], f[3]]);
            sample_rate = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
            bits_per_sample = u16::from_le_bytes([f[14], f[15]]);
        } else if chunk_id == b"data" && data_end > data_start {
            pcm_data = Some(bytes[data_start..data_end].to_vec());
            break;
        }

        pos = data_start.saturating_add(chunk_size + (chunk_size & 1));
    }

    if audio_format == 1
        && channels > 0
        && sample_rate > 0
        && bits_per_sample == 16
        && pcm_data.as_ref().is_some_and(|d| !d.is_empty())
    {
        Some(DecodedPcm {
            sample_rate,
            channels,
            bits_per_sample,
            data: pcm_data?,
        })
    } else {
        None
    }
}

fn sniff_audio_mime(bytes: &[u8]) -> &'static str {
    if bytes.len() >= 4 {
        if &bytes[0..4] == b"RIFF" {
            return "audio/wav";
        }
        if &bytes[0..4] == b"fLaC" {
            return "audio/flac";
        }
        if &bytes[0..4] == b"OggS" {
            return "audio/ogg";
        }
        if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
            return "audio/mp4";
        }
        if &bytes[0..3] == b"ID3" {
            return "audio/mpeg";
        }
        if bytes[0] == 0xFF && (bytes[1] & 0xF6) == 0xF0 {
            return "audio/aac";
        }
    }
    "audio/mpeg"
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Self {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_ok() {
                Self {
                    should_uninit: true,
                }
            } else {
                // If already initialized as STA on this thread (RPC_E_CHANGED_MODE), do not uninit.
                let hr2 = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                Self {
                    should_uninit: hr2.is_ok(),
                }
            }
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct MfGuard;

impl MfGuard {
    fn start() -> Result<Self, String> {
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE)
                .map_err(|e| format!("初始化 Windows Media Foundation 失败: {e}"))?;
        }
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Decode in-memory MP3, WAV, AAC, FLAC, or MP4 audio bytes into 16-bit linear PCM
/// using native Windows Media Foundation (with a zero-overhead fast path for PCM WAV).
pub fn decode_audio_to_pcm(audio_bytes: &[u8]) -> Result<DecodedPcm, String> {
    if audio_bytes.is_empty() {
        return Err("音频数据为空".into());
    }
    if let Some(wav) = parse_pcm_wav(audio_bytes) {
        return Ok(wav);
    }

    let _com = ComGuard::init();
    let _mf = MfGuard::start()?;

    unsafe {
        let istream = SHCreateMemStream(Some(audio_bytes))
            .ok_or_else(|| "无法创建内存音频流".to_string())?;
        let byte_stream = MFCreateMFByteStreamOnStream(&istream)
            .map_err(|e| format!("创建 Media Foundation 字节流失败: {e}"))?;

        if let Ok(attrs) = byte_stream.cast::<IMFAttributes>() {
            let mime = HSTRING::from(sniff_audio_mime(audio_bytes));
            let _ = attrs.SetString(&MF_BYTESTREAM_CONTENT_TYPE, &mime);
        }

        let reader = MFCreateSourceReaderFromByteStream(&byte_stream, None)
            .map_err(|e| format!("无法解析音频格式（Media Foundation）: {e}"))?;

        let all_streams = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
        let first_audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

        let _ = reader.SetStreamSelection(all_streams, false);
        reader
            .SetStreamSelection(first_audio, true)
            .map_err(|e| format!("无法选择音频轨道: {e}"))?;

        let out_type = MFCreateMediaType()
            .map_err(|e| format!("创建 PCM 媒体类型失败: {e}"))?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("设置音频主类型失败: {e}"))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(|e| format!("设置 PCM 子类型失败: {e}"))?;
        let _ = out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);

        reader
            .SetCurrentMediaType(first_audio, None, &out_type)
            .map_err(|e| format!("配置 PCM 解码器失败: {e}"))?;

        let actual_type = reader
            .GetCurrentMediaType(first_audio)
            .map_err(|e| format!("读取解码音频参数失败: {e}"))?;
        let sample_rate = actual_type
            .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
            .unwrap_or(24_000);
        let channels = actual_type
            .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
            .unwrap_or(1) as u16;
        let bits_per_sample = actual_type
            .GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE)
            .unwrap_or(16) as u16;

        let mut pcm = Vec::with_capacity(audio_bytes.len().saturating_mul(6).min(1024 * 1024));
        loop {
            let mut flags: u32 = 0;
            let mut sample: Option<IMFSample> = None;
            reader
                .ReadSample(
                    first_audio,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut sample),
                )
                .map_err(|e| format!("解码音频样本失败: {e}"))?;

            if let Some(s) = sample {
                if let Ok(buffer) = s.ConvertToContiguousBuffer() {
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut cur_len: u32 = 0;
                    if buffer.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() {
                        if !ptr.is_null() && cur_len > 0 {
                            let len = cur_len as usize;
                            if pcm.len() + len <= MAX_DECODED_PCM_BYTES {
                                pcm.extend_from_slice(std::slice::from_raw_parts(ptr, len));
                            }
                        }
                        let _ = buffer.Unlock();
                    }
                }
            }

            if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                break;
            }
        }

        if pcm.is_empty() {
            return Err("音频解码结果为空".into());
        }

        Ok(DecodedPcm {
            sample_rate,
            channels: channels.max(1),
            bits_per_sample,
            data: pcm,
        })
    }
}

struct OwnedEvent(HANDLE);

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct WaveOutGuard {
    hwo: HWAVEOUT,
}

impl Drop for WaveOutGuard {
    fn drop(&mut self) {
        if !self.hwo.is_invalid() && !self.hwo.0.is_null() {
            unsafe {
                let _ = waveOutReset(self.hwo);
                let _ = waveOutClose(self.hwo);
            }
        }
    }
}

struct WaveSlot {
    header: Box<WAVEHDR>,
    buffer: Vec<u8>,
    prepared: bool,
}

impl WaveSlot {
    fn new() -> Self {
        Self {
            header: Box::new(WAVEHDR::default()),
            buffer: Vec::new(),
            prepared: false,
        }
    }

    fn is_done(&self) -> bool {
        !self.prepared || (self.header.dwFlags & WHDR_DONE) != 0
    }

    unsafe fn unprepare(&mut self, hwo: HWAVEOUT) {
        if self.prepared {
            let _ = waveOutUnprepareHeader(
                hwo,
                &mut *self.header as *mut WAVEHDR,
                std::mem::size_of::<WAVEHDR>() as u32,
            );
            self.prepared = false;
        }
    }

    unsafe fn submit(&mut self, hwo: HWAVEOUT, chunk: &[u8]) -> Result<(), String> {
        self.unprepare(hwo);
        self.buffer.clear();
        self.buffer.extend_from_slice(chunk);
        *self.header = WAVEHDR {
            lpData: windows::core::PSTR(self.buffer.as_mut_ptr()),
            dwBufferLength: self.buffer.len() as u32,
            ..Default::default()
        };
        let hdr_size = std::mem::size_of::<WAVEHDR>() as u32;
        let rc = waveOutPrepareHeader(hwo, &mut *self.header as *mut WAVEHDR, hdr_size);
        if rc != MMSYSERR_NOERROR {
            return Err(format!("waveOutPrepareHeader 失败 (错误码 {rc})"));
        }
        self.prepared = true;
        let rc = waveOutWrite(hwo, &mut *self.header as *mut WAVEHDR, hdr_size);
        if rc != MMSYSERR_NOERROR {
            self.unprepare(hwo);
            return Err(format!("waveOutWrite 失败 (错误码 {rc})"));
        }
        Ok(())
    }
}

/// Play decoded 16-bit PCM smoothly via double-buffered `waveOut`, followed by a
/// natural `pause_after_ms` breath pause. Cancels in `<10ms` when `cancel` or
/// `cancel_event` is signaled.
pub fn play_pcm_cancellable(
    pcm: &DecodedPcm,
    pause_after_ms: u32,
    cancel: &AtomicBool,
    cancel_event: HANDLE,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) || pcm.data.is_empty() {
        return Ok(());
    }
    if pcm.channels == 0 || pcm.sample_rate == 0 || pcm.bits_per_sample == 0 {
        return Err("无效的 PCM 音频参数".into());
    }

    let block_align = pcm.channels.saturating_mul(pcm.bits_per_sample / 8).max(2);
    let avg_bytes_per_sec = pcm.sample_rate.saturating_mul(block_align as u32);

    let done_event_raw = unsafe { CreateEventW(None, false, false, None) }
        .map_err(|e| format!("创建音频同步事件失败: {e}"))?;
    let done_event = OwnedEvent(done_event_raw);

    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: pcm.channels,
        nSamplesPerSec: pcm.sample_rate,
        nAvgBytesPerSec: avg_bytes_per_sec,
        nBlockAlign: block_align,
        wBitsPerSample: pcm.bits_per_sample,
        cbSize: 0,
    };

    let mut hwo = HWAVEOUT(std::ptr::null_mut());
    let open_rc = unsafe {
        waveOutOpen(
            Some(&mut hwo),
            WAVE_MAPPER,
            &wfx,
            done_event.0 .0 as usize,
            0,
            CALLBACK_EVENT,
        )
    };
    if open_rc != MMSYSERR_NOERROR {
        return Err(format!("打开系统音频输出设备失败 (waveOut 错误码 {open_rc})"));
    }
    let guard = WaveOutGuard { hwo };

    // ~180ms chunks aligned to frame boundaries for gapless double-buffered playback
    let raw_chunk = ((avg_bytes_per_sec as usize) / 5).max(block_align as usize * 256);
    let chunk_size = (raw_chunk / block_align as usize).max(1) * (block_align as usize);

    let mut slots = [WaveSlot::new(), WaveSlot::new()];
    let mut offset = 0usize;
    let total = pcm.data.len();

    let wait_handles = [done_event.0, cancel_event];

    unsafe {
        // Prime both slots
        for slot in &mut slots {
            if offset >= total || cancel.load(Ordering::Relaxed) {
                break;
            }
            let end = (offset + chunk_size).min(total);
            if let Err(e) = slot.submit(guard.hwo, &pcm.data[offset..end]) {
                for s in &mut slots {
                    s.unprepare(guard.hwo);
                }
                return Err(e);
            }
            offset = end;
        }

        // Pump remaining chunks until both slots drain or cancel fires
        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = waveOutReset(guard.hwo);
                for s in &mut slots {
                    s.unprepare(guard.hwo);
                }
                return Ok(());
            }

            let mut any_active = false;
            for slot in &mut slots {
                if slot.is_done() {
                    slot.unprepare(guard.hwo);
                    if offset < total {
                        let end = (offset + chunk_size).min(total);
                        if let Err(e) = slot.submit(guard.hwo, &pcm.data[offset..end]) {
                            let _ = waveOutReset(guard.hwo);
                            for s in &mut slots {
                                s.unprepare(guard.hwo);
                            }
                            return Err(e);
                        }
                        offset = end;
                        any_active = true;
                    }
                } else {
                    any_active = true;
                }
            }

            if !any_active && offset >= total {
                break;
            }

            let waited = WaitForMultipleObjects(&wait_handles, false, 1_500);
            if waited.0 == WAIT_OBJECT_0.0 + 1 || cancel.load(Ordering::Relaxed) {
                let _ = waveOutReset(guard.hwo);
                for s in &mut slots {
                    s.unprepare(guard.hwo);
                }
                return Ok(());
            }
        }

        for s in &mut slots {
            s.unprepare(guard.hwo);
        }
    }

    drop(guard);

    if pause_after_ms > 0 && !cancel.load(Ordering::Relaxed) {
        unsafe {
            let _ = WaitForSingleObject(cancel_event, pause_after_ms);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_wav(sample_rate: u32, channels: u16, samples: &[i16]) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let byte_rate = sample_rate * (channels as u32) * 2;
        let block_align = channels * 2;
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for &s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn decode_audio_to_pcm_decodes_synthetic_wav() {
        let samples = vec![0i16, 1200, -1200, 2400, -2400, 0];
        let wav = make_test_wav(24_000, 1, &samples);
        let decoded = decode_audio_to_pcm(&wav).unwrap();
        assert_eq!(decoded.sample_rate, 24_000);
        assert_eq!(decoded.channels, 1);
        assert_eq!(decoded.bits_per_sample, 16);
        assert_eq!(decoded.data.len(), samples.len() * 2);
    }
}
