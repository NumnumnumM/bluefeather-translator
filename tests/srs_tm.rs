//! Comprehensive integration tests for Feature #4 (SM-2 Spaced Repetition Vocabulary Book,
//! dedicated `vocab_cards` table, and idempotent migration) and Feature #6b (Sentence-Level
//! Translation Memory engine and SQLite `translation_memory` storage).

use bluefeather_translator::core::history::{
    export_srs_anki_tsv, normalize_vocab_term, HistoryStore, VocabCardUpsert, VocabFilter,
    VocabSrsStats,
};
use bluefeather_translator::core::rich_text::RichText;
use bluefeather_translator::core::srs::{
    apply_sm2, format_due_status, format_interval_preview, is_due, is_mastered, ReviewGrade,
    SrsState, AGAIN_DELAY_SECS, DEFAULT_EASE_FACTOR, MAX_EASE_FACTOR, MIN_EASE_FACTOR,
    SECS_PER_DAY,
};
use bluefeather_translator::core::tm::{
    find_best_tm_match, format_tm_prompt_hints, normalize_for_tm, similarity_score,
    split_sentences, TmMatch,
};
use std::ffi::{c_char, c_int, c_void, CString};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::core::{w, PCSTR};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "bf-srs-tm-{tag}-{}-{nanos}",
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

fn exec_raw_sqlite(db_path: &Path, sql: &str) {
    type OpenV2 = unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
    type CloseV2 = unsafe extern "C" fn(*mut c_void) -> c_int;
    type Exec = unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        Option<extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>,
        *mut c_void,
        *mut *mut c_char,
    ) -> c_int;
    type Free = unsafe extern "C" fn(*mut c_void);

    unsafe {
        let module = LoadLibraryW(w!("winsqlite3.dll")).expect("load winsqlite3.dll");
        let open_v2: OpenV2 = std::mem::transmute(
            GetProcAddress(module, PCSTR(c"sqlite3_open_v2".as_ptr().cast())).unwrap(),
        );
        let close_v2: CloseV2 = std::mem::transmute(
            GetProcAddress(module, PCSTR(c"sqlite3_close_v2".as_ptr().cast())).unwrap(),
        );
        let exec: Exec = std::mem::transmute(
            GetProcAddress(module, PCSTR(c"sqlite3_exec".as_ptr().cast())).unwrap(),
        );
        let free: Free = std::mem::transmute(
            GetProcAddress(module, PCSTR(c"sqlite3_free".as_ptr().cast())).unwrap(),
        );

        let path_c = CString::new(db_path.to_string_lossy().as_bytes()).unwrap();
        let mut db: *mut c_void = std::ptr::null_mut();
        let rc = open_v2(path_c.as_ptr(), &mut db, 6, std::ptr::null());
        assert_eq!(rc, 0, "sqlite3_open_v2 failed");

        let sql_c = CString::new(sql).unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        let erc = exec(db, sql_c.as_ptr(), None, std::ptr::null_mut(), &mut err);
        if !err.is_null() {
            let msg = std::ffi::CStr::from_ptr(err).to_string_lossy().into_owned();
            free(err as *mut c_void);
            let _ = close_v2(db);
            panic!("sqlite3_exec failed ({erc}): {msg}");
        }
        assert_eq!(erc, 0);
        let _ = close_v2(db);
    }
}

// ===========================================================================
// 1. SM-2 Spaced Repetition Algorithm Tests
// ===========================================================================

