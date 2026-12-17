//! Local terminology glossary and zero-regex literal protection (inline code,
//! CLI commands, URLs, file paths, snake_case identifiers, and --flags).

use crate::core::languages::is_cjk;
use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const MAX_ENTRIES: usize = 300;
pub const MAX_TERM_LENGTH: usize = 160;
pub const MAX_PROMPT_TERMS: usize = 12;

const CJK_OPENING: &str = "（「『【《〈“‘";
const CJK_CLOSING: &str = "，。！？；：、）」』】》〉”’";

const FILE_EXTS: &[&str] = &[
    "bat", "cfg", "cmd", "conf", "cpp", "cs", "css", "csv", "dll", "doc", "docx", "exe", "gguf",
    "go", "h", "hpp", "htm", "html", "ini", "java", "js", "json", "jsonl", "jsx", "lock", "log",
    "md", "mjs", "onnx", "pdf", "php", "png", "ps1", "py", "rb", "rs", "rst", "safetensors", "sh",
    "sql", "svg", "toml", "ts", "tsx", "txt", "whl", "xls", "xlsx", "xml", "yaml", "yml", "zip",
];

const CLI_STOPWORDS: &[&str] = &[
    "and", "as", "before", "first", "for", "if", "in", "is", "or", "then", "to", "with",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlossaryEntry {
    pub source: String,
    #[serde(default)]
    pub translation: String,
    #[serde(default)]
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Glossary {
    #[serde(default)]
    pub entries: Vec<GlossaryEntry>,
    #[serde(default = "default_true")]
    pub protect_literals: bool,
}

fn default_true() -> bool {
    true
}

impl Default for Glossary {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            protect_literals: true,
        }
    }
}

pub fn validate_term_field(value: &str, limit: usize) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.chars().count() > limit || trimmed.chars().any(|c| (c as u32) < 32) {
        return None;
    }
    Some(trimmed.to_string())
}

impl Glossary {
    pub fn sanitize(self) -> Self {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for raw in self.entries.into_iter().take(MAX_ENTRIES) {
            let Some(source) = validate_term_field(&raw.source, MAX_TERM_LENGTH) else {
                continue;
            };
            if source.is_empty() {
                continue;
            }
            let Some(translation) = validate_term_field(&raw.translation, MAX_TERM_LENGTH) else {
                continue;
            };
            let Some(target) = validate_term_field(&raw.target, 16) else {
                continue;
            };
            let key = (source.to_lowercase(), target.clone());
            if seen.insert(key) {
                entries.push(GlossaryEntry {
                    source,
                    translation,
                    target,
                });
            }
        }
        Self {
            entries,
            protect_literals: self.protect_literals,
        }
    }

    pub fn active_entries(&self, target: &str) -> Vec<&GlossaryEntry> {
        let mut chosen: HashMap<String, &GlossaryEntry> = HashMap::new();
        for entry in &self.entries {
            let key = entry.source.to_lowercase();
            if entry.target == target || (entry.target.is_empty() && !chosen.contains_key(&key)) {
                chosen.insert(key, entry);
            }
        }
        let mut list: Vec<&GlossaryEntry> = chosen.into_values().collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.source.chars().count()));
        list
    }
}

fn is_ascii_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_token_prev_blocked(text: &str, byte_pos: usize) -> bool {
    if byte_pos == 0 {
        return false;
    }
    let b = text.as_bytes()[byte_pos - 1];
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')
}

fn is_token_next_blocked(text: &str, byte_end: usize) -> bool {
    if byte_end >= text.len() {
        return false;
    }
    let b = text.as_bytes()[byte_end];
    if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
        return true;
    }
    if b == b'.' && byte_end + 1 < text.len() && text.as_bytes()[byte_end + 1].is_ascii_alphanumeric()
    {
        return true;
    }
    false
}

/// Find non-overlapping matches of `term` (case-insensitive, ASCII whole-word boundary),
/// reusing a caller-provided pre-lowercased `lower_text` buffer.
fn find_term_matches(
    text: &str,
    lower_text: &str,
    term: &str,
    text_ci_cache: &mut Option<Vec<(usize, char)>>,
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if term.is_empty() {
        return out;
    }
    let lower_term = term.to_lowercase();
    // Safe fallback if case-folding alters byte length (non-ASCII exotic chars): scan char-by-char
    if lower_text.len() != text.len() {
        let t_chars: Vec<char> = term.chars().flat_map(|c| c.to_lowercase()).collect();
        let text_ci = text_ci_cache.get_or_insert_with(|| text.char_indices().collect());
        let mut i = 0;
        while i + t_chars.len() <= text_ci.len() {
            let mut matched = true;
            for (k, &tc) in t_chars.iter().enumerate() {
                let c = text_ci[i + k].1;
                if c.to_lowercase().next() != Some(tc) {
                    matched = false;
                    break;
                }
            }
            if matched {
                let s = text_ci[i].0;
                let e = if i + t_chars.len() < text_ci.len() {
                    text_ci[i + t_chars.len()].0
                } else {
                    text.len()
                };
                out.push((s, e));
                i += t_chars.len();
            } else {
                i += 1;
            }
        }
        return out;
    }

    let term_first = term.as_bytes()[0];
    let term_last = *term.as_bytes().last().unwrap();
    let check_left = term_first.is_ascii() && is_ascii_word(term_first);
    let check_right = term_last.is_ascii() && is_ascii_word(term_last);

    let mut search_from = 0;
    while let Some(rel) = lower_text[search_from..].find(&lower_term) {
        let start = search_from + rel;
        let end = start + lower_term.len();
        let valid_bounds = text.is_char_boundary(start) && text.is_char_boundary(end);
        let left_ok = !check_left || start == 0 || !is_ascii_word(text.as_bytes()[start - 1]);
        let right_ok = !check_right || end == text.len() || !is_ascii_word(text.as_bytes()[end]);
        if valid_bounds && left_ok && right_ok {
            out.push((start, end));
            search_from = end;
        } else {
            search_from = start + 1;
            while search_from < lower_text.len() && !lower_text.is_char_boundary(search_from) {
                search_from += 1;
            }
        }
    }
    out
}

