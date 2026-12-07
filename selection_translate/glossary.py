"""Local translation terminology and literal preservation."""

from __future__ import annotations

import json
import os
import re
from dataclasses import asdict, dataclass
from pathlib import Path
from tempfile import NamedTemporaryFile

from rich_text import RichText, StyleSpan, as_rich_text


MAX_ENTRIES = 300
MAX_TERM_LENGTH = 160
MAX_PROMPT_TERMS = 12

_CJK = re.compile(r"[\u3041-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\U00020000-\U000323af]")
_CJK_OPENING = "（「『【《〈“‘"
_CJK_CLOSING = "，。！？；：、）」』】》〉”’"
_INLINE_CODE = re.compile(r"(?<!`)(?P<ticks>`+)(?!`)[^\r\n]+?(?<!`)(?P=ticks)(?!`)")
_SHELL_COMMAND = re.compile(
    r"^[ \t]*\$[ \t]+[A-Za-z][A-Za-z0-9_.-]*(?:[ \t]+[^\r\n]+)?", re.MULTILINE,
)
_CLI_OPERAND = (
    r"[ \t]+(?!(?:and|as|before|first|for|if|in|is|or|then|to|with)\b)"
    r"[A-Za-z0-9][A-Za-z0-9_./:@-]*"
)
_COMMAND = re.compile(
    r"(?<![A-Za-z0-9_.-])(?:"
    rf"git[ \t]+(?:(?:checkout|clone|merge|switch)(?:{_CLI_OPERAND})?"
    r"|add|branch|commit|diff|fetch|log|pull|push|rebase|reset|status)"
    rf"|(?:pip3?|uv pip)[ \t]+(?:(?:install|uninstall|show)(?:{_CLI_OPERAND})?|list|freeze)"
    rf"|npm[ \t]+(?:(?:install|run|uninstall)(?:{_CLI_OPERAND})?|test|update)"
    rf"|docker[ \t]+(?:(?:exec|logs|pull|run|stop)(?:{_CLI_OPERAND})?|build|compose|images|ps)"
    r"|python(?:3(?:\.\d+)?)?[ \t]+-m[ \t]+[A-Za-z_][A-Za-z0-9_.]*"
    r")(?![A-Za-z0-9_-]|\.[A-Za-z0-9])"
)
_TOKEN = re.compile(
    r"(?<![A-Za-z0-9_.-])(?:"
    r"https?://[^\s<>\x22`，。！？；：、）】]+"
    r"|(?:[A-Za-z]:[\\/]|\.{1,2}[\\/])(?:[A-Za-z0-9_.-]+[\\/])*[A-Za-z0-9_-][A-Za-z0-9_.-]*"
    r"|(?:[A-Za-z0-9_.-]+[\\/])*[A-Za-z0-9_-][A-Za-z0-9_.-]*\."
    r"(?:bat|cfg|cmd|conf|cpp|cs|css|csv|dll|docx?|exe|gguf|go|h|hpp|html?|ini|java|js|jsonl?|jsx"
    r"|lock|log|md|mjs|onnx|pdf|php|png|ps1|py|rb|rs|rst|safetensors|sh|sql|svg|toml|ts|tsx|txt"
    r"|whl|xlsx?|xml|ya?ml|zip)"
    r"(?![A-Za-z0-9_-]|\.[A-Za-z0-9])"
    r"|[A-Za-z][A-Za-z0-9]*_[A-Za-z0-9_]+(?![A-Za-z0-9_])"
    r"|--[A-Za-z][A-Za-z0-9_-]*(?:=[A-Za-z0-9_.:/\\-]+)?"
    r")",
    re.IGNORECASE,
)


@dataclass(frozen=True, slots=True)
class GlossaryEntry:
    source: str
    translation: str = ""
    target: str = ""


@dataclass(frozen=True, slots=True)
class Glossary:
    entries: tuple[GlossaryEntry, ...] = ()
    protect_literals: bool = True


def _settings_path(path):
    if path is not None:
        return Path(path)
    local = os.getenv("LOCALAPPDATA")
    directory = Path(local) if local else Path.home() / "AppData" / "Local"
    return directory / "HyMT-Translate" / "glossary.json"


def _field(value, limit=MAX_TERM_LENGTH):
    if not isinstance(value, str):
        return None
    value = value.strip()
    if len(value) > limit or any(ord(character) < 32 for character in value):
        return None
    return value


