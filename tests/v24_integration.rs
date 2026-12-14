//! End-to-end integration tests for Bluefeather v2.4 six integrated features:
//! 1. Preferences (`vision_mode`, `markdown_render_enabled`, `tm_enabled`) persistence & legacy compat
//! 2. `InteractionSettings` 5-hotkey (`spotlight_hotkey` + `Space` key) roundtrip & legacy compat
//! 3. Sentence-level TM exact fast-path, fuzzy hint formatting, prompt brace escaping & clear_tm
//! 4. VisionMode & `TranslationBackend` eligibility, `VisionUnsupported` fallback signal & BGRA/PNG roundtrip
//! 5. SM-2 due count lifecycle + AI Polish inline diff & Markdown rendering invariants

use bluefeather_translator::core::backend::{TranslationBackend, VisionMode};
use bluefeather_translator::core::cloud::CloudClientPool;
use bluefeather_translator::core::config::{
    default_spotlight_hotkey, load_interaction_settings, load_preferences,
    save_interaction_settings, save_preferences, CloudSettings, Hotkey, InteractionSettings,
    ModelSettings, Preferences,
};
use bluefeather_translator::core::diff::render_inline_diff_rich;
use bluefeather_translator::core::history::{now_unix_secs, HistoryStore, VocabCardUpsert};
use bluefeather_translator::core::markdown::{has_markdown_syntax, render_translation_markdown};
use bluefeather_translator::core::prompt::{
    compose_prompt_with_tm_hints, validate_prompt_template, MAX_PROMPT_TEMPLATE_CHARS,
};
use bluefeather_translator::core::rich_text::InlineStyle;
use bluefeather_translator::core::srs::ReviewGrade;
use bluefeather_translator::core::tm::{format_tm_prompt_hints, is_exact_tm_hit, split_sentences};
use bluefeather_translator::platform::clipboard::dib_bytes_to_bgra;
use bluefeather_translator::platform::screenshot::{
    composite_bgra_over_white_to_gray, decode_image_bytes_bgra, encode_bgra_to_png_bytes,
    DEFAULT_VISION_MAX_EDGE,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "bf-v24-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn preferences_v24_fields_default_roundtrip_and_legacy_compat() {
    let def = Preferences::default();
    assert_eq!(def.vision_mode, "auto");
    assert!(def.markdown_render_enabled);
    assert!(def.tm_enabled);

    // Legacy v2.3 preferences.json without the 3 new fields must deserialize with safe defaults.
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
    let parsed: Preferences = serde_json::from_str(legacy_json).expect("legacy prefs serde");
    assert_eq!(parsed.vision_mode, "auto");
    assert!(parsed.markdown_render_enabled);
    assert!(parsed.tm_enabled);

    let tmp = TempDir::new("prefs");
    let cfg = tmp.0.join("preferences.json");

    // Roundtrip non-default values via save_preferences / load_preferences
    let custom = Preferences {
        vision_mode: "always".into(),
        markdown_render_enabled: false,
        tm_enabled: false,
        ..Default::default()
    };
    save_preferences(&custom, Some(&cfg)).expect("save preferences");
    let loaded = load_preferences(Some(&cfg));
    assert_eq!(loaded.vision_mode, "always");
    assert!(!loaded.markdown_render_enabled);
    assert!(!loaded.tm_enabled);

    // Off mode roundtrips cleanly
    let off = Preferences {
        vision_mode: "off".into(),
        ..Default::default()
    };
    save_preferences(&off, Some(&cfg)).expect("save off preferences");
    let loaded_off = load_preferences(Some(&cfg));
    assert_eq!(loaded_off.vision_mode, "off");
    assert!(loaded_off.markdown_render_enabled);
    assert!(loaded_off.tm_enabled);

    // Invalid vision_mode falls back safely to "auto"
    fs::write(
        &cfg,
        r#"{"vision_mode":"turbo-invalid","markdown_render_enabled":false,"tm_enabled":false}"#,
    )
    .expect("write invalid json");
    let sanitized = load_preferences(Some(&cfg));
    assert_eq!(sanitized.vision_mode, "auto");
    assert!(!sanitized.markdown_render_enabled);
    assert!(!sanitized.tm_enabled);
}

