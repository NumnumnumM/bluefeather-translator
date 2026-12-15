//! Layer 1 Unicode LaTeX math prettier (recursive-descent emitter).

use super::math_scan::parse_begin_math_env_prefix;
use super::RichBuilder;
use crate::core::rich_text::InlineStyle;

const MAX_MATH_DEPTH: usize = 32;

pub(super) fn emit_display_math_block(b: &mut RichBuilder, raw_body: &str, base_style: InlineStyle) {
    let stripped = strip_outer_math_env(raw_body.trim());
    let (env_prefix, env_suffix, body, is_cases) = stripped;

    let has_latex_breaks = body.contains("\\\\");
    let logical_lines: Vec<String> = if has_latex_breaks {
        let collapsed = body.replace('\n', " ");
        collapsed
            .split("\\\\")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        body.lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };

    if logical_lines.is_empty() {
        return;
    }

    let math_style = base_style.union(InlineStyle::MATH);
    let total = logical_lines.len();
    for (idx, line) in logical_lines.iter().enumerate() {
        b.push("  ", InlineStyle::NONE);
        if is_cases {
            b.push(if idx == 0 { "{ " } else { "  " }, math_style);
        } else if idx == 0 && !env_prefix.is_empty() {
            b.push(env_prefix, math_style);
        }
        emit_latex_math_trimmed(b, line, math_style);
        if idx + 1 == total && !env_suffix.is_empty() {
            b.push(env_suffix, math_style);
        }
        b.end_line();
    }
}

fn strip_outer_math_env(s: &str) -> (&'static str, &'static str, &str, bool) {
    let trimmed = s.trim();
    if let Some((env, after_open)) = parse_begin_math_env_prefix(trimmed) {
        let end_tag = format!("\\end{{{env}}}");
        if let Some(body) = after_open.strip_suffix(&end_tag) {
            let body = body.trim();
            return match env {
                "cases" | "dcases" | "rcases" => ("", "", body, true),
                "pmatrix" => ("( ", " )", body, false),
                "bmatrix" => ("[ ", " ]", body, false),
                "Bmatrix" => ("{ ", " }", body, false),
                "vmatrix" => ("| ", " |", body, false),
                "Vmatrix" => ("‖ ", " ‖", body, false),
                _ => ("", "", body, false),
            };
        }
    }
    ("", "", trimmed, false)
}

pub(super) fn emit_latex_math_trimmed(b: &mut RichBuilder, raw: &str, style: InlineStyle) {
    let mut segs: Vec<(String, InlineStyle)> = Vec::new();
    let chars: Vec<char> = raw.chars().collect();
    prettify_math_slice(&chars, style, 0, &mut segs);

    // Trim leading/trailing ASCII spaces across the emitted segments
    while let Some((first, _)) = segs.first_mut() {
        let trimmed = first.trim_start_matches(' ');
        if trimmed.len() == first.len() {
            break;
        }
        if trimmed.is_empty() {
            segs.remove(0);
        } else {
            *first = trimmed.to_string();
            break;
        }
    }
    while let Some((last, _)) = segs.last_mut() {
        let trimmed = last.trim_end_matches(' ');
        if trimmed.len() == last.len() {
            break;
        }
        if trimmed.is_empty() {
            segs.pop();
        } else {
            *last = trimmed.to_string();
            break;
        }
    }

    for (text, st) in segs {
        b.push(&text, st);
    }
}

fn push_math_seg(out: &mut Vec<(String, InlineStyle)>, text: &str, style: InlineStyle) {
    if text.is_empty() {
        return;
    }
    if let Some((prev_text, prev_style)) = out.last_mut() {
        if *prev_style == style {
            // Collapse accidental adjacent double spaces created by stripped LaTeX directives
            if text == " " && prev_text.ends_with(' ') {
                return;
            }
            prev_text.push_str(text);
            return;
        }
    }
    out.push((text.to_string(), style));
}

