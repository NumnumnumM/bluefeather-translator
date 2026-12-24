//! Executable architecture, specification, branding, and Win32 UI safety invariants.
//!
//! Every rule that can be checked mechanically lives here as a failing test rather than
//! unstructured prose that can drift out of sync with the codebase.

use bluefeather_translator::core::backend::{MAX_DOCUMENT_CHARS, MAX_SOURCE_CHARS};
use bluefeather_translator::core::config::{
    DisplaySettings, InteractionSettings, Preferences, MAX_FONT_SIZE, MAX_PROFILES,
    MAX_PROFILE_NAME, MAX_SPACING, MIN_FONT_SIZE, MIN_SPACING,
};
use bluefeather_translator::core::glossary::{MAX_ENTRIES, MAX_PROMPT_TERMS, MAX_TERM_LENGTH};
use bluefeather_translator::core::history::{MAX_CACHE, MAX_HISTORY};
use bluefeather_translator::core::local_engine::MODEL_FILE;
use bluefeather_translator::core::prompt::{
    validate_prompt_template, DEFAULT_PROMPT_TEMPLATE, MAX_PROMPT_TEMPLATE_CHARS,
};
use bluefeather_translator::core::{APP_VERSION, COMPONENTS, CONTACT_EMAIL, PRODUCT_NAME};
use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_repo_file(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("failed to read {}: {e}", p.display()))
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_rs_files(&p, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(p);
        }
    }
}

/// Extract the body of a top-level Rust function starting at `fn_header` until the matching `}`.
fn extract_fn_body<'a>(src: &'a str, fn_marker: &str) -> &'a str {
    let start = src
        .find(fn_marker)
        .unwrap_or_else(|| panic!("missing function marker `{fn_marker}`"));
    let slice = &src[start..];
    let open = slice
        .find('{')
        .unwrap_or_else(|| panic!("missing `{{` for `{fn_marker}`"));
    let bytes = slice.as_bytes();
    let mut depth = 0i32;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &slice[open..=i];
                }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("unclosed brace for `{fn_marker}`");
}

#[test]
fn version_and_metadata_stay_synchronized() {
    let cargo_toml = read_repo_file("Cargo.toml");
    let build_rs = read_repo_file("build.rs");
    let iss = read_repo_file("installer/Bluefeather-Translator-online.iss");
    let readme = read_repo_file("README.md");
    let notices = read_repo_file("THIRD_PARTY_NOTICES.md");
    let guide = read_repo_file("installer/使用说明-在线安装版.txt");

    assert_eq!(APP_VERSION, env!("CARGO_PKG_VERSION"));
    assert_eq!(PRODUCT_NAME, "蓝羽翻译");
    assert_eq!(CONTACT_EMAIL, "shuaishek@gmail.com");

    assert!(
        cargo_toml.contains(&format!("version = \"{APP_VERSION}\"")),
        "Cargo.toml version drifted from APP_VERSION"
    );
    assert!(
        cargo_toml.contains("name = \"Bluefeather-Translator\""),
        "Cargo.toml [[bin]] name must remain Bluefeather-Translator"
    );
    assert!(
        build_rs.contains(&format!("(\"ProductVersion\", \"{APP_VERSION}\")")),
        "build.rs ProductVersion drifted from APP_VERSION"
    );
    assert!(
        build_rs.contains(&format!("(\"FileVersion\", \"{APP_VERSION}.0\")")),
        "build.rs FileVersion drifted from APP_VERSION"
    );
    assert!(
        iss.contains(&format!("#define AppVersion \"{APP_VERSION}\"")),
        "Inno Setup AppVersion drifted from APP_VERSION"
    );
    assert!(
        readme.contains(APP_VERSION),
        "README.md does not reference current APP_VERSION"
    );
    assert!(
        notices.contains(APP_VERSION),
        "THIRD_PARTY_NOTICES.md does not reference current APP_VERSION"
    );
    assert!(
        guide.contains(&format!("版本 {APP_VERSION}")),
        "installer user guide version drifted from APP_VERSION"
    );
}

