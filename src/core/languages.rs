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

/// Official English language name used by Alibaba Qwen-MT (`translation_options.target_lang`).
pub fn qwen_mt_language_name(code: &str) -> Option<&'static str> {
    match code {
        "zh" => Some("Chinese"),
        "zh-Hant" => Some("Traditional Chinese"),
        "yue" => Some("Cantonese"),
        "en" => Some("English"),
        "ja" => Some("Japanese"),
        "ko" => Some("Korean"),
        "fr" => Some("French"),
        "de" => Some("German"),
        "es" => Some("Spanish"),
        "ru" => Some("Russian"),
        "ar" => Some("Arabic"),
        "bn" => Some("Bengali"),
        "bo" => Some("Tibetan"),
        "cs" => Some("Czech"),
        "fa" => Some("Persian"),
        "gu" => Some("Gujarati"),
        "he" => Some("Hebrew"),
        "hi" => Some("Hindi"),
        "id" => Some("Indonesian"),
        "it" => Some("Italian"),
        "kk" => Some("Kazakh"),
        "km" => Some("Khmer"),
        "mn" => Some("Mongolian"),
        "mr" => Some("Marathi"),
        "ms" => Some("Malay"),
        "my" => Some("Burmese"),
        "nl" => Some("Dutch"),
        "pl" => Some("Polish"),
        "pt" => Some("Portuguese"),
        "ta" => Some("Tamil"),
        "te" => Some("Telugu"),
        "th" => Some("Thai"),
        "tl" => Some("Tagalog"),
        "tr" => Some("Turkish"),
        "ug" => Some("Uyghur"),
        "uk" => Some("Ukrainian"),
        "ur" => Some("Urdu"),
        "vi" => Some("Vietnamese"),
        _ => None,
    }
}

fn is_hangul(c: char) -> bool {
    let u = c as u32;
    (0x1100..=0x11FF).contains(&u)
        || (0x3131..=0x318E).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
}

/// Strip math segments (`$$...$$`, `$...$`) and literal placeholders (`⟦...⟧`) before
/// prose language heuristics so LaTeX formulas and protected code never false-trigger.
fn strip_math_and_placeholders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        if chars[i] == '⟦' {
            i += 1;
            while i < n && chars[i] != '⟧' {
                i += 1;
            }
            if i < n {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if chars[i] == '$' && (i == 0 || chars[i - 1] != '\\') {
            let delim_len = if i + 1 < n && chars[i + 1] == '$' { 2 } else { 1 };
            let mut j = i + delim_len;
            let mut closed = false;
            while j + delim_len <= n {
                if chars[j] == '$'
                    && (delim_len == 1 || chars[j + 1] == '$')
                    && chars[j - 1] != '\\'
                {
                    j += delim_len;
                    closed = true;
                    break;
                }
                j += 1;
            }
            if closed {
                i = j;
                out.push(' ');
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn count_latin_prose_words(text: &str) -> usize {
    let mut count = 0usize;
    let mut word_len = 0usize;
    for ch in text.chars() {
        let is_latin = ch.is_ascii_alphabetic()
            || (('\u{00C0}'..='\u{024F}').contains(&ch) && ch.is_alphabetic());
        if is_latin {
            word_len += 1;
        } else if matches!(ch, '\'' | '\u{2019}' | '-') && word_len > 0 {
            // Keep contractions / hyphenated words together
        } else {
            if word_len >= 2 {
                count += 1;
            }
            word_len = 0;
        }
    }
    if word_len >= 2 {
        count += 1;
    }
    count
}

fn looks_like_code_or_url(text: &str) -> bool {
    text.contains("://")
        || text.contains("```")
        || text.contains("::")
        || text.contains("=>")
        || text.contains("->")
        || (text.contains('{') && text.contains('}'))
}

/// Conservative detector for obvious wrong-target-language outputs (e.g. a dedicated MT model
/// returning English for Spanish prose when `target_code == "zh"`).
///
/// Never triggers on short technical tokens, URLs, code snippets, or pure LaTeX formulas.
pub fn looks_like_wrong_target_language(source: &str, result: &str, target_code: &str) -> bool {
    let src_clean = strip_math_and_placeholders(source);
    let res_clean = strip_math_and_placeholders(result);
    if src_clean.trim().is_empty() || res_clean.trim().is_empty() {
        return false;
    }
    if looks_like_code_or_url(&src_clean) || looks_like_code_or_url(&res_clean) {
        return false;
    }

    match target_code {
        "zh" | "zh-Hant" | "yue" => {
            if res_clean.chars().any(is_han) {
                return false;
            }
            let src_words = count_latin_prose_words(&src_clean);
            let res_words = count_latin_prose_words(&res_clean);
            src_words >= 3 && res_words >= 3
        }
        "en" => {
            let src_han = src_clean.chars().filter(|&c| is_han(c)).count();
            let res_han = res_clean.chars().filter(|&c| is_han(c)).count();
            let res_words = count_latin_prose_words(&res_clean);
            src_han >= 6 && res_han >= 6 && res_words < 3
        }
        "ja" => {
            if res_clean.chars().any(|c| is_kana(c) || is_han(c)) {
                return false;
            }
            count_latin_prose_words(&src_clean) >= 4 && count_latin_prose_words(&res_clean) >= 4
        }
        "ko" => {
            if res_clean.chars().any(is_hangul) {
                return false;
            }
            count_latin_prose_words(&src_clean) >= 4 && count_latin_prose_words(&res_clean) >= 4
        }
        _ => false,
    }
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

    #[test]
    fn wrong_target_language_detector_catches_english_for_zh_and_ignores_code_math() {
        // Spanish -> English when target was "zh" MUST be flagged!
        assert!(looks_like_wrong_target_language(
            "China destruye mezquitas y considera el islam como una «enfermedad mental».",
            "China destroys mosques and regards Islam as a \"mental illness.\"",
            "zh"
        ));
        // Valid Chinese translation MUST NOT be flagged
        assert!(!looks_like_wrong_target_language(
            "China destruye mezquitas y considera el islam como una «enfermedad mental».",
            "中国摧毁清真寺，并将伊斯兰教视为“精神疾病”。",
            "zh"
        ));
        // Short tech terms, URLs, code, and pure formulas must never false-trigger
        assert!(!looks_like_wrong_target_language("test", "test", "zh"));
        assert!(!looks_like_wrong_target_language(
            "https://example.com/docs/intro",
            "https://example.com/docs/intro",
            "zh"
        ));
        assert!(!looks_like_wrong_target_language(
            "fn main() { println!(\"hello world\"); }",
            "fn main() { println!(\"hello world\"); }",
            "zh"
        ));
        assert!(!looks_like_wrong_target_language(
            "$$\\nabla_x \\log p(x) = -x/\\sigma^2$$",
            "$$\\nabla_x \\log p(x) = -x/\\sigma^2$$",
            "zh"
        ));
        // Chinese -> Chinese when target was "en"
        assert!(looks_like_wrong_target_language(
            "请把这段中文完整翻译成地道自然的英文。",
            "请把这段中文完整翻译成地道自然的英文。",
            "en"
        ));
        assert!(!looks_like_wrong_target_language(
            "请把这段中文完整翻译成地道自然的英文。",
            "Please translate this Chinese passage into natural English.",
            "en"
        ));
        // Every non-auto target language maps cleanly for Qwen-MT
        for &(code, _) in TARGET_LANGUAGES {
            if code != "auto" {
                assert!(
                    qwen_mt_language_name(code).is_some(),
                    "missing qwen_mt_language_name for {code}"
                );
            }
        }
    }
}
