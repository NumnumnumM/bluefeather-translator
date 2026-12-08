//! High-speed multi-monitor GDI screen capture, 8-bit grayscale BMP encoding
//! (4× smaller stdin payload for Tesseract), and Tesseract OCR runner.

use crate::core::languages::is_han;
use crate::platform::theme::all_monitors;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS,
    HGDIOBJ, SRCCOPY,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_PIXELS: i64 = 24_000_000;
const MAX_SNAPSHOT_PIXELS: i64 = 48_000_000;
const OCR_TIMEOUT: Duration = Duration::from_secs(30);

pub struct MonitorSnapshot {
    pub bounds: RECT,
    pub width: i32,
    pub height: i32,
    /// Top-down 8-bit grayscale luminance pixels (4× less RAM than 32-bit BGRA!).
    pub gray: Vec<u8>,
}

/// Capture a screen rectangle directly into compact 8-bit grayscale bytes.
pub fn capture_region_gray(bounds: RECT) -> Result<(i32, i32, Vec<u8>), String> {
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width < 1 || height < 1 || (width as i64) * (height as i64) > MAX_PIXELS {
        return Err("截图范围过大，请分区域框选。".into());
    }
    let pixel_count = (width as usize) * (height as usize);
    let mut gray = vec![0u8; pixel_count];

    unsafe {
        let src_dc = GetDC(HWND::default());
        if src_dc.0.is_null() {
            return Err("无法访问屏幕进行截图。".into());
        }
        let mem_dc = CreateCompatibleDC(src_dc);
        if mem_dc.0.is_null() {
            let _ = ReleaseDC(HWND::default(), src_dc);
            return Err("无法创建截图缓冲区。".into());
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: (pixel_count * 4) as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        let res: Result<(), String> = match dib {
            Ok(hbmp) if !bits.is_null() => {
                let prev = SelectObject(mem_dc, HGDIOBJ(hbmp.0));
                let ok = BitBlt(
                    mem_dc,
                    0,
                    0,
                    width,
                    height,
                    src_dc,
                    bounds.left,
                    bounds.top,
                    SRCCOPY | CAPTUREBLT,
                )
                .is_ok();
                let _ = GdiFlush();
                let copy_res = if ok {
                    let bgra = std::slice::from_raw_parts(bits as *const u8, pixel_count * 4);
                    // Fast integer BT.601 luma conversion: (29*B + 150*G + 77*R) >> 8
                    for (dst, px) in gray.iter_mut().zip(bgra.chunks_exact(4)) {
                        let y = (29u32 * px[0] as u32
                            + 150u32 * px[1] as u32
                            + 77u32 * px[2] as u32)
                            >> 8;
                        *dst = y as u8;
                    }
                    Ok(())
                } else {
                    Err("无法捕获所选屏幕区域。".into())
                };
                let _ = SelectObject(mem_dc, prev);
                let _ = DeleteObject(HGDIOBJ(hbmp.0));
                copy_res
            }
            _ => Err("无法分配截图位图。".into()),
        };
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), src_dc);
        res?;
    }
    Ok((width, height, gray))
}

/// Snapshot all monitors into compact grayscale before showing the dim selection overlay.
pub fn snapshot_all_monitors() -> Vec<MonitorSnapshot> {
    let monitors = all_monitors();
    let total_pixels: i64 = monitors
        .iter()
        .map(|m| ((m.bounds.right - m.bounds.left) as i64) * ((m.bounds.bottom - m.bounds.top) as i64))
        .sum();
    if total_pixels > MAX_SNAPSHOT_PIXELS {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(monitors.len());
    for mon in monitors {
        if let Ok((w, h, gray)) = capture_region_gray(mon.bounds) {
            out.push(MonitorSnapshot {
                bounds: mon.bounds,
                width: w,
                height: h,
                gray,
            });
        } else {
            return Vec::new();
        }
    }
    out
}

pub fn crop_snapshots_gray(
    snapshots: &[MonitorSnapshot],
    bounds: RECT,
) -> Result<(i32, i32, Vec<u8>), String> {
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width < 1 || height < 1 || (width as i64) * (height as i64) > MAX_PIXELS {
        return Err("截图范围过大，请分区域框选。".into());
    }
    let mut pixels = vec![255u8; (width as usize) * (height as usize)];
    for snap in snapshots {
        let left = snap.bounds.left.max(bounds.left);
        let top = snap.bounds.top.max(bounds.top);
        let right = snap.bounds.right.min(bounds.right);
        let bottom = snap.bounds.bottom.min(bounds.bottom);
        if left >= right || top >= bottom {
            continue;
        }
        let row_len = (right - left) as usize;
        for row in top..bottom {
            let src_off = ((row - snap.bounds.top) * snap.width + (left - snap.bounds.left)) as usize;
            let dst_off = ((row - bounds.top) * width + (left - bounds.left)) as usize;
            pixels[dst_off..dst_off + row_len].copy_from_slice(&snap.gray[src_off..src_off + row_len]);
        }
    }
    Ok((width, height, pixels))
}

/// Encode top-down 8-bit grayscale pixels as a standard 256-color grayscale BMP
/// (4× smaller than 32-bit BGRA, natively ingested by Tesseract / Leptonica).
pub fn encode_grayscale_bmp(width: i32, height: i32, gray: &[u8]) -> Vec<u8> {
    let stride = ((width as usize) + 3) & !3;
    let image_size = stride * (height as usize);
    let palette_size = 256 * 4;
    let pixel_offset = 14 + 40 + palette_size;
    let file_size = pixel_offset + image_size;

    let mut out = Vec::with_capacity(file_size);
    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixel_offset as u32).to_le_bytes());
    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&(-height).to_le_bytes()); // top-down
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes()); // 8-bit indexed grayscale
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(image_size as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&256u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    // 256-entry RGBQUAD grayscale palette
    for i in 0..256u32 {
        let v = i as u8;
        out.extend_from_slice(&[v, v, v, 0]);
    }
    // Rows padded to 4-byte boundary
    let pad = stride - (width as usize);
    for row in gray.chunks_exact(width as usize) {
        out.extend_from_slice(row);
        for _ in 0..pad {
            out.push(0);
        }
    }
    out
}