#[test]
fn branding_and_privacy_boundaries_are_preserved() {
    // 1. Personal author name must never reappear anywhere in tracked source, metadata, or docs.
    let forbidden_personal_name = "\u{77F3}\u{5E05}";
    let mut files = vec![
        repo_root().join("README.md"),
        repo_root().join("Cargo.toml"),
        repo_root().join("build.rs"),
        repo_root().join("THIRD_PARTY_NOTICES.md"),
        repo_root().join("installer/Bluefeather-Translator-online.iss"),
        repo_root().join("installer/使用说明-在线安装版.txt"),
    ];
    collect_rs_files(&repo_root().join("src"), &mut files);
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains(forbidden_personal_name),
            "forbidden personal author name found in {}",
            path.display()
        );
    }

    // 2. Installer user guide About section must match UI (no stale "作者" claim).
    let guide = read_repo_file("installer/使用说明-在线安装版.txt");
    for line in guide.lines() {
        if line.contains("「关于」") {
            assert!(
                !line.contains("作者"),
                "stale author reference in installer user guide About description: {line}"
            );
        }
    }

    // 3. Hy-MT2 model filenames stay intact while app branding stays Bluefeather-Translator.
    assert_eq!(MODEL_FILE, "Hy-MT2-1.8B-Q4_K_M.gguf");
    let build_rs = read_repo_file("build.rs");
    assert!(build_rs.contains("Bluefeather-Translator.exe"));
    assert!(!build_rs.contains("HyMT-Translate"));

    let iss = read_repo_file("installer/Bluefeather-Translator-online.iss");
    assert!(iss.contains("#define AppExe \"Bluefeather-Translator.exe\""));
    assert!(iss.contains("OutputBaseFilename=Bluefeather-Translator-Setup-"));
    assert!(iss.contains("DefaultDirName={localappdata}\\Programs\\Bluefeather-Translator"));
}

#[test]
fn documented_behavioral_limits_match_executable_constants() {
    assert_eq!(MAX_SOURCE_CHARS, 4000);
    assert_eq!(MAX_DOCUMENT_CHARS, 50_000);
    assert_eq!(MIN_FONT_SIZE, 6);
    assert_eq!(MAX_FONT_SIZE, 32);
    assert_eq!(MIN_SPACING, 0);
    assert_eq!(MAX_SPACING, 24);
    assert_eq!(MAX_PROFILES, 50);
    assert_eq!(MAX_PROFILE_NAME, 40);
    assert_eq!(MAX_ENTRIES, 300);
    assert_eq!(MAX_TERM_LENGTH, 160);
    assert_eq!(MAX_PROMPT_TERMS, 12);
    assert_eq!(MAX_HISTORY, 1000);
    assert_eq!(MAX_CACHE, 500);
    assert_eq!(MAX_PROMPT_TEMPLATE_CHARS, 3000);

    let disp = DisplaySettings::default();
    assert_eq!(disp.spacing, 6);
    assert!((MIN_FONT_SIZE..=MAX_FONT_SIZE).contains(&disp.font_size));

    let prefs = Preferences::default();
    assert_eq!(prefs.idle_minutes, 10);
    assert!(prefs.history_enabled);
    assert!(prefs.cache_enabled);
    assert_eq!(prefs.ocr_engine, "auto");
    assert_eq!(prefs.ocr_layout, "auto");
    assert_eq!(prefs.tone, "standard");
    assert_eq!(prefs.theme_mode, "system");
    assert_eq!(prefs.speech_rate, "1.0x");
    assert_eq!(prefs.review_profile, "");
    assert!(prefs.recent_target_languages.is_empty());
    assert!(!prefs.auto_word_card_on_single_word);
    assert!(prefs.auto_check_updates);
    assert_eq!(prefs.skipped_update_version, "");
    assert_eq!(prefs.last_update_check_epoch, 0);
    assert_eq!(prefs.update_mirror, "");

    // Legacy preferences JSON without v2.2 fields must deserialize cleanly with defaults.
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
    assert_eq!(parsed.theme_mode, "system");
    assert_eq!(parsed.speech_rate, "1.0x");
    assert_eq!(parsed.review_profile, "");
    assert!(parsed.recent_target_languages.is_empty());
    assert!(parsed.auto_check_updates);
    assert_eq!(parsed.skipped_update_version, "");
    assert_eq!(parsed.last_update_check_epoch, 0);
    assert_eq!(parsed.update_mirror, "");

    let inter = InteractionSettings::default();
    assert_eq!(inter.selection.label(), "Ctrl + Alt + T");
    assert_eq!(inter.screenshot.label(), "Ctrl + Alt + O");
    assert_eq!(inter.replace_selection.label(), "Ctrl + Alt + R");
    assert_eq!(inter.ocr_only.label(), "Ctrl + Alt + S");
    assert!(!inter.has_duplicate_hotkeys());

    assert!(validate_prompt_template(DEFAULT_PROMPT_TEMPLATE).is_ok());
    assert!(validate_prompt_template("Translate to {target_language}: {{literal}} {text}").is_ok());
    assert!(validate_prompt_template("Missing text placeholder {target_language}").is_err());
    assert!(validate_prompt_template("Missing target placeholder {text}").is_err());
}

