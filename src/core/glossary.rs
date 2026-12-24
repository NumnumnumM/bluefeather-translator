//! Local terminology glossary and zero-regex literal protection (inline code,
//! CLI commands, URLs, file paths, snake_case identifiers, and --flags).

use crate::core::languages::is_cjk;
use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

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
        let mut chosen_idx: HashMap<String, usize> = HashMap::with_capacity(self.entries.len());
        let mut chosen: Vec<(usize, &GlossaryEntry)> = Vec::with_capacity(self.entries.len());
        for (idx, entry) in self.entries.iter().enumerate() {
            let key = entry.source.to_lowercase();
            if entry.target == target {
                if let Some(&slot) = chosen_idx.get(&key) {
                    chosen[slot] = (idx, entry);
                } else {
                    chosen_idx.insert(key, chosen.len());
                    chosen.push((idx, entry));
                }
            } else if entry.target.is_empty() && !chosen_idx.contains_key(&key) {
                chosen_idx.insert(key, chosen.len());
                chosen.push((idx, entry));
            }
        }
        chosen.sort_by_key(|&(idx, a)| (std::cmp::Reverse(a.source.chars().count()), idx));
        chosen.into_iter().map(|(_, e)| e).collect()
    }

    /// Return a lazily-cached precompiled Aho-Corasick automaton for `(self, target)`.
    pub fn compiled(&self, target: &str) -> Arc<CompiledGlossary> {
        if self.entries.is_empty() {
            return CompiledGlossary::empty_arc(target, self.protect_literals);
        }
        let fp = glossary_fingerprint(self, target);
        let cache = compiled_glossary_cache();
        if let Ok(mut guard) = cache.lock() {
            if let Some(pos) = guard.iter().position(|(h, t, p, c)| {
                *h == fp
                    && *p == self.protect_literals
                    && t == target
                    && c.source_count == self.entries.len()
            }) {
                let item = guard.remove(pos);
                let arc = Arc::clone(&item.3);
                guard.push(item);
                return arc;
            }
        }
        let compiled = Arc::new(CompiledGlossary::compile(self, target));
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 16 {
                guard.remove(0);
            }
            guard.push((
                fp,
                target.to_string(),
                self.protect_literals,
                Arc::clone(&compiled),
            ));
        }
        compiled
    }
}

#[derive(Debug, Clone)]
struct CompiledPattern {
    source: String,
    lower_bytes: Vec<u8>,
    translation: String,
    check_left: bool,
    check_right: bool,
}

#[derive(Debug, Clone, Copy)]
struct AcNode {
    edges_start: u32,
    edges_len: u16,
    term_pat: u16,
    fail: u32,
    dict_link: u32,
}

/// Zero-dependency precompiled Aho-Corasick glossary automaton for single-pass O(N) matching.
#[derive(Debug, Clone)]
pub struct CompiledGlossary {
    pub protect_literals: bool,
    source_count: usize,
    has_unicode_cased_terms: bool,
    patterns: Vec<CompiledPattern>,
    root_goto: Box<[u32; 256]>,
    nodes: Vec<AcNode>,
    edges: Vec<(u8, u32)>,
}

type CompiledCacheEntry = (u64, String, bool, Arc<CompiledGlossary>);

fn compiled_glossary_cache() -> &'static Mutex<Vec<CompiledCacheEntry>> {
    static CACHE: OnceLock<Mutex<Vec<CompiledCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::with_capacity(16)))
}

fn glossary_fingerprint(glossary: &Glossary, target: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    mix(&[u8::from(glossary.protect_literals)]);
    mix(target.as_bytes());
    for e in &glossary.entries {
        mix(e.source.as_bytes());
        mix(e.translation.as_bytes());
        mix(e.target.as_bytes());
    }
    h
}

#[inline]
fn find_ac_edge(nodes: &[AcNode], edges: &[(u8, u32)], state: u32, ch: u8) -> Option<u32> {
    let node = &nodes[state as usize];
    let start = node.edges_start as usize;
    let slice = &edges[start..start + node.edges_len as usize];
    if slice.len() <= 6 {
        for &(b, nxt) in slice {
            if b == ch {
                return Some(nxt);
            }
        }
        None
    } else {
        slice
            .binary_search_by_key(&ch, |&(b, _)| b)
            .ok()
            .map(|idx| slice[idx].1)
    }
}

impl CompiledGlossary {
    fn empty_arc(_target: &str, protect_literals: bool) -> Arc<Self> {
        static EMPTY_PROTECT: OnceLock<Arc<CompiledGlossary>> = OnceLock::new();
        static EMPTY_PLAIN: OnceLock<Arc<CompiledGlossary>> = OnceLock::new();
        let make = |p: bool| {
            Arc::new(Self {
                protect_literals: p,
                source_count: 0,
                has_unicode_cased_terms: false,
                patterns: Vec::new(),
                root_goto: Box::new([0u32; 256]),
                nodes: vec![AcNode {
                    edges_start: 0,
                    edges_len: 0,
                    term_pat: u16::MAX,
                    fail: 0,
                    dict_link: 0,
                }],
                edges: Vec::new(),
            })
        };
        if protect_literals {
            Arc::clone(EMPTY_PROTECT.get_or_init(|| make(true)))
        } else {
            Arc::clone(EMPTY_PLAIN.get_or_init(|| make(false)))
        }
    }

