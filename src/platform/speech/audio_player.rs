//! Zero-crate Windows audio decoder (fast-path PCM WAV + Media Foundation in-memory
//! MP3/AAC/FLAC/OGG decoder + incremental streaming MP3 MFT decoder) and persistent
//! multi-slot `WaveOutStream` player with `<10ms` cancellation and silence-PCM pauses.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use windows::core::{Interface, GUID, HSTRING};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader,
    waveOutWrite, CALLBACK_EVENT, HWAVEOUT, WAVEFORMATEX, WAVEHDR, WAVE_FORMAT_PCM, WAVE_MAPPER,
    WHDR_DONE,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaType, IMFSample, IMFTransform, MFCreateMFByteStreamOnStream,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFCreateSourceReaderFromByteStream,
    MFStartup, MFTEnumEx, MFAudioFormat_MP3, MFAudioFormat_PCM, MFMediaType_Audio, MFSTARTUP_LITE,
    MFT_CATEGORY_AUDIO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_BYTESTREAM_CONTENT_TYPE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    CreateEventW, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::Shell::SHCreateMemStream;

const MAX_DECODED_PCM_BYTES: usize = 64 * 1024 * 1024;
const MMSYSERR_NOERROR: u32 = 0;
const RING_SLOTS: usize = 4;
const TARGET_SLOT_MS: usize = 60;
const INITIAL_BURST_MS: usize = 24;

/// Built-in Windows MP3 Decoder MFT (`MP3DMOD.DLL`, available on Windows 7/8/10/11).
const CLSID_CMP3_DEC_MEDIA_OBJECT: GUID =
    GUID::from_u128(0xBBEEA841_0A63_4F52_A7AB_A9B3A84ED38A);

/// Decoded uncompressed 16-bit signed linear PCM audio ready for `waveOut`.
#[derive(Debug, Clone)]
pub struct DecodedPcm {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub data: Vec<u8>,
}

/// Exact frame-aligned byte length for `pause_ms` milliseconds of zero-value silence PCM.
pub fn silence_bytes_for_ms(
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    pause_ms: u32,
) -> usize {
    if sample_rate == 0 || channels == 0 || bits_per_sample == 0 || pause_ms == 0 {
        return 0;
    }
    let block_align = (channels as usize).saturating_mul((bits_per_sample / 8).max(1) as usize);
    let frames = ((sample_rate as u64).saturating_mul(pause_ms as u64) / 1000) as usize;
    frames.saturating_mul(block_align)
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

static MF_STARTED: OnceLock<Result<(), String>> = OnceLock::new();

fn ensure_mf_started() -> Result<(), String> {
    MF_STARTED
        .get_or_init(|| unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE)
                .map_err(|e| format!("初始化 Windows Media Foundation 失败: {e}"))
        })
        .clone()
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
    ensure_mf_started()?;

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

// ---------------------------------------------------------------------------
// Incremental Streaming MP3 MFT Decoder (MPEG-1 / MPEG-2 / MPEG-2.5 Layer III)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mp3FrameHeader {
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate_bps: u32,
    pub frame_bytes: usize,
}

/// Parse an MPEG Layer III frame header (4 bytes). Returns `None` if not a valid MP3 frame sync.
pub(crate) fn parse_mp3_frame_header(hdr: &[u8]) -> Option<Mp3FrameHeader> {
    if hdr.len() < 4 || hdr[0] != 0xFF || (hdr[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version = (hdr[1] >> 3) & 0x03;
    let layer = (hdr[1] >> 1) & 0x03;
    // Only MPEG-1 (3), MPEG-2 (2), MPEG-2.5 (0) with Layer III (1)
    if version == 1 || layer != 1 {
        return None;
    }
    let bitrate_idx = ((hdr[2] >> 4) & 0x0F) as usize;
    let sr_idx = ((hdr[2] >> 2) & 0x03) as usize;
    if bitrate_idx == 0 || bitrate_idx == 15 || sr_idx == 3 {
        return None;
    }

    const MPEG1_L3_KBPS: [u32; 16] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
    ];
    const MPEG2_L3_KBPS: [u32; 16] = [
        0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
    ];
    let bitrate_kbps = if version == 3 {
        MPEG1_L3_KBPS[bitrate_idx]
    } else {
        MPEG2_L3_KBPS[bitrate_idx]
    };
    let bitrate_bps = bitrate_kbps.saturating_mul(1000);

    let sample_rate = match (version, sr_idx) {
        (3, 0) => 44_100,
        (3, 1) => 48_000,
        (3, 2) => 32_000,
        (2, 0) => 22_050,
        (2, 1) => 24_000,
        (2, 2) => 16_000,
        (0, 0) => 11_025,
        (0, 1) => 12_000,
        (0, 2) => 8_000,
        _ => return None,
    };

    let padding = ((hdr[2] >> 1) & 0x01) as usize;
    let channel_mode = (hdr[3] >> 6) & 0x03;
    let channels = if channel_mode == 3 { 1u16 } else { 2u16 };
    let coeff = if version == 3 { 144usize } else { 72usize };
    let frame_bytes = (coeff * bitrate_bps as usize) / (sample_rate as usize) + padding;
    if frame_bytes < 4 {
        return None;
    }

    Some(Mp3FrameHeader {
        sample_rate,
        channels,
        bitrate_bps,
        frame_bytes,
    })
}

fn id3v2_tag_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 10 || &bytes[0..3] != b"ID3" {
        return None;
    }
    let size = (((bytes[6] & 0x7F) as usize) << 21)
        | (((bytes[7] & 0x7F) as usize) << 14)
        | (((bytes[8] & 0x7F) as usize) << 7)
        | ((bytes[9] & 0x7F) as usize);
    let footer = if (bytes[5] & 0x10) != 0 { 10 } else { 0 };
    Some(10 + size + footer)
}

