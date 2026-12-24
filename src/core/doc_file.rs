//! Drag-and-drop / file-based translation for `.txt`, `.md`, `.srt`, `.vtt`, `.ass`/`.ssa`,
//! `.docx`, and `.epub` documents and subtitle files.
//!
//! Preserves Markdown structure, fenced code blocks, glossary terms, SRT/VTT cue timings &
//! settings, ASS/SSA styles & `{\...}` override tags, DOCX paragraph/run styling, and EPUB
//! OCF container structure (`mimetype` first uncompressed), writing output atomically via
//! `config::atomic_write_bytes`.

use crate::core::backend::{
    check_cancelled, clean_translation_text, unescape_xml_text, TranslationEngine, TranslationError,
    MAX_SOURCE_CHARS,
};
use crate::core::config::atomic_write_bytes;
use crate::core::document::{split_passage, translation_ranges};
use crate::core::glossary::{
    protect_literals_compiled_with_prefix, CompiledGlossary, Glossary, ProtectedText,
    MAX_PROMPT_TERMS,
};
use crate::core::languages::{
    is_spaceless_language, language_label, qwen_mt_language_name, resolve_document_target,
    resolve_target,
};
use crate::core::prompt::DEFAULT_PROMPT_TEMPLATE;
use crate::core::rich_text::RichText;
use crate::core::zip_lite::{
    resolve_zip_rel_path, validate_zip_entry_name, ZipArchive, MAX_ZIP_ARCHIVE_BYTES,
};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const MAX_DOC_FILE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum allowed file size for ZIP-based container documents (`.docx` / `.epub`).
pub const MAX_CONTAINER_DOC_BYTES: usize = MAX_ZIP_ARCHIVE_BYTES;
/// Default number of non-empty subtitle cues translated per sliding-window batch request (local engine).
pub const SUBTITLE_BATCH_SIZE: usize = 10;
/// Maximum total source characters grouped into a single local subtitle batch request.
const SUBTITLE_BATCH_MAX_CHARS: usize = 1800;
/// Default cloud concurrent batch size (`concurrency = 8, batch_items = 25, max_chars = 4500`).
pub const CLOUD_BATCH_SIZE: usize = 25;
pub const CLOUD_BATCH_MAX_CHARS: usize = 4500;
pub const CLOUD_DEFAULT_CONCURRENCY: usize = 8;
/// Number of preceding source sentences supplied as read-only context for cross-cue continuity.
pub const SUBTITLE_CONTEXT_WINDOW: usize = 3;
/// Number of lookahead source sentences supplied as read-only forward context.
pub const SUBTITLE_LOOKAHEAD_WINDOW: usize = 2;
const SUBTITLE_PROMPT_SENTINEL: &str = "SUBTITLE_BATCH_INPUT:";
const MAX_AIMD_RATE_RETRIES: u32 = 4;

/// Batch sizing and AIMD concurrency configuration for document and subtitle translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocBatchConfig {
    pub concurrency: usize,
    pub batch_items: usize,
    pub max_chars: usize,
    pub rate_limit_backoff_ms: u64,
}

impl DocBatchConfig {
    /// Conservative serial batch profile for single-GPU/CPU local GGUF engines and mock fixtures.
    pub const LOCAL: Self = Self {
        concurrency: 1,
        batch_items: SUBTITLE_BATCH_SIZE,
        max_chars: SUBTITLE_BATCH_MAX_CHARS,
        rate_limit_backoff_ms: 80,
    };

    /// High-throughput AIMD concurrent batch profile for cloud LLM endpoints.
    pub const CLOUD: Self = Self {
        concurrency: CLOUD_DEFAULT_CONCURRENCY,
        batch_items: CLOUD_BATCH_SIZE,
        max_chars: CLOUD_BATCH_MAX_CHARS,
        rate_limit_backoff_ms: 120,
    };
}

impl Default for DocBatchConfig {
    fn default() -> Self {
        Self::LOCAL
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocFileFormat {
    Txt,
    Md,
    Srt,
    Vtt,
    Ass,
    Docx,
    Epub,
}

impl DocFileFormat {
    pub fn from_path(path: &Path) -> Result<Self, String> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        match ext.as_deref() {
            Some("txt") => Ok(Self::Txt),
            Some("md") | Some("markdown") => Ok(Self::Md),
            Some("srt") => Ok(Self::Srt),
            Some("vtt") => Ok(Self::Vtt),
            Some("ass") | Some("ssa") => Ok(Self::Ass),
            Some("docx") => Ok(Self::Docx),
            Some("epub") => Ok(Self::Epub),
            _ => Err(
                "仅支持 .txt、.md、.srt、.vtt、.ass/.ssa、.docx 或 .epub 文档与字幕文件。".into(),
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocOutputMode {
    TranslatedOnly,
    Bilingual,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtCue {
    pub index: String,
    pub timing: String,
    pub text: String,
}

pub fn parse_srt(raw: &str) -> Result<Vec<SrtCue>, String> {
    let cleaned = raw
        .strip_prefix('\u{FEFF}')
        .unwrap_or(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut blocks: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in cleaned.split('\n') {
        let trimmed_end = line.trim_end();
        if trimmed_end.trim().is_empty() {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
        } else {
            current.push(trimmed_end);
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }

    let mut cues = Vec::new();
    for lines in blocks {
        if lines.is_empty() {
            continue;
        }
        // Standard SRT cue: [index], [start --> end], [text...]
        let (index, timing, text_start) = if lines.len() >= 2 && lines[1].contains("-->") {
            (lines[0].trim().to_string(), lines[1].trim().to_string(), 2)
        } else if lines[0].contains("-->") {
            (
                (cues.len() + 1).to_string(),
                lines[0].trim().to_string(),
                1,
            )
        } else {
            continue;
        };
        let text = if text_start < lines.len() {
            lines[text_start..].join("\n")
        } else {
            String::new()
        };
        cues.push(SrtCue {
            index,
            timing,
            text,
        });
    }
    if cues.is_empty() {
        return Err("未在文件中找到有效的 SRT 字幕时间轴。".into());
    }
    Ok(cues)
}

pub fn render_srt(cues: &[SrtCue]) -> String {
    let mut out = String::new();
    for (i, cue) in cues.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&cue.index);
        out.push('\n');
        out.push_str(&cue.timing);
        out.push('\n');
        out.push_str(&cue.text);
        out.push('\n');
    }
    out
}

pub fn default_output_path(input: &Path, target: &str, mode: DocOutputMode) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("translated");
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("txt");
    let lang = if target == "auto" { "translated" } else { target };
    let suffix = match mode {
        DocOutputMode::TranslatedOnly => format!(".{lang}.{ext}"),
        DocOutputMode::Bilingual => format!(".{lang}.bilingual.{ext}"),
    };
    let parent = input.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{stem}{suffix}"))
}

fn read_doc_bytes(path: &Path, max_bytes: usize, label: &str) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("无法打开文档：{e}"))?;
    let meta = file.metadata().map_err(|e| format!("无法读取文件信息：{e}"))?;
    if !meta.is_file() {
        return Err("请拖入普通文档文件而非文件夹。".into());
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!("文档体积超过 {label} 上限。"));
    }
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取文档失败：{e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("文档体积超过 {label} 上限。"));
    }
    Ok(buf)
}

fn read_doc_utf8(path: &Path) -> Result<String, String> {
    let buf = read_doc_bytes(path, MAX_DOC_FILE_BYTES, "2 MB")?;
    let text = String::from_utf8(buf).map_err(|_| "文档不是有效的 UTF-8 文本编码。".to_string())?;
    Ok(text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string())
}

// ---------------------------------------------------------------------------
// WebVTT (`.vtt`) Subtitle Parser & Renderer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VttBlock {
    Raw(String),
    Cue {
        id: Option<String>,
        timing: String,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VttDocument {
    pub blocks: Vec<VttBlock>,
}

pub fn parse_vtt(raw: &str) -> Result<VttDocument, String> {
    let cleaned = raw
        .strip_prefix('\u{FEFF}')
        .unwrap_or(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut raw_blocks: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in cleaned.split('\n') {
        let trimmed_end = line.trim_end();
        if trimmed_end.trim().is_empty() {
            if !current.is_empty() {
                raw_blocks.push(std::mem::take(&mut current));
            }
        } else {
            current.push(trimmed_end);
        }
    }
    if !current.is_empty() {
        raw_blocks.push(current);
    }

    let mut blocks = Vec::with_capacity(raw_blocks.len());
    let mut cue_count = 0usize;
    for (idx, lines) in raw_blocks.into_iter().enumerate() {
        let first_trim = lines[0].trim();
        let first_upper = first_trim.to_ascii_uppercase();
        if (idx == 0 && first_upper.starts_with("WEBVTT"))
            || first_upper.starts_with("NOTE")
            || first_upper == "STYLE"
            || first_upper.starts_with("STYLE ")
            || first_upper == "REGION"
            || first_upper.starts_with("REGION ")
        {
            blocks.push(VttBlock::Raw(lines.join("\n")));
            continue;
        }
        if lines[0].contains("-->") {
            let text = if lines.len() > 1 {
                lines[1..].join("\n")
            } else {
                String::new()
            };
            blocks.push(VttBlock::Cue {
                id: None,
                timing: lines[0].trim().to_string(),
                text,
            });
            cue_count += 1;
        } else if lines.len() >= 2 && lines[1].contains("-->") {
            let text = if lines.len() > 2 {
                lines[2..].join("\n")
            } else {
                String::new()
            };
            blocks.push(VttBlock::Cue {
                id: Some(lines[0].trim().to_string()),
                timing: lines[1].trim().to_string(),
                text,
            });
            cue_count += 1;
        } else {
            blocks.push(VttBlock::Raw(lines.join("\n")));
        }
    }
    if cue_count == 0 {
        return Err("未在文件中找到有效的 WebVTT 字幕时间轴。".into());
    }
    Ok(VttDocument { blocks })
}

pub fn render_vtt(doc: &VttDocument) -> String {
    let mut parts = Vec::with_capacity(doc.blocks.len());
    for block in &doc.blocks {
        match block {
            VttBlock::Raw(raw) => parts.push(raw.clone()),
            VttBlock::Cue { id, timing, text } => {
                let mut s = String::new();
                if let Some(cue_id) = id {
                    s.push_str(cue_id);
                    s.push('\n');
                }
                s.push_str(timing);
                if !text.is_empty() {
                    s.push('\n');
                    s.push_str(text);
                }
                parts.push(s);
            }
        }
    }
    let mut out = parts.join("\n\n");
    out.push('\n');
    out
}

// ---------------------------------------------------------------------------
// ASS / SSA (`.ass` / `.ssa`) Subtitle Parser, Tag Protector & Renderer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssDialogueLine {
    pub line_index: usize,
    pub prefix: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssDocument {
    pub lines: Vec<String>,
    pub dialogues: Vec<AssDialogueLine>,
}

pub fn parse_ass(raw: &str) -> Result<AssDocument, String> {
    let cleaned = raw
        .strip_prefix('\u{FEFF}')
        .unwrap_or(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let lines: Vec<String> = cleaned.split('\n').map(str::to_string).collect();
    let mut dialogues = Vec::new();
    let mut in_events = false;
    let mut text_field_index: usize = 9; // Standard ASS `[Events]` Format has 9 commas before Text

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_events = trimmed.eq_ignore_ascii_case("[Events]");
            continue;
        }
        if in_events && trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("format:") {
            let cols: Vec<&str> = trimmed[7..].split(',').map(str::trim).collect();
            if let Some(pos) = cols.iter().position(|c| c.eq_ignore_ascii_case("text")) {
                text_field_index = pos;
            }
            continue;
        }
        if trimmed.len() >= 9 && trimmed[..9].eq_ignore_ascii_case("dialogue:") {
            // Find the N-th comma (where N == text_field_index) after `Dialogue:`
            let mut comma_count = 0usize;
            let mut split_at = None;
            for (bi, ch) in line.char_indices() {
                if ch == ',' {
                    comma_count += 1;
                    if comma_count == text_field_index {
                        split_at = Some(bi + 1);
                        break;
                    }
                }
            }
            if let Some(pos) = split_at {
                dialogues.push(AssDialogueLine {
                    line_index: idx,
                    prefix: line[..pos].to_string(),
                    text: line[pos..].to_string(),
                });
            }
        }
    }

    if dialogues.is_empty() {
        return Err("未在 ASS / SSA 字幕文件中找到有效的 Dialogue 对话行。".into());
    }
    Ok(AssDocument { lines, dialogues })
}

#[derive(Debug, Clone)]
struct ProtectedAssDialogue {
    leading_tags: String,
    body_original: String,
    masked_for_llm: String,
    inline_tokens: Vec<(String, String)>,
}

/// Separate leading `{\...}` override blocks and protect inline `{\...}` override tags and
/// `\N`/`\n`/`\h` ASS escape sequences so the translation engine never corrupts styling.
fn protect_ass_dialogue_text(raw: &str) -> ProtectedAssDialogue {
    let bytes = raw.as_bytes();
    let mut pos = 0usize;

    // 1. Peel leading `{\...}` override blocks verbatim
    while pos < bytes.len() && bytes[pos] == b'{' {
        if let Some(rel_close) = raw[pos..].find('}') {
            pos += rel_close + 1;
        } else {
            break;
        }
    }
    let leading_tags = raw[..pos].to_string();
    let body = &raw[pos..];

    // 2. Mask inline `{\...}` blocks and `\N`, `\n`, `\h` escapes with opaque `⟦ASSk⟧` tokens
    let mut masked = String::with_capacity(body.len());
    let mut tokens: Vec<(String, String)> = Vec::new();
    let b = body.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'{' {
            if let Some(rel_close) = body[i..].find('}') {
                let end = i + rel_close + 1;
                let tag = &body[i..end];
                let marker = format!("⟦ASS{}⟧", tokens.len() + 1);
                tokens.push((marker.clone(), tag.to_string()));
                masked.push_str(&marker);
                i = end;
                continue;
            }
        }
        if b[i] == b'\\' && i + 1 < b.len() && matches!(b[i + 1], b'N' | b'n' | b'h') {
            let esc = &body[i..i + 2];
            let marker = format!("⟦ASS{}⟧", tokens.len() + 1);
            tokens.push((marker.clone(), esc.to_string()));
            masked.push_str(&marker);
            i += 2;
            continue;
        }
        let ch = body[i..].chars().next().unwrap();
        masked.push(ch);
        i += ch.len_utf8();
    }

    // Check if body contains only tags/whitespace (nothing translatable)
    let mut plain_probe = masked.clone();
    for (marker, _) in &tokens {
        plain_probe = plain_probe.replace(marker, "");
    }
    if plain_probe.trim().is_empty() {
        masked.clear();
    }

    ProtectedAssDialogue {
        leading_tags,
        body_original: body.to_string(),
        masked_for_llm: masked,
        inline_tokens: tokens,
    }
}

fn strip_stray_ass_markers(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while let Some(rel) = s[i..].find("⟦ASS") {
        let start = i + rel;
        out.push_str(&s[i..start]);
        let after = &s[start + "⟦ASS".len()..];
        if let Some(close_rel) = after.find('⟧') {
            let digits = &after[..close_rel];
            if !digits.is_empty()
                && digits.len() <= 3
                && digits.bytes().all(|b| b.is_ascii_digit())
            {
                i = start + "⟦ASS".len() + close_rel + '⟧'.len_utf8();
                continue;
            }
        }
        out.push_str("⟦ASS");
        i = start + "⟦ASS".len();
    }
    out.push_str(&s[i..]);
    out
}

fn restore_ass_dialogue_text(prot: &ProtectedAssDialogue, translated: &str) -> String {
    let mut out = translated.replace('\n', "\\N");
    let mut missing_tags: Vec<&str> = Vec::new();
    for (marker, original_tag) in &prot.inline_tokens {
        if out.contains(marker.as_str()) {
            out = out.replace(marker, original_tag);
        } else {
            missing_tags.push(original_tag.as_str());
        }
    }
    // Strip any malformed/stray `⟦ASSk⟧` tokens so internal markers never leak into output ASS
    if out.contains("⟦ASS") {
        out = strip_stray_ass_markers(&out);
    }
    // If an inline style reset (e.g. `{\i0}`, `{\b0}`, `{\r}`) was somehow dropped while other
    // override tags survived, re-append the closing reset so styling cannot bleed into later text.
    if !missing_tags.is_empty() {
        for tag in missing_tags {
            if tag.starts_with('{')
                && tag.ends_with('}')
                && (tag.contains("0}") || tag == "{\\r}")
                && !out.ends_with(tag)
            {
                out.push_str(tag);
            }
        }
    }
    if out.trim().is_empty() && !prot.body_original.trim().is_empty() {
        return prot.body_original.clone();
    }
    out
}

pub fn render_ass(doc: &AssDocument) -> String {
    let mut out = doc.lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------
// Shared XML Escaping & Attribute Scanning Helpers (DOCX & EPUB)
// ---------------------------------------------------------------------------

fn escape_xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn is_xml_tag_boundary(b: Option<u8>) -> bool {
    matches!(b, Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'))
}

fn find_tag_end(xml: &str, start: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

fn extract_xml_attr(tag_slice: &str, attr_name: &str) -> Option<String> {
    let lower = tag_slice.to_ascii_lowercase();
    let needle = attr_name.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i + needle.len() < bytes.len() {
        if let Some(rel) = lower[i..].find(&needle) {
            let pos = i + rel;
            let left_ok = pos > 0 && bytes[pos - 1].is_ascii_whitespace();
            let mut j = pos + needle.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if left_ok && j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                    let q = bytes[j];
                    let val_start = j + 1;
                    if let Some(rel_end) = tag_slice[val_start..].find(q as char) {
                        return Some(unescape_xml_text(&tag_slice[val_start..val_start + rel_end]));
                    }
                }
            }
            i = pos + needle.len();
        } else {
            break;
        }
    }
    None
}

// ---------------------------------------------------------------------------
// DOCX (`.docx` OOXML) Single-Pass Linear State-Machine Extractor & Rewriter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DocxPreservedBlock {
    start: usize,
    end: usize,
    wrap_in_run: bool,
    child_paragraphs: Vec<DocxParagraphSpan>,
}

#[derive(Debug, Clone)]
struct DocxParagraphSpan {
    elem_start: usize,
    elem_end: usize,
    ppr_xml: String,
    first_rpr_xml: String,
    preserved_blocks: Vec<DocxPreservedBlock>,
    plain_text: Option<String>,
}

const DOCX_PRESERVED_SPECS: &[(&str, bool, bool)] = &[
    // (tag_name, wrap_in_run, may_contain_nested_paragraphs)
    ("mc:AlternateContent", true, true),
    ("w:drawing", true, true),
    ("w:pict", true, true),
    ("w:txbxContent", false, true),
    ("m:oMathPara", false, false),
    ("m:oMath", false, false),
];

struct DocxParaFrame {
    base_offset: usize,
    abs_elem_start: usize,
    p_depth: usize,
    ppr_open: Option<(usize, usize)>,
    ppr_range: Option<(usize, usize)>,
    rpr_open: Option<(usize, usize)>,
    rpr_range: Option<(usize, usize)>,
    plain_buf: String,
    preserved_blocks: Vec<DocxPreservedBlock>,
}

impl DocxParaFrame {
    fn new(base_offset: usize, abs_elem_start: usize) -> Self {
        Self {
            base_offset,
            abs_elem_start,
            p_depth: 1,
            ppr_open: None,
            ppr_range: None,
            rpr_open: None,
            rpr_range: None,
            plain_buf: String::new(),
            preserved_blocks: Vec::new(),
        }
    }
}

struct DocxPreservedFrame {
    tag_name: &'static str,
    depth: usize,
    abs_start: usize,
    parent_base: usize,
    wrap_in_run: bool,
    recurse_p: bool,
    child_paragraphs: Vec<DocxParagraphSpan>,
}

enum DocxScanFrame {
    Para(DocxParaFrame),
    Preserved(DocxPreservedFrame),
}

fn build_docx_run_xml(rpr_xml: &str, text: &str) -> String {
    let mut out = String::with_capacity(rpr_xml.len() + text.len() + 64);
    out.push_str("<w:r>");
    out.push_str(rpr_xml);
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push_str("<w:br/>");
        }
        out.push_str("<w:t xml:space=\"preserve\">");
        out.push_str(&escape_xml_text(line));
        out.push_str("</w:t>");
    }
    out.push_str("</w:r>");
    out
}

