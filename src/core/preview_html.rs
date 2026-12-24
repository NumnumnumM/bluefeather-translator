//! Offline KaTeX asset catalog and pure-Rust sanitized Markdown + LaTeX to HTML engine.
//!
//! Designed for Bluefeather Translator's WebView2 preview host:
//! - Serves all HTML/CSS/JS/KaTeX/WOFF2 assets from embedded static bytes (zero CDN, zero disk I/O).
//! - Splits Markdown into deterministic top-level blocks keyed by 64-bit FNV-1a hex hashes so
//!   `preview.js` patches only changed/trailing blocks during streaming without flickering.
//! - Pre-extracts LaTeX math (`$$...$$`, `\[...\]`, `\(...\)`, and currency-safe `$...$`) before
//!   `pulldown-cmark` parses Markdown so `_`, `*`, and `\\` inside formulas are never mangled.
//! - Enforces strict HTML sanitization: arbitrary raw HTML is escaped as literal text, link URLs
//!   allow only `http://`, `https://`, and `mailto:`, and PaddleOCR-VL `<table>` blocks pass
//!   through a strict allowlist sanitizer (`table`/`thead`/`tbody`/`tfoot`/`tr`/`th`/`td`/`br`/
//!   `sup`/`sub` + integer `rowspan`/`colspan` only).

use crate::core::markdown::math_scan::{
    count_math_env_tags, find_matching_end_math_env, find_unescaped_marker, is_fence_close,
    is_unescaped_byte, looks_like_inline_math, parse_begin_math_env_prefix, parse_fence_open,
};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde::Serialize;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::OnceLock;

/// Origin used for virtual offline preview asset serving in WebView2.
pub const PREVIEW_ORIGIN: &str = "https://bluefeather.local";

/// An embedded static preview asset ready to be served via WebView2 `WebResourceRequested`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewAsset {
    pub bytes: &'static [u8],
    pub content_type: &'static str,
    pub content_encoding: Option<&'static str>,
}

/// A single top-level rendered preview block with a deterministic content hash key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreviewBlock {
    pub key: String,
    pub html: String,
}

#[derive(Serialize)]
struct RenderMessage<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    streaming: bool,
    blocks: &'a [PreviewBlock],
}

#[derive(Serialize)]
struct PatchMessage<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(rename = "fromIndex")]
    from_index: usize,
    #[serde(rename = "totalCount")]
    total_count: usize,
    streaming: bool,
    blocks: &'a [PreviewBlock],
}

#[derive(Serialize)]
struct ThemeMessage<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    dark: bool,
    compact: bool,
    vars: BTreeMap<&'static str, Cow<'a, str>>,
}

// Embedded offline preview template & KaTeX 0.16.47 WOFF2-only assets.
// The 6 text assets (~312 KB raw) are MSZIP-compressed at build time by `build.rs` via Windows
// `cabinet.dll` (with automatic raw fallback), and lazily decompressed into `OnceLock<Vec<u8>>`
// on first preview open (0 B idle RAM).
// Note: Served uncompressed (`content_encoding: None`) because Chromium's WebView2
// `CreateWebResourceResponse` bypasses HTTP `Content-Encoding` decoding and delivers stream
// bytes directly to Blink/V8.
const ASSET_TAG_RAW: u8 = 0;
const ASSET_TAG_MSZIP: u8 = 1;

const ASSET_INDEX_HTML_BLOB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/preview_index.html.bin"));
const ASSET_PREVIEW_CSS_BLOB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/preview_preview.css.bin"));
const ASSET_PREVIEW_JS_BLOB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/preview_preview.js.bin"));
const ASSET_KATEX_CSS_BLOB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/preview_katex.min.css.bin"));
const ASSET_KATEX_JS_BLOB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/preview_katex.min.js.bin"));
const ASSET_COPY_TEX_JS_BLOB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/preview_copy-tex.min.js.bin"));

static CACHE_INDEX_HTML: OnceLock<Vec<u8>> = OnceLock::new();
static CACHE_PREVIEW_CSS: OnceLock<Vec<u8>> = OnceLock::new();
static CACHE_PREVIEW_JS: OnceLock<Vec<u8>> = OnceLock::new();
static CACHE_KATEX_CSS: OnceLock<Vec<u8>> = OnceLock::new();
static CACHE_KATEX_JS: OnceLock<Vec<u8>> = OnceLock::new();
static CACHE_COPY_TEX_JS: OnceLock<Vec<u8>> = OnceLock::new();

type CreateDecompressorFn =
    unsafe extern "system" fn(u32, *const std::ffi::c_void, *mut *mut std::ffi::c_void) -> i32;
type DecompressFn = unsafe extern "system" fn(
    *mut std::ffi::c_void,
    *const std::ffi::c_void,
    usize,
    *mut std::ffi::c_void,
    usize,
    *mut usize,
) -> i32;
type CloseDecompressorFn = unsafe extern "system" fn(*mut std::ffi::c_void) -> i32;

struct CabinetDecompressorApi {
    create: CreateDecompressorFn,
    decompress: DecompressFn,
    close: CloseDecompressorFn,
}

// SAFETY: Function pointers resolved from process-lifetime system `cabinet.dll` are immutable
// and thread-safe when invoked with per-call decompressor handles.
unsafe impl Send for CabinetDecompressorApi {}
unsafe impl Sync for CabinetDecompressorApi {}

static CABINET_API: OnceLock<Option<CabinetDecompressorApi>> = OnceLock::new();

fn load_cabinet_api() -> Option<&'static CabinetDecompressorApi> {
    use windows::core::{s, w};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    CABINET_API
        .get_or_init(|| unsafe {
            let hmod = LoadLibraryW(w!("cabinet.dll")).ok()?;
            let create_p = GetProcAddress(hmod, s!("CreateDecompressor"))?;
            let decompress_p = GetProcAddress(hmod, s!("Decompress"))?;
            let close_p = GetProcAddress(hmod, s!("CloseDecompressor"))?;
            Some(CabinetDecompressorApi {
                create: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    CreateDecompressorFn,
                >(create_p),
                decompress: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    DecompressFn,
                >(decompress_p),
                close: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    CloseDecompressorFn,
                >(close_p),
            })
        })
        .as_ref()
}

fn decompress_mszip(compressed: &[u8], expected_len: usize) -> Result<Vec<u8>, &'static str> {
    const COMPRESS_ALGORITHM_MSZIP: u32 = 2;
    if expected_len == 0 && compressed.is_empty() {
        return Ok(Vec::new());
    }
    let api = load_cabinet_api().ok_or("cabinet.dll Compression API unavailable")?;
    unsafe {
        let mut handle: *mut std::ffi::c_void = std::ptr::null_mut();
        if (api.create)(COMPRESS_ALGORITHM_MSZIP, std::ptr::null(), &mut handle) == 0
            || handle.is_null()
        {
            return Err("CreateDecompressor failed");
        }
        let result = (|| {
            let mut out = vec![0u8; expected_len];
            let mut actual: usize = 0;
            let ok = (api.decompress)(
                handle,
                compressed.as_ptr().cast(),
                compressed.len(),
                out.as_mut_ptr().cast(),
                out.len(),
                &mut actual,
            );
            if ok == 0 || actual != expected_len {
                return Err("MSZIP Decompress failed");
            }
            Ok(out)
        })();
        let _ = (api.close)(handle);
        result
    }
}

pub(crate) fn decompress_embedded_blob(blob: &[u8]) -> Result<Vec<u8>, &'static str> {
    match blob.first().copied() {
        Some(ASSET_TAG_RAW) => Ok(blob[1..].to_vec()),
        Some(ASSET_TAG_MSZIP) if blob.len() >= 5 => {
            let expected_len = u32::from_le_bytes([blob[1], blob[2], blob[3], blob[4]]) as usize;
            decompress_mszip(&blob[5..], expected_len)
        }
        _ => Ok(blob.to_vec()),
    }
}

fn resolve_embedded_text_asset(
    blob: &'static [u8],
    cache: &'static OnceLock<Vec<u8>>,
) -> &'static [u8] {
    match blob.first().copied() {
        Some(ASSET_TAG_RAW) => &blob[1..],
        Some(ASSET_TAG_MSZIP) if blob.len() >= 5 => cache
            .get_or_init(|| {
                let expected_len =
                    u32::from_le_bytes([blob[1], blob[2], blob[3], blob[4]]) as usize;
                decompress_mszip(&blob[5..], expected_len)
                    .expect("decompress embedded MSZIP preview asset")
            })
            .as_slice(),
        _ => blob,
    }
}

const FONT_AMS_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_AMS-Regular.woff2");
const FONT_CALIGRAPHIC_BOLD: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Caligraphic-Bold.woff2");
const FONT_CALIGRAPHIC_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Caligraphic-Regular.woff2");
const FONT_FRAKTUR_BOLD: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Fraktur-Bold.woff2");
const FONT_FRAKTUR_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Fraktur-Regular.woff2");
const FONT_MAIN_BOLD: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Main-Bold.woff2");
const FONT_MAIN_BOLD_ITALIC: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Main-BoldItalic.woff2");
const FONT_MAIN_ITALIC: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Main-Italic.woff2");
const FONT_MAIN_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Main-Regular.woff2");
const FONT_MATH_BOLD_ITALIC: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Math-BoldItalic.woff2");
const FONT_MATH_ITALIC: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Math-Italic.woff2");
const FONT_SANSSERIF_BOLD: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_SansSerif-Bold.woff2");
const FONT_SANSSERIF_ITALIC: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_SansSerif-Italic.woff2");
const FONT_SANSSERIF_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_SansSerif-Regular.woff2");
const FONT_SCRIPT_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Script-Regular.woff2");
const FONT_SIZE1_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Size1-Regular.woff2");
const FONT_SIZE2_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Size2-Regular.woff2");
const FONT_SIZE3_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Size3-Regular.woff2");
const FONT_SIZE4_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Size4-Regular.woff2");
const FONT_TYPEWRITER_REGULAR: &[u8] =
    include_bytes!("../../assets/preview/fonts/KaTeX_Typewriter-Regular.woff2");