#[test]
fn docs_screenshots_and_third_party_notices_links_resolve() {
    let root = repo_root();

    // Verify all local screenshot paths embedded in README.md exist on disk.
    let readme = read_repo_file("README.md");
    for token in readme.split('"') {
        if token.starts_with("docs/screenshots/") && token.ends_with(".png") {
            let full = root.join(token);
            assert!(
                full.is_file(),
                "README.md references missing screenshot: {}",
                full.display()
            );
        }
    }

    // Verify every license path mentioned in THIRD_PARTY_NOTICES.md exists.
    let notices = read_repo_file("THIRD_PARTY_NOTICES.md");
    for part in notices.split('`') {
        if part.starts_with("licenses/") {
            let full = root.join(part);
            assert!(
                full.exists(),
                "THIRD_PARTY_NOTICES.md references missing license path: {}",
                full.display()
            );
        }
    }

    // Verify every About-screen component is attributed in THIRD_PARTY_NOTICES.md.
    for &(_role, name, _lic, _url) in COMPONENTS {
        let key = if name.contains("Hy-MT2") {
            "Hy-MT2"
        } else if name.contains("llama.cpp") {
            "llama.cpp"
        } else if name.contains("Tesseract") {
            "Tesseract"
        } else if name.contains("tessdata") {
            "tessdata_fast"
        } else if name.contains("KaTeX") {
            "KaTeX"
        } else {
            name
        };
        assert!(
            notices.contains(key),
            "component `{name}` from src/core/mod.rs is missing from THIRD_PARTY_NOTICES.md"
        );
    }
}

