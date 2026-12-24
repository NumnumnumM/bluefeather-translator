//! Pure-Rust PE/COFF `.rsrc` object generator: embeds `assets/translator.ico`,
//! `VS_VERSION_INFO`, and Per-Monitor DPI v2 + ComCtl6 manifest directly into an
//! x86_64 COFF `.o` linked by GNU ld / lld / MSVC without any external rc/windres tool.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const PREVIEW_TEXT_ASSETS: &[(&str, &str)] = &[
    ("assets/preview/index.html", "preview_index.html.bin"),
    ("assets/preview/preview.css", "preview_preview.css.bin"),
    ("assets/preview/preview.js", "preview_preview.js.bin"),
    ("assets/preview/katex.min.css", "preview_katex.min.css.bin"),
    ("assets/preview/katex.min.js", "preview_katex.min.js.bin"),
    ("assets/preview/copy-tex.min.js", "preview_copy-tex.min.js.bin"),
];

const CORE_DICT_TSV_SRC: &str = "assets/dict/core_en_zh.tsv";
const CORE_DICT_BIN_DST: &str = "offline_core_en_zh.dict.bin";

const ASSET_TAG_RAW: u8 = 0;
const ASSET_TAG_MSZIP: u8 = 1;

#[cfg(windows)]
mod mszip {
    use std::ffi::c_void;
    use std::ptr;

    const COMPRESS_ALGORITHM_MSZIP: u32 = 2;

    type FarProc = Option<unsafe extern "system" fn() -> isize>;
    type CreateCompressorFn =
        unsafe extern "system" fn(u32, *const c_void, *mut *mut c_void) -> i32;
    type CompressFn = unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        usize,
        *mut c_void,
        usize,
        *mut usize,
    ) -> i32;
    type CloseCompressorFn = unsafe extern "system" fn(*mut c_void) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const std::ffi::c_char) -> FarProc;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    pub struct CabinetLib {
        hmod: *mut c_void,
        create: CreateCompressorFn,
        compress: CompressFn,
        close: CloseCompressorFn,
    }

    impl CabinetLib {
        pub fn load() -> Option<Self> {
            let dll: Vec<u16> = "cabinet.dll\0".encode_utf16().collect();
            unsafe {
                let hmod = LoadLibraryW(dll.as_ptr());
                if hmod.is_null() {
                    return None;
                }
                let create_p = GetProcAddress(hmod, c"CreateCompressor".as_ptr());
                let compress_p = GetProcAddress(hmod, c"Compress".as_ptr());
                let close_p = GetProcAddress(hmod, c"CloseCompressor".as_ptr());
                let (Some(create_p), Some(compress_p), Some(close_p)) =
                    (create_p, compress_p, close_p)
                else {
                    let _ = FreeLibrary(hmod);
                    return None;
                };
                Some(Self {
                    hmod,
                    create: std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateCompressorFn>(create_p),
                    compress: std::mem::transmute::<unsafe extern "system" fn() -> isize, CompressFn>(compress_p),
                    close: std::mem::transmute::<unsafe extern "system" fn() -> isize, CloseCompressorFn>(close_p),
                })
            }
        }

        pub fn compress_mszip(&self, input: &[u8]) -> Option<Vec<u8>> {
            if input.is_empty() {
                return None;
            }
            unsafe {
                let mut handle: *mut c_void = ptr::null_mut();
                if (self.create)(COMPRESS_ALGORITHM_MSZIP, ptr::null(), &mut handle) == 0
                    || handle.is_null()
                {
                    return None;
                }
                let result = (|| {
                    let mut needed: usize = 0;
                    let _ = (self.compress)(
                        handle,
                        input.as_ptr().cast(),
                        input.len(),
                        ptr::null_mut(),
                        0,
                        &mut needed,
                    );
                    if needed == 0 {
                        return None;
                    }
                    let mut out = vec![0u8; needed];
                    let mut written: usize = 0;
                    let ok = (self.compress)(
                        handle,
                        input.as_ptr().cast(),
                        input.len(),
                        out.as_mut_ptr().cast(),
                        out.len(),
                        &mut written,
                    );
                    if ok == 0 || written == 0 || written > out.len() {
                        return None;
                    }
                    out.truncate(written);
                    Some(out)
                })();
                let _ = (self.close)(handle);
                result
            }
        }
    }

    impl Drop for CabinetLib {
        fn drop(&mut self) {
            unsafe {
                let _ = FreeLibrary(self.hmod);
            }
        }
    }
}