/// Resolve a virtual preview URL or path (`https://bluefeather.local/...` or `/...`) to an
/// embedded static asset.
///
/// Rejects foreign origins, control characters, backslashes, and path-traversal attempts
/// (both raw `..` and percent-encoded `%2e`/`%2f`/`%5c`).
pub fn lookup_preview_asset(url_or_path: &str) -> Option<PreviewAsset> {
    if url_or_path.is_empty() || url_or_path.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }

    let path_and_more = if let Some(scheme_sep) = url_or_path.find("://") {
        // Only allow the exact `https://bluefeather.local` origin (case-insensitive).
        let after_scheme = &url_or_path[scheme_sep + 3..];
        let scheme = &url_or_path[..scheme_sep];
        if !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        let host_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let host = &after_scheme[..host_end];
        if !host.eq_ignore_ascii_case("bluefeather.local") {
            return None;
        }
        &after_scheme[host_end..]
    } else if url_or_path.starts_with("//") {
        // Protocol-relative external URL
        return None;
    } else {
        url_or_path
    };

    // Strip query string and fragment
    let raw_path = path_and_more
        .split(['?', '#'])
        .next()
        .unwrap_or("");

    // Reject path traversal and encoded separator smuggling
    if raw_path.contains("..") || raw_path.contains('\\') {
        return None;
    }
    let lower_path = raw_path.to_ascii_lowercase();
    if lower_path.contains("%2e") || lower_path.contains("%2f") || lower_path.contains("%5c") {
        return None;
    }

    let normalized = raw_path.strip_prefix('/').unwrap_or(raw_path);

    let asset = match normalized {
        "" | "index.html" => PreviewAsset {
            bytes: resolve_embedded_text_asset(ASSET_INDEX_HTML_BLOB, &CACHE_INDEX_HTML),
            content_type: "text/html; charset=utf-8",
            content_encoding: None,
        },
        "preview.css" => PreviewAsset {
            bytes: resolve_embedded_text_asset(ASSET_PREVIEW_CSS_BLOB, &CACHE_PREVIEW_CSS),
            content_type: "text/css; charset=utf-8",
            content_encoding: None,
        },
        "preview.js" => PreviewAsset {
            bytes: resolve_embedded_text_asset(ASSET_PREVIEW_JS_BLOB, &CACHE_PREVIEW_JS),
            content_type: "application/javascript; charset=utf-8",
            content_encoding: None,
        },
        "katex.min.css" => PreviewAsset {
            bytes: resolve_embedded_text_asset(ASSET_KATEX_CSS_BLOB, &CACHE_KATEX_CSS),
            content_type: "text/css; charset=utf-8",
            content_encoding: None,
        },
        "katex.min.js" => PreviewAsset {
            bytes: resolve_embedded_text_asset(ASSET_KATEX_JS_BLOB, &CACHE_KATEX_JS),
            content_type: "application/javascript; charset=utf-8",
            content_encoding: None,
        },
        "copy-tex.min.js" => PreviewAsset {
            bytes: resolve_embedded_text_asset(ASSET_COPY_TEX_JS_BLOB, &CACHE_COPY_TEX_JS),
            content_type: "application/javascript; charset=utf-8",
            content_encoding: None,
        },
        "fonts/KaTeX_AMS-Regular.woff2" => font_asset(FONT_AMS_REGULAR),
        "fonts/KaTeX_Caligraphic-Bold.woff2" => font_asset(FONT_CALIGRAPHIC_BOLD),
        "fonts/KaTeX_Caligraphic-Regular.woff2" => font_asset(FONT_CALIGRAPHIC_REGULAR),
        "fonts/KaTeX_Fraktur-Bold.woff2" => font_asset(FONT_FRAKTUR_BOLD),
        "fonts/KaTeX_Fraktur-Regular.woff2" => font_asset(FONT_FRAKTUR_REGULAR),
        "fonts/KaTeX_Main-Bold.woff2" => font_asset(FONT_MAIN_BOLD),
        "fonts/KaTeX_Main-BoldItalic.woff2" => font_asset(FONT_MAIN_BOLD_ITALIC),
        "fonts/KaTeX_Main-Italic.woff2" => font_asset(FONT_MAIN_ITALIC),
        "fonts/KaTeX_Main-Regular.woff2" => font_asset(FONT_MAIN_REGULAR),
        "fonts/KaTeX_Math-BoldItalic.woff2" => font_asset(FONT_MATH_BOLD_ITALIC),
        "fonts/KaTeX_Math-Italic.woff2" => font_asset(FONT_MATH_ITALIC),
        "fonts/KaTeX_SansSerif-Bold.woff2" => font_asset(FONT_SANSSERIF_BOLD),
        "fonts/KaTeX_SansSerif-Italic.woff2" => font_asset(FONT_SANSSERIF_ITALIC),
        "fonts/KaTeX_SansSerif-Regular.woff2" => font_asset(FONT_SANSSERIF_REGULAR),
        "fonts/KaTeX_Script-Regular.woff2" => font_asset(FONT_SCRIPT_REGULAR),
        "fonts/KaTeX_Size1-Regular.woff2" => font_asset(FONT_SIZE1_REGULAR),
        "fonts/KaTeX_Size2-Regular.woff2" => font_asset(FONT_SIZE2_REGULAR),
        "fonts/KaTeX_Size3-Regular.woff2" => font_asset(FONT_SIZE3_REGULAR),
        "fonts/KaTeX_Size4-Regular.woff2" => font_asset(FONT_SIZE4_REGULAR),
        "fonts/KaTeX_Typewriter-Regular.woff2" => font_asset(FONT_TYPEWRITER_REGULAR),
        _ => return None,
    };

    Some(asset)
}

const fn font_asset(bytes: &'static [u8]) -> PreviewAsset {
    PreviewAsset {
        bytes,
        content_type: "font/woff2",
        content_encoding: None,
    }
}

const BLOCK_CACHE_CAPACITY: usize = 256;
const BLOCK_CACHE_MAX_RAW_BYTES: usize = 32 * 1024;

struct CachedBlock {
    raw: String,
    rendered: Option<PreviewBlock>,
}

struct BlockCache {
    entries: HashMap<u64, CachedBlock>,
    order: VecDeque<u64>,
    #[cfg(test)]
    parse_calls: usize,
    #[cfg(test)]
    cache_hits: usize,
}

impl BlockCache {
    fn new() -> Self {
        Self {
            entries: HashMap::with_capacity(64),
            order: VecDeque::with_capacity(64),
            #[cfg(test)]
            parse_calls: 0,
            #[cfg(test)]
            cache_hits: 0,
        }
    }

    fn get(&mut self, raw_hash: u64, raw: &str) -> Option<Option<PreviewBlock>> {
        if let Some(entry) = self.entries.get(&raw_hash) {
            if entry.raw == raw {
                #[cfg(test)]
                {
                    self.cache_hits += 1;
                }
                return Some(entry.rendered.clone());
            }
        }
        None
    }

    fn insert(&mut self, raw_hash: u64, raw: &str, rendered: Option<PreviewBlock>) {
        if raw.len() > BLOCK_CACHE_MAX_RAW_BYTES {
            return;
        }
        if let Some(entry) = self.entries.get_mut(&raw_hash) {
            entry.raw.clear();
            entry.raw.push_str(raw);
            entry.rendered = rendered;
            return;
        }
        while self.entries.len() >= BLOCK_CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.entries.insert(
            raw_hash,
            CachedBlock {
                raw: raw.to_string(),
                rendered,
            },
        );
        self.order.push_back(raw_hash);
    }
}

thread_local! {
    static BLOCK_CACHE: RefCell<BlockCache> = RefCell::new(BlockCache::new());
}

/// Render Markdown + LaTeX (and PaddleOCR-VL HTML `<table>` blocks) into a sequence of
/// sanitized HTML blocks keyed by deterministic 64-bit FNV-1a hex hashes.
///
/// Uses a bounded incremental `(raw_block_hash -> PreviewBlock)` cache for finalized prefix blocks
/// so unchanged preceding paragraphs/formulas/tables are not re-parsed on every 55ms streaming tick.
pub fn render_markdown_blocks(raw: &str, streaming: bool) -> Vec<PreviewBlock> {
    if raw.trim().is_empty() {
        return Vec::new();
    }

    let normalized: Cow<'_, str> = if raw.contains('\r') {
        Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(raw)
    };

    let raw_blocks = split_top_level_blocks(&normalized);
    let total = raw_blocks.len();
    let mut out = Vec::with_capacity(total);

    for (idx, block) in raw_blocks.into_iter().enumerate() {
        let is_streaming_tail = streaming && idx + 1 == total;
        if !is_streaming_tail {
            let raw_hash = fnv1a_64(block);
            let cached = BLOCK_CACHE.with(|c| c.borrow_mut().get(raw_hash, block));
            if let Some(maybe_block) = cached {
                if let Some(pb) = maybe_block {
                    out.push(pb);
                }
                continue;
            }

            #[cfg(test)]
            BLOCK_CACHE.with(|c| c.borrow_mut().parse_calls += 1);

            let html = render_single_block(block, false);
            let rendered = if html.trim().is_empty() {
                None
            } else {
                let key = fnv1a_64_hex(&html);
                Some(PreviewBlock { key, html })
            };
            BLOCK_CACHE.with(|c| c.borrow_mut().insert(raw_hash, block, rendered.clone()));
            if let Some(pb) = rendered {
                out.push(pb);
            }
            continue;
        }

        #[cfg(test)]
        BLOCK_CACHE.with(|c| c.borrow_mut().parse_calls += 1);

        let html = render_single_block(block, true);
        if html.trim().is_empty() {
            continue;
        }
        let key = fnv1a_64_hex(&html);
        out.push(PreviewBlock { key, html });
    }

    out
}

