//! Speech-oriented text preprocessing, multi-language detection, natural sentence/clause
//! chunking, and XML-safe SSML generation for neural & local TTS engines.
//!
//! Markdown/HTML stripping is unified on `pulldown-cmark` + `core::markdown::math_scan`
//! (`SpeechPlainEmitter`) with single-pass UTF-8 byte scanning (zero per-char `Vec<char>`
//! or per-`'h'` heap allocations).

use crate::core::languages::{is_han, is_hangul, is_kana};
use crate::core::markdown::inline::{choose_pad_ws, normalize_cjk_emphasis_boundaries};
use crate::core::markdown::math_scan::{
    find_unescaped_marker, is_fence_close, is_unescaped_byte, looks_like_inline_math,
    parse_begin_math_env_prefix, parse_fence_open,
};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::borrow::Cow;

const PH_OPEN: char = '\u{E000}';
const PH_CLOSE: char = '\u{E001}';

/// A single natural spoken unit scheduled into the pipelined TTS player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechSegment {
    /// Cleaned spoken text (no Markdown markers, URLs, dense LaTeX, or broken soft wraps).
    pub text: String,
    /// Detected language code (`"zh"`, `"en"`, `"ja"`, `"ko"`, `"es"`, `"fr"`, `"de"`,
    /// `"ru"`, `"it"`, `"pt"`, `"ar"`, `"th"`, `"vi"`).
    pub lang: &'static str,
    /// Natural breath pause in milliseconds after this segment (`190ms` sentence, `360ms` paragraph, `95ms` clause).
    pub pause_after_ms: u32,
}

#[inline]
fn is_latin(c: char) -> bool {
    c.is_ascii_alphabetic() || (('\u{00C0}'..='\u{024F}').contains(&c) && c.is_alphabetic())
}

#[inline]
fn is_cyrillic(c: char) -> bool {
    ('\u{0400}'..='\u{04FF}').contains(&c)
}

#[inline]
fn is_arabic(c: char) -> bool {
    ('\u{0600}'..='\u{06FF}').contains(&c) || ('\u{0750}'..='\u{077F}').contains(&c)
}

#[inline]
fn is_thai(c: char) -> bool {
    ('\u{0E00}'..='\u{0E7F}').contains(&c)
}

#[inline]
fn is_vietnamese_diacritic(c: char) -> bool {
    ('\u{1EA0}'..='\u{1EF9}').contains(&c)
        || matches!(c, 'ă' | 'Ă' | 'đ' | 'Đ' | 'ơ' | 'Ơ' | 'ư' | 'Ư')
}

#[derive(Default)]
struct ScriptCounts {
    han: usize,
    kana: usize,
    hangul: usize,
    cyrillic: usize,
    arabic: usize,
    thai: usize,
    viet: usize,
    latin: usize,
}

impl ScriptCounts {
    fn scan(text: &str) -> Self {
        let mut c = Self::default();
        for ch in text.chars() {
            if is_han(ch) {
                c.han += 1;
            } else if is_kana(ch) {
                c.kana += 1;
            } else if is_hangul(ch) {
                c.hangul += 1;
            } else if is_cyrillic(ch) {
                c.cyrillic += 1;
            } else if is_arabic(ch) {
                c.arabic += 1;
            } else if is_thai(ch) {
                c.thai += 1;
            } else if is_latin(ch) {
                c.latin += 1;
                if is_vietnamese_diacritic(ch) {
                    c.viet += 1;
                }
            }
        }
        c
    }

    fn dominant_cjk(&self) -> Option<&'static str> {
        let cjk = self.han + self.kana + self.hangul;
        if cjk == 0 || self.latin > cjk.saturating_mul(3) {
            return None;
        }
        if self.hangul > 0
            && self.hangul >= self.kana
            && (self.han == 0 || self.hangul.saturating_mul(4) >= self.han)
        {
            return Some("ko");
        }
        if self.kana > 0
            && self.kana >= self.hangul
            && (self.han == 0 || self.kana.saturating_mul(5) >= self.han)
        {
            return Some("ja");
        }
        if self.han > 0 {
            return Some("zh");
        }
        if self.hangul > 0 {
            return Some("ko");
        }
        if self.kana > 0 {
            return Some("ja");
        }
        None
    }
}

/// Backward-compatible dominant speech language detector returning `"zh"`, `"ja"`, `"ko"`, or `"en"`.
pub fn detect_speech_lang(text: &str) -> &'static str {
    ScriptCounts::scan(text).dominant_cjk().unwrap_or("en")
}