/// Single-pass stack-driven OOXML paragraph extractor (collapsing 5 prior passes into 1 linear scan):
/// extracts `<w:p>` spans, first `<w:pPr>`, first `<w:rPr>`, `<w:t>`/`<w:tab/>`/`<w:br/>` text,
/// native OMML math (`<m:oMathPara>`, standalone `<m:oMath>`), drawings/shapes, and recursively
/// nested `<w:txbxContent>` `<w:p>` paragraphs in a single forward pass with zero `direct_inner`
/// intermediate XML copies.
fn extract_docx_paragraphs(xml: &str) -> Vec<DocxParagraphSpan> {
    let bytes = xml.as_bytes();
    let mut root_out = Vec::new();
    let mut frames: Vec<DocxScanFrame> = Vec::new();
    let mut i = 0usize;

    while let Some(rel_lt) = xml[i..].find('<') {
        i += rel_lt;
        if bytes.get(i + 1) == Some(&b'!') {
            if xml[i..].starts_with("<!--") {
                i = xml[i + 4..]
                    .find("-->")
                    .map_or(bytes.len(), |r| i + 4 + r + 3);
                continue;
            }
            if xml[i..].starts_with("<![CDATA[") {
                i = xml[i + 9..]
                    .find("]]>")
                    .map_or(bytes.len(), |r| i + 9 + r + 3);
                continue;
            }
        }
        let Some(gt) = find_tag_end(xml, i + 1) else {
            break;
        };
        let is_close = bytes.get(i + 1) == Some(&b'/');
        let name_start = if is_close { i + 2 } else { i + 1 };
        let mut name_end = name_start;
        while name_end < gt && !is_xml_tag_boundary(Some(bytes[name_end])) {
            name_end += 1;
        }
        let raw_name = &bytes[name_start..name_end];
        let self_closing = !is_close && gt > i + 1 && bytes[gt - 1] == b'/';

        match frames.last_mut() {
            None => {
                if !is_close && !self_closing && raw_name == b"w:p" {
                    frames.push(DocxScanFrame::Para(DocxParaFrame::new(0, i)));
                }
            }
            Some(DocxScanFrame::Preserved(pf)) => {
                if raw_name == pf.tag_name.as_bytes() {
                    if is_close {
                        pf.depth -= 1;
                        if pf.depth == 0 {
                            if let Some(DocxScanFrame::Preserved(done_pf)) = frames.pop() {
                                let block = DocxPreservedBlock {
                                    start: done_pf.abs_start - done_pf.parent_base,
                                    end: (gt + 1) - done_pf.parent_base,
                                    wrap_in_run: done_pf.wrap_in_run,
                                    child_paragraphs: done_pf.child_paragraphs,
                                };
                                if let Some(DocxScanFrame::Para(parent_p)) = frames.last_mut() {
                                    parent_p.preserved_blocks.push(block);
                                }
                            }
                        }
                    } else if !self_closing {
                        pf.depth += 1;
                    }
                } else if pf.recurse_p && !is_close && !self_closing && raw_name == b"w:p" {
                    let base = pf.abs_start;
                    frames.push(DocxScanFrame::Para(DocxParaFrame::new(base, i)));
                }
            }
            Some(DocxScanFrame::Para(para)) => {
                if raw_name == b"w:p" {
                    if is_close {
                        para.p_depth -= 1;
                        if para.p_depth == 0 {
                            if let Some(DocxScanFrame::Para(done_p)) = frames.pop() {
                                let plain_text = (!done_p.plain_buf.trim().is_empty())
                                    .then_some(done_p.plain_buf);
                                let has_nested_translatable = done_p
                                    .preserved_blocks
                                    .iter()
                                    .any(|pb| !pb.child_paragraphs.is_empty());
                                if plain_text.is_some() || has_nested_translatable {
                                    let ppr_xml = done_p
                                        .ppr_range
                                        .map(|(s, e)| xml[s..e].to_string())
                                        .unwrap_or_default();
                                    let first_rpr_xml = done_p
                                        .rpr_range
                                        .map(|(s, e)| xml[s..e].to_string())
                                        .unwrap_or_default();
                                    let span = DocxParagraphSpan {
                                        elem_start: done_p.abs_elem_start - done_p.base_offset,
                                        elem_end: (gt + 1) - done_p.base_offset,
                                        ppr_xml,
                                        first_rpr_xml,
                                        preserved_blocks: done_p.preserved_blocks,
                                        plain_text,
                                    };
                                    match frames.last_mut() {
                                        Some(DocxScanFrame::Preserved(parent_pf)) => {
                                            parent_pf.child_paragraphs.push(span);
                                        }
                                        _ => root_out.push(span),
                                    }
                                }
                            }
                        }
                    } else if !self_closing {
                        para.p_depth += 1;
                    }
                } else if !is_close {
                    if let Some(&(spec_tag, wrap_in_run, recurse_p)) = DOCX_PRESERVED_SPECS
                        .iter()
                        .find(|&&(t, _, _)| raw_name == t.as_bytes())
                    {
                        if self_closing {
                            para.preserved_blocks.push(DocxPreservedBlock {
                                start: i - para.base_offset,
                                end: (gt + 1) - para.base_offset,
                                wrap_in_run,
                                child_paragraphs: Vec::new(),
                            });
                        } else {
                            let parent_base = para.base_offset;
                            frames.push(DocxScanFrame::Preserved(DocxPreservedFrame {
                                tag_name: spec_tag,
                                depth: 1,
                                abs_start: i,
                                parent_base,
                                wrap_in_run,
                                recurse_p,
                                child_paragraphs: Vec::new(),
                            }));
                        }
                    } else if raw_name == b"w:pPr" && !self_closing {
                        if let Some((_, ref mut d)) = para.ppr_open {
                            *d += 1;
                        } else if para.ppr_range.is_none() {
                            para.ppr_open = Some((i, 1));
                        }
                    } else if raw_name == b"w:rPr" && !self_closing {
                        if let Some((_, ref mut d)) = para.rpr_open {
                            *d += 1;
                        } else if para.rpr_range.is_none() {
                            para.rpr_open = Some((i, 1));
                        }
                    } else if raw_name == b"w:t" && !self_closing {
                        if let Some(close_rel) = xml[gt + 1..].find("</w:t>") {
                            let raw_t = &xml[gt + 1..gt + 1 + close_rel];
                            para.plain_buf.push_str(&unescape_xml_text(raw_t));
                            i = gt + 1 + close_rel + "</w:t>".len();
                            continue;
                        }
                    } else if raw_name == b"w:tab" && para.ppr_open.is_none() {
                        para.plain_buf.push('\t');
                    } else if raw_name == b"w:br" {
                        para.plain_buf.push('\n');
                    }
                } else if raw_name == b"w:pPr" {
                    if let Some((s, ref mut d)) = para.ppr_open {
                        *d -= 1;
                        if *d == 0 {
                            para.ppr_range = Some((s, gt + 1));
                            para.ppr_open = None;
                        }
                    }
                } else if raw_name == b"w:rPr" {
                    if let Some((s, ref mut d)) = para.rpr_open {
                        *d -= 1;
                        if *d == 0 {
                            para.rpr_range = Some((s, gt + 1));
                            para.rpr_open = None;
                        }
                    }
                }
            }
        }
        i = gt + 1;
    }

    root_out
}

fn collect_docx_texts(spans: &[DocxParagraphSpan], out: &mut Vec<String>) {
    for sp in spans {
        if let Some(ref text) = sp.plain_text {
            out.push(text.clone());
        }
        for pb in &sp.preserved_blocks {
            collect_docx_texts(&pb.child_paragraphs, out);
        }
    }
}

fn rewrite_docx_xml_cursor(
    xml: &str,
    spans: &[DocxParagraphSpan],
    translations: &[String],
    idx: &mut usize,
    mode: DocOutputMode,
) -> String {
    let mut out = String::with_capacity(xml.len() + xml.len() / 2);
    let mut cursor = 0usize;
    for span in spans {
        out.push_str(&xml[cursor..span.elem_start]);
        let outer_translated = span.plain_text.as_ref().map(|_| {
            let t = translations[*idx].as_str();
            *idx += 1;
            t
        });
        let rewritten_blocks: Vec<String> = span
            .preserved_blocks
            .iter()
            .map(|pb| {
                let block_xml = &xml[pb.start..pb.end];
                if pb.child_paragraphs.is_empty() {
                    block_xml.to_string()
                } else {
                    rewrite_docx_xml_cursor(
                        block_xml,
                        &pb.child_paragraphs,
                        translations,
                        idx,
                        mode,
                    )
                }
            })
            .collect();

        let splice_original = || -> String {
            let mut s = String::with_capacity(span.elem_end - span.elem_start + 64);
            let mut pcur = span.elem_start;
            for (pb, rb) in span.preserved_blocks.iter().zip(rewritten_blocks.iter()) {
                s.push_str(&xml[pcur..pb.start]);
                s.push_str(rb);
                pcur = pb.end;
            }
            s.push_str(&xml[pcur..span.elem_end]);
            s
        };

        match outer_translated {
            None => {
                // Container-only `<w:p>` (e.g. hosts a floating textbox with inner `<w:p>`s)
                out.push_str(&splice_original());
            }
            Some(translated) => match mode {
                DocOutputMode::TranslatedOnly => {
                    out.push_str("<w:p>");
                    out.push_str(&span.ppr_xml);
                    for (pb, rb) in span.preserved_blocks.iter().zip(rewritten_blocks.iter()) {
                        if pb.wrap_in_run {
                            out.push_str("<w:r>");
                            out.push_str(rb);
                            out.push_str("</w:r>");
                        } else {
                            out.push_str(rb);
                        }
                    }
                    out.push_str(&build_docx_run_xml(&span.first_rpr_xml, translated));
                    out.push_str("</w:p>");
                }
                DocOutputMode::Bilingual => {
                    out.push_str(&splice_original());
                    if !translated.trim().is_empty() {
                        out.push_str("<w:p>");
                        out.push_str(&span.ppr_xml);
                        out.push_str(&build_docx_run_xml(&span.first_rpr_xml, translated));
                        out.push_str("</w:p>");
                    }
                }
            },
        }
        cursor = span.elem_end;
    }
    out.push_str(&xml[cursor..]);
    out
}

fn rewrite_docx_xml(
    xml: &str,
    spans: &[DocxParagraphSpan],
    translations: &[String],
    mode: DocOutputMode,
) -> String {
    let mut idx = 0usize;
    rewrite_docx_xml_cursor(xml, spans, translations, &mut idx, mode)
}

// ---------------------------------------------------------------------------
// EPUB (`.epub` OCF + OPF + XHTML) Single-Pass Extractor & Rewriter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct EpubBlockSpan {
    tag_name: String,
    elem_start: usize,
    open_end: usize,
    close_start: usize,
    elem_end: usize,
    plain_text: String,
}

#[inline]
fn match_epub_translatable_tag(raw_name: &[u8]) -> Option<&'static str> {
    match raw_name.len() {
        1 if raw_name.eq_ignore_ascii_case(b"p") => Some("p"),
        2 => {
            if raw_name.eq_ignore_ascii_case(b"h1") {
                Some("h1")
            } else if raw_name.eq_ignore_ascii_case(b"h2") {
                Some("h2")
            } else if raw_name.eq_ignore_ascii_case(b"h3") {
                Some("h3")
            } else if raw_name.eq_ignore_ascii_case(b"h4") {
                Some("h4")
            } else if raw_name.eq_ignore_ascii_case(b"h5") {
                Some("h5")
            } else if raw_name.eq_ignore_ascii_case(b"h6") {
                Some("h6")
            } else if raw_name.eq_ignore_ascii_case(b"li") {
                Some("li")
            } else if raw_name.eq_ignore_ascii_case(b"td") {
                Some("td")
            } else if raw_name.eq_ignore_ascii_case(b"th") {
                Some("th")
            } else {
                None
            }
        }
        10 => {
            if raw_name.eq_ignore_ascii_case(b"blockquote") {
                Some("blockquote")
            } else if raw_name.eq_ignore_ascii_case(b"figcaption") {
                Some("figcaption")
            } else {
                None
            }
        }
        _ => None,
    }
}