/// Build the WebView2 `PostWebMessageAsJson` payload for a Markdown render update.
pub fn build_render_message_json(raw: &str, streaming: bool) -> String {
    let blocks = render_markdown_blocks(raw, streaming);
    let msg = RenderMessage {
        kind: "render",
        streaming,
        blocks: &blocks,
    };
    serde_json::to_string(&msg)
        .unwrap_or_else(|_| r#"{"type":"render","streaming":false,"blocks":[]}"#.to_string())
}

/// Build either an incremental `patch` JSON message (transmitting only changed/appended tail
/// blocks beyond the unchanged key prefix) or a full `render` JSON message when `force_full`
/// is true or no prefix blocks match `sent_keys`.
///
/// Updates `sent_keys` in place to match the newly emitted block sequence.
pub fn build_patch_or_render_message_json(
    raw: &str,
    streaming: bool,
    sent_keys: &mut Vec<String>,
    force_full: bool,
) -> String {
    let blocks = render_markdown_blocks(raw, streaming);
    let common_prefix = sent_keys
        .iter()
        .zip(blocks.iter())
        .take_while(|(prev, blk)| prev.as_str() == blk.key.as_str())
        .count();

    let use_patch = !force_full && !sent_keys.is_empty() && common_prefix > 0;
    let payload = if use_patch {
        let msg = PatchMessage {
            kind: "patch",
            from_index: common_prefix,
            total_count: blocks.len(),
            streaming,
            blocks: &blocks[common_prefix..],
        };
        serde_json::to_string(&msg).unwrap_or_else(|_| {
            r#"{"type":"render","streaming":false,"blocks":[]}"#.to_string()
        })
    } else {
        let msg = RenderMessage {
            kind: "render",
            streaming,
            blocks: &blocks,
        };
        serde_json::to_string(&msg).unwrap_or_else(|_| {
            r#"{"type":"render","streaming":false,"blocks":[]}"#.to_string()
        })
    };

    sent_keys.truncate(common_prefix);
    sent_keys.extend(blocks[common_prefix..].iter().map(|b| b.key.clone()));
    payload
}

/// Build the WebView2 `PostWebMessageAsJson` payload for live Light/Dark theme + typography sync,
/// optionally enabling tight `compact` padding for inline Popup / Spotlight cards.
#[allow(clippy::too_many_arguments)]
pub fn build_theme_message_json_compact(
    dark: bool,
    bg: &str,
    ink: &str,
    muted: &str,
    accent: &str,
    accent_soft: &str,
    code_bg: &str,
    border: &str,
    font_family: &str,
    font_size_pt: f32,
    line_height: f32,
    compact: bool,
) -> String {
    let clamped_pt = if font_size_pt.is_finite() {
        font_size_pt.clamp(8.0, 36.0)
    } else {
        10.5
    };
    let clamped_lh = if line_height.is_finite() {
        line_height.clamp(1.0, 3.0)
    } else {
        1.65
    };

    let table_stripe = if dark {
        "rgba(255, 255, 255, 0.032)"
    } else {
        "rgba(0, 0, 0, 0.024)"
    };
    let font_stack = format_css_font_family(font_family);
    let font_size_css = format_css_pt(clamped_pt);
    let line_height_css = format!("{clamped_lh:.2}");

    let mut vars: BTreeMap<&'static str, Cow<'_, str>> = BTreeMap::new();
    vars.insert("--bg", sanitize_css_value(bg));
    vars.insert("--ink", sanitize_css_value(ink));
    vars.insert("--muted", sanitize_css_value(muted));
    vars.insert("--accent", sanitize_css_value(accent));
    vars.insert("--accent-soft", sanitize_css_value(accent_soft));
    vars.insert("--code-bg", sanitize_css_value(code_bg));
    vars.insert("--border", sanitize_css_value(border));
    vars.insert("--table-stripe", Cow::Borrowed(table_stripe));
    vars.insert("--quote-bar", sanitize_css_value(accent));
    vars.insert("--font-family", Cow::Owned(font_stack));
    vars.insert("--font-size", Cow::Owned(font_size_css));
    vars.insert("--line-height", Cow::Owned(line_height_css));

    let msg = ThemeMessage {
        kind: "theme",
        dark,
        compact,
        vars,
    };
    serde_json::to_string(&msg)
        .unwrap_or_else(|_| r#"{"type":"theme","dark":false,"compact":false,"vars":{}}"#.to_string())
}

fn sanitize_css_value(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    if !trimmed.contains([';', '{', '}', '\r', '\n', '<', '>']) {
        Cow::Borrowed(trimmed)
    } else {
        Cow::Owned(
            trimmed
                .chars()
                .filter(|c| !matches!(c, ';' | '{' | '}' | '\r' | '\n' | '<' | '>'))
                .collect(),
        )
    }
}

fn format_css_font_family(font_family: &str) -> String {
    let clean: String = font_family
        .trim()
        .chars()
        .filter(|c| !matches!(c, ';' | '{' | '}' | '\r' | '\n' | '<' | '>' | '\\'))
        .collect();
    if clean.is_empty() {
        return r#""Microsoft YaHei UI", "Segoe UI", system-ui, -apple-system, sans-serif"#
            .to_string();
    }
    if clean.contains(',') {
        return clean;
    }
    let unquoted = clean.trim_matches(['"', '\'']);
    if unquoted.is_empty() {
        return r#""Microsoft YaHei UI", "Segoe UI", system-ui, -apple-system, sans-serif"#
            .to_string();
    }
    format!(
        r#""{unquoted}", "Microsoft YaHei UI", "Segoe UI", system-ui, -apple-system, sans-serif"#
    )
}

fn format_css_pt(pt: f32) -> String {
    let rounded = (pt * 10.0).round() / 10.0;
    if (rounded - rounded.trunc()).abs() < 0.01 {
        format!("{}pt", rounded as i32)
    } else {
        format!("{rounded:.1}pt")
    }
}

#[inline]
fn fnv1a_64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in text.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn fnv1a_64_hex(text: &str) -> String {
    format!("{:016x}", fnv1a_64(text))
}

// ---------------------------------------------------------------------------
// Top-level logical block splitter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplitState {
    Normal,
    InFence { ch: char, len: usize },
    InDisplayDollar,
    InDisplayBracket,
    InDisplayEnv { env: &'static str, depth: usize },
    InHtmlTable { depth: usize },
}

fn split_top_level_blocks<'a>(text: &'a str) -> Vec<&'a str> {
    let mut blocks: Vec<&'a str> = Vec::new();
    let mut cur_start: Option<usize> = None;
    let mut cur_end: usize = 0;
    let mut last_line: Option<&'a str> = None;
    let mut state = SplitState::Normal;

    let flush = |blocks: &mut Vec<&'a str>,
                 cur_start: &mut Option<usize>,
                 cur_end: &mut usize,
                 last_line: &mut Option<&'a str>| {
        if let Some(start) = cur_start.take() {
            let slice = &text[start..*cur_end];
            if !slice.trim().is_empty() {
                blocks.push(slice);
            }
            *last_line = None;
        }
    };

    let mut offset = 0usize;
    for line in text.split('\n') {
        let line_start = offset;
        let line_end = line_start + line.len();
        offset = line_end + 1;
        let trimmed = line.trim();

        match state {
            SplitState::InFence { ch, len } => {
                if cur_start.is_none() {
                    cur_start = Some(line_start);
                }
                cur_end = line_end;
                last_line = Some(line);
                if is_fence_close(trimmed, ch, len) {
                    flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                    state = SplitState::Normal;
                }
                continue;
            }
            SplitState::InDisplayDollar => {
                if cur_start.is_none() {
                    cur_start = Some(line_start);
                }
                cur_end = line_end;
                last_line = Some(line);
                if find_unescaped_marker(line, "$$").is_some() {
                    flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                    state = SplitState::Normal;
                }
                continue;
            }
            SplitState::InDisplayBracket => {
                if cur_start.is_none() {
                    cur_start = Some(line_start);
                }
                cur_end = line_end;
                last_line = Some(line);
                if find_unescaped_marker(line, "\\]").is_some() {
                    flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                    state = SplitState::Normal;
                }
                continue;
            }
            SplitState::InDisplayEnv { env, mut depth } => {
                let (opens, closes) = count_math_env_tags(line, env);
                depth = depth.saturating_add(opens).saturating_sub(closes);
                if cur_start.is_none() {
                    cur_start = Some(line_start);
                }
                cur_end = line_end;
                last_line = Some(line);
                if depth == 0 {
                    flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                    state = SplitState::Normal;
                } else {
                    state = SplitState::InDisplayEnv { env, depth };
                }
                continue;
            }
            SplitState::InHtmlTable { mut depth } => {
                let (opens, closes) = count_html_table_tags(line);
                depth = depth.saturating_add(opens).saturating_sub(closes);
                if cur_start.is_none() {
                    cur_start = Some(line_start);
                }
                cur_end = line_end;
                last_line = Some(line);
                if depth == 0 {
                    flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                    state = SplitState::Normal;
                } else {
                    state = SplitState::InHtmlTable { depth };
                }
                continue;
            }
            SplitState::Normal => {}
        }

        // Blank line terminates normal top-level block
        if trimmed.is_empty() {
            flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
            continue;
        }

        let lead_spaces = line.bytes().take_while(|&b| b == b' ').count();

        // Top-level fenced code block (0-3 leading spaces)
        if lead_spaces <= 3 {
            if let Some((ch, len, _)) = parse_fence_open(trimmed) {
                // Keep indented fences inside lists attached to the list block; split clean
                // top-level fences so preceding prose stays hash-stable during streaming.
                if lead_spaces == 0 && !line_is_list_or_quote(last_line) {
                    flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                }
                if cur_start.is_none() {
                    cur_start = Some(line_start);
                }
                cur_end = line_end;
                last_line = Some(line);
                state = SplitState::InFence { ch, len };
                continue;
            }
        }

        // Top-level HTML `<table>` block (PaddleOCR-VL output)
        if lead_spaces <= 3 && starts_with_html_table_open(trimmed) {
            flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
            let (opens, closes) = count_html_table_tags(line);
            let depth = opens.saturating_sub(closes);
            cur_start = Some(line_start);
            cur_end = line_end;
            last_line = Some(line);
            if depth == 0 {
                flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
            } else {
                state = SplitState::InHtmlTable { depth };
            }
            continue;
        }

        // Top-level standalone `$$...` display math block
        if lead_spaces <= 3 && trimmed.starts_with("$$") {
            let after_open = &trimmed[2..];
            if find_unescaped_marker(after_open, "$$").is_none() {
                flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                cur_start = Some(line_start);
                cur_end = line_end;
                last_line = Some(line);
                state = SplitState::InDisplayDollar;
                continue;
            } else if after_open.trim_end().ends_with("$$") {
                // Single-line standalone `$$ ... $$`
                flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                cur_start = Some(line_start);
                cur_end = line_end;
                last_line = Some(line);
                flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                continue;
            }
        }

        // Top-level standalone `\[...` display math block
        if lead_spaces <= 3 && trimmed.starts_with(r"\[") {
            let after_open = &trimmed[2..];
            if find_unescaped_marker(after_open, "\\]").is_none() {
                flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                cur_start = Some(line_start);
                cur_end = line_end;
                last_line = Some(line);
                state = SplitState::InDisplayBracket;
                continue;
            } else if after_open.trim_end().ends_with(r"\]") {
                flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                cur_start = Some(line_start);
                cur_end = line_end;
                last_line = Some(line);
                flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                continue;
            }
        }

        // Top-level standalone `\begin{<math_env>}...\end{<math_env>}` display math block
        if lead_spaces <= 3 {
            if let Some((env, after_open)) = parse_begin_math_env_prefix(trimmed) {
                let (opens, closes) = count_math_env_tags(trimmed, env);
                let depth = opens.saturating_sub(closes);
                if depth > 0 {
                    flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                    cur_start = Some(line_start);
                    cur_end = line_end;
                    last_line = Some(line);
                    state = SplitState::InDisplayEnv { env, depth };
                    continue;
                } else {
                    let end_tag = format!("\\end{{{env}}}");
                    if after_open.trim_end().ends_with(&end_tag) {
                        flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                        cur_start = Some(line_start);
                        cur_end = line_end;
                        last_line = Some(line);
                        flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
                        continue;
                    }
                }
            }
        }

        if cur_start.is_none() {
            cur_start = Some(line_start);
        }
        cur_end = line_end;
        last_line = Some(line);
    }

    flush(&mut blocks, &mut cur_start, &mut cur_end, &mut last_line);
    blocks
}

