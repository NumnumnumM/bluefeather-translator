//! Token-level inline diff engine tailored for mixed CJK + English translations.
//!
//! - Splits CJK characters individually so Chinese/Japanese/Korean edits highlight exact
//!   changed characters rather than entire sentences.
//! - Keeps ASCII/Latin words (including internal apostrophes, hyphens, and underscores)
//!   intact as word tokens, with whitespace runs and punctuation as separate tokens.
//! - Uses O(N*M) LCS on trimmed differing regions with a fast line/sentence-level fallback
//!   above 1,200 tokens so huge paragraphs never stall the UI.

use crate::core::rich_text::{InlineStyle, RichText, StyleSpan};

/// Maximum remaining differing tokens per side for direct token-level O(N*M) LCS.
const MAX_LCS_TOKENS: usize = 1200;

/// Maximum tokens per side when refining a single replaced line inside the large-text fallback.
const MAX_LINE_REFINE_TOKENS: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiffSummary {
    pub added_tokens: usize,
    pub deleted_tokens: usize,
    pub equal_tokens: usize,
    pub identical: bool,
}

#[inline]
fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2EBEF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{31F0}'..='\u{31FF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{1100}'..='\u{11FF}'
    )
}

#[inline]
fn is_word_core(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || (ch.is_alphabetic() && !is_cjk_char(ch))
}

#[inline]
fn is_newline_token(tok: &str) -> bool {
    matches!(tok, "\n" | "\r" | "\r\n")
}

#[inline]
fn is_whitespace_token(tok: &str) -> bool {
    !tok.is_empty() && tok.chars().all(char::is_whitespace)
}

#[inline]
fn is_sentence_break_token(tok: &str) -> bool {
    matches!(tok, "。" | "！" | "？" | "；" | "." | "!" | "?" | ";")
}

/// Tokenize text for inline diffing:
/// - CJK ideographs, Kana, and Hangul become single-character tokens.
/// - Latin/alphanumeric words (`[A-Za-z0-9_]` with internal `'` or `-`) stay whole words.
/// - Line breaks (`\r\n`, `\n`, `\r`) are individual tokens.
/// - Horizontal whitespace runs stay grouped as single tokens.
/// - Punctuation and other symbols become single-character tokens.
///
/// Concatenating all returned slices reproduces `s` losslessly.
pub fn tokenize_diff(s: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let bytes = s.as_bytes();
    let len = s.len();
    let mut i = 0usize;

    while i < len {
        let rest = &s[i..];
        let Some(ch) = rest.chars().next() else {
            break;
        };

        // Line breaks as discrete tokens
        if ch == '\r' {
            if i + 1 < len && bytes[i + 1] == b'\n' {
                tokens.push(&s[i..i + 2]);
                i += 2;
            } else {
                tokens.push(&s[i..i + 1]);
                i += 1;
            }
            continue;
        }
        if ch == '\n' {
            tokens.push(&s[i..i + 1]);
            i += 1;
            continue;
        }

        // Contiguous horizontal whitespace run
        if ch.is_whitespace() {
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let Some(next) = s[i..].chars().next() else {
                    break;
                };
                if next.is_whitespace() && next != '\n' && next != '\r' {
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(&s[start..i]);
            continue;
        }

        // Individual CJK characters
        if is_cjk_char(ch) {
            let end = i + ch.len_utf8();
            tokens.push(&s[i..end]);
            i = end;
            continue;
        }

        // Word tokens: alphanumeric/underscore + internal apostrophes/hyphens flanked by word chars
        if is_word_core(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let Some(next) = s[i..].chars().next() else {
                    break;
                };
                if is_word_core(next) {
                    i += next.len_utf8();
                } else if next == '\'' || next == '-' {
                    let after = i + next.len_utf8();
                    if after < len {
                        if let Some(peek) = s[after..].chars().next() {
                            if is_word_core(peek) {
                                i = after + peek.len_utf8();
                                continue;
                            }
                        }
                    }
                    break;
                } else {
                    break;
                }
            }
            tokens.push(&s[start..i]);
            continue;
        }

        // Punctuation / symbol / emoji
        let end = i + ch.len_utf8();
        tokens.push(&s[i..end]);
        i = end;
    }

    tokens
}