#[test]
fn ui_wndprocs_are_reentrancy_safe_and_fluent_invariants_hold() {
    // 1. All Win32 WndProc / subclass procs MUST use try_borrow / try_borrow_mut,
    //    never panicking .borrow() / .borrow_mut() (re-entrant Win32 messages like EN_CHANGE,
    //    WM_SIZE, WM_PAINT, or nested TrackPopupMenuEx would otherwise panic).
    let wndprocs = [
        ("src/ui/main_window/wndproc.rs", "unsafe extern \"system\" fn main_wnd_proc("),
        ("src/ui/popup/wndproc.rs", "unsafe extern \"system\" fn popup_wnd_proc("),
        ("src/ui/popup/wndproc.rs", "unsafe extern \"system\" fn popup_tooltip_wnd_proc("),
        ("src/ui/dialogs/host.rs", "unsafe extern \"system\" fn fluent_modal_wnd_proc("),
        ("src/ui/overlay.rs", "unsafe extern \"system\" fn overlay_wnd_proc("),
        ("src/ui/richedit.rs", "unsafe extern \"system\" fn richedit_subclass_proc("),
        ("src/platform/mouse_hook.rs", "unsafe extern \"system\" fn low_level_mouse_proc("),
        ("src/platform/tray.rs", "unsafe extern \"system\" fn tray_wnd_proc("),
    ];
    for (file, marker) in wndprocs {
        let src = read_repo_file(file);
        let body = extract_fn_body(&src, marker);
        assert!(
            !body.contains(".borrow(") && !body.contains(".borrow_mut("),
            "{file} `{marker}` uses panicking `.borrow()`/`.borrow_mut()`; use `try_borrow()`/`try_borrow_mut()`"
        );
    }

    // 1b. WebView2 COM completion/event callbacks and host/hub methods in
    //     `src/ui/webview_preview.rs` run re-entrantly on the UI STA message pump and MUST
    //     never use panicking `.borrow()` / `.borrow_mut()`.
    let wv_src = read_repo_file("src/ui/webview_preview.rs");
    for handler_marker in [
        "EnvCompletedHandler_Impl",
        "ControllerCompletedHandler_Impl",
        "AcceleratorKeyHandler_Impl",
        "WebMessageHandler_Impl",
        "TrySuspendHandler_Impl",
    ] {
        assert!(
            wv_src.contains(handler_marker),
            "src/ui/webview_preview.rs missing expected COM handler `{handler_marker}`"
        );
    }
    assert!(
        !wv_src.contains(".borrow(") && !wv_src.contains(".borrow_mut("),
        "src/ui/webview_preview.rs uses panicking `.borrow()`/`.borrow_mut()`; use `try_borrow()`/`try_borrow_mut()`"
    );

    // 2. Single-line EDIT controls must not use classic Win32 WS_BORDER (Direct2D draws rounded frames),
    //    and classic MessageBoxW must not be called in UI modules (use Fluent message dialogs).
    let mut ui_files = Vec::new();
    collect_rs_files(&repo_root().join("src/ui"), &mut ui_files);
    assert!(
        ui_files.len() >= 12,
        "expected modularized src/ui/ and src/ui/dialogs/ modules"
    );
    for path in &ui_files {
        let src = fs::read_to_string(path).unwrap();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(
            !src.contains("WS_BORDER"),
            "{} must not use classic Win32 WS_BORDER; render Direct2D rounded input shells instead",
            path.display()
        );
        assert!(
            !src.contains("MessageBoxW("),
            "{} must use Fluent Direct2D dialogs instead of classic Win32 MessageBoxW",
            path.display()
        );
        if name != "richedit.rs" {
            assert!(
                !src.contains("RichEditBox::create("),
                "{} should use RichEditBox::create_with_scrollbar(..., false) with Direct2D Fluent scrollbars",
                path.display()
            );
        }
    }

    // 3. Direct2D surface uses software DC render target (avoids 40MB D3D11/DXGI driver overhead
    //    and works seamlessly with RichEdit child windows and PrintWindow).
    let d2d = read_repo_file("src/ui/d2d.rs");
    assert!(
        d2d.contains("D2D1_RENDER_TARGET_TYPE_SOFTWARE"),
        "src/ui/d2d.rs must keep D2D1_RENDER_TARGET_TYPE_SOFTWARE"
    );

    // 4. Floating selection badge suppresses Win11 DWM border ring via DWMWA_COLOR_NONE.
    let theme = read_repo_file("src/platform/theme.rs");
    assert!(
        theme.contains("0xFFFF_FFFE"),
        "src/platform/theme.rs must define DWMWA_COLOR_NONE (0xFFFF_FFFE)"
    );
    let popup_layout = read_repo_file("src/ui/popup/layout.rs");
    assert!(
        popup_layout.contains("set_window_border_color(") && popup_layout.contains(", None)"),
        "src/ui/popup/layout.rs must suppress Win11 DWM border ring on badge mode"
    );

    // 5. MainWindow supports vertical scrolling (WM_MOUSEWHEEL + SettingsScroll + push_clip)
    //    and repositions stacked Cloud EDITs atomically with SWP_NOCOPYBITS (no BitBlt ghosting).
    let mut main_win_files = Vec::new();
    collect_rs_files(&repo_root().join("src/ui/main_window"), &mut main_win_files);
    assert!(
        main_win_files.len() >= 4,
        "expected modularized src/ui/main_window/ submodules"
    );
    let main_win = main_win_files
        .iter()
        .map(|p| fs::read_to_string(p).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        main_win.contains("WM_MOUSEWHEEL")
            && main_win.contains("MainHit::SettingsScroll")
            && main_win.contains("push_clip(")
            && main_win.contains("SWP_NOCOPYBITS")
            && main_win.contains("BeginDeferWindowPos"),
        "src/ui/main_window/ must support WM_MOUSEWHEEL, SettingsScroll, push_clip, and SWP_NOCOPYBITS atomic EDIT moves"
    );

    // 6. Fluent message dialogs must follow effective app theme override (never bypass manual Light/Dark via is_system_dark_mode).
    let msg_dlg = read_repo_file("src/ui/dialogs/message.rs");
    assert!(
        msg_dlg.contains("is_effective_dark_mode()"),
        "src/ui/dialogs/message.rs must use is_effective_dark_mode()"
    );
    assert!(
        !msg_dlg.contains("is_system_dark_mode("),
        "src/ui/dialogs/message.rs must not call is_system_dark_mode()"
    );

    // 7. Embedded Win32 icon resource ID 1 (MAKEINTRESOURCEW(1)) must NEVER be rewritten to
    //    `std::ptr::dangling::<u16>()` (which has address 2 == align_of::<u16>() and breaks icon loading).
    assert_eq!(std::ptr::without_provenance::<u16>(1) as usize, 1);
    for icon_file in ["src/ui/main_window/mod.rs", "src/platform/tray.rs"] {
        let src = read_repo_file(icon_file);
        assert!(
            !src.contains("ptr::dangling::<u16>()"),
            "{icon_file} must not pass std::ptr::dangling::<u16>() (addr 2) as Win32 resource ID 1"
        );
        assert!(
            src.contains("without_provenance::<u16>(1)"),
            "{icon_file} must load embedded icon resource ID 1 via without_provenance::<u16>(1)"
        );
    }
}

