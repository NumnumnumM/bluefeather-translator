//! Streaming-safe rich Markdown, LaTeX math prettier, and monospace table/code renderer
//! backed by `pulldown-cmark` + shared `math_scan`.
//!
//! Converts common LLM translation Markdown (fenced code blocks, inline code, LaTeX math,
//! GFM pipe tables, ATX headings H1–H6, blockquotes, bullet/task/numbered lists, links,
//! bold, italic, strikethrough) into styled `RichText` while leaving plain prose,
//! currency (`$100`, `$50 to $80`), arithmetic (`2 * 3 * 4`, `2*3*4`), `snake_case`, and
//! Python dunder identifiers (`__init__`) completely untouched.

mod blocks;
pub(crate) mod inline;
mod latex_unicode;
pub(crate) mod math_scan;
mod tables;

pub use math_scan::LATEX_MATH_ENVS;

use self::blocks::{find_last_safe_block_commit_end, has_numbered_item_prefix};
use self::inline::{emit_cmark_to_rich, preprocess_lines_for_cmark};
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

/// Fast zero-allocation byte prefilter before running `pulldown-cmark` / `math_scan`.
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
    bytes.contains(&b'.')
        && text
            .split('\n')
            .any(|line| has_numbered_item_prefix(line.strip_suffix('\r').unwrap_or(line)))
}

#[allow(clippy::too_many_arguments)]
fn parse_and_emit_lines(
    b: &mut RichBuilder,
    lines: &[&str],
    streaming: bool,
    suppress_last_dangling: bool,
    features: &mut DocFeatures,
    feature_mask: &mut u32,
    list_items: &mut usize,
    quote_lines: &mut usize,
) -> bool {
    let prep = preprocess_lines_for_cmark(lines, streaming, suppress_last_dangling);
    let had_dangling = prep.has_streaming_dangling;
    emit_cmark_to_rich(
        b,
        &prep,
        streaming,
        features,
        feature_mask,
        list_items,
        quote_lines,
    );
    had_dangling
}

/// Analyze a complete document in a single pass and return its [`DocFeatures`] bitmask.
pub fn analyze_doc_features(text: &str) -> DocFeatures {
    if text.is_empty() {
        return DocFeatures::NONE;
    }
    if !may_have_markdown_syntax(text) && !text.as_bytes().contains(&b'<') {
        return DocFeatures::NONE;
    }
    let normalized: Cow<'_, str> = if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    };
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut b = RichBuilder::new();
    let mut features = DocFeatures::NONE;
    let mut feature_mask = 0u32;
    let mut list_items = 0usize;
    let mut quote_lines = 0usize;
    parse_and_emit_lines(
        &mut b,
        &lines,
        false,
        false,
        &mut features,
        &mut feature_mask,
        &mut list_items,
        &mut quote_lines,
    );
    features
}

/// Fast detector checking whether `text` contains supported Markdown or LaTeX math syntax.
pub fn has_markdown_syntax(text: &str) -> bool {
    if text.is_empty() || !may_have_markdown_syntax(text) {
        return false;
    }
    analyze_doc_features(text).has_markdown()
}

/// Returns `true` specifically when `text` contains LaTeX math (`$...$`, `$$...$$`,
/// `\[...\]`, `\(...\)`, `\begin{equation*}...\end{equation*}`) or GFM / HTML (`<table>`)
/// tables outside fenced/inline code blocks.
pub fn has_complex_formula_or_table(text: &str) -> bool {
    if text.is_empty()
        || !text
            .as_bytes()
            .iter()
            .any(|&b| matches!(b, b'$' | b'\\' | b'|' | b'<'))
    {
        return false;
    }
    if !text.as_bytes().contains(&b'|')
        && !text.contains("```")
        && !text.contains("~~~")
        && !text.contains("$$")
        && !text.contains("\\[")
        && !text.contains("\\begin{")
    {
        return text
            .split('\n')
            .any(|l| math_scan::line_has_inline_math_or_html_table(l.strip_suffix('\r').unwrap_or(l)));
    }
    analyze_doc_features(text).has_complex_formula_or_table()
}

/// Returns `true` when `text` benefits from rich Markdown/formula preview.
pub fn has_rich_preview_content(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if !may_have_markdown_syntax(text) && !text.as_bytes().contains(&b'<') {
        return false;
    }
    analyze_doc_features(text).has_rich_preview()
}

