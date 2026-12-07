"""Represent plain text with supported inline formatting."""

from collections import Counter, defaultdict
from dataclasses import dataclass


INLINE_STYLES = frozenset({"bold", "italic", "underline"})


@dataclass(frozen=True, slots=True)
class StyleSpan:
    start: int
    end: int
    styles: frozenset[str]


@dataclass(frozen=True, slots=True)
class RichText:
    text: str
    spans: tuple[StyleSpan, ...] = ()

    def __post_init__(self):
        if not self.spans:
            return
        boundaries = defaultdict(Counter)
        for span in self.spans:
            start, end = max(0, span.start), min(len(self.text), span.end)
            if start >= end:
                continue
            for style in INLINE_STYLES.intersection(span.styles):
                boundaries[start][style] += 1
                boundaries[end][style] -= 1

        spans = []
        active = Counter()
        previous = 0
        for index, changes in sorted(boundaries.items()):
            styles = frozenset(style for style, count in active.items() if count > 0)
            if previous < index and styles:
                if spans and spans[-1].end == previous and spans[-1].styles == styles:
                    spans[-1] = StyleSpan(spans[-1].start, index, styles)
                else:
                    spans.append(StyleSpan(previous, index, styles))
            active.update(changes)
            previous = index
        object.__setattr__(self, "spans", tuple(spans))

    def slice(self, start, end):
        return RichText(
            self.text[start:end],
            tuple(
                StyleSpan(max(span.start, start) - start, min(span.end, end) - start, span.styles)
                for span in self.spans if span.start < end and span.end > start
            ),
        )

    def strip(self):
        start = len(self.text) - len(self.text.lstrip())
        return self.slice(start, len(self.text.rstrip()))


def as_rich_text(value):
    return value if isinstance(value, RichText) else RichText(value)
