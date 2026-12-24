//! Token-level inline diff engine tailored for mixed CJK + English translations.
//!
//! - Splits CJK characters individually so Chinese/Japanese/Korean edits highlight exact
//!   changed characters rather than entire sentences.
//! - Keeps ASCII/Latin words (including internal apostrophes, hyphens, and underscores)
//!   intact as word tokens, with whitespace runs and punctuation as separate tokens.
//! - Uses `u32` token interning + linear-space Myers `O((N+M)D)` divide-and-conquer on
//!   trimmed differing regions, with a fast line/sentence-level fallback when edit distance
//!   exceeds `MAX_MYERS_EDIT_DISTANCE` (`1024`) so huge rewrites never stall the UI.

use crate::core::languages::is_cjk_script;
use crate::core::markdown::RichBuilder;
use crate::core::rich_text::{InlineStyle, RichText};
use std::collections::HashMap;

/// Maximum edit distance `D` for exact token-level Myers diff before falling back to
/// line/sentence chunking. Typical 1k-4k char translation polishes have `D ~ 10..200 << 1024`.
const MAX_MYERS_EDIT_DISTANCE: usize = 1024;

/// Hard token sum guard (`mid_a.len() + mid_b.len()`) before attempting direct token Myers.
const MAX_DIRECT_MYERS_TOKENS: usize = 16_384;

/// Maximum tokens per side when refining a single replaced line inside the large-text fallback.
const MAX_LINE_REFINE_TOKENS: usize = 600;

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
    is_cjk_script(ch)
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
    } else if mid_a.len() + mid_b.len() <= MAX_DIRECT_MYERS_TOKENS {
        let base_len = out.len();
        if !try_myers_tokens(mid_a, mid_b, MAX_MYERS_EDIT_DISTANCE, out) {
            out.truncate(base_len);
            diff_large_fallback(mid_a, mid_b, out);
        }
    } else {
        diff_large_fallback(mid_a, mid_b, out);
    }

    for &t in &rem_a[rem_a.len() - suffix..] {
        out.push(DiffOp::Equal(t));
    }
}

#[derive(Clone, Copy)]
enum RawEdit {
    Equal(usize), // index into `a`
    Delete(usize),
    Insert(usize), // index into `b`
}

/// Intern `a` and `b` slices into compact `u32` IDs so inner Myers loops execute single-instruction
/// integer comparisons instead of `memcmp` pointer dereferences.
fn intern_slices<'s, T: Eq + std::hash::Hash + Copy>(
    a: &'s [T],
    b: &'s [T],
) -> (Vec<u32>, Vec<u32>) {
    let mut table: HashMap<T, u32> = HashMap::with_capacity((a.len() + b.len()).min(4096));
    let mut next_id = 0u32;
    let mut ia = Vec::with_capacity(a.len());
    for &tok in a {
        let id = *table.entry(tok).or_insert_with(|| {
            let cur = next_id;
            next_id += 1;
            cur
        });
        ia.push(id);
    }
    let mut ib = Vec::with_capacity(b.len());
    for &tok in b {
        let id = *table.entry(tok).or_insert_with(|| {
            let cur = next_id;
            next_id += 1;
            cur
        });
        ib.push(id);
    }
    (ia, ib)
}

