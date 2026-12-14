//! Target language registry, CJK/auto-target detection, and single-word check.

use crate::core::document::translation_ranges;

pub const TARGET_LANGUAGES: &[(&str, &str)] = &[
    ("auto", "自动（中英互译）"),
    ("zh", "简体中文"),
    ("en", "英语"),
    ("ja", "日语"),
    ("ko", "韩语"),
    ("fr", "法语"),
    ("de", "德语"),
    ("es", "西班牙语"),
    ("ru", "俄语"),
    ("zh-Hant", "繁体中文"),
    ("yue", "粤语"),
    ("ar", "阿拉伯语"),
    ("bn", "孟加拉语"),
    ("bo", "藏语"),
    ("cs", "捷克语"),
    ("fa", "波斯语"),
    ("gu", "古吉拉特语"),
    ("he", "希伯来语"),
    ("hi", "印地语"),
    ("id", "印尼语"),
    ("it", "意大利语"),
    ("kk", "哈萨克语"),
    ("km", "高棉语"),
    ("mn", "蒙古语"),
    ("mr", "马拉地语"),
    ("ms", "马来语"),
    ("my", "缅甸语"),
    ("nl", "荷兰语"),
    ("pl", "波兰语"),
    ("pt", "葡萄牙语"),
    ("ta", "泰米尔语"),
    ("te", "泰卢固语"),
    ("th", "泰语"),
    ("tl", "菲律宾语"),
    ("tr", "土耳其语"),
    ("ug", "维吾尔语"),
    ("uk", "乌克兰语"),
    ("ur", "乌尔都语"),
    ("vi", "越南语"),
];

pub fn language_label(code: &str) -> Option<&'static str> {
    TARGET_LANGUAGES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, label)| *label)
}

pub fn language_code_by_label(label: &str) -> Option<&'static str> {
    TARGET_LANGUAGES
        .iter()
        .find(|(_, l)| *l == label)
        .map(|(c, _)| *c)
}

pub fn is_spaceless_language(code: &str) -> bool {
    matches!(
        code,
        "zh" | "zh-Hant" | "yue" | "ja" | "th" | "km" | "my" | "bo"
    )
}

pub fn is_han(c: char) -> bool {
    let u = c as u32;
    (0x3400..=0x4DBF).contains(&u)
        || (0x4E00..=0x9FFF).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0x20000..=0x323AF).contains(&u)
}

pub fn is_kana(c: char) -> bool {
    let u = c as u32;
    (0x3041..=0x30FA).contains(&u)
        || u == 0x30FC
        || (0x31F0..=0x31FF).contains(&u)
        || (0xFF66..=0xFF9F).contains(&u)
}

pub fn is_kana_or_hangul(c: char) -> bool {
    let u = c as u32;
    is_kana(c)
        || (0x1100..=0x11FF).contains(&u)
        || (0x3131..=0x318E).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
}

pub fn is_cjk(c: char) -> bool {
    let u = c as u32;
    is_han(c)
        || is_kana(c)
        || (0x3041..=0x30FF).contains(&u)
        || (0xAC00..=0xD7AF).contains(&u)
}

pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() && !is_han(c) && !is_kana_or_hangul(c)
}

pub fn resolve_target(text: &str, target: &str) -> Result<String, String> {
    if language_label(target).is_none() {
        return Err("请选择支持的目标语言。".into());
    }
    if target != "auto" {
        return Ok(target.to_string());
    }
    let mut han_count = 0usize;
    let mut other_word_count = 0usize;
    let mut in_other_word = false;
    let mut has_kana_hangul = false;
    for ch in text.chars() {
        if is_han(ch) {
            han_count += 1;
            in_other_word = false;
        } else if is_kana_or_hangul(ch) {
            has_kana_hangul = true;
            in_other_word = false;
        } else if ch.is_alphabetic() {
            if !in_other_word {
                other_word_count += 1;
                in_other_word = true;
            }
        } else if matches!(ch, '_' | '-' | '\'' | '\u{2019}') || ch.is_ascii_digit() {
            // Keep identifiers, contractions, and alphanumeric terms (e.g. OAuth2,
            // COVID-19, snake_case, don't) as a single word token once started.
        } else {
            in_other_word = false;
        }
    }
    if han_count > 0 && han_count >= other_word_count && !has_kana_hangul {
        Ok("en".into())
    } else {
        Ok("zh".into())
    }
}

pub fn resolve_document_target(text: &str, target: &str) -> Result<String, String> {
    if target != "auto" {
        return resolve_target(text, target);
    }
    let ranges = translation_ranges(text);
    if ranges.is_empty() {
        return resolve_target(text, "auto");
    }
    let prose: String = ranges
        .into_iter()
        .map(|(s, e)| &text[s..e])
        .collect::<Vec<_>>()
        .join("\n");
    if prose.is_empty() {
        resolve_target(text, "auto")
    } else {
        resolve_target(&prose, "auto")
    }
}

fn is_latin_word_token(token: &str) -> bool {
    if token.is_empty() || token.chars().count() > 48 {
        return false;
    }
    let is_latin_alpha = |c: char| {
        c.is_ascii_alphabetic() || (('\u{00C0}'..='\u{024F}').contains(&c) && c.is_alphabetic())
    };
    let mut chars = token.chars().peekable();
    let mut in_segment = false;
    while let Some(c) = chars.next() {
        if is_latin_alpha(c) {
            in_segment = true;
        } else if matches!(c, '\'' | '\u{2019}' | '-') && in_segment {
            match chars.peek() {
                Some(&next) if is_latin_alpha(next) => {
                    in_segment = false;
                }
                _ => return false,
            }
        } else {
            return false;
        }
    }
    in_segment
}