fn format_dict_phonetic(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    if (t.starts_with('/') && t.ends_with('/')) || (t.starts_with('[') && t.ends_with(']')) {
        t.to_string()
    } else {
        format!("/{t}/")
    }
}

fn normalize_dict_exam_tags(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains('·') {
        return trimmed.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    for tok in trimmed.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '/' | '|')) {
        let t = tok.trim();
        if t.is_empty() {
            continue;
        }
        let mapped = match t.to_ascii_lowercase().as_str() {
            "zk" => "中考",
            "gk" => "高考",
            "cet4" => "CET4",
            "cet6" => "CET6",
            "ky" => "考研",
            "ielts" => "IELTS",
            "toefl" => "TOEFL",
            "gre" => "GRE",
            "ox3000" => "牛津3000",
            "ox5000" => "牛津5000",
            _ => t,
        };
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(mapped)) {
            out.push(mapped.to_string());
        }
    }
    out.join(" · ")
}

fn split_dict_senses(raw: &str) -> Vec<String> {
    let normalized = raw
        .replace("\\n", "\n")
        .replace(" || ", "\n")
        .replace("||", "\n");
    normalized
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Compile `assets/dict/core_en_zh.tsv` into a compact, zero-copy `BDC1` binary index sorted
/// by ASCII-lowercase headword:
/// - `[0..16]` Header: `b"BDC1"`, `entry_count: u32`, `tag_count: u16`, `reserved: u16`, `pool_offset: u32`
/// - `[16 .. 16 + tag_count * 8]` Tag Table: `(str_off: u32, str_len: u32)` into UTF-8 pool
/// - `[16 + tag_count * 8 .. pool_offset]` Fixed 12-byte Entry Table:
///   `(str_off: u32, word_len: u16, phon_len: u16, defs_len: u16, tag_id: u16)`
/// - `[pool_offset..]` Contiguous UTF-8 String Pool (`tags` + `[word][phonetic][senses joined by 0x1F]`)
fn encode_core_dict_bdc1(tsv_text: &str) -> Vec<u8> {
    struct RawEntry {
        key: String,
        word: String,
        phonetic: String,
        tags: String,
        defs_joined: String,
    }

    let cleaned = tsv_text.strip_prefix('\u{FEFF}').unwrap_or(tsv_text);
    let mut by_key: BTreeMap<String, RawEntry> = BTreeMap::new();
    for raw_line in cleaned.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.splitn(4, '\t');
        let Some(word_raw) = cols.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let phonetic_raw = cols.next().map(str::trim).unwrap_or("");
        let tags_raw = cols.next().map(str::trim).unwrap_or("");
        let def_raw = cols.next().map(str::trim).unwrap_or("");
        if def_raw.is_empty() {
            continue;
        }
        let senses = split_dict_senses(def_raw);
        if senses.is_empty() {
            continue;
        }
        assert!(
            word_raw.is_ascii(),
            "core_en_zh.tsv headword must be ASCII: {word_raw}"
        );
        assert!(
            !senses.iter().any(|s| s.contains('\x1F')),
            "core_en_zh.tsv sense must not contain 0x1F delimiter"
        );
        let key = word_raw.to_ascii_lowercase();
        by_key.entry(key.clone()).or_insert_with(|| RawEntry {
            key,
            word: word_raw.to_string(),
            phonetic: format_dict_phonetic(phonetic_raw),
            tags: normalize_dict_exam_tags(tags_raw),
            defs_joined: senses.join("\x1F"),
        });
    }

    let entries: Vec<RawEntry> = by_key.into_values().collect();
    for pair in entries.windows(2) {
        assert!(pair[0].key < pair[1].key, "BDC1 entries must be strictly sorted");
    }

    let mut tag_map: BTreeMap<String, u16> = BTreeMap::new();
    let mut unique_tags: Vec<String> = Vec::new();
    for e in &entries {
        if !tag_map.contains_key(&e.tags) {
            let id = u16::try_from(unique_tags.len()).expect("tag_count exceeds u16::MAX");
            unique_tags.push(e.tags.clone());
            tag_map.insert(e.tags.clone(), id);
        }
    }

    let mut pool: Vec<u8> = Vec::with_capacity(110 * 1024);
    let mut tag_records: Vec<(u32, u32)> = Vec::with_capacity(unique_tags.len());
    for tag in &unique_tags {
        let off = u32::try_from(pool.len()).expect("pool offset overflow");
        let len = u32::try_from(tag.len()).expect("tag len overflow");
        pool.extend_from_slice(tag.as_bytes());
        tag_records.push((off, len));
    }

    let mut entry_records: Vec<(u32, u16, u16, u16, u16)> = Vec::with_capacity(entries.len());
    for e in &entries {
        let str_off = u32::try_from(pool.len()).expect("pool offset overflow");
        let word_len = u16::try_from(e.word.len()).expect("word_len exceeds u16::MAX");
        let phon_len = u16::try_from(e.phonetic.len()).expect("phon_len exceeds u16::MAX");
        let defs_len = u16::try_from(e.defs_joined.len()).expect("defs_len exceeds u16::MAX");
        let tag_id = tag_map[&e.tags];
        pool.extend_from_slice(e.word.as_bytes());
        pool.extend_from_slice(e.phonetic.as_bytes());
        pool.extend_from_slice(e.defs_joined.as_bytes());
        entry_records.push((str_off, word_len, phon_len, defs_len, tag_id));
    }

    let header_size = 16usize;
    let tag_table_size = tag_records.len() * 8;
    let entry_table_size = entry_records.len() * 12;
    let pool_offset = header_size + tag_table_size + entry_table_size;

    let mut out = Vec::with_capacity(pool_offset + pool.len());
    out.extend_from_slice(b"BDC1");
    push_u32(&mut out, entries.len() as u32);
    push_u16(&mut out, tag_records.len() as u16);
    push_u16(&mut out, 0);
    push_u32(&mut out, pool_offset as u32);

    for (off, len) in tag_records {
        push_u32(&mut out, off);
        push_u32(&mut out, len);
    }
    for (str_off, w_len, p_len, d_len, tag_id) in entry_records {
        push_u32(&mut out, str_off);
        push_u16(&mut out, w_len);
        push_u16(&mut out, p_len);
        push_u16(&mut out, d_len);
        push_u16(&mut out, tag_id);
    }
    debug_assert_eq!(out.len(), pool_offset);
    out.extend_from_slice(&pool);
    out
}

