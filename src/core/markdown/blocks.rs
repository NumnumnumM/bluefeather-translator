//! Block-level Markdown and display-math block parsers.

use super::math_scan::{find_unescaped_marker, parse_begin_math_env_prefix};
use super::RichBuilder;
use crate::core::rich_text::InlineStyle;

pub(super) fn is_partial_fence_marker(trimmed: &str, fence_ch: char, fence_len: usize) -> bool {
    !trimmed.is_empty()
        && trimmed.len() < fence_len
        && trimmed.chars().all(|c| c == fence_ch)
}

pub(super) fn is_streaming_dangling_line(trimmed: &str) -> bool {
    matches!(
        trimmed,
        "`" | "``" | "~~" | "#" | "##" | "###" | "####" | "#####" | "######" | "**" | "***"
    )
}

pub(super) fn is_horizontal_rule(trimmed: &str) -> bool {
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

pub(super) fn parse_atx_heading(raw_line: &str) -> Option<&str> {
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

pub(super) fn parse_blockquote(raw_line: &str) -> Option<&str> {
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

pub(super) fn parse_bullet_item(raw_line: &str) -> Option<(String, &str)> {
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

pub(super) fn parse_task_list_prefix(content: &str) -> Option<(bool, &str)> {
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

/// Zero-allocation check for numbered list item prefix (`1. item`, `2.\titem`).
pub(super) fn has_numbered_item_prefix(raw_line: &str) -> bool {
    let rest = raw_line.trim_start_matches([' ', '\t']);
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if !(1..=3).contains(&digits) {
        return false;
    }
    let after_digits = &rest[digits..];
    let Some(content) = after_digits
        .strip_prefix(". ")
        .or_else(|| after_digits.strip_prefix(".\t"))
    else {
        return false;
    };
    !content.trim().is_empty()
}

pub(super) fn parse_numbered_item(raw_line: &str) -> Option<(String, &str, &str)> {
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

/// Detect standalone single-line or multi-line display math blocks:
/// - `$$...$$` (when `$$` opens the line and closes at end of this or a later line)
/// - `\[...\]` (when `\[` opens the line and closes at end of this or a later line)
/// - `\begin{ENV}...\end{ENV}` for LaTeX math environments (`equation*`, `align*`, etc.)
pub(super) fn parse_display_math_block(lines: &[&str], idx: usize) -> Option<(String, usize)> {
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
pub(super) fn try_emit_unclosed_display_math(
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
