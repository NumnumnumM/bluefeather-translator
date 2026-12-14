//! Dual-track Word Card engine (方案 C):
//! - Track 1: Structured tagged (`[词头]` / `[释义]` / `[例句]` / ...) or JSON dictionary cards,
//!   plus smart heuristic extraction for legacy Markdown dictionary outputs.
//! - Track 2: Universal streaming-safe Markdown -> styled `RichText` renderer so raw `**`,
//!   `###`, or `- ` format markers never appear in Popup, MainWindow, Vocab Flashcards, or Anki.

use crate::core::languages::{is_cjk, is_kana_or_hangul, is_word_char};
use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WordSense {
    pub pos: String,
    pub domain: String,
    pub meaning: String,
    pub en_gloss: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WordExample {
    pub sentence: String,
    pub translation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrillChipKind {
    Lemma,
    Synonym,
    Antonym,
    Form,
    Collocation,
}

impl DrillChipKind {
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Lemma => "原型",
            Self::Synonym => "近义",
            Self::Antonym => "反义",
            Self::Form => "词形",
            Self::Collocation => "搭配",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrillChip {
    pub kind: DrillChipKind,
    pub label: String,
    pub term: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WordCardData {
    pub headword: String,
    pub lemma: String,
    pub phonetic: String,
    pub level: String,
    pub forms: Vec<String>,
    pub senses: Vec<WordSense>,
    pub collocations: Vec<String>,
    pub examples: Vec<WordExample>,
    pub synonyms: Vec<String>,
    pub antonyms: Vec<String>,
    pub etymology: String,
    pub nuance: String,
    /// `true` when neither structured tags/JSON nor dictionary heuristics matched
    /// and display should use the Markdown-to-RichText fallback directly.
    pub raw_fallback: bool,
}

impl WordCardData {
    pub fn has_deep_analysis(&self) -> bool {
        !self.etymology.is_empty() || !self.nuance.is_empty()
    }

    pub fn unique_pos_tags(&self) -> Vec<String> {
        let mut out = Vec::new();
        for s in &self.senses {
            let p = s.pos.trim();
            if !p.is_empty() && !out.iter().any(|existing: &String| existing.eq_ignore_ascii_case(p)) {
                out.push(p.to_string());
                if out.len() >= 4 {
                    break;
                }
            }
        }
        out
    }

    /// Concise summary of senses used as a hint for on-demand Deep Analysis.
    pub fn brief_summary(&self) -> String {
        let mut parts = Vec::new();
        for s in self.senses.iter().take(2) {
            if !s.pos.is_empty() {
                parts.push(format!("{} {}", s.pos, s.meaning));
            } else if !s.meaning.is_empty() {
                parts.push(s.meaning.clone());
            }
        }
        parts.join("；")
    }
}

// ---------------------------------------------------------------------------
// Text & Markdown cleaning helpers
// ---------------------------------------------------------------------------

struct RichBuilder {
    text: String,
    char_len: usize,
    spans: Vec<StyleSpan>,
}

impl RichBuilder {
    fn new() -> Self {
        Self {
            text: String::new(),
            char_len: 0,
            spans: Vec::new(),
        }
    }

    fn push(&mut self, s: &str, style: InlineStyle) {
        if s.is_empty() {
            return;
        }
        let start = self.char_len;
        let count = s.chars().count();
        self.text.push_str(s);
        self.char_len += count;
        if !style.is_empty() {
            self.spans.push(StyleSpan::new(start, self.char_len, style));
        }
    }

    fn push_newline(&mut self) {
        self.push("\n", InlineStyle::NONE);
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn build(self) -> RichText {
        RichText::new(self.text, self.spans)
    }
}

/// Strip inline Markdown markers (`**`, `__`, `*`, `` ` ``) into plain clean text.
pub fn strip_inline_markdown(raw: &str) -> String {
    let mut b = RichBuilder::new();
    append_inline_markdown(&mut b, raw, InlineStyle::NONE, false);
    b.text
}

fn append_inline_markdown(
    b: &mut RichBuilder,
    line: &str,
    base_style: InlineStyle,
    streaming: bool,
) {
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut buf = String::new();

    let flush = |b: &mut RichBuilder, buf: &mut String, st: InlineStyle| {
        if !buf.is_empty() {
            b.push(buf, st);
            buf.clear();
        }
    };

    while i < n {
        // Bold `**...**` or `__...__`
        if i + 1 < n && ((chars[i] == '*' && chars[i + 1] == '*') || (chars[i] == '_' && chars[i + 1] == '_')) {
            let delim = chars[i];
            if let Some(close) = find_double_delim(&chars, i + 2, delim) {
                flush(b, &mut buf, base_style);
                let inner: String = chars[i + 2..close].iter().collect();
                append_inline_markdown(b, &inner, base_style.union(InlineStyle::BOLD), streaming);
                i = close + 2;
                continue;
            } else if streaming {
                // Mid-stream unclosed `**word` -> hide dangling `**` cleanly
                flush(b, &mut buf, base_style);
                let rest: String = chars[i + 2..].iter().collect();
                if !rest.is_empty() {
                    b.push(&rest, base_style.union(InlineStyle::BOLD));
                }
                return;
            } else {
                // Stray unbalanced `**` -> strip marker
                i += 2;
                continue;
            }
        }

        // Inline code `` `...` ``
        if chars[i] == '`' {
            if let Some(close) = find_single_delim(&chars, i + 1, '`') {
                flush(b, &mut buf, base_style);
                let inner: String = chars[i + 1..close].iter().collect();
                b.push(
                    &inner,
                    base_style.union(InlineStyle::CODE).union(InlineStyle::ACCENT),
                );
                i = close + 1;
                continue;
            } else if streaming {
                i += 1;
                continue;
            }
        }

        // Italic `*...*` (only when not followed by whitespace)
        if chars[i] == '*' && i + 1 < n && !chars[i + 1].is_whitespace() {
            if let Some(close) = find_single_delim(&chars, i + 1, '*') {
                if close > i + 1 && !chars[close - 1].is_whitespace() {
                    flush(b, &mut buf, base_style);
                    let inner: String = chars[i + 1..close].iter().collect();
                    append_inline_markdown(b, &inner, base_style.union(InlineStyle::ITALIC), streaming);
                    i = close + 1;
                    continue;
                }
            }
        }

        // Hide trailing dangling `*` at end of line during streaming
        if streaming && chars[i] == '*' && i + 1 == n {
            break;
        }

        buf.push(chars[i]);
        i += 1;
    }
    flush(b, &mut buf, base_style);
}

fn find_double_delim(chars: &[char], from: usize, delim: char) -> Option<usize> {
    let mut j = from;
    while j + 1 < chars.len() {
        if chars[j] == delim && chars[j + 1] == delim
            && j > from {
                return Some(j);
            }
        j += 1;
    }
    None
}

fn find_single_delim(chars: &[char], from: usize, delim: char) -> Option<usize> {
    for (offset, &ch) in chars[from..].iter().enumerate() {
        if ch == delim {
            return Some(from + offset);
        }
    }
    None
}

/// Normalize POS text (Chinese or English) into concise dictionary abbreviations.
pub fn normalize_pos(raw: &str) -> String {
    let cleaned = strip_inline_markdown(raw)
        .trim()
        .trim_matches(|c| matches!(c, '[' | ']' | '【' | '】' | '(' | ')' | '（' | '）'))
        .trim()
        .to_string();
    if cleaned.is_empty() {
        return String::new();
    }
    let lower = cleaned.to_ascii_lowercase();
    match lower.as_str() {
        "n" | "n." | "noun" | "名词" | "名" => "n.".into(),
        "v" | "v." | "verb" | "动词" | "动" => "v.".into(),
        "vt" | "vt." | "及物动词" => "vt.".into(),
        "vi" | "vi." | "不及物动词" => "vi.".into(),
        "adj" | "adj." | "a." | "adjective" | "形容词" | "形" => "adj.".into(),
        "adv" | "adv." | "adverb" | "副词" | "副" => "adv.".into(),
        "prep" | "prep." | "preposition" | "介词" => "prep.".into(),
        "conj" | "conj." | "conjunction" | "连词" => "conj.".into(),
        "pron" | "pron." | "pronoun" | "代词" => "pron.".into(),
        "interj" | "interj." | "int." | "感叹词" => "interj.".into(),
        "phr" | "phr." | "phrase" | "短语" | "词组" | "习语" | "idiom" => "phr.".into(),
        _ => {
            if cleaned.contains("名词") {
                "n.".into()
            } else if cleaned.contains("及物动词") {
                "vt.".into()
            } else if cleaned.contains("不及物动词") {
                "vi.".into()
            } else if cleaned.contains("动词") {
                "v.".into()
            } else if cleaned.contains("形容词") {
                "adj.".into()
            } else if cleaned.contains("副词") {
                "adv.".into()
            } else if cleaned.contains("短语") || cleaned.contains("习语") || cleaned.contains("词组") {
                "phr.".into()
            } else {
                cleaned
            }
        }
    }
}

fn split_list_items(raw: &str) -> Vec<String> {
    let cleaned = strip_inline_markdown(raw);
    let mut out = Vec::new();
    for piece in cleaned.split([',', '，', '、', ';', '；', '/']) {
        let item = piece
            .trim()
            .trim_start_matches(['•', '-', '*', '·'])
            .trim();
        if !item.is_empty()
            && !matches!(item, "无" | "无。" | "略" | "N/A" | "None" | "-" | "—")
            && !out.iter().any(|e: &String| e.eq_ignore_ascii_case(item))
        {
            out.push(item.to_string());
        }
    }
    out
}

fn is_empty_placeholder(s: &str) -> bool {
    let t = s.trim();
    t.is_empty() || matches!(t, "无" | "无。" | "略" | "N/A" | "none" | "None" | "-" | "—")
}

// ---------------------------------------------------------------------------
// Universal Markdown -> Styled RichText renderer (Track 2 / Fallback)
// ---------------------------------------------------------------------------

/// Render Markdown or free-form dictionary output into clean, compact styled `RichText`
/// with zero raw `**`, `###`, or `- ` markers.
pub fn render_markdown_rich(raw: &str, streaming: bool) -> RichText {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut b = RichBuilder::new();
    let mut prev_blank = false;
    let mut in_fence = false;

    for raw_line in normalized.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if trimmed.is_empty() {
            if !b.is_empty() && !prev_blank {
                // Keep at most one light gap, never stacked blank lines
                prev_blank = true;
            }
            continue;
        }
        if !b.is_empty() {
            b.push_newline();
            if prev_blank {
                // Compact visual separation without giant empty gaps
                prev_blank = false;
            }
        }

        if in_fence {
            b.push(raw_line, InlineStyle::CODE);
            continue;
        }

        // Skip pure horizontal rules (`---`, `***`)
        if trimmed.len() >= 3
            && (trimmed.chars().all(|c| c == '-')
                || trimmed.chars().all(|c| c == '*')
                || trimmed.chars().all(|c| c == '_'))
        {
            continue;
        }

        // Headings `# ...`
        if let Some(rest) = strip_heading_prefix(trimmed) {
            append_inline_markdown(
                &mut b,
                rest,
                InlineStyle::HEADING.union(InlineStyle::BOLD),
                streaming,
            );
            continue;
        }

        // Blockquote `> ...`
        let line_no_quote = trimmed.strip_prefix('>').map(str::trim_start).unwrap_or(trimmed);

        // Unordered bullet `- `, `* `, `+ `
        let (is_bullet, content) = strip_bullet_prefix(line_no_quote);
        if is_bullet {
            b.push("• ", InlineStyle::ACCENT);
        }

        // Highlight common dictionary labels (`词性：`, `常见释义：`, `例句：`, `翻译：`, etc.)
        if let Some((label, value, is_muted_val)) = split_known_label(content) {
            b.push(&label, InlineStyle::BOLD.union(InlineStyle::ACCENT));
            b.push(" ", InlineStyle::NONE);
            let val_style = if is_muted_val {
                InlineStyle::MUTED
            } else {
                InlineStyle::NONE
            };
            append_inline_markdown(&mut b, value.trim_start(), val_style, streaming);
        } else {
            append_inline_markdown(&mut b, content, InlineStyle::NONE, streaming);
        }
    }

    b.build()
}

fn strip_heading_prefix(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if rest.starts_with(' ') || rest.starts_with('\t') {
            return Some(rest.trim());
        }
    }
    None
}

fn strip_bullet_prefix(line: &str) -> (bool, &str) {
    let bytes = line.as_bytes();
    if bytes.len() >= 2
        && matches!(bytes[0], b'-' | b'*' | b'+')
        && (bytes[1] == b' ' || bytes[1] == b'\t')
    {
        return (true, line[2..].trim_start());
    }
    if let Some(rest) = line.strip_prefix("• ") {
        return (true, rest.trim_start());
    }
    (false, line)
}

fn split_known_label(line: &str) -> Option<(String, &str, bool)> {
    // Handle `**词性**: 名词` or `词性：名词` or `例句: ...` or `翻译: ...`
    let colon_idx = line.find([':', '：'])?;
    if colon_idx == 0 || colon_idx > 32 {
        return None;
    }
    let raw_key = &line[..colon_idx];
    let clean_key = strip_inline_markdown(raw_key).trim().to_string();
    let rest = &line[colon_idx + line[colon_idx..].chars().next()?.len_utf8()..];
    match clean_key.as_str() {
        "词性" | "常见释义" | "释义" | "核心释义" | "音标" | "原型" | "词形变化" | "词形"
        | "常用搭配" | "常见搭配" | "搭配" | "例句" | "例句1" | "例句2" | "同义词" | "近义词"
        | "同近义词" | "反义词" | "词根" | "词根词缀" | "词根记忆" | "近义辨析" | "辨析" => {
            Some((format!("{clean_key}："), rest, false))
        }
        "翻译" | "译文" | "译" | "中文翻译" => Some((format!("{clean_key}："), rest, true)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Track 1: Structured Word Card Parser (JSON + Tagged Lines + Legacy Heuristic)
// ---------------------------------------------------------------------------

/// Parse a Word Card from JSON, `[标签]` lines, or legacy Markdown dictionary output.
pub fn parse_word_card(source_word: &str, raw: &str) -> WordCardData {
    let src_clean = source_word.trim();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return WordCardData {
            headword: src_clean.to_string(),
            raw_fallback: true,
            ..Default::default()
        };
    }

    if let Some(card) = try_parse_json_card(src_clean, trimmed) {
        return card;
    }
    if let Some(card) = try_parse_tagged_card(src_clean, trimmed) {
        return card;
    }
    if let Some(card) = try_parse_legacy_markdown_card(src_clean, trimmed) {
        return card;
    }

    WordCardData {
        headword: src_clean.to_string(),
        raw_fallback: true,
        ..Default::default()
    }
}

fn try_parse_json_card(source_word: &str, trimmed: &str) -> Option<WordCardData> {
    let candidate = if trimmed.starts_with("```") {
        let mut lines = trimmed.lines();
        let _first = lines.next();
        let body: Vec<&str> = lines.take_while(|l| !l.trim().starts_with("```")).collect();
        body.join("\n")
    } else {
        trimmed.to_string()
    };
    let s = candidate.trim();
    if !s.starts_with('{') || !s.ends_with('}') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(s).ok()?;
    let obj = val.as_object()?;

    let mut card = WordCardData {
        headword: obj
            .get("headword")
            .or_else(|| obj.get("word"))
            .and_then(|v| v.as_str())
            .map(strip_inline_markdown)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| source_word.to_string()),
        lemma: obj
            .get("lemma")
            .and_then(|v| v.as_str())
            .map(strip_inline_markdown)
            .unwrap_or_default(),
        phonetic: obj
            .get("phonetic")
            .or_else(|| obj.get("ipa"))
            .and_then(|v| v.as_str())
            .map(strip_inline_markdown)
            .unwrap_or_default(),
        level: obj
            .get("level")
            .or_else(|| obj.get("tag"))
            .and_then(|v| v.as_str())
            .map(strip_inline_markdown)
            .unwrap_or_default(),
        etymology: obj
            .get("etymology")
            .and_then(|v| v.as_str())
            .map(strip_inline_markdown)
            .unwrap_or_default(),
        nuance: obj
            .get("nuance")
            .and_then(|v| v.as_str())
            .map(strip_inline_markdown)
            .unwrap_or_default(),
        ..Default::default()
    };

    if let Some(arr) = obj.get("senses").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(so) = item.as_object() {
                let pos = so
                    .get("pos")
                    .and_then(|v| v.as_str())
                    .map(normalize_pos)
                    .unwrap_or_default();
                let domain = so
                    .get("domain")
                    .and_then(|v| v.as_str())
                    .map(strip_inline_markdown)
                    .unwrap_or_default();
                let meaning = so
                    .get("meaning")
                    .or_else(|| so.get("definition"))
                    .and_then(|v| v.as_str())
                    .map(strip_inline_markdown)
                    .unwrap_or_default();
                let en_gloss = so
                    .get("en_gloss")
                    .or_else(|| so.get("gloss"))
                    .and_then(|v| v.as_str())
                    .map(strip_inline_markdown)
                    .unwrap_or_default();
                if !meaning.trim().is_empty() {
                    card.senses.push(WordSense {
                        pos,
                        domain,
                        meaning: meaning.trim().to_string(),
                        en_gloss: en_gloss.trim().to_string(),
                    });
                }
            }
        }
    }

    if let Some(arr) = obj.get("examples").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(eo) = item.as_object() {
                let sentence = eo
                    .get("sentence")
                    .or_else(|| eo.get("en"))
                    .and_then(|v| v.as_str())
                    .map(strip_inline_markdown)
                    .unwrap_or_default();
                let translation = eo
                    .get("translation")
                    .or_else(|| eo.get("zh"))
                    .and_then(|v| v.as_str())
                    .map(strip_inline_markdown)
                    .unwrap_or_default();
                if !sentence.trim().is_empty() {
                    card.examples.push(WordExample {
                        sentence: sentence.trim().to_string(),
                        translation: translation.trim().to_string(),
                    });
                }
            }
        }
    }

    for (key, dst) in [
        ("forms", &mut card.forms),
        ("collocations", &mut card.collocations),
        ("synonyms", &mut card.synonyms),
        ("antonyms", &mut card.antonyms),
    ] {
        if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    let clean = strip_inline_markdown(s).trim().to_string();
                    if !clean.is_empty() {
                        dst.push(clean);
                    }
                }
            }
        }
    }

    if card.senses.is_empty() && card.examples.is_empty() && card.etymology.is_empty() {
        return None;
    }
    normalize_card_fields(&mut card, source_word);
    Some(card)
}

