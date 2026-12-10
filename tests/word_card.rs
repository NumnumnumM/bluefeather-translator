//! End-to-end Word Card tests: structured + JSON + legacy Markdown parsing,
//! 0ms SQLite word-card cache lookup & deep-analysis update, clean Anki TSV export,
//! Preferences backward compatibility, and live Win32 Popup structured Word Card rendering.

use bluefeather_translator::core::config::{DisplaySettings, Preferences};
use bluefeather_translator::core::history::{export_anki_tsv, HistoryStore, VocabFilter};
use bluefeather_translator::core::languages::{is_single_word, is_word, is_word_or_phrase};
use bluefeather_translator::core::prompt::{
    build_word_card_prompt_template, build_word_deep_prompt_template,
};
use bluefeather_translator::core::rich_text::{InlineStyle, RichText};
use bluefeather_translator::core::word_card::{
    extract_drill_chips, format_word_card_plain_copy, format_word_card_rich, merge_deep_analysis,
    parse_word_card, DrillChipKind,
};
use bluefeather_translator::platform::theme::all_monitors;
use bluefeather_translator::ui::palette::{DARK_PALETTE, LIGHT_PALETTE};
use bluefeather_translator::ui::popup::SelectionPopup;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "bf-word-card-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn sqlite_word_card_cache_deep_update_and_clean_anki_export() {
    let tmp = TempDir::new("cache-anki");
    let db_path = tmp.0.join("history.sqlite3");
    let store = HistoryStore::open(Some(&db_path)).unwrap();

    let structured_raw = "\
[词头] alignments
[原型] alignment
[音标] /əˈlaɪnmənts/
[标签] 学术高频
[释义] n. | 生物信息学 | 序列比对；配准
[释义] n. |  | 排列，对齐；一致性
[搭配] sequence alignment, in alignment with
[例句] Multiple sequence alignments reveal conserved domains. | 多序列比对揭示了保守结构域。
[近义] arrangement, coordination";

    let rec_id = store
        .record(
            &RichText::plain("alignments"),
            &RichText::plain(structured_raw),
            "zh",
            "云端 · qwen",
            "word",
            &[],
        )
        .unwrap()
        .unwrap();

    // Case-insensitive + whitespace-trimmed 0ms SQLite cache lookup
    let hit = store
        .find_cached_word_card("  Alignments ", "zh")
        .unwrap()
        .expect("cached word card hit");
    assert_eq!(hit.0, rec_id);
    assert_eq!(hit.1, structured_raw);
    assert!(!hit.2);

    // Different target language must miss cache
    assert!(store.find_cached_word_card("alignments", "ja").unwrap().is_none());

    // Append on-demand deep analysis & persist via update_record_result
    let deep_raw = "[词根] a-(向) + lign(线) + -ment(名词后缀)，拉成一条线\n[辨析] alignment 强调校准对齐；arrangement 侧重排列布局";
    let merged = merge_deep_analysis(structured_raw, deep_raw);
    store
        .update_record_result(rec_id, &RichText::plain(&merged))
        .unwrap();

    let hit2 = store.find_cached_word_card("alignments", "zh").unwrap().unwrap();
    let parsed = parse_word_card("alignments", &hit2.1);
    assert!(parsed.has_deep_analysis());
    assert!(parsed.etymology.contains("lign"));
    assert!(parsed.nuance.contains("arrangement"));

    // Also record a legacy raw-Markdown card like the user's screenshot
    let legacy_md = "**ephemeral**\n\n- **词性**: 形容词\n- **常见释义**: 短暂的；瞬息的\n  - 例句: Fame is often ephemeral.\n  翻译: 名声往往是短暂的。";
    store
        .record(
            &RichText::plain("ephemeral"),
            &RichText::plain(legacy_md),
            "zh",
            "云端 · qwen",
            "word",
            &[],
        )
        .unwrap();

    // Export Anki TSV and verify ZERO raw Markdown or `[释义]` tags leak
    let cards = store.list_vocab_cards(VocabFilter::All).unwrap();
    assert_eq!(cards.len(), 2);
    let tsv_path = tmp.0.join("vocab.tsv");
    let count = export_anki_tsv(&tsv_path, &cards).unwrap();
    assert_eq!(count, 2);

    let tsv = fs::read_to_string(&tsv_path).unwrap();
    assert!(tsv.contains("alignments  /əˈlaɪnmənts/\t"));
    assert!(!tsv.contains("[释义]"), "raw [释义] tag leaked to Anki: {tsv}");
    assert!(!tsv.contains("[词根]"), "raw [词根] tag leaked to Anki: {tsv}");
    assert!(!tsv.contains("**"), "raw Markdown ** leaked to Anki: {tsv}");
    assert!(tsv.contains("序列比对"));
    assert!(tsv.contains("短暂的；瞬息的"));
}