fn line_is_list_or_quote(last: Option<&str>) -> bool {
    let Some(last) = last else {
        return false;
    };
    let t = last.trim_start();
    t.starts_with('>')
        || t.starts_with("- ")
        || t.starts_with("* ")
        || t.starts_with("+ ")
        || is_ordered_list_prefix(t)
}

fn is_ordered_list_prefix(s: &str) -> bool {
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 9 {
        return false;
    }
    let rest = &s[digits..];
    rest.starts_with(". ") || rest.starts_with(") ")
}

fn starts_with_html_table_open(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    if bytes.len() < 6 || bytes[0] != b'<' {
        return false;
    }
    if !bytes[1..6].eq_ignore_ascii_case(b"table") {
        return false;
    }
    if bytes.len() == 6 {
        return false;
    }
    matches!(bytes[6], b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')
}

fn count_html_table_tags(line: &str) -> (usize, usize) {
    let bytes = line.as_bytes();
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rem = &bytes[i + 1..];
            if rem.len() >= 6 && rem[..5].eq_ignore_ascii_case(b"table") {
                let next = rem[5];
                if matches!(next, b'>' | b' ' | b'\t' | b'\r' | b'\n') {
                    opens += 1;
                }
            } else if rem.len() >= 7 && rem[0] == b'/' && rem[1..6].eq_ignore_ascii_case(b"table") {
                let next = rem[6];
                if matches!(next, b'>' | b' ' | b'\t' | b'\r' | b'\n') {
                    closes += 1;
                }
            }
        }
        i += 1;
    }
    (opens, closes)
}

// ---------------------------------------------------------------------------
// Single-block renderer (HTML table allowlist OR math-protected Markdown)
// ---------------------------------------------------------------------------

fn render_single_block(block: &str, is_streaming_tail: bool) -> String {
    let trimmed = block.trim();
    if starts_with_html_table_open(trimmed) {
        return sanitize_html_table_block(trimmed, is_streaming_tail);
    }

    let (protected, prefix, tokens) = extract_math_tokens(block, is_streaming_tail);
    let rendered = render_markdown_to_safe_html(&protected);
    restore_math_tokens(&rendered, &prefix, &tokens)
}

// ---------------------------------------------------------------------------
// LaTeX math pre-extraction (fence-safe, inline-code-safe, currency-safe)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum MathToken {
    Rendered { display: bool, tex: String },
    Pending { display: bool, raw: String },
}

fn choose_sentinel_prefix(input: &str) -> String {
    let mut prefix = String::from("\u{E000}BFM");
    while input.contains(&prefix) {
        prefix.push('X');
    }
    prefix
}