#[test]
fn sm2_all_four_grades_ease_bounds_and_lapse_reset() {
    let t0 = 1_700_000_000i64;
    let init = SrsState::default();
    assert!((init.ease_factor - DEFAULT_EASE_FACTOR).abs() < 1e-9);
    assert!(is_due(&init, t0));
    assert_eq!(format_due_status(&init, t0), "新词");

    // --- Good path: rep 0 -> 1d -> 6d -> round(6 * 2.5)=15d -> round(15 * 2.5)=38d ---
    let g1 = apply_sm2(&init, ReviewGrade::Good, t0);
    assert_eq!(g1.repetitions, 1);
    assert_eq!(g1.interval_days, 1);
    assert_eq!(g1.due_at, t0 + SECS_PER_DAY);
    assert_eq!(g1.last_reviewed_at, t0);
    assert!((g1.ease_factor - 2.5).abs() < 1e-9);

    let g2 = apply_sm2(&g1, ReviewGrade::Good, t0 + SECS_PER_DAY);
    assert_eq!(g2.repetitions, 2);
    assert_eq!(g2.interval_days, 6);
    assert_eq!(g2.due_at, t0 + 7 * SECS_PER_DAY);

    let g3 = apply_sm2(&g2, ReviewGrade::Good, t0 + 7 * SECS_PER_DAY);
    assert_eq!(g3.repetitions, 3);
    assert_eq!(g3.interval_days, 15);
    assert!(!is_mastered(&g3));

    let g4 = apply_sm2(&g3, ReviewGrade::Good, t0 + 22 * SECS_PER_DAY);
    assert_eq!(g4.repetitions, 4);
    assert_eq!(g4.interval_days, 38);
    assert!(is_mastered(&g4));

    // --- Hard path: rep 0 -> 1d, rep >= 1 -> round(interval * 1.2).max(interval + 1), ef - 0.15 ---
    let h1 = apply_sm2(&init, ReviewGrade::Hard, t0);
    assert_eq!(h1.repetitions, 1);
    assert_eq!(h1.interval_days, 1);
    assert!((h1.ease_factor - 2.35).abs() < 1e-9);

    let h2 = apply_sm2(&h1, ReviewGrade::Hard, t0 + SECS_PER_DAY);
    assert_eq!(h2.repetitions, 2);
    assert_eq!(h2.interval_days, 2); // round(1 * 1.2)=1 -> clamped to 1+1=2
    assert!((h2.ease_factor - 2.20).abs() < 1e-9);

    let h3 = apply_sm2(&g2, ReviewGrade::Hard, t0 + 7 * SECS_PER_DAY);
    assert_eq!(h3.repetitions, 3);
    assert_eq!(h3.interval_days, 7); // round(6 * 1.2) = 7
    assert!((h3.ease_factor - 2.35).abs() < 1e-9);

    // --- Easy path: rep 0 -> 4d, rep 1 -> 10d, rep >= 2 -> round(ivl * ef * 1.3), ef + 0.15 capped at 3.5 ---
    let e1 = apply_sm2(&init, ReviewGrade::Easy, t0);
    assert_eq!(e1.repetitions, 1);
    assert_eq!(e1.interval_days, 4);
    assert!((e1.ease_factor - 2.65).abs() < 1e-9);

    let e2 = apply_sm2(&e1, ReviewGrade::Easy, t0 + 4 * SECS_PER_DAY);
    assert_eq!(e2.repetitions, 2);
    assert_eq!(e2.interval_days, 10);
    assert!((e2.ease_factor - 2.80).abs() < 1e-9);

    let e3 = apply_sm2(&e2, ReviewGrade::Easy, t0 + 14 * SECS_PER_DAY);
    assert_eq!(e3.repetitions, 3);
    assert_eq!(e3.interval_days, 36); // round(10 * 2.80 * 1.3) = round(36.4) = 36
    assert!((e3.ease_factor - 2.95).abs() < 1e-9);

    // Repeated Easy caps ease factor at MAX_EASE_FACTOR (3.5)
    let mut ceiling = e3;
    for step in 0..10 {
        ceiling = apply_sm2(&ceiling, ReviewGrade::Easy, t0 + (step + 20) * SECS_PER_DAY);
    }
    assert!((ceiling.ease_factor - MAX_EASE_FACTOR).abs() < 1e-9);

    // --- Again path: resets repetitions to 0, lapses += 1, due in 10 min, ef floor 1.3 ---
    let mut lapsed = g4;
    for step in 0..10 {
        lapsed = apply_sm2(&lapsed, ReviewGrade::Again, t0 + step * 1000);
        assert_eq!(lapsed.repetitions, 0);
        assert_eq!(lapsed.interval_days, 0);
        assert_eq!(lapsed.due_at, t0 + step * 1000 + AGAIN_DELAY_SECS);
        assert_eq!(lapsed.lapses, (step + 1) as u32);
    }
    assert!((lapsed.ease_factor - MIN_EASE_FACTOR).abs() < 1e-9);
    assert!(!is_mastered(&lapsed));
    assert!(!is_due(&lapsed, lapsed.last_reviewed_at + 300));
    assert!(is_due(&lapsed, lapsed.last_reviewed_at + AGAIN_DELAY_SECS));

    // Preview formatting across minutes, days, months, and years
    assert_eq!(format_interval_preview(&init, ReviewGrade::Again, t0), "10 分钟");
    assert_eq!(format_interval_preview(&init, ReviewGrade::Good, t0), "1 天");
    assert_eq!(format_interval_preview(&g1, ReviewGrade::Good, t0), "6 天");
    assert_eq!(format_interval_preview(&g2, ReviewGrade::Good, t0), "15 天");
    let sixty_day = SrsState {
        ease_factor: 2.5,
        interval_days: 24,
        repetitions: 3,
        lapses: 0,
        due_at: t0,
        last_reviewed_at: t0 - 24 * SECS_PER_DAY,
    };
    assert_eq!(format_interval_preview(&sixty_day, ReviewGrade::Good, t0), "2 个月");
    let year_card = SrsState {
        ease_factor: 2.5,
        interval_days: 200,
        repetitions: 6,
        lapses: 0,
        due_at: t0,
        last_reviewed_at: t0 - 200 * SECS_PER_DAY,
    };
    assert!(format_interval_preview(&year_card, ReviewGrade::Good, t0).ends_with('年'));
}