#[test]
fn prompt_context_phrase_detection_and_json_word_card_support() {
    assert!(is_single_word("alignments"));
    assert!(is_single_word("序列比对"));
    assert!(!is_single_word("activation loop"));
    assert!(is_word_or_phrase("activation loop"));
    assert!(is_word("in alignment with"));
    assert!(is_word("アルゴリズム"));
    assert!(!is_word("This is definitely a complete English sentence."));

    let ctx_tpl = build_word_card_prompt_template(Some(
        "Minimal perturbation of activation loop dynamics {x} can rewire kinase signaling.",
    ));
    assert!(ctx_tpl.contains("语境参考"));
    assert!(ctx_tpl.contains("{{x}}"), "braces in context must be escaped");
    assert!(ctx_tpl.contains("{text}"));
    assert!(ctx_tpl.contains("{target_language}"));

    let deep_tpl = build_word_deep_prompt_template(Some("n. 序列比对"));
    assert!(deep_tpl.contains("[词根]"));
    assert!(deep_tpl.contains("[辨析]"));
    assert!(deep_tpl.contains("{text}"));

    let json_raw = r#"```json
    {
      "headword": "activation loop",
      "phonetic": "/ˌæktɪˈveɪʃən luːp/",
      "level": "结构生物学",
      "senses": [
        {"pos": "phr.", "domain": "生物化学", "meaning": "激活环（蛋白激酶催化域中的关键柔性环）"}
      ],
      "collocations": ["activation loop phosphorylation"],
      "examples": [
        {"sentence": "Phosphorylation of the activation loop switches the kinase on.", "translation": "激活环的磷酸化会开启激酶活性。"}
      ],
      "synonyms": ["T-loop", "catalytic loop"]
    }
    ```"#;
    let (data, rich) = format_word_card_rich("activation loop", json_raw, true, false);
    assert!(!data.raw_fallback);
    assert_eq!(data.headword, "activation loop");
    assert_eq!(data.senses[0].pos, "phr.");
    assert_eq!(data.senses[0].domain, "生物化学");
    assert!(rich.text.contains("激活环"));
    assert!(rich.spans.iter().any(|s| s.styles.contains(InlineStyle::HEADING)));
    assert!(rich.spans.iter().any(|s| s.styles.contains(InlineStyle::ACCENT)));

    let chips = extract_drill_chips(&data);
    assert!(chips.iter().any(|c| c.kind == DrillChipKind::Synonym && c.term == "T-loop"));

    // Clean plain copy contains no raw brackets or markdown
    let plain = format_word_card_plain_copy("activation loop", json_raw);
    assert!(!plain.contains("```"));
    assert!(!plain.contains("\"senses\""));
    assert!(plain.contains("activation loop"));
}

#[test]
fn preferences_auto_word_card_flag_defaults_false_and_roundtrips() {
    let default_pref = Preferences::default();
    assert!(!default_pref.auto_word_card_on_single_word);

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
    assert!(!parsed.auto_word_card_on_single_word);

    let mut updated = parsed;
    updated.auto_word_card_on_single_word = true;
    let json = serde_json::to_string(&updated).unwrap();
    let rt: Preferences = serde_json::from_str(&json).unwrap();
    assert!(rt.auto_word_card_on_single_word);
}

#[test]
fn live_win32_popup_structured_and_legacy_word_card_renders_without_raw_markdown() {
    let mons = all_monitors();
    let mon = mons.first().copied().expect("at least one monitor");
    let popup = SelectionPopup::create(DARK_PALETTE, DisplaySettings::default(), |_| {})
        .expect("create SelectionPopup");

    let x = (mon.work.left + mon.work.right) / 2;
    let y = (mon.work.top + mon.work.bottom) / 2;

    // 1. Structured Word Card
    let structured = "\
[词头] alignments
[原型] alignment
[音标] /əˈlaɪnmənts/
[标签] 学术高频
[释义] n. | 生物信息学 | 序列比对；配准
[释义] n. |  | 排列，对齐；一致性，协调
[搭配] sequence alignment, in alignment with
[例句] The alignments of the stars were believed to influence human destiny. | 星星的排列被认为会影响人类的命运。
[例句] Multiple sequence alignments reveal conserved kinase motifs. | 多序列比对揭示了保守激酶基序。
[近义] arrangement, coordination, calibration
[反义] misalignment";

    popup.start_card(
        RichText::plain("alignments"),
        0,
        x,
        y,
        "词卡释义",
        "正在生成词卡…",
        false,
        false,
    );
    popup.set_word_card_mode(true, true);
    popup.complete(
        &RichText::plain(structured),
        false,
        "缓存命中",
        false,
        Some("词卡释义"),
    );

    assert!(popup.is_word_card());
    let data = popup.word_card_data().expect("parsed WordCardData");
    assert_eq!(data.headword, "alignments");
    assert_eq!(data.lemma, "alignment");
    assert_eq!(data.phonetic, "/əˈlaɪnmənts/");
    let copied = popup.result();
    assert!(!copied.text.contains("[释义]"));
    assert!(!copied.text.contains("**"));
    assert!(copied.text.contains("序列比对"));

    // 2. Legacy Markdown Word Card (exact user screenshot payload) + Light theme switch
    let legacy = "**alignments**\n\n- **词性**: 名词\n\n- **常见释义**: 排列、对齐；一致性、协调\n\n  - 例句: The alignments of the stars were believed to influence human destiny.\n\n  翻译: 星星的排列被认为会影响人类的命运。";
    popup.set_theme(LIGHT_PALETTE);
    popup.complete(
        &RichText::plain(legacy),
        false,
        "995 ms",
        false,
        Some("词卡释义"),
    );
    let legacy_copy = popup.result();
    assert!(!legacy_copy.text.contains("**"), "raw ** leaked: {}", legacy_copy.text);
    assert!(!legacy_copy.text.contains("- "), "raw - leaked: {}", legacy_copy.text);
    assert!(legacy_copy.text.contains("排列、对齐；一致性、协调"));

    popup.dismiss();
}
