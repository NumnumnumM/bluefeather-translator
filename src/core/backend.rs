//! Shared translation pipeline: document chunking, recursive splitting,
//! glossary literal protection, `<mtfN>` inline style alignment, `<think>`/`<answer>`
//! wrapper stripping, and throttled streaming callbacks.

use crate::core::cancel::CancelToken;
use crate::core::cloud::{should_use_vision, CloudClientPool};
pub use crate::core::cloud::VisionMode;
use crate::core::config::{validate_cloud_settings, ModelSettings};
use crate::core::document::{split_passage, translation_ranges};
use crate::core::glossary::{protect_literals, Glossary};
use crate::core::languages::{
    is_spaceless_language, is_word_char, language_label, resolve_target,
};
use crate::core::prompt::{build_instruction, normalize_prompt_template};
use crate::core::rich_text::{char_range_to_bytes, InlineStyle, RichBuilder, RichText, StyleSpan};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const MAX_SOURCE_CHARS: usize = 4000;
pub const MAX_DOCUMENT_CHARS: usize = 50_000;
pub const MAX_PROMPT_TOKENS: usize = 1500;
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MAX_STYLE_SPANS: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslationError {
    Cancelled,
    Content(String),
    Limit(String),
    VisionUnsupported(String),
    Other(String),
}

impl TranslationError {
    pub fn message(&self) -> &str {
        match self {
            Self::Cancelled => "已取消翻译。",
            Self::Content(m)
            | Self::Limit(m)
            | Self::VisionUnsupported(m)
            | Self::Other(m) => m,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    pub fn is_vision_unsupported(&self) -> bool {
        matches!(self, Self::VisionUnsupported(_))
    }
}

impl std::fmt::Display for TranslationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

pub fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), TranslationError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        Err(TranslationError::Cancelled)
    } else {
        Ok(())
    }
}

/// Throttle streaming UI callbacks to ~20 Hz (50ms) and strip `<think>`/`<answer>` wrappers.
pub struct PartialThrottler<'a> {
    callback: Option<&'a mut dyn FnMut(&str)>,
    last_update: Option<Instant>,
    previous: String,
}

impl<'a> PartialThrottler<'a> {
    pub fn new(callback: Option<&'a mut dyn FnMut(&str)>) -> Self {
        Self {
            callback,
            last_update: None,
            previous: String::new(),
        }
    }

    pub fn push(&mut self, full_text: &str, final_frame: bool) {
        if self.callback.is_none() {
            return;
        }
        let now = Instant::now();
        if !final_frame
            && self
                .last_update
                .is_some_and(|t| now.duration_since(t) < Duration::from_millis(50))
        {
            return;
        }
        let visible = visible_partial(full_text);
        self.emit_visible(&visible, final_frame, now);
    }

    /// Push pre-filtered visible text (e.g. from [`ThinkAnswerFilter::visible`])
    /// without re-scanning the raw accumulated stream for `<think>`/`<answer>` tags.
    pub fn push_visible(&mut self, visible: &str, final_frame: bool) {
        if self.callback.is_none() {
            return;
        }
        let now = Instant::now();
        if !final_frame
            && self
                .last_update
                .is_some_and(|t| now.duration_since(t) < Duration::from_millis(50))
        {
            return;
        }
        self.emit_visible(visible, final_frame, now);
    }

    fn emit_visible(&mut self, raw_visible: &str, final_frame: bool, now: Instant) {
        let visible = if final_frame {
            raw_visible.trim_end()
        } else {
            raw_visible
        };
        if visible.is_empty() {
            return;
        }
        if visible != self.previous {
            if let Some(cb) = self.callback.as_mut() {
                cb(visible);
            }
            self.previous.clear();
            self.previous.push_str(visible);
            self.last_update = Some(now);
        }
    }
}

/// Find an ASCII case-insensitive literal tag inside `haystack`, returning its byte offset.
fn find_ascii_tag_icase(haystack: &str, needle_lower: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    for i in 0..=(h.len() - n.len()) {
        if h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return Some(i);
        }
    }
    None
}

/// Strip a trailing incomplete ASCII tag prefix (case-insensitive) from `s`, e.g. `"你好<th"`
/// while streaming `<think>` or `</answer>` across arbitrary token boundaries.
fn strip_trailing_partial_tag<'a>(s: &'a str, tags_lower: &[&str]) -> &'a str {
    let bytes = s.as_bytes();
    let mut best_cut = s.len();
    for tag in tags_lower {
        let max_len = tag.len().min(bytes.len());
        for len in (1..=max_len).rev() {
            let start = bytes.len() - len;
            if s.is_char_boundary(start) && bytes[start..].eq_ignore_ascii_case(&tag.as_bytes()[..len]) {
                if start < best_cut {
                    best_cut = start;
                }
                break;
            }
        }
    }
    &s[..best_cut]
}

/// Remove all `<think>...</think>` blocks (case-insensitive, including orphan leading `</think>`
/// from prompt-prefilled reasoning templates and unclosed trailing `<think>` blocks).
fn strip_think_blocks(raw: &str, streaming: bool) -> String {
    let mut rest = raw;

    // Handle prompt-prefilled `<think>` templates where assistant output starts with reasoning
    // text and emits an orphan `</think>` before any `<think>`.
    if let Some(close_idx) = find_ascii_tag_icase(rest, "</think>") {
        let open_before = find_ascii_tag_icase(&rest[..close_idx], "<think>");
        if open_before.is_none() {
            rest = &rest[close_idx + "</think>".len()..];
        }
    }

    let mut out = String::with_capacity(rest.len());
    let mut cursor = 0usize;
    while cursor < rest.len() {
        let slice = &rest[cursor..];
        let Some(open_rel) = find_ascii_tag_icase(slice, "<think>") else {
            out.push_str(slice);
            break;
        };
        out.push_str(&slice[..open_rel]);
        let after_open = cursor + open_rel + "<think>".len();
        if let Some(close_rel) = find_ascii_tag_icase(&rest[after_open..], "</think>") {
            cursor = after_open + close_rel + "</think>".len();
        } else {
            // Unclosed `<think>...` extends to the end of the current buffer: hide completely.
            break;
        }
    }

    if streaming {
        let trimmed = strip_trailing_partial_tag(&out, &["<think>", "</think>"]);
        return trimmed.to_string();
    }
    out
}

/// Returns `true` when `raw` currently has an unclosed `<think>` block (or partial `<think`
/// opening prefix before any visible output), useful for surfacing "模型正在思考…" in the UI.
pub fn is_inside_think_block(raw: &str) -> bool {
    let trimmed = raw.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.len() < "<think>".len()
        && "<think>".as_bytes()[..trimmed.len()].eq_ignore_ascii_case(trimmed.as_bytes())
    {
        return true;
    }
    let mut cursor = 0usize;
    while cursor < raw.len() {
        let slice = &raw[cursor..];
        let Some(open_rel) = find_ascii_tag_icase(slice, "<think>") else {
            return false;
        };
        let after_open = cursor + open_rel + "<think>".len();
        if let Some(close_rel) = find_ascii_tag_icase(&raw[after_open..], "</think>") {
            cursor = after_open + close_rel + "</think>".len();
        } else {
            return true;
        }
    }
    false
}