def load_glossary(path=None):
    """Load usable entries and defaults even if the local file is damaged."""
    try:
        values = json.loads(_settings_path(path).read_text(encoding="utf-8"))
    except (OSError, ValueError, RecursionError):
        return Glossary()
    if not isinstance(values, dict):
        return Glossary()
    entries, seen = [], set()
    raw = values.get("entries")
    for value in raw[:MAX_ENTRIES] if isinstance(raw, list) else ():
        if not isinstance(value, dict):
            continue
        source = _field(value.get("source"))
        translation = _field(value.get("translation", ""))
        target = _field(value.get("target", ""), 16)
        if not source or translation is None or target is None:
            continue
        key = (source.casefold(), target)
        if key not in seen:
            entries.append(GlossaryEntry(source, translation, target))
            seen.add(key)
    enabled = values.get("protect_literals")
    return Glossary(tuple(entries), enabled if type(enabled) is bool else True)


def save_glossary(glossary, path=None):
    """Atomically replace the local glossary after a complete write."""
    destination = _settings_path(path)
    destination.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with NamedTemporaryFile(
            mode="w", encoding="utf-8", newline="\n", dir=destination.parent,
            prefix=f".{destination.stem}-", suffix=".tmp", delete=False,
        ) as stream:
            temporary = Path(stream.name)
            json.dump(asdict(glossary), stream, ensure_ascii=False, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, destination)
    finally:
        if temporary is not None:
            try:
                temporary.unlink(missing_ok=True)
            except OSError:
                pass


def _matches(text, term):
    escaped = re.escape(term)
    # Treat ASCII tokens as whole words while allowing adjacent CJK text.
    if term[0].isascii() and (term[0].isalnum() or term[0] == "_"):
        escaped = r"(?<![A-Za-z0-9_])" + escaped
    if term[-1].isascii() and (term[-1].isalnum() or term[-1] == "_"):
        escaped += r"(?![A-Za-z0-9_])"
    return re.finditer(escaped, text, re.IGNORECASE)


def _active_entries(glossary, target):
    if glossary is None:
        return ()
    chosen = {}
    for entry in glossary.entries:
        key = entry.source.casefold()
        if entry.target == target or (not entry.target and key not in chosen):
            chosen[key] = entry
    return sorted(chosen.values(), key=lambda entry: len(entry.source), reverse=True)


def _select_ranges(text, glossary, target, *, include_translations):
    """Select complete, nonoverlapping tokens with explicit terms taking precedence."""
    ranges = []
    occupied = bytearray(len(text))

    def add(start, end, translation=""):
        if start < end and not any(occupied[start:end]):
            ranges.append((start, end, translation))
            occupied[start:end] = b"\1" * (end - start)

    if glossary is not None and glossary.protect_literals:
        for pattern in (_INLINE_CODE, _SHELL_COMMAND):
            for match in pattern.finditer(text):
                add(*match.span())
    for entry in _active_entries(glossary, target):
        # Translation entries also reserve their range against automatic rules
        # when they are being handled by the model's terminology prompt.
        for match in _matches(text, entry.source):
            start, end = match.span()
            if include_translations or not entry.translation:
                add(start, end, entry.translation)
            elif not any(occupied[start:end]):
                occupied[start:end] = b"\1" * (end - start)
    if glossary is not None and glossary.protect_literals:
        for pattern in (_COMMAND, _TOKEN):
            for match in pattern.finditer(text):
                end = match.start() + len(match.group().rstrip(".,;:!?)]}"))
                add(match.start(), end)
    return sorted(ranges)


def _uniform_styles(content):
    end = 0
    shared = None
    for span in content.spans:
        if span.start > end:
            return frozenset()
        shared = span.styles if shared is None else shared & span.styles
        end = span.end
    return shared if shared and end == len(content.text) else frozenset()


def _styled(text, styles):
    return RichText(text, (StyleSpan(0, len(text), styles),) if styles else ())


def _join(parts):
    chunks, spans = [], []
    offset = 0
    for part in parts:
        chunks.append(part.text)
        spans.extend(StyleSpan(span.start + offset, span.end + offset, span.styles) for span in part.spans)
        offset += len(part.text)
    return RichText("".join(chunks), tuple(spans))