struct Mp3MftInstance {
    mft: IMFTransform,
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    provides_samples: bool,
    min_output_bytes: u32,
}

impl Mp3MftInstance {
    fn create(hdr: Mp3FrameHeader) -> Result<Self, String> {
        ensure_mf_started()?;
        unsafe {
            let mft = create_mp3_decoder_mft()?;

            let in_type = MFCreateMediaType()
                .map_err(|e| format!("创建 MP3 MFT 输入类型失败: {e}"))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| format!("设置 MP3 MFT 主类型失败: {e}"))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_MP3)
                .map_err(|e| format!("设置 MP3 MFT 子类型失败: {e}"))?;
            let _ = in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, hdr.sample_rate);
            let _ = in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, hdr.channels as u32);
            let _ = in_type.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                (hdr.bitrate_bps / 8).max(1),
            );
            let _ = in_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 1);

            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| format!("配置 MP3 MFT 输入类型失败: {e}"))?;

            let (sample_rate, channels, bits_per_sample) =
                configure_pcm_output_type(&mft, hdr.sample_rate, hdr.channels)?;

            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

            let info = mft.GetOutputStreamInfo(0).unwrap_or_default();
            let provides_samples = (info.dwFlags
                & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32))
                != 0;
            let min_output_bytes = info.cbSize.max(16 * 1024);

            Ok(Self {
                mft,
                sample_rate,
                channels,
                bits_per_sample,
                provides_samples,
                min_output_bytes,
            })
        }
    }

    fn process_input_and_drain<F>(&mut self, mp3_frames: &[u8], on_pcm: &mut F) -> Result<(), String>
    where
        F: FnMut(u32, u16, u16, &[u8]) -> Result<(), String>,
    {
        if mp3_frames.is_empty() {
            return Ok(());
        }
        unsafe {
            let sample = MFCreateSample()
                .map_err(|e| format!("创建 MFT 输入样本失败: {e}"))?;
            let buffer = MFCreateMemoryBuffer(mp3_frames.len() as u32)
                .map_err(|e| format!("创建 MFT 输入缓冲失败: {e}"))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            buffer
                .Lock(&mut ptr, None, None)
                .map_err(|e| format!("锁定 MFT 输入缓冲失败: {e}"))?;
            std::ptr::copy_nonoverlapping(mp3_frames.as_ptr(), ptr, mp3_frames.len());
            let _ = buffer.Unlock();
            buffer
                .SetCurrentLength(mp3_frames.len() as u32)
                .map_err(|e| format!("设置 MFT 输入长度失败: {e}"))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| format!("添加 MFT 输入缓冲失败: {e}"))?;

            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| format!("MP3 MFT ProcessInput 失败: {e}"))?;
        }
        self.drain_output(on_pcm)
    }

    fn drain_eos<F>(&mut self, on_pcm: &mut F) -> Result<(), String>
    where
        F: FnMut(u32, u16, u16, &[u8]) -> Result<(), String>,
    {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        self.drain_output(on_pcm)
    }

    fn drain_output<F>(&mut self, on_pcm: &mut F) -> Result<(), String>
    where
        F: FnMut(u32, u16, u16, &[u8]) -> Result<(), String>,
    {
        unsafe {
            loop {
                let sample_opt = if self.provides_samples {
                    None
                } else {
                    let s = MFCreateSample()
                        .map_err(|e| format!("创建 MFT 输出样本失败: {e}"))?;
                    let b = MFCreateMemoryBuffer(self.min_output_bytes)
                        .map_err(|e| format!("创建 MFT 输出缓冲失败: {e}"))?;
                    s.AddBuffer(&b)
                        .map_err(|e| format!("绑定 MFT 输出缓冲失败: {e}"))?;
                    Some(s)
                };

                let mut bufs = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(sample_opt),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status: u32 = 0;
                let res = self.mft.ProcessOutput(0, &mut bufs, &mut status);

                // Always take ownership of ManuallyDrop COM pointers to guarantee zero leaks.
                let out_sample = ManuallyDrop::take(&mut bufs[0].pSample);
                let _out_events = ManuallyDrop::take(&mut bufs[0].pEvents);

                match res {
                    Ok(()) => {
                        if let Some(s) = out_sample {
                            if let Ok(buf) = s.ConvertToContiguousBuffer() {
                                let mut ptr: *mut u8 = std::ptr::null_mut();
                                let mut cur_len: u32 = 0;
                                if buf.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() {
                                    let cb_res = if !ptr.is_null() && cur_len > 0 {
                                        let slice =
                                            std::slice::from_raw_parts(ptr, cur_len as usize);
                                        on_pcm(
                                            self.sample_rate,
                                            self.channels,
                                            self.bits_per_sample,
                                            slice,
                                        )
                                    } else {
                                        Ok(())
                                    };
                                    let _ = buf.Unlock();
                                    cb_res?;
                                }
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        break;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let (sr, ch, bps) =
                            configure_pcm_output_type(&self.mft, self.sample_rate, self.channels)?;
                        self.sample_rate = sr;
                        self.channels = ch;
                        self.bits_per_sample = bps;
                        if let Ok(info) = self.mft.GetOutputStreamInfo(0) {
                            self.min_output_bytes = info.cbSize.max(16 * 1024);
                        }
                    }
                    Err(e) => {
                        return Err(format!("MP3 MFT ProcessOutput 失败: {e}"));
                    }
                }
            }
        }
        Ok(())
    }
}

unsafe fn create_mp3_decoder_mft() -> Result<IMFTransform, String> {
    let in_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_MP3,
    };
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_PCM,
    };
    let flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );
    let mut raw_activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    if MFTEnumEx(
        MFT_CATEGORY_AUDIO_DECODER,
        flags,
        Some(&in_info),
        Some(&out_info),
        &mut raw_activates,
        &mut count,
    )
    .is_ok()
        && !raw_activates.is_null()
        && count > 0
    {
        let slice = std::slice::from_raw_parts_mut(raw_activates, count as usize);
        let mut activated: Option<IMFTransform> = None;
        for slot in slice.iter_mut() {
            if let Some(act) = slot.take() {
                if activated.is_none() {
                    if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                        activated = Some(mft);
                    }
                }
            }
        }
        CoTaskMemFree(Some(raw_activates as *const _));
        if let Some(mft) = activated {
            return Ok(mft);
        }
    }

    CoCreateInstance(&CLSID_CMP3_DEC_MEDIA_OBJECT, None, CLSCTX_INPROC_SERVER)
        .map_err(|e| format!("初始化内置 MP3 解码器 MFT 失败: {e}"))
}