fn extract_math_tokens(input: &str, is_streaming_tail: bool) -> (String, String, Vec<MathToken>) {
    let prefix = choose_sentinel_prefix(input);
    let mut out = String::with_capacity(input.len());
    let mut tokens: Vec<MathToken> = Vec::new();
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;

    // Track whether we are inside a fenced code block (never extract math inside code!)
    let mut in_fence: Option<(char, usize)> = None;
    let mut at_line_start = true;

    while i < n {
        if at_line_start {
            let line_end = input[i..].find('\n').map_or(n, |rel| i + rel);
            let line = &input[i..line_end];
            let trimmed = line.trim();

            if let Some((fch, flen)) = in_fence {
                out.push_str(line);
                if line_end < n {
                    out.push('\n');
                    i = line_end + 1;
                } else {
                    i = n;
                }
                if is_fence_close(trimmed, fch, flen) {
                    in_fence = None;
                }
                at_line_start = true;
                continue;
            }

            let lead_spaces = line.bytes().take_while(|&b| b == b' ').count();
            if lead_spaces <= 3 {
                if let Some((fch, flen, _)) = parse_fence_open(trimmed) {
                    in_fence = Some((fch, flen));
                    out.push_str(line);
                    if line_end < n {
                        out.push('\n');
                        i = line_end + 1;
                    } else {
                        i = n;
                    }
                    at_line_start = true;
                    continue;
                }
            }
            at_line_start = false;
        }

        // Skip inline backtick code spans verbatim so `$x$` inside `` `...` `` stays code
        if bytes[i] == b'`' {
            let tick_start = i;
            let mut ticks = 0usize;
            while i < n && bytes[i] == b'`' {
                ticks += 1;
                i += 1;
            }
            if let Some(close_end) = find_inline_code_close(bytes, i, ticks) {
                out.push_str(&input[tick_start..close_end]);
                i = close_end;
                continue;
            } else {
                out.push_str(&input[tick_start..i]);
                continue;
            }
        }

        // 1. Display math: `$$...$$`
        if bytes[i] == b'$' && i + 1 < n && bytes[i + 1] == b'$' && is_unescaped_byte(bytes, i) {
            let content_start = i + 2;
            if let Some(close_start) = find_closing_double_dollar(bytes, content_start) {
                let inner = input[content_start..close_start].trim();
                if !inner.is_empty() {
                    let idx = tokens.len();
                    tokens.push(MathToken::Rendered {
                        display: true,
                        tex: inner.to_string(),
                    });
                    push_token(&mut out, &prefix, idx);
                    i = close_start + 2;
                    continue;
                }
                // Empty `$$$$` -> keep literal
                out.push_str(&input[i..close_start + 2]);
                i = close_start + 2;
                continue;
            } else if is_streaming_tail {
                let idx = tokens.len();
                tokens.push(MathToken::Pending {
                    display: true,
                    raw: input[i..].to_string(),
                });
                push_token(&mut out, &prefix, idx);
                break;
            }
            out.push_str("$$");
            i += 2;
            continue;
        }

        // 2. Display math: `\[...\]`
        if bytes[i] == b'\\' && i + 1 < n && bytes[i + 1] == b'[' && is_unescaped_byte(bytes, i) {
            let content_start = i + 2;
            if let Some(close_start) = find_closing_escaped_delim(bytes, content_start, b']') {
                let inner = input[content_start..close_start].trim();
                if !inner.is_empty() {
                    let idx = tokens.len();
                    tokens.push(MathToken::Rendered {
                        display: true,
                        tex: inner.to_string(),
                    });
                    push_token(&mut out, &prefix, idx);
                    i = close_start + 2;
                    continue;
                }
                out.push_str(&input[i..close_start + 2]);
                i = close_start + 2;
                continue;
            } else if is_streaming_tail {
                let idx = tokens.len();
                tokens.push(MathToken::Pending {
                    display: true,
                    raw: input[i..].to_string(),
                });
                push_token(&mut out, &prefix, idx);
                break;
            }
        }

        // 2b. Standalone LaTeX math environment: `\begin{<env>}...\end{<env>}`
        if bytes[i] == b'\\' && is_unescaped_byte(bytes, i) {
            if let Some((env, _)) = parse_begin_math_env_prefix(&input[i..]) {
                let open_len = "\\begin{".len() + env.len() + 1;
                if let Some(full_end) = find_matching_end_math_env(input, i + open_len, env) {
                    let full_tex = input[i..full_end].trim();
                    let idx = tokens.len();
                    tokens.push(MathToken::Rendered {
                        display: true,
                        tex: full_tex.to_string(),
                    });
                    push_token(&mut out, &prefix, idx);
                    i = full_end;
                    continue;
                } else if is_streaming_tail {
                    let idx = tokens.len();
                    tokens.push(MathToken::Pending {
                        display: true,
                        raw: input[i..].to_string(),
                    });
                    push_token(&mut out, &prefix, idx);
                    break;
                }
            }
        }

        // 3. Inline math: `\(...\)`
        if bytes[i] == b'\\' && i + 1 < n && bytes[i + 1] == b'(' && is_unescaped_byte(bytes, i) {
            let content_start = i + 2;
            if let Some(close_start) = find_closing_escaped_delim(bytes, content_start, b')') {
                let inner = input[content_start..close_start].trim();
                if !inner.is_empty() {
                    let idx = tokens.len();
                    tokens.push(MathToken::Rendered {
                        display: false,
                        tex: inner.to_string(),
                    });
                    push_token(&mut out, &prefix, idx);
                    i = close_start + 2;
                    continue;
                }
                out.push_str(&input[i..close_start + 2]);
                i = close_start + 2;
                continue;
            } else if is_streaming_tail {
                let idx = tokens.len();
                tokens.push(MathToken::Pending {
                    display: false,
                    raw: input[i..].to_string(),
                });
                push_token(&mut out, &prefix, idx);
                break;
            }
        }

        // 4. Inline math: currency-safe `$...$`
        if bytes[i] == b'$'
            && is_unescaped_byte(bytes, i)
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && (i + 1 >= n || bytes[i + 1] != b'$')
        {
            if let Some(close_start) = find_closing_inline_dollar(input, i + 1) {
                let inner = &input[i + 1..close_start];
                if looks_like_inline_math(inner) {
                    let idx = tokens.len();
                    tokens.push(MathToken::Rendered {
                        display: false,
                        tex: inner.to_string(),
                    });
                    push_token(&mut out, &prefix, idx);
                    i = close_start + 1;
                    continue;
                }
            } else if is_streaming_tail && looks_like_pending_inline_math(&input[i + 1..]) {
                let idx = tokens.len();
                tokens.push(MathToken::Pending {
                    display: false,
                    raw: input[i..].to_string(),
                });
                push_token(&mut out, &prefix, idx);
                break;
            }
        }

        // Advance one full UTF-8 char
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
        if ch == '\n' {
            at_line_start = true;
        }
    }

    (out, prefix, tokens)
}

fn push_token(out: &mut String, prefix: &str, idx: usize) {
    out.push_str(prefix);
    out.push_str(&idx.to_string());
    out.push('\u{E001}');
}

fn find_inline_code_close(bytes: &[u8], from: usize, ticks: usize) -> Option<usize> {
    let n = bytes.len();
    let mut j = from;
    while j < n {
        if bytes[j] == b'`' {
            let start = j;
            let mut run = 0usize;
            while j < n && bytes[j] == b'`' {
                run += 1;
                j += 1;
            }
            if run == ticks && start > from {
                return Some(j);
            }
        } else {
            j += 1;
        }
    }
    None
}