// ===========================================================================
// 2. `vocab_cards` Table, Idempotent Migration, CRUD & Review Persistence
// ===========================================================================

#[test]
fn vocab_cards_idempotent_migration_preserves_mastered_and_never_overwrites_srs() {
    let tmp = TempDir::new("vocab-migration");
    let db_path = tmp.0.join("legacy.sqlite3");

    // Create a legacy v2.3 DB with `history` rows (word, mastered word_card, starred phrase,
    // regular long sentence) and NO `vocab_cards` table.
    exec_raw_sqlite(
        &db_path,
        "CREATE TABLE history (
            id INTEGER PRIMARY KEY,
            created_at TEXT NOT NULL,
            source TEXT NOT NULL,
            source_spans TEXT NOT NULL,
            result TEXT NOT NULL,
            result_spans TEXT NOT NULL,
            target TEXT NOT NULL,
            model_label TEXT NOT NULL,
            kind TEXT NOT NULL,
            favourite INTEGER NOT NULL DEFAULT 0,
            segments TEXT NOT NULL DEFAULT '[]',
            mastered INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE cache (
            key TEXT PRIMARY KEY,
            result TEXT NOT NULL,
            result_spans TEXT NOT NULL,
            accessed INTEGER NOT NULL,
            segments TEXT NOT NULL DEFAULT '[]'
        );
        INSERT INTO history VALUES (
            1, '2026-11-01T10:00:00+00:00', 'Serendipity', '[]',
            '[音标] /ˌserənˈdɪpəti/\n[释义] n. |  | 机缘巧合；意外发现', '[]',
            'zh', 'Local', 'word', 0, '[]', 0
        );
        INSERT INTO history VALUES (
            2, '2026-11-02T10:00:00+00:00', 'ephemeral', '[]',
            '[音标] /ɪˈfemərəl/\n[释义] adj. |  | 短暂的；瞬息的', '[]',
            'zh', 'Cloud', 'word_card', 1, '[]', 1
        );
        INSERT INTO history VALUES (
            3, '2026-11-03T10:00:00+00:00', 'take for granted', '[]',
            '认为理所当然', '[]',
            'zh', 'Cloud', 'translation', 1, '[]', 0
        );
        INSERT INTO history VALUES (
            4, '2026-11-04T10:00:00+00:00', 'This is an unstarred regular sentence that should not enter vocab.', '[]',
            '这是一句未收藏的普通翻译。', '[]',
            'zh', 'Cloud', 'translation', 0, '[]', 0
        );
        INSERT INTO history VALUES (
            5, '2026-11-05T10:00:00+00:00', '  serendipity  ', '[]',
            '[音标] /ˌserənˈdɪpəti/\n[释义] n. |  | 意外发现珍奇事物的运气', '[]',
            'zh', 'Cloud', 'word', 0, '[]', 0
        );",
    );

    let t_now = 1_795_000_000i64;
    let store = HistoryStore::open(Some(&db_path)).unwrap();

    // Expect 3 unique migrated cards: serendipity (deduplicated to newest id=5), ephemeral (mastered),
    // and starred phrase "take for granted". Regular unstarred translation excluded.
    let all = store
        .list_srs_vocab_cards(VocabFilter::All, "", t_now, 100)
        .unwrap();
    assert_eq!(all.len(), 3);

    let ser = all
        .iter()
        .find(|c| c.normalized_term == "serendipity")
        .expect("serendipity migrated");
    assert_eq!(ser.phonetic, "/ˌserənˈdɪpəti/");
    assert_eq!(ser.source_translation_id, Some(5));
    assert!(!ser.mastered);
    assert!(ser.definition.contains("意外发现珍奇事物的运气"));

    let eph = all
        .iter()
        .find(|c| c.normalized_term == "ephemeral")
        .expect("ephemeral migrated");
    assert!(eph.mastered, "legacy mastered=1 must be respected");
    assert!(eph.srs.interval_days >= 21);

    let phrase = all
        .iter()
        .find(|c| c.normalized_term == "take for granted")
        .expect("starred short phrase migrated");
    assert!(!phrase.mastered);

    // Review `serendipity` twice with Good -> interval = 6 days, repetitions = 2
    let r1 = store
        .record_vocab_review(ser.id, ReviewGrade::Good, t_now)
        .unwrap();
    let r2 = store
        .record_vocab_review(r1.id, ReviewGrade::Good, t_now + SECS_PER_DAY)
        .unwrap();
    assert_eq!(r2.srs.interval_days, 6);
    assert_eq!(r2.srs.repetitions, 2);
    drop(store);

    // Reopen database twice to confirm migration is 100% idempotent and preserves SM-2 progress
    let reopened = HistoryStore::open(Some(&db_path)).unwrap();
    let all2 = reopened
        .list_srs_vocab_cards(VocabFilter::All, "", t_now + SECS_PER_DAY, 100)
        .unwrap();
    assert_eq!(all2.len(), 3, "re-migration must not duplicate rows");

    let ser2 = reopened.get_vocab_card(ser.id).unwrap().unwrap();
    assert_eq!(ser2.srs.interval_days, 6);
    assert_eq!(ser2.srs.repetitions, 2);
    assert_eq!(ser2.srs.due_at, t_now + 7 * SECS_PER_DAY);
}