unsafe fn configure_pcm_output_type(
    mft: &IMFTransform,
    fallback_sr: u32,
    fallback_ch: u16,
) -> Result<(u32, u16, u16), String> {
    let mut chosen: Option<(IMFMediaType, u32, u16, u16)> = None;
    for idx in 0..32u32 {
        let Ok(candidate) = mft.GetOutputAvailableType(0, idx) else {
            break;
        };
        let Ok(subtype) = candidate.GetGUID(&MF_MT_SUBTYPE) else {
            continue;
        };
        if subtype != MFAudioFormat_PCM {
            continue;
        }
        let bits = candidate
            .GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE)
            .unwrap_or(16) as u16;
        let sr = candidate
            .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
            .unwrap_or(fallback_sr);
        let ch = candidate
            .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
            .unwrap_or(fallback_ch as u32) as u16;
        if bits == 16 {
            chosen = Some((candidate, sr, ch.max(1), bits));
            break;
        }
        if chosen.is_none() {
            chosen = Some((candidate, sr, ch.max(1), bits));
        }
    }

    if let Some((out_type, sr, ch, bits)) = chosen {
        mft.SetOutputType(0, &out_type, 0)
            .map_err(|e| format!("设置 MP3 MFT PCM 输出类型失败: {e}"))?;
        return Ok((sr, ch, bits));
    }

    let out_type =
        MFCreateMediaType().map_err(|e| format!("创建 MFT PCM 输出类型失败: {e}"))?;
    out_type
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
        .map_err(|e| format!("设置输出主类型失败: {e}"))?;
    out_type
        .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
        .map_err(|e| format!("设置输出 PCM 子类型失败: {e}"))?;
    let _ = out_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, fallback_sr);
    let _ = out_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, fallback_ch as u32);
    let _ = out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
    mft.SetOutputType(0, &out_type, 0)
        .map_err(|e| format!("设置默认 MFT PCM 输出类型失败: {e}"))?;
    Ok((fallback_sr, fallback_ch.max(1), 16))
}