fn scan_inline_code(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' && (i == 0 || bytes[i - 1] != b'`') {
            let start = i;
            let mut ticks = 0;
            while i < bytes.len() && bytes[i] == b'`' {
                ticks += 1;
                i += 1;
            }
            let content_start = i;
            let mut j = i;
            let mut found = None;
            while j < bytes.len() && bytes[j] != b'\r' && bytes[j] != b'\n' {
                if bytes[j] == b'`' {
                    let close_start = j;
                    let mut close_ticks = 0;
                    while j < bytes.len() && bytes[j] == b'`' {
                        close_ticks += 1;
                        j += 1;
                    }
                    if close_ticks == ticks && close_start > content_start {
                        found = Some(j);
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            if let Some(end) = found {
                out.push((start, end));
                i = end;
            }
        } else {
            i += 1;
        }
    }
    out
}

fn looks_like_inline_math(inner: &str) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() || trimmed.len() > 240 {
        return false;
    }
    // Reject obvious leading/trailing spaces inside `$ ... $` (often two currency signs in prose)
    if inner.starts_with(char::is_whitespace) || inner.ends_with(char::is_whitespace) {
        return false;
    }
    // Reject pure numbers / currency amounts like `100`, `12.50`, `1,000`
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b','))
    {
        return false;
    }
    // Any LaTeX backslash command (e.g. `\alpha`, `\frac`, `\sum`) is unambiguous math
    if trimmed.contains('\\') {
        return true;
    }
    // Single-letter ASCII variable like `$x$`, `$n$`, `$T$`
    if trimmed.len() == 1 && trimmed.as_bytes()[0].is_ascii_alphabetic() {
        return true;
    }
    // Math operators, sub/superscripts, braces, or function call parens (reject multi-word prose)
    let has_math_sym = trimmed.bytes().any(|b| {
        matches!(
            b,
            b'^' | b'_' | b'=' | b'<' | b'>' | b'+' | b'*' | b'/' | b'{' | b'}' | b'(' | b')' | b'|'
        )
    });
    if !has_math_sym {
        return false;
    }
    // Guard against prose accidentally spanned between two currency `$` symbols
    let word_count = trimmed
        .split_whitespace()
        .filter(|w| w.len() >= 3 && w.bytes().all(|b| b.is_ascii_alphabetic()))
        .count();
    word_count <= 2
}

/// Scan LaTeX mathematical expressions (`$$...$$`, `\[...\]`, `\(...\)`, and unambiguous
/// inline `$...$`) so translation engines preserve formulas untouched.
pub(crate) fn scan_latex_math(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !text.is_char_boundary(i) {
            i += 1;
            continue;
        }
        // 1. Display math: $$...$$
        if bytes[i] == b'$'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'$'
            && (i == 0 || bytes[i - 1] != b'\\')
        {
            let content_start = i + 2;
            let mut j = content_start;
            let mut found = None;
            while j + 1 < bytes.len() {
                if bytes[j] == b'$' && bytes[j + 1] == b'$' && bytes[j - 1] != b'\\' {
                    if !text[content_start..j].trim().is_empty() {
                        found = Some(j + 2);
                    }
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                out.push((i, end));
                i = end;
                continue;
            }
            i += 2;
            continue;
        }
        // 2. Display math: \[...\]
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let content_start = i + 2;
            if let Some(rel) = text[content_start..].find("\\]") {
                let end = content_start + rel + 2;
                if !text[content_start..content_start + rel].trim().is_empty() {
                    out.push((i, end));
                    i = end;
                    continue;
                }
            }
        }
        // 3. Inline math: \(...\)
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
            let content_start = i + 2;
            if let Some(rel) = text[content_start..].find("\\)") {
                let inner = &text[content_start..content_start + rel];
                if !inner.trim().is_empty() && !inner.contains('\n') {
                    let end = content_start + rel + 2;
                    out.push((i, end));
                    i = end;
                    continue;
                }
            }
        }
        // 4. Inline math: $...$
        if bytes[i] == b'$'
            && (i == 0 || bytes[i - 1] != b'\\' && !bytes[i - 1].is_ascii_alphanumeric())
            && (i + 1 < bytes.len() && bytes[i + 1] != b'$')
        {
            let content_start = i + 1;
            let mut j = content_start;
            let mut found = None;
            while j < bytes.len() && bytes[j] != b'\r' && bytes[j] != b'\n' {
                if bytes[j] == b'$' && bytes[j - 1] != b'\\' {
                    let next_is_digit = j + 1 < bytes.len() && bytes[j + 1].is_ascii_digit();
                    let next_is_dollar = j + 1 < bytes.len() && bytes[j + 1] == b'$';
                    if !next_is_digit
                        && !next_is_dollar
                        && text.is_char_boundary(j)
                        && looks_like_inline_math(&text[content_start..j])
                    {
                        found = Some(j + 1);
                    }
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                out.push((i, end));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn scan_shell_commands(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut line_start = 0;
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let b = line.as_bytes();
        let mut i = 0;
        while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
            i += 1;
        }
        if i < b.len() && b[i] == b'$' {
            i += 1;
            let sp = i;
            while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
                i += 1;
            }
            if i > sp && i < b.len() && b[i].is_ascii_alphabetic() {
                out.push((line_start, line_start + line.len()));
            }
        }
        line_start += raw.len() + 1;
    }
    out
}

fn scan_cli_operand(text: &str, pos: usize) -> Option<usize> {
    let b = text.as_bytes();
    let mut i = pos;
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    if i == pos || i >= b.len() || !b[i].is_ascii_alphanumeric() {
        return None;
    }
    let word_start = i;
    while i < b.len()
        && (b[i].is_ascii_alphanumeric()
            || matches!(b[i], b'_' | b'.' | b'/' | b':' | b'@' | b'-'))
    {
        i += 1;
    }
    let token = &text[word_start..i];
    if CLI_STOPWORDS.contains(&token.to_ascii_lowercase().as_str()) {
        return None;
    }
    Some(i)
}

