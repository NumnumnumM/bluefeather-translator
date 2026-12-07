"""Local translation using the llama.cpp HTTP server."""

from __future__ import annotations

from collections import deque
from functools import partial
import html
import http.client
import io
import json
import re
import select
import ssl
import time
from urllib.parse import urlsplit

from document_layout import split_passage, translation_ranges
from glossary import protect_literals
from rich_text import INLINE_STYLES, RichText, StyleSpan, as_rich_text
from translation_prompt import DEFAULT_PROMPT_TEMPLATE, validate_prompt_template


TARGET_LANGUAGES = {
    "auto": "自动（中英互译）",
    "zh": "简体中文",
    "en": "英语",
    "ja": "日语",
    "ko": "韩语",
    "fr": "法语",
    "de": "德语",
    "es": "西班牙语",
    "ru": "俄语",
    "zh-Hant": "繁体中文",
    "yue": "粤语",
    "ar": "阿拉伯语",
    "bn": "孟加拉语",
    "bo": "藏语",
    "cs": "捷克语",
    "fa": "波斯语",
    "gu": "古吉拉特语",
    "he": "希伯来语",
    "hi": "印地语",
    "id": "印尼语",
    "it": "意大利语",
    "kk": "哈萨克语",
    "km": "高棉语",
    "mn": "蒙古语",
    "mr": "马拉地语",
    "ms": "马来语",
    "my": "缅甸语",
    "nl": "荷兰语",
    "pl": "波兰语",
    "pt": "葡萄牙语",
    "ta": "泰米尔语",
    "te": "泰卢固语",
    "th": "泰语",
    "tl": "菲律宾语",
    "tr": "土耳其语",
    "ug": "维吾尔语",
    "uk": "乌克兰语",
    "ur": "乌尔都语",
    "vi": "越南语",
}

MAX_SOURCE_CHARS = 4000
MAX_DOCUMENT_CHARS = 50_000
MAX_PROMPT_TOKENS = 1500
MAX_RESPONSE_BYTES = 1024 * 1024
MAX_STYLE_SPANS = 24

# The official one-turn template is BOS, User, the instruction, Assistant.
# https://huggingface.co/tencent/Hy-MT2-1.8B/blob/main/chat_template.jinja
# https://huggingface.co/tencent/Hy-MT2-1.8B/blob/main/tokenizer_config.json
BEGIN_SENTENCE = 120000
USER_ROLE = 120006
ASSISTANT_ROLE = 120007
TURN_END_MARKERS = (
    "<｜hy_place▁holder▁no▁2｜>",
    "<｜hy_end▁of▁sentence｜>",
    "<｜hy_EOT｜>",
    "<｜hy_User｜>",
    "<｜hy_Assistant｜>",
)
_TEMPLATE_BOUNDARY = "HYMT-TRANSLATION-PLACEHOLDER-8f31ca64b902"
_STYLE_INSTRUCTIONS = (
    "每对标签必须原样保留且只出现一次，并继续包裹对应的译文。"
    "仅翻译可见文字，不得新增、删除、改写或转义标签。"
    "标签两侧要保留目标语言应有的空格和标点，使去掉标签后的句子仍然通顺。"
    "只输出带标签的译文。"
)

HAN = re.compile(r"[\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\U00020000-\U000323af]")
KANA_OR_HANGUL = re.compile(r"[\u3041-\u30fa\uff66-\uff9f\u1100-\u11ff\u3131-\u318e\uac00-\ud7a3]")
STYLE_MARKER = re.compile(r"<(/?)mtf([1-9][0-9]?)>")
STYLE_NAME = re.compile(r"\bmtf[0-9]+\b", re.IGNORECASE)
OTHER_TAG = re.compile(r"</?[A-Za-z][^<>]*>")
MARKUP_FENCE = re.compile(r"```(?:xml|html)?[ \t]*\r?\n(.*)\r?\n```", re.IGNORECASE | re.DOTALL)
SPACELESS_LANGUAGES = frozenset({"zh", "zh-Hant", "yue", "ja", "th", "km", "my", "bo"})


