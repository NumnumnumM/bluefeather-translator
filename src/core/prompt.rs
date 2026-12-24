//! Prompt template validation and instruction construction.

pub const DEFAULT_PROMPT_TEMPLATE: &str =
    "将以下文本翻译为{target_language}，只输出译文，无需额外解释。\n\n{text}";
pub const MAX_PROMPT_TEMPLATE_CHARS: usize = 3000;

/// Built-in translation style / tone presets that compose cleanly with both
/// default and custom prompt templates (and automatically invalidate caches).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslationTone {
    Standard,
    Academic,
    Technical,
    Concise,
}

pub const TONE_CHOICES: &[(&str, &str)] = &[
    ("standard", "标准直译"),
    ("academic", "学术论文"),
    ("technical", "技术文档"),
    ("concise", "简洁口语"),
];

impl TranslationTone {
    pub fn from_code(code: &str) -> Self {
        match code.trim().to_ascii_lowercase().as_str() {
            "academic" => Self::Academic,
            "technical" => Self::Technical,
            "concise" => Self::Concise,
            _ => Self::Standard,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Academic => "academic",
            Self::Technical => "technical",
            Self::Concise => "concise",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "标准直译",
            Self::Academic => "学术论文",
            Self::Technical => "技术文档",
            Self::Concise => "简洁口语",
        }
    }

    pub fn guidance(self) -> Option<&'static str> {
        match self {
            Self::Standard => None,
            Self::Academic => Some("请采用严谨、正式、符合学术论文规范的措辞与专业术语，保持客观准确。"),
            Self::Technical => Some("请采用清晰准确的技术文档风格，保留关键 API、命令与英文专有名词，避免冗余修饰。"),
            Self::Concise => Some("请采用自然流畅、简洁易懂的日常书面或口语表达，去除生硬的翻译腔。"),
        }
    }
}

enum TemplatePart<'a> {
    Plain(String),
    Atomic(&'a str),
}

fn split_template_parts(template: &str) -> Vec<TemplatePart<'_>> {
    let mut parts: Vec<TemplatePart<'_>> = Vec::new();
    let mut plain = String::new();
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let atomic = if bytes[i] == b'{' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                Some(&template[i..i + 2])
            } else if template[i..].starts_with("{text}") {
                Some(&template[i..i + "{text}".len()])
            } else if template[i..].starts_with("{target_language}") {
                Some(&template[i..i + "{target_language}".len()])
            } else {
                None
            }
        } else if bytes[i] == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
            Some(&template[i..i + 2])
        } else {
            None
        };

        if let Some(tok) = atomic {
            if !plain.is_empty() {
                parts.push(TemplatePart::Plain(std::mem::take(&mut plain)));
            }
            parts.push(TemplatePart::Atomic(tok));
            i += tok.len();
        } else {
            let ch = template[i..].chars().next().unwrap();
            plain.push(ch);
            i += ch.len_utf8();
        }
    }
    if !plain.is_empty() {
        parts.push(TemplatePart::Plain(plain));
    }
    parts
}