fn scan_commands(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !text.is_char_boundary(i) {
            i += 1;
            continue;
        }
        if !b[i].is_ascii_alphabetic() || is_token_prev_blocked(text, i) {
            i += 1;
            continue;
        }
        let rest = &text[i..];
        let matched_end = (|| -> Option<usize> {
            // Helper to parse `prefix + spaces + subcommand`
            let parse_sub = |prefix_len: usize, with_op: &[&str], no_op: &[&str]| -> Option<usize> {
                let mut j = i + prefix_len;
                while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                    j += 1;
                }
                if j == i + prefix_len {
                    return None;
                }
                let sub_start = j;
                while j < b.len() && b[j].is_ascii_alphabetic() {
                    j += 1;
                }
                let sub = &text[sub_start..j];
                if with_op.contains(&sub) {
                    if let Some(op_end) = scan_cli_operand(text, j) {
                        if !is_token_next_blocked(text, op_end) {
                            return Some(op_end);
                        }
                    }
                    if !is_token_next_blocked(text, j) {
                        return Some(j);
                    }
                } else if no_op.contains(&sub) && !is_token_next_blocked(text, j) {
                    return Some(j);
                }
                None
            };

            if rest.starts_with("git") {
                return parse_sub(
                    3,
                    &["checkout", "clone", "merge", "switch"],
                    &[
                        "add", "branch", "commit", "diff", "fetch", "log", "pull", "push",
                        "rebase", "reset", "status",
                    ],
                );
            }
            if rest.starts_with("pip3") {
                return parse_sub(4, &["install", "uninstall", "show"], &["list", "freeze"]);
            }
            if rest.starts_with("pip") {
                return parse_sub(3, &["install", "uninstall", "show"], &["list", "freeze"]);
            }
            if rest.starts_with("uv pip") {
                return parse_sub(6, &["install", "uninstall", "show"], &["list", "freeze"]);
            }
            if rest.starts_with("npm") {
                return parse_sub(3, &["install", "run", "uninstall"], &["test", "update"]);
            }
            if rest.starts_with("docker") {
                return parse_sub(
                    6,
                    &["exec", "logs", "pull", "run", "stop"],
                    &["build", "compose", "images", "ps"],
                );
            }
            if rest.starts_with("python") {
                let mut j = i + 6;
                if j < b.len() && b[j] == b'3' {
                    j += 1;
                    if j + 1 < b.len() && b[j] == b'.' && b[j + 1].is_ascii_digit() {
                        j += 1;
                        while j < b.len() && b[j].is_ascii_digit() {
                            j += 1;
                        }
                    }
                }
                let sp1 = j;
                while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                    j += 1;
                }
                if j > sp1 && b[j..].starts_with(b"-m") {
                    j += 2;
                    let sp2 = j;
                    while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                        j += 1;
                    }
                    if j > sp2 && j < b.len() && (b[j].is_ascii_alphabetic() || b[j] == b'_') {
                        while j < b.len()
                            && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'.')
                        {
                            j += 1;
                        }
                        if !is_token_next_blocked(text, j) {
                            return Some(j);
                        }
                    }
                }
            }
            None
        })();

        if let Some(end) = matched_end {
            out.push((i, end));
            i = end;
        } else {
            i += 1;
            while i < b.len() && !text.is_char_boundary(i) {
                i += 1;
            }
        }
    }
    out
}