#[test]
fn interaction_settings_space_hotkey_legacy_compat_and_five_slot_roundtrip() {
    // 1. Hotkey::{parse, vk, from_live_key} recognize Space (VK_SPACE = 0x20)
    let def_sp = default_spotlight_hotkey();
    assert_eq!(def_sp.label(), "Ctrl + Alt + Space");
    assert_eq!(def_sp.vk(), 0x20);
    assert_eq!(Hotkey::parse("Ctrl+Alt+Space").unwrap(), def_sp);
    assert_eq!(Hotkey::parse("alt + ctrl + space").unwrap(), def_sp);
    assert_eq!(
        Hotkey::from_live_key(true, true, false, false, 0x20),
        Some(def_sp.clone())
    );
    assert!(Hotkey::parse("Space").is_err());
    assert!(Hotkey::parse("Shift+Space").is_err());
    assert!(Hotkey::from_live_key(false, false, false, false, 0x20).is_none());
    assert!(Hotkey::from_live_key(false, false, true, false, 0x20).is_none());

    // 2. Duplicate detection across all 5 slots
    let mut inter = InteractionSettings::default();
    assert_eq!(inter.spotlight_hotkey, def_sp);
    assert!(!inter.has_duplicate_hotkeys());
    inter.spotlight_hotkey = inter.selection.clone();
    assert!(inter.has_duplicate_hotkeys());

    // 3. Legacy 4-hotkey JSON without spotlight_hotkey loads default Ctrl + Alt + Space
    let tmp = TempDir::new("inter");
    let cfg = tmp.0.join("interaction-settings.json");
    fs::write(
        &cfg,
        r#"{
            "selection": "Ctrl + Shift + T",
            "screenshot": "Ctrl + Shift + O",
            "replace_selection": "Ctrl + Shift + R",
            "ocr_only": "Ctrl + Shift + S",
            "shortcut_only": ["Code.exe"]
        }"#,
    )
    .expect("write legacy interaction json");
    let loaded = load_interaction_settings(Some(&cfg));
    assert_eq!(loaded.selection.label(), "Ctrl + Shift + T");
    assert_eq!(loaded.spotlight_hotkey.label(), "Ctrl + Alt + Space");
    assert!(!loaded.has_duplicate_hotkeys());

    // 4. Legacy JSON where selection already occupies Ctrl+Alt+Space falls back without duplicate
    fs::write(
        &cfg,
        r#"{
            "selection": "Ctrl + Alt + Space",
            "screenshot": "Ctrl + Shift + O"
        }"#,
    )
    .expect("write colliding legacy json");
    let no_dup = load_interaction_settings(Some(&cfg));
    assert_eq!(no_dup.selection.label(), "Ctrl + Alt + Space");
    assert_eq!(no_dup.spotlight_hotkey.label(), "Ctrl + Alt + Shift + Space");
    assert!(!no_dup.has_duplicate_hotkeys());

    // 5. Save and reload custom 5th spotlight hotkey
    let custom = InteractionSettings {
        spotlight_hotkey: Hotkey::parse("Ctrl+Shift+Space").unwrap(),
        ..Default::default()
    };
    save_interaction_settings(&custom, Some(&cfg)).expect("save 5-slot interaction");
    let reloaded = load_interaction_settings(Some(&cfg));
    assert_eq!(reloaded.spotlight_hotkey.label(), "Ctrl + Shift + Space");
    assert!(!reloaded.has_duplicate_hotkeys());
}