fn wrap_asset_blob(
    raw: &[u8],
    #[cfg(windows)] cabinet: Option<&mszip::CabinetLib>,
) -> Vec<u8> {
    #[cfg(windows)]
    let compressed = cabinet.and_then(|c| c.compress_mszip(raw));
    #[cfg(not(windows))]
    let compressed: Option<Vec<u8>> = None;

    match compressed {
        Some(c) if raw.len() <= u32::MAX as usize && c.len().saturating_add(5) < raw.len() => {
            let mut buf = Vec::with_capacity(5 + c.len());
            buf.push(ASSET_TAG_MSZIP);
            buf.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            buf.extend_from_slice(&c);
            buf
        }
        _ => {
            let mut buf = Vec::with_capacity(1 + raw.len());
            buf.push(ASSET_TAG_RAW);
            buf.extend_from_slice(raw);
            buf
        }
    }
}

fn build_preview_assets(out_dir: &Path) {
    #[cfg(windows)]
    let cabinet = mszip::CabinetLib::load();

    for &(src_rel, dst_name) in PREVIEW_TEXT_ASSETS {
        println!("cargo:rerun-if-changed={src_rel}");
        let raw = fs::read(src_rel)
            .unwrap_or_else(|e| panic!("failed to read preview asset {src_rel}: {e}"));
        #[cfg(windows)]
        let blob = wrap_asset_blob(&raw, cabinet.as_ref());
        #[cfg(not(windows))]
        let blob = wrap_asset_blob(&raw);

        fs::write(out_dir.join(dst_name), blob)
            .unwrap_or_else(|e| panic!("failed to write preview asset {dst_name}: {e}"));
    }

    println!("cargo:rerun-if-changed={CORE_DICT_TSV_SRC}");
    let dict_tsv = fs::read_to_string(CORE_DICT_TSV_SRC)
        .unwrap_or_else(|e| panic!("failed to read {CORE_DICT_TSV_SRC}: {e}"));
    let dict_bdc1 = encode_core_dict_bdc1(&dict_tsv);
    #[cfg(windows)]
    let dict_blob = wrap_asset_blob(&dict_bdc1, cabinet.as_ref());
    #[cfg(not(windows))]
    let dict_blob = wrap_asset_blob(&dict_bdc1);
    fs::write(out_dir.join(CORE_DICT_BIN_DST), dict_blob)
        .unwrap_or_else(|e| panic!("failed to write {CORE_DICT_BIN_DST}: {e}"));
}

