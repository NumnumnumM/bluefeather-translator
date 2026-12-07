"""Presentation and measurement for the popup's read-only translation text."""

import re

from rich_text import RichText, StyleSpan


_FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")
_CJK = re.compile(
    r"[\u3041-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uac00-\ud7af"
    r"\uf900-\ufaff\U00020000-\U000323af]"
)
_CJK_WRAP = "popup-cjk-wrap"
_LINE_SPACING = "popup-line-spacing"
_PARAGRAPH_SEPARATOR = "popup-paragraph-separator"
_PARAGRAPH_GAP = "popup-paragraph-gap"
_NEWLINE = re.compile(r"\r\n|\r|\n")


def _marked_lines(text):
    fence = None
    for line in text.split("\n"):
        delimiter = _FENCE.match(line)
        if fence is not None:
            yield line, "fenced"
            if delimiter:
                token, suffix = delimiter.groups()
                if token[0] == fence[0] and len(token) >= len(fence) and not suffix.strip():
                    fence = None
        elif delimiter:
            fence = delimiter.group(1)
            yield line, "fenced"
        elif line.strip() and line.startswith(("    ", "\t")):
            yield line, "indented"
        else:
            yield line, None


def _line_groups(text):
    """Keep runs of unstructured blank lines together."""
    blanks = []
    for line, structure in _marked_lines(text):
        if not structure and not line.strip():
            blanks.append(line)
            continue
        if blanks:
            yield blanks, None
            blanks = []
        yield [line], structure
    if blanks:
        yield blanks, None


def _is_paragraph_gap(groups, index):
    lines, structure = groups[index]
    if structure or lines[0].strip():
        return False
    if 0 < index < len(groups) - 1:
        return not (groups[index - 1][1] == groups[index + 1][1] == "indented")
    return True


def format_popup_text(raw):
    """Trim excess paragraph whitespace in the view, preserving each logical line."""
    groups = list(_line_groups(raw.replace("\r\n", "\n").replace("\r", "\n")))
    display = []
    for index, (lines, _) in enumerate(groups):
        if not _is_paragraph_gap(groups, index):
            display.extend(lines)
        elif 0 < index < len(groups) - 1:
            display.append("")
    return "\n".join(display)


def format_popup_rich(content):
    """Apply the display's paragraph cleanup while retaining inline style offsets."""
    if not content.spans:
        return RichText(format_popup_text(content.text))

    ranges = []
    start = 0
    for newline in _NEWLINE.finditer(content.text):
        ranges.append((start, newline.start()))
        start = newline.end()
    ranges.append((start, len(content.text)))
    groups = list(_line_groups(_NEWLINE.sub("\n", content.text)))

    lines = []
    spans = []
    line_index = offset = span_index = 0
    for index, (group, _) in enumerate(groups):
        if _is_paragraph_gap(groups, index):
            if 0 < index < len(groups) - 1:
                lines.append("")
                offset += 1
        else:
            for line, (start, end) in zip(group, ranges[line_index:line_index + len(group)], strict=True):
                while span_index < len(content.spans):
                    span = content.spans[span_index]
                    if span.start >= end:
                        break
                    left, right = max(span.start, start), min(span.end, end)
                    if left < right:
                        spans.append(StyleSpan(offset + left - start, offset + right - start, span.styles))
                    if span.end > end:
                        break
                    span_index += 1
                lines.append(line)
                offset += len(line) + 1
        line_index += len(group)
    return RichText("\n".join(lines), tuple(spans))


def style_popup_text(widget, display_text, *, spacing, translation=False):
    """Apply the same spacing to translation wraps and paragraph breaks."""
    widget.tag_remove(_CJK_WRAP, "1.0", "end")
    widget.tag_remove(_LINE_SPACING, "1.0", "end")
    widget.tag_remove(_PARAGRAPH_SEPARATOR, "1.0", "end")
    widget.tag_remove(_PARAGRAPH_GAP, "1.0", "end")
    widget.tag_configure(_CJK_WRAP, wrap="char")
    widget.tag_configure(_PARAGRAPH_SEPARATOR, elide=True)
    widget.tag_configure(_PARAGRAPH_GAP, spacing1=spacing)
    if translation:
        widget.tag_configure(_LINE_SPACING, spacing2=spacing)
    groups = list(_line_groups(display_text))
    first = 1
    previous_prose = False
    for index, (lines, structure) in enumerate(groups):
        last = first + len(lines)
        is_prose = structure is None and bool(lines[0].strip())
        if _is_paragraph_gap(groups, index):
            if 0 < index < len(groups) - 1:
                widget.tag_add(_PARAGRAPH_SEPARATOR, f"{first}.0", f"{last}.0")
                widget.tag_add(_PARAGRAPH_GAP, f"{last}.0", f"{last + 1}.0")
        elif is_prose:
            if translation:
                if previous_prose:
                    widget.tag_add(_PARAGRAPH_GAP, f"{first}.0", f"{last}.0")
                widget.tag_add(_LINE_SPACING, f"{first}.0", f"{last}.0")
            if _CJK.search(lines[0]):
                widget.tag_add(_CJK_WRAP, f"{first}.0", f"{last}.0")
        previous_prose = is_prose
        first = last


def popup_text_height(widget, max_height):
    """Measure only the visible prefix, keeping long wrapped paragraphs responsive."""
    padding = 2 * sum(widget.winfo_pixels(widget.cget(option))
                      for option in ("pady", "borderwidth", "highlightthickness"))
    max_height = max(1, int(max_height))
    fonts = [widget.cget("font")]
    wraps = [str(widget.cget("wrap"))]
    for tag in widget.tag_names():
        if not widget.tag_ranges(tag):
            continue
        configured = widget.tag_cget(tag, "font")
        if configured:
            fonts.append(configured)
        wrap = widget.tag_cget(tag, "wrap")
        if wrap:
            wraps.append(str(wrap))
    line_height = min(max(1, int(widget.tk.call("font", "metrics", value, "-linespace")))
                      for value in fonts)
    line_limit = max(1, (max_height - padding) // line_height + 2)

    # Width measurements do not ask Tk to walk distant visual lines. Measure
    # short runs so shaping a very long logical line never overflows Tk's buffer.
    if "none" not in wraps:
        visible = str(widget.tk.call(widget._w, "get", "-displaychars", "1.0", "end-1c"))
        horizontal = 2 * sum(widget.winfo_pixels(widget.cget(option))
                             for option in ("padx", "borderwidth", "highlightthickness"))
        available = max(1, widget.winfo_width() - horizontal)
        budget = available * (line_limit + 1)
        measured = 0
        factor = 1 if len(fonts) == 1 else 0.5
        for start in range(0, len(visible), 512):
            run = visible[start:start + 512].replace("\n", "").replace("\r", "").replace("\t", "")
            widths = [int(widget.tk.call("font", "measure", value, run)) for value in fonts]
            measured += max(0, min(widths) * factor - 2 * line_height)
            if measured > budget:
                return max_height, True

    # Never search halfway into the entire document. A viewport can hold only
    # this many visible lines, including when paragraph separators are elided.
    index = widget.index(f"1.0 + {line_limit} display lines")
    pixels = int(widget.tk.call(widget._w, "count", "-update", "-ypixels", "1.0", index)) + padding
    if widget.compare(index, ">=", "end") and pixels <= max_height:
        return max(1, pixels), False
    return max_height, True