/// Incremental MP3 -> 16-bit PCM streaming decoder backed by Windows Media Foundation MFT.
///
/// Emits decoded PCM frames immediately as MP3 chunks arrive (no waiting for `turn.end`/EOF).
/// Automatically falls back to in-memory `decode_audio_to_pcm` if non-MP3 containers
/// (WAV/AAC/FLAC/OGG) are received.
pub struct StreamingMp3Decoder {
    _com: ComGuard,
    mft: Option<Mp3MftInstance>,
    in_buf: Vec<u8>,
    id3_skip_remaining: usize,
    checked_header: bool,
    fallback_raw: Option<Vec<u8>>,
    emitted_pcm_bytes: usize,
}

impl StreamingMp3Decoder {
    pub fn new() -> Self {
        Self {
            _com: ComGuard::init(),
            mft: None,
            in_buf: Vec::with_capacity(4096),
            id3_skip_remaining: 0,
            checked_header: false,
            fallback_raw: None,
            emitted_pcm_bytes: 0,
        }
    }

    /// Feed a newly received compressed audio chunk and immediately emit any decoded PCM frames.
    pub fn push_chunk<F>(&mut self, chunk: &[u8], on_pcm: &mut F) -> Result<(), String>
    where
        F: FnMut(u32, u16, u16, &[u8]) -> Result<(), String>,
    {
        if chunk.is_empty() {
            return Ok(());
        }
        if let Some(ref mut raw) = self.fallback_raw {
            if raw.len() + chunk.len() <= MAX_DECODED_PCM_BYTES {
                raw.extend_from_slice(chunk);
            }
            return Ok(());
        }

        // Skip remaining ID3v2 header bytes if present at stream start
        let mut slice = chunk;
        if self.id3_skip_remaining > 0 {
            if slice.len() <= self.id3_skip_remaining {
                self.id3_skip_remaining -= slice.len();
                return Ok(());
            }
            slice = &slice[self.id3_skip_remaining..];
            self.id3_skip_remaining = 0;
        }

        self.in_buf.extend_from_slice(slice);

        // Inspect stream header once enough bytes arrived
        if !self.checked_header {
            if self.in_buf.len() < 10 {
                return Ok(());
            }
            // Non-MP3 container (WAV/FLAC/OGG/MP4) -> fall back cleanly to SourceReader
            if &self.in_buf[0..4] == b"RIFF"
                || &self.in_buf[0..4] == b"fLaC"
                || &self.in_buf[0..4] == b"OggS"
                || &self.in_buf[4..8] == b"ftyp"
            {
                self.fallback_raw = Some(std::mem::take(&mut self.in_buf));
                return Ok(());
            }
            if let Some(tag_len) = id3v2_tag_len(&self.in_buf) {
                self.checked_header = true;
                if self.in_buf.len() <= tag_len {
                    self.id3_skip_remaining = tag_len - self.in_buf.len();
                    self.in_buf.clear();
                    return Ok(());
                }
                self.in_buf.drain(..tag_len);
            } else {
                self.checked_header = true;
            }
        }

        self.decode_available_frames(on_pcm)
    }

    fn decode_available_frames<F>(&mut self, on_pcm: &mut F) -> Result<(), String>
    where
        F: FnMut(u32, u16, u16, &[u8]) -> Result<(), String>,
    {
        // Locate first valid MP3 sync frame and batch all contiguous complete frames.
        let mut pos = 0usize;
        while pos + 4 <= self.in_buf.len() {
            if let Some(hdr) = parse_mp3_frame_header(&self.in_buf[pos..]) {
                if self.mft.is_none() {
                    match Mp3MftInstance::create(hdr) {
                        Ok(inst) => self.mft = Some(inst),
                        Err(_) => {
                            // Fall back to full SourceReader decode on finish
                            self.fallback_raw = Some(std::mem::take(&mut self.in_buf));
                            return Ok(());
                        }
                    }
                }
                if pos + hdr.frame_bytes > self.in_buf.len() {
                    break;
                }
                let batch_start = pos;
                let mut batch_end = pos + hdr.frame_bytes;
                while batch_end + 4 <= self.in_buf.len() {
                    let Some(next_hdr) = parse_mp3_frame_header(&self.in_buf[batch_end..]) else {
                        break;
                    };
                    if batch_end + next_hdr.frame_bytes > self.in_buf.len() {
                        break;
                    }
                    batch_end += next_hdr.frame_bytes;
                }

                let frames = self.in_buf[batch_start..batch_end].to_vec();
                self.in_buf.drain(..batch_end);
                pos = 0;

                if let Some(ref mut mft) = self.mft {
                    let mut track_cb = |sr: u32, ch: u16, bps: u16, pcm: &[u8]| {
                        self.emitted_pcm_bytes = self.emitted_pcm_bytes.saturating_add(pcm.len());
                        on_pcm(sr, ch, bps, pcm)
                    };
                    mft.process_input_and_drain(&frames, &mut track_cb)?;
                }
                continue;
            }
            pos += 1;
        }
        if pos > 0 && pos < self.in_buf.len() {
            // Discard leading garbage bytes before first sync while keeping up to 3 bytes
            let drop_n = pos.saturating_sub(3);
            if drop_n > 0 {
                self.in_buf.drain(..drop_n);
            }
        }
        Ok(())
    }

