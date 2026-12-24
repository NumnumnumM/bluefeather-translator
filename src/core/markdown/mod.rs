//! Streaming-safe rich Markdown, LaTeX math prettier, and monospace table/code renderer
//! for regular translations.
//!
//! Converts common LLM translation Markdown (fenced code blocks, inline code, LaTeX math,
//! GFM pipe tables, ATX headings H1–H6, blockquotes, bullet/task/numbered lists, links,
//! bold, italic, strikethrough) into styled `RichText` while leaving plain prose,
//! currency (`$100`, `$50 to $80`), arithmetic (`2 * 3 * 4`), `snake_case`, and Python
//! dunder identifiers (`__init__`) completely untouched.

mod blocks;
mod inline;
mod latex_unicode;
pub(crate) mod math_scan;
mod tables;

pub use math_scan::LATEX_MATH_ENVS;

use self::blocks::{
    has_numbered_item_prefix, is_horizontal_rule, is_partial_fence_marker,
    is_streaming_dangling_line, parse_atx_heading, parse_blockquote, parse_bullet_item,
    parse_display_math_block, parse_numbered_item, parse_task_list_prefix,
    try_emit_unclosed_display_math,
};
use self::inline::{
    append_inline_markdown, has_streaming_dangling_syntax, line_has_inline_markdown,
    line_inline_feature_mask,
};
use self::latex_unicode::emit_display_math_block;
use self::math_scan::{
    count_char_run, find_backtick_close, find_unescaped_marker, is_fence_close,
    line_has_inline_math_or_html_table, match_inline_math_chars, parse_begin_math_env_prefix,
    parse_fence_open,
};
use self::tables::{emit_gfm_table, parse_gfm_table};
use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};
use std::borrow::Cow;

/// Single-pass document feature bitflags produced alongside incremental or full Markdown parsing.
///
/// Eliminates redundant full-document scans (`has_markdown_syntax`, `has_complex_formula_or_table`,
/// `has_rich_preview_content`) on every streaming UI tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DocFeatures(u8);

impl DocFeatures {
    pub const NONE: Self = Self(0);
    pub const HAS_MARKDOWN: Self = Self(1 << 0);
    pub const HAS_COMPLEX_FORMULA: Self = Self(1 << 1);
    pub const HAS_TABLE: Self = Self(1 << 2);
    pub const HAS_CODE_BLOCK: Self = Self(1 << 3);
    pub const HAS_RICH_PREVIEW: Self = Self(1 << 4);

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[inline]
    pub const fn has_markdown(self) -> bool {
        self.contains(Self::HAS_MARKDOWN)
    }

    #[inline]
    pub const fn has_complex_formula(self) -> bool {
        self.contains(Self::HAS_COMPLEX_FORMULA)
    }

    #[inline]
    pub const fn has_table(self) -> bool {
        self.contains(Self::HAS_TABLE)
    }

    #[inline]
    pub const fn has_code_block(self) -> bool {
        self.contains(Self::HAS_CODE_BLOCK)
    }

    #[inline]
    pub const fn has_complex_formula_or_table(self) -> bool {
        self.contains(Self::HAS_COMPLEX_FORMULA) || self.contains(Self::HAS_TABLE)
    }

    #[inline]
    pub const fn has_rich_preview(self) -> bool {
        self.contains(Self::HAS_RICH_PREVIEW)
            || self.contains(Self::HAS_COMPLEX_FORMULA)
            || self.contains(Self::HAS_TABLE)
            || self.contains(Self::HAS_CODE_BLOCK)
    }
}

/// Reusable incremental `RichText` builder shared across `markdown`, `word_card`, and `diff`.
pub(crate) struct RichBuilder {
    text: String,
    char_len: usize,
    spans: Vec<StyleSpan>,
    pending_newlines: usize,
}

impl RichBuilder {
    pub(crate) fn new() -> Self {
        Self {
            text: String::new(),
            char_len: 0,
            spans: Vec::new(),
            pending_newlines: 0,
        }
    }

    pub(crate) fn with_capacity(bytes: usize) -> Self {
        Self {
            text: String::with_capacity(bytes),
            char_len: 0,
            spans: Vec::new(),
            pending_newlines: 0,
        }
    }

    pub(crate) fn has_content(&self) -> bool {
        self.char_len > 0
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty() && self.pending_newlines == 0
    }

    pub(crate) fn char_len(&self) -> usize {
        self.char_len
    }

    fn flush_newlines(&mut self) {
        if self.pending_newlines > 0 {
            for _ in 0..self.pending_newlines {
                self.text.push('\n');
                self.char_len += 1;
            }
            self.pending_newlines = 0;
        }
    }

    pub(crate) fn push(&mut self, s: &str, style: InlineStyle) {
        if s.is_empty() {
            return;
        }
        self.flush_newlines();
        let start = self.char_len;
        let count = s.chars().count();
        self.text.push_str(s);
        self.char_len += count;
        if !style.is_empty() {
            self.spans.push(StyleSpan::new(start, self.char_len, style));
        }
    }

    pub(crate) fn push_newline(&mut self) {
        self.push("\n", InlineStyle::NONE);
    }

    pub(crate) fn end_line(&mut self) {
        if self.has_content() {
            self.pending_newlines = self.pending_newlines.max(1);
        }
    }

    pub(crate) fn push_blank_line(&mut self) {
        if self.has_content() {
            self.pending_newlines = (self.pending_newlines + 1).min(2);
        }
    }

    pub(crate) fn into_text(self) -> String {
        self.text
    }

    pub(crate) fn build(self) -> RichText {
        // `RichBuilder::push` emits strictly monotonic non-overlapping spans, so we can
        // coalesce adjacent identical styles in O(S) without building a `BTreeMap`.
        if self.spans.is_empty() {
            return RichText::plain(self.text);
        }
        let mut merged: Vec<StyleSpan> = Vec::with_capacity(self.spans.len());
        for sp in self.spans {
            if sp.start >= sp.end || sp.styles.is_empty() {
                continue;
            }
            if let Some(last) = merged.last_mut() {
                if last.end == sp.start && last.styles == sp.styles {
                    last.end = sp.end;
                    continue;
                }
            }
            merged.push(sp);
        }
        RichText {
            text: self.text,
            spans: merged,
        }
    }
}

