//! Wave 1 Track C tests: Vocabulary Book `mastered` migration, card filtering & stats,
//! Anki `.tsv` export (header, sanitization, formula neutralization, atomic write, empty list),
//! and compile-time verification of Vocab Flashcard Review & Multi-Engine Compare dialog APIs.

use bluefeather_translator::core::config::DisplaySettings;
use bluefeather_translator::core::history::{
    export_srs_anki_tsv, now_unix_secs, HistoryStore, SrsVocabCard, VocabFilter,
};
use bluefeather_translator::core::rich_text::RichText;
use bluefeather_translator::core::srs::{ReviewGrade, SrsState, SECS_PER_DAY};
use bluefeather_translator::ui::dialogs::{
    open_compare_dialog_with_preview, open_vocab_review_dialog, pick_anki_export_file,
    pick_image_or_doc_file, CompareUpdate,
};
use bluefeather_translator::ui::palette::Palette;
use bluefeather_translator::ui::webview_preview::{AssetResolver, WebViewEnvHub};
use std::ffi::{c_char, c_int, c_void, CString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::core::{w, PCSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "bf-wave1-vocab-{tag}-{}-{nanos}",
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

/// Create a legacy SQLite database directly via Windows' built-in `winsqlite3.dll`
/// (with no `mastered` column on `history`) to verify idempotent schema migration.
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
        // SQLITE_OPEN_READWRITE (2) | SQLITE_OPEN_CREATE (4)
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

#[test]
fn legacy_db_without_mastered_column_migrates_idempotently() {
    let tmp = TempDir::new("legacy-mastered");
    let db_path = tmp.0.join("legacy.sqlite3");

    // Simulate v2.1.0 DB: has `segments`, lacks `mastered`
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
            segments TEXT NOT NULL DEFAULT '[]'
        );
        CREATE TABLE cache (
            key TEXT PRIMARY KEY,
            result TEXT NOT NULL,
            result_spans TEXT NOT NULL,
            accessed INTEGER NOT NULL,
            segments TEXT NOT NULL DEFAULT '[]'
        );
        INSERT INTO history VALUES (
            1, '2026-12-01T08:00:00+00:00', 'serendipity', '[]', 'n. 意外发现珍奇事物的运气', '[]',
            'zh', 'Local', 'word', 0, '[]'
        );
        INSERT INTO history VALUES (
            2, '2026-12-01T08:05:00+00:00', 'ephemeral', '[]', 'adj. 短暂的；瞬息的', '[]',
            'zh', 'Local', 'word_card', 1, '[]'
        );
        INSERT INTO history VALUES (
            3, '2026-12-01T08:10:00+00:00', 'Hello world sentence.', '[]', '你好世界句子。', '[]',
            'zh', 'Local', 'translation', 0, '[]'
        );",
    );

    // First open migrates legacy word/word_card rows into SM-2 `vocab_cards`
    let t0 = now_unix_secs();
    let store = HistoryStore::open(Some(&db_path)).unwrap();
    let stats0 = store.vocab_srs_stats(t0);
    assert_eq!((stats0.total, stats0.mastered, stats0.learning), (2, 0, 2));

    let all = store
        .list_srs_vocab_cards(VocabFilter::All, "", t0, 100)
        .unwrap();
    assert_eq!(all.len(), 2);
    let serendipity_id = all
        .iter()
        .find(|c| c.term == "serendipity")
        .expect("serendipity migrated")
        .id;
    let ephemeral_id = all
        .iter()
        .find(|c| c.term == "ephemeral")
        .expect("ephemeral migrated")
        .id;
    assert!(all.iter().all(|c| !c.mastered));

    // Drive `serendipity` to mastered via SM-2 reviews (Easy -> Easy -> Easy: 4d -> 10d -> 36d)
    store
        .record_vocab_review(serendipity_id, ReviewGrade::Easy, t0)
        .unwrap();
    store
        .record_vocab_review(serendipity_id, ReviewGrade::Easy, t0 + 4 * SECS_PER_DAY)
        .unwrap();
    let mastered_card = store
        .record_vocab_review(serendipity_id, ReviewGrade::Easy, t0 + 14 * SECS_PER_DAY)
        .unwrap();
    assert!(mastered_card.mastered);
    drop(store);

    let t1 = t0 + 15 * SECS_PER_DAY;
    let reopened = HistoryStore::open(Some(&db_path)).unwrap();
    let stats1 = reopened.vocab_srs_stats(t1);
    assert_eq!((stats1.total, stats1.mastered, stats1.learning), (2, 1, 1));
    let mastered = reopened
        .list_srs_vocab_cards(VocabFilter::Mastered, "", t1, 100)
        .unwrap();
    assert_eq!(mastered.len(), 1);
    assert_eq!(mastered[0].id, serendipity_id);
    assert!(mastered[0].mastered);

    let learning = reopened
        .list_srs_vocab_cards(VocabFilter::Learning, "", t1, 100)
        .unwrap();
    assert_eq!(learning.len(), 1);
    assert_eq!(learning[0].id, ephemeral_id);
    assert!(!learning[0].mastered);
}

