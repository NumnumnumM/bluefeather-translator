//! Speech-oriented text preprocessing, multi-language detection, natural sentence/clause
//! chunking, and XML-safe SSML generation for neural & local TTS engines.

use crate::core::languages::{is_han, is_hangul, is_kana};

/// A single natural spoken unit scheduled into the pipelined TTS player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechSegment {
    /// Cleaned spoken text (no Markdown markers, URLs, dense LaTeX, or broken soft wraps).
    pub text: String,
    /// Detected language code (`"zh"`, `"en"`, `"ja"`, `"ko"`, `"es"`, `"fr"`, `"de"`,
    /// `"ru"`, `"it"`, `"pt"`, `"ar"`, `"th"`, `"vi"`).
    pub lang: &'static str,
    /// Natural breath pause in milliseconds after this segment (`180ms` sentence, `360ms` paragraph, `90ms` clause).
    pub pause_after_ms: u32,
}

fn is_latin(c: char) -> bool {
    c.is_ascii_alphabetic() || (('\u{00C0}'..='\u{024F}').contains(&c) && c.is_alphabetic())
}

fn is_cyrillic(c: char) -> bool {
    ('\u{0400}'..='\u{04FF}').contains(&c)
}

fn is_arabic(c: char) -> bool {
    ('\u{0600}'..='\u{06FF}').contains(&c) || ('\u{0750}'..='\u{077F}').contains(&c)
}

fn is_thai(c: char) -> bool {
    ('\u{0E00}'..='\u{0E7F}').contains(&c)
}

fn is_vietnamese_diacritic(c: char) -> bool {
    ('\u{1EA0}'..='\u{1EF9}').contains(&c) || matches!(c, 'ă' | 'Ă' | 'đ' | 'Đ' | 'ơ' | 'Ơ' | 'ư' | 'Ư')
}

/// Backward-compatible dominant speech language detector returning `"zh"`, `"ja"`, `"ko"`, or `"en"`.
pub fn detect_speech_lang(text: &str) -> &'static str {
    let mut han = 0usize;
    let mut kana = 0usize;
    let mut hangul = 0usize;
    let mut latin = 0usize;

    for ch in text.chars() {
        if is_han(ch) {
            han += 1;
        } else if is_kana(ch) {
            kana += 1;
        } else if is_hangul(ch) {
            hangul += 1;
        } else if is_latin(ch) {
            latin += 1;
        }
    }

    let cjk = han + kana + hangul;
    if cjk == 0 || latin > cjk.saturating_mul(3) {
        return "en";
    }
    if hangul > 0 && hangul >= kana && (han == 0 || hangul.saturating_mul(4) >= han) {
        return "ko";
    }
    if kana > 0 && kana >= hangul && (han == 0 || kana.saturating_mul(5) >= han) {
        return "ja";
    }
    if han > 0 {
        return "zh";
    }
    if hangul > 0 {
        return "ko";
    }
    if kana > 0 {
        return "ja";
    }
    "en"
}