const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="2.7.0.0" processorArchitecture="amd64" name="Bluefeather.Translator" type="win32"/>
  <description>蓝羽翻译</description>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
</assembly>
"#;

fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn align4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}
fn push_wstr(buf: &mut Vec<u8>, s: &str) {
    for u in s.encode_utf16() {
        push_u16(buf, u);
    }
    push_u16(buf, 0);
}

fn ver_block(key: &str, value_type: u16, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = Vec::new();
    push_u16(&mut b, 0);
    let val_len = if value_type == 1 {
        (value.len() / 2) as u16
    } else {
        value.len() as u16
    };
    push_u16(&mut b, val_len);
    push_u16(&mut b, value_type);
    push_wstr(&mut b, key);
    align4(&mut b);
    b.extend_from_slice(value);
    for child in children {
        align4(&mut b);
        b.extend_from_slice(child);
    }
    let len = b.len() as u16;
    b[0..2].copy_from_slice(&len.to_le_bytes());
    b
}

fn parse_pkg_version(ver: &str) -> (u16, u16, u16, u16) {
    let core = ver.split(['-', '+']).next().unwrap_or(ver);
    let mut parts = core.split('.');
    let major = parts.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    (major, minor, patch, 0)
}

fn build_version_info() -> Vec<u8> {
    let (major, minor, patch, build) = parse_pkg_version(env!("CARGO_PKG_VERSION"));
    let ver_ms = ((major as u32) << 16) | (minor as u32);
    let ver_ls = ((patch as u32) << 16) | (build as u32);

    let mut fixed = Vec::new();
    push_u32(&mut fixed, 0xFEEF04BD);
    push_u32(&mut fixed, 0x00010000);
    push_u32(&mut fixed, ver_ms); // dwFileVersionMS
    push_u32(&mut fixed, ver_ls); // dwFileVersionLS
    push_u32(&mut fixed, ver_ms); // dwProductVersionMS
    push_u32(&mut fixed, ver_ls); // dwProductVersionLS
    push_u32(&mut fixed, 0x3F);
    push_u32(&mut fixed, 0);
    push_u32(&mut fixed, 0x00040004);
    push_u32(&mut fixed, 1);
    push_u32(&mut fixed, 0);
    push_u32(&mut fixed, 0);
    push_u32(&mut fixed, 0);

    let pairs = [
        ("CompanyName", "Bluefeather Translator"),
        ("FileDescription", "蓝羽翻译"),
        ("FileVersion", "2.8.0.0"),
        ("InternalName", "Bluefeather-Translator"),
        ("OriginalFilename", "Bluefeather-Translator.exe"),
        ("ProductName", "蓝羽翻译"),
        ("ProductVersion", "2.8.0"),
    ];
    let strings: Vec<Vec<u8>> = pairs
        .iter()
        .map(|(k, v)| {
            let mut val = Vec::new();
            push_wstr(&mut val, v);
            ver_block(k, 1, &val, &[])
        })
        .collect();
    let table = ver_block("080404B0", 1, &[], &strings);
    let sfi = ver_block("StringFileInfo", 1, &[], &[table]);

    let mut trans = Vec::new();
    push_u16(&mut trans, 0x0804);
    push_u16(&mut trans, 0x04B0);
    let vfi = ver_block("VarFileInfo", 1, &[], &[ver_block("Translation", 0, &trans, &[])]);

    ver_block("VS_VERSION_INFO", 0, &fixed, &[sfi, vfi])
}

