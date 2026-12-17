//! Pure-Rust bounded ZIP container reader/writer and RFC 1951 raw DEFLATE decompressor.
//!
//! Designed specifically for safe `.docx` (OOXML) and `.epub` (OCF) translation with zero
//! external crates:
//! - Full RFC 1951 Inflate (stored block type 0, fixed Huffman type 1, dynamic Huffman type 2).
//! - IEEE 802.3 CRC-32 verification on every decompressed entry.
//! - Strict Zip Bomb and path-traversal defenses (`MAX_ZIP_ARCHIVE_BYTES`, `MAX_ZIP_ENTRIES`,
//!   `MAX_ZIP_ENTRY_UNCOMPRESSED`, `MAX_ZIP_TOTAL_UNCOMPRESSED`, `MAX_ZIP_COMPRESSION_RATIO`).
//! - Lossless pass-through of unmodified binary entries (images, fonts, themes) when repacking,
//!   plus EPUB-compliant uncompressed first `mimetype` entry ordering.

use std::collections::HashMap;
use std::sync::OnceLock;

pub const MAX_ZIP_ARCHIVE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_ZIP_ENTRIES: usize = 2048;
pub const MAX_ZIP_ENTRY_UNCOMPRESSED: usize = 16 * 1024 * 1024;
pub const MAX_ZIP_TOTAL_UNCOMPRESSED: usize = 48 * 1024 * 1024;
pub const MAX_ZIP_COMPRESSION_RATIO: usize = 100;

const ZIP_METHOD_STORE: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;

const SIG_LOCAL_HEADER: u32 = 0x0403_4B50;
const SIG_CENTRAL_DIR: u32 = 0x0201_4B50;
const SIG_EOCD: u32 = 0x0605_4B50;
const FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
const FLAG_UTF8: u16 = 0x0800;

// ---------------------------------------------------------------------------
// IEEE 802.3 CRC-32
// ---------------------------------------------------------------------------

fn crc32_table() -> &'static [u32; 256] {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                if (c & 1) != 0 {
                    c = 0xEDB8_8320 ^ (c >> 1);
                } else {
                    c >>= 1;
                }
            }
            *slot = c;
        }
        t
    })
}

pub fn crc32(data: &[u8]) -> u32 {
    let table = crc32_table();
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ (b as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ table[idx];
    }
    !crc
}

// ---------------------------------------------------------------------------
// Pure-Rust Bounded RFC 1951 Raw DEFLATE Decompressor
// ---------------------------------------------------------------------------

const MAX_HUFF_BITS: usize = 15;

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CODE_LEN_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bit_count: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn ensure_bits(&mut self, n: u8) -> Result<(), String> {
        while self.bit_count < n {
            if self.pos >= self.data.len() {
                return Err("DEFLATE 压缩流提前截断。".into());
            }
            self.bit_buf |= (self.data[self.pos] as u64) << self.bit_count;
            self.pos += 1;
            self.bit_count += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u8) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure_bits(n)?;
        let mask = (1u64 << n) - 1;
        let val = (self.bit_buf & mask) as u32;
        self.bit_buf >>= n;
        self.bit_count -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let discard = self.bit_count % 8;
        if discard > 0 {
            self.bit_buf >>= discard;
            self.bit_count -= discard;
        }
    }

    fn read_u16_aligned(&mut self) -> Result<u16, String> {
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Ok(lo | (hi << 8))
    }

    fn read_bytes_aligned(&mut self, len: usize, out: &mut Vec<u8>) -> Result<(), String> {
        debug_assert_eq!(self.bit_count % 8, 0);
        let mut remaining = len;
        while remaining > 0 && self.bit_count >= 8 {
            out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
            remaining -= 1;
        }
        if remaining > 0 {
            let end = self
                .pos
                .checked_add(remaining)
                .filter(|&e| e <= self.data.len())
                .ok_or_else(|| "DEFLATE 未压缩块越界。".to_string())?;
            out.extend_from_slice(&self.data[self.pos..end]);
            self.pos = end;
        }
        Ok(())
    }
}

struct CanonicalHuffman {
    max_bits: usize,
    counts: [u16; MAX_HUFF_BITS + 1],
    first_code: [u32; MAX_HUFF_BITS + 1],
    first_symbol: [usize; MAX_HUFF_BITS + 1],
    symbols: Vec<u16>,
}

impl CanonicalHuffman {
    fn from_lengths(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; MAX_HUFF_BITS + 1];
        let mut max_bits = 0usize;
        for &len in lengths {
            let l = len as usize;
            if l > MAX_HUFF_BITS {
                return Err("DEFLATE Huffman 码长超出上限。".into());
            }
            if l > 0 {
                counts[l] = counts[l]
                    .checked_add(1)
                    .ok_or_else(|| "DEFLATE Huffman 符号数溢出。".to_string())?;
                if l > max_bits {
                    max_bits = l;
                }
            }
        }

        // Validate Kraft inequality (reject over-subscribed trees)
        if max_bits > 0 {
            let mut left: i32 = 1;
            for &cnt in &counts[1..=max_bits] {
                left = (left << 1) - (cnt as i32);
                if left < 0 {
                    return Err("DEFLATE Huffman 码表损坏（过定义）。".into());
                }
            }
        }

