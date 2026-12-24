//! Compact inline-formatted text using Unicode scalar (char) indices for
//! 100% compatibility with existing SQLite history/cache spans and RichEdit.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct InlineStyle(pub u16);

impl InlineStyle {
    pub const NONE: Self = Self(0);
    pub const BOLD: Self = Self(1);
    pub const ITALIC: Self = Self(2);
    pub const UNDERLINE: Self = Self(4);
    /// Standard inline text styles propagated across translated segments.
    pub const ALL: Self = Self(7);
    /// Semantic display styles used by structured cards, Markdown, and inline Diff rendering.
    pub const HEADING: Self = Self(8);
    pub const ACCENT: Self = Self(16);
    pub const MUTED: Self = Self(32);
    pub const CODE: Self = Self(64);
    pub const CODE_BLOCK: Self = Self(128);
    pub const DIFF_ADD: Self = Self(256);
    pub const DIFF_DEL: Self = Self(512);
    pub const STRIKE: Self = Self(1024);
    /// Original 11 display bits preserved for backward compatibility.
    pub const ALL_DISPLAY: Self = Self(2047);
    /// Layer 1 native math & Markdown link display styles (bits 11..=14; bit 15 reserved).
    pub const MATH: Self = Self(2048);
    pub const SUP: Self = Self(4096);
    pub const SUB: Self = Self(8192);
    pub const LINK: Self = Self(16384);
    /// All 15 defined `InlineStyle` bits (bits 0..=14).
    pub const ALL_EXTENDED: Self = Self(32767);

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
    pub fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    pub fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
    pub fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub fn from_name(name: &str) -> Self {
        match name {
            "bold" => Self::BOLD,
            "italic" => Self::ITALIC,
            "underline" => Self::UNDERLINE,
            "heading" => Self::HEADING,
            "accent" => Self::ACCENT,
            "muted" => Self::MUTED,
            "code" => Self::CODE,
            "code_block" => Self::CODE_BLOCK,
            "diff_add" => Self::DIFF_ADD,
            "diff_del" => Self::DIFF_DEL,
            "strike" => Self::STRIKE,
            "math" => Self::MATH,
            "sup" => Self::SUP,
            "sub" => Self::SUB,
            "link" => Self::LINK,
            _ => Self::NONE,
        }
    }

    pub fn to_names(self) -> Vec<&'static str> {
        let mut out = Vec::with_capacity(4);
        if self.contains(Self::BOLD) {
            out.push("bold");
        }
        if self.contains(Self::ITALIC) {
            out.push("italic");
        }
        if self.contains(Self::UNDERLINE) {
            out.push("underline");
        }
        if self.contains(Self::HEADING) {
            out.push("heading");
        }
        if self.contains(Self::ACCENT) {
            out.push("accent");
        }
        if self.contains(Self::MUTED) {
            out.push("muted");
        }
        if self.contains(Self::CODE) {
            out.push("code");
        }
        if self.contains(Self::CODE_BLOCK) {
            out.push("code_block");
        }
        if self.contains(Self::DIFF_ADD) {
            out.push("diff_add");
        }
        if self.contains(Self::DIFF_DEL) {
            out.push("diff_del");
        }
        if self.contains(Self::STRIKE) {
            out.push("strike");
        }
        if self.contains(Self::MATH) {
            out.push("math");
        }
        if self.contains(Self::SUP) {
            out.push("sup");
        }
        if self.contains(Self::SUB) {
            out.push("sub");
        }
        if self.contains(Self::LINK) {
            out.push("link");
        }
        out
    }

    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let mut s = Self::NONE;
        for name in names {
            s = s.union(Self::from_name(name));
        }
        s
    }
}

/// A style span with half-open Unicode char offsets `[start, end)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleSpan {
    pub start: usize,
    pub end: usize,
    pub styles: InlineStyle,
}

impl StyleSpan {
    pub fn new(start: usize, end: usize, styles: InlineStyle) -> Self {
        Self { start, end, styles }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RichText {
    pub text: String,
    pub spans: Vec<StyleSpan>,
}

impl RichText {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            spans: Vec::new(),
        }
    }