/// Build an x86_64 COFF `.o` containing a `.rsrc` section for the given
/// `type_id -> (res_id -> (lang_id -> data))` resource tree.
fn build_coff_rsrc(tree: &BTreeMap<u32, BTreeMap<u32, BTreeMap<u32, Vec<u8>>>>) -> Vec<u8> {
    // 1. Pre-compute offsets of all directory tables and data entries.
    let dir_size = |count: usize| -> usize { 16 + count * 8 };

    let mut cursor = dir_size(tree.len());
    let mut type_dir_offsets = BTreeMap::new();
    for (&ty, ids) in tree {
        type_dir_offsets.insert(ty, cursor);
        cursor += dir_size(ids.len());
    }
    let mut id_dir_offsets = BTreeMap::new();
    for (&ty, ids) in tree {
        for (&id, langs) in ids {
            id_dir_offsets.insert((ty, id), cursor);
            cursor += dir_size(langs.len());
        }
    }
    let mut leaf_entry_offsets = BTreeMap::new();
    for (&ty, ids) in tree {
        for (&id, langs) in ids {
            for &lang in langs.keys() {
                leaf_entry_offsets.insert((ty, id, lang), cursor);
                cursor += 16; // IMAGE_RESOURCE_DATA_ENTRY
            }
        }
    }
    // Raw payloads follow after all directory headers and data entries
    let mut payload_offsets = BTreeMap::new();
    for (&ty, ids) in tree {
        for (&id, langs) in ids {
            for (&lang, data) in langs {
                while !cursor.is_multiple_of(4) {
                    cursor += 1;
                }
                payload_offsets.insert((ty, id, lang), cursor);
                cursor += data.len();
            }
        }
    }
    while !cursor.is_multiple_of(4) {
        cursor += 1;
    }

    // 2. Emit `.rsrc` raw section bytes & collect IMAGE_REL_AMD64_ADDR32NB relocations.
    let mut rsrc = Vec::with_capacity(cursor);
    let mut relocs: Vec<u32> = Vec::new();

    let emit_dir_hdr = |buf: &mut Vec<u8>, id_count: usize| {
        push_u32(buf, 0); // Characteristics
        push_u32(buf, 0); // TimeDateStamp
        push_u16(buf, 0); // MajorVersion
        push_u16(buf, 0); // MinorVersion
        push_u16(buf, 0); // NumberOfNamedEntries
        push_u16(buf, id_count as u16);
    };

    // Root directory
    emit_dir_hdr(&mut rsrc, tree.len());
    for &ty in tree.keys() {
        push_u32(&mut rsrc, ty);
        push_u32(&mut rsrc, 0x8000_0000 | (type_dir_offsets[&ty] as u32));
    }
    // Type directories
    for (&ty, ids) in tree {
        debug_assert_eq!(rsrc.len(), type_dir_offsets[&ty]);
        emit_dir_hdr(&mut rsrc, ids.len());
        for &id in ids.keys() {
            push_u32(&mut rsrc, id);
            push_u32(&mut rsrc, 0x8000_0000 | (id_dir_offsets[&(ty, id)] as u32));
        }
    }
    // ID directories
    for (&ty, ids) in tree {
        for (&id, langs) in ids {
            debug_assert_eq!(rsrc.len(), id_dir_offsets[&(ty, id)]);
            emit_dir_hdr(&mut rsrc, langs.len());
            for &lang in langs.keys() {
                push_u32(&mut rsrc, lang);
                push_u32(&mut rsrc, leaf_entry_offsets[&(ty, id, lang)] as u32);
            }
        }
    }
    // Leaf IMAGE_RESOURCE_DATA_ENTRY records
    for (&ty, ids) in tree {
        for (&id, langs) in ids {
            for (&lang, data) in langs {
                let entry_off = rsrc.len() as u32;
                debug_assert_eq!(entry_off as usize, leaf_entry_offsets[&(ty, id, lang)]);
                relocs.push(entry_off); // Relocate OffsetToData via ADDR32NB
                push_u32(&mut rsrc, payload_offsets[&(ty, id, lang)] as u32);
                push_u32(&mut rsrc, data.len() as u32);
                push_u32(&mut rsrc, 0); // CodePage
                push_u32(&mut rsrc, 0); // Reserved
            }
        }
    }
    // Payloads
    for (&ty, ids) in tree {
        for (&id, langs) in ids {
            for (&lang, data) in langs {
                align4(&mut rsrc);
                debug_assert_eq!(rsrc.len(), payload_offsets[&(ty, id, lang)]);
                rsrc.extend_from_slice(data);
            }
        }
    }
    align4(&mut rsrc);

    // 3. Wrap `.rsrc` into an x86_64 COFF object file.
    let ptr_raw_data: u32 = 20 + 40;
    let ptr_relocs: u32 = ptr_raw_data + rsrc.len() as u32;
    let ptr_symtab: u32 = ptr_relocs + (relocs.len() as u32) * 10;

    let mut obj = Vec::with_capacity(ptr_symtab as usize + 18 + 4);
    // IMAGE_FILE_HEADER (20 bytes)
    push_u16(&mut obj, 0x8664); // IMAGE_FILE_MACHINE_AMD64
    push_u16(&mut obj, 1);      // NumberOfSections
    push_u32(&mut obj, 0);      // TimeDateStamp
    push_u32(&mut obj, ptr_symtab);
    push_u32(&mut obj, 1);      // NumberOfSymbols
    push_u16(&mut obj, 0);      // SizeOfOptionalHeader
    push_u16(&mut obj, 0);      // Characteristics

    // IMAGE_SECTION_HEADER (40 bytes)
    obj.extend_from_slice(b".rsrc\0\0\0");
    push_u32(&mut obj, 0); // VirtualSize
    push_u32(&mut obj, 0); // VirtualAddress
    push_u32(&mut obj, rsrc.len() as u32);
    push_u32(&mut obj, ptr_raw_data);
    push_u32(&mut obj, ptr_relocs);
    push_u32(&mut obj, 0); // PointerToLinenumbers
    push_u16(&mut obj, relocs.len() as u16);
    push_u16(&mut obj, 0); // NumberOfLinenumbers
    push_u32(&mut obj, 0x4000_0040); // IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ

    // Section raw data
    obj.extend_from_slice(&rsrc);

    // Relocations (10 bytes each)
    for va in relocs {
        push_u32(&mut obj, va);
        push_u32(&mut obj, 0); // SymbolTableIndex 0 (`.rsrc`)
        push_u16(&mut obj, 3); // IMAGE_REL_AMD64_ADDR32NB
    }

    // Symbol table: 1 static section symbol for `.rsrc` (18 bytes)
    obj.extend_from_slice(b".rsrc\0\0\0");
    push_u32(&mut obj, 0); // Value
    push_u16(&mut obj, 1); // SectionNumber (1-based)
    push_u16(&mut obj, 0); // Type
    obj.push(3);           // IMAGE_SYM_CLASS_STATIC
    obj.push(0);           // NumberOfAuxSymbols

    // Empty string table (4 bytes)
    push_u32(&mut obj, 4);
    obj
}

