//! High-speed multi-monitor GDI screen capture, 8-bit grayscale BMP encoding
//! (4× smaller stdin payload for Tesseract), and Tesseract OCR runner.

use crate::core::languages::is_han;
use crate::platform::theme::{all_monitors, monitor_at};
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
const MAX_IMAGE_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_IMAGE_DIM: i32 = 8192;
const OCR_TIMEOUT: Duration = Duration::from_secs(30);

pub struct MonitorSnapshot {
    pub bounds: RECT,
    pub width: i32,
    pub height: i32,
    /// Top-down 8-bit grayscale luminance pixels (4× less RAM than 32-bit BGRA!).
    pub gray: Vec<u8>,
    /// Optional top-down 32-bit BGRA pixels (populated by `snapshot_all_monitors_bgra`).
    pub bgra: Vec<u8>,
}

/// Alias for [`MonitorSnapshot`] holding full-color BGRA monitor pixels from a single-pass capture.
pub type MonitorSnapshotBgra = MonitorSnapshot;

#[inline]
fn bgra_pixel_to_gray(b: u8, g: u8, r: u8) -> u8 {
    // Fast integer BT.601 luma conversion: (29*B + 150*G + 77*R) >> 8
    ((29u32 * b as u32 + 150u32 * g as u32 + 77u32 * r as u32) >> 8) as u8
}

/// Composite 32-bit BGRA pixels over an opaque white `(255, 255, 255)` backdrop and convert
/// to 8-bit BT.601 grayscale so dark text on transparent PNG/WebP images stays crisp for OCR.
pub fn composite_bgra_over_white_to_gray(bgra: &[u8], premultiplied: bool) -> Vec<u8> {
    let pixel_count = bgra.len() / 4;
    let mut gray = Vec::with_capacity(pixel_count);
    for px in bgra.as_chunks::<4>().0 {
        let a = px[3];
        let (b, g, r) = if a == 255 {
            (px[0], px[1], px[2])
        } else if a == 0 {
            (255, 255, 255)
        } else if premultiplied {
            let inv_a = 255u8 - a;
            (
                px[0].saturating_add(inv_a),
                px[1].saturating_add(inv_a),
                px[2].saturating_add(inv_a),
            )
        } else {
            let a32 = a as u32;
            let inv_a = 255u32 - a32;
            (
                ((px[0] as u32 * a32 + 255 * inv_a + 127) / 255) as u8,
                ((px[1] as u32 * a32 + 255 * inv_a + 127) / 255) as u8,
                ((px[2] as u32 * a32 + 255 * inv_a + 127) / 255) as u8,
            )
        };
        gray.push(bgra_pixel_to_gray(b, g, r));
    }
    gray
}

/// Capture a screen rectangle into 8-bit grayscale and/or top-down 32-bit BGRA in a single `BitBlt`.
fn capture_region_internal(
    bounds: RECT,
    keep_gray: bool,
    keep_bgra: bool,
) -> Result<(i32, i32, Vec<u8>, Vec<u8>), String> {
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width < 1 || height < 1 || (width as i64) * (height as i64) > MAX_PIXELS {
        return Err("截图范围过大，请分区域框选。".into());
    }
    let pixel_count = (width as usize) * (height as usize);
    let mut gray = if keep_gray {
        vec![0u8; pixel_count]
    } else {
        Vec::new()
    };
    let mut bgra_out = if keep_bgra {
        vec![0u8; pixel_count * 4]
    } else {
        Vec::new()
    };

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
                    if keep_bgra {
                        bgra_out.copy_from_slice(bgra);
                    }
                    if keep_gray {
                        for (dst, px) in gray.iter_mut().zip(bgra.as_chunks::<4>().0) {
                            *dst = bgra_pixel_to_gray(px[0], px[1], px[2]);
                        }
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
    Ok((width, height, gray, bgra_out))
}

/// Capture a screen rectangle directly into compact 8-bit grayscale bytes.
pub fn capture_region_gray(bounds: RECT) -> Result<(i32, i32, Vec<u8>), String> {
    let (w, h, gray, _) = capture_region_internal(bounds, true, false)?;
    Ok((w, h, gray))
}

/// Capture a screen rectangle directly into top-down 32-bit BGRA bytes.
pub fn capture_region_bgra(bounds: RECT) -> Result<(i32, i32, Vec<u8>), String> {
    let (w, h, _, bgra) = capture_region_internal(bounds, false, true)?;
    Ok((w, h, bgra))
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
        if let Ok((w, h, gray, _)) = capture_region_internal(mon.bounds, true, false) {
            out.push(MonitorSnapshot {
                bounds: mon.bounds,
                width: w,
                height: h,
                gray,
                bgra: Vec::new(),
            });
        } else {
            return Vec::new();
        }
    }
    out
}