        let mut first_code = [0u32; MAX_HUFF_BITS + 1];
        let mut first_symbol = [0usize; MAX_HUFF_BITS + 1];
        let mut offsets = [0usize; MAX_HUFF_BITS + 1];
        let mut code = 0u32;
        let mut sym_idx = 0usize;
        for bits in 1..=MAX_HUFF_BITS {
            first_code[bits] = code;
            first_symbol[bits] = sym_idx;
            offsets[bits] = sym_idx;
            code = (code + counts[bits] as u32) << 1;
            sym_idx += counts[bits] as usize;
        }

        let mut symbols = vec![0u16; sym_idx];
        for (sym, &len) in lengths.iter().enumerate() {
            let l = len as usize;
            if l > 0 {
                symbols[offsets[l]] = sym as u16;
                offsets[l] += 1;
            }
        }

        Ok(Self {
            max_bits,
            counts,
            first_code,
            first_symbol,
            symbols,
        })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, String> {
        if self.max_bits == 0 {
            return Err("DEFLATE Huffman 码表为空。".into());
        }
        let mut code = 0u32;
        for len in 1..=self.max_bits {
            code = (code << 1) | reader.read_bits(1)?;
            let cnt = self.counts[len] as u32;
            let base = self.first_code[len];
            if cnt > 0 && code >= base && (code - base) < cnt {
                let idx = self.first_symbol[len] + (code - base) as usize;
                return Ok(self.symbols[idx]);
            }
        }
        Err("DEFLATE 数据流包含无效的 Huffman 编码。".into())
    }
}

fn fixed_huffman_tables() -> (CanonicalHuffman, CanonicalHuffman) {
    let mut lit_lens = [0u8; 288];
    lit_lens[0..=143].fill(8);
    lit_lens[144..=255].fill(9);
    lit_lens[256..=279].fill(7);
    lit_lens[280..=287].fill(8);
    let dist_lens = [5u8; 32];
    (
        CanonicalHuffman::from_lengths(&lit_lens).expect("fixed lit table"),
        CanonicalHuffman::from_lengths(&dist_lens).expect("fixed dist table"),
    )
}