fn scan_tokens(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !text.is_char_boundary(i) {
            i += 1;
            continue;
        }
        if is_token_prev_blocked(text, i) {
            i += 1;
            continue;
        }
        let rest = &text[i..];
        let matched = (|| -> Option<usize> {
            // 1. URLs (use pure byte slices so non-ASCII UTF-8 text never slices mid-char)
            let rest_b = rest.as_bytes();
            if rest_b.len() >= 8
                && (rest_b[..7].eq_ignore_ascii_case(b"http://")
                    || rest_b[..8].eq_ignore_ascii_case(b"https://"))
            {
                let mut j = i;
                for (off, ch) in rest.char_indices() {
                    if ch.is_whitespace()
                        || matches!(
                            ch,
                            '<' | '>' | '"' | '`' | '，' | '。' | '！' | '？' | '；' | '：' | '、' | '）' | '】'
                        )
                    {
                        break;
                    }
                    j = i + off + ch.len_utf8();
                }
                if j > i + 8 {
                    return Some(j);
                }
            }

            // 2. CLI --flag[=value]
            if rest.starts_with("--") && rest.len() >= 3 && b[i + 2].is_ascii_alphabetic() {
                let mut j = i + 3;
                while j < b.len()
                    && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'-')
                {
                    j += 1;
                }
                if j < b.len() && b[j] == b'=' {
                    let eq = j + 1;
                    let mut k = eq;
                    while k < b.len()
                        && (b[k].is_ascii_alphanumeric()
                            || matches!(b[k], b'_' | b'.' | b':' | b'/' | b'\\' | b'-'))
                    {
                        k += 1;
                    }
                    if k > eq {
                        j = k;
                    }
                }
                return Some(j);
            }

            // 3. Drive or relative paths: C:\foo\bar, ./foo/bar, ../foo
            let path_prefix = if rest.len() >= 3
                && b[i].is_ascii_alphabetic()
                && b[i + 1] == b':'
                && (b[i + 2] == b'\\' || b[i + 2] == b'/')
            {
                Some(3)
            } else if rest.starts_with("./") || rest.starts_with(".\\") {
                Some(2)
            } else if rest.starts_with("../") || rest.starts_with("..\\") {
                Some(3)
            } else {
                None
            };
            if let Some(plen) = path_prefix {
                let mut j = i + plen;
                let mut seg_start = j;
                while j < b.len()
                    && (b[j].is_ascii_alphanumeric()
                        || matches!(b[j], b'_' | b'.' | b'-' | b'/' | b'\\'))
                {
                    if b[j] == b'/' || b[j] == b'\\' {
                        seg_start = j + 1;
                    }
                    j += 1;
                }
                if j > seg_start
                    && (b[seg_start].is_ascii_alphanumeric()
                        || b[seg_start] == b'_'
                        || b[seg_start] == b'-')
                {
                    return Some(j);
                }
            }

            // 4. Filenames with known extensions or snake_case identifiers
            if b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'-' {
                let mut j = i;
                while j < b.len()
                    && (b[j].is_ascii_alphanumeric()
                        || matches!(b[j], b'_' | b'.' | b'-' | b'/' | b'\\'))
                {
                    j += 1;
                }
                let candidate = text[i..j].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
                let cand_end = i + candidate.len();
                if let Some(dot) = candidate.rfind('.') {
                    let ext = &candidate[dot + 1..];
                    if FILE_EXTS.contains(&ext.to_ascii_lowercase().as_str())
                        && dot > 0
                        && !is_token_next_blocked(text, cand_end)
                    {
                        let base_start = candidate[..dot]
                            .rfind(['/', '\\'])
                            .map_or(0, |p| p + 1);
                        let first_b = candidate.as_bytes()[base_start];
                        if first_b.is_ascii_alphanumeric() || first_b == b'_' || first_b == b'-' {
                            return Some(cand_end);
                        }
                    }
                }
                // snake_case identifier: [A-Za-z][A-Za-z0-9]*_[A-Za-z0-9_]+
                if b[i].is_ascii_alphabetic() {
                    let mut k = i + 1;
                    while k < b.len() && b[k].is_ascii_alphanumeric() {
                        k += 1;
                    }
                    if k < b.len() && b[k] == b'_' {
                        let after_us = k + 1;
                        let mut m = after_us;
                        while m < b.len() && is_ascii_word(b[m]) {
                            m += 1;
                        }
                        if m > after_us {
                            return Some(m);
                        }
                    }
                }
            }
            None
        })();

        if let Some(raw_end) = matched {
            let trimmed = text[i..raw_end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
            let end = i + trimmed.len();
            if end > i {
                out.push((i, end));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn reserve_range(
    occupied: &mut [bool],
    ranges: &mut Vec<(usize, usize, String)>,
    start: usize,
    end: usize,
    translation: Option<String>,
) {
    if start < end && end <= occupied.len() && !occupied[start..end].iter().any(|&x| x) {
        if let Some(tr) = translation {
            ranges.push((start, end, tr));
        }
        for slot in &mut occupied[start..end] {
            *slot = true;
        }
    }
}

/// Scan internal pre-masked ASS/SSA override placeholders (`⟦ASS1⟧`..`⟦ASS999⟧`) so both
/// batched subtitle translation and single-cue `translate_rich` fallback keep inline `{\...}`
/// tags and `\N` escapes 100% protected even when no user glossary is configured.
fn scan_premasked_ass_tokens(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let open = "⟦ASS";
    let close = '⟧';
    let mut search = 0usize;
    while let Some(rel) = text[search..].find(open) {
        let start = search + rel;
        let digits_start = start + open.len();
        let rest = &text[digits_start..];
        if let Some(close_rel) = rest.find(close) {
            let digits = &rest[..close_rel];
            if !digits.is_empty()
                && digits.len() <= 3
                && !digits.starts_with('0')
                && digits.bytes().all(|b| b.is_ascii_digit())
            {
                let end = digits_start + close_rel + close.len_utf8();
                out.push((start, end));
                search = end;
                continue;
            }
        }
        search = start + open.len();
    }
    out
}

fn select_ranges(
    text: &str,
    lower_text: &str,
    glossary: Option<&Glossary>,
    target: &str,
    include_translations: bool,
) -> Vec<(usize, usize, String)> {
    let mut ranges: Vec<(usize, usize, String)> = Vec::new();
    let mut occupied = vec![false; text.len()];

    for (s, e) in scan_premasked_ass_tokens(text) {
        reserve_range(&mut occupied, &mut ranges, s, e, Some(String::new()));
    }

    let protect = glossary.is_some_and(|g| g.protect_literals);
    if protect {
        for (s, e) in scan_inline_code(text) {
            reserve_range(&mut occupied, &mut ranges, s, e, Some(String::new()));
        }
        for (s, e) in scan_latex_math(text) {
            reserve_range(&mut occupied, &mut ranges, s, e, Some(String::new()));
        }
        for (s, e) in scan_shell_commands(text) {
            reserve_range(&mut occupied, &mut ranges, s, e, Some(String::new()));
        }
    }
    if let Some(g) = glossary {
        let mut text_ci_cache: Option<Vec<(usize, char)>> = None;
        for entry in g.active_entries(target) {
            for (s, e) in find_term_matches(text, lower_text, &entry.source, &mut text_ci_cache) {
                if include_translations || entry.translation.is_empty() {
                    reserve_range(&mut occupied, &mut ranges, s, e, Some(entry.translation.clone()));
                } else {
                    reserve_range(&mut occupied, &mut ranges, s, e, None);
                }
            }
        }
    }
    if protect {
        for (s, e) in scan_commands(text) {
            reserve_range(&mut occupied, &mut ranges, s, e, Some(String::new()));
        }
        for (s, e) in scan_tokens(text) {
            reserve_range(&mut occupied, &mut ranges, s, e, Some(String::new()));
        }
    }
    ranges.sort_by_key(|r| r.0);
    ranges
}

fn uniform_styles(content: &RichText) -> InlineStyle {
    let total = content.char_len();
    if total == 0 || content.spans.is_empty() {
        return InlineStyle::NONE;
    }
    let mut end = 0usize;
    let mut shared: Option<InlineStyle> = None;
    for sp in &content.spans {
        if sp.start > end {
            return InlineStyle::NONE;
        }
        shared = Some(match shared {
            None => sp.styles,
            Some(prev) => prev.intersection(sp.styles),
        });
        end = sp.end;
    }
    if end == total {
        shared.unwrap_or(InlineStyle::NONE)
    } else {
        InlineStyle::NONE
    }
}

fn styled_text(text: impl Into<String>, styles: InlineStyle) -> RichText {
    let text = text.into();
    if styles.is_empty() || text.is_empty() {
        RichText::plain(text)
    } else {
        let len = text.chars().count();
        RichText::new(text, vec![StyleSpan::new(0, len, styles)])
    }
}

fn compact_term_spaces(
    prose: &RichText,
    previous: Option<&Literal>,
    following: Option<&Literal>,
) -> RichText {
    let text = &prose.text;
    let mut b_start = 0usize;
    let mut b_end = text.len();

    if let Some(stripped) = text.strip_prefix(' ') {
        if let Some(prev) = previous {
            if prev.translation.chars().last().is_some_and(is_cjk) {
                let right = stripped
                    .chars()
                    .next()
                    .or_else(|| following.and_then(|f| f.translation.chars().next()));
                if let Some(rc) = right {
                    if is_cjk(rc) || CJK_CLOSING.contains(rc) {
                        b_start = 1;
                    }
                }
            }
        }
    }
    if b_end > b_start && text[b_start..b_end].ends_with(' ') {
        if let Some(next) = following {
            if next.translation.chars().next().is_some_and(is_cjk) {
                let left = text[b_start..b_end - 1]
                    .chars()
                    .last()
                    .or_else(|| previous.and_then(|p| p.translation.chars().last()));
                if let Some(lc) = left {
                    if is_cjk(lc) || CJK_OPENING.contains(lc) {
                        b_end -= 1;
                    }
                }
            }
        }
    }
    prose.slice_bytes(b_start, b_end)
}

#[derive(Debug, Clone)]
pub struct Literal {
    pub start: usize, // byte offset in original.text
    pub end: usize,   // byte offset in original.text
    pub marker: String,
    pub output: RichText,
    pub translation: String,
}

#[derive(Debug, Clone)]
pub struct ProtectedText {
    pub original: RichText,
    pub content: RichText,
    pub literals: Vec<Literal>,
    pub prefix: String,
}

impl ProtectedText {
    pub fn active(&self) -> bool {
        !self.literals.is_empty()
    }

    pub fn has_prose(&self) -> bool {
        let mut end = 0;
        for lit in &self.literals {
            if self.original.text[end..lit.start]
                .chars()
                .any(|c| c.is_alphabetic())
            {
                return true;
            }
            end = lit.end;
        }
        self.original.text[end..]
            .chars()
            .any(|c| c.is_alphabetic())
    }

    pub fn meaning_hints(&self) -> Vec<String> {
        self.literals
            .iter()
            .filter(|l| !l.translation.is_empty())
            .take(MAX_PROMPT_TERMS)
            .map(|l| {
                let quoted = serde_json::to_string(&self.original.text[l.start..l.end])
                    .unwrap_or_default();
                format!("{} 表示 {}", l.marker, quoted)
            })
            .collect()
    }

    pub fn hint(&self) -> String {
        if self.literals.is_empty() {
            return String::new();
        }
        let example = &self.literals[0].marker;
        let mut hint = format!(
            "正文中形如 {example} 的占位符分别代表词语。每个占位符必须原样输出一次，可随词序移动。\n"
        );
        let meanings = self.meaning_hints();
        if !meanings.is_empty() {
            hint.push_str("参考占位符含义，仅用于理解正文。\n");
            hint.push_str(&meanings.join("\n"));
            hint.push('\n');
        }
        hint
    }

    pub fn restore(&self, translated: &RichText) -> Option<RichText> {
        if self.literals.is_empty() {
            return Some(translated.clone());
        }
        let by_marker: HashMap<&str, &Literal> = self
            .literals
            .iter()
            .map(|l| (l.marker.as_str(), l))
            .collect();
        let open_prefix = format!("⟦{}", self.prefix);
        let prefix_lower = self.prefix.to_lowercase();

        let mut parts: Vec<RichText> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut end = 0usize;
        let mut previous: Option<&Literal> = None;

        let text = &translated.text;
        let mut search = 0usize;
        while let Some(rel) = text[search..].find(&open_prefix) {
            let m_start = search + rel;
            let num_start = m_start + open_prefix.len();
            let rest = &text[num_start..];
            let close_rel = rest.find('⟧')?;
            let digits = &rest[..close_rel];
            if digits.is_empty()
                || digits.len() > 5
                || digits.starts_with('0')
                || !digits.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let m_end = num_start + close_rel + '⟧'.len_utf8();
            let token = &text[m_start..m_end];
            let lit = *by_marker.get(token)?;
            if !seen.insert(token) {
                return None;
            }
            let before = translated.slice_bytes(end, m_start);
            if before.text.to_lowercase().contains(&prefix_lower) {
                return None;
            }
            parts.push(compact_term_spaces(&before, previous, Some(lit)));
            let styles = uniform_styles(&translated.slice_bytes(m_start, m_end));
            let mut output = lit.output.clone();
            if !styles.is_empty() {
                let len = output.char_len();
                let mut sp = output.spans;
                sp.push(StyleSpan::new(0, len, styles));
                output = RichText::new(output.text, sp);
            }
            parts.push(output);
            end = m_end;
            search = m_end;
            previous = Some(lit);
        }

        let tail = translated.slice_bytes(end, text.len());
        if seen.len() != by_marker.len() || tail.text.to_lowercase().contains(&prefix_lower) {
            return None;
        }
        parts.push(compact_term_spaces(&tail, previous, None));
        Some(RichText::join(&parts))
    }

    /// Incrementally restore closed `⟦{prefix}N⟧` placeholders in a streaming partial
    /// translation while hiding any incomplete trailing `⟦...` prefix so raw markers
    /// never flicker on screen during token-by-token streaming.
    pub fn restore_streaming_partial(&self, partial: &RichText) -> RichText {
        if self.literals.is_empty() || partial.text.is_empty() {
            return partial.clone();
        }
        let by_marker: HashMap<&str, &Literal> = self
            .literals
            .iter()
            .map(|l| (l.marker.as_str(), l))
            .collect();
        let open_prefix = format!("⟦{}", self.prefix);
        let text = &partial.text;

        let mut parts: Vec<RichText> = Vec::new();
        let mut end = 0usize;
        let mut search = 0usize;
        let mut previous: Option<&Literal> = None;

        while let Some(rel) = text[search..].find(&open_prefix) {
            let m_start = search + rel;
            let num_start = m_start + open_prefix.len();
            let rest = &text[num_start..];
            let Some(close_rel) = rest.find('⟧') else {
                // Unclosed `⟦{prefix}...` near the end of stream -> stop scanning and hide below
                break;
            };
            let digits = &rest[..close_rel];
            let m_end = num_start + close_rel + '⟧'.len_utf8();
            let token = &text[m_start..m_end];
            if !digits.is_empty()
                && digits.len() <= 5
                && !digits.starts_with('0')
                && digits.bytes().all(|b| b.is_ascii_digit())
            {
                if let Some(&lit) = by_marker.get(token) {
                    let before = partial.slice_bytes(end, m_start);
                    parts.push(compact_term_spaces(&before, previous, Some(lit)));
                    let styles = uniform_styles(&partial.slice_bytes(m_start, m_end));
                    let mut output = lit.output.clone();
                    if !styles.is_empty() {
                        let len = output.char_len();
                        let mut sp = output.spans;
                        sp.push(StyleSpan::new(0, len, styles));
                        output = RichText::new(output.text, sp);
                    }
                    parts.push(output);
                    end = m_end;
                    search = m_end;
                    previous = Some(lit);
                    continue;
                }
            }
            // Non-matching marker syntax: advance past the opening `⟦` to avoid infinite loop
            search = m_start + '⟦'.len_utf8();
        }

        // Hide an incomplete trailing placeholder (`⟦`, `⟦BF`, `⟦BFTL`, `⟦BFTL12`) at the end
        let mut tail_end = text.len();
        if let Some(rel_open) = text[end..].rfind('⟦') {
            let open_pos = end + rel_open;
            let after_open = &text[open_pos + '⟦'.len_utf8()..];
            if !after_open.contains('⟧') {
                let is_partial_marker = if after_open.len() <= self.prefix.len() {
                    self.prefix.starts_with(after_open)
                } else if let Some(digits) = after_open.strip_prefix(&self.prefix) {
                    digits.len() <= 5
                        && !digits.starts_with('0')
                        && digits.bytes().all(|b| b.is_ascii_digit())
                } else {
                    false
                };
                if is_partial_marker {
                    tail_end = open_pos;
                }
            }
        }

        let tail = partial.slice_bytes(end, tail_end);
        parts.push(compact_term_spaces(&tail, previous, None));
        RichText::join(&parts)
    }

    pub fn translate_fallback<F>(&self, mut translate: F) -> Result<RichText, String>
    where
        F: FnMut(RichText) -> Result<RichText, String>,
    {
        let mut parts = Vec::new();
        let mut end = 0usize;
        for lit in &self.literals {
            parts.push(self.translate_part(end, lit.start, &mut translate)?);
            parts.push(lit.output.clone());
            end = lit.end;
        }
        parts.push(self.translate_part(end, self.original.text.len(), &mut translate)?);
        Ok(RichText::join(&parts))
    }

    fn translate_part<F>(
        &self,
        start: usize,
        end: usize,
        translate: &mut F,
    ) -> Result<RichText, String>
    where
        F: FnMut(RichText) -> Result<RichText, String>,
    {
        let part = self.original.slice_bytes(start, end);
        if !part.text.chars().any(|c| c.is_alphabetic()) {
            return Ok(part);
        }
        let trimmed_start = part.text.trim_start();
        let before = part.text.len() - trimmed_start.len();
        let trimmed = trimmed_start.trim_end();
        let after = before + trimmed.len();
        let translated = translate(part.slice_bytes(before, after))?;
        Ok(RichText::join(&[
            part.slice_bytes(0, before),
            translated,
            part.slice_bytes(after, part.text.len()),
        ]))
    }
}

pub fn protect_literals(
    content: &RichText,
    glossary: Option<&Glossary>,
    target: &str,
    include_translations: bool,
) -> ProtectedText {
    protect_literals_with_prefix(content, glossary, target, include_translations, "BFTL")
}

/// Protect glossary terms and technical literals using a caller-supplied placeholder prefix
/// seed (e.g. `"BFTL1_"` -> `⟦BFTL1_1⟧`, `⟦BFTL1_2⟧`). Guarantees non-collision with the
/// source text and keeps numbered batch prompts unambiguous across multiple lines.
pub fn protect_literals_with_prefix(
    content: &RichText,
    glossary: Option<&Glossary>,
    target: &str,
    include_translations: bool,
    base_prefix: &str,
) -> ProtectedText {
    let lowered = content.text.to_lowercase();
    let ranges = select_ranges(&content.text, &lowered, glossary, target, include_translations);
    let mut prefix = if !base_prefix.is_empty()
        && base_prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        let mut p = base_prefix.to_string();
        if p.as_bytes().last().is_some_and(u8::is_ascii_digit) {
            p.push('_');
        }
        p
    } else {
        String::from("BFTL")
    };
    let mut prefix_lower = prefix.to_lowercase();
    while lowered.contains(&prefix_lower) {
        if prefix.ends_with('_') {
            prefix.insert(prefix.len() - 1, 'X');
        } else {
            prefix.push('X');
        }
        prefix_lower = prefix.to_lowercase();
    }
    if ranges.is_empty() {
        return ProtectedText {
            original: content.clone(),
            content: content.clone(),
            literals: Vec::new(),
            prefix,
        };
    }

    let mut literals = Vec::with_capacity(ranges.len());
    let mut parts = Vec::with_capacity(ranges.len() * 2 + 1);
    let mut prev = 0usize;
    for (idx, (start, end, translation)) in ranges.into_iter().enumerate() {
        let original_piece = content.slice_bytes(start, end);
        let styles = uniform_styles(&original_piece);
        let marker = format!("⟦{prefix}{}⟧", idx + 1);
        let output = if !translation.is_empty() {
            styled_text(translation.clone(), styles)
        } else {
            original_piece
        };
        literals.push(Literal {
            start,
            end,
            marker: marker.clone(),
            output,
            translation,
        });
        parts.push(content.slice_bytes(prev, start));
        parts.push(styled_text(marker, styles));
        prev = end;
    }
    parts.push(content.slice_bytes(prev, content.text.len()));
    ProtectedText {
        original: content.clone(),
        content: RichText::join(&parts),
        literals,
        prefix,
    }
}

// ---------------------------------------------------------------------------
// Glossary JSON / CSV Import & Export
// ---------------------------------------------------------------------------

pub const MAX_GLOSSARY_IMPORT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlossaryImportReport {
    pub glossary: Glossary,
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlossaryFileFormat {
    Json,
    Csv,
}

impl GlossaryFileFormat {
    fn from_path(path: &std::path::Path) -> Result<Self, String> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        match ext.as_deref() {
            Some("json") => Ok(Self::Json),
            Some("csv") => Ok(Self::Csv),
            _ => Err("仅支持 .json 或 .csv 格式的术语表文件。".into()),
        }
    }
}

fn read_bounded_utf8_file(path: &std::path::Path, limit: usize) -> Result<String, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| format!("无法打开术语表文件：{e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("无法读取文件信息：{e}"))?;
    if !meta.is_file() {
        return Err("请选择普通文件而非目录。".into());
    }
    if meta.len() > limit as u64 {
        return Err(format!("术语表文件超过大小上限（{} MB）。", limit / (1024 * 1024)));
    }
    let mut buf = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取术语表文件失败：{e}"))?;
    if buf.len() > limit {
        return Err(format!("术语表文件超过大小上限（{} MB）。", limit / (1024 * 1024)));
    }
    let text = String::from_utf8(buf).map_err(|_| "术语表文件不是有效的 UTF-8 编码。".to_string())?;
    Ok(text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string())
}

fn canonicalize_glossary_target(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t == "全部目标语言" || t == "全部语言" {
        return Some(String::new());
    }
    if t.eq_ignore_ascii_case("auto") {
        return None;
    }
    for &(code, label) in crate::core::languages::TARGET_LANGUAGES {
        if code == "auto" {
            continue;
        }
        if t.eq_ignore_ascii_case(code) || t == label {
            return Some(code.to_string());
        }
    }
    None
}

fn csv_unescape_formula_guard(field: &str) -> &str {
    if let Some(rest) = field.strip_prefix('\'') {
        let trimmed = rest.trim_start();
        if rest.starts_with(['\t', '\r']) || trimmed.starts_with(['=', '+', '-', '@']) {
            return rest;
        }
    }
    field
}

fn parse_rfc4180_csv(raw: &str) -> Result<Vec<Vec<String>>, String> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut rows: Vec<Vec<String>> = Vec::new();

    while i < len {
        // Skip empty blank lines between records
        if bytes[i] == b'\r' {
            i += 1;
            if i < len && bytes[i] == b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'\n' {
            i += 1;
            continue;
        }

        let mut row: Vec<String> = Vec::new();
        loop {
            let mut field = String::new();
            if i < len && bytes[i] == b'"' {
                i += 1; // opening quote
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'"' {
                        if i + 1 < len && bytes[i + 1] == b'"' {
                            field.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else if let Some(ch) = raw[i..].chars().next() {
                        field.push(ch);
                        i += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                if !closed {
                    return Err("CSV 格式错误：存在未闭合的双引号字段。".into());
                }
                if i < len && bytes[i] != b',' && bytes[i] != b'\r' && bytes[i] != b'\n' {
                    return Err("CSV 格式错误：闭合引号后出现意外字符。".into());
                }
            } else {
                let start = i;
                while i < len && bytes[i] != b',' && bytes[i] != b'\r' && bytes[i] != b'\n' {
                    if bytes[i] == b'"' {
                        return Err("CSV 格式错误：未加引号的字段中包含双引号。".into());
                    }
                    i += 1;
                }
                field.push_str(&raw[start..i]);
            }
            row.push(field);

            if i < len && bytes[i] == b',' {
                i += 1;
                continue;
            }
            if i < len && bytes[i] == b'\r' {
                i += 1;
                if i < len && bytes[i] == b'\n' {
                    i += 1;
                }
            } else if i < len && bytes[i] == b'\n' {
                i += 1;
            }
            break;
        }
        if row.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        rows.push(row);
    }
    Ok(rows)
}

struct ParsedImport {
    raw_entries: Vec<(String, String, String)>,
    protect_override: Option<bool>,
}

fn parse_json_import(raw: &str) -> Result<ParsedImport, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("JSON 格式无效：{e}"))?;

    let (items, protect_override) = match val {
        serde_json::Value::Array(arr) => (arr, None),
        serde_json::Value::Object(map) => {
            let entries_val = map
                .get("entries")
                .ok_or_else(|| "JSON 对象缺少 entries 字段。".to_string())?;
            let arr = entries_val
                .as_array()
                .ok_or_else(|| "JSON entries 字段必须为数组。".to_string())?
                .clone();
            let protect = match map.get("protect_literals") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::Bool(b)) => Some(*b),
                Some(_) => return Err("JSON protect_literals 字段必须为布尔值。".into()),
            };
            (arr, protect)
        }
        _ => return Err("术语表 JSON 必须为对象或条目数组。".into()),
    };

    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("JSON 第 {} 条不是有效对象。", idx + 1))?;
        let source = obj
            .get("source")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("JSON 第 {} 条缺少有效的 source 字符串。", idx + 1))?
            .to_string();
        let translation = match obj.get("translation") {
            None | Some(serde_json::Value::Null) => String::new(),
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(_) => return Err(format!("JSON 第 {} 条 translation 必须为字符串。", idx + 1)),
        };
        let target = match obj.get("target") {
            None | Some(serde_json::Value::Null) => String::new(),
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(_) => return Err(format!("JSON 第 {} 条 target 必须为字符串。", idx + 1)),
        };
        out.push((source, translation, target));
    }
    Ok(ParsedImport {
        raw_entries: out,
        protect_override,
    })
}