class TranslationError(RuntimeError):
    """A translation failure with a message suitable for the UI."""


class TranslationCancelled(TranslationError):
    """The user cancelled the active translation."""


class _TranslationContentError(TranslationError):
    """An unusable generation."""


class _TranslationLimitError(TranslationError):
    """The input or generated output exceeds the per-request budget."""


def _check_cancelled(cancelled):
    if cancelled is not None and cancelled():
        raise TranslationCancelled("已取消翻译。")


def resolve_target(text: str, target: str = "auto") -> str:
    if target not in TARGET_LANGUAGES:
        raise TranslationError("请选择支持的目标语言。")
    if target != "auto":
        return target

    # Common Chinese/English selections work without language detection.
    # Kana and Hangul distinguish most Japanese and Korean sentences containing Han.
    han_count = len(HAN.findall(text))
    letter_count = sum(character.isalpha() for character in text)
    if han_count and han_count * 2 >= letter_count and not KANA_OR_HANGUL.search(text):
        return "en"
    return "zh"


def resolve_document_target(text: str, target: str = "auto") -> str:
    if target != "auto":
        return resolve_target(text, target)
    prose = "\n".join(text[start:end] for start, end in translation_ranges(text))
    return resolve_target(prose or text)


def _prompt_template(template: str | None) -> str | None:
    if template is None or template == DEFAULT_PROMPT_TEMPLATE:
        return None
    try:
        return validate_prompt_template(template)
    except ValueError as error:
        raise TranslationError(str(error)) from error


def _instruction(source: str, target_name: str, template: str | None, *, hints="", styled=False) -> str:
    if template is not None:
        rules = (f"下方的待译文字包含 XML 标签。{_STYLE_INSTRUCTIONS}" if styled else "") + hints
        instruction = template.format(text=source, target_language=target_name)
        return f"{rules}\n\n{instruction}" if rules else instruction
    if styled:
        return f"将下方带 XML 标签的文字翻译为{target_name}。{_STYLE_INSTRUCTIONS}{hints}\n\n{source}"
    return f"将以下文本翻译为{target_name}，只输出译文，无需额外解释。{hints}\n\n{source}"