    pub fn new(text: impl Into<String>, raw_spans: Vec<StyleSpan>) -> Self {
        let text = text.into();
        if raw_spans.is_empty() {
            return Self { text, spans: Vec::new() };
        }
        let char_len = text.chars().count();

        // Fast path: when raw spans are already monotonically non-overlapping (the 99% case
        // for incremental builders, streaming parsers, and joins), coalesce adjacent identical
        // styles linearly and skip the `BTreeMap` allocation completely.
        let mut prev_end = 0usize;
        let mut monotonic = true;
        for sp in &raw_spans {
            let start = sp.start.min(char_len);
            let end = sp.end.min(char_len);
            if start >= end || sp.styles.is_empty() {
                continue;
            }
            if start < prev_end {
                monotonic = false;
                break;
            }
            prev_end = end;
        }
        if monotonic {
            let mut spans: Vec<StyleSpan> = Vec::with_capacity(raw_spans.len());
            for sp in raw_spans {
                let start = sp.start.min(char_len);
                let end = sp.end.min(char_len);
                if start >= end || sp.styles.is_empty() {
                    continue;
                }
                if let Some(last) = spans.last_mut() {
                    if last.end == start && last.styles == sp.styles {
                        last.end = end;
                        continue;
                    }
                }
                spans.push(StyleSpan::new(start, end, sp.styles));
            }
            return Self { text, spans };
        }

        const NUM_BITS: usize = 15;
        const ALL_BITS: [(usize, InlineStyle); NUM_BITS] = [
            (0, InlineStyle::BOLD),
            (1, InlineStyle::ITALIC),
            (2, InlineStyle::UNDERLINE),
            (3, InlineStyle::HEADING),
            (4, InlineStyle::ACCENT),
            (5, InlineStyle::MUTED),
            (6, InlineStyle::CODE),
            (7, InlineStyle::CODE_BLOCK),
            (8, InlineStyle::DIFF_ADD),
            (9, InlineStyle::DIFF_DEL),
            (10, InlineStyle::STRIKE),
            (11, InlineStyle::MATH),
            (12, InlineStyle::SUP),
            (13, InlineStyle::SUB),
            (14, InlineStyle::LINK),
        ];
        let mut boundaries: BTreeMap<usize, [i32; NUM_BITS]> = BTreeMap::new();
        for span in raw_spans {
            let start = span.start.min(char_len);
            let end = span.end.min(char_len);
            if start >= end || span.styles.is_empty() {
                continue;
            }
            for (bit, flag) in ALL_BITS {
                if span.styles.contains(flag) {
                    boundaries.entry(start).or_insert([0; NUM_BITS])[bit] += 1;
                    boundaries.entry(end).or_insert([0; NUM_BITS])[bit] -= 1;
                }
            }
        }

        let mut spans: Vec<StyleSpan> = Vec::new();
        let mut active = [0i32; NUM_BITS];
        let mut prev = 0usize;
        for (idx, delta) in boundaries {
            let mut st = InlineStyle::NONE;
            for (bit, flag) in ALL_BITS {
                if active[bit] > 0 {
                    st = st.union(flag);
                }
            }
            if prev < idx && !st.is_empty() {
                if let Some(last) = spans.last_mut() {
                    if last.end == prev && last.styles == st {
                        last.end = idx;
                    } else {
                        spans.push(StyleSpan::new(prev, idx, st));
                    }
                } else {
                    spans.push(StyleSpan::new(prev, idx, st));
                }
            }
            for (act, d) in active.iter_mut().zip(delta.iter()) {
                *act += *d;
            }
            prev = idx;
        }
        Self { text, spans }
    }

