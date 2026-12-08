//! Drag-and-drop / file-based translation for `.txt`, `.md`, and `.srt` subtitle files.
//!
//! Preserves Markdown structure, fenced code blocks, glossary terms, and exact SRT
//! cue indices + timestamps, writing output atomically via `config::atomic_write_bytes`.

use crate::core::backend::{check_cancelled, IncrementalCallbacks, TranslationEngine, TranslationError};
use crate::core::config::atomic_write_bytes;
use crate::core::glossary::Glossary;
use crate::core::languages::resolve_target;
use crate::core::rich_text::RichText;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub const MAX_DOC_FILE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocFileFormat {
    Txt,
    Md,
    Srt,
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
            _ => Err("仅支持 .txt、.md 或 .srt 字幕文件。".into()),
        }
    }

    pub fn is_supported(path: &Path) -> bool {
        Self::from_path(path).is_ok()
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
    let mut cues = Vec::new();
    for block in cleaned.split("\n\n") {
        let lines: Vec<&str> = block
            .lines()
            .map(|l| l.trim_end())
            .filter(|l| !l.trim().is_empty())
            .collect();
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

fn read_doc_utf8(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|e| format!("无法打开文档：{e}"))?;
    let meta = file.metadata().map_err(|e| format!("无法读取文件信息：{e}"))?;
    if !meta.is_file() {
        return Err("请拖入普通文档文件而非文件夹。".into());
    }
    if meta.len() > MAX_DOC_FILE_BYTES as u64 {
        return Err("文档体积超过 2 MB 上限。".into());
    }
    let mut buf = Vec::new();
    file.take(MAX_DOC_FILE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取文档失败：{e}"))?;
    if buf.len() > MAX_DOC_FILE_BYTES {
        return Err("文档体积超过 2 MB 上限。".into());
    }
    let text = String::from_utf8(buf).map_err(|_| "文档不是有效的 UTF-8 文本编码。".to_string())?;
    Ok(text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string())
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
    check_cancelled(cancel)?;
    let fmt = DocFileFormat::from_path(input).map_err(TranslationError::Other)?;
    let raw = read_doc_utf8(input).map_err(TranslationError::Other)?;

    match fmt {
        DocFileFormat::Srt => {
            let cues = parse_srt(&raw).map_err(TranslationError::Other)?;
            let sample: String = cues
                .iter()
                .take(10)
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let resolved_target = resolve_target(&sample, target).map_err(TranslationError::Other)?;
            let total = cues.len();
            let mut out_cues = Vec::with_capacity(total);
            for (idx, cue) in cues.into_iter().enumerate() {
                check_cancelled(cancel)?;
                let translated_text = if cue.text.trim().is_empty() {
                    String::new()
                } else {
                    let rt = engine.translate_rich(
                        &RichText::plain(&cue.text),
                        &resolved_target,
                        glossary,
                        prompt_template,
                        cancel,
                        None,
                    )?;
                    rt.text
                };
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
                out_cues.push(SrtCue {
                    index: cue.index,
                    timing: cue.timing,
                    text: final_text,
                });
                on_progress(idx + 1, total);
            }
            let rendered = render_srt(&out_cues);
            atomic_write_bytes(output, rendered.as_bytes())
                .map_err(|e| TranslationError::Other(format!("写入译文字幕失败：{e}")))?;
            Ok(total)
        }
        DocFileFormat::Txt | DocFileFormat::Md => {
            let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
            if normalized.trim().is_empty() {
                return Err(TranslationError::Other("文档内容为空。".into()));
            }
            let mut segments: Vec<(RichText, RichText)> = Vec::new();
            let mut progress_cb = |_partial: RichText, done: usize, total: usize| {
                on_progress(done, total);
            };
            let mut seg_cb = |src: RichText, res: RichText| {
                segments.push((src, res));
            };
            let translated = engine.translate_incrementally(
                &RichText::plain(&normalized),
                target,
                glossary,
                prompt_template,
                cancel,
                IncrementalCallbacks {
                    on_partial: None,
                    on_segment: Some(&mut seg_cb),
                    on_progress: Some(&mut progress_cb),
                },
            )?;
            let output_text = match mode {
                DocOutputMode::TranslatedOnly => translated.text,
                DocOutputMode::Bilingual => {
                    if segments.is_empty() {
                        format!("{normalized}\n\n---\n\n{}", translated.text)
                    } else {
                        segments
                            .iter()
                            .map(|(s, t)| format!("{}\n\n{}", s.text.trim(), t.text.trim()))
                            .collect::<Vec<_>>()
                            .join("\n\n---\n\n")
                    }
                }
            };
            let mut final_bytes = output_text.into_bytes();
            if !final_bytes.ends_with(b"\n") {
                final_bytes.push(b'\n');
            }
            atomic_write_bytes(output, &final_bytes)
                .map_err(|e| TranslationError::Other(format!("写入译文文档失败：{e}")))?;
            Ok(segments.len().max(1))
        }
    }
}
