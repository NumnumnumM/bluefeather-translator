//! Integration tests for Milestone 6:
//! - 0ms offline core dictionary (MSZIP), lemmatization, user extensions & dual-track AI merge
//! - WebVTT (`.vtt`), ASS/SSA (`.ass`/`.ssa`), DOCX (`.docx`), and EPUB (`.epub`) round-trip
//!   translation (both TranslatedOnly and Bilingual modes) + malformed/Zip-Bomb rejection.

use bluefeather_translator::core::backend::{
    check_cancelled, TranslationEngine, TranslationError,
};
use bluefeather_translator::core::doc_file::{
    parse_ass, parse_vtt, translate_document_file, DocFileFormat, DocOutputMode, VttBlock,
};
use bluefeather_translator::core::offline_dict::{
    builtin_entry_count, lookup_in_dir, merge_offline_and_ai_raw, offline_entry_to_tagged_raw,
};
use bluefeather_translator::core::word_card::format_word_card_rich;
use bluefeather_translator::core::zip_lite::ZipArchive;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bf-m6-{tag}-{}-{}",
        std::process::id(),
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Deterministic mock engine that understands the numbered sliding-window batch protocol
/// (`SUBTITLE_BATCH_INPUT:`) and preserves all `⟦...⟧` opaque tokens verbatim.
struct BatchEchoEngine {
    batch_calls: Mutex<usize>,
}

impl BatchEchoEngine {
    fn new() -> Self {
        Self {
            batch_calls: Mutex::new(0),
        }
    }
}