#[test]
fn vocab_cards_crud_due_queue_search_mastery_sync_and_anki_export() {
    let tmp = TempDir::new("vocab-crud-srs");
    let db_path = tmp.0.join("srs.sqlite3");
    let store = HistoryStore::open(Some(&db_path)).unwrap();
    let t0 = 1_750_000_000i64;

    assert_eq!(
        store.vocab_srs_stats(t0),
        VocabSrsStats {
            total: 0,
            due_now: 0,
            learning: 0,
            mastered: 0,
        }
    );

    // Recording a word via `HistoryStore::record` auto-syncs into `vocab_cards`
    let tx_id = store
        .record(
            &RichText::plain("ubiquitous"),
            &RichText::plain("[音标] /juːˈbɪkwɪtəs/\n[释义] adj. |  | 无处不在的"),
            "zh",
            "Cloud",
            "word",
            &[],
        )
        .unwrap()
        .unwrap();

    // Direct upsert of another card + re-upsert normalization deduplication
    let card_b = store
        .upsert_vocab_card(
            &VocabCardUpsert {
                term: "  Resilient ",
                source_lang: "en",
                target_lang: "zh",
                phonetic: "/rɪˈzɪliənt/",
                definition: "adj. 有韧性的",
                card_payload: "[音标] /rɪˈzɪliənt/\n[释义] adj. |  | 有韧性的",
                source_translation_id: None,
            },
            t0,
        )
        .unwrap();
    assert_eq!(card_b.normalized_term, normalize_vocab_term("Resilient"));

    // Review card_b once, then re-upsert updated definition -> SM-2 state must NOT be wiped!
    let reviewed_b = store
        .record_vocab_review(card_b.id, ReviewGrade::Easy, t0)
        .unwrap();
    assert_eq!(reviewed_b.srs.interval_days, 4);
    assert_eq!(reviewed_b.srs.repetitions, 1);

    let re_upserted = store
        .upsert_vocab_card(
            &VocabCardUpsert {
                term: "resilient",
                source_lang: "en",
                target_lang: "zh",
                phonetic: "/rɪˈzɪliənt/",
                definition: "adj. 有韧性的；可迅速恢复的",
                card_payload: "",
                source_translation_id: None,
            },
            t0 + 60,
        )
        .unwrap();
    assert_eq!(re_upserted.id, card_b.id);
    assert_eq!(re_upserted.srs.interval_days, 4);
    assert_eq!(re_upserted.srs.repetitions, 1);
    assert_eq!(re_upserted.definition, "adj. 有韧性的；可迅速恢复的");

    // Stats at t0 + 60: 2 total, 1 due now (ubiquitous), 2 learning, 0 mastered
    let stats = store.vocab_srs_stats(t0 + 60);
    assert_eq!(
        stats,
        VocabSrsStats {
            total: 2,
            due_now: 1,
            learning: 2,
            mastered: 0,
        }
    );

    let due_cards = store
        .list_srs_vocab_cards(VocabFilter::Due, "", t0 + 60, 50)
        .unwrap();
    assert_eq!(due_cards.len(), 1);
    assert_eq!(due_cards[0].normalized_term, "ubiquitous");
    assert_eq!(due_cards[0].source_translation_id, Some(tx_id));

    // Substring search matches phonetic & definition
    let found_phonetic = store
        .list_srs_vocab_cards(VocabFilter::All, "rɪˈzɪliənt", t0 + 60, 50)
        .unwrap();
    assert_eq!(found_phonetic.len(), 1);
    assert_eq!(found_phonetic[0].id, card_b.id);

    // Drive `ubiquitous` to mastered (>= 21 days) via Easy -> Easy -> Easy (4d -> 10d -> 36d)
    let u_id = due_cards[0].id;
    let u1 = store.record_vocab_review(u_id, ReviewGrade::Easy, t0).unwrap();
    assert!(!u1.mastered);
    let u2 = store
        .record_vocab_review(u_id, ReviewGrade::Easy, t0 + 4 * SECS_PER_DAY)
        .unwrap();
    assert!(!u2.mastered);
    let u3 = store
        .record_vocab_review(u_id, ReviewGrade::Easy, t0 + 14 * SECS_PER_DAY)
        .unwrap();
    assert!(u3.mastered, "interval {}d should mark mastered", u3.srs.interval_days);

    // Verify SM-2 mastered card retains its linked `source_translation_id`
    let mastered_cards = store
        .list_srs_vocab_cards(VocabFilter::Mastered, "", t0 + 15 * SECS_PER_DAY, 100)
        .unwrap();
    assert_eq!(mastered_cards.len(), 1);
    assert_eq!(mastered_cards[0].source_translation_id, Some(tx_id));

    let stats_after = store.vocab_srs_stats(t0 + 15 * SECS_PER_DAY);
    assert_eq!(stats_after.total, 2);
    assert_eq!(stats_after.mastered, 1);
    assert_eq!(stats_after.learning, 1);
    assert_eq!(stats_after.due_now, 1); // card_b became due at t0 + 4d

    // Export SM-2 cards to Anki TSV cleanly
    let all_srs = store
        .list_srs_vocab_cards(VocabFilter::All, "", t0 + 15 * SECS_PER_DAY, 100)
        .unwrap();
    let tsv_path = tmp.0.join("srs_anki.tsv");
    let exported = export_srs_anki_tsv(&tsv_path, &all_srs).unwrap();
    assert_eq!(exported, 2);
    let tsv = fs::read_to_string(&tsv_path).unwrap();
    assert!(tsv.contains("ubiquitous  /juːˈbɪkwɪtəs/\t"));
    assert!(tsv.contains("mastered"));

    // Lapse `ubiquitous` with Again -> unmasters both `vocab_cards` and legacy `history`
    let u_lapsed = store
        .record_vocab_review(u_id, ReviewGrade::Again, t0 + 50 * SECS_PER_DAY)
        .unwrap();
    assert!(!u_lapsed.mastered);
    assert_eq!(u_lapsed.srs.lapses, 1);
    assert!(store
        .list_srs_vocab_cards(VocabFilter::Mastered, "", t0 + 50 * SECS_PER_DAY, 100)
        .unwrap()
        .is_empty());

    // Delete card_b
    store.delete_vocab_card(card_b.id).unwrap();
    assert!(store.get_vocab_card(card_b.id).unwrap().is_none());
    assert_eq!(store.vocab_srs_stats(t0 + 50 * SECS_PER_DAY).total, 1);
}

