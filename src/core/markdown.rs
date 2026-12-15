//! Streaming-safe rich Markdown, LaTeX math prettier, and monospace table/code renderer
//! for regular translations.
//!
//! Converts common LLM translation Markdown (fenced code blocks, inline code, LaTeX math,
//! GFM pipe tables, ATX headings H1–H6, blockquotes, bullet/task/numbered lists, links,
//! bold, italic, strikethrough) into styled `RichText` while leaving plain prose,
//! currency (`$100`, `$50 to $80`), arithmetic (`2 * 3 * 4`), `snake_case`, and Python
//! dunder identifiers (`__init__`) completely untouched.

use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};

const MAX_MATH_DEPTH: usize = 32;

pub(crate) const LATEX_MATH_ENVS: &[&str] = &[
    "equation",
    "equation*",
    "align",
    "align*",
    "aligned",
    "gather",
    "gather*",
    "gathered",
    "multline",
    "multline*",
    "eqnarray",
    "eqnarray*",
    "flalign",
    "flalign*",
    "alignat",
    "alignat*",
    "split",
    "cases",
    "dcases",
    "rcases",
    "matrix",
    "pmatrix",
    "bmatrix",
    "Bmatrix",
    "vmatrix",
    "Vmatrix",
    "smallmatrix",
    "array",
];

const DUNDER_IDENTIFIERS: &[&str] = &[
    "init",
    "new",
    "del",
    "repr",
    "str",
    "bytes",
    "format",
    "lt",
    "le",
    "eq",
    "ne",
    "gt",
    "ge",
    "hash",
    "bool",
    "getattr",
    "getattribute",
    "setattr",
    "delattr",
    "dir",
    "get",
    "set",
    "delete",
    "slots",
    "call",
    "len",
    "getitem",
    "setitem",
    "delitem",
    "missing",
    "iter",
    "reversed",
    "contains",
    "add",
    "sub",
    "mul",
    "matmul",
    "truediv",
    "floordiv",
    "mod",
    "divmod",
    "pow",
    "lshift",
    "rshift",
    "and",
    "xor",
    "or",
    "enter",
    "exit",
    "await",
    "aiter",
    "anext",
    "aenter",
    "aexit",
    "main",
    "name",
    "doc",
    "dict",
    "class",
    "bases",
    "mro",
    "module",
    "qualname",
    "annotations",
    "file",
    "path",
    "package",
    "spec",
    "loader",
    "cached",
    "all",
    "version",
    "author",
    "future",
    "debug",
    "builtins",
    "import",
    "pycache",
    "proto",
    "FILE",
    "LINE",
    "DATE",
    "TIME",
    "STDC",
    "VA_ARGS",
    "FUNC",
    "func",
    "FUNCTION",
    "PRETTY_FUNCTION",
    "COUNTER",
    "cplusplus",
    "attribute",
    "asm",
    "inline",
    "restrict",
    "typeof",
    "aligned",
    "packed",
];

struct RichBuilder {
    text: String,
    char_len: usize,
    spans: Vec<StyleSpan>,
    pending_newlines: usize,
}

impl RichBuilder {
    fn new() -> Self {
        Self {
            text: String::new(),
            char_len: 0,
            spans: Vec::new(),
            pending_newlines: 0,
        }
    }