/// Single-pass helper that renders Markdown/LaTeX into `Some(RichText)` only when `text`
/// actually contains Markdown/math syntax (or streaming dangling markers), returning `None`
/// for plain prose.
pub fn render_translation_markdown_if_needed(text: &str, streaming: bool) -> Option<RichText> {
    if text.is_empty() {
        return None;
    }
    if !may_have_markdown_syntax(text) {
        return None;
    }
    let normalized: Cow<'_, str> = if text.contains('\r') {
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
    let had_dangling = parse_and_emit_lines(
        &mut b,
        &lines,
        streaming,
        false,
        &mut features,
        &mut feature_mask,
        &mut list_items,
        &mut quote_lines,
    );
    if features.has_markdown() || (streaming && had_dangling) {
        Some(b.build())
    } else {
        None
    }
}

/// Render Markdown & LaTeX math in regular translation output into styled `RichText`.
pub fn render_translation_markdown(text: &str, streaming: bool) -> RichText {
    render_translation_markdown_if_needed(text, streaming)
        .unwrap_or_else(|| RichText::plain(text))
}

/// Session-scoped incremental Markdown parser with closed-block prefix caching and
/// single-pass [`DocFeatures`] bitmask accumulation.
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
            parse_and_emit_lines(
                &mut b,
                &commit_lines,
                false,
                true,
                &mut self.committed_features,
                &mut self.committed_feature_mask,
                &mut self.committed_list_items,
                &mut self.committed_quote_lines,
            );
            // Safe commit boundary always lies immediately after a blank line.
            b.push_blank_line();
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
        let tail_dangling = parse_and_emit_lines(
            &mut b,
            &tail_lines,
            streaming,
            false,
            &mut total_features,
            &mut total_feature_mask,
            &mut total_list_items,
            &mut total_quote_lines,
        );

        let should_render = total_features.has_markdown() || (streaming && tail_dangling);
        if should_render {
            (b.build(), total_features)
        } else {
            (RichText::plain(raw), total_features)
        }
    }

    /// Incrementally update and return [`DocFeatures`] by scanning only newly appended blocks.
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
            let mut scratch = RichBuilder::new();
            parse_and_emit_lines(
                &mut scratch,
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
        let mut scratch = RichBuilder::new();
        parse_and_emit_lines(
            &mut scratch,
            &tail_lines,
            false,
            false,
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

        let compact_mul = "算式 2*3*4 = 24 保持原样";
        assert!(!has_markdown_syntax(compact_mul));
        assert_eq!(render_translation_markdown(compact_mul, false).text, compact_mul);

        // Fast byte prefilter still detects pure numbered lists with no other markdown bytes
        let numbered = "1. 第一步\n2. 第二步";
        assert!(has_markdown_syntax(numbered));
        let rt_num = render_translation_markdown_if_needed(numbered, false)
            .expect("numbered list must trigger markdown render");
        assert!(rt_num.spans.iter().any(|s| s.styles == InlineStyle::ACCENT));
        assert!(has_rich_preview_content(numbered));
    }

    #[test]
    fn cjk_punctuation_adjacent_bold_parses_reliably_under_pulldown_cmark() {
        let cases = [
            ("中文**（重点）**测试", "中文（重点）测试", "（重点）"),
            ("**重点！**继续阅读", "重点！继续阅读", "重点！"),
            ("查看**「核心原理」**。完毕", "查看「核心原理」。完毕", "「核心原理」"),
            ("保留代码 `**raw**` 且强调**（核心）**词", "保留代码 **raw** 且强调（核心）词", "（核心）"),
        ];
        for (input, expected_text, expected_bold) in cases {
            assert!(has_markdown_syntax(input), "expected markdown for {input}");
            let rt = render_translation_markdown(input, false);
            assert_eq!(rt.text, expected_text, "mismatch for {input}");
            let has_bold = rt.spans.iter().any(|s| {
                let txt: String = rt.text.chars().skip(s.start).take(s.end - s.start).collect();
                txt == expected_bold && s.styles.contains(InlineStyle::BOLD)
            });
            assert!(
                has_bold,
                "expected `{expected_bold}` to be BOLD in `{}` (spans: {:?})",
                rt.text, rt.spans
            );
        }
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