// ===========================================================================
// 3. Sentence-Level TM Splitting, Similarity, Ranking & Prompt Hints
// ===========================================================================

#[test]
fn tm_sentence_splitting_handles_english_cjk_abbreviations_versions_and_urls() {
    let en = "Upgrade to v2.3.3 today! See e.g. https://bluefeather.app/v2.3/docs.html for details. Dr. Smith and Mr. Chen noted i.e. 3.14 works. Really?! Yes.";
    let sents = split_sentences(en);
    assert_eq!(
        sents,
        vec![
            "Upgrade to v2.3.3 today!",
            "See e.g. https://bluefeather.app/v2.3/docs.html for details.",
            "Dr. Smith and Mr. Chen noted i.e. 3.14 works.",
            "Really?!",
            "Yes.",
        ]
    );

    let zh = "蓝羽翻译支持本地与云端引擎。速度很快！你喜欢吗？支持术语表；支持记忆库\n第二段内容。";
    let zh_sents = split_sentences(zh);
    assert_eq!(
        zh_sents,
        vec![
            "蓝羽翻译支持本地与云端引擎。",
            "速度很快！",
            "你喜欢吗？",
            "支持术语表；",
            "支持记忆库",
            "第二段内容。",
        ]
    );

    // Closing quotes stay attached to their sentence
    let quoted = "He whispered \"Hello world.\" Then he left.";
    assert_eq!(
        split_sentences(quoted),
        vec!["He whispered \"Hello world.\"", "Then he left."]
    );
}