#[inline]
fn is_epub_nested_block_disqualifier(raw_name: &[u8]) -> bool {
    match raw_name.len() {
        1 => raw_name.eq_ignore_ascii_case(b"p"),
        2 => {
            raw_name.eq_ignore_ascii_case(b"h1")
                || raw_name.eq_ignore_ascii_case(b"h2")
                || raw_name.eq_ignore_ascii_case(b"h3")
                || raw_name.eq_ignore_ascii_case(b"h4")
                || raw_name.eq_ignore_ascii_case(b"h5")
                || raw_name.eq_ignore_ascii_case(b"h6")
                || raw_name.eq_ignore_ascii_case(b"li")
                || raw_name.eq_ignore_ascii_case(b"td")
                || raw_name.eq_ignore_ascii_case(b"th")
                || raw_name.eq_ignore_ascii_case(b"ul")
                || raw_name.eq_ignore_ascii_case(b"ol")
                || raw_name.eq_ignore_ascii_case(b"tr")
        }
        3 => raw_name.eq_ignore_ascii_case(b"div"),
        5 => raw_name.eq_ignore_ascii_case(b"table"),
        10 => raw_name.eq_ignore_ascii_case(b"blockquote"),
        _ => false,
    }
}

fn normalize_epub_block_text(raw_text: &str) -> String {
    let decoded = unescape_xml_text(raw_text);
    let mut out = String::with_capacity(decoded.len());
    for (line_idx, line) in decoded.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        for (word_idx, word) in line.split_whitespace().enumerate() {
            if word_idx > 0 {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    let trimmed = out.trim();
    if trimmed.len() == out.len() {
        out
    } else {
        trimmed.to_string()
    }
}

fn find_epub_opf_path(archive: &ZipArchive<'_>) -> Result<String, String> {
    let container_xml = archive.read_entry_utf8("META-INF/container.xml")?;
    let mut i = 0usize;
    while let Some(rel_lt) = container_xml[i..].find('<') {
        i += rel_lt;
        if let Some(gt) = find_tag_end(&container_xml, i + 1) {
            let tag = &container_xml[i..=gt];
            if tag.len() >= 9 && tag.as_bytes()[..9].eq_ignore_ascii_case(b"<rootfile") {
                if let Some(full_path) = extract_xml_attr(tag, "full-path") {
                    validate_zip_entry_name(&full_path)?;
                    return Ok(full_path);
                }
            }
            i = gt + 1;
        } else {
            break;
        }
    }
    Err("EPUB 缺少有效的 META-INF/container.xml rootfile 路径。".into())
}

fn collect_epub_chapter_paths(
    archive: &ZipArchive<'_>,
    opf_path: &str,
) -> Result<Vec<String>, String> {
    let opf_xml = archive.read_entry_utf8(opf_path)?;
    let mut manifest: HashMap<String, (String, String)> = HashMap::new(); // id -> (resolved_path, media_type)
    let mut manifest_order: Vec<String> = Vec::new();
    let mut spine_ids: Vec<String> = Vec::new();

    let mut i = 0usize;
    while let Some(rel_lt) = opf_xml[i..].find('<') {
        i += rel_lt;
        if let Some(gt) = find_tag_end(&opf_xml, i + 1) {
            let tag = &opf_xml[i..=gt];
            let tb = tag.as_bytes();
            if tb.len() >= 5
                && tb[..5].eq_ignore_ascii_case(b"<item")
                && is_xml_tag_boundary(tb.get(5).copied())
            {
                if let (Some(id), Some(href)) =
                    (extract_xml_attr(tag, "id"), extract_xml_attr(tag, "href"))
                {
                    let media_type = extract_xml_attr(tag, "media-type").unwrap_or_default();
                    if let Ok(resolved) = resolve_zip_rel_path(opf_path, &href) {
                        manifest_order.push(id.clone());
                        manifest.insert(id, (resolved, media_type));
                    }
                }
            } else if tb.len() >= 8
                && tb[..8].eq_ignore_ascii_case(b"<itemref")
                && is_xml_tag_boundary(tb.get(8).copied())
            {
                if let Some(idref) = extract_xml_attr(tag, "idref") {
                    spine_ids.push(idref);
                }
            }
            i = gt + 1;
        } else {
            break;
        }
    }

    let is_xhtml_item = |(path, media): &(String, String)| -> bool {
        let lp = path.to_ascii_lowercase();
        let lm = media.to_ascii_lowercase();
        lm.contains("xhtml")
            || lm.contains("html")
            || lp.ends_with(".xhtml")
            || lp.ends_with(".html")
            || lp.ends_with(".htm")
    };

    let mut chapters = Vec::new();
    for idref in spine_ids {
        if let Some(entry) = manifest.get(&idref) {
            if is_xhtml_item(entry)
                && archive.contains(&entry.0)
                && !chapters.contains(&entry.0)
            {
                chapters.push(entry.0.clone());
            }
        }
    }
    if chapters.is_empty() {
        for id in manifest_order {
            if let Some(entry) = manifest.get(&id) {
                if is_xhtml_item(entry)
                    && archive.contains(&entry.0)
                    && !chapters.contains(&entry.0)
                {
                    chapters.push(entry.0.clone());
                }
            }
        }
    }
    if chapters.is_empty() {
        return Err("EPUB 中未找到可翻译的 XHTML 章节内容。".into());
    }
    Ok(chapters)
}

struct EpubOpenFrame {
    tag_name: &'static str,
    elem_start: usize,
    open_end: usize,
    disqualified: bool,
    in_body: bool,
    raw_text: String,
}

/// Single-pass stack-driven XHTML block extractor (collapsing 13 prior full-document passes into
/// 1 linear scan with zero per-tag `.to_ascii_lowercase()` allocations).
fn extract_epub_blocks(xhtml: &str) -> Vec<EpubBlockSpan> {
    let bytes = xhtml.as_bytes();
    let mut stack: Vec<EpubOpenFrame> = Vec::with_capacity(8);
    let mut candidates: Vec<(bool, EpubBlockSpan)> = Vec::new();
    let mut saw_body = false;
    let mut body_depth = 0usize;
    let mut after_first_body = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let Some(rel_lt) = xhtml[i..].find('<') else {
            if !stack.is_empty() {
                let tail = &xhtml[i..];
                for f in &mut stack {
                    if !f.disqualified {
                        f.raw_text.push_str(tail);
                    }
                }
            }
            break;
        };
        if rel_lt > 0 && !stack.is_empty() {
            let chunk = &xhtml[i..i + rel_lt];
            for f in &mut stack {
                if !f.disqualified {
                    f.raw_text.push_str(chunk);
                }
            }
        }
        i += rel_lt;

        if bytes.get(i + 1) == Some(&b'!') {
            if xhtml[i..].starts_with("<!--") {
                i = xhtml[i + 4..]
                    .find("-->")
                    .map_or(bytes.len(), |r| i + 4 + r + 3);
                continue;
            }
            if xhtml[i..].starts_with("<![CDATA[") {
                i = xhtml[i + 9..]
                    .find("]]>")
                    .map_or(bytes.len(), |r| i + 9 + r + 3);
                continue;
            }
        }

        let Some(gt) = find_tag_end(xhtml, i + 1) else {
            if !stack.is_empty() {
                let tail = &xhtml[i..];
                for f in &mut stack {
                    if !f.disqualified {
                        f.raw_text.push_str(tail);
                    }
                }
            }
            break;
        };

        let is_close = bytes.get(i + 1) == Some(&b'/');
        let name_start = if is_close { i + 2 } else { i + 1 };
        let mut name_end = name_start;
        while name_end < gt && !is_xml_tag_boundary(Some(bytes[name_end])) {
            name_end += 1;
        }
        let raw_name = &bytes[name_start..name_end];
        let self_closing = !is_close && gt > i + 1 && bytes[gt - 1] == b'/';

        if raw_name.eq_ignore_ascii_case(b"body") {
            if !is_close && !self_closing {
                if !saw_body {
                    saw_body = true;
                    body_depth = 1;
                } else if !after_first_body {
                    body_depth += 1;
                }
            } else if is_close && body_depth > 0 {
                body_depth -= 1;
                if body_depth == 0 {
                    after_first_body = true;
                }
            }
        } else if !is_close && raw_name.eq_ignore_ascii_case(b"br") {
            for f in &mut stack {
                if !f.disqualified {
                    f.raw_text.push('\n');
                }
            }
        } else if !is_close {
            if is_epub_nested_block_disqualifier(raw_name) {
                for f in &mut stack {
                    f.disqualified = true;
                    f.raw_text.clear();
                }
            }
            if let Some(canon_tag) = match_epub_translatable_tag(raw_name) {
                if canon_tag == "figcaption" {
                    for f in &mut stack {
                        if f.tag_name == "figcaption" {
                            f.disqualified = true;
                            f.raw_text.clear();
                        }
                    }
                }
                if !self_closing && !after_first_body {
                    stack.push(EpubOpenFrame {
                        tag_name: canon_tag,
                        elem_start: i,
                        open_end: gt + 1,
                        disqualified: false,
                        in_body: body_depth > 0,
                        raw_text: String::new(),
                    });
                }
            }
        } else if let Some(canon_tag) = match_epub_translatable_tag(raw_name) {
            if let Some(pos) = stack.iter().rposition(|f| f.tag_name == canon_tag) {
                // Drop any malformed unclosed inner tags above `pos`
                stack.truncate(pos + 1);
                let frame = stack.pop().unwrap();
                if !frame.disqualified && (!saw_body || frame.in_body) {
                    let plain_text = normalize_epub_block_text(&frame.raw_text);
                    if !plain_text.is_empty() {
                        candidates.push((
                            frame.in_body,
                            EpubBlockSpan {
                                tag_name: frame.tag_name.to_string(),
                                elem_start: frame.elem_start,
                                open_end: frame.open_end,
                                close_start: i,
                                elem_end: gt + 1,
                                plain_text,
                            },
                        ));
                    }
                }
            }
        }

        i = gt + 1;
    }

    if saw_body {
        candidates.retain(|(in_body, _)| *in_body);
    }
    candidates.sort_by_key(|(_, b)| b.elem_start);

    // Filter out any accidental overlapping spans (keep outer-earliest non-overlapping)
    let mut filtered: Vec<EpubBlockSpan> = Vec::with_capacity(candidates.len());
    let mut last_end = 0usize;
    for (_, blk) in candidates {
        if blk.elem_start >= last_end {
            last_end = blk.elem_end;
            filtered.push(blk);
        }
    }
    filtered
}

fn format_xhtml_escaped_lines(text: &str) -> String {
    text.split('\n')
        .map(escape_xml_text)
        .collect::<Vec<_>>()
        .join("<br/>")
}

fn rewrite_epub_xhtml(
    xhtml: &str,
    blocks: &[EpubBlockSpan],
    translations: &[String],
    mode: DocOutputMode,
) -> String {
    let mut out = String::with_capacity(xhtml.len() + xhtml.len() / 2);
    let mut cursor = 0usize;
    for (blk, translated) in blocks.iter().zip(translations.iter()) {
        let escaped = format_xhtml_escaped_lines(translated);
        match mode {
            DocOutputMode::TranslatedOnly => {
                out.push_str(&xhtml[cursor..blk.open_end]);
                out.push_str(&escaped);
                out.push_str(&xhtml[blk.close_start..blk.elem_end]);
            }
            DocOutputMode::Bilingual => {
                if translated.trim().is_empty() {
                    out.push_str(&xhtml[cursor..blk.elem_end]);
                } else if matches!(blk.tag_name.as_str(), "td" | "th" | "li") {
                    out.push_str(&xhtml[cursor..blk.close_start]);
                    out.push_str("<br/><span class=\"bf-bilingual\">");
                    out.push_str(&escaped);
                    out.push_str("</span>");
                    out.push_str(&xhtml[blk.close_start..blk.elem_end]);
                } else {
                    out.push_str(&xhtml[cursor..blk.elem_end]);
                    out.push('\n');
                    out.push('<');
                    out.push_str(&blk.tag_name);
                    out.push_str(" class=\"bf-bilingual\">");
                    out.push_str(&escaped);
                    out.push_str("</");
                    out.push_str(&blk.tag_name);
                    out.push('>');
                }
            }
        }
        cursor = blk.elem_end;
    }
    out.push_str(&xhtml[cursor..]);
    out
}

/// Extract tone preset guidance and/or custom user instructions from an effective prompt
/// template by removing the default single-text skeleton and `{text}` / `{target_language}`
/// placeholders. Returns `None` when the template is absent or equivalent to the default.
pub fn extract_batch_style_guidance(
    prompt_template: Option<&str>,
    target_code: &str,
) -> Option<String> {
    let raw = prompt_template?.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let default_header = DEFAULT_PROMPT_TEMPLATE
        .split("\n\n")
        .next()
        .unwrap_or(DEFAULT_PROMPT_TEMPLATE)
        .trim();
    let mut cleaned = trimmed
        .replace(DEFAULT_PROMPT_TEMPLATE, "")
        .replace(default_header, "");
    let target_name = language_label(target_code)
        .or_else(|| qwen_mt_language_name(target_code))
        .unwrap_or(target_code);
    cleaned = cleaned
        .replace("{{", "\u{E000}")
        .replace("}}", "\u{E001}")
        .replace("{target_language}", target_name)
        .replace("{text}", "")
        .replace('\u{E000}', "{")
        .replace('\u{E001}', "}");
    let lines: Vec<String> = cleaned
        .lines()
        .map(|l| l.trim().trim_end_matches([':', '：']).trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let joined = lines.join("\n");
    let bounded: String = joined.chars().take(800).collect();
    let final_str = bounded.trim().to_string();
    if final_str.is_empty() {
        None
    } else {
        Some(final_str)
    }
}

fn format_batch_extra_hints(
    style_guidance: Option<&str>,
    protected_cues: &[ProtectedText],
) -> String {
    let mut sections: Vec<String> = Vec::new();
    if let Some(style) = style_guidance.map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(format!(
            "Additional style / translation instructions (still strictly obey the numbered `[1]`..`[N]` output format):\n{style}"
        ));
    }
    if let Some(example) = protected_cues
        .iter()
        .find_map(|p| p.literals.first().map(|l| l.marker.as_str()))
    {
        let mut hint = format!(
            "正文中形如 {example} 的占位符分别代表词语。每个占位符必须原样输出一次，可随词序移动。"
        );
        let mut seen_meanings = std::collections::HashSet::new();
        let mut meanings: Vec<String> = Vec::new();
        let max_batch_terms = MAX_PROMPT_TERMS * 2;
        for p in protected_cues {
            for line in p.meaning_hints() {
                if meanings.len() >= max_batch_terms {
                    break;
                }
                if seen_meanings.insert(line.clone()) {
                    meanings.push(line);
                }
            }
            if meanings.len() >= max_batch_terms {
                break;
            }
        }
        if !meanings.is_empty() {
            hint.push_str("\n参考占位符含义，仅用于理解正文。\n");
            hint.push_str(&meanings.join("\n"));
        }
        sections.push(hint);
    }
    sections.join("\n")
}

/// Build a numbered sliding-window subtitle batch prompt with up to [`SUBTITLE_CONTEXT_WINDOW`]
/// read-only preceding context entries (original + translated) to maintain cross-cue sentence
/// continuity, tone, and terminology while forbidding index merging or omission.
pub fn build_subtitle_batch_prompt(
    batch_items: &[String],
    prior_context: &[(String, String)],
    target_code: &str,
    extra_hints: &str,
) -> String {
    let target_name = qwen_mt_language_name(target_code)
        .or_else(|| language_label(target_code))
        .unwrap_or(target_code);
    let mut prompt = format!(
        "Translate the following numbered subtitle cues into {target_name}.\n\
         Rules:\n\
         - Output ONLY the translated cues using the exact same `[1]`..`[{}]` markers in order.\n\
         - Keep EVERY index `[k]` strictly 1-to-1. NEVER merge, split, reorder, skip, or add indices.\n\
         - Preserve any placeholder tokens (`⟦...⟧`) verbatim.\n\
         - Do NOT include explanations, commentary, or the read-only context lines in your output.\n",
        batch_items.len()
    );
    if !extra_hints.trim().is_empty() {
        prompt.push_str(extra_hints.trim());
        prompt.push('\n');
    }
    if !prior_context.is_empty() {
        prompt.push_str(
            "\nRead-only previous subtitle context (for continuity only, DO NOT translate or repeat):\n",
        );
        for (src, tr) in prior_context.iter().rev().take(SUBTITLE_CONTEXT_WINDOW).rev() {
            let s_flat = src.replace('\n', " ");
            let t_flat = tr.replace('\n', " ");
            prompt.push_str(&format!("- {s_flat} => {t_flat}\n"));
        }
    }
    prompt.push('\n');
    prompt.push_str(SUBTITLE_PROMPT_SENTINEL);
    prompt.push('\n');
    for (i, item) in batch_items.iter().enumerate() {
        prompt.push_str(&format!("[{}] {}\n", i + 1, item));
    }
    prompt
}

/// Strictly parse `[1]`..`[expected_count]` numbered blocks from a model batch response.
/// Rejects prompt echoes, out-of-range indices, duplicate indices, and empty entries so
/// any missing or malformed items are deterministically re-translated individually.
pub fn parse_numbered_subtitle_batch(
    raw_output: &str,
    expected_count: usize,
) -> HashMap<usize, String> {
    let mut results = HashMap::new();
    if expected_count == 0 {
        return results;
    }
    let Ok(cleaned) = clean_translation_text(raw_output) else {
        return results;
    };
    if cleaned.is_empty()
        || cleaned.contains(SUBTITLE_PROMPT_SENTINEL)
        || cleaned.contains("DO NOT translate or repeat")
    {
        return results;
    }

    let mut current_idx: Option<usize> = None;
    let mut current_lines: Vec<String> = Vec::new();
    let mut duplicate_indices = std::collections::HashSet::new();

    let flush = |idx_opt: &mut Option<usize>,
                 lines: &mut Vec<String>,
                 out: &mut HashMap<usize, String>,
                 dups: &mut std::collections::HashSet<usize>| {
        if let Some(k) = idx_opt.take() {
            let joined = lines.join("\n").trim().to_string();
            lines.clear();
            if dups.contains(&k) {
                return;
            }
            if out.contains_key(&k) {
                out.remove(&k);
                dups.insert(k);
                return;
            }
            if !joined.is_empty() {
                out.insert(k, joined);
            }
        } else {
            lines.clear();
        }
    };

    for line in cleaned.lines() {
        let trimmed = line.trim_start();
        if let Some(after_open) = trimmed.strip_prefix('[') {
            if let Some(close_pos) = after_open.find(']') {
                let num_str = after_open[..close_pos].trim();
                if !num_str.is_empty() && num_str.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(num) = num_str.parse::<usize>() {
                        if (1..=expected_count).contains(&num) {
                            flush(&mut current_idx, &mut current_lines, &mut results, &mut duplicate_indices);
                            let mut rest = after_open[close_pos + 1..].trim_start();
                            if let Some(stripped) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('：')) {
                                rest = stripped.trim_start();
                            }
                            current_idx = Some(num);
                            if !rest.is_empty() {
                                current_lines.push(rest.to_string());
                            }
                            continue;
                        } else {
                            // Out-of-range marker breaks current block without corrupting prior valid cues
                            flush(&mut current_idx, &mut current_lines, &mut results, &mut duplicate_indices);
                            continue;
                        }
                    }
                }
            }
        }
        if current_idx.is_some() {
            current_lines.push(line.trim_end().to_string());
        }
    }
    flush(&mut current_idx, &mut current_lines, &mut results, &mut duplicate_indices);
    results
}