/// Compute token-level inline diff operations and summary statistics between `before` and `after`.
pub fn compute_inline_diff<'a>(before: &'a str, after: &'a str) -> (Vec<DiffOp<'a>>, DiffSummary) {
    if before == after {
        let tokens = tokenize_diff(before);
        let mut equal_tokens = 0usize;
        let ops = tokens
            .into_iter()
            .map(|t| {
                if !is_whitespace_token(t) {
                    equal_tokens += 1;
                }
                DiffOp::Equal(t)
            })
            .collect();
        return (
            ops,
            DiffSummary {
                added_tokens: 0,
                deleted_tokens: 0,
                equal_tokens,
                identical: true,
            },
        );
    }

    if before.is_empty() {
        let tokens = tokenize_diff(after);
        let mut added_tokens = 0usize;
        let ops = tokens
            .into_iter()
            .map(|t| {
                if !is_whitespace_token(t) {
                    added_tokens += 1;
                }
                DiffOp::Insert(t)
            })
            .collect();
        return (
            ops,
            DiffSummary {
                added_tokens,
                deleted_tokens: 0,
                equal_tokens: 0,
                identical: false,
            },
        );
    }

    if after.is_empty() {
        let tokens = tokenize_diff(before);
        let mut deleted_tokens = 0usize;
        let ops = tokens
            .into_iter()
            .map(|t| {
                if !is_whitespace_token(t) {
                    deleted_tokens += 1;
                }
                DiffOp::Delete(t)
            })
            .collect();
        return (
            ops,
            DiffSummary {
                added_tokens: 0,
                deleted_tokens,
                equal_tokens: 0,
                identical: false,
            },
        );
    }

    let ta = tokenize_diff(before);
    let tb = tokenize_diff(after);
    let mut ops = Vec::with_capacity(ta.len().max(tb.len()) + 16);
    diff_token_slices(&ta, &tb, &mut ops);
    normalize_hunk_order(&mut ops);

    let mut summary = DiffSummary {
        added_tokens: 0,
        deleted_tokens: 0,
        equal_tokens: 0,
        identical: false,
    };
    for &op in &ops {
        match op {
            DiffOp::Equal(t) if !is_whitespace_token(t) => summary.equal_tokens += 1,
            DiffOp::Delete(t) if !is_whitespace_token(t) => summary.deleted_tokens += 1,
            DiffOp::Insert(t) if !is_whitespace_token(t) => summary.added_tokens += 1,
            _ => {}
        }
    }

    (ops, summary)
}

fn diff_token_slices<'a>(a: &[&'a str], b: &[&'a str], out: &mut Vec<DiffOp<'a>>) {
    let prefix = a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count();
    for &t in &a[..prefix] {
        out.push(DiffOp::Equal(t));
    }

    let rem_a = &a[prefix..];
    let rem_b = &b[prefix..];
    let suffix = rem_a
        .iter()
        .rev()
        .zip(rem_b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();

    let mid_a = &rem_a[..rem_a.len() - suffix];
    let mid_b = &rem_b[..rem_b.len() - suffix];

    if mid_a.is_empty() {
        for &t in mid_b {
            out.push(DiffOp::Insert(t));
        }
    } else if mid_b.is_empty() {
        for &t in mid_a {
            out.push(DiffOp::Delete(t));
        }
    } else if mid_a.len() <= MAX_LCS_TOKENS && mid_b.len() <= MAX_LCS_TOKENS {
        lcs_tokens(mid_a, mid_b, out);
    } else {
        diff_large_fallback(mid_a, mid_b, out);
    }

    for &t in &rem_a[rem_a.len() - suffix..] {
        out.push(DiffOp::Equal(t));
    }
}

/// Exact O(N*M) LCS over token slices (`a.len() <= MAX_LCS_TOKENS`, `b.len() <= MAX_LCS_TOKENS`).
fn lcs_tokens<'a>(a: &[&'a str], b: &[&'a str], out: &mut Vec<DiffOp<'a>>) {
    let m = a.len();
    let n = b.len();
    let stride = n + 1;
    let mut dp = vec![0u16; (m + 1) * stride];

    for i in (0..m).rev() {
        let row = i * stride;
        let next_row = (i + 1) * stride;
        let ai = a[i];
        for j in (0..n).rev() {
            dp[row + j] = if ai == b[j] {
                dp[next_row + j + 1] + 1
            } else {
                dp[next_row + j].max(dp[row + j + 1])
            };
        }
    }

    let mut i = 0usize;
    let mut j = 0usize;
    while i < m && j < n {
        if a[i] == b[j] {
            out.push(DiffOp::Equal(a[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + j + 1] {
            out.push(DiffOp::Delete(a[i]));
            i += 1;
        } else {
            out.push(DiffOp::Insert(b[j]));
            j += 1;
        }
    }
    while i < m {
        out.push(DiffOp::Delete(a[i]));
        i += 1;
    }
    while j < n {
        out.push(DiffOp::Insert(b[j]));
        j += 1;
    }
}

/// Split a token slice into line sub-slices (each ending immediately after a newline token).
fn split_token_lines<'a, 'b>(tokens: &'b [&'a str]) -> Vec<&'b [&'a str]> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (idx, &tok) in tokens.iter().enumerate() {
        if is_newline_token(tok) {
            lines.push(&tokens[start..=idx]);
            start = idx + 1;
        }
    }
    if start < tokens.len() {
        lines.push(&tokens[start..]);
    }
    lines
}

