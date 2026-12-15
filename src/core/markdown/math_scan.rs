//! Shared LaTeX math, code-fence, and HTML-table scanning primitives.
//!
//! Single source of truth consumed by both Layer 1 native RichEdit rendering
//! (`crate::core::markdown`) and Layer 2 WebView2 KaTeX HTML rendering
//! (`crate::core::preview_html`).

pub const LATEX_MATH_ENVS: &[&str] = &[
    "equation",
    "equation*",
    "align",
    "align*",
    "aligned",
    "gather",
    "gather*",
    "gathered",
    "multline",
    "multline*",
    "eqnarray",
    "eqnarray*",
    "flalign",
    "flalign*",
    "alignat",
    "alignat*",
    "split",
    "cases",
    "dcases",
    "rcases",
    "matrix",
    "pmatrix",
    "bmatrix",
    "Bmatrix",
    "vmatrix",
    "Vmatrix",
    "smallmatrix",
    "array",
];

pub(crate) fn is_latex_math_env(name: &str) -> bool {
    LATEX_MATH_ENVS.contains(&name)
}

pub(crate) fn parse_fence_open(trimmed: &str) -> Option<(char, usize, &str)> {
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

pub(crate) fn is_fence_close(trimmed: &str, fence_ch: char, fence_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == fence_ch).count();
    count >= fence_len && trimmed[count..].trim().is_empty()
}

pub(crate) fn parse_begin_math_env_prefix(s: &str) -> Option<(&'static str, &str)> {
    let rest = s.strip_prefix("\\begin{")?;
    let end_brace = rest.find('}')?;
    let env_slice = &rest[..end_brace];
    let &env = LATEX_MATH_ENVS.iter().find(|&&e| e == env_slice)?;
    Some((env, &rest[end_brace + 1..]))
}

#[inline]
pub(crate) fn is_unescaped_byte(bytes: &[u8], pos: usize) -> bool {
    let mut backslashes = 0usize;
    let mut i = pos;
    while i > 0 && bytes[i - 1] == b'\\' {
        backslashes += 1;
        i -= 1;
    }
    (backslashes & 1) == 0
}

#[inline]
pub(crate) fn is_escaped_char(chars: &[char], idx: usize) -> bool {
    let mut bs = 0usize;
    let mut k = idx;
    while k > 0 && chars[k - 1] == '\\' {
        bs += 1;
        k -= 1;
    }
    bs % 2 == 1
}

pub(crate) fn find_unescaped_marker(s: &str, marker: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = s[from..].find(marker) {
        let pos = from + rel;
        if is_unescaped_byte(bytes, pos) {
            return Some(pos);
        }
        from = pos + marker.len();
    }
    None
}

pub(crate) fn count_math_env_tags(line: &str, env: &str) -> (usize, usize) {
    let begin_tag = format!("\\begin{{{env}}}");
    let end_tag = format!("\\end{{{env}}}");
    let bytes = line.as_bytes();
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut pos = 0usize;
    while pos < line.len() {
        if bytes[pos] == b'\\' && is_unescaped_byte(bytes, pos) {
            if line[pos..].starts_with(&begin_tag) {
                opens += 1;
                pos += begin_tag.len();
                continue;
            }
            if line[pos..].starts_with(&end_tag) {
                closes += 1;
                pos += end_tag.len();
                continue;
            }
        }
        let ch = line[pos..].chars().next().unwrap();
        pos += ch.len_utf8();
    }
    (opens, closes)
}

pub(crate) fn find_matching_end_math_env(input: &str, mut pos: usize, env: &str) -> Option<usize> {
    let begin_tag = format!("\\begin{{{env}}}");
    let end_tag = format!("\\end{{{env}}}");
    let bytes = input.as_bytes();
    let mut depth = 1usize;
    while pos < input.len() {
        if bytes[pos] == b'\\' && is_unescaped_byte(bytes, pos) {
            if input[pos..].starts_with(&begin_tag) {
                depth += 1;
                pos += begin_tag.len();
                continue;
            }
            if input[pos..].starts_with(&end_tag) {
                depth -= 1;
                pos += end_tag.len();
                if depth == 0 {
                    return Some(pos);
                }
                continue;
            }
        }
        let ch = input[pos..].chars().next().unwrap();
        pos += ch.len_utf8();
    }
    None
}