/// Extended multi-language detector for neural TTS voice routing:
/// distinguishes `"zh"`, `"ja"`, `"ko"`, `"ru"`, `"ar"`, `"th"`, `"vi"`, `"es"`, `"fr"`,
/// `"de"`, `"pt"`, `"it"`, and `"en"`.
pub fn detect_segment_lang(text: &str) -> &'static str {
    let counts = ScriptCounts::scan(text);
    if let Some(cjk) = counts.dominant_cjk() {
        return cjk;
    }
    if counts.cyrillic > 0 && counts.cyrillic >= counts.latin / 2 {
        return "ru";
    }
    if counts.arabic > 0 && counts.arabic >= counts.latin / 2 {
        return "ar";
    }
    if counts.thai > 0 && counts.thai >= counts.latin / 2 {
        return "th";
    }
    if counts.viet >= 2 || (counts.viet >= 1 && counts.latin <= 24) {
        return "vi";
    }

    let lower = text.to_lowercase();
    let mut es_score = 0i32;
    let mut fr_score = 0i32;
    let mut de_score = 0i32;
    let mut pt_score = 0i32;
    let mut it_score = 0i32;
    let mut en_score = 0i32;

    if lower.contains(['¿', '¡', 'ñ']) {
        es_score += 5;
    }
    if lower.contains(['ß', 'ä', 'ö', 'ü']) {
        de_score += 4;
    }
    if lower.contains(['ã', 'õ']) {
        pt_score += 5;
    }
    if lower.contains(['œ', 'ê', 'è', 'à']) {
        fr_score += 3;
    }
    if lower.contains('ç') {
        fr_score += 2;
        pt_score += 2;
    }
    if lower.contains(['«', '»']) {
        es_score += 2;
        fr_score += 2;
        it_score += 1;
    }

    for word in lower
        .split(|c: char| !c.is_alphabetic() && c != '\'' && c != '\u{2019}')
        .filter(|w| !w.is_empty())
    {
        if matches!(
            word,
            "the" | "and" | "that" | "this" | "with" | "from" | "have" | "will" | "would"
                | "are" | "was" | "were" | "been" | "not" | "you" | "your" | "their" | "which"
                | "about" | "should" | "could" | "into" | "only" | "other"
        ) {
            en_score += 2;
        }
        if matches!(
            word,
            "el" | "los" | "las" | "una" | "como" | "para" | "por" | "con" | "que" | "pero"
                | "más" | "también" | "está" | "están" | "entre" | "sobre" | "hacia" | "desde"
                | "porque" | "cuando" | "todo" | "todos" | "muy" | "sin" | "ser" | "son" | "y"
                | "del" | "al" | "su" | "sus" | "lo"
        ) {
            es_score += if matches!(
                word,
                "los" | "las" | "una" | "como" | "para" | "por" | "pero" | "más"
                    | "también" | "está" | "están" | "porque" | "cuando" | "del" | "y"
            ) {
                2
            } else {
                1
            };
        }
        if matches!(
            word,
            "le" | "les" | "des" | "une" | "dans" | "pour" | "avec" | "pas" | "plus" | "est"
                | "sont" | "nous" | "vous" | "mais" | "comme" | "aussi" | "tout" | "tous"
                | "cette" | "aux" | "c'est" | "qu'il" | "d'un" | "d'une" | "être" | "avoir"
        ) {
            fr_score += 2;
        }
        if matches!(
            word,
            "der" | "die" | "das" | "und" | "ist" | "nicht" | "ein" | "eine" | "einer" | "mit"
                | "auf" | "für" | "von" | "den" | "dem" | "des" | "sich" | "auch" | "als"
                | "nach" | "wie" | "oder" | "aber" | "sind" | "wird" | "werden" | "durch"
                | "über"
        ) {
            de_score += 2;
        }
        if matches!(
            word,
            "não" | "são" | "uma" | "com" | "para" | "dos" | "das" | "pelo" | "pela" | "mais"
                | "também" | "está" | "estão" | "isso" | "você" | "muito" | "entre" | "sobre"
                | "como" | "quando" | "porque" | "ele" | "ela" | "eles"
        ) {
            pt_score += if matches!(
                word,
                "não" | "são" | "você" | "pelo" | "pela" | "muito" | "também" | "uma" | "com"
            ) {
                3
            } else {
                1
            };
        }
        if matches!(
            word,
            "che" | "della" | "delle" | "degli" | "nella" | "nel" | "gli" | "sono" | "anche"
                | "perché" | "questo" | "questa" | "tutto" | "tutti" | "come" | "più" | "essere"
                | "hanno" | "dopo" | "tra" | "fra" | "molto"
        ) {
            it_score += 2;
        }
    }

    let candidates = [
        ("es", es_score),
        ("fr", fr_score),
        ("de", de_score),
        ("pt", pt_score),
        ("it", it_score),
    ];
    if let Some(&(best_lang, best_score)) = candidates.iter().max_by_key(|&&(_, s)| s) {
        if best_score >= 3 && best_score > en_score + 1 {
            return best_lang;
        }
    }

    "en"
}

// ---------------------------------------------------------------------------
// SpeechPlainEmitter: pulldown-cmark + math_scan + single-pass UTF-8 scanner
// ---------------------------------------------------------------------------