/// Snapshot all monitors into full-color 32-bit BGRA in a single `BitBlt` pass
/// (shared between the frozen screenshot overlay and on-demand OCR cropping).
pub fn snapshot_all_monitors_bgra() -> Vec<MonitorSnapshotBgra> {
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
        if let Ok((w, h, gray, bgra)) = capture_region_internal(mon.bounds, false, true) {
            out.push(MonitorSnapshot {
                bounds: mon.bounds,
                width: w,
                height: h,
                gray,
                bgra,
            });
        } else {
            return Vec::new();
        }
    }
    out
}

fn crop_snapshots_impl(
    snapshots: &[MonitorSnapshot],
    bounds: RECT,
    prefer_bgra: bool,
) -> Result<(i32, i32, Vec<u8>), String> {
    if snapshots.is_empty() {
        return Err("屏幕快照为空，将改用实时截取。".into());
    }
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width < 1 || height < 1 || (width as i64) * (height as i64) > MAX_PIXELS {
        return Err("截图范围过大，请分区域框选。".into());
    }
    let mut pixels = vec![255u8; (width as usize) * (height as usize)];
    let mut copied_pixels: usize = 0;

    for snap in snapshots {
        if snap.width <= 0 || snap.height <= 0 {
            continue;
        }
        let snap_px = (snap.width as usize).saturating_mul(snap.height as usize);
        let has_gray = snap.gray.len() >= snap_px;
        let has_bgra = snap.bgra.len() >= snap_px.saturating_mul(4);
        if !has_gray && !has_bgra {
            continue;
        }

        let left = snap.bounds.left.max(bounds.left);
        let top = snap.bounds.top.max(bounds.top);
        let right = snap.bounds.right.min(bounds.right);
        let bottom = snap.bounds.bottom.min(bounds.bottom);
        if left >= right || top >= bottom {
            continue;
        }
        let row_len = (right - left) as usize;
        let use_bgra = if prefer_bgra { has_bgra } else { !has_gray };

        for row in top..bottom {
            let src_px_off =
                ((row - snap.bounds.top) * snap.width + (left - snap.bounds.left)) as usize;
            let dst_off = ((row - bounds.top) * width + (left - bounds.left)) as usize;
            if use_bgra {
                let src_bytes = &snap.bgra[src_px_off * 4..(src_px_off + row_len) * 4];
                for (dst, px) in pixels[dst_off..dst_off + row_len]
                    .iter_mut()
                    .zip(src_bytes.as_chunks::<4>().0)
                {
                    *dst = bgra_pixel_to_gray(px[0], px[1], px[2]);
                }
            } else {
                pixels[dst_off..dst_off + row_len]
                    .copy_from_slice(&snap.gray[src_px_off..src_px_off + row_len]);
            }
            copied_pixels += row_len;
        }
    }

    if copied_pixels == 0 {
        return Err("框选区域未与屏幕快照重叠，将改用实时截取。".into());
    }
    Ok((width, height, pixels))
}