fn parse_csv_import(raw: &str) -> Result<ParsedImport, String> {
    let rows = parse_rfc4180_csv(raw)?;
    let Some(header) = rows.first() else {
        return Ok(ParsedImport {
            raw_entries: Vec::new(),
            protect_override: None,
        });
    };
    let mut src_idx: Option<usize> = None;
    let mut tr_idx: Option<usize> = None;
    let mut tgt_idx: Option<usize> = None;
    for (idx, col) in header.iter().enumerate() {
        match col.trim().to_ascii_lowercase().as_str() {
            "source" | "原文" | "原文词语" => src_idx = Some(idx),
            "translation" | "译法" | "固定译法" => tr_idx = Some(idx),
            "target" | "目标语言" => tgt_idx = Some(idx),
            _ => {}
        }
    }
    let src_col = src_idx.ok_or_else(|| "CSV 表头必须包含 source 列。".to_string())?;
    let tr_col = tr_idx.ok_or_else(|| "CSV 表头必须包含 translation 列。".to_string())?;
    let expected_cols = header.len();

    let mut entries = Vec::with_capacity(rows.len().saturating_sub(1));
    for (row_num, row) in rows.iter().skip(1).enumerate() {
        if row.len() != expected_cols {
            return Err(format!(
                "CSV 第 {} 行列数不匹配（期望 {} 列，实际 {} 列）。",
                row_num + 2,
                expected_cols,
                row.len()
            ));
        }
        let s = csv_unescape_formula_guard(&row[src_col]).to_string();
        let t = csv_unescape_formula_guard(&row[tr_col]).to_string();
        let g = match tgt_idx {
            Some(i) => csv_unescape_formula_guard(&row[i]).to_string(),
            None => String::new(),
        };
        entries.push((s, t, g));
    }
    Ok(ParsedImport {
        raw_entries: entries,
        protect_override: None,
    })
}