fn fit_prompt_with_prefix(prefix: &str, base: &str) -> String {
    let prefix_chars = prefix.chars().count();
    let base_chars = base.chars().count();
    if prefix_chars + base_chars <= MAX_PROMPT_TEMPLATE_CHARS {
        return format!("{prefix}{base}");
    }
    if base_chars > MAX_PROMPT_TEMPLATE_CHARS {
        return base.to_string();
    }

    let mut overflow = prefix_chars + base_chars - MAX_PROMPT_TEMPLATE_CHARS;
    let mut parts = split_template_parts(base);
    let total_plain: usize = parts
        .iter()
        .map(|p| match p {
            TemplatePart::Plain(s) => s.chars().count(),
            TemplatePart::Atomic(_) => 0,
        })
        .sum();
    if total_plain < overflow {
        return base.to_string();
    }

    while overflow > 0 {
        let Some((idx, max_len)) = parts
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| match p {
                TemplatePart::Plain(s) => {
                    let len = s.chars().count();
                    (len > 0).then_some((idx, len))
                }
                TemplatePart::Atomic(_) => None,
            })
            .max_by_key(|&(_, len)| len)
        else {
            return base.to_string();
        };

        let take = overflow.min(max_len);
        if let TemplatePart::Plain(s) = &mut parts[idx] {
            let trimmed_end = s.trim_end();
            let body_chars = trimmed_end.chars().count();
            if body_chars >= take && trimmed_end.len() < s.len() {
                let tail_ws = &s[trimmed_end.len()..];
                let kept_body: String = trimmed_end.chars().take(body_chars - take).collect();
                *s = format!("{kept_body}{tail_ws}");
            } else {
                *s = s.chars().take(max_len - take).collect();
            }
        }
        overflow -= take;
    }

    let mut candidate = String::with_capacity(prefix.len() + base.len());
    candidate.push_str(prefix);
    for p in &parts {
        match p {
            TemplatePart::Plain(s) => candidate.push_str(s),
            TemplatePart::Atomic(tok) => candidate.push_str(tok),
        }
    }
    if candidate.chars().count() <= MAX_PROMPT_TEMPLATE_CHARS
        && validate_prompt_template(&candidate).is_ok()
    {
        candidate
    } else {
        base.to_string()
    }
}

/// Compose an effective prompt template combining an optional custom template and
/// the selected tone preset. Returns `custom` unchanged when `tone == "standard"`
/// so existing v2.0.0 translation caches stay 100% warm, and guarantees a valid
/// custom template (`<= MAX_PROMPT_TEMPLATE_CHARS`) never exceeds the limit.
pub fn compose_effective_prompt(custom_template: Option<&str>, tone: &str) -> Option<String> {
    let parsed = TranslationTone::from_code(tone);
    match parsed.guidance() {
        None => custom_template.map(str::to_string),
        Some(guide) => {
            let base = custom_template.unwrap_or(DEFAULT_PROMPT_TEMPLATE);
            let prefix = format!("{guide}\n");
            Some(fit_prompt_with_prefix(&prefix, base))
        }
    }
}

/// Find the byte index of the first unescaped `{text}` placeholder in `template`.
fn find_text_placeholder(template: &str) -> Option<usize> {
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                i += 2;
                continue;
            }
            if template[i..].starts_with("{text}") {
                return Some(i);
            }
        } else if bytes[i] == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
            i += 2;
            continue;
        }
        i += 1;
    }
    None
}

/// Safely inject fuzzy Translation Memory reference hints into an effective prompt template,
/// placing them AFTER the static instruction prefix and immediately BEFORE `{text}` to
/// maximize local and cloud KV Prefix Cache hit rates.
/// Escapes any literal braces (`{` / `}`), strips NUL bytes, and guarantees the resulting
/// template stays within `MAX_PROMPT_TEMPLATE_CHARS` and passes validation.
pub fn compose_prompt_with_tm_hints(
    base_template: Option<&str>,
    tm_hints: &str,
) -> Option<String> {
    let cleaned = tm_hints.replace('\0', "");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return base_template.map(str::to_string);
    }
    let base = base_template.unwrap_or(DEFAULT_PROMPT_TEMPLATE);
    let base_chars = base.chars().count();
    // Reserve up to 4 separator chars (`\n\n` before and/or after)
    let max_hint_chars = MAX_PROMPT_TEMPLATE_CHARS
        .saturating_sub(base_chars)
        .saturating_sub(4);
    if max_hint_chars < 24 {
        return base_template.map(str::to_string);
    }
    let mut escaped = String::with_capacity(trimmed.len() + 16);
    let mut used_chars = 0usize;
    for ch in trimmed.chars() {
        let add_chars = if ch == '{' || ch == '}' { 2 } else { 1 };
        if used_chars + add_chars > max_hint_chars {
            break;
        }
        if ch == '{' {
            escaped.push_str("{{");
        } else if ch == '}' {
            escaped.push_str("}}");
        } else {
            escaped.push(ch);
        }
        used_chars += add_chars;
    }
    if escaped.trim().is_empty() {
        return base_template.map(str::to_string);
    }
    let candidate = match find_text_placeholder(base) {
        Some(pos) if pos > 0 => {
            let before = &base[..pos];
            let after = &base[pos..];
            if before.ends_with("\n\n") {
                format!("{before}{escaped}\n\n{after}")
            } else if before.ends_with('\n') {
                format!("{before}\n{escaped}\n\n{after}")
            } else {
                format!("{before}\n\n{escaped}\n\n{after}")
            }
        }
        _ => format!("{base}\n\n{escaped}"),
    };
    if validate_prompt_template(&candidate).is_ok() {
        Some(candidate)
    } else {
        base_template.map(str::to_string)
    }
}