/// Split a single-line large token slice into sentence sub-slices for graceful refinement.
fn split_token_sentences<'a, 'b>(tokens: &'b [&'a str]) -> Vec<&'b [&'a str]> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    for (idx, &tok) in tokens.iter().enumerate() {
        if is_sentence_break_token(tok) {
            parts.push(&tokens[start..=idx]);
            start = idx + 1;
        }
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

/// Graceful line-level (and sentence-level) fallback when token count exceeds `MAX_LCS_TOKENS`.
fn diff_large_fallback<'a>(a: &[&'a str], b: &[&'a str], out: &mut Vec<DiffOp<'a>>) {
    let lines_a = split_token_lines(a);
    let lines_b = split_token_lines(b);
    if lines_a.len() > 1 || lines_b.len() > 1 {
        diff_chunks_lcs(&lines_a, &lines_b, true, out);
        return;
    }

    // Single huge line without newlines -> try sentence chunks
    let sents_a = split_token_sentences(a);
    let sents_b = split_token_sentences(b);
    if sents_a.len() > 1 || sents_b.len() > 1 {
        diff_chunks_lcs(&sents_a, &sents_b, true, out);
        return;
    }

    // Degenerate huge single sentence with no punctuation -> emit cleanly in O(N)
    for &t in a {
        out.push(DiffOp::Delete(t));
    }
    for &t in b {
        out.push(DiffOp::Insert(t));
    }
}

#[derive(Clone, Copy)]
enum ChunkOp<'a, 'b> {
    Equal(&'b [&'a str]),
    Delete(&'b [&'a str]),
    Insert(&'b [&'a str]),
}