    fn has_content(&self) -> bool {
        self.char_len > 0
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

    fn push(&mut self, s: &str, style: InlineStyle) {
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

    fn end_line(&mut self) {
        if self.has_content() {
            self.pending_newlines = self.pending_newlines.max(1);
        }
    }

    fn push_blank_line(&mut self) {
        if self.has_content() {
            self.pending_newlines = (self.pending_newlines + 1).min(2);
        }
    }

    fn build(self) -> RichText {
        RichText::new(self.text, self.spans)
    }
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
    if text.is_empty() {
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
        if parse_bullet_item(line).is_some() || parse_numbered_item(line).is_some() {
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
    if text.is_empty() {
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
        if parse_bullet_item(line).is_some() || parse_numbered_item(line).is_some() {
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
    if text.is_empty() {
        return RichText::plain("");
    }

    if !has_markdown_syntax(text) && (!streaming || !has_streaming_dangling_syntax(text)) {
        return RichText::plain(text);
    }

    let normalized = if text.contains('\r') {
        std::borrow::Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        std::borrow::Cow::Borrowed(text)
    };

    let lines: Vec<&str> = normalized.split('\n').collect();
    let total_lines = lines.len();
    let mut b = RichBuilder::new();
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
        if let Some(next_idx) =
            try_emit_unclosed_display_math(&mut b, &lines, idx, streaming)
        {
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
            let content_before = b.char_len;
            append_inline_markdown(
                &mut b,
                heading_content,
                InlineStyle::HEADING.union(InlineStyle::BOLD),
                streaming && is_last,
            );
            if b.char_len > content_before {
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
        let content_before = b.char_len;
        append_inline_markdown(&mut b, raw_line, InlineStyle::NONE, streaming && is_last);
        if b.char_len > content_before {
            b.end_line();
        }
        idx += 1;
    }

    b.build()
}

// ---------------------------------------------------------------------------
// Block-level Parsers
// ---------------------------------------------------------------------------

fn parse_fence_open(trimmed: &str) -> Option<(char, usize, &str)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    let rest = &trimmed[count..];
    // Per CommonMark, backtick fence info strings cannot contain backticks (avoids ```inline```)
    if first == '`' && rest.contains('`') {
        return None;
    }
    let lang = rest.split_whitespace().next().unwrap_or("");
    Some((first, count, lang))
}

fn is_fence_close(trimmed: &str, fence_ch: char, fence_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == fence_ch).count();
    count >= fence_len && trimmed[count..].trim().is_empty()
}

fn is_partial_fence_marker(trimmed: &str, fence_ch: char, fence_len: usize) -> bool {
    !trimmed.is_empty()
        && trimmed.len() < fence_len
        && trimmed.chars().all(|c| c == fence_ch)
}

fn is_streaming_dangling_line(trimmed: &str) -> bool {
    matches!(
        trimmed,
        "`" | "``" | "~~" | "#" | "##" | "###" | "####" | "#####" | "######" | "**" | "***"
    )
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let first = match trimmed.chars().next() {
        Some(c @ ('-' | '*' | '_')) => c,
        _ => return false,
    };
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch == first {
            count += 1;
        } else if ch != ' ' && ch != '\t' {
            return false;
        }
    }
    count >= 3
}

fn parse_atx_heading(raw_line: &str) -> Option<&str> {
    let lead_spaces = raw_line.bytes().take_while(|&b| b == b' ').count();
    if lead_spaces > 3 {
        return None;
    }
    let s = &raw_line[lead_spaces..];
    let hashes = s.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &s[hashes..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let content = rest.trim();
    if content.is_empty() {
        return None;
    }
    // Strip optional closing ATX hashes (`## Title ##`)
    let content = content.trim_end_matches('#').trim_end();
    if content.is_empty() {
        None
    } else {
        Some(content)
    }
}

fn parse_blockquote(raw_line: &str) -> Option<&str> {
    let trimmed_start = raw_line.trim_start_matches([' ', '\t']);
    let rest = trimmed_start.strip_prefix('>')?;
    if let Some(after_sp) = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('\t')) {
        if !after_sp.trim().is_empty() {
            return Some(after_sp);
        }
    }
    None
}

fn extract_indent(raw_line: &str) -> (String, &str) {
    let mut indent = String::new();
    let mut byte_idx = 0usize;
    for (bi, ch) in raw_line.char_indices() {
        match ch {
            ' ' => {
                indent.push(' ');
                byte_idx = bi + 1;
            }
            '\t' => {
                indent.push_str("  ");
                byte_idx = bi + 1;
            }
            _ => break,
        }
    }
    (indent, &raw_line[byte_idx..])
}

fn parse_bullet_item(raw_line: &str) -> Option<(String, &str)> {
    let (indent, rest) = extract_indent(raw_line);
    if is_horizontal_rule(rest.trim()) {
        return None;
    }
    let after = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
        .or_else(|| rest.strip_prefix("-\t"))
        .or_else(|| rest.strip_prefix("*\t"))
        .or_else(|| rest.strip_prefix("+\t"))?;
    if after.trim().is_empty() {
        return None;
    }
    Some((indent, after))
}

fn parse_task_list_prefix(content: &str) -> Option<(bool, &str)> {
    if let Some(rest) = content
        .strip_prefix("[ ] ")
        .or_else(|| content.strip_prefix("[ ]\t"))
    {
        return Some((false, rest));
    }
    if content == "[ ]" {
        return Some((false, ""));
    }
    if let Some(rest) = content
        .strip_prefix("[x] ")
        .or_else(|| content.strip_prefix("[X] "))
        .or_else(|| content.strip_prefix("[x]\t"))
        .or_else(|| content.strip_prefix("[X]\t"))
    {
        return Some((true, rest));
    }
    if content == "[x]" || content == "[X]" {
        return Some((true, ""));
    }
    None
}

fn parse_numbered_item(raw_line: &str) -> Option<(String, &str, &str)> {
    let (indent, rest) = extract_indent(raw_line);
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if !(1..=3).contains(&digits) {
        return None;
    }
    let after_digits = &rest[digits..];
    let content = after_digits
        .strip_prefix(". ")
        .or_else(|| after_digits.strip_prefix(".\t"))?;
    if content.trim().is_empty() {
        return None;
    }
    let marker = &rest[..digits + 1]; // e.g. "1."
    Some((indent, marker, content))
}

// ---------------------------------------------------------------------------
// Display Math Block Detection & Unclosed Streaming Safety
// ---------------------------------------------------------------------------

fn is_latex_math_env(name: &str) -> bool {
    LATEX_MATH_ENVS.contains(&name)
}

fn parse_begin_math_env_prefix(s: &str) -> Option<(&str, &str)> {
    let rest = s.strip_prefix("\\begin{")?;
    let end_brace = rest.find('}')?;
    let env = &rest[..end_brace];
    if is_latex_math_env(env) {
        Some((env, &rest[end_brace + 1..]))
    } else {
        None
    }
}

fn find_unescaped_marker(s: &str, marker: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = s[from..].find(marker) {
        let pos = from + rel;
        let mut bs = 0usize;
        let mut k = pos;
        while k > 0 && bytes[k - 1] == b'\\' {
            bs += 1;
            k -= 1;
        }
        if bs.is_multiple_of(2) {
            return Some(pos);
        }
        from = pos + marker.len();
    }
    None
}

/// Detect standalone single-line or multi-line display math blocks:
/// - `$$...$$` (when `$$` opens the line and closes at end of this or a later line)
/// - `\[...\]` (when `\[` opens the line and closes at end of this or a later line)
/// - `\begin{ENV}...\end{ENV}` for LaTeX math environments (`equation*`, `align*`, etc.)
fn parse_display_math_block(lines: &[&str], idx: usize) -> Option<(String, usize)> {
    let trimmed = lines[idx].trim();

    // 1. `$$ ... $$`
    if let Some(after_open) = trimmed.strip_prefix("$$") {
        // Single-line `$$...$$` where closing `$$` is at end of trimmed line
        if let Some(close_pos) = find_unescaped_marker(after_open, "$$") {
            let inner = after_open[..close_pos].trim();
            let trailing = after_open[close_pos + 2..].trim();
            if !inner.is_empty() && trailing.is_empty() {
                return Some((inner.to_string(), idx + 1));
            }
            // If trailing prose exists on the same line, let inline math handle it
            return None;
        }
        // Multi-line `$$ ... \n ... $$`
        let mut collected = Vec::new();
        if !after_open.trim().is_empty() {
            collected.push(after_open.trim());
        }
        for (j, &line_j) in lines.iter().enumerate().skip(idx + 1) {
            let tj = line_j.trim();
            if let Some(close_pos) = find_unescaped_marker(tj, "$$") {
                let before = tj[..close_pos].trim();
                let trailing = tj[close_pos + 2..].trim();
                if trailing.is_empty() {
                    if !before.is_empty() {
                        collected.push(before);
                    }
                    let body = collected.join("\n");
                    if !body.trim().is_empty() {
                        return Some((body, j + 1));
                    }
                    return None;
                }
            }
            collected.push(line_j);
        }
        return None;
    }

    // 2. `\[ ... \]`
    if let Some(after_open) = trimmed.strip_prefix("\\[") {
        if let Some(close_pos) = find_unescaped_marker(after_open, "\\]") {
            let inner = after_open[..close_pos].trim();
            let trailing = after_open[close_pos + 2..].trim();
            if !inner.is_empty() && trailing.is_empty() {
                return Some((inner.to_string(), idx + 1));
            }
            return None;
        }
        let mut collected = Vec::new();
        if !after_open.trim().is_empty() {
            collected.push(after_open.trim());
        }
        for (j, &line_j) in lines.iter().enumerate().skip(idx + 1) {
            let tj = line_j.trim();
            if let Some(close_pos) = find_unescaped_marker(tj, "\\]") {
                let before = tj[..close_pos].trim();
                let trailing = tj[close_pos + 2..].trim();
                if trailing.is_empty() {
                    if !before.is_empty() {
                        collected.push(before);
                    }
                    let body = collected.join("\n");
                    if !body.trim().is_empty() {
                        return Some((body, j + 1));
                    }
                    return None;
                }
            }
            collected.push(line_j);
        }
        return None;
    }

    // 3. Standalone `\begin{env}...\end{env}`
    if let Some((env, after_open)) = parse_begin_math_env_prefix(trimmed) {
        let end_tag = format!("\\end{{{env}}}");
        if let Some(close_pos) = after_open.find(&end_tag) {
            let trailing = after_open[close_pos + end_tag.len()..].trim();
            if trailing.is_empty() {
                return Some((trimmed.to_string(), idx + 1));
            }
            return None;
        }
        let mut collected = vec![trimmed];
        for (j, &line_j) in lines.iter().enumerate().skip(idx + 1) {
            let tj = line_j.trim();
            if let Some(close_pos) = tj.find(&end_tag) {
                let trailing = tj[close_pos + end_tag.len()..].trim();
                if trailing.is_empty() {
                    collected.push(tj);
                    return Some((collected.join("\n"), j + 1));
                }
            }
            collected.push(line_j);
        }
    }

    None
}

/// Safely handle an unclosed display math opener (`$$`, `\[`, or `\begin{env}`) at block level.
/// Leaves the unclosed math region cleanly intact/muted without crashing, stripping `*`/`_`,
/// or eating surrounding prose after a blank line.
fn try_emit_unclosed_display_math(
    b: &mut RichBuilder,
    lines: &[&str],
    idx: usize,
    streaming: bool,
) -> Option<usize> {
    let trimmed = lines[idx].trim();
    let is_unclosed_opener = (trimmed.starts_with("$$")
        && find_unescaped_marker(&trimmed[2..], "$$").is_none())
        || (trimmed.starts_with("\\[") && find_unescaped_marker(&trimmed[2..], "\\]").is_none())
        || parse_begin_math_env_prefix(trimmed).is_some_and(|(env, rest)| {
            let end_tag = format!("\\end{{{env}}}");
            !rest.contains(&end_tag)
        });

    if !is_unclosed_opener {
        return None;
    }

    let style = if streaming {
        InlineStyle::MUTED
    } else {
        InlineStyle::NONE
    };

    // During streaming, only absorb trailing formula lines up to the first blank line so we
    // never swallow subsequent prose paragraphs.
    if streaming {
        let mut j = idx;
        while j < lines.len() {
            if j > idx && lines[j].trim().is_empty() {
                break;
            }
            b.push(lines[j], style);
            b.end_line();
            j += 1;
        }
        return Some(j);
    }

    // Non-streaming unclosed opener: leave this single line verbatim without mangling `*` or `_`
    b.push(lines[idx], InlineStyle::NONE);
    b.end_line();
    Some(idx + 1)
}

// ---------------------------------------------------------------------------
// GFM Pipe Table Parser & Monospace Aligned Renderer
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum TableAlign {
    Left,
    Center,
    Right,
}

struct GfmTable {
    headers: Vec<String>,
    aligns: Vec<TableAlign>,
    rows: Vec<Vec<String>>,
}

/// Split a GFM table row on unescaped `|` outside backtick code spans and LaTeX math spans.
fn split_table_row(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.contains('|') {
        return None;
    }

    let chars: Vec<char> = trimmed.chars().collect();
    let n = chars.len();
    let mut cells: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;

    let has_leading_pipe = chars[0] == '|';
    let mut has_trailing_pipe = false;

    while i < n {
        // Protect inline code `` `...` ``
        if chars[i] == '`' {
            let ticks = count_run(&chars, i, '`');
            if ticks <= 2 {
                if let Some(close) = find_backtick_close(&chars, i + ticks, ticks) {
                    for &ch in &chars[i..close + ticks] {
                        cur.push(ch);
                    }
                    i = close + ticks;
                    continue;
                }
            }
        }

        // Protect inline LaTeX math (e.g. $|x|$) so `|` inside math never splits table columns
        if let Some((_, _, full_end, _)) = match_inline_math_chars(&chars, i) {
            for &ch in &chars[i..full_end] {
                cur.push(ch);
            }
            i = full_end;
            continue;
        }

        // Escaped pipe `\|`
        if chars[i] == '\\' && i + 1 < n && chars[i + 1] == '|' {
            cur.push('|');
            i += 2;
            continue;
        }

        if chars[i] == '|' {
            if i + 1 == n {
                has_trailing_pipe = true;
            }
            cells.push(cur.trim().to_string());
            cur.clear();
            i += 1;
            continue;
        }

        cur.push(chars[i]);
        i += 1;
    }

    if !has_trailing_pipe {
        cells.push(cur.trim().to_string());
    }

    if has_leading_pipe && !cells.is_empty() && cells[0].is_empty() {
        cells.remove(0);
    }

    if cells.is_empty() {
        return None;
    }
    if !has_leading_pipe && !has_trailing_pipe && cells.len() < 2 {
        return None;
    }
    Some(cells)
}

fn parse_table_separator(line: &str, expected_cols: usize) -> Option<Vec<TableAlign>> {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.contains('-') {
        return None;
    }
    if expected_cols == 1 && !trimmed.contains('|') {
        return None;
    }
    let cells = split_table_row(trimmed)?;
    if cells.len() != expected_cols || cells.is_empty() {
        return None;
    }

    let mut aligns = Vec::with_capacity(cells.len());
    for cell in &cells {
        let c = cell.trim();
        if c.is_empty() {
            return None;
        }
        let left_colon = c.starts_with(':');
        let right_colon = c.ends_with(':') && c.len() > 1;
        let start = usize::from(left_colon);
        let end = c.len() - usize::from(right_colon);
        if end <= start {
            return None;
        }
        let dashes = &c[start..end];
        if !dashes.bytes().all(|b| b == b'-') {
            return None;
        }
        if expected_cols == 1 && dashes.len() < 3 {
            return None;
        }
        let align = match (left_colon, right_colon) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        };
        aligns.push(align);
    }

    Some(aligns)
}

fn parse_gfm_table(lines: &[&str], idx: usize) -> Option<(GfmTable, usize)> {
    if idx + 1 >= lines.len() {
        return None;
    }
    let header_line = lines[idx];
    let sep_line = lines[idx + 1];

    let headers = split_table_row(header_line)?;
    let aligns = parse_table_separator(sep_line, headers.len())?;

    let mut rows = Vec::new();
    let mut next_idx = idx + 2;
    while next_idx < lines.len() {
        let row_line = lines[next_idx];
        let trimmed = row_line.trim();
        if trimmed.is_empty()
            || !trimmed.contains('|')
            || parse_fence_open(trimmed).is_some()
            || parse_atx_heading(row_line).is_some()
            || is_horizontal_rule(trimmed)
        {
            break;
        }
        if let Some(cells) = split_table_row(row_line) {
            rows.push(cells);
            next_idx += 1;
        } else {
            break;
        }
    }

    Some((
        GfmTable {
            headers,
            aligns,
            rows,
        },
        next_idx,
    ))
}

fn clean_table_cell(raw: &str) -> String {
    let mut b = RichBuilder::new();
    append_inline_markdown(&mut b, raw.trim(), InlineStyle::NONE, false);
    b.build().text.replace('\n', " ")
}

fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    // Combining diacritical marks & math combining marks occupy 0 cells
    if matches!(
        cp,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
    ) {
        return 0;
    }
    // CJK, Kana, Hangul, Fullwidth punctuation & symbols occupy 2 cells in Consolas
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

fn display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

fn pad_cell(text: &str, target_w: usize, align: TableAlign) -> String {
    let w = display_width(text);
    if w >= target_w {
        return text.to_string();
    }
    let pad = target_w - w;
    match align {
        TableAlign::Left => {
            let mut out = String::with_capacity(text.len() + pad);
            out.push_str(text);
            for _ in 0..pad {
                out.push(' ');
            }
            out
        }
        TableAlign::Right => {
            let mut out = String::with_capacity(text.len() + pad);
            for _ in 0..pad {
                out.push(' ');
            }
            out.push_str(text);
            out
        }
        TableAlign::Center => {
            let left = pad / 2;
            let right = pad - left;
            let mut out = String::with_capacity(text.len() + pad);
            for _ in 0..left {
                out.push(' ');
            }
            out.push_str(text);
            for _ in 0..right {
                out.push(' ');
            }
            out
        }
    }
}

fn emit_gfm_table(b: &mut RichBuilder, table: &GfmTable) {
    let clean_headers: Vec<String> = table.headers.iter().map(|c| clean_table_cell(c)).collect();
    let clean_rows: Vec<Vec<String>> = table
        .rows
        .iter()
        .map(|row| row.iter().map(|c| clean_table_cell(c)).collect())
        .collect();

    let mut num_cols = clean_headers.len();
    for row in &clean_rows {
        num_cols = num_cols.max(row.len());
    }
    if num_cols == 0 {
        return;
    }

    let mut col_widths = vec![1usize; num_cols];
    for (ci, cell) in clean_headers.iter().enumerate() {
        col_widths[ci] = col_widths[ci].max(display_width(cell));
    }
    for row in &clean_rows {
        for (ci, cell) in row.iter().enumerate() {
            col_widths[ci] = col_widths[ci].max(display_width(cell));
        }
    }

    let format_row = |cells: &[String]| -> String {
        let mut line = String::from("  ");
        for (ci, &w) in col_widths.iter().enumerate() {
            if ci > 0 {
                line.push_str(" │ ");
            }
            let text = cells.get(ci).map(String::as_str).unwrap_or("");
            let align = table.aligns.get(ci).copied().unwrap_or(TableAlign::Left);
            line.push_str(&pad_cell(text, w, align));
        }
        line
    };

    // Header row
    let header_line = format_row(&clean_headers);
    b.push(&header_line, InlineStyle::CODE_BLOCK.union(InlineStyle::BOLD));
    b.end_line();

    // Divider row
    let mut sep_line = String::from("  ");
    for (ci, &w) in col_widths.iter().enumerate() {
        if ci > 0 {
            sep_line.push_str("─┼─");
        }
        for _ in 0..w {
            sep_line.push('─');
        }
    }
    b.push(&sep_line, InlineStyle::CODE_BLOCK.union(InlineStyle::MUTED));
    b.end_line();

    // Body rows
    for row in &clean_rows {
        let row_line = format_row(row);
        b.push(&row_line, InlineStyle::CODE_BLOCK);
        b.end_line();
    }
}

// ---------------------------------------------------------------------------
// Inline Math & HTML Table Detection Helpers
// ---------------------------------------------------------------------------

fn is_escaped(chars: &[char], idx: usize) -> bool {
    let mut bs = 0usize;
    let mut k = idx;
    while k > 0 && chars[k - 1] == '\\' {
        bs += 1;
        k -= 1;
    }
    bs % 2 == 1
}

/// Currency-safe inline `$...$` classifier aligned with `glossary::scan_latex_math`.
fn looks_like_inline_math(inner: &str) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() || trimmed.len() > 400 {
        return false;
    }
    // Reject leading/trailing whitespace inside `$ ... $` (commonly spans two currency values)
    if inner.starts_with(char::is_whitespace) || inner.ends_with(char::is_whitespace) {
        return false;
    }
    // Reject dangling open paren at end (e.g. `$50 ($x=1$)`)
    if trimmed.ends_with('(') {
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
    // Any Unicode Greek or mathematical operator symbol
    if trimmed.chars().any(|c| {
        matches!(
            c,
            'α'..='ω'
                | 'Α'..='Ω'
                | '∞'
                | '∑'
                | '∏'
                | '∫'
                | '≤'
                | '≥'
                | '≠'
                | '≈'
                | '±'
                | '×'
                | '·'
                | '÷'
                | '∈'
                | '∉'
                | '⊂'
                | '⊆'
                | '∪'
                | '∩'
                | '∀'
                | '∃'
                | '∂'
                | '∇'
                | '√'
                | '→'
                | '←'
                | '↔'
                | '⇒'
                | '⇔'
        )
    }) {
        return true;
    }
    // Math operators, sub/superscripts, braces, parens, or subtraction between math tokens
    let has_math_sym = trimmed.bytes().any(|b| {
        matches!(
            b,
            b'^' | b'_'
                | b'='
                | b'<'
                | b'>'
                | b'+'
                | b'*'
                | b'/'
                | b'{'
                | b'}'
                | b'('
                | b')'
                | b'|'
                | b'\''
        )
    }) || (trimmed.contains('-')
        && (!trimmed.as_bytes()[0].is_ascii_digit()
            || trimmed.bytes().any(|b| b.is_ascii_alphabetic())));
    if !has_math_sym {
        return false;
    }
    // Guard against multi-word English prose spanned between two currency `$` symbols
    let word_count = trimmed
        .split_whitespace()
        .filter(|w| w.len() >= 3 && w.bytes().all(|b| b.is_ascii_alphabetic()))
        .count();
    word_count <= 2
}

/// Match a closed inline or embedded-display LaTeX math span starting at `chars[i]`.
/// Returns `Some((content_start, content_end, full_end, is_display))`.
fn match_inline_math_chars(chars: &[char], i: usize) -> Option<(usize, usize, usize, bool)> {
    let n = chars.len();
    if i >= n {
        return None;
    }

    // 1. Embedded display math: `$$...$$`
    if chars[i] == '$' && i + 1 < n && chars[i + 1] == '$' && !is_escaped(chars, i) {
        let mut j = i + 2;
        while j + 1 < n {
            if chars[j] == '$' && chars[j + 1] == '$' && !is_escaped(chars, j) {
                let has_non_ws = chars[i + 2..j].iter().any(|c| !c.is_whitespace());
                if has_non_ws {
                    return Some((i + 2, j, j + 2, true));
                }
                return None;
            }
            j += 1;
        }
        return None;
    }

    // 2. Embedded display math: `\[...\]`
    if chars[i] == '\\' && i + 1 < n && chars[i + 1] == '[' && !is_escaped(chars, i) {
        let mut j = i + 2;
        while j + 1 < n {
            if chars[j] == '\\' && chars[j + 1] == ']' && !is_escaped(chars, j) {
                let has_non_ws = chars[i + 2..j].iter().any(|c| !c.is_whitespace());
                if has_non_ws {
                    return Some((i + 2, j, j + 2, true));
                }
                return None;
            }
            j += 1;
        }
        return None;
    }

    // 3. Inline math: `\(...\)`
    if chars[i] == '\\' && i + 1 < n && chars[i + 1] == '(' && !is_escaped(chars, i) {
        let mut j = i + 2;
        while j + 1 < n {
            if chars[j] == '\\' && chars[j + 1] == ')' && !is_escaped(chars, j) {
                let has_non_ws = chars[i + 2..j].iter().any(|c| !c.is_whitespace());
                if has_non_ws {
                    return Some((i + 2, j, j + 2, false));
                }
                return None;
            }
            j += 1;
        }
        return None;
    }

    // 4. Inline LaTeX math environment `\begin{equation*}...\end{equation*}` on one line
    if chars[i] == '\\' && !is_escaped(chars, i) && i + 7 < n {
        let prefix: String = chars[i..(i + 7).min(n)].iter().collect();
        if prefix == "\\begin{" {
            if let Some(rel_close) = chars[i + 7..].iter().position(|&c| c == '}') {
                let env: String = chars[i + 7..i + 7 + rel_close].iter().collect();
                if is_latex_math_env(&env) {
                    let end_pat: Vec<char> = format!("\\end{{{env}}}").chars().collect();
                    let search_from = i + 7 + rel_close + 1;
                    if search_from + end_pat.len() <= n {
                        for j in search_from..=(n - end_pat.len()) {
                            if chars[j..j + end_pat.len()] == end_pat[..] {
                                let full_end = j + end_pat.len();
                                return Some((i, full_end, full_end, true));
                            }
                        }
                    }
                }
            }
        }
    }

    // 5. Currency-safe inline math: `$...$`
    if chars[i] == '$'
        && !is_escaped(chars, i)
        && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())
        && i + 1 < n
        && chars[i + 1] != '$'
    {
        let mut j = i + 1;
        while j < n {
            if chars[j] == '$' && !is_escaped(chars, j) {
                let next_is_digit = j + 1 < n && chars[j + 1].is_ascii_digit();
                let next_is_dollar = j + 1 < n && chars[j + 1] == '$';
                if !next_is_digit && !next_is_dollar && j > i + 1 {
                    let inner: String = chars[i + 1..j].iter().collect();
                    if looks_like_inline_math(&inner) {
                        return Some((i + 1, j, j + 1, false));
                    }
                }
                break;
            }
            j += 1;
        }
    }

    None
}

/// Detect an unclosed trailing math opener (`$$`, `\[`, `\(`, `\begin{env}`, or math-like `$`)
/// so streaming never crashes, never eats prior prose, and never lets emphasis corrupt `*` or `_`.
fn is_unclosed_math_opener_at(chars: &[char], i: usize, allow_single_dollar: bool) -> bool {
    let n = chars.len();
    if i >= n {
        return false;
    }

    // Unclosed `$$`, `\[`, `\(`
    if chars[i] == '$' && i + 1 < n && chars[i + 1] == '$' && !is_escaped(chars, i) {
        return match_inline_math_chars(chars, i).is_none();
    }
    if chars[i] == '\\'
        && i + 1 < n
        && matches!(chars[i + 1], '[' | '(')
        && !is_escaped(chars, i)
    {
        return match_inline_math_chars(chars, i).is_none();
    }
    // Unclosed `\begin{equation*}` etc.
    if chars[i] == '\\' && !is_escaped(chars, i) && i + 7 < n {
        let prefix: String = chars[i..(i + 7).min(n)].iter().collect();
        if prefix == "\\begin{" {
            if let Some(rel_close) = chars[i + 7..].iter().position(|&c| c == '}') {
                let env: String = chars[i + 7..i + 7 + rel_close].iter().collect();
                if is_latex_math_env(&env) {
                    return match_inline_math_chars(chars, i).is_none();
                }
            }
        }
    }

    // Unclosed `$` — only when streaming at tail, distinguishing math from currency/env vars
    if allow_single_dollar
        && chars[i] == '$'
        && !is_escaped(chars, i)
        && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())
        && (i + 1 == n || chars[i + 1] != '$')
    {
        if match_inline_math_chars(chars, i).is_some() {
            return false;
        }
        let rest = &chars[i + 1..];
        if rest.is_empty() {
            return true;
        }
        // Reject currency patterns (`$100`, `$50.25`, `$ 50`)
        if rest[0].is_whitespace() || rest[0].is_ascii_digit() {
            return false;
        }
        // Reject shell env vars like `$HOME_DIR ` followed by prose
        let ident_len = rest
            .iter()
            .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || **c == '_')
            .count();
        if ident_len >= 2 && (ident_len == rest.len() || rest[ident_len].is_whitespace()) {
            return false;
        }
        // Unambiguous LaTeX / formula tokens in the partial tail
        if rest
            .iter()
            .any(|&c| matches!(c, '\\' | '^' | '_' | '{' | '}' | '=' | '+' | '<' | '>' | '*'))
        {
            return true;
        }
        // Single variable being typed right at the tail (e.g. `$x`)
        if rest.len() == 1 && rest[0].is_ascii_alphabetic() {
            return true;
        }
    }