class TranslationBackend:
    """Share the document, prompt, and inline-formatting pipeline across engines."""

    def translate(self, text: str, target: str = "auto", *, prompt_template: str | None = None) -> str:
        return self._translate_plain(text, target, template=_prompt_template(prompt_template))

    def _translate_plain(self, text, target, *, template=None, hints="", cancelled=None, on_partial=None):
        source = _validated_source(text)
        target_name = TARGET_LANGUAGES[resolve_target(source, target)]
        instruction = _instruction(source, target_name, template, hints=hints)
        if on_partial is not None:
            return self._complete_streamed_instruction(
                instruction, temperature=0.0 if hints else 0.7, cancelled=cancelled, on_partial=on_partial,
            )
        return self._complete_instruction(instruction, temperature=0.0 if hints else 0.7, cancelled=cancelled)

    def translate_rich(
        self, content: RichText, target: str = "auto", *,
        glossary=None, cancelled=None, prompt_template: str | None = None, on_partial=None,
    ) -> RichText:
        template = _prompt_template(prompt_template)
        content = content.strip()
        target = resolve_target(content.text, target)
        if glossary is None:
            return self._translate_rich_chunk(content, target, template=template, cancelled=cancelled, on_partial=on_partial)

        protected = protect_literals(content, glossary, target, include_translations=True)
        if not protected.active:
            return self._translate_rich_chunk(content, target, template=template, cancelled=cancelled, on_partial=on_partial)
        if not protected.has_prose:
            return protected.restore(protected.content)
        try:
            translated = self._translate_rich_chunk(
                protected.content, target, template=template, hints=protected.hint, cancelled=cancelled,
            )
        except _TranslationContentError:
            pass
        else:
            restored = protected.restore(translated)
            if restored is not None:
                return restored
        return protected.translate_fallback(
            lambda piece: self._translate_rich_chunk(piece, target, template=template, cancelled=cancelled)
        )

    def translate_incrementally(
        self, content, target="auto", *,
        on_progress=None, cancelled=None, glossary=None, prompt_template: str | None = None,
        on_partial=None, on_segment=None,
    ):
        """Translate prose pieces and report the cumulative document as they finish."""
        _check_cancelled(cancelled)
        content = as_rich_text(content)
        text = content.text
        if not text.strip():
            raise TranslationError("请先选中要翻译的文字。")
        if len(text) > MAX_DOCUMENT_CHARS:
            raise TranslationError(f"一次最多翻译 {MAX_DOCUMENT_CHARS:,} 个字符，请缩短选区。")

        pending = deque(translation_ranges(text))
        if not pending:
            return content
        if target == "auto":
            target = resolve_target("\n".join(text[start:end] for start, end in pending))
        else:
            target = resolve_target(text, target)
        total = len(pending)
        completed = offset = cursor = 0
        fragments, spans = [], []

        def append(piece):
            nonlocal offset
            fragments.append(piece.text)
            spans.extend(StyleSpan(s.start + offset, s.end + offset, s.styles) for s in piece.spans)
            offset += len(piece.text)

        def snapshot():
            return RichText("".join(fragments), tuple(spans))

        while pending:
            _check_cancelled(cancelled)
            start, end = pending.popleft()

            def partial_piece(piece):
                _check_cancelled(cancelled)
                # A partial always replaces the current document. Retries and
                # budget-driven splits therefore cannot duplicate visible text.
                prefix = snapshot()
                gap = content.slice(cursor, start) if cursor < start else RichText("")
                if not gap.text and fragments and _split_needs_space(fragments[-1], piece.text, target):
                    gap = RichText(" ")
                leading = prefix.text + gap.text
                styles = (*prefix.spans,
                          *(StyleSpan(s.start + len(prefix.text), s.end + len(prefix.text), s.styles) for s in gap.spans),
                          *(StyleSpan(s.start + len(leading), s.end + len(leading), s.styles) for s in piece.spans))
                on_partial(RichText(leading + piece.text, styles))

            try:
                partial_options = {"on_partial": partial_piece} if on_partial is not None else {}
                translated = self.translate_rich(
                    content.slice(start, end), target, glossary=glossary, cancelled=cancelled,
                    prompt_template=prompt_template, **partial_options,
                )
            except _TranslationLimitError:
                divided = split_passage(text, start, end)
                if not divided:
                    raise
                pending.extendleft(reversed(divided))
                total += 1
                if on_partial is not None:
                    on_partial(snapshot())
                continue

            _check_cancelled(cancelled)
            if cursor < start:
                append(content.slice(cursor, start))
            elif fragments and _split_needs_space(fragments[-1], translated.text, target):
                append(RichText(" "))
            append(translated)
            cursor = end
            completed += 1
            if on_segment is not None:
                on_segment(content.slice(start, end), translated)
            if not pending and cursor < len(text):
                append(content.slice(cursor, len(text)))
            if on_progress and total > 1:
                on_progress(snapshot(), completed, total)
        _check_cancelled(cancelled)
        return snapshot()

    def _translate_rich_chunk(self, content, target, *, template=None, hints="", cancelled=None, on_partial=None):
        source = _validated_source(content.text)
        if not content.spans:
            emit = (lambda text: on_partial(RichText(text))) if on_partial is not None else None
            return RichText(self._translate_plain(
                source, target, template=template, hints=hints, cancelled=cancelled, on_partial=emit,
            ))
        shared = _shared_styles(content)
        extras = tuple(
            StyleSpan(span.start, span.end, span.styles - shared)
            for span in content.spans
            if span.styles - shared and source[span.start:span.end].strip()
        )
        if extras and len(extras) <= MAX_STYLE_SPANS and not STYLE_NAME.search(source):
            fragment = _marked_source(source, extras)
            instruction = _instruction(fragment, TARGET_LANGUAGES[target], template, hints=hints, styled=True)
            try:
                marked = self._complete_instruction(instruction, temperature=0.0, cancelled=cancelled)
            except _TranslationContentError:
                pass
            else:
                parsed = _parse_marked(marked, source, extras, target)
                if parsed is not None:
                    return _apply_shared_styles(parsed, shared)
        # Uniform styling has no alignment ambiguity, even after a plain retry.
        emit = (lambda text: on_partial(_apply_shared_styles(RichText(text), shared))) if on_partial is not None else None
        translated = self._translate_plain(
            source, target, template=template, hints=hints, cancelled=cancelled, on_partial=emit,
        )
        return _apply_shared_styles(RichText(translated), shared)

    def _complete_instruction(self, instruction: str, *, temperature: float, cancelled=None) -> str:
        raise NotImplementedError

    def _complete_streamed_instruction(self, instruction, *, temperature, cancelled, on_partial):
        # Engines supplied by callers can retain the original completion API.
        return self._complete_instruction(instruction, temperature=temperature, cancelled=cancelled)


