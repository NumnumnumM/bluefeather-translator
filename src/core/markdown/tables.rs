//! CJK/math-aware monospaced GFM table column renderer for Layer 1 RichEdit.
//!
//! Table parsing itself is handled by `pulldown-cmark` (`Options::ENABLE_TABLES`) after
//! `math_scan` protects inline LaTeX pipes such as `$|x|$`.

use super::RichBuilder;
use crate::core::rich_text::InlineStyle;
use pulldown_cmark::Alignment;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TableAlign {
    Left,
    Center,
    Right,
}

impl From<Alignment> for TableAlign {
    fn from(a: Alignment) -> Self {
        match a {
            Alignment::Center => Self::Center,
            Alignment::Right => Self::Right,
            Alignment::Left | Alignment::None => Self::Left,
        }
    }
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

pub(super) fn emit_gfm_table_rows(
    b: &mut RichBuilder,
    headers: &[String],
    aligns: &[TableAlign],
    rows: &[Vec<String>],
) {
    let mut num_cols = headers.len();
    for row in rows {
        num_cols = num_cols.max(row.len());
    }
    if num_cols == 0 {
        return;
    }

    let mut col_widths = vec![1usize; num_cols];
    for (ci, cell) in headers.iter().enumerate() {
        col_widths[ci] = col_widths[ci].max(display_width(cell));
    }
    for row in rows {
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
            let align = aligns.get(ci).copied().unwrap_or(TableAlign::Left);
            line.push_str(&pad_cell(text, w, align));
        }
        line
    };

    if !headers.is_empty() {
        let header_line = format_row(headers);
        b.push(&header_line, InlineStyle::CODE_BLOCK.union(InlineStyle::BOLD));
        b.end_line();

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
    }

    for row in rows {
        let row_line = format_row(row);
        b.push(&row_line, InlineStyle::CODE_BLOCK);
        b.end_line();
    }
}