/// Extended multi-language detector for neural TTS voice routing:
/// distinguishes `"zh"`, `"ja"`, `"ko"`, `"ru"`, `"ar"`, `"th"`, `"vi"`, `"es"`, `"fr"`,
/// `"de"`, `"pt"`, `"it"`, and `"en"`.
pub fn detect_segment_lang(text: &str) -> &'static str {
    let mut han = 0usize;
    let mut kana = 0usize;
    let mut hangul = 0usize;
    let mut cyrillic = 0usize;
    let mut arabic = 0usize;
    let mut thai = 0usize;
    let mut viet = 0usize;
    let mut latin = 0usize;

    for ch in text.chars() {
        if is_han(ch) {
            han += 1;
        } else if is_kana(ch) {
            kana += 1;
        } else if is_hangul(ch) {
            hangul += 1;
        } else if is_cyrillic(ch) {
            cyrillic += 1;
        } else if is_arabic(ch) {
            arabic += 1;
        } else if is_thai(ch) {
            thai += 1;
        } else if is_latin(ch) {
            latin += 1;
            if is_vietnamese_diacritic(ch) {
                viet += 1;
            }
        }
    }

    let cjk = han + kana + hangul;
    if cjk > 0 && latin <= cjk.saturating_mul(3) {
        if hangul > 0 && hangul >= kana && (han == 0 || hangul.saturating_mul(4) >= han) {
            return "ko";
        }
        if kana > 0 && kana >= hangul && (han == 0 || kana.saturating_mul(5) >= han) {
            return "ja";
        }
        if han > 0 {
            return "zh";
        }
        if hangul > 0 {
            return "ko";
        }
        if kana > 0 {
            return "ja";
        }
    }

    if cyrillic > 0 && cyrillic >= latin / 2 {
        return "ru";
    }
    if arabic > 0 && arabic >= latin / 2 {
        return "ar";
    }
    if thai > 0 && thai >= latin / 2 {
        return "th";
    }
    if viet >= 2 || (viet >= 1 && latin <= 24) {
        return "vi";
    }

    // Distinguish major European Latin-script languages via unmistakable punctuation/diacritics
    // and high-signal function-word scoring (conservative: defaults to `"en"` unless clearly matched).
    let lower = text.to_lowercase();
    let mut es_score = 0i32;
    let mut fr_score = 0i32;
    let mut de_score = 0i32;
    let mut pt_score = 0i32;
    let mut it_score = 0i32;
    let mut en_score = 0i32;

    if lower.contains('¿') || lower.contains('¡') || lower.contains('ñ') {
        es_score += 5;
    }
    if lower.contains('ß') || lower.contains('ä') || lower.contains('ö') || lower.contains('ü') {
        de_score += 4;
    }
    if lower.contains('ã') || lower.contains('õ') {
        pt_score += 5;
    }
    if lower.contains('œ') || lower.contains('ê') || lower.contains('è') || lower.contains('à') {
        fr_score += 3;
    }
    if lower.contains('ç') {
        fr_score += 2;
        pt_score += 2;
    }
    if lower.contains('«') || lower.contains('»') {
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

/// Strip Markdown syntax, raw URLs, fenced code blocks, dense LaTeX formulas, and box-drawing
/// table borders so TTS reads clean natural prose instead of spelling out markup symbols.
pub fn clean_text_for_speech(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut in_display_math = false;

    let flush_para = |lines: &mut Vec<String>, out: &mut Vec<String>| {
        if lines.is_empty() {
            return;
        }
        let merged = merge_soft_wrapped_lines(lines);
        lines.clear();
        let trimmed = merged.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    };

    for raw_line in normalized.lines() {
        let trimmed = raw_line.trim();

        // 1. Toggle fenced code blocks (``` / ~~~) — skip code body entirely for speech
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            flush_para(&mut current_lines, &mut paragraphs);
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        // 2. Skip standalone display LaTeX blocks (`$$ ... $$` or `\[ ... \]`)
        if in_display_math {
            if trimmed.contains("$$") || trimmed.contains("\\]") || trimmed.contains("\\end{") {
                in_display_math = false;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("$$") {
            flush_para(&mut current_lines, &mut paragraphs);
            if !rest.contains("$$") {
                in_display_math = true;
            }
            continue;
        }
        if trimmed.starts_with("\\[") {
            flush_para(&mut current_lines, &mut paragraphs);
            if !trimmed.contains("\\]") {
                in_display_math = true;
            }
            continue;
        }
        if trimmed.starts_with("\\begin{") {
            flush_para(&mut current_lines, &mut paragraphs);
            if !trimmed.contains("\\end{") {
                in_display_math = true;
            }
            continue;
        }

        // 3. Blank line -> paragraph break
        if trimmed.is_empty() {
            flush_para(&mut current_lines, &mut paragraphs);
            continue;
        }

        // 4. Skip horizontal rules & Markdown table separator / box-drawing lines
        if is_decorative_or_rule_line(trimmed) {
            flush_para(&mut current_lines, &mut paragraphs);
            continue;
        }

        // 5. Headings & list items force clean paragraph/item boundaries
        let (is_structural_break, body_line) = strip_line_markdown_prefix(trimmed);
        if is_structural_break {
            flush_para(&mut current_lines, &mut paragraphs);
        }

        let cleaned = clean_inline_markdown_and_math(body_line);
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            continue;
        }

        if is_structural_break {
            // Keep headings and bullet items as their own spoken unit so they pause cleanly
            paragraphs.push(cleaned.to_string());
        } else {
            current_lines.push(cleaned.to_string());
        }
    }
    flush_para(&mut current_lines, &mut paragraphs);

    paragraphs.join("\n\n")
}

fn is_decorative_or_rule_line(line: &str) -> bool {
    line.len() >= 3
        && line.chars().all(|c| {
            matches!(
                c,
                '-' | '_'
                    | '*'
                    | '='
                    | '|'
                    | ':'
                    | ' '
                    | '─'
                    | '━'
                    | '═'
                    | '┼'
                    | '┬'
                    | '┴'
                    | '├'
                    | '┤'
                    | '┌'
                    | '┐'
                    | '└'
                    | '┘'
            )
        })
}

fn strip_line_markdown_prefix(line: &str) -> (bool, &str) {
    let mut s = line.trim_start();
    let mut structural = false;

    // Strip blockquote `> `
    while let Some(rest) = s.strip_prefix('>') {
        s = rest.trim_start();
    }

    // Strip ATX headings `# `, `## `, ...
    let hashes = s.bytes().take_while(|&b| b == b'#').count();
    if hashes > 0 && hashes <= 6 && s.as_bytes().get(hashes).is_some_and(|&b| b == b' ' || b == b'\t') {
        s = s[hashes..].trim_start();
        s = s.trim_end_matches('#').trim_end();
        return (true, s);
    }

    // Strip bullet list markers (`- `, `* `, `+ `, `• `, `▪ `)
    for prefix in ["- [ ] ", "- [x] ", "- [X] ", "- ", "* ", "+ ", "• ", "· ", "▪ "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return (true, rest.trim_start());
        }
    }

    // Strip ordered list markers (`1. `, `2) `)
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 && digits <= 3 {
        let rest = &s[digits..];
        if let Some(after) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            structural = true;
            s = after.trim_start();
        }
    }

    (structural, s)
}