/// Currency-safe inline `$...$` classifier shared by Layer 1 RichEdit and Layer 2 KaTeX preview.
pub(crate) fn looks_like_inline_math(inner: &str) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return false;
    }
    // Reject leading/trailing whitespace inside `$ ... $` (commonly spans two currency values)
    if inner.starts_with(char::is_whitespace) || inner.ends_with(char::is_whitespace) {
        return false;
    }
    // Reject dangling open paren at end (e.g. `$50 ($y=1$)`)
    if trimmed.ends_with('(') {
        return false;
    }
    // Reject pure numbers / currency amounts & ranges (`100`, `12.50`, `1,000`, `50–`, `50-`)
    if trimmed.chars().all(|c| {
        c.is_ascii_digit() || matches!(c, '.' | ',' | '-' | '\u{2013}' | '\u{2014}' | '~')
    }) {
        return false;
    }
    // Any LaTeX backslash command (e.g. `\alpha`, `\frac`, `\sum`) is unambiguous math
    if trimmed.contains('\\') {
        return true;
    }
    // Single-letter ASCII variable like `$x$`, `$n$`, `$T$`
    if trimmed.len() == 1 && trimmed.as_bytes()[0].is_ascii_alphabetic() {
        return true;
    }
    // Any Unicode Greek or mathematical operator symbol
    if trimmed.chars().any(|c| {
        matches!(
            c,
            'α'..='ω'
                | 'Α'..='Ω'
                | '∞'
                | '∑'
                | '∏'
                | '∫'
                | '≤'
                | '≥'
                | '≠'
                | '≈'
                | '±'
                | '×'
                | '·'
                | '÷'
                | '∈'
                | '∉'
                | '⊂'
                | '⊆'
                | '∪'
                | '∩'
                | '∀'
                | '∃'
                | '∂'
                | '∇'
                | '√'
                | '→'
                | '←'
                | '↔'
                | '⇒'
                | '⇔'
        )
    }) {
        return true;
    }
    // Math operators, sub/superscripts, braces, brackets, parens, or subtraction between math tokens
    let has_math_sym = trimmed.bytes().any(|b| {
        matches!(
            b,
            b'^' | b'_'
                | b'='
                | b'<'
                | b'>'
                | b'+'
                | b'*'
                | b'/'
                | b'{'
                | b'}'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'|'
                | b'!'
                | b'\''
        )
    }) || (trimmed.contains('-')
        && (!trimmed.as_bytes()[0].is_ascii_digit()
            || trimmed.bytes().any(|b| b.is_ascii_alphabetic())));
    if !has_math_sym {
        return false;
    }
    // Guard against multi-word English prose spanned between two currency `$` symbols
    let word_count = trimmed
        .split_whitespace()
        .filter(|w| w.len() >= 3 && w.bytes().all(|b| b.is_ascii_alphabetic()))
        .count();
    word_count <= 2
}

pub(crate) fn count_char_run(chars: &[char], from: usize, target: char) -> usize {
    chars[from..].iter().take_while(|&&c| c == target).count()
}