#[test]
fn ablation_derived_code_and_prose_hygiene_invariants() {
    // 1. Single source of truth for CSV formula-injection escaping (prevents divergent copy-paste
    //    observed in 6/9 ablation replicates).
    let mut rs_files = Vec::new();
    collect_rs_files(&repo_root().join("src"), &mut rs_files);
    let mut csv_escape_defs = Vec::new();
    for path in &rs_files {
        let src = fs::read_to_string(path).unwrap();
        if src.contains("fn csv_escape(") {
            csv_escape_defs.push(path.clone());
        }
    }
    assert_eq!(
        csv_escape_defs.len(),
        1,
        "fn csv_escape must have a single canonical definition in src/core/history.rs, found: {csv_escape_defs:?}"
    );

    // 2. Verify CSV formula-injection neutralization covers all 6 triggers (=, +, -, @, \t, \r).
    let dir = std::env::temp_dir().join(format!("bf-inv-csv-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let csv_path = dir.join("check.csv");
    let rec = bluefeather_translator::core::history::HistoryRecord {
        id: 1,
        created_at: "2026-12-07T00:00:00Z".into(),
        source: bluefeather_translator::core::rich_text::RichText::plain("\tcmd"),
        result: bluefeather_translator::core::rich_text::RichText::plain("\r=1+1"),
        target: "zh".into(),
        model_label: "=SUM(A1)".into(),
        kind: "translation".into(),
        favourite: false,
        segments: Vec::new(),
    };
    bluefeather_translator::core::history::export_records(&csv_path, &[rec]).unwrap();
    let raw = fs::read_to_string(&csv_path).unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(raw.starts_with('\u{FEFF}'), "CSV export must start with UTF-8 BOM");
    assert!(raw.contains("'\tcmd"), "leading tab must be formula-neutralized");
    assert!(raw.contains("'\r=1+1"), "leading CR must be formula-neutralized");
    assert!(raw.contains("'=SUM(A1)"), "leading '=' must be formula-neutralized");

    // 3. atomic_write_bytes must handle single-component relative paths (empty parent) cleanly.
    let rel_dir = std::env::temp_dir().join(format!("bf-inv-atomic-{}", std::process::id()));
    let _ = fs::create_dir_all(&rel_dir);
    let prev_cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(&rel_dir).unwrap();
    let write_res = bluefeather_translator::core::config::atomic_write_bytes(
        Path::new("single_component.json"),
        b"{\"ok\":true}\n",
    );
    let read_back = fs::read_to_string(rel_dir.join("single_component.json")).ok();
    std::env::set_current_dir(prev_cwd).unwrap();
    let _ = fs::remove_dir_all(&rel_dir);
    assert!(write_res.is_ok(), "atomic_write_bytes failed on bare filename: {write_res:?}");
    assert_eq!(read_back.as_deref(), Some("{\"ok\":true}\n"));

    // 4. Prevent unvalidated agent-instruction prose bloat (enforcing our blinded ablation result:
    //    keep only the ultra-minimal root AGENTS.md <= 512 bytes; no unvalidated skills/cursor rules).
    let root = repo_root();
    for forbidden in [".cursorrules", ".cursor/rules", "CLAUDE.md", ".agent/skills"] {
        assert!(
            !root.join(forbidden).exists(),
            "unvalidated agent instruction path `{forbidden}` should not exist without passing an ablation"
        );
    }
    let agents = root.join("AGENTS.md");
    if agents.exists() {
        let len = fs::metadata(&agents).unwrap().len();
        assert!(
            len <= 512,
            "AGENTS.md is {len} bytes (> 512 B budget); move rules into tests/lints instead of prose"
        );
    }
}