    false
}

fn line_has_inline_math_or_html_table(line: &str) -> bool {
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        if chars[i] == '`' {
            let ticks = count_run(&chars, i, '`');
            if ticks <= 2 {
                if let Some(close) = find_backtick_close(&chars, i + ticks, ticks) {
                    i = close + ticks;
                    continue;
                }
            }
            i += ticks;
            continue;
        }
        if match_inline_math_chars(&chars, i).is_some() {
            return true;
        }
        if chars[i] == '<' && matches_html_table_tag(&chars, i) {
            return true;
        }
        i += 1;
    }
    false
}

fn matches_html_table_tag(chars: &[char], i: usize) -> bool {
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

// ---------------------------------------------------------------------------
// Layer 1 Unicode Math Prettier (Recursive-Descent Emitter)
// ---------------------------------------------------------------------------

fn emit_display_math_block(b: &mut RichBuilder, raw_body: &str, base_style: InlineStyle) {
    let stripped = strip_outer_math_env(raw_body.trim());
    let (env_prefix, env_suffix, body, is_cases) = stripped;

    let has_latex_breaks = body.contains("\\\\");
    let logical_lines: Vec<String> = if has_latex_breaks {
        let collapsed = body.replace('\n', " ");
        collapsed
            .split("\\\\")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        body.lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };

    if logical_lines.is_empty() {
        return;
    }

    let math_style = base_style.union(InlineStyle::MATH);
    let total = logical_lines.len();
    for (idx, line) in logical_lines.iter().enumerate() {
        b.push("  ", InlineStyle::NONE);
        if is_cases {
            b.push(if idx == 0 { "{ " } else { "  " }, math_style);
        } else if idx == 0 && !env_prefix.is_empty() {
            b.push(env_prefix, math_style);
        }
        emit_latex_math_trimmed(b, line, math_style);
        if idx + 1 == total && !env_suffix.is_empty() {
            b.push(env_suffix, math_style);
        }
        b.end_line();
    }
}

fn strip_outer_math_env(s: &str) -> (&'static str, &'static str, &str, bool) {
    let trimmed = s.trim();
    if let Some((env, after_open)) = parse_begin_math_env_prefix(trimmed) {
        let end_tag = format!("\\end{{{env}}}");
        if let Some(body) = after_open.strip_suffix(&end_tag) {
            let body = body.trim();
            return match env {
                "cases" | "dcases" | "rcases" => ("", "", body, true),
                "pmatrix" => ("( ", " )", body, false),
                "bmatrix" => ("[ ", " ]", body, false),
                "Bmatrix" => ("{ ", " }", body, false),
                "vmatrix" => ("| ", " |", body, false),
                "Vmatrix" => ("‖ ", " ‖", body, false),
                _ => ("", "", body, false),
            };
        }
    }
    ("", "", trimmed, false)
}

fn emit_latex_math_trimmed(b: &mut RichBuilder, raw: &str, style: InlineStyle) {
    let mut segs: Vec<(String, InlineStyle)> = Vec::new();
    let chars: Vec<char> = raw.chars().collect();
    prettify_math_slice(&chars, style, 0, &mut segs);

    // Trim leading/trailing ASCII spaces across the emitted segments
    while let Some((first, _)) = segs.first_mut() {
        let trimmed = first.trim_start_matches(' ');
        if trimmed.len() == first.len() {
            break;
        }
        if trimmed.is_empty() {
            segs.remove(0);
        } else {
            *first = trimmed.to_string();
            break;
        }
    }
    while let Some((last, _)) = segs.last_mut() {
        let trimmed = last.trim_end_matches(' ');
        if trimmed.len() == last.len() {
            break;
        }
        if trimmed.is_empty() {
            segs.pop();
        } else {
            *last = trimmed.to_string();
            break;
        }
    }

    for (text, st) in segs {
        b.push(&text, st);
    }
}

fn push_math_seg(out: &mut Vec<(String, InlineStyle)>, text: &str, style: InlineStyle) {
    if text.is_empty() {
        return;
    }
    if let Some((prev_text, prev_style)) = out.last_mut() {
        if *prev_style == style {
            // Collapse accidental adjacent double spaces created by stripped LaTeX directives
            if text == " " && prev_text.ends_with(' ') {
                return;
            }
            prev_text.push_str(text);
            return;
        }
    }
    out.push((text.to_string(), style));
}

fn skip_math_ws(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

/// Read a balanced `{...}` group starting at `chars[i] == '{'`.
/// Returns `(inner_slice, next_idx_after_close)`.
fn read_brace_group(chars: &[char], i: usize) -> Option<(&[char], usize)> {
    if i >= chars.len() || chars[i] != '{' {
        return None;
    }
    let mut depth = 0usize;
    let mut j = i;
    while j < chars.len() {
        if chars[j] == '\\' && j + 1 < chars.len() {
            j += 2;
            continue;
        }
        if chars[j] == '{' {
            depth += 1;
        } else if chars[j] == '}' {
            depth -= 1;
            if depth == 0 {
                return Some((&chars[i + 1..j], j + 1));
            }
        }
        j += 1;
    }
    // Unclosed brace: return rest gracefully
    Some((&chars[i + 1..], chars.len()))
}

/// Read an optional `[...]` bracket argument starting at `chars[i] == '['`.
fn read_bracket_group(chars: &[char], i: usize) -> Option<(&[char], usize)> {
    if i >= chars.len() || chars[i] != '[' {
        return None;
    }
    let mut depth = 0usize;
    let mut j = i;
    while j < chars.len() {
        if chars[j] == '\\' && j + 1 < chars.len() {
            j += 2;
            continue;
        }
        if chars[j] == '[' {
            depth += 1;
        } else if chars[j] == ']' {
            depth -= 1;
            if depth == 0 {
                return Some((&chars[i + 1..j], j + 1));
            }
        }
        j += 1;
    }
    None
}

/// Read one LaTeX argument: either `{...}`, a single command (including its argument if
/// it is a 1-arg wrapper like `\mathrm{T}`), or a single character.
fn read_math_arg(chars: &[char], from: usize) -> Option<(&[char], usize)> {
    let i = skip_math_ws(chars, from);
    if i >= chars.len() {
        return None;
    }
    if chars[i] == '{' {
        return read_brace_group(chars, i);
    }
    if chars[i] == '\\' && i + 1 < chars.len() {
        if chars[i + 1].is_ascii_alphabetic() {
            let mut end = i + 1;
            while end < chars.len() && chars[end].is_ascii_alphabetic() {
                end += 1;
            }
            let cmd: String = chars[i + 1..end].iter().collect();
            if is_single_arg_math_cmd(&cmd) {
                let arg_start = skip_math_ws(chars, end);
                if let Some((_, after_arg)) = read_brace_group(chars, arg_start) {
                    return Some((&chars[i..after_arg], after_arg));
                }
            }
            return Some((&chars[i..end], end));
        }
        return Some((&chars[i..i + 2], i + 2));
    }
    Some((&chars[i..i + 1], i + 1))
}

fn is_single_arg_math_cmd(cmd: &str) -> bool {
    matches!(
        cmd,
        "text"
            | "textrm"
            | "mathrm"
            | "mathbf"
            | "mathit"
            | "mathsf"
            | "mathcal"
            | "mathfrak"
            | "mathbb"
            | "boldsymbol"
            | "bm"
            | "textbf"
            | "textit"
            | "emph"
            | "operatorname"
            | "hat"
            | "widehat"
            | "bar"
            | "overline"
            | "tilde"
            | "widetilde"
            | "vec"
            | "overrightarrow"
            | "dot"
            | "ddot"
            | "sqrt"
    )
}

fn is_atomic_math_arg(raw: &[char]) -> bool {
    let s: String = raw.iter().collect();
    let t = s.trim();
    if t.is_empty() {
        return true;
    }
    let tc: Vec<char> = t.chars().collect();
    // Single char (variable or digit)
    if tc.len() == 1 {
        return tc[0].is_alphanumeric();
    }
    // Pure unsigned integer or decimal (e.g. `10`, `2.5`)
    if tc.iter().all(|c| c.is_ascii_digit() || *c == '.') {
        return true;
    }
    // Single backslash symbol command (e.g. `\alpha`, `\pi`, `\infty`)
    if tc[0] == '\\' && tc[1..].iter().all(|c| c.is_ascii_alphabetic()) {
        return true;
    }
    // Simple variable/command with single sub/sup (e.g. `x_i`, `x^2`, `a_{i}`, `\alpha_1`)
    if let Some(pos) = tc.iter().position(|&c| c == '_' || c == '^') {
        let base = &tc[..pos];
        let rest = &tc[pos + 1..];
        let base_ok = (base.len() == 1 && base[0].is_alphanumeric())
            || (base.len() >= 2
                && base[0] == '\\'
                && base[1..].iter().all(|c| c.is_ascii_alphabetic()));
        let rest_ok = !rest.is_empty()
            && !rest.iter().any(|&c| {
                c.is_whitespace() || matches!(c, '+' | '-' | '=' | '*' | '/' | ',' | ';')
            });
        if base_ok && rest_ok {
            return true;
        }
    }
    // Wrapper around an atomic inner expression (e.g. `\mathbf{x}`, `\sqrt{x}`)
    if tc[0] == '\\' {
        let mut k = 1usize;
        while k < tc.len() && tc[k].is_ascii_alphabetic() {
            k += 1;
        }
        let cmd: String = tc[1..k].iter().collect();
        if is_single_arg_math_cmd(&cmd) {
            if let Some((inner, after)) = read_brace_group(&tc, skip_math_ws(&tc, k)) {
                if after == tc.len() {
                    return is_atomic_math_arg(inner);
                }
            }
        }
    }
    false
}

fn prettify_math_slice(
    chars: &[char],
    style: InlineStyle,
    depth: usize,
    out: &mut Vec<(String, InlineStyle)>,
) {
    if depth >= MAX_MATH_DEPTH {
        let raw: String = chars.iter().collect();
        push_math_seg(out, &raw, style);
        return;
    }

    let n = chars.len();
    let mut i = 0usize;

    while i < n {
        let ch = chars[i];

        // Collapse whitespace runs to a single space
        if ch.is_whitespace() {
            let mut j = i + 1;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            push_math_seg(out, " ", style);
            i = j;
            continue;
        }

        // Alignment tab `&` inside aligned/cases/matrix environments
        if ch == '&' {
            push_math_seg(out, " ", style);
            i += 1;
            continue;
        }

        // Superscript `^{...}` / `^x`
        if ch == '^' {
            if let Some((arg, next_i)) = read_math_arg(chars, i + 1) {
                let sup_style = style.difference(InlineStyle::SUB).union(InlineStyle::SUP);
                prettify_math_slice(arg, sup_style, depth + 1, out);
                i = next_i;
                continue;
            }
            push_math_seg(out, "^", style);
            i += 1;
            continue;
        }

        // Subscript `_{...}` / `_x`
        if ch == '_' {
            if let Some((arg, next_i)) = read_math_arg(chars, i + 1) {
                let sub_style = style.difference(InlineStyle::SUP).union(InlineStyle::SUB);
                prettify_math_slice(arg, sub_style, depth + 1, out);
                i = next_i;
                continue;
            }
            push_math_seg(out, "_", style);
            i += 1;
            continue;
        }

        // Grouping braces `{...}` -> unwrap cleanly
        if ch == '{' {
            if let Some((inner, next_i)) = read_brace_group(chars, i) {
                prettify_math_slice(inner, style, depth + 1, out);
                i = next_i;
                continue;
            }
        }
        if ch == '}' {
            i += 1;
            continue;
        }

        // LaTeX commands `\<name>` or `\<symbol>`
        if ch == '\\' && i + 1 < n {
            let next = chars[i + 1];

            // Inline `\\` line break (e.g. inside inline `\begin{matrix}` or `\(...\)`)
            if next == '\\' {
                push_math_seg(out, "; ", style);
                i += 2;
                continue;
            }

            // Punctuation / spacing control symbols
            if !next.is_ascii_alphabetic() {
                match next {
                    ',' | ';' | ':' | ' ' => push_math_seg(out, " ", style),
                    '!' => {}
                    '|' => push_math_seg(out, "‖", style),
                    '{' | '}' | '%' | '$' | '_' | '&' | '#' => {
                        let mut s = String::new();
                        s.push(next);
                        push_math_seg(out, &s, style);
                    }
                    _ => {
                        let mut s = String::new();
                        s.push(next);
                        push_math_seg(out, &s, style);
                    }
                }
                i += 2;
                continue;
            }

            // Alphabetic control sequence `\alpha`, `\frac`, `\sqrt`, ...
            let mut end = i + 1;
            while end < n && chars[end].is_ascii_alphabetic() {
                end += 1;
            }
            let cmd: String = chars[i + 1..end].iter().collect();

            // Environment tags inside inline/nested math
            if cmd == "begin" || cmd == "end" {
                let arg_start = skip_math_ws(chars, end);
                if let Some((env_chars, after_env)) = read_brace_group(chars, arg_start) {
                    let env: String = env_chars.iter().collect();
                    if cmd == "begin" {
                        match env.as_str() {
                            "cases" | "dcases" | "rcases" => push_math_seg(out, "{ ", style),
                            "pmatrix" => push_math_seg(out, "(", style),
                            "bmatrix" => push_math_seg(out, "[", style),
                            "vmatrix" => push_math_seg(out, "|", style),
                            "Vmatrix" => push_math_seg(out, "‖", style),
                            _ => {}
                        }
                    } else {
                        match env.as_str() {
                            "pmatrix" => push_math_seg(out, ")", style),
                            "bmatrix" => push_math_seg(out, "]", style),
                            "vmatrix" => push_math_seg(out, "|", style),
                            "Vmatrix" => push_math_seg(out, "‖", style),
                            _ => {}
                        }
                    }
                    i = after_env;
                    continue;
                }
            }

            // Delimiter sizing prefixes `\left`, `\right`, `\big`, etc.
            if matches!(
                cmd.as_str(),
                "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl"
                    | "Bigr" | "biggl" | "biggr" | "Biggl" | "Biggr"
            ) {
                let after = skip_math_ws(chars, end);
                // `\left.` and `\right.` are invisible null delimiters
                if (cmd == "left" || cmd == "right") && after < n && chars[after] == '.' {
                    i = after + 1;
                } else {
                    i = after;
                }
                continue;
            }

            // Formatting directives with no visual output
            if matches!(
                cmd.as_str(),
                "displaystyle"
                    | "textstyle"
                    | "scriptstyle"
                    | "scriptscriptstyle"
                    | "limits"
                    | "nolimits"
                    | "notag"
                    | "nonumber"
            ) {
                i = skip_math_ws(chars, end);
                continue;
            }

            // `\frac{a}{b}`, `\dfrac{a}{b}`, `\tfrac{a}{b}`
            if matches!(cmd.as_str(), "frac" | "dfrac" | "tfrac" | "cfrac") {
                if let Some((num, after_num)) = read_math_arg(chars, end) {
                    if let Some((den, after_den)) = read_math_arg(chars, after_num) {
                        let num_atomic = is_atomic_math_arg(num);
                        let den_atomic = is_atomic_math_arg(den);
                        if !num_atomic {
                            push_math_seg(out, "(", style);
                        }
                        prettify_math_slice(num, style, depth + 1, out);
                        if !num_atomic {
                            push_math_seg(out, ")", style);
                        }
                        push_math_seg(out, "/", style);
                        if !den_atomic {
                            push_math_seg(out, "(", style);
                        }
                        prettify_math_slice(den, style, depth + 1, out);
                        if !den_atomic {
                            push_math_seg(out, ")", style);
                        }
                        i = after_den;
                        continue;
                    }
                }
            }

            // `\sqrt[n]{x}` or `\sqrt{x}`
            if cmd == "sqrt" {
                let mut cur = skip_math_ws(chars, end);
                if let Some((root_idx, after_bracket)) = read_bracket_group(chars, cur) {
                    let sup_style = style.difference(InlineStyle::SUB).union(InlineStyle::SUP);
                    prettify_math_slice(root_idx, sup_style, depth + 1, out);
                    cur = after_bracket;
                }
                if let Some((arg, after_arg)) = read_math_arg(chars, cur) {
                    let atomic = is_atomic_math_arg(arg);
                    push_math_seg(out, "√", style);
                    if !atomic {
                        push_math_seg(out, "(", style);
                    }
                    prettify_math_slice(arg, style, depth + 1, out);
                    if !atomic {
                        push_math_seg(out, ")", style);
                    }
                    i = after_arg;
                    continue;
                }
            }

            // Text / font wrappers
            if matches!(cmd.as_str(), "text" | "textrm" | "mbox") {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    emit_latex_text_literal(arg, style, out);
                    i = after_arg;
                    continue;
                }
            }
            if matches!(
                cmd.as_str(),
                "mathrm" | "mathsf" | "mathit" | "mathcal" | "mathfrak" | "operatorname"
            ) {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    prettify_math_slice(arg, style, depth + 1, out);
                    i = after_arg;
                    continue;
                }
            }
            if matches!(cmd.as_str(), "mathbf" | "boldsymbol" | "bm" | "textbf") {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    prettify_math_slice(arg, style.union(InlineStyle::BOLD), depth + 1, out);
                    i = after_arg;
                    continue;
                }
            }
            if matches!(cmd.as_str(), "textit" | "emph") {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    prettify_math_slice(arg, style.union(InlineStyle::ITALIC), depth + 1, out);
                    i = after_arg;
                    continue;
                }
            }
            if cmd == "mathbb" {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    let s: String = arg.iter().collect();
                    if let Some(bb) = map_blackboard_bold(s.trim()) {
                        push_math_seg(out, bb, style);
                    } else {
                        prettify_math_slice(arg, style, depth + 1, out);
                    }
                    i = after_arg;
                    continue;
                }
            }

            // Combining accents (`\hat`, `\bar`, `\tilde`, `\vec`, `\dot`, `\ddot`)
            if let Some((combining, fallback_name)) = map_math_accent(&cmd) {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    let mut tmp = Vec::new();
                    prettify_math_slice(arg, style, depth + 1, &mut tmp);
                    let plain: String = tmp.iter().map(|(t, _)| t.as_str()).collect();
                    let trimmed_plain = plain.trim();
                    if trimmed_plain.chars().count() == 1 {
                        let mut accented = String::with_capacity(trimmed_plain.len() + 3);
                        accented.push_str(trimmed_plain);
                        accented.push(combining);
                        push_math_seg(out, &accented, style);
                    } else {
                        push_math_seg(out, fallback_name, style);
                        push_math_seg(out, "(", style);
                        for (t, st) in tmp {
                            push_math_seg(out, &t, st);
                        }
                        push_math_seg(out, ")", style);
                    }
                    i = after_arg;
                    continue;
                }
            }

            // Direct Unicode symbol or standard math operator name
            if let Some(sym) = map_latex_symbol(&cmd) {
                push_math_seg(out, sym, style);
                i = end;
                continue;
            }
            if let Some(op_name) = map_latex_operator(&cmd) {
                push_math_seg(out, op_name, style);
                i = end;
                continue;
            }

            // Unknown command: preserve verbatim so nothing is silently lost
            let raw_cmd: String = chars[i..end].iter().collect();
            push_math_seg(out, &raw_cmd, style);
            i = end;
            continue;
        }

        // Literal character inside math
        let mut s = String::new();
        s.push(ch);
        push_math_seg(out, &s, style);
        i += 1;
    }
}