fn parse_tag_line(line: &str) -> Option<(String, String)> {
    let trimmed = line
        .trim()
        .trim_start_matches(['-', '*', '+', '•'])
        .trim();
    let stripped = strip_inline_markdown(trimmed);
    let s = stripped.trim();

    let (tag, rest) = if let Some(inner) = s.strip_prefix('[') {
        let close = inner.find(']')?;
        (&inner[..close], &inner[close + 1..])
    } else {
        let inner = s.strip_prefix('【')?;
        let close = inner.find('】')?;
        (&inner[..close], &inner[close + '】'.len_utf8()..])
    };

    let tag_norm = tag.trim().to_ascii_lowercase();
    let val = rest.trim().trim_start_matches([':', '：']).trim();
    Some((tag_norm, val.to_string()))
}

fn try_parse_tagged_card(source_word: &str, raw: &str) -> Option<WordCardData> {
    let mut card = WordCardData {
        headword: source_word.to_string(),
        ..Default::default()
    };
    let mut matched_tags = 0usize;

    for raw_line in raw.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        let Some((tag, val)) = parse_tag_line(raw_line) else {
            continue;
        };
        if is_empty_placeholder(&val) {
            continue;
        }
        match tag.as_str() {
            "词头" | "词条" | "headword" | "word" => {
                card.headword = val;
                matched_tags += 1;
            }
            "原型" | "词典原型" | "lemma" => {
                card.lemma = val;
                matched_tags += 1;
            }
            "音标" | "phonetic" | "ipa" => {
                card.phonetic = val;
                matched_tags += 1;
            }
            "标签" | "级别" | "难度" | "level" | "tag" => {
                card.level = val;
                matched_tags += 1;
            }
            "释义" | "义项" | "sense" | "meaning" => {
                let parts: Vec<&str> = val.split('|').map(str::trim).collect();
                let sense = match parts.len() {
                    1 => parse_inline_pos_meaning(parts[0]),
                    2 => WordSense {
                        pos: normalize_pos(parts[0]),
                        domain: String::new(),
                        meaning: parts[1].to_string(),
                        en_gloss: String::new(),
                    },
                    3 => WordSense {
                        pos: normalize_pos(parts[0]),
                        domain: if is_empty_placeholder(parts[1]) {
                            String::new()
                        } else {
                            parts[1].to_string()
                        },
                        meaning: parts[2].to_string(),
                        en_gloss: String::new(),
                    },
                    _ => WordSense {
                        pos: normalize_pos(parts[0]),
                        domain: if is_empty_placeholder(parts[1]) {
                            String::new()
                        } else {
                            parts[1].to_string()
                        },
                        meaning: parts[2].to_string(),
                        en_gloss: parts[3..].join(" | "),
                    },
                };
                if !sense.meaning.trim().is_empty() {
                    card.senses.push(sense);
                    matched_tags += 1;
                }
            }
            "词形" | "词形变化" | "forms" => {
                for item in split_list_items(&val) {
                    if !card.forms.iter().any(|e| e.eq_ignore_ascii_case(&item)) {
                        card.forms.push(item);
                    }
                }
                matched_tags += 1;
            }
            "搭配" | "常用搭配" | "常见搭配" | "进阶搭配" | "collocations" | "collocation" => {
                for item in split_list_items(&val) {
                    if !card.collocations.iter().any(|e| e.eq_ignore_ascii_case(&item)) {
                        card.collocations.push(item);
                    }
                }
                matched_tags += 1;
            }
            "例句" | "example" => {
                let parts: Vec<&str> = val.split('|').map(str::trim).collect();
                let (sentence, translation) = if parts.len() >= 2 {
                    (parts[0].to_string(), parts[1..].join(" "))
                } else {
                    (val.clone(), String::new())
                };
                if !sentence.trim().is_empty() {
                    card.examples.push(WordExample {
                        sentence,
                        translation,
                    });
                    matched_tags += 1;
                }
            }
            "近义" | "近义词" | "同义词" | "同近义词" | "synonyms" | "synonym" => {
                for item in split_list_items(&val) {
                    if !card.synonyms.iter().any(|e| e.eq_ignore_ascii_case(&item)) {
                        card.synonyms.push(item);
                    }
                }
                matched_tags += 1;
            }
            "反义" | "反义词" | "antonyms" | "antonym" => {
                for item in split_list_items(&val) {
                    if !card.antonyms.iter().any(|e| e.eq_ignore_ascii_case(&item)) {
                        card.antonyms.push(item);
                    }
                }
                matched_tags += 1;
            }
            "词根" | "词根词缀" | "词根记忆" | "etymology" => {
                if !card.etymology.is_empty() {
                    card.etymology.push('\n');
                }
                card.etymology.push_str(&val);
                matched_tags += 1;
            }
            "辨析" | "近义辨析" | "nuance" => {
                if !card.nuance.is_empty() {
                    card.nuance.push('\n');
                }
                card.nuance.push_str(&val);
                matched_tags += 1;
            }
            _ => {}
        }
    }

    if matched_tags == 0 {
        return None;
    }
    normalize_card_fields(&mut card, source_word);
    Some(card)
}