fn decode_huffman_block(
    reader: &mut BitReader<'_>,
    lit_tree: &CanonicalHuffman,
    dist_tree: &CanonicalHuffman,
    out: &mut Vec<u8>,
    max_out: usize,
) -> Result<(), String> {
    loop {
        let sym = lit_tree.decode(reader)?;
        if sym < 256 {
            if out.len() >= max_out {
                return Err("压缩包条目解压体积超出安全上限（疑似 Zip Bomb）。".into());
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else if sym <= 285 {
            let len_idx = (sym - 257) as usize;
            let extra = reader.read_bits(LENGTH_EXTRA[len_idx])? as usize;
            let match_len = LENGTH_BASE[len_idx] as usize + extra;

            let dist_sym = dist_tree.decode(reader)?;
            if dist_sym > 29 {
                return Err("DEFLATE 距离符号超出 RFC 1951 合法范围。".into());
            }
            let dist_idx = dist_sym as usize;
            let dist_extra = reader.read_bits(DIST_EXTRA[dist_idx])? as usize;
            let distance = DIST_BASE[dist_idx] as usize + dist_extra;
            if distance == 0 || distance > out.len() {
                return Err("DEFLATE 回溯距离越界。".into());
            }
            if out.len().saturating_add(match_len) > max_out {
                return Err("压缩包条目解压体积超出安全上限（疑似 Zip Bomb）。".into());
            }
            // Byte-by-byte copy handles overlapping run-length matches (`distance < match_len`)
            for _ in 0..match_len {
                let b = out[out.len() - distance];
                out.push(b);
            }
        } else {
            return Err("DEFLATE 包含保留的非法长度符号。".into());
        }
    }
}

/// Decompress a raw RFC 1951 DEFLATE stream enforcing a strict `max_out` byte ceiling.
pub fn inflate_raw_bounded(input: &[u8], max_out: usize) -> Result<Vec<u8>, String> {
    let mut reader = BitReader::new(input);
    let mut out = Vec::with_capacity(input.len().saturating_mul(2).min(max_out).min(256 * 1024));

    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                // Stored uncompressed block
                reader.align_byte();
                let len = reader.read_u16_aligned()? as usize;
                let nlen = reader.read_u16_aligned()?;
                if (len as u16) != !nlen {
                    return Err("DEFLATE 未压缩块长度校验失败。".into());
                }
                if out.len().saturating_add(len) > max_out {
                    return Err("压缩包条目解压体积超出安全上限（疑似 Zip Bomb）。".into());
                }
                reader.read_bytes_aligned(len, &mut out)?;
            }
            1 => {
                let (lit_tree, dist_tree) = fixed_huffman_tables();
                decode_huffman_block(&mut reader, &lit_tree, &dist_tree, &mut out, max_out)?;
            }
            2 => {
                let hlit = reader.read_bits(5)? as usize + 257;
                let hdist = reader.read_bits(5)? as usize + 1;
                let hclen = reader.read_bits(4)? as usize + 4;
                if hlit > 286 || hdist > 30 {
                    return Err("DEFLATE 动态码表头超出范围。".into());
                }
                let mut cl_lens = [0u8; 19];
                for i in 0..hclen {
                    cl_lens[CODE_LEN_ORDER[i]] = reader.read_bits(3)? as u8;
                }
                let cl_tree = CanonicalHuffman::from_lengths(&cl_lens)?;

                let total_codes = hlit + hdist;
                let mut code_lens = Vec::with_capacity(total_codes);
                while code_lens.len() < total_codes {
                    let sym = cl_tree.decode(&mut reader)?;
                    match sym {
                        0..=15 => code_lens.push(sym as u8),
                        16 => {
                            let prev = *code_lens
                                .last()
                                .ok_or_else(|| "DEFLATE 重复码长缺少前驱值。".to_string())?;
                            let repeat = reader.read_bits(2)? as usize + 3;
                            if code_lens.len() + repeat > total_codes {
                                return Err("DEFLATE 动态码长超出声明总数。".into());
                            }
                            code_lens.resize(code_lens.len() + repeat, prev);
                        }
                        17 => {
                            let repeat = reader.read_bits(3)? as usize + 3;
                            if code_lens.len() + repeat > total_codes {
                                return Err("DEFLATE 零码长游程越界。".into());
                            }
                            code_lens.resize(code_lens.len() + repeat, 0);
                        }
                        18 => {
                            let repeat = reader.read_bits(7)? as usize + 11;
                            if code_lens.len() + repeat > total_codes {
                                return Err("DEFLATE 长零游程越界。".into());
                            }
                            code_lens.resize(code_lens.len() + repeat, 0);
                        }
                        _ => return Err("DEFLATE 码长树包含非法符号。".into()),
                    }
                }
                let lit_tree = CanonicalHuffman::from_lengths(&code_lens[..hlit])?;
                let dist_tree = CanonicalHuffman::from_lengths(&code_lens[hlit..])?;
                decode_huffman_block(&mut reader, &lit_tree, &dist_tree, &mut out, max_out)?;
            }
            _ => return Err("DEFLATE 包含保留的非法块类型 (btype=3)。".into()),
        }
        if bfinal != 0 {
            break;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Bounded ZIP Archive Reader & Repackager
// ---------------------------------------------------------------------------

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, String> {
    let slice = buf
        .get(off..off + 2)
        .ok_or_else(|| "ZIP 文件结构不完整或已截断。".to_string())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, String> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| "ZIP 文件结构不完整或已截断。".to_string())?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Validate a ZIP entry path against directory traversal, drive letters, and control characters.
pub fn validate_zip_entry_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 1024
        || name.bytes().any(|b| b < 0x20 || b == 0x7F)
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.contains('\\')
    {
        return Err(format!("ZIP 包含不安全的条目路径：{name:?}"));
    }
    if name.as_bytes().get(1) == Some(&b':') {
        return Err(format!("ZIP 条目路径不得包含驱动器盘符：{name:?}"));
    }
    for part in name.split('/') {
        if part == ".." {
            return Err(format!("ZIP 条目路径存在目录穿越风险：{name:?}"));
        }
    }
    Ok(())
}

/// Validate raw central-directory filename bytes (including legacy non-UTF-8 OEM/GBK paths)
/// against NUL/control bytes, leading path separators, drive letters, and `..` traversal segments.
fn validate_zip_entry_raw_bytes(raw: &[u8]) -> Result<(), String> {
    if raw.is_empty()
        || raw.len() > 1024
        || raw.iter().any(|&b| b < 0x20 || b == 0x7F)
        || raw[0] == b'/'
        || raw[0] == b'\\'
    {
        return Err("ZIP 包含不安全的原始条目路径字节。".into());
    }
    if raw.get(1) == Some(&b':') {
        return Err("ZIP 原始条目路径不得包含驱动器盘符。".into());
    }
    for seg in raw.split(|&b| b == b'/' || b == b'\\') {
        if seg == b".." {
            return Err("ZIP 原始条目路径存在目录穿越风险。".into());
        }
    }
    Ok(())
}

/// Safely resolve a relative path inside a ZIP archive (e.g. OPF `href` relative to `OEBPS/content.opf`).
pub fn resolve_zip_rel_path(base_file: &str, rel: &str) -> Result<String, String> {
    let rel_clean = rel
        .split('#')
        .next()
        .unwrap_or(rel)
        .split('?')
        .next()
        .unwrap_or(rel)
        .trim();
    if rel_clean.is_empty() || rel_clean.starts_with('/') || rel_clean.contains('\\') {
        return Err(format!("无效的容器内相对路径：{rel:?}"));
    }
    let decoded = percent_decode_zip_href(rel_clean);
    let mut parts: Vec<&str> = match base_file.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => dir.split('/').collect(),
        _ => Vec::new(),
    };
    for seg in decoded.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!("容器内相对路径越界：{rel:?}"));
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    validate_zip_entry_name(&joined)?;
    Ok(joined)
}