fn emit_latex_text_literal(
    chars: &[char],
    style: InlineStyle,
    out: &mut Vec<(String, InlineStyle)>,
) {
    let mut buf = String::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && !chars[i + 1].is_ascii_alphabetic() {
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }
        buf.push(chars[i]);
        i += 1;
    }
    push_math_seg(out, &buf, style);
}

fn map_blackboard_bold(s: &str) -> Option<&'static str> {
    match s {
        "R" => Some("ℝ"),
        "N" => Some("ℕ"),
        "Z" => Some("ℤ"),
        "Q" => Some("ℚ"),
        "C" => Some("ℂ"),
        "E" => Some("𝔼"),
        "P" => Some("ℙ"),
        "H" => Some("ℍ"),
        "F" => Some("𝔽"),
        "I" => Some("𝕀"),
        _ => None,
    }
}

fn map_math_accent(cmd: &str) -> Option<(char, &'static str)> {
    match cmd {
        "hat" | "widehat" => Some(('\u{0302}', "hat")),
        "bar" | "overline" => Some(('\u{0304}', "bar")),
        "tilde" | "widetilde" => Some(('\u{0303}', "tilde")),
        "vec" | "overrightarrow" => Some(('\u{20D7}', "vec")),
        "dot" => Some(('\u{0307}', "dot")),
        "ddot" => Some(('\u{0308}', "ddot")),
        _ => None,
    }
}