fn is_cjk_or_kana_hangul_char(c: char) -> bool {
    is_han(c)
        || ('\u{3040}'..='\u{30FF}').contains(&c) // Hiragana & Katakana
        || ('\u{31F0}'..='\u{31FF}').contains(&c)
        || ('\u{AC00}'..='\u{D7AF}').contains(&c) // Hangul syllables
        || ('\u{FF65}'..='\u{FF9F}').contains(&c) // Halfwidth katakana
        || c == '\u{30FC}' // Katakana prolonged sound mark ー
}

/// Check if selection is a single standalone word (ideal for auto-triggering Word Card
/// on selection without hijacking multi-word sentences).
pub fn is_single_word(text: &str) -> bool {
    let value = text.trim();
    if value.is_empty() || value.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    if is_latin_word_token(value) {
        return true;
    }
    let count = value.chars().count();
    (1..=4).contains(&count) && value.chars().all(is_cjk_or_kana_hangul_char)
}

/// Check if selection is a single word or short 1–4 word lexical phrase/term eligible
/// for Word Card (`词卡`), supporting Latin/European phrases and CJK/Japanese/Korean terms.
pub fn is_word(text: &str) -> bool {
    let value = text.trim();
    if value.is_empty()
        || value.chars().count() > 64
        || value.contains('\n')
        || value.contains('\r')
        || value.contains("://")
    {
        return false;
    }
    if is_latin_word_token(value) {
        return true;
    }
    // 1..=4 Latin/European word phrase (e.g. "activation loop", "in alignment with")
    let parts: Vec<&str> = value.split_whitespace().collect();
    if (2..=4).contains(&parts.len()) && parts.iter().all(|p| is_latin_word_token(p)) {
        return true;
    }
    // Short CJK / Japanese / Korean lexical word or idiom (1..=8 chars, no spaces/punctuation)
    let count = value.chars().count();
    (1..=8).contains(&count)
        && !value.chars().any(|c| c.is_whitespace()) && value.chars().all(is_cjk_or_kana_hangul_char)
}

/// Explicit alias for callers emphasizing phrase & multilingual term eligibility.
pub fn is_word_or_phrase(text: &str) -> bool {
    is_word(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_and_phrase_detection_covers_terms_and_rejects_sentences() {
        assert!(is_single_word("alignments"));
        assert!(is_single_word("state-of-the-art"));
        assert!(is_single_word("naïve"));
        assert!(is_single_word("序列比对"));
        assert!(!is_single_word("activation loop"));
        assert!(!is_single_word("Hello world."));

        assert!(is_word("alignments"));
        assert!(is_word("activation loop"));
        assert!(is_word("in alignment with"));
        assert!(is_word("take it for granted"));
        assert!(is_word("アルゴリズム"));
        assert!(is_word("序列比对"));
        assert!(is_word("정렬"));

        assert!(!is_word("one two three four five"));
        assert!(!is_word("The alignments of the stars."));
        assert!(!is_word("https://example.com"));
        assert!(!is_word("line1\nline2"));
        assert!(!is_word(""));
    }

    #[test]
    fn resolve_target_auto_handles_chinese_tech_sentences_and_kana_extensions() {
        // Chinese technical sentences with English terms must resolve to "en", not "zh"
        assert_eq!(
            resolve_target("在 Kubernetes 中配置 Prometheus 告警", "auto").unwrap(),
            "en"
        );
        assert_eq!(
            resolve_target("在 TypeScript 中使用 React hooks", "auto").unwrap(),
            "en"
        );
        assert_eq!(
            resolve_target("请修复 NullPointerException", "auto").unwrap(),
            "en"
        );
        assert_eq!(
            resolve_target("用 Rust 写一个 HTTP Server", "auto").unwrap(),
            "en"
        );
        assert_eq!(
            resolve_target("检查 max_history_count 配置项", "auto").unwrap(),
            "en"
        );

        // English sentences mentioning a few Chinese chars must still resolve to "zh"
        assert_eq!(
            resolve_target("This is an English paragraph mentioning 汉字 once.", "auto").unwrap(),
            "zh"
        );
        assert_eq!(
            resolve_target("Translate 你好 to English please", "auto").unwrap(),
            "zh"
        );
        assert_eq!(
            resolve_target("Configure Prometheus alerts in Kubernetes", "auto").unwrap(),
            "zh"
        );

        // Kana prolonged mark ー (\u{30FC}) and Katakana Phonetic Extensions (\u{31F0}..=\u{31FF})
        assert!(is_kana_or_hangul('\u{30FC}'));
        assert!(is_kana_or_hangul('\u{31F0}'));
        assert!(is_kana_or_hangul('\u{31FF}'));
        assert_eq!(resolve_target("漢字ー", "auto").unwrap(), "zh");
        assert_eq!(resolve_target("日本語のテスト", "auto").unwrap(), "zh");
        assert_eq!(resolve_target("한국어 테스트 韓國", "auto").unwrap(), "zh");
    }
}