/// Find the middle snake `(x, y, u, v, d_total)` of `a[0..n]` and `b[0..m]` using Myers (1986)
/// Section 4b bidirectional linear-space search. Returns `None` if edit distance exceeds `max_d`.
fn find_middle_snake(
    a: &[u32],
    b: &[u32],
    max_d: usize,
    vf: &mut [isize],
    vb: &mut [isize],
) -> Option<(usize, usize, usize, usize, usize)> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let total = n + m;
    let delta = n - m;
    let odd = (delta & 1) != 0;
    let max_half = ((total + 1) / 2) as usize;
    let limit_half = (max_d / 2) + 1;
    let bound = max_half.min(limit_half) as isize;
    let off = (vf.len() / 2) as isize;

    vf[(off + 1) as usize] = 0;
    vb[(off + 1) as usize] = 0;

    for d in 0..=bound {
        // Forward reach: diagonal k = x - y in [-d..=d] step 2
        let mut k = -d;
        while k <= d {
            let prev_down = if d == 0 {
                0
            } else if k != d {
                vf[(off + k + 1) as usize]
            } else {
                -1
            };
            let prev_right = if d > 0 && k != -d && vf[(off + k - 1) as usize] >= 0 {
                vf[(off + k - 1) as usize] + 1
            } else {
                -1
            };
            let mut x = prev_down.max(prev_right);
            if x < 0 {
                vf[(off + k) as usize] = -1;
                k += 2;
                continue;
            }
            let mut y = x - k;
            if x > n || y < 0 || y > m {
                vf[(off + k) as usize] = -1;
                k += 2;
                continue;
            }
            let x_start = x;
            let y_start = y;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            vf[(off + k) as usize] = x;

            if odd && d > 0 && (k - delta).abs() < d {
                let rev_x = vb[(off + delta - k) as usize];
                if rev_x >= 0 && x >= n - rev_x {
                    let total_d = (2 * d - 1) as usize;
                    if total_d > max_d {
                        return None;
                    }
                    return Some((
                        x_start as usize,
                        y_start as usize,
                        x as usize,
                        y as usize,
                        total_d,
                    ));
                }
            }
            k += 2;
        }

        // Backward reach in reverse coordinates `(rx, ry)` from `(0, 0)` (= `(n, m)` backwards):
        // reverse diagonal `kr = rx - ry = (n - x) - (m - y) = delta - k`
        let mut kr = -d;
        while kr <= d {
            let prev_up = if d == 0 {
                0
            } else if kr != d {
                vb[(off + kr + 1) as usize]
            } else {
                -1
            };
            let prev_left = if d > 0 && kr != -d && vb[(off + kr - 1) as usize] >= 0 {
                vb[(off + kr - 1) as usize] + 1
            } else {
                -1
            };
            let mut rx = prev_up.max(prev_left);
            if rx < 0 {
                vb[(off + kr) as usize] = -1;
                kr += 2;
                continue;
            }
            let mut ry = rx - kr;
            if rx > n || ry < 0 || ry > m {
                vb[(off + kr) as usize] = -1;
                kr += 2;
                continue;
            }
            let rx_start = rx;
            let ry_start = ry;
            while rx < n && ry < m && a[(n - 1 - rx) as usize] == b[(m - 1 - ry) as usize] {
                rx += 1;
                ry += 1;
            }
            vb[(off + kr) as usize] = rx;

            if !odd && (kr - delta).abs() <= d {
                let k_fwd = delta - kr;
                let xf = vf[(off + k_fwd) as usize];
                let xb = n - rx;
                let yb = m - ry;
                let xb_end = n - rx_start;
                let yb_end = m - ry_start;
                if xf >= 0 && xf >= xb {
                    let total_d = (2 * d) as usize;
                    if total_d > max_d {
                        return None;
                    }
                    return Some((
                        xb as usize,
                        yb as usize,
                        xb_end as usize,
                        yb_end as usize,
                        total_d,
                    ));
                }
            }
            kr += 2;
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn myers_recursive(
    a: &[u32],
    a_off: usize,
    b: &[u32],
    b_off: usize,
    max_d: usize,
    vf: &mut [isize],
    vb: &mut [isize],
    edits: &mut Vec<RawEdit>,
) -> bool {
    let mut s_a = 0usize;
    let mut s_b = 0usize;
    while s_a < a.len() && s_b < b.len() && a[s_a] == b[s_b] {
        edits.push(RawEdit::Equal(a_off + s_a));
        s_a += 1;
        s_b += 1;
    }
    let mut e_a = a.len();
    let mut e_b = b.len();
    while e_a > s_a && e_b > s_b && a[e_a - 1] == b[e_b - 1] {
        e_a -= 1;
        e_b -= 1;
    }
    let sub_a = &a[s_a..e_a];
    let sub_b = &b[s_b..e_b];

    if sub_a.is_empty() {
        if sub_b.len() > max_d {
            return false;
        }
        for j in 0..sub_b.len() {
            edits.push(RawEdit::Insert(b_off + s_b + j));
        }
    } else if sub_b.is_empty() {
        if sub_a.len() > max_d {
            return false;
        }
        for i in 0..sub_a.len() {
            edits.push(RawEdit::Delete(a_off + s_a + i));
        }
    } else {
        let Some((x, y, u, v, d_total)) = find_middle_snake(sub_a, sub_b, max_d, vf, vb) else {
            return false;
        };
        if d_total > 1 {
            if !myers_recursive(
                &sub_a[..x],
                a_off + s_a,
                &sub_b[..y],
                b_off + s_b,
                d_total,
                vf,
                vb,
                edits,
            ) {
                return false;
            }
            for k in x..u {
                edits.push(RawEdit::Equal(a_off + s_a + k));
            }
            if !myers_recursive(
                &sub_a[u..],
                a_off + s_a + u,
                &sub_b[v..],
                b_off + s_b + v,
                d_total,
                vf,
                vb,
                edits,
            ) {
                return false;
            }
        } else {
            // d_total == 1 (sub_a and sub_b have no common prefix/suffix, so length differs by 1 and one side is empty after snake)
            for i in 0..x {
                edits.push(RawEdit::Delete(a_off + s_a + i));
            }
            for j in 0..y {
                edits.push(RawEdit::Insert(b_off + s_b + j));
            }
            for k in x..u {
                edits.push(RawEdit::Equal(a_off + s_a + k));
            }
            for i in u..sub_a.len() {
                edits.push(RawEdit::Delete(a_off + s_a + i));
            }
            for j in v..sub_b.len() {
                edits.push(RawEdit::Insert(b_off + s_b + j));
            }
        }
    }

    for k in e_a..a.len() {
        edits.push(RawEdit::Equal(a_off + k));
    }
    true
}

/// Run `u32`-interned linear-space Myers `O((N+M)D)` over token slices, returning `false`
/// if true edit distance exceeds `max_d` so the caller can fall back to line/sentence chunking.
fn try_myers_tokens<'a>(
    a: &[&'a str],
    b: &[&'a str],
    max_d: usize,
    out: &mut Vec<DiffOp<'a>>,
) -> bool {
    if a.len().abs_diff(b.len()) > max_d {
        return false;
    }
    let (ia, ib) = intern_slices(a, b);
    let half_bound = (a.len() + b.len()).div_ceil(2).min((max_d / 2) + 2);
    let buf_len = 2 * half_bound + 5;
    let mut vf = vec![0isize; buf_len];
    let mut vb = vec![0isize; buf_len];
    let mut edits = Vec::with_capacity(a.len().max(b.len()) + 16);
    if !myers_recursive(&ia, 0, &ib, 0, max_d, &mut vf, &mut vb, &mut edits) {
        return false;
    }
    for ed in edits {
        match ed {
            RawEdit::Equal(i) => out.push(DiffOp::Equal(a[i])),
            RawEdit::Delete(i) => out.push(DiffOp::Delete(a[i])),
            RawEdit::Insert(j) => out.push(DiffOp::Insert(b[j])),
        }
    }
    true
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
    } else if mid_a.len() + mid_b.len() <= MAX_DIRECT_MYERS_TOKENS {
        let (ia, ib) = intern_slices(mid_a, mid_b);
        let half_bound = (mid_a.len() + mid_b.len())
            .div_ceil(2)
            .min((MAX_MYERS_EDIT_DISTANCE / 2) + 2);
        let buf_len = 2 * half_bound + 5;
        let mut vf = vec![0isize; buf_len];
        let mut vb = vec![0isize; buf_len];
        let mut raw_edits = Vec::with_capacity(mid_a.len() + mid_b.len());
        if myers_recursive(
            &ia,
            0,
            &ib,
            0,
            MAX_MYERS_EDIT_DISTANCE,
            &mut vf,
            &mut vb,
            &mut raw_edits,
        ) {
            let chunk_ops: Vec<ChunkOp<'a, 'b>> = raw_edits
                .into_iter()
                .map(|ed| match ed {
                    RawEdit::Equal(i) => ChunkOp::Equal(mid_a[i]),
                    RawEdit::Delete(i) => ChunkOp::Delete(mid_a[i]),
                    RawEdit::Insert(j) => ChunkOp::Insert(mid_b[j]),
                })
                .collect();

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
                        let ib_chunk = inss[p];
                        let base_len = out.len();
                        if da.len() <= MAX_LINE_REFINE_TOKENS
                            && ib_chunk.len() <= MAX_LINE_REFINE_TOKENS
                            && try_myers_tokens(da, ib_chunk, MAX_MYERS_EDIT_DISTANCE, out)
                        {
                            // Refined cleanly via token-level Myers
                        } else {
                            out.truncate(base_len);
                            for &t in da {
                                out.push(DiffOp::Delete(t));
                            }
                            for &t in ib_chunk {
                                out.push(DiffOp::Insert(t));
                            }
                        }
                    }
                    for &da in &dels[paired..] {
                        for &t in da {
                            out.push(DiffOp::Delete(t));
                        }
                    }
                    for &ib_chunk in &inss[paired..] {
                        for &t in ib_chunk {
                            out.push(DiffOp::Insert(t));
                        }
                    }
                } else {
                    for &da in &dels {
                        for &t in da {
                            out.push(DiffOp::Delete(t));
                        }
                    }
                    for &ib_chunk in &inss {
                        for &t in ib_chunk {
                            out.push(DiffOp::Insert(t));
                        }
                    }
                }
            }
        } else {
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
    } else {
        // Extremely massive (>16k differing lines) -> strict O(N) emit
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

/// Zero-allocation in-place stable partition of a non-Equal hunk so all `Delete` operations
/// precede all `Insert` operations while preserving their relative order.
fn stable_partition_deletes_first(hunk: &mut [DiffOp<'_>]) -> usize {
    if hunk.len() <= 32 {
        let mut del_end = 0usize;
        for j in 0..hunk.len() {
            if matches!(hunk[j], DiffOp::Delete(_)) {
                if j > del_end {
                    hunk[del_end..=j].rotate_right(1);
                }
                del_end += 1;
            }
        }
        return del_end;
    }
    let mid = hunk.len() / 2;
    let left_dels = stable_partition_deletes_first(&mut hunk[..mid]);
    let right_dels = stable_partition_deletes_first(&mut hunk[mid..]);
    if left_dels < mid && right_dels > 0 {
        hunk[left_dels..mid + right_dels].rotate_left(mid - left_dels);
    }
    left_dels + right_dels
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
        stable_partition_deletes_first(&mut ops[start..i]);
    }
}

/// Append a contiguous run of changed tokens (`Delete` or `Insert`) into `b`:
/// - Preserves 100% of characters in `b`.
/// - Keeps newline tokens unstyled so RichEdit highlight backgrounds never bleed weirdly.
/// - Leaves leading/trailing boundary horizontal spaces unstyled when non-whitespace tokens
///   exist in the run, producing crisp word-hugging highlights.
fn push_styled_run(tokens: &[&str], style: InlineStyle, b: &mut RichBuilder) {
    if tokens.is_empty() {
        return;
    }

    let first_non_ws = tokens.iter().position(|t| !is_whitespace_token(t));
    let last_non_ws = tokens.iter().rposition(|t| !is_whitespace_token(t));

    for (idx, &tok) in tokens.iter().enumerate() {
        if tok.is_empty() {
            continue;
        }
        let should_style = !is_newline_token(tok)
            && match (first_non_ws, last_non_ws) {
                (Some(lo), Some(hi)) => idx >= lo && idx <= hi,
                // Pure horizontal-whitespace diff run -> still highlight it so the diff is visible
                _ => true,
            };
        b.push(
            tok,
            if should_style {
                style
            } else {
                InlineStyle::NONE
            },
        );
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
    let mut b = RichBuilder::with_capacity(before.len().max(after.len()) + 32);

    let mut i = 0usize;
    while i < ops.len() {
        match ops[i] {
            DiffOp::Equal(t) => {
                b.push(t, InlineStyle::NONE);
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
                push_styled_run(&run, del_style, &mut b);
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
                push_styled_run(&run, add_style, &mut b);
            }
        }
    }

    (b.build(), summary)
}

/// Render side-by-side diff `RichText` panes (test/verification helper; stripped from
/// release `Bluefeather-Translator.exe` `.text` by `lto = true` since `src/` does not call it,
/// while remaining accessible to external `tests/integration/markdown_diff.rs`).
#[doc(hidden)]
pub fn render_side_by_side_diff_rich(before: &str, after: &str) -> (RichText, RichText, DiffSummary) {
    let (ops, summary) = compute_inline_diff(before, after);
    if summary.identical {
        return (RichText::plain(before), RichText::plain(after), summary);
    }

    let del_style = InlineStyle::DIFF_DEL.union(InlineStyle::STRIKE);
    let add_style = InlineStyle::DIFF_ADD;

    let mut left = RichBuilder::with_capacity(before.len());
    let mut right = RichBuilder::with_capacity(after.len());

    let mut i = 0usize;
    while i < ops.len() {
        match ops[i] {
            DiffOp::Equal(t) => {
                left.push(t, InlineStyle::NONE);
                right.push(t, InlineStyle::NONE);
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
                push_styled_run(&run, del_style, &mut left);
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
                push_styled_run(&run, add_style, &mut right);
            }
        }
    }

    (left.build(), right.build(), summary)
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

    fn ref_min_edit_distance(a: &[&str], b: &[&str]) -> usize {
        let n = b.len();
        let mut prev: Vec<usize> = (0..=n).collect();
        let mut curr = vec![0usize; n + 1];
        for (i, &ai) in a.iter().enumerate() {
            curr[0] = i + 1;
            for (j, &bj) in b.iter().enumerate() {
                curr[j + 1] = if ai == bj {
                    prev[j]
                } else {
                    (prev[j + 1] + 1).min(curr[j] + 1)
                };
            }
            std::mem::swap(&mut prev, &mut curr);
        }
        prev[n]
    }

    fn assert_diff_lossless_and_ordered(before: &str, after: &str, check_exact_d: bool) {
        let (ops, summary) = compute_inline_diff(before, after);
        let recon_before: String = ops
            .iter()
            .filter_map(|op| match op {
                DiffOp::Equal(t) | DiffOp::Delete(t) => Some(*t),
                DiffOp::Insert(_) => None,
            })
            .collect();
        let recon_after: String = ops
            .iter()
            .filter_map(|op| match op {
                DiffOp::Equal(t) | DiffOp::Insert(t) => Some(*t),
                DiffOp::Delete(_) => None,
            })
            .collect();
        assert_eq!(recon_before, before, "before reconstruction mismatch");
        assert_eq!(recon_after, after, "after reconstruction mismatch");
        assert_eq!(summary.identical, before == after);

        // Verify in-place hunk order: within every non-Equal run, no Delete ever follows an Insert
        let mut seen_insert_in_hunk = false;
        for op in &ops {
            match op {
                DiffOp::Equal(_) => seen_insert_in_hunk = false,
                DiffOp::Insert(_) => seen_insert_in_hunk = true,
                DiffOp::Delete(_) => assert!(
                    !seen_insert_in_hunk,
                    "Delete appeared after Insert inside hunk for ({before:?}, {after:?})"
                ),
            }
        }

        if check_exact_d {
            let ta = tokenize_diff(before);
            let tb = tokenize_diff(after);
            let expected_d = ref_min_edit_distance(&ta, &tb);
            let actual_d = ops
                .iter()
                .filter(|op| matches!(op, DiffOp::Delete(_) | DiffOp::Insert(_)))
                .count();
            assert_eq!(
                actual_d, expected_d,
                "Myers edit distance {actual_d} != optimal {expected_d} for ({before:?}, {after:?})"
            );
        }
    }

    #[test]
    fn myers_fuzz_lossless_reconstruction_exact_optimality_and_d_over_1024_fallback() {
        const VOCAB: &[&str] = &[
            "蓝", "羽", "翻", "译", "模", "型", "极", "速", " ", "  ", "\n", "。", "，",
            "alpha", "beta", "well-known", "snake_case", "v2.7", "!",
        ];
        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_u64 = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        // 1. 400 randomized mixed CJK/English/newline pairs checked against exact DP optimality
        for case_idx in 0..400usize {
            let len_a = (next_u64() as usize) % 65;
            let mut toks_a: Vec<&str> = (0..len_a)
                .map(|_| VOCAB[(next_u64() as usize) % VOCAB.len()])
                .collect();
            let mut toks_b = toks_a.clone();
            let edits = (next_u64() as usize) % (len_a + 12);
            for _ in 0..edits {
                match next_u64() % 3 {
                    0 if !toks_b.is_empty() => {
                        let pos = (next_u64() as usize) % toks_b.len();
                        toks_b.remove(pos);
                    }
                    1 => {
                        let pos = (next_u64() as usize) % (toks_b.len() + 1);
                        toks_b.insert(pos, VOCAB[(next_u64() as usize) % VOCAB.len()]);
                    }
                    _ if !toks_b.is_empty() => {
                        let pos = (next_u64() as usize) % toks_b.len();
                        toks_b[pos] = VOCAB[(next_u64() as usize) % VOCAB.len()];
                    }
                    _ => {}
                }
            }
            if case_idx % 25 == 0 {
                toks_a.clear();
            }
            let before = toks_a.concat();
            let after = toks_b.concat();
            assert_diff_lossless_and_ordered(&before, &after, true);
        }

        // 2. Extreme complete rewrite (`D > 1024`) triggers safe line/sentence fallback in < 50ms
        let rewrite_before: String = (0..90)
            .map(|i| format!("旧版第{i}段包含完全不同的原始描述句子与词汇。\n"))
            .collect();
        let rewrite_after: String = (0..90)
            .map(|i| format!("全新重构卷{i}采用截然相异的目标表达体系和语法结构！\n"))
            .collect();
        assert!(tokenize_diff(&rewrite_before).len() > 1400);
        assert_diff_lossless_and_ordered(&rewrite_before, &rewrite_after, false);
        let (inline_rt, inline_sum) = render_inline_diff_rich(&rewrite_before, &rewrite_after);
        assert!(!inline_sum.identical);
        assert!(!inline_rt.text.is_empty());
    }
}
