//! Document layout preservation (Markdown headings, lists, quotes, code fences),
//! passage splitting, popup whitespace cleanup, and PDF soft-line unwrapping.

use crate::core::languages::{is_han, is_kana};
use crate::core::rich_text::{RichText, StyleSpan};

fn trim_byte_range(text: &str, start: usize, end: usize) -> (usize, usize) {
    let slice = &text[start..end];
    let lead = slice.len() - slice.trim_start().len();
    let trail = slice.len() - slice.trim_end().len();
    let s = start + lead;
    let e = end.saturating_sub(trail);
    if s < e {
        (s, e)
    } else {
        (s, s)
    }
}

fn match_fence(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let ch = bytes[i];
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let tok_start = i;
    while i < bytes.len() && bytes[i] == ch {
        i += 1;
    }
    if i - tok_start < 3 {
        return None;
    }
    Some((&s[tok_start..i], &s[i..]))
}

fn is_rule(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && i < 3 && b[i] == b' ' {
        i += 1;
    }
    let rest = s[i..].trim_end_matches([' ', '\t']);
    if rest.is_empty() {
        return false;
    }
    if rest.bytes().all(|c| c == b'=') {
        return true;
    }
    for marker in *b"-*_" {
        let min_count = if marker == b'-' { 2 } else { 3 };
        let mut count = 0usize;
        let mut ok = true;
        for c in rest.bytes() {
            if c == marker {
                count += 1;
            } else if c != b' ' && c != b'\t' {
                ok = false;
                break;
            }
        }
        if ok && count >= min_count {
            return true;
        }
    }
    false
}

fn match_quote(line: &str) -> Option<(usize, usize)> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() && i < 3 && b[i] == b' ' {
        i += 1;
    }
    let mut depth = 0usize;
    while i < b.len() && b[i] == b'>' {
        depth += 1;
        i += 1;
        if i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
            i += 1;
        }
    }
    if depth > 0 {
        Some((i, depth))
    } else {
        None
    }
}

fn match_heading(body: &str) -> Option<usize> {
    let b = body.as_bytes();
    let mut i = 0;
    while i < b.len() && i < 3 && b[i] == b' ' {
        i += 1;
    }
    let h_start = i;
    while i < b.len() && i - h_start < 6 && b[i] == b'#' {
        i += 1;
    }
    if i == h_start {
        return None;
    }
    let sp_start = i;
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    if i > sp_start {
        Some(i)
    } else {
        None
    }
}

fn find_heading_suffix(body: &str, from: usize) -> Option<usize> {
    let trimmed = body.trim_end_matches([' ', '\t']);
    let without_hashes = trimmed.trim_end_matches('#');
    if without_hashes.len() == trimmed.len() {
        return None;
    }
    let before_spaces = without_hashes.trim_end_matches([' ', '\t']);
    if before_spaces.len() == without_hashes.len() {
        return None;
    }
    let suffix_start = before_spaces.len();
    if suffix_start >= from {
        Some(suffix_start)
    } else {
        None
    }
}

/// Returns `(indent_len, full_marker_end)` if line starts with a Markdown/CJK list item.
fn match_list(body: &str) -> Option<(usize, usize)> {
    let mut i = 0;
    let b = body.as_bytes();
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    let indent_len = i;
    let rest = &body[i..];
    let first = rest.chars().next()?;
    let after_bullet = if matches!(first, '-' | '+' | '*' | '•' | '◦' | '▪' | '‣') {
        i + first.len_utf8()
    } else if first.is_ascii_digit() {
        let mut d = i;
        while d < b.len() && b[d].is_ascii_digit() && d - i < 9 {
            d += 1;
        }
        let punct = body[d..].chars().next()?;
        if matches!(punct, '.' | ')' | '、') {
            d + punct.len_utf8()
        } else {
            return None;
        }
    } else {
        return None;
    };
    let mut j = after_bullet;
    while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
        j += 1;
    }
    if j == after_bullet {
        return None;
    }
    // Optional checkbox `[ ] `, `[x] `, `[X] `
    if body[j..].starts_with("[ ]") || body[j..].starts_with("[x]") || body[j..].starts_with("[X]")
    {
        let mut k = j + 3;
        while k < b.len() && (b[k] == b' ' || b[k] == b'\t') {
            k += 1;
        }
        if k > j + 3 {
            j = k;
        }
    }
    Some((indent_len, j))
}