/// Crop `bounds` from pre-captured monitor snapshots into 8-bit grayscale.
///
/// Returns `Err` when `snapshots` is empty or zero monitor pixels intersect `bounds`
/// so callers fall back to live `capture_region_gray(bounds)` instead of OCRing blank white.
pub fn crop_snapshots_gray(
    snapshots: &[MonitorSnapshot],
    bounds: RECT,
) -> Result<(i32, i32, Vec<u8>), String> {
    crop_snapshots_impl(snapshots, bounds, false)
}

/// Crop `bounds` from single-pass 32-bit BGRA monitor snapshots directly into 8-bit grayscale
/// on demand (only converting the cropped selection pixels to luma).
pub fn crop_snapshots_bgra_to_gray(
    snapshots: &[MonitorSnapshotBgra],
    bounds: RECT,
) -> Result<(i32, i32, Vec<u8>), String> {
    crop_snapshots_impl(snapshots, bounds, true)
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
        out.resize(out.len() + pad, 0);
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

/// Clamp an OCR DPI hint into the safe range accepted by Tesseract (`70..=600`, default `96`).
pub fn sanitize_ocr_dpi(dpi: u32) -> u32 {
    if dpi == 0 {
        96
    } else {
        dpi.clamp(70, 600)
    }
}

/// Query the real effective monitor DPI at the center of `bounds` for accurate Tesseract OCR.
pub fn effective_dpi_for_rect(bounds: RECT) -> u32 {
    let cx = ((bounds.left as i64 + bounds.right as i64) / 2) as i32;
    let cy = ((bounds.top as i64 + bounds.bottom as i64) / 2) as i32;
    sanitize_ocr_dpi(monitor_at(cx, cy).dpi)
}

/// Run bundled Tesseract OCR (`eng+chi_sim`) on a grayscale BMP using the primary monitor's DPI.
pub fn run_tesseract_ocr(
    app_dir: &Path,
    bmp_bytes: &[u8],
    layout: &str,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    let dpi = sanitize_ocr_dpi(monitor_at(0, 0).dpi);
    run_tesseract_ocr_with_dpi(app_dir, bmp_bytes, layout, dpi, cancel)
}

/// Run bundled Tesseract OCR (`eng+chi_sim`) on a grayscale BMP with an explicit monitor DPI.
pub fn run_tesseract_ocr_with_dpi(
    app_dir: &Path,
    bmp_bytes: &[u8],
    layout: &str,
    dpi: u32,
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
    let dpi_str = sanitize_ocr_dpi(dpi).to_string();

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
            dpi_str.as_str(),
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

/// Unified dual-engine OCR dispatcher using the primary monitor's DPI for Tesseract.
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
    let dpi = sanitize_ocr_dpi(monitor_at(0, 0).dpi);
    run_ocr_with_engine_and_dpi(app_dir, width, height, gray, engine_pref, layout, dpi, cancel)
}

/// Unified dual-engine OCR dispatcher with an explicit monitor DPI hint for Tesseract.
#[allow(clippy::too_many_arguments)]
pub fn run_ocr_with_engine_and_dpi(
    app_dir: &Path,
    width: i32,
    height: i32,
    gray: &[u8],
    engine_pref: &str,
    layout: &str,
    dpi: u32,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    match engine_pref {
        "winrt" => run_winrt_ocr(width, height, gray, cancel),
        "tesseract" => {
            let bmp = encode_grayscale_bmp(width, height, gray);
            run_tesseract_ocr_with_dpi(app_dir, &bmp, layout, dpi, cancel)
        }
        _ => match run_winrt_ocr(width, height, gray, cancel) {
            Ok(text) => Ok(text),
            Err(winrt_err) => {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err("已取消截图识别。".into());
                }
                if check_tesseract_available(app_dir).is_ok() {
                    let bmp = encode_grayscale_bmp(width, height, gray);
                    run_tesseract_ocr_with_dpi(app_dir, &bmp, layout, dpi, cancel)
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

// ---------------------------------------------------------------------------
// Native WinRT Image File Decoder -> 8-bit Grayscale (Item #6)
// ---------------------------------------------------------------------------

/// Return `true` if `path` has a supported raster image extension
/// (`.png`, `.jpg`, `.jpeg`, `.bmp`, `.webp`, case-insensitive).
pub fn is_supported_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "bmp" | "webp"
            )
        })
}

/// Decode in-memory raster image bytes (PNG / JPG / BMP / WebP) via Windows WinRT
/// `BitmapDecoder` into compact top-down 8-bit grayscale `(width, height, gray_u8)`.
pub fn decode_image_bytes_gray(bytes: &[u8]) -> Result<(i32, i32, Vec<u8>), String> {
    use windows::Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapPixelFormat, SoftwareBitmap,
    };
    use windows::Storage::Streams::{Buffer, DataReader, DataWriter, InMemoryRandomAccessStream};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    if bytes.is_empty() {
        return Err("图片数据为空。".into());
    }
    if (bytes.len() as u64) > MAX_IMAGE_FILE_BYTES {
        return Err("图片文件过大（最大支持 20 MB）。".into());
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let need_uninit = hr.is_ok();

    let res = (|| -> Result<(i32, i32, Vec<u8>), String> {
        let stream = InMemoryRandomAccessStream::new()
            .map_err(|e| format!("无法创建图像内存流：{e}"))?;
        let writer = DataWriter::CreateDataWriter(&stream)
            .map_err(|e| format!("无法创建图像流写入器：{e}"))?;
        writer
            .WriteBytes(bytes)
            .map_err(|e| format!("写入图像数据失败：{e}"))?;
        writer
            .StoreAsync()
            .map_err(|e| format!("提交图像数据失败：{e}"))?
            .get()
            .map_err(|e| format!("等待图像写入失败：{e}"))?;
        let _ = writer.FlushAsync().and_then(|op| op.get());
        let _ = writer.DetachStream();
        stream
            .Seek(0)
            .map_err(|e| format!("重置图像流位置失败：{e}"))?;

        let decoder = BitmapDecoder::CreateAsync(&stream)
            .map_err(|e| format!("无法初始化图像解码器：{e}"))?
            .get()
            .map_err(|e| format!("无法解析图片格式，请确认图片未损坏：{e}"))?;

        let pw = decoder
            .PixelWidth()
            .map_err(|e| format!("读取图片宽度失败：{e}"))? as i64;
        let ph = decoder
            .PixelHeight()
            .map_err(|e| format!("读取图片高度失败：{e}"))? as i64;
        if pw < 1
            || ph < 1
            || pw > MAX_IMAGE_DIM as i64
            || ph > MAX_IMAGE_DIM as i64
            || pw * ph > MAX_SNAPSHOT_PIXELS
        {
            return Err("图片分辨率超出允许范围（最大 8192×8192）。".into());
        }

        let raw_bmp = decoder
            .GetSoftwareBitmapAsync()
            .map_err(|e| format!("无法解码图片像素：{e}"))?
            .get()
            .map_err(|e| format!("解码图片像素失败：{e}"))?;
        let width = raw_bmp
            .PixelWidth()
            .map_err(|e| format!("读取位图宽度失败：{e}"))?;
        let height = raw_bmp
            .PixelHeight()
            .map_err(|e| format!("读取位图高度失败：{e}"))?;
        if width < 1 || height < 1 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
            return Err("图片尺寸无效。".into());
        }
        let pixel_count = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| "图片像素数溢出。".to_string())?;

        let raw_fmt = raw_bmp.BitmapPixelFormat().ok();
        let raw_alpha = raw_bmp.BitmapAlphaMode().ok();

        // Fast path for images with no alpha channel (Gray8 or opaque BMP/JPEG).
        if raw_fmt == Some(BitmapPixelFormat::Gray8) {
            let ibuf = Buffer::Create(pixel_count as u32)
                .map_err(|e| format!("无法分配灰度缓冲：{e}"))?;
            raw_bmp
                .CopyToBuffer(&ibuf)
                .map_err(|e| format!("复制灰度像素失败：{e}"))?;
            let reader = DataReader::FromBuffer(&ibuf)
                .map_err(|e| format!("无法读取灰度缓冲：{e}"))?;
            let mut gray = vec![0u8; pixel_count];
            reader
                .ReadBytes(&mut gray)
                .map_err(|e| format!("读取灰度像素失败：{e}"))?;
            return Ok((width, height, gray));
        }

        if raw_alpha == Some(BitmapAlphaMode::Ignore) {
            if let Ok(gbmp) = SoftwareBitmap::ConvertWithAlpha(
                &raw_bmp,
                BitmapPixelFormat::Gray8,
                BitmapAlphaMode::Ignore,
            )
            .or_else(|_| SoftwareBitmap::Convert(&raw_bmp, BitmapPixelFormat::Gray8))
            {
                let ibuf = Buffer::Create(pixel_count as u32)
                    .map_err(|e| format!("无法分配灰度缓冲：{e}"))?;
                gbmp.CopyToBuffer(&ibuf)
                    .map_err(|e| format!("复制灰度像素失败：{e}"))?;
                let reader = DataReader::FromBuffer(&ibuf)
                    .map_err(|e| format!("无法读取灰度缓冲：{e}"))?;
                let mut gray = vec![0u8; pixel_count];
                reader
                    .ReadBytes(&mut gray)
                    .map_err(|e| format!("读取灰度像素失败：{e}"))?;
                return Ok((width, height, gray));
            }
        }

        // Alpha-bearing formats (transparent PNG / WebP) or codecs that cannot convert directly
        // to Gray8: decode as Bgra8 while preserving alpha, then composite over white (255)
        // before BT.601 luma conversion so dark text on transparent backgrounds stays crisp.
        let (bgra_bmp, has_alpha, premultiplied) =
            if raw_alpha == Some(BitmapAlphaMode::Ignore) {
                let bmp = if raw_fmt == Some(BitmapPixelFormat::Bgra8) {
                    raw_bmp
                } else {
                    SoftwareBitmap::ConvertWithAlpha(
                        &raw_bmp,
                        BitmapPixelFormat::Bgra8,
                        BitmapAlphaMode::Ignore,
                    )
                    .or_else(|_| SoftwareBitmap::Convert(&raw_bmp, BitmapPixelFormat::Bgra8))
                    .map_err(|e| format!("转换图片像素格式失败：{e}"))?
                };
                (bmp, false, false)
            } else if raw_fmt == Some(BitmapPixelFormat::Bgra8)
                && raw_alpha == Some(BitmapAlphaMode::Premultiplied)
            {
                (raw_bmp, true, true)
            } else if raw_fmt == Some(BitmapPixelFormat::Bgra8)
                && raw_alpha == Some(BitmapAlphaMode::Straight)
            {
                (raw_bmp, true, false)
            } else if let Ok(bmp) = SoftwareBitmap::ConvertWithAlpha(
                &raw_bmp,
                BitmapPixelFormat::Bgra8,
                BitmapAlphaMode::Premultiplied,
            ) {
                (bmp, true, true)
            } else if let Ok(bmp) = SoftwareBitmap::ConvertWithAlpha(
                &raw_bmp,
                BitmapPixelFormat::Bgra8,
                BitmapAlphaMode::Straight,
            ) {
                (bmp, true, false)
            } else {
                let bmp = SoftwareBitmap::Convert(&raw_bmp, BitmapPixelFormat::Bgra8)
                    .map_err(|e| format!("转换图片像素格式失败：{e}"))?;
                let pm = bmp.BitmapAlphaMode().ok() == Some(BitmapAlphaMode::Premultiplied);
                let alpha = bmp.BitmapAlphaMode().ok() != Some(BitmapAlphaMode::Ignore);
                (bmp, alpha, pm)
            };

        let bgra_len = pixel_count
            .checked_mul(4)
            .ok_or_else(|| "图片缓冲大小溢出。".to_string())?;
        let ibuf =
            Buffer::Create(bgra_len as u32).map_err(|e| format!("无法分配图像缓冲：{e}"))?;
        bgra_bmp
            .CopyToBuffer(&ibuf)
            .map_err(|e| format!("复制图像像素失败：{e}"))?;
        let reader =
            DataReader::FromBuffer(&ibuf).map_err(|e| format!("无法读取图像缓冲：{e}"))?;
        let mut bgra = vec![0u8; bgra_len];
        reader
            .ReadBytes(&mut bgra)
            .map_err(|e| format!("读取图像像素失败：{e}"))?;

        let gray = if has_alpha {
            composite_bgra_over_white_to_gray(&bgra, premultiplied)
        } else {
            let mut out = vec![0u8; pixel_count];
            for (dst, px) in out.iter_mut().zip(bgra.as_chunks::<4>().0) {
                *dst = bgra_pixel_to_gray(px[0], px[1], px[2]);
            }
            out
        };
        Ok((width, height, gray))
    })();

    if need_uninit {
        unsafe {
            CoUninitialize();
        }
    }
    res
}