/// Pre-extract display & inline LaTeX math (using `math_scan`) and skip fenced code blocks
/// on a single UTF-8 byte pass before feeding to `pulldown-cmark`.
fn prepare_speech_markdown(raw: &str) -> (String, Vec<String>, Option<char>) {
    let normalized: Cow<'_, str> = if raw.contains('\r') {
        Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(raw)
    };
    let pad_ws = choose_pad_ws(&normalized);
    let mut used_pad_ws = false;
    let mut out = String::with_capacity(normalized.len());
    let mut math_spans: Vec<String> = Vec::new();
    let mut in_fence: Option<(char, usize)> = None;
    let mut in_display_math = false;

    for raw_line in normalized.split('\n') {
        let trimmed = raw_line.trim();

        if let Some((fch, flen)) = in_fence {
            if is_fence_close(trimmed, fch, flen) {
                in_fence = None;
                out.push_str("\n\n");
            }
            continue;
        }
        if let Some((fch, flen, _)) = parse_fence_open(trimmed) {
            in_fence = Some((fch, flen));
            out.push_str("\n\n");
            continue;
        }

        if in_display_math {
            if trimmed.contains("$$") || trimmed.contains("\\]") || trimmed.contains("\\end{") {
                in_display_math = false;
                out.push_str("\n\n");
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("$$") {
            out.push_str("\n\n");
            if find_unescaped_marker(rest, "$$").is_none() {
                in_display_math = true;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("\\[") {
            out.push_str("\n\n");
            if find_unescaped_marker(rest, "\\]").is_none() {
                in_display_math = true;
            }
            continue;
        }
        if let Some((env, rest)) = parse_begin_math_env_prefix(trimmed) {
            out.push_str("\n\n");
            let end_tag = format!("\\end{{{env}}}");
            if !rest.contains(&end_tag) {
                in_display_math = true;
            }
            continue;
        }

        // Convert Unicode bullet leaders (`• `, `· `, `▪ `) into `- ` so pulldown-cmark treats
        // them as distinct spoken list items.
        let line_for_cmark = if let Some(rest) = trimmed
            .strip_prefix("• ")
            .or_else(|| trimmed.strip_prefix("· "))
            .or_else(|| trimmed.strip_prefix("▪ "))
        {
            out.push_str("- ");
            rest
        } else {
            raw_line
        };

        let (norm_line, padded) = normalize_cjk_emphasis_boundaries(line_for_cmark, pad_ws);
        if padded {
            used_pad_ws = true;
        }
        extract_inline_math_bytes(&norm_line, &mut out, &mut math_spans);
        out.push('\n');
    }

    (out, math_spans, if used_pad_ws { Some(pad_ws) } else { None })
}

/// Single-pass UTF-8 byte scanner extracting inline LaTeX math (`$$...$$`, `\[...\]`,
/// `\(...\)`, currency-safe `$...$`) into `\u{E000}<idx>\u{E001}` placeholders while skipping
/// inline code spans. Zero `Vec<char>` allocations.
fn extract_inline_math_bytes(line: &str, out: &mut String, math_spans: &mut Vec<String>) {
    if !line.as_bytes().iter().any(|&b| b == b'$' || b == b'\\') {
        out.push_str(line);
        return;
    }

    let bytes = line.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut last_copy = 0usize;

    while i < n {
        // Skip inline code spans `` `...` ``
        if bytes[i] == b'`' {
            let mut ticks = 1usize;
            while i + ticks < n && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            if let Some(close) = find_byte_backtick_close(bytes, i + ticks, ticks) {
                i = close + ticks;
                continue;
            }
            i += ticks;
            continue;
        }

        // Inline `$$...$$`
        if bytes[i] == b'$' && i + 1 < n && bytes[i + 1] == b'$' && is_unescaped_byte(bytes, i) {
            if let Some(rel) = find_unescaped_marker(&line[i + 2..], "$$") {
                let inner = &line[i + 2..i + 2 + rel];
                out.push_str(&line[last_copy..i]);
                push_math_placeholder(out, math_spans, inner);
                i = i + 2 + rel + 2;
                last_copy = i;
                continue;
            }
        }

        // Inline `\(...\)` or `\[...\]`
        if bytes[i] == b'\\'
            && i + 1 < n
            && (bytes[i + 1] == b'(' || bytes[i + 1] == b'[')
            && is_unescaped_byte(bytes, i)
        {
            let close_marker = if bytes[i + 1] == b'(' { "\\)" } else { "\\]" };
            if let Some(rel) = find_unescaped_marker(&line[i + 2..], close_marker) {
                let inner = &line[i + 2..i + 2 + rel];
                out.push_str(&line[last_copy..i]);
                push_math_placeholder(out, math_spans, inner);
                i = i + 2 + rel + 2;
                last_copy = i;
                continue;
            }
        }

        // Inline `$...$` (currency-safe via `math_scan::looks_like_inline_math`)
        if bytes[i] == b'$'
            && is_unescaped_byte(bytes, i)
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && i + 1 < n
            && bytes[i + 1] != b'$'
            && !bytes[i + 1].is_ascii_whitespace()
        {
            if let Some(close) = find_single_dollar_byte_close(bytes, i + 1) {
                let inner = &line[i + 1..close];
                if looks_like_inline_math(inner) {
                    out.push_str(&line[last_copy..i]);
                    push_math_placeholder(out, math_spans, inner);
                    i = close + 1;
                    last_copy = i;
                    continue;
                }
            }
        }

        i += 1;
    }

    if last_copy < n {
        out.push_str(&line[last_copy..]);
    }
}

fn push_math_placeholder(out: &mut String, math_spans: &mut Vec<String>, inner: &str) {
    let idx = math_spans.len();
    math_spans.push(inner.to_string());
    out.push(PH_OPEN);
    out.push_str(&idx.to_string());
    out.push(PH_CLOSE);
}

fn find_byte_backtick_close(bytes: &[u8], from: usize, ticks: usize) -> Option<usize> {
    let n = bytes.len();
    let mut j = from;
    while j < n {
        if bytes[j] == b'`' {
            let start = j;
            while j < n && bytes[j] == b'`' {
                j += 1;
            }
            if j - start == ticks && start > from {
                return Some(start);
            }
        } else {
            j += 1;
        }
    }
    None
}

fn find_single_dollar_byte_close(bytes: &[u8], from: usize) -> Option<usize> {
    let n = bytes.len();
    for j in from..n {
        if bytes[j] == b'$' && is_unescaped_byte(bytes, j) {
            let next_is_dollar = j + 1 < n && bytes[j + 1] == b'$';
            let next_is_digit = j + 1 < n && bytes[j + 1].is_ascii_digit();
            if !next_is_dollar
                && !next_is_digit
                && j > from
                && !bytes[j - 1].is_ascii_whitespace()
            {
                return Some(j);
            }
            return None;
        }
    }
    None
}

/// Strip raw `http://` / `https://` URLs, decorative box-drawing chars, and expand math
/// placeholders in a single zero-allocation byte pass (ZERO heap allocation per `'h'`).
fn append_clean_speech_text(
    dst: &mut String,
    text: &str,
    math_spans: &[String],
    pad_ws: Option<char>,
) {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;

    while i < n {
        // Zero-allocation raw URL stripping (no `String` allocation on `'h'`!)
        if bytes[i] == b'h' {
            let rest = &text[i..];
            if rest.starts_with("https://") || rest.starts_with("http://") {
                i += if rest.starts_with("https://") { 8 } else { 7 };
                while i < n {
                    let ch = text[i..].chars().next().unwrap();
                    if ch.is_whitespace()
                        || matches!(ch, ')' | ']' | '>' | '，' | '。' | '；' | '）' | '」')
                    {
                        break;
                    }
                    i += ch.len_utf8();
                }
                continue;
            }
        }

        let ch = text[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();

        if pad_ws == Some(ch) {
            i += ch_len;
            continue;
        }

        // Expand math placeholder `\u{E000}<idx>\u{E001}`
        if ch == PH_OPEN {
            let after_open = &text[i + ch_len..];
            if let Some(close_rel) = after_open.find(PH_CLOSE) {
                if let Ok(idx) = after_open[..close_rel].parse::<usize>() {
                    if let Some(tex) = math_spans.get(idx) {
                        push_readable_math(dst, tex);
                        i += ch_len + close_rel + PH_CLOSE.len_utf8();
                        continue;
                    }
                }
            }
        }

        // Replace box-drawing / decorative symbols with space
        if matches!(ch, '│' | '─' | '━' | '═' | '•' | '▪' | '▍') {
            dst.push(' ');
            i += ch_len;
            continue;
        }

        dst.push(ch);
        i += ch_len;
    }
}

/// Convert inline LaTeX math into speakable text if it is a `\text{...}` wrapper or short
/// simple symbol, and cleanly elide complex equation syntax so TTS never reads backslashes.
fn push_readable_math(out: &mut String, tex: &str) {
    let t = tex.trim();
    if t.is_empty() {
        return;
    }
    if let Some(human) = extract_pure_text_command(t) {
        if !human.trim().is_empty() {
            if !out.is_empty() && !out.ends_with(' ') && !out.ends_with(is_han) {
                out.push(' ');
            }
            out.push_str(human.trim());
            return;
        }
    }
    if t.len() <= 6
        && !t.contains('\\')
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'^' | b'+' | b'-' | b'='))
    {
        if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
        for b in t.bytes() {
            if b != b'_' && b != b'^' {
                out.push(b as char);
            }
        }
        return;
    }
    if !out.is_empty() && !out.ends_with(' ') {
        out.push(' ');
    }
}

fn extract_pure_text_command(tex: &str) -> Option<String> {
    let mut s = tex.trim();
    for wrapper in ["\\underline{", "\\textbf{", "\\textit{", "\\mathrm{", "\\text{"] {
        if let Some(rest) = s.strip_prefix(wrapper) {
            if let Some(inner) = rest.strip_suffix('}') {
                s = inner.trim();
            }
        }
    }
    if let Some(rest) = s.strip_prefix("\\text{") {
        if let Some(inner) = rest.strip_suffix('}') {
            s = inner.trim();
        }
    }
    if !s.contains('\\') && !s.contains('{') && !s.contains('}') && s != tex.trim() {
        Some(s.replace("\\&", "&"))
    } else {
        None
    }
}

/// Merge soft-wrapped lines inside a paragraph, dehyphenating `soft-\nwrapped` -> `softwrapped`
/// and joining CJK without spurious ASCII spaces.
fn merge_soft_wrapped_lines(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str(t);
            continue;
        }
        let last = out.chars().next_back().unwrap_or(' ');
        let first = t.chars().next().unwrap_or(' ');
        if last == '-' && first.is_ascii_lowercase() && out.len() >= 2 {
            let before_hyphen = out[..out.len() - 1].chars().next_back();
            if before_hyphen.is_some_and(|c| c.is_ascii_alphabetic()) {
                out.pop();
                out.push_str(t);
                continue;
            }
        }
        let cjk_join = is_han(last)
            || is_kana(last)
            || is_han(first)
            || is_kana(first)
            || matches!(
                last,
                '，' | '。' | '！' | '？' | '；' | '：' | '、' | '（' | '「' | '“'
            );
        if !cjk_join && !last.is_whitespace() && !first.is_whitespace() {
            out.push(' ');
        }
        out.push_str(t);
    }
    out
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// Strip Markdown syntax, raw URLs, fenced code blocks, dense LaTeX formulas, HTML tags,
/// and table borders via `pulldown-cmark` + `math_scan` so TTS reads clean natural prose.
pub fn clean_text_for_speech(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let (prepared, math_spans, pad_ws) = prepare_speech_markdown(raw);
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;

    let mut paragraphs: Vec<String> = Vec::new();
    let mut cur_lines: Vec<String> = Vec::new();
    let mut cur_line = String::new();

    let mut skip_code_depth = 0usize;
    let mut skip_image_depth = 0usize;
    let mut in_table = false;
    let mut table_row_cells: Vec<String> = Vec::new();
    let mut cur_cell = String::new();

    let flush_line = |line: &mut String, lines: &mut Vec<String>| {
        let collapsed = collapse_spaces(line);
        line.clear();
        if !collapsed.is_empty() {
            lines.push(collapsed);
        }
    };

    let flush_para = |line: &mut String, lines: &mut Vec<String>, paras: &mut Vec<String>| {
        flush_line(line, lines);
        if lines.is_empty() {
            return;
        }
        let merged = merge_soft_wrapped_lines(lines);
        lines.clear();
        let trimmed = merged.trim();
        if !trimmed.is_empty() && has_speakable_char(trimmed) {
            paras.push(trimmed.to_string());
        }
    };

    for event in Parser::new_ext(&prepared, opts) {
        match event {
            Event::Start(tag) => match tag {
                Tag::CodeBlock(_) => {
                    flush_para(&mut cur_line, &mut cur_lines, &mut paragraphs);
                    skip_code_depth += 1;
                }
                Tag::Image { .. } => {
                    skip_image_depth += 1;
                }
                Tag::Heading { .. } | Tag::Paragraph | Tag::Item => {
                    flush_para(&mut cur_line, &mut cur_lines, &mut paragraphs);
                }
                Tag::Table(_) => {
                    flush_para(&mut cur_line, &mut cur_lines, &mut paragraphs);
                    in_table = true;
                }
                Tag::TableHead | Tag::TableRow => {
                    table_row_cells.clear();
                }
                Tag::TableCell => {
                    cur_cell.clear();
                }
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::CodeBlock => {
                    skip_code_depth = skip_code_depth.saturating_sub(1);
                }
                TagEnd::Image => {
                    skip_image_depth = skip_image_depth.saturating_sub(1);
                }
                TagEnd::Heading(_) | TagEnd::Paragraph | TagEnd::Item => {
                    flush_para(&mut cur_line, &mut cur_lines, &mut paragraphs);
                }
                TagEnd::Table => {
                    in_table = false;
                }
                TagEnd::TableHead | TagEnd::TableRow => {
                    if !table_row_cells.is_empty() {
                        let joined = table_row_cells.join("，");
                        if has_speakable_char(&joined) {
                            paragraphs.push(joined);
                        }
                        table_row_cells.clear();
                    }
                }
                TagEnd::TableCell => {
                    let collapsed = collapse_spaces(&cur_cell);
                    cur_cell.clear();
                    if !collapsed.is_empty() {
                        table_row_cells.push(collapsed);
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if skip_code_depth > 0 || skip_image_depth > 0 {
                    continue;
                }
                let target = if in_table { &mut cur_cell } else { &mut cur_line };
                append_clean_speech_text(target, &text, &math_spans, pad_ws);
            }
            Event::Code(code) => {
                if skip_code_depth > 0 || skip_image_depth > 0 {
                    continue;
                }
                let trimmed = code.trim();
                if !trimmed.is_empty()
                    && !trimmed.contains("://")
                    && trimmed.chars().count() <= 48
                {
                    let target = if in_table { &mut cur_cell } else { &mut cur_line };
                    target.push_str(trimmed);
                }
            }
            Event::SoftBreak => {
                if skip_code_depth == 0 && skip_image_depth == 0 {
                    if in_table {
                        cur_cell.push(' ');
                    } else {
                        flush_line(&mut cur_line, &mut cur_lines);
                    }
                }
            }
            Event::HardBreak => {
                if skip_code_depth == 0 && skip_image_depth == 0 {
                    if in_table {
                        cur_cell.push(' ');
                    } else {
                        flush_para(&mut cur_line, &mut cur_lines, &mut paragraphs);
                    }
                }
            }
            Event::Rule => {
                flush_para(&mut cur_line, &mut cur_lines, &mut paragraphs);
            }
            Event::Html(html) | Event::InlineHtml(html)
                if skip_code_depth == 0 && skip_image_depth == 0 =>
            {
                let t = html.trim();
                if t.eq_ignore_ascii_case("<br>")
                    || t.eq_ignore_ascii_case("<br/>")
                    || t.eq_ignore_ascii_case("<br />")
                {
                    let target = if in_table { &mut cur_cell } else { &mut cur_line };
                    target.push(' ');
                }
            }
            _ => {}
        }
    }

    flush_para(&mut cur_line, &mut cur_lines, &mut paragraphs);
    paragraphs.join("\n\n")
}

/// Clean `raw` text and plan natural spoken segments with accurate per-segment language
/// detection and breath pauses (`pause_after_ms`) ready for pipelined neural or SAPI playback.
pub fn plan_speech_segments(raw: &str) -> Vec<SpeechSegment> {
    let cleaned = clean_text_for_speech(raw);
    if cleaned.trim().is_empty() {
        return Vec::new();
    }

    let mut segments: Vec<SpeechSegment> = Vec::new();
    let paragraphs: Vec<&str> = cleaned
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();

    for (p_idx, para) in paragraphs.iter().enumerate() {
        let is_last_para = p_idx + 1 == paragraphs.len();
        let sentences = split_natural_sentences(para);
        let sent_count = sentences.len();

        for (s_idx, sent) in sentences.into_iter().enumerate() {
            let is_last_sent = s_idx + 1 == sent_count;
            let lang = detect_segment_lang(&sent);
            let max_chars = match lang {
                "zh" | "ja" | "ko" | "th" => 110,
                _ => 220,
            };

            let pieces = split_overlong_sentence(&sent, max_chars);
            let piece_count = pieces.len();
            for (k, piece) in pieces.into_iter().enumerate() {
                let piece_trim = piece.trim();
                if !has_speakable_char(piece_trim) {
                    continue;
                }
                let is_last_piece = k + 1 == piece_count;
                let pause_after_ms = if !is_last_piece {
                    95
                } else if !is_last_sent {
                    190
                } else if !is_last_para {
                    360
                } else {
                    0
                };
                segments.push(SpeechSegment {
                    text: piece_trim.to_string(),
                    lang,
                    pause_after_ms,
                });
            }
        }
    }

    // Merge tiny trailing fragments (< 4 chars, e.g. lone number or short quote) with predecessor
    // if same language to prevent unnatural hiccups.
    let mut merged: Vec<SpeechSegment> = Vec::with_capacity(segments.len());
    for seg in segments {
        if let Some(prev) = merged.last_mut() {
            if prev.lang == seg.lang
                && prev.pause_after_ms < 300
                && seg.text.chars().count() <= 4
                && prev.text.chars().count() <= 140
            {
                if !matches!(prev.lang, "zh" | "ja") {
                    prev.text.push(' ');
                }
                prev.text.push_str(&seg.text);
                prev.pause_after_ms = seg.pause_after_ms;
                continue;
            }
        }
        merged.push(seg);
    }

    if let Some(last) = merged.last_mut() {
        last.pause_after_ms = 0;
    }

    // Fast time-to-first-audio lead-in split: if segment 0 is a multi-clause sentence,
    // peel off its first natural punctuation clause with `pause_after_ms = 0`.
    if let Some(first) = merged.first() {
        let (trigger_len, min_lead, max_lead) = match first.lang {
            "zh" | "ja" | "ko" | "th" => (22usize, 6usize, 28usize),
            _ => (60usize, 16usize, 68usize),
        };
        let char_len = first.text.chars().count();
        if char_len > trigger_len {
            let chars: Vec<(usize, char)> = first.text.char_indices().collect();
            let search_end = max_lead.min(chars.len().saturating_sub(4));
            let lead_cut = (min_lead..search_end).find_map(|i| {
                let ch = chars[i].1;
                if matches!(ch, '，' | '；' | '：' | '、' | ';' | '—' | '–') {
                    return Some(i + 1);
                }
                if ch == ',' {
                    let is_num = i > 0
                        && i + 1 < chars.len()
                        && chars[i - 1].1.is_ascii_digit()
                        && chars[i + 1].1.is_ascii_digit();
                    if !is_num {
                        return Some(i + 1);
                    }
                }
                None
            });
            if let Some(split_idx) = lead_cut {
                let byte_pos = chars[split_idx].0;
                let head = first.text[..byte_pos].trim().to_string();
                let tail = first.text[byte_pos..].trim().to_string();
                if has_speakable_char(&head) && has_speakable_char(&tail) {
                    let lang = first.lang;
                    let orig_pause = first.pause_after_ms;
                    merged[0] = SpeechSegment {
                        text: tail,
                        lang,
                        pause_after_ms: orig_pause,
                    };
                    merged.insert(
                        0,
                        SpeechSegment {
                            text: head,
                            lang,
                            pause_after_ms: 0,
                        },
                    );
                }
            }
        }
    }

    merged
}

fn has_speakable_char(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_alphanumeric() || is_han(c) || is_kana(c) || is_hangul(c))
}

fn split_natural_sentences(para: &str) -> Vec<String> {
    let base = crate::core::tm::split_sentences(para);
    if base.is_empty() && !para.trim().is_empty() {
        vec![para.trim().to_string()]
    } else {
        base
    }
}

/// Split an overly long sentence cleanly at natural clause punctuation or word boundaries.
fn split_overlong_sentence(sentence: &str, max_chars: usize) -> Vec<String> {
    if sentence.chars().count() <= max_chars {
        return vec![sentence.to_string()];
    }

    let mut out = Vec::new();
    let mut remaining = sentence.trim();
    let min_chunk = (max_chars / 3).max(12);

    while remaining.chars().count() > max_chars {
        let chars: Vec<(usize, char)> = remaining.char_indices().collect();
        let limit = max_chars.min(chars.len());

        let mut cut_char = find_best_clause_cut(&chars, min_chunk, limit, |c| {
            matches!(c, '；' | ';' | '：' | '—' | '–')
        });
        if cut_char.is_none() {
            cut_char = find_best_clause_cut(&chars, min_chunk, limit, |c| {
                matches!(c, '，' | ',' | '、')
            });
        }
        if cut_char.is_none() {
            cut_char = find_best_clause_cut(&chars, min_chunk, limit, |c| c.is_whitespace());
        }
        let split_idx = cut_char.unwrap_or(limit);
        let byte_pos = if split_idx >= chars.len() {
            remaining.len()
        } else {
            chars[split_idx].0
        };
        let head = remaining[..byte_pos].trim();
        if !head.is_empty() {
            out.push(head.to_string());
        }
        remaining = remaining[byte_pos..].trim();
        if remaining.is_empty() {
            break;
        }
    }

    if !remaining.is_empty() {
        out.push(remaining.to_string());
    }
    out
}

fn find_best_clause_cut<F>(
    chars: &[(usize, char)],
    min_idx: usize,
    max_idx: usize,
    pred: F,
) -> Option<usize>
where
    F: Fn(char) -> bool,
{
    for i in (min_idx..max_idx).rev() {
        let ch = chars[i].1;
        if pred(ch) {
            if ch == ','
                && i > 0
                && i + 1 < chars.len()
                && chars[i - 1].1.is_ascii_digit()
                && chars[i + 1].1.is_ascii_digit()
            {
                continue;
            }
            return Some((i + 1).min(chars.len()));
        }
    }
    None
}

/// Escape XML text content for SSML (`&`, `<`, `>`, `"`, `'`).
pub fn escape_ssml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() && !matches!(c, '\n' | '\r' | '\t') => {}
            c => out.push(c),
        }
    }
    out
}