/// Strip `<think>...</think>` and `<answer>...</answer>` without exposing partial tags.
pub fn visible_partial(raw: &str) -> String {
    let no_think = strip_think_blocks(raw, true);
    let text = no_think.trim_start();
    if text.is_empty() {
        return String::new();
    }
    if text.len() < "<answer>".len()
        && "<answer>".as_bytes()[..text.len()].eq_ignore_ascii_case(text.as_bytes())
    {
        return String::new();
    }
    if text.len() >= "<answer>".len() && text.as_bytes()[.."<answer>".len()].eq_ignore_ascii_case(b"<answer>") {
        let after_open = &text["<answer>".len()..];
        let body = if let Some(close_idx) = find_ascii_tag_icase(after_open, "</answer>") {
            &after_open[..close_idx]
        } else {
            strip_trailing_partial_tag(after_open, &["</answer>"])
        };
        return body.to_string();
    }
    strip_trailing_partial_tag(text, &["<answer>", "</answer>"]).to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnswerStage {
    Leading,
    InAnswer,
    AfterAnswer,
    Plain,
}

/// Incremental $O(N)$ streaming state machine stripping `<think>...</think>` and
/// `<answer>...</answer>` wrappers across arbitrary token boundaries with zero
/// heap allocation during reasoning bursts.
///
/// Supports backtracking via [`Self::reset`] + [`Self::push_delta`] when a cumulative
/// snapshot provider (e.g. Qwen-MT) revises an earlier prefix.
#[derive(Debug, Clone)]
pub struct ThinkAnswerFilter {
    in_think: bool,
    saw_open_think: bool,
    handled_orphan_close: bool,
    s1_pending: String,
    answer_stage: AnswerStage,
    s2_pending: String,
    visible_out: String,
}

impl Default for ThinkAnswerFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl ThinkAnswerFilter {
    pub fn new() -> Self {
        Self {
            in_think: false,
            saw_open_think: false,
            handled_orphan_close: false,
            s1_pending: String::new(),
            answer_stage: AnswerStage::Leading,
            s2_pending: String::new(),
            visible_out: String::new(),
        }
    }

    /// Reset all state (used when a cumulative stream revises an earlier prefix).
    pub fn reset(&mut self) {
        self.in_think = false;
        self.saw_open_think = false;
        self.handled_orphan_close = false;
        self.s1_pending.clear();
        self.answer_stage = AnswerStage::Leading;
        self.s2_pending.clear();
        self.visible_out.clear();
    }

    fn reset_stage2(&mut self) {
        self.answer_stage = AnswerStage::Leading;
        self.s2_pending.clear();
        self.visible_out.clear();
    }

    /// Feed an incremental UTF-8 delta in $O(|\text{delta}|)$ time.
    pub fn push_delta(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        // Fast path: inside `<think>` with no pending `<` prefix and no `<` in `delta`
        // -> discard the entire reasoning token with zero allocation.
        if self.in_think && self.s1_pending.is_empty() && !delta.as_bytes().contains(&b'<') {
            return;
        }
        // Fast path: in normal state with no pending partial tag and no `<` in `delta`
        // -> push directly to Stage 2.
        if !self.in_think && self.s1_pending.is_empty() && !delta.as_bytes().contains(&b'<') {
            self.push_stage2(delta);
            return;
        }

        let mut rest = delta;
        // If we already have a small partial `<...` buffer, feed bytes until it resolves or stalls.
        while !self.s1_pending.is_empty() && !rest.is_empty() {
            let take = rest.len().min(8usize.saturating_sub(self.s1_pending.len()).max(1));
            let mut end = take;
            while end < rest.len() && !rest.is_char_boundary(end) {
                end += 1;
            }
            self.s1_pending.push_str(&rest[..end]);
            rest = &rest[end..];
            self.drain_stage1_pending();
        }

        // Process remaining `rest` without copying non-tag spans into `s1_pending`.
        while !rest.is_empty() {
            if self.in_think {
                match rest.as_bytes().iter().position(|&b| b == b'<') {
                    None => break,
                    Some(lt) => {
                        let tail = &rest[lt..];
                        if tail.len() >= "</think>".len() {
                            if tail.as_bytes()[.."</think>".len()]
                                .eq_ignore_ascii_case(b"</think>")
                            {
                                self.in_think = false;
                                rest = &tail["</think>".len()..];
                            } else {
                                rest = &tail[1..];
                            }
                        } else if "</think>".as_bytes()[..tail.len()]
                            .eq_ignore_ascii_case(tail.as_bytes())
                        {
                            self.s1_pending.push_str(tail);
                            break;
                        } else {
                            rest = &tail[1..];
                        }
                    }
                }
            } else {
                match rest.as_bytes().iter().position(|&b| b == b'<') {
                    None => {
                        self.push_stage2(rest);
                        break;
                    }
                    Some(lt) => {
                        if lt > 0 {
                            self.push_stage2(&rest[..lt]);
                        }
                        let tail = &rest[lt..];
                        if tail.len() >= "<think>".len()
                            && tail.as_bytes()[.."<think>".len()]
                                .eq_ignore_ascii_case(b"<think>")
                        {
                            self.in_think = true;
                            self.saw_open_think = true;
                            rest = &tail["<think>".len()..];
                        } else if tail.len() >= "</think>".len()
                            && tail.as_bytes()[.."</think>".len()]
                                .eq_ignore_ascii_case(b"</think>")
                        {
                            if !self.saw_open_think && !self.handled_orphan_close {
                                self.handled_orphan_close = true;
                                self.reset_stage2();
                            } else {
                                self.push_stage2(&tail[.."</think>".len()]);
                            }
                            rest = &tail["</think>".len()..];
                        } else if Self::is_think_tag_prefix(tail) {
                            self.s1_pending.push_str(tail);
                            break;
                        } else {
                            self.push_stage2("<");
                            rest = &tail[1..];
                        }
                    }
                }
            }
        }
    }

    #[inline]
    fn is_think_tag_prefix(s: &str) -> bool {
        let b = s.as_bytes();
        (!b.is_empty()
            && b.len() < "<think>".len()
            && "<think>".as_bytes()[..b.len()].eq_ignore_ascii_case(b))
            || (!b.is_empty()
                && b.len() < "</think>".len()
                && "</think>".as_bytes()[..b.len()].eq_ignore_ascii_case(b))
    }

    fn drain_stage1_pending(&mut self) {
        let buf = std::mem::take(&mut self.s1_pending);
        let mut idx = 0usize;
        while idx < buf.len() {
            let tail = &buf[idx..];
            if self.in_think {
                let Some(lt) = tail.as_bytes().iter().position(|&b| b == b'<') else {
                    break;
                };
                idx += lt;
                let tail = &buf[idx..];
                if tail.len() >= "</think>".len() {
                    if tail.as_bytes()[.."</think>".len()].eq_ignore_ascii_case(b"</think>") {
                        self.in_think = false;
                        idx += "</think>".len();
                    } else {
                        idx += 1;
                    }
                } else if "</think>".as_bytes()[..tail.len()]
                    .eq_ignore_ascii_case(tail.as_bytes())
                {
                    self.s1_pending.push_str(tail);
                    break;
                } else {
                    idx += 1;
                }
            } else {
                let Some(lt) = tail.as_bytes().iter().position(|&b| b == b'<') else {
                    self.push_stage2(tail);
                    break;
                };
                if lt > 0 {
                    self.push_stage2(&tail[..lt]);
                    idx += lt;
                }
                let tail = &buf[idx..];
                if tail.len() >= "<think>".len()
                    && tail.as_bytes()[.."<think>".len()].eq_ignore_ascii_case(b"<think>")
                {
                    self.in_think = true;
                    self.saw_open_think = true;
                    idx += "<think>".len();
                } else if tail.len() >= "</think>".len()
                    && tail.as_bytes()[.."</think>".len()].eq_ignore_ascii_case(b"</think>")
                {
                    if !self.saw_open_think && !self.handled_orphan_close {
                        self.handled_orphan_close = true;
                        self.reset_stage2();
                    } else {
                        self.push_stage2(&tail[.."</think>".len()]);
                    }
                    idx += "</think>".len();
                } else if Self::is_think_tag_prefix(tail) {
                    self.s1_pending.push_str(tail);
                    break;
                } else {
                    self.push_stage2("<");
                    idx += 1;
                }
            }
        }
    }

    fn push_stage2(&mut self, mut chunk: &str) {
        while !chunk.is_empty() {
            match self.answer_stage {
                AnswerStage::AfterAnswer => return,
                AnswerStage::Plain => {
                    self.visible_out.push_str(chunk);
                    return;
                }
                AnswerStage::Leading => {
                    if self.s2_pending.is_empty() {
                        chunk = chunk.trim_start();
                        if chunk.is_empty() {
                            return;
                        }
                    }
                    let need = "<answer>".len().saturating_sub(self.s2_pending.len());
                    let mut take = chunk.len().min(need);
                    while take < chunk.len() && !chunk.is_char_boundary(take) {
                        take += 1;
                    }
                    self.s2_pending.push_str(&chunk[..take]);
                    chunk = &chunk[take..];

                    let pb = self.s2_pending.as_bytes();
                    if pb.len() == "<answer>".len() && pb.eq_ignore_ascii_case(b"<answer>") {
                        self.s2_pending.clear();
                        self.answer_stage = AnswerStage::InAnswer;
                    } else if pb.len() < "<answer>".len()
                        && "<answer>".as_bytes()[..pb.len()].eq_ignore_ascii_case(pb)
                    {
                        // Wait for more bytes to decide if this starts with `<answer>`.
                    } else {
                        self.visible_out.push_str(&self.s2_pending);
                        self.s2_pending.clear();
                        self.answer_stage = AnswerStage::Plain;
                    }
                }
                AnswerStage::InAnswer => {
                    if !self.s2_pending.is_empty() {
                        let need = "</answer>".len().saturating_sub(self.s2_pending.len()).max(1);
                        let mut take = chunk.len().min(need);
                        while take < chunk.len() && !chunk.is_char_boundary(take) {
                            take += 1;
                        }
                        self.s2_pending.push_str(&chunk[..take]);
                        chunk = &chunk[take..];
                        self.drain_stage2_answer_pending();
                        continue;
                    }
                    match chunk.as_bytes().iter().position(|&b| b == b'<') {
                        None => {
                            self.visible_out.push_str(chunk);
                            return;
                        }
                        Some(lt) => {
                            if lt > 0 {
                                self.visible_out.push_str(&chunk[..lt]);
                            }
                            let tail = &chunk[lt..];
                            if tail.len() >= "</answer>".len()
                                && tail.as_bytes()[.."</answer>".len()]
                                    .eq_ignore_ascii_case(b"</answer>")
                            {
                                self.answer_stage = AnswerStage::AfterAnswer;
                                return;
                            } else if tail.len() < "</answer>".len()
                                && "</answer>".as_bytes()[..tail.len()]
                                    .eq_ignore_ascii_case(tail.as_bytes())
                            {
                                self.s2_pending.push_str(tail);
                                return;
                            } else {
                                self.visible_out.push('<');
                                chunk = &tail[1..];
                            }
                        }
                    }
                }
            }
        }
    }

    fn drain_stage2_answer_pending(&mut self) {
        let buf = std::mem::take(&mut self.s2_pending);
        let mut idx = 0usize;
        while idx < buf.len() {
            let tail = &buf[idx..];
            let Some(lt) = tail.as_bytes().iter().position(|&b| b == b'<') else {
                self.visible_out.push_str(tail);
                break;
            };
            if lt > 0 {
                self.visible_out.push_str(&tail[..lt]);
                idx += lt;
            }
            let tail = &buf[idx..];
            if tail.len() >= "</answer>".len()
                && tail.as_bytes()[.."</answer>".len()].eq_ignore_ascii_case(b"</answer>")
            {
                self.answer_stage = AnswerStage::AfterAnswer;
                break;
            } else if tail.len() < "</answer>".len()
                && "</answer>".as_bytes()[..tail.len()].eq_ignore_ascii_case(tail.as_bytes())
            {
                self.s2_pending.push_str(tail);
                break;
            } else {
                self.visible_out.push('<');
                idx += 1;
            }
        }
    }

    /// Return the current streaming-safe visible slice with zero allocation ($O(1)$).
    pub fn visible(&self) -> &str {
        match self.answer_stage {
            AnswerStage::Leading => "",
            AnswerStage::InAnswer | AnswerStage::AfterAnswer => &self.visible_out,
            AnswerStage::Plain => {
                strip_trailing_partial_tag(&self.visible_out, &["<answer>", "</answer>"])
            }
        }
    }

    /// Returns `true` when currently inside an unclosed `<think>` block or buffering an
    /// initial partial `<think` opening prefix before any visible output.
    pub fn is_inside_think(&self) -> bool {
        if self.in_think {
            return true;
        }
        !self.saw_open_think
            && !self.handled_orphan_close
            && self.answer_stage == AnswerStage::Leading
            && self.s2_pending.is_empty()
            && !self.s1_pending.is_empty()
            && self.s1_pending.len() < "<think>".len()
            && "<think>".as_bytes()[..self.s1_pending.len()]
                .eq_ignore_ascii_case(self.s1_pending.as_bytes())
    }
}

pub fn clean_translation_text(content: &str) -> Result<String, TranslationError> {
    let no_think = strip_think_blocks(content, false);
    let mut translation = no_think.trim();
    if translation.len() >= "<answer>".len()
        && translation.as_bytes()[.."<answer>".len()].eq_ignore_ascii_case(b"<answer>")
    {
        let after_open = &translation["<answer>".len()..];
        translation = match find_ascii_tag_icase(after_open, "</answer>") {
            Some(idx) => after_open[..idx].trim(),
            None => after_open.trim(),
        };
    }
    if translation.is_empty() {
        Err(TranslationError::Content(
            "模型未生成译文，请重新选择文字后再试。".into(),
        ))
    } else {
        Ok(translation.to_string())
    }
}

#[derive(Default)]
pub struct IncrementalCallbacks<'a> {
    pub on_partial: Option<&'a mut dyn FnMut(RichText)>,
    pub on_progress: Option<&'a mut dyn FnMut(RichText, usize, usize)>,
    pub on_segment: Option<&'a mut dyn FnMut(RichText, RichText)>,
}