fn find_closing_double_dollar(bytes: &[u8], from: usize) -> Option<usize> {
    let n = bytes.len();
    let mut j = from;
    while j + 1 < n {
        if bytes[j] == b'$' && bytes[j + 1] == b'$' && is_unescaped_byte(bytes, j) {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn find_closing_escaped_delim(bytes: &[u8], from: usize, close_char: u8) -> Option<usize> {
    let n = bytes.len();
    let mut j = from;
    while j + 1 < n {
        if bytes[j] == b'\\' && bytes[j + 1] == close_char && is_unescaped_byte(bytes, j) {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn find_closing_inline_dollar(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    if from >= n {
        return None;
    }
    // Opening `$` followed immediately by whitespace is not Pandoc/KaTeX inline math
    if text[from..].starts_with(char::is_whitespace) {
        return None;
    }

    let mut j = from;
    while j < n && bytes[j] != b'\n' {
        if bytes[j] == b'$' && is_unescaped_byte(bytes, j) {
            // Do not close at `$$` or right before a digit (e.g. `$50–$80`, `$50-$80`)
            let next_is_dollar = j + 1 < n && bytes[j + 1] == b'$';
            let next_is_digit = j + 1 < n && bytes[j + 1].is_ascii_digit();
            if !next_is_dollar && !next_is_digit && j > from {
                let inner = &text[from..j];
                if !inner.ends_with(char::is_whitespace) {
                    return Some(j);
                }
            }
            // If we hit another currency `$` like `$50 to $80`, stop searching for this opener
            return None;
        }
        j += 1;
    }
    None
}

/// Recognize an unclosed trailing `$...` during streaming while keeping currency like `$100`
/// or `$50–$80` strictly literal.
fn looks_like_pending_inline_math(tail: &str) -> bool {
    if tail.is_empty() || tail.contains('\n') {
        return false;
    }
    if tail.starts_with(char::is_whitespace) {
        return false;
    }
    // An unclosed streaming `$` must be the last unescaped `$` on the line; if another `$`
    // appears later (e.g. `$50-$80 or $90/$100`), this opener belongs to currency prose.
    let tail_bytes = tail.as_bytes();
    for (idx, &b) in tail_bytes.iter().enumerate() {
        if b == b'$' && is_unescaped_byte(tail_bytes, idx) {
            return false;
        }
    }
    // Reject obvious currency prefixes like `$100`, `$12.50`, `$50–`, `$50/mo`, `$100 USD`
    let first = tail_bytes[0];
    if first.is_ascii_digit() {
        let has_strong_math = tail_bytes.iter().any(|&b| {
            matches!(
                b,
                b'\\' | b'^' | b'_' | b'=' | b'{' | b'}' | b'<' | b'>' | b'+' | b'*'
            )
        });
        return has_strong_math;
    }
    if tail.contains('\\') {
        return true;
    }
    if tail.len() == 1 && first.is_ascii_alphabetic() {
        return true;
    }
    let has_math_sym = tail_bytes.iter().any(|&b| {
        matches!(
            b,
            b'^' | b'_'
                | b'='
                | b'<'
                | b'>'
                | b'+'
                | b'*'
                | b'/'
                | b'{'
                | b'}'
                | b'('
                | b')'
                | b'|'
        )
    });
    if !has_math_sym {
        return false;
    }
    let prose_words = tail
        .split_whitespace()
        .filter(|w| w.len() >= 3 && w.bytes().all(|b| b.is_ascii_alphabetic()))
        .count();
    prose_words <= 2
}

fn format_math_token_html(token: &MathToken) -> String {
    match token {
        MathToken::Rendered { display, tex } => {
            let disp = if *display { "1" } else { "0" };
            let sanitized = sanitize_katex_text_commands(tex);
            let attr = escape_html_attr(&sanitized);
            let fallback = escape_html_text(tex);
            format!(
                r#"<span class="bf-math" data-display="{disp}" data-tex="{attr}">{fallback}</span>"#
            )
        }
        MathToken::Pending { display, raw } => {
            let disp = if *display { "1" } else { "0" };
            let escaped = escape_html_text(raw);
            format!(r#"<span class="bf-math-pending" data-display="{disp}">{escaped}</span>"#)
        }
    }
}

/// Escape unescaped `&`, `%`, `#` strictly inside LaTeX text-mode commands such as
/// `\text{Song & Ermon (2019)}` so KaTeX renders OCR/LLM text citations cleanly instead
/// of failing with `ParseError: Expected 'EOF', got '&'`.
///
/// Alignment `&` inside math environments (`\begin{aligned}`, `\begin{matrix}`, etc.) and
/// already-escaped `\&`/`\%`/`\#` are never modified.
pub fn sanitize_katex_text_commands(tex: &str) -> String {
    if !tex.contains('\\') || !tex.contains(['&', '%', '#']) {
        return tex.to_string();
    }
    const TEXT_CMDS: &[&str] = &[
        "text",
        "textrm",
        "textbf",
        "textit",
        "textsf",
        "texttt",
        "textup",
        "textnormal",
        "mbox",
        "hbox",
    ];
    let bytes = tex.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n + 8);
    let mut i = 0usize;

    while i < n {
        if bytes[i] == b'\\' && is_unescaped_byte(bytes, i) {
            let cmd_start = i + 1;
            let mut cmd_end = cmd_start;
            while cmd_end < n && bytes[cmd_end].is_ascii_alphabetic() {
                cmd_end += 1;
            }
            let cmd = &tex[cmd_start..cmd_end];
            if TEXT_CMDS.contains(&cmd) {
                let mut brace_pos = cmd_end;
                while brace_pos < n && bytes[brace_pos].is_ascii_whitespace() {
                    brace_pos += 1;
                }
                if brace_pos < n && bytes[brace_pos] == b'{' {
                    // Copy `\cmd{` (preserving any spaces before `{`)
                    out.push_str(&tex[i..=brace_pos]);
                    i = brace_pos + 1;
                    let mut depth = 1usize;
                    let mut in_nested_math = false;
                    while i < n && depth > 0 {
                        let b = bytes[i];
                        if b == b'\\' && i + 1 < n {
                            // Copy escaped pair (`\&`, `\{`, `\}`, `\\`, `\(` etc.) verbatim
                            let next_ch = tex[i + 1..].chars().next().unwrap();
                            let pair_end = i + 1 + next_ch.len_utf8();
                            if next_ch == '(' {
                                in_nested_math = true;
                            } else if next_ch == ')' {
                                in_nested_math = false;
                            }
                            out.push_str(&tex[i..pair_end]);
                            i = pair_end;
                            continue;
                        }
                        if b == b'$' {
                            in_nested_math = !in_nested_math;
                            out.push('$');
                            i += 1;
                            continue;
                        }
                        if b == b'{' {
                            depth += 1;
                            out.push('{');
                            i += 1;
                            continue;
                        }
                        if b == b'}' {
                            depth -= 1;
                            out.push('}');
                            i += 1;
                            continue;
                        }
                        if !in_nested_math && matches!(b, b'&' | b'%' | b'#') {
                            out.push('\\');
                            out.push(b as char);
                            i += 1;
                            continue;
                        }
                        let ch = tex[i..].chars().next().unwrap();
                        out.push(ch);
                        i += ch.len_utf8();
                    }
                    continue;
                }
            }
        }
        let ch = tex[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn restore_math_tokens(html: &str, prefix: &str, tokens: &[MathToken]) -> String {
    if tokens.is_empty() {
        return html.to_string();
    }

    // If a standalone block rendered as `<p>{single display math token}</p>`, unwrap the
    // redundant `<p>` so display math renders cleanly without extra paragraph margins.
    if tokens.len() == 1 {
        let is_display = matches!(
            &tokens[0],
            MathToken::Rendered { display: true, .. } | MathToken::Pending { display: true, .. }
        );
        if is_display {
            let solo = format!("<p>{prefix}0\u{E001}</p>");
            if html.trim() == solo {
                return format_math_token_html(&tokens[0]);
            }
        }
    }

    let mut out = String::with_capacity(html.len() + tokens.len() * 64);
    let mut pos = 0usize;
    while let Some(rel) = html[pos..].find(prefix) {
        let start = pos + rel;
        out.push_str(&html[pos..start]);
        let num_start = start + prefix.len();
        if let Some(end_rel) = html[num_start..].find('\u{E001}') {
            let num_str = &html[num_start..num_start + end_rel];
            if let Ok(idx) = num_str.parse::<usize>() {
                if let Some(tok) = tokens.get(idx) {
                    out.push_str(&format_math_token_html(tok));
                    pos = num_start + end_rel + '\u{E001}'.len_utf8();
                    continue;
                }
            }
        }
        out.push_str(prefix);
        pos = num_start;
    }
    out.push_str(&html[pos..]);
    out
}

// ---------------------------------------------------------------------------
// pulldown-cmark -> sanitized HTML renderer
// ---------------------------------------------------------------------------

fn render_markdown_to_safe_html(markdown: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(markdown, options);
    let mut out = String::with_capacity(markdown.len() * 2);

    let mut link_stack: Vec<bool> = Vec::new();
    let mut table_alignments: Vec<Alignment> = Vec::new();
    let mut in_table_head = false;
    let mut in_table_body = false;
    let mut table_col_idx = 0usize;
    let mut in_html_block = false;
    let mut html_block_buf = String::new();

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => out.push_str("<p>"),
                Tag::Heading { level, .. } => {
                    out.push('<');
                    out.push_str(heading_tag_name(level));
                    out.push('>');
                }
                Tag::BlockQuote(_) => out.push_str("<blockquote>"),
                Tag::CodeBlock(kind) => {
                    let lang = match &kind {
                        CodeBlockKind::Fenced(info) => {
                            info.split_whitespace().next().unwrap_or("")
                        }
                        CodeBlockKind::Indented => "",
                    };
                    out.push_str(r#"<div class="bf-code-wrap"><div class="bf-code-head"><span>"#);
                    push_escaped_html_text(&mut out, lang);
                    out.push_str(
                        r#"</span><button class="bf-copy-code" type="button">复制</button></div><pre><code>"#,
                    );
                }
                Tag::HtmlBlock => {
                    in_html_block = true;
                    html_block_buf.clear();
                }
                Tag::List(None) => out.push_str("<ul>"),
                Tag::List(Some(1)) => out.push_str("<ol>"),
                Tag::List(Some(start)) => {
                    out.push_str(&format!(r#"<ol start="{start}">"#));
                }
                Tag::Item => out.push_str("<li>"),
                Tag::Table(alignments) => {
                    table_alignments = alignments;
                    in_table_head = false;
                    in_table_body = false;
                    table_col_idx = 0;
                    out.push_str(r#"<div class="bf-table-wrap"><table>"#);
                }
                Tag::TableHead => {
                    in_table_head = true;
                    table_col_idx = 0;
                    out.push_str("<thead><tr>");
                }
                Tag::TableRow => {
                    if !in_table_body {
                        out.push_str("<tbody>");
                        in_table_body = true;
                    }
                    table_col_idx = 0;
                    out.push_str("<tr>");
                }
                Tag::TableCell => {
                    let tag_name = if in_table_head { "th" } else { "td" };
                    let align_class = match table_alignments.get(table_col_idx) {
                        Some(Alignment::Left) => r#" class="bf-align-left""#,
                        Some(Alignment::Center) => r#" class="bf-align-center""#,
                        Some(Alignment::Right) => r#" class="bf-align-right""#,
                        _ => "",
                    };
                    table_col_idx += 1;
                    out.push('<');
                    out.push_str(tag_name);
                    out.push_str(align_class);
                    out.push('>');
                }
                Tag::Emphasis => out.push_str("<em>"),
                Tag::Strong => out.push_str("<strong>"),
                Tag::Strikethrough => out.push_str("<del>"),
                Tag::Link {
                    dest_url, title, ..
                } => {
                    if is_safe_link_url(&dest_url) {
                        link_stack.push(true);
                        out.push_str(r#"<a href=""#);
                        push_escaped_html_attr(&mut out, dest_url.trim());
                        out.push_str(r#"" rel="noopener noreferrer""#);
                        if !title.is_empty() {
                            out.push_str(r#" title=""#);
                            push_escaped_html_attr(&mut out, &title);
                            out.push('"');
                        }
                        out.push('>');
                    } else {
                        link_stack.push(false);
                    }
                }
                Tag::Image { .. } => {
                    // Never emit remote or untrusted <img> tags in the offline sandbox;
                    // preserve the alt text cleanly.
                    out.push('[');
                }
                Tag::FootnoteDefinition(_) | Tag::MetadataBlock(_) | Tag::DefinitionList
                | Tag::DefinitionListTitle | Tag::DefinitionListDefinition => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Paragraph => out.push_str("</p>"),
                TagEnd::Heading(level) => {
                    out.push_str("</");
                    out.push_str(heading_tag_name(level));
                    out.push('>');
                }
                TagEnd::BlockQuote(_) => out.push_str("</blockquote>"),
                TagEnd::CodeBlock => out.push_str("</code></pre></div>"),
                TagEnd::HtmlBlock => {
                    in_html_block = false;
                    let trimmed = html_block_buf.trim();
                    if !trimmed.is_empty() {
                        out.push_str("<p>");
                        push_escaped_html_text(&mut out, trimmed);
                        out.push_str("</p>");
                    }
                    html_block_buf.clear();
                }
                TagEnd::List(true) => out.push_str("</ol>"),
                TagEnd::List(false) => out.push_str("</ul>"),
                TagEnd::Item => out.push_str("</li>"),
                TagEnd::Table => {
                    if in_table_body {
                        out.push_str("</tbody>");
                        in_table_body = false;
                    }
                    out.push_str("</table></div>");
                }
                TagEnd::TableHead => {
                    in_table_head = false;
                    out.push_str("</tr></thead>");
                }
                TagEnd::TableRow => out.push_str("</tr>"),
                TagEnd::TableCell => {
                    if in_table_head {
                        out.push_str("</th>");
                    } else {
                        out.push_str("</td>");
                    }
                }
                TagEnd::Emphasis => out.push_str("</em>"),
                TagEnd::Strong => out.push_str("</strong>"),
                TagEnd::Strikethrough => out.push_str("</del>"),
                TagEnd::Link => {
                    if link_stack.pop().unwrap_or(false) {
                        out.push_str("</a>");
                    }
                }
                TagEnd::Image => out.push(']'),
                TagEnd::FootnoteDefinition | TagEnd::MetadataBlock(_) | TagEnd::DefinitionList
                | TagEnd::DefinitionListTitle | TagEnd::DefinitionListDefinition => {}
            },
            Event::Text(text) => push_escaped_html_text(&mut out, &text),
            Event::Code(code) => {
                out.push_str("<code>");
                push_escaped_html_text(&mut out, &code);
                out.push_str("</code>");
            }
            Event::Html(raw) => {
                if in_html_block {
                    html_block_buf.push_str(&raw);
                } else {
                    push_escaped_html_text(&mut out, &raw);
                }
            }
            Event::InlineHtml(raw) => {
                // Strict security: never pass arbitrary raw HTML through.
                push_escaped_html_text(&mut out, &raw);
            }
            Event::SoftBreak => out.push('\n'),
            Event::HardBreak => out.push_str("<br>"),
            Event::Rule => out.push_str("<hr>"),
            Event::TaskListMarker(checked) => {
                if out.ends_with("<li>") {
                    out.truncate(out.len() - 4);
                    out.push_str(r#"<li class="bf-task-item">"#);
                } else if out.ends_with("<li><p>") {
                    out.truncate(out.len() - 7);
                    out.push_str(r#"<li class="bf-task-item"><p>"#);
                }
                if checked {
                    out.push_str(r#"<input type="checkbox" disabled checked>"#);
                } else {
                    out.push_str(r#"<input type="checkbox" disabled>"#);
                }
            }
            Event::InlineMath(m) | Event::DisplayMath(m) => {
                push_escaped_html_text(&mut out, &m);
            }
            Event::FootnoteReference(label) => {
                out.push_str("<sup>[");
                push_escaped_html_text(&mut out, &label);
                out.push_str("]</sup>");
            }
        }
    }

    out
}

fn heading_tag_name(level: HeadingLevel) -> &'static str {
    match level {
        HeadingLevel::H1 => "h1",
        HeadingLevel::H2 => "h2",
        HeadingLevel::H3 => "h3",
        HeadingLevel::H4 => "h4",
        HeadingLevel::H5 => "h5",
        HeadingLevel::H6 => "h6",
    }
}

/// Strictly allow only `http://`, `https://`, and `mailto:` link URLs.
/// Blocks `javascript:`, `vbscript:`, `data:`, `file:`, and control-char smuggling.
fn is_safe_link_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

// ---------------------------------------------------------------------------
// Strict allowlist HTML sanitizer for PaddleOCR-VL `<table>` blocks
// ---------------------------------------------------------------------------

const ALLOWED_TABLE_TAGS: &[&str] = &[
    "table", "thead", "tbody", "tfoot", "tr", "th", "td", "br", "sup", "sub",
];

const DROPPED_SUBTREE_TAGS: &[&str] = &[
    "script", "style", "iframe", "object", "embed", "noscript", "template", "textarea", "svg",
];

fn sanitize_html_table_block(raw: &str, is_streaming_tail: bool) -> String {
    let mut out = String::with_capacity(raw.len() + 64);
    out.push_str(r#"<div class="bf-table-wrap">"#);

    let bytes = raw.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut open_stack: Vec<&'static str> = Vec::new();
    let mut suppressed: Option<&'static str> = None;

    while i < n {
        if bytes[i] == b'<' {
            // Skip HTML comments `<!-- ... -->`
            if raw[i..].starts_with("<!--") {
                if let Some(end_rel) = raw[i + 4..].find("-->") {
                    i = i + 4 + end_rel + 3;
                } else {
                    break;
                }
                continue;
            }

            if let Some(tag_end) = find_html_tag_end(bytes, i + 1) {
                let inside = raw[i + 1..tag_end].trim();
                i = tag_end + 1;

                if inside.is_empty() {
                    continue;
                }

                let is_closing = inside.starts_with('/');
                let name_slice = if is_closing {
                    inside[1..].trim_start()
                } else {
                    inside
                };
                let name_len = name_slice
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b':')
                    .count();
                if name_len == 0 {
                    continue;
                }
                let tag_lower = name_slice[..name_len].to_ascii_lowercase();
                let attr_slice = &name_slice[name_len..];

                if let Some(sup_tag) = suppressed {
                    if is_closing && tag_lower == sup_tag {
                        suppressed = None;
                    }
                    continue;
                }

                if !is_closing {
                    if let Some(&dropped) =
                        DROPPED_SUBTREE_TAGS.iter().find(|&&t| t == tag_lower)
                    {
                        let self_closing = attr_slice.trim_end().ends_with('/');
                        if !self_closing {
                            suppressed = Some(dropped);
                        }
                        continue;
                    }
                }

                let Some(&allowed_tag) = ALLOWED_TABLE_TAGS.iter().find(|&&t| t == tag_lower) else {
                    // Disallowed tag (e.g. `<div>`, `<span>`, `<img>`, `<a>`): drop tag only.
                    continue;
                };

                if is_closing {
                    if allowed_tag == "br" {
                        continue;
                    }
                    if let Some(pos) = open_stack.iter().rposition(|&t| t == allowed_tag) {
                        while open_stack.len() > pos {
                            if let Some(popped) = open_stack.pop() {
                                out.push_str("</");
                                out.push_str(popped);
                                out.push('>');
                            }
                        }
                    }
                } else if allowed_tag == "br" {
                    out.push_str("<br>");
                } else {
                    out.push('<');
                    out.push_str(allowed_tag);
                    if matches!(allowed_tag, "th" | "td") {
                        append_allowed_cell_attrs(&mut out, attr_slice);
                    }
                    out.push('>');
                    let self_closing = attr_slice.trim_end().ends_with('/');
                    if self_closing {
                        out.push_str("</");
                        out.push_str(allowed_tag);
                        out.push('>');
                    } else {
                        open_stack.push(allowed_tag);
                    }
                }
                continue;
            }
        }

        // Plain text chunk up to next `<`
        let next_lt = raw[i..].find('<').map_or(n, |rel| i + rel);
        let text_chunk = &raw[i..next_lt];
        i = next_lt;

        if suppressed.is_none() && !open_stack.is_empty() && !text_chunk.is_empty() {
            let decoded = decode_basic_html_entities(text_chunk);
            let (protected, prefix, tokens) = extract_math_tokens(&decoded, is_streaming_tail);
            let escaped = escape_html_text(&protected);
            let restored = restore_math_tokens(&escaped, &prefix, &tokens);
            out.push_str(&restored);
        }
    }

    // Close any unclosed allowlisted tags (keeps streaming partial tables valid HTML)
    while let Some(popped) = open_stack.pop() {
        out.push_str("</");
        out.push_str(popped);
        out.push('>');
    }

    out.push_str("</div>");
    out
}

fn find_html_tag_end(bytes: &[u8], from: usize) -> Option<usize> {
    let mut j = from;
    let mut quote: Option<u8> = None;
    while j < bytes.len() {
        let b = bytes[j];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn append_allowed_cell_attrs(out: &mut String, attr_slice: &str) {
    let bytes = attr_slice.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut rowspan: Option<u32> = None;
    let mut colspan: Option<u32> = None;

    while i < n {
        while i < n && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= n {
            break;
        }

        // Parse attribute name
        let name_start = i;
        while i < n
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = &attr_slice[name_start..i];

        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        // Parse optional `= value`
        let val = if i < n && bytes[i] == b'=' {
            i += 1;
            while i < n && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < n && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let v_start = i;
                while i < n && bytes[i] != q {
                    i += 1;
                }
                let v = &attr_slice[v_start..i];
                if i < n && bytes[i] == q {
                    i += 1;
                }
                Some(v)
            } else {
                let v_start = i;
                while i < n && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                Some(&attr_slice[v_start..i])
            }
        } else {
            None
        };

        if let Some(raw_val) = val {
            if name.eq_ignore_ascii_case("rowspan") && rowspan.is_none() {
                rowspan = parse_span_int(raw_val);
            } else if name.eq_ignore_ascii_case("colspan") && colspan.is_none() {
                colspan = parse_span_int(raw_val);
            }
        }
    }

    if let Some(rs) = rowspan {
        out.push_str(&format!(r#" rowspan="{rs}""#));
    }
    if let Some(cs) = colspan {
        out.push_str(&format!(r#" colspan="{cs}""#));
    }
}

fn parse_span_int(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val = trimmed.parse::<u32>().ok()?;
    (1..=1000).contains(&val).then_some(val)
}

fn decode_basic_html_entities(s: &str) -> Cow<'_, str> {
    if !s.contains('&') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let rest = &s[i..];
            if rest.starts_with("&amp;") {
                out.push('&');
                i += 5;
                continue;
            } else if rest.starts_with("&lt;") {
                out.push('<');
                i += 4;
                continue;
            } else if rest.starts_with("&gt;") {
                out.push('>');
                i += 4;
                continue;
            } else if rest.starts_with("&quot;") {
                out.push('"');
                i += 6;
                continue;
            } else if rest.starts_with("&#39;") {
                out.push('\'');
                i += 5;
                continue;
            } else if rest.starts_with("&apos;") {
                out.push('\'');
                i += 6;
                continue;
            } else if rest.starts_with("&nbsp;") {
                out.push('\u{00A0}');
                i += 6;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

// ---------------------------------------------------------------------------
// HTML escaping helpers
// ---------------------------------------------------------------------------

fn escape_html_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_escaped_html_text(&mut out, s);
    out
}

fn push_escaped_html_text(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn escape_html_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_escaped_html_attr(&mut out, s);
    out
}

fn push_escaped_html_attr(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod katex_text_sanitize_tests {
    use super::*;

    #[test]
    fn escapes_bare_specials_inside_text_commands_only() {
        assert_eq!(
            sanitize_katex_text_commands(r"\underline{\text{Song & Ermon (2019)}}"),
            r"\underline{\text{Song \& Ermon (2019)}}"
        );
        assert_eq!(
            sanitize_katex_text_commands(r"\textbf{R&D 100% #1}"),
            r"\textbf{R\&D 100\% \#1}"
        );
        // Already escaped characters remain untouched
        assert_eq!(
            sanitize_katex_text_commands(r"\text{Song \& Ermon 50\% \#2}"),
            r"\text{Song \& Ermon 50\% \#2}"
        );
        // Alignment `&` inside math environments stays intact while `\text{...}` is escaped
        assert_eq!(
            sanitize_katex_text_commands(
                r"\begin{aligned} x &= y + \text{A & B} \\ z &= 1 \end{aligned}"
            ),
            r"\begin{aligned} x &= y + \text{A \& B} \\ z &= 1 \end{aligned}"
        );
        // Nested braces inside `\text{...}`
        assert_eq!(
            sanitize_katex_text_commands(r"\text{outer {A & B} end}"),
            r"\text{outer {A \& B} end}"
        );
    }

    #[test]
    fn render_markdown_blocks_sanitizes_underline_text_ampersand_for_katex() {
        let blocks = render_markdown_blocks(
            r"训练更加稳定。$\underline{\text{Song & Ermon (2019)}}$ 通过扰动改进了方法。",
            false,
        );
        assert_eq!(blocks.len(), 1);
        assert!(
            blocks[0]
                .html
                .contains(r#"data-tex="\underline{\text{Song \&amp; Ermon (2019)}}""#),
            "expected escaped ampersand inside data-tex, got: {}",
            blocks[0].html
        );
    }

    #[test]
    fn mszip_compressed_text_assets_decompress_losslessly_and_shrink_binary_payload() {
        let pairs = [
            ("/index.html", "assets/preview/index.html", ASSET_INDEX_HTML_BLOB),
            ("/preview.css", "assets/preview/preview.css", ASSET_PREVIEW_CSS_BLOB),
            ("/preview.js", "assets/preview/preview.js", ASSET_PREVIEW_JS_BLOB),
            ("/katex.min.css", "assets/preview/katex.min.css", ASSET_KATEX_CSS_BLOB),
            ("/katex.min.js", "assets/preview/katex.min.js", ASSET_KATEX_JS_BLOB),
            ("/copy-tex.min.js", "assets/preview/copy-tex.min.js", ASSET_COPY_TEX_JS_BLOB),
        ];
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut raw_total = 0usize;
        let mut embedded_total = 0usize;
        for (url, rel_path, blob) in pairs {
            let disk = std::fs::read(manifest_dir.join(rel_path))
                .unwrap_or_else(|e| panic!("failed to read {rel_path}: {e}"));
            let resolved = lookup_preview_asset(url).expect("asset must resolve");
            assert_eq!(resolved.content_encoding, None);
            assert_eq!(
                resolved.bytes,
                disk.as_slice(),
                "decompressed bytes for {url} drifted from {rel_path}"
            );
            raw_total += disk.len();
            embedded_total += blob.len();
        }
        assert!(
            embedded_total < raw_total / 2,
            "expected MSZIP embedded text assets ({embedded_total} B) to be < 50% of raw ({raw_total} B)"
        );
    }

    #[test]
    fn incremental_block_cache_reuses_unchanged_prefix_blocks_during_streaming() {
        BLOCK_CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            cache.entries.clear();
            cache.order.clear();
            cache.parse_calls = 0;
            cache.cache_hits = 0;
        });

        let step1 = "# Title\n\nFirst paragraph with $x^2 + 1$.\n\nSecond paragraph streaming $$a +";
        let step2 =
            "# Title\n\nFirst paragraph with $x^2 + 1$.\n\nSecond paragraph streaming $$a + b$$";
        let step3 = "# Title\n\nFirst paragraph with $x^2 + 1$.\n\nSecond paragraph streaming $$a + b$$\n\nThird block";

        let b1 = render_markdown_blocks(step1, true);
        let (parses1, hits1) = BLOCK_CACHE.with(|c| {
            let cache = c.borrow();
            (cache.parse_calls, cache.cache_hits)
        });
        assert_eq!(b1.len(), 3);
        assert_eq!(parses1, 3, "first tick parses all 3 blocks");
        assert_eq!(hits1, 0);

        let b2 = render_markdown_blocks(step2, true);
        let (parses2, hits2) = BLOCK_CACHE.with(|c| {
            let cache = c.borrow();
            (cache.parse_calls, cache.cache_hits)
        });
        assert_eq!(b2.len(), 3);
        assert_eq!(b1[0], b2[0]);
        assert_eq!(b1[1], b2[1]);
        assert_eq!(parses2, 4, "second tick must only parse the changed streaming tail");
        assert_eq!(hits2, 2, "unchanged prefix blocks 0 and 1 must hit cache");

        let b3 = render_markdown_blocks(step3, false);
        let (parses3, hits3) = BLOCK_CACHE.with(|c| {
            let cache = c.borrow();
            (cache.parse_calls, cache.cache_hits)
        });
        assert_eq!(b3.len(), 4);
        assert_eq!(b2[0], b3[0]);
        assert_eq!(b2[1], b3[1]);
        assert_eq!(
            parses3, 6,
            "finalized render reuses cached blocks 0..2 and parses newly finalized blocks 2 and 3"
        );
        assert_eq!(hits3, 4);

        // Re-rendering finalized text hits cache for all 4 blocks (0 new parses)
        let b3_again = render_markdown_blocks(step3, false);
        assert_eq!(b3_again, b3);
        let (parses4, hits4) = BLOCK_CACHE.with(|c| {
            let cache = c.borrow();
            (cache.parse_calls, cache.cache_hits)
        });
        assert_eq!(parses4, 6);
        assert_eq!(hits4, 8);
    }

    #[test]
    fn patch_protocol_reduces_streaming_payload_over_90_percent_and_falls_back_cleanly() {
        let mut blocks_src: Vec<String> = Vec::with_capacity(40);
        for i in 0..40 {
            blocks_src.push(format!(
                "### 第 {} 节 学术公式与分析\n\n这是第 {} 个较长段落，包含行内公式 $\\sum_{{k=1}}^{{{}}} \\frac{{1}}{{k^2}} + \\alpha_{{{}}}$ 以及 **重要结论**、*技术细节* 与 `symbol_{}`，用于验证 WebView2 增量 patch 协议在流式长文档中的载荷压缩率。",
                i + 1,
                i + 1,
                i + 2,
                i + 1,
                i + 1
            ));
        }

        let mut sent_keys: Vec<String> = Vec::new();
        let mut total_full_bytes = 0usize;
        let mut total_patch_bytes = 0usize;
        let mut doc = String::new();

        for (step, blk) in blocks_src.iter().enumerate() {
            if !doc.is_empty() {
                doc.push_str("\n\n");
            }
            doc.push_str(blk);

            let full_json = build_render_message_json(&doc, true);
            let msg_json = build_patch_or_render_message_json(&doc, true, &mut sent_keys, false);
            total_full_bytes += full_json.len();
            total_patch_bytes += msg_json.len();

            let parsed: serde_json::Value =
                serde_json::from_str(&msg_json).expect("valid patch/render json");
            if step == 0 {
                assert_eq!(parsed["type"], "render", "first frame must emit full render");
            } else {
                assert_eq!(parsed["type"], "patch", "step {step} must emit incremental patch");
                assert!(
                    parsed["fromIndex"].as_u64().unwrap() > 0,
                    "step {step} must preserve unchanged prefix"
                );
                assert_eq!(
                    parsed["totalCount"].as_u64().unwrap() as usize,
                    sent_keys.len()
                );
                assert!(
                    parsed["blocks"].as_array().unwrap().len() <= 2,
                    "step {step} should transmit only trailing changed blocks"
                );
            }
        }

        // Finalize streaming=false with identical blocks -> tiny patch with 0 HTML blocks
        let done_json = build_patch_or_render_message_json(&doc, false, &mut sent_keys, false);
        let done_val: serde_json::Value = serde_json::from_str(&done_json).unwrap();
        assert_eq!(done_val["type"], "patch");
        assert_eq!(done_val["streaming"], false);
        assert!(done_val["blocks"].as_array().unwrap().is_empty());

        // >90% total IPC payload reduction over 40 streaming blocks
        let reduction = 1.0 - (total_patch_bytes as f64 / total_full_bytes as f64);
        assert!(
            reduction > 0.90,
            "expected >90% payload reduction, got {:.1}% (patch={} B vs full={} B)",
            reduction * 100.0,
            total_patch_bytes,
            total_full_bytes
        );

        // force_full=true or completely replaced document falls back to full `render`
        let forced = build_patch_or_render_message_json(&doc, false, &mut sent_keys, true);
        let forced_val: serde_json::Value = serde_json::from_str(&forced).unwrap();
        assert_eq!(forced_val["type"], "render");

        let replaced =
            build_patch_or_render_message_json("全新内容段落", false, &mut sent_keys, false);
        let replaced_val: serde_json::Value = serde_json::from_str(&replaced).unwrap();
        assert_eq!(replaced_val["type"], "render");
        assert_eq!(sent_keys.len(), 1);
    }
}
