//! Unified `pulldown-cmark` + `math_scan` Markdown preprocessor and `RichText` emitter.
//!
//! Single source of truth for Layer 1 translation Markdown (`core::markdown`) and
//! Word Card fallback / inline stripping (`core::word_card`).

use super::blocks::{
    is_partial_fence_marker, is_streaming_dangling_line, match_unclosed_display_math,
    parse_display_math_block,
};
use super::latex_unicode::{emit_display_math_block, emit_latex_math_trimmed};
use super::math_scan::{
    count_char_run, find_backtick_close, is_fence_close, is_unclosed_math_opener_at,
    match_inline_math_chars, parse_fence_open,
};
use super::tables::{emit_gfm_table_rows, TableAlign};
use super::{DocFeatures, RichBuilder};
use crate::core::rich_text::{InlineStyle, RichText};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::borrow::Cow;

const PH_OPEN: char = '\u{E000}';
const PH_CLOSE: char = '\u{E001}';

const DUNDER_IDENTIFIERS: &[&str] = &[
    "init", "new", "del", "repr", "str", "bytes", "format", "lt", "le", "eq", "ne", "gt", "ge",
    "hash", "bool", "getattr", "getattribute", "setattr", "delattr", "dir", "get", "set", "delete",
    "slots", "call", "len", "getitem", "setitem", "delitem", "missing", "iter", "reversed",
    "contains", "add", "sub", "mul", "matmul", "truediv", "floordiv", "mod", "divmod", "pow",
    "lshift", "rshift", "and", "xor", "or", "enter", "exit", "await", "aiter", "anext", "aenter",
    "aexit", "main", "name", "doc", "dict", "class", "bases", "mro", "module", "qualname",
    "annotations", "file", "path", "package", "spec", "loader", "cached", "all", "version",
    "author", "future", "debug", "builtins", "import", "pycache", "proto", "FILE", "LINE", "DATE",
    "TIME", "STDC", "VA_ARGS", "FUNC", "func", "FUNCTION", "PRETTY_FUNCTION", "COUNTER",
    "cplusplus", "attribute", "asm", "inline", "restrict", "typeof", "aligned", "packed",
];