/// Built-in writing refinement / polishing modes operating in the source language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolishMode {
    Polish,
    Grammar,
    Formal,
    Concise,
}

pub const POLISH_CHOICES: &[(&str, &str)] = &[
    ("polish", "润色表达"),
    ("grammar", "语法纠错"),
    ("formal", "正式商务"),
    ("concise", "精简提炼"),
];

impl PolishMode {
    pub fn from_code(code: &str) -> Self {
        match code.trim().to_ascii_lowercase().as_str() {
            "grammar" => Self::Grammar,
            "formal" => Self::Formal,
            "concise" => Self::Concise,
            _ => Self::Polish,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Polish => "polish",
            Self::Grammar => "grammar",
            Self::Formal => "formal",
            Self::Concise => "concise",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Polish => "润色表达",
            Self::Grammar => "语法纠错",
            Self::Formal => "正式商务",
            Self::Concise => "精简提炼",
        }
    }
}

/// Prompt template (containing `{text}`) instructing the model to polish, fix
/// grammar, formalize, or condense text in its original language and output
/// only the revised text without extra explanation.
pub fn polish_prompt_template(mode: PolishMode) -> &'static str {
    match mode {
        PolishMode::Polish => {
            "请使用原文所使用的语言润色以下文本，使表达更加自然流畅、地道清晰，同时保持原意不变。不要翻译成其他语言，只输出修改后的文本，无需任何额外解释。\n\n{text}"
        }
        PolishMode::Grammar => {
            "请使用原文所使用的语言纠正以下文本中的语法、拼写、标点与用词错误，尽量保留原有句式与含义。不要翻译成其他语言，只输出修改后的文本，无需任何额外解释。\n\n{text}"
        }
        PolishMode::Formal => {
            "请使用原文所使用的语言将以下文本改写为正式、得体、专业的书面或商务表达，同时保持原意不变。不要翻译成其他语言，只输出修改后的文本，无需任何额外解释。\n\n{text}"
        }
        PolishMode::Concise => {
            "请使用原文所使用的语言精简提炼以下文本，去除冗余与啰嗦表达，保留全部核心信息与关键含义。不要翻译成其他语言，只输出修改后的文本，无需任何额外解释。\n\n{text}"
        }
    }
}

/// Render a polishing instruction safely substituting `{text}` without re-expanding
/// placeholders that may appear inside `source`.
pub fn build_polish_instruction(mode: PolishMode, source: &str) -> String {
    render_prompt_template(polish_prompt_template(mode), source, "")
}

pub const WORD_PROMPT: &str = "请用{target_language}为下面的词条生成简洁、准确的词典词卡。\n\
严格按以下纯文本标签行输出，禁止使用任何 Markdown 符号（严禁 **、##、```、- 列表符）：\n\
[词头] 词条原文\n\
[原型] 若为复数/时态/派生词则写词典原型，否则省略此行\n\
[音标] IPA 音标（如 /əˈlaɪnmənt/，不确定可省略）\n\
[标签] 难度或领域简标（如 学术高频 / CET-6，不确定可省略）\n\
[释义] 词性缩写 | 领域标签(可选，无则留空) | 简明释义（多义项分多行，最多4行，优先列出最常用或最贴合语境的义项）\n\
[词形] 常见词形变化，逗号分隔（可选）\n\
[搭配] 2-4个地道常用搭配，逗号分隔\n\
[例句] 简短地道例句 | 对应{target_language}翻译（给出2行）\n\
[近义] 2-4个同近义词，逗号分隔（仅写词条本身）\n\
[反义] 1-3个反义词，逗号分隔（可选）\n\
仅输出上述标签行，不要附加任何说明。\n\n{text}";