fn parse_inline_pos_meaning(text: &str) -> WordSense {
    let trimmed = text.trim();
    // Detect leading `n. ...`, `v. ...`, `adj. ...`, `adv. ...`, `phr. ...`
    if let Some(sp) = trimmed.find([' ', '\t']) {
        let first = &trimmed[..sp];
        let rest = trimmed[sp..].trim();
        if !rest.is_empty()
            && (first.ends_with('.')
                || matches!(
                    first.to_ascii_lowercase().as_str(),
                    "n" | "v" | "vt" | "vi" | "adj" | "adv" | "prep" | "conj" | "pron" | "phr"
                ))
        {
            return WordSense {
                pos: normalize_pos(first),
                domain: String::new(),
                meaning: rest.to_string(),
                en_gloss: String::new(),
            };
        }
    }
    WordSense {
        pos: String::new(),
        domain: String::new(),
        meaning: trimmed.to_string(),
        en_gloss: String::new(),
    }
}

/// Heuristic extractor for legacy/free-form Markdown dictionary outputs such as:
/// `**alignments**\n- **词性**: 名词\n- **常见释义**: 排列、对齐\n  - 例句: ...\n  翻译: ...`
fn try_parse_legacy_markdown_card(source_word: &str, raw: &str) -> Option<WordCardData> {
    let mut card = WordCardData {
        headword: source_word.to_string(),
        ..Default::default()
    };
    let mut pending_pos = String::new();
    let mut matched = 0usize;

    let lines: Vec<String> = raw
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    for (idx, line) in lines.iter().enumerate() {
        let no_h = strip_heading_prefix(line).unwrap_or(line);
        let (_, no_bullet) = strip_bullet_prefix(no_h);

        if idx == 0 && !no_bullet.contains([':', '：']) {
            let clean = strip_inline_markdown(no_bullet).trim().to_string();
            if !clean.is_empty() && clean.chars().count() <= 48 {
                // Extract inline phonetic if first line is like `alignments /əˈlaɪnmənts/`
                if let Some(sl) = clean.find('/') {
                    let hw = clean[..sl].trim();
                    let ph = clean[sl..].trim();
                    if !hw.is_empty() {
                        card.headword = hw.to_string();
                    }
                    if ph.len() >= 3 && ph.ends_with('/') {
                        card.phonetic = ph.to_string();
                    }
                } else {
                    card.headword = clean;
                }
                continue;
            }
        }

        if let Some((label, value, _)) = split_known_label(no_bullet) {
            let key = label.trim_end_matches('：');
            let val = strip_inline_markdown(value).trim().to_string();
            if val.is_empty() {
                continue;
            }
            match key {
                "词性" => {
                    pending_pos = normalize_pos(&val);
                    matched += 1;
                }
                "常见释义" | "释义" | "核心释义" => {
                    card.senses.push(WordSense {
                        pos: pending_pos.clone(),
                        domain: String::new(),
                        meaning: val,
                        en_gloss: String::new(),
                    });
                    matched += 1;
                }
                "音标" => {
                    card.phonetic = val;
                    matched += 1;
                }
                "原型" => {
                    card.lemma = val;
                    matched += 1;
                }
                "词形" | "词形变化" => {
                    card.forms.extend(split_list_items(&val));
                    matched += 1;
                }
                "搭配" | "常用搭配" | "常见搭配" => {
                    card.collocations.extend(split_list_items(&val));
                    matched += 1;
                }
                "例句" | "例句1" | "例句2" => {
                    card.examples.push(WordExample {
                        sentence: val,
                        translation: String::new(),
                    });
                    matched += 1;
                }
                "翻译" | "译文" | "译" | "中文翻译" => {
                    if let Some(last) = card.examples.last_mut() {
                        if last.translation.is_empty() {
                            last.translation = val;
                        } else {
                            last.translation.push(' ');
                            last.translation.push_str(&val);
                        }
                        matched += 1;
                    }
                }
                "同义词" | "近义词" | "同近义词" => {
                    card.synonyms.extend(split_list_items(&val));
                    matched += 1;
                }
                "反义词" => {
                    card.antonyms.extend(split_list_items(&val));
                    matched += 1;
                }
                "词根" | "词根词缀" | "词根记忆" => {
                    card.etymology = val;
                    matched += 1;
                }
                "辨析" | "近义辨析" => {
                    card.nuance = val;
                    matched += 1;
                }
                _ => {}
            }
        }
    }

    if matched >= 2 && (!card.senses.is_empty() || !card.examples.is_empty()) {
        normalize_card_fields(&mut card, source_word);
        Some(card)
    } else {
        None
    }
}