struct LineIter<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Iterator for LineIter<'a> {
    type Item = (usize, &'a str);
    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.text.len() {
            return None;
        }
        let start = self.pos;
        let rest = &self.text[start..];
        let mut end = rest.len();
        let mut next_pos = self.text.len();
        for (i, b) in rest.bytes().enumerate() {
            if b == b'\r' {
                end = i;
                next_pos = if i + 1 < rest.len() && rest.as_bytes()[i + 1] == b'\n' {
                    start + i + 2
                } else {
                    start + i + 1
                };
                break;
            } else if b == b'\n' {
                end = i;
                next_pos = start + i + 1;
                break;
            }
        }
        self.pos = next_pos;
        Some((start, &rest[..end]))
    }
}

/// Yield UTF-8 byte ranges of visible prose, preserving Markdown separators and code.
pub fn translation_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut paragraph: Option<(usize, usize)> = None;
    let mut fence: Option<(String, usize, usize)> = None;
    let mut list_indent: Option<usize> = None;

    for (start, line) in (LineIter { text, pos: 0 }) {
        let end = start + line.len();
        let (quote_width, quote_depth) = match_quote(line).unwrap_or((0, 0));
        let body = &line[quote_width..];

        if let Some((ref token, opening_depth, item_width)) = fence {
            if quote_depth >= opening_depth {
                if quote_depth == opening_depth
                    && item_width <= body.len()
                    && body[..item_width].trim().is_empty()
                {
                    if let Some((delim, suffix)) = match_fence(&body[item_width..]) {
                        if delim.as_bytes()[0] == token.as_bytes()[0]
                            && delim.len() >= token.len()
                            && suffix.trim().is_empty()
                        {
                            fence = None;
                        }
                    }
                }
                continue;
            }
            fence = None;
        }

        let heading = match_heading(body);
        let item = match_list(body);
        let indented = body.starts_with("    ") || body.starts_with('\t');
        let nested_item = matches!((item, list_indent), (Some((ind, _)), Some(li)) if ind < li + 4);
        let item_width = match item {
            Some((_, w)) if !indented || nested_item => w,
            _ => 0,
        };
        let delimiter = match_fence(&body[item_width..]);

        if delimiter.is_some()
            || body.trim().is_empty()
            || is_rule(body)
            || (indented && !nested_item)
        {
            if let Some((ps, pe)) = paragraph.take() {
                let r = trim_byte_range(text, ps, pe);
                if r.0 < r.1 {
                    ranges.push(r);
                }
            }
            if let Some((tok, _)) = delimiter {
                fence = Some((tok.to_string(), quote_depth, item_width));
            }
            continue;
        }

        let marker_end = heading.or_else(|| item.map(|(_, w)| w));
        if marker_end.is_some() || quote_depth > 0 {
            if let Some((ps, pe)) = paragraph.take() {
                let r = trim_byte_range(text, ps, pe);
                if r.0 < r.1 {
                    ranges.push(r);
                }
            }
            if let Some((ind, _)) = item {
                list_indent = Some(ind + 2);
            }
            let suffix_pos = heading.and_then(|he| find_heading_suffix(body, he.saturating_sub(1)));
            let body_start = start + quote_width + marker_end.unwrap_or(0);
            let body_end = suffix_pos.map_or(end, |sp| start + quote_width + sp);
            let visible = trim_byte_range(text, body_start, body_end.max(body_start));
            if visible.0 < visible.1 {
                ranges.push(visible);
            }
            continue;
        }

        list_indent = None;
        paragraph = Some(match paragraph {
            Some((ps, _)) => (ps, end),
            None => (start, end),
        });
    }

    if let Some((ps, pe)) = paragraph {
        let r = trim_byte_range(text, ps, pe);
        if r.0 < r.1 {
            ranges.push(r);
        }
    }
    ranges
}