/// Engine trait implemented by `LlamaCppBackend`, `CloudBackend`, and test fixtures.
pub trait TranslationEngine {
    fn complete_instruction(
        &self,
        instruction: &str,
        temperature: f32,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError>;

    /// Returns `true` when this engine is backed by a cloud HTTP API capable of
    /// concurrent batch requests (used by document/subtitle batch pipelines).
    fn is_cloud_concurrent(&self) -> bool {
        false
    }

    /// Returns `true` when this engine supports direct multimodal Vision-LLM screenshot
    /// translation under `mode`. Defaults to `false` (e.g. local GGUF text-only engine).
    fn supports_vision(&self, _mode: VisionMode) -> bool {
        false
    }

    /// Directly translate a PNG screenshot via multimodal Vision-LLM with streaming callbacks.
    /// Defaults to `Err(TranslationError::VisionUnsupported(_))` so local text-only engines
    /// transparently fall back to OCR + text translation.
    fn stream_translate_image(
        &self,
        _png_bytes: &[u8],
        _target: &str,
        _tone: Option<&str>,
        _glossary: Option<&Glossary>,
        _cancel: Option<&AtomicBool>,
        _on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        Err(TranslationError::VisionUnsupported(
            "当前本地引擎不支持多模态图片直译，将自动回退至 OCR 识别翻译。".into(),
        ))
    }

    fn translate_plain(
        &self,
        text: &str,
        target: &str,
        template: Option<&str>,
        hints: &str,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        let source = validated_source(text)?;
        let code = resolve_target(source, target).map_err(TranslationError::Other)?;
        let target_name = language_label(&code).unwrap_or("简体中文");
        let instruction = build_instruction(source, target_name, template, hints, false);
        let temp = if hints.is_empty() { 0.7 } else { 0.0 };
        self.complete_instruction(&instruction, temp, cancel, on_partial)
    }

    fn translate_rich(
        &self,
        content: &RichText,
        target: &str,
        glossary: Option<&Glossary>,
        prompt_template: Option<&str>,
        cancel: Option<&AtomicBool>,
        mut on_partial: Option<&mut dyn FnMut(RichText)>,
    ) -> Result<RichText, TranslationError> {
        let tpl = normalize_prompt_template(prompt_template).map_err(TranslationError::Other)?;
        let content = content.strip();
        let target_code =
            resolve_target(&content.text, target).map_err(TranslationError::Other)?;
        if glossary.is_none() && !content.text.contains("⟦ASS") {
            return self.translate_rich_chunk(
                &content,
                &target_code,
                tpl.as_deref(),
                "",
                cancel,
                on_partial,
            );
        }
        let protected = protect_literals(&content, glossary, &target_code, true);
        if !protected.active() {
            return self.translate_rich_chunk(
                &content,
                &target_code,
                tpl.as_deref(),
                "",
                cancel,
                on_partial,
            );
        }
        if !protected.has_prose() {
            return Ok(protected
                .restore(&protected.content)
                .unwrap_or(protected.original));
        }
        let hints = protected.hint();
        let has_partial = on_partial.is_some();
        let mut emit_protected = |partial_rt: RichText| {
            if let Some(cb) = on_partial.as_mut() {
                let restored = protected.restore_streaming_partial(&partial_rt);
                if !restored.text.is_empty() {
                    cb(restored);
                }
            }
        };
        let partial_arg: Option<&mut dyn FnMut(RichText)> = if has_partial {
            Some(&mut emit_protected)
        } else {
            None
        };
        match self.translate_rich_chunk(
            &protected.content,
            &target_code,
            tpl.as_deref(),
            &hints,
            cancel,
            partial_arg,
        ) {
            Ok(translated) => {
                if let Some(restored) = protected.restore(&translated) {
                    return Ok(restored);
                }
            }
            Err(TranslationError::Content(_)) => {}
            Err(e) => return Err(e),
        }
        let mut last_err: Option<TranslationError> = None;
        let fallback = protected.translate_fallback(|piece| {
            self.translate_rich_chunk(&piece, &target_code, tpl.as_deref(), "", cancel, None)
                .map_err(|e| {
                    let msg = e.message().to_string();
                    last_err = Some(e);
                    msg
                })
        });
        match fallback {
            Ok(rt) => Ok(rt),
            Err(msg) => Err(last_err.unwrap_or(TranslationError::Other(msg))),
        }
    }

    fn translate_rich_chunk(
        &self,
        content: &RichText,
        target: &str,
        template: Option<&str>,
        hints: &str,
        cancel: Option<&AtomicBool>,
        mut on_partial: Option<&mut dyn FnMut(RichText)>,
    ) -> Result<RichText, TranslationError> {
        let content = content.strip();
        let source = validated_source(&content.text)?;
        if content.spans.is_empty() {
            let has_partial = on_partial.is_some();
            let mut emit_wrapper = |s: &str| {
                if let Some(cb) = on_partial.as_mut() {
                    cb(RichText::plain(s));
                }
            };
            let partial_arg: Option<&mut dyn FnMut(&str)> = if has_partial {
                Some(&mut emit_wrapper)
            } else {
                None
            };
            let res =
                self.translate_plain(source, target, template, hints, cancel, partial_arg)?;
            return Ok(RichText::plain(res));
        }

        let shared = shared_styles(&content);
        let extras: Vec<StyleSpan> = content
            .spans
            .iter()
            .filter_map(|sp| {
                let diff = sp.styles.difference(shared);
                if diff.is_empty() {
                    return None;
                }
                let (bs, be) = char_range_to_bytes(&content.text, sp.start, sp.end);
                if content.text[bs..be].trim().is_empty() {
                    return None;
                }
                Some(StyleSpan::new(sp.start, sp.end, diff))
            })
            .collect();

        if !extras.is_empty() && extras.len() <= MAX_STYLE_SPANS && !contains_style_name(source) {
            let fragment = marked_source(source, &extras);
            let target_name = language_label(target).unwrap_or("简体中文");
            let instruction = build_instruction(&fragment, target_name, template, hints, true);
            let marked_res = {
                let has_partial = on_partial.is_some();
                let mut emit_marked = |s: &str| {
                    if let Some(cb) = on_partial.as_mut() {
                        let streamed = parse_marked_streaming_partial(s, &extras, shared);
                        if !streamed.text.is_empty() {
                            cb(streamed);
                        }
                    }
                };
                let partial_arg: Option<&mut dyn FnMut(&str)> = if has_partial {
                    Some(&mut emit_marked)
                } else {
                    None
                };
                self.complete_instruction(&instruction, 0.0, cancel, partial_arg)
            };
            match marked_res {
                Ok(marked) => {
                    if let Some(parsed) = parse_marked(&marked, source, &extras, target) {
                        return Ok(apply_shared_styles(parsed, shared));
                    }
                }
                Err(TranslationError::Content(_)) => {}
                Err(e) => return Err(e),
            }
        }

        let has_partial = on_partial.is_some();
        let mut emit_wrapper = |s: &str| {
            if let Some(cb) = on_partial.as_mut() {
                cb(apply_shared_styles(RichText::plain(s), shared));
            }
        };
        let partial_arg: Option<&mut dyn FnMut(&str)> = if has_partial {
            Some(&mut emit_wrapper)
        } else {
            None
        };
        let translated =
            self.translate_plain(source, target, template, hints, cancel, partial_arg)?;
        Ok(apply_shared_styles(RichText::plain(translated), shared))
    }

    fn translate_incrementally(
        &self,
        content: &RichText,
        target: &str,
        glossary: Option<&Glossary>,
        prompt_template: Option<&str>,
        cancel: Option<&AtomicBool>,
        mut cb: IncrementalCallbacks<'_>,
    ) -> Result<RichText, TranslationError> {
        check_cancelled(cancel)?;
        let text = &content.text;
        if text.trim().is_empty() {
            return Err(TranslationError::Other("请先选中要翻译的文字。".into()));
        }
        if text.chars().count() > MAX_DOCUMENT_CHARS {
            return Err(TranslationError::Other(format!(
                "一次最多翻译 {MAX_DOCUMENT_CHARS} 个字符，请缩短选区。"
            )));
        }

        let mut pending: VecDeque<(usize, usize)> = translation_ranges(text).into();
        if pending.is_empty() {
            return Ok(content.clone());
        }
        let target_code = if target == "auto" {
            let prose: String = pending
                .iter()
                .map(|&(s, e)| &text[s..e])
                .collect::<Vec<_>>()
                .join("\n");
            resolve_target(&prose, "auto").map_err(TranslationError::Other)?
        } else {
            resolve_target(text, target).map_err(TranslationError::Other)?
        };

        let mut total = pending.len();
        let mut completed = 0usize;
        let mut cursor = 0usize;
        let mut slice_cursor_byte = 0usize;
        let mut slice_cursor_char = 0usize;
        let mut committed = RichBuilder::with_capacity(text.len());

        while let Some((start, end)) = pending.pop_front() {
            check_cancelled(cancel)?;
            // Pre-slice gap (if any) and active segment once per segment rather than on every 50ms frame.
            let gap = (cursor < start).then(|| {
                content.slice_bytes_with_cursor(
                    cursor,
                    start,
                    &mut slice_cursor_byte,
                    &mut slice_cursor_char,
                )
            });
            let slice = content.slice_bytes_with_cursor(
                start,
                end,
                &mut slice_cursor_byte,
                &mut slice_cursor_char,
            );

            let result = {
                let has_partial = cb.on_partial.is_some();
                let mut partial_fn = |piece: RichText| {
                    if cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                        return;
                    }
                    if let Some(ref mut on_p) = cb.on_partial {
                        let insert_space = gap.is_none()
                            && !committed.is_empty()
                            && split_needs_space(committed.text(), &piece.text, &target_code);
                        on_p(committed.compose_with_tail(gap.as_ref(), insert_space, &piece));
                    }
                };
                let partial_opt: Option<&mut dyn FnMut(RichText)> = if has_partial {
                    Some(&mut partial_fn)
                } else {
                    None
                };
                self.translate_rich(
                    &slice,
                    &target_code,
                    glossary,
                    prompt_template,
                    cancel,
                    partial_opt,
                )
            };

            let translated = match result {
                Ok(t) => t,
                Err(TranslationError::Limit(msg)) => {
                    if let Some([left, right]) = split_passage(text, start, end) {
                        pending.push_front(right);
                        pending.push_front(left);
                        total += 1;
                        if let Some(ref mut on_p) = cb.on_partial {
                            on_p(committed.snapshot());
                        }
                        continue;
                    }
                    return Err(TranslationError::Limit(msg));
                }
                Err(e) => return Err(e),
            };

            check_cancelled(cancel)?;
            if let Some(ref g) = gap {
                committed.push_rich(g);
            } else if !committed.is_empty()
                && split_needs_space(committed.text(), &translated.text, &target_code)
            {
                committed.push(" ", InlineStyle::NONE);
            }
            committed.push_rich(&translated);
            cursor = end;
            completed += 1;

            if let Some(ref mut on_seg) = cb.on_segment {
                on_seg(slice, translated);
            }
            if pending.is_empty() && cursor < text.len() {
                let tail = content.slice_bytes_with_cursor(
                    cursor,
                    text.len(),
                    &mut slice_cursor_byte,
                    &mut slice_cursor_char,
                );
                committed.push_rich(&tail);
            }
            if total > 1 {
                if let Some(ref mut on_prog) = cb.on_progress {
                    on_prog(committed.snapshot(), completed, total);
                }
            }
        }
        check_cancelled(cancel)?;
        Ok(committed.build_monotonic())
    }
}

