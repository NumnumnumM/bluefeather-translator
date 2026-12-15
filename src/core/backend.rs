//! Shared translation pipeline: document chunking, recursive splitting,
//! glossary literal protection, `<mtfN>` inline style alignment, `<think>`/`<answer>`
//! wrapper stripping, and throttled streaming callbacks.

use crate::core::cloud::{should_use_vision, CloudClientPool};
pub use crate::core::cloud::VisionMode;
use crate::core::config::{validate_cloud_settings, ModelSettings};
use crate::core::document::{split_passage, translation_ranges};
use crate::core::glossary::{protect_literals, Glossary};
use crate::core::languages::{
    is_spaceless_language, is_word_char, language_label, resolve_target,
};
use crate::core::prompt::{build_instruction, normalize_prompt_template};
use crate::core::rich_text::{char_range_to_bytes, InlineStyle, RichText, StyleSpan};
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
        let mut visible = visible_partial(full_text);
        if visible.is_empty() {
            return;
        }
        if final_frame {
            visible = visible.trim_end().to_string();
            if visible.is_empty() {
                return;
            }
        }
        if visible != self.previous {
            if let Some(cb) = self.callback.as_mut() {
                cb(&visible);
            }
            self.previous = visible;
            self.last_update = Some(now);
        }
    }
}

/// Strip `<think>...</think>` and `<answer>...</answer>` without exposing partial tags.
pub fn visible_partial(raw: &str) -> String {
    let mut text = raw.trim_start();
    if "<think>".starts_with(text) {
        return String::new();
    }
    if let Some(after) = text.strip_prefix("<think>") {
        let Some((_, rest)) = after.split_once("</think>") else {
            return String::new();
        };
        text = rest.trim_start();
    }
    if "<answer>".starts_with(text) {
        return String::new();
    }
    if let Some(mut body) = text.strip_prefix("<answer>") {
        let closing = "</answer>";
        for len in (1..=closing.len()).rev() {
            if body.ends_with(&closing[..len]) {
                body = &body[..body.len() - len];
                break;
            }
        }
        return body.to_string();
    }
    text.to_string()
}

pub fn clean_translation_text(content: &str) -> Result<String, TranslationError> {
    let mut translation = content.trim();
    if let Some(after) = translation.strip_prefix("<think>") {
        translation = match after.split_once("</think>") {
            Some((_, rest)) => rest.trim(),
            None => "",
        };
    }
    if let Some(after_open) = translation.strip_prefix("<answer>") {
        translation = match after_open.split_once("</answer>") {
            Some((inner, _)) => inner.trim(),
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
        on_partial: Option<&mut dyn FnMut(RichText)>,
    ) -> Result<RichText, TranslationError> {
        let tpl = normalize_prompt_template(prompt_template).map_err(TranslationError::Other)?;
        let content = content.strip();
        let target_code =
            resolve_target(&content.text, target).map_err(TranslationError::Other)?;
        if glossary.is_none() {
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
        match self.translate_rich_chunk(
            &protected.content,
            &target_code,
            tpl.as_deref(),
            &hints,
            cancel,
            None,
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
            match self.complete_instruction(&instruction, 0.0, cancel, None) {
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
        let mut fragments: Vec<RichText> = Vec::new();

        while let Some((start, end)) = pending.pop_front() {
            check_cancelled(cancel)?;
            let slice = content.slice_bytes(start, end);

            let result = {
                let has_partial = cb.on_partial.is_some();
                let mut partial_fn = |piece: RichText| {
                    if cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                        return;
                    }
                    if let Some(ref mut on_p) = cb.on_partial {
                        let mut parts = fragments.clone();
                        if cursor < start {
                            parts.push(content.slice_bytes(cursor, start));
                        } else if let Some(last) = fragments.last() {
                            if split_needs_space(&last.text, &piece.text, &target_code) {
                                parts.push(RichText::plain(" "));
                            }
                        }
                        parts.push(piece);
                        on_p(RichText::join(&parts));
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
                            on_p(RichText::join(&fragments));
                        }
                        continue;
                    }
                    return Err(TranslationError::Limit(msg));
                }
                Err(e) => return Err(e),
            };

            check_cancelled(cancel)?;
            if cursor < start {
                fragments.push(content.slice_bytes(cursor, start));
            } else if let Some(last) = fragments.last() {
                if split_needs_space(&last.text, &translated.text, &target_code) {
                    fragments.push(RichText::plain(" "));
                }
            }
            fragments.push(translated.clone());
            cursor = end;
            completed += 1;

            if let Some(ref mut on_seg) = cb.on_segment {
                on_seg(slice, translated);
            }
            if pending.is_empty() && cursor < text.len() {
                fragments.push(content.slice_bytes(cursor, text.len()));
            }
            if total > 1 {
                if let Some(ref mut on_prog) = cb.on_progress {
                    on_prog(RichText::join(&fragments), completed, total);
                }
            }
        }
        check_cancelled(cancel)?;
        Ok(RichText::join(&fragments))
    }
}

/// Facade over the active translation profile (`local` GGUF vs `cloud` OpenAI-compatible API)
/// that checks Vision-LLM eligibility and dispatches streaming multimodal screenshot translation
/// through a shared [`CloudClientPool`].
pub struct TranslationBackend<'a> {
    settings: &'a ModelSettings,
    cloud_pool: &'a CloudClientPool,
    timeout_secs: u32,
}

impl<'a> TranslationBackend<'a> {
    pub fn new(settings: &'a ModelSettings, cloud_pool: &'a CloudClientPool) -> Self {
        Self {
            settings,
            cloud_pool,
            timeout_secs: 120,
        }
    }

    pub fn with_timeout_secs(mut self, timeout_secs: u32) -> Self {
        self.timeout_secs = timeout_secs;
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
        let cloud = self.cloud_pool.backend(
            &validated.base_url,
            &validated.model,
            &validated.api_key,
            self.timeout_secs,
        )?;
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
        let cloud = self.cloud_pool.backend(
            &validated.base_url,
            &validated.model,
            &validated.api_key,
            self.timeout_secs,
        )?;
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
}