pub fn check_tesseract_available(app_dir: &Path) -> Result<(), String> {
    let ocr_dir = app_dir.join("ocr");
    let exe = ocr_dir.join("tesseract.exe");
    let eng = ocr_dir.join("tessdata").join("eng.traineddata");
    let chi = ocr_dir.join("tessdata").join("chi_sim.traineddata");
    if !exe.is_file() || !eng.is_file() || !chi.is_file() {
        return Err("截图识别组件缺失。请确认安装目录中的 ocr 文件夹完整。".into());
    }
    Ok(())
}

/// Run bundled Tesseract OCR (`eng+chi_sim`) on a grayscale BMP with timeout & CJK cleanup.
pub fn run_tesseract_ocr(
    app_dir: &Path,
    bmp_bytes: &[u8],
    layout: &str,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    check_tesseract_available(app_dir)?;
    let ocr_dir = app_dir.join("ocr");
    let exe = ocr_dir.join("tesseract.exe");
    let psm = match layout {
        "block" => "6",
        "sparse" => "11",
        _ => "3",
    };

    let mut child = Command::new(&exe)
        .current_dir(&ocr_dir)
        .args([
            "stdin",
            "stdout",
            "--tessdata-dir",
            "tessdata",
            "-l",
            "eng+chi_sim",
            "--psm",
            psm,
            "--dpi",
            "144",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|_| "无法启动截图识别。请确认安装目录中的 ocr 文件夹完整。".to_string())?;

    if let Some(mut stdin) = child.stdin.take() {
        let payload = bmp_bytes.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&payload);
        });
    }

    let mut stdout_pipe = child.stdout.take();
    let reader_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut out) = stdout_pipe {
            let _ = out.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + OCR_TIMEOUT;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("已取消截图识别。".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let raw = reader_handle.join().unwrap_or_default();
                if !status.success() {
                    return Err("截图识别失败。请缩小框选范围，或确认 ocr 文件夹完整。".into());
                }
                let text = String::from_utf8_lossy(&raw)
                    .replace("\r\n", "\n")
                    .trim()
                    .to_string();
                if text.is_empty() {
                    return Err("未识别到文字，请重新框选清晰的文字区域。".into());
                }
                return Ok(strip_cjk_ocr_spaces(&text));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("截图识别超时，请缩小框选范围后重试。".into());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                return Err("截图识别异常中断。".into());
            }
        }
    }
}

/// Check whether Windows 10/11 native WinRT `Windows.Media.Ocr` is available on this system.
pub fn winrt_ocr_available() -> bool {
    use windows::Media::Ocr::OcrEngine;
    if OcrEngine::TryCreateFromUserProfileLanguages().is_ok() {
        return true;
    }
    OcrEngine::AvailableRecognizerLanguages()
        .map(|langs| langs.Size().unwrap_or(0) > 0)
        .unwrap_or(false)
}

