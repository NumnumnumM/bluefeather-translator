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
use self::math_scan::{is_fence_close, line_has_inline_math_or_html_table, parse_fence_open};
use self::tables::{emit_gfm_table, parse_gfm_table};
use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};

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
        RichText::new(self.text, self.spans)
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
        std::borrow::Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        std::borrow::Cow::Borrowed(text)
    };

    let lines: Vec<&str> = normalized.split('\n').collect();
    let total_lines = lines.len();
    let mut b = RichBuilder::with_capacity(normalized.len());
    let mut in_fence: Option<(char, usize)> = None;
    let mut idx = 0usize;

    while idx < total_lines {
        let raw_line = lines[idx];
        let is_last = idx + 1 == total_lines;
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
            in_fence = Some((fence_ch, fence_len));
            if !lang.is_empty() {
                b.push(lang, InlineStyle::MUTED);
                b.end_line();
            }
            idx += 1;
            continue;
        }

        // Closed display math block ($$...$$, \[...\], \begin{equation*}...\end{equation*})
        if let Some((math_body, next_idx)) = parse_display_math_block(&lines, idx) {
            emit_display_math_block(&mut b, &math_body, InlineStyle::NONE);
            idx = next_idx;
            continue;
        }

        // Unclosed multi-line display math block ($$ / \[ / \begin{env})
        if let Some(next_idx) = try_emit_unclosed_display_math(&mut b, &lines, idx, streaming) {
            idx = next_idx;
            continue;
        }

        // GFM pipe table
        if let Some((table, next_idx)) = parse_gfm_table(&lines, idx) {
            emit_gfm_table(&mut b, &table);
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
            b.push("────────", InlineStyle::MUTED);
            b.end_line();
            idx += 1;
            continue;
        }

        // ATX Heading (# through ######)
        if let Some(heading_content) = parse_atx_heading(raw_line) {
            let content_before = b.char_len();
            append_inline_markdown(
                &mut b,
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
            b.push("│ ", InlineStyle::MUTED);
            append_inline_markdown(
                &mut b,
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
            if !indent.is_empty() {
                b.push(&indent, InlineStyle::NONE);
            }
            if let Some((checked, task_text)) = parse_task_list_prefix(content) {
                b.push(if checked { "☑ " } else { "☐ " }, InlineStyle::ACCENT);
                if !task_text.is_empty() {
                    append_inline_markdown(
                        &mut b,
                        task_text,
                        InlineStyle::NONE,
                        streaming && is_last,
                    );
                }
            } else {
                b.push("• ", InlineStyle::ACCENT);
                append_inline_markdown(&mut b, content, InlineStyle::NONE, streaming && is_last);
            }
            b.end_line();
            idx += 1;
            continue;
        }

        // Numbered list (`1. `, `2. `, ...) with preserved nested indent
        if let Some((indent, marker, content)) = parse_numbered_item(raw_line) {
            if !indent.is_empty() {
                b.push(&indent, InlineStyle::NONE);
            }
            b.push(marker, InlineStyle::ACCENT);
            b.push(" ", InlineStyle::NONE);
            append_inline_markdown(&mut b, content, InlineStyle::NONE, streaming && is_last);
            b.end_line();
            idx += 1;
            continue;
        }

        // Regular paragraph line
        let content_before = b.char_len();
        append_inline_markdown(&mut b, raw_line, InlineStyle::NONE, streaming && is_last);
        if b.char_len() > content_before {
            b.end_line();
        }
        idx += 1;
    }

    b.build()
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
}