/// Facade over the active translation profile (`local` GGUF vs `cloud` OpenAI-compatible API)
/// that checks Vision-LLM eligibility and dispatches streaming multimodal screenshot translation
/// through a shared [`CloudClientPool`].
pub struct TranslationBackend<'a> {
    settings: &'a ModelSettings,
    cloud_pool: &'a CloudClientPool,
    timeout_secs: u32,
    cancel_token: Option<CancelToken>,
}

impl<'a> TranslationBackend<'a> {
    pub fn new(settings: &'a ModelSettings, cloud_pool: &'a CloudClientPool) -> Self {
        Self {
            settings,
            cloud_pool,
            timeout_secs: 120,
            cancel_token: None,
        }
    }

    pub fn with_timeout_secs(mut self, timeout_secs: u32) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    pub fn with_cancel_token(mut self, token: CancelToken) -> Self {
        self.cancel_token = Some(token);
        self
    }

    /// Returns `true` if the active backend is a configured cloud profile eligible for
    /// Vision-LLM direct screenshot translation under `mode` (always `false` for the local
    /// GGUF engine, when `mode == VisionMode::Off`, or when cloud credentials are unavailable).
    pub fn supports_vision(&self, mode: VisionMode) -> bool {
        if self.settings.backend != "cloud" {
            return false;
        }
        if self.settings.cloud.credential_unavailable
            || self.settings.cloud.base_url.trim().is_empty()
        {
            return false;
        }
        should_use_vision(mode, &self.settings.cloud.model)
    }

