"""Encode and read a restricted Windows HTML clipboard representation."""

from html import escape
from html.parser import HTMLParser
import re

from rich_text import RichText, StyleSpan


HTML_FORMAT = "HTML Format"
MAX_HTML_BYTES = 2 * 1024 * 1024
_TAGS = (("bold", "b"), ("italic", "i"), ("underline", "u"))
_TAG_STYLES = {
    "b": "bold", "strong": "bold", "i": "italic", "em": "italic",
    "u": "underline", "ins": "underline",
}
_BLOCKS = {
    "address", "blockquote", "div", "h1", "h2", "h3", "h4", "h5", "h6",
    "li", "ol", "p", "pre", "section", "table", "td", "th", "tr", "ul",
}
_VOID = {
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta",
    "param", "source", "track", "wbr",
}
_HIDDEN = {"head", "script", "style", "template"}
_HEADER = (
    "Version:1.0\r\n"
    "StartHTML:{:010d}\r\nEndHTML:{:010d}\r\n"
    "StartFragment:{:010d}\r\nEndFragment:{:010d}\r\n"
)
_PREFIX = b'<!doctype html><html><body><!--StartFragment-->'
_SUFFIX = b'<!--EndFragment--></body></html>'
_OFFSET = re.compile(
    rb"(?im)^(StartHTML|EndHTML|StartFragment|EndFragment):[ \t]*(-?[0-9]{1,12})"
)
_START_COMMENT = re.compile(rb"<!--\s*StartFragment\s*-->", re.I)
_END_COMMENT = re.compile(rb"<!--\s*EndFragment\s*-->", re.I)
_TEXT_PARTS = re.compile(r"\s+|\S")
_EMPTY = frozenset()


def _html_text(text):
    return escape(text, quote=False).replace("\r\n", "\n").replace("\r", "\n").replace("\n", "<br>")


def _styled_fragment(content):
    previous = 0
    for span in content.spans:
        yield _html_text(content.text[previous:span.start])
        tags = [tag for style, tag in _TAGS if style in span.styles]
        opening = "".join(f"<{tag}>" for tag in tags)
        closing = "".join(f"</{tag}>" for tag in reversed(tags))
        yield opening + _html_text(content.text[span.start:span.end]) + closing
        previous = span.end
    yield _html_text(content.text[previous:])


def encode_cf_html(content: RichText) -> bytes:
    """Return UTF-8 CF_HTML with byte offsets and a terminating NUL for Win32."""
    fragment = '<div style="white-space:pre-wrap">' + "".join(_styled_fragment(content)) + "</div>"
    fragment = fragment.encode("utf-8")
    start_html = len(_HEADER.format(0, 0, 0, 0))
    start_fragment = start_html + len(_PREFIX)
    end_fragment = start_fragment + len(fragment)
    end_html = end_fragment + len(_SUFFIX)
    header = _HEADER.format(start_html, end_html, start_fragment, end_fragment).encode("ascii")
    return header + _PREFIX + fragment + _SUFFIX + b"\0"


def _css_declarations(value):
    declarations = {}
    for declaration in value.split(";"):
        name, separator, setting = declaration.partition(":")
        if separator:
            declarations[name.strip().lower()] = setting.lower().split("!important")[0].strip()
    return declarations


def _styles_for_tag(tag, css, inherited):
    styles = set(inherited)
    if tag in _TAG_STYLES:
        styles.add(_TAG_STYLES[tag])
    weight = css.get("font-weight", "")
    numeric_weight = int(weight) if weight.isascii() and weight.isdigit() and len(weight) <= 4 else None
    if weight in {"bold", "bolder"} or (numeric_weight is not None and numeric_weight >= 600):
        styles.add("bold")
    elif weight in {"normal", "lighter"} or numeric_weight is not None:
        styles.discard("bold")
    slant = css.get("font-style", "")
    if slant == "italic" or slant.split(maxsplit=1)[:1] == ["oblique"]:
        styles.add("italic")
    elif slant == "normal":
        styles.discard("italic")
    if "underline" in (css.get("text-decoration-line", "") + " " + css.get("text-decoration", "")).split():
        styles.add("underline")
    return frozenset(styles)