fn insert_ico(tree: &mut BTreeMap<u32, BTreeMap<u32, BTreeMap<u32, Vec<u8>>>>, ico: &[u8]) {
    if ico.len() < 6 {
        return;
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if ico.len() < 6 + count * 16 {
        return;
    }
    let mut group = Vec::with_capacity(6 + count * 14);
    group.extend_from_slice(&ico[0..6]);
    for i in 0..count {
        let off = 6 + i * 16;
        let size = u32::from_le_bytes(ico[off + 8..off + 12].try_into().unwrap()) as usize;
        let img_off = u32::from_le_bytes(ico[off + 12..off + 16].try_into().unwrap()) as usize;
        if img_off + size > ico.len() {
            continue;
        }
        let icon_id = (i + 1) as u32;
        tree.entry(3) // RT_ICON
            .or_default()
            .entry(icon_id)
            .or_default()
            .insert(0x0409, ico[img_off..img_off + size].to_vec());
        group.extend_from_slice(&ico[off..off + 12]);
        push_u16(&mut group, icon_id as u16);
    }
    tree.entry(14) // RT_GROUP_ICON
        .or_default()
        .entry(1)
        .or_default()
        .insert(0x0409, group);
}

fn main() {
    println!("cargo:rerun-if-changed=assets/translator.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    build_preview_assets(&out_dir);

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let mut tree: BTreeMap<u32, BTreeMap<u32, BTreeMap<u32, Vec<u8>>>> = BTreeMap::new();
    if let Ok(ico) = fs::read("assets/translator.ico") {
        insert_ico(&mut tree, &ico);
    }
    tree.entry(16) // RT_VERSION
        .or_default()
        .entry(1)
        .or_default()
        .insert(0x0804, build_version_info());
    tree.entry(24) // RT_MANIFEST
        .or_default()
        .entry(1)
        .or_default()
        .insert(0x0409, MANIFEST.as_bytes().to_vec());

    let obj_path = out_dir.join("bluefeather_rsrc.o");
    fs::write(&obj_path, build_coff_rsrc(&tree)).expect("write COFF resource object");
    println!("cargo:rustc-link-arg-bins={}", obj_path.display());
}