/// Build a numbered source-only sliding-window batch prompt carrying up to
/// [`SUBTITLE_CONTEXT_WINDOW`] preceding source items and [`SUBTITLE_LOOKAHEAD_WINDOW`]
/// lookahead source items so batches have zero serial dependency on prior batch outputs.
pub fn build_source_window_batch_prompt(
    batch_items: &[String],
    preceding_sources: &[&str],
    lookahead_sources: &[&str],
    target_code: &str,
    extra_hints: &str,
) -> String {
    let target_name = qwen_mt_language_name(target_code)
        .or_else(|| language_label(target_code))
        .unwrap_or(target_code);
    let mut prompt = format!(
        "Translate the following numbered items into {target_name}.\n\
         Rules:\n\
         - Output ONLY the translated items using the exact same `[1]`..`[{}]` markers in order.\n\
         - Keep EVERY index `[k]` strictly 1-to-1. NEVER merge, split, reorder, skip, or add indices.\n\
         - Preserve any placeholder tokens (`⟦...⟧`) verbatim.\n\
         - Do NOT include explanations, commentary, or the read-only context lines in your output.\n",
        batch_items.len()
    );
    if !extra_hints.trim().is_empty() {
        prompt.push_str(extra_hints.trim());
        prompt.push('\n');
    }
    if !preceding_sources.is_empty() {
        prompt.push_str(
            "\nRead-only preceding source context (for continuity only, DO NOT translate or repeat):\n",
        );
        for src in preceding_sources
            .iter()
            .rev()
            .take(SUBTITLE_CONTEXT_WINDOW)
            .rev()
        {
            let s_flat = src.replace('\n', " ");
            prompt.push_str(&format!("- {s_flat}\n"));
        }
    }
    if !lookahead_sources.is_empty() {
        prompt.push_str(
            "\nRead-only lookahead source context (for continuity only, DO NOT translate or repeat):\n",
        );
        for src in lookahead_sources.iter().take(SUBTITLE_LOOKAHEAD_WINDOW) {
            let s_flat = src.replace('\n', " ");
            prompt.push_str(&format!("- {s_flat}\n"));
        }
    }
    prompt.push('\n');
    prompt.push_str(SUBTITLE_PROMPT_SENTINEL);
    prompt.push('\n');
    for (i, item) in batch_items.iter().enumerate() {
        prompt.push_str(&format!("[{}] {}\n", i + 1, item));
    }
    prompt
}

fn is_rate_limit_error(err: &TranslationError) -> bool {
    let msg = err.message();
    if msg.contains("429") || msg.contains("频率") || msg.contains("速率限制") {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
}

struct PreparedBatch<'a> {
    unique_ids: Vec<usize>,
    preceding: Vec<&'a str>,
    lookahead: Vec<&'a str>,
}

struct DeduplicatedItems<'a> {
    unique_texts: Vec<&'a str>,
    unique_rep_slots: Vec<usize>,
    slot_to_unique: Vec<Option<usize>>,
}

fn deduplicate_batch_items<'a>(items: &'a [String]) -> DeduplicatedItems<'a> {
    let mut seen: HashMap<&'a str, usize> = HashMap::with_capacity(items.len());
    let mut unique_texts: Vec<&'a str> = Vec::with_capacity(items.len());
    let mut unique_rep_slots: Vec<usize> = Vec::with_capacity(items.len());
    let mut slot_to_unique: Vec<Option<usize>> = Vec::with_capacity(items.len());

    for (slot, raw) in items.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            slot_to_unique.push(None);
            continue;
        }
        // Preserve exact item slice when internal newlines/tabs exist; deduplicate identical trimmed items.
        let key = if raw.starts_with(char::is_whitespace) || raw.ends_with(char::is_whitespace) {
            trimmed
        } else {
            raw.as_str()
        };
        let uid = *seen.entry(key).or_insert_with(|| {
            let id = unique_texts.len();
            unique_texts.push(key);
            unique_rep_slots.push(slot);
            id
        });
        slot_to_unique.push(Some(uid));
    }

    DeduplicatedItems {
        unique_texts,
        unique_rep_slots,
        slot_to_unique,
    }
}

fn build_prepared_batches<'a>(
    items: &'a [String],
    dedup: &DeduplicatedItems<'a>,
    batch_items_cap: usize,
    max_chars_cap: usize,
) -> Vec<PreparedBatch<'a>> {
    let cap_items = batch_items_cap.max(1);
    let cap_chars = max_chars_cap.max(256);
    let u_total = dedup.unique_texts.len();
    let mut batches = Vec::new();
    let mut u_cursor = 0usize;

    while u_cursor < u_total {
        let mut uids = Vec::with_capacity(cap_items);
        let mut chars = 0usize;
        while u_cursor < u_total && uids.len() < cap_items {
            let item_chars = dedup.unique_texts[u_cursor].chars().count();
            if !uids.is_empty() && chars + item_chars > cap_chars {
                break;
            }
            uids.push(u_cursor);
            chars += item_chars;
            u_cursor += 1;
        }

        let first_slot = dedup.unique_rep_slots[uids[0]];
        let last_slot = dedup.unique_rep_slots[*uids.last().unwrap()];

        let mut preceding: Vec<&'a str> = (0..first_slot)
            .rev()
            .filter_map(|s| {
                let t = items[s].trim();
                (!t.is_empty()).then_some(t)
            })
            .take(SUBTITLE_CONTEXT_WINDOW)
            .collect();
        preceding.reverse();

        let lookahead: Vec<&'a str> = ((last_slot + 1)..items.len())
            .filter_map(|s| {
                let t = items[s].trim();
                (!t.is_empty()).then_some(t)
            })
            .take(SUBTITLE_LOOKAHEAD_WINDOW)
            .collect();

        batches.push(PreparedBatch {
            unique_ids: uids,
            preceding,
            lookahead,
        });
    }
    batches
}

enum BatchOutcome {
    Done(Vec<(usize, String)>),
    RateLimited(TranslationError),
}

#[allow(clippy::too_many_arguments)]
fn execute_single_batch<E: TranslationEngine + ?Sized>(
    batch: &PreparedBatch<'_>,
    unique_texts: &[&str],
    engine: &E,
    resolved_target: &str,
    glossary: Option<&Glossary>,
    compiled_glossary: Option<&CompiledGlossary>,
    prompt_template: Option<&str>,
    style_guidance: Option<&str>,
    cancel: Option<&AtomicBool>,
    intercept_rate_limit: bool,
) -> Result<BatchOutcome, TranslationError> {
    check_cancelled(cancel)?;

    let mut batch_base = String::from("BFTL");
    let mut batch_base_lower = String::from("bftl");
    while batch
        .unique_ids
        .iter()
        .any(|&uid| unique_texts[uid].to_ascii_lowercase().contains(&batch_base_lower))
    {
        batch_base.push('X');
        batch_base_lower.push('x');
    }

    let protected_cues: Vec<ProtectedText> = batch
        .unique_ids
        .iter()
        .enumerate()
        .map(|(bi, &uid)| {
            let cue_prefix = format!("{batch_base}{}_", bi + 1);
            protect_literals_compiled_with_prefix(
                &RichText::plain(unique_texts[uid]),
                compiled_glossary,
                true,
                &cue_prefix,
            )
        })
        .collect();

    let mut parsed_batch: HashMap<usize, String> = HashMap::new();
    if batch.unique_ids.len() >= 2
        || !batch.preceding.is_empty()
        || !batch.lookahead.is_empty()
    {
        let prompt_inputs: Vec<String> = protected_cues
            .iter()
            .map(|p| p.content.text.clone())
            .collect();
        let extra_hints = format_batch_extra_hints(style_guidance, &protected_cues);
        let instruction = build_source_window_batch_prompt(
            &prompt_inputs,
            &batch.preceding,
            &batch.lookahead,
            resolved_target,
            &extra_hints,
        );
        let temp = if glossary.is_some_and(|g| !g.entries.is_empty()) {
            0.0
        } else {
            0.2
        };
        match engine.complete_instruction(&instruction, temp, cancel, None) {
            Ok(raw_batch) => {
                check_cancelled(cancel)?;
                parsed_batch =
                    parse_numbered_subtitle_batch(&raw_batch, batch.unique_ids.len());
            }
            Err(e) if e.is_cancelled() => return Err(e),
            Err(e) if intercept_rate_limit && is_rate_limit_error(&e) => {
                return Ok(BatchOutcome::RateLimited(e));
            }
            Err(_) => {
                // Non-cancellation error (e.g. context/protocol limit): fall back cleanly per item.
            }
        }
    }

    let mut pairs = Vec::with_capacity(batch.unique_ids.len());
    for (bi, &uid) in batch.unique_ids.iter().enumerate() {
        check_cancelled(cancel)?;
        let one_based = bi + 1;
        let restored = parsed_batch.remove(&one_based).and_then(|cand| {
            let prot = &protected_cues[bi];
            if prot.active() {
                prot.restore(&RichText::plain(&cand)).map(|rt| rt.text)
            } else {
                Some(cand)
            }
        });
        let final_line = match restored {
            Some(text) if !text.trim().is_empty() => text,
            _ => {
                let rt = engine.translate_rich(
                    &RichText::plain(unique_texts[uid]),
                    resolved_target,
                    glossary,
                    prompt_template,
                    cancel,
                    None,
                )?;
                rt.text
            }
        };
        pairs.push((uid, final_line));
    }
    Ok(BatchOutcome::Done(pairs))
}

