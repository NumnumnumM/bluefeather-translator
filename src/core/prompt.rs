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

/// Compose an effective prompt template combining an optional custom template and
/// the selected tone preset. Returns `custom` unchanged when `tone == "standard"`
/// so existing v2.0.0 translation caches stay 100% warm.
pub fn compose_effective_prompt(custom_template: Option<&str>, tone: &str) -> Option<String> {
    let parsed = TranslationTone::from_code(tone);
    match parsed.guidance() {
        None => custom_template.map(str::to_string),
        Some(guide) => {
            let base = custom_template.unwrap_or(DEFAULT_PROMPT_TEMPLATE);
            Some(format!("{guide}\n{base}"))
        }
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

pub const WORD_PROMPT: &str = "请用{target_language}解释下面这个词。分项给出词性、常见释义、两个简短例句及对应翻译。\
如有多种常见含义请区分。无法确定的内容请注明。仅输出词卡正文。\n\n{text}";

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
        let instruction = render_prompt_template(tpl, source, target_name);
        if rules.is_empty() {
            instruction
        } else {
            format!("{rules}\n\n{instruction}")
        }
    } else if styled {
        format!("将下方带 XML 标签的文字翻译为{target_name}。{STYLE_INSTRUCTIONS}{hints}\n\n{source}")
    } else {
        format!("将以下文本翻译为{target_name}，只输出译文，无需额外解释。{hints}\n\n{source}")
    }
}