fn normalize_card_fields(card: &mut WordCardData, source_word: &str) {
    card.headword = strip_inline_markdown(&card.headword).trim().to_string();
    if card.headword.is_empty() {
        card.headword = source_word.trim().to_string();
    }
    card.lemma = strip_inline_markdown(&card.lemma).trim().to_string();
    if card.lemma.eq_ignore_ascii_case(&card.headword) || is_empty_placeholder(&card.lemma) {
        card.lemma.clear();
    }
    card.phonetic = strip_inline_markdown(&card.phonetic).trim().to_string();
    if is_empty_placeholder(&card.phonetic) {
        card.phonetic.clear();
    }
    card.level = strip_inline_markdown(&card.level).trim().to_string();
    if is_empty_placeholder(&card.level) {
        card.level.clear();
    }
}

// ---------------------------------------------------------------------------
// Rich Card Rendering (Popup / MainWindow / Vocab Flashcards)
// ---------------------------------------------------------------------------

/// Parse and render a Word Card into both structured [`WordCardData`] and crisp styled [`RichText`].
///
/// - `include_header = false`: Used in Popup Card where Direct2D draws the dedicated visual
///   headword + IPA + word-speaker + POS-capsule banner above `result_box`.
/// - `include_header = true`: Used in MainWindow & Vocab Flashcards where the full styled card
///   renders inside a single `RichEditBox`.
pub fn format_word_card_rich(
    source_word: &str,
    raw: &str,
    include_header: bool,
    streaming: bool,
) -> (WordCardData, RichText) {
    let data = parse_word_card(source_word, raw);
    if data.raw_fallback {
        let fallback = render_markdown_rich(raw, streaming);
        return (data, fallback);
    }

    let mut b = RichBuilder::new();

    if include_header {
        if !data.headword.is_empty() {
            b.push(&data.headword, InlineStyle::HEADING.union(InlineStyle::BOLD));
        }
        if !data.lemma.is_empty() {
            b.push("  → ", InlineStyle::MUTED);
            b.push(&data.lemma, InlineStyle::ACCENT);
        }
        if !data.phonetic.is_empty() {
            b.push("   ", InlineStyle::NONE);
            b.push(&data.phonetic, InlineStyle::ACCENT);
        }
        if !data.level.is_empty() {
            b.push("   ", InlineStyle::NONE);
            b.push(&format!("[{}]", data.level), InlineStyle::MUTED);
        }
    }

    // 1. Senses
    if !data.senses.is_empty() {
        if !b.is_empty() {
            b.push_newline();
        }
        for (i, sense) in data.senses.iter().enumerate() {
            if i > 0 {
                b.push_newline();
            }
            if !sense.pos.is_empty() {
                b.push(&sense.pos, InlineStyle::BOLD.union(InlineStyle::ACCENT));
                b.push("  ", InlineStyle::NONE);
            } else {
                b.push("• ", InlineStyle::ACCENT);
            }
            if !sense.domain.is_empty() {
                b.push(
                    &format!("「{}」", sense.domain),
                    InlineStyle::ACCENT,
                );
                b.push(" ", InlineStyle::NONE);
            }
            b.push(&sense.meaning, InlineStyle::NONE);
            if !sense.en_gloss.is_empty() {
                b.push("  ", InlineStyle::NONE);
                b.push(&sense.en_gloss, InlineStyle::MUTED.union(InlineStyle::ITALIC));
            }
        }
    }

    // 2. Collocations
    if !data.collocations.is_empty() {
        if !b.is_empty() {
            b.push_newline();
        }
        b.push("常见搭配  ", InlineStyle::BOLD.union(InlineStyle::ACCENT));
        for (i, col) in data.collocations.iter().take(4).enumerate() {
            if i > 0 {
                b.push("  ·  ", InlineStyle::MUTED);
            }
            b.push(col, InlineStyle::CODE);
        }
    }

    // 3. Bilingual Examples (highlight headword/lemma inside sentence, muted translation)
    if !data.examples.is_empty() {
        if !b.is_empty() {
            b.push_newline();
        }
        b.push("双语例句", InlineStyle::BOLD.union(InlineStyle::ACCENT));
        for (idx, ex) in data.examples.iter().enumerate() {
            b.push_newline();
            b.push(&format!("{}. ", idx + 1), InlineStyle::MUTED);
            append_highlighted_example(&mut b, &ex.sentence, &data.headword, &data.lemma);
            if !ex.translation.is_empty() {
                b.push_newline();
                b.push("   ", InlineStyle::NONE);
                b.push(&ex.translation, InlineStyle::MUTED);
            }
        }
    }

    // 4. Forms & Synonyms/Antonyms (shown inline when `include_header`; Popup renders them as clickable chips)
    if include_header {
        if !data.forms.is_empty() {
            if !b.is_empty() {
                b.push_newline();
            }
            b.push("词形变化  ", InlineStyle::BOLD.union(InlineStyle::ACCENT));
            b.push(&data.forms.join(" · "), InlineStyle::MUTED);
        }
        if !data.synonyms.is_empty() {
            if !b.is_empty() {
                b.push_newline();
            }
            b.push("同近义词  ", InlineStyle::BOLD.union(InlineStyle::ACCENT));
            b.push(&data.synonyms.join(" · "), InlineStyle::NONE);
        }
        if !data.antonyms.is_empty() {
            if !b.is_empty() {
                b.push_newline();
            }
            b.push("反义词  ", InlineStyle::BOLD.union(InlineStyle::ACCENT));
            b.push(&data.antonyms.join(" · "), InlineStyle::MUTED);
        }
    }

    // 5. Deep Analysis (Etymology & Nuance)
    if !data.etymology.is_empty() {
        if !b.is_empty() {
            b.push_newline();
        }
        b.push("词根记忆  ", InlineStyle::BOLD.union(InlineStyle::ACCENT));
        b.push(&data.etymology, InlineStyle::NONE);
    }
    if !data.nuance.is_empty() {
        if !b.is_empty() {
            b.push_newline();
        }
        b.push("近义辨析  ", InlineStyle::BOLD.union(InlineStyle::ACCENT));
        b.push(&data.nuance, InlineStyle::MUTED);
    }

    // If streaming very early and only `[词头]` arrived so far (body empty while `!include_header`),
    // avoid showing a blank editor box.
    if b.is_empty() {
        let fallback = render_markdown_rich(raw, streaming);
        return (data, fallback);
    }

    (data, b.build())
}