fn clean_inline_markdown_and_math(line: &str) -> String {
    // 1. Replace Markdown tables `| a | b |` with comma-separated cells
    let work = if line.starts_with('|') && line.ends_with('|') && line.len() > 2 {
        line.trim_matches('|')
            .split('|')
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect::<Vec<_>>()
            .join("，")
    } else {
        line.to_string()
    };

    // 2. Strip HTML tags `<...>` (e.g. `<br>`, `<sup>2</sup>`)
    let mut no_html = String::with_capacity(work.len());
    let chars: Vec<char> = work.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        if chars[i] == '<' {
            if let Some(close) = (i + 1..n.min(i + 48)).find(|&k| chars[k] == '>') {
                let inner: String = chars[i + 1..close].iter().collect();
                let tag_like = inner
                    .trim_start_matches('/')
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic());
                if tag_like {
                    if inner.trim().eq_ignore_ascii_case("br")
                        || inner.trim().eq_ignore_ascii_case("br/")
                    {
                        no_html.push(' ');
                    }
                    i = close + 1;
                    continue;
                }
            }
        }
        no_html.push(chars[i]);
        i += 1;
    }

    // 3. Process Markdown images/links, inline code, inline LaTeX math, and URLs
    let chars: Vec<char> = no_html.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(no_html.len());
    i = 0;

    while i < n {
        // Inline display math `$$...$$`
        if chars[i] == '$' && i + 1 < n && chars[i + 1] == '$' && (i == 0 || chars[i - 1] != '\\') {
            if let Some(close) = find_double_char(&chars, i + 2, '$') {
                let inner: String = chars[i + 2..close].iter().collect();
                push_readable_math(&mut out, &inner);
                i = close + 2;
                continue;
            }
        }
        // Inline LaTeX `\(...\)` or `\[...\]`
        if chars[i] == '\\' && i + 1 < n && (chars[i + 1] == '(' || chars[i + 1] == '[') {
            let close_ch = if chars[i + 1] == '(' { ')' } else { ']' };
            if let Some(close) = find_escaped_close(&chars, i + 2, close_ch) {
                let inner: String = chars[i + 2..close].iter().collect();
                push_readable_math(&mut out, &inner);
                i = close + 2;
                continue;
            }
        }
        // Inline math `$...$` (skip currency like `$100`)
        if chars[i] == '$'
            && (i == 0 || chars[i - 1] != '\\')
            && i + 1 < n
            && chars[i + 1] != '$'
            && !chars[i + 1].is_whitespace()
        {
            if let Some(close) = find_single_dollar_close(&chars, i + 1) {
                let inner: String = chars[i + 1..close].iter().collect();
                if is_likely_math_expr(&inner) {
                    push_readable_math(&mut out, &inner);
                    i = close + 1;
                    continue;
                }
            }
        }

        // Markdown image `![alt](url)` -> skip completely
        if chars[i] == '!' && i + 1 < n && chars[i + 1] == '[' {
            if let Some((_, end_idx)) = parse_md_link(&chars, i + 1) {
                i = end_idx;
                continue;
            }
        }
        // Markdown link `[label](url)` -> read `label` only
        if chars[i] == '[' {
            if let Some((label, end_idx)) = parse_md_link(&chars, i) {
                if !label.trim().is_empty() {
                    out.push_str(label.trim());
                }
                i = end_idx;
                continue;
            }
        }

        // Inline code `` `code` `` -> unwrap backticks, skip raw URLs inside backticks
        if chars[i] == '`' {
            let mut ticks = 0usize;
            while i + ticks < n && chars[i + ticks] == '`' {
                ticks += 1;
            }
            if let Some(close_start) = find_backtick_run(&chars, i + ticks, ticks) {
                let code: String = chars[i + ticks..close_start].iter().collect();
                let trimmed_code = code.trim();
                if !trimmed_code.is_empty()
                    && !trimmed_code.contains("://")
                    && trimmed_code.chars().count() <= 48
                {
                    out.push_str(trimmed_code);
                }
                i = close_start + ticks;
                continue;
            }
            i += ticks;
            continue;
        }

        // Raw URLs `http://...` / `https://...` -> skip noisy URL string
        if chars[i] == 'h' && starts_with_url(&chars, i) {
            while i < n
                && !chars[i].is_whitespace()
                && !matches!(chars[i], ')' | ']' | '>' | '，' | '。' | '；' | '）' | '」')
            {
                i += 1;
            }
            continue;
        }

        // Strip emphasis / strikethrough markers (`**`, `__`, `~~`, standalone `*`)
        if (chars[i] == '*' || chars[i] == '_' || chars[i] == '~')
            && i + 1 < n
            && chars[i + 1] == chars[i]
        {
            i += 2;
            continue;
        }
        if chars[i] == '*' && (i == 0 || chars[i - 1] != '\\') {
            i += 1;
            continue;
        }

        // Skip box-drawing / decorative dividers
        if matches!(chars[i], '│' | '─' | '━' | '═' | '•' | '▪' | '▍') {
            out.push(' ');
            i += 1;
            continue;
        }

        out.push(chars[i]);
        i += 1;
    }

    collapse_spaces(&out)
}