/// Map UI speech rate (`"0.8x"`..`"1.5x"`) to Edge SSML prosody percentage (`"-20%"`..`"+50%"`).
pub fn rate_code_to_edge_percent(rate: &str) -> &'static str {
    match rate.trim().to_ascii_lowercase().as_str() {
        "0.8x" => "-20%",
        "1.0x" => "+0%",
        "1.25x" => "+25%",
        "1.5x" => "+50%",
        _ => "+0%",
    }
}

/// Map UI speech rate (`"0.8x"`..`"1.5x"`) to OpenAI TTS numeric `speed` (`0.25..=4.0`).
pub fn rate_code_to_float(rate: &str) -> f32 {
    match rate.trim().to_ascii_lowercase().as_str() {
        "0.8x" => 0.8,
        "1.0x" => 1.0,
        "1.25x" => 1.25,
        "1.5x" => 1.5,
        _ => 1.0,
    }
}

/// Build an SSML `<speak>` payload for Microsoft Edge Neural TTS.
pub fn build_edge_ssml(text: &str, voice_name: &str, rate_code: &str) -> String {
    let rate_pct = rate_code_to_edge_percent(rate_code);
    let locale = voice_locale_from_short_name(voice_name);
    let escaped = escape_ssml_text(text);
    format!(
        "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='{locale}'>\
         <voice name='{voice_name}'><prosody pitch='+0Hz' rate='{rate_pct}' volume='+0%'>{escaped}</prosody></voice>\
         </speak>"
    )
}

