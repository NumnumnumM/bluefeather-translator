//! Drag-and-drop / file-based translation for `.txt`, `.md`, and `.srt` subtitle files.
//!
//! Preserves Markdown structure, fenced code blocks, glossary terms, and exact SRT
//! cue indices + timestamps, writing output atomically via `config::atomic_write_bytes`.

use crate::core::backend::{check_cancelled, IncrementalCallbacks, TranslationEngine, TranslationError};
use crate::core::config::atomic_write_bytes;
use crate::core::document::translation_ranges;
use crate::core::glossary::Glossary;
use crate::core::languages::{is_spaceless_language, resolve_document_target, resolve_target};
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
                DocOutputMode::Bilingual => match fmt {
                    DocFileFormat::Md => {
                        let resolved = resolve_document_target(&normalized, target)
                            .unwrap_or_else(|_| target.to_string());
                        build_bilingual_markdown(&normalized, &segments, &resolved)
                    }
                    DocFileFormat::Txt => {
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
                    DocFileFormat::Srt => unreachable!(),
                },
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
}