fn is_cjk_script(c: char) -> bool {
    is_cjk(c) || is_kana_or_hangul(c)
}

fn is_non_cjk_alpha(c: char) -> bool {
    c.is_alphabetic() && !is_cjk_script(c)
}

fn eq_char_ci(a: char, b: char) -> bool {
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

fn latin_word_matches(word_low: &str, target_low: &str) -> bool {
    let w_len = word_low.chars().count();
    let t_len = target_low.chars().count();
    word_low == target_low
        || (t_len >= 4 && word_low.starts_with(target_low) && w_len <= t_len + 4)
        || (w_len >= 4 && target_low.starts_with(word_low) && t_len <= w_len + 4)
}

fn append_highlighted_example(b: &mut RichBuilder, sentence: &str, headword: &str, lemma: &str) {
    let mut targets: Vec<String> = Vec::new();
    for cand in [headword.trim(), lemma.trim()] {
        let char_len = cand.chars().count();
        let eligible = char_len >= 2 || (char_len == 1 && cand.chars().all(is_cjk_script));
        if eligible {
            let lower = cand.to_lowercase();
            if !targets.iter().any(|existing| existing.to_lowercase() == lower) {
                targets.push(cand.to_string());
            }
        }
    }
    if targets.is_empty() || sentence.is_empty() {
        b.push(sentence, InlineStyle::NONE);
        return;
    }
    targets.sort_by_key(|a| std::cmp::Reverse(a.chars().count()));

    let chars: Vec<char> = sentence.chars().collect();
    let mut char_to_byte: Vec<usize> = sentence.char_indices().map(|(bi, _)| bi).collect();
    char_to_byte.push(sentence.len());

    // Tokenize non-CJK alphabetic word spans `(start_char, end_char, lowercase_text)` so
    // CJK runs never swallow adjacent Latin tokens and multi-word English phrases can match.
    let mut tokens: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if is_non_cjk_alpha(chars[i]) {
            let start = i;
            i += 1;
            while i < chars.len() {
                if is_non_cjk_alpha(chars[i])
                    || (matches!(chars[i], '-' | '\'' | '\u{2019}')
                        && i + 1 < chars.len()
                        && is_non_cjk_alpha(chars[i + 1]))
                {
                    i += 1;
                } else {
                    break;
                }
            }
            let tok = &sentence[char_to_byte[start]..char_to_byte[i]];
            tokens.push((start, i, tok.to_lowercase()));
        } else {
            i += 1;
        }
    }

    let mut matches: Vec<(usize, usize)> = Vec::new();
    for cand in &targets {
        if cand.chars().any(is_cjk_script) {
            let pat: Vec<char> = cand.chars().collect();
            if pat.is_empty() || pat.len() > chars.len() {
                continue;
            }
            let pat_first_word = is_word_char(pat[0]);
            let pat_last_word = is_word_char(*pat.last().unwrap());
            for pos in 0..=(chars.len() - pat.len()) {
                if pat
                    .iter()
                    .enumerate()
                    .all(|(k, &pc)| eq_char_ci(chars[pos + k], pc))
                {
                    let end = pos + pat.len();
                    let left_ok = !pat_first_word || pos == 0 || !is_word_char(chars[pos - 1]);
                    let right_ok =
                        !pat_last_word || end == chars.len() || !is_word_char(chars[end]);
                    if left_ok && right_ok {
                        matches.push((pos, end));
                    }
                }
            }
        } else {
            let t_words: Vec<String> = cand
                .split_whitespace()
                .map(|w| w.to_lowercase())
                .collect();
            if t_words.len() >= 2 {
                // Match consecutive Latin tokens separated only by whitespace (or a single dash)
                if tokens.len() >= t_words.len() {
                    for k in 0..=(tokens.len() - t_words.len()) {
                        let words_ok = t_words
                            .iter()
                            .enumerate()
                            .all(|(j, tw)| latin_word_matches(&tokens[k + j].2, tw));
                        if !words_ok {
                            continue;
                        }
                        let gaps_ok = (0..t_words.len() - 1).all(|j| {
                            let gap = &chars[tokens[k + j].1..tokens[k + j + 1].0];
                            !gap.is_empty()
                                && (gap.iter().all(|c| c.is_whitespace())
                                    || gap == ['-']
                                    || gap == ['\u{2013}'])
                        });
                        if gaps_ok {
                            matches.push((tokens[k].0, tokens[k + t_words.len() - 1].1));
                        }
                    }
                }
                // Also match hyphenated single-token realization (e.g. "activation-loop")
                for (s, e, low) in &tokens {
                    if low.contains('-') {
                        let parts: Vec<&str> = low.split('-').collect();
                        if parts.len() == t_words.len()
                            && parts
                                .iter()
                                .zip(t_words.iter())
                                .all(|(p, tw)| latin_word_matches(p, tw))
                        {
                            matches.push((*s, *e));
                        }
                    }
                }
            } else if let Some(t_single) = t_words.first() {
                for (s, e, low) in &tokens {
                    if latin_word_matches(low, t_single) {
                        matches.push((*s, *e));
                    }
                }
            }
        }
    }

    if matches.is_empty() {
        b.push(sentence, InlineStyle::NONE);
        return;
    }

    matches.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(matches.len());
    for (s, e) in matches {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let mut cursor = 0usize;
    for (s, e) in merged {
        if cursor < s {
            b.push(
                &sentence[char_to_byte[cursor]..char_to_byte[s]],
                InlineStyle::NONE,
            );
        }
        b.push(
            &sentence[char_to_byte[s]..char_to_byte[e]],
            InlineStyle::BOLD.union(InlineStyle::ACCENT),
        );
        cursor = e;
    }
    if cursor < chars.len() {
        b.push(
            &sentence[char_to_byte[cursor]..char_to_byte[chars.len()]],
            InlineStyle::NONE,
        );
    }
}

// ---------------------------------------------------------------------------
// Clickable Drill-Down Chips, Deep Merge, Clean Copy & Clean Anki Export
// ---------------------------------------------------------------------------

fn clean_lookup_term(raw: &str) -> String {
    // Strip parenthetical annotations such as `align (v.)` or `alignment（名词）`
    let mut s = raw.trim();
    for open in ['(', '（'] {
        if let Some(idx) = s.find(open) {
            s = s[..idx].trim();
        }
    }
    s.trim_matches(|c: char| matches!(c, '"' | '\'' | '“' | '”' | '`' | '.' | ','))
        .trim()
        .to_string()
}

/// Extract interactive clickable drill-down chips (`原型`, `近义`, `反义`, `词形`, `搭配`)
/// for the Popup Word Card chip bar.
pub fn extract_drill_chips(data: &WordCardData) -> Vec<DrillChip> {
    let mut out: Vec<DrillChip> = Vec::new();
    let head_low = data.headword.trim().to_lowercase();
    let mut push_unique = |kind: DrillChipKind, raw: &str| {
        let term = clean_lookup_term(raw);
        if term.is_empty() || term.chars().count() > 28 {
            return;
        }
        let low = term.to_lowercase();
        if low == head_low || out.iter().any(|c| c.term.to_lowercase() == low) {
            return;
        }
        out.push(DrillChip {
            kind,
            label: term.clone(),
            term,
        });
    };

    if !data.lemma.is_empty() {
        push_unique(DrillChipKind::Lemma, &data.lemma);
    }
    for s in data.synonyms.iter().take(4) {
        push_unique(DrillChipKind::Synonym, s);
    }
    for f in data.forms.iter().take(3) {
        push_unique(DrillChipKind::Form, f);
    }
    for a in data.antonyms.iter().take(2) {
        push_unique(DrillChipKind::Antonym, a);
    }
    for c in data.collocations.iter().take(2) {
        push_unique(DrillChipKind::Collocation, c);
    }
    out.truncate(8);
    out
}

fn sanitize_tag_field(raw: &str, escape_pipe: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_ws = false;
    for ch in raw.chars() {
        let mapped = match ch {
            '\r' | '\n' => ' ',
            '|' if escape_pipe => '｜',
            other => other,
        };
        if mapped == ' ' {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(mapped);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

/// Serialize a parsed [`WordCardData`] into canonical `[标签]` lines so non-tagged
/// base cards (JSON or legacy Markdown) retain every field when deep analysis is merged.
fn canonicalize_word_card_tags(card: &WordCardData, include_deep: bool) -> Vec<String> {
    let mut out = Vec::new();
    let headword = sanitize_tag_field(&card.headword, false);
    if !headword.is_empty() {
        out.push(format!("[词头] {headword}"));
    }
    let lemma = sanitize_tag_field(&card.lemma, false);
    if !lemma.is_empty() {
        out.push(format!("[原型] {lemma}"));
    }
    let phonetic = sanitize_tag_field(&card.phonetic, false);
    if !phonetic.is_empty() {
        out.push(format!("[音标] {phonetic}"));
    }
    let level = sanitize_tag_field(&card.level, false);
    if !level.is_empty() {
        out.push(format!("[标签] {level}"));
    }
    for s in &card.senses {
        let pos = sanitize_tag_field(&s.pos, true);
        let domain = sanitize_tag_field(&s.domain, true);
        let meaning = sanitize_tag_field(&s.meaning, true);
        let en_gloss = sanitize_tag_field(&s.en_gloss, false);
        if meaning.is_empty() {
            continue;
        }
        if !en_gloss.is_empty() {
            out.push(format!("[释义] {pos} | {domain} | {meaning} | {en_gloss}"));
        } else {
            out.push(format!("[释义] {pos} | {domain} | {meaning}"));
        }
    }
    if !card.forms.is_empty() {
        let joined: Vec<String> = card
            .forms
            .iter()
            .map(|f| sanitize_tag_field(f, false))
            .filter(|f| !f.is_empty())
            .collect();
        if !joined.is_empty() {
            out.push(format!("[词形] {}", joined.join(", ")));
        }
    }
    if !card.collocations.is_empty() {
        let joined: Vec<String> = card
            .collocations
            .iter()
            .map(|c| sanitize_tag_field(c, false))
            .filter(|c| !c.is_empty())
            .collect();
        if !joined.is_empty() {
            out.push(format!("[搭配] {}", joined.join(", ")));
        }
    }
    for ex in &card.examples {
        let sent = sanitize_tag_field(&ex.sentence, true);
        let tr = sanitize_tag_field(&ex.translation, false);
        if sent.is_empty() {
            continue;
        }
        if !tr.is_empty() {
            out.push(format!("[例句] {sent} | {tr}"));
        } else {
            out.push(format!("[例句] {sent}"));
        }
    }
    if !card.synonyms.is_empty() {
        let joined: Vec<String> = card
            .synonyms
            .iter()
            .map(|s| sanitize_tag_field(s, false))
            .filter(|s| !s.is_empty())
            .collect();
        if !joined.is_empty() {
            out.push(format!("[近义] {}", joined.join(", ")));
        }
    }
    if !card.antonyms.is_empty() {
        let joined: Vec<String> = card
            .antonyms
            .iter()
            .map(|a| sanitize_tag_field(a, false))
            .filter(|a| !a.is_empty())
            .collect();
        if !joined.is_empty() {
            out.push(format!("[反义] {}", joined.join(", ")));
        }
    }
    if include_deep {
        for line in card.etymology.lines() {
            let t = line.trim();
            if !t.is_empty() {
                out.push(format!("[词根] {t}"));
            }
        }
        for line in card.nuance.lines() {
            let t = line.trim();
            if !t.is_empty() {
                out.push(format!("[辨析] {t}"));
            }
        }
    }
    out
}

/// Merge an on-demand Deep Analysis output (`[词根]` / `[辨析]` / `[反义]` / `[搭配]`)
/// onto the base Word Card raw text without duplicating existing sections or wiping
/// JSON / legacy-Markdown base cards.
pub fn merge_deep_analysis(base_raw: &str, deep_raw: &str) -> String {
    let base_trimmed = base_raw.trim();
    let deep_trimmed = deep_raw.trim();
    if deep_trimmed.is_empty() {
        return base_raw.trim_end().to_string();
    }
    let parsed_deep = parse_word_card("", deep_trimmed);
    let mut lines: Vec<String> = Vec::new();
    for line in parsed_deep.etymology.lines() {
        let t = line.trim();
        if !t.is_empty() {
            lines.push(format!("[词根] {t}"));
        }
    }
    for line in parsed_deep.nuance.lines() {
        let t = line.trim();
        if !t.is_empty() {
            lines.push(format!("[辨析] {t}"));
        }
    }
    if !parsed_deep.antonyms.is_empty() {
        lines.push(format!("[反义] {}", parsed_deep.antonyms.join(", ")));
    }
    if !parsed_deep.collocations.is_empty() {
        lines.push(format!("[搭配] {}", parsed_deep.collocations.join(", ")));
    }
    if lines.is_empty() {
        // Fallback: append cleaned plain lines
        let clean = render_markdown_rich(deep_trimmed, false).text;
        let single = clean.trim().replace('\n', " ");
        if single.is_empty() {
            return base_raw.trim_end().to_string();
        }
        lines.push(format!("[辨析] {single}"));
    }

    // Canonicalize JSON / legacy-Markdown / free-form base cards into `[标签]` lines first
    // so appending `[词根]`/`[辨析]` never breaks JSON parsing or bypasses legacy Markdown.
    let kept: Vec<String> = if base_trimmed.is_empty() {
        Vec::new()
    } else if let Some(json_card) = try_parse_json_card("", base_trimmed) {
        canonicalize_word_card_tags(&json_card, false)
    } else if try_parse_tagged_card("", base_trimmed).is_some() {
        // Strip prior [词根]/[辨析] lines from tagged base so repeated clicks stay idempotent
        let base_norm = base_raw.trim_end().replace("\r\n", "\n");
        base_norm
            .split('\n')
            .filter(|l| {
                !matches!(
                    parse_tag_line(l).as_ref().map(|(k, _)| k.as_str()),
                    Some(
                        "词根"
                            | "词根词缀"
                            | "词根记忆"
                            | "辨析"
                            | "近义辨析"
                            | "etymology"
                            | "nuance"
                    )
                )
            })
            .map(str::to_string)
            .collect()
    } else if let Some(legacy_card) = try_parse_legacy_markdown_card("", base_trimmed) {
        canonicalize_word_card_tags(&legacy_card, false)
    } else {
        let clean = render_markdown_rich(base_trimmed, false).text;
        clean
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| format!("[释义] {}", sanitize_tag_field(l, true)))
            .collect()
    };

    if kept.is_empty() {
        lines.join("\n")
    } else {
        format!("{}\n{}", kept.join("\n"), lines.join("\n"))
    }
}

/// Format clean copyable plain text for a Word Card (no raw `[标签]` or `**` symbols).
pub fn format_word_card_plain_copy(source_word: &str, raw: &str) -> String {
    let (_, rich) = format_word_card_rich(source_word, raw, true, false);
    rich.text
}

/// Detect whether a stored definition uses structured Word Card tags, JSON, or raw Markdown
/// markers that should be cleaned before Anki export.
fn looks_like_structured_or_markdown_card(raw: &str) -> bool {
    let t = raw.trim();
    t.contains("**")
        || t.contains("### ")
        || t.contains("## ")
        || t.contains("[释义]")
        || t.contains("[词头]")
        || t.contains("[例句]")
        || t.contains("[音标]")
        || t.contains("[词根]")
        || t.contains("[辨析]")
        || (t.starts_with('{') && t.ends_with('}') && t.contains("\"senses\""))
        || t.contains("\n- **")
        || t.starts_with("- **")
}

/// Produce clean `(front, back)` strings for Anki `.tsv` export.
/// Plain non-Markdown definitions are returned verbatim so existing callers & tests keep exact text.
pub fn format_word_card_anki(word: &str, raw_def: &str) -> (String, String) {
    if !looks_like_structured_or_markdown_card(raw_def) {
        return (word.to_string(), raw_def.to_string());
    }
    let (data, rich) = format_word_card_rich(word, raw_def, false, false);
    let front = if !data.phonetic.is_empty() {
        format!("{}  {}", word.trim(), data.phonetic)
    } else {
        word.to_string()
    };
    (front, rich.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_markdown_word_card_from_user_screenshot_without_format_symbols() {
        let raw = "**alignments**\n\n- **词性**: 名词\n\n- **常见释义**: 排列、对齐；一致性、协调\n\n  - 例句: The alignments of the stars were believed to influence human destiny.\n\n  翻译: 星星的排列被认为会影响人类的命运。\n\n  - 例句: There is a clear alignment between the two teams.\n  翻译: 两个团队之间有明确的一致性。";

        let (data, rich) = format_word_card_rich("alignments", raw, false, false);
        assert!(!data.raw_fallback);
        assert_eq!(data.headword, "alignments");
        assert_eq!(data.senses.len(), 1);
        assert_eq!(data.senses[0].pos, "n.");
        assert_eq!(data.senses[0].meaning, "排列、对齐；一致性、协调");
        assert_eq!(data.examples.len(), 2);
        assert!(data.examples[0].sentence.contains("alignments of the stars"));
        assert!(data.examples[0].translation.contains("星星的排列"));

        assert!(!rich.text.contains("**"), "raw ** leaked: {}", rich.text);
        assert!(!rich.text.contains("- "), "raw list marker leaked: {}", rich.text);
        assert!(rich.text.contains("n."));
        assert!(rich.text.contains("排列、对齐；一致性、协调"));
        assert!(rich.spans.iter().any(|s| s.styles.contains(InlineStyle::ACCENT)));
        assert!(rich.spans.iter().any(|s| s.styles.contains(InlineStyle::MUTED)));
    }

    #[test]
    fn parses_structured_tagged_card_and_extracts_drill_chips() {
        let raw = "\
[词头] alignments
[原型] alignment
[音标] /əˈlaɪnmənts/
[标签] 学术高频
[释义] n. | 生物信息学 | 序列比对；配准
[释义] n. |  | 排列，对齐；一致性，结盟
[词形] align (v.), aligned, aligning
[搭配] sequence alignment, in alignment with
[例句] Multiple sequence alignments reveal conserved motifs. | 多序列比对揭示了保守基序。
[例句] Keep the wheels in proper alignment. | 保持车轮正确对齐。
[近义] arrangement, coordination, calibration
[反义] misalignment";

        let (data, body) = format_word_card_rich("alignments", raw, false, false);
        assert!(!data.raw_fallback);
        assert_eq!(data.headword, "alignments");
        assert_eq!(data.lemma, "alignment");
        assert_eq!(data.phonetic, "/əˈlaɪnmənts/");
        assert_eq!(data.level, "学术高频");
        assert_eq!(data.senses.len(), 2);
        assert_eq!(data.senses[0].domain, "生物信息学");
        assert_eq!(data.examples.len(), 2);
        assert!(body.text.contains("「生物信息学」"));
        assert!(body.text.contains("sequence alignment"));
        assert!(!body.text.contains("[释义]"));

        let chips = extract_drill_chips(&data);
        assert!(chips.iter().any(|c| c.kind == DrillChipKind::Lemma && c.term == "alignment"));
        assert!(chips.iter().any(|c| c.kind == DrillChipKind::Synonym && c.term == "coordination"));
        assert!(chips.iter().any(|c| c.kind == DrillChipKind::Form && c.term == "align"));
        assert!(chips.iter().any(|c| c.kind == DrillChipKind::Antonym && c.term == "misalignment"));
    }

    #[test]
    fn streaming_markdown_fallback_strips_dangling_markers_cleanly() {
        let partial = "### **serendipity**\n- **释义**: 意外发现`珍奇事物`的**运";
        let rich = render_markdown_rich(partial, true);
        assert!(!rich.text.contains("**"));
        assert!(!rich.text.contains("###"));
        assert!(!rich.text.contains('`'));
        assert!(rich.text.contains("serendipity"));
        assert!(rich.text.contains("珍奇事物"));
        assert!(rich.text.contains("运"));
    }

    #[test]
    fn deep_analysis_merge_and_clean_anki_export() {
        let base = "[词头] alignment\n[音标] /əˈlaɪnmənt/\n[释义] n. | | 排列，对齐";
        let deep = "[词根] a-(向) + lign(线) + -ment(名词后缀)，拉成一条线\n[辨析] alignment 强调校准一致；arrangement 侧重安排布局";
        let merged = merge_deep_analysis(base, deep);
        let (data, rich) = format_word_card_rich("alignment", &merged, true, false);
        assert!(data.has_deep_analysis());
        assert!(rich.text.contains("词根记忆"));
        assert!(rich.text.contains("近义辨析"));

        let (front, back) = format_word_card_anki("alignment", &merged);
        assert_eq!(front, "alignment  /əˈlaɪnmənt/");
        assert!(!back.contains("[释义]"));
        assert!(!back.contains("**"));
        assert!(back.contains("排列，对齐"));

        // Plain non-Markdown definitions pass through untouched for Anki tests
        let (p_front, p_back) = format_word_card_anki("test", "n. 测试\t换行");
        assert_eq!(p_front, "test");
        assert_eq!(p_back, "n. 测试\t换行");
    }

    #[test]
    fn merge_deep_analysis_preserves_json_and_legacy_markdown_cards() {
        // 1. JSON base card (including fenced ```json) must keep all fields after deep merge
        let json_base = r#"```json
        {
          "headword": "activation loop",
          "lemma": "activation loop",
          "phonetic": "/ˌæktɪˈveɪʃən luːp/",
          "level": "结构生物学",
          "senses": [
            {"pos": "phr.", "domain": "生物化学", "meaning": "激活环", "en_gloss": "flexible catalytic segment"}
          ],
          "forms": ["activation loops"],
          "collocations": ["activation loop phosphorylation"],
          "examples": [
            {"sentence": "Phosphorylation of the activation loop switches the kinase on.", "translation": "激活环的磷酸化会开启激酶活性。"}
          ],
          "synonyms": ["T-loop", "catalytic loop"]
        }
        ```"#;
        let deep = "[词根] activate(激活) + loop(环)\n[辨析] activation loop 强调激酶激活构象；T-loop 侧重结构命名";
        let merged_json = merge_deep_analysis(json_base, deep);
        let (parsed_json, rich_json) =
            format_word_card_rich("activation loop", &merged_json, true, false);
        assert!(!parsed_json.raw_fallback);
        assert_eq!(parsed_json.headword, "activation loop");
        assert_eq!(parsed_json.phonetic, "/ˌæktɪˈveɪʃən luːp/");
        assert_eq!(parsed_json.level, "结构生物学");
        assert_eq!(parsed_json.senses.len(), 1);
        assert_eq!(parsed_json.senses[0].pos, "phr.");
        assert_eq!(parsed_json.senses[0].domain, "生物化学");
        assert_eq!(parsed_json.senses[0].meaning, "激活环");
        assert_eq!(parsed_json.senses[0].en_gloss, "flexible catalytic segment");
        assert_eq!(parsed_json.examples.len(), 1);
        assert!(parsed_json.examples[0].sentence.contains("activation loop"));
        assert!(parsed_json.examples[0].translation.contains("激活环的磷酸化"));
        assert_eq!(parsed_json.forms, vec!["activation loops"]);
        assert_eq!(parsed_json.synonyms, vec!["T-loop", "catalytic loop"]);
        assert!(parsed_json.has_deep_analysis());
        assert!(parsed_json.etymology.contains("activate"));
        assert!(parsed_json.nuance.contains("T-loop"));
        assert!(rich_json.text.contains("激活环"));
        assert!(rich_json.text.contains("词根记忆"));

        // 2. Legacy Markdown base card must keep senses, examples, phonetic, synonyms, forms
        let legacy_md = "\
**alignments** /əˈlaɪnmənts/

- **词性**: 名词
- **常见释义**: 排列、对齐；一致性
- **词形变化**: align, aligned
- **同义词**: arrangement, coordination
  - 例句: The alignments of the stars were studied carefully.
  翻译: 人们仔细研究了星星的排列。";
        let merged_md = merge_deep_analysis(legacy_md, "[词根] a- + lign + -ment\n[辨析] alignment 偏校准一致");
        let parsed_md = parse_word_card("alignments", &merged_md);
        assert!(!parsed_md.raw_fallback);
        assert_eq!(parsed_md.headword, "alignments");
        assert_eq!(parsed_md.phonetic, "/əˈlaɪnmənts/");
        assert_eq!(parsed_md.senses.len(), 1);
        assert_eq!(parsed_md.senses[0].pos, "n.");
        assert_eq!(parsed_md.senses[0].meaning, "排列、对齐；一致性");
        assert_eq!(parsed_md.examples.len(), 1);
        assert!(parsed_md.examples[0].sentence.contains("alignments of the stars"));
        assert!(parsed_md.examples[0].translation.contains("星星的排列"));
        assert_eq!(parsed_md.forms, vec!["align", "aligned"]);
        assert_eq!(parsed_md.synonyms, vec!["arrangement", "coordination"]);
        assert!(parsed_md.has_deep_analysis());

        // 3. Re-merging deep analysis stays idempotent without wiping or duplicating
        let remerged = merge_deep_analysis(&merged_md, "[词根] updated root\n[辨析] updated nuance");
        let parsed_re = parse_word_card("alignments", &remerged);
        assert_eq!(parsed_re.senses.len(), 1);
        assert_eq!(parsed_re.examples.len(), 1);
        assert_eq!(parsed_re.etymology, "updated root");
        assert_eq!(parsed_re.nuance, "updated nuance");
    }

    #[test]
    fn example_highlighting_supports_cjk_and_multi_word_english_phrases() {
        let highlighted_texts = |sentence: &str, headword: &str, lemma: &str| -> Vec<String> {
            let mut b = RichBuilder::new();
            append_highlighted_example(&mut b, sentence, headword, lemma);
            let rt = b.build();
            let chars: Vec<char> = rt.text.chars().collect();
            rt.spans
                .into_iter()
                .filter(|s| {
                    s.styles.contains(InlineStyle::BOLD) && s.styles.contains(InlineStyle::ACCENT)
                })
                .map(|s| chars[s.start..s.end].iter().collect())
                .collect()
        };

        // CJK headword inside Chinese sentence without spaces
        assert_eq!(
            highlighted_texts("多序列比对揭示了保守基序。", "序列比对", ""),
            vec!["序列比对".to_string()]
        );

        // Japanese Katakana headword (including prolonged mark ー)
        assert_eq!(
            highlighted_texts("このアルゴリズムは高速です。", "アルゴリズム", ""),
            vec!["アルゴリズム".to_string()]
        );

        // Multi-word English phrase (exact + inflected + hyphenated)
        assert_eq!(
            highlighted_texts(
                "Phosphorylation of the activation loop switches the kinase on.",
                "activation loop",
                ""
            ),
            vec!["activation loop".to_string()]
        );
        assert_eq!(
            highlighted_texts(
                "Keep both activation loops and activation-loop motifs aligned.",
                "activation loop",
                ""
            ),
            vec!["activation loops".to_string(), "activation-loop".to_string()]
        );
        assert_eq!(
            highlighted_texts(
                "Please keep the design in alignment with the specification.",
                "in alignment with",
                ""
            ),
            vec!["in alignment with".to_string()]
        );

        // English headword adjacent to CJK characters without spaces
        assert_eq!(
            highlighted_texts("在代码中使用alignment可以提升性能。", "alignment", ""),
            vec!["alignment".to_string()]
        );
    }
}