class LlamaCppBackend(TranslationBackend):
    def __init__(
        self, base_url: str, timeout: float = 120, *,
        api_key: str | None = None, bundled_hy_mt18: bool = False,
    ):
        try:
            endpoint = urlsplit(base_url)
            self.port = endpoint.port or 80
        except ValueError as error:
            raise TranslationError("本地模型服务地址无效。") from error
        if (
            endpoint.scheme != "http"
            or endpoint.hostname not in {"127.0.0.1", "::1", "localhost"}
            or endpoint.path not in {"", "/"}
            or endpoint.username is not None
            or endpoint.query
            or endpoint.fragment
        ):
            raise TranslationError("本地模型服务地址无效。")

        self.host = endpoint.hostname
        self.timeout = timeout
        self.headers = {"Content-Type": "application/json"}
        self._chat_tokens = ((BEGIN_SENTENCE, USER_ROLE), (ASSISTANT_ROLE,)) if bundled_hy_mt18 else None
        self._stop_markers = TURN_END_MARKERS if bundled_hy_mt18 else ()
        if api_key:
            self.headers["Authorization"] = f"Bearer {api_key}"

    def _tokenize(self, content, *, parse_special, cancelled):
        if not content:
            return []
        tokenized = self._post(
            "/tokenize",
            {"content": content, "add_special": False, "parse_special": parse_special},
            cancelled=cancelled,
        )
        tokens = tokenized.get("tokens")
        if not isinstance(tokens, list) or not all(type(token) is int and token >= 0 for token in tokens):
            raise TranslationError("本地模型返回了无效的分词结果。请重新启动软件。")
        return tokens

    def _chat_wrapper(self, cancelled):
        if self._chat_tokens is None:
            # Apply the embedded template to a trusted marker. Never send a copied selection
            # to a tokenizer that interprets literal role markers as control tokens.
            try:
                rendered = self._post("/apply-template", {
                    "messages": [{"role": "user", "content": _TEMPLATE_BOUNDARY}],
                    "chat_template_kwargs": {"enable_thinking": False},
                }, cancelled=cancelled).get("prompt")
            except TranslationCancelled:
                raise
            except TranslationError as error:
                raise TranslationError(f"无法应用此模型的对话模板。{error}") from error
            if not isinstance(rendered, str) or rendered.count(_TEMPLATE_BOUNDARY) != 1:
                raise TranslationError("此模型的对话模板无法封装一轮翻译。请选择兼容的对话 GGUF 模型。")
            before, after = rendered.split(_TEMPLATE_BOUNDARY)
            prefix = self._tokenize(before, parse_special=True, cancelled=cancelled)
            suffix = self._tokenize(after, parse_special=True, cancelled=cancelled)
            if len(prefix) + len(suffix) >= MAX_PROMPT_TOKENS:
                raise TranslationError("模型内置的对话模板超出单次翻译长度。")
            self._chat_tokens = tuple(prefix), tuple(suffix)
        return self._chat_tokens

    def _complete_streamed_instruction(self, instruction, *, temperature, cancelled, on_partial):
        return self._complete_instruction(
            instruction, temperature=temperature, cancelled=cancelled, on_partial=on_partial,
        )

    def _complete_instruction(self, instruction: str, *, temperature: float, cancelled=None, on_partial=None) -> str:
        prefix, suffix = self._chat_wrapper(cancelled)
        tokens = self._tokenize(instruction, parse_special=False, cancelled=cancelled)
        if not tokens:
            raise TranslationError("本地模型返回了空的提示词分词结果。")
        if len(prefix) + len(tokens) + len(suffix) > MAX_PROMPT_TOKENS:
            raise _TranslationLimitError("超出单次翻译长度，请缩短选区或翻译提示词后再试。")

        # The copied text stays plain text. Only the trusted wrapper adds role tokens.
        completion = self._post(
            "/completion",
            {
                "prompt": [*prefix, *tokens, *suffix],
                "n_predict": min(2048, len(tokens) * 2 + 128),
                "temperature": temperature,
                "top_k": 20,
                "top_p": 0.6,
                "min_p": 0.0,
                "repeat_penalty": 1.05,
                "stop": self._stop_markers,
                "stream": cancelled is not None or on_partial is not None,
            },
            cancelled=cancelled, **({"on_partial": on_partial} if on_partial is not None else {}),
        )
        if completion.get("truncated") or completion.get("stop_type") == "limit":
            raise _TranslationLimitError("译文超出单次长度，请缩短选区后再试。")
        return _translation_text(completion.get("content"))

    def _post(self, path: str, payload: dict, *, cancelled=None, on_partial=None) -> dict:
        # HTTPConnection sends directly to the loopback host, ignoring proxy settings.
        _check_cancelled(cancelled)
        connection = http.client.HTTPConnection(self.host, self.port, timeout=self.timeout)
        if cancelled is not None:
            connection.response_class = partial(_CancellableResponse, cancelled=cancelled)
        try:
            connection.request(
                "POST", path, json.dumps(payload).encode("ascii"), self.headers
            )
            with connection.getresponse() as response:
                _check_cancelled(cancelled)
                if response.status == 503:
                    raise TranslationError("本地模型正在加载或忙碌，请稍后再试。")
                if response.status in (401, 403):
                    raise TranslationError("本地模型服务验证失败。请重新启动软件。")
                if response.status != 200:
                    raise TranslationError(f"本地模型请求失败（HTTP {response.status}）。请重试。")
                if payload.get("stream"):
                    return _read_completion_stream(response, cancelled, on_partial)
                raw_response = response.read(MAX_RESPONSE_BYTES + 1)
        except TimeoutError as error:
            _check_cancelled(cancelled)
            raise TranslationError("翻译超时，请选择较短的文字后重试。") from error
        except (OSError, http.client.HTTPException) as error:
            _check_cancelled(cancelled)
            raise TranslationError("无法连接到本地模型服务。请重新启动软件。") from error
        finally:
            connection.close()

        _check_cancelled(cancelled)
        if len(raw_response) > MAX_RESPONSE_BYTES:
            raise TranslationError("本地模型响应过长，请选择较短的文字后重试。")
        return _json_response(raw_response)


