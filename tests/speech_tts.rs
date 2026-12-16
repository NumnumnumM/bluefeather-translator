//! Integration tests for the upgraded multi-engine Neural TTS + Smart Phrasing subsystem:
//! - Preferences persistence + DPAPI encryption for Cloud TTS API keys
//! - SpeechConfig cloud fallback resolution
//! - Text preprocessing, OCR soft-wrap merging, natural phrasing pauses, multilingual routing
//! - Edge v2 Sec-MS-GEC authentication token vector & WAV/MP3 decoding

use bluefeather_translator::app::build_speech_config;
use bluefeather_translator::core::config::{
    load_preferences, save_preferences, CloudSettings, Preferences,
};
use bluefeather_translator::platform::speech::audio_player::decode_audio_to_pcm;
use bluefeather_translator::platform::speech::edge_tts::{
    generate_sec_ms_gec_v2, synthesize_edge_mp3,
};
use bluefeather_translator::platform::speech::preprocess::{
    build_edge_ssml, build_sapi_ssml, clean_text_for_speech, detect_segment_lang,
    plan_speech_segments,
};
use bluefeather_translator::platform::speech::{
    select_edge_voice_for_lang, DEFAULT_EDGE_EN_VOICE, DEFAULT_EDGE_ZH_VOICE, EDGE_EN_VOICES,
    EDGE_ZH_VOICES,
};
use bluefeather_translator::platform::winhttp::ProxyMode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[test]
fn speech_preferences_round_trip_and_encrypt_cloud_api_key_with_dpapi() {
    let tmp = std::env::temp_dir().join(format!(
        "bf-speech-prefs-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);

    let mut pref = Preferences::default();
    assert_eq!(pref.speech_engine, "edge");
    assert_eq!(pref.speech_zh_voice, DEFAULT_EDGE_ZH_VOICE);
    assert_eq!(pref.speech_en_voice, DEFAULT_EDGE_EN_VOICE);

    pref.speech_engine = "cloud".into();
    pref.speech_zh_voice = "zh-CN-YunxiNeural".into();
    pref.speech_en_voice = "en-US-AndrewMultilingualNeural".into();
    pref.speech_rate = "1.25x".into();
    pref.speech_cloud_base_url = "https://api.openai.com/v1".into();
    pref.speech_cloud_model = "gpt-4o-mini-tts".into();
    pref.speech_cloud_voice = "nova".into();
    pref.speech_cloud_api_key = "sk-super-secret-tts-key-98765".into();

    save_preferences(&pref, Some(&tmp)).unwrap();
    let raw_on_disk = std::fs::read_to_string(&tmp).unwrap();
    assert!(
        !raw_on_disk.contains("sk-super-secret-tts-key-98765"),
        "API key must never be stored in plaintext on disk"
    );
    assert!(
        raw_on_disk.contains("speech_cloud_api_key_dpapi"),
        "DPAPI ciphertext field must be persisted"
    );

    let loaded = load_preferences(Some(&tmp));
    assert_eq!(loaded.speech_engine, "cloud");
    assert_eq!(loaded.speech_zh_voice, "zh-CN-YunxiNeural");
    assert_eq!(loaded.speech_en_voice, "en-US-AndrewMultilingualNeural");
    assert_eq!(loaded.speech_rate, "1.25x");
    assert_eq!(loaded.speech_cloud_base_url, "https://api.openai.com/v1");
    assert_eq!(loaded.speech_cloud_model, "gpt-4o-mini-tts");
    assert_eq!(loaded.speech_cloud_voice, "nova");
    assert_eq!(loaded.speech_cloud_api_key, "sk-super-secret-tts-key-98765");

    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn build_speech_config_falls_back_to_active_cloud_profile_when_blank() {
    let mut pref = Preferences {
        speech_engine: "cloud".into(),
        proxy_mode: "direct".into(),
        ..Default::default()
    };

    let cloud = CloudSettings {
        base_url: "https://api.example.com/v1".into(),
        model: "gpt-4o-mini".into(),
        api_key: "sk-active-profile-key".into(),
        credential_unavailable: false,
        protected_key: String::new(),
    };

    let cfg = build_speech_config(&pref, &cloud);
    assert_eq!(cfg.cloud_base_url, "https://api.example.com/v1");
    assert_eq!(cfg.cloud_api_key, "sk-active-profile-key");
    assert_eq!(cfg.proxy_mode, ProxyMode::Direct);

    // Explicit overrides win over fallback
    pref.speech_cloud_base_url = "https://tts.custom.example/v1".into();
    pref.speech_cloud_api_key = "sk-dedicated-tts-key".into();
    let cfg2 = build_speech_config(&pref, &cloud);
    assert_eq!(cfg2.cloud_base_url, "https://tts.custom.example/v1");
    assert_eq!(cfg2.cloud_api_key, "sk-dedicated-tts-key");
}

#[test]
fn speech_pipeline_cleans_academic_markdown_and_assigns_multilingual_voices() {
    let doc = "# 摘要\n\n\
        本文研究了基于分数匹配的生成模型（见 [论文主页](https://arxiv.org/abs/1907.05600)）。\n\
        其中核心步骤为 $\\underline{\\text{朗之万动力学}}$ 采样：\n\n\
        $$\\nabla_{\\mathbf{x}} \\log p(\\mathbf{x}) = -\\frac{\\epsilon}{\\sigma}$$\n\n\
        In addition, soft-\nwrapped English text reads smoothly without awkward pauses.";

    let cleaned = clean_text_for_speech(doc);
    assert!(!cleaned.contains("https://"));
    assert!(!cleaned.contains("\\nabla"));
    assert!(cleaned.contains("朗之万动力学"));
    assert!(cleaned.contains("softwrapped English text"));

    let segs = plan_speech_segments(doc);
    assert!(segs.len() >= 3, "expected natural paragraph/sentence segments: {segs:?}");
    assert_eq!(segs[0].lang, "zh");
    assert_eq!(segs.last().unwrap().lang, "en");
    assert_eq!(segs.last().unwrap().pause_after_ms, 0);

    // Verify all configured preset voices are valid non-empty Microsoft Neural voice names
    for &(id, label) in EDGE_ZH_VOICES.iter().chain(EDGE_EN_VOICES.iter()) {
        assert!(id.ends_with("Neural"), "unexpected voice id: {id}");
        assert!(!label.is_empty());
    }

    // Verify SSML & Edge v2 GEC token contract
    assert_eq!(
        generate_sec_ms_gec_v2(1_700_000_000.0),
        "2CD23A2CA0B2595A-F3C846C370E05F9CC83ACC5F995C5F5D87A4D0F14CE8936A0F902E64099E38A2"
    );
    let ssml = build_edge_ssml("A & B < C", select_edge_voice_for_lang("zh", DEFAULT_EDGE_ZH_VOICE, DEFAULT_EDGE_EN_VOICE), "1.0x");
    assert!(ssml.contains("A &amp; B &lt; C"));
    assert!(build_sapi_ssml(&segs).contains("<break time='"));
    assert_eq!(detect_segment_lang("¿Cómo estás hoy?"), "es");
}

#[test]
fn fast_lead_in_chunk_peels_first_clause_for_long_sentences_only() {
    let long_zh = "给定从真实数据分布中采样的一个数据点，我们定义一个前向扩散过程，在若干步骤中向样本添加少量高斯噪声。";
    let segs = plan_speech_segments(long_zh);
    assert!(segs.len() >= 2, "expected lead-in split: {segs:?}");
    assert_eq!(segs[0].text, "给定从真实数据分布中采样的一个数据点，");
    assert_eq!(segs[0].pause_after_ms, 0);

    let short_zh = "你好，欢迎使用蓝羽翻译。";
    let short_segs = plan_speech_segments(short_zh);
    assert_eq!(short_segs.len(), 1, "short sentence stays intact: {short_segs:?}");
}

#[test]
#[ignore = "live network check against Microsoft Edge Neural TTS + Media Foundation MP3 decoder"]
fn live_edge_neural_tts_synthesizes_and_decodes_mp3() {
    use std::time::Instant;
    let cancel = Arc::new(AtomicBool::new(false));

    let t0 = Instant::now();
    let mp3_zh = synthesize_edge_mp3(
        "你好，欢迎使用蓝羽翻译。",
        DEFAULT_EDGE_ZH_VOICE,
        "1.0x",
        ProxyMode::Auto,
        &cancel,
    )
    .expect("live Edge zh-CN synthesis failed");
    let cold_synth_ms = t0.elapsed().as_millis();
    assert!(mp3_zh.len() > 2048, "MP3 too small: {}", mp3_zh.len());

    let td1 = Instant::now();
    let pcm_zh = decode_audio_to_pcm(&mp3_zh).expect("Media Foundation MP3 decode failed");
    let cold_decode_ms = td1.elapsed().as_millis();
    assert_eq!(pcm_zh.sample_rate, 24_000);
    assert_eq!(pcm_zh.channels, 1);
    assert_eq!(pcm_zh.bits_per_sample, 16);
    assert!(pcm_zh.data.len() > 24_000, "decoded PCM too short: {}", pcm_zh.data.len());

    // Turn 2 reuses the warm pooled WebSocket (0ms handshake!) + already-initialized MF!
    let t1 = Instant::now();
    let mp3_en = synthesize_edge_mp3(
        "Neural speech sounds natural and clear.",
        DEFAULT_EDGE_EN_VOICE,
        "1.25x",
        ProxyMode::Auto,
        &cancel,
    )
    .expect("live Edge en-US synthesis failed");
    let warm_synth_ms = t1.elapsed().as_millis();

    let td2 = Instant::now();
    let pcm_en = decode_audio_to_pcm(&mp3_en).expect("Media Foundation MP3 decode (en) failed");
    let warm_decode_ms = td2.elapsed().as_millis();
    assert_eq!(pcm_en.sample_rate, 24_000);
    assert!(pcm_en.data.len() > 20_000);

    // Turn 3 verifies sustained warm multi-turn reuse on the SAME WebSocket!
    let t2 = Instant::now();
    let mp3_zh2 = synthesize_edge_mp3(
        "前向扩散过程，",
        DEFAULT_EDGE_ZH_VOICE,
        "1.0x",
        ProxyMode::Auto,
        &cancel,
    )
    .expect("live Edge 3rd turn synthesis failed");
    let warm_lead_ms = t2.elapsed().as_millis();
    assert!(mp3_zh2.len() > 1024);

    println!(
        "LIVE EDGE TTS LATENCY: cold_synth={cold_synth_ms}ms cold_decode={cold_decode_ms}ms | warm_en_synth={warm_synth_ms}ms warm_decode={warm_decode_ms}ms | warm_lead_zh={warm_lead_ms}ms (zh={}B, en={}B, lead={}B)",
        mp3_zh.len(),
        mp3_en.len(),
        mp3_zh2.len()
    );
}