/// Run Windows 10/11 native WinRT `Windows.Media.Ocr` directly on an 8-bit grayscale buffer
/// (zero temp files, zero subprocess spawn, native multilingual pack support).
pub fn run_winrt_ocr(
    width: i32,
    height: i32,
    gray: &[u8],
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::DataWriter;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    if width <= 0 || height <= 0 || gray.len() < (width as usize) * (height as usize) {
        return Err("无效的截图区域。".into());
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("已取消截图识别。".into());
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let need_uninit = hr.is_ok();
    let res = (|| -> Result<String, String> {
        let engine = OcrEngine::TryCreateFromUserProfileLanguages()
            .or_else(|_| {
                let langs = OcrEngine::AvailableRecognizerLanguages()
                    .map_err(|e| format!("无法枚举系统 OCR 语言：{e}"))?;
                let count = langs.Size().unwrap_or(0);
                if count == 0 {
                    return Err("系统未安装 Windows OCR 语言包。".into());
                }
                let first = langs
                    .GetAt(0)
                    .map_err(|e| format!("无法获取系统 OCR 语言：{e}"))?;
                OcrEngine::TryCreateFromLanguage(&first)
                    .map_err(|e| format!("无法初始化系统 OCR 引擎：{e}"))
            })
            .map_err(|e| format!("Windows 原生 OCR 不可用：{e}"))?;

        let writer = DataWriter::new().map_err(|e| format!("无法创建图像缓冲：{e}"))?;
        writer
            .WriteBytes(&gray[..(width as usize) * (height as usize)])
            .map_err(|e| format!("写入图像像素失败：{e}"))?;
        let ibuf = writer
            .DetachBuffer()
            .map_err(|e| format!("构建图像缓冲失败：{e}"))?;
        let bitmap =
            SoftwareBitmap::CreateCopyFromBuffer(&ibuf, BitmapPixelFormat::Gray8, width, height)
                .map_err(|e| format!("创建 WinRT 位图失败：{e}"))?;

        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("已取消截图识别。".into());
        }
        let op = engine
            .RecognizeAsync(&bitmap)
            .map_err(|e| format!("启动系统 OCR 失败：{e}"))?;
        let ocr_res = op.get().map_err(|e| format!("系统 OCR 识别失败：{e}"))?;
        let lines = ocr_res
            .Lines()
            .map_err(|e| format!("读取 OCR 文本行失败：{e}"))?;
        let n = lines.Size().unwrap_or(0);
        let mut out_lines = Vec::with_capacity(n as usize);
        for i in 0..n {
            if let Ok(line) = lines.GetAt(i) {
                if let Ok(t) = line.Text() {
                    let s = t.to_string();
                    if !s.trim().is_empty() {
                        out_lines.push(s);
                    }
                }
            }
        }
        let joined = out_lines.join("\n").trim().to_string();
        if joined.is_empty() {
            return Err("未识别到文字，请重新框选清晰的文字区域。".into());
        }
        Ok(strip_cjk_ocr_spaces(&joined))
    })();

    if need_uninit {
        unsafe {
            CoUninitialize();
        }
    }
    res
}

/// Unified dual-engine OCR dispatcher:
/// - `"winrt"`: Windows 10/11 native `Windows.Media.Ocr`
/// - `"tesseract"`: bundled Tesseract 5.5.4 (`eng+chi_sim`)
/// - `"auto"` (default): WinRT OCR first, automatic fallback to bundled Tesseract.
pub fn run_ocr_with_engine(
    app_dir: &Path,
    width: i32,
    height: i32,
    gray: &[u8],
    engine_pref: &str,
    layout: &str,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    match engine_pref {
        "winrt" => run_winrt_ocr(width, height, gray, cancel),
        "tesseract" => {
            let bmp = encode_grayscale_bmp(width, height, gray);
            run_tesseract_ocr(app_dir, &bmp, layout, cancel)
        }
        _ => match run_winrt_ocr(width, height, gray, cancel) {
            Ok(text) => Ok(text),
            Err(winrt_err) => {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err("已取消截图识别。".into());
                }
                if check_tesseract_available(app_dir).is_ok() {
                    let bmp = encode_grayscale_bmp(width, height, gray);
                    run_tesseract_ocr(app_dir, &bmp, layout, cancel)
                } else {
                    Err(winrt_err)
                }
            }
        },
    }
}

fn is_cjk_or_punct(c: char) -> bool {
    is_han(c) || "，。！？；：、（）《》‘’“”【】".contains(c)
}

/// Remove spurious ASCII spaces Tesseract inserts between adjacent Chinese characters.
pub fn strip_cjk_ocr_spaces(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if (chars[i] == ' ' || chars[i] == '\t') && i > 0 && is_cjk_or_punct(chars[i - 1]) {
            let mut j = i;
            while j < chars.len() && (chars[j] == ' ' || chars[j] == '\t') {
                j += 1;
            }
            if j < chars.len() && is_cjk_or_punct(chars[j]) {
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}