class _CancellableReader(io.RawIOBase):
    """Poll before reading so cancellation works even while Windows recv would block."""

    def __init__(self, sock, cancelled, deadline=None):
        super().__init__()
        self.sock = sock
        self.raw = sock.makefile("rb", buffering=0)
        self.cancelled = cancelled
        self.deadline = deadline

    def makefile(self, _mode):
        return io.BufferedReader(self)

    def readable(self):
        return True

    def readinto(self, buffer):
        deadline = time.monotonic() + self.sock.gettimeout()
        if self.deadline is not None:
            deadline = min(deadline, self.deadline)
        if isinstance(self.sock, ssl.SSLSocket):
            return self._read_tls(buffer, deadline)
        while True:
            _check_cancelled(self.cancelled)
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError
            ready, _, _ = select.select((self.sock,), (), (), min(remaining, 0.05))
            if ready:
                return self.raw.readinto(buffer)

    def _read_tls(self, buffer, deadline):
        # TLS can already have plaintext buffered, or need more transport data
        # after select reports readability. Read without blocking between checks.
        timeout = self.sock.gettimeout()
        self.sock.setblocking(False)
        try:
            while True:
                _check_cancelled(self.cancelled)
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError
                try:
                    received = self.raw.readinto(buffer)
                    if received is not None:
                        return received
                except ssl.SSLWantReadError:
                    pass
                except ssl.SSLWantWriteError:
                    select.select((), (self.sock,), (), min(remaining, 0.05))
                    continue
                select.select((self.sock,), (), (), min(remaining, 0.05))
        finally:
            self.sock.settimeout(timeout)

    def close(self):
        if not self.closed:
            self.raw.close()
            super().close()