fn percent_decode_zip_href(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct ZipEntry {
    pub name: String,
    /// Original central-directory filename bytes preserved verbatim for lossless repacking
    /// (including legacy non-UTF-8 / GBK attachment filenames).
    pub raw_name: Vec<u8>,
    pub method: u16,
    pub flags: u16,
    pub crc32: u32,
    pub uncompressed_size: u32,
    pub compressed_data: Vec<u8>,
}

/// In-memory bounded ZIP archive supporting selective text entry replacement while keeping
/// all untouched binary assets (images, fonts, XML metadata) bit-for-bit intact.
#[derive(Debug, Clone, Default)]
pub struct ZipArchive {
    entries: Vec<ZipEntry>,
    index: HashMap<String, usize>,
}

impl ZipArchive {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse a ZIP container enforcing strict archive size, entry count, total uncompressed size,
    /// compression ratio (Zip Bomb), and path-traversal guards.
    pub fn from_bytes(data: &[u8]) -> Result<Self, String> {
        if data.len() > MAX_ZIP_ARCHIVE_BYTES {
            return Err("容器文档体积超过 16 MB 上限。".into());
        }
        if data.len() < 22 {
            return Err("不是有效的 ZIP / DOCX / EPUB 容器文件。".into());
        }

        // Locate End of Central Directory (EOCD) scanning backwards up to 65557 bytes
        let min_pos = data.len().saturating_sub(22 + 65535);
        let mut eocd_pos = None;
        for pos in (min_pos..=data.len() - 22).rev() {
            if read_u32_le(data, pos)? == SIG_EOCD {
                let comment_len = read_u16_le(data, pos + 20)? as usize;
                if pos + 22 + comment_len == data.len() {
                    eocd_pos = Some(pos);
                    break;
                }
            }
        }
        let eocd = eocd_pos.ok_or_else(|| "ZIP 文件缺少中央目录结束记录（文件损坏或非标准容器）。".to_string())?;

        let disk_num = read_u16_le(data, eocd + 4)?;
        let cd_disk = read_u16_le(data, eocd + 6)?;
        if disk_num != 0 || cd_disk != 0 {
            return Err("不支持分卷压缩的 ZIP 容器文件。".into());
        }
        let total_entries = read_u16_le(data, eocd + 10)? as usize;
        let cd_size = read_u32_le(data, eocd + 12)? as usize;
        let cd_offset = read_u32_le(data, eocd + 16)? as usize;
        if total_entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
            return Err("不支持 ZIP64 超大容器文件。".into());
        }
        if total_entries > MAX_ZIP_ENTRIES {
            return Err(format!(
                "ZIP 容器条目数过多（超过 {MAX_ZIP_ENTRIES} 项安全上限）。"
            ));
        }
        let cd_end = cd_offset
            .checked_add(cd_size)
            .filter(|&end| end <= eocd)
            .ok_or_else(|| "ZIP 中央目录偏移越界。".to_string())?;

        let mut entries = Vec::with_capacity(total_entries);
        let mut index = HashMap::with_capacity(total_entries);
        let mut seen_raw_names = std::collections::HashSet::with_capacity(total_entries);
        let mut total_uncompressed: usize = 0;
        let mut cursor = cd_offset;

        for _ in 0..total_entries {
            if cursor + 46 > cd_end {
                return Err("ZIP 中央目录记录截断。".into());
            }
            if read_u32_le(data, cursor)? != SIG_CENTRAL_DIR {
                return Err("ZIP 中央目录签名无效。".into());
            }
            let flags = read_u16_le(data, cursor + 8)?;
            if (flags & 0x0001) != 0 {
                return Err("不支持受密码加密的 DOCX / EPUB 文档。".into());
            }
            let method = read_u16_le(data, cursor + 10)?;
            let entry_crc = read_u32_le(data, cursor + 16)?;
            let comp_size = read_u32_le(data, cursor + 20)? as usize;
            let uncomp_size = read_u32_le(data, cursor + 24)? as usize;
            let name_len = read_u16_le(data, cursor + 28)? as usize;
            let extra_len = read_u16_le(data, cursor + 30)? as usize;
            let comment_len = read_u16_le(data, cursor + 32)? as usize;
            let local_off = read_u32_le(data, cursor + 42)? as usize;

            let name_start = cursor + 46;
            let name_end = name_start
                .checked_add(name_len)
                .filter(|&e| e <= cd_end)
                .ok_or_else(|| "ZIP 条目文件名长度越界。".to_string())?;
            let raw_name = data[name_start..name_end].to_vec();
            validate_zip_entry_raw_bytes(&raw_name)?;
            let mut name = match String::from_utf8(raw_name.clone()) {
                Ok(utf8) => {
                    validate_zip_entry_name(&utf8)?;
                    utf8
                }
                Err(_) if (flags & FLAG_UTF8) == 0 => {
                    let lossy = String::from_utf8_lossy(&raw_name).into_owned();
                    // Allow legacy non-UTF-8 (e.g. GBK) attachment filenames after raw & logical checks
                    if lossy.is_empty()
                        || lossy.starts_with('/')
                        || lossy.starts_with('\\')
                        || lossy.as_bytes().get(1) == Some(&b':')
                        || lossy.split('/').any(|p| p == "..")
                    {
                        return Err(format!("ZIP 包含不安全的条目路径：{lossy:?}"));
                    }
                    lossy
                }
                Err(_) => {
                    return Err("ZIP 条目文件名不是有效的 UTF-8 编码。".to_string());
                }
            };
            if !seen_raw_names.insert(raw_name.clone()) {
                return Err(format!("ZIP 容器包含重复条目路径：{name}"));
            }
            if index.contains_key(&name) {
                // Two distinct legacy non-UTF-8 filenames mapped to the same U+FFFD lossy string:
                // disambiguate the logical map key while preserving exact `raw_name` bytes on write.
                name = format!("{name}#raw{:08x}", crc32(&raw_name));
            }

            cursor = name_end
                .checked_add(extra_len)
                .and_then(|v| v.checked_add(comment_len))
                .filter(|&e| e <= cd_end)
                .ok_or_else(|| "ZIP 中央目录扩展字段越界。".to_string())?;

            // Zip Bomb guards on declared sizes
            if uncomp_size > MAX_ZIP_ENTRY_UNCOMPRESSED {
                return Err("容器内单个条目体积超过 16 MB 安全上限。".into());
            }
            total_uncompressed = total_uncompressed.saturating_add(uncomp_size);
            if total_uncompressed > MAX_ZIP_TOTAL_UNCOMPRESSED {
                return Err("容器总解压体积超过 48 MB 安全上限（疑似 Zip Bomb）。".into());
            }
            if method != ZIP_METHOD_STORE
                && uncomp_size >= 4096
                && comp_size.saturating_mul(MAX_ZIP_COMPRESSION_RATIO) < uncomp_size
            {
                return Err("容器压缩比异常过高（疑似 Zip Bomb），已拒绝处理。".into());
            }

            // Locate compressed payload via Local File Header
            if local_off + 30 > data.len() || read_u32_le(data, local_off)? != SIG_LOCAL_HEADER {
                return Err(format!("ZIP 本地文件头损坏：{name}"));
            }
            let l_name_len = read_u16_le(data, local_off + 26)? as usize;
            let l_extra_len = read_u16_le(data, local_off + 28)? as usize;
            let data_start = local_off
                .checked_add(30)
                .and_then(|v| v.checked_add(l_name_len))
                .and_then(|v| v.checked_add(l_extra_len))
                .ok_or_else(|| "ZIP 本地数据偏移溢出。".to_string())?;
            let data_end = data_start
                .checked_add(comp_size)
                .filter(|&e| e <= cd_offset)
                .ok_or_else(|| format!("ZIP 条目数据越界：{name}"))?;

            let idx = entries.len();
            if index.insert(name.clone(), idx).is_some() {
                return Err(format!("ZIP 容器包含重复条目路径：{name}"));
            }
            entries.push(ZipEntry {
                name,
                raw_name,
                method,
                flags: flags & !FLAG_DATA_DESCRIPTOR,
                crc32: entry_crc,
                uncompressed_size: uncomp_size as u32,
                compressed_data: data[data_start..data_end].to_vec(),
            });
        }

        Ok(Self { entries, index })
    }

    pub fn entry_names(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.name.as_str()).collect()
    }

    pub fn entry_raw_names(&self) -> Vec<&[u8]> {
        self.entries.iter().map(|e| e.raw_name.as_slice()).collect()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.index.contains_key(name)
    }

    /// Read and verify (including CRC-32 and Zip Bomb ceiling) a single entry by exact path.
    pub fn read_entry(&self, name: &str) -> Result<Vec<u8>, String> {
        let &idx = self
            .index
            .get(name)
            .ok_or_else(|| format!("容器中缺少条目：{name}"))?;
        let entry = &self.entries[idx];
        let raw = match entry.method {
            ZIP_METHOD_STORE => {
                if entry.compressed_data.len() > MAX_ZIP_ENTRY_UNCOMPRESSED {
                    return Err("容器条目体积超出上限。".into());
                }
                entry.compressed_data.clone()
            }
            ZIP_METHOD_DEFLATE => {
                let ratio_cap = if entry.compressed_data.is_empty() {
                    4096
                } else {
                    entry
                        .compressed_data
                        .len()
                        .saturating_mul(MAX_ZIP_COMPRESSION_RATIO)
                        .max(64 * 1024)
                };
                let cap = MAX_ZIP_ENTRY_UNCOMPRESSED.min(ratio_cap);
                inflate_raw_bounded(&entry.compressed_data, cap)?
            }
            other => {
                return Err(format!(
                    "不支持的 ZIP 压缩算法（method={other}）：{name}"
                ));
            }
        };
        if raw.len() as u32 != entry.uncompressed_size {
            return Err(format!("ZIP 条目解压长度校验失败：{name}"));
        }
        if crc32(&raw) != entry.crc32 {
            return Err(format!("ZIP 条目 CRC-32 校验失败：{name}"));
        }
        Ok(raw)
    }

    pub fn read_entry_utf8(&self, name: &str) -> Result<String, String> {
        let bytes = self.read_entry(name)?;
        let s = String::from_utf8(bytes)
            .map_err(|_| format!("容器条目不是有效的 UTF-8 文本：{name}"))?;
        Ok(s.strip_prefix('\u{FEFF}').unwrap_or(&s).to_string())
    }

    /// Replace an existing entry or append a new entry stored uncompressed (method 0).
    pub fn set_entry_stored(&mut self, name: &str, data: Vec<u8>) -> Result<(), String> {
        validate_zip_entry_name(name)?;
        if data.len() > MAX_ZIP_ENTRY_UNCOMPRESSED {
            return Err("写入容器的单条目体积超出 16 MB 上限。".into());
        }
        let entry = ZipEntry {
            name: name.to_string(),
            raw_name: name.as_bytes().to_vec(),
            method: ZIP_METHOD_STORE,
            flags: if name.is_ascii() { 0 } else { FLAG_UTF8 },
            crc32: crc32(&data),
            uncompressed_size: data.len() as u32,
            compressed_data: data,
        };
        if let Some(&idx) = self.index.get(name) {
            self.entries[idx] = entry;
        } else {
            let idx = self.entries.len();
            self.index.insert(name.to_string(), idx);
            self.entries.push(entry);
        }
        Ok(())
    }

    /// Serialize the archive into valid ZIP bytes.
    /// When `epub_mimetype_first == true`, guarantees `"mimetype"` is written first and
    /// uncompressed (`method = 0`, zero extra bytes) per the EPUB OCF specification.
    pub fn to_zip_bytes(&self, epub_mimetype_first: bool) -> Result<Vec<u8>, String> {
        let mut order: Vec<usize> = (0..self.entries.len()).collect();
        if epub_mimetype_first {
            if let Some(&mt_idx) = self.index.get("mimetype") {
                order.retain(|&i| i != mt_idx);
                order.insert(0, mt_idx);
            }
        }

        let mut out = Vec::new();
        let mut cd = Vec::new();

        for idx in order {
            let e = &self.entries[idx];
            // Ensure EPUB mimetype is strictly stored uncompressed even if source archive deflated it
            let (method, flags, payload) = if epub_mimetype_first
                && e.name == "mimetype"
                && e.method != ZIP_METHOD_STORE
            {
                let plain = self.read_entry("mimetype")?;
                (ZIP_METHOD_STORE, 0u16, plain)
            } else {
                (e.method, e.flags, e.compressed_data.clone())
            };

            let name_bytes = if e.raw_name.is_empty() {
                e.name.as_bytes()
            } else {
                e.raw_name.as_slice()
            };
            let local_offset = out.len() as u32;
            let comp_len = payload.len() as u32;
            let uncomp_len = e.uncompressed_size;
            let ver_needed: u16 = if method == ZIP_METHOD_DEFLATE { 20 } else { 10 };

            // Local File Header (30 bytes + filename)
            out.extend_from_slice(&SIG_LOCAL_HEADER.to_le_bytes());
            out.extend_from_slice(&ver_needed.to_le_bytes());
            out.extend_from_slice(&flags.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0u16.to_le_bytes()); // mod date
            out.extend_from_slice(&e.crc32.to_le_bytes());
            out.extend_from_slice(&comp_len.to_le_bytes());
            out.extend_from_slice(&uncomp_len.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&payload);

            // Central Directory Header (46 bytes + filename)
            cd.extend_from_slice(&SIG_CENTRAL_DIR.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes()); // version made by
            cd.extend_from_slice(&ver_needed.to_le_bytes());
            cd.extend_from_slice(&flags.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // mod time
            cd.extend_from_slice(&0u16.to_le_bytes()); // mod date
            cd.extend_from_slice(&e.crc32.to_le_bytes());
            cd.extend_from_slice(&comp_len.to_le_bytes());
            cd.extend_from_slice(&uncomp_len.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
            cd.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            cd.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        let count = self.entries.len() as u16;
        out.extend_from_slice(&cd);

        // End of Central Directory (22 bytes)
        out.extend_from_slice(&SIG_EOCD.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // disk num
        out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len

        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_ieee_standard_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
    }

    #[test]
    fn inflate_handles_stored_fixed_huffman_and_dynamic_huffman_streams() {
        // 1. Stored block (BFINAL=1, BTYPE=00): "Hello"
        let stored = [0x01u8, 0x05, 0x00, 0xFA, 0xFF, b'H', b'e', b'l', b'l', b'o'];
        assert_eq!(inflate_raw_bounded(&stored, 1024).unwrap(), b"Hello");

        // 2. Fixed Huffman (BFINAL=1, BTYPE=01): "Hello, world!" (verified RFC 1951 stream)
        let fixed_hello: &[u8] = &[
            0xF3, 0x48, 0xCD, 0xC9, 0xC9, 0xD7, 0x51, 0x28, 0xCF, 0x2F, 0xCA, 0x49, 0x51, 0x04,
            0x00,
        ];
        assert_eq!(
            inflate_raw_bounded(fixed_hello, 1024).unwrap(),
            b"Hello, world!"
        );

        // 3. Dynamic Huffman (BFINAL=1, BTYPE=10) with LZ77 matches (verified .NET DeflateStream)
        let expected_xml = "<w:document><w:body><w:p><w:r><w:t>Hello Bluefeather Translator! Dynamic Huffman deflate verification paragraph with repeated tokens: Bluefeather Translator, Bluefeather Translator, 1234567890, ABCDEFGHIJKLMNOPQRSTUVWXYZ, abcdefghijklmnopqrstuvwxyz.</w:t></w:r></w:p></w:body></w:document>";
        let dynamic_stream: &[u8] = &[
            0x75, 0x90, 0x4B, 0x4F, 0xC3, 0x30, 0x10, 0x84, 0xFF, 0xCA, 0x72, 0x8F, 0x5A, 0xDE,
            0x8F, 0x28, 0xAA, 0x44, 0x09, 0x90, 0xB6, 0x50, 0x5E, 0xA5, 0x2D, 0xDC, 0x36, 0xC9,
            0xBA, 0x71, 0xEB, 0xD8, 0x66, 0xE3, 0x34, 0x84, 0x5F, 0x4F, 0x5C, 0x2E, 0x5C, 0x7A,
            0xF9, 0x56, 0x9A, 0x91, 0x46, 0x3B, 0x13, 0x35, 0x61, 0x6E, 0xB2, 0xBA, 0x24, 0xED,
            0x06, 0x51, 0x13, 0xA6, 0x26, 0x6F, 0xFD, 0xB5, 0x1E, 0xEC, 0xE1, 0x06, 0x09, 0x29,
            0x65, 0x60, 0xA8, 0x6A, 0x12, 0x84, 0xAE, 0x20, 0x86, 0x19, 0xA3, 0xAE, 0x14, 0x3A,
            0xC3, 0x07, 0x10, 0xB7, 0x1A, 0x4B, 0x99, 0x41, 0x52, 0x0B, 0x51, 0xA2, 0x86, 0x9C,
            0x44, 0xE7, 0x10, 0x6C, 0x89, 0xA5, 0x90, 0x19, 0x3A, 0x69, 0x34, 0x58, 0x64, 0x5C,
            0x31, 0xDA, 0x02, 0x1A, 0xE9, 0x0A, 0x60, 0xB2, 0x5D, 0x12, 0xE5, 0xE0, 0xCC, 0x86,
            0x74, 0x15, 0xEE, 0x09, 0x0F, 0xF6, 0xEA, 0x47, 0xC7, 0x27, 0xA7, 0x67, 0xE7, 0x17,
            0x97, 0x57, 0x87, 0x01, 0x5C, 0x0F, 0x6F, 0xE2, 0xDB, 0xBB, 0xFB, 0x64, 0x34, 0x9E,
            0x3C, 0x3C, 0x4E, 0x9F, 0x9E, 0x5F, 0x5E, 0xDF, 0x66, 0xEF, 0xF3, 0xC5, 0xF2, 0xE3,
            0x33, 0x00, 0x4C, 0xB3, 0xEE, 0x9F, 0x55, 0x21, 0xD7, 0x1B, 0x55, 0x6A, 0x63, 0xBF,
            0xB8, 0x72, 0xF5, 0xB6, 0xF9, 0x6E, 0x7F, 0x7A, 0x51, 0xDF, 0x77, 0xF3, 0xE4, 0x1D,
            0xED, 0x8E, 0x7F, 0xFD, 0xFB, 0xFF, 0x46, 0xF9, 0x05,
        ];
        assert_eq!((dynamic_stream[0] >> 1) & 3, 2, "must be dynamic Huffman block");
        let inflated = inflate_raw_bounded(dynamic_stream, 4096).expect("dynamic Huffman inflate");
        assert_eq!(std::str::from_utf8(&inflated).unwrap(), expected_xml);

        // 4. Full ZIP round-trip with both Deflate and Store entries + CRC-32 verification
        let mut zip = ZipArchive::new();
        zip.entries.push(ZipEntry {
            name: "word/document.xml".into(),
            raw_name: b"word/document.xml".to_vec(),
            method: ZIP_METHOD_DEFLATE,
            flags: 0,
            crc32: crc32(expected_xml.as_bytes()),
            uncompressed_size: expected_xml.len() as u32,
            compressed_data: dynamic_stream.to_vec(),
        });
        zip.index.insert("word/document.xml".into(), 0);
        zip.set_entry_stored("doc.txt", b"Bluefeather ZIP roundtrip!".to_vec())
            .unwrap();
        let bytes = zip.to_zip_bytes(false).unwrap();
        let reopened = ZipArchive::from_bytes(&bytes).unwrap();
        assert_eq!(
            reopened.read_entry_utf8("word/document.xml").unwrap(),
            expected_xml
        );
        assert_eq!(
            reopened.read_entry_utf8("doc.txt").unwrap(),
            "Bluefeather ZIP roundtrip!"
        );
    }

    #[test]
    fn inflate_and_zip_reject_zip_bombs_and_path_traversal() {
        // Path traversal rejected
        assert!(validate_zip_entry_name("../evil.xml").is_err());
        assert!(validate_zip_entry_name("a/../../evil.xml").is_err());
        assert!(validate_zip_entry_name("/etc/passwd").is_err());
        assert!(validate_zip_entry_name("C:evil.txt").is_err());
        assert!(resolve_zip_rel_path("OEBPS/content.opf", "../../escape.xhtml").is_err());
        assert_eq!(
            resolve_zip_rel_path("OEBPS/content.opf", "Text/ch01.xhtml#sec1").unwrap(),
            "OEBPS/Text/ch01.xhtml"
        );

        // Zip Bomb ceiling enforced on inflate (200 bytes stored vs 64-byte cap)
        let mut bomb_block = vec![0x01u8, 200, 0, !200u8, 0xFF];
        bomb_block.resize(5 + 200, b'A');
        let err = inflate_raw_bounded(&bomb_block, 64).unwrap_err();
        assert!(err.contains("Zip Bomb") || err.contains("安全上限"), "{err}");

        // Archive with bogus 1000:1 declared compression ratio rejected on open
        let mut zip = ZipArchive::new();
        zip.set_entry_stored("tiny.xml", b"hi".to_vec()).unwrap();
        let mut raw = zip.to_zip_bytes(false).unwrap();
        // Patch Central Directory method=8 (Deflate) & uncompressed_size=500_000 on 2-byte payload
        let cd_pos = raw
            .windows(4)
            .position(|w| w == SIG_CENTRAL_DIR.to_le_bytes())
            .unwrap();
        raw[cd_pos + 10..cd_pos + 12].copy_from_slice(&ZIP_METHOD_DEFLATE.to_le_bytes());
        raw[cd_pos + 24..cd_pos + 28].copy_from_slice(&500_000u32.to_le_bytes());
        let bomb_err = ZipArchive::from_bytes(&raw).unwrap_err();
        assert!(
            bomb_err.contains("Zip Bomb") || bomb_err.contains("压缩比"),
            "{bomb_err}"
        );
    }

    #[test]
    fn epub_repack_always_places_uncompressed_mimetype_first() {
        let mut zip = ZipArchive::new();
        zip.set_entry_stored("OEBPS/ch1.xhtml", b"<p>Hello</p>".to_vec())
            .unwrap();
        zip.set_entry_stored("mimetype", b"application/epub+zip".to_vec())
            .unwrap();
        let bytes = zip.to_zip_bytes(true).unwrap();
        let reopened = ZipArchive::from_bytes(&bytes).unwrap();
        assert_eq!(reopened.entry_names()[0], "mimetype");
        assert_eq!(
            reopened.read_entry_utf8("mimetype").unwrap(),
            "application/epub+zip"
        );
    }

    #[test]
    fn legacy_non_utf8_gbk_entry_names_roundtrip_losslessly_and_reject_traversal() {
        // GBK bytes for "word/media/文件1.png" (CE C4 BC FE) and "word/media/测试1.png" (B2 E2 CA D4)
        // — both are invalid UTF-8 and collide to the exact same lossy replacement string if unguarded.
        let gbk_img_1: Vec<u8> = b"word/media/\xCE\xC4\xBC\xFE1.png".to_vec();
        let gbk_img_2: Vec<u8> = b"word/media/\xB2\xE2\xCA\xD41.png".to_vec();
        assert!(std::str::from_utf8(&gbk_img_1).is_err());
        assert!(std::str::from_utf8(&gbk_img_2).is_err());

        let mut zip = ZipArchive::new();
        zip.set_entry_stored("word/document.xml", b"<w:document/>".to_vec())
            .unwrap();
        let img1_data = b"\x89PNG_GBK_IMG_1".to_vec();
        let img2_data = b"\x89PNG_GBK_IMG_2".to_vec();
        zip.entries.push(ZipEntry {
            name: String::from_utf8_lossy(&gbk_img_1).into_owned(),
            raw_name: gbk_img_1.clone(),
            method: ZIP_METHOD_STORE,
            flags: 0, // Legacy non-UTF-8 (FLAG_UTF8 = 0)
            crc32: crc32(&img1_data),
            uncompressed_size: img1_data.len() as u32,
            compressed_data: img1_data.clone(),
        });
        zip.entries.push(ZipEntry {
            name: format!("{}#2", String::from_utf8_lossy(&gbk_img_2)),
            raw_name: gbk_img_2.clone(),
            method: ZIP_METHOD_STORE,
            flags: 0,
            crc32: crc32(&img2_data),
            uncompressed_size: img2_data.len() as u32,
            compressed_data: img2_data.clone(),
        });

        let raw_zip = zip.to_zip_bytes(false).unwrap();
        let mut reopened = ZipArchive::from_bytes(&raw_zip).expect("must accept legacy GBK ZIP");
        assert_eq!(reopened.entry_raw_names().len(), 3);
        assert!(reopened.entry_raw_names().contains(&gbk_img_1.as_slice()));
        assert!(reopened.entry_raw_names().contains(&gbk_img_2.as_slice()));

        // Modify XML and repack -> both GBK attachment filenames and payloads stay bit-for-bit intact
        reopened
            .set_entry_stored("word/document.xml", b"<w:document>updated</w:document>".to_vec())
            .unwrap();
        let repacked = reopened.to_zip_bytes(false).unwrap();
        let final_zip = ZipArchive::from_bytes(&repacked).expect("repacked GBK ZIP opens cleanly");
        assert_eq!(
            final_zip.read_entry_utf8("word/document.xml").unwrap(),
            "<w:document>updated</w:document>"
        );
        let raw_names = final_zip.entry_raw_names();
        assert!(raw_names.contains(&gbk_img_1.as_slice()));
        assert!(raw_names.contains(&gbk_img_2.as_slice()));
        // Verify preserved non-UTF-8 flag (bit 11 still 0) and exact payload bytes
        let e1 = final_zip
            .entries
            .iter()
            .find(|e| e.raw_name == gbk_img_1)
            .unwrap();
        assert_eq!(e1.flags & FLAG_UTF8, 0);
        assert_eq!(final_zip.read_entry(&e1.name).unwrap(), img1_data);
        let e2 = final_zip
            .entries
            .iter()
            .find(|e| e.raw_name == gbk_img_2)
            .unwrap();
        assert_eq!(e2.flags & FLAG_UTF8, 0);
        assert_eq!(final_zip.read_entry(&e2.name).unwrap(), img2_data);

        // Security: non-UTF-8 entries with `..` traversal or control chars MUST still be rejected
        assert!(validate_zip_entry_raw_bytes(b"word/../../\xCD\xBC.png").is_err());
        assert!(validate_zip_entry_raw_bytes(b"word/\x07\xCD\xBC.png").is_err());
        assert!(validate_zip_entry_raw_bytes(b"/\xCD\xBC.png").is_err());
        assert!(validate_zip_entry_name("bad\x01name.txt").is_err());
    }
}
