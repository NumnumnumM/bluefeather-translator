//! Wave 1 Track C tests: Vocabulary Book `mastered` migration, card filtering & stats,
//! Anki `.tsv` export (header, sanitization, formula neutralization, atomic write, empty list),
//! and compile-time verification of Vocab Flashcard Review & Multi-Engine Compare dialog APIs.

use bluefeather_translator::core::history::{
    export_anki_tsv, HistoryStore, VocabCard, VocabFilter,
};
use bluefeather_translator::core::rich_text::RichText;
use bluefeather_translator::ui::dialogs::{
    open_compare_dialog_with_events, open_vocab_review_dialog, pick_anki_export_file,
    pick_image_or_doc_file, CompareEvent, CompareUpdate,
};
use bluefeather_translator::ui::palette::Palette;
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

    // First open migrates `mastered`
    let store = HistoryStore::open(Some(&db_path)).unwrap();
    assert_eq!(store.vocab_stats().unwrap(), (2, 0));

    let all = store.list_vocab_cards(VocabFilter::All).unwrap();
    assert_eq!(all.len(), 2);
    // Ordered newest-first (id DESC)
    assert_eq!(all[0].id, 2);
    assert_eq!(all[0].word, "ephemeral");
    assert!(!all[0].mastered);
    assert_eq!(all[1].id, 1);
    assert_eq!(all[1].word, "serendipity");
    assert!(!all[1].mastered);

    // Mark id=1 mastered and reopen to confirm idempotent migration & persistence
    store.set_mastered(1, true).unwrap();
    drop(store);

    let reopened = HistoryStore::open(Some(&db_path)).unwrap();
    assert_eq!(reopened.vocab_stats().unwrap(), (2, 1));
    let mastered = reopened.list_vocab_cards(VocabFilter::Mastered).unwrap();
    assert_eq!(mastered.len(), 1);
    assert_eq!(mastered[0].id, 1);
    assert!(mastered[0].mastered);

    let unmastered = reopened.list_vocab_cards(VocabFilter::Unmastered).unwrap();
    assert_eq!(unmastered.len(), 1);
    assert_eq!(unmastered[0].id, 2);
    assert!(!unmastered[0].mastered);
}

#[test]
fn vocab_filtering_mastered_toggles_stats_and_wal_visibility() {
    let tmp = TempDir::new("vocab-crud");
    let db_path = tmp.0.join("vocab.sqlite3");
    let store = HistoryStore::open(Some(&db_path)).unwrap();

    // Empty database
    assert_eq!(store.vocab_stats().unwrap(), (0, 0));
    assert!(store.list_vocab_cards(VocabFilter::All).unwrap().is_empty());
    assert!(store.list_vocab_cards(VocabFilter::Unmastered).unwrap().is_empty());
    assert!(store.list_vocab_cards(VocabFilter::Mastered).unwrap().is_empty());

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
    assert_eq!(store.vocab_stats().unwrap(), (0, 0));

    // Record 3 word cards (mix of "word" and "word_card")
    let id1 = store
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
    let id2 = store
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
    let id3 = store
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

    assert_eq!(store.vocab_stats().unwrap(), (3, 0));
    assert_eq!(store.list_vocab_cards(VocabFilter::All).unwrap().len(), 3);
    assert_eq!(
        store.list_vocab_cards(VocabFilter::Unmastered).unwrap().len(),
        3
    );
    assert_eq!(
        store.list_vocab_cards(VocabFilter::Mastered).unwrap().len(),
        0
    );

    // Verify a second WAL connection (as used by open_vocab_review_dialog) sees and persists writes
    let peer = HistoryStore::open(Some(&db_path)).unwrap();
    peer.set_mastered(id1, true).unwrap();
    peer.set_mastered(id3, true).unwrap();

    assert_eq!(store.vocab_stats().unwrap(), (3, 2));
    let mastered = store.list_vocab_cards(VocabFilter::Mastered).unwrap();
    assert_eq!(
        mastered.iter().map(|c| c.id).collect::<Vec<_>>(),
        vec![id3, id1]
    );
    let unmastered = store.list_vocab_cards(VocabFilter::Unmastered).unwrap();
    assert_eq!(unmastered.len(), 1);
    assert_eq!(unmastered[0].id, id2);
    assert_eq!(unmastered[0].word, "resilient");
    assert_eq!(unmastered[0].target, "zh");
    assert!(!unmastered[0].created_at.is_empty());

    // Toggle back to unmastered
    store.set_mastered(id1, false).unwrap();
    assert_eq!(peer.vocab_stats().unwrap(), (3, 1));
    assert_eq!(
        peer.list_vocab_cards(VocabFilter::Unmastered)
            .unwrap()
            .iter()
            .map(|c| c.id)
            .collect::<Vec<_>>(),
        vec![id2, id1]
    );
}

#[test]
fn export_anki_tsv_header_sanitization_formula_guard_atomic_and_empty() {
    let tmp = TempDir::new("anki-export");
    let out_path = tmp.0.join("deck.tsv");

    // 1. Empty list writes valid Anki header and returns Ok(0)
    let empty_count = export_anki_tsv(&out_path, &[]).unwrap();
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
    let cards = vec![
        VocabCard {
            id: 1,
            word: "serendipity\tword".into(),
            definition: "n. 意外发现\r\n例句：\tFinding this\x07 was pure\x00 serendipity.\rEnd".into(),
            target: "zh".into(),
            mastered: false,
            created_at: "2026-12-08T00:00:00+00:00".into(),
        },
        VocabCard {
            id: 2,
            word: "=CMD('calc')".into(),
            definition: "\t+SUM(A1:A2)".into(),
            target: "en".into(),
            mastered: true,
            created_at: "2026-12-08T00:01:00+00:00".into(),
        },
        VocabCard {
            id: 3,
            word: "  -formula".into(),
            definition: "@HYPERLINK(\"http://example.com\")".into(),
            target: "ja\t \n".into(),
            mastered: true,
            created_at: "2026-12-08T00:02:00+00:00".into(),
        },
    ];

    // Atomic overwrite over existing file
    let count = export_anki_tsv(&out_path, &cards).unwrap();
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
    type CompareEventFn = fn(CompareEvent);
    type CompareDialogFn = fn(
        HWND,
        &str,
        &str,
        &str,
        &[String],
        &str,
        Palette,
        CompareRunFn,
        CompareEventFn,
    ) -> Option<String>;
    let _compare_fn: CompareDialogFn =
        open_compare_dialog_with_events::<CompareRunFn, CompareEventFn>;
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