/// Fast zero-allocation byte prefilter before splitting lines for Markdown/math scanning.
#[inline]
fn may_have_markdown_syntax(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.iter().any(|&b| {
        matches!(
            b,
            b'*' | b'_'
                | b'`'
                | b'$'
                | b'#'
                | b'>'
                | b'|'
                | b'~'
                | b'['
                | b'-'
                | b'+'
                | b'\\'
        )
    }) {
        return true;
    }
    // Numbered list items (`1. item`, `2.\titem`) use `.` without any of the 12 bytes above
    bytes.contains(&b'.')
        && text
            .split('\n')
            .any(|line| has_numbered_item_prefix(line.strip_suffix('\r').unwrap_or(line)))
}

/// Fast detector checking whether `text` contains supported Markdown or LaTeX math syntax:
/// fenced code blocks, inline `` `code` ``, LaTeX math (`$$...$$`, `\[...\]`, `\(...\)`,
/// currency-safe `$...$`, `\begin{equation*}...\end{equation*}`), GFM pipe tables,
/// ATX headings (`^#{1,6} `), bullet/task/numbered lists (`- ` / `* ` / `+ ` / `1. `),
/// blockquotes (`> `), links/images, `***bold italic***`, `**bold**`, `__bold__`,
/// `*italic*`, `_italic_`, and `~~strike~~`.
///
/// Designed to avoid false positives on plain prose, currency (`$100`, `$50 to $80`),
/// arithmetic (`2 * 3 * 4`, `2*3*4`), `snake_case` (`foo_bar_baz`), Python dunders
/// (`__init__`), and `#1` tags.
pub fn has_markdown_syntax(text: &str) -> bool {
    if text.is_empty() || !may_have_markdown_syntax(text) {
        return false;
    }

    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();

    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            idx += 1;
            continue;
        }

        // Fenced code blocks (``` or ~~~)
        if parse_fence_open(trimmed).is_some() {
            return true;
        }

        // Multi-line or standalone display math blocks ($$...$$, \[...\], \begin{env}...\end{env})
        if parse_display_math_block(&lines, idx).is_some() {
            return true;
        }

        // GFM pipe tables
        if parse_gfm_table(&lines, idx).is_some() {
            return true;
        }

        // Horizontal rules (`---`, `***`, `___`)
        if is_horizontal_rule(trimmed) {
            return true;
        }

        // ATX headings (`# ` through `###### `)
        if parse_atx_heading(line).is_some() {
            return true;
        }

        // Blockquotes (`> `)
        if parse_blockquote(line).is_some() {
            return true;
        }

        // Bullet / task / numbered lists
        if parse_bullet_item(line).is_some() || has_numbered_item_prefix(line) {
            return true;
        }

        // Inline syntax (code, math, links/images, bold, italic, strike)
        if line_has_inline_markdown(line) {
            return true;
        }

        idx += 1;
    }

    false
}

/// Returns `true` specifically when `text` contains LaTeX math (`$...$`, `$$...$$`,
/// `\[...\]`, `\(...\)`, or `\begin{equation*}...\end{equation*}`) or GFM / HTML
/// (`<table>`) tables outside fenced/inline code blocks.
///
/// Used for smart Preview badge highlighting and optional auto-preview triggers.
pub fn has_complex_formula_or_table(text: &str) -> bool {
    if text.is_empty()
        || !text
            .as_bytes()
            .iter()
            .any(|&b| matches!(b, b'$' | b'\\' | b'|' | b'<'))
    {
        return false;
    }

    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();

    let mut idx = 0usize;
    let mut in_fence: Option<(char, usize)> = None;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();

        if let Some((fence_ch, fence_len)) = in_fence {
            if is_fence_close(trimmed, fence_ch, fence_len) {
                in_fence = None;
            }
            idx += 1;
            continue;
        }

        if let Some((fence_ch, fence_len, _)) = parse_fence_open(trimmed) {
            in_fence = Some((fence_ch, fence_len));
            idx += 1;
            continue;
        }

        if trimmed.is_empty() {
            idx += 1;
            continue;
        }

        // Display math block ($$...$$, \[...\], \begin{equation*}...\end{equation*})
        if parse_display_math_block(&lines, idx).is_some() {
            return true;
        }

        // GFM pipe table
        if parse_gfm_table(&lines, idx).is_some() {
            return true;
        }

        // Inline LaTeX math or HTML <table> (skipping inline code spans)
        if line_has_inline_math_or_html_table(line) {
            return true;
        }

        idx += 1;
    }

    false
}

/// Returns `true` when `text` benefits from rich Markdown/formula preview:
/// LaTeX math, GFM/HTML tables, fenced code blocks, ATX headings (H1–H6),
/// or multi-feature / structured Markdown (e.g. multiple list items or >= 2 distinct
/// Markdown features such as blockquote + bold, link + code, etc.).
pub fn has_rich_preview_content(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if !may_have_markdown_syntax(text) && !text.as_bytes().contains(&b'<') {
        return false;
    }
    if has_complex_formula_or_table(text) {
        return true;
    }

    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();

    let mut feature_mask: u32 = 0;
    let mut list_items: usize = 0;
    let mut quote_lines: usize = 0;

    for &line in &lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if parse_fence_open(trimmed).is_some() || parse_atx_heading(line).is_some() {
            return true;
        }
        if is_horizontal_rule(trimmed) {
            feature_mask |= 1 << 0;
        }
        if parse_blockquote(line).is_some() {
            feature_mask |= 1 << 1;
            quote_lines += 1;
        }
        if parse_bullet_item(line).is_some() || has_numbered_item_prefix(line) {
            feature_mask |= 1 << 2;
            list_items += 1;
        }
        feature_mask |= line_inline_feature_mask(line);

        if feature_mask.count_ones() >= 2 || list_items >= 2 || quote_lines >= 2 {
            return true;
        }
    }

    false
}