pub const WORD_DEEP_PROMPT: &str = "请用{target_language}对下面的词条做进阶深度学习解析。\n\
严格按以下纯文本标签行输出，禁止使用任何 Markdown 符号（严禁 **、##、```、- 列表符）：\n\
[词根] 词根词缀拆解与记忆助记（1-2句，清晰直观）\n\
[辨析] 与2-3个常见近义词的核心语境差异（简明精炼，分号隔开）\n\
[反义] 1-3个反义词，逗号分隔（可选）\n\
[搭配] 2-3个进阶学术或书面搭配，逗号分隔（可选）\n\
仅输出上述标签行，不要重复基础释义，不要附加额外说明。\n\n{text}";

/// Build a Word Card prompt template, placing any per-request context sentence AFTER
/// the static `WORD_PROMPT` instructions (immediately before `{text}`) to preserve
/// KV Prefix Cache reuse across consecutive lookups.
pub fn build_word_card_prompt_template(context: Option<&str>) -> String {
    let Some(cleaned) = context.map(|c| c.replace('\0', "")) else {
        return WORD_PROMPT.to_string();
    };
    let ctx = cleaned.trim();
    if ctx.is_empty() {
        return WORD_PROMPT.to_string();
    }
    let clipped: String = ctx.chars().take(240).collect();
    let escaped = clipped.replace('{', "{{").replace('}', "}}");
    let head = WORD_PROMPT.strip_suffix("\n\n{text}").unwrap_or(WORD_PROMPT);
    format!(
        "{head}\n语境参考：「{escaped}」（请优先列出该语境下最贴切的释义并标注领域标签）。\n\n{{text}}"
    )
}

/// Build an on-demand Deep Analysis prompt template for a Word Card, placing the dynamic
/// existing summary AFTER the static `WORD_DEEP_PROMPT` instructions to maximize KV cache hits.
pub fn build_word_deep_prompt_template(existing_hint: Option<&str>) -> String {
    let Some(cleaned) = existing_hint.map(|c| c.replace('\0', "")) else {
        return WORD_DEEP_PROMPT.to_string();
    };
    let hint = cleaned.trim();
    if hint.is_empty() {
        return WORD_DEEP_PROMPT.to_string();
    }
    let clipped: String = hint.chars().take(180).collect();
    let escaped = clipped.replace('{', "{{").replace('}', "}}");
    let head = WORD_DEEP_PROMPT
        .strip_suffix("\n\n{text}")
        .unwrap_or(WORD_DEEP_PROMPT);
    format!("{head}\n已有基础释义摘要：「{escaped}」。\n\n{{text}}")
}

const STYLE_INSTRUCTIONS: &str = "每对标签必须原样保留且只出现一次，并继续包裹对应的译文。\
仅翻译可见文字，不得新增、删除、改写或转义标签。\
标签两侧要保留目标语言应有的空格和标点，使去掉标签后的句子仍然通顺。\
只输出带标签的译文。";

pub fn validate_prompt_template(template: &str) -> Result<String, String> {
    if template.trim().is_empty() || template.contains('\0') {
        return Err("请输入有效的翻译提示词。".into());
    }
    if template.chars().count() > MAX_PROMPT_TEMPLATE_CHARS {
        return Err(format!("翻译提示词最多 {MAX_PROMPT_TEMPLATE_CHARS} 个字符。"));
    }
    let mut has_text = false;
    let mut has_target = false;
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                i += 2;
                continue;
            }
            if template[i..].starts_with("{text}") {
                has_text = true;
                i += "{text}".len();
                continue;
            }
            if template[i..].starts_with("{target_language}") {
                has_target = true;
                i += "{target_language}".len();
                continue;
            }
            return Err("仅支持 {text} 和 {target_language} 占位符。请用 {{ 和 }} 表示字面花括号。".into());
        } else if bytes[i] == b'}' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'}' {
                i += 2;
                continue;
            }
            return Err("仅支持 {text} 和 {target_language} 占位符。请用 {{ 和 }} 表示字面花括号。".into());
        }
        i += 1;
    }
    if !has_text || !has_target {
        return Err("翻译提示词须包含 {text} 和 {target_language}。".into());
    }
    Ok(template.to_string())
}

