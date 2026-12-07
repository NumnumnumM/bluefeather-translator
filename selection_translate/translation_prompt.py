"""Validate the two editable placeholders used in a translation instruction."""

import re


DEFAULT_PROMPT_TEMPLATE = "将以下文本翻译为{target_language}，只输出译文，无需额外解释。\n\n{text}"
MAX_PROMPT_TEMPLATE_CHARS = 3000

_TEMPLATE_TOKEN = re.compile(r"\{\{|\}\}|\{(text|target_language)\}|[{}]")


def validate_prompt_template(template: str) -> str:
    """Require exact named placeholders and escaped literal braces."""
    if not isinstance(template, str) or not template.strip() or "\0" in template:
        raise ValueError("请输入有效的翻译提示词。")
    if len(template) > MAX_PROMPT_TEMPLATE_CHARS:
        raise ValueError(f"翻译提示词最多 {MAX_PROMPT_TEMPLATE_CHARS} 个字符。")
    fields = set()
    for token in _TEMPLATE_TOKEN.finditer(template):
        if token[1]:
            fields.add(token[1])
        elif len(token[0]) == 1:
            raise ValueError("仅支持 {text} 和 {target_language} 占位符。请用 {{ 和 }} 表示字面花括号。")
    if fields != {"text", "target_language"}:
        raise ValueError("翻译提示词须包含 {text} 和 {target_language}。")
    return template