/// Build an SSML document for local SAPI5 / OneCore voices with natural clause & segment pauses.
pub fn build_sapi_ssml(segments: &[SpeechSegment]) -> String {
    let mut out = String::from("<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis'>");
    for seg in segments {
        let escaped = escape_ssml_text(&seg.text);
        let with_breaks = escaped
            .replace('；', "；<break time='130ms'/>")
            .replace('：', "：<break time='110ms'/>")
            .replace("——", "<break time='140ms'/>");
        out.push_str(&with_breaks);
        if seg.pause_after_ms > 0 {
            out.push_str(&format!("<break time='{}ms'/>", seg.pause_after_ms));
        }
    }
    out.push_str("</speak>");
    out
}

fn voice_locale_from_short_name(short_name: &str) -> &str {
    let mut dashes = short_name.match_indices('-');
    let _first = dashes.next();
    if let Some((second_idx, _)) = dashes.next() {
        &short_name[..second_idx]
    } else {
        "en-US"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_strips_markdown_urls_code_and_dense_latex_while_preserving_prose() {
        let input = "## 前向扩散过程\n\n\
            **Song & Ermon (2019)** 提出了 [去噪分数匹配](https://example.com/paper)，\n\
            详见 `score_fn` 和 $\\underline{\\text{朗之万动力学}}$。\n\n\
            $$\\nabla_{\\mathbf{x}} \\log p(\\mathbf{x}) = -\\frac{\\epsilon}{\\sigma}$$\n\n\
            ```python\nprint('ignore code')\n```\n\n\
            - 第一点：自然停顿\n- 第二点：流畅朗读";

        let cleaned = clean_text_for_speech(input);
        assert!(cleaned.contains("前向扩散过程"), "heading kept: {cleaned}");
        assert!(!cleaned.contains("##"), "no hash markers: {cleaned}");
        assert!(!cleaned.contains("**"), "no bold markers: {cleaned}");
        assert!(!cleaned.contains("https://"), "URL stripped: {cleaned}");
        assert!(cleaned.contains("去噪分数匹配"), "link label kept: {cleaned}");
        assert!(cleaned.contains("朗之万动力学"), "underline text kept: {cleaned}");
        assert!(!cleaned.contains("\\nabla"), "dense LaTeX elided: {cleaned}");
        assert!(!cleaned.contains("ignore code"), "fenced code skipped: {cleaned}");
        assert!(cleaned.contains("第一点：自然停顿"));
        assert!(cleaned.contains("第二点：流畅朗读"));
    }

    #[test]
    fn speech_plain_emitter_strips_raw_urls_html_tables_and_cjk_bold_without_per_h_allocs() {
        let heavy_h = "This is the high-throughput hypothesis that has healthy http://example.org/skip \
                       and https://rust-lang.org/path?q=1，中文**（重点）**测试<br>下一句 \
                       ![隐藏图](https://img.example/a.png) 价格 $100。";
        let cleaned = clean_text_for_speech(heavy_h);
        assert!(!cleaned.contains("http://"), "http URL leaked: {cleaned}");
        assert!(!cleaned.contains("https://"), "https URL leaked: {cleaned}");
        assert!(!cleaned.contains("**"), "CJK bold markers leaked: {cleaned}");
        assert!(!cleaned.contains("<br>"), "HTML tag leaked: {cleaned}");
        assert!(!cleaned.contains("隐藏图"), "image alt leaked: {cleaned}");
        assert!(cleaned.contains("This is the high-throughput hypothesis"));
        assert!(cleaned.contains("中文（重点）测试"));
        assert!(cleaned.contains("$100"));

        // GFM tables are read cleanly as comma-separated cells
        let tbl = "| 项目 | 数值 |\n|---|---|\n| 延迟 | 2ms |";
        let tbl_clean = clean_text_for_speech(tbl);
        assert!(tbl_clean.contains("项目，数值"), "got: {tbl_clean}");
        assert!(tbl_clean.contains("延迟，2ms"), "got: {tbl_clean}");

        // Verify zero-allocation append_clean_speech_text leaves pre-reserved buffer capacity untouched
        let mut dst = String::with_capacity(4096);
        let cap_before = dst.capacity();
        let sample = "the this that with have which high hope http://a.b/c https://d.e/f hello world ".repeat(20);
        append_clean_speech_text(&mut dst, &sample, &[], None);
        assert_eq!(dst.capacity(), cap_before, "dst should not reallocate");
        assert!(!dst.contains("http"));
        assert!(dst.contains("hello world"));
    }

    #[test]
    fn plan_speech_segments_merges_soft_wraps_and_assigns_natural_pauses() {
        let input = "This is a soft-\nwrapped OCR sen-\ntence with e.g. v2.5.0 inside. Second sentence here!\n\nNew paragraph starts.";
        let segs = plan_speech_segments(input);
        assert_eq!(segs.len(), 3, "got: {segs:?}");
        assert!(segs[0].text.contains("softwrapped") || segs[0].text.contains("sentence"));
        assert!(segs[0].text.contains("e.g. v2.5.0"));
        assert_eq!(segs[0].pause_after_ms, 190);
        assert_eq!(segs[1].pause_after_ms, 360);
        assert_eq!(segs[2].pause_after_ms, 0);
    }

    #[test]
    fn detect_segment_lang_identifies_spanish_french_german_and_cjk() {
        assert_eq!(
            detect_segment_lang(
                "China destruye mezquitas y considera el islam como una «enfermedad mental»."
            ),
            "es"
        );
        assert_eq!(detect_segment_lang("¿Lo apoyas?"), "es");
        assert_eq!(
            detect_segment_lang("C'est une belle journée pour apprendre le français."),
            "fr"
        );
        assert_eq!(
            detect_segment_lang("Das ist eine sehr gute Übersetzung für Windows."),
            "de"
        );
        assert_eq!(detect_segment_lang("Привет, мир! Это тест."), "ru");
        assert_eq!(detect_segment_lang("你好，世界！这是测试。"), "zh");
        assert_eq!(detect_segment_lang("日本語のテストです。"), "ja");
        assert_eq!(detect_segment_lang("안녕하세요 테스트입니다."), "ko");
        assert_eq!(
            detect_segment_lang("The model runs locally on Windows with native Direct2D."),
            "en"
        );
    }

    #[test]
    fn split_overlong_sentence_breaks_on_clause_punctuation() {
        let long_zh = "这是一段非常非常长的中文译文，包含很多分句和解释性内容；我们需要在合理的标点处进行自然切分，让语音引擎能够快速起播，同时保持流畅自然的换气停顿节奏，避免整句一口气读完导致的机械感，并且确保不会在词语中间生硬打断。";
        let parts = split_overlong_sentence(long_zh, 60);
        assert!(parts.len() >= 2, "expected clause splits, got: {parts:?}");
        for p in &parts {
            assert!(p.chars().count() <= 60, "piece exceeded limit: {p}");
        }
    }

    #[test]
    fn ssml_builders_escape_xml_entities() {
        let edge = build_edge_ssml("Song & Ermon <2019>", "zh-CN-XiaoxiaoNeural", "1.25x");
        assert!(edge.contains("Song &amp; Ermon &lt;2019&gt;"));
        assert!(edge.contains("rate='+25%'"));
        assert!(edge.contains("xml:lang='zh-CN'"));

        let segs = vec![
            SpeechSegment {
                text: "第一句；继续".into(),
                lang: "zh",
                pause_after_ms: 190,
            },
            SpeechSegment {
                text: "第二句".into(),
                lang: "zh",
                pause_after_ms: 0,
            },
        ];
        let sapi = build_sapi_ssml(&segs);
        assert!(sapi.contains("<break time='130ms'/>"));
        assert!(sapi.contains("<break time='190ms'/>"));
    }
}