pub fn render_prompt_template(template: &str, text: &str, target_language: &str) -> String {
    let mut out = String::with_capacity(template.len() + text.len() + target_language.len());
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                out.push('{');
                i += 2;
                continue;
            }
            if template[i..].starts_with("{text}") {
                out.push_str(text);
                i += "{text}".len();
                continue;
            }
            if template[i..].starts_with("{target_language}") {
                out.push_str(target_language);
                i += "{target_language}".len();
                continue;
            }
        } else if bytes[i] == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
            out.push('}');
            i += 2;
            continue;
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn normalize_prompt_template(template: Option<&str>) -> Result<Option<String>, String> {
    match template {
        None => Ok(None),
        Some(t) if t == DEFAULT_PROMPT_TEMPLATE => Ok(None),
        Some(t) => Ok(Some(validate_prompt_template(t)?)),
    }
}

pub fn build_instruction(
    source: &str,
    target_name: &str,
    template: Option<&str>,
    hints: &str,
    styled: bool,
) -> String {
    if let Some(tpl) = template {
        let mut rules = String::new();
        if styled {
            rules.push_str("下方的待译文字包含 XML 标签。");
            rules.push_str(STYLE_INSTRUCTIONS);
        }
        rules.push_str(hints);
        if rules.is_empty() {
            return render_prompt_template(tpl, source, target_name);
        }
        // Keep the static template prefix at token 0 and place dynamic XML/glossary/placeholder
        // hints immediately before `{text}` for KV Prefix Cache reuse.
        if let Some(pos) = find_text_placeholder(tpl) {
            if pos > 0 {
                let prefix = render_prompt_template(&tpl[..pos], source, target_name);
                let suffix = render_prompt_template(&tpl[pos..], source, target_name);
                return if prefix.ends_with("\n\n") {
                    format!("{prefix}{rules}\n\n{suffix}")
                } else if prefix.ends_with('\n') {
                    format!("{prefix}\n{rules}\n\n{suffix}")
                } else {
                    format!("{prefix}\n\n{rules}\n\n{suffix}")
                };
            }
        }
        let instruction = render_prompt_template(tpl, source, target_name);
        format!("{instruction}\n\n{rules}")
    } else if styled {
        format!("将下方带 XML 标签的文字翻译为{target_name}。{STYLE_INSTRUCTIONS}{hints}\n\n{source}")
    } else {
        format!("将以下文本翻译为{target_name}，只输出译文，无需额外解释。{hints}\n\n{source}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_effective_prompt_fits_max_length_custom_templates_with_tone() {
        // Custom template right at MAX_PROMPT_TEMPLATE_CHARS (3000) with escaped braces + placeholders
        let head = "Translate to {target_language} ({{keep}}): ";
        let tail = "\n\n{text}";
        let pad_len = MAX_PROMPT_TEMPLATE_CHARS - head.chars().count() - tail.chars().count();
        let max_valid = format!("{head}{}{tail}", "x".repeat(pad_len));
        assert_eq!(max_valid.chars().count(), MAX_PROMPT_TEMPLATE_CHARS);
        assert!(validate_prompt_template(&max_valid).is_ok());

        for tone in ["academic", "technical", "concise"] {
            let composed = compose_effective_prompt(Some(&max_valid), tone).unwrap();
            assert!(
                composed.chars().count() <= MAX_PROMPT_TEMPLATE_CHARS,
                "tone `{tone}` pushed template to {} chars",
                composed.chars().count()
            );
            assert!(
                validate_prompt_template(&composed).is_ok(),
                "tone `{tone}` produced invalid template"
            );
            assert!(composed.contains("{target_language}"));
            assert!(composed.contains("{text}"));
            assert!(composed.contains("{{keep}}"));
            assert!(composed.contains(TranslationTone::from_code(tone).guidance().unwrap()));
        }

        // Degenerate template made entirely of escaped braces + placeholders at max length
        // must still stay valid and <= MAX_PROMPT_TEMPLATE_CHARS.
        let fixed = "{target_language}{text}";
        let pairs = (MAX_PROMPT_TEMPLATE_CHARS - fixed.chars().count()) / 4;
        let brace_heavy = format!("{}{fixed}", "{{}}".repeat(pairs));
        assert!(validate_prompt_template(&brace_heavy).is_ok());
        let composed_braces = compose_effective_prompt(Some(&brace_heavy), "technical").unwrap();
        assert!(composed_braces.chars().count() <= MAX_PROMPT_TEMPLATE_CHARS);
        assert!(validate_prompt_template(&composed_braces).is_ok());
    }

    #[test]
    fn word_card_prompt_templates_strip_nul_bytes() {
        let tpl = build_word_card_prompt_template(Some("hello\0world {x}\0"));
        assert!(!tpl.contains('\0'));
        assert!(tpl.contains("helloworld {{x}}"));
        assert!(validate_prompt_template(&tpl).is_ok());

        let only_nul = build_word_card_prompt_template(Some("\0 \0"));
        assert_eq!(only_nul, WORD_PROMPT);

        let deep = build_word_deep_prompt_template(Some("n. 对齐\0释义"));
        assert!(!deep.contains('\0'));
        assert!(validate_prompt_template(&deep).is_ok());
    }

    #[test]
    fn static_prefix_precedes_dynamic_context_tm_and_glossary_hints() {
        let static_word_head = WORD_PROMPT.strip_suffix("\n\n{text}").unwrap();
        let wc_none = build_word_card_prompt_template(None);
        let wc_ctx_a = build_word_card_prompt_template(Some("Sentence A context."));
        let wc_ctx_b = build_word_card_prompt_template(Some("Sentence B context."));
        assert!(wc_none.starts_with(static_word_head));
        assert!(wc_ctx_a.starts_with(static_word_head));
        assert!(wc_ctx_b.starts_with(static_word_head));
        assert!(wc_ctx_a.ends_with("\n\n{text}"));

        let static_deep_head = WORD_DEEP_PROMPT.strip_suffix("\n\n{text}").unwrap();
        let deep_a = build_word_deep_prompt_template(Some("hint A"));
        let deep_b = build_word_deep_prompt_template(Some("hint B"));
        assert!(deep_a.starts_with(static_deep_head));
        assert!(deep_b.starts_with(static_deep_head));

        let static_default_head = DEFAULT_PROMPT_TEMPLATE.strip_suffix("\n\n{text}").unwrap();
        let tm_a = compose_prompt_with_tm_hints(None, "参考翻译记忆：\n1. A -> 甲").unwrap();
        let tm_b = compose_prompt_with_tm_hints(None, "参考翻译记忆：\n1. B -> 乙").unwrap();
        assert!(tm_a.starts_with(static_default_head));
        assert!(tm_b.starts_with(static_default_head));
        assert!(tm_a.ends_with("\n\n{text}"));

        // Custom template + dynamic glossary hints keeps static prefix at token 0
        let custom = "请专业翻译以下内容为{target_language}：\n\n{text}";
        let inst_a = build_instruction("Hello ⟦BFTL1⟧", "简体中文", Some(custom), "⟦BFTL1⟧=Rust", false);
        let inst_b = build_instruction("World ⟦BFTL1⟧", "简体中文", Some(custom), "⟦BFTL1⟧=Go", false);
        let expected_prefix = "请专业翻译以下内容为简体中文：\n\n";
        assert!(inst_a.starts_with(expected_prefix));
        assert!(inst_b.starts_with(expected_prefix));
        assert!(inst_a.find("⟦BFTL1⟧=Rust").unwrap() > expected_prefix.len() - 1);
        assert!(inst_a.ends_with("Hello ⟦BFTL1⟧"));
    }
}