#[inline]
fn is_dunder_identifier(inner: &str) -> bool {
    DUNDER_IDENTIFIERS.contains(&inner)
        || (inner.contains('_') && inner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

#[inline]
fn is_cjk_open_punct(ch: char) -> bool {
    matches!(ch, '（' | '【' | '《' | '「' | '『' | '“' | '‘' | '(' | '[')
}

#[inline]
fn is_cjk_close_or_term_punct(ch: char) -> bool {
    matches!(
        ch,
        '）' | '】'
            | '》'
            | '」'
            | '』'
            | '”'
            | '’'
            | '。'
            | '，'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '—'
            | '…'
            | '·'
            | ')'
            | ']'
            | '!'
            | '?'
            | '.'
            | ','
            | ';'
            | ':'
    )
}

#[inline]
fn is_cjk_ideograph_or_kana(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF
    )
}

/// Normalize CJK-punctuation-adjacent `**` / `***` / `~~` runs so CommonMark's flanking
/// delimiter rules reliably open/close emphasis on e.g. `中文**（重点）**测试` or `**重点！**继续`.
/// Inserts a sentinel Unicode `Zs` hair-space (`pad_ws`) that the emitter strips from output.
pub(crate) fn normalize_cjk_emphasis_boundaries<'a>(
    line: &'a str,
    pad_ws: char,
) -> (Cow<'a, str>, bool) {
    if !line.contains("**") && !line.contains("~~") {
        return (Cow::Borrowed(line), false);
    }
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(line.len() + 8);
    let mut changed = false;
    let mut star_open = false;
    let mut tilde_open = false;
    let mut i = 0usize;
    while i < n {
        if chars[i] == '`' {
            let ticks = count_char_run(&chars, i, '`');
            if ticks <= 2 {
                if let Some(close) = find_backtick_close(&chars, i + ticks, ticks) {
                    for &c in &chars[i..close + ticks] {
                        out.push(c);
                    }
                    i = close + ticks;
                    continue;
                }
            }
        }
        if (chars[i] == '*' || chars[i] == '~') && i + 1 < n && chars[i + 1] == chars[i] {
            let run = count_char_run(&chars, i, chars[i]);
            let prev = if i > 0 { Some(chars[i - 1]) } else { None };
            let next = chars.get(i + run).copied();
            let is_open = if chars[i] == '*' {
                &mut star_open
            } else {
                &mut tilde_open
            };
            if !*is_open {
                if prev.is_some_and(is_cjk_ideograph_or_kana) && next.is_some_and(is_cjk_open_punct)
                {
                    out.push(pad_ws);
                    changed = true;
                }
                for _ in 0..run {
                    out.push(chars[i]);
                }
                if next.is_some_and(|c| !c.is_whitespace()) {
                    *is_open = true;
                }
            } else {
                for _ in 0..run {
                    out.push(chars[i]);
                }
                if prev.is_some_and(is_cjk_close_or_term_punct)
                    && next.is_some_and(is_cjk_ideograph_or_kana)
                {
                    out.push(pad_ws);
                    changed = true;
                }
                *is_open = false;
            }
            i += run;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    if changed {
        (Cow::Owned(out), true)
    } else {
        (Cow::Borrowed(line), false)
    }
}

pub(crate) fn choose_pad_ws(text: &str) -> char {
    for c in ['\u{200A}', '\u{2009}', '\u{2008}', '\u{2007}', '\u{205F}'] {
        if !text.contains(c) {
            return c;
        }
    }
    '\u{200A}'
}

#[derive(Debug, Clone)]
pub(super) enum Placeholder {
    DisplayMath(String),
    InlineDisplayMath(String),
    InlineMath(String),
    UnclosedMath(String),
    Literal(String),
}

pub(super) struct PreprocessedDoc {
    pub markdown: String,
    pub placeholders: Vec<Placeholder>,
    pub pad_ws: Option<char>,
    pub has_math: bool,
    pub has_html_table: bool,
    pub has_streaming_dangling: bool,
}

fn push_placeholder(
    out: &mut String,
    placeholders: &mut Vec<Placeholder>,
    ph: Placeholder,
) {
    let idx = placeholders.len();
    placeholders.push(ph);
    out.push(PH_OPEN);
    out.push_str(&idx.to_string());
    out.push(PH_CLOSE);
}

fn matches_html_table_open(chars: &[char], i: usize) -> bool {
    const TAG: [char; 6] = ['<', 't', 'a', 'b', 'l', 'e'];
    if i + TAG.len() >= chars.len() {
        return false;
    }
    for (k, &expected) in TAG.iter().enumerate() {
        if chars[i + k].to_ascii_lowercase() != expected {
            return false;
        }
    }
    matches!(chars[i + TAG.len()], '>' | '/' | ' ' | '\t')
}

/// Protect inline math, unclosed trailing math, dunder identifiers, compact `2*3*4`
/// multiplication, and CJK-adjacent `**` on a single non-code line.
#[allow(clippy::too_many_arguments)]
fn preprocess_inline_line(
    line: &str,
    streaming_tail: bool,
    pad_ws: char,
    out: &mut String,
    placeholders: &mut Vec<Placeholder>,
    has_math: &mut bool,
    has_html_table: &mut bool,
    has_streaming_dangling: &mut bool,
    used_pad_ws: &mut bool,
) {
    // Fast path when the line contains none of the inline protection triggers
    let has_triggers = line.as_bytes().iter().any(|&b| {
        matches!(b, b'$' | b'\\' | b'_' | b'*' | b'~' | b'`' | b'<')
    });
    if !has_triggers {
        out.push_str(line);
        return;
    }

    let (norm, padded) = normalize_cjk_emphasis_boundaries(line, pad_ws);
    if padded {
        *used_pad_ws = true;
    }

    let chars: Vec<char> = norm.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let start_out_len = out.len();

    while i < n {
        // 1. Inline code `` `...` `` (pass through verbatim so code is untouched)
        if chars[i] == '`' {
            let ticks = count_char_run(&chars, i, '`');
            if ticks <= 2 {
                if let Some(close) = find_backtick_close(&chars, i + ticks, ticks) {
                    for &c in &chars[i..close + ticks] {
                        out.push(c);
                    }
                    i = close + ticks;
                    continue;
                } else if streaming_tail {
                    *has_streaming_dangling = true;
                    let mut rest: String = chars[i + ticks..].iter().collect();
                    while rest.ends_with('`') {
                        rest.pop();
                    }
                    if !rest.is_empty() {
                        for _ in 0..ticks {
                            out.push('`');
                        }
                        out.push_str(&rest);
                        for _ in 0..ticks {
                            out.push('`');
                        }
                    }
                    return;
                }
            }
            for _ in 0..ticks {
                out.push('`');
            }
            i += ticks;
            continue;
        }

        // 2. Inline / embedded display LaTeX math (protects `*` and `_` inside formulas!)
        if let Some((c_start, c_end, full_end, is_display)) = match_inline_math_chars(&chars, i) {
            *has_math = true;
            let inner: String = chars[c_start..c_end].iter().collect();
            let ph = if is_display {
                Placeholder::InlineDisplayMath(inner)
            } else {
                Placeholder::InlineMath(inner)
            };
            push_placeholder(out, placeholders, ph);
            i = full_end;
            continue;
        }

        // 2b. Unclosed trailing math opener
        if is_unclosed_math_opener_at(&chars, i, streaming_tail) {
            if streaming_tail {
                *has_streaming_dangling = true;
            }
            let rest: String = chars[i..].iter().collect();
            push_placeholder(out, placeholders, Placeholder::UnclosedMath(rest));
            return;
        }

        // 3. HTML `<table>` detection
        if !*has_html_table && chars[i] == '<' && matches_html_table_open(&chars, i) {
            *has_html_table = true;
        }

        // 4. Protect Python/C dunder identifiers (`__init__`, `__post_init__`) from `__bold__`
        if i + 3 < n
            && chars[i] == '_'
            && chars[i + 1] == '_'
            && (i == 0 || !(chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_'))
            && !chars[i + 2].is_whitespace()
            && chars[i + 2] != '_'
        {
            let mut j = i + 2;
            while j + 1 < n
                && (chars[j].is_ascii_alphanumeric() || chars[j] == '_')
                && !(chars[j] == '_' && chars[j + 1] == '_')
            {
                j += 1;
            }
            if j > i + 2
                && j + 1 < n
                && chars[j] == '_'
                && chars[j + 1] == '_'
                && (j + 2 == n || !(chars[j + 2].is_ascii_alphanumeric() || chars[j + 2] == '_'))
            {
                let inner: String = chars[i + 2..j].iter().collect();
                if is_dunder_identifier(&inner) {
                    let full: String = chars[i..j + 2].iter().collect();
                    push_placeholder(out, placeholders, Placeholder::Literal(full));
                    i = j + 2;
                    continue;
                }
            }
        }

        // 5. Protect compact numeric multiplication `2*3*4` from becoming italic `2<em>3</em>4`
        if chars[i] == '*'
            && i > 0
            && i + 1 < n
            && chars[i - 1].is_ascii_digit()
            && chars[i + 1].is_ascii_digit()
        {
            push_placeholder(out, placeholders, Placeholder::Literal("*".into()));
            i += 1;
            continue;
        }

        out.push(chars[i]);
        i += 1;
    }

    // 6. Streaming tail normalization for unclosed inline markers (`**`, `***`, `~~`, `*`)
    if streaming_tail {
        let tail_slice = &out[start_out_len..];
        if let Some(fixed) = fix_streaming_inline_tail(tail_slice) {
            *has_streaming_dangling = true;
            out.truncate(start_out_len);
            if let Some(without_sp) = fixed.strip_suffix(' ') {
                out.push_str(without_sp);
                push_placeholder(out, placeholders, Placeholder::Literal(" ".into()));
            } else {
                out.push_str(&fixed);
            }
        }
    }
}

/// Close or strip dangling inline emphasis/strikethrough markers on the active streaming line.
fn fix_streaming_inline_tail(line: &str) -> Option<String> {
    if !line.contains(['*', '~']) {
        return None;
    }
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut stack: Vec<(&'static str, usize)> = Vec::new();
    let mut i = 0usize;

    while i < n {
        if chars[i] == '`' {
            let ticks = count_char_run(&chars, i, '`');
            if ticks <= 2 {
                if let Some(close) = find_backtick_close(&chars, i + ticks, ticks) {
                    i = close + ticks;
                    continue;
                }
            }
            i += ticks;
            continue;
        }
        if chars[i] == '\\' && i + 1 < n {
            i += 2;
            continue;
        }
        if i + 2 < n && chars[i] == '*' && chars[i + 1] == '*' && chars[i + 2] == '*' {
            if stack.last().is_some_and(|&(k, _)| k == "***") {
                stack.pop();
            } else {
                stack.push(("***", i));
            }
            i += 3;
            continue;
        }
        if i + 1 < n && chars[i] == '*' && chars[i + 1] == '*' {
            if stack.last().is_some_and(|&(k, _)| k == "**") {
                stack.pop();
            } else {
                stack.push(("**", i));
            }
            i += 2;
            continue;
        }
        if i + 1 < n && chars[i] == '~' && chars[i + 1] == '~' {
            if stack.last().is_some_and(|&(k, _)| k == "~~") {
                stack.pop();
            } else {
                stack.push(("~~", i));
            }
            i += 2;
            continue;
        }
        if chars[i] == '*' {
            if stack.last().is_some_and(|&(k, _)| k == "*") {
                stack.pop();
            } else if i + 1 == n
                || (!chars[i + 1].is_whitespace()
                    && !chars[i + 1].is_ascii_digit()
                    && (i == 0 || chars[i - 1].is_whitespace() || !chars[i - 1].is_ascii_alphanumeric()))
            {
                stack.push(("*", i));
            }
        }
        i += 1;
    }

    if stack.is_empty() {
        return None;
    }

    let mut result = line.to_string();
    // If trailing markers sit right at the very end with no content after them, strip them.
    while let Some(&(tok, pos)) = stack.last() {
        let after: String = chars[pos + tok.len()..].iter().collect();
        if after.trim_matches(|c| c == '*' || c == '~').is_empty() {
            let byte_pos: usize = chars[..pos].iter().map(|c| c.len_utf8()).sum();
            result.truncate(byte_pos);
            stack.pop();
        } else {
            break;
        }
    }
    // Close any remaining unclosed inline emphasis markers cleanly at EOF.
    for &(tok, _) in stack.iter().rev() {
        if tok.starts_with('*') {
            while result.ends_with('*') {
                result.pop();
            }
        } else if tok == "~~" {
            while result.ends_with('~') {
                result.pop();
            }
        }
        result.push_str(tok);
    }
    Some(result)
}

/// Preprocess normalized `\n` lines: extract display/inline math, protect code fences,
/// protect dunders/compact math mul, normalize CJK `**`, and clean streaming dangling tails.
pub(super) fn preprocess_lines_for_cmark(
    lines: &[&str],
    streaming: bool,
    suppress_last_dangling: bool,
) -> PreprocessedDoc {
    let total_bytes: usize = lines.iter().map(|l| l.len() + 1).sum();
    let pad_ws = choose_pad_ws(&lines.join("\n"));
    let mut out = String::with_capacity(total_bytes + 32);
    let mut placeholders = Vec::new();
    let mut has_math = false;
    let mut has_html_table = false;
    let mut has_streaming_dangling = false;
    let mut used_pad_ws = false;

    let total_lines = lines.len();
    let mut in_fence: Option<(char, usize)> = None;
    let mut idx = 0usize;

    let push_line_sep = |out: &mut String, idx: usize| {
        if idx > 0 {
            out.push('\n');
        }
    };

    while idx < total_lines {
        let raw_line = lines[idx];
        let is_last = !suppress_last_dangling && idx + 1 == total_lines;
        let trimmed = raw_line.trim();

        if let Some((fence_ch, fence_len)) = in_fence {
            if is_fence_close(trimmed, fence_ch, fence_len) {
                push_line_sep(&mut out, idx);
                out.push_str(raw_line);
                in_fence = None;
                idx += 1;
                continue;
            }
            if streaming && is_last && is_partial_fence_marker(trimmed, fence_ch, fence_len) {
                has_streaming_dangling = true;
                idx += 1;
                continue;
            }
            push_line_sep(&mut out, idx);
            out.push_str(raw_line);
            idx += 1;
            continue;
        }

        if let Some((fence_ch, fence_len, _)) = parse_fence_open(trimmed) {
            push_line_sep(&mut out, idx);
            out.push_str(raw_line);
            in_fence = Some((fence_ch, fence_len));
            idx += 1;
            continue;
        }

        if let Some((math_body, next_idx)) = parse_display_math_block(lines, idx) {
            has_math = true;
            push_line_sep(&mut out, idx);
            push_placeholder(&mut out, &mut placeholders, Placeholder::DisplayMath(math_body));
            idx = next_idx;
            continue;
        }

        if let Some((unclosed_body, next_idx)) = match_unclosed_display_math(lines, idx, streaming) {
            if streaming {
                has_streaming_dangling = true;
            }
            push_line_sep(&mut out, idx);
            push_placeholder(
                &mut out,
                &mut placeholders,
                Placeholder::UnclosedMath(unclosed_body),
            );
            idx = next_idx;
            continue;
        }

        if streaming && is_last && is_streaming_dangling_line(trimmed) {
            has_streaming_dangling = true;
            idx += 1;
            continue;
        }

        push_line_sep(&mut out, idx);
        preprocess_inline_line(
            raw_line,
            streaming && is_last,
            pad_ws,
            &mut out,
            &mut placeholders,
            &mut has_math,
            &mut has_html_table,
            &mut has_streaming_dangling,
            &mut used_pad_ws,
        );
        idx += 1;
    }

    PreprocessedDoc {
        markdown: out,
        placeholders,
        pad_ws: if used_pad_ws { Some(pad_ws) } else { None },
        has_math,
        has_html_table,
        has_streaming_dangling,
    }
}

fn cmark_options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

#[derive(Clone, Copy)]
enum ListKind {
    Unordered,
    Ordered(u64),
}

/// Emit text containing optional `\u{E000}<idx>\u{E001}` placeholders and optional `pad_ws`.
fn emit_text_with_placeholders(
    b: &mut RichBuilder,
    text: &str,
    style: InlineStyle,
    placeholders: &[Placeholder],
    pad_ws: Option<char>,
    streaming: bool,
) {
    let clean_cow: Cow<'_, str> = match pad_ws {
        Some(ws) if text.contains(ws) => Cow::Owned(text.replace(ws, "")),
        _ => Cow::Borrowed(text),
    };
    let s = clean_cow.as_ref();
    if placeholders.is_empty() || !s.contains(PH_OPEN) {
        if !s.is_empty() {
            b.push(s, style);
        }
        return;
    }

    let mut rest = s;
    let mut skip_leading_space = false;
    while let Some(open_pos) = rest.find(PH_OPEN) {
        let mut before = &rest[..open_pos];
        if skip_leading_space {
            before = before.trim_start_matches(' ');
            skip_leading_space = false;
        }
        let after_open = &rest[open_pos + PH_OPEN.len_utf8()..];
        let Some(close_pos) = after_open.find(PH_CLOSE) else {
            b.push(before, style);
            b.push(&rest[open_pos..], style);
            return;
        };
        let idx_str = &after_open[..close_pos];
        let after_close = &after_open[close_pos + PH_CLOSE.len_utf8()..];

        if let Ok(idx) = idx_str.parse::<usize>() {
            if let Some(ph) = placeholders.get(idx) {
                match ph {
                    Placeholder::DisplayMath(body) => {
                        let trimmed = before.trim_end_matches(' ');
                        if !trimmed.is_empty() {
                            b.push(trimmed, style);
                            b.end_line();
                        }
                        emit_display_math_block(b, body, style);
                        skip_leading_space = true;
                    }
                    Placeholder::InlineDisplayMath(body) => {
                        let trimmed = before.trim_end_matches(' ');
                        if !trimmed.is_empty() {
                            b.push(trimmed, style);
                            b.end_line();
                        }
                        emit_display_math_block(b, body, style);
                        skip_leading_space = true;
                    }
                    Placeholder::InlineMath(body) => {
                        if !before.is_empty() {
                            b.push(before, style);
                        }
                        emit_latex_math_trimmed(b, body, style.union(InlineStyle::MATH));
                    }
                    Placeholder::UnclosedMath(raw) => {
                        if !before.is_empty() {
                            b.push(before, style);
                        }
                        let st = if streaming {
                            style.union(InlineStyle::MUTED)
                        } else {
                            style
                        };
                        for (li, line) in raw.split('\n').enumerate() {
                            if li > 0 {
                                b.end_line();
                            }
                            b.push(line, st);
                        }
                    }
                    Placeholder::Literal(lit) => {
                        if !before.is_empty() {
                            b.push(before, style);
                        }
                        b.push(lit, style);
                    }
                }
                rest = after_close;
                continue;
            }
        }
        b.push(before, style);
        b.push(&rest[open_pos..open_pos + PH_OPEN.len_utf8() + close_pos + PH_CLOSE.len_utf8()], style);
        rest = after_close;
    }

    if !rest.is_empty() {
        let tail = if skip_leading_space {
            rest.trim_start_matches(' ')
        } else {
            rest
        };
        if !tail.is_empty() {
            b.push(tail, style);
        }
    }
}

/// Emit preprocessed Markdown into `RichBuilder` while accumulating `DocFeatures` in a single pass.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_cmark_to_rich(
    b: &mut RichBuilder,
    prep: &PreprocessedDoc,
    streaming: bool,
    features: &mut DocFeatures,
    feature_mask: &mut u32,
    list_items: &mut usize,
    quote_lines: &mut usize,
) {
    if prep.has_math {
        *features = features
            .union(DocFeatures::HAS_COMPLEX_FORMULA)
            .union(DocFeatures::HAS_MARKDOWN)
            .union(DocFeatures::HAS_RICH_PREVIEW);
    }
    if prep.has_html_table {
        *features = features
            .union(DocFeatures::HAS_TABLE)
            .union(DocFeatures::HAS_RICH_PREVIEW);
    }

    let parser = Parser::new_ext(&prep.markdown, cmark_options()).into_offset_iter();

    let mut style_stack: Vec<InlineStyle> = vec![InlineStyle::NONE];
    let mut list_stack: Vec<ListKind> = Vec::new();
    let mut pending_item_prefix: Option<(usize, ListKind)> = None;
    let mut quote_depth: usize = 0;

    // Code block state
    let mut in_code_block = false;
    let mut code_buf = String::new();

    // Image alt accumulator
    let mut in_image = false;
    let mut image_alt = String::new();

    // Table accumulator
    let mut in_table = false;
    let mut table_aligns: Vec<TableAlign> = Vec::new();
    let mut table_headers: Vec<String> = Vec::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Vec<String> = Vec::new();
    let mut cell_builder: Option<RichBuilder> = None;

    // Top-level block gap tracking so `\n\n` produces blank lines while adjacent lines stay tight
    let mut top_depth: usize = 0;
    let mut last_top_end: Option<usize> = None;

    let current_style = |stack: &[InlineStyle]| -> InlineStyle {
        stack.last().copied().unwrap_or(InlineStyle::NONE)
    };

    let flush_item_prefix = |b: &mut RichBuilder, pending: &mut Option<(usize, ListKind)>| {
        if let Some((indent_level, kind)) = pending.take() {
            for _ in 0..indent_level {
                b.push("  ", InlineStyle::NONE);
            }
            match kind {
                ListKind::Unordered => b.push("• ", InlineStyle::ACCENT),
                ListKind::Ordered(num) => {
                    b.push(&format!("{num}."), InlineStyle::ACCENT);
                    b.push(" ", InlineStyle::NONE);
                }
            }
        }
    };

    let push_quote_bar = |b: &mut RichBuilder, qd: usize| {
        for _ in 0..qd {
            b.push("│ ", InlineStyle::MUTED);
        }
    };

    for (event, range) in parser {
        // Detect blank lines between consecutive top-level blocks using source byte ranges
        let is_top_start = top_depth == 0
            && matches!(
                event,
                Event::Start(_) | Event::Rule | Event::Html(_)
            );
        if is_top_start {
            if let Some(prev_end) = last_top_end {
                if range.start >= prev_end {
                    let gap = &prep.markdown[prev_end..range.start];
                    let prev_ended_with_nl = prep.markdown[..prev_end].ends_with('\n');
                    let has_blank = if prev_ended_with_nl {
                        gap.as_bytes().contains(&b'\n')
                    } else {
                        gap.bytes().filter(|&c| c == b'\n').count() >= 2
                    };
                    if has_blank {
                        b.push_blank_line();
                    }
                }
            }
        }

        match event {
            Event::Start(tag) => {
                top_depth += 1;
                match tag {
                    Tag::Paragraph => {
                        if !in_table {
                            flush_item_prefix(b, &mut pending_item_prefix);
                            if quote_depth > 0 {
                                *quote_lines += 1;
                                push_quote_bar(b, quote_depth);
                            }
                        }
                    }
                    Tag::Heading { .. } => {
                        *features = features
                            .union(DocFeatures::HAS_MARKDOWN)
                            .union(DocFeatures::HAS_RICH_PREVIEW);
                        let st = current_style(&style_stack)
                            .union(InlineStyle::HEADING)
                            .union(InlineStyle::BOLD);
                        style_stack.push(st);
                    }
                    Tag::BlockQuote(_) => {
                        *features = features.union(DocFeatures::HAS_MARKDOWN);
                        *feature_mask |= 1 << 1;
                        quote_depth += 1;
                        let st = current_style(&style_stack)
                            .union(InlineStyle::MUTED)
                            .union(InlineStyle::ITALIC);
                        style_stack.push(st);
                    }
                    Tag::CodeBlock(kind) => {
                        *features = features
                            .union(DocFeatures::HAS_CODE_BLOCK)
                            .union(DocFeatures::HAS_MARKDOWN)
                            .union(DocFeatures::HAS_RICH_PREVIEW);
                        in_code_block = true;
                        code_buf.clear();
                        if let CodeBlockKind::Fenced(info) = kind {
                            let lang = info.split_whitespace().next().unwrap_or("");
                            if !lang.is_empty() {
                                b.push(lang, InlineStyle::MUTED);
                                b.end_line();
                            }
                        }
                    }
                    Tag::List(start_num) => {
                        // Flush parent item line before starting nested list
                        if !list_stack.is_empty() {
                            flush_item_prefix(b, &mut pending_item_prefix);
                            b.end_line();
                        }
                        let kind = match start_num {
                            Some(n) => ListKind::Ordered(n),
                            None => ListKind::Unordered,
                        };
                        list_stack.push(kind);
                    }
                    Tag::Item => {
                        *features = features.union(DocFeatures::HAS_MARKDOWN);
                        *feature_mask |= 1 << 2;
                        *list_items += 1;
                        let depth = list_stack.len().saturating_sub(1);
                        let marker = match list_stack.last_mut() {
                            Some(ListKind::Ordered(n)) => {
                                let cur = *n;
                                *n += 1;
                                ListKind::Ordered(cur)
                            }
                            _ => ListKind::Unordered,
                        };
                        pending_item_prefix = Some((depth, marker));
                    }
                    Tag::Table(aligns) => {
                        *features = features
                            .union(DocFeatures::HAS_TABLE)
                            .union(DocFeatures::HAS_MARKDOWN)
                            .union(DocFeatures::HAS_RICH_PREVIEW);
                        in_table = true;
                        table_aligns = aligns.into_iter().map(TableAlign::from).collect();
                        table_headers.clear();
                        table_rows.clear();
                    }
                    Tag::TableHead | Tag::TableRow => {
                        current_row.clear();
                    }
                    Tag::TableCell => {
                        cell_builder = Some(RichBuilder::new());
                    }
                    Tag::Strong => {
                        *features = features.union(DocFeatures::HAS_MARKDOWN);
                        *feature_mask |= 1 << 11;
                        let st = current_style(&style_stack).union(InlineStyle::BOLD);
                        style_stack.push(st);
                    }
                    Tag::Emphasis => {
                        *features = features.union(DocFeatures::HAS_MARKDOWN);
                        *feature_mask |= 1 << 12;
                        let st = current_style(&style_stack).union(InlineStyle::ITALIC);
                        style_stack.push(st);
                    }
                    Tag::Strikethrough => {
                        *features = features.union(DocFeatures::HAS_MARKDOWN);
                        *feature_mask |= 1 << 13;
                        let st = current_style(&style_stack).union(InlineStyle::STRIKE);
                        style_stack.push(st);
                    }
                    Tag::Link { .. } => {
                        *features = features.union(DocFeatures::HAS_MARKDOWN);
                        *feature_mask |= 1 << 10;
                        let st = current_style(&style_stack).union(InlineStyle::LINK);
                        style_stack.push(st);
                    }
                    Tag::Image { .. } => {
                        *features = features.union(DocFeatures::HAS_MARKDOWN);
                        *feature_mask |= 1 << 10;
                        in_image = true;
                        image_alt.clear();
                    }
                    _ => {}
                }
            }
            Event::End(tag_end) => {
                match tag_end {
                    TagEnd::Paragraph => {
                        if !in_table {
                            b.end_line();
                        }
                    }
                    TagEnd::Heading(_) => {
                        style_stack.pop();
                        b.end_line();
                    }
                    TagEnd::BlockQuote(_) => {
                        quote_depth = quote_depth.saturating_sub(1);
                        style_stack.pop();
                    }
                    TagEnd::CodeBlock => {
                        in_code_block = false;
                        let body = code_buf.strip_suffix('\n').unwrap_or(&code_buf);
                        if !body.is_empty() || !code_buf.is_empty() {
                            for line in body.split('\n') {
                                if line.is_empty() {
                                    b.push_blank_line();
                                } else {
                                    let mut code_line = String::with_capacity(line.len() + 2);
                                    code_line.push_str("  ");
                                    code_line.push_str(line);
                                    b.push(&code_line, InlineStyle::CODE_BLOCK);
                                    b.end_line();
                                }
                            }
                        }
                        code_buf.clear();
                    }
                    TagEnd::List(_) => {
                        list_stack.pop();
                    }
                    TagEnd::Item => {
                        pending_item_prefix = None;
                        b.end_line();
                    }
                    TagEnd::Table => {
                        in_table = false;
                        emit_gfm_table_rows(b, &table_headers, &table_aligns, &table_rows);
                        table_headers.clear();
                        table_rows.clear();
                    }
                    TagEnd::TableHead => {
                        table_headers = std::mem::take(&mut current_row);
                    }
                    TagEnd::TableRow => {
                        table_rows.push(std::mem::take(&mut current_row));
                    }
                    TagEnd::TableCell => {
                        let cell_text = cell_builder
                            .take()
                            .map(|cb| cb.into_text().replace('\n', " "))
                            .unwrap_or_default();
                        current_row.push(cell_text.trim().to_string());
                    }
                    TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link => {
                        style_stack.pop();
                    }
                    TagEnd::Image => {
                        in_image = false;
                        let alt = image_alt.trim();
                        if !alt.is_empty() {
                            let target = cell_builder.as_mut().unwrap_or(b);
                            target.push(
                                &format!("[{alt}]"),
                                current_style(&style_stack).union(InlineStyle::MUTED),
                            );
                        }
                        image_alt.clear();
                    }
                    _ => {}
                }
                top_depth = top_depth.saturating_sub(1);
                if top_depth == 0 {
                    last_top_end = Some(range.end);
                }
            }
            Event::TaskListMarker(checked) => {
                if let Some((indent_level, _)) = pending_item_prefix.take() {
                    for _ in 0..indent_level {
                        b.push("  ", InlineStyle::NONE);
                    }
                }
                b.push(if checked { "☑ " } else { "☐ " }, InlineStyle::ACCENT);
            }
            Event::Code(code) => {
                *features = features.union(DocFeatures::HAS_MARKDOWN);
                *feature_mask |= 1 << 8;
                if in_image {
                    image_alt.push_str(&code);
                } else if let Some(ref mut cb) = cell_builder {
                    cb.push(&code, InlineStyle::CODE);
                } else {
                    flush_item_prefix(b, &mut pending_item_prefix);
                    b.push(&code, current_style(&style_stack).union(InlineStyle::CODE));
                }
            }
            Event::Text(text) => {
                if in_code_block {
                    code_buf.push_str(&text);
                } else if in_image {
                    image_alt.push_str(&text);
                } else if let Some(ref mut cb) = cell_builder {
                    emit_text_with_placeholders(
                        cb,
                        &text,
                        InlineStyle::NONE,
                        &prep.placeholders,
                        prep.pad_ws,
                        false,
                    );
                } else {
                    flush_item_prefix(b, &mut pending_item_prefix);
                    emit_text_with_placeholders(
                        b,
                        &text,
                        current_style(&style_stack),
                        &prep.placeholders,
                        prep.pad_ws,
                        streaming,
                    );
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if in_image {
                    image_alt.push(' ');
                } else if let Some(ref mut cb) = cell_builder {
                    cb.push(" ", InlineStyle::NONE);
                } else {
                    b.end_line();
                    if quote_depth > 0 {
                        *quote_lines += 1;
                        push_quote_bar(b, quote_depth);
                    }
                }
            }
            Event::Rule => {
                *features = features.union(DocFeatures::HAS_MARKDOWN);
                *feature_mask |= 1 << 0;
                b.push("────────", InlineStyle::MUTED);
                b.end_line();
                if top_depth == 0 {
                    last_top_end = Some(range.end);
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                if !in_image {
                    let trimmed = html.trim_end_matches('\n');
                    if !trimmed.is_empty() {
                        let target = cell_builder.as_mut().unwrap_or(b);
                        emit_text_with_placeholders(
                            target,
                            trimmed,
                            current_style(&style_stack),
                            &prep.placeholders,
                            prep.pad_ws,
                            streaming,
                        );
                        if top_depth == 0 {
                            b.end_line();
                        }
                    }
                }
                if top_depth == 0 {
                    last_top_end = Some(range.end);
                }
            }
            _ => {}
        }
    }

    if feature_mask.count_ones() >= 2 || *list_items >= 2 || *quote_lines >= 2 {
        *features = features.union(DocFeatures::HAS_RICH_PREVIEW);
    }
}

/// Strip inline Markdown markers (`**`, `__`, `*`, `` ` ``, `~~`, links) into clean plain text.
/// Shared by `core::word_card` (replacing its duplicate hand-written inline parser).
pub(crate) fn strip_inline_markdown_plain(raw: &str) -> String {
    if !raw
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'*' | b'_' | b'`' | b'~' | b'['))
    {
        return raw.to_string();
    }
    let pad_ws = choose_pad_ws(raw);
    let (norm, used_pad) = normalize_cjk_emphasis_boundaries(raw, pad_ws);
    // Normalize unbalanced stray `**` / `__` by running through pulldown-cmark then stripping any leftover double markers
    let mut out = String::with_capacity(norm.len());
    for ev in Parser::new_ext(&norm, cmark_options()) {
        match ev {
            Event::Text(t) | Event::Code(t) => out.push_str(&t),
            Event::SoftBreak | Event::HardBreak => out.push('\n'),
            _ => {}
        }
    }
    if used_pad {
        out = out.replace(pad_ws, "");
    }
    // Clean any stray unbalanced `**` or `__` (preserves word_card contract on malformed LLM text)
    if out.contains("**") {
        out = out.replace("**", "");
    }
    if out.contains("__") {
        out = out.replace("__", "");
    }
    out
}

/// Render inline Markdown on a single line into `RichBuilder` using `pulldown-cmark`
/// (with `streaming` support for unclosed trailing markers and `ACCENT` styling for inline code
/// in Word Card mode).
fn append_word_card_inline(
    b: &mut RichBuilder,
    line: &str,
    base_style: InlineStyle,
    streaming: bool,
) {
    let pad_ws = choose_pad_ws(line);
    let (norm, used_pad) = normalize_cjk_emphasis_boundaries(line, pad_ws);
    let mut fixed = if streaming {
        let mut s = norm.into_owned();
        if let Some(f) = fix_streaming_inline_tail(&s) {
            s = f;
        }
        // Handle unclosed backtick on streaming tail
        let bt_count = s.bytes().filter(|&b| b == b'`').count();
        if bt_count % 2 == 1 {
            if let Some(pos) = s.rfind('`') {
                s.remove(pos);
            }
        }
        s
    } else {
        norm.into_owned()
    };
    if !streaming {
        // Match word_card contract: strip unbalanced stray `**` if odd count
        if fixed.matches("**").count() % 2 == 1 {
            fixed = fixed.replace("**", "");
        }
    }

    let mut style_stack = vec![base_style];
    for ev in Parser::new_ext(&fixed, cmark_options()) {
        match ev {
            Event::Start(Tag::Strong) => {
                let st = style_stack.last().copied().unwrap_or(base_style).union(InlineStyle::BOLD);
                style_stack.push(st);
            }
            Event::Start(Tag::Emphasis) => {
                let st = style_stack.last().copied().unwrap_or(base_style).union(InlineStyle::ITALIC);
                style_stack.push(st);
            }
            Event::Start(Tag::Strikethrough) => {
                let st = style_stack.last().copied().unwrap_or(base_style).union(InlineStyle::STRIKE);
                style_stack.push(st);
            }
            Event::Start(Tag::Link { .. }) => {
                let st = style_stack.last().copied().unwrap_or(base_style).union(InlineStyle::LINK);
                style_stack.push(st);
            }
            Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link) => {
                if style_stack.len() > 1 {
                    style_stack.pop();
                }
            }
            Event::Code(c) => {
                let st = style_stack
                    .last()
                    .copied()
                    .unwrap_or(base_style)
                    .union(InlineStyle::CODE)
                    .union(InlineStyle::ACCENT);
                b.push(&c, st);
            }
            Event::Text(t) => {
                let st = style_stack.last().copied().unwrap_or(base_style);
                if used_pad && t.contains(pad_ws) {
                    b.push(&t.replace(pad_ws, ""), st);
                } else {
                    b.push(&t, st);
                }
            }
            _ => {}
        }
    }
}

/// Compact Word Card & release-notes Markdown -> `RichText` renderer powered by `pulldown-cmark`.
/// Delegates to `split_label` for highlighting known dictionary labels (`词性：`, `例句：`, `翻译：`).
pub(crate) fn render_word_card_markdown<F>(
    raw: &str,
    streaming: bool,
    split_label: F,
) -> RichText
where
    F: Fn(&str) -> Option<(String, &str, bool)>,
{
    let normalized = if raw.contains('\r') {
        Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(raw)
    };
    let mut b = RichBuilder::with_capacity(normalized.len());
    let mut in_fence = false;

    for raw_line in normalized.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if !b.is_empty() {
            b.push_newline();
        }
        if in_fence {
            b.push(raw_line, InlineStyle::CODE);
            continue;
        }
        if trimmed.len() >= 3
            && (trimmed.chars().all(|c| c == '-')
                || trimmed.chars().all(|c| c == '*')
                || trimmed.chars().all(|c| c == '_'))
        {
            continue;
        }

        // Heading prefix (`# `..`###### `)
        let hashes = trimmed.bytes().take_while(|&c| c == b'#').count();
        if (1..=6).contains(&hashes)
            && trimmed
                .as_bytes()
                .get(hashes)
                .is_some_and(|&c| c == b' ' || c == b'\t')
        {
            let rest = trimmed[hashes..].trim().trim_end_matches('#').trim_end();
            append_word_card_inline(
                &mut b,
                rest,
                InlineStyle::HEADING.union(InlineStyle::BOLD),
                streaming,
            );
            continue;
        }

        let line_no_quote = trimmed.strip_prefix('>').map(str::trim_start).unwrap_or(trimmed);
        let (is_bullet, content) = strip_wc_bullet(line_no_quote);
        if is_bullet {
            b.push("• ", InlineStyle::ACCENT);
        }

        if let Some((label, value, is_muted_val)) = split_label(content) {
            b.push(&label, InlineStyle::BOLD.union(InlineStyle::ACCENT));
            b.push(" ", InlineStyle::NONE);
            let val_style = if is_muted_val {
                InlineStyle::MUTED
            } else {
                InlineStyle::NONE
            };
            append_word_card_inline(&mut b, value.trim_start(), val_style, streaming);
        } else {
            append_word_card_inline(&mut b, content, InlineStyle::NONE, streaming);
        }
    }

    b.build()
}

pub(crate) fn strip_wc_bullet(line: &str) -> (bool, &str) {
    let bytes = line.as_bytes();
    if bytes.len() >= 2
        && matches!(bytes[0], b'-' | b'*' | b'+')
        && (bytes[1] == b' ' || bytes[1] == b'\t')
    {
        return (true, line[2..].trim_start());
    }
    if let Some(rest) = line.strip_prefix("• ") {
        return (true, rest.trim_start());
    }
    (false, line)
}