fn skip_math_ws(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

/// Read a balanced `{...}` group starting at `chars[i] == '{'`.
/// Returns `(inner_slice, next_idx_after_close)`.
fn read_brace_group(chars: &[char], i: usize) -> Option<(&[char], usize)> {
    if i >= chars.len() || chars[i] != '{' {
        return None;
    }
    let mut depth = 0usize;
    let mut j = i;
    while j < chars.len() {
        if chars[j] == '\\' && j + 1 < chars.len() {
            j += 2;
            continue;
        }
        if chars[j] == '{' {
            depth += 1;
        } else if chars[j] == '}' {
            depth -= 1;
            if depth == 0 {
                return Some((&chars[i + 1..j], j + 1));
            }
        }
        j += 1;
    }
    // Unclosed brace: return rest gracefully
    Some((&chars[i + 1..], chars.len()))
}

/// Read an optional `[...]` bracket argument starting at `chars[i] == '['`.
fn read_bracket_group(chars: &[char], i: usize) -> Option<(&[char], usize)> {
    if i >= chars.len() || chars[i] != '[' {
        return None;
    }
    let mut depth = 0usize;
    let mut j = i;
    while j < chars.len() {
        if chars[j] == '\\' && j + 1 < chars.len() {
            j += 2;
            continue;
        }
        if chars[j] == '[' {
            depth += 1;
        } else if chars[j] == ']' {
            depth -= 1;
            if depth == 0 {
                return Some((&chars[i + 1..j], j + 1));
            }
        }
        j += 1;
    }
    None
}

/// Read one LaTeX argument: either `{...}`, a single command (including its argument if
/// it is a 1-arg wrapper like `\mathrm{T}`), or a single character.
fn read_math_arg(chars: &[char], from: usize) -> Option<(&[char], usize)> {
    let i = skip_math_ws(chars, from);
    if i >= chars.len() {
        return None;
    }
    if chars[i] == '{' {
        return read_brace_group(chars, i);
    }
    if chars[i] == '\\' && i + 1 < chars.len() {
        if chars[i + 1].is_ascii_alphabetic() {
            let mut end = i + 1;
            while end < chars.len() && chars[end].is_ascii_alphabetic() {
                end += 1;
            }
            let cmd: String = chars[i + 1..end].iter().collect();
            if is_single_arg_math_cmd(&cmd) {
                let arg_start = skip_math_ws(chars, end);
                if let Some((_, after_arg)) = read_brace_group(chars, arg_start) {
                    return Some((&chars[i..after_arg], after_arg));
                }
            }
            return Some((&chars[i..end], end));
        }
        return Some((&chars[i..i + 2], i + 2));
    }
    Some((&chars[i..i + 1], i + 1))
}

fn is_single_arg_math_cmd(cmd: &str) -> bool {
    matches!(
        cmd,
        "text"
            | "textrm"
            | "mathrm"
            | "mathbf"
            | "mathit"
            | "mathsf"
            | "mathcal"
            | "mathfrak"
            | "mathbb"
            | "boldsymbol"
            | "bm"
            | "textbf"
            | "textit"
            | "emph"
            | "operatorname"
            | "hat"
            | "widehat"
            | "bar"
            | "overline"
            | "tilde"
            | "widetilde"
            | "vec"
            | "overrightarrow"
            | "dot"
            | "ddot"
            | "sqrt"
    )
}

fn is_atomic_math_arg(raw: &[char]) -> bool {
    let s: String = raw.iter().collect();
    let t = s.trim();
    if t.is_empty() {
        return true;
    }
    let tc: Vec<char> = t.chars().collect();
    // Single char (variable or digit)
    if tc.len() == 1 {
        return tc[0].is_alphanumeric();
    }
    // Pure unsigned integer or decimal (e.g. `10`, `2.5`)
    if tc.iter().all(|c| c.is_ascii_digit() || *c == '.') {
        return true;
    }
    // Single backslash symbol command (e.g. `\alpha`, `\pi`, `\infty`)
    if tc[0] == '\\' && tc[1..].iter().all(|c| c.is_ascii_alphabetic()) {
        return true;
    }
    // Simple variable/command with single sub/sup (e.g. `x_i`, `x^2`, `a_{i}`, `\alpha_1`)
    if let Some(pos) = tc.iter().position(|&c| c == '_' || c == '^') {
        let base = &tc[..pos];
        let rest = &tc[pos + 1..];
        let base_ok = (base.len() == 1 && base[0].is_alphanumeric())
            || (base.len() >= 2
                && base[0] == '\\'
                && base[1..].iter().all(|c| c.is_ascii_alphabetic()));
        let rest_ok = !rest.is_empty()
            && !rest.iter().any(|&c| {
                c.is_whitespace() || matches!(c, '+' | '-' | '=' | '*' | '/' | ',' | ';')
            });
        if base_ok && rest_ok {
            return true;
        }
    }
    // Wrapper around an atomic inner expression (e.g. `\mathbf{x}`, `\sqrt{x}`)
    if tc[0] == '\\' {
        let mut k = 1usize;
        while k < tc.len() && tc[k].is_ascii_alphabetic() {
            k += 1;
        }
        let cmd: String = tc[1..k].iter().collect();
        if is_single_arg_math_cmd(&cmd) {
            if let Some((inner, after)) = read_brace_group(&tc, skip_math_ws(&tc, k)) {
                if after == tc.len() {
                    return is_atomic_math_arg(inner);
                }
            }
        }
    }
    false
}

fn prettify_math_slice(
    chars: &[char],
    style: InlineStyle,
    depth: usize,
    out: &mut Vec<(String, InlineStyle)>,
) {
    if depth >= MAX_MATH_DEPTH {
        let raw: String = chars.iter().collect();
        push_math_seg(out, &raw, style);
        return;
    }

    let n = chars.len();
    let mut i = 0usize;

    while i < n {
        let ch = chars[i];

        // Collapse whitespace runs to a single space
        if ch.is_whitespace() {
            let mut j = i + 1;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            push_math_seg(out, " ", style);
            i = j;
            continue;
        }

        // Alignment tab `&` inside aligned/cases/matrix environments
        if ch == '&' {
            push_math_seg(out, " ", style);
            i += 1;
            continue;
        }

        // Superscript `^{...}` / `^x`
        if ch == '^' {
            if let Some((arg, next_i)) = read_math_arg(chars, i + 1) {
                let sup_style = style.difference(InlineStyle::SUB).union(InlineStyle::SUP);
                prettify_math_slice(arg, sup_style, depth + 1, out);
                i = next_i;
                continue;
            }
            push_math_seg(out, "^", style);
            i += 1;
            continue;
        }

        // Subscript `_{...}` / `_x`
        if ch == '_' {
            if let Some((arg, next_i)) = read_math_arg(chars, i + 1) {
                let sub_style = style.difference(InlineStyle::SUP).union(InlineStyle::SUB);
                prettify_math_slice(arg, sub_style, depth + 1, out);
                i = next_i;
                continue;
            }
            push_math_seg(out, "_", style);
            i += 1;
            continue;
        }

        // Grouping braces `{...}` -> unwrap cleanly
        if ch == '{' {
            if let Some((inner, next_i)) = read_brace_group(chars, i) {
                prettify_math_slice(inner, style, depth + 1, out);
                i = next_i;
                continue;
            }
        }
        if ch == '}' {
            i += 1;
            continue;
        }

        // LaTeX commands `\<name>` or `\<symbol>`
        if ch == '\\' && i + 1 < n {
            let next = chars[i + 1];

            // Inline `\\` line break (e.g. inside inline `\begin{matrix}` or `\(...\)`)
            if next == '\\' {
                push_math_seg(out, "; ", style);
                i += 2;
                continue;
            }

            // Punctuation / spacing control symbols
            if !next.is_ascii_alphabetic() {
                match next {
                    ',' | ';' | ':' | ' ' => push_math_seg(out, " ", style),
                    '!' => {}
                    '|' => push_math_seg(out, "‖", style),
                    _ => {
                        let mut s = String::new();
                        s.push(next);
                        push_math_seg(out, &s, style);
                    }
                }
                i += 2;
                continue;
            }

            // Alphabetic control sequence `\alpha`, `\frac`, `\sqrt`, ...
            let mut end = i + 1;
            while end < n && chars[end].is_ascii_alphabetic() {
                end += 1;
            }
            let cmd: String = chars[i + 1..end].iter().collect();

            // Environment tags inside inline/nested math
            if cmd == "begin" || cmd == "end" {
                let arg_start = skip_math_ws(chars, end);
                if let Some((env_chars, after_env)) = read_brace_group(chars, arg_start) {
                    let env: String = env_chars.iter().collect();
                    if cmd == "begin" {
                        match env.as_str() {
                            "cases" | "dcases" | "rcases" => push_math_seg(out, "{ ", style),
                            "pmatrix" => push_math_seg(out, "(", style),
                            "bmatrix" => push_math_seg(out, "[", style),
                            "vmatrix" => push_math_seg(out, "|", style),
                            "Vmatrix" => push_math_seg(out, "‖", style),
                            _ => {}
                        }
                    } else {
                        match env.as_str() {
                            "pmatrix" => push_math_seg(out, ")", style),
                            "bmatrix" => push_math_seg(out, "]", style),
                            "vmatrix" => push_math_seg(out, "|", style),
                            "Vmatrix" => push_math_seg(out, "‖", style),
                            _ => {}
                        }
                    }
                    i = after_env;
                    continue;
                }
            }

            // Delimiter sizing prefixes `\left`, `\right`, `\big`, etc.
            if matches!(
                cmd.as_str(),
                "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl"
                    | "Bigr" | "biggl" | "biggr" | "Biggl" | "Biggr"
            ) {
                let after = skip_math_ws(chars, end);
                // `\left.` and `\right.` are invisible null delimiters
                if (cmd == "left" || cmd == "right") && after < n && chars[after] == '.' {
                    i = after + 1;
                } else {
                    i = after;
                }
                continue;
            }

            // Formatting directives with no visual output
            if matches!(
                cmd.as_str(),
                "displaystyle"
                    | "textstyle"
                    | "scriptstyle"
                    | "scriptscriptstyle"
                    | "limits"
                    | "nolimits"
                    | "notag"
                    | "nonumber"
            ) {
                i = skip_math_ws(chars, end);
                continue;
            }

            // `\frac{a}{b}`, `\dfrac{a}{b}`, `\tfrac{a}{b}`
            if matches!(cmd.as_str(), "frac" | "dfrac" | "tfrac" | "cfrac") {
                if let Some((num, after_num)) = read_math_arg(chars, end) {
                    if let Some((den, after_den)) = read_math_arg(chars, after_num) {
                        let num_atomic = is_atomic_math_arg(num);
                        let den_atomic = is_atomic_math_arg(den);
                        if !num_atomic {
                            push_math_seg(out, "(", style);
                        }
                        prettify_math_slice(num, style, depth + 1, out);
                        if !num_atomic {
                            push_math_seg(out, ")", style);
                        }
                        push_math_seg(out, "/", style);
                        if !den_atomic {
                            push_math_seg(out, "(", style);
                        }
                        prettify_math_slice(den, style, depth + 1, out);
                        if !den_atomic {
                            push_math_seg(out, ")", style);
                        }
                        i = after_den;
                        continue;
                    }
                }
            }

            // `\sqrt[n]{x}` or `\sqrt{x}`
            if cmd == "sqrt" {
                let mut cur = skip_math_ws(chars, end);
                if let Some((root_idx, after_bracket)) = read_bracket_group(chars, cur) {
                    let sup_style = style.difference(InlineStyle::SUB).union(InlineStyle::SUP);
                    prettify_math_slice(root_idx, sup_style, depth + 1, out);
                    cur = after_bracket;
                }
                if let Some((arg, after_arg)) = read_math_arg(chars, cur) {
                    let atomic = is_atomic_math_arg(arg);
                    push_math_seg(out, "√", style);
                    if !atomic {
                        push_math_seg(out, "(", style);
                    }
                    prettify_math_slice(arg, style, depth + 1, out);
                    if !atomic {
                        push_math_seg(out, ")", style);
                    }
                    i = after_arg;
                    continue;
                }
            }

            // Text / font wrappers
            if matches!(cmd.as_str(), "text" | "textrm" | "mbox") {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    emit_latex_text_literal(arg, style, out);
                    i = after_arg;
                    continue;
                }
            }
            if matches!(
                cmd.as_str(),
                "mathrm" | "mathsf" | "mathit" | "mathcal" | "mathfrak" | "operatorname"
            ) {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    prettify_math_slice(arg, style, depth + 1, out);
                    i = after_arg;
                    continue;
                }
            }
            if matches!(cmd.as_str(), "mathbf" | "boldsymbol" | "bm" | "textbf") {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    prettify_math_slice(arg, style.union(InlineStyle::BOLD), depth + 1, out);
                    i = after_arg;
                    continue;
                }
            }
            if matches!(cmd.as_str(), "textit" | "emph") {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    prettify_math_slice(arg, style.union(InlineStyle::ITALIC), depth + 1, out);
                    i = after_arg;
                    continue;
                }
            }
            if cmd == "mathbb" {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    let s: String = arg.iter().collect();
                    if let Some(bb) = map_blackboard_bold(s.trim()) {
                        push_math_seg(out, bb, style);
                    } else {
                        prettify_math_slice(arg, style, depth + 1, out);
                    }
                    i = after_arg;
                    continue;
                }
            }

            // Combining accents (`\hat`, `\bar`, `\tilde`, `\vec`, `\dot`, `\ddot`)
            if let Some((combining, fallback_name)) = map_math_accent(&cmd) {
                if let Some((arg, after_arg)) = read_math_arg(chars, end) {
                    let mut tmp = Vec::new();
                    prettify_math_slice(arg, style, depth + 1, &mut tmp);
                    let plain: String = tmp.iter().map(|(t, _)| t.as_str()).collect();
                    let trimmed_plain = plain.trim();
                    if trimmed_plain.chars().count() == 1 {
                        let mut accented = String::with_capacity(trimmed_plain.len() + 3);
                        accented.push_str(trimmed_plain);
                        accented.push(combining);
                        push_math_seg(out, &accented, style);
                    } else {
                        push_math_seg(out, fallback_name, style);
                        push_math_seg(out, "(", style);
                        for (t, st) in tmp {
                            push_math_seg(out, &t, st);
                        }
                        push_math_seg(out, ")", style);
                    }
                    i = after_arg;
                    continue;
                }
            }

            // Direct Unicode symbol or standard math operator name
            if let Some(sym) = map_latex_symbol(&cmd) {
                push_math_seg(out, sym, style);
                i = end;
                continue;
            }
            if let Some(op_name) = map_latex_operator(&cmd) {
                push_math_seg(out, op_name, style);
                i = end;
                continue;
            }

            // Unknown command: preserve verbatim so nothing is silently lost
            let raw_cmd: String = chars[i..end].iter().collect();
            push_math_seg(out, &raw_cmd, style);
            i = end;
            continue;
        }

        // Literal character inside math
        let mut s = String::new();
        s.push(ch);
        push_math_seg(out, &s, style);
        i += 1;
    }
}