class _FragmentParser(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self._stack = [("", _EMPTY, False)]
        self.include_text = False
        self.parts = []

    def _line_break(self, styles=_EMPTY):
        if self.include_text and not self._stack[-1][2]:
            self.parts.append(("\n", styles))

    def handle_starttag(self, tag, attrs):
        if tag == "br":
            self._line_break(self._stack[-1][1])
        elif tag in _BLOCKS:
            self._line_break()
        if tag in _VOID:
            return
        if len(self._stack) >= 128:
            raise ValueError("HTML clipboard nesting is too deep")
        _, inherited, hidden = self._stack[-1]
        properties = dict(attrs)
        css = _css_declarations(properties.get("style") or "")
        styles = _styles_for_tag(tag, css, inherited)
        hidden = hidden or tag in _HIDDEN or "hidden" in properties or css.get("display") == "none"
        self._stack.append((tag, styles, hidden))

    def handle_endtag(self, tag):
        for index in range(len(self._stack) - 1, 0, -1):
            if self._stack[index][0] == tag:
                del self._stack[index:]
                break
        if tag in _BLOCKS:
            self._line_break()

    def handle_data(self, data):
        if self.include_text and not self._stack[-1][2]:
            self.parts.append((data, self._stack[-1][1]))


def _fragment_parts(data):
    offsets = {}
    for key, value in _OFFSET.findall(data[:16 * 1024]):
        offsets.setdefault(key.lower(), int(value))
    html_start = offsets.get(b"starthtml", -1)
    start = offsets.get(b"startfragment", -1)
    end = offsets.get(b"endfragment", -1)
    if not 0 <= start <= end <= len(data):
        opening = _START_COMMENT.search(data)
        closing = _END_COMMENT.search(data, opening.end()) if opening else None
        if not opening or not closing:
            return []
        start, end = opening.end(), closing.start()
    parser = _FragmentParser()
    if 0 <= html_start < start:
        parser.feed(data[html_start:start].decode("utf-8"))
    parser.include_text = True
    parser.feed(data[start:end].decode("utf-8"))
    parser.close()
    return parser.parts


def _comparison_units(text):
    units = [
        (" " if match.group().isspace() else match.group(), match.start(), match.end())
        for match in _TEXT_PARTS.finditer(text)
    ]
    if units and units[0][0] == " ":
        units.pop(0)
    if units and units[-1][0] == " ":
        units.pop()
    return units


def _align_spans(parts, plain_text):
    html_text = "".join(part for part, _ in parts)
    if len(html_text) > 64 * 1024:
        return ()
    html_units = _comparison_units(html_text)
    plain_units = _comparison_units(plain_text)
    if len(html_units) != len(plain_units):
        return ()
    if any(html[0] != plain[0] for html, plain in zip(html_units, plain_units)):
        return ()

    styles_by_index = [styles for text, styles in parts for _ in text]
    spans = []
    for (_, html_start, html_end), (_, start, end) in zip(html_units, plain_units):
        styles = styles_by_index[html_start]
        if not styles or any(style != styles for style in styles_by_index[html_start + 1:html_end]):
            continue
        if spans and spans[-1].end == start and spans[-1].styles == styles:
            spans[-1] = StyleSpan(spans[-1].start, end, styles)
        else:
            spans.append(StyleSpan(start, end, styles))
    return tuple(spans)


def decode_cf_html(data: bytes, plain_text: str) -> RichText:
    """Apply supported HTML styles only when its text agrees with the plain selection."""
    if not data or not plain_text or len(data) > MAX_HTML_BYTES or len(plain_text) > 64 * 1024:
        return RichText(plain_text)
    try:
        parts = _fragment_parts(data)
    except (UnicodeError, ValueError, AssertionError):
        return RichText(plain_text)
    return RichText(plain_text, _align_spans(parts, plain_text))