pub(crate) fn find_backtick_close(chars: &[char], from: usize, ticks: usize) -> Option<usize> {
    let n = chars.len();
    let mut j = from;
    while j < n {
        if chars[j] == '`' {
            let run = count_char_run(chars, j, '`');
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

/// Match a closed inline or embedded-display LaTeX math span starting at `chars[i]`.
/// Returns `Some((content_start, content_end, full_end, is_display))`.
pub(crate) fn match_inline_math_chars(
    chars: &[char],
    i: usize,
) -> Option<(usize, usize, usize, bool)> {
    let n = chars.len();
    if i >= n {
        return None;
    }

    // 1. Embedded display math: `$$...$$`
    if chars[i] == '$' && i + 1 < n && chars[i + 1] == '$' && !is_escaped_char(chars, i) {
        let mut j = i + 2;
        while j + 1 < n {
            if chars[j] == '$' && chars[j + 1] == '$' && !is_escaped_char(chars, j) {
                let has_non_ws = chars[i + 2..j].iter().any(|c| !c.is_whitespace());
                if has_non_ws {
                    return Some((i + 2, j, j + 2, true));
                }
                return None;
            }
            j += 1;
        }
        return None;
    }

    // 2. Embedded display math: `\[...\]`
    if chars[i] == '\\' && i + 1 < n && chars[i + 1] == '[' && !is_escaped_char(chars, i) {
        let mut j = i + 2;
        while j + 1 < n {
            if chars[j] == '\\' && chars[j + 1] == ']' && !is_escaped_char(chars, j) {
                let has_non_ws = chars[i + 2..j].iter().any(|c| !c.is_whitespace());
                if has_non_ws {
                    return Some((i + 2, j, j + 2, true));
                }
                return None;
            }
            j += 1;
        }
        return None;
    }

    // 3. Inline math: `\(...\)`
    if chars[i] == '\\' && i + 1 < n && chars[i + 1] == '(' && !is_escaped_char(chars, i) {
        let mut j = i + 2;
        while j + 1 < n {
            if chars[j] == '\\' && chars[j + 1] == ')' && !is_escaped_char(chars, j) {
                let has_non_ws = chars[i + 2..j].iter().any(|c| !c.is_whitespace());
                if has_non_ws {
                    return Some((i + 2, j, j + 2, false));
                }
                return None;
            }
            j += 1;
        }
        return None;
    }

    // 4. Inline LaTeX math environment `\begin{equation*}...\end{equation*}` on one line
    if chars[i] == '\\' && !is_escaped_char(chars, i) && i + 7 < n {
        let prefix: String = chars[i..(i + 7).min(n)].iter().collect();
        if prefix == "\\begin{" {
            if let Some(rel_close) = chars[i + 7..].iter().position(|&c| c == '}') {
                let env: String = chars[i + 7..i + 7 + rel_close].iter().collect();
                if is_latex_math_env(&env) {
                    let end_pat: Vec<char> = format!("\\end{{{env}}}").chars().collect();
                    let search_from = i + 7 + rel_close + 1;
                    if search_from + end_pat.len() <= n {
                        for j in search_from..=(n - end_pat.len()) {
                            if chars[j..j + end_pat.len()] == end_pat[..] {
                                let full_end = j + end_pat.len();
                                return Some((i, full_end, full_end, true));
                            }
                        }
                    }
                }
            }
        }
    }

    // 5. Currency-safe inline math: `$...$`
    if chars[i] == '$'
        && !is_escaped_char(chars, i)
        && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())
        && i + 1 < n
        && chars[i + 1] != '$'
    {
        let mut j = i + 1;
        while j < n {
            if chars[j] == '$' && !is_escaped_char(chars, j) {
                let next_is_digit = j + 1 < n && chars[j + 1].is_ascii_digit();
                let next_is_dollar = j + 1 < n && chars[j + 1] == '$';
                if !next_is_digit && !next_is_dollar && j > i + 1 {
                    let inner: String = chars[i + 1..j].iter().collect();
                    if looks_like_inline_math(&inner) {
                        return Some((i + 1, j, j + 1, false));
                    }
                }
                break;
            }
            j += 1;
        }
    }

    None
}

/// Detect an unclosed trailing math opener (`$$`, `\[`, `\(`, `\begin{env}`, or math-like `$`)
/// so streaming never crashes, never eats prior prose, and never lets emphasis corrupt `*` or `_`.
pub(crate) fn is_unclosed_math_opener_at(
    chars: &[char],
    i: usize,
    allow_single_dollar: bool,
) -> bool {
    let n = chars.len();
    if i >= n {
        return false;
    }

    // Unclosed `$$`, `\[`, `\(`
    if chars[i] == '$' && i + 1 < n && chars[i + 1] == '$' && !is_escaped_char(chars, i) {
        return match_inline_math_chars(chars, i).is_none();
    }
    if chars[i] == '\\'
        && i + 1 < n
        && matches!(chars[i + 1], '[' | '(')
        && !is_escaped_char(chars, i)
    {
        return match_inline_math_chars(chars, i).is_none();
    }
    // Unclosed `\begin{equation*}` etc.
    if chars[i] == '\\' && !is_escaped_char(chars, i) && i + 7 < n {
        let prefix: String = chars[i..(i + 7).min(n)].iter().collect();
        if prefix == "\\begin{" {
            if let Some(rel_close) = chars[i + 7..].iter().position(|&c| c == '}') {
                let env: String = chars[i + 7..i + 7 + rel_close].iter().collect();
                if is_latex_math_env(&env) {
                    return match_inline_math_chars(chars, i).is_none();
                }
            }
        }
    }

    // Unclosed `$` — only when streaming at tail, distinguishing math from currency/env vars
    if allow_single_dollar
        && chars[i] == '$'
        && !is_escaped_char(chars, i)
        && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())
        && (i + 1 == n || chars[i + 1] != '$')
    {
        if match_inline_math_chars(chars, i).is_some() {
            return false;
        }
        let rest = &chars[i + 1..];
        if rest.is_empty() {
            return true;
        }
        // Reject currency patterns (`$100`, `$50.25`, `$ 50`)
        if rest[0].is_whitespace() || rest[0].is_ascii_digit() {
            return false;
        }
        // Reject shell env vars like `$HOME_DIR ` followed by prose
        let ident_len = rest
            .iter()
            .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || **c == '_')
            .count();
        if ident_len >= 2 && (ident_len == rest.len() || rest[ident_len].is_whitespace()) {
            return false;
        }
        // Unambiguous LaTeX / formula tokens in the partial tail
        if rest
            .iter()
            .any(|&c| matches!(c, '\\' | '^' | '_' | '{' | '}' | '=' | '+' | '<' | '>' | '*'))
        {
            return true;
        }
        // Single variable being typed right at the tail (e.g. `$x`)
        if rest.len() == 1 && rest[0].is_ascii_alphabetic() {
            return true;
        }
    }

    false
}

pub(crate) fn line_has_inline_math_or_html_table(line: &str) -> bool {
    if !line.as_bytes()
        .iter()
        .any(|&b| matches!(b, b'$' | b'\\' | b'<'))
    {
        return false;
    }
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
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
        if match_inline_math_chars(&chars, i).is_some() {
            return true;
        }
        if chars[i] == '<' && matches_html_table_tag(&chars, i) {
            return true;
        }
        i += 1;
    }
    false
}

fn matches_html_table_tag(chars: &[char], i: usize) -> bool {
    const TAG: [char; 6] = ['<', 't', 'a', 'b', 'l', 'e'];
    if i + TAG.len() >= chars.len() {
        return false;
    }
    for (k, &expected) in TAG.iter().enumerate() {
        if chars[i + k].to_ascii_lowercase() != expected {
            return false;
        }
    }
    let next = chars[i + TAG.len()];
    next == '>' || next.is_whitespace() || next == '/'
}