fn emit_latex_text_literal(
    chars: &[char],
    style: InlineStyle,
    out: &mut Vec<(String, InlineStyle)>,
) {
    let mut buf = String::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && !chars[i + 1].is_ascii_alphabetic() {
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }
        buf.push(chars[i]);
        i += 1;
    }
    push_math_seg(out, &buf, style);
}

fn map_blackboard_bold(s: &str) -> Option<&'static str> {
    match s {
        "R" => Some("ℝ"),
        "N" => Some("ℕ"),
        "Z" => Some("ℤ"),
        "Q" => Some("ℚ"),
        "C" => Some("ℂ"),
        "E" => Some("𝔼"),
        "P" => Some("ℙ"),
        "H" => Some("ℍ"),
        "F" => Some("𝔽"),
        "I" => Some("𝕀"),
        _ => None,
    }
}

fn map_math_accent(cmd: &str) -> Option<(char, &'static str)> {
    match cmd {
        "hat" | "widehat" => Some(('\u{0302}', "hat")),
        "bar" | "overline" => Some(('\u{0304}', "bar")),
        "tilde" | "widetilde" => Some(('\u{0303}', "tilde")),
        "vec" | "overrightarrow" => Some(('\u{20D7}', "vec")),
        "dot" => Some(('\u{0307}', "dot")),
        "ddot" => Some(('\u{0308}', "ddot")),
        _ => None,
    }
}