fn map_latex_symbol(cmd: &str) -> Option<&'static str> {
    match cmd {
        // Lowercase Greek
        "alpha" => Some("α"),
        "beta" => Some("β"),
        "gamma" => Some("γ"),
        "delta" => Some("δ"),
        "epsilon" => Some("ϵ"),
        "varepsilon" => Some("ε"),
        "zeta" => Some("ζ"),
        "eta" => Some("η"),
        "theta" => Some("θ"),
        "vartheta" => Some("ϑ"),
        "iota" => Some("ι"),
        "kappa" => Some("κ"),
        "lambda" => Some("λ"),
        "mu" => Some("μ"),
        "nu" => Some("ν"),
        "xi" => Some("ξ"),
        "pi" => Some("π"),
        "varpi" => Some("ϖ"),
        "rho" => Some("ρ"),
        "varrho" => Some("ϱ"),
        "sigma" => Some("σ"),
        "varsigma" => Some("ς"),
        "tau" => Some("τ"),
        "upsilon" => Some("υ"),
        "phi" => Some("ϕ"),
        "varphi" => Some("φ"),
        "chi" => Some("χ"),
        "psi" => Some("ψ"),
        "omega" => Some("ω"),
        // Uppercase Greek
        "Gamma" => Some("Γ"),
        "Delta" => Some("Δ"),
        "Theta" => Some("Θ"),
        "Lambda" => Some("Λ"),
        "Xi" => Some("Ξ"),
        "Pi" => Some("Π"),
        "Sigma" => Some("Σ"),
        "Upsilon" => Some("Υ"),
        "Phi" => Some("Φ"),
        "Psi" => Some("Ψ"),
        "Omega" => Some("Ω"),
        // Relations
        "le" | "leq" | "leqslant" => Some("≤"),
        "ge" | "geq" | "geqslant" => Some("≥"),
        "ne" | "neq" => Some("≠"),
        "approx" => Some("≈"),
        "equiv" => Some("≡"),
        "sim" => Some("∼"),
        "simeq" => Some("≃"),
        "cong" => Some("≅"),
        "propto" => Some("∝"),
        "ll" => Some("≪"),
        "gg" => Some("≫"),
        "prec" => Some("≺"),
        "succ" => Some("≻"),
        "preceq" => Some("⪯"),
        "succeq" => Some("⪰"),
        "asymp" => Some("≍"),
        "doteq" => Some("≐"),
        // Binary operators
        "times" => Some("×"),
        "cdot" | "cdotp" => Some("·"),
        "pm" => Some("±"),
        "mp" => Some("∓"),
        "div" => Some("÷"),
        "ast" => Some("∗"),
        "star" => Some("⋆"),
        "circ" => Some("∘"),
        "bullet" => Some("•"),
        "oplus" => Some("⊕"),
        "otimes" => Some("⊗"),
        "odot" => Some("⊙"),
        "ominus" => Some("⊖"),
        "setminus" => Some("∖"),
        "dagger" => Some("†"),
        "ddagger" => Some("‡"),
        // Arrows
        "to" | "rightarrow" => Some("→"),
        "leftarrow" | "gets" => Some("←"),
        "leftrightarrow" => Some("↔"),
        "Rightarrow" | "implies" => Some("⇒"),
        "Leftarrow" => Some("⇐"),
        "Leftrightarrow" | "iff" => Some("⇔"),
        "mapsto" => Some("↦"),
        "uparrow" => Some("↑"),
        "downarrow" => Some("↓"),
        "updownarrow" => Some("↕"),
        "longrightarrow" => Some("⟶"),
        "longleftarrow" => Some("⟵"),
        "longleftrightarrow" => Some("⟷"),
        "Longrightarrow" => Some("⟹"),
        "Longleftarrow" => Some("⟸"),
        "Longleftrightarrow" => Some("⟺"),
        "nearrow" => Some("↗"),
        "searrow" => Some("↘"),
        "swarrow" => Some("↙"),
        "nwarrow" => Some("↖"),
        // Sets & logic
        "in" => Some("∈"),
        "notin" => Some("∉"),
        "ni" => Some("∋"),
        "subset" => Some("⊂"),
        "supset" => Some("⊃"),
        "subseteq" => Some("⊆"),
        "supseteq" => Some("⊇"),
        "subsetneq" => Some("⊊"),
        "supsetneq" => Some("⊋"),
        "cup" => Some("∪"),
        "bigcup" => Some("⋃"),
        "cap" => Some("∩"),
        "bigcap" => Some("⋂"),
        "emptyset" | "varnothing" => Some("∅"),
        "forall" => Some("∀"),
        "exists" => Some("∃"),
        "nexists" => Some("∄"),
        "neg" | "lnot" => Some("¬"),
        "land" | "wedge" => Some("∧"),
        "lor" | "vee" => Some("∨"),
        "top" => Some("⊤"),
        "bot" => Some("⊥"),
        "vdash" => Some("⊢"),
        "models" => Some("⊨"),
        "therefore" => Some("∴"),
        "because" => Some("∵"),
        // Calculus & big ops
        "infty" => Some("∞"),
        "partial" => Some("∂"),
        "nabla" => Some("∇"),
        "sum" => Some("∑"),
        "prod" => Some("∏"),
        "coprod" => Some("∐"),
        "int" => Some("∫"),
        "iint" => Some("∬"),
        "iiint" => Some("∭"),
        "oint" => Some("∮"),
        "bigoplus" => Some("⨁"),
        "bigotimes" => Some("⨂"),
        "bigvee" => Some("⋁"),
        "bigwedge" => Some("⋀"),
        // Geometry & misc
        "perp" => Some("⊥"),
        "parallel" => Some("∥"),
        "angle" => Some("∠"),
        "triangle" => Some("△"),
        "degree" => Some("°"),
        "prime" => Some("′"),
        "hbar" => Some("ℏ"),
        "ell" => Some("ℓ"),
        "Re" => Some("ℜ"),
        "Im" => Some("ℑ"),
        "wp" => Some("℘"),
        "aleph" => Some("ℵ"),
        "dots" | "ldots" | "cdots" => Some("…"),
        "vdots" => Some("⋮"),
        "ddots" => Some("⋱"),
        "langle" => Some("⟨"),
        "rangle" => Some("⟩"),
        "lfloor" => Some("⌊"),
        "rfloor" => Some("⌋"),
        "lceil" => Some("⌈"),
        "rceil" => Some("⌉"),
        "mid" => Some("∣"),
        "Vert" => Some("‖"),
        "colon" => Some(":"),
        "quad" => Some("  "),
        "qquad" => Some("    "),
        _ => None,
    }
}