    pub fn compile(glossary: &Glossary, target: &str) -> Self {
        let active = glossary.active_entries(target);
        let mut patterns = Vec::with_capacity(active.len());
        let mut has_unicode_cased_terms = false;

        for entry in active {
            if entry.source.is_empty() {
                continue;
            }
            let lower = entry.source.to_lowercase();
            if lower.len() != entry.source.len()
                || entry
                    .source
                    .chars()
                    .any(|c| !c.is_ascii() && (c.is_uppercase() || c.is_lowercase()))
            {
                has_unicode_cased_terms = true;
            }
            let first = entry.source.as_bytes()[0];
            let last = *entry.source.as_bytes().last().unwrap();
            patterns.push(CompiledPattern {
                source: entry.source.clone(),
                lower_bytes: lower.into_bytes(),
                translation: entry.translation.clone(),
                check_left: first.is_ascii() && is_ascii_word(first),
                check_right: last.is_ascii() && is_ascii_word(last),
            });
        }

        let mut temp_edges: Vec<Vec<(u8, u32)>> = vec![Vec::new()];
        let mut term_pats: Vec<u16> = vec![u16::MAX];

        for (pat_id, pat) in patterns.iter().enumerate() {
            let mut cur = 0usize;
            for &b in &pat.lower_bytes {
                if let Some(&(_, nxt)) = temp_edges[cur].iter().find(|&&(eb, _)| eb == b) {
                    cur = nxt as usize;
                } else {
                    let nxt = temp_edges.len() as u32;
                    temp_edges[cur].push((b, nxt));
                    temp_edges.push(Vec::new());
                    term_pats.push(u16::MAX);
                    cur = nxt as usize;
                }
            }
            term_pats[cur] = pat_id as u16;
        }

        let mut root_goto = Box::new([0u32; 256]);
        for &(b, nxt) in &temp_edges[0] {
            root_goto[b as usize] = nxt;
        }

        let total_edges: usize = temp_edges.iter().map(Vec::len).sum();
        let mut edges = Vec::with_capacity(total_edges);
        let mut nodes = Vec::with_capacity(temp_edges.len());
        for (s, mut state_edges) in temp_edges.into_iter().enumerate() {
            state_edges.sort_unstable_by_key(|&(b, _)| b);
            let start = edges.len() as u32;
            let len = state_edges.len() as u16;
            edges.extend_from_slice(&state_edges);
            nodes.push(AcNode {
                edges_start: start,
                edges_len: len,
                term_pat: term_pats[s],
                fail: 0,
                dict_link: 0,
            });
        }

        let mut queue = VecDeque::new();
        let root_start = nodes[0].edges_start as usize;
        let root_end = root_start + nodes[0].edges_len as usize;
        for &(_, child) in &edges[root_start..root_end] {
            queue.push_back(child);
        }
        while let Some(u) = queue.pop_front() {
            let u_start = nodes[u as usize].edges_start as usize;
            let u_end = u_start + nodes[u as usize].edges_len as usize;
            let u_fail = nodes[u as usize].fail;
            for i in u_start..u_end {
                let (ch, v) = edges[i];
                let mut f = u_fail;
                let fail_target = loop {
                    if f == 0 {
                        break root_goto[ch as usize];
                    }
                    if let Some(nxt) = find_ac_edge(&nodes, &edges, f, ch) {
                        break nxt;
                    }
                    f = nodes[f as usize].fail;
                };
                let dict_link = if nodes[fail_target as usize].term_pat != u16::MAX {
                    fail_target
                } else {
                    nodes[fail_target as usize].dict_link
                };
                nodes[v as usize].fail = fail_target;
                nodes[v as usize].dict_link = dict_link;
                queue.push_back(v);
            }
        }

        Self {
            protect_literals: glossary.protect_literals,
            source_count: glossary.entries.len(),
            has_unicode_cased_terms,
            patterns,
            root_goto,
            nodes,
            edges,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    #[inline]
    fn step(&self, mut state: u32, lb: u8) -> u32 {
        loop {
            if state == 0 {
                return self.root_goto[lb as usize];
            }
            if let Some(nxt) = find_ac_edge(&self.nodes, &self.edges, state, lb) {
                return nxt;
            }
            state = self.nodes[state as usize].fail;
        }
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

#[inline]
fn is_known_file_ext(ext: &str) -> bool {
    if ext.is_empty() || ext.len() > 16 || !ext.is_ascii() {
        return false;
    }
    let mut buf = [0u8; 16];
    for (dst, &src) in buf.iter_mut().zip(ext.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..ext.len()]).unwrap_or("");
    FILE_EXTS.binary_search(&lower).is_ok()
}

#[inline]
fn is_cli_stopword(token: &str) -> bool {
    if token.is_empty() || token.len() > 8 || !token.is_ascii() {
        return false;
    }
    let mut buf = [0u8; 8];
    for (dst, &src) in buf.iter_mut().zip(token.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..token.len()]).unwrap_or("");
    CLI_STOPWORDS.binary_search(&lower).is_ok()
}

#[inline]
fn contains_ascii_icase(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if h.len() < n.len() {
        return false;
    }
    let first_lo = n[0].to_ascii_lowercase();
    let first_hi = n[0].to_ascii_uppercase();
    for i in 0..=(h.len() - n.len()) {
        let b = h[i];
        if (b == first_lo || b == first_hi) && h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return true;
        }
    }
    false
}

/// Returns `true` if `text` contains any of the 3 Unicode UTF-8 sequences whose lowercase
/// expansion produces an ASCII byte or changes UTF-8 byte length (`İ` C4 B0, `ſ` C5 BF, `K` E2 84 AA).
#[inline]
fn has_exotic_ascii_casefold(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        let b = bytes[i];
        if (b == 0xC4 && bytes[i + 1] == 0xB0)
            || (b == 0xC5 && bytes[i + 1] == 0xBF)
            || (b == 0xE2 && i + 2 < bytes.len() && bytes[i + 1] == 0x84 && bytes[i + 2] == 0xAA)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Char-by-char fallback when Unicode case-folding alters UTF-8 byte length (e.g. `İ` -> `i\u{307}`).
fn find_term_matches_char_fallback(
    text: &str,
    term: &str,
    text_ci_cache: &mut Option<Vec<(usize, char)>>,
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if term.is_empty() {
        return out;
    }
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
    out
}

// 256-byte first-byte dispatch table for single-pass literal scanning.
const DISP_ASS: u8 = 1 << 0;  // 0xE2 ('⟦' = E2 9F A6)
const DISP_CODE: u8 = 1 << 1; // '`'
const DISP_MATH: u8 = 1 << 2; // '$', '\\'
const DISP_NL: u8 = 1 << 3;   // '\n'
const DISP_CMD: u8 = 1 << 4;  // 'd', 'g', 'n', 'p', 'u'
const DISP_TOK: u8 = 1 << 5;  // [0-9A-Za-z_.-]

const DISPATCH_TABLE: [u8; 256] = {
    let mut table = [0u8; 256];
    table[0xE2] |= DISP_ASS;
    table[b'`' as usize] |= DISP_CODE;
    table[b'$' as usize] |= DISP_MATH;
    table[b'\\' as usize] |= DISP_MATH;
    table[b'\n' as usize] |= DISP_NL;
    table[b'd' as usize] |= DISP_CMD;
    table[b'g' as usize] |= DISP_CMD;
    table[b'n' as usize] |= DISP_CMD;
    table[b'p' as usize] |= DISP_CMD;
    table[b'u' as usize] |= DISP_CMD;

    let mut b = b'0';
    while b <= b'9' {
        table[b as usize] |= DISP_TOK;
        b += 1;
    }
    let mut b = b'A';
    while b <= b'Z' {
        table[b as usize] |= DISP_TOK;
        b += 1;
    }
    let mut b = b'a';
    while b <= b'z' {
        table[b as usize] |= DISP_TOK;
        b += 1;
    }
    table[b'_' as usize] |= DISP_TOK;
    table[b'-' as usize] |= DISP_TOK;
    table[b'.' as usize] |= DISP_TOK;
    table
};

#[inline]
fn try_match_ass_at(text: &str, i: usize) -> (Option<usize>, usize) {
    const OPEN: &str = "⟦ASS";
    if !text.as_bytes()[i..].starts_with(OPEN.as_bytes()) {
        return (None, i + 1);
    }
    let digits_start = i + OPEN.len();
    let rest = &text[digits_start..];
    if let Some(close_rel) = rest.find('⟧') {
        let digits = &rest[..close_rel];
        if !digits.is_empty()
            && digits.len() <= 3
            && !digits.starts_with('0')
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            let end = digits_start + close_rel + '⟧'.len_utf8();
            return (Some(end), end);
        }
    }
    (None, digits_start)
}

#[inline]
fn try_match_inline_code_at(
    bytes: &[u8],
    i: usize,
    line_eol: &mut usize,
    unclosed_ticks_mask: &mut u32,
) -> (Option<usize>, usize) {
    if i > 0 && bytes[i - 1] == b'`' {
        return (None, i + 1);
    }
    if i >= *line_eol {
        *unclosed_ticks_mask = 0;
    }
    let mut cur = i;
    let mut ticks = 0usize;
    while cur < bytes.len() && bytes[cur] == b'`' {
        ticks += 1;
        cur += 1;
    }
    if ticks < 32 && (*unclosed_ticks_mask & (1u32 << ticks)) != 0 && cur <= *line_eol {
        return (None, cur);
    }
    let content_start = cur;
    let mut j = cur;
    let mut found = None;
    while j < bytes.len() && bytes[j] != b'\r' && bytes[j] != b'\n' {
        if bytes[j] == b'`' {
            let close_start = j;
            let mut close_ticks = 0usize;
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
        (Some(end), end)
    } else {
        if ticks < 32 {
            *line_eol = j;
            *unclosed_ticks_mask |= 1u32 << ticks;
        }
        (None, cur)
    }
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

#[inline]
fn try_match_latex_math_at(text: &str, i: usize) -> (Option<usize>, usize) {
    let bytes = text.as_bytes();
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
        return match found {
            Some(end) => (Some(end), end),
            None => (None, i + 2),
        };
    }
    // 2. Display math: \[...\]
    if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
        let content_start = i + 2;
        if let Some(rel) = text[content_start..].find("\\]") {
            let end = content_start + rel + 2;
            if !text[content_start..content_start + rel].trim().is_empty() {
                return (Some(end), end);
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
                return (Some(end), end);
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
            return (Some(end), end);
        }
    }
    (None, i + 1)
}

/// Scan LaTeX mathematical expressions (`$$...$$`, `\[...\]`, `\(...\)`, and unambiguous
/// inline `$...$`) so translation engines preserve formulas untouched.
#[cfg(test)]
fn scan_latex_math(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' || bytes[i] == b'\\' {
            let (matched, next_i) = try_match_latex_math_at(text, i);
            if let Some(end) = matched {
                out.push((i, end));
            }
            i = next_i;
        } else {
            i += 1;
        }
    }
    out
}