fn map_latex_symbol(cmd: &str) -> Option<&'static str> {
    match cmd {
        // Lowercase Greek
        "alpha" => Some("α"),
        "beta" => Some("β"),
        "gamma" => Some("γ"),
        "delta" => Some("δ"),
        "epsilon" => Some("ϵ"),
        "varepsilon" => Some("ε"),
        "zeta" => Some("ζ"),
        "eta" => Some("η"),
        "theta" => Some("θ"),
        "vartheta" => Some("ϑ"),
        "iota" => Some("ι"),
        "kappa" => Some("κ"),
        "lambda" => Some("λ"),
        "mu" => Some("μ"),
        "nu" => Some("ν"),
        "xi" => Some("ξ"),
        "pi" => Some("π"),
        "varpi" => Some("ϖ"),
        "rho" => Some("ρ"),
        "varrho" => Some("ϱ"),
        "sigma" => Some("σ"),
        "varsigma" => Some("ς"),
        "tau" => Some("τ"),
        "upsilon" => Some("υ"),
        "phi" => Some("ϕ"),
        "varphi" => Some("φ"),
        "chi" => Some("χ"),
        "psi" => Some("ψ"),
        "omega" => Some("ω"),
        // Uppercase Greek
        "Gamma" => Some("Γ"),
        "Delta" => Some("Δ"),
        "Theta" => Some("Θ"),
        "Lambda" => Some("Λ"),
        "Xi" => Some("Ξ"),
        "Pi" => Some("Π"),
        "Sigma" => Some("Σ"),
        "Upsilon" => Some("Υ"),
        "Phi" => Some("Φ"),
        "Psi" => Some("Ψ"),
        "Omega" => Some("Ω"),
        // Relations
        "le" | "leq" | "leqslant" => Some("≤"),
        "ge" | "geq" | "geqslant" => Some("≥"),
        "ne" | "neq" => Some("≠"),
        "approx" => Some("≈"),
        "equiv" => Some("≡"),
        "sim" => Some("∼"),
        "simeq" => Some("≃"),
        "cong" => Some("≅"),
        "propto" => Some("∝"),
        "ll" => Some("≪"),
        "gg" => Some("≫"),
        "prec" => Some("≺"),
        "succ" => Some("≻"),
        "preceq" => Some("⪯"),
        "succeq" => Some("⪰"),
        "asymp" => Some("≍"),
        "doteq" => Some("≐"),
        // Binary operators
        "times" => Some("×"),
        "cdot" | "cdotp" => Some("·"),
        "pm" => Some("±"),
        "mp" => Some("∓"),
        "div" => Some("÷"),
        "ast" => Some("∗"),
        "star" => Some("⋆"),
        "circ" => Some("∘"),
        "bullet" => Some("•"),
        "oplus" => Some("⊕"),
        "otimes" => Some("⊗"),
        "odot" => Some("⊙"),
        "ominus" => Some("⊖"),
        "setminus" => Some("∖"),
        "dagger" => Some("†"),
        "ddagger" => Some("‡"),
        // Arrows
        "to" | "rightarrow" => Some("→"),
        "leftarrow" | "gets" => Some("←"),
        "leftrightarrow" => Some("↔"),
        "Rightarrow" | "implies" => Some("⇒"),
        "Leftarrow" => Some("⇐"),
        "Leftrightarrow" | "iff" => Some("⇔"),
        "mapsto" => Some("↦"),
        "uparrow" => Some("↑"),
        "downarrow" => Some("↓"),
        "updownarrow" => Some("↕"),
        "longrightarrow" => Some("⟶"),
        "longleftarrow" => Some("⟵"),
        "longleftrightarrow" => Some("⟷"),
        "Longrightarrow" => Some("⟹"),
        "Longleftarrow" => Some("⟸"),
        "Longleftrightarrow" => Some("⟺"),
        "nearrow" => Some("↗"),
        "searrow" => Some("↘"),
        "swarrow" => Some("↙"),
        "nwarrow" => Some("↖"),
        // Sets & logic
        "in" => Some("∈"),
        "notin" => Some("∉"),
        "ni" => Some("∋"),
        "subset" => Some("⊂"),
        "supset" => Some("⊃"),
        "subseteq" => Some("⊆"),
        "supseteq" => Some("⊇"),
        "subsetneq" => Some("⊊"),
        "supsetneq" => Some("⊋"),
        "cup" => Some("∪"),
        "bigcup" => Some("⋃"),
        "cap" => Some("∩"),
        "bigcap" => Some("⋂"),
        "emptyset" | "varnothing" => Some("∅"),
        "forall" => Some("∀"),
        "exists" => Some("∃"),
        "nexists" => Some("∄"),
        "neg" | "lnot" => Some("¬"),
        "land" | "wedge" => Some("∧"),
        "lor" | "vee" => Some("∨"),
        "top" => Some("⊤"),
        "bot" => Some("⊥"),
        "vdash" => Some("⊢"),
        "models" => Some("⊨"),
        "therefore" => Some("∴"),
        "because" => Some("∵"),
        // Calculus & big ops
        "infty" => Some("∞"),
        "partial" => Some("∂"),
        "nabla" => Some("∇"),
        "sum" => Some("∑"),
        "prod" => Some("∏"),
        "coprod" => Some("∐"),
        "int" => Some("∫"),
        "iint" => Some("∬"),
        "iiint" => Some("∭"),
        "oint" => Some("∮"),
        "bigoplus" => Some("⨁"),
        "bigotimes" => Some("⨂"),
        "bigvee" => Some("⋁"),
        "bigwedge" => Some("⋀"),
        // Geometry & misc
        "perp" => Some("⊥"),
        "parallel" => Some("∥"),
        "angle" => Some("∠"),
        "triangle" => Some("△"),
        "degree" => Some("°"),
        "prime" => Some("′"),
        "hbar" => Some("ℏ"),
        "ell" => Some("ℓ"),
        "Re" => Some("ℜ"),
        "Im" => Some("ℑ"),
        "wp" => Some("℘"),
        "aleph" => Some("ℵ"),
        "dots" | "ldots" | "cdots" => Some("…"),
        "vdots" => Some("⋮"),
        "ddots" => Some("⋱"),
        "langle" => Some("⟨"),
        "rangle" => Some("⟩"),
        "lfloor" => Some("⌊"),
        "rfloor" => Some("⌋"),
        "lceil" => Some("⌈"),
        "rceil" => Some("⌉"),
        "mid" => Some("∣"),
        "Vert" => Some("‖"),
        "colon" => Some(":"),
        "quad" => Some("  "),
        "qquad" => Some("    "),
        _ => None,
    }
}