#[test]
fn vocab_filtering_mastered_toggles_stats_and_wal_visibility() {
    let tmp = TempDir::new("vocab-crud");
    let db_path = tmp.0.join("vocab.sqlite3");
    let store = HistoryStore::open(Some(&db_path)).unwrap();
    let t0 = now_unix_secs();

    // Empty database
    let empty_stats = store.vocab_srs_stats(t0);
    assert_eq!((empty_stats.total, empty_stats.mastered), (0, 0));
    assert!(store
        .list_srs_vocab_cards(VocabFilter::All, "", t0, 100)
        .unwrap()
        .is_empty());
    assert!(store
        .list_srs_vocab_cards(VocabFilter::Learning, "", t0, 100)
        .unwrap()
        .is_empty());
    assert!(store
        .list_srs_vocab_cards(VocabFilter::Mastered, "", t0, 100)
        .unwrap()
        .is_empty());

    // Record regular translation (must NOT show up in vocab book)
    store
        .record(
            &RichText::plain("Regular paragraph translation"),
            &RichText::plain("常规段落翻译"),
            "zh",
            "Hy-MT2",
            "translation",
            &[],
        )
        .unwrap();
    assert_eq!(store.vocab_srs_stats(t0).total, 0);

    // Record 3 word cards (mix of "word" and "word_card")
    store
        .record(
            &RichText::plain("ubiquitous"),
            &RichText::plain("adj. 无处不在的"),
            "zh",
            "Hy-MT2",
            "word",
            &[],
        )
        .unwrap()
        .unwrap();
    store
        .record(
            &RichText::plain("resilient"),
            &RichText::plain("adj. 有韧性的；可迅速恢复的"),
            "zh",
            "Cloud",
            "word",
            &[],
        )
        .unwrap()
        .unwrap();
    store
        .record(
            &RichText::plain("pragmatic"),
            &RichText::plain("adj. 务实的"),
            "en",
            "Cloud",
            "word_card",
            &[],
        )
        .unwrap()
        .unwrap();

    let s0 = store.vocab_srs_stats(t0 + 1);
    assert_eq!((s0.total, s0.mastered, s0.learning), (3, 0, 3));
    let all = store
        .list_srs_vocab_cards(VocabFilter::All, "", t0 + 1, 100)
        .unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(
        store
            .list_srs_vocab_cards(VocabFilter::Learning, "", t0 + 1, 100)
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        store
            .list_srs_vocab_cards(VocabFilter::Mastered, "", t0 + 1, 100)
            .unwrap()
            .len(),
        0
    );

    let card_id = |term: &str| {
        all.iter()
            .find(|c| c.term == term)
            .expect("card present")
            .id
    };
    let id1 = card_id("ubiquitous");
    let id2 = card_id("resilient");
    let id3 = card_id("pragmatic");

    // Verify a second WAL connection (as used by open_vocab_review_dialog) sees and persists writes
    let peer = HistoryStore::open(Some(&db_path)).unwrap();
    for id in [id1, id3] {
        peer.record_vocab_review(id, ReviewGrade::Easy, t0).unwrap();
        peer.record_vocab_review(id, ReviewGrade::Easy, t0 + 4 * SECS_PER_DAY)
            .unwrap();
        peer.record_vocab_review(id, ReviewGrade::Easy, t0 + 14 * SECS_PER_DAY)
            .unwrap();
    }

    let t1 = t0 + 15 * SECS_PER_DAY;
    let s1 = store.vocab_srs_stats(t1);
    assert_eq!((s1.total, s1.mastered, s1.learning), (3, 2, 1));
    let mastered = store
        .list_srs_vocab_cards(VocabFilter::Mastered, "", t1, 100)
        .unwrap();
    assert_eq!(mastered.len(), 2);
    assert!(mastered.iter().any(|c| c.id == id1));
    assert!(mastered.iter().any(|c| c.id == id3));
    let learning = store
        .list_srs_vocab_cards(VocabFilter::Learning, "", t1, 100)
        .unwrap();
    assert_eq!(learning.len(), 1);
    assert_eq!(learning[0].id, id2);
    assert_eq!(learning[0].term, "resilient");
    assert_eq!(learning[0].target_lang, "zh");
    assert!(learning[0].created_at > 0);

    // Lapse id1 back to learning via Again
    store
        .record_vocab_review(id1, ReviewGrade::Again, t1)
        .unwrap();
    let s2 = peer.vocab_srs_stats(t1);
    assert_eq!((s2.total, s2.mastered, s2.learning), (3, 1, 2));
    let learning2 = peer
        .list_srs_vocab_cards(VocabFilter::Learning, "", t1, 100)
        .unwrap();
    assert_eq!(learning2.len(), 2);
    assert!(learning2.iter().any(|c| c.id == id1));
    assert!(learning2.iter().any(|c| c.id == id2));
}