    /// Flush/drain any remaining frames buffered in the MP3 MFT (or decode fallback container).
    pub fn finish<F>(&mut self, on_pcm: &mut F) -> Result<(), String>
    where
        F: FnMut(u32, u16, u16, &[u8]) -> Result<(), String>,
    {
        if let Some(raw) = self.fallback_raw.take() {
            if raw.is_empty() {
                return Ok(());
            }
            let decoded = decode_audio_to_pcm(&raw)?;
            self.emitted_pcm_bytes = self.emitted_pcm_bytes.saturating_add(decoded.data.len());
            return on_pcm(
                decoded.sample_rate,
                decoded.channels,
                decoded.bits_per_sample,
                &decoded.data,
            );
        }

        if self.mft.is_none() && !self.in_buf.is_empty() {
            self.decode_available_frames(on_pcm)?;
        }

        if let Some(ref mut mft) = self.mft {
            let mut track_cb = |sr: u32, ch: u16, bps: u16, pcm: &[u8]| {
                self.emitted_pcm_bytes = self.emitted_pcm_bytes.saturating_add(pcm.len());
                on_pcm(sr, ch, bps, pcm)
            };
            mft.drain_eos(&mut track_cb)?;
        } else if !self.in_buf.is_empty() && self.emitted_pcm_bytes == 0 {
            let raw = std::mem::take(&mut self.in_buf);
            let decoded = decode_audio_to_pcm(&raw)?;
            self.emitted_pcm_bytes = self.emitted_pcm_bytes.saturating_add(decoded.data.len());
            on_pcm(
                decoded.sample_rate,
                decoded.channels,
                decoded.bits_per_sample,
                &decoded.data,
            )?;
        }
        Ok(())
    }

    pub fn emitted_pcm_bytes(&self) -> usize {
        self.emitted_pcm_bytes
    }
}

impl Default for StreamingMp3Decoder {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Persistent Multi-Slot WaveOutStream (Zero inter-sentence device open/close)
// ---------------------------------------------------------------------------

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

/// Persistent session-scoped `HWAVEOUT` streaming player with a 4-slot (~60ms/slot) ring queue.
///
/// Reuses a single `waveOutOpen` device handle across consecutive sentences and encodes
/// inter-sentence breath pauses (`pause_after_ms`) as zero-value silence PCM frames,
/// eliminating per-sentence `15–50ms` hardware open/close latency and Bluetooth/DAC pops.
pub struct WaveOutStream {
    guard: Option<WaveOutGuard>,
    done_event: Option<OwnedEvent>,
    format: Option<(u32, u16, u16)>,
    slots: [WaveSlot; RING_SLOTS],
    pending: Vec<u8>,
    started_playback: bool,
    open_count: usize,
}

impl WaveOutStream {
    pub fn new() -> Self {
        Self {
            guard: None,
            done_event: None,
            format: None,
            slots: std::array::from_fn(|_| WaveSlot::new()),
            pending: Vec::with_capacity(8192),
            started_playback: false,
            open_count: 0,
        }
    }

    pub fn open_count(&self) -> usize {
        self.open_count
    }

    pub fn is_open(&self) -> bool {
        self.guard.is_some()
    }

    fn block_align_for(channels: u16, bits_per_sample: u16) -> usize {
        (channels as usize)
            .saturating_mul((bits_per_sample / 8).max(1) as usize)
            .max(2)
    }

    fn slot_chunk_bytes(&self, ms: usize) -> usize {
        let Some((sr, ch, bps)) = self.format else {
            return 2880;
        };
        let align = Self::block_align_for(ch, bps);
        let raw = ((sr as usize).saturating_mul(align).saturating_mul(ms)) / 1000;
        ((raw / align).max(1)) * align
    }

    fn ensure_open(
        &mut self,
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        cancel: &AtomicBool,
        cancel_event: HANDLE,
    ) -> Result<(), String> {
        if channels == 0 || sample_rate == 0 || bits_per_sample == 0 {
            return Err("无效的 PCM 音频参数".into());
        }
        let target_fmt = (sample_rate, channels, bits_per_sample);
        if self.format == Some(target_fmt) && self.guard.is_some() {
            return Ok(());
        }

        // Format changed mid-session: finish draining existing device before reopening.
        if self.guard.is_some() {
            self.finish(cancel, cancel_event)?;
            self.close_device();
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }

        let block_align = Self::block_align_for(channels, bits_per_sample) as u16;
        let avg_bytes_per_sec = sample_rate.saturating_mul(block_align as u32);
        let done_raw = unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| format!("创建音频同步事件失败: {e}"))?;
        let done_event = OwnedEvent(done_raw);