    /// Stream direct multimodal screenshot translation via [`CloudClientPool`].
    ///
    /// Returns `Err(TranslationError::VisionUnsupported(_))` cleanly when the local GGUF engine
    /// is active, when `mode` disables vision for the active model, or when the remote endpoint
    /// rejects multimodal `image_url` inputs.
    #[allow(clippy::too_many_arguments)]
    pub fn stream_translate_image(
        &self,
        mode: VisionMode,
        png_bytes: &[u8],
        target: &str,
        tone: Option<&str>,
        glossary: Option<&Glossary>,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        check_cancelled(cancel)?;
        if self.settings.backend != "cloud" {
            return Err(TranslationError::VisionUnsupported(
                "当前为本地 GGUF 引擎，不支持多模态图片直译，将自动回退至 OCR 识别翻译。".into(),
            ));
        }
        if !should_use_vision(mode, &self.settings.cloud.model) {
            return Err(TranslationError::VisionUnsupported(format!(
                "当前模型「{}」未启用多模态图片直译，将自动回退至 OCR 识别翻译。",
                self.settings.cloud.model
            )));
        }
        let validated =
            validate_cloud_settings(&self.settings.cloud).map_err(TranslationError::Other)?;
        let mut cloud = self
            .cloud_pool
            .backend_with_settings(&validated, self.timeout_secs)?;
        if let Some(ref tok) = self.cancel_token {
            cloud = cloud.with_cancel_token(tok.clone());
        }
        cloud.stream_translate_image(png_bytes, target, tone, glossary, cancel, on_partial)
    }

    /// Recognize a mathematical formula from a PNG screenshot as LaTeX using a vision-capable
    /// cloud model when offline `PaddleOCR-VL-1.8` is not installed.
    pub fn recognize_formula_image(
        &self,
        mode: VisionMode,
        png_bytes: &[u8],
        cancel: Option<&AtomicBool>,
    ) -> Result<String, TranslationError> {
        check_cancelled(cancel)?;
        if self.settings.backend != "cloud" {
            return Err(TranslationError::VisionUnsupported(
                "当前为本地 GGUF 引擎，不支持云端视觉公式识别。".into(),
            ));
        }
        if !should_use_vision(mode, &self.settings.cloud.model) {
            return Err(TranslationError::VisionUnsupported(format!(
                "当前模型「{}」未启用多模态视觉识别。",
                self.settings.cloud.model
            )));
        }
        let validated =
            validate_cloud_settings(&self.settings.cloud).map_err(TranslationError::Other)?;
        let mut cloud = self.cloud_pool.backend(
            &validated.base_url,
            &validated.model,
            &validated.api_key,
            self.timeout_secs,
        )?;
        if let Some(ref tok) = self.cancel_token {
            cloud = cloud.with_cancel_token(tok.clone());
        }
        cloud.recognize_formula_image(png_bytes, cancel)
    }
}

