//! Wave 1 Track B integration tests: SAPI5 speech helpers, clipboard DIB grayscale
//! decoding, WinRT native image file decoding, and upgraded overlay action bar geometry.

use bluefeather_translator::platform::clipboard::dib_bytes_to_bgra;
use bluefeather_translator::platform::screenshot::{
    composite_bgra_over_white_to_gray, decode_image_file_bgra, is_supported_image_file,
};
use bluefeather_translator::platform::speech::{
    detect_speech_lang, rate_code_to_sapi, SPEECH_RATES,
};
use bluefeather_translator::platform::theme::MonitorMetrics;
use bluefeather_translator::ui::overlay::{compute_action_bar_layout, ActionBarButton};
use std::fs;
use std::path::Path;
use windows::Win32::Foundation::{POINT, RECT};

// ---------------------------------------------------------------------------
// 1. Speech Language Detection & Rate Mapping (Item #3)
// ---------------------------------------------------------------------------

#[test]
fn speech_detect_lang_handles_zh_ja_ko_en_and_mixed() {
    assert_eq!(detect_speech_lang(""), "en");
    assert_eq!(detect_speech_lang("   12345 !? "), "en");
    assert_eq!(detect_speech_lang("Hello, world! This is a test."), "en");
    assert_eq!(detect_speech_lang("Café résumé naïve"), "en");
    assert_eq!(
        detect_speech_lang("This is an English paragraph mentioning 汉字 once."),
        "en"
    );

    assert_eq!(detect_speech_lang("你好，世界！欢迎使用蓝羽翻译。"), "zh");
    assert_eq!(detect_speech_lang("在 Rust 中调用 Win32 API 接口"), "zh");

    assert_eq!(detect_speech_lang("こんにちは世界"), "ja");
    assert_eq!(detect_speech_lang("日本語の翻訳テスト"), "ja");
    assert_eq!(detect_speech_lang("カタカナ"), "ja");

    assert_eq!(detect_speech_lang("안녕하세요 반갑습니다"), "ko");
    assert_eq!(detect_speech_lang("한국어 테스트 韓國"), "ko");
}

#[test]
fn speech_rate_code_to_sapi_and_table() {
    assert_eq!(rate_code_to_sapi("0.8x"), -2);
    assert_eq!(rate_code_to_sapi("1.0x"), 0);
    assert_eq!(rate_code_to_sapi("1.25x"), 2);
    assert_eq!(rate_code_to_sapi("1.5x"), 4);
    assert_eq!(rate_code_to_sapi(" 1.25X "), 2);
    assert_eq!(rate_code_to_sapi("unknown"), 0);

    assert_eq!(SPEECH_RATES.len(), 4);
    let mapped: Vec<i32> = SPEECH_RATES.iter().map(|(c, _)| rate_code_to_sapi(c)).collect();
    assert_eq!(mapped, vec![-2, 0, 2, 4]);
}

// ---------------------------------------------------------------------------
// 2. Image Extension Validation & WinRT BitmapDecoder (Item #6)
// ---------------------------------------------------------------------------

#[test]
fn supported_image_extensions_are_validated_case_insensitively() {
    for valid in [
        "photo.png",
        "SCREEN.PNG",
        "pic.jpg",
        "pic.JPEG",
        "scan.bmp",
        "clip.webp",
        "C:\\Users\\demo\\a.WebP",
    ] {
        assert!(
            is_supported_image_file(Path::new(valid)),
            "expected supported: {valid}"
        );
    }
    for invalid in [
        "notes.txt",
        "book.pdf",
        "anim.gif",
        "vector.svg",
        "doc.docx",
        "noext",
    ] {
        assert!(
            !is_supported_image_file(Path::new(invalid)),
            "expected unsupported: {invalid}"
        );
    }
}