/// Decode a local image file (`.png`, `.jpg`, `.jpeg`, `.bmp`, `.webp`, `<= 20 MB`)
/// into top-down 8-bit grayscale `(width, height, gray_u8)` using native Windows WinRT imaging.
pub fn decode_image_file_gray(path: &Path) -> Result<(i32, i32, Vec<u8>), String> {
    if !is_supported_image_file(path) {
        return Err("不支持的图片格式，请选择 PNG、JPG、BMP 或 WebP 图片。".into());
    }
    let meta = std::fs::metadata(path).map_err(|_| "无法访问所选图片文件。".to_string())?;
    if !meta.is_file() {
        return Err("所选路径不是有效的图片文件。".into());
    }
    if meta.len() == 0 {
        return Err("图片文件为空。".into());
    }
    if meta.len() > MAX_IMAGE_FILE_BYTES {
        return Err("图片文件过大（最大支持 20 MB）。".into());
    }
    let bytes = std::fs::read(path).map_err(|_| "读取图片文件失败。".to_string())?;
    decode_image_bytes_gray(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn crop_snapshots_gray_returns_err_when_empty_or_non_intersecting() {
        let bounds = rect(10, 10, 30, 30);
        // Empty snapshots MUST error so callers fall back to live capture instead of blank white!
        assert!(crop_snapshots_gray(&[], bounds).is_err());

        let offscreen = MonitorSnapshot {
            bounds: rect(1000, 1000, 1100, 1100),
            width: 100,
            height: 100,
            gray: vec![42u8; 100 * 100],
            bgra: Vec::new(),
        };
        assert!(crop_snapshots_gray(&[offscreen], bounds).is_err());
    }

    #[test]
    fn crop_snapshots_bgra_to_gray_crops_on_demand_and_handles_multi_monitor() {
        // Left monitor: 2x2 solid red (B=0, G=0, R=255, A=0 -> luma 76)
        let left_mon = MonitorSnapshotBgra {
            bounds: rect(0, 0, 2, 2),
            width: 2,
            height: 2,
            gray: Vec::new(),
            bgra: [0u8, 0, 255, 0].repeat(4),
        };
        // Right monitor: 2x2 solid green (B=0, G=255, R=0, A=0 -> luma 149)
        let right_mon = MonitorSnapshotBgra {
            bounds: rect(2, 0, 4, 2),
            width: 2,
            height: 2,
            gray: Vec::new(),
            bgra: [0u8, 255, 0, 0].repeat(4),
        };

        // Crop 2x1 spanning x=1..3 (1 pixel from left monitor + 1 pixel from right monitor)
        let (w, h, gray) =
            crop_snapshots_bgra_to_gray(&[left_mon, right_mon], rect(1, 0, 3, 1)).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(gray, vec![76, 149]);

        // Empty or non-intersecting BGRA snapshots must return Err
        assert!(crop_snapshots_bgra_to_gray(&[], rect(0, 0, 2, 2)).is_err());
    }

    #[test]
    fn composite_bgra_over_white_keeps_dark_text_crisp_on_transparent_backdrop() {
        // Straight alpha: opaque black, fully transparent black, 50% black, opaque white
        let straight = [
            0u8, 0, 0, 255,
            0, 0, 0, 0,
            0, 0, 0, 128,
            255, 255, 255, 255,
        ];
        let g_straight = composite_bgra_over_white_to_gray(&straight, false);
        assert_eq!(g_straight[0], 0);
        assert_eq!(g_straight[1], 255);
        assert!((g_straight[2] as i32 - 127).abs() <= 1, "got {}", g_straight[2]);
        assert_eq!(g_straight[3], 255);

        // Premultiplied alpha: same 4 pixels
        let premul = [
            0u8, 0, 0, 255,
            0, 0, 0, 0,
            0, 0, 0, 128,
            255, 255, 255, 255,
        ];
        let g_premul = composite_bgra_over_white_to_gray(&premul, true);
        assert_eq!(g_premul[0], 0);
        assert_eq!(g_premul[1], 255);
        assert!((g_premul[2] as i32 - 127).abs() <= 1, "got {}", g_premul[2]);
        assert_eq!(g_premul[3], 255);
    }

    fn make_test_rgba_png(width: u32, height: u32, rgba: &[(u8, u8, u8, u8)]) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in data {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn adler32(data: &[u8]) -> u32 {
            let (mut a, mut b) = (1u32, 0u32);
            for &byte in data {
                a = (a + byte as u32) % 65521;
                b = (b + a) % 65521;
            }
            (b << 16) | a
        }
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            let mut buf = Vec::with_capacity(4 + payload.len());
            buf.extend_from_slice(kind);
            buf.extend_from_slice(payload);
            out.extend_from_slice(&crc32(&buf).to_be_bytes());
        }

        let mut raw = Vec::new();
        for y in 0..height as usize {
            raw.push(0);
            for x in 0..width as usize {
                let (r, g, b, a) = rgba[y * width as usize + x];
                raw.extend_from_slice(&[r, g, b, a]);
            }
        }
        let len = raw.len() as u16;
        let mut zlib = vec![0x78, 0x01, 0x01];
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw);
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(&mut png, b"IDAT", &zlib);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn decode_image_bytes_gray_composites_transparent_rgba_png_over_white() {
        let png = make_test_rgba_png(
            4,
            1,
            &[
                (0, 0, 0, 255),       // opaque black text -> 0
                (0, 0, 0, 0),         // transparent background -> 255 (white!)
                (0, 0, 0, 128),       // 50% black anti-aliased edge -> ~127
                (255, 255, 255, 255), // opaque white -> 255
            ],
        );
        let (w, h, gray) = decode_image_bytes_gray(&png).expect("decode transparent PNG");
        assert_eq!((w, h), (4, 1));
        assert_eq!(gray[0], 0, "opaque black must remain 0");
        assert_eq!(gray[1], 255, "transparent pixel must composite to white (255)");
        assert!(
            (gray[2] as i32 - 127).abs() <= 2,
            "50% black edge should composite near 127, got {}",
            gray[2]
        );
        assert_eq!(gray[3], 255, "opaque white must remain 255");
    }

    #[test]
    fn sanitize_ocr_dpi_clamps_to_safe_tesseract_range() {
        assert_eq!(sanitize_ocr_dpi(0), 96);
        assert_eq!(sanitize_ocr_dpi(50), 70);
        assert_eq!(sanitize_ocr_dpi(96), 96);
        assert_eq!(sanitize_ocr_dpi(144), 144);
        assert_eq!(sanitize_ocr_dpi(192), 192);
        assert_eq!(sanitize_ocr_dpi(1200), 600);

        let dpi = effective_dpi_for_rect(rect(0, 0, 200, 100));
        assert!((70..=600).contains(&dpi), "unexpected monitor DPI: {dpi}");
    }
}