impl Glossary {
    /// Export glossary to `.json` (pretty JSON) or `.csv` (UTF-8 BOM + CRLF + formula-safe)
    /// via atomic file writes. Returns the number of exported entries.
    pub fn export_file(&self, path: &std::path::Path) -> Result<usize, String> {
        let fmt = GlossaryFileFormat::from_path(path)?;
        let bytes = match fmt {
            GlossaryFileFormat::Json => {
                let mut json = serde_json::to_string_pretty(self)
                    .map_err(|e| format!("序列化术语表失败：{e}"))?;
                json.push('\n');
                json.into_bytes()
            }
            GlossaryFileFormat::Csv => {
                let mut out = Vec::with_capacity(self.entries.len() * 48 + 64);
                out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
                out.extend_from_slice(b"source,translation,target\r\n");
                for e in &self.entries {
                    let line = format!(
                        "{},{},{}\r\n",
                        crate::core::history::csv_escape(&e.source),
                        crate::core::history::csv_escape(&e.translation),
                        crate::core::history::csv_escape(&e.target),
                    );
                    out.extend_from_slice(line.as_bytes());
                }
                out
            }
        };
        crate::core::config::atomic_write_bytes(path, &bytes)
            .map_err(|e| format!("写入术语表文件失败：{e}"))?;
        Ok(self.entries.len())
    }