#[test]
fn tm_normalization_similarity_ranking_and_prompt_hint_formatting() {
    assert_eq!(normalize_for_tm("  Hello\t  WORLD\n  "), "hello world");
    assert_eq!(normalize_for_tm("  你好   世界 "), "你好 世界");

    // Symmetry and bounds
    let s1 = similarity_score(
        "Multiple sequence alignments reveal conserved domains.",
        "Multiple sequence alignment reveals conserved domains.",
    );
    let s2 = similarity_score(
        "Multiple sequence alignment reveals conserved domains.",
        "Multiple sequence alignments reveal conserved domains.",
    );
    assert!((s1 - s2).abs() < 1e-9);
    assert!(s1 >= 0.85, "near-identical English should score >= 0.85, got {s1}");

    let zh_sim = similarity_score(
        "点击设置按钮可以切换云端翻译引擎。",
        "点击设置按钮即可切换云端翻译引擎。",
    );
    assert!(zh_sim >= 0.80, "near-identical CJK should score >= 0.80, got {zh_sim}");

    let low = similarity_score("Good morning everyone.", "Database indexing improves latency.");
    assert!(low < 0.30, "unrelated sentences should score < 0.30, got {low}");

    // Exact fast-path + hit_count tie-break + fuzzy match + below-threshold miss
    let candidates = vec![
        (
            "Check the network connection.".to_string(),
            "检查网络连接。".to_string(),
            1,
        ),
        (
            "Check the network connection.".to_string(),
            "请检查网络连接。".to_string(),
            4,
        ),
        (
            "Check the database connection.".to_string(),
            "检查数据库连接。".to_string(),
            2,
        ),
    ];

    let exact = find_best_tm_match("  check   the NETWORK connection. ", &candidates, 0.78)
        .expect("exact hit");
    assert!(exact.exact);
    assert!((exact.score - 1.0).abs() < 1e-9);
    assert_eq!(exact.hit_count, 4);
    assert_eq!(exact.target, "请检查网络连接。");

    let fuzzy = find_best_tm_match("Check the database connections!", &candidates, 0.78)
        .expect("fuzzy hit");
    assert!(!fuzzy.exact);
    assert!(fuzzy.score >= 0.78);
    assert_eq!(fuzzy.target, "检查数据库连接。");

    assert!(find_best_tm_match("Completely unrelated topic.", &candidates, 0.78).is_none());

    // Prompt hints deduplicate, sanitize newlines, and cap at max_hints
    let hints = format_tm_prompt_hints(
        &[
            TmMatch {
                source: "Line one\nwith newline".into(),
                target: "带换行的\t译文".into(),
                score: 0.91,
                exact: false,
                hit_count: 2,
            },
            TmMatch {
                source: "line one with newline".into(), // duplicate after normalize
                target: "重复项".into(),
                score: 0.90,
                exact: false,
                hit_count: 1,
            },
            TmMatch {
                source: "Second reference sentence.".into(),
                target: "第二条参考译文。".into(),
                score: 0.84,
                exact: false,
                hit_count: 1,
            },
            TmMatch {
                source: "Third should be capped.".into(),
                target: "第三条被截断。".into(),
                score: 0.80,
                exact: false,
                hit_count: 1,
            },
        ],
        2,
    );
    assert!(hints.contains("参考翻译记忆"));
    assert!(hints.contains("Line one with newline"));
    assert!(hints.contains("91%"));
    assert!(hints.contains("Second reference sentence."));
    assert!(!hints.contains("重复项"));
    assert!(!hints.contains("Third should be capped."));
    assert!(format_tm_prompt_hints(&[], 3).is_empty());
}