/// Split an oversized byte range near its midpoint, preferring line/sentence/space boundaries.
pub fn split_passage(text: &str, start: usize, end: usize) -> Option<[(usize, usize); 2]> {
    let slice = &text[start..end];
    let char_count = slice.chars().count();
    if char_count < 2 {
        return None;
    }
    // Snap midpoint to a char boundary
    let mut mid_byte = start + (end - start) / 2;
    while mid_byte < end && !text.is_char_boundary(mid_byte) {
        mid_byte += 1;
    }
    if mid_byte == end {
        mid_byte = start + slice.chars().next()?.len_utf8();
    }

    let mut win_start = start + (end - start) / 4;
    while win_start < end && !text.is_char_boundary(win_start) {
        win_start += 1;
    }
    let mut win_end = end - (end - start) / 4;
    while win_end > start && !text.is_char_boundary(win_end) {
        win_end -= 1;
    }

    let window = if win_start < win_end {
        &text[win_start..win_end]
    } else {
        ""
    };

    let mut chosen = mid_byte;
    let pick_closest = |cuts: &[usize]| -> Option<usize> {
        cuts.iter()
            .copied()
            .filter(|&c| c > start && c < end)
            .min_by_key(|&c| c.abs_diff(mid_byte))
    };

    // 1. Line breaks
    let mut lb_cuts = Vec::new();
    let wb = window.as_bytes();
    let mut i = 0;
    while i < wb.len() {
        if wb[i] == b'\r' {
            let cut = if i + 1 < wb.len() && wb[i + 1] == b'\n' {
                i += 2;
                win_start + i
            } else {
                i += 1;
                win_start + i
            };
            lb_cuts.push(cut);
        } else if wb[i] == b'\n' {
            i += 1;
            lb_cuts.push(win_start + i);
        } else {
            i += 1;
        }
    }
    if let Some(c) = pick_closest(&lb_cuts) {
        chosen = c;
    } else {
        // 2. Sentence ends
        let mut sent_cuts = Vec::new();
        let mut iter = window.char_indices().peekable();
        while let Some((bi, ch)) = iter.next() {
            let after = bi + ch.len_utf8();
            if matches!(ch, '。' | '！' | '？' | '；') {
                sent_cuts.push(win_start + after);
            } else if matches!(ch, '.' | '!' | '?' | ';') {
                if let Some(&(_, next_ch)) = iter.peek() {
                    if next_ch.is_whitespace() {
                        sent_cuts.push(win_start + after);
                    }
                }
            }
        }
        if let Some(c) = pick_closest(&sent_cuts) {
            chosen = c;
        } else {
            // 3. Whitespace runs
            let mut sp_cuts = Vec::new();
            let mut in_ws = false;
            for (bi, ch) in window.char_indices() {
                if ch.is_whitespace() {
                    in_ws = true;
                } else if in_ws {
                    sp_cuts.push(win_start + bi);
                    in_ws = false;
                }
            }
            if in_ws {
                sp_cuts.push(win_end);
            }
            if let Some(c) = pick_closest(&sp_cuts) {
                chosen = c;
            }
        }
    }

    let left = trim_byte_range(text, start, chosen);
    let right = trim_byte_range(text, chosen, end);
    if left.0 < left.1 && right.0 < right.1 {
        Some([left, right])
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Normal,
    Fenced,
    Indented,
}

fn classify_lines(normalized: &str) -> Vec<(&str, LineKind)> {
    let mut out = Vec::new();
    let mut fence: Option<String> = None;
    for line in normalized.split('\n') {
        let delim = match_fence(line);
        if let Some(ref open) = fence {
            out.push((line, LineKind::Fenced));
            if let Some((tok, suffix)) = delim {
                if tok.as_bytes()[0] == open.as_bytes()[0]
                    && tok.len() >= open.len()
                    && suffix.trim().is_empty()
                {
                    fence = None;
                }
            }
        } else if let Some((tok, _)) = delim {
            fence = Some(tok.to_string());
            out.push((line, LineKind::Fenced));
        } else if !line.trim().is_empty() && (line.starts_with("    ") || line.starts_with('\t')) {
            out.push((line, LineKind::Indented));
        } else {
            out.push((line, LineKind::Normal));
        }
    }
    out
}

/// Trim excess blank lines for clean popup presentation while preserving code & rich spans.
pub fn format_popup_rich(content: &RichText) -> RichText {
    let normalized = content.text.replace("\r\n", "\n").replace('\r', "\n");
    let marked = classify_lines(&normalized);

    // Group runs of unstructured blank lines
    let mut groups: Vec<(Vec<&str>, LineKind, usize)> = Vec::new();
    let mut blanks: Vec<&str> = Vec::new();
    let mut blank_start_line = 0usize;
    for (idx, (line, kind)) in marked.into_iter().enumerate() {
        if kind == LineKind::Normal && line.trim().is_empty() {
            if blanks.is_empty() {
                blank_start_line = idx;
            }
            blanks.push(line);
            continue;
        }
        if !blanks.is_empty() {
            groups.push((std::mem::take(&mut blanks), LineKind::Normal, blank_start_line));
        }
        groups.push((vec![line], kind, idx));
    }
    if !blanks.is_empty() {
        groups.push((blanks, LineKind::Normal, blank_start_line));
    }

    let is_gap = |idx: usize| -> bool {
        let (ref lines, kind, _) = groups[idx];
        if kind != LineKind::Normal || !lines[0].trim().is_empty() {
            return false;
        }
        if idx > 0 && idx + 1 < groups.len() {
            !(groups[idx - 1].1 == LineKind::Indented && groups[idx + 1].1 == LineKind::Indented)
        } else {
            true
        }
    };

    if content.spans.is_empty() {
        let mut display = Vec::new();
        for idx in 0..groups.len() {
            if !is_gap(idx) {
                display.extend(groups[idx].0.iter().copied());
            } else if idx > 0 && idx + 1 < groups.len() {
                display.push("");
            }
        }
        return RichText::plain(display.join("\n"));
    }

    // Track original char ranges of each line in content.text in a single O(N) scan
    let mut line_char_ranges: Vec<(usize, usize)> = Vec::new();
    let mut line_start_char = 0usize;
    let mut char_idx = 0usize;
    let mut chars = content.text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            line_char_ranges.push((line_start_char, char_idx));
            char_idx += 1;
            if chars.peek() == Some(&'\n') {
                chars.next();
                char_idx += 1;
            }
            line_start_char = char_idx;
        } else if ch == '\n' {
            line_char_ranges.push((line_start_char, char_idx));
            char_idx += 1;
            line_start_char = char_idx;
        } else {
            char_idx += 1;
        }
    }
    line_char_ranges.push((line_start_char, char_idx));

    let mut out_lines: Vec<&str> = Vec::new();
    let mut out_spans: Vec<StyleSpan> = Vec::new();
    let mut offset = 0usize;
    let mut span_idx = 0usize;

    for idx in 0..groups.len() {
        if is_gap(idx) {
            if idx > 0 && idx + 1 < groups.len() {
                out_lines.push("");
                offset += 1;
            }
        } else {
            let base_line = groups[idx].2;
            for (k, &line) in groups[idx].0.iter().enumerate() {
                let (ls, le) = line_char_ranges
                    .get(base_line + k)
                    .copied()
                    .unwrap_or((0, 0));
                while span_idx < content.spans.len() {
                    let sp = &content.spans[span_idx];
                    if sp.start >= le {
                        break;
                    }
                    let left = sp.start.max(ls);
                    let right = sp.end.min(le);
                    if left < right {
                        out_spans.push(StyleSpan::new(
                            offset + left - ls,
                            offset + right - ls,
                            sp.styles,
                        ));
                    }
                    if sp.end > le {
                        break;
                    }
                    span_idx += 1;
                }
                out_lines.push(line);
                offset += line.chars().count() + 1;
            }
        }
    }
    RichText::new(out_lines.join("\n"), out_spans)
}