fn find_double_char(chars: &[char], from: usize, ch: char) -> Option<usize> {
    let mut j = from;
    while j + 1 < chars.len() {
        if chars[j] == ch && chars[j + 1] == ch && (j == 0 || chars[j - 1] != '\\') {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn find_escaped_close(chars: &[char], from: usize, close_ch: char) -> Option<usize> {
    let mut j = from;
    while j + 1 < chars.len() {
        if chars[j] == '\\' && chars[j + 1] == close_ch {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn find_single_dollar_close(chars: &[char], from: usize) -> Option<usize> {
    for j in from..chars.len() {
        if chars[j] == '$' && (j == 0 || chars[j - 1] != '\\') {
            let next_is_dollar = j + 1 < chars.len() && chars[j + 1] == '$';
            let next_is_digit = j + 1 < chars.len() && chars[j + 1].is_ascii_digit();
            if !next_is_dollar && !next_is_digit && j > from && !chars[j - 1].is_whitespace() {
                return Some(j);
            }
            return None;
        }
    }
    None
}

fn is_likely_math_expr(inner: &str) -> bool {
    let t = inner.trim();
    if t.is_empty() {
        return false;
    }
    if t.chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-' | '–' | '—'))
    {
        return false;
    }
    t.contains('\\')
        || t.contains('_')
        || t.contains('^')
        || t.contains('{')
        || t.contains('=')
        || (t.len() == 1 && t.as_bytes()[0].is_ascii_alphabetic())
}

/// Convert inline LaTeX math into speakable text if it is a `\text{...}` wrapper or short
/// simple symbol, and cleanly elide complex equation syntax so TTS never reads backslashes.
fn push_readable_math(out: &mut String, tex: &str) {
    let t = tex.trim();
    if t.is_empty() {
        return;
    }
    // Extract human text inside `\underline{\text{...}}` / `\text{...}` (common in OCR hyperlinks!)
    if let Some(human) = extract_pure_text_command(t) {
        if !human.trim().is_empty() {
            if !out.is_empty() && !out.ends_with(' ') && !out.ends_with(|c: char| is_han(c)) {
                out.push(' ');
            }
            out.push_str(human.trim());
            return;
        }
    }
    // Simple 1-token variable (`x`, `T`, `x_0`, `t`) -> read cleanly
    if t.len() <= 6
        && !t.contains('\\')
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '^' | '+' | '-' | '='))
    {
        let clean: String = t.chars().filter(|&c| c != '_' && c != '^').collect();
        if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
        out.push_str(&clean);
        return;
    }
    // Dense multi-command LaTeX formula -> insert clean space instead of reading `\nabla \mathbf`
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

fn parse_md_link(chars: &[char], open_bracket: usize) -> Option<(String, usize)> {
    let mut j = open_bracket + 1;
    let mut depth = 1usize;
    while j < chars.len() && depth > 0 {
        match chars[j] {
            '[' => depth += 1,
            ']' => depth -= 1,
            _ => {}
        }
        j += 1;
    }
    if depth != 0 || j >= chars.len() || chars[j] != '(' {
        return None;
    }
    let label: String = chars[open_bracket + 1..j - 1].iter().collect();
    let mut k = j + 1;
    let mut pdepth = 1usize;
    while k < chars.len() && pdepth > 0 {
        match chars[k] {
            '(' => pdepth += 1,
            ')' => pdepth -= 1,
            _ => {}
        }
        k += 1;
    }
    if pdepth != 0 {
        return None;
    }
    Some((label, k))
}

fn find_backtick_run(chars: &[char], from: usize, ticks: usize) -> Option<usize> {
    let mut j = from;
    while j < chars.len() {
        if chars[j] == '`' {
            let start = j;
            let mut run = 0usize;
            while j < chars.len() && chars[j] == '`' {
                run += 1;
                j += 1;
            }
            if run == ticks {
                return Some(start);
            }
        } else {
            j += 1;
        }
    }
    None
}

fn starts_with_url(chars: &[char], idx: usize) -> bool {
    let slice: String = chars[idx..(idx + 8).min(chars.len())].iter().collect();
    slice.starts_with("https://") || slice.starts_with("http://")
}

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
        // Dehyphenate soft-wrapped English words (`trans-\nlation` -> `translation`)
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
            || matches!(last, '，' | '。' | '！' | '？' | '；' | '：' | '、' | '（' | '「' | '“');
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
    // peel off its first natural punctuation clause (`6..=28` CJK / `16..=68` Latin) with
    // `pause_after_ms = 0` so playback begins 3-4x faster (~350ms vs ~1900ms) while
    // segment 1 prefetches seamlessly in parallel.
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
                            // Neural TTS already renders natural trailing comma prosody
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
    s.chars().any(|c| c.is_alphanumeric() || is_han(c) || is_kana(c) || is_hangul(c))
}

fn split_natural_sentences(para: &str) -> Vec<String> {
    // Reuse core TM's abbreviation-, decimal-, URL-, and multi-byte-safe sentence splitter!
    let base = crate::core::tm::split_sentences(para);
    if base.is_empty() && !para.trim().is_empty() {
        vec![para.trim().to_string()]
    } else {
        base
    }
}

/// Split an overly long sentence cleanly at natural clause punctuation (`;`, `；`, `：`, `，`, `, `, `—`, `——`)
/// or word boundaries so phrasing stays breathable and first-audio latency stays low.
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

        // Tier 1: strong clause boundary (`；`, `;`, `：`, `:`, `—`, `–`)
        let mut cut_char = find_best_clause_cut(&chars, min_chunk, limit, |c| {
            matches!(c, '；' | ';' | '：' | '—' | '–')
        });
        // Tier 2: comma / pause (`，`, `,`, `、`)
        if cut_char.is_none() {
            cut_char = find_best_clause_cut(&chars, min_chunk, limit, |c| {
                matches!(c, '，' | ',' | '、')
            });
        }
        // Tier 3: ASCII/Unicode space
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
            // Avoid splitting decimal/thousands numbers like `1,000`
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
        // Inject gentle clause pauses for SAPI5 / OneCore where concatenative voices tend to rush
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
    // `zh-CN-XiaoxiaoNeural` -> `zh-CN`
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