// ===========================================================================
// 4. SQLite `translation_memory` Record, Lookup, Isolation & Pruning Cap
// ===========================================================================

#[test]
fn sqlite_translation_memory_record_lookup_isolation_and_pruning_cap() {
    let tmp = TempDir::new("sqlite-tm");
    let db_path = tmp.0.join("tm.sqlite3");
    let store = HistoryStore::open(Some(&db_path)).unwrap().with_max_tm(5);

    assert_eq!(store.tm_entry_count(), 0);

    // Aligned 2-sentence record stores both individual sentences AND the 2-sentence whole segment (3 rows)
    let stored = store
        .record_sentence_tm(
            "Open the settings dialog. Click save to apply changes.",
            "打开设置对话框。点击保存以应用更改。",
            "zh",
            "standard",
        )
        .unwrap();
    assert_eq!(stored, 3);
    assert_eq!(store.tm_entry_count(), 3);

    // Re-recording the first sentence increments hit_count without adding a new row
    store
        .record_sentence_tm(
            "  open the SETTINGS dialog. ",
            "打开设置对话框。",
            "zh",
            "standard",
        )
        .unwrap();
    assert_eq!(store.tm_entry_count(), 3);

    // Mixed lookup: sentence 1 exact hit (hit_count = 2), sentence 2 fuzzy hit!
    let matches = store.lookup_sentence_tm(
        "Open the settings dialog. Click save to apply your changes.",
        "zh",
        "standard",
        0.78,
    );
    assert_eq!(matches.len(), 2);
    assert!(matches[0].1.exact);
    assert_eq!(matches[0].1.hit_count, 2);
    assert_eq!(matches[0].1.target, "打开设置对话框。");
    assert!(!matches[1].1.exact);
    assert!(matches[1].1.score >= 0.78);
    assert_eq!(matches[1].1.target, "点击保存以应用更改。");

    // Different target_lang or tone must NOT cross-contaminate lookups
    assert!(store
        .lookup_sentence_tm("Open the settings dialog.", "ja", "standard", 0.78)
        .is_empty());
    assert!(store
        .lookup_sentence_tm("Open the settings dialog.", "zh", "academic", 0.78)
        .is_empty());

    // Record academic tone variant and confirm isolation
    store
        .record_sentence_tm(
            "Open the settings dialog.",
            "开启系统配置窗口。",
            "zh",
            "academic",
        )
        .unwrap();
    let acad = store.lookup_sentence_tm("Open the settings dialog.", "zh", "academic", 0.78);
    assert_eq!(acad.len(), 1);
    assert_eq!(acad[0].1.target, "开启系统配置窗口。");

    // Pruning cap (`max_tm = 5`): insert 4 more distinct entries -> total stays capped at 5
    for i in 0..4 {
        store
            .record_sentence_tm(
                &format!("Sentence number {i} for pruning test."),
                &format!("用于裁剪测试的第 {i} 句。"),
                "zh",
                "standard",
            )
            .unwrap();
    }
    assert_eq!(store.tm_entry_count(), 5);

    // Clear TM removes all rows cleanly
    store.clear_tm().unwrap();
    assert_eq!(store.tm_entry_count(), 0);
}