/// Join PDF/OCR soft line wraps while preserving blank lines, list items, and headings.
pub fn merge_soft_lines(text: &str) -> String {
    let is_item = |s: &str| -> bool {
        let t = s.trim_start();
        if t.is_empty() {
            return false;
        }
        let c = t.chars().next().unwrap();
        if matches!(c, '-' | '*' | '•' | '#' | '>') {
            return true;
        }
        if c.is_ascii_digit() {
            let rest = t.trim_start_matches(|ch: char| ch.is_ascii_digit());
            if let Some(p) = rest.chars().next() {
                return matches!(p, '.' | ')' | '、');
            }
        }
        false
    };

    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut output: Vec<String> = Vec::new();
    for raw in normalized.split('\n') {
        let line = raw.trim();
        if output.is_empty()
            || line.is_empty()
            || output.last().unwrap().is_empty()
            || is_item(line)
            || is_item(output.last().unwrap())
        {
            output.push(line.to_string());
            continue;
        }
        let prev = output.last_mut().unwrap();
        let last_ch = prev.chars().last().unwrap_or(' ');
        if matches!(last_ch, '.' | '!' | '?' | '。' | '！' | '？' | ':' | '：') {
            output.push(line.to_string());
        } else if last_ch == '-'
            && line.chars().next().is_some_and(|c| c.is_lowercase())
            && prev
                .chars()
                .rev()
                .nth(1)
                .is_some_and(|c| c.is_alphabetic())
        {
            prev.pop();
            prev.push_str(line);
        } else {
            let first_ch = line.chars().next().unwrap_or(' ');
            let join = if is_han(last_ch)
                || is_han(first_ch)
                || is_kana(last_ch)
                || is_kana(first_ch)
            {
                ""
            } else {
                " "
            };
            prev.push_str(join);
            prev.push_str(line);
        }
    }
    output.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::rich_text::InlineStyle;

    #[test]
    fn merge_soft_lines_avoids_spaces_for_japanese_hiragana_and_katakana() {
        assert_eq!(merge_soft_lines("これはテスト\nです"), "これはテストです");
        assert_eq!(merge_soft_lines("カタカナの\nテスト"), "カタカナのテスト");
        assert_eq!(
            merge_soft_lines("コンピューター\nシステム"),
            "コンピューターシステム"
        );
        assert_eq!(merge_soft_lines("漢字と\nひらがな"), "漢字とひらがな");
        assert_eq!(
            merge_soft_lines("Hello wrapped\nEnglish line"),
            "Hello wrapped English line"
        );
        // Korean Hangul uses spaces between words
        assert_eq!(
            merge_soft_lines("안녕하세요\n반갑습니다"),
            "안녕하세요 반갑습니다"
        );
    }

    #[test]
    fn format_popup_rich_preserves_multibyte_spans_across_crlf_and_blank_collapsing() {
        let text = "第一行\r\n\r\n\r\n第二行\r第三行";
        // Char offsets in `text`:
        // 0..3 = "第一行", 3='\r', 4='\n', 5='\r', 6='\n', 7='\r', 8='\n',
        // 9..12 = "第二行", 12='\r', 13..16 = "第三行"
        let rt = RichText::new(
            text,
            vec![
                StyleSpan::new(0, 3, InlineStyle::BOLD),
                StyleSpan::new(9, 12, InlineStyle::ITALIC),
                StyleSpan::new(13, 16, InlineStyle::UNDERLINE),
            ],
        );
        let formatted = format_popup_rich(&rt);
        assert_eq!(formatted.text, "第一行\n\n第二行\n第三行");
        // In formatted.text: 0..3="第一行", 3='\n', 4='\n', 5..8="第二行", 8='\n', 9..12="第三行"
        assert_eq!(
            formatted.spans,
            vec![
                StyleSpan::new(0, 3, InlineStyle::BOLD),
                StyleSpan::new(5, 8, InlineStyle::ITALIC),
                StyleSpan::new(9, 12, InlineStyle::UNDERLINE),
            ]
        );
    }
}
