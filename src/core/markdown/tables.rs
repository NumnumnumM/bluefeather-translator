//! GFM pipe table parser and CJK/math-aware monospaced column renderer.

use super::blocks::{is_horizontal_rule, parse_atx_heading};
use super::inline::append_inline_markdown;
use super::math_scan::{
    count_char_run, find_backtick_close, match_inline_math_chars, parse_fence_open,
};
use super::RichBuilder;
use crate::core::rich_text::InlineStyle;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TableAlign {
    Left,
    Center,
    Right,
}

pub(super) struct GfmTable {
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
            let ticks = count_char_run(&chars, i, '`');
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

pub(super) fn parse_gfm_table(lines: &[&str], idx: usize) -> Option<(GfmTable, usize)> {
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
    b.into_text().replace('\n', " ")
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

pub(super) fn emit_gfm_table(b: &mut RichBuilder, table: &GfmTable) {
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