class _CancellableResponse(http.client.HTTPResponse):
    def __init__(self, sock, *args, cancelled, deadline=None, **kwargs):
        super().__init__(_CancellableReader(sock, cancelled, deadline), *args, **kwargs)


def _json_response(raw_response):
    try:
        data = json.loads(raw_response)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise TranslationError("本地模型返回了无效的响应。请重试。") from error
    if not isinstance(data, dict):
        raise TranslationError("本地模型返回了无效的响应。请重试。")
    return data


def _read_completion_stream(response, cancelled, on_partial=None):
    parts = []
    emit = _PartialText(on_partial)
    remaining = MAX_RESPONSE_BYTES
    while line := response.readline(remaining + 1):
        _check_cancelled(cancelled)
        remaining -= len(line)
        if remaining < 0:
            raise TranslationError("本地模型响应过长，请选择较短的文字后重试。")
        if not line.startswith(b"data:"):
            continue
        event = _json_response(line[5:].strip())
        content = event.get("content", "")
        if "error" in event or not isinstance(content, str):
            raise TranslationError("本地模型返回了无效的响应。请重试。")
        parts.append(content)
        if content:
            emit("".join(parts))
        if event.get("stop") is True:
            emit("".join(parts), final=True)
            return {**event, "content": "".join(parts)}
    _check_cancelled(cancelled)
    raise TranslationError("本地模型未完整返回译文，请重试。")


class _PartialText:
    """Throttle visible updates while retaining the latest generated text."""

    def __init__(self, callback):
        self.callback = callback
        self.last_update = 0.0
        self.previous = None

    def __call__(self, text, *, final=False):
        text = _visible_partial(text)
        if not text:
            return
        if final:
            text = text.rstrip()
        now = time.monotonic()
        if self.callback is not None and text != self.previous and (final or now - self.last_update >= 0.05):
            self.callback(text)
            self.previous = text
            self.last_update = now


def _visible_partial(text):
    """Apply the ordinary response wrappers without exposing unfinished tags."""
    text = text.lstrip()
    if "<think>".startswith(text):
        return ""
    if text.startswith("<think>"):
        _, closed, text = text.partition("</think>")
        if not closed:
            return ""
        text = text.lstrip()
    if "<answer>".startswith(text):
        return ""
    if text.startswith("<answer>"):
        text = text[len("<answer>"):]
        closing = "</answer>"
        for length in range(len(closing), 0, -1):
            if text.endswith(closing[:length]):
                text = text[:-length]
                break
    try:
        text.encode("utf-8")
    except UnicodeEncodeError:
        raise TranslationError("模型返回了无法读取的译文。") from None
    return text


def _validated_source(text: str) -> str:
    source = text.strip()
    if not source:
        raise TranslationError("请先选中要翻译的文字。")
    if len(source) > MAX_SOURCE_CHARS:
        raise _TranslationLimitError(f"单段最多翻译 {MAX_SOURCE_CHARS} 个字符，请缩短选区。")
    return source