#[test]
fn export_anki_tsv_header_sanitization_formula_guard_atomic_and_empty() {
    let tmp = TempDir::new("anki-export");
    let out_path = tmp.0.join("deck.tsv");

    // 1. Empty list writes valid Anki header and returns Ok(0)
    let empty_count = export_srs_anki_tsv(&out_path, &[]).unwrap();
    assert_eq!(empty_count, 0);
    let empty_bytes = fs::read(&out_path).unwrap();
    assert!(
        !empty_bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
        "Anki TSV must not start with UTF-8 BOM"
    );
    let empty_text = String::from_utf8(empty_bytes).unwrap();
    assert!(empty_text.starts_with("#separator:tab\n#html:false\n"));
    let non_comment_lines: Vec<&str> = empty_text
        .lines()
        .filter(|l| !l.starts_with('#'))
        .collect();
    assert!(non_comment_lines.is_empty());

    // 2. Cards with tabs, CRLF/LF/CR newlines, control chars, and formula triggers
    let make_card = |id, term: &str, definition: &str, target: &str, mastered| SrsVocabCard {
        id,
        term: term.into(),
        normalized_term: term.to_lowercase(),
        source_lang: "en".into(),
        target_lang: target.into(),
        phonetic: String::new(),
        definition: definition.into(),
        card_payload: definition.into(),
        source_translation_id: None,
        srs: SrsState {
            ease_factor: 2.5,
            interval_days: 0,
            repetitions: 0,
            lapses: 0,
            due_at: 1_700_000_000,
            last_reviewed_at: 0,
        },
        mastered,
        created_at: 1_700_000_000,
        updated_at: 1_700_000_000,
    };
    let cards = vec![
        make_card(
            1,
            "serendipity\tword",
            "n. 意外发现\r\n例句：\tFinding this\x07 was pure\x00 serendipity.\rEnd",
            "zh",
            false,
        ),
        make_card(2, "=CMD('calc')", "\t+SUM(A1:A2)", "en", true),
        make_card(
            3,
            "  -formula",
            "@HYPERLINK(\"http://example.com\")",
            "ja\t \n",
            true,
        ),
    ];

    // Atomic overwrite over existing file
    let count = export_srs_anki_tsv(&out_path, &cards).unwrap();
    assert_eq!(count, 3);

    // Ensure no leftover temporary file from atomic_write_bytes
    let entries: Vec<String> = fs::read_dir(&tmp.0)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["deck.tsv".to_string()]);

    let raw = fs::read_to_string(&out_path).unwrap();
    assert!(raw.starts_with("#separator:tab\n#html:false\n"));
    let data_lines: Vec<&str> = raw.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(data_lines.len(), 3, "each card must occupy strictly one line");

    // Row 1: tabs -> spaces, newlines -> \n, control chars stripped
    let cols0: Vec<&str> = data_lines[0].split('\t').collect();
    assert_eq!(cols0.len(), 3);
    assert_eq!(cols0[0], "serendipity word");
    assert!(!cols0[1].contains('\t'));
    assert!(!cols0[1].contains('\r'));
    assert!(!cols0[1].contains('\x00'));
    assert!(!cols0[1].contains('\x07'));
    assert_eq!(
        cols0[1],
        "n. 意外发现\\n例句： Finding this was pure serendipity.\\nEnd"
    );
    assert!(cols0[2].contains("bluefeather"));
    assert!(cols0[2].contains("lang:zh"));
    assert!(!cols0[2].contains("mastered"));

    // Row 2: spreadsheet formulas neutralized (`=` and `\t+`)
    let cols1: Vec<&str> = data_lines[1].split('\t').collect();
    assert_eq!(cols1.len(), 3);
    assert!(cols1[0].starts_with("'=CMD"));
    assert!(cols1[1].starts_with("' +SUM"));
    assert!(cols1[2].contains("lang:en"));
    assert!(cols1[2].contains("mastered"));

    // Row 3: `-` and `@` neutralized, target tag whitespace/control stripped
    let cols2: Vec<&str> = data_lines[2].split('\t').collect();
    assert_eq!(cols2.len(), 3);
    assert!(cols2[0].starts_with("'  -formula"));
    assert!(cols2[1].starts_with("'@HYPERLINK"));
    assert_eq!(cols2[2], "bluefeather lang:ja mastered");
}