impl TranslationEngine for BatchEchoEngine {
    fn complete_instruction(
        &self,
        instruction: &str,
        _temperature: f32,
        cancel: Option<&AtomicBool>,
        _on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        check_cancelled(cancel)?;
        *self.batch_calls.lock().unwrap() += 1;
        let body = instruction
            .split_once("SUBTITLE_BATCH_INPUT:")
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

#[test]
fn offline_dict_instant_lookup_and_dual_track_ai_word_card_pipeline() {
    assert!(builtin_entry_count() >= 500);
    let entry = lookup_in_dir("algorithms", None).expect("plural algorithms -> algorithm");
    assert_eq!(entry.word, "algorithm");
    assert_eq!(entry.matched_from.as_deref(), Some("algorithms"));
    assert!(!entry.phonetic.is_empty());
    assert!(entry.tags.contains("CET6") || entry.tags.contains("IELTS"));

    // 0ms offline card renders cleanly without AI
    let off_raw = offline_entry_to_tagged_raw("algorithms", &entry);
    let (off_card, off_rt) = format_word_card_rich("algorithms", &off_raw, true, false);
    assert_eq!(off_card.headword, "algorithms");
    assert_eq!(off_card.lemma, "algorithm");
    assert_eq!(off_card.phonetic, entry.phonetic);
    assert!(off_rt.text.contains("算法"));

    // Merging with contextual AI output preserves authoritative offline IPA + tags & adds examples
    let ai_reply = "\
[词头] algorithms\n\
[释义] n. | 计算机 | 排序与检索算法（当前语境）\n\
[搭配] sorting algorithm / greedy algorithm\n\
[例句] Efficient algorithms reduce latency dramatically. | 高效算法能显著降低延迟。\n";
    let merged_raw = merge_offline_and_ai_raw("algorithms", &entry, ai_reply);
    let (merged_card, merged_rt) = format_word_card_rich("algorithms", &merged_raw, true, false);
    assert_eq!(merged_card.phonetic, entry.phonetic);
    assert!(merged_card.level.contains("CET6"));
    assert!(merged_card.senses.iter().any(|s| s.meaning.contains("排序与检索算法")));
    assert!(merged_card.senses.iter().any(|s| s.meaning.contains("算法")));
    assert_eq!(merged_card.examples.len(), 1);
    assert!(merged_rt.text.contains("高效算法能显著降低延迟"));
}

#[test]
fn vtt_roundtrip_preserves_headers_styles_notes_and_cue_settings() {
    let dir = temp_dir("vtt");
    let vtt_in = dir.join("lecture.vtt");
    let vtt_pure = dir.join("lecture.zh.vtt");
    let vtt_bi = dir.join("lecture.zh.bilingual.vtt");

    let sample = "\
WEBVTT - Course Lecture 01

STYLE
::cue { color: white; }

NOTE Intro section comment

cue-1
00:00:01.000 --> 00:00:03.500 align:start position:10%
Welcome to the distributed systems lecture.

00:00:04.000 --> 00:00:07.200 line:85%
Today we examine consensus algorithms.
";
    fs::write(&vtt_in, sample).unwrap();
    assert_eq!(DocFileFormat::from_path(&vtt_in).unwrap(), DocFileFormat::Vtt);

    let engine = BatchEchoEngine::new();
    let count = translate_document_file(
        &vtt_in,
        &vtt_pure,
        DocOutputMode::TranslatedOnly,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(count, 2);
    assert_eq!(*engine.batch_calls.lock().unwrap(), 1, "2 cues should translate in 1 batch");

    let pure_out = fs::read_to_string(&vtt_pure).unwrap();
    assert!(pure_out.starts_with("WEBVTT - Course Lecture 01"));
    assert!(pure_out.contains("STYLE\n::cue { color: white; }"));
    assert!(pure_out.contains("NOTE Intro section comment"));
    let parsed_pure = parse_vtt(&pure_out).unwrap();
    let cues: Vec<_> = parsed_pure
        .blocks
        .iter()
        .filter_map(|b| match b {
            VttBlock::Cue { id, timing, text } => Some((id.as_deref(), timing.as_str(), text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(cues.len(), 2);
    assert_eq!(cues[0].0, Some("cue-1"));
    assert_eq!(cues[0].1, "00:00:01.000 --> 00:00:03.500 align:start position:10%");
    assert_eq!(cues[0].2, "译:Welcome to the distributed systems lecture.");
    assert_eq!(cues[1].0, None);
    assert_eq!(cues[1].1, "00:00:04.000 --> 00:00:07.200 line:85%");
    assert_eq!(cues[1].2, "译:Today we examine consensus algorithms.");

    // Bilingual VTT keeps original + translated lines under the exact same cue settings
    translate_document_file(
        &vtt_in,
        &vtt_bi,
        DocOutputMode::Bilingual,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap();
    let bi_out = fs::read_to_string(&vtt_bi).unwrap();
    assert!(bi_out.contains("Welcome to the distributed systems lecture.\n译:Welcome to the distributed systems lecture."));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ass_and_ssa_preserve_styles_comments_inline_override_tags_and_bilingual_backslash_n() {
    let dir = temp_dir("ass");
    let ass_in = dir.join("anime.ass");
    let ass_pure = dir.join("anime.zh.ass");
    let ass_bi = dir.join("anime.zh.bilingual.ass");

    let sample = "\
[Script Info]
Title: Demo Episode
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour
Style: Default,Arial,20,&H00FFFFFF

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Translator note untouched
Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,{\\an8\\pos(320,50)}Hello, {\\i1}brave{\\i0} world!
Dialogue: 0,0:00:05.00,0:00:08.00,Default,,0,0,0,,First line\\NSecond line, with comma.
";
    fs::write(&ass_in, sample).unwrap();
    assert_eq!(DocFileFormat::from_path(&ass_in).unwrap(), DocFileFormat::Ass);
    assert_eq!(DocFileFormat::from_path(&dir.join("legacy.ssa")).unwrap(), DocFileFormat::Ass);

    let engine = BatchEchoEngine::new();
    let count = translate_document_file(
        &ass_in,
        &ass_pure,
        DocOutputMode::TranslatedOnly,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(count, 2);

    let pure_out = fs::read_to_string(&ass_pure).unwrap();
    assert!(pure_out.contains("[Script Info]\nTitle: Demo Episode"));
    assert!(pure_out.contains("Style: Default,Arial,20,&H00FFFFFF"));
    assert!(pure_out.contains("Comment: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Translator note untouched"));
    let parsed_pure = parse_ass(&pure_out).unwrap();
    assert_eq!(parsed_pure.dialogues.len(), 2);
    assert_eq!(
        parsed_pure.dialogues[0].text,
        "{\\an8\\pos(320,50)}译:Hello, {\\i1}brave{\\i0} world!"
    );
    assert_eq!(
        parsed_pure.dialogues[1].text,
        "译:First line\\NSecond line, with comma."
    );
    assert!(!pure_out.contains("⟦ASS"));

    // Bilingual ASS stacks original and translated with `\N` while preserving leading `{\an8\pos...}`
    translate_document_file(
        &ass_in,
        &ass_bi,
        DocOutputMode::Bilingual,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap();
    let bi_out = fs::read_to_string(&ass_bi).unwrap();
    let parsed_bi = parse_ass(&bi_out).unwrap();
    assert_eq!(
        parsed_bi.dialogues[0].text,
        "{\\an8\\pos(320,50)}Hello, {\\i1}brave{\\i0} world!\\N译:Hello, {\\i1}brave{\\i0} world!"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn docx_roundtrip_preserves_formatting_images_entities_and_supports_bilingual() {
    let dir = temp_dir("docx");
    let docx_in = dir.join("report.docx");
    let docx_pure = dir.join("report.zh.docx");
    let docx_bi = dir.join("report.zh.bilingual.docx");

    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>Research &amp; Design</w:t></w:r></w:p>
    <w:p/>
    <w:p><w:r><w:t>Hello </w:t></w:r><w:r><w:t>World &lt;v2&gt;</w:t></w:r><w:r><w:drawing><wp:inline/></w:drawing></w:r></w:p>
  </w:body>
</w:document>"#;
    let header_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:p><w:r><w:t>Confidential Header</w:t></w:r></w:p>
</w:hdr>"#;
    let fake_png = b"\x89PNG\r\n\x1a\nFAKE_PNG_PAYLOAD".to_vec();

    let mut zip = ZipArchive::new();
    zip.set_entry_stored("[Content_Types].xml", b"<Types/>".to_vec())
        .unwrap();
    zip.set_entry_stored("word/document.xml", doc_xml.as_bytes().to_vec())
        .unwrap();
    zip.set_entry_stored("word/header1.xml", header_xml.as_bytes().to_vec())
        .unwrap();
    zip.set_entry_stored("word/media/image1.png", fake_png.clone())
        .unwrap();
    fs::write(&docx_in, zip.to_zip_bytes(false).unwrap()).unwrap();

    let engine = BatchEchoEngine::new();
    let count = translate_document_file(
        &docx_in,
        &docx_pure,
        DocOutputMode::TranslatedOnly,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap();
    // 2 non-empty body paragraphs + 1 header paragraph = 3 (empty `<w:p/>` skipped)
    assert_eq!(count, 3);

    let out_zip = ZipArchive::from_bytes(&fs::read(&docx_pure).unwrap()).unwrap();
    let out_doc = out_zip.read_entry_utf8("word/document.xml").unwrap();
    assert!(out_doc.contains("<w:pStyle w:val=\"Heading1\"/>"), "pPr lost:\n{out_doc}");
    assert!(out_doc.contains("<w:rPr><w:b/></w:rPr>"), "rPr lost:\n{out_doc}");
    assert!(out_doc.contains("译:Research &amp; Design"), "XML & escaping failed:\n{out_doc}");
    assert!(out_doc.contains("译:Hello World &lt;v2&gt;"), "XML < > escaping failed:\n{out_doc}");
    assert!(out_doc.contains("<w:drawing><wp:inline/></w:drawing>"), "drawing lost:\n{out_doc}");
    assert_eq!(out_zip.read_entry("word/media/image1.png").unwrap(), fake_png);
    let out_hdr = out_zip.read_entry_utf8("word/header1.xml").unwrap();
    assert!(out_hdr.contains("译:Confidential Header"));

    // Bilingual DOCX preserves original `<w:p>` verbatim + appends translated `<w:p>`
    translate_document_file(
        &docx_in,
        &docx_bi,
        DocOutputMode::Bilingual,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap();
    let bi_zip = ZipArchive::from_bytes(&fs::read(&docx_bi).unwrap()).unwrap();
    let bi_doc = bi_zip.read_entry_utf8("word/document.xml").unwrap();
    assert!(bi_doc.contains("<w:t>Research &amp; Design</w:t>"));
    assert!(bi_doc.contains("译:Research &amp; Design"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn epub_roundtrip_preserves_ocf_mimetype_first_inline_structure_and_bilingual() {
    let dir = temp_dir("epub");
    let epub_in = dir.join("book.epub");
    let epub_pure = dir.join("book.zh.epub");
    let epub_bi = dir.join("book.zh.bilingual.epub");

    let container_xml = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
    let opf_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="ch1" href="Text/ch01.xhtml" media-type="application/xhtml+xml"/>
    <item id="cover" href="Images/cover.png" media-type="image/png"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
  </spine>
</package>"#;
    let ch1_xhtml = r#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>Chapter 1</title></head>
<body>
  <h1 class="title">Chapter One</h1>
  <p class="body">This is <em>important</em> &amp; clear.</p>
  <ul><li>List item one</li></ul>
  <table><tr><td>Cell A</td></tr></table>
</body>
</html>"#;
    let cover_bytes = b"\x89PNG\r\n\x1a\nEPUB_COVER".to_vec();

    let mut zip = ZipArchive::new();
    zip.set_entry_stored("OEBPS/Text/ch01.xhtml", ch1_xhtml.as_bytes().to_vec())
        .unwrap();
    zip.set_entry_stored("mimetype", b"application/epub+zip".to_vec())
        .unwrap();
    zip.set_entry_stored("META-INF/container.xml", container_xml.as_bytes().to_vec())
        .unwrap();
    zip.set_entry_stored("OEBPS/content.opf", opf_xml.as_bytes().to_vec())
        .unwrap();
    zip.set_entry_stored("OEBPS/Images/cover.png", cover_bytes.clone())
        .unwrap();
    fs::write(&epub_in, zip.to_zip_bytes(true).unwrap()).unwrap();

    let engine = BatchEchoEngine::new();
    let count = translate_document_file(
        &epub_in,
        &epub_pure,
        DocOutputMode::TranslatedOnly,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(count, 4); // h1, p, li, td

    let out_zip = ZipArchive::from_bytes(&fs::read(&epub_pure).unwrap()).unwrap();
    assert_eq!(out_zip.entry_names()[0], "mimetype", "EPUB mimetype must be first entry");
    assert_eq!(
        out_zip.read_entry_utf8("mimetype").unwrap(),
        "application/epub+zip"
    );
    assert_eq!(out_zip.read_entry("OEBPS/Images/cover.png").unwrap(), cover_bytes);
    let out_ch1 = out_zip.read_entry_utf8("OEBPS/Text/ch01.xhtml").unwrap();
    assert!(out_ch1.contains("<h1 class=\"title\">译:Chapter One</h1>"), "{out_ch1}");
    assert!(
        out_ch1.contains("<p class=\"body\">译:This is important &amp; clear.</p>"),
        "{out_ch1}"
    );
    assert!(out_ch1.contains("<li>译:List item one</li>"), "{out_ch1}");
    assert!(out_ch1.contains("<td>译:Cell A</td>"), "{out_ch1}");

    // Bilingual EPUB keeps original inline markup (`<em>important</em>`) and inserts bilingual spans/siblings
    translate_document_file(
        &epub_in,
        &epub_bi,
        DocOutputMode::Bilingual,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap();
    let bi_zip = ZipArchive::from_bytes(&fs::read(&epub_bi).unwrap()).unwrap();
    let bi_ch1 = bi_zip.read_entry_utf8("OEBPS/Text/ch01.xhtml").unwrap();
    assert!(bi_ch1.contains("<p class=\"body\">This is <em>important</em> &amp; clear.</p>"));
    assert!(bi_ch1.contains("<p class=\"bf-bilingual\">译:This is important &amp; clear.</p>"));
    assert!(bi_ch1.contains("<td>Cell A<br/><span class=\"bf-bilingual\">译:Cell A</span></td>"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn malformed_docx_and_epub_containers_are_rejected_safely() {
    let dir = temp_dir("malformed");
    let engine = BatchEchoEngine::new();

    // 1. Garbage bytes masquerading as .docx
    let bad_docx = dir.join("corrupt.docx");
    fs::write(&bad_docx, b"not a zip file at all").unwrap();
    let err = translate_document_file(
        &bad_docx,
        &dir.join("out.docx"),
        DocOutputMode::TranslatedOnly,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap_err();
    assert!(err.message().contains("ZIP") || err.message().contains("容器"), "{err}");

    // 2. Valid ZIP missing word/document.xml
    let empty_docx = dir.join("missing_doc.docx");
    let mut z = ZipArchive::new();
    z.set_entry_stored("readme.txt", b"hello".to_vec()).unwrap();
    fs::write(&empty_docx, z.to_zip_bytes(false).unwrap()).unwrap();
    let err2 = translate_document_file(
        &empty_docx,
        &dir.join("out2.docx"),
        DocOutputMode::TranslatedOnly,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap_err();
    assert!(err2.message().contains("word/document.xml"), "{err2}");

    // 3. Valid ZIP masquerading as .epub without META-INF/container.xml
    let bad_epub = dir.join("missing_meta.epub");
    fs::write(&bad_epub, z.to_zip_bytes(true).unwrap()).unwrap();
    let err3 = translate_document_file(
        &bad_epub,
        &dir.join("out3.epub"),
        DocOutputMode::TranslatedOnly,
        &engine,
        "zh",
        None,
        None,
        None,
        &mut |_, _| {},
    )
    .unwrap_err();
    assert!(err3.message().contains("container.xml"), "{err3}");

    let _ = fs::remove_dir_all(&dir);
}
