//! Inline Markdown, links/images, math-safe emphasis detection, and streaming emitter.

use super::blocks::is_streaming_dangling_line;
use super::latex_unicode::{emit_display_math_block, emit_latex_math_trimmed};
use super::math_scan::{
    count_char_run, find_backtick_close, is_unclosed_math_opener_at, match_inline_math_chars,
};
use super::RichBuilder;
use crate::core::rich_text::InlineStyle;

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
            let ticks = count_char_run(chars, j, '`');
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

pub(super) fn line_has_inline_markdown(line: &str) -> bool {
    line_inline_feature_mask(line) != 0
}

pub(super) fn line_inline_feature_mask(line: &str) -> u32 {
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
            let ticks = count_char_run(&chars, i, '`');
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

pub(super) fn has_streaming_dangling_syntax(text: &str) -> bool {
    if !text
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'*' | b'`' | b'~' | b'#' | b'$' | b'\\'))
    {
        return false;
    }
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

fn find_triple_close(chars: &[char], from: usize, delim: char) -> Option<usize> {
    let n = chars.len();
    let mut j = from;
    while j + 2 < n {
        if chars[j] == '`' {
            let ticks = count_char_run(chars, j, '`');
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
            let ticks = count_char_run(chars, j, '`');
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
            let ticks = count_char_run(chars, j, '`');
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
            let ticks = count_char_run(chars, j, '`');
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
            let ticks = count_char_run(chars, j, '`');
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

pub(super) fn append_inline_markdown(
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
            let ticks = count_char_run(&chars, i, '`');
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
