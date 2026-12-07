//! Prompt template validation and instruction construction.

pub const DEFAULT_PROMPT_TEMPLATE: &str =
    "将以下文本翻译为{target_language}，只输出译文，无需额外解释。\n\n{text}";
pub const MAX_PROMPT_TEMPLATE_CHARS: usize = 3000;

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