pub(crate) fn validated_source(text: &str) -> Result<&str, TranslationError> {
    let source = text.trim();
    if source.is_empty() {
        return Err(TranslationError::Other("请先选中要翻译的文字。".into()));
    }
    if source.chars().count() > MAX_SOURCE_CHARS {
        return Err(TranslationError::Limit(format!(
            "单段最多翻译 {MAX_SOURCE_CHARS} 个字符，请缩短选区。"
        )));
    }
    Ok(source)
}

fn shared_styles(content: &RichText) -> InlineStyle {
    let mut shared = InlineStyle::ALL;
    let mut end = 0usize;
    let total = content.char_len();
    for sp in &content.spans {
        let (bs_gap, be_gap) = char_range_to_bytes(&content.text, end, sp.start);
        if !content.text[bs_gap..be_gap].trim().is_empty() {
            return InlineStyle::NONE;
        }
        let (bs, be) = char_range_to_bytes(&content.text, sp.start, sp.end);
        if !content.text[bs..be].trim().is_empty() {
            shared = shared.intersection(sp.styles);
        }
        if shared.is_empty() {
            return InlineStyle::NONE;
        }
        end = sp.end;
    }
    let (bs_tail, be_tail) = char_range_to_bytes(&content.text, end, total);
    if !content.text[bs_tail..be_tail].trim().is_empty() {
        InlineStyle::NONE
    } else {
        shared
    }
}

fn apply_shared_styles(content: RichText, styles: InlineStyle) -> RichText {
    if styles.is_empty() || content.text.is_empty() {
        return content;
    }
    let len = content.char_len();
    let mut spans = content.spans;
    spans.push(StyleSpan::new(0, len, styles));
    RichText::new(content.text, spans)
}