fn map_latex_operator(cmd: &str) -> Option<&'static str> {
    match cmd {
        "sin" => Some("sin"),
        "cos" => Some("cos"),
        "tan" => Some("tan"),
        "cot" => Some("cot"),
        "sec" => Some("sec"),
        "csc" => Some("csc"),
        "arcsin" => Some("arcsin"),
        "arccos" => Some("arccos"),
        "arctan" => Some("arctan"),
        "sinh" => Some("sinh"),
        "cosh" => Some("cosh"),
        "tanh" => Some("tanh"),
        "log" => Some("log"),
        "ln" => Some("ln"),
        "lg" => Some("lg"),
        "exp" => Some("exp"),
        "lim" => Some("lim"),
        "limsup" => Some("lim sup"),
        "liminf" => Some("lim inf"),
        "sup" => Some("sup"),
        "inf" => Some("inf"),
        "max" => Some("max"),
        "min" => Some("min"),
        "arg" => Some("arg"),
        "argmax" => Some("argmax"),
        "argmin" => Some("argmin"),
        "det" => Some("det"),
        "dim" => Some("dim"),
        "gcd" => Some("gcd"),
        "hom" => Some("hom"),
        "ker" => Some("ker"),
        "Pr" => Some("Pr"),
        "deg" => Some("deg"),
        "mod" | "bmod" | "pmod" => Some("mod"),
        _ => None,
    }
}