#[test]
fn sentence_tm_exact_fast_path_fuzzy_hints_and_prompt_escaping() {
    let tmp = TempDir::new("tm");
    let db = tmp.0.join("history.sqlite3");
    let store = HistoryStore::open(Some(&db)).expect("open history store");
    assert_eq!(store.tm_entry_count(), 0);

    // Record a 2-sentence translation pair
    let recorded = store
        .record_sentence_tm(
            "The model runs locally on GPU. Keep API keys private.",
            "模型在 GPU 上本地运行。请妥善保管 API 密钥。",
            "zh",
            "standard",
        )
        .expect("record tm");
    assert!(recorded >= 2);
    assert!(store.tm_entry_count() >= 2);

    // 1. Exact TM hit across recombined sentences (both sentences exist in TM -> all exact)
    let query_exact = "Keep API keys private. The model runs locally on GPU.";
    let sents = split_sentences(query_exact);
    let exact_matches = store.lookup_sentence_tm(query_exact, "zh", "standard", 0.78);
    assert_eq!(exact_matches.len(), sents.len());
    assert!(is_exact_tm_hit(query_exact, &sents, &exact_matches, false));
    assert_eq!(exact_matches[0].1.target, "请妥善保管 API 密钥。");
    assert_eq!(exact_matches[1].1.target, "模型在 GPU 上本地运行。");

    // 1b. Whole-segment 2-to-1 sentence mismatch (2 EN sentences -> 1 ZH sentence) still hits 0ms exact TM fast path
    let two_to_one_src = "Open the app. Click translate.";
    let two_to_one_tgt = "打开应用后点击翻译。";
    store
        .record_sentence_tm(two_to_one_src, two_to_one_tgt, "zh", "standard")
        .expect("record 2-to-1 tm");
    let two_sents = split_sentences(two_to_one_src);
    assert_eq!(two_sents.len(), 2);
    let whole_matches = store.lookup_sentence_tm(two_to_one_src, "zh", "standard", 0.78);
    assert_eq!(whole_matches.len(), 1);
    assert!(whole_matches[0].1.exact);
    assert!(
        is_exact_tm_hit(two_to_one_src, &two_sents, &whole_matches, false),
        "2-to-1 whole-segment exact TM hit must trigger 0ms fast path"
    );
    assert_eq!(whole_matches[0].1.target, two_to_one_tgt);
    assert!(!is_exact_tm_hit(two_to_one_src, &two_sents, &whole_matches, true));

    // 2. Fuzzy TM match when sentence is slightly modified -> builds prompt hint safely
    store
        .record_sentence_tm(
            "Use {config} to enable Vulkan acceleration on Windows.",
            "使用 {config} 在 Windows 上启用 Vulkan 加速。",
            "zh",
            "standard",
        )
        .expect("record braced tm");

    let fuzzy_query = "Use {config} to enable Vulkan acceleration on Windows 11.";
    let fuzzy_matches = store.lookup_sentence_tm(fuzzy_query, "zh", "standard", 0.78);
    assert_eq!(fuzzy_matches.len(), 1);
    assert!(!fuzzy_matches[0].1.exact);
    assert!(fuzzy_matches[0].1.score >= 0.78);

    let only_matches: Vec<_> = fuzzy_matches.into_iter().map(|(_, m)| m).collect();
    let hints = format_tm_prompt_hints(&only_matches, 3);
    assert!(hints.contains("参考翻译记忆"));
    assert!(hints.contains("{config}"));

    // Brace-containing hints must escape `{` and `}` so prompt template validation passes!
    let composed = compose_prompt_with_tm_hints(None, &hints).expect("compose tm prompt");
    assert!(composed.chars().count() <= MAX_PROMPT_TEMPLATE_CHARS);
    assert!(
        validate_prompt_template(&composed).is_ok(),
        "composed TM prompt failed validation: {composed}"
    );
    assert!(composed.contains("{{config}}"));

    // 3. Clearing TM resets entry count cleanly
    store.clear_tm().expect("clear tm");
    assert_eq!(store.tm_entry_count(), 0);
}