/// Construct a valid 24-bit uncompressed Windows BMP file from top-down `(r, g, b)` rows.
fn make_24bit_bmp(width: i32, height: i32, rgb_pixels: &[(u8, u8, u8)]) -> Vec<u8> {
    assert_eq!(rgb_pixels.len(), (width * height) as usize);
    let stride = ((width as usize) * 3 + 3) & !3;
    let image_size = stride * (height as usize);
    let file_size = 14 + 40 + image_size;
    let mut out = Vec::with_capacity(file_size);
    // BITMAPFILEHEADER
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER (bottom-up positive height)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(image_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    // Bottom-up BGR rows padded to 4-byte boundary
    for y in (0..height as usize).rev() {
        for x in 0..width as usize {
            let (r, g, b) = rgb_pixels[y * (width as usize) + x];
            out.extend_from_slice(&[b, g, r]);
        }
        let pad = stride - (width as usize) * 3;
        out.extend(std::iter::repeat_n(0u8, pad));
    }
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    let mut crc_buf = Vec::with_capacity(4 + payload.len());
    crc_buf.extend_from_slice(kind);
    crc_buf.extend_from_slice(payload);
    out.extend_from_slice(&crc32_ieee(&crc_buf).to_be_bytes());
}

/// Construct a valid 32-bit RGBA PNG (using uncompressed zlib stored blocks) to test WinRT
/// decoding of PNG files with an alpha channel.
fn make_rgba_png(width: u32, height: u32, rgba: &[(u8, u8, u8, u8)]) -> Vec<u8> {
    assert_eq!(rgba.len(), (width * height) as usize);
    let mut raw = Vec::with_capacity((height * (1 + width * 4)) as usize);
    for y in 0..height as usize {
        raw.push(0); // filter type 0 (None)
        for x in 0..width as usize {
            let (r, g, b, a) = rgba[y * (width as usize) + x];
            raw.extend_from_slice(&[r, g, b, a]);
        }
    }
    assert!(raw.len() <= u16::MAX as usize);
    let len = raw.len() as u16;
    let mut zlib = Vec::with_capacity(raw.len() + 11);
    zlib.extend_from_slice(&[0x78, 0x01]); // zlib header (no compression)
    zlib.push(0x01); // BFINAL=1, BTYPE=00 (stored)
    zlib.extend_from_slice(&len.to_le_bytes());
    zlib.extend_from_slice(&(!len).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::new();
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    png
}

#[test]
fn decode_image_file_bgra_decodes_real_bmp_and_rgba_png_via_winrt() {
    let dir = std::env::temp_dir().join(format!("bf-wave1-img-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);

    // 1. Odd-width 7x5 24-bit color BMP
    let mut bmp_pixels = Vec::with_capacity(7 * 5);
    for y in 0..5 {
        for x in 0..7 {
            let px = match (y, x) {
                (0, 0) => (0, 0, 0),       // pure black -> 0
                (0, 1) => (255, 255, 255), // pure white -> 255
                (0, 2) => (128, 128, 128), // mid gray -> ~128
                (1, _) => (255, 0, 0),     // pure red
                (2, _) => (0, 255, 0),     // pure green
                (3, _) => (0, 0, 255),     // pure blue
                _ => (200, 200, 200),
            };
            bmp_pixels.push(px);
        }
    }
    let bmp_path = dir.join("sample_odd.bmp");
    fs::write(&bmp_path, make_24bit_bmp(7, 5, &bmp_pixels)).unwrap();

    let (bw, bh, bbgra) = decode_image_file_bgra(&bmp_path).expect("WinRT BMP decode failed");
    assert_eq!((bw, bh), (7, 5));
    assert_eq!(bbgra.len(), 35 * 4);
    let bgray = composite_bgra_over_white_to_gray(&bbgra, false);
    assert_eq!(bgray[0], 0);
    assert_eq!(bgray[1], 255);
    assert!((bgray[2] as i32 - 128).abs() <= 2, "mid gray got {}", bgray[2]);
    // Pure green must be brighter than pure red, and pure red brighter than pure blue
    let red_y = bgray[7];
    let green_y = bgray[14];
    let blue_y = bgray[21];
    assert!(
        green_y > red_y && red_y > blue_y,
        "expected green({green_y}) > red({red_y}) > blue({blue_y})"
    );
    assert!((bgray[28] as i32 - 200).abs() <= 2);

    // 2. Real 4x3 32-bit RGBA PNG (verifies alpha-bearing PNG conversion via WinRT)
    let rgba = vec![
        (0, 0, 0, 255),
        (255, 255, 255, 255),
        (64, 64, 64, 255),
        (192, 192, 192, 255),
        (255, 0, 0, 255),
        (0, 255, 0, 255),
        (0, 0, 255, 255),
        (128, 128, 128, 255),
        (240, 240, 240, 255),
        (20, 20, 20, 255),
        (100, 100, 100, 255),
        (255, 255, 255, 255),
    ];
    let png_path = dir.join("sample_rgba.png");
    fs::write(&png_path, make_rgba_png(4, 3, &rgba)).unwrap();

    let (pw, ph, pbgra) = decode_image_file_bgra(&png_path).expect("WinRT PNG decode failed");
    assert_eq!((pw, ph), (4, 3));
    assert_eq!(pbgra.len(), 12 * 4);
    let pgray = composite_bgra_over_white_to_gray(&pbgra, false);
    assert_eq!(pgray[0], 0);
    assert_eq!(pgray[1], 255);
    assert!((pgray[2] as i32 - 64).abs() <= 2);
    assert!((pgray[3] as i32 - 192).abs() <= 2);
    assert!(pgray[5] > pgray[4] && pgray[4] > pgray[6]);

    // 3. Error paths
    let bad_ext = dir.join("not_image.txt");
    fs::write(&bad_ext, b"hello").unwrap();
    assert!(decode_image_file_bgra(&bad_ext).is_err());

    let corrupt = dir.join("corrupt.png");
    fs::write(&corrupt, b"not a real png").unwrap();
    assert!(decode_image_file_bgra(&corrupt).is_err());

    let empty = dir.join("empty.bmp");
    fs::write(&empty, b"").unwrap();
    assert!(decode_image_file_bgra(&empty).is_err());

    assert!(decode_image_file_bgra(&dir.join("missing.png")).is_err());

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 3. Clipboard DIB / DIBV5 Grayscale Conversion (Item #6)
// ---------------------------------------------------------------------------

fn make_dib_header(
    header_size: u32,
    width: i32,
    height: i32,
    bpp: u16,
    compression: u32,
) -> Vec<u8> {
    let mut h = vec![0u8; header_size as usize];
    h[0..4].copy_from_slice(&header_size.to_le_bytes());
    h[4..8].copy_from_slice(&width.to_le_bytes());
    h[8..12].copy_from_slice(&height.to_le_bytes());
    h[12..14].copy_from_slice(&1u16.to_le_bytes());
    h[14..16].copy_from_slice(&bpp.to_le_bytes());
    h[16..20].copy_from_slice(&compression.to_le_bytes());
    h
}

#[test]
fn clipboard_dib_24bit_bottom_up_and_top_down() {
    // 3x2 24-bit bottom-up (row stride = 12 bytes, 3 bytes padding per row)
    let mut dib = make_dib_header(40, 3, 2, 24, 0);
    // Stored bottom row first (y=1): Blue, Green, Red
    dib.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0]);
    // Stored top row second (y=0): Black, White, Gray(100)
    dib.extend_from_slice(&[0, 0, 0, 255, 255, 255, 100, 100, 100, 0, 0, 0]);

    let (w, h, bgra) = dib_bytes_to_bgra(&dib).unwrap();
    assert_eq!((w, h), (3, 2));
    let gray = composite_bgra_over_white_to_gray(&bgra, false);
    // Row 0: Black=0, White=255, Gray(100)=(29+150+77)*100>>8 = 100
    assert_eq!(gray[0], 0);
    assert_eq!(gray[1], 255);
    assert_eq!(gray[2], 100);
    // Row 1: Blue=28, Green=149, Red=76
    assert_eq!(gray[3], 28);
    assert_eq!(gray[4], 149);
    assert_eq!(gray[5], 76);

    // Same buffer with negative height (-2 = top-down): row 0 and row 1 swap!
    let mut dib_td = dib.clone();
    dib_td[8..12].copy_from_slice(&(-2i32).to_le_bytes());
    let (w2, h2, bgra_td) = dib_bytes_to_bgra(&dib_td).unwrap();
    assert_eq!((w2, h2), (3, 2));
    let gray_td = composite_bgra_over_white_to_gray(&bgra_td, false);
    assert_eq!(gray_td, vec![28, 149, 76, 0, 255, 100]);
}

#[test]
fn clipboard_dib_32bit_rgb_and_bitfields_and_v5() {
    // 1. 32-bit BI_RGB (2x1 top-down)
    let mut dib_rgb = make_dib_header(40, 2, -1, 32, 0);
    dib_rgb.extend_from_slice(&[0, 0, 255, 255]); // Red in BGRA -> 76
    dib_rgb.extend_from_slice(&[0, 255, 0, 255]); // Green in BGRA -> 149
    let (w, h, b) = dib_bytes_to_bgra(&dib_rgb).unwrap();
    assert_eq!((w, h), (2, 1));
    assert_eq!(b, vec![0, 0, 255, 255, 0, 255, 0, 255]);
    assert_eq!(composite_bgra_over_white_to_gray(&b, false), vec![76, 149]);

    // 2. 32-bit BI_BITFIELDS with 40-byte BITMAPINFOHEADER + 12-byte RGBA masks
    // (R = low byte 0x000000FF, G = 0x0000FF00, B = 0x00FF0000)
    let mut dib_bf = make_dib_header(40, 2, -1, 32, 3);
    dib_bf.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // R mask
    dib_bf.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // G mask
    dib_bf.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // B mask
    // Pixel 0: R=255, G=0, B=0 -> 0x000000FF
    dib_bf.extend_from_slice(&0x0000_00FFu32.to_le_bytes());
    // Pixel 1: R=0, G=0, B=255 -> 0x00FF0000
    dib_bf.extend_from_slice(&0x00FF_0000u32.to_le_bytes());
    let (w2, h2, b2) = dib_bytes_to_bgra(&dib_bf).unwrap();
    assert_eq!((w2, h2), (2, 1));
    assert_eq!(b2, vec![0, 0, 255, 255, 255, 0, 0, 255]);
    assert_eq!(composite_bgra_over_white_to_gray(&b2, false), vec![76, 28]);

    // 3. 32-bit BITMAPV5HEADER (124 bytes) with BI_BITFIELDS masks inside header at 40..52
    let mut dib_v5 = make_dib_header(124, 2, -1, 32, 3);
    dib_v5[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
    dib_v5[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
    dib_v5[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
    dib_v5[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // A
    dib_v5.extend_from_slice(&[255, 255, 255, 255]); // White -> 255
    dib_v5.extend_from_slice(&[0, 255, 0, 255]); // Green -> 149
    let (w3, h3, b3) = dib_bytes_to_bgra(&dib_v5).unwrap();
    assert_eq!((w3, h3), (2, 1));
    assert_eq!(b3, vec![255, 255, 255, 255, 0, 255, 0, 255]);
    assert_eq!(composite_bgra_over_white_to_gray(&b3, false), vec![255, 149]);
}

#[test]
fn clipboard_dib_enforces_bounds_and_rejects_malformed() {
    // Too small
    assert!(dib_bytes_to_bgra(&[0u8; 20]).is_err());

    // Width > 8192
    let big_w = make_dib_header(40, 8193, 1, 32, 0);
    assert!(dib_bytes_to_bgra(&big_w).is_err());

    // Height > 8192 (both positive and negative)
    let big_h = make_dib_header(40, 1, 8193, 32, 0);
    assert!(dib_bytes_to_bgra(&big_h).is_err());
    let big_neg_h = make_dib_header(40, 1, -8193, 32, 0);
    assert!(dib_bytes_to_bgra(&big_neg_h).is_err());

    // Zero dimensions
    let zero_w = make_dib_header(40, 0, 10, 32, 0);
    assert!(dib_bytes_to_bgra(&zero_w).is_err());

    // Truncated pixel data
    let mut trunc = make_dib_header(40, 4, 4, 32, 0);
    trunc.extend_from_slice(&[0u8; 16]); // needs 64 bytes
    assert!(dib_bytes_to_bgra(&trunc).is_err());

    // Malformed BI_BITFIELDS header size between 40 and 52
    let mut bad_bf = make_dib_header(44, 1, -1, 32, 3);
    bad_bf.extend_from_slice(&[0xFFu8; 32]);
    assert!(dib_bytes_to_bgra(&bad_bf).is_err());
}

// ---------------------------------------------------------------------------
// 4. Overlay Floating Action Bar Layout & Hit-Testing (Item #2)
// ---------------------------------------------------------------------------

#[test]
fn overlay_action_bar_layout_clamps_and_hit_tests_cleanly() {
    let mon = MonitorMetrics {
        bounds: RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
        work: RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        },
        dpi: 96,
    };

    // Normal centered selection -> action bar sits directly below selection
    let sel = RECT {
        left: 400,
        top: 200,
        right: 900,
        bottom: 500,
    };
    let lay = compute_action_bar_layout(sel, &mon);
    assert!(lay.bar.top >= sel.bottom);
    assert!(lay.bar.left >= mon.bounds.left && lay.bar.right <= mon.bounds.right);
    assert!(lay.bar.bottom <= mon.bounds.bottom);
    assert_eq!(
        lay.hit_test(POINT {
            x: (lay.translate_btn.left + lay.translate_btn.right) / 2,
            y: (lay.translate_btn.top + lay.translate_btn.bottom) / 2,
        }),
        Some(ActionBarButton::Translate)
    );
    assert_eq!(
        lay.hit_test(POINT {
            x: (lay.ocr_only_btn.left + lay.ocr_only_btn.right) / 2,
            y: (lay.ocr_only_btn.top + lay.ocr_only_btn.bottom) / 2,
        }),
        Some(ActionBarButton::OcrOnly)
    );
    assert_eq!(
        lay.hit_test(POINT {
            x: (lay.cancel_btn.left + lay.cancel_btn.right) / 2,
            y: (lay.cancel_btn.top + lay.cancel_btn.bottom) / 2,
        }),
        Some(ActionBarButton::Cancel)
    );
    assert_eq!(lay.hit_test(POINT { x: 10, y: 10 }), None);

    // Near bottom edge -> flips cleanly above selection
    let bottom_sel = RECT {
        left: 400,
        top: 900,
        right: 900,
        bottom: 1070,
    };
    let lay_up = compute_action_bar_layout(bottom_sel, &mon);
    assert!(lay_up.bar.bottom <= bottom_sel.top);
    assert!(lay_up.bar.top >= mon.bounds.top);

    // Full-screen selection on HiDPI secondary monitor with negative X coordinates
    let sec_mon = MonitorMetrics {
        bounds: RECT {
            left: -2560,
            top: 0,
            right: 0,
            bottom: 1440,
        },
        work: RECT {
            left: -2560,
            top: 0,
            right: 0,
            bottom: 1400,
        },
        dpi: 144,
    };
    let lay_full = compute_action_bar_layout(sec_mon.bounds, &sec_mon);
    assert!(lay_full.bar.left >= sec_mon.bounds.left);
    assert!(lay_full.bar.right <= sec_mon.bounds.right);
    assert!(lay_full.bar.top >= sec_mon.bounds.top);
    assert!(lay_full.bar.bottom <= sec_mon.bounds.bottom);
}
