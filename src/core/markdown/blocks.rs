//! Display-math block detection, safe incremental block boundaries, and streaming tail helpers.
//!
//! All CommonMark/GFM block structures (headings, blockquotes, lists, task lists,
//! fenced code blocks, horizontal rules, pipe tables) are parsed by `pulldown-cmark`.

use super::math_scan::{
    find_unescaped_marker, is_fence_close, parse_begin_math_env_prefix, parse_fence_open,
};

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

/// Detect standalone single-line or multi-line display math blocks:
/// - `$$...$$`, `\[...\]`, `\begin{ENV}...\end{ENV}`.
pub(super) fn parse_display_math_block(lines: &[&str], idx: usize) -> Option<(String, usize)> {
    let trimmed = lines[idx].trim();

    if let Some(after_open) = trimmed.strip_prefix("$$") {
        return collect_delimited_math(lines, idx, after_open, "$$");
    }
    if let Some(after_open) = trimmed.strip_prefix("\\[") {
        return collect_delimited_math(lines, idx, after_open, "\\]");
    }
    if let Some((env, after_open)) = parse_begin_math_env_prefix(trimmed) {
        let end_tag = format!("\\end{{{env}}}");
        if let Some(close_pos) = after_open.find(&end_tag) {
            if after_open[close_pos + end_tag.len()..].trim().is_empty() {
                return Some((trimmed.to_string(), idx + 1));
            }
            return None;
        }
        let mut collected = vec![trimmed];
        for (j, &line_j) in lines.iter().enumerate().skip(idx + 1) {
            let tj = line_j.trim();
            if let Some(close_pos) = tj.find(&end_tag) {
                if tj[close_pos + end_tag.len()..].trim().is_empty() {
                    collected.push(tj);
                    return Some((collected.join("\n"), j + 1));
                }
            }
            collected.push(line_j);
        }
    }

    None
}

fn collect_delimited_math(
    lines: &[&str],
    idx: usize,
    after_open: &str,
    close_marker: &str,
) -> Option<(String, usize)> {
    if let Some(close_pos) = find_unescaped_marker(after_open, close_marker) {
        let inner = after_open[..close_pos].trim();
        let trailing = after_open[close_pos + close_marker.len()..].trim();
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
        if let Some(close_pos) = find_unescaped_marker(tj, close_marker) {
            let before = tj[..close_pos].trim();
            let trailing = tj[close_pos + close_marker.len()..].trim();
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
    None
}

/// Detect an unclosed display math opener (`$$`, `\[`, `\begin{env}`) at block level.
/// Returns `(raw_lines_joined, next_idx)` so unclosed math is protected from emphasis parsing.
pub(super) fn match_unclosed_display_math(
    lines: &[&str],
    idx: usize,
    streaming: bool,
) -> Option<(String, usize)> {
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

    if streaming {
        let mut j = idx;
        while j < lines.len() {
            if j > idx && lines[j].trim().is_empty() {
                break;
            }
            j += 1;
        }
        return Some((lines[idx..j].join("\n"), j));
    }

    Some((lines[idx].to_string(), idx + 1))
}

pub(super) fn count_html_table_open_close(line: &str) -> (usize, usize) {
    if !line.as_bytes().contains(&b'<') {
        return (0, 0);
    }
    let bytes = line.as_bytes();
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if i + 6 < bytes.len()
                && bytes[i + 1..i + 6].eq_ignore_ascii_case(b"table")
                && matches!(bytes[i + 6], b'>' | b'/' | b' ' | b'\t')
            {
                opens += 1;
                i += 6;
                continue;
            }
            if i + 7 < bytes.len()
                && bytes[i + 1] == b'/'
                && bytes[i + 2..i + 7].eq_ignore_ascii_case(b"table")
                && matches!(bytes[i + 7], b'>' | b' ' | b'\t')
            {
                closes += 1;
                i += 7;
                continue;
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

/// Find the byte offset of the last safe `\n\n` block boundary in `\n`-normalized `text`
/// outside fenced code blocks, display math blocks, and HTML tables.
pub(super) fn find_last_safe_block_commit_end(text: &str) -> usize {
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