#[test]
fn vision_mode_fallback_and_bgra_png_clipboard_roundtrip() {
    let pool = CloudClientPool::new();

    // 1. Local engine never supports vision -> returns VisionUnsupported for seamless OCR fallback
    let local = ModelSettings::default();
    let local_backend = TranslationBackend::new(&local, &pool);
    assert!(!local_backend.supports_vision(VisionMode::Auto));
    assert!(!local_backend.supports_vision(VisionMode::Always));
    assert!(!local_backend.supports_vision(VisionMode::Off));
    let err = local_backend
        .stream_translate_image(VisionMode::Always, b"\x89PNG\r\n\x1a\n", "zh", None, None, None, None)
        .expect_err("local engine must signal VisionUnsupported");
    assert!(err.is_vision_unsupported());

    // 2. Cloud text-only model: Auto=false, Always=true, Off=false
    let text_cloud = ModelSettings {
        backend: "cloud".into(),
        model_path: None,
        prompt_template: None,
        cloud: CloudSettings {
            base_url: "https://api.deepseek.com/v1".into(),
            model: "deepseek-chat".into(),
            api_key: "sk-test".into(),
            credential_unavailable: false,
            protected_key: String::new(),
        },
    };
    let text_backend = TranslationBackend::new(&text_cloud, &pool);
    assert!(!text_backend.supports_vision(VisionMode::Auto));
    assert!(text_backend.supports_vision(VisionMode::Always));
    assert!(!text_backend.supports_vision(VisionMode::Off));

    // 3. Cloud multimodal model: Auto=true, Always=true, Off=false
    let vision_cloud = ModelSettings {
        backend: "cloud".into(),
        model_path: None,
        prompt_template: None,
        cloud: CloudSettings {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o-mini".into(),
            api_key: "sk-test".into(),
            credential_unavailable: false,
            protected_key: String::new(),
        },
    };
    let vision_backend = TranslationBackend::new(&vision_cloud, &pool);
    assert!(vision_backend.supports_vision(VisionMode::Auto));
    assert!(vision_backend.supports_vision(VisionMode::Always));
    assert!(!vision_backend.supports_vision(VisionMode::Off));
    let off_err = vision_backend
        .stream_translate_image(VisionMode::Off, b"\x89PNG\r\n\x1a\n", "zh", None, None, None, None)
        .expect_err("VisionMode::Off must signal VisionUnsupported");
    assert!(off_err.is_vision_unsupported());

    // 4. BGRA -> PNG -> BGRA -> Gray roundtrip (covers dropped/pasted images -> Vision-LLM & OCR fallback)
    let w = 8u32;
    let h = 4u32;
    let mut bgra = Vec::with_capacity((w * h * 4) as usize);
    for i in 0..(w * h) {
        let v = (i * 7) as u8;
        bgra.extend_from_slice(&[v, 255 - v, 128, 255]);
    }
    let png = encode_bgra_to_png_bytes(w, h, &bgra, DEFAULT_VISION_MAX_EDGE).expect("encode png");
    let (dw, dh, decoded_bgra) = decode_image_bytes_bgra(&png).expect("decode bgra");
    assert_eq!((dw, dh), (w as i32, h as i32));
    assert_eq!(decoded_bgra.len(), (w * h * 4) as usize);
    assert!(decoded_bgra.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    let gray = composite_bgra_over_white_to_gray(&decoded_bgra, false);
    assert_eq!(gray.len(), (w * h) as usize);

    // 5. Clipboard 32-bit DIB -> opaque BGRA roundtrip
    let mut dib = vec![0u8; 40 + 8];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&2i32.to_le_bytes());
    dib[8..12].copy_from_slice(&(-1i32).to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[40..44].copy_from_slice(&[10, 20, 30, 0]);
    dib[44..48].copy_from_slice(&[40, 50, 60, 0]);
    let (cw, ch, cbgra) = dib_bytes_to_bgra(&dib).expect("dib to bgra");
    assert_eq!((cw, ch), (2, 1));
    assert_eq!(cbgra, vec![10, 20, 30, 255, 40, 50, 60, 255]);
}

#[test]
fn sm2_due_badge_count_and_polish_diff_markdown_invariants() {
    let tmp = TempDir::new("sm2-ui");
    let db = tmp.0.join("history.sqlite3");
    let store = HistoryStore::open(Some(&db)).expect("open history");
    let now = now_unix_secs();

    assert_eq!(store.vocab_srs_stats(now).due_now, 0);

    let card = store
        .upsert_vocab_card(
            &VocabCardUpsert {
                term: "serendipity",
                source_lang: "en",
                target_lang: "zh",
                phonetic: "/ˌser.ənˈdɪp.ə.ti/",
                definition: "n. 机缘巧合",
                card_payload: "[词头] serendipity\n[释义] n. | | 机缘巧合",
                source_translation_id: None,
            },
            now,
        )
        .expect("upsert vocab card");
    assert_eq!(store.vocab_srs_stats(now).due_now, 1);

    // Reviewing with Good schedules it into the future, dropping due_now back to 0!
    let reviewed = store
        .record_vocab_review(card.id, ReviewGrade::Good, now)
        .expect("record review");
    assert!(reviewed.srs.due_at > now);
    assert_eq!(store.vocab_srs_stats(now).due_now, 0);

    // AI Polish inline diff highlights deletions/insertions while keeping polished string intact
    let src = "This method is very good and fast.";
    let polished = "This approach is remarkably effective and fast.";
    let (diff_rt, summary) = render_inline_diff_rich(src, polished);
    assert!(!summary.identical);
    assert!(diff_rt.spans.iter().any(|s| s.styles.contains(InlineStyle::DIFF_DEL)));
    assert!(diff_rt.spans.iter().any(|s| s.styles.contains(InlineStyle::DIFF_ADD)));
    assert_ne!(diff_rt.text, polished);

    // Regular translation Markdown detection & rendering
    let md = "使用 `cargo test` 运行**全部测试**：\n```rust\nfn main() {}\n```";
    assert!(has_markdown_syntax(md));
    let rendered = render_translation_markdown(md, false);
    assert!(rendered.spans.iter().any(|s| s.styles.contains(InlineStyle::CODE)));
    assert!(rendered.spans.iter().any(|s| s.styles.contains(InlineStyle::BOLD)));
    assert!(rendered.spans.iter().any(|s| s.styles.contains(InlineStyle::CODE_BLOCK)));
    assert!(!rendered.text.contains("```"));
}
