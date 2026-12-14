//! Streaming-safe rich Markdown & monospace code renderer for regular translations.
//!
//! Converts common LLM translation Markdown (fenced code blocks, inline code, ATX headings,
//! blockquotes, bullet/numbered lists, bold, italic, strikethrough) into styled `RichText`
//! while leaving plain prose, math expressions (`2 * 3 * 4`), and `snake_case` identifiers
//! completely untouched.

use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};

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

/// Fast detector checking whether `text` contains supported Markdown syntax:
/// fenced code blocks, inline `` `code` ``, `**bold**`, `*italic*`, `~~strike~~`,
/// ATX headings (`^#{1,3} `), bullet/numbered lists (`- ` / `* ` / `1. `), or blockquotes (`> `).
///
/// Designed to avoid false positives on plain prose, math (`2 * 3 * 4`, `2*3*4`),
/// `snake_case` (`foo_bar_baz`), and `#1` tags.
pub fn has_markdown_syntax(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }

    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Fenced code blocks (``` or ~~~)
        if parse_fence_open(trimmed).is_some() {
            return true;
        }

        // Horizontal rules (`---`, `***`, `___`)
        if is_horizontal_rule(trimmed) {
            return true;
        }

        // ATX headings (`# `, `## `, `### `)
        if parse_atx_heading(line).is_some() {
            return true;
        }

        // Blockquotes (`> `)
        if parse_blockquote(line).is_some() {
            return true;
        }

        // Bullet or numbered lists
        if parse_bullet_item(line).is_some() || parse_numbered_item(line).is_some() {
            return true;
        }

        // Inline syntax (`code`, **bold**, *italic*, ~~strike~~)
        if line_has_inline_markdown(line) {
            return true;
        }
    }

    false
}

/// Render Markdown in regular translation output into styled `RichText`.
///
/// - Plain text without Markdown syntax passes through verbatim without altering punctuation
///   or whitespace.
/// - Fenced code blocks (` ```lang ... ``` `, including unclosed fences when `streaming == true`)
///   emit an optional muted language badge and `InlineStyle::CODE_BLOCK` lines without mangling
///   any `*`, `**`, or `` ` `` characters inside code.
/// - Inline `` `code` `` protects its contents from bold/italic/strike parsing.
/// - When `streaming == true`, trailing dangling incomplete markers (`**`, `` ` ``, ```` ``` ````,
///   `~~`, `*`, `#`) are cleanly stripped so raw syntax never flashes mid-stream.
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

    for (idx, &raw_line) in lines.iter().enumerate() {
        let is_last = idx + 1 == total_lines;
        let trimmed = raw_line.trim();

        if let Some((fence_ch, fence_len)) = in_fence {
            if is_fence_close(trimmed, fence_ch, fence_len) {
                in_fence = None;
                continue;
            }
            if streaming && is_last && is_partial_fence_marker(trimmed, fence_ch, fence_len) {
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
            continue;
        }

        // Opening code fence
        if let Some((fence_ch, fence_len, lang)) = parse_fence_open(trimmed) {
            in_fence = Some((fence_ch, fence_len));
            if !lang.is_empty() {
                b.push(lang, InlineStyle::MUTED);
                b.end_line();
            }
            continue;
        }

        // Suppress incomplete opening fence or bare heading hashes at tail during streaming
        if streaming && is_last && is_streaming_dangling_line(trimmed) {
            continue;
        }

        if trimmed.is_empty() {
            b.push_blank_line();
            continue;
        }

        if is_horizontal_rule(trimmed) {
            b.push("────────", InlineStyle::MUTED);
            b.end_line();
            continue;
        }

        // ATX Heading (#, ##, ###)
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
            continue;
        }

        // Bullet list (`- `, `* `) with preserved nested indent
        if let Some((indent, content)) = parse_bullet_item(raw_line) {
            if !indent.is_empty() {
                b.push(&indent, InlineStyle::NONE);
            }
            b.push("• ", InlineStyle::ACCENT);
            append_inline_markdown(&mut b, content, InlineStyle::NONE, streaming && is_last);
            b.end_line();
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
            continue;
        }

        // Regular paragraph line
        let content_before = b.char_len;
        append_inline_markdown(&mut b, raw_line, InlineStyle::NONE, streaming && is_last);
        if b.char_len > content_before {
            b.end_line();
        }
    }

    b.build()
}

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
    matches!(trimmed, "`" | "``" | "~~" | "#" | "##" | "###" | "**")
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
    if !(1..=3).contains(&hashes) {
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
        .or_else(|| rest.strip_prefix("-\t"))
        .or_else(|| rest.strip_prefix("*\t"))?;
    if after.trim().is_empty() {
        return None;
    }
    Some((indent, after))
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

fn line_has_inline_markdown(line: &str) -> bool {
    if !line.contains(['`', '*', '~']) {
        return false;
    }
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        // Inline code `` `...` ``
        if chars[i] == '`' {
            let ticks = count_run(&chars, i, '`');
            if ticks <= 2 && find_backtick_close(&chars, i + ticks, ticks).is_some() {
                return true;
            }
            i += ticks;
            continue;
        }
        // Bold `**...**`
        if i + 1 < n && chars[i] == '*' && chars[i + 1] == '*' {
            if i + 2 < n
                && !chars[i + 2].is_whitespace()
                && find_double_close(&chars, i + 2, '*').is_some()
            {
                return true;
            }
            i += 2;
            continue;
        }
        // Strike `~~...~~`
        if i + 1 < n && chars[i] == '~' && chars[i + 1] == '~' {
            if i + 2 < n
                && !chars[i + 2].is_whitespace()
                && find_double_close(&chars, i + 2, '~').is_some()
            {
                return true;
            }
            i += 2;
            continue;
        }
        // Italic `*...*`
        if chars[i] == '*' && is_valid_italic_open(&chars, i) {
            if let Some(close) = find_italic_close(&chars, i + 1) {
                if !is_compact_math_mul(&chars, i, close) {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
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
        // 1. Inline code `` `...` `` or `` ``...`` `` (highest priority; protects `**`, `*`, `~~`)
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

        // 2. Bold `**...**`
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

        // 3. Strikethrough `~~...~~`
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

        // 4. Italic `*...*`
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