        let wfx = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: avg_bytes_per_sec,
            nBlockAlign: block_align,
            wBitsPerSample: bits_per_sample,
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
            return Err(format!(
                "打开系统音频输出设备失败 (waveOut 错误码 {open_rc})"
            ));
        }

        self.guard = Some(WaveOutGuard { hwo });
        self.done_event = Some(done_event);
        self.format = Some(target_fmt);
        self.started_playback = false;
        self.open_count += 1;
        Ok(())
    }

    fn close_device(&mut self) {
        self.reset_and_clear();
        self.guard = None;
        self.done_event = None;
        self.format = None;
    }

    /// Immediately stop playback, flush hardware buffers, unprepare all ring slots,
    /// and clear pending staging bytes (`<1ms`).
    pub fn reset_and_clear(&mut self) {
        self.pending.clear();
        self.started_playback = false;
        if let Some(ref g) = self.guard {
            unsafe {
                let _ = waveOutReset(g.hwo);
                for s in &mut self.slots {
                    s.unprepare(g.hwo);
                }
            }
        }
    }

    /// Submit one aligned chunk into a free ring slot, waiting on `[done_event, cancel_event]`
    /// if all 4 ring slots are currently playing.
    fn submit_chunk_blocking(
        &mut self,
        chunk: &[u8],
        cancel: &AtomicBool,
        cancel_event: HANDLE,
    ) -> Result<(), String> {
        if chunk.is_empty() || cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Some(hwo) = self.guard.as_ref().map(|g| g.hwo) else {
            return Ok(());
        };
        let Some(done_ev) = self.done_event.as_ref().map(|e| e.0) else {
            return Ok(());
        };
        let has_cancel_ev = !cancel_event.is_invalid() && !cancel_event.0.is_null();

        loop {
            if cancel.load(Ordering::Relaxed) {
                self.reset_and_clear();
                return Ok(());
            }

            if let Some(slot_idx) = self.slots.iter().position(|s| s.is_done()) {
                unsafe {
                    if let Err(e) = self.slots[slot_idx].submit(hwo, chunk) {
                        self.reset_and_clear();
                        return Err(e);
                    }
                }
                self.started_playback = true;
                return Ok(());
            }

            let waited = unsafe {
                if has_cancel_ev {
                    let handles = [done_ev, cancel_event];
                    WaitForMultipleObjects(&handles, false, 1_500)
                } else {
                    WaitForSingleObject(done_ev, 100)
                }
            };
            if (has_cancel_ev && waited.0 == WAIT_OBJECT_0.0 + 1) || cancel.load(Ordering::Relaxed)
            {
                self.reset_and_clear();
                return Ok(());
            }
        }
    }

    /// Push incremental PCM bytes into the persistent `WaveOutStream`.
    /// Small chunks are staged and submitted in ~60ms aligned ring frames (with a fast ~24ms
    /// initial burst for minimal TTFA).
    pub fn write_pcm(
        &mut self,
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        data: &[u8],
        cancel: &AtomicBool,
        cancel_event: HANDLE,
    ) -> Result<(), String> {
        if cancel.load(Ordering::Relaxed) {
            self.reset_and_clear();
            return Ok(());
        }
        if data.is_empty() {
            return Ok(());
        }
        self.ensure_open(sample_rate, channels, bits_per_sample, cancel, cancel_event)?;
        if cancel.load(Ordering::Relaxed) {
            self.reset_and_clear();
            return Ok(());
        }

        self.pending.extend_from_slice(data);
        let align = Self::block_align_for(channels, bits_per_sample);

        loop {
            let threshold = if self.started_playback {
                self.slot_chunk_bytes(TARGET_SLOT_MS)
            } else {
                self.slot_chunk_bytes(INITIAL_BURST_MS)
            };
            if self.pending.len() < threshold {
                break;
            }
            let take_len = (threshold / align).max(1) * align;
            let chunk: Vec<u8> = self.pending.drain(..take_len).collect();
            self.submit_chunk_blocking(&chunk, cancel, cancel_event)?;
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Append `pause_ms` of zero-value silence PCM onto the ALREADY OPEN `HWAVEOUT` stream,
    /// avoiding `waveOutClose`/`waveOutOpen` hardware restarts and Bluetooth pops between sentences.
    pub fn write_silence_ms(
        &mut self,
        pause_ms: u32,
        cancel: &AtomicBool,
        cancel_event: HANDLE,
    ) -> Result<(), String> {
        if pause_ms == 0 || cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Some((sr, ch, bps)) = self.format else {
            if !cancel_event.is_invalid() && !cancel_event.0.is_null() {
                unsafe {
                    let _ = WaitForSingleObject(cancel_event, pause_ms);
                }
            }
            return Ok(());
        };

        let mut remaining = silence_bytes_for_ms(sr, ch, bps, pause_ms);
        if remaining == 0 {
            return Ok(());
        }
        let zeros = [0u8; 4096];
        while remaining > 0 {
            if cancel.load(Ordering::Relaxed) {
                self.reset_and_clear();
                return Ok(());
            }
            let n = remaining.min(zeros.len());
            self.write_pcm(sr, ch, bps, &zeros[..n], cancel, cancel_event)?;
            remaining -= n;
        }
        Ok(())
    }

    /// Flush any remaining staged PCM bytes and wait until all queued hardware slots drain
    /// (or abort immediately if cancelled).
    pub fn finish(&mut self, cancel: &AtomicBool, cancel_event: HANDLE) -> Result<(), String> {
        if cancel.load(Ordering::Relaxed) {
            self.reset_and_clear();
            return Ok(());
        }
        if let Some((_, ch, bps)) = self.format {
            let align = Self::block_align_for(ch, bps);
            let aligned_len = (self.pending.len() / align) * align;
            if aligned_len > 0 {
                let tail: Vec<u8> = self.pending.drain(..aligned_len).collect();
                self.submit_chunk_blocking(&tail, cancel, cancel_event)?;
            }
            self.pending.clear();
        }

        let Some(hwo) = self.guard.as_ref().map(|g| g.hwo) else {
            return Ok(());
        };
        let Some(done_ev) = self.done_event.as_ref().map(|e| e.0) else {
            return Ok(());
        };
        let has_cancel_ev = !cancel_event.is_invalid() && !cancel_event.0.is_null();

        loop {
            if cancel.load(Ordering::Relaxed) {
                self.reset_and_clear();
                return Ok(());
            }
            let mut any_active = false;
            for slot in &mut self.slots {
                if slot.is_done() {
                    unsafe {
                        slot.unprepare(hwo);
                    }
                } else {
                    any_active = true;
                }
            }
            if !any_active {
                break;
            }
            let waited = unsafe {
                if has_cancel_ev {
                    let handles = [done_ev, cancel_event];
                    WaitForMultipleObjects(&handles, false, 1_500)
                } else {
                    WaitForSingleObject(done_ev, 100)
                }
            };
            if (has_cancel_ev && waited.0 == WAIT_OBJECT_0.0 + 1) || cancel.load(Ordering::Relaxed)
            {
                self.reset_and_clear();
                return Ok(());
            }
        }
        Ok(())
    }
}

impl Default for WaveOutStream {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WaveOutStream {
    fn drop(&mut self) {
        self.reset_and_clear();
    }
}

/// Play decoded 16-bit PCM smoothly via the persistent `WaveOutStream`, followed by a
/// natural `pause_after_ms` silence-PCM breath pause. Cancels in `<10ms`.
pub fn play_pcm_cancellable(
    pcm: &DecodedPcm,
    pause_after_ms: u32,
    cancel: &AtomicBool,
    cancel_event: HANDLE,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) || pcm.data.is_empty() {
        return Ok(());
    }
    let mut stream = WaveOutStream::new();
    stream.write_pcm(
        pcm.sample_rate,
        pcm.channels,
        pcm.bits_per_sample,
        &pcm.data,
        cancel,
        cancel_event,
    )?;
    if pause_after_ms > 0 && !cancel.load(Ordering::Relaxed) {
        stream.write_silence_ms(pause_after_ms, cancel, cancel_event)?;
    }
    stream.finish(cancel, cancel_event)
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

    #[test]
    fn mp3_frame_header_parses_edge_24khz_48kbps_mono_and_mpeg1_44khz() {
        // Edge TTS format: MPEG-2 (version=2 => 0b10), Layer III (0b01), no CRC (1) => 0xFF 0xF3
        // Bitrate 48 kbps (MPEG-2 idx 6 = 0b0110), SR 24000 Hz (MPEG-2 idx 1 = 0b01), pad=0 => 0x64
        // Mono (channel_mode=3 => 0b11) => 0xC4
        let edge_hdr = [0xFFu8, 0xF3, 0x64, 0xC4];
        let parsed = parse_mp3_frame_header(&edge_hdr).expect("valid Edge MPEG-2 L3 header");
        assert_eq!(parsed.sample_rate, 24_000);
        assert_eq!(parsed.channels, 1);
        assert_eq!(parsed.bitrate_bps, 48_000);
        assert_eq!(parsed.frame_bytes, 144);

        // MPEG-1 Layer III 128kbps 44.1kHz stereo: 0xFF 0xFB 0x90 0x00 => (144*128000)/44100 = 417
        let mpeg1_hdr = [0xFFu8, 0xFB, 0x90, 0x00];
        let p1 = parse_mp3_frame_header(&mpeg1_hdr).expect("valid MPEG-1 L3 header");
        assert_eq!(p1.sample_rate, 44_100);
        assert_eq!(p1.channels, 2);
        assert_eq!(p1.bitrate_bps, 128_000);
        assert_eq!(p1.frame_bytes, 417);

        // Non-sync bytes must return None
        assert!(parse_mp3_frame_header(b"RIFF").is_none());
    }

    #[test]
    fn streaming_decoder_handles_chunked_wav_fallback_and_silence_pcm_alignment() {
        // 1. Verify silence_bytes_for_ms exact frame alignment
        // 24kHz * 1ch * 16-bit = 48,000 B/s => 190ms = 9,120 B, 360ms = 17,280 B
        assert_eq!(silence_bytes_for_ms(24_000, 1, 16, 190), 9_120);
        assert_eq!(silence_bytes_for_ms(24_000, 1, 16, 360), 17_280);
        assert_eq!(silence_bytes_for_ms(24_000, 1, 16, 95), 4_560);
        // 48kHz stereo 16-bit (block_align=4) => 10ms = 480 frames * 4 = 1,920 B
        assert_eq!(silence_bytes_for_ms(48_000, 2, 16, 10), 1_920);
        assert_eq!(silence_bytes_for_ms(24_000, 1, 16, 0), 0);

        // 2. Verify StreamingMp3Decoder handles chunked non-MP3 WAV container cleanly
        let samples: Vec<i16> = (0..120).map(|i| ((i * 97) % 1000) as i16).collect();
        let wav = make_test_wav(24_000, 1, &samples);
        let mut dec = StreamingMp3Decoder::new();
        let mut collected = Vec::new();
        let mut got_sr = 0u32;
        for chunk in wav.chunks(17) {
            dec.push_chunk(chunk, &mut |sr, _ch, _bps, pcm| {
                got_sr = sr;
                collected.extend_from_slice(pcm);
                Ok(())
            })
            .unwrap();
        }
        dec.finish(&mut |sr, _ch, _bps, pcm| {
            got_sr = sr;
            collected.extend_from_slice(pcm);
            Ok(())
        })
        .unwrap();
        assert_eq!(got_sr, 24_000);
        assert_eq!(collected.len(), samples.len() * 2);
        assert_eq!(dec.emitted_pcm_bytes(), samples.len() * 2);
    }

    #[test]
    fn wave_out_stream_cancellation_clears_staging_buffer_without_opening_device() {
        let cancel = AtomicBool::new(true);
        let mut stream = WaveOutStream::new();
        let pcm = vec![0u8; 4800];
        stream
            .write_pcm(24_000, 1, 16, &pcm, &cancel, HANDLE::default())
            .unwrap();
        stream.write_silence_ms(190, &cancel, HANDLE::default()).unwrap();
        stream.finish(&cancel, HANDLE::default()).unwrap();
        assert_eq!(stream.open_count(), 0);
        assert!(!stream.is_open());
    }

    #[test]
    fn persistent_wave_out_stream_reuses_single_device_across_sentences_and_silence_pauses() {
        let cancel = AtomicBool::new(false);
        let cancel_ev =
            unsafe { CreateEventW(None, true, false, None) }.expect("create cancel event");
        let _ev_guard = OwnedEvent(cancel_ev);

        let mut stream = WaveOutStream::new();
        // 3 short 30ms silent PCM utterances separated by 20ms silence pauses
        let seg_pcm = vec![0u8; silence_bytes_for_ms(24_000, 1, 16, 30)];
        match stream.write_pcm(24_000, 1, 16, &seg_pcm, &cancel, cancel_ev) {
            Ok(()) => {
                stream.write_silence_ms(20, &cancel, cancel_ev).unwrap();
                stream
                    .write_pcm(24_000, 1, 16, &seg_pcm, &cancel, cancel_ev)
                    .unwrap();
                stream.write_silence_ms(20, &cancel, cancel_ev).unwrap();
                stream
                    .write_pcm(24_000, 1, 16, &seg_pcm, &cancel, cancel_ev)
                    .unwrap();
                stream.finish(&cancel, cancel_ev).unwrap();
                assert_eq!(
                    stream.open_count(),
                    1,
                    "persistent WaveOutStream must open HWAVEOUT exactly once across multiple sentences"
                );
            }
            Err(e) => {
                // Headless CI without an audio device may fail waveOutOpen; verify clean error path.
                assert!(e.contains("waveOut"), "unexpected error: {e}");
            }
        }
    }
}