fn advance_ordered_progress(
    commit_cursor: &mut usize,
    outputs: &mut [String],
    slot_to_unique: &[Option<usize>],
    unique_results: &[Option<String>],
    on_progress: &mut dyn FnMut(usize, usize),
) {
    let total = outputs.len();
    while *commit_cursor < total {
        match slot_to_unique[*commit_cursor] {
            None => {
                outputs[*commit_cursor] = String::new();
                *commit_cursor += 1;
                on_progress(*commit_cursor, total);
            }
            Some(uid) => {
                if let Some(ref tr) = unique_results[uid] {
                    outputs[*commit_cursor] = tr.clone();
                    *commit_cursor += 1;
                    on_progress(*commit_cursor, total);
                } else {
                    break;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn translate_items_serial<E: TranslationEngine + ?Sized>(
    items: &[String],
    dedup: &DeduplicatedItems<'_>,
    batches: &[PreparedBatch<'_>],
    engine: &E,
    resolved_target: &str,
    glossary: Option<&Glossary>,
    compiled_glossary: Option<&CompiledGlossary>,
    prompt_template: Option<&str>,
    style_guidance: Option<&str>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<Vec<String>, TranslationError> {
    let total = items.len();
    let mut outputs = vec![String::new(); total];
    let mut unique_results: Vec<Option<String>> = vec![None; dedup.unique_texts.len()];
    let mut commit_cursor = 0usize;

    // Emit leading empty items immediately
    advance_ordered_progress(
        &mut commit_cursor,
        &mut outputs,
        &dedup.slot_to_unique,
        &unique_results,
        on_progress,
    );

    for batch in batches {
        check_cancelled(cancel)?;
        let outcome = execute_single_batch(
            batch,
            &dedup.unique_texts,
            engine,
            resolved_target,
            glossary,
            compiled_glossary,
            prompt_template,
            style_guidance,
            cancel,
            false,
        )?;
        if let BatchOutcome::Done(pairs) = outcome {
            for (uid, tr) in pairs {
                unique_results[uid] = Some(tr);
            }
            advance_ordered_progress(
                &mut commit_cursor,
                &mut outputs,
                &dedup.slot_to_unique,
                &unique_results,
                on_progress,
            );
        }
    }

    advance_ordered_progress(
        &mut commit_cursor,
        &mut outputs,
        &dedup.slot_to_unique,
        &unique_results,
        on_progress,
    );
    Ok(outputs)
}

struct AimdState {
    window: usize,
    max_window: usize,
    min_window_seen: usize,
    in_flight: usize,
    success_streak: usize,
    cooldown_until: Option<Instant>,
    queue: VecDeque<(usize, u32)>,
    remaining_batches: usize,
    aborted: bool,
}

enum WorkerEvent {
    BatchDone(Vec<(usize, String)>),
    Failed(TranslationError),
}

/// Translate an ordered list of subtitle/paragraph items with configurable batch size and
/// `std::thread::scope` AIMD adaptive concurrency (multiplicative decrease on HTTP 429,
/// additive increase on sustained success, cross-document exact deduplication, and 1:1
/// ordered monotonic `on_progress` reporting).
#[allow(clippy::too_many_arguments)]
pub fn translate_subtitle_items_with_config<E: TranslationEngine + Sync + ?Sized>(
    items: &[String],
    engine: &E,
    config: DocBatchConfig,
    resolved_target: &str,
    glossary: Option<&Glossary>,
    prompt_template: Option<&str>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<Vec<String>, TranslationError> {
    check_cancelled(cancel)?;
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let dedup = deduplicate_batch_items(items);
    if dedup.unique_texts.is_empty() {
        for done in 1..=items.len() {
            on_progress(done, items.len());
        }
        return Ok(vec![String::new(); items.len()]);
    }

    let compiled_glossary = glossary.map(|g| g.compiled(resolved_target));
    let style_guidance = extract_batch_style_guidance(prompt_template, resolved_target);
    let batches = build_prepared_batches(items, &dedup, config.batch_items, config.max_chars);
    let max_workers = config.concurrency.clamp(1, 16).min(batches.len());

    if max_workers <= 1 {
        return translate_items_serial(
            items,
            &dedup,
            &batches,
            engine,
            resolved_target,
            glossary,
            compiled_glossary.as_deref(),
            prompt_template,
            style_guidance.as_deref(),
            cancel,
            on_progress,
        );
    }

    let total = items.len();
    let mut outputs = vec![String::new(); total];
    let mut unique_results: Vec<Option<String>> = vec![None; dedup.unique_texts.len()];
    let mut commit_cursor = 0usize;
    advance_ordered_progress(
        &mut commit_cursor,
        &mut outputs,
        &dedup.slot_to_unique,
        &unique_results,
        on_progress,
    );

    let queue: VecDeque<(usize, u32)> = (0..batches.len()).map(|i| (i, 0u32)).collect();
    let shared = (
        Mutex::new(AimdState {
            window: max_workers,
            max_window: max_workers,
            min_window_seen: max_workers,
            in_flight: 0,
            success_streak: 0,
            cooldown_until: None,
            queue,
            remaining_batches: batches.len(),
            aborted: false,
        }),
        Condvar::new(),
    );
    let abort_flag = AtomicBool::new(false);
    let base_backoff_ms = config.rate_limit_backoff_ms.max(5);

    let mut fatal_err: Option<TranslationError> = None;

    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<WorkerEvent>();
        let shared_ref = &shared;
        let abort_ref = &abort_flag;
        let batches_ref = &batches;
        let unique_texts_ref = &dedup.unique_texts;
        let compiled_opt = compiled_glossary.as_deref();
        let style_opt = style_guidance.as_deref();

        for _ in 0..max_workers {
            let worker_tx = tx.clone();
            scope.spawn(move || loop {
                let task = {
                    let (lock, cv) = shared_ref;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if st.aborted
                            || abort_ref.load(Ordering::Relaxed)
                            || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                        {
                            st.aborted = true;
                            cv.notify_all();
                            return;
                        }
                        if st.remaining_batches == 0 {
                            return;
                        }
                        if let Some(until) = st.cooldown_until {
                            let now = Instant::now();
                            if now < until {
                                let wait = (until - now).min(Duration::from_millis(25));
                                let (g, _) = cv
                                    .wait_timeout(st, wait)
                                    .unwrap_or_else(|e| e.into_inner());
                                st = g;
                                continue;
                            }
                            st.cooldown_until = None;
                        }
                        if st.in_flight < st.window {
                            if let Some(item) = st.queue.pop_front() {
                                st.in_flight += 1;
                                break item;
                            }
                        }
                        if st.queue.is_empty() && st.in_flight == 0 {
                            return;
                        }
                        let (g, _) = cv
                            .wait_timeout(st, Duration::from_millis(25))
                            .unwrap_or_else(|e| e.into_inner());
                        st = g;
                    }
                };

                let (batch_idx, attempt) = task;
                let intercept_429 = attempt < MAX_AIMD_RATE_RETRIES;
                let res = execute_single_batch(
                    &batches_ref[batch_idx],
                    unique_texts_ref,
                    engine,
                    resolved_target,
                    glossary,
                    compiled_opt,
                    prompt_template,
                    style_opt,
                    cancel,
                    intercept_429,
                );

                match res {
                    Ok(BatchOutcome::Done(pairs)) => {
                        {
                            let (lock, cv) = shared_ref;
                            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                            st.in_flight = st.in_flight.saturating_sub(1);
                            st.remaining_batches = st.remaining_batches.saturating_sub(1);
                            if st.window < st.max_window {
                                st.success_streak += 1;
                                if st.success_streak >= st.window {
                                    st.window += 1;
                                    st.success_streak = 0;
                                }
                            }
                            cv.notify_all();
                        }
                        let _ = worker_tx.send(WorkerEvent::BatchDone(pairs));
                    }
                    Ok(BatchOutcome::RateLimited(_err)) => {
                        let (lock, cv) = shared_ref;
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        st.in_flight = st.in_flight.saturating_sub(1);
                        // Multiplicative decrease (AIMD)
                        st.window = (st.window / 2).max(1);
                        st.min_window_seen = st.min_window_seen.min(st.window);
                        st.success_streak = 0;
                        let backoff = base_backoff_ms.saturating_mul(1u64 << attempt.min(4));
                        st.cooldown_until = Some(Instant::now() + Duration::from_millis(backoff));
                        st.queue.push_front((batch_idx, attempt + 1));
                        cv.notify_all();
                    }
                    Err(err) => {
                        abort_ref.store(true, Ordering::Relaxed);
                        {
                            let (lock, cv) = shared_ref;
                            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                            st.in_flight = st.in_flight.saturating_sub(1);
                            st.aborted = true;
                            cv.notify_all();
                        }
                        let _ = worker_tx.send(WorkerEvent::Failed(err));
                        return;
                    }
                }
            });
        }
        drop(tx);

        let mut completed_batches = 0usize;
        while completed_batches < batches.len() {
            match rx.recv() {
                Ok(WorkerEvent::BatchDone(pairs)) => {
                    completed_batches += 1;
                    for (uid, tr) in pairs {
                        unique_results[uid] = Some(tr);
                    }
                    advance_ordered_progress(
                        &mut commit_cursor,
                        &mut outputs,
                        &dedup.slot_to_unique,
                        &unique_results,
                        on_progress,
                    );
                }
                Ok(WorkerEvent::Failed(err)) => {
                    fatal_err = Some(err);
                    break;
                }
                Err(_) => break,
            }
        }
    });

    if let Some(err) = fatal_err {
        return Err(err);
    }
    check_cancelled(cancel)?;
    advance_ordered_progress(
        &mut commit_cursor,
        &mut outputs,
        &dedup.slot_to_unique,
        &unique_results,
        on_progress,
    );
    Ok(outputs)
}

/// Translate an ordered list of subtitle/paragraph text items using source-sliding-window
/// numbered batching (`SUBTITLE_BATCH_SIZE` items per batch + `SUBTITLE_CONTEXT_WINDOW`
/// preceding & `SUBTITLE_LOOKAHEAD_WINDOW` lookahead source items), cross-document exact
/// deduplication, strict index validation, and per-item single-cue fallback.
#[allow(clippy::too_many_arguments)]
pub fn translate_subtitle_items(
    items: &[String],
    engine: &dyn TranslationEngine,
    resolved_target: &str,
    glossary: Option<&Glossary>,
    prompt_template: Option<&str>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<Vec<String>, TranslationError> {
    check_cancelled(cancel)?;
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let dedup = deduplicate_batch_items(items);
    if dedup.unique_texts.is_empty() {
        for done in 1..=items.len() {
            on_progress(done, items.len());
        }
        return Ok(vec![String::new(); items.len()]);
    }
    let compiled_glossary = glossary.map(|g| g.compiled(resolved_target));
    let style_guidance = extract_batch_style_guidance(prompt_template, resolved_target);
    let batches = build_prepared_batches(
        items,
        &dedup,
        SUBTITLE_BATCH_SIZE,
        SUBTITLE_BATCH_MAX_CHARS,
    );
    translate_items_serial(
        items,
        &dedup,
        &batches,
        engine,
        resolved_target,
        glossary,
        compiled_glossary.as_deref(),
        prompt_template,
        style_guidance.as_deref(),
        cancel,
        on_progress,
    )
}

/// Subdivide any prose range exceeding `max_segment_chars` via `document::split_passage`
/// so `.txt` / `.md` batching handles arbitrarily large paragraphs cleanly without hitting
/// `MAX_SOURCE_CHARS` (`4000`).
fn expand_markdown_prose_ranges(text: &str, max_segment_chars: usize) -> Vec<(usize, usize)> {
    let top = translation_ranges(text);
    let limit = max_segment_chars.clamp(500, MAX_SOURCE_CHARS);
    let mut out = Vec::with_capacity(top.len());
    let mut stack: Vec<(usize, usize)> = top.into_iter().rev().collect();
    while let Some((s, e)) = stack.pop() {
        if text[s..e].chars().count() > limit {
            if let Some([left, right]) = split_passage(text, s, e) {
                stack.push(right);
                stack.push(left);
                continue;
            }
        }
        out.push((s, e));
    }
    out
}

type DocItemsRunner<'a> = dyn FnMut(&[String], &str) -> Result<Vec<String>, TranslationError> + 'a;

#[allow(clippy::too_many_arguments)]
fn translate_document_with_runner(
    input: &Path,
    output: &Path,
    mode: DocOutputMode,
    target: &str,
    cancel: Option<&AtomicBool>,
    run_items: &mut DocItemsRunner<'_>,
) -> Result<usize, TranslationError> {
    check_cancelled(cancel)?;
    let fmt = DocFileFormat::from_path(input).map_err(TranslationError::Other)?;

    match fmt {
        DocFileFormat::Srt => {
            let raw = read_doc_utf8(input).map_err(TranslationError::Other)?;
            let cues = parse_srt(&raw).map_err(TranslationError::Other)?;
            let sample: String = cues
                .iter()
                .take(10)
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let resolved_target = resolve_target(&sample, target).map_err(TranslationError::Other)?;
            let total = cues.len();
            let source_texts: Vec<String> = cues.iter().map(|c| c.text.clone()).collect();
            let translated_texts = run_items(&source_texts, &resolved_target)?;
            let out_cues: Vec<SrtCue> = cues
                .into_iter()
                .zip(translated_texts)
                .map(|(cue, translated_text)| {
                    let final_text = match mode {
                        DocOutputMode::TranslatedOnly => translated_text,
                        DocOutputMode::Bilingual => {
                            if cue.text.trim().is_empty() || translated_text.trim().is_empty() {
                                cue.text
                            } else {
                                format!("{}\n{}", cue.text, translated_text)
                            }
                        }
                    };
                    SrtCue {
                        index: cue.index,
                        timing: cue.timing,
                        text: final_text,
                    }
                })
                .collect();
            let rendered = render_srt(&out_cues);
            atomic_write_bytes(output, rendered.as_bytes())
                .map_err(|e| TranslationError::Other(format!("写入译文字幕失败：{e}")))?;
            Ok(total)
        }
        DocFileFormat::Vtt => {
            let raw = read_doc_utf8(input).map_err(TranslationError::Other)?;
            let mut doc = parse_vtt(&raw).map_err(TranslationError::Other)?;
            let cue_indices: Vec<usize> = doc
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| matches!(b, VttBlock::Cue { .. }).then_some(i))
                .collect();
            let source_texts: Vec<String> = cue_indices
                .iter()
                .map(|&i| match &doc.blocks[i] {
                    VttBlock::Cue { text, .. } => text.clone(),
                    VttBlock::Raw(_) => unreachable!(),
                })
                .collect();
            let sample: String = source_texts
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let resolved_target = resolve_target(&sample, target).map_err(TranslationError::Other)?;
            let total = source_texts.len();
            let translated_texts = run_items(&source_texts, &resolved_target)?;
            for (&blk_idx, translated_text) in cue_indices.iter().zip(translated_texts) {
                if let VttBlock::Cue { text, .. } = &mut doc.blocks[blk_idx] {
                    *text = match mode {
                        DocOutputMode::TranslatedOnly => translated_text,
                        DocOutputMode::Bilingual => {
                            if text.trim().is_empty() || translated_text.trim().is_empty() {
                                text.clone()
                            } else {
                                format!("{text}\n{translated_text}")
                            }
                        }
                    };
                }
            }
            let rendered = render_vtt(&doc);
            atomic_write_bytes(output, rendered.as_bytes())
                .map_err(|e| TranslationError::Other(format!("写入译文 VTT 字幕失败：{e}")))?;
            Ok(total)
        }
        DocFileFormat::Ass => {
            let raw = read_doc_utf8(input).map_err(TranslationError::Other)?;
            let mut doc = parse_ass(&raw).map_err(TranslationError::Other)?;
            let protected: Vec<ProtectedAssDialogue> = doc
                .dialogues
                .iter()
                .map(|d| protect_ass_dialogue_text(&d.text))
                .collect();
            let source_texts: Vec<String> = protected
                .iter()
                .map(|p| p.masked_for_llm.clone())
                .collect();
            let sample: String = source_texts
                .iter()
                .filter(|s| !s.trim().is_empty())
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let resolved_target = if sample.is_empty() {
                target.to_string()
            } else {
                resolve_target(&sample, target).map_err(TranslationError::Other)?
            };
            let total = doc.dialogues.len();
            let translated_texts = run_items(&source_texts, &resolved_target)?;
            for ((dlg, prot), translated_raw) in doc
                .dialogues
                .iter()
                .zip(protected.iter())
                .zip(translated_texts)
            {
                let final_body = if prot.masked_for_llm.is_empty() {
                    prot.body_original.clone()
                } else {
                    let restored = restore_ass_dialogue_text(prot, &translated_raw);
                    match mode {
                        DocOutputMode::TranslatedOnly => restored,
                        DocOutputMode::Bilingual => {
                            if restored.trim().is_empty() {
                                prot.body_original.clone()
                            } else {
                                format!("{}\\N{}", prot.body_original, restored)
                            }
                        }
                    }
                };
                doc.lines[dlg.line_index] =
                    format!("{}{}{}", dlg.prefix, prot.leading_tags, final_body);
            }
            let rendered = render_ass(&doc);
            atomic_write_bytes(output, rendered.as_bytes())
                .map_err(|e| TranslationError::Other(format!("写入译文 ASS 字幕失败：{e}")))?;
            Ok(total)
        }
        DocFileFormat::Docx => {
            let bytes = read_doc_bytes(input, MAX_CONTAINER_DOC_BYTES, "16 MB")
                .map_err(TranslationError::Other)?;
            let mut archive = ZipArchive::from_slice(&bytes).map_err(TranslationError::Other)?;
            if !archive.contains("word/document.xml") {
                return Err(TranslationError::Other(
                    "无效的 DOCX 文件（缺少 word/document.xml）。".into(),
                ));
            }
            let mut xml_parts: Vec<String> = vec!["word/document.xml".into()];
            let mut extra_parts: Vec<String> = archive
                .entry_names()
                .into_iter()
                .filter(|n| {
                    (n.starts_with("word/header") || n.starts_with("word/footer"))
                        && n.ends_with(".xml")
                })
                .map(str::to_string)
                .collect();
            extra_parts.sort();
            xml_parts.extend(extra_parts);

            let mut part_docs: Vec<(String, String, Vec<DocxParagraphSpan>, usize)> = Vec::new();
            let mut all_texts: Vec<String> = Vec::new();
            for part_name in xml_parts {
                let xml = archive
                    .read_entry_utf8(&part_name)
                    .map_err(TranslationError::Other)?;
                let spans = extract_docx_paragraphs(&xml);
                let before_len = all_texts.len();
                collect_docx_texts(&spans, &mut all_texts);
                let added = all_texts.len() - before_len;
                part_docs.push((part_name, xml, spans, added));
            }
            if all_texts.is_empty() {
                return Err(TranslationError::Other(
                    "DOCX 文档中未找到可翻译的正文段落。".into(),
                ));
            }
            let sample: String = all_texts.iter().take(10).cloned().collect::<Vec<_>>().join("\n");
            let resolved_target = resolve_target(&sample, target).map_err(TranslationError::Other)?;
            let total = all_texts.len();
            let translated_all = run_items(&all_texts, &resolved_target)?;

            let mut offset = 0usize;
            for (part_name, xml, spans, n) in part_docs {
                if n > 0 {
                    let slice = &translated_all[offset..offset + n];
                    let rewritten = rewrite_docx_xml(&xml, &spans, slice, mode);
                    archive
                        .set_entry_stored(&part_name, rewritten.into_bytes())
                        .map_err(TranslationError::Other)?;
                    offset += n;
                }
            }
            let out_bytes = archive.to_zip_bytes(false).map_err(TranslationError::Other)?;
            atomic_write_bytes(output, &out_bytes)
                .map_err(|e| TranslationError::Other(format!("写入译文 DOCX 失败：{e}")))?;
            Ok(total)
        }
        DocFileFormat::Epub => {
            let bytes = read_doc_bytes(input, MAX_CONTAINER_DOC_BYTES, "16 MB")
                .map_err(TranslationError::Other)?;
            let mut archive = ZipArchive::from_slice(&bytes).map_err(TranslationError::Other)?;
            let opf_path = find_epub_opf_path(&archive).map_err(TranslationError::Other)?;
            let chapters =
                collect_epub_chapter_paths(&archive, &opf_path).map_err(TranslationError::Other)?;

            let mut chapter_docs: Vec<(String, String, Vec<EpubBlockSpan>)> = Vec::new();
            let mut all_texts: Vec<String> = Vec::new();
            for ch_path in chapters {
                let xhtml = archive
                    .read_entry_utf8(&ch_path)
                    .map_err(TranslationError::Other)?;
                let blocks = extract_epub_blocks(&xhtml);
                for b in &blocks {
                    all_texts.push(b.plain_text.clone());
                }
                chapter_docs.push((ch_path, xhtml, blocks));
            }
            if all_texts.is_empty() {
                return Err(TranslationError::Other(
                    "EPUB 电子书中未找到可翻译的正文段落。".into(),
                ));
            }
            let sample: String = all_texts.iter().take(10).cloned().collect::<Vec<_>>().join("\n");
            let resolved_target = resolve_target(&sample, target).map_err(TranslationError::Other)?;
            let total = all_texts.len();
            let translated_all = run_items(&all_texts, &resolved_target)?;

            let mut offset = 0usize;
            for (ch_path, xhtml, blocks) in chapter_docs {
                let n = blocks.len();
                if n > 0 {
                    let slice = &translated_all[offset..offset + n];
                    let rewritten = rewrite_epub_xhtml(&xhtml, &blocks, slice, mode);
                    archive
                        .set_entry_stored(&ch_path, rewritten.into_bytes())
                        .map_err(TranslationError::Other)?;
                    offset += n;
                }
            }
            let out_bytes = archive.to_zip_bytes(true).map_err(TranslationError::Other)?;
            atomic_write_bytes(output, &out_bytes)
                .map_err(|e| TranslationError::Other(format!("写入译文 EPUB 失败：{e}")))?;
            Ok(total)
        }
        DocFileFormat::Txt | DocFileFormat::Md => {
            let raw = read_doc_utf8(input).map_err(TranslationError::Other)?;
            let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
            if normalized.trim().is_empty() {
                return Err(TranslationError::Other("文档内容为空。".into()));
            }
            let sub_ranges = expand_markdown_prose_ranges(&normalized, 2400);
            if sub_ranges.is_empty() {
                let mut final_bytes = normalized.into_bytes();
                if !final_bytes.ends_with(b"\n") {
                    final_bytes.push(b'\n');
                }
                atomic_write_bytes(output, &final_bytes)
                    .map_err(|e| TranslationError::Other(format!("写入译文文档失败：{e}")))?;
                return Ok(1);
            }
            let resolved_target = resolve_document_target(&normalized, target)
                .map_err(TranslationError::Other)?;
            let source_items: Vec<String> = sub_ranges
                .iter()
                .map(|&(s, e)| normalized[s..e].to_string())
                .collect();
            let translated_items = run_items(&source_items, &resolved_target)?;

            let output_text = match mode {
                DocOutputMode::TranslatedOnly => {
                    let mut out = String::with_capacity(normalized.len() + normalized.len() / 3);
                    let mut cursor = 0usize;
                    for (&(start, end), tr) in sub_ranges.iter().zip(translated_items.iter()) {
                        if cursor < start {
                            out.push_str(&normalized[cursor..start]);
                        } else if !out.is_empty()
                            && !is_spaceless_language(&resolved_target)
                            && !out.ends_with(char::is_whitespace)
                            && !tr.starts_with(char::is_whitespace)
                        {
                            out.push(' ');
                        }
                        out.push_str(tr);
                        cursor = end;
                    }
                    if cursor < normalized.len() {
                        out.push_str(&normalized[cursor..]);
                    }
                    out
                }
                DocOutputMode::Bilingual => {
                    let segments: Vec<(RichText, RichText)> = source_items
                        .into_iter()
                        .zip(translated_items)
                        .map(|(s, t)| (RichText::plain(s), RichText::plain(t)))
                        .collect();
                    match fmt {
                        DocFileFormat::Md => {
                            build_bilingual_markdown(&normalized, &segments, &resolved_target)
                        }
                        DocFileFormat::Txt => segments
                            .iter()
                            .map(|(s, t)| format!("{}\n\n{}", s.text.trim(), t.text.trim()))
                            .collect::<Vec<_>>()
                            .join("\n\n---\n\n"),
                        _ => unreachable!(),
                    }
                }
            };
            let mut final_bytes = output_text.into_bytes();
            if !final_bytes.ends_with(b"\n") {
                final_bytes.push(b'\n');
            }
            atomic_write_bytes(output, &final_bytes)
                .map_err(|e| TranslationError::Other(format!("写入译文文档失败：{e}")))?;
            Ok(sub_ranges.len().max(1))
        }
    }
}

/// Translate a document or subtitle file with explicit [`DocBatchConfig`] (enabling 8-way AIMD
/// cloud concurrency, large batches, cross-document deduplication, and `.md`/`.txt` batching).
#[allow(clippy::too_many_arguments)]
pub fn translate_document_file_with_config<E: TranslationEngine + Sync + ?Sized>(
    input: &Path,
    output: &Path,
    mode: DocOutputMode,
    engine: &E,
    config: DocBatchConfig,
    target: &str,
    glossary: Option<&Glossary>,
    prompt_template: Option<&str>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<usize, TranslationError> {
    translate_document_with_runner(
        input,
        output,
        mode,
        target,
        cancel,
        &mut |items, resolved| {
            translate_subtitle_items_with_config(
                items,
                engine,
                config,
                resolved,
                glossary,
                prompt_template,
                cancel,
                on_progress,
            )
        },
    )
}

/// Convenience cloud entrypoint using [`DocBatchConfig::CLOUD`] (`concurrency = 8, batch_items = 25, max_chars = 4500`).
#[allow(clippy::too_many_arguments)]
pub fn translate_document_file_cloud<E: TranslationEngine + Sync + ?Sized>(
    input: &Path,
    output: &Path,
    mode: DocOutputMode,
    engine: &E,
    target: &str,
    glossary: Option<&Glossary>,
    prompt_template: Option<&str>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<usize, TranslationError> {
    translate_document_file_with_config(
        input,
        output,
        mode,
        engine,
        DocBatchConfig::CLOUD,
        target,
        glossary,
        prompt_template,
        cancel,
        on_progress,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn translate_document_file(
    input: &Path,
    output: &Path,
    mode: DocOutputMode,
    engine: &dyn TranslationEngine,
    target: &str,
    glossary: Option<&Glossary>,
    prompt_template: Option<&str>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<usize, TranslationError> {
    translate_document_with_runner(
        input,
        output,
        mode,
        target,
        cancel,
        &mut |items, resolved| {
            translate_subtitle_items(
                items,
                engine,
                resolved,
                glossary,
                prompt_template,
                cancel,
                on_progress,
            )
        },
    )
}

fn quote_prefix_len(line_prefix: &str) -> usize {
    let b = line_prefix.as_bytes();
    let mut i = 0usize;
    while i < b.len() && i < 3 && b[i] == b' ' {
        i += 1;
    }
    let mut depth = 0usize;
    while i < b.len() && b[i] == b'>' {
        depth += 1;
        i += 1;
        if i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
            i += 1;
        }
    }
    if depth > 0 {
        i
    } else {
        0
    }
}

fn is_heading_prefix(rest: &str) -> bool {
    let trimmed = rest.trim_start_matches(' ');
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && trimmed[hashes..].starts_with([' ', '\t'])
}

fn continuation_indent(rest: &str) -> String {
    rest.chars()
        .map(|c| if c == '\t' { '\t' } else { ' ' })
        .collect()
}

/// Reconstruct a structure-preserving bilingual Markdown document from the original
/// normalized source and the translated prose segments emitted by `translate_incrementally`.
/// Preserves fenced code blocks, horizontal rules, `#` headings, `- ` / numbered bullets,
/// and `> ` blockquotes verbatim.
fn build_bilingual_markdown(
    normalized: &str,
    segments: &[(RichText, RichText)],
    target_code: &str,
) -> String {
    let top_ranges = translation_ranges(normalized);
    if top_ranges.is_empty() {
        return normalized.to_string();
    }

    let mut out = String::with_capacity(normalized.len() * 2);
    let mut cursor = 0usize;
    let mut seg_idx = 0usize;

    for &(rs, re) in &top_ranges {
        let mut pos = rs;
        let mut translated_parts: Vec<(usize, usize, &str)> = Vec::new();
        while seg_idx < segments.len() && pos < re {
            let src_slice = segments[seg_idx].0.text.as_str();
            if src_slice.is_empty() {
                seg_idx += 1;
                continue;
            }
            if let Some(rel) = normalized[pos..re].find(src_slice) {
                let seg_start = pos + rel;
                let seg_end = seg_start + src_slice.len();
                let res_trimmed = segments[seg_idx].1.text.trim();
                if !res_trimmed.is_empty() {
                    translated_parts.push((seg_start, seg_end, res_trimmed));
                }
                pos = seg_end;
                seg_idx += 1;
            } else {
                break;
            }
        }

        let mut combined_translation = String::new();
        let mut prev_seg_end: Option<usize> = None;
        for (idx, &(seg_start, seg_end, text)) in translated_parts.iter().enumerate() {
            if idx > 0 {
                let gap = prev_seg_end
                    .and_then(|pe| normalized.get(pe..seg_start))
                    .unwrap_or("");
                if gap.contains('\n') {
                    combined_translation.push('\n');
                } else if !is_spaceless_language(target_code) {
                    combined_translation.push(' ');
                }
            }
            combined_translation.push_str(text);
            prev_seg_end = Some(seg_end);
        }

        let line_start = normalized[..rs].rfind('\n').map_or(0, |i| i + 1);
        let line_end = normalized[re..].find('\n').map_or(normalized.len(), |i| re + i);
        let line_prefix = &normalized[line_start..rs];

        if cursor < line_end {
            out.push_str(&normalized[cursor..line_end]);
            cursor = line_end;
        }

        let trans_trimmed = combined_translation.trim();
        if trans_trimmed.is_empty() {
            continue;
        }

        let q_len = quote_prefix_len(line_prefix);
        let quote_prefix = &line_prefix[..q_len];
        let rest_prefix = &line_prefix[q_len..];

        if is_heading_prefix(rest_prefix) {
            let single_line = trans_trimmed.replace('\n', " ");
            out.push('\n');
            out.push_str(line_prefix);
            out.push_str(single_line.trim());
        } else if !rest_prefix.trim().is_empty() {
            let cont = continuation_indent(rest_prefix);
            for line in trans_trimmed.lines() {
                out.push('\n');
                out.push_str(quote_prefix);
                out.push_str(&cont);
                out.push_str(line);
            }
        } else if !quote_prefix.is_empty() {
            for line in trans_trimmed.lines() {
                out.push('\n');
                out.push_str(quote_prefix);
                out.push_str(line);
            }
        } else {
            out.push_str("\n\n");
            if !line_prefix.is_empty() {
                for (li, line) in trans_trimmed.lines().enumerate() {
                    if li > 0 {
                        out.push('\n');
                    }
                    out.push_str(line_prefix);
                    out.push_str(line);
                }
            } else {
                out.push_str(trans_trimmed);
            }
        }
    }

    if cursor < normalized.len() {
        out.push_str(&normalized[cursor..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct StubEngine;
    impl TranslationEngine for StubEngine {
        fn complete_instruction(
            &self,
            instruction: &str,
            _temperature: f32,
            _cancel: Option<&AtomicBool>,
            _on_partial: Option<&mut dyn FnMut(&str)>,
        ) -> Result<String, TranslationError> {
            Ok(instruction.to_string())
        }

        fn translate_plain(
            &self,
            text: &str,
            target: &str,
            _template: Option<&str>,
            _hints: &str,
            _cancel: Option<&AtomicBool>,
            _on_partial: Option<&mut dyn FnMut(&str)>,
        ) -> Result<String, TranslationError> {
            Ok(format!("[{target}] {}", text.trim()))
        }
    }

    #[test]
    fn parse_srt_separates_cues_across_whitespace_blank_lines() {
        let srt = "1\n00:00:01,000 --> 00:00:03,000\nFirst line\n  \t \n2\n00:00:04,000 --> 00:00:06,000\nSecond line\n   \n\t\n3\n00:00:07,000 --> 00:00:09,000\nThird line\n";
        let cues = parse_srt(srt).unwrap();
        assert_eq!(cues.len(), 3);
        assert_eq!(cues[0].index, "1");
        assert_eq!(cues[0].text, "First line");
        assert_eq!(cues[1].index, "2");
        assert_eq!(cues[1].text, "Second line");
        assert_eq!(cues[2].index, "3");
        assert_eq!(cues[2].text, "Third line");
    }

    #[test]
    fn bilingual_markdown_preserves_code_blocks_headings_bullets_and_quotes() {
        let dir = std::env::temp_dir().join(format!(
            "bf-doc-md-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let md_in = dir.join("guide.md");
        let md_out = dir.join("guide.zh.bilingual.md");
        let source_md = "\
# Welcome Guide

Intro paragraph here.

```rust
fn main() {
    let x = 42;
}
```

- First bullet item
- Second bullet item

> Wise blockquote line

End paragraph.
";
        fs::write(&md_in, source_md).unwrap();

        translate_document_file(
            &md_in,
            &md_out,
            DocOutputMode::Bilingual,
            &StubEngine,
            "zh",
            None,
            None,
            None,
            &mut |_, _| {},
        )
        .unwrap();

        let out = fs::read_to_string(&md_out).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert!(out.contains("```rust\nfn main() {\n    let x = 42;\n}\n```"), "code block lost:\n{out}");
        assert!(out.contains("# Welcome Guide\n# [zh] Welcome Guide"), "heading lost:\n{out}");
        assert!(out.contains("- First bullet item\n  [zh] First bullet item"), "bullet 1 lost:\n{out}");
        assert!(out.contains("- Second bullet item\n  [zh] Second bullet item"), "bullet 2 lost:\n{out}");
        assert!(out.contains("> Wise blockquote line\n> [zh] Wise blockquote line"), "blockquote lost:\n{out}");
        assert!(out.contains("Intro paragraph here.\n\n[zh] Intro paragraph here."), "intro para lost:\n{out}");
        assert!(out.contains("End paragraph.\n\n[zh] End paragraph."), "end para lost:\n{out}");
    }

    #[test]
    fn srt_sliding_window_batches_with_context_and_falls_back_for_dropped_indices() {
        use std::sync::{Arc, Mutex};

        struct BatchMockEngine {
            prompts: Arc<Mutex<Vec<String>>>,
            single_fallbacks: Arc<Mutex<Vec<String>>>,
            drop_index_in_first_batch: Option<usize>,
        }

        impl TranslationEngine for BatchMockEngine {
            fn complete_instruction(
                &self,
                instruction: &str,
                _temperature: f32,
                cancel: Option<&AtomicBool>,
                _on_partial: Option<&mut dyn FnMut(&str)>,
            ) -> Result<String, TranslationError> {
                check_cancelled(cancel)?;
                let mut prompts = self.prompts.lock().unwrap();
                let batch_no = prompts.len();
                prompts.push(instruction.to_string());
                drop(prompts);

                let body = instruction
                    .split_once(SUBTITLE_PROMPT_SENTINEL)
                    .map(|(_, b)| b)
                    .unwrap_or("");
                let mut out = String::new();
                for line in body.lines() {
                    let trimmed = line.trim();
                    if let Some(rest) = trimmed.strip_prefix('[') {
                        if let Some((num_s, text)) = rest.split_once(']') {
                            if let Ok(k) = num_s.parse::<usize>() {
                                if batch_no == 0 && self.drop_index_in_first_batch == Some(k) {
                                    // Simulate model accidentally omitting index k
                                    continue;
                                }
                                out.push_str(&format!("[{k}] 译:{}\n", text.trim()));
                            }
                        }
                    }
                }
                Ok(out)
            }

            fn translate_plain(
                &self,
                text: &str,
                _target: &str,
                _template: Option<&str>,
                _hints: &str,
                cancel: Option<&AtomicBool>,
                _on_partial: Option<&mut dyn FnMut(&str)>,
            ) -> Result<String, TranslationError> {
                check_cancelled(cancel)?;
                self.single_fallbacks
                    .lock()
                    .unwrap()
                    .push(text.trim().to_string());
                Ok(format!("单条兜底:{}", text.trim()))
            }
        }

        // Build 13 cues -> batch 1 has cues 1..=10, batch 2 has cues 11..=13 with prior context from 8..=10
        let mut srt = String::new();
        for i in 1..=13usize {
            srt.push_str(&format!(
                "{i}\n00:00:{i:02},000 --> 00:00:{i:02},800\nLine number {i}.\n\n"
            ));
        }

        let dir = std::env::temp_dir().join(format!(
            "bf-srt-batch-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let srt_in = dir.join("film.srt");
        let srt_out = dir.join("film.zh.srt");
        fs::write(&srt_in, &srt).unwrap();

        let prompts = Arc::new(Mutex::new(Vec::new()));
        let fallbacks = Arc::new(Mutex::new(Vec::new()));
        let engine = BatchMockEngine {
            prompts: Arc::clone(&prompts),
            single_fallbacks: Arc::clone(&fallbacks),
            drop_index_in_first_batch: Some(4),
        };

        let mut progress = Vec::new();
        let count = translate_document_file(
            &srt_in,
            &srt_out,
            DocOutputMode::TranslatedOnly,
            &engine,
            "zh",
            None,
            None,
            None,
            &mut |d, t| progress.push((d, t)),
        )
        .unwrap();

        assert_eq!(count, 13);
        assert_eq!(progress.len(), 13);
        assert_eq!(progress.first().copied(), Some((1, 13)));
        assert_eq!(progress.last().copied(), Some((13, 13)));

        // Exactly 2 batch requests instead of 13 sequential requests
        let seen_prompts = prompts.lock().unwrap();
        assert_eq!(seen_prompts.len(), 2);
        // Batch 1 carries 2-sentence source lookahead (`11`, `12`); Batch 2 carries 3-sentence
        // preceding source window (`8`, `9`, `10`) with zero serial dependency on Batch 1's output!
        assert!(
            seen_prompts[0].contains("Line number 11.")
                && seen_prompts[0].contains("Line number 12."),
            "batch 1 missing lookahead source window:\n{}",
            seen_prompts[0]
        );
        assert!(
            seen_prompts[1].contains("Line number 8.")
                && seen_prompts[1].contains("Line number 9.")
                && seen_prompts[1].contains("Line number 10.")
                && !seen_prompts[1].contains("译:Line number 10."),
            "batch 2 missing decoupled source sliding-window context:\n{}",
            seen_prompts[1]
        );
        // Only the dropped index (#4) fell back to single-cue translation!
        assert_eq!(
            *fallbacks.lock().unwrap(),
            vec!["Line number 4.".to_string()]
        );

        let out_cues = parse_srt(&fs::read_to_string(&srt_out).unwrap()).unwrap();
        assert_eq!(out_cues.len(), 13);
        for (i, cue) in out_cues.iter().enumerate() {
            let idx = i + 1;
            assert_eq!(cue.index, idx.to_string());
            assert_eq!(
                cue.timing,
                format!("00:00:{idx:02},000 --> 00:00:{idx:02},800")
            );
            if idx == 4 {
                assert_eq!(cue.text, "单条兜底:Line number 4.");
            } else {
                assert_eq!(cue.text, format!("译:Line number {idx}."));
            }
        }

        // Cancellation mid-stream must abort cleanly
        let cancel = AtomicBool::new(true);
        let cancel_err = translate_document_file(
            &srt_in,
            &srt_out,
            DocOutputMode::TranslatedOnly,
            &engine,
            "zh",
            None,
            None,
            Some(&cancel),
            &mut |_, _| {},
        )
        .expect_err("cancelled SRT translation must return Cancelled");
        assert!(cancel_err.is_cancelled());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn subtitle_batch_uses_unique_cross_line_placeholders_and_injects_tone_and_custom_prompt() {
        use crate::core::glossary::{Glossary, GlossaryEntry};
        use crate::core::prompt::{compose_effective_prompt, TranslationTone};
        use std::sync::{Arc, Mutex};

        struct CaptureBatchEngine {
            prompts: Arc<Mutex<Vec<String>>>,
        }

        impl TranslationEngine for CaptureBatchEngine {
            fn complete_instruction(
                &self,
                instruction: &str,
                _temperature: f32,
                cancel: Option<&AtomicBool>,
                _on_partial: Option<&mut dyn FnMut(&str)>,
            ) -> Result<String, TranslationError> {
                check_cancelled(cancel)?;
                self.prompts.lock().unwrap().push(instruction.to_string());
                let body = instruction
                    .split_once(SUBTITLE_PROMPT_SENTINEL)
                    .map(|(_, b)| b)
                    .unwrap_or("");
                let mut out = String::new();
                for line in body.lines() {
                    let trimmed = line.trim();
                    if let Some(rest) = trimmed.strip_prefix('[') {
                        if let Some((num_s, text)) = rest.split_once(']') {
                            if let Ok(k) = num_s.parse::<usize>() {
                                out.push_str(&format!("[{k}] 译:{}\n", text.trim()));
                            }
                        }
                    }
                }
                Ok(out)
            }
        }

        let glossary = Glossary {
            entries: vec![
                GlossaryEntry {
                    source: "Bluefeather".into(),
                    translation: "蓝羽".into(),
                    target: "zh".into(),
                },
                GlossaryEntry {
                    source: "TensorCore".into(),
                    translation: "张量核心".into(),
                    target: "zh".into(),
                },
            ],
            protect_literals: true,
        };
        let custom = "请保持科幻电影台词节奏，面向{target_language}观众：\n{text}";
        let effective = compose_effective_prompt(Some(custom), "academic");

        let prompts = Arc::new(Mutex::new(Vec::new()));
        let engine = CaptureBatchEngine {
            prompts: Arc::clone(&prompts),
        };
        let items = vec![
            "Open Bluefeather and run `cargo test`.".to_string(),
            "Enable TensorCore on https://example.com/docs.".to_string(),
        ];

        let out = translate_subtitle_items(
            &items,
            &engine,
            "zh",
            Some(&glossary),
            effective.as_deref(),
            None,
            &mut |_, _| {},
        )
        .unwrap();

        assert_eq!(out.len(), 2);
        assert!(out[0].contains("蓝羽") && out[0].contains("`cargo test`"), "{out:?}");
        assert!(
            out[1].contains("张量核心") && out[1].contains("https://example.com/docs"),
            "{out:?}"
        );

        let seen = prompts.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let p = &seen[0];
        // Distinct per-line placeholder prefixes prevent cross-line ⟦BFTL1⟧ collision
        assert!(p.contains("⟦BFTL1_1⟧"), "missing line-1 placeholder:\n{p}");
        assert!(p.contains("⟦BFTL2_1⟧"), "missing line-2 placeholder:\n{p}");
        assert!(!p.contains("⟦BFTL1⟧"), "must not emit ambiguous shared ⟦BFTL1⟧:\n{p}");
        assert!(
            p.contains("⟦BFTL1_1⟧ 表示 \"Bluefeather\"")
                && p.contains("⟦BFTL2_1⟧ 表示 \"TensorCore\""),
            "batch hints must unambiguously map each cue's marker:\n{p}"
        );
        // Header rule should only be emitted once per batch
        assert_eq!(
            p.matches("每个占位符必须原样输出一次").count(),
            1,
            "placeholder rule header must not repeat per cue:\n{p}"
        );
        // Both academic tone guidance and custom prompt instructions must be injected
        assert!(
            p.contains(TranslationTone::Academic.guidance().unwrap()),
            "academic tone guidance missing from batch prompt:\n{p}"
        );
        assert!(
            p.contains("请保持科幻电影台词节奏，面向简体中文观众"),
            "custom prompt instructions missing from batch prompt:\n{p}"
        );
        assert!(!p.contains("{text}"), "raw {{text}} placeholder leaked:\n{p}");
        assert!(
            !p.contains("{target_language}"),
            "raw {{target_language}} placeholder leaked:\n{p}"
        );

        // Default prompt template without tone should produce no redundant style guidance
        assert_eq!(
            extract_batch_style_guidance(Some(DEFAULT_PROMPT_TEMPLATE), "zh"),
            None
        );
    }

    #[test]
    fn docx_preserves_native_omml_math_and_translates_outer_plus_nested_textbox_paragraphs() {
        let dir = std::env::temp_dir().join(format!(
            "bf-docx-math-txbx-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let docx_in = dir.join("paper.docx");
        let docx_pure = dir.join("paper.zh.docx");
        let docx_bi = dir.join("paper.zh.bilingual.docx");

        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">
  <w:body>
    <w:p><w:pPr><w:pStyle w:val="Normal"/></w:pPr><w:r><w:t>Inline formula </w:t></w:r><m:oMath><m:r><m:t>x+y=z</m:t></m:r></m:oMath><w:r><w:t> holds.</w:t></w:r></w:p>
    <w:p><m:oMathPara><m:oMath><m:r><m:t>E=mc^2</m:t></m:r></m:oMath></m:oMathPara><w:r><w:t>Display equation caption.</w:t></w:r></w:p>
    <w:p><w:pPr><w:pStyle w:val="Body"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>Outer paragraph with box.</w:t></w:r><w:r><w:drawing><wp:anchor><wps:txbx><w:txbxContent><w:p><w:r><w:t>Textbox line one</w:t></w:r></w:p><w:p><w:r><w:t>Textbox line two</w:t></w:r></w:p></w:txbxContent></wps:txbx></wp:anchor></w:drawing></w:r></w:p>
    <w:p><w:r><w:drawing><wp:anchor><wps:txbx><w:txbxContent><w:p><w:r><w:t>Box only paragraph</w:t></w:r></w:p></w:txbxContent></wps:txbx></wp:anchor></w:drawing></w:r></w:p>
  </w:body>
</w:document>"#;

        let mut zip = ZipArchive::new();
        zip.set_entry_stored("[Content_Types].xml", b"<Types/>".to_vec())
            .unwrap();
        zip.set_entry_stored("word/document.xml", doc_xml.as_bytes().to_vec())
            .unwrap();
        fs::write(&docx_in, zip.to_zip_bytes(false).unwrap()).unwrap();

        struct PrefixEngine;
        impl TranslationEngine for PrefixEngine {
            fn complete_instruction(
                &self,
                instruction: &str,
                _temperature: f32,
                cancel: Option<&AtomicBool>,
                _on_partial: Option<&mut dyn FnMut(&str)>,
            ) -> Result<String, TranslationError> {
                check_cancelled(cancel)?;
                let body = instruction
                    .split_once(SUBTITLE_PROMPT_SENTINEL)
                    .map(|(_, b)| b)
                    .unwrap_or("");
                let mut out = String::new();
                for line in body.lines() {
                    if let Some(rest) = line.trim().strip_prefix('[') {
                        if let Some((k, txt)) = rest.split_once(']') {
                            out.push_str(&format!("[{k}] 译:{}\n", txt.trim()));
                        }
                    }
                }
                Ok(out)
            }
            fn translate_plain(
                &self,
                text: &str,
                _target: &str,
                _template: Option<&str>,
                _hints: &str,
                cancel: Option<&AtomicBool>,
                _on_partial: Option<&mut dyn FnMut(&str)>,
            ) -> Result<String, TranslationError> {
                check_cancelled(cancel)?;
                Ok(format!("译:{}", text.trim()))
            }
        }

        // 1. TranslatedOnly mode
        let count = translate_document_file(
            &docx_in,
            &docx_pure,
            DocOutputMode::TranslatedOnly,
            &PrefixEngine,
            "zh",
            None,
            None,
            None,
            &mut |_, _| {},
        )
        .unwrap();
        // 6 translatable paragraphs: inline-math p, display-math p, outer p, 2 inner box p's, 1 box-only inner p
        assert_eq!(count, 6);

        let pure_zip = ZipArchive::from_bytes(&fs::read(&docx_pure).unwrap()).unwrap();
        let pure_xml = pure_zip.read_entry_utf8("word/document.xml").unwrap();
        // Native OMML math preserved intact, never wrapped in <w:r>, and never duplicated
        assert!(
            pure_xml.contains("<m:oMath><m:r><m:t>x+y=z</m:t></m:r></m:oMath>"),
            "inline m:oMath lost:\n{pure_xml}"
        );
        assert!(
            !pure_xml.contains("<w:r><m:oMath"),
            "m:oMath must stay direct child of w:p, not inside w:r:\n{pure_xml}"
        );
        assert_eq!(
            pure_xml.matches("<m:oMathPara>").count(),
            1,
            "m:oMathPara missing or duplicated:\n{pure_xml}"
        );
        assert_eq!(
            pure_xml.matches("E=mc^2").count(),
            1,
            "m:oMath inside m:oMathPara must not be duplicated:\n{pure_xml}"
        );
        // BOTH outer paragraph AND inner textbox paragraphs translated!
        assert!(pure_xml.contains("译:Outer paragraph with box."), "{pure_xml}");
        assert!(pure_xml.contains("译:Textbox line one"), "{pure_xml}");
        assert!(pure_xml.contains("译:Textbox line two"), "{pure_xml}");
        assert!(pure_xml.contains("译:Box only paragraph"), "{pure_xml}");
        assert!(pure_xml.contains("<w:rPr><w:b/></w:rPr>"), "{pure_xml}");

        // 2. Bilingual mode keeps original + translation for outer AND inner textbox without duplicating drawing
        translate_document_file(
            &docx_in,
            &docx_bi,
            DocOutputMode::Bilingual,
            &PrefixEngine,
            "zh",
            None,
            None,
            None,
            &mut |_, _| {},
        )
        .unwrap();
        let bi_zip = ZipArchive::from_bytes(&fs::read(&docx_bi).unwrap()).unwrap();
        let bi_xml = bi_zip.read_entry_utf8("word/document.xml").unwrap();
        assert_eq!(bi_xml.matches("<w:drawing>").count(), 2, "drawings must not duplicate:\n{bi_xml}");
        assert!(bi_xml.contains("<w:t>Outer paragraph with box.</w:t>"), "{bi_xml}");
        assert!(bi_xml.contains("译:Outer paragraph with box."), "{bi_xml}");
        assert!(bi_xml.contains("<w:t>Textbox line one</w:t>"), "{bi_xml}");
        assert!(bi_xml.contains("译:Textbox line one"), "{bi_xml}");
        assert!(bi_xml.contains("<m:oMath><m:r><m:t>x+y=z</m:t></m:r></m:oMath>"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ass_single_cue_fallback_and_glossary_protect_inline_override_tags_even_when_model_drops_markers() {
        // Mock engine that ALWAYS drops `⟦...⟧` markers in batch and single-cue attempts,
        // forcing `translate_rich` -> `ProtectedText::translate_fallback` (with `glossary: None`)!
        struct MarkerDroppingEngine;
        impl TranslationEngine for MarkerDroppingEngine {
            fn complete_instruction(
                &self,
                instruction: &str,
                _temperature: f32,
                cancel: Option<&AtomicBool>,
                _on_partial: Option<&mut dyn FnMut(&str)>,
            ) -> Result<String, TranslationError> {
                check_cancelled(cancel)?;
                if let Some((_, body)) = instruction.split_once(SUBTITLE_PROMPT_SENTINEL) {
                    // Simulate LLM accidentally deleting placeholders in batch output
                    let mut out = String::new();
                    for line in body.lines() {
                        if let Some(rest) = line.trim().strip_prefix('[') {
                            if let Some((k, txt)) = rest.split_once(']') {
                                let dropped = txt.replace(['⟦', '⟧'], "");
                                out.push_str(&format!("[{k}] 丢标记:{}\n", dropped.trim()));
                            }
                        }
                    }
                    return Ok(out);
                }
                // Single-cue call: if prompt contains a protected marker, drop it to trigger
                // `ProtectedText::translate_fallback`; on plain prose chunks, translate cleanly.
                let text = instruction.rsplit("\n\n").next().unwrap_or(instruction).trim();
                if text.contains("⟦") {
                    Ok("丢标记整句".to_string())
                } else {
                    Ok(format!("译[{text}]"))
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "bf-ass-fallback-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let ass_in = dir.join("ep.ass");
        let ass_out = dir.join("ep.zh.ass");

        let sample = "\
[Script Info]
Title: Test

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\an8}Hello {\\i1}brave{\\i0} world
Dialogue: 0,0:00:04.00,0:00:06.00,Default,,0,0,0,,Line one\\NLine two
";
        fs::write(&ass_in, sample).unwrap();

        translate_document_file(
            &ass_in,
            &ass_out,
            DocOutputMode::TranslatedOnly,
            &MarkerDroppingEngine,
            "zh",
            None, // Even with NO glossary, `⟦ASSk⟧` must still be protected!
            None,
            None,
            &mut |_, _| {},
        )
        .unwrap();

        let rendered = fs::read_to_string(&ass_out).unwrap();
        let parsed = parse_ass(&rendered).unwrap();
        assert_eq!(parsed.dialogues.len(), 2);
        assert!(
            parsed.dialogues[0].text.starts_with("{\\an8}")
                && parsed.dialogues[0].text.contains("{\\i1}")
                && parsed.dialogues[0].text.contains("{\\i0}")
                && parsed.dialogues[0].text.contains("译[brave]"),
            "ASS inline override tags lost on fallback: {:?}",
            parsed.dialogues[0].text
        );
        assert!(
            parsed.dialogues[1].text.contains("\\N")
                && parsed.dialogues[1].text.contains("译[Line one]")
                && parsed.dialogues[1].text.contains("译[Line two]"),
            "ASS \\N newline lost on fallback: {:?}",
            parsed.dialogues[1].text
        );
        assert!(!rendered.contains("⟦ASS"), "raw ASS marker leaked:\n{rendered}");
        assert!(!rendered.contains("⟦BFTL"), "raw BFTL marker leaked:\n{rendered}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_200_cues_aimd_429_backoff_dedup_1to1_alignment_and_md_batching() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;

        struct CloudAimdMockEngine {
            delay_ms: u64,
            in_flight: AtomicUsize,
            max_in_flight: AtomicUsize,
            batch_calls: AtomicUsize,
            single_fallbacks: AtomicUsize,
            injected_429s: AtomicUsize,
            target_429s: usize,
        }

        impl TranslationEngine for CloudAimdMockEngine {
            fn complete_instruction(
                &self,
                instruction: &str,
                _temperature: f32,
                cancel: Option<&AtomicBool>,
                _on_partial: Option<&mut dyn FnMut(&str)>,
            ) -> Result<String, TranslationError> {
                check_cancelled(cancel)?;
                let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                let mut prev_max = self.max_in_flight.load(Ordering::SeqCst);
                while cur > prev_max {
                    match self.max_in_flight.compare_exchange_weak(
                        prev_max,
                        cur,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    ) {
                        Ok(_) => break,
                        Err(actual) => prev_max = actual,
                    }
                }

                std::thread::sleep(Duration::from_millis(self.delay_ms));
                let call_no = self.batch_calls.fetch_add(1, Ordering::SeqCst);

                // Inject transient HTTP 429 rate-limit errors once concurrency ramps up
                if cur >= 2 && call_no >= 2 {
                    let prev_429 = self.injected_429s.load(Ordering::SeqCst);
                    if prev_429 < self.target_429s
                        && self
                            .injected_429s
                            .compare_exchange(
                                prev_429,
                                prev_429 + 1,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            )
                            .is_ok()
                    {
                        self.in_flight.fetch_sub(1, Ordering::SeqCst);
                        return Err(TranslationError::Other(
                            "云端 API 达到请求频率或用量限制（HTTP 429），请稍后重试。".into(),
                        ));
                    }
                }

                let body = instruction
                    .split_once(SUBTITLE_PROMPT_SENTINEL)
                    .map(|(_, b)| b)
                    .unwrap_or("");
                let mut out = String::new();
                for line in body.lines() {
                    if let Some(rest) = line.trim().strip_prefix('[') {
                        if let Some((k, txt)) = rest.split_once(']') {
                            if let Ok(num) = k.parse::<usize>() {
                                out.push_str(&format!("[{num}] 云译:{}\n", txt.trim()));
                            }
                        }
                    }
                }
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(out)
            }

            fn translate_plain(
                &self,
                text: &str,
                _target: &str,
                _template: Option<&str>,
                _hints: &str,
                cancel: Option<&AtomicBool>,
                _on_partial: Option<&mut dyn FnMut(&str)>,
            ) -> Result<String, TranslationError> {
                check_cancelled(cancel)?;
                self.single_fallbacks.fetch_add(1, Ordering::SeqCst);
                Ok(format!("兜底:{}", text.trim()))
            }
        }

        // 1. 200 SRT cues with 50 exact duplicates (150 unique cues -> 6 batches of 25!)
        let mut items = Vec::with_capacity(200);
        for i in 0..200usize {
            if i % 4 == 3 {
                items.push("Recurring chorus line!".to_string());
            } else {
                items.push(format!("Unique dialogue cue #{i}."));
            }
        }

        let engine = CloudAimdMockEngine {
            delay_ms: 40,
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            batch_calls: AtomicUsize::new(0),
            single_fallbacks: AtomicUsize::new(0),
            injected_429s: AtomicUsize::new(0),
            target_429s: 2,
        };
        let cfg = DocBatchConfig {
            concurrency: 8,
            batch_items: 25,
            max_chars: 4500,
            rate_limit_backoff_ms: 10,
        };

        let mut progress = Vec::new();
        let t0 = Instant::now();
        let outputs = translate_subtitle_items_with_config(
            &items,
            &engine,
            cfg,
            "zh",
            None,
            None,
            None,
            &mut |d, t| progress.push((d, t)),
        )
        .unwrap();
        let elapsed = t0.elapsed();

        assert_eq!(outputs.len(), 200);
        assert!(
            engine.max_in_flight.load(Ordering::SeqCst) >= 3,
            "expected concurrent thread::scope execution, max_in_flight={}",
            engine.max_in_flight.load(Ordering::SeqCst)
        );
        assert_eq!(
            engine.injected_429s.load(Ordering::SeqCst),
            2,
            "both injected 429 rate-limit responses must trigger AIMD retry"
        );
        assert_eq!(
            engine.single_fallbacks.load(Ordering::SeqCst),
            0,
            "AIMD batch retry must recover from 429 without exploding into single-item fallbacks"
        );
        // 151 unique cues (150 unique + 1 recurring) -> 7 batches + 2 AIMD retries = 9 calls (vs 20 serial 10-item batches)
        assert_eq!(engine.batch_calls.load(Ordering::SeqCst), 9);
        assert!(
            elapsed < Duration::from_millis(600),
            "concurrent 200-cue batching took too long: {elapsed:?}"
        );

        // Strictly monotonic 1:1 progress & exact output alignment
        assert_eq!(progress.len(), 200);
        for (idx, &(d, t)) in progress.iter().enumerate() {
            assert_eq!((d, t), (idx + 1, 200));
        }
        for (i, out) in outputs.iter().enumerate() {
            if i % 4 == 3 {
                assert_eq!(out, "云译:Recurring chorus line!");
            } else {
                assert_eq!(out, &format!("云译:Unique dialogue cue #{i}."));
            }
        }

        // 2. Markdown 60-bullet document translates via unified cloud batch pipeline (<= 3 batch calls!)
        let dir = std::env::temp_dir().join(format!(
            "bf-md-batch-cloud-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let md_in = dir.join("release_notes.md");
        let md_pure = dir.join("release_notes.zh.md");
        let md_bi = dir.join("release_notes.zh.bilingual.md");

        let mut md_src = String::from("# Release Highlights\n\n```rust\nlet keep_code = 100;\n```\n\n");
        for i in 1..=50 {
            md_src.push_str(&format!("- Bullet feature item {i}\n"));
        }
        md_src.push_str("\n> Closing note here.\n");
        fs::write(&md_in, &md_src).unwrap();

        let md_engine = CloudAimdMockEngine {
            delay_ms: 5,
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            batch_calls: AtomicUsize::new(0),
            single_fallbacks: AtomicUsize::new(0),
            injected_429s: AtomicUsize::new(0),
            target_429s: 0,
        };
        let seg_count = translate_document_file_cloud(
            &md_in,
            &md_pure,
            DocOutputMode::TranslatedOnly,
            &md_engine,
            "zh",
            None,
            None,
            None,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(seg_count, 52); // 1 heading + 50 bullets + 1 blockquote
        assert_eq!(
            md_engine.batch_calls.load(Ordering::SeqCst),
            3,
            "52 Markdown items at batch_items=25 must batch into 3 requests instead of 52 serial calls"
        );
        let pure_text = fs::read_to_string(&md_pure).unwrap();
        assert!(pure_text.contains("# 云译:Release Highlights"));
        assert!(pure_text.contains("```rust\nlet keep_code = 100;\n```"));
        assert!(pure_text.contains("- 云译:Bullet feature item 1\n"));
        assert!(pure_text.contains("- 云译:Bullet feature item 50\n"));
        assert!(pure_text.contains("> 云译:Closing note here."));

        translate_document_file_cloud(
            &md_in,
            &md_bi,
            DocOutputMode::Bilingual,
            &md_engine,
            "zh",
            None,
            None,
            None,
            &mut |_, _| {},
        )
        .unwrap();
        let bi_text = fs::read_to_string(&md_bi).unwrap();
        assert!(bi_text.contains("# Release Highlights\n# 云译:Release Highlights"));
        assert!(bi_text.contains("- Bullet feature item 25\n  云译:Bullet feature item 25"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_pass_docx_and_epub_scanners_handle_nested_blocks_tabstops_omml_and_case_variants() {
        // 1. Single-pass DOCX: tab-stop inside <w:pPr> must NOT leak '\t', while <w:r><w:tab/>
        //    and <w:br/> inside prose AND nested <w:txbxContent> with inner <m:oMath> roundtrip!
        let docx_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">
  <w:body>
    <!-- comment with fake <w:p><w:t>ignored</w:t></w:p> -->
    <w:p/>
    <w:p>
      <w:pPr><w:tabs><w:tab w:val="left" w:pos="720"/></w:tabs><w:pStyle w:val="Quote"/></w:pPr>
      <w:r><w:rPr><w:i/></w:rPr><w:t>ColA</w:t><w:tab/><w:t>ColB</w:t><w:br/><w:t>Line2</w:t></w:r>
      <w:r><w:pict><v:shape><v:textbox><w:txbxContent>
        <w:p><w:r><w:t>Inner eq </w:t></w:r><m:oMath><m:r><m:t>a^2+b^2=c^2</m:t></m:r></m:oMath><w:r><w:t> end</w:t></w:r></w:p>
      </w:txbxContent></v:textbox></v:shape></w:pict></w:r>
    </w:p>
  </w:body>
</w:document>"#;

        let spans = extract_docx_paragraphs(docx_xml);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].plain_text.as_deref(), Some("ColA\tColB\nLine2"));
        assert!(spans[0].ppr_xml.contains("<w:pStyle w:val=\"Quote\"/>"));
        assert_eq!(spans[0].first_rpr_xml, "<w:rPr><w:i/></w:rPr>");
        assert_eq!(spans[0].preserved_blocks.len(), 1);
        assert_eq!(spans[0].preserved_blocks[0].child_paragraphs.len(), 1);
        assert_eq!(
            spans[0].preserved_blocks[0].child_paragraphs[0]
                .plain_text
                .as_deref(),
            Some("Inner eq  end")
        );

        let mut texts = Vec::new();
        collect_docx_texts(&spans, &mut texts);
        assert_eq!(texts, vec!["ColA\tColB\nLine2", "Inner eq  end"]);
        let rewritten_docx = rewrite_docx_xml(
            docx_xml,
            &spans,
            &["列A\t列B\n第二行".to_string(), "内嵌公式结束".to_string()],
            DocOutputMode::TranslatedOnly,
        );
        assert!(rewritten_docx.contains("列A\t列B</w:t><w:br/>"));
        assert!(rewritten_docx.contains("第二行"));
        assert!(rewritten_docx.contains("<m:oMath><m:r><m:t>a^2+b^2=c^2</m:t></m:r></m:oMath>"));
        assert!(rewritten_docx.contains("内嵌公式结束"));

        // 2. Single-pass EPUB: mixed-case tags, <head> exclusion, nested block disqualification
        //    (`<li><p>`, `<td><div>`, `<blockquote><p>`), `<br/>` line breaks, and inline tags
        let xhtml = r#"<?xml version="1.0" encoding="utf-8"?>
<HTML xmlns="http://www.w3.org/1999/xhtml">
  <HEAD><TITLE>Untouched Title</TITLE></HEAD>
  <BODY>
    <!-- <p>Commented out paragraph</p> -->
    <H2 class="ch">Section &amp; Intro</H2>
    <ul>
      <li>Direct list item</li>
      <li><P>Wrapped <span>list</span> paragraph<BR class="lb"/>second line</P></li>
    </ul>
    <table><tr><td><div><p>Deep cell text</p></div></td><TH>Header Cell</TH></tr></table>
    <figure><figcaption>Figure 1: Diagram</figcaption></figure>
  </BODY>
</HTML>"#;

        let blocks = extract_epub_blocks(xhtml);
        let summary: Vec<(&str, &str)> = blocks
            .iter()
            .map(|b| (b.tag_name.as_str(), b.plain_text.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("h2", "Section & Intro"),
                ("li", "Direct list item"),
                ("p", "Wrapped list paragraph\nsecond line"),
                ("p", "Deep cell text"),
                ("th", "Header Cell"),
                ("figcaption", "Figure 1: Diagram"),
            ]
        );

        let translations: Vec<String> = blocks
            .iter()
            .map(|b| format!("译:{}", b.plain_text))
            .collect();
        let rewritten_bi = rewrite_epub_xhtml(xhtml, &blocks, &translations, DocOutputMode::Bilingual);
        assert!(rewritten_bi.contains("<TITLE>Untouched Title</TITLE>"));
        assert!(rewritten_bi.contains("<h2 class=\"bf-bilingual\">译:Section &amp; Intro</h2>"));
        assert!(rewritten_bi.contains("<li>Direct list item<br/><span class=\"bf-bilingual\">译:Direct list item</span></li>"));
        assert!(rewritten_bi.contains("<p class=\"bf-bilingual\">译:Wrapped list paragraph<br/>second line</p>"));
        assert!(rewritten_bi.contains("<TH>Header Cell<br/><span class=\"bf-bilingual\">译:Header Cell</span></TH>"));
        assert!(rewritten_bi.contains("<figcaption class=\"bf-bilingual\">译:Figure 1: Diagram</figcaption>"));

        // Bodyless XHTML fragment fallback
        let fragment = "<p>Standalone <b>snippet</b></p>";
        let frag_blocks = extract_epub_blocks(fragment);
        assert_eq!(frag_blocks.len(), 1);
        assert_eq!(frag_blocks[0].plain_text, "Standalone snippet");
    }
}