def _compact_term_spaces(prose, previous, following):
    """Remove single spaces introduced around placeholders for CJK terms."""
    text = prose.text
    start, end = 0, len(text)
    if text.startswith(" ") and previous and _CJK.match(previous.translation[-1:]):
        right = text[1:2] or (following.translation[:1] if following else "")
        if _CJK.match(right) or (right and right in _CJK_CLOSING):
            start += 1
    if end > start and text.endswith(" ") and following and _CJK.match(following.translation):
        left = text[-2:-1] or (previous.translation[-1:] if previous else "")
        if _CJK.match(left) or (left and left in _CJK_OPENING):
            end -= 1
    return prose.slice(start, end)


@dataclass(frozen=True, slots=True)
class _Literal:
    start: int
    end: int
    marker: str
    output: RichText
    translation: str


@dataclass(frozen=True, slots=True)
class ProtectedText:
    original: RichText
    content: RichText
    literals: tuple[_Literal, ...]
    prefix: str

    @property
    def active(self):
        return bool(self.literals)

    @property
    def has_prose(self):
        end = 0
        for literal in self.literals:
            if any(character.isalpha() for character in self.original.text[end:literal.start]):
                return True
            end = literal.end
        return any(character.isalpha() for character in self.original.text[end:])

    @property
    def hint(self):
        if not self.literals:
            return ""
        example = self.literals[0].marker
        hint = f"正文中形如 {example} 的占位符分别代表词语。每个占位符必须原样输出一次，可随词序移动。\n"
        pairs = (
            f"{literal.marker} 表示 {json.dumps(self.original.text[literal.start:literal.end], ensure_ascii=False)}"
            for literal in self.literals if literal.translation
        )
        meanings = list(pairs)[:MAX_PROMPT_TERMS]
        if meanings:
            hint += "参考占位符含义，仅用于理解正文。\n" + "\n".join(meanings) + "\n"
        return hint

    def restore(self, translated):
        """Restore every token, or reject damaged, repeated or unknown markers."""
        translated = as_rich_text(translated)
        if not self.literals:
            return translated
        by_marker = {literal.marker: literal for literal in self.literals}
        pattern = re.compile(r"⟦" + self.prefix + r"[1-9][0-9]{0,4}⟧")
        parts, seen = [], set()
        end = 0
        previous = None
        for match in pattern.finditer(translated.text):
            token = match.group()
            literal = by_marker.get(token)
            if not literal or token in seen:
                return None
            before = translated.slice(end, match.start())
            if self.prefix.casefold() in before.text.casefold():
                return None
            seen.add(token)
            parts.append(_compact_term_spaces(before, previous, literal))
            styles = _uniform_styles(translated.slice(*match.span()))
            output = literal.output
            if styles:
                output = RichText(output.text, (*output.spans, StyleSpan(0, len(output.text), styles)))
            parts.append(output)
            end = match.end()
            previous = literal
        tail = translated.slice(end, len(translated.text))
        if len(seen) != len(by_marker) or self.prefix.casefold() in tail.text.casefold():
            return None
        return _join((*parts, _compact_term_spaces(tail, previous, None)))

    def translate_fallback(self, translate):
        """Translate prose around a token when the model changes its marker."""
        def translated_part(start, end):
            part = self.original.slice(start, end)
            if not any(character.isalpha() for character in part.text):
                return part
            before = len(part.text) - len(part.text.lstrip())
            after = len(part.text.rstrip())
            return _join((
                part.slice(0, before),
                as_rich_text(translate(part.slice(before, after))),
                part.slice(after, len(part.text)),
            ))

        parts = []
        end = 0
        for literal in self.literals:
            parts.extend((translated_part(end, literal.start), literal.output))
            end = literal.end
        parts.append(translated_part(end, len(self.original.text)))
        return _join(parts)


def protect_literals(content, glossary, target, *, include_translations=False):
    ranges = _select_ranges(content.text, glossary, target, include_translations=include_translations)
    prefix = "HMTL"
    lowered = content.text.casefold()
    while prefix.casefold() in lowered:
        prefix += "X"
    if not ranges:
        return ProtectedText(content, content, (), prefix)

    literals, parts = [], []
    previous = 0
    for index, (start, end, translation) in enumerate(ranges, 1):
        original = content.slice(start, end)
        styles = _uniform_styles(original)
        marker = f"⟦{prefix}{index}⟧"
        output = _styled(translation, styles) if translation else original
        literals.append(_Literal(start, end, marker, output, translation))
        parts.extend((content.slice(previous, start), _styled(marker, styles)))
        previous = end
    parts.append(content.slice(previous, len(content.text)))
    return ProtectedText(content, _join(parts), tuple(literals), prefix)