/// Single-pass helper that renders Markdown/LaTeX into `Some(RichText)` only when `text`
/// actually contains Markdown/math syntax (or streaming dangling markers), returning `None`
/// for plain prose so callers never scan twice with `has_markdown_syntax` +
/// `render_translation_markdown`.
pub fn render_translation_markdown_if_needed(text: &str, streaming: bool) -> Option<RichText> {
    if text.is_empty() {
        return None;
    }

    if !has_markdown_syntax(text) && (!streaming || !has_streaming_dangling_syntax(text)) {
        return None;
    }

    Some(render_translation_markdown_inner(text, streaming))
}

/// Render Markdown & LaTeX math in regular translation output into styled `RichText`.
///
/// - Plain text without Markdown/math syntax passes through verbatim without altering
///   punctuation or whitespace.
/// - Fenced code blocks (` ```lang ... ``` `, including unclosed fences when `streaming == true`)
///   emit an optional muted language badge and `InlineStyle::CODE_BLOCK` lines without mangling
///   any `*`, `_`, `$`, or `` ` `` characters inside code.
/// - LaTeX math (`$$...$$`, `\[...\]`, `\(...\)`, currency-safe `$...$`, and
///   `\begin{equation*}...\end{equation*}`) is protected BEFORE emphasis parsing so `*` and `_`
///   inside formulas are never stripped or corrupted, and pretty-printed using Unicode math
///   symbols plus `InlineStyle::MATH`, `InlineStyle::SUP`, and `InlineStyle::SUB`.
/// - GFM pipe tables render as display-width-aligned monospaced columns (`InlineStyle::CODE_BLOCK`).
/// - When `streaming == true`, trailing unclosed math (`$`/`$$`/`\[`/`\(`) is left cleanly
///   intact/muted without crashing or eating surrounding prose, and trailing dangling inline
///   markers (`**`, `` ` ``, ```` ``` ````, `~~`, `*`, `#`) are cleanly handled.
pub fn render_translation_markdown(text: &str, streaming: bool) -> RichText {
    render_translation_markdown_if_needed(text, streaming)
        .unwrap_or_else(|| RichText::plain(text))
}

fn render_translation_markdown_inner(text: &str, streaming: bool) -> RichText {
    let normalized = if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    };

    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut b = RichBuilder::with_capacity(normalized.len());
    let mut features = DocFeatures::NONE;
    let mut feature_mask = 0u32;
    let mut list_items = 0usize;
    let mut quote_lines = 0usize;
    render_lines_and_features(
        &mut b,
        &lines,
        streaming,
        false,
        &mut features,
        &mut feature_mask,
        &mut list_items,
        &mut quote_lines,
    );
    b.build()
}

fn matches_html_table_open_tag(chars: &[char], i: usize) -> bool {
    const TAG: [char; 6] = ['<', 't', 'a', 'b', 'l', 'e'];
    if i + TAG.len() >= chars.len() {
        return false;
    }
    for (k, &expected) in TAG.iter().enumerate() {
        if chars[i + k].to_ascii_lowercase() != expected {
            return false;
        }
    }
    let next = chars[i + TAG.len()];
    next == '>' || next.is_whitespace() || next == '/'
}

fn line_inline_math_and_table_flags(line: &str) -> DocFeatures {
    if !line
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'$' | b'\\' | b'<'))
    {
        return DocFeatures::NONE;
    }
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut out = DocFeatures::NONE;
    while i < n {
        if chars[i] == '`' {
            let ticks = count_char_run(&chars, i, '`');
            if ticks <= 2 {
                if let Some(close) = find_backtick_close(&chars, i + ticks, ticks) {
                    i = close + ticks;
                    continue;
                }
            }
            i += ticks;
            continue;
        }
        if !out.has_complex_formula() && match_inline_math_chars(&chars, i).is_some() {
            out = out
                .union(DocFeatures::HAS_COMPLEX_FORMULA)
                .union(DocFeatures::HAS_MARKDOWN)
                .union(DocFeatures::HAS_RICH_PREVIEW);
        }
        if !out.has_table() && chars[i] == '<' && matches_html_table_open_tag(&chars, i) {
            out = out
                .union(DocFeatures::HAS_TABLE)
                .union(DocFeatures::HAS_RICH_PREVIEW);
        }
        if out.has_complex_formula() && out.has_table() {
            break;
        }
        i += 1;
    }
    out
}