fn escape_xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn unescape_xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = s[i..].find(';') {
                let entity = &s[i + 1..i + semi_rel];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" | "#x27" => Some('\''),
                    "nbsp" => Some('\u{00A0}'),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi_rel + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn contains_style_name(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    let b = lower.as_bytes();
    let mut i = 0;
    while let Some(rel) = lower[i..].find("mtf") {
        let pos = i + rel;
        let left_ok = pos == 0 || !(b[pos - 1].is_ascii_alphanumeric() || b[pos - 1] == b'_');
        let mut j = pos + 3;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        let right_ok = j > pos + 3
            && (j == b.len() || !(b[j].is_ascii_alphanumeric() || b[j] == b'_'));
        if left_ok && right_ok {
            return true;
        }
        i = pos + 3;
    }
    false
}

fn contains_other_tag(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'<' {
            let mut j = i + 1;
            if j < b.len() && b[j] == b'/' {
                j += 1;
            }
            if j < b.len() && b[j].is_ascii_alphabetic() {
                while j < b.len() && b[j] != b'<' && b[j] != b'>' {
                    j += 1;
                }
                if j < b.len() && b[j] == b'>' {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn marked_source(source: &str, spans: &[StyleSpan]) -> String {
    let mut out = String::with_capacity(source.len() + spans.len() * 14);
    let mut end_char = 0usize;
    for (idx, sp) in spans.iter().enumerate() {
        let (b0, b1) = char_range_to_bytes(source, end_char, sp.start);
        out.push_str(&escape_xml_text(&source[b0..b1]));
        let (s0, s1) = char_range_to_bytes(source, sp.start, sp.end);
        let n = idx + 1;
        out.push_str(&format!("<mtf{n}>{}</mtf{n}>", escape_xml_text(&source[s0..s1])));
        end_char = sp.end;
    }
    let (tail_b, _) = char_range_to_bytes(source, end_char, source.chars().count());
    out.push_str(&escape_xml_text(&source[tail_b..]));
    out
}

fn unwrap_markup_fence(marked: &str) -> Option<&str> {
    let rest = marked.strip_prefix("```")?;
    let (lang, after_nl) = rest.split_once('\n')?;
    let lang = lang.trim_end_matches('\r').trim();
    if !lang.is_empty()
        && !lang.eq_ignore_ascii_case("xml")
        && !lang.eq_ignore_ascii_case("html")
    {
        return None;
    }
    let body = after_nl.strip_suffix("```")?;
    let body = body.strip_suffix('\n')?;
    Some(body.strip_suffix('\r').unwrap_or(body))
}

fn parse_marked(
    mut marked: &str,
    source: &str,
    spans: &[StyleSpan],
    target: &str,
) -> Option<RichText> {
    if marked.starts_with("```") && !source.starts_with("```") {
        marked = unwrap_markup_fence(marked)?;
    }
    let mut parts: Vec<(&str, Option<&StyleSpan>)> = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut opened: Option<usize> = None;
    let mut pos = 0usize;

    // Scan `<mtfN>` and `</mtfN>` tags
    let b = marked.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'<' {
            let mut j = i + 1;
            let closing = if j < b.len() && b[j] == b'/' {
                j += 1;
                true
            } else {
                false
            };
            if marked[j..].starts_with("mtf") {
                j += 3;
                let num_start = j;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j > num_start
                    && j - num_start <= 2
                    && b[num_start] != b'0'
                    && j < b.len()
                    && b[j] == b'>'
                {
                    let idx = marked[num_start..j].parse::<usize>().ok()?.checked_sub(1)?;
                    if idx >= spans.len() {
                        return None;
                    }
                    let value = &marked[pos..i];
                    if closing {
                        if opened != Some(idx) || value.trim().is_empty() {
                            return None;
                        }
                        parts.push((value, Some(&spans[idx])));
                        seen.insert(idx);
                        opened = None;
                    } else {
                        if opened.is_some() || seen.contains(&idx) {
                            return None;
                        }
                        parts.push((value, None));
                        opened = Some(idx);
                    }
                    pos = j + 1;
                    i = pos;
                    continue;
                }
            }
        }
        i += 1;
    }
    if opened.is_some() || seen.len() != spans.len() {
        return None;
    }
    parts.push((&marked[pos..], None));

    let source_chars: Vec<char> = source.chars().collect();
    let mut out_text = String::new();
    let mut out_spans = Vec::new();
    let mut prev_span: Option<&StyleSpan> = None;
    let mut char_len = 0usize;

    for (raw_val, span) in parts {
        if contains_other_tag(raw_val) {
            return None;
        }
        let val = unescape_xml_text(raw_val);
        if contains_style_name(&val) {
            return None;
        }
        if val.is_empty() {
            continue;
        }
        if span.is_some() && val.trim().is_empty() {
            return None;
        }
        if let (Some(left_ch), Some(right_ch)) = (out_text.chars().last(), val.chars().next()) {
            if needs_space(left_ch, right_ch, &source_chars, prev_span, span, target) {
                out_text.push(' ');
                char_len += 1;
            }
        }
        let val_chars = val.chars().count();
        out_text.push_str(&val);
        if let Some(sp) = span {
            out_spans.push(StyleSpan::new(char_len, char_len + val_chars, sp.styles));
        }
        char_len += val_chars;
        prev_span = span;
    }
    let result = RichText::new(out_text, out_spans).strip();
    if result.text.is_empty() {
        None
    } else {
        Some(result)
    }
}

/// Incrementally strip `<mtfN>` / `</mtfN>` markup and map styles during streaming while
/// hiding incomplete trailing `<...` tag fragments or `&...` XML entities so raw style
/// markers never leak onto the screen before completion.
pub fn parse_marked_streaming_partial(
    raw: &str,
    spans: &[StyleSpan],
    shared: InlineStyle,
) -> RichText {
    let mut s = raw;
    // Strip optional leading ``` / ```xml / ```html fence header if model wrapped markup
    if let Some(after_ticks) = s.strip_prefix("```") {
        if let Some((lang, rest)) = after_ticks.split_once('\n') {
            let lang = lang.trim_end_matches('\r').trim();
            if lang.is_empty()
                || lang.eq_ignore_ascii_case("xml")
                || lang.eq_ignore_ascii_case("html")
            {
                s = rest;
            }
        } else if after_ticks.len() <= 8 {
            return RichText::default();
        }
    }
    // Strip trailing partial/full closing code fence (`\n``` `)
    for suffix in ["\n```", "\r\n```", "\n``", "\n`"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped;
            break;
        }
    }

    let b = s.as_bytes();
    let mut out_text = String::with_capacity(s.len());
    let mut out_spans: Vec<StyleSpan> = Vec::new();
    let mut out_char_len = 0usize;
    let mut active_style = InlineStyle::NONE;
    let mut pos = 0usize;
    let mut i = 0usize;

    let push_segment = |seg: &str,
                        style: InlineStyle,
                        out_text: &mut String,
                        out_spans: &mut Vec<StyleSpan>,
                        out_char_len: &mut usize| {
        if seg.is_empty() {
            return;
        }
        let decoded = unescape_xml_text(seg);
        if decoded.is_empty() {
            return;
        }
        let start_char = *out_char_len;
        let added_chars = decoded.chars().count();
        out_text.push_str(&decoded);
        *out_char_len += added_chars;
        let merged = style.union(shared);
        if !merged.is_empty() && added_chars > 0 {
            out_spans.push(StyleSpan::new(start_char, *out_char_len, merged));
        }
    };

    while i < b.len() {
        if b[i] == b'<' {
            let mut j = i + 1;
            let closing = if j < b.len() && b[j] == b'/' {
                j += 1;
                true
            } else {
                false
            };
            if s[j..].starts_with("mtf") {
                j += 3;
                let num_start = j;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j > num_start
                    && j - num_start <= 2
                    && b[num_start] != b'0'
                    && j < b.len()
                    && b[j] == b'>'
                {
                    if let Some(idx) = s[num_start..j].parse::<usize>().ok().and_then(|n| n.checked_sub(1)) {
                        if idx < spans.len() {
                            push_segment(
                                &s[pos..i],
                                active_style,
                                &mut out_text,
                                &mut out_spans,
                                &mut out_char_len,
                            );
                            active_style = if closing {
                                InlineStyle::NONE
                            } else {
                                spans[idx].styles
                            };
                            pos = j + 1;
                            i = pos;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }

    // Hide an incomplete trailing `<mtf...` or `</mtf...` tag or incomplete `&amp`/`&lt` entity
    let mut tail = &s[pos..];
    if let Some(lt_idx) = tail.rfind('<') {
        let after_lt = &tail[lt_idx + 1..];
        if !after_lt.contains('>') && after_lt.len() <= 8 {
            let after_slash = after_lt.strip_prefix('/').unwrap_or(after_lt);
            let looks_mtf_prefix = "mtf".starts_with(after_slash)
                || after_slash
                    .strip_prefix("mtf")
                    .is_some_and(|d| d.len() <= 2 && d.bytes().all(|c| c.is_ascii_digit()));
            if looks_mtf_prefix {
                tail = &tail[..lt_idx];
            }
        }
    }
    if let Some(amp_idx) = tail.rfind('&') {
        let after_amp = &tail[amp_idx + 1..];
        if !after_amp.contains(';')
            && after_amp.len() <= 6
            && after_amp
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'#')
        {
            tail = &tail[..amp_idx];
        }
    }

    push_segment(
        tail,
        active_style,
        &mut out_text,
        &mut out_spans,
        &mut out_char_len,
    );
    RichText::from_monotonic_spans(out_text, out_spans)
}

fn split_needs_space(left: &str, right: &str, target: &str) -> bool {
    if left.is_empty() || right.is_empty() || is_spaceless_language(target) {
        return false;
    }
    let l = left.chars().last().unwrap();
    let r = right.chars().next().unwrap();
    (l.is_alphanumeric() || ".!?;:)]”’".contains(l))
        && (r.is_alphanumeric() || "([“‘".contains(r))
}

fn needs_space(
    left: char,
    right: char,
    source_chars: &[char],
    previous: Option<&StyleSpan>,
    current: Option<&StyleSpan>,
    target: &str,
) -> bool {
    if is_spaceless_language(target) || !(is_word_char(left) && is_word_char(right)) {
        return false;
    }
    let boundaries = [
        previous.map_or(0, |s| s.end),
        current.map_or(0, |s| s.start),
    ];
    !boundaries.iter().any(|&i| {
        i > 0
            && i < source_chars.len()
            && is_word_char(source_chars[i - 1])
            && is_word_char(source_chars[i])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_translation_text_strips_unclosed_or_trailing_answer_tags() {
        assert_eq!(
            clean_translation_text("<think>reasoning</think><answer>你好</answer>").unwrap(),
            "你好"
        );
        assert_eq!(
            clean_translation_text("<answer>你好世界").unwrap(),
            "你好世界"
        );
        assert_eq!(
            clean_translation_text("<answer>你好世界</answer>.").unwrap(),
            "你好世界"
        );
        assert!(clean_translation_text("<answer></answer>").is_err());
    }

    struct ChunkedMockEngine {
        deltas: Vec<String>,
    }

    impl TranslationEngine for ChunkedMockEngine {
        fn complete_instruction(
            &self,
            _instruction: &str,
            _temperature: f32,
            _cancel: Option<&AtomicBool>,
            mut on_partial: Option<&mut dyn FnMut(&str)>,
        ) -> Result<String, TranslationError> {
            let mut acc = String::new();
            for d in &self.deltas {
                acc.push_str(d);
                if let Some(cb) = on_partial.as_mut() {
                    cb(&acc);
                }
            }
            Ok(acc)
        }
    }

    #[test]
    fn streaming_restores_protected_code_math_url_and_glossary_without_leaking_markers() {
        use crate::core::glossary::GlossaryEntry;

        let glossary = Glossary {
            entries: vec![GlossaryEntry {
                source: "Bluefeather".into(),
                translation: "蓝羽".into(),
                target: "zh".into(),
            }],
            protect_literals: true,
        };
        let src = RichText::plain(
            "Run `cargo test` for $x + y$ on Bluefeather at https://example.com/docs",
        );
        let protected = protect_literals(&src, Some(&glossary), "zh", true);
        assert!(protected.active());
        assert_eq!(protected.literals.len(), 4);

        // Split tokens right through `⟦`, `⟦BF`, `⟦BFTL1` boundaries to stress-test zero leakage
        let m1 = &protected.literals[0].marker;
        let m2 = &protected.literals[1].marker;
        let m3 = &protected.literals[2].marker;
        let m4 = &protected.literals[3].marker;
        let m1_split1 = '⟦'.len_utf8();
        let m1_split2 = m1_split1 + 2;
        let m2_split = '⟦'.len_utf8() + 4;

        let engine = ChunkedMockEngine {
            deltas: vec![
                "请运行 ".into(),
                m1[..m1_split1].to_string(),
                m1[m1_split1..m1_split2].to_string(),
                m1[m1_split2..].to_string(),
                " 计算 ".into(),
                m2[..m2_split].to_string(),
                m2[m2_split..].to_string(),
                " 在 ".into(),
                m3.clone(),
                " 访问 ".into(),
                m4.clone(),
            ],
        };

        let mut partials: Vec<String> = Vec::new();
        let mut on_partial = |rt: RichText| {
            assert!(
                !rt.text.contains('⟦') && !rt.text.contains("BFTL") && !rt.text.contains("<mtf"),
                "leaked placeholder/tag in streaming partial: {:?}",
                rt.text
            );
            partials.push(rt.text);
        };

        let final_rt = engine
            .translate_rich(&src, "zh", Some(&glossary), None, None, Some(&mut on_partial))
            .expect("translate_rich succeeded");

        assert!(
            partials.len() >= 5,
            "expected multiple progressive streaming callbacks, got {}: {:?}",
            partials.len(),
            partials
        );
        // Verify restored literals appeared progressively BEFORE the final chunk arrived
        assert!(
            partials.iter().any(|p| p.contains("`cargo test`") && !p.contains("https://")),
            "expected `cargo test` to appear mid-stream before URL arrived: {partials:?}"
        );
        assert!(
            partials.iter().any(|p| p.contains("$x + y$") && !p.contains("https://")),
            "expected $x + y$ to appear mid-stream: {partials:?}"
        );
        assert!(final_rt.text.contains("`cargo test`"));
        assert!(final_rt.text.contains("$x + y$"));
        assert!(final_rt.text.contains("蓝羽"));
        assert!(final_rt.text.contains("https://example.com/docs"));
    }

    #[test]
    fn streaming_mtf_rich_text_emits_progressive_styled_partials_without_leaking_tags() {
        let src = RichText::new(
            "Hello bold world",
            vec![StyleSpan::new(6, 10, InlineStyle::BOLD)],
        );
        let engine = ChunkedMockEngine {
            deltas: vec![
                "你好 <".into(),
                "mtf".into(),
                "1>加".into(),
                "粗<".into(),
                "/mtf1>".into(),
                "世界".into(),
            ],
        };

        let mut partials: Vec<RichText> = Vec::new();
        let mut on_partial = |rt: RichText| {
            assert!(
                !rt.text.contains("<mtf") && !rt.text.contains("</mtf") && !rt.text.contains('<'),
                "leaked <mtf> tag in partial: {:?}",
                rt.text
            );
            partials.push(rt);
        };

        let final_rt = engine
            .translate_rich(&src, "zh", None, None, None, Some(&mut on_partial))
            .expect("mtf rich text translation succeeded");

        assert!(
            partials.len() >= 3,
            "expected progressive styled partials, got {}: {:?}",
            partials.len(),
            partials
        );
        assert!(
            partials
                .iter()
                .any(|p| p.text.contains("加") && p.spans.iter().any(|s| s.styles.contains(InlineStyle::BOLD))),
            "expected incremental BOLD style during streaming: {partials:?}"
        );
        assert_eq!(final_rt.text, "你好 加粗世界");
        assert!(final_rt.spans.iter().any(|s| s.styles.contains(InlineStyle::BOLD)));
    }

    #[test]
    fn visible_partial_and_clean_strip_split_multi_case_and_unclosed_think_tags() {
        // Partial split opening tag at start must stay hidden and report inside-think
        for prefix in ["<", "<t", "<TH", "<thi", "<think", "<think>推理中", "<think>推理</th"] {
            assert_eq!(visible_partial(prefix), "", "leaked prefix for {prefix:?}");
            assert!(is_inside_think_block(prefix), "expected inside_think for {prefix:?}");
        }
        assert!(!is_inside_think_block("<think>推理</think>译文"));
        assert_eq!(visible_partial("<think>推理</think>译文"), "译文");

        // Mid-stream second `<think>` split chunk must never expose `<th`
        assert_eq!(visible_partial("<THINK>a</THINK>你好<th"), "你好");
        assert_eq!(visible_partial("<THINK>a</THINK>你好<think>思考中"), "你好");
        assert_eq!(
            visible_partial("<THINK>a</THINK>你好<think>思考中</think>世界"),
            "你好世界"
        );
        // Prompt-prefilled `<think>` (orphan `</think>`)
        assert_eq!(visible_partial("step1\nstep2</think>\n最终译文"), "最终译文");
        assert_eq!(
            clean_translation_text("step1\nstep2</think>\n<ANSWER>最终译文</ANSWER>").unwrap(),
            "最终译文"
        );
        // Unclosed `<think>` with no visible content returns error
        assert!(clean_translation_text("<think>only reasoning without answer").is_err());
        // Trailing unclosed `<think>` after valid text keeps valid text
        assert_eq!(
            clean_translation_text("准确译文<think>dangling thought").unwrap(),
            "准确译文"
        );
    }

    #[test]
    fn think_answer_filter_matches_visible_partial_char_by_char_and_hides_reasoning() {
        let samples = [
            "<think>推理过程第一段\n第二段</think>最终译文",
            "   <THINK>a</THINK>你好<think>思考中</think>世界",
            "<think>step1</think><answer>你好世界</answer>.",
            "step1\nstep2</think>\n最终译文",
            "<think>unclosed reasoning without closing tag",
            "<answer>hello <x> world</answer>",
            "  <th",
        ];

        for sample in samples {
            let mut filter = ThinkAnswerFilter::new();
            let mut prefix = String::new();
            for ch in sample.chars() {
                let mut buf = [0u8; 4];
                let s = ch.encode_utf8(&mut buf);
                prefix.push_str(s);
                filter.push_delta(s);
                assert_eq!(
                    filter.visible(),
                    visible_partial(&prefix),
                    "mismatch on sample {sample:?} at prefix {prefix:?}"
                );
                assert_eq!(
                    filter.is_inside_think(),
                    is_inside_think_block(&prefix),
                    "is_inside_think mismatch on sample {sample:?} at prefix {prefix:?}"
                );
            }
        }

        // Overlapping `<t<think>` prefix stays monotonic (never leaks reasoning) and matches at end
        let overlapping = "普通译文<t<think>内部思考</think>后续<a<answer>保留";
        let mut ov_filter = ThinkAnswerFilter::new();
        for ch in overlapping.chars() {
            let mut buf = [0u8; 4];
            ov_filter.push_delta(ch.encode_utf8(&mut buf));
            assert!(!ov_filter.visible().contains("内部思考"));
            assert!(!ov_filter.visible().contains("<think>"));
        }
        assert_eq!(ov_filter.visible(), visible_partial(overlapping));

        // Large reasoning burst must leak zero characters and stay empty while inside `<think>`
        let mut burst = ThinkAnswerFilter::new();
        burst.push_delta("<think>");
        for _ in 0..2000 {
            burst.push_delta("reasoning token step ");
            assert!(burst.is_inside_think());
            assert!(burst.visible().is_empty());
        }
        burst.push_delta("</think>正式译文");
        assert!(!burst.is_inside_think());
        assert_eq!(burst.visible(), "正式译文");
    }
}