fn map_latex_operator(cmd: &str) -> Option<&'static str> {
    match cmd {
        "sin" => Some("sin"),
        "cos" => Some("cos"),
        "tan" => Some("tan"),
        "cot" => Some("cot"),
        "sec" => Some("sec"),
        "csc" => Some("csc"),
        "arcsin" => Some("arcsin"),
        "arccos" => Some("arccos"),
        "arctan" => Some("arctan"),
        "sinh" => Some("sinh"),
        "cosh" => Some("cosh"),
        "tanh" => Some("tanh"),
        "log" => Some("log"),
        "ln" => Some("ln"),
        "lg" => Some("lg"),
        "exp" => Some("exp"),
        "lim" => Some("lim"),
        "limsup" => Some("lim sup"),
        "liminf" => Some("lim inf"),
        "sup" => Some("sup"),
        "inf" => Some("inf"),
        "max" => Some("max"),
        "min" => Some("min"),
        "arg" => Some("arg"),
        "argmax" => Some("argmax"),
        "argmin" => Some("argmin"),
        "det" => Some("det"),
        "dim" => Some("dim"),
        "gcd" => Some("gcd"),
        "hom" => Some("hom"),
        "ker" => Some("ker"),
        "Pr" => Some("Pr"),
        "deg" => Some("deg"),
        "mod" | "bmod" | "pmod" => Some("mod"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Inline Markdown Detection & Helpers
// ---------------------------------------------------------------------------

fn is_underscore_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_dunder_identifier(inner: &str) -> bool {
    if DUNDER_IDENTIFIERS.contains(&inner) {
        return true;
    }
    // Any ASCII snake_case token like `__my_field__` or `__post_init__` is a code identifier
    inner.contains('_')
        && inner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Match `[label](url)` or `![alt](url)` starting at `i` (at `!` for image, `[` for link).
/// Returns `Some((is_image, label, full_end))`.
fn match_link_or_image(chars: &[char], i: usize) -> Option<(bool, String, usize)> {
    let n = chars.len();
    let (is_image, bracket_start) = if i + 1 < n && chars[i] == '!' && chars[i + 1] == '[' {
        (true, i + 1)
    } else if i < n && chars[i] == '[' {
        (false, i)
    } else {
        return None;
    };

    // Find matching `]` allowing balanced inner `[...]` and skipping inline code
    let mut depth = 0usize;
    let mut j = bracket_start;
    let mut bracket_end = None;
    while j < n {
        if chars[j] == '\\' && j + 1 < n {
            j += 2;
            continue;
        }
        if chars[j] == '`' {
            let ticks = count_run(chars, j, '`');
            if ticks <= 2 {
                if let Some(close) = find_backtick_close(chars, j + ticks, ticks) {
                    j = close + ticks;
                    continue;
                }
            }
        }
        if chars[j] == '[' {
            depth += 1;
        } else if chars[j] == ']' {
            depth -= 1;
            if depth == 0 {
                bracket_end = Some(j);
                break;
            }
        }
        j += 1;
    }

    let close_bracket = bracket_end?;
    if close_bracket + 1 >= n || chars[close_bracket + 1] != '(' {
        return None;
    }

    let label: String = chars[bracket_start + 1..close_bracket].iter().collect();
    if !is_image && label.trim().is_empty() {
        return None;
    }

    // Parse destination `(...)` supporting balanced nested parens like `Wiki_(lang)`
    let url_start = close_bracket + 2;
    let mut p_depth = 1usize;
    let mut k = url_start;
    let mut paren_end = None;
    while k < n {
        if chars[k] == '\\' && k + 1 < n {
            k += 2;
            continue;
        }
        if chars[k] == '(' {
            p_depth += 1;
        } else if chars[k] == ')' {
            p_depth -= 1;
            if p_depth == 0 {
                paren_end = Some(k);
                break;
            }
        }
        k += 1;
    }
    let close_paren = paren_end?;
    let dest: String = chars[url_start..close_paren].iter().collect();
    let trimmed_dest = dest.trim();
    if trimmed_dest.is_empty() {
        return None;
    }
    // CommonMark destination check: no unquoted whitespace unless followed by a quoted title
    if let Some(ws_pos) = trimmed_dest.find(char::is_whitespace) {
        let rest = trimmed_dest[ws_pos..].trim();
        let valid_title = (rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2)
            || (rest.starts_with('\'') && rest.ends_with('\'') && rest.len() >= 2);
        if !valid_title {
            return None;
        }
    }

    Some((is_image, label, close_paren + 1))
}

fn line_has_inline_markdown(line: &str) -> bool {
    line_inline_feature_mask(line) != 0
}

fn line_inline_feature_mask(line: &str) -> u32 {
    if !line.contains(['`', '*', '~', '_', '$', '\\', '[']) {
        return 0;
    }
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut mask = 0u32;

    while i < n {
        // 1. Inline code `` `...` ``
        if chars[i] == '`' {
            let ticks = count_run(&chars, i, '`');
            if ticks <= 2 {
                if let Some(close) = find_backtick_close(&chars, i + ticks, ticks) {
                    mask |= 1 << 8;
                    i = close + ticks;
                    continue;
                }
            }
            i += ticks;
            continue;
        }

        // 2. Inline/embedded LaTeX math (protects `*` and `_` inside formulas!)
        if let Some((_, _, full_end, _)) = match_inline_math_chars(&chars, i) {
            mask |= 1 << 9;
            i = full_end;
            continue;
        }
        // Unclosed unambiguous math opener (`$$`, `\[`, `\(`, `\begin{env}`): stop scanning
        // so `*` / `_` inside unclosed LaTeX don't false-trigger italic/bold
        if is_unclosed_math_opener_at(&chars, i, false) {
            break;
        }

        // 3. Links / images `[label](url)` / `![alt](url)`
        if chars[i] == '[' || (chars[i] == '!' && i + 1 < n && chars[i + 1] == '[') {
            if let Some((_, _, full_end)) = match_link_or_image(&chars, i) {
                mask |= 1 << 10;
                i = full_end;
                continue;
            }
        }

        // 4. Bold + Italic `***...***`
        if i + 3 < n
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && chars[i + 2] == '*'
            && !chars[i + 3].is_whitespace()
        {
            if let Some(close) = find_triple_close(&chars, i + 3, '*') {
                mask |= (1 << 11) | (1 << 12);
                i = close + 3;
                continue;
            }
        }

        // 5. Bold `**...**`
        if i + 1 < n && chars[i] == '*' && chars[i + 1] == '*' {
            if i + 2 < n && !chars[i + 2].is_whitespace() {
                if let Some(close) = find_double_close(&chars, i + 2, '*') {
                    mask |= 1 << 11;
                    i = close + 2;
                    continue;
                }
            }
            i += 2;
            continue;
        }

        // 6. Bold `__...__` (word-boundary safe + dunder safe)
        if i + 1 < n && chars[i] == '_' && chars[i + 1] == '_' {
            if is_valid_underscore_double_open(&chars, i) {
                if let Some(close) = find_underscore_double_close(&chars, i + 2) {
                    let inner: String = chars[i + 2..close].iter().collect();
                    if !is_dunder_identifier(&inner) {
                        mask |= 1 << 11;
                        i = close + 2;
                        continue;
                    }
                    i = close + 2;
                    continue;
                }
            }
            i += 2;
            continue;
        }

        // 7. Strike `~~...~~`
        if i + 1 < n && chars[i] == '~' && chars[i + 1] == '~' {
            if i + 2 < n && !chars[i + 2].is_whitespace() {
                if let Some(close) = find_double_close(&chars, i + 2, '~') {
                    mask |= 1 << 13;
                    i = close + 2;
                    continue;
                }
            }
            i += 2;
            continue;
        }

        // 8. Italic `*...*`
        if chars[i] == '*' && is_valid_italic_open(&chars, i) {
            if let Some(close) = find_italic_close(&chars, i + 1) {
                if !is_compact_math_mul(&chars, i, close) {
                    mask |= 1 << 12;
                    i = close + 1;
                    continue;
                }
            }
        }

        // 9. Italic `_..._` (word-boundary safe)
        if chars[i] == '_' && is_valid_underscore_italic_open(&chars, i) {
            if let Some(close) = find_underscore_italic_close(&chars, i + 1) {
                let inner: String = chars[i + 1..close].iter().collect();
                if !is_dunder_identifier(&inner) {
                    mask |= 1 << 12;
                    i = close + 1;
                    continue;
                }
            }
        }

        i += 1;
    }

    mask
}

fn has_streaming_dangling_syntax(text: &str) -> bool {
    let raw_last = text.rsplit('\n').next().unwrap_or("");
    let last_line = raw_last.strip_suffix('\r').unwrap_or(raw_last);
    let trimmed = last_line.trim();
    if is_streaming_dangling_line(trimmed) {
        return true;
    }
    if last_line.ends_with('*') || last_line.ends_with('`') || last_line.ends_with("~~") {
        return true;
    }
    if last_line.contains("**") || last_line.contains("~~") || last_line.contains('`') {
        return true;
    }
    // Check unclosed math opener (block openers anywhere, or unclosed `$` on the last line)
    if text.contains(['$', '\\']) {
        let lines: Vec<&str> = text
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        let total = lines.len();
        for (idx, &line) in lines.iter().enumerate() {
            let is_last = idx + 1 == total;
            let chars: Vec<char> = line.chars().collect();
            let mut i = 0usize;
            while i < chars.len() {
                if chars[i] == '`' {
                    let ticks = count_run(&chars, i, '`');
                    if ticks <= 2 {
                        if let Some(close) = find_backtick_close(&chars, i + ticks, ticks) {
                            i = close + ticks;
                            continue;
                        }
                    }
                    i += ticks;
                    continue;
                }
                if let Some((_, _, full_end, _)) = match_inline_math_chars(&chars, i) {
                    i = full_end;
                    continue;
                }
                if is_unclosed_math_opener_at(&chars, i, is_last) {
                    return true;
                }
                i += 1;
            }
        }
    }
    if last_line.contains('*') {
        let chars: Vec<char> = last_line.chars().collect();
        for (i, &ch) in chars.iter().enumerate() {
            if ch == '*' && is_streaming_italic_prefix(&chars, i) {
                return true;
            }
        }
    }
    false
}

fn count_run(chars: &[char], from: usize, target: char) -> usize {
    chars[from..].iter().take_while(|&&c| c == target).count()
}

fn find_backtick_close(chars: &[char], from: usize, ticks: usize) -> Option<usize> {
    let n = chars.len();
    let mut j = from;
    while j < n {
        if chars[j] == '`' {
            let run = count_run(chars, j, '`');
            if run == ticks && j > from {
                return Some(j);
            }
            j += run;
            continue;
        }
        j += 1;
    }
    None
}

fn find_triple_close(chars: &[char], from: usize, delim: char) -> Option<usize> {
    let n = chars.len();
    let mut j = from;
    while j + 2 < n {
        if chars[j] == '`' {
            let ticks = count_run(chars, j, '`');
            if ticks <= 2 {
                if let Some(code_close) = find_backtick_close(chars, j + ticks, ticks) {
                    j = code_close + ticks;
                    continue;
                }
            }
        }
        if let Some((_, _, full_end, _)) = match_inline_math_chars(chars, j) {
            j = full_end;
            continue;
        }
        if chars[j] == delim
            && chars[j + 1] == delim
            && chars[j + 2] == delim
            && j > from
            && !chars[j - 1].is_whitespace()
        {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn find_double_close(chars: &[char], from: usize, delim: char) -> Option<usize> {
    let n = chars.len();
    let mut j = from;
    while j + 1 < n {
        // Skip over inline code spans so `**` inside backticks never prematurely closes bold
        if chars[j] == '`' {
            let ticks = count_run(chars, j, '`');
            if ticks <= 2 {
                if let Some(code_close) = find_backtick_close(chars, j + ticks, ticks) {
                    j = code_close + ticks;
                    continue;
                }
            }
        }
        // Skip over inline LaTeX math spans so `*` inside formulas never prematurely closes bold
        if let Some((_, _, full_end, _)) = match_inline_math_chars(chars, j) {
            j = full_end;
            continue;
        }
        if chars[j] == delim
            && chars[j + 1] == delim
            && j > from
            && !chars[j - 1].is_whitespace()
        {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn is_valid_underscore_double_open(chars: &[char], i: usize) -> bool {
    let n = chars.len();
    if i + 2 >= n {
        return false;
    }
    if i > 0 && is_underscore_word_char(chars[i - 1]) {
        return false;
    }
    !chars[i + 2].is_whitespace() && chars[i + 2] != '_'
}

fn find_underscore_double_close(chars: &[char], from: usize) -> Option<usize> {
    let n = chars.len();
    let mut j = from;
    while j + 1 < n {
        if chars[j] == '`' {
            let ticks = count_run(chars, j, '`');
            if ticks <= 2 {
                if let Some(code_close) = find_backtick_close(chars, j + ticks, ticks) {
                    j = code_close + ticks;
                    continue;
                }
            }
        }
        if let Some((_, _, full_end, _)) = match_inline_math_chars(chars, j) {
            j = full_end;
            continue;
        }
        if chars[j] == '_'
            && chars[j + 1] == '_'
            && j > from
            && !chars[j - 1].is_whitespace()
            && chars[j - 1] != '_'
            && (j + 2 == n || !is_underscore_word_char(chars[j + 2]))
        {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn is_valid_underscore_italic_open(chars: &[char], i: usize) -> bool {
    let n = chars.len();
    if i + 1 >= n {
        return false;
    }
    if i > 0 && is_underscore_word_char(chars[i - 1]) {
        return false;
    }
    !chars[i + 1].is_whitespace() && chars[i + 1] != '_'
}

fn find_underscore_italic_close(chars: &[char], from: usize) -> Option<usize> {
    let n = chars.len();
    let mut j = from;
    while j < n {
        if chars[j] == '`' {
            let ticks = count_run(chars, j, '`');
            if ticks <= 2 {
                if let Some(code_close) = find_backtick_close(chars, j + ticks, ticks) {
                    j = code_close + ticks;
                    continue;
                }
            }
        }
        if let Some((_, _, full_end, _)) = match_inline_math_chars(chars, j) {
            j = full_end;
            continue;
        }
        if j + 1 < n && chars[j] == '_' && chars[j + 1] == '_' {
            j += 2;
            continue;
        }
        if chars[j] == '_'
            && j > from
            && !chars[j - 1].is_whitespace()
            && chars[j - 1] != '_'
            && (j + 1 == n || !is_underscore_word_char(chars[j + 1]))
        {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn is_valid_italic_open(chars: &[char], i: usize) -> bool {
    let n = chars.len();
    if i + 1 >= n {
        return false;
    }
    if chars[i + 1].is_whitespace() || chars[i + 1] == '*' {
        return false;
    }
    if i > 0 && chars[i - 1] == '*' {
        return false;
    }
    // Avoid `2*3*4` compact math multiplication
    if i > 0 && chars[i - 1].is_ascii_digit() && chars[i + 1].is_ascii_digit() {
        return false;
    }
    true
}

fn is_compact_math_mul(chars: &[char], open: usize, close: usize) -> bool {
    let prev_digit = open > 0 && chars[open - 1].is_ascii_digit();
    let next_digit = close + 1 < chars.len() && chars[close + 1].is_ascii_digit();
    let inner_numeric = chars[open + 1..close]
        .iter()
        .all(|c| c.is_ascii_digit() || *c == '.');
    inner_numeric && (prev_digit || next_digit)
}

fn find_italic_close(chars: &[char], from: usize) -> Option<usize> {
    let n = chars.len();
    let mut j = from;
    while j < n {
        if chars[j] == '`' {
            let ticks = count_run(chars, j, '`');
            if ticks <= 2 {
                if let Some(code_close) = find_backtick_close(chars, j + ticks, ticks) {
                    j = code_close + ticks;
                    continue;
                }
            }
        }
        if let Some((_, _, full_end, _)) = match_inline_math_chars(chars, j) {
            j = full_end;
            continue;
        }
        // Skip bold pairs `**` inside italic
        if j + 1 < n && chars[j] == '*' && chars[j + 1] == '*' {
            j += 2;
            continue;
        }
        if chars[j] == '*' && j > from && !chars[j - 1].is_whitespace() {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn is_streaming_italic_prefix(chars: &[char], i: usize) -> bool {
    if !is_valid_italic_open(chars, i) {
        return false;
    }
    if chars[i + 1].is_ascii_digit() {
        return false;
    }
    if i == 0 {
        return true;
    }
    let prev = chars[i - 1];
    prev.is_whitespace() || !prev.is_ascii_alphanumeric()
}

// ---------------------------------------------------------------------------
// Inline Markdown + Math Emitter
// ---------------------------------------------------------------------------

fn append_inline_markdown(
    b: &mut RichBuilder,
    line: &str,
    base_style: InlineStyle,
    streaming_tail: bool,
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
        // 1. Inline code `` `...` `` or `` ``...`` `` (highest priority; protects everything)
        if chars[i] == '`' {
            let ticks = count_run(&chars, i, '`');
            if ticks <= 2 {
                if let Some(close) = find_backtick_close(&chars, i + ticks, ticks) {
                    flush(b, &mut buf, base_style);
                    let mut inner: String = chars[i + ticks..close].iter().collect();
                    if ticks == 2
                        && inner.len() >= 2
                        && inner.starts_with(' ')
                        && inner.ends_with(' ')
                        && inner.chars().any(|c| c != ' ')
                    {
                        inner = inner[1..inner.len() - 1].to_string();
                    }
                    b.push(&inner, base_style.union(InlineStyle::CODE));
                    i = close + ticks;
                    continue;
                } else if streaming_tail {
                    flush(b, &mut buf, base_style);
                    let mut rest: String = chars[i + ticks..].iter().collect();
                    while rest.ends_with('`') {
                        rest.pop();
                    }
                    if !rest.is_empty() {
                        b.push(&rest, base_style.union(InlineStyle::CODE));
                    }
                    return;
                }
            }
            for _ in 0..ticks {
                buf.push('`');
            }
            i += ticks;
            continue;
        }

        // 2. LaTeX math protection & Layer 1 Unicode prettier (BEFORE links & emphasis!)
        if let Some((c_start, c_end, full_end, is_display)) = match_inline_math_chars(&chars, i) {
            let inner: String = chars[c_start..c_end].iter().collect();
            if is_display {
                let trimmed_before = buf.trim_end_matches(' ');
                if !trimmed_before.is_empty() {
                    b.push(trimmed_before, base_style);
                    b.end_line();
                }
                buf.clear();
                emit_display_math_block(b, &inner, base_style);
                i = full_end;
                while i < n && chars[i] == ' ' {
                    i += 1;
                }
                continue;
            } else {
                flush(b, &mut buf, base_style);
                emit_latex_math_trimmed(b, &inner, base_style.union(InlineStyle::MATH));
                i = full_end;
                continue;
            }
        }

        // 2b. Unclosed trailing math (`$$`, `\[`, `\(`, `\begin{env}`, or streaming `$`):
        // leave cleanly intact/muted so `*` and `_` inside are never corrupted.
        if is_unclosed_math_opener_at(&chars, i, streaming_tail) {
            flush(b, &mut buf, base_style);
            let rest: String = chars[i..].iter().collect();
            let style = if streaming_tail {
                base_style.union(InlineStyle::MUTED)
            } else {
                base_style
            };
            b.push(&rest, style);
            return;
        }

        // 3. Markdown image `![alt](url)` and link `[label](url)`
        if chars[i] == '[' || (chars[i] == '!' && i + 1 < n && chars[i + 1] == '[') {
            if let Some((is_image, label, full_end)) = match_link_or_image(&chars, i) {
                flush(b, &mut buf, base_style);
                if is_image {
                    let alt = label.trim();
                    if !alt.is_empty() {
                        let placeholder = format!("[{alt}]");
                        b.push(&placeholder, base_style.union(InlineStyle::MUTED));
                    }
                } else {
                    append_inline_markdown(
                        b,
                        &label,
                        base_style.union(InlineStyle::LINK),
                        false,
                    );
                }
                i = full_end;
                continue;
            }
        }

        // 4. Bold + Italic `***...***`
        if i + 2 < n && chars[i] == '*' && chars[i + 1] == '*' && chars[i + 2] == '*' {
            if streaming_tail && i + 3 == n {
                break;
            }
            if i + 3 < n && !chars[i + 3].is_whitespace() {
                if let Some(close) = find_triple_close(&chars, i + 3, '*') {
                    flush(b, &mut buf, base_style);
                    let inner: String = chars[i + 3..close].iter().collect();
                    append_inline_markdown(
                        b,
                        &inner,
                        base_style
                            .union(InlineStyle::BOLD)
                            .union(InlineStyle::ITALIC),
                        false,
                    );
                    i = close + 3;
                    continue;
                } else if streaming_tail && find_double_close(&chars, i + 2, '*').is_none() {
                    flush(b, &mut buf, base_style);
                    let mut rest: String = chars[i + 3..].iter().collect();
                    while rest.ends_with('*') {
                        rest.pop();
                    }
                    if !rest.is_empty() {
                        append_inline_markdown(
                            b,
                            &rest,
                            base_style
                                .union(InlineStyle::BOLD)
                                .union(InlineStyle::ITALIC),
                            true,
                        );
                    }
                    return;
                }
            }
        }

        // 5. Bold `**...**`
        if i + 1 < n && chars[i] == '*' && chars[i + 1] == '*' {
            if streaming_tail && i + 2 == n {
                // Dangling trailing `**`
                break;
            }
            if i + 2 < n && !chars[i + 2].is_whitespace() {
                if let Some(close) = find_double_close(&chars, i + 2, '*') {
                    flush(b, &mut buf, base_style);
                    let inner: String = chars[i + 2..close].iter().collect();
                    append_inline_markdown(
                        b,
                        &inner,
                        base_style.union(InlineStyle::BOLD),
                        false,
                    );
                    i = close + 2;
                    continue;
                } else if streaming_tail {
                    flush(b, &mut buf, base_style);
                    let mut rest: String = chars[i + 2..].iter().collect();
                    if rest.ends_with('*') {
                        rest.pop();
                    }
                    if !rest.is_empty() {
                        append_inline_markdown(
                            b,
                            &rest,
                            base_style.union(InlineStyle::BOLD),
                            true,
                        );
                    }
                    return;
                }
            }
            buf.push('*');
            buf.push('*');
            i += 2;
            continue;
        }

        // 6. Bold `__...__` (word-boundary safe + Python/C dunder safe)
        if i + 1 < n && chars[i] == '_' && chars[i + 1] == '_' {
            if is_valid_underscore_double_open(&chars, i) {
                if let Some(close) = find_underscore_double_close(&chars, i + 2) {
                    let inner: String = chars[i + 2..close].iter().collect();
                    if !is_dunder_identifier(&inner) {
                        flush(b, &mut buf, base_style);
                        append_inline_markdown(
                            b,
                            &inner,
                            base_style.union(InlineStyle::BOLD),
                            false,
                        );
                        i = close + 2;
                        continue;
                    }
                    // Preserve dunder identifiers verbatim (e.g. `__init__`)
                    for &ch in &chars[i..close + 2] {
                        buf.push(ch);
                    }
                    i = close + 2;
                    continue;
                }
            }
            buf.push('_');
            buf.push('_');
            i += 2;
            continue;
        }

        // 7. Strikethrough `~~...~~`
        if i + 1 < n && chars[i] == '~' && chars[i + 1] == '~' {
            if streaming_tail && i + 2 == n {
                break;
            }
            if i + 2 < n && !chars[i + 2].is_whitespace() {
                if let Some(close) = find_double_close(&chars, i + 2, '~') {
                    flush(b, &mut buf, base_style);
                    let inner: String = chars[i + 2..close].iter().collect();
                    append_inline_markdown(
                        b,
                        &inner,
                        base_style.union(InlineStyle::STRIKE),
                        false,
                    );
                    i = close + 2;
                    continue;
                } else if streaming_tail {
                    flush(b, &mut buf, base_style);
                    let mut rest: String = chars[i + 2..].iter().collect();
                    if rest.ends_with('~') {
                        rest.pop();
                    }
                    if !rest.is_empty() {
                        append_inline_markdown(
                            b,
                            &rest,
                            base_style.union(InlineStyle::STRIKE),
                            true,
                        );
                    }
                    return;
                }
            }
            buf.push('~');
            buf.push('~');
            i += 2;
            continue;
        }

        // 8. Italic `*...*`
        if chars[i] == '*' {
            if streaming_tail && i + 1 == n {
                // Hide trailing lone `*` (may be half of an incoming `**`)
                break;
            }
            if is_valid_italic_open(&chars, i) {
                if let Some(close) = find_italic_close(&chars, i + 1) {
                    if !is_compact_math_mul(&chars, i, close) {
                        flush(b, &mut buf, base_style);
                        let inner: String = chars[i + 1..close].iter().collect();
                        append_inline_markdown(
                            b,
                            &inner,
                            base_style.union(InlineStyle::ITALIC),
                            false,
                        );
                        i = close + 1;
                        continue;
                    }
                } else if streaming_tail && is_streaming_italic_prefix(&chars, i) {
                    flush(b, &mut buf, base_style);
                    let rest: String = chars[i + 1..].iter().collect();
                    if !rest.is_empty() {
                        append_inline_markdown(
                            b,
                            &rest,
                            base_style.union(InlineStyle::ITALIC),
                            true,
                        );
                    }
                    return;
                }
            }
        }

        // 9. Italic `_..._` (word-boundary safe)
        if chars[i] == '_' && is_valid_underscore_italic_open(&chars, i) {
            if let Some(close) = find_underscore_italic_close(&chars, i + 1) {
                let inner: String = chars[i + 1..close].iter().collect();
                if !is_dunder_identifier(&inner) {
                    flush(b, &mut buf, base_style);
                    append_inline_markdown(
                        b,
                        &inner,
                        base_style.union(InlineStyle::ITALIC),
                        false,
                    );
                    i = close + 1;
                    continue;
                }
            }
        }

        buf.push(chars[i]);
        i += 1;
    }

    flush(b, &mut buf, base_style);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_prose_math_and_snake_case_pass_through_untouched() {
        let plain = "计算 2 * 3 * 4 = 24，变量 foo_bar_baz 和 __init__ 保持不变，排名 #1！  ";
        assert!(!has_markdown_syntax(plain));
        let rt = render_translation_markdown(plain, false);
        assert_eq!(rt.text, plain);
        assert!(rt.spans.is_empty());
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