fn count_html_table_open_close(line: &str) -> (usize, usize) {
    if !line.as_bytes().contains(&b'<') {
        return (0, 0);
    }
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if lower[i..].starts_with("<table") {
                if let Some(&next) = bytes.get(i + 6) {
                    if next == b'>' || next.is_ascii_whitespace() || next == b'/' {
                        opens += 1;
                        i += 6;
                        continue;
                    }
                }
            } else if lower[i..].starts_with("</table") {
                if let Some(&next) = bytes.get(i + 7) {
                    if next == b'>' || next.is_ascii_whitespace() {
                        closes += 1;
                        i += 7;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    (opens, closes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SafeSplitState {
    Normal,
    InFence { ch: char, len: usize },
    InDisplayDollar,
    InDisplayBracket,
    InDisplayEnv { env: &'static str },
    InHtmlTable { depth: usize },
}

/// Find the byte offset of the last safe `\n\n` block boundary in `text` (which must be
/// `\n`-normalized) outside fenced code blocks, display math blocks, and HTML tables.
///
/// The returned offset always lies immediately after a blank line's `\n` so every committed
/// line is strictly non-final (`is_last == false`) and never splits a GFM table, fenced code
/// block, or multi-line display math block.
fn find_last_safe_block_commit_end(text: &str) -> usize {
    let mut state = SafeSplitState::Normal;
    let mut last_safe = 0usize;
    let mut offset = 0usize;

    for line in text.split('\n') {
        let line_start = offset;
        let line_end = line_start + line.len();
        let has_trailing_nl = line_end < text.len();
        offset = line_end + usize::from(has_trailing_nl);
        let trimmed = line.trim();

        match state {
            SafeSplitState::InFence { ch, len } => {
                if is_fence_close(trimmed, ch, len) {
                    state = SafeSplitState::Normal;
                }
                continue;
            }
            SafeSplitState::InDisplayDollar => {
                if let Some(pos) = find_unescaped_marker(trimmed, "$$") {
                    if trimmed[pos + 2..].trim().is_empty() {
                        state = SafeSplitState::Normal;
                    }
                }
                continue;
            }
            SafeSplitState::InDisplayBracket => {
                if let Some(pos) = find_unescaped_marker(trimmed, "\\]") {
                    if trimmed[pos + 2..].trim().is_empty() {
                        state = SafeSplitState::Normal;
                    }
                }
                continue;
            }
            SafeSplitState::InDisplayEnv { env } => {
                let end_tag = format!("\\end{{{env}}}");
                if let Some(pos) = trimmed.find(&end_tag) {
                    if trimmed[pos + end_tag.len()..].trim().is_empty() {
                        state = SafeSplitState::Normal;
                    }
                }
                continue;
            }
            SafeSplitState::InHtmlTable { mut depth } => {
                let (opens, closes) = count_html_table_open_close(line);
                depth = depth.saturating_add(opens).saturating_sub(closes);
                if depth == 0 {
                    state = SafeSplitState::Normal;
                } else {
                    state = SafeSplitState::InHtmlTable { depth };
                }
                continue;
            }
            SafeSplitState::Normal => {}
        }

        if trimmed.is_empty() {
            if has_trailing_nl {
                last_safe = line_end + 1;
            }
            continue;
        }

        if let Some((ch, len, _)) = parse_fence_open(trimmed) {
            state = SafeSplitState::InFence { ch, len };
            continue;
        }
        if let Some(after_open) = trimmed.strip_prefix("$$") {
            if find_unescaped_marker(after_open, "$$").is_none() {
                state = SafeSplitState::InDisplayDollar;
            }
            continue;
        }
        if let Some(after_open) = trimmed.strip_prefix("\\[") {
            if find_unescaped_marker(after_open, "\\]").is_none() {
                state = SafeSplitState::InDisplayBracket;
            }
            continue;
        }
        if let Some((env, after_open)) = parse_begin_math_env_prefix(trimmed) {
            let end_tag = format!("\\end{{{env}}}");
            if !after_open.contains(&end_tag) {
                state = SafeSplitState::InDisplayEnv { env };
            }
            continue;
        }
        if trimmed.as_bytes().contains(&b'<') {
            let (opens, closes) = count_html_table_open_close(line);
            if opens > closes {
                state = SafeSplitState::InHtmlTable {
                    depth: opens - closes,
                };
            }
        }
    }

    last_safe
}

#[allow(clippy::too_many_arguments)]
fn render_lines_and_features(
    b: &mut RichBuilder,
    lines: &[&str],
    streaming: bool,
    suppress_last_dangling: bool,
    features: &mut DocFeatures,
    feature_mask: &mut u32,
    list_items: &mut usize,
    quote_lines: &mut usize,
) {
    let total_lines = lines.len();
    let mut in_fence: Option<(char, usize)> = None;
    let mut idx = 0usize;

    while idx < total_lines {
        let raw_line = lines[idx];
        let is_last = !suppress_last_dangling && idx + 1 == total_lines;
        let trimmed = raw_line.trim();

        if let Some((fence_ch, fence_len)) = in_fence {
            if is_fence_close(trimmed, fence_ch, fence_len) {
                in_fence = None;
                idx += 1;
                continue;
            }
            if streaming && is_last && is_partial_fence_marker(trimmed, fence_ch, fence_len) {
                idx += 1;
                continue;
            }
            if raw_line.is_empty() {
                b.push_blank_line();
            } else {
                let mut code_line = String::with_capacity(raw_line.len() + 2);
                code_line.push_str("  ");
                code_line.push_str(raw_line);
                b.push(&code_line, InlineStyle::CODE_BLOCK);
                b.end_line();
            }
            idx += 1;
            continue;
        }

        // Opening code fence
        if let Some((fence_ch, fence_len, lang)) = parse_fence_open(trimmed) {
            *features = features
                .union(DocFeatures::HAS_CODE_BLOCK)
                .union(DocFeatures::HAS_MARKDOWN)
                .union(DocFeatures::HAS_RICH_PREVIEW);
            in_fence = Some((fence_ch, fence_len));
            if !lang.is_empty() {
                b.push(lang, InlineStyle::MUTED);
                b.end_line();
            }
            idx += 1;
            continue;
        }

        // Closed display math block ($$...$$, \[...\], \begin{equation*}...\end{equation*})
        if let Some((math_body, next_idx)) = parse_display_math_block(lines, idx) {
            *features = features
                .union(DocFeatures::HAS_COMPLEX_FORMULA)
                .union(DocFeatures::HAS_MARKDOWN)
                .union(DocFeatures::HAS_RICH_PREVIEW);
            emit_display_math_block(b, &math_body, InlineStyle::NONE);
            idx = next_idx;
            continue;
        }

        // Unclosed multi-line display math block ($$ / \[ / \begin{env})
        if let Some(next_idx) = try_emit_unclosed_display_math(b, lines, idx, streaming) {
            idx = next_idx;
            continue;
        }

        // GFM pipe table
        if let Some((table, next_idx)) = parse_gfm_table(lines, idx) {
            *features = features
                .union(DocFeatures::HAS_TABLE)
                .union(DocFeatures::HAS_MARKDOWN)
                .union(DocFeatures::HAS_RICH_PREVIEW);
            emit_gfm_table(b, &table);
            idx = next_idx;
            continue;
        }

        // Suppress incomplete opening fence or bare heading hashes at tail during streaming
        if streaming && is_last && is_streaming_dangling_line(trimmed) {
            idx += 1;
            continue;
        }

        if trimmed.is_empty() {
            b.push_blank_line();
            idx += 1;
            continue;
        }

        if is_horizontal_rule(trimmed) {
            *features = features.union(DocFeatures::HAS_MARKDOWN);
            *feature_mask |= 1 << 0;
            b.push("────────", InlineStyle::MUTED);
            b.end_line();
            idx += 1;
            continue;
        }

        // Scan inline math / HTML <table> flags once per non-code line until both are detected.
        if !features.has_complex_formula() || !features.has_table() {
            *features = features.union(line_inline_math_and_table_flags(raw_line));
        }

        // ATX Heading (# through ######)
        if let Some(heading_content) = parse_atx_heading(raw_line) {
            *features = features
                .union(DocFeatures::HAS_MARKDOWN)
                .union(DocFeatures::HAS_RICH_PREVIEW);
            let content_before = b.char_len();
            append_inline_markdown(
                b,
                heading_content,
                InlineStyle::HEADING.union(InlineStyle::BOLD),
                streaming && is_last,
            );
            if b.char_len() > content_before {
                b.end_line();
            }
            idx += 1;
            continue;
        }

        // Blockquote (`> ...`)
        if let Some(quote_content) = parse_blockquote(raw_line) {
            *features = features.union(DocFeatures::HAS_MARKDOWN);
            *feature_mask |= 1 << 1;
            *quote_lines += 1;
            if !features.has_rich_preview() {
                *feature_mask |= line_inline_feature_mask(raw_line);
            }
            b.push("│ ", InlineStyle::MUTED);
            append_inline_markdown(
                b,
                quote_content,
                InlineStyle::MUTED.union(InlineStyle::ITALIC),
                streaming && is_last,
            );
            b.end_line();
            idx += 1;
            continue;
        }

        // Bullet & GFM task list (`- `, `* `, `+ `, `- [ ] `, `- [x] `) with preserved nested indent
        if let Some((indent, content)) = parse_bullet_item(raw_line) {
            *features = features.union(DocFeatures::HAS_MARKDOWN);
            *feature_mask |= 1 << 2;
            *list_items += 1;
            if !features.has_rich_preview() {
                *feature_mask |= line_inline_feature_mask(raw_line);
            }
            if !indent.is_empty() {
                b.push(&indent, InlineStyle::NONE);
            }
            if let Some((checked, task_text)) = parse_task_list_prefix(content) {
                b.push(if checked { "☑ " } else { "☐ " }, InlineStyle::ACCENT);
                if !task_text.is_empty() {
                    append_inline_markdown(
                        b,
                        task_text,
                        InlineStyle::NONE,
                        streaming && is_last,
                    );
                }
            } else {
                b.push("• ", InlineStyle::ACCENT);
                append_inline_markdown(b, content, InlineStyle::NONE, streaming && is_last);
            }
            b.end_line();
            idx += 1;
            continue;
        }

        // Numbered list (`1. `, `2. `, ...) with preserved nested indent
        if let Some((indent, marker, content)) = parse_numbered_item(raw_line) {
            *features = features.union(DocFeatures::HAS_MARKDOWN);
            *feature_mask |= 1 << 2;
            *list_items += 1;
            if !features.has_rich_preview() {
                *feature_mask |= line_inline_feature_mask(raw_line);
            }
            if !indent.is_empty() {
                b.push(&indent, InlineStyle::NONE);
            }
            b.push(marker, InlineStyle::ACCENT);
            b.push(" ", InlineStyle::NONE);
            append_inline_markdown(b, content, InlineStyle::NONE, streaming && is_last);
            b.end_line();
            idx += 1;
            continue;
        }

        // Regular paragraph line
        if !features.has_markdown() && line_has_inline_markdown(raw_line) {
            *features = features.union(DocFeatures::HAS_MARKDOWN);
        }
        if !features.has_rich_preview() {
            *feature_mask |= line_inline_feature_mask(raw_line);
        }
        let content_before = b.char_len();
        append_inline_markdown(b, raw_line, InlineStyle::NONE, streaming && is_last);
        if b.char_len() > content_before {
            b.end_line();
        }
        idx += 1;
    }

    if feature_mask.count_ones() >= 2 || *list_items >= 2 || *quote_lines >= 2 {
        *features = features.union(DocFeatures::HAS_RICH_PREVIEW);
    }
}

fn scan_lines_features_only(
    lines: &[&str],
    features: &mut DocFeatures,
    feature_mask: &mut u32,
    list_items: &mut usize,
    quote_lines: &mut usize,
) {
    let mut in_fence: Option<(char, usize)> = None;
    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();

        if let Some((fence_ch, fence_len)) = in_fence {
            if is_fence_close(trimmed, fence_ch, fence_len) {
                in_fence = None;
            }
            idx += 1;
            continue;
        }

        if let Some((fence_ch, fence_len, _)) = parse_fence_open(trimmed) {
            *features = features
                .union(DocFeatures::HAS_CODE_BLOCK)
                .union(DocFeatures::HAS_MARKDOWN)
                .union(DocFeatures::HAS_RICH_PREVIEW);
            in_fence = Some((fence_ch, fence_len));
            idx += 1;
            continue;
        }

        if trimmed.is_empty() {
            idx += 1;
            continue;
        }

        if let Some((_, next_idx)) = parse_display_math_block(lines, idx) {
            *features = features
                .union(DocFeatures::HAS_COMPLEX_FORMULA)
                .union(DocFeatures::HAS_MARKDOWN)
                .union(DocFeatures::HAS_RICH_PREVIEW);
            idx = next_idx;
            continue;
        }

        if let Some((_, next_idx)) = parse_gfm_table(lines, idx) {
            *features = features
                .union(DocFeatures::HAS_TABLE)
                .union(DocFeatures::HAS_MARKDOWN)
                .union(DocFeatures::HAS_RICH_PREVIEW);
            idx = next_idx;
            continue;
        }

        if !features.has_complex_formula() || !features.has_table() {
            *features = features.union(line_inline_math_and_table_flags(line));
        }

        if is_horizontal_rule(trimmed) {
            *features = features.union(DocFeatures::HAS_MARKDOWN);
            *feature_mask |= 1 << 0;
        } else if parse_atx_heading(line).is_some() {
            *features = features
                .union(DocFeatures::HAS_MARKDOWN)
                .union(DocFeatures::HAS_RICH_PREVIEW);
        } else if parse_blockquote(line).is_some() {
            *features = features.union(DocFeatures::HAS_MARKDOWN);
            *feature_mask |= 1 << 1;
            *quote_lines += 1;
            if !features.has_rich_preview() {
                *feature_mask |= line_inline_feature_mask(line);
            }
        } else if parse_bullet_item(line).is_some() || has_numbered_item_prefix(line) {
            *features = features.union(DocFeatures::HAS_MARKDOWN);
            *feature_mask |= 1 << 2;
            *list_items += 1;
            if !features.has_rich_preview() {
                *feature_mask |= line_inline_feature_mask(line);
            }
        } else {
            if !features.has_markdown() && line_has_inline_markdown(line) {
                *features = features.union(DocFeatures::HAS_MARKDOWN);
            }
            if !features.has_rich_preview() {
                *feature_mask |= line_inline_feature_mask(line);
            }
        }

        idx += 1;
    }

    if feature_mask.count_ones() >= 2 || *list_items >= 2 || *quote_lines >= 2 {
        *features = features.union(DocFeatures::HAS_RICH_PREVIEW);
    }
}

/// Analyze a complete document in a single pass and return its [`DocFeatures`] bitmask.
pub fn analyze_doc_features(text: &str) -> DocFeatures {
    if text.is_empty() {
        return DocFeatures::NONE;
    }
    if !may_have_markdown_syntax(text) && !text.as_bytes().contains(&b'<') {
        return DocFeatures::NONE;
    }
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut features = DocFeatures::NONE;
    let mut feature_mask = 0u32;
    let mut list_items = 0usize;
    let mut quote_lines = 0usize;
    scan_lines_features_only(
        &lines,
        &mut features,
        &mut feature_mask,
        &mut list_items,
        &mut quote_lines,
    );
    features
}

/// Session-scoped incremental Markdown parser with closed-block prefix caching and
/// single-pass [`DocFeatures`] bitmask accumulation.
///
/// Commits finalized blocks at safe `\n\n` boundaries (outside code fences, display math
/// blocks, GFM tables, and HTML tables) so streaming updates only re-parse the active tail
/// block while producing byte-for-byte identical output to full parsing.
#[derive(Debug, Default, Clone)]
pub struct IncrementalMarkdownState {
    committed_raw: String,
    committed_text: String,
    committed_char_len: usize,
    committed_spans: Vec<StyleSpan>,
    committed_pending_newlines: usize,
    committed_features: DocFeatures,
    committed_feature_mask: u32,
    committed_list_items: usize,
    committed_quote_lines: usize,
    render_cache_populated: bool,
    #[cfg(test)]
    tail_parse_bytes: usize,
}

impl IncrementalMarkdownState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.committed_raw.clear();
        self.committed_text.clear();
        self.committed_char_len = 0;
        self.committed_spans.clear();
        self.committed_pending_newlines = 0;
        self.committed_features = DocFeatures::NONE;
        self.committed_feature_mask = 0;
        self.committed_list_items = 0;
        self.committed_quote_lines = 0;
        self.render_cache_populated = false;
        #[cfg(test)]
        {
            self.tail_parse_bytes = 0;
        }
    }

    /// Incrementally parse `raw` and produce both the rendered `RichText` (byte-for-byte
    /// equivalent to [`render_translation_markdown`]) and the document's [`DocFeatures`].
    pub fn update(&mut self, raw: &str, streaming: bool) -> (RichText, DocFeatures) {
        if raw.is_empty() {
            self.reset();
            return (RichText::default(), DocFeatures::NONE);
        }

        let normalized: Cow<'_, str> = if raw.contains('\r') {
            Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            Cow::Borrowed(raw)
        };

        if !self.render_cache_populated
            || (!self.committed_raw.is_empty() && !normalized.starts_with(&self.committed_raw))
        {
            self.reset();
            self.render_cache_populated = true;
        }

        let uncommitted = &normalized[self.committed_raw.len()..];
        let commit_rel = find_last_safe_block_commit_end(uncommitted);
        if commit_rel > 0 {
            let new_commit = &uncommitted[..commit_rel];
            let without_trailing_nl = new_commit.strip_suffix('\n').unwrap_or(new_commit);
            let commit_lines: Vec<&str> = without_trailing_nl.split('\n').collect();
            let mut b = RichBuilder {
                text: std::mem::take(&mut self.committed_text),
                char_len: self.committed_char_len,
                spans: std::mem::take(&mut self.committed_spans),
                pending_newlines: self.committed_pending_newlines,
            };
            render_lines_and_features(
                &mut b,
                &commit_lines,
                false,
                true,
                &mut self.committed_features,
                &mut self.committed_feature_mask,
                &mut self.committed_list_items,
                &mut self.committed_quote_lines,
            );
            #[cfg(test)]
            {
                self.tail_parse_bytes += new_commit.len();
            }
            self.committed_raw.push_str(new_commit);
            self.committed_text = b.text;
            self.committed_char_len = b.char_len;
            self.committed_spans = b.spans;
            self.committed_pending_newlines = b.pending_newlines;
        }

        let tail = &normalized[self.committed_raw.len()..];
        #[cfg(test)]
        {
            self.tail_parse_bytes += tail.len();
        }
        let tail_lines: Vec<&str> = tail.split('\n').collect();

        let mut total_features = self.committed_features;
        let mut total_feature_mask = self.committed_feature_mask;
        let mut total_list_items = self.committed_list_items;
        let mut total_quote_lines = self.committed_quote_lines;

        let mut b = RichBuilder {
            text: self.committed_text.clone(),
            char_len: self.committed_char_len,
            spans: self.committed_spans.clone(),
            pending_newlines: self.committed_pending_newlines,
        };
        render_lines_and_features(
            &mut b,
            &tail_lines,
            streaming,
            false,
            &mut total_features,
            &mut total_feature_mask,
            &mut total_list_items,
            &mut total_quote_lines,
        );

        let should_render = total_features.has_markdown()
            || (streaming && has_streaming_dangling_syntax(tail));
        if should_render {
            (b.build(), total_features)
        } else {
            (RichText::plain(raw), total_features)
        }
    }

    /// Incrementally update and return [`DocFeatures`] without allocating rendered `RichText`,
    /// scanning only the newly appended tail beyond the last safe `\n\n` boundary.
    pub fn update_features(&mut self, raw: &str) -> DocFeatures {
        if raw.is_empty() {
            self.reset();
            return DocFeatures::NONE;
        }
        if !may_have_markdown_syntax(raw) && !raw.as_bytes().contains(&b'<') {
            if !self.committed_raw.is_empty() && !raw.starts_with(&self.committed_raw) {
                self.reset();
            }
            return DocFeatures::NONE;
        }

        let normalized: Cow<'_, str> = if raw.contains('\r') {
            Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            Cow::Borrowed(raw)
        };

        if !self.committed_raw.is_empty() && !normalized.starts_with(&self.committed_raw) {
            self.reset();
        }

        let uncommitted = &normalized[self.committed_raw.len()..];
        let commit_rel = find_last_safe_block_commit_end(uncommitted);
        if commit_rel > 0 {
            let new_commit = &uncommitted[..commit_rel];
            let without_trailing_nl = new_commit.strip_suffix('\n').unwrap_or(new_commit);
            let commit_lines: Vec<&str> = without_trailing_nl.split('\n').collect();
            scan_lines_features_only(
                &commit_lines,
                &mut self.committed_features,
                &mut self.committed_feature_mask,
                &mut self.committed_list_items,
                &mut self.committed_quote_lines,
            );
            #[cfg(test)]
            {
                self.tail_parse_bytes += new_commit.len();
            }
            self.committed_raw.push_str(new_commit);
            self.render_cache_populated = false;
        }

        let tail = &normalized[self.committed_raw.len()..];
        #[cfg(test)]
        {
            self.tail_parse_bytes += tail.len();
        }
        let tail_lines: Vec<&str> = tail.split('\n').collect();
        let mut total_features = self.committed_features;
        let mut total_feature_mask = self.committed_feature_mask;
        let mut total_list_items = self.committed_list_items;
        let mut total_quote_lines = self.committed_quote_lines;
        scan_lines_features_only(
            &tail_lines,
            &mut total_features,
            &mut total_feature_mask,
            &mut total_list_items,
            &mut total_quote_lines,
        );
        total_features
    }

    pub fn committed_byte_len(&self) -> usize {
        self.committed_raw.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_prose_math_and_snake_case_pass_through_untouched() {
        let plain = "计算 2 * 3 * 4 = 24，变量 foo_bar_baz 和 __init__ 保持不变，排名 #1！  ";
        assert!(!has_markdown_syntax(plain));
        assert!(render_translation_markdown_if_needed(plain, false).is_none());
        let rt = render_translation_markdown(plain, false);
        assert_eq!(rt.text, plain);
        assert!(rt.spans.is_empty());

        // Fast byte prefilter still detects pure numbered lists with no other markdown bytes
        let numbered = "1. 第一步\n2. 第二步";
        assert!(has_markdown_syntax(numbered));
        let rt_num = render_translation_markdown_if_needed(numbered, false)
            .expect("numbered list must trigger markdown render");
        assert!(rt_num.spans.iter().any(|s| s.styles == InlineStyle::ACCENT));
        assert!(has_rich_preview_content(numbered));
    }

    #[test]
    fn fenced_code_block_preserves_asterisks_and_handles_streaming() {
        let md = "示例代码：\n```rust\nlet x = 2 * 3; // **not bold**\n```";
        assert!(has_markdown_syntax(md));
        let rt = render_translation_markdown(md, false);
        assert!(rt.text.contains("rust\n  let x = 2 * 3; // **not bold**"));
        assert!(!rt.text.contains("```"));
        assert!(rt
            .spans
            .iter()
            .any(|s| s.styles.contains(InlineStyle::CODE_BLOCK)));
        assert!(!rt.spans.iter().any(|s| s.styles.contains(InlineStyle::BOLD)));

        // Streaming unclosed fence + partial dangling closing backticks
        let partial = "说明：\n```python\nprint(a ** b)\n``";
        let rt_stream = render_translation_markdown(partial, true);
        assert!(!rt_stream.text.contains("```"));
        assert!(!rt_stream.text.contains("``"));
        assert!(rt_stream.text.contains("  print(a ** b)"));
    }

    #[test]
    fn inline_code_protects_bold_and_streaming_strips_dangling_markers() {
        let md = "使用 `**raw**` 和 **粗体**、*斜体*、~~删除~~。";
        let rt = render_translation_markdown(md, false);
        assert_eq!(rt.text, "使用 **raw** 和 粗体、斜体、删除。");
        assert!(rt.spans.iter().any(|s| s.styles == InlineStyle::CODE));
        assert!(rt.spans.iter().any(|s| s.styles == InlineStyle::BOLD));
        assert!(rt.spans.iter().any(|s| s.styles == InlineStyle::ITALIC));
        assert!(rt.spans.iter().any(|s| s.styles == InlineStyle::STRIKE));

        let dangling = render_translation_markdown("正在输出 **重点", true);
        assert_eq!(dangling.text, "正在输出 重点");
        assert!(dangling.spans.iter().any(|s| s.styles == InlineStyle::BOLD));

        let bare = render_translation_markdown("等待中 **", true);
        assert_eq!(bare.text, "等待中 ");
    }

    #[test]
    fn incremental_markdown_matches_full_parse_byte_for_byte_and_tracks_doc_features() {
        let doc = concat!(
            "# 第一章 概述\n\n",
            "这是一段包含 **加粗**、*斜体* 和行内代码 `fn main()` 的中文说明。\n\n",
            "```rust\n",
            "fn add(a: i32, b: i32) -> i32 {\n",
            "    // **not bold** inside fence\n\n",
            "    a + b\n",
            "}\n",
            "```\n\n",
            "核心公式如下：\n\n",
            "$$\n",
            "E = mc^2 + \\frac{1}{2}mv^2\n",
            "$$\n\n",
            "| 指标 | 基线 | 优化后 |\n",
            "| --- | ---: | ---: |\n",
            "| 延迟 | 120ms | 2ms |\n",
            "| 内存 | 180MB | 0MB |\n\n",
            "> 引用一段总结并附带行内公式 $\\alpha + \\beta = \\gamma$。\n\n",
            "- 第一条要点\n",
            "- [x] 第二条已完成\n",
            "1. 最终编号结论"
        );

        let mut inc = IncrementalMarkdownState::new();
        let char_offsets: Vec<usize> = doc.char_indices().map(|(i, _)| i).collect();
        let step_chars = 19;
        let mut cursor = step_chars;
        while cursor < char_offsets.len() {
            let prefix = &doc[..char_offsets[cursor]];
            let (rt_inc, feats) = inc.update(prefix, true);
            let rt_full = render_translation_markdown(prefix, true);
            assert_eq!(
                rt_inc, rt_full,
                "streaming incremental parse diverged at char offset {cursor}"
            );
            assert_eq!(
                feats.has_complex_formula_or_table(),
                has_complex_formula_or_table(prefix),
                "DocFeatures formula/table mismatch at char offset {cursor}"
            );
            assert_eq!(
                feats.has_rich_preview(),
                has_rich_preview_content(prefix),
                "DocFeatures rich_preview mismatch at char offset {cursor}"
            );
            cursor += step_chars;
        }

        let (final_inc, final_feats) = inc.update(doc, false);
        let final_full = render_translation_markdown(doc, false);
        assert_eq!(final_inc, final_full);
        assert!(final_feats.has_markdown());
        assert!(final_feats.has_code_block());
        assert!(final_feats.has_complex_formula());
        assert!(final_feats.has_table());
        assert!(final_feats.has_rich_preview());
        assert!(
            inc.committed_byte_len() > doc.len() / 2,
            "expected safe block boundaries to commit >50% of prefix, got {}/{}",
            inc.committed_byte_len(),
            doc.len()
        );

        // Verify non-monotonic revision safely resets and matches full parse
        let revised = "纯文本段落，没有语法 $100 和 foo_bar。";
        let (rev_inc, rev_feats) = inc.update(revised, false);
        assert_eq!(rev_inc, render_translation_markdown(revised, false));
        assert_eq!(rev_feats, DocFeatures::NONE);
        assert!(!rev_feats.has_markdown());
        assert!(!rev_feats.has_complex_formula_or_table());
        assert!(!rev_feats.has_rich_preview());
    }

    #[test]
    fn incremental_markdown_doc_features_accuracy_and_o_n_work() {
        // Feature-by-feature precision checks
        let f_plain = analyze_doc_features("普通文本 $50 到 $80，变量 foo_bar。");
        assert_eq!(f_plain, DocFeatures::NONE);

        let f_code = analyze_doc_features("```py\nprint(1)\n```");
        assert!(f_code.has_markdown());
        assert!(f_code.has_code_block());
        assert!(!f_code.has_complex_formula());
        assert!(!f_code.has_table());
        assert!(f_code.has_rich_preview());

        let f_math = analyze_doc_features("结果是 $x^2 + y^2 = z^2$。");
        assert!(f_math.has_markdown());
        assert!(f_math.has_complex_formula());
        assert!(!f_math.has_table());
        assert!(!f_math.has_code_block());
        assert!(f_math.has_rich_preview());

        let f_html_table = analyze_doc_features("<table><tr><td>A</td></tr></table>");
        assert!(f_html_table.has_table());
        assert!(!f_html_table.has_complex_formula());
        assert!(f_html_table.has_complex_formula_or_table());
        assert!(f_html_table.has_rich_preview());

        // Multi-block streaming should parse far fewer bytes than O(N^2) full reparses
        let mut full_doc = String::new();
        for i in 0..40 {
            full_doc.push_str(&format!(
                "段落 {i}：包含 **重点词** 与 `code_{i}` 的测试说明内容。\n\n"
            ));
        }
        let mut inc = IncrementalMarkdownState::new();
        let mut naive_bytes = 0usize;
        let offsets: Vec<usize> = full_doc.char_indices().map(|(i, _)| i).collect();
        let mut idx = 40;
        while idx < offsets.len() {
            let slice = &full_doc[..offsets[idx]];
            naive_bytes += slice.len();
            let _ = inc.update(slice, true);
            idx += 40;
        }
        let (final_rt, final_f) = inc.update(&full_doc, false);
        assert_eq!(final_rt, render_translation_markdown(&full_doc, false));
        assert!(final_f.has_markdown());
        assert!(
            inc.tail_parse_bytes * 8 < naive_bytes,
            "expected incremental tail_parse_bytes ({}) to be <1/8 of naive O(N^2) ({})",
            inc.tail_parse_bytes,
            naive_bytes
        );
    }
}