#[test]
fn dialog_and_picker_public_api_signatures_compile() {
    // Compile-time signature check without spawning modal UI windows.
    let _vocab_fn: fn(HWND, &HistoryStore, Palette, fn(&str)) = open_vocab_review_dialog::<fn(&str)>;
    type CompareRunFn = fn(String, Arc<AtomicBool>, mpsc::Sender<CompareUpdate>);
    type CompareDialogFn = fn(
        HWND,
        &str,
        &str,
        &str,
        &[String],
        &str,
        Palette,
        DisplaySettings,
        Option<(WebViewEnvHub, AssetResolver)>,
        CompareRunFn,
    ) -> Option<String>;
    let _compare_fn: CompareDialogFn = open_compare_dialog_with_preview::<CompareRunFn>;
    let _anki_picker: fn(HWND) -> Option<PathBuf> = pick_anki_export_file;
    let _media_picker: fn(HWND) -> Option<PathBuf> = pick_image_or_doc_file;

    // Exercise CompareUpdate variants
    let updates = [
        CompareUpdate::Partial("草稿".into()),
        CompareUpdate::Done {
            text: "精翻结果".into(),
            elapsed_ms: 420,
        },
        CompareUpdate::Error("timeout".into()),
    ];
    assert_eq!(updates.len(), 3);
}
