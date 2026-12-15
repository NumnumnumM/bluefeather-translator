//! Shared target-language dropdown menu builder, command resolver, and compact pill labels
//! used across Spotlight, Selection Popup, and Main Window.

use crate::core::languages::{language_label, TARGET_LANGUAGES};
use crate::ui::win32_util::{show_popup_menu_anchored, PopupMenuItem};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LangMenuEntry {
    Item {
        code: &'static str,
        label: &'static str,
        cmd_id: usize,
    },
    Separator,
}

/// Build the target language menu entries, pinning up to 5 deduplicated valid `recent`
/// target languages above a separator followed by all canonical [`TARGET_LANGUAGES`].
pub fn build_target_lang_menu_entries(recent: &[String]) -> Vec<LangMenuEntry> {
    let mut entries = Vec::with_capacity(TARGET_LANGUAGES.len() + 6);
    let mut seen_recent: Vec<&'static str> = Vec::new();
    let mut next_id: usize = 1;

    for raw in recent {
        if seen_recent.len() >= 5 {
            break;
        }
        if let Some(label) = language_label(raw.as_str()) {
            if let Some(&(code, _)) = TARGET_LANGUAGES.iter().find(|&&(c, _)| c == raw.as_str()) {
                if !seen_recent.contains(&code) {
                    seen_recent.push(code);
                    entries.push(LangMenuEntry::Item {
                        code,
                        label,
                        cmd_id: next_id,
                    });
                    next_id += 1;
                }
            }
        }
    }

    if !seen_recent.is_empty() {
        entries.push(LangMenuEntry::Separator);
    }

    for &(code, label) in TARGET_LANGUAGES {
        entries.push(LangMenuEntry::Item {
            code,
            label,
            cmd_id: next_id,
        });
        next_id += 1;
    }

    entries
}

/// Resolve a Win32 menu command id back to its canonical language code.
pub fn resolve_lang_menu_cmd(entries: &[LangMenuEntry], cmd_id: usize) -> Option<&'static str> {
    entries.iter().find_map(|entry| match *entry {
        LangMenuEntry::Item {
            code, cmd_id: id, ..
        } if id == cmd_id => Some(code),
        _ => None,
    })
}

/// Compact 2-character display pill label for target language buttons.
pub fn short_lang_pill(code: &str) -> &'static str {
    match code {
        "auto" => "自动",
        "zh" => "简中",
        "zh-Hant" => "繁中",
        "en" => "英语",
        "ja" => "日语",
        "ko" => "韩语",
        "fr" => "法语",
        "de" => "德语",
        "es" => "西语",
        "ru" => "俄语",
        _ => language_label(code).unwrap_or("简中"),
    }
}

/// Show the target-language dropdown menu anchored below `anchor` (in `hwnd` client coords)
/// and return the selected language code, or `None` if dismissed.
pub fn show_target_lang_menu(
    hwnd: HWND,
    anchor: D2D_RECT_F,
    current_code: &str,
    recent: &[String],
) -> Option<String> {
    let entries = build_target_lang_menu_entries(recent);
    let menu_items: Vec<PopupMenuItem<'_>> = entries
        .iter()
        .map(|entry| match *entry {
            LangMenuEntry::Item {
                code,
                label,
                cmd_id,
            } => PopupMenuItem::Item {
                id: cmd_id,
                label,
                checked: code == current_code,
            },
            LangMenuEntry::Separator => PopupMenuItem::Separator,
        })
        .collect();
    let cmd = show_popup_menu_anchored(hwnd, anchor, 2, &menu_items)?;
    resolve_lang_menu_cmd(&entries, cmd).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_lang_menu_pins_deduped_recent_and_resolves_ids() {
        let recent = vec![
            "ja".to_string(),
            "en".to_string(),
            "ja".to_string(),
            "invalid".to_string(),
            "ko".to_string(),
        ];
        let entries = build_target_lang_menu_entries(&recent);
        assert!(matches!(
            entries[0],
            LangMenuEntry::Item { code: "ja", cmd_id: 1, .. }
        ));
        assert!(matches!(
            entries[1],
            LangMenuEntry::Item { code: "en", cmd_id: 2, .. }
        ));
        assert!(matches!(
            entries[2],
            LangMenuEntry::Item { code: "ko", cmd_id: 3, .. }
        ));
        assert_eq!(entries[3], LangMenuEntry::Separator);
        assert_eq!(entries.len(), 3 + 1 + TARGET_LANGUAGES.len());
        assert_eq!(resolve_lang_menu_cmd(&entries, 1), Some("ja"));
        assert_eq!(resolve_lang_menu_cmd(&entries, 3), Some("ko"));
        assert_eq!(resolve_lang_menu_cmd(&entries, 9999), None);
    }

    #[test]
    fn short_lang_pill_covers_common_codes() {
        assert_eq!(short_lang_pill("auto"), "自动");
        assert_eq!(short_lang_pill("zh"), "简中");
        assert_eq!(short_lang_pill("zh-Hant"), "繁中");
        assert_eq!(short_lang_pill("en"), "英语");
        assert_eq!(short_lang_pill("ja"), "日语");
    }
}