#[inline]
fn try_match_shell_line_at(bytes: &[u8], line_start: usize) -> Option<usize> {
    let mut i = line_start;
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'$' {
        i += 1;
        let sp = i;
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        if i > sp && i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            let mut eol = i;
            while eol < bytes.len() && bytes[eol] != b'\n' {
                eol += 1;
            }
            if eol > line_start && bytes[eol - 1] == b'\r' {
                eol -= 1;
            }
            if eol > line_start {
                return Some(eol);
            }
        }
    }
    None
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
    if is_cli_stopword(token) {
        return None;
    }
    Some(i)
}

#[inline]
fn try_match_command_at(text: &str, i: usize) -> Option<usize> {
    if is_token_prev_blocked(text, i) {
        return None;
    }
    let b = text.as_bytes();
    let rest = &text[i..];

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
}

#[inline]
fn try_match_token_at(text: &str, i: usize) -> Option<usize> {
    if is_token_prev_blocked(text, i) {
        return None;
    }
    let b = text.as_bytes();
    let rest = &text[i..];
    let raw_end = (|| -> Option<usize> {
        // 1. URLs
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
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'-') {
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
            let candidate =
                text[i..j].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
            let cand_end = i + candidate.len();
            if let Some(dot) = candidate.rfind('.') {
                let ext = &candidate[dot + 1..];
                if is_known_file_ext(ext) && dot > 0 && !is_token_next_blocked(text, cand_end) {
                    let base_start = candidate[..dot].rfind(['/', '\\']).map_or(0, |p| p + 1);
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
    })()?;

    let trimmed = text[i..raw_end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
    let end = i + trimmed.len();
    (end > i).then_some(end)
}

#[allow(clippy::large_enum_variant)]
enum BitsetStorage {
    Stack([u64; 64], usize),
    Heap(Vec<u64>, usize),
}

impl BitsetStorage {
    fn new(byte_len: usize) -> Self {
        let words = byte_len.div_ceil(64);
        if words <= 64 {
            Self::Stack([0u64; 64], byte_len)
        } else {
            Self::Heap(vec![0u64; words], byte_len)
        }
    }

    fn words_and_len(&mut self) -> (&mut [u64], usize) {
        match self {
            Self::Stack(arr, len) => (&mut arr[..], *len),
            Self::Heap(vec, len) => (vec.as_mut_slice(), *len),
        }
    }

    fn try_occupy(&mut self, start: usize, end: usize) -> bool {
        let (words, total_len) = self.words_and_len();
        if start >= end || end > total_len {
            return false;
        }
        let w_start = start >> 6;
        let w_end = (end - 1) >> 6;
        let b_start = start & 63;
        let b_end = (end - 1) & 63;

        if w_start == w_end {
            let mask = ((!0u64) << b_start) & ((!0u64) >> (63 - b_end));
            if (words[w_start] & mask) != 0 {
                return false;
            }
            words[w_start] |= mask;
            return true;
        }

        let first_mask = (!0u64) << b_start;
        let last_mask = (!0u64) >> (63 - b_end);
        if (words[w_start] & first_mask) != 0 || (words[w_end] & last_mask) != 0 {
            return false;
        }
        for &w in &words[(w_start + 1)..w_end] {
            if w != 0 {
                return false;
            }
        }
        words[w_start] |= first_mask;
        for w in &mut words[(w_start + 1)..w_end] {
            *w = !0u64;
        }
        words[w_end] |= last_mask;
        true
    }
}

struct CandidateHit {
    tier: u8,
    pat_id: u16,
    start: usize,
    end: usize,
}

fn select_ranges_compiled(
    text: &str,
    compiled: Option<&CompiledGlossary>,
    include_translations: bool,
) -> Vec<(usize, usize, String)> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return Vec::new();
    }

    let protect = compiled.is_some_and(|c| c.protect_literals);
    let has_terms = compiled.is_some_and(|c| !c.patterns.is_empty());

    if !protect && !has_terms && !text.contains("⟦ASS") {
        return Vec::new();
    }

    let mut hits: Vec<CandidateHit> = Vec::new();

    // Determine whether single-pass byte AC suffices or Unicode case-folding buffer is needed.
    let mut unicode_lower_buf: Option<String> = None;
    let mut use_char_fallback = false;
    if let Some(comp) = compiled.filter(|c| !c.patterns.is_empty()) {
        if !text.is_ascii()
            && (comp.has_unicode_cased_terms || has_exotic_ascii_casefold(bytes))
        {
            let lowered = text.to_lowercase();
            if lowered.len() == text.len() {
                unicode_lower_buf = Some(lowered);
            } else {
                use_char_fallback = true;
            }
        }
    }

    // Single-pass 256-byte dispatch + Aho-Corasick byte stream
    let mut cursor_ass = 0usize;
    let mut cursor_code = 0usize;
    let mut cursor_math = 0usize;
    let mut cursor_cmd = 0usize;
    let mut cursor_tok = 0usize;
    let mut code_line_eol = 0usize;
    let mut unclosed_ticks_mask = 0u32;

    if protect {
        if let Some(end) = try_match_shell_line_at(bytes, 0) {
            hits.push(CandidateHit {
                tier: 3,
                pat_id: 0,
                start: 0,
                end,
            });
        }
    }

    let run_byte_ac = has_terms && !use_char_fallback;
    let mut ac_state = 0u32;
    let mut last_match_end: Vec<usize> = if let Some(comp) = compiled.filter(|_| run_byte_ac) {
        vec![0usize; comp.patterns.len()]
    } else {
        Vec::new()
    };
    let ac_input = unicode_lower_buf.as_deref().map_or(bytes, str::as_bytes);
    let active_mask = if protect {
        DISP_ASS | DISP_CODE | DISP_MATH | DISP_NL | DISP_CMD | DISP_TOK
    } else {
        DISP_ASS
    };

    for i in 0..bytes.len() {
        let b = bytes[i];
        let flags = DISPATCH_TABLE[b as usize] & active_mask;

        if flags != 0 {
            if (flags & DISP_ASS) != 0 && i >= cursor_ass {
                let (matched, next_c) = try_match_ass_at(text, i);
                if let Some(end) = matched {
                    hits.push(CandidateHit {
                        tier: 0,
                        pat_id: 0,
                        start: i,
                        end,
                    });
                }
                cursor_ass = next_c;
            }
            if protect {
                if (flags & DISP_CODE) != 0 && i >= cursor_code {
                    let (matched, next_c) = try_match_inline_code_at(
                        bytes,
                        i,
                        &mut code_line_eol,
                        &mut unclosed_ticks_mask,
                    );
                    if let Some(end) = matched {
                        hits.push(CandidateHit {
                            tier: 1,
                            pat_id: 0,
                            start: i,
                            end,
                        });
                    }
                    cursor_code = next_c;
                }
                if (flags & DISP_MATH) != 0 && i >= cursor_math {
                    let (matched, next_c) = try_match_latex_math_at(text, i);
                    if let Some(end) = matched {
                        hits.push(CandidateHit {
                            tier: 2,
                            pat_id: 0,
                            start: i,
                            end,
                        });
                    }
                    cursor_math = next_c;
                }
                if (flags & DISP_NL) != 0 && i + 1 < bytes.len() {
                    if let Some(end) = try_match_shell_line_at(bytes, i + 1) {
                        hits.push(CandidateHit {
                            tier: 3,
                            pat_id: 0,
                            start: i + 1,
                            end,
                        });
                    }
                }
                if (flags & DISP_CMD) != 0 && i >= cursor_cmd {
                    if let Some(end) = try_match_command_at(text, i) {
                        hits.push(CandidateHit {
                            tier: 5,
                            pat_id: 0,
                            start: i,
                            end,
                        });
                        cursor_cmd = end;
                    }
                }
                if (flags & DISP_TOK) != 0 && i >= cursor_tok {
                    if let Some(end) = try_match_token_at(text, i) {
                        hits.push(CandidateHit {
                            tier: 6,
                            pat_id: 0,
                            start: i,
                            end,
                        });
                        cursor_tok = end;
                    }
                }
            }
        }

        if run_byte_ac {
            let comp = compiled.unwrap();
            let lb = ac_input[i].to_ascii_lowercase();
            ac_state = comp.step(ac_state, lb);
            if ac_state != 0 {
                let node = &comp.nodes[ac_state as usize];
                let mut m_state = if node.term_pat != u16::MAX {
                    ac_state
                } else {
                    node.dict_link
                };
                let end = i + 1;
                while m_state != 0 {
                    let pat_id = comp.nodes[m_state as usize].term_pat as usize;
                    let pat = &comp.patterns[pat_id];
                    let start = end - pat.lower_bytes.len();
                    let valid_bounds = text.is_char_boundary(start) && text.is_char_boundary(end);
                    let left_ok =
                        !pat.check_left || start == 0 || !is_ascii_word(bytes[start - 1]);
                    let right_ok =
                        !pat.check_right || end == bytes.len() || !is_ascii_word(bytes[end]);
                    if valid_bounds && left_ok && right_ok && start >= last_match_end[pat_id] {
                        last_match_end[pat_id] = end;
                        hits.push(CandidateHit {
                            tier: 4,
                            pat_id: pat_id as u16,
                            start,
                            end,
                        });
                    }
                    m_state = comp.nodes[m_state as usize].dict_link;
                }
            }
        }
    }

    if use_char_fallback {
        let comp = compiled.unwrap();
        let mut text_ci_cache: Option<Vec<(usize, char)>> = None;
        for (pat_id, pat) in comp.patterns.iter().enumerate() {
            for (s, e) in find_term_matches_char_fallback(text, &pat.source, &mut text_ci_cache) {
                hits.push(CandidateHit {
                    tier: 4,
                    pat_id: pat_id as u16,
                    start: s,
                    end: e,
                });
            }
        }
    }

    if hits.is_empty() {
        return Vec::new();
    }

    hits.sort_unstable_by_key(|h| (h.tier, h.pat_id, h.start));

    let mut occupied = BitsetStorage::new(bytes.len());
    let mut ranges: Vec<(usize, usize, String)> = Vec::with_capacity(hits.len());
    for h in hits {
        if occupied.try_occupy(h.start, h.end) {
            if h.tier == 4 {
                let pat = &compiled.unwrap().patterns[h.pat_id as usize];
                if include_translations || pat.translation.is_empty() {
                    ranges.push((h.start, h.end, pat.translation.clone()));
                }
            } else {
                ranges.push((h.start, h.end, String::new()));
            }
        }
    }
    ranges.sort_unstable_by_key(|r| r.0);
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

    #[inline]
    fn lookup_marker_index(&self, digits: &str, token: &str) -> Option<(usize, &Literal)> {
        if digits.is_empty() || digits.len() > 5 || digits.starts_with('0') {
            return None;
        }
        let mut n = 0usize;
        for &b in digits.as_bytes() {
            if !b.is_ascii_digit() {
                return None;
            }
            n = n.saturating_mul(10).saturating_add((b - b'0') as usize);
        }
        let idx = n.checked_sub(1)?;
        let lit = self.literals.get(idx)?;
        if lit.marker == token {
            Some((idx, lit))
        } else {
            self.literals
                .iter()
                .enumerate()
                .find(|(_, l)| l.marker == token)
        }
    }

    pub fn restore(&self, translated: &RichText) -> Option<RichText> {
        if self.literals.is_empty() {
            return Some(translated.clone());
        }
        let mut parts: Vec<RichText> = Vec::with_capacity(self.literals.len() * 2 + 1);
        let mut seen_bits: u64 = 0;
        let mut seen_vec: Vec<bool> = if self.literals.len() > 64 {
            vec![false; self.literals.len()]
        } else {
            Vec::new()
        };
        let mut seen_count = 0usize;
        let mut end = 0usize;
        let mut previous: Option<&Literal> = None;

        let text = &translated.text;
        let mut search = 0usize;
        while let Some(rel) = text[search..].find('⟦') {
            let m_start = search + rel;
            let after_open = &text[m_start + '⟦'.len_utf8()..];
            let Some(rest) = after_open.strip_prefix(&self.prefix) else {
                search = m_start + '⟦'.len_utf8();
                continue;
            };
            let close_rel = rest.find('⟧')?;
            let digits = &rest[..close_rel];
            let m_end = m_start + '⟦'.len_utf8() + self.prefix.len() + close_rel + '⟧'.len_utf8();
            let token = &text[m_start..m_end];
            let (idx, lit) = self.lookup_marker_index(digits, token)?;
            if idx < 64 {
                let bit = 1u64 << idx;
                if (seen_bits & bit) != 0 {
                    return None;
                }
                seen_bits |= bit;
            } else {
                if seen_vec[idx] {
                    return None;
                }
                seen_vec[idx] = true;
            }
            seen_count += 1;

            let before = translated.slice_bytes(end, m_start);
            if contains_ascii_icase(&before.text, &self.prefix) {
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
        if seen_count != self.literals.len() || contains_ascii_icase(&tail.text, &self.prefix) {
            return None;
        }
        parts.push(compact_term_spaces(&tail, previous, None));
        Some(RichText::join(&parts))
    }

    /// Incrementally restore closed `⟦{prefix}N⟧` placeholders in a streaming partial
    /// translation via direct O(1) integer index lookup (zero per-frame `HashMap` allocation),
    /// while hiding any incomplete trailing `⟦...` prefix so raw markers never flicker.
    pub fn restore_streaming_partial(&self, partial: &RichText) -> RichText {
        if self.literals.is_empty() || partial.text.is_empty() {
            return partial.clone();
        }
        let text = &partial.text;

        let mut parts: Vec<RichText> = Vec::new();
        let mut end = 0usize;
        let mut search = 0usize;
        let mut previous: Option<&Literal> = None;

        while let Some(rel) = text[search..].find('⟦') {
            let m_start = search + rel;
            let after_open = &text[m_start + '⟦'.len_utf8()..];
            let Some(rest) = after_open.strip_prefix(&self.prefix) else {
                // Either an incomplete trailing `⟦` / `⟦BF` prefix (handled after loop) or unrelated `⟦`
                if !after_open.contains('⟧')
                    && after_open.len() <= self.prefix.len()
                    && self.prefix.starts_with(after_open)
                {
                    break;
                }
                search = m_start + '⟦'.len_utf8();
                continue;
            };
            let Some(close_rel) = rest.find('⟧') else {
                // Unclosed `⟦{prefix}...` near the end of stream -> stop scanning and hide below
                break;
            };
            let digits = &rest[..close_rel];
            let m_end = m_start + '⟦'.len_utf8() + self.prefix.len() + close_rel + '⟧'.len_utf8();
            let token = &text[m_start..m_end];
            if let Some((_, lit)) = self.lookup_marker_index(digits, token) {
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

        if parts.is_empty() && end == 0 && tail_end == text.len() {
            return partial.clone();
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
    let compiled = glossary.map(|g| g.compiled(target));
    protect_literals_compiled_with_prefix(
        content,
        compiled.as_deref(),
        include_translations,
        base_prefix,
    )
}

/// Fast batch-friendly literal protection using a precompiled [`CompiledGlossary`] automaton
/// so 1,000-cue subtitle/document batches compile the 300-entry glossary at most once.
pub fn protect_literals_compiled_with_prefix(
    content: &RichText,
    compiled: Option<&CompiledGlossary>,
    include_translations: bool,
    base_prefix: &str,
) -> ProtectedText {
    let ranges = select_ranges_compiled(&content.text, compiled, include_translations);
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
    while contains_ascii_icase(&content.text, &prefix) {
        if prefix.ends_with('_') {
            prefix.insert(prefix.len() - 1, 'X');
        } else {
            prefix.push('X');
        }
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

    fn ref_reserve(
        occupied: &mut [bool],
        ranges: &mut Vec<(usize, usize, String)>,
        start: usize,
        end: usize,
        tr: Option<String>,
    ) {
        if start < end && end <= occupied.len() && !occupied[start..end].iter().any(|&x| x) {
            if let Some(t) = tr {
                ranges.push((start, end, t));
            }
            for slot in &mut occupied[start..end] {
                *slot = true;
            }
        }
    }

    fn ref_select_ranges_7pass(
        text: &str,
        glossary: Option<&Glossary>,
        target: &str,
        include_translations: bool,
    ) -> Vec<(usize, usize, String)> {
        let lower_text = text.to_lowercase();
        let bytes = text.as_bytes();
        let mut ranges = Vec::new();
        let mut occupied = vec![false; text.len()];

        // 0. ASS
        let mut i = 0;
        while i < bytes.len() {
            let (m, nxt) = try_match_ass_at(text, i);
            if let Some(e) = m {
                ref_reserve(&mut occupied, &mut ranges, i, e, Some(String::new()));
            }
            i = nxt;
        }

        let protect = glossary.is_some_and(|g| g.protect_literals);
        if protect {
            // 1. Inline code
            let mut ci = 0;
            let mut eol = 0;
            let mut mask = 0;
            while ci < bytes.len() {
                if bytes[ci] == b'`' {
                    let (m, nxt) = try_match_inline_code_at(bytes, ci, &mut eol, &mut mask);
                    if let Some(e) = m {
                        ref_reserve(&mut occupied, &mut ranges, ci, e, Some(String::new()));
                    }
                    ci = nxt;
                } else {
                    ci += 1;
                }
            }
            // 2. Latex math
            for (s, e) in scan_latex_math(text) {
                ref_reserve(&mut occupied, &mut ranges, s, e, Some(String::new()));
            }
            // 3. Shell commands
            let mut line_start = 0;
            for raw in text.split('\n') {
                let line = raw.strip_suffix('\r').unwrap_or(raw);
                if try_match_shell_line_at(bytes, line_start).is_some() {
                    ref_reserve(
                        &mut occupied,
                        &mut ranges,
                        line_start,
                        line_start + line.len(),
                        Some(String::new()),
                    );
                }
                line_start += raw.len() + 1;
            }
        }

        // 4. Glossary terms
        if let Some(g) = glossary {
            let mut ci_cache = None;
            for entry in g.active_entries(target) {
                let lower_term = entry.source.to_lowercase();
                let hits = if lower_text.len() != text.len() {
                    find_term_matches_char_fallback(text, &entry.source, &mut ci_cache)
                } else {
                    let mut v = Vec::new();
                    let tf = entry.source.as_bytes()[0];
                    let tl = *entry.source.as_bytes().last().unwrap();
                    let cl = tf.is_ascii() && is_ascii_word(tf);
                    let cr = tl.is_ascii() && is_ascii_word(tl);
                    let mut from = 0;
                    while let Some(rel) = lower_text[from..].find(&lower_term) {
                        let s = from + rel;
                        let e = s + lower_term.len();
                        let vb = text.is_char_boundary(s) && text.is_char_boundary(e);
                        let lo = !cl || s == 0 || !is_ascii_word(bytes[s - 1]);
                        let ro = !cr || e == text.len() || !is_ascii_word(bytes[e]);
                        if vb && lo && ro {
                            v.push((s, e));
                            from = e;
                        } else {
                            from = s + 1;
                            while from < lower_text.len() && !lower_text.is_char_boundary(from) {
                                from += 1;
                            }
                        }
                    }
                    v
                };
                for (s, e) in hits {
                    if include_translations || entry.translation.is_empty() {
                        ref_reserve(
                            &mut occupied,
                            &mut ranges,
                            s,
                            e,
                            Some(entry.translation.clone()),
                        );
                    } else {
                        ref_reserve(&mut occupied, &mut ranges, s, e, None);
                    }
                }
            }
        }

        if protect {
            // 5. Commands
            let mut ci = 0;
            while ci < bytes.len() {
                if text.is_char_boundary(ci) && bytes[ci].is_ascii_alphabetic() {
                    if let Some(e) = try_match_command_at(text, ci) {
                        ref_reserve(&mut occupied, &mut ranges, ci, e, Some(String::new()));
                        ci = e;
                        continue;
                    }
                }
                ci += 1;
            }
            // 6. Tokens
            let mut ti = 0;
            while ti < bytes.len() {
                if text.is_char_boundary(ti) {
                    if let Some(e) = try_match_token_at(text, ti) {
                        ref_reserve(&mut occupied, &mut ranges, ti, e, Some(String::new()));
                        ti = e;
                        continue;
                    }
                }
                ti += 1;
            }
        }
        ranges.sort_by_key(|r| r.0);
        ranges
    }

    #[test]
    fn aho_corasick_300_entries_byte_identical_regression_and_o1_streaming_restore() {
        assert!(FILE_EXTS.windows(2).all(|w| w[0] < w[1]), "FILE_EXTS must stay sorted");
        assert!(
            CLI_STOPWORDS.windows(2).all(|w| w[0] < w[1]),
            "CLI_STOPWORDS must stay sorted"
        );

        let mut entries = vec![
            GlossaryEntry {
                source: "Rust".into(),
                translation: "Rust语言".into(),
                target: "zh".into(),
            },
            GlossaryEntry {
                source: "Rust compiler".into(),
                translation: "Rust编译器".into(),
                target: "zh".into(),
            },
            GlossaryEntry {
                source: "Bluefeather".into(),
                translation: "蓝羽".into(),
                target: String::new(),
            },
            GlossaryEntry {
                source: "Bluefeather Translator".into(),
                translation: "蓝羽翻译器".into(),
                target: "zh".into(),
            },
            GlossaryEntry {
                source: "人工智能".into(),
                translation: "AI".into(),
                target: "en".into(),
            },
            GlossaryEntry {
                source: "智能模型".into(),
                translation: "SmartModel".into(),
                target: "en".into(),
            },
            GlossaryEntry {
                source: "TensorCore".into(),
                translation: String::new(), // keep untranslated literal
                target: String::new(),
            },
            GlossaryEntry {
                source: "Übersetzung".into(),
                translation: "翻译".into(),
                target: "zh".into(),
            },
        ];
        let mut idx = 0usize;
        while entries.len() < MAX_ENTRIES {
            entries.push(GlossaryEntry {
                source: format!("TechTerm{idx}"),
                translation: format!("术语{idx}"),
                target: if idx.is_multiple_of(3) {
                    "zh".into()
                } else {
                    String::new()
                },
            });
            idx += 1;
        }
        assert_eq!(entries.len(), MAX_ENTRIES);

        let glos_protect = Glossary {
            entries: entries.clone(),
            protect_literals: true,
        };
        let glos_no_protect = Glossary {
            entries,
            protect_literals: false,
        };

        // Lazy compilation cache returns exact same Arc on repeated lookups
        let arc1 = glos_protect.compiled("zh");
        let arc2 = glos_protect.compiled("zh");
        assert!(Arc::ptr_eq(&arc1, &arc2), "CompiledGlossary must hit lazy Arc cache");

        let corpus = [
            "⟦ASS1⟧Welcome to BLUEFEATHER TRANSLATOR and bluefeather! Rustic vs RUST vs rust compiler.",
            "Inline `$a + `b` + c$` code-over-math priority, plus $$E = mc^2$$ and \\(x_i + y_i\\).",
            "$ git checkout main\nRun python3.11 -m pytest --max-fail=2 on C:\\repo\\src\\main.rs or ../cfg/app.toml.",
            "Check https://bluefeather.app/docs.html, foo_bar_baz, TechTerm0, TECHTERM150, TechTerm299, TensorCore!",
            "人工智能模型与智能模型协同：ÜBERSETZUNG und übersetzung in BFTL1_ collision text ⟦ASS42⟧.",
            "Unclosed ``backticks ``on ``one `line should scan in O(N) with TechTerm42 and uv pip install numpy.",
        ];

        for target in ["zh", "en"] {
            for glos in [&glos_protect, &glos_no_protect] {
                let comp = glos.compiled(target);
                for include_tr in [true, false] {
                    for sample in corpus {
                        let expected = ref_select_ranges_7pass(sample, Some(glos), target, include_tr);
                        let actual = select_ranges_compiled(sample, Some(&comp), include_tr);
                        assert_eq!(
                            actual, expected,
                            "Aho-Corasick + 256B dispatch diverged for target={target}, protect={}, include_tr={include_tr}, sample={sample:?}",
                            glos.protect_literals
                        );
                    }
                }
            }
        }

        // Verify O(1) index-based streaming partial restoration hides partial markers & restores styles
        let styled_src = RichText::new(
            "Use Bluefeather and `cargo test` with TechTerm7.",
            vec![StyleSpan::new(4, 15, InlineStyle::BOLD)],
        );
        let prot = protect_literals_with_prefix(&styled_src, Some(&glos_protect), "zh", true, "BFTL2_");
        assert_eq!(prot.literals.len(), 3);
        let full_stream = "请使用 ⟦BFTL2_1⟧ 运行 ⟦BFTL2_2⟧ 并开启 ⟦BFTL2_3⟧。";
        let mut char_acc = String::new();
        for ch in full_stream.chars() {
            char_acc.push(ch);
            let partial = prot.restore_streaming_partial(&RichText::plain(&char_acc));
            assert!(
                !partial.text.contains("⟦BFTL"),
                "partial marker leaked during streaming at {char_acc:?} -> {:?}",
                partial.text
            );
        }
        let final_rt = prot
            .restore(&RichText::plain(full_stream))
            .expect("full restore must succeed");
        assert_eq!(final_rt.text, "请使用蓝羽运行 `cargo test` 并开启术语7。");
    }
}