fn diff_chunks_lcs<'a, 'b>(
    chunks_a: &[&'b [&'a str]],
    chunks_b: &[&'b [&'a str]],
    refine_pairs: bool,
    out: &mut Vec<DiffOp<'a>>,
) {
    let prefix = chunks_a
        .iter()
        .zip(chunks_b.iter())
        .take_while(|(x, y)| x == y)
        .count();
    for &chunk in &chunks_a[..prefix] {
        for &t in chunk {
            out.push(DiffOp::Equal(t));
        }
    }

    let rem_a = &chunks_a[prefix..];
    let rem_b = &chunks_b[prefix..];
    let suffix = rem_a
        .iter()
        .rev()
        .zip(rem_b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();

    let mid_a = &rem_a[..rem_a.len() - suffix];
    let mid_b = &rem_b[..rem_b.len() - suffix];

    if mid_a.is_empty() {
        for &chunk in mid_b {
            for &t in chunk {
                out.push(DiffOp::Insert(t));
            }
        }
    } else if mid_b.is_empty() {
        for &chunk in mid_a {
            for &t in chunk {
                out.push(DiffOp::Delete(t));
            }
        }
    } else if mid_a.len() <= MAX_LCS_TOKENS && mid_b.len() <= MAX_LCS_TOKENS {
        let m = mid_a.len();
        let n = mid_b.len();
        let stride = n + 1;
        let mut dp = vec![0u16; (m + 1) * stride];
        for i in (0..m).rev() {
            let row = i * stride;
            let next_row = (i + 1) * stride;
            for j in (0..n).rev() {
                dp[row + j] = if mid_a[i] == mid_b[j] {
                    dp[next_row + j + 1] + 1
                } else {
                    dp[next_row + j].max(dp[row + j + 1])
                };
            }
        }

        let mut chunk_ops = Vec::with_capacity(m + n);
        let mut i = 0usize;
        let mut j = 0usize;
        while i < m && j < n {
            if mid_a[i] == mid_b[j] {
                chunk_ops.push(ChunkOp::Equal(mid_a[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * stride + j] >= dp[i * stride + j + 1] {
                chunk_ops.push(ChunkOp::Delete(mid_a[i]));
                i += 1;
            } else {
                chunk_ops.push(ChunkOp::Insert(mid_b[j]));
                j += 1;
            }
        }
        while i < m {
            chunk_ops.push(ChunkOp::Delete(mid_a[i]));
            i += 1;
        }
        while j < n {
            chunk_ops.push(ChunkOp::Insert(mid_b[j]));
            j += 1;
        }

        // Flush chunk ops, refining small paired replacement lines/sentences at token level
        let mut idx = 0usize;
        while idx < chunk_ops.len() {
            if let ChunkOp::Equal(chunk) = chunk_ops[idx] {
                for &t in chunk {
                    out.push(DiffOp::Equal(t));
                }
                idx += 1;
                continue;
            }
            let mut dels: Vec<&'b [&'a str]> = Vec::new();
            let mut inss: Vec<&'b [&'a str]> = Vec::new();
            while idx < chunk_ops.len() {
                match chunk_ops[idx] {
                    ChunkOp::Equal(_) => break,
                    ChunkOp::Delete(c) => {
                        dels.push(c);
                        idx += 1;
                    }
                    ChunkOp::Insert(c) => {
                        inss.push(c);
                        idx += 1;
                    }
                }
            }
            if refine_pairs && !dels.is_empty() && !inss.is_empty() {
                let paired = dels.len().min(inss.len());
                for p in 0..paired {
                    let da = dels[p];
                    let ib = inss[p];
                    if da.len() <= MAX_LINE_REFINE_TOKENS && ib.len() <= MAX_LINE_REFINE_TOKENS {
                        lcs_tokens(da, ib, out);
                    } else {
                        for &t in da {
                            out.push(DiffOp::Delete(t));
                        }
                        for &t in ib {
                            out.push(DiffOp::Insert(t));
                        }
                    }
                }
                for &da in &dels[paired..] {
                    for &t in da {
                        out.push(DiffOp::Delete(t));
                    }
                }
                for &ib in &inss[paired..] {
                    for &t in ib {
                        out.push(DiffOp::Insert(t));
                    }
                }
            } else {
                for &da in &dels {
                    for &t in da {
                        out.push(DiffOp::Delete(t));
                    }
                }
                for &ib in &inss {
                    for &t in ib {
                        out.push(DiffOp::Insert(t));
                    }
                }
            }
        }
    } else {
        // Extremely massive (>1200 differing lines) -> strict O(N) emit
        for &chunk in mid_a {
            for &t in chunk {
                out.push(DiffOp::Delete(t));
            }
        }
        for &chunk in mid_b {
            for &t in chunk {
                out.push(DiffOp::Insert(t));
            }
        }
    }

    for &chunk in &rem_a[rem_a.len() - suffix..] {
        for &t in chunk {
            out.push(DiffOp::Equal(t));
        }
    }
}

/// Ensure that within every non-Equal hunk, all `Delete` operations precede all `Insert`
/// operations so replacements read cleanly (`[deleted][inserted]`) instead of interleaving.
fn normalize_hunk_order(ops: &mut [DiffOp<'_>]) {
    let mut i = 0usize;
    while i < ops.len() {
        if matches!(ops[i], DiffOp::Equal(_)) {
            i += 1;
            continue;
        }
        let start = i;
        while i < ops.len() && !matches!(ops[i], DiffOp::Equal(_)) {
            i += 1;
        }
        let hunk = &mut ops[start..i];
        let mut ordered = Vec::with_capacity(hunk.len());
        for &op in hunk.iter() {
            if matches!(op, DiffOp::Delete(_)) {
                ordered.push(op);
            }
        }
        for &op in hunk.iter() {
            if matches!(op, DiffOp::Insert(_)) {
                ordered.push(op);
            }
        }
        hunk.copy_from_slice(&ordered);
    }
}

/// Append a contiguous run of changed tokens (`Delete` or `Insert`) into `text` and `spans`:
/// - Preserves 100% of characters in `text`.
/// - Keeps newline tokens unstyled so RichEdit highlight backgrounds never bleed weirdly.
/// - Leaves leading/trailing boundary horizontal spaces unstyled when non-whitespace tokens
///   exist in the run, producing crisp word-hugging highlights.
fn push_styled_run(
    tokens: &[&str],
    style: InlineStyle,
    text: &mut String,
    char_pos: &mut usize,
    spans: &mut Vec<StyleSpan>,
) {
    if tokens.is_empty() {
        return;
    }

    let first_non_ws = tokens.iter().position(|t| !is_whitespace_token(t));
    let last_non_ws = tokens.iter().rposition(|t| !is_whitespace_token(t));

    for (idx, &tok) in tokens.iter().enumerate() {
        let start = *char_pos;
        let len = tok.chars().count();
        text.push_str(tok);
        *char_pos += len;

        if len == 0 || is_newline_token(tok) {
            continue;
        }

        let should_style = match (first_non_ws, last_non_ws) {
            (Some(lo), Some(hi)) => idx >= lo && idx <= hi,
            // Pure horizontal-whitespace diff run -> still highlight it so the diff is visible
            _ => true,
        };

        if should_style {
            spans.push(StyleSpan::new(start, *char_pos, style));
        }
    }
}

/// Render a unified inline diff `RichText` showing deletions with `DIFF_DEL | STRIKE`
/// and insertions with `DIFF_ADD`.
pub fn render_inline_diff_rich(before: &str, after: &str) -> (RichText, DiffSummary) {
    let (ops, summary) = compute_inline_diff(before, after);
    if summary.identical {
        return (RichText::plain(after), summary);
    }

    let del_style = InlineStyle::DIFF_DEL.union(InlineStyle::STRIKE);
    let add_style = InlineStyle::DIFF_ADD;
    let mut text = String::with_capacity(before.len().max(after.len()) + 32);
    let mut spans = Vec::new();
    let mut char_pos = 0usize;

    let mut i = 0usize;
    while i < ops.len() {
        match ops[i] {
            DiffOp::Equal(t) => {
                text.push_str(t);
                char_pos += t.chars().count();
                i += 1;
            }
            DiffOp::Delete(_) => {
                let mut run = Vec::new();
                while i < ops.len() {
                    if let DiffOp::Delete(t) = ops[i] {
                        run.push(t);
                        i += 1;
                    } else {
                        break;
                    }
                }
                push_styled_run(&run, del_style, &mut text, &mut char_pos, &mut spans);
            }
            DiffOp::Insert(_) => {
                let mut run = Vec::new();
                while i < ops.len() {
                    if let DiffOp::Insert(t) = ops[i] {
                        run.push(t);
                        i += 1;
                    } else {
                        break;
                    }
                }
                push_styled_run(&run, add_style, &mut text, &mut char_pos, &mut spans);
            }
        }
    }

    (RichText::new(text, spans), summary)
}

/// Render side-by-side diff `RichText` panes:
/// - Left pane contains the exact `before` text with `DIFF_DEL | STRIKE` on removed tokens.
/// - Right pane contains the exact `after` text with `DIFF_ADD` on inserted tokens.
pub fn render_side_by_side_diff_rich(before: &str, after: &str) -> (RichText, RichText, DiffSummary) {
    let (ops, summary) = compute_inline_diff(before, after);
    if summary.identical {
        return (RichText::plain(before), RichText::plain(after), summary);
    }

    let del_style = InlineStyle::DIFF_DEL.union(InlineStyle::STRIKE);
    let add_style = InlineStyle::DIFF_ADD;

    let mut left_text = String::with_capacity(before.len());
    let mut left_spans = Vec::new();
    let mut left_pos = 0usize;

    let mut right_text = String::with_capacity(after.len());
    let mut right_spans = Vec::new();
    let mut right_pos = 0usize;

    let mut i = 0usize;
    while i < ops.len() {
        match ops[i] {
            DiffOp::Equal(t) => {
                let c = t.chars().count();
                left_text.push_str(t);
                left_pos += c;
                right_text.push_str(t);
                right_pos += c;
                i += 1;
            }
            DiffOp::Delete(_) => {
                let mut run = Vec::new();
                while i < ops.len() {
                    if let DiffOp::Delete(t) = ops[i] {
                        run.push(t);
                        i += 1;
                    } else {
                        break;
                    }
                }
                push_styled_run(&run, del_style, &mut left_text, &mut left_pos, &mut left_spans);
            }
            DiffOp::Insert(_) => {
                let mut run = Vec::new();
                while i < ops.len() {
                    if let DiffOp::Insert(t) = ops[i] {
                        run.push(t);
                        i += 1;
                    } else {
                        break;
                    }
                }
                push_styled_run(
                    &run,
                    add_style,
                    &mut right_text,
                    &mut right_pos,
                    &mut right_spans,
                );
            }
        }
    }

    (
        RichText::new(left_text, left_spans),
        RichText::new(right_text, right_spans),
        summary,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_cjk_english_punctuation_losslessly() {
        let s = "蓝羽翻译 v2.3: don't break well-known snake_case!\n第二行  测试";
        let tokens = tokenize_diff(s);
        assert_eq!(tokens.concat(), s);
        assert!(tokens.contains(&"蓝"));
        assert!(tokens.contains(&"羽"));
        assert!(tokens.contains(&"don't"));
        assert!(tokens.contains(&"well-known"));
        assert!(tokens.contains(&"snake_case"));
        assert!(tokens.contains(&"\n"));
        assert!(tokens.contains(&"  "));
    }

    #[test]
    fn cjk_replacement_highlights_only_changed_chars() {
        let (left, right, summary) =
            render_side_by_side_diff_rich("人工智能正在改变世界。", "人工智能深刻重塑世界。");
        assert!(!summary.identical);
        assert_eq!(summary.deleted_tokens, 4);
        assert_eq!(summary.added_tokens, 4);
        assert_eq!(left.text, "人工智能正在改变世界。");
        assert_eq!(right.text, "人工智能深刻重塑世界。");
        assert_eq!(left.spans.len(), 1);
        assert_eq!(left.spans[0].start, 4);
        assert_eq!(left.spans[0].end, 8);
        assert_eq!(
            left.spans[0].styles,
            InlineStyle::DIFF_DEL.union(InlineStyle::STRIKE)
        );
        assert_eq!(right.spans.len(), 1);
        assert_eq!(right.spans[0].start, 4);
        assert_eq!(right.spans[0].end, 8);
        assert_eq!(right.spans[0].styles, InlineStyle::DIFF_ADD);
    }

    #[test]
    fn large_token_diff_triggers_graceful_fallback_quickly() {
        let before = (0..120)
            .map(|i| format!("第{i}行：蓝羽翻译提供了精准流畅的多引擎对照体验。\n"))
            .collect::<String>();
        let after = (0..120)
            .map(|i| {
                if i == 50 {
                    format!("第{i}行：蓝羽翻译提供了极致丝滑的多引擎复核体验。\n")
                } else if i == 100 {
                    format!("第{i}行：蓝羽翻译新增了行内差异高亮功能。\n")
                } else {
                    format!("第{i}行：蓝羽翻译提供了精准流畅的多引擎对照体验。\n")
                }
            })
            .collect::<String>();
        assert!(tokenize_diff(&before).len() > 1500);
        let (left, right, summary) = render_side_by_side_diff_rich(&before, &after);
        assert_eq!(left.text, before);
        assert_eq!(right.text, after);
        assert!(!summary.identical);
        assert!(summary.added_tokens > 0 && summary.added_tokens < 40);
        assert!(summary.deleted_tokens > 0 && summary.deleted_tokens < 40);
    }
}