def _shared_styles(content: RichText) -> frozenset[str]:
    shared = INLINE_STYLES
    end = 0
    for span in content.spans:
        if content.text[end:span.start].strip():
            return frozenset()
        if content.text[span.start:span.end].strip():
            shared = shared.intersection(span.styles)
        if not shared:
            return shared
        end = span.end
    return frozenset() if content.text[end:].strip() else shared


def _apply_shared_styles(content: RichText, styles: frozenset[str]) -> RichText:
    if styles:
        return RichText(content.text, (*content.spans, StyleSpan(0, len(content.text), styles)))
    return content


def _marked_source(source: str, spans: tuple[StyleSpan, ...]) -> str:
    parts = []
    end = 0
    for index, span in enumerate(spans, start=1):
        parts.append(html.escape(source[end:span.start], quote=False))
        value = html.escape(source[span.start:span.end], quote=False)
        parts.append(f"<mtf{index}>{value}</mtf{index}>")
        end = span.end
    parts.append(html.escape(source[end:], quote=False))
    return "".join(parts)


def _parse_marked(
    marked: str, source: str, spans: tuple[StyleSpan, ...], target: str,
) -> RichText | None:
    if marked.startswith("```") and not source.startswith("```"):
        fence = MARKUP_FENCE.fullmatch(marked)
        if fence is None:
            return None
        marked = fence.group(1)
    parts = []
    seen = set()
    opened = None
    start = 0
    for marker in STYLE_MARKER.finditer(marked):
        closing, index = marker.groups()
        index = int(index) - 1
        if index >= len(spans):
            return None
        value = marked[start:marker.start()]
        if closing:
            if opened != index or not value.strip():
                return None
            parts.append((value, spans[index]))
            seen.add(index)
            opened = None
        else:
            if opened is not None or index in seen:
                return None
            parts.append((value, None))
            opened = index
        start = marker.end()
    if opened is not None or len(seen) != len(spans):
        return None
    parts.append((marked[start:], None))

    output = []
    styles = []
    previous_span = None
    length = 0
    for value, span in parts:
        if OTHER_TAG.search(value):
            return None
        value = html.unescape(value)
        if STYLE_NAME.search(value):
            return None
        if not value:
            continue
        if span and not value.strip():
            return None
        if output and _needs_space(output[-1][-1], value[0], source, previous_span, span, target):
            output.append(" ")
            length += 1
        output.append(value)
        if span:
            styles.append(StyleSpan(length, length + len(value), span.styles))
        length += len(value)
        previous_span = span
    result = RichText("".join(output), tuple(styles)).strip()
    return result if result.text else None


def _word_character(character: str) -> bool:
    return character.isalnum() and not (HAN.match(character) or KANA_OR_HANGUL.match(character))


def _split_needs_space(left, right, target):
    if not left or not right or target in SPACELESS_LANGUAGES:
        return False
    return (left[-1].isalnum() or left[-1] in '.!?;:)]”’') and (right[0].isalnum() or right[0] in '([“‘')


def _needs_space(
    left: str, right: str, source: str, previous: StyleSpan | None, current: StyleSpan | None,
    target: str,
) -> bool:
    # A generated tag can replace the space between otherwise separate words.
    if target in SPACELESS_LANGUAGES or not (_word_character(left) and _word_character(right)):
        return False
    boundaries = (previous.end if previous else 0, current.start if current else 0)
    return not any(
        0 < i < len(source) and _word_character(source[i - 1]) and _word_character(source[i])
        for i in boundaries
    )


def _translation_text(content: object) -> str:
    if not isinstance(content, str):
        raise _TranslationContentError("本地模型返回了无效的译文。请重试。")
    translation = content.strip()
    if translation.startswith("<think>"):
        _, _, translation = translation.partition("</think>")
        translation = translation.strip()
    if translation.startswith("<answer>") and translation.endswith("</answer>"):
        translation = translation[len("<answer>") : -len("</answer>")].strip()
    if not translation:
        raise _TranslationContentError("模型未生成译文，请重新选择文字后再试。")
    return translation
