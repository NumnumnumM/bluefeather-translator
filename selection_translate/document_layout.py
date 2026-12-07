"""Find translatable passages without changing document structure."""

import re


_LINES = re.compile(r"[^\r\n]*(?:\r\n|[\r\n])|[^\r\n]+")
_FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")
_RULE = re.compile(r"^ {0,3}(?:=+|(?:-[ \t]*){2,}|(?:\*[ \t]*){3,}|(?:_[ \t]*){3,})[ \t]*$")
_HEADING = re.compile(r"^ {0,3}#{1,6}[ \t]+")
_HEADING_END = re.compile(r"[ \t]+#+[ \t]*$")
_LIST = re.compile(r"^([ \t]*)(?:[-+*•◦▪‣]|[0-9]{1,9}[.)、])[ \t]+(?:\[[ xX]\][ \t]+)?")
_QUOTE = re.compile(r"^ {0,3}(?:>[ \t]?)+")
_LINE_BREAK = re.compile(r"\r\n|[\r\n]")
_SENTENCE_END = re.compile(r"[。！？；]|[.!?;](?=\s)")
_SPACE = re.compile(r"\s+")


def _text_range(text, start, end):
    value = text[start:end]
    return start + len(value) - len(value.lstrip()), start + len(value.rstrip())


def translation_ranges(text):
    """Yield visible prose ranges, leaving separators and code in the source."""
    paragraph = None
    fence = None
    list_indent = None
    for match in _LINES.finditer(text):
        start = match.start()
        line = match.group().rstrip("\r\n")
        end = start + len(line)
        quote = _QUOTE.match(line)
        quote_width = quote.end() if quote else 0
        quote_depth = line[:quote_width].count(">")
        body = line[quote_width:]
        if fence:
            token, opening_depth, item_width = fence
            if quote_depth >= opening_depth:
                delimiter = None
                if quote_depth == opening_depth and not body[:item_width].strip():
                    delimiter = _FENCE.fullmatch(body[item_width:])
                if delimiter and delimiter[1][0] == token[0] and len(delimiter[1]) >= len(token) and not delimiter[2].strip():
                    fence = None
                continue
            fence = None

        heading = _HEADING.match(body)
        item = _LIST.match(body)
        indented = body.startswith(("    ", "\t"))
        nested_item = item and list_indent is not None and len(item[1]) < list_indent + 4
        item_width = item.end() if item and (not indented or nested_item) else 0
        delimiter = _FENCE.fullmatch(body[item_width:])
        if delimiter or not body.strip() or _RULE.fullmatch(body) or (indented and not nested_item):
            if paragraph:
                yield _text_range(text, *paragraph)
                paragraph = None
            if delimiter:
                fence = (delimiter[1], quote_depth, item_width)
            continue

        marker = heading or item
        if marker or quote:
            if paragraph:
                yield _text_range(text, *paragraph)
                paragraph = None
            if item:
                list_indent = len(item[1]) + 2
            suffix = _HEADING_END.search(body, marker.end() - 1) if heading else None
            body_start = start + quote_width + (marker.end() if marker else 0)
            body_end = start + quote_width + suffix.start() if suffix else end
            visible = _text_range(text, body_start, max(body_start, body_end))
            if visible[0] < visible[1]:
                yield visible
            continue

        list_indent = None
        paragraph = (paragraph[0] if paragraph else start, end)

    if paragraph:
        yield _text_range(text, *paragraph)


def split_passage(text, start, end):
    """Split an oversized passage near its midpoint, retaining the separator."""
    if end - start < 2:
        return None
    midpoint = start + (end - start) // 2
    window_start = start + (end - start) // 4
    window_end = end - (end - start) // 4
    for boundary in (_LINE_BREAK, _SENTENCE_END, _SPACE):
        cuts = [match.end() for match in boundary.finditer(text, window_start, window_end)
                if start < match.end() < end]
        if cuts:
            midpoint = min(cuts, key=lambda cut: abs(cut - midpoint))
            break
    left = _text_range(text, start, midpoint)
    right = _text_range(text, midpoint, end)
    return (left, right) if left[0] < left[1] and right[0] < right[1] else None