    /// Import glossary entries from `.json` or `.csv` and merge cleanly into `existing`.
    pub fn import_file(
        path: &std::path::Path,
        existing: &Glossary,
    ) -> Result<GlossaryImportReport, String> {
        let fmt = GlossaryFileFormat::from_path(path)?;
        let raw = read_bounded_utf8_file(path, MAX_GLOSSARY_IMPORT_BYTES)?;
        let parsed = match fmt {
            GlossaryFileFormat::Json => parse_json_import(&raw)?,
            GlossaryFileFormat::Csv => parse_csv_import(&raw)?,
        };

        // Start from canonicalized existing entries so target-case variations match cleanly.
        let mut merged: Vec<GlossaryEntry> = Vec::with_capacity(existing.entries.len().min(MAX_ENTRIES));
        let mut index_map: HashMap<(String, String), usize> = HashMap::new();
        for e in &existing.entries {
            let Some(src) = validate_term_field(&e.source, MAX_TERM_LENGTH) else {
                continue;
            };
            if src.is_empty() {
                continue;
            }
            let Some(tr) = validate_term_field(&e.translation, MAX_TERM_LENGTH) else {
                continue;
            };
            let Some(tgt) = canonicalize_glossary_target(&e.target) else {
                continue;
            };
            let key = (src.to_lowercase(), tgt.clone());
            if index_map.contains_key(&key) || merged.len() >= MAX_ENTRIES {
                continue;
            }
            index_map.insert(key, merged.len());
            merged.push(GlossaryEntry {
                source: src,
                translation: tr,
                target: tgt,
            });
        }

        let mut seen_in_import: HashSet<(String, String)> = HashSet::new();
        let mut added = 0usize;
        let mut updated = 0usize;
        let mut skipped = 0usize;

        for (raw_src, raw_tr, raw_tgt) in parsed.raw_entries {
            let Some(src) = validate_term_field(&raw_src, MAX_TERM_LENGTH) else {
                skipped += 1;
                continue;
            };
            if src.is_empty() {
                skipped += 1;
                continue;
            }
            let Some(tr) = validate_term_field(&raw_tr, MAX_TERM_LENGTH) else {
                skipped += 1;
                continue;
            };
            let Some(tgt) = canonicalize_glossary_target(&raw_tgt) else {
                skipped += 1;
                continue;
            };
            let key = (src.to_lowercase(), tgt.clone());
            if !seen_in_import.insert(key.clone()) {
                skipped += 1;
                continue;
            }
            if let Some(&pos) = index_map.get(&key) {
                let prev = &merged[pos];
                if prev.source != src || prev.translation != tr || prev.target != tgt {
                    merged[pos] = GlossaryEntry {
                        source: src,
                        translation: tr,
                        target: tgt,
                    };
                    updated += 1;
                } else {
                    skipped += 1;
                }
            } else if merged.len() < MAX_ENTRIES {
                index_map.insert(key, merged.len());
                merged.push(GlossaryEntry {
                    source: src,
                    translation: tr,
                    target: tgt,
                });
                added += 1;
            } else {
                skipped += 1;
            }
        }

        Ok(GlossaryImportReport {
            glossary: Glossary {
                entries: merged,
                protect_literals: parsed.protect_override.unwrap_or(existing.protect_literals),
            },
            added,
            updated,
            skipped,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protect_literals_handles_mixed_ascii_cjk_and_multibyte_utf8_without_panicking() {
        let mut glos = Glossary::default();
        glos.entries.push(GlossaryEntry {
            source: "4K".into(),
            translation: "4K".into(),
            target: String::new(),
        });
        let samples = [
            "不过在4K分辨率下，这个设置还会受到相机本身的限制。30帧每秒时快门速度就是1/60秒。",
            "你好世界，欢迎使用蓝羽翻译！",
            "Just don’t stop—keep going… 试试git status和https://example.com/a，还有README.md。",
            "Emoji 🚀测试🚀 100%完成，--flag=1与foo_bar紧邻中文！",
            "日本語テスト123あいうえお 한국어테스트456가나다라",
        ];
        for s in samples {
            let rt = RichText::plain(s);
            let protected = protect_literals(&rt, Some(&glos), "zh", true);
            assert!(
                !protected.content.text.is_empty(),
                "protected content unexpectedly empty for: {s}"
            );
            // Round-trip restore must succeed cleanly without panicking
            let restored = protected
                .restore(&protected.content)
                .expect("restore identity should succeed");
            assert_eq!(restored.text, s);
        }
    }
}