    /// Construct a `RichText` from pre-validated, monotonically non-overlapping spans
    /// whose char bounds are already within `text`, coalescing adjacent identical styles
    /// linearly without `BTreeMap` sorting or recounting `text.chars().count()`.
    pub fn from_monotonic_spans(text: impl Into<String>, raw_spans: Vec<StyleSpan>) -> Self {
        let text = text.into();
        if raw_spans.is_empty() {
            return Self {
                text,
                spans: Vec::new(),
            };
        }
        let mut spans: Vec<StyleSpan> = Vec::with_capacity(raw_spans.len());
        for sp in raw_spans {
            if sp.start >= sp.end || sp.styles.is_empty() {
                continue;
            }
            if let Some(last) = spans.last_mut() {
                debug_assert!(
                    sp.start >= last.end,
                    "from_monotonic_spans requires non-overlapping monotonic spans"
                );
                if last.end == sp.start && last.styles == sp.styles {
                    last.end = sp.end;
                    continue;
                }
            }
            spans.push(sp);
        }
        Self { text, spans }
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn slice_spans_canonical(&self, char_start: usize, char_end: usize) -> Vec<StyleSpan> {
        if self.spans.is_empty() || char_start >= char_end {
            return Vec::new();
        }
        let first = self.spans.partition_point(|sp| sp.end <= char_start);
        let mut out = Vec::new();
        for sp in &self.spans[first..] {
            if sp.start >= char_end {
                break;
            }
            let s = sp.start.max(char_start) - char_start;
            let e = sp.end.min(char_end) - char_start;
            if s < e {
                out.push(StyleSpan::new(s, e, sp.styles));
            }
        }
        out
    }

    /// Slice by UTF-8 byte offsets `[byte_start, byte_end)` (must lie on char boundaries).
    /// Avoids redundant `char_range_to_bytes` re-scanning and `BTreeMap` reconstruction.
    pub fn slice_bytes(&self, byte_start: usize, byte_end: usize) -> Self {
        let byte_start = byte_start.min(self.text.len());
        let byte_end = byte_end.min(self.text.len()).max(byte_start);
        if self.spans.is_empty() {
            return Self::plain(&self.text[byte_start..byte_end]);
        }
        let char_start = self.text[..byte_start].chars().count();
        let char_end = char_start + self.text[byte_start..byte_end].chars().count();
        let spans = self.slice_spans_canonical(char_start, char_end);
        Self {
            text: self.text[byte_start..byte_end].to_string(),
            spans,
        }
    }

    /// Cursor-accelerated byte slicing for sequential forward passes over the same `RichText`.
    /// Updates `(cursor_byte, cursor_char)` monotonically so repeated slices stay O(N) total.
    pub fn slice_bytes_with_cursor(
        &self,
        byte_start: usize,
        byte_end: usize,
        cursor_byte: &mut usize,
        cursor_char: &mut usize,
    ) -> Self {
        let byte_start = byte_start.min(self.text.len());
        let byte_end = byte_end.min(self.text.len()).max(byte_start);
        if self.spans.is_empty() {
            return Self::plain(&self.text[byte_start..byte_end]);
        }
        let char_start = if byte_start >= *cursor_byte {
            let delta = self.text[*cursor_byte..byte_start].chars().count();
            *cursor_byte = byte_start;
            *cursor_char += delta;
            *cursor_char
        } else {
            let c = self.text[..byte_start].chars().count();
            *cursor_byte = byte_start;
            *cursor_char = c;
            c
        };
        let slice_chars = self.text[byte_start..byte_end].chars().count();
        let char_end = char_start + slice_chars;
        *cursor_byte = byte_end;
        *cursor_char = char_end;
        let spans = self.slice_spans_canonical(char_start, char_end);
        Self {
            text: self.text[byte_start..byte_end].to_string(),
            spans,
        }
    }

    /// Slice by Unicode char offsets `[char_start, char_end)`.
    pub fn slice_chars(&self, char_start: usize, char_end: usize) -> Self {
        let (b_start, b_end) = char_range_to_bytes(&self.text, char_start, char_end);
        let slice_text = self.text[b_start..b_end].to_string();
        if self.spans.is_empty() {
            return Self::plain(slice_text);
        }
        let spans = self.slice_spans_canonical(char_start, char_end);
        Self {
            text: slice_text,
            spans,
        }
    }

    pub fn strip(&self) -> Self {
        let trimmed_start = self.text.trim_start();
        let b_start = self.text.len() - trimmed_start.len();
        let trimmed = trimmed_start.trim_end();
        let b_end = b_start + trimmed.len();
        self.slice_bytes(b_start, b_end)
    }

    pub fn join(parts: &[RichText]) -> Self {
        let total_bytes: usize = parts.iter().map(|p| p.text.len()).sum();
        let total_spans: usize = parts.iter().map(|p| p.spans.len()).sum();
        let mut text = String::with_capacity(total_bytes);
        let mut spans: Vec<StyleSpan> = Vec::with_capacity(total_spans);
        let mut char_offset = 0usize;
        for part in parts {
            text.push_str(&part.text);
            for sp in &part.spans {
                let s = sp.start + char_offset;
                let e = sp.end + char_offset;
                if let Some(last) = spans.last_mut() {
                    if last.end == s && last.styles == sp.styles {
                        last.end = e;
                        continue;
                    }
                }
                spans.push(StyleSpan::new(s, e, sp.styles));
            }
            char_offset += part.char_len();
        }
        Self { text, spans }
    }

    pub fn spans_to_json(&self) -> String {
        let arr: Vec<(usize, usize, Vec<&'static str>)> = self
            .spans
            .iter()
            .map(|s| (s.start, s.end, s.styles.to_names()))
            .collect();
        serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string())
    }

    pub fn from_db(text: String, spans_json: &str, max_chars: usize) -> Result<Self, String> {
        if text.chars().count() > max_chars {
            return Err("Invalid stored text".into());
        }
        let val: serde_json::Value =
            serde_json::from_str(spans_json).map_err(|_| "Invalid stored styles".to_string())?;
        let arr = val.as_array().ok_or("Invalid stored styles")?;
        let mut spans = Vec::with_capacity(arr.len());
        for item in arr {
            let tuple = item.as_array().ok_or("Invalid stored style")?;
            if tuple.len() != 3 {
                return Err("Invalid stored style".into());
            }
            let start = tuple[0]
                .as_u64()
                .ok_or("Invalid stored style")? as usize;
            let end = tuple[1]
                .as_u64()
                .ok_or("Invalid stored style")? as usize;
            let style_arr = tuple[2].as_array().ok_or("Invalid stored style")?;
            let mut st = InlineStyle::NONE;
            for name in style_arr {
                let s = name.as_str().ok_or("Invalid stored style")?;
                st = st.union(InlineStyle::from_name(s));
            }
            spans.push(StyleSpan::new(start, end, st));
        }
        Ok(Self::new(text, spans))
    }

    /// Export-compatible representation matching Python's `asdict(RichText)`.
    pub fn to_export_value(&self) -> ExportRichText {
        ExportRichText {
            text: self.text.clone(),
            spans: self
                .spans
                .iter()
                .map(|s| ExportStyleSpan {
                    start: s.start,
                    end: s.end,
                    styles: s.styles.to_names().into_iter().map(String::from).collect(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExportStyleSpan {
    pub start: usize,
    pub end: usize,
    pub styles: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExportRichText {
    pub text: String,
    pub spans: Vec<ExportStyleSpan>,
}

/// Incremental monotonic `RichText` builder that tracks `char_len` and coalesces
/// adjacent identical styles on append so [`Self::build_monotonic`] skips `BTreeMap`
/// sorting completely.
#[derive(Debug, Default, Clone)]
pub struct RichBuilder {
    text: String,
    char_len: usize,
    spans: Vec<StyleSpan>,
}

impl RichBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            text: String::with_capacity(bytes),
            char_len: 0,
            spans: Vec::new(),
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn spans(&self) -> &[StyleSpan] {
        &self.spans
    }

    pub fn char_len(&self) -> usize {
        self.char_len
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn push(&mut self, s: &str, style: InlineStyle) {
        if s.is_empty() {
            return;
        }
        let start = self.char_len;
        let added = s.chars().count();
        self.text.push_str(s);
        self.char_len += added;
        if !style.is_empty() && added > 0 {
            if let Some(last) = self.spans.last_mut() {
                if last.end == start && last.styles == style {
                    last.end = self.char_len;
                    return;
                }
            }
            self.spans.push(StyleSpan::new(start, self.char_len, style));
        }
    }

    pub fn push_rich(&mut self, part: &RichText) {
        if part.text.is_empty() {
            return;
        }
        let offset = self.char_len;
        self.text.push_str(&part.text);
        self.char_len += part.char_len();
        for sp in &part.spans {
            let s = sp.start + offset;
            let e = sp.end + offset;
            if let Some(last) = self.spans.last_mut() {
                if last.end == s && last.styles == sp.styles {
                    last.end = e;
                    continue;
                }
            }
            self.spans.push(StyleSpan::new(s, e, sp.styles));
        }
    }

    /// Snapshot the committed prefix combined with an optional gap, optional single space,
    /// and the active streaming segment in one flat pass without `BTreeMap` reconstruction.
    pub fn compose_with_tail(
        &self,
        gap: Option<&RichText>,
        insert_space: bool,
        tail: &RichText,
    ) -> RichText {
        let extra_bytes = gap.map_or(0, |g| g.text.len())
            + usize::from(insert_space)
            + tail.text.len();
        let extra_spans = gap.map_or(0, |g| g.spans.len()) + tail.spans.len();
        let mut text = String::with_capacity(self.text.len() + extra_bytes);
        text.push_str(&self.text);
        let mut spans = Vec::with_capacity(self.spans.len() + extra_spans);
        spans.extend_from_slice(&self.spans);
        let mut offset = self.char_len;

        let push_part = |part: &RichText,
                         text: &mut String,
                         spans: &mut Vec<StyleSpan>,
                         offset: &mut usize| {
            if part.text.is_empty() {
                return;
            }
            text.push_str(&part.text);
            for sp in &part.spans {
                let s = sp.start + *offset;
                let e = sp.end + *offset;
                if let Some(last) = spans.last_mut() {
                    if last.end == s && last.styles == sp.styles {
                        last.end = e;
                        continue;
                    }
                }
                spans.push(StyleSpan::new(s, e, sp.styles));
            }
            *offset += part.char_len();
        };

        if let Some(g) = gap {
            push_part(g, &mut text, &mut spans, &mut offset);
        } else if insert_space {
            text.push(' ');
            offset += 1;
        }
        push_part(tail, &mut text, &mut spans, &mut offset);
        RichText { text, spans }
    }

    /// Clone the current accumulated state as a `RichText` without re-sorting spans.
    pub fn snapshot(&self) -> RichText {
        RichText {
            text: self.text.clone(),
            spans: self.spans.clone(),
        }
    }

    /// Consume the builder and return a canonical `RichText` in O(1) without `BTreeMap` sorting.
    pub fn build_monotonic(self) -> RichText {
        RichText {
            text: self.text,
            spans: self.spans,
        }
    }

    /// Alias for [`Self::build_monotonic`].
    pub fn build(self) -> RichText {
        self.build_monotonic()
    }
}

pub fn char_range_to_bytes(text: &str, char_start: usize, char_end: usize) -> (usize, usize) {
    let mut b_start = text.len();
    let mut b_end = text.len();
    let mut found_start = char_start == 0;
    if found_start {
        b_start = 0;
    }
    if char_end == 0 {
        return (0, 0);
    }
    for (ci, (bi, ch)) in text.char_indices().enumerate() {
        if !found_start && ci == char_start {
            b_start = bi;
            found_start = true;
        }
        if ci + 1 == char_end {
            b_end = bi + ch.len_utf8();
            break;
        }
    }
    if !found_start {
        b_start = text.len();
    }
    if b_end < b_start {
        b_end = b_start;
    }
    (b_start, b_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_inline_style_bits_names_and_db_roundtrip() {
        assert_eq!(InlineStyle::BOLD.0, 1);
        assert_eq!(InlineStyle::ITALIC.0, 2);
        assert_eq!(InlineStyle::UNDERLINE.0, 4);
        assert_eq!(InlineStyle::HEADING.0, 8);
        assert_eq!(InlineStyle::ACCENT.0, 16);
        assert_eq!(InlineStyle::MUTED.0, 32);
        assert_eq!(InlineStyle::CODE.0, 64);
        assert_eq!(InlineStyle::CODE_BLOCK.0, 128);
        assert_eq!(InlineStyle::DIFF_ADD.0, 256);
        assert_eq!(InlineStyle::DIFF_DEL.0, 512);
        assert_eq!(InlineStyle::STRIKE.0, 1024);
        assert_eq!(InlineStyle::ALL_DISPLAY.0, 2047);

        let all_names = InlineStyle::ALL_DISPLAY.to_names();
        assert_eq!(
            all_names,
            vec![
                "bold",
                "italic",
                "underline",
                "heading",
                "accent",
                "muted",
                "code",
                "code_block",
                "diff_add",
                "diff_del",
                "strike",
            ]
        );
        assert_eq!(InlineStyle::from_names(all_names), InlineStyle::ALL_DISPLAY);

        let rt = RichText::new(
            "code add del strike",
            vec![
                StyleSpan::new(0, 4, InlineStyle::CODE_BLOCK),
                StyleSpan::new(5, 8, InlineStyle::DIFF_ADD),
                StyleSpan::new(9, 12, InlineStyle::DIFF_DEL.union(InlineStyle::STRIKE)),
                StyleSpan::new(13, 19, InlineStyle::STRIKE),
            ],
        );
        let json = rt.spans_to_json();
        let restored = RichText::from_db(rt.text.clone(), &json, 1000).unwrap();
        assert_eq!(restored, rt);
    }

    #[test]
    fn math_sup_sub_link_bits_preserve_legacy_bits_and_roundtrip() {
        assert_eq!(InlineStyle::MATH.0, 2048);
        assert_eq!(InlineStyle::SUP.0, 4096);
        assert_eq!(InlineStyle::SUB.0, 8192);
        assert_eq!(InlineStyle::LINK.0, 16384);
        assert_eq!(InlineStyle::ALL_EXTENDED.0, 32767);
        assert_eq!(
            InlineStyle::ALL_DISPLAY.intersection(
                InlineStyle::MATH
                    .union(InlineStyle::SUP)
                    .union(InlineStyle::SUB)
                    .union(InlineStyle::LINK)
            ),
            InlineStyle::NONE
        );

        let all_ext = InlineStyle::ALL_EXTENDED.to_names();
        assert_eq!(all_ext.len(), 15);
        assert_eq!(InlineStyle::from_names(all_ext), InlineStyle::ALL_EXTENDED);

        let rt = RichText::new(
            "E=mc2 ai docs",
            vec![
                StyleSpan::new(0, 5, InlineStyle::MATH),
                StyleSpan::new(4, 5, InlineStyle::SUP),
                StyleSpan::new(6, 8, InlineStyle::MATH),
                StyleSpan::new(7, 8, InlineStyle::SUB),
                StyleSpan::new(9, 13, InlineStyle::LINK),
            ],
        );
        assert_eq!(rt.spans.len(), 5);
        assert_eq!(rt.spans[1].styles, InlineStyle::MATH.union(InlineStyle::SUP));
        assert_eq!(rt.spans[3].styles, InlineStyle::MATH.union(InlineStyle::SUB));
        assert_eq!(rt.spans[4].styles, InlineStyle::LINK);

        let json = rt.spans_to_json();
        let restored = RichText::from_db(rt.text.clone(), &json, 1000).unwrap();
        assert_eq!(restored, rt);
    }

    #[test]
    fn rich_builder_build_monotonic_and_cursor_slice_match_canonical() {
        let mut builder = RichBuilder::with_capacity(64);
        builder.push("你好", InlineStyle::BOLD);
        builder.push("世界", InlineStyle::BOLD); // adjacent identical style coalesces
        builder.push(" ", InlineStyle::NONE);
        builder.push("Rust", InlineStyle::ITALIC);
        builder.push_rich(&RichText::new(
            "!",
            vec![StyleSpan::new(0, 1, InlineStyle::ITALIC)],
        ));
        let built = builder.build_monotonic();
        let canonical = RichText::new(
            "你好世界 Rust!",
            vec![
                StyleSpan::new(0, 2, InlineStyle::BOLD),
                StyleSpan::new(2, 4, InlineStyle::BOLD),
                StyleSpan::new(5, 9, InlineStyle::ITALIC),
                StyleSpan::new(9, 10, InlineStyle::ITALIC),
            ],
        );
        assert_eq!(built, canonical);
        assert_eq!(built.spans.len(), 2);
        assert_eq!(built.spans[0], StyleSpan::new(0, 4, InlineStyle::BOLD));
        assert_eq!(built.spans[1], StyleSpan::new(5, 10, InlineStyle::ITALIC));

        // Verify cursor-accelerated slice_bytes matches direct slice_bytes across UTF-8 segments
        let mut cb = 0usize;
        let mut cc = 0usize;
        let b1 = "你好".len();
        let b2 = "你好世界 ".len();
        let b3 = built.text.len();
        assert_eq!(
            built.slice_bytes_with_cursor(0, b1, &mut cb, &mut cc),
            built.slice_bytes(0, b1)
        );
        assert_eq!(
            built.slice_bytes_with_cursor(b1, b2, &mut cb, &mut cc),
            built.slice_bytes(b1, b2)
        );
        assert_eq!(
            built.slice_bytes_with_cursor(b2, b3, &mut cb, &mut cc),
            built.slice_bytes(b2, b3)
        );
    }
}
