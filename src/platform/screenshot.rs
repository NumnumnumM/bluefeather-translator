//! High-speed multi-monitor GDI screen capture, 8-bit grayscale BMP encoding
//! (4× smaller stdin payload for Tesseract), and Tesseract OCR runner.

pub use crate::core::crypto::base64_encode;
use crate::core::languages::is_han;
use crate::platform::theme::{all_monitors, monitor_at};
use std::borrow::Cow;
use std::cell::RefCell;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::{HANDLE, HWND, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS,
    HBITMAP, HGDIOBJ, SRCCOPY,
};
use windows::Win32::System::Threading::WaitForSingleObject;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_PIXELS: i64 = 24_000_000;
const MAX_SNAPSHOT_PIXELS: i64 = 48_000_000;
const MAX_IMAGE_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_IMAGE_DIM: i32 = 8192;
const OCR_TIMEOUT: Duration = Duration::from_secs(30);
/// Default maximum edge (in pixels) when encoding screenshots to PNG for Vision-LLM upload.
pub const DEFAULT_VISION_MAX_EDGE: u32 = 1600;
/// Standard 8-byte PNG file signature (`\x89PNG\r\n\x1a\n`).
pub const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
/// Standard 2-byte JPEG Start-Of-Image marker (`\xFF\xD8`).
pub const JPEG_SOI: [u8; 2] = [0xFF, 0xD8];

/// Zero-decode header probe result for PNG (IHDR + tRNS scan) and JPEG (SOF0/SOF2) images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodedImageProbe {
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    /// `true` if the image can contain transparent pixels (PNG color_type 4/6 or `tRNS` chunk).
    pub has_alpha: bool,
}

/// Zero-decode image input carrying either already-encoded PNG/JPEG bytes (for direct
/// Vision-LLM / PaddleOCR-VL passthrough) or raw top-down 32-bit BGRA pixels.
#[derive(Debug, Clone)]
pub enum ImageInput {
    Encoded {
        bytes: Vec<u8>,
        mime: &'static str,
    },
    Bgra {
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
}

/// Zero-decode ~30-line header prober for PNG (IHDR + pre-IDAT `tRNS` scan) and JPEG (SOF).
/// Runs in `< 1 µs` with zero allocations.
pub fn probe_encoded_image_header(bytes: &[u8]) -> Option<EncodedImageProbe> {
    if bytes.len() >= 33 && bytes.starts_with(&PNG_SIGNATURE) && &bytes[12..16] == b"IHDR" {
        let ihdr_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if ihdr_len != 13 {
            return None;
        }
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        let color_type = bytes[25];
        if width == 0 || height == 0 || width > MAX_IMAGE_DIM as u32 || height > MAX_IMAGE_DIM as u32 {
            return None;
        }
        let mut has_alpha = matches!(color_type, 4 | 6);
        if !has_alpha {
            let mut pos = 8usize;
            while pos + 12 <= bytes.len() {
                let len = u32::from_be_bytes([
                    bytes[pos],
                    bytes[pos + 1],
                    bytes[pos + 2],
                    bytes[pos + 3],
                ]) as usize;
                let kind = &bytes[pos + 4..pos + 8];
                if kind == b"tRNS" {
                    has_alpha = true;
                    break;
                }
                if kind == b"IDAT" || kind == b"IEND" {
                    break;
                }
                let next = pos.checked_add(12).and_then(|v| v.checked_add(len))?;
                if next > bytes.len() {
                    return None;
                }
                pos = next;
            }
        }
        return Some(EncodedImageProbe {
            mime: "image/png",
            width,
            height,
            has_alpha,
        });
    }

    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut pos = 2usize;
        while pos + 1 < bytes.len() {
            while pos < bytes.len() && bytes[pos] == 0xFF {
                pos += 1;
            }
            if pos >= bytes.len() {
                break;
            }
            let marker = bytes[pos];
            pos += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
                continue;
            }
            if pos + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
            if seg_len < 2 || pos + seg_len > bytes.len() {
                break;
            }
            if matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            ) && seg_len >= 7
            {
                let height = u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]) as u32;
                let width = u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]) as u32;
                if width > 0
                    && height > 0
                    && width <= MAX_IMAGE_DIM as u32
                    && height <= MAX_IMAGE_DIM as u32
                {
                    return Some(EncodedImageProbe {
                        mime: "image/jpeg",
                        width,
                        height,
                        has_alpha: false,
                    });
                }
                return None;
            }
            pos += seg_len;
        }
    }
    None
}

/// Returns `Some(probe)` iff `bytes` is an opaque PNG or JPEG within `max_edge` and size limits
/// that can be sent directly to Vision-LLM / PaddleOCR-VL with zero decoding or re-encoding.
/// Transparent PNGs (`color_type 4/6` or `tRNS`) return `None` so callers safely composite over white.
pub fn can_passthrough_encoded_image(bytes: &[u8], max_edge: u32) -> Option<EncodedImageProbe> {
    if bytes.is_empty() || (bytes.len() as u64) > MAX_IMAGE_FILE_BYTES {
        return None;
    }
    let probe = probe_encoded_image_header(bytes)?;
    if probe.has_alpha {
        return None;
    }
    if max_edge > 0 && (probe.width > max_edge || probe.height > max_edge) {
        return None;
    }
    Some(probe)
}

impl ImageInput {
    /// Load a local raster image file into `ImageInput::Encoded` when it is PNG/JPEG (deferring
    /// WinRT decoding unless downscaling, alpha compositing, or local OCR is required), or
    /// decode BMP/WebP immediately into `ImageInput::Bgra`.
    pub fn from_file(path: &Path) -> Result<Self, String> {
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
        if let Some(probe) = probe_encoded_image_header(&bytes) {
            return Ok(Self::Encoded {
                bytes,
                mime: probe.mime,
            });
        }
        let (w, h, bgra) = decode_image_bytes_bgra(&bytes)?;
        Ok(Self::Bgra {
            width: w as u32,
            height: h as u32,
            bgra,
        })
    }

    /// Produce `(bytes, mime)` ready for Vision-LLM / PaddleOCR-VL upload:
    /// opaque PNG/JPEG within `max_edge` passes through in `< 0.5ms` with zero decode/re-encode!
    pub fn into_encoded_for_vision(self, max_edge: u32) -> Result<(Vec<u8>, &'static str), String> {
        match self {
            Self::Encoded { bytes, mime } => {
                if let Some(probe) = can_passthrough_encoded_image(&bytes, max_edge) {
                    return Ok((bytes, probe.mime));
                }
                let (w, h, bgra) = decode_image_bytes_bgra(&bytes)?;
                if mime == "image/jpeg" {
                    let jpg = encode_bgra_to_jpeg_bytes(w as u32, h as u32, &bgra, max_edge, 0.90)?;
                    Ok((jpg, "image/jpeg"))
                } else {
                    let png = encode_bgra_to_png_bytes(w as u32, h as u32, &bgra, max_edge)?;
                    Ok((png, "image/png"))
                }
            }
            Self::Bgra {
                width,
                height,
                bgra,
            } => {
                let png = encode_bgra_to_png_bytes(width, height, &bgra, max_edge)?;
                Ok((png, "image/png"))
            }
        }
    }

    /// Lazily decode into opaque top-down 32-bit BGRA `(width, height, bgra)`.
    pub fn into_bgra(self) -> Result<(i32, i32, Vec<u8>), String> {
        match self {
            Self::Encoded { bytes, .. } => decode_image_bytes_bgra(&bytes),
            Self::Bgra {
                width,
                height,
                bgra,
            } => Ok((width as i32, height as i32, bgra)),
        }
    }
}

/// RAII wrapper over a top-down 32-bit BGRA Win32 `CreateDIBSection` exposing both
/// the GDI `HBITMAP` handle (for zero-copy overlay `BitBlt`) and a read-only CPU slice
/// (for on-demand cropping / OCR / encoding without copying 33 MB 4K frames into `Vec<u8>`).
pub struct SharedDibSection {
    hbitmap: HBITMAP,
    bits: *mut u8,
    len: usize,
    width: i32,
    height: i32,
}

// SAFETY: Pixel memory is immutable once BitBlt + GdiFlush (or from_bgra copy) finishes.
// HBITMAP is destroyed once in Drop when the last Arc<SharedDibSection> is released.
unsafe impl Send for SharedDibSection {}
unsafe impl Sync for SharedDibSection {}

impl SharedDibSection {
    /// Capture screen `bounds` into a single `CreateDIBSection` with zero extra `Vec<u8>` copy.
    pub fn capture(bounds: RECT) -> Result<Self, String> {
        let width = bounds.right - bounds.left;
        let height = bounds.bottom - bounds.top;
        if width < 1 || height < 1 || (width as i64) * (height as i64) > MAX_PIXELS {
            return Err("截图范围过大，请分区域框选。".into());
        }
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "截图缓冲大小溢出。".to_string())?;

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
                    biHeight: -height, // top-down 32-bit BGRA
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    biSizeImage: len as u32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
            let res = match dib {
                Ok(hbmp) if !hbmp.0.is_null() && !bits.is_null() => {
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
                    let _ = SelectObject(mem_dc, prev);
                    if ok {
                        Ok(Self {
                            hbitmap: hbmp,
                            bits: bits as *mut u8,
                            len,
                            width,
                            height,
                        })
                    } else {
                        let _ = DeleteObject(HGDIOBJ(hbmp.0));
                        Err("无法捕获所选屏幕区域。".into())
                    }
                }
                _ => Err("无法分配截图位图。".into()),
            };
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(HWND::default(), src_dc);
            res
        }
    }

    /// Construct a `SharedDibSection` populated from an existing top-down 32-bit BGRA slice.
    pub fn from_bgra(width: i32, height: i32, bgra: &[u8]) -> Result<Self, String> {
        if width < 1 || height < 1 || (width as i64) * (height as i64) > MAX_SNAPSHOT_PIXELS {
            return Err("无效的共享位图尺寸。".into());
        }
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "共享位图缓冲大小溢出。".to_string())?;
        if bgra.len() != len {
            return Err("共享位图 BGRA 长度不匹配。".into());
        }
        unsafe {
            let screen_dc = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.0.is_null() {
                if !screen_dc.0.is_null() {
                    let _ = ReleaseDC(HWND::default(), screen_dc);
                }
                return Err("无法创建位图设备上下文。".into());
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    biSizeImage: len as u32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
            let _ = DeleteDC(mem_dc);
            if !screen_dc.0.is_null() {
                let _ = ReleaseDC(HWND::default(), screen_dc);
            }
            match dib {
                Ok(hbmp) if !hbmp.0.is_null() && !bits.is_null() => {
                    std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, len);
                    Ok(Self {
                        hbitmap: hbmp,
                        bits: bits as *mut u8,
                        len,
                        width,
                        height,
                    })
                }
                _ => Err("无法分配共享 DIB 位图。".into()),
            }
        }
    }

    #[inline]
    pub fn hbitmap(&self) -> HBITMAP {
        self.hbitmap
    }

    #[inline]
    pub fn width(&self) -> i32 {
        self.width
    }

    #[inline]
    pub fn height(&self) -> i32 {
        self.height
    }

    /// Read-only top-down 32-bit BGRA pixel slice backed directly by the GDI DIB section.
    #[inline]
    pub fn as_bgra_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bits as *const u8, self.len) }
    }
}

impl Drop for SharedDibSection {
    fn drop(&mut self) {
        if !self.hbitmap.0.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.hbitmap.0));
            }
        }
    }
}

/// Zero-copy monitor snapshot backed by `Arc<SharedDibSection>` so the screenshot overlay
/// can `BitBlt` directly from `dib.hbitmap()` while OCR/cropping reads `dib.as_bgra_slice()`.
#[derive(Clone)]
pub struct SharedMonitorSnapshot {
    pub bounds: RECT,
    pub width: i32,
    pub height: i32,
    pub dib: Arc<SharedDibSection>,
}

impl SharedMonitorSnapshot {
    #[inline]
    pub fn hbitmap(&self) -> HBITMAP {
        self.dib.hbitmap()
    }

    #[inline]
    pub fn as_bgra_slice(&self) -> &[u8] {
        self.dib.as_bgra_slice()
    }

    /// Materialize a legacy [`MonitorSnapshot`] copy when bridging to callers expecting owned `Vec<u8>`.
    pub fn to_monitor_snapshot(&self) -> MonitorSnapshot {
        let mut bgra = self.as_bgra_slice().to_vec();
        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        MonitorSnapshot {
            bounds: self.bounds,
            width: self.width,
            height: self.height,
            gray: Vec::new(),
            bgra,
        }
    }
}

/// Capture all monitors directly into shared `CreateDIBSection` surfaces (eliminating the 33 MB
/// 4K `Vec<u8>` intermediate copy and full-screen alpha loop).
pub fn snapshot_all_monitors_shared() -> Vec<SharedMonitorSnapshot> {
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
        if let Ok(dib) = SharedDibSection::capture(mon.bounds) {
            let w = dib.width();
            let h = dib.height();
            out.push(SharedMonitorSnapshot {
                bounds: mon.bounds,
                width: w,
                height: h,
                dib: Arc::new(dib),
            });
        } else {
            return Vec::new();
        }
    }
    out
}

/// Crop `bounds` from zero-copy [`SharedMonitorSnapshot`]s into top-down opaque 32-bit BGRA
/// (normalizing alpha=255 ONLY for the cropped selection pixels instead of the entire 4K screen).
pub fn crop_shared_snapshots_bgra(
    snapshots: &[SharedMonitorSnapshot],
    bounds: RECT,
) -> Result<(i32, i32, Vec<u8>), String> {
    if snapshots.is_empty() {
        return Err("屏幕快照为空，将改用实时截取。".into());
    }
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width < 1 || height < 1 || (width as i64) * (height as i64) > MAX_PIXELS {
        return Err("截图范围过大，请分区域框选。".into());
    }
    let pixel_count = (width as usize) * (height as usize);
    let mut out = vec![255u8; pixel_count * 4];
    let mut copied_pixels: usize = 0;

    for snap in snapshots {
        if snap.width <= 0 || snap.height <= 0 {
            continue;
        }
        let src_bgra = snap.as_bgra_slice();
        let snap_px = (snap.width as usize).saturating_mul(snap.height as usize);
        if src_bgra.len() < snap_px.saturating_mul(4) {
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
        for row in top..bottom {
            let src_px_off =
                ((row - snap.bounds.top) * snap.width + (left - snap.bounds.left)) as usize;
            let dst_px_off = ((row - bounds.top) * width + (left - bounds.left)) as usize;
            let src_slice = &src_bgra[src_px_off * 4..(src_px_off + row_len) * 4];
            let dst_slice = &mut out[dst_px_off * 4..(dst_px_off + row_len) * 4];
            dst_slice.copy_from_slice(src_slice);
            for px in dst_slice.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
            copied_pixels += row_len;
        }
    }

    if copied_pixels == 0 {
        return Err("框选区域未与屏幕快照重叠，将改用实时截取。".into());
    }
    Ok((width, height, out))
}

/// Crop `bounds` from zero-copy [`SharedMonitorSnapshot`]s directly into 8-bit grayscale.
pub fn crop_shared_snapshots_to_gray(
    snapshots: &[SharedMonitorSnapshot],
    bounds: RECT,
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
        let src_bgra = snap.as_bgra_slice();
        let snap_px = (snap.width as usize).saturating_mul(snap.height as usize);
        if src_bgra.len() < snap_px.saturating_mul(4) {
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
        for row in top..bottom {
            let src_px_off =
                ((row - snap.bounds.top) * snap.width + (left - snap.bounds.left)) as usize;
            let dst_off = ((row - bounds.top) * width + (left - bounds.left)) as usize;
            let src_bytes = &src_bgra[src_px_off * 4..(src_px_off + row_len) * 4];
            for (dst, px) in pixels[dst_off..dst_off + row_len]
                .iter_mut()
                .zip(src_bytes.as_chunks::<4>().0)
            {
                *dst = bgra_pixel_to_gray(px[0], px[1], px[2]);
            }
            copied_pixels += row_len;
        }
    }

    if copied_pixels == 0 {
        return Err("框选区域未与屏幕快照重叠，将改用实时截取。".into());
    }
    Ok((width, height, pixels))
}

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
                        // Desktop BitBlt captures are always opaque; normalize GDI BGRX alpha byte to 255
                        // so downstream alpha-aware encoders never treat captured pixels as transparent.
                        for px in bgra_out.as_chunks_mut::<4>().0 {
                            px[3] = 255;
                        }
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

/// Crop `bounds` from single-pass 32-bit BGRA monitor snapshots directly into 8-bit grayscale
/// on demand (only converting the cropped selection pixels to luma).
///
/// Returns `Err` when `snapshots` is empty or zero monitor pixels intersect `bounds`
/// so callers fall back to live `capture_region_gray(bounds)` instead of OCRing blank white.
pub fn crop_snapshots_bgra_to_gray(
    snapshots: &[MonitorSnapshotBgra],
    bounds: RECT,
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
        let has_bgra = snap.bgra.len() >= snap_px.saturating_mul(4);
        let has_gray = snap.gray.len() >= snap_px;
        if !has_bgra && !has_gray {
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

        for row in top..bottom {
            let src_px_off =
                ((row - snap.bounds.top) * snap.width + (left - snap.bounds.left)) as usize;
            let dst_off = ((row - bounds.top) * width + (left - bounds.left)) as usize;
            if has_bgra {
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

/// Crop `bounds` from pre-captured 32-bit BGRA monitor snapshots into top-down opaque 32-bit BGRA
/// (for direct Vision-LLM PNG encoding without repeating a full-screen `BitBlt`).
///
/// Uncovered areas outside monitor bounds are filled with opaque white `(255, 255, 255, 255)`.
/// Returns `Err` when `snapshots` is empty or zero BGRA monitor pixels intersect `bounds`.
pub fn crop_snapshots_bgra(
    snapshots: &[MonitorSnapshotBgra],
    bounds: RECT,
) -> Result<(i32, i32, Vec<u8>), String> {
    if snapshots.is_empty() {
        return Err("屏幕快照为空，将改用实时截取。".into());
    }
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width < 1 || height < 1 || (width as i64) * (height as i64) > MAX_PIXELS {
        return Err("截图范围过大，请分区域框选。".into());
    }
    let pixel_count = (width as usize) * (height as usize);
    let mut out = vec![255u8; pixel_count * 4];
    let mut copied_pixels: usize = 0;

    for snap in snapshots {
        if snap.width <= 0 || snap.height <= 0 {
            continue;
        }
        let snap_px = (snap.width as usize).saturating_mul(snap.height as usize);
        if snap.bgra.len() < snap_px.saturating_mul(4) {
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
        for row in top..bottom {
            let src_px_off =
                ((row - snap.bounds.top) * snap.width + (left - snap.bounds.left)) as usize;
            let dst_px_off = ((row - bounds.top) * width + (left - bounds.left)) as usize;
            let src_slice = &snap.bgra[src_px_off * 4..(src_px_off + row_len) * 4];
            let dst_slice = &mut out[dst_px_off * 4..(dst_px_off + row_len) * 4];
            dst_slice.copy_from_slice(src_slice);
            for px in dst_slice.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
            copied_pixels += row_len;
        }
    }

    if copied_pixels == 0 {
        return Err("框选区域未与屏幕快照重叠，将改用实时截取。".into());
    }
    Ok((width, height, out))
}

/// Composite straight-alpha 32-bit BGRA pixels over an opaque white `(255, 255, 255)` backdrop,
/// returning top-down opaque BGRA (`A = 255`) consistent with `composite_bgra_over_white_to_gray`.
///
/// Zero-copy fast path: borrows `bgra` directly when every pixel is already opaque (`A == 255`).
fn composite_bgra_over_white_opaque(bgra: &[u8]) -> Cow<'_, [u8]> {
    if bgra.as_chunks::<4>().0.iter().all(|px| px[3] == 255) {
        return Cow::Borrowed(bgra);
    }
    let mut out = vec![255u8; bgra.len()];
    for (dst, src) in out.as_chunks_mut::<4>().0.iter_mut().zip(bgra.as_chunks::<4>().0) {
        let a = src[3];
        if a == 255 {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
            dst[3] = 255;
        } else if a == 0 {
            dst[0] = 255;
            dst[1] = 255;
            dst[2] = 255;
            dst[3] = 255;
        } else {
            let a32 = a as u32;
            let inv_a = 255u32 - a32;
            dst[0] = ((src[0] as u32 * a32 + 255 * inv_a + 127) / 255) as u8;
            dst[1] = ((src[1] as u32 * a32 + 255 * inv_a + 127) / 255) as u8;
            dst[2] = ((src[2] as u32 * a32 + 255 * inv_a + 127) / 255) as u8;
            dst[3] = 255;
        }
    }
    Cow::Owned(out)
}

/// Compute aspect-ratio-preserving target dimensions bounded by `max_edge`
/// (`max_edge == 0` disables downscaling; never upscales).
fn scaled_dimensions(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    if max_edge == 0 || (width <= max_edge && height <= max_edge) {
        return (width, height);
    }
    if width >= height {
        let nw = max_edge;
        let nh = ((height as u64 * max_edge as u64 + (width as u64 / 2)) / width as u64)
            .max(1)
            .min(max_edge as u64) as u32;
        (nw, nh)
    } else {
        let nh = max_edge;
        let nw = ((width as u64 * max_edge as u64 + (height as u64 / 2)) / height as u64)
            .max(1)
            .min(max_edge as u64) as u32;
        (nw, nh)
    }
}

/// Separable exact area/box downsampler for opaque top-down 32-bit BGRA buffers.
/// Averages every contributing source pixel proportionally to its overlap with each
/// destination pixel footprint so small screenshot text stays sharp without aliasing.
fn downsample_bgra_area(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    if src_w == dst_w && src_h == dst_h {
        return src.to_vec();
    }
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    // Pass 1: Horizontal area resample (sw x sh -> dw x sh) with precomputed normalized f32 weights.
    let horiz: Cow<'_, [u8]> = if sw == dw {
        Cow::Borrowed(src)
    } else {
        let scale_x = sw as f64 / dw as f64;
        let mut h_ranges: Vec<(usize, usize, usize)> = Vec::with_capacity(dw);
        let mut h_weights: Vec<f32> = Vec::with_capacity(dw * ((scale_x.ceil() as usize) + 2));
        for dx in 0..dw {
            let left = dx as f64 * scale_x;
            let right = (dx + 1) as f64 * scale_x;
            let i0 = left.floor() as usize;
            let i1 = (right.ceil() as usize).min(sw);
            let w_off = h_weights.len();
            let mut wsum = 0.0f64;
            for sx in i0..i1 {
                let w = (right.min((sx + 1) as f64) - left.max(sx as f64)).max(0.0);
                wsum += w;
                h_weights.push(w as f32);
            }
            let len = i1.saturating_sub(i0);
            if wsum > 0.0 {
                let inv = (1.0 / wsum) as f32;
                for w in &mut h_weights[w_off..w_off + len] {
                    *w *= inv;
                }
            }
            h_ranges.push((i0, len, w_off));
        }

        let mut tmp = vec![255u8; dw * sh * 4];
        for y in 0..sh {
            let src_row = &src[y * sw * 4..(y + 1) * sw * 4];
            let dst_row = &mut tmp[y * dw * 4..(y + 1) * dw * 4];
            for (dx, &(i0, len, w_off)) in h_ranges.iter().enumerate() {
                let weights = &h_weights[w_off..w_off + len];
                let src_slice = &src_row[i0 * 4..(i0 + len) * 4];
                let (mut sb, mut sg, mut sr) = (0.0f32, 0.0f32, 0.0f32);
                for (px, &w) in src_slice.as_chunks::<4>().0.iter().zip(weights) {
                    sb += px[0] as f32 * w;
                    sg += px[1] as f32 * w;
                    sr += px[2] as f32 * w;
                }
                let doff = dx * 4;
                dst_row[doff] = (sb + 0.5).clamp(0.0, 255.0) as u8;
                dst_row[doff + 1] = (sg + 0.5).clamp(0.0, 255.0) as u8;
                dst_row[doff + 2] = (sr + 0.5).clamp(0.0, 255.0) as u8;
                dst_row[doff + 3] = 255;
            }
        }
        Cow::Owned(tmp)
    };

    if sh == dh {
        return horiz.into_owned();
    }

    // Pass 2: Vertical area resample (dw x sh -> dw x dh).
    // Vertical overlap weights are hoisted per output row and accumulated sequentially
    // across horizontal scanlines in f32 for cache locality.
    let scale_y = sh as f64 / dh as f64;
    let mut out = vec![255u8; dw * dh * 4];
    let mut v_weights: Vec<(usize, f32)> = Vec::with_capacity((scale_y.ceil() as usize) + 2);
    let mut row_acc: Vec<[f32; 3]> = vec![[0.0; 3]; dw];
    let horiz_slice = horiz.as_ref();

    for dy in 0..dh {
        let top = dy as f64 * scale_y;
        let bottom = (dy + 1) as f64 * scale_y;
        let j0 = top.floor() as usize;
        let j1 = (bottom.ceil() as usize).min(sh);
        v_weights.clear();
        let mut wsum = 0.0f64;
        for sy in j0..j1 {
            let w = (bottom.min((sy + 1) as f64) - top.max(sy as f64)).max(0.0);
            if w > 0.0 {
                wsum += w;
                v_weights.push((sy, w as f32));
            }
        }
        if wsum <= 0.0 {
            continue;
        }
        let inv = (1.0 / wsum) as f32;
        for (_, w) in &mut v_weights {
            *w *= inv;
        }

        row_acc.fill([0.0; 3]);
        for &(sy, w) in &v_weights {
            let src_row = &horiz_slice[sy * dw * 4..(sy + 1) * dw * 4];
            for (acc, px) in row_acc.iter_mut().zip(src_row.as_chunks::<4>().0) {
                acc[0] += px[0] as f32 * w;
                acc[1] += px[1] as f32 * w;
                acc[2] += px[2] as f32 * w;
            }
        }

        let dst_row = &mut out[dy * dw * 4..(dy + 1) * dw * 4];
        for (dst_px, acc) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(&row_acc) {
            dst_px[0] = (acc[0] + 0.5).clamp(0.0, 255.0) as u8;
            dst_px[1] = (acc[1] + 0.5).clamp(0.0, 255.0) as u8;
            dst_px[2] = (acc[2] + 0.5).clamp(0.0, 255.0) as u8;
            dst_px[3] = 255;
        }
    }
    out
}

/// Encode top-down 32-bit BGRA pixels into compact standard PNG bytes using native
/// Windows WinRT `BitmapEncoder::PngEncoderId`.
///
/// - Validates non-zero dimensions and exact buffer length (`width * height * 4`).
/// - Composites straight alpha cleanly over opaque white `(255, 255, 255)`.
/// - When `max_edge > 0` and `width > max_edge || height > max_edge`, downsamples cleanly
///   via separable area/box filtering while preserving aspect ratio.
pub fn encode_bgra_to_png_bytes(
    width: u32,
    height: u32,
    bgra: &[u8],
    max_edge: u32,
) -> Result<Vec<u8>, String> {
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapEncoder, BitmapPixelFormat};
    use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    if width == 0 || height == 0 {
        return Err("无效的截图尺寸。".into());
    }
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "截图尺寸溢出。".to_string())?;
    if (pixel_count as i64) > MAX_SNAPSHOT_PIXELS {
        return Err("截图分辨率超出允许范围，请缩小框选区域。".into());
    }
    let expected_len = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "截图缓冲大小溢出。".to_string())?;
    if bgra.len() != expected_len {
        return Err(format!(
            "截图 BGRA 像素缓冲长度无效：期望 {expected_len} 字节，实际 {} 字节。",
            bgra.len()
        ));
    }

    let opaque = composite_bgra_over_white_opaque(bgra);
    let (dst_w, dst_h) = scaled_dimensions(width, height, max_edge);
    let pixels: Cow<'_, [u8]> = if dst_w != width || dst_h != height {
        Cow::Owned(downsample_bgra_area(&opaque, width, height, dst_w, dst_h))
    } else {
        opaque
    };

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let need_uninit = hr.is_ok();

    let res = (|| -> Result<Vec<u8>, String> {
        let stream = InMemoryRandomAccessStream::new()
            .map_err(|e| format!("无法创建 PNG 编码内存流：{e}"))?;
        let encoder_id = BitmapEncoder::PngEncoderId()
            .map_err(|e| format!("无法获取 PNG 编码器标识：{e}"))?;
        let encoder = BitmapEncoder::CreateAsync(encoder_id, &stream)
            .map_err(|e| format!("无法初始化 PNG 编码器：{e}"))?
            .get()
            .map_err(|e| format!("创建 PNG 编码器失败：{e}"))?;
        encoder
            .SetPixelData(
                BitmapPixelFormat::Bgra8,
                BitmapAlphaMode::Ignore,
                dst_w,
                dst_h,
                96.0,
                96.0,
                &pixels,
            )
            .map_err(|e| format!("写入 PNG 像素数据失败：{e}"))?;
        encoder
            .FlushAsync()
            .map_err(|e| format!("提交 PNG 编码数据失败：{e}"))?
            .get()
            .map_err(|e| format!("完成 PNG 编码失败：{e}"))?;

        let size = stream
            .Size()
            .map_err(|e| format!("读取 PNG 输出大小失败：{e}"))?;
        if size < PNG_SIGNATURE.len() as u64 || size > MAX_IMAGE_FILE_BYTES {
            return Err("PNG 编码结果大小异常。".into());
        }
        stream
            .Seek(0)
            .map_err(|e| format!("重置 PNG 输出流位置失败：{e}"))?;

        let reader = DataReader::CreateDataReader(&stream)
            .map_err(|e| format!("无法创建 PNG 读取器：{e}"))?;
        let total = size as usize;
        let mut png = Vec::with_capacity(total);
        while png.len() < total {
            let remaining = (total - png.len()) as u32;
            let loaded = reader
                .LoadAsync(remaining)
                .map_err(|e| format!("加载 PNG 字节流失败：{e}"))?
                .get()
                .map_err(|e| format!("读取 PNG 字节流失败：{e}"))?;
            if loaded == 0 {
                break;
            }
            let start = png.len();
            png.resize(start + loaded as usize, 0);
            reader
                .ReadBytes(&mut png[start..])
                .map_err(|e| format!("提取 PNG 字节失败：{e}"))?;
        }
        let _ = reader.DetachStream();

        if png.len() != total || !png.starts_with(&PNG_SIGNATURE) {
            return Err("PNG 编码输出校验失败。".into());
        }
        Ok(png)
    })();

    if need_uninit {
        unsafe {
            CoUninitialize();
        }
    }
    res
}

/// Encode top-down 32-bit BGRA pixels into compact high-speed WIC JPEG bytes (`quality` in
/// `0.1..=1.0`, e.g. `0.92`) using native WinRT `BitmapEncoder::JpegEncoderId` and WIC Fant
/// hardware/SIMD downscaling (`2–8ms` vs `50–250ms` slow zlib PNG for local loopback OCR).
pub fn encode_bgra_to_jpeg_bytes(
    width: u32,
    height: u32,
    bgra: &[u8],
    max_edge: u32,
    quality: f32,
) -> Result<Vec<u8>, String> {
    use windows::core::HSTRING;
    use windows::Foundation::{PropertyType, PropertyValue};
    use windows::Graphics::Imaging::{
        BitmapAlphaMode, BitmapEncoder, BitmapInterpolationMode, BitmapPixelFormat,
        BitmapPropertySet, BitmapTypedValue,
    };
    use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    if width == 0 || height == 0 {
        return Err("无效的截图尺寸。".into());
    }
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "截图尺寸溢出。".to_string())?;
    if (pixel_count as i64) > MAX_SNAPSHOT_PIXELS {
        return Err("截图分辨率超出允许范围，请缩小框选区域。".into());
    }
    let expected_len = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "截图缓冲大小溢出。".to_string())?;
    if bgra.len() != expected_len {
        return Err(format!(
            "截图 BGRA 像素缓冲长度无效：期望 {expected_len} 字节，实际 {} 字节。",
            bgra.len()
        ));
    }

    let opaque = composite_bgra_over_white_opaque(bgra);
    let (dst_w, dst_h) = scaled_dimensions(width, height, max_edge);
    let clamped_q = quality.clamp(0.1, 1.0);

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let need_uninit = hr.is_ok();

    let res = (|| -> Result<Vec<u8>, String> {
        let stream = InMemoryRandomAccessStream::new()
            .map_err(|e| format!("无法创建 JPEG 编码内存流：{e}"))?;
        let encoder_id = BitmapEncoder::JpegEncoderId()
            .map_err(|e| format!("无法获取 JPEG 编码器标识：{e}"))?;

        let encoder = (|| -> windows::core::Result<BitmapEncoder> {
            let props = BitmapPropertySet::new()?;
            let q_val = PropertyValue::CreateSingle(clamped_q)?;
            let typed = BitmapTypedValue::Create(&q_val, PropertyType::Single)?;
            props.Insert(&HSTRING::from("ImageQuality"), &typed)?;
            BitmapEncoder::CreateWithEncodingOptionsAsync(encoder_id, &stream, &props)?.get()
        })()
        .or_else(|_| {
            BitmapEncoder::CreateAsync(encoder_id, &stream)
                .and_then(|op| op.get())
        })
        .map_err(|e| format!("创建 JPEG 编码器失败：{e}"))?;

        encoder
            .SetPixelData(
                BitmapPixelFormat::Bgra8,
                BitmapAlphaMode::Ignore,
                width,
                height,
                96.0,
                96.0,
                &opaque,
            )
            .map_err(|e| format!("写入 JPEG 像素数据失败：{e}"))?;

        if dst_w != width || dst_h != height {
            if let Ok(transform) = encoder.BitmapTransform() {
                let _ = transform.SetScaledWidth(dst_w);
                let _ = transform.SetScaledHeight(dst_h);
                let _ = transform.SetInterpolationMode(BitmapInterpolationMode::Fant);
            }
        }

        encoder
            .FlushAsync()
            .map_err(|e| format!("提交 JPEG 编码数据失败：{e}"))?
            .get()
            .map_err(|e| format!("完成 JPEG 编码失败：{e}"))?;

        let size = stream
            .Size()
            .map_err(|e| format!("读取 JPEG 输出大小失败：{e}"))?;
        if !(4..=MAX_IMAGE_FILE_BYTES).contains(&size) {
            return Err("JPEG 编码结果大小异常。".into());
        }
        stream
            .Seek(0)
            .map_err(|e| format!("重置 JPEG 输出流位置失败：{e}"))?;

        let reader = DataReader::CreateDataReader(&stream)
            .map_err(|e| format!("无法创建 JPEG 读取器：{e}"))?;
        let total = size as usize;
        let mut jpg = Vec::with_capacity(total);
        while jpg.len() < total {
            let remaining = (total - jpg.len()) as u32;
            let loaded = reader
                .LoadAsync(remaining)
                .map_err(|e| format!("加载 JPEG 字节流失败：{e}"))?
                .get()
                .map_err(|e| format!("读取 JPEG 字节流失败：{e}"))?;
            if loaded == 0 {
                break;
            }
            let start = jpg.len();
            jpg.resize(start + loaded as usize, 0);
            reader
                .ReadBytes(&mut jpg[start..])
                .map_err(|e| format!("提取 JPEG 字节失败：{e}"))?;
        }
        let _ = reader.DetachStream();

        if jpg.len() != total || !jpg.starts_with(&JPEG_SOI) {
            return Err("JPEG 编码输出校验失败。".into());
        }
        Ok(jpg)
    })();

    if need_uninit {
        unsafe {
            CoUninitialize();
        }
    }
    res
}

/// Append raw base64-encoded ASCII bytes directly into `out` without per-char UTF-8 checks.
pub fn append_base64_bytes(out: &mut Vec<u8>, input: &[u8]) {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    out.reserve(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.extend_from_slice(&[
            B64[((n >> 18) & 63) as usize],
            B64[((n >> 12) & 63) as usize],
            B64[((n >> 6) & 63) as usize],
            B64[(n & 63) as usize],
        ]);
    }
    match rem {
        [b0] => {
            let n = (*b0 as u32) << 16;
            out.extend_from_slice(&[
                B64[((n >> 18) & 63) as usize],
                B64[((n >> 12) & 63) as usize],
                b'=',
                b'=',
            ]);
        }
        [b0, b1] => {
            let n = ((*b0 as u32) << 16) | ((*b1 as u32) << 8);
            out.extend_from_slice(&[
                B64[((n >> 18) & 63) as usize],
                B64[((n >> 12) & 63) as usize],
                B64[((n >> 6) & 63) as usize],
                b'=',
            ]);
        }
        _ => {}
    }
}

/// Encode image bytes with an arbitrary MIME type (`image/png`, `image/jpeg`, ...) as an
/// RFC 2397 data URI in a single allocation.
pub fn encode_image_data_uri(bytes: &[u8], mime: &str) -> String {
    let prefix_len = 5 + mime.len() + 8; // "data:" + mime + ";base64,"
    let mut out = Vec::with_capacity(prefix_len + bytes.len().div_ceil(3) * 4);
    out.extend_from_slice(b"data:");
    out.extend_from_slice(mime.as_bytes());
    out.extend_from_slice(b";base64,");
    append_base64_bytes(&mut out, bytes);
    // SAFETY: prefix and B64 alphabet are pure ASCII.
    unsafe { String::from_utf8_unchecked(out) }
}

/// Encode PNG bytes as an RFC 2397 data URI (`data:image/png;base64,...`) in a single
/// allocation for OpenAI-compatible Vision-LLM `image_url.url` payloads.
pub fn encode_png_data_uri(png: &[u8]) -> String {
    encode_image_data_uri(png, "image/png")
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

    let mut stdin_pipe = child.stdin.take();
    let mut stdout_pipe = child.stdout.take();
    let child_handle = HANDLE(child.as_raw_handle());

    std::thread::scope(|scope| {
        if let Some(mut stdin) = stdin_pipe.take() {
            scope.spawn(move || {
                let _ = stdin.write_all(bmp_bytes);
            });
        }

        let reader_handle = scope.spawn(move || {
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
            let rem_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u32;
            if rem_ms == 0 {
                let _ = child.kill();
                let _ = child.wait();
                return Err("截图识别超时，请缩小框选范围后重试。".into());
            }
            let wait_slice = if cancel.is_some() {
                rem_ms.min(50)
            } else {
                rem_ms
            };
            let signaled = unsafe { WaitForSingleObject(child_handle, wait_slice) } == WAIT_OBJECT_0;
            if signaled {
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
                    Ok(None) => {}
                    Err(_) => {
                        let _ = child.kill();
                        return Err("截图识别异常中断。".into());
                    }
                }
            }
        }
    })
}

static WINRT_OCR_AVAILABLE: OnceLock<bool> = OnceLock::new();

struct ThreadMtaGuard {
    should_uninit: bool,
}

impl Drop for ThreadMtaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

struct ThreadWinrtOcr {
    engine: Option<windows::Media::Ocr::OcrEngine>,
    // Declared LAST so `OcrEngine` COM proxy drops before `CoUninitialize()` on thread exit.
    _com: ThreadMtaGuard,
}

thread_local! {
    static CACHED_WINRT_OCR: RefCell<Option<ThreadWinrtOcr>> = const { RefCell::new(None) };
}

fn create_winrt_ocr_engine() -> Result<windows::Media::Ocr::OcrEngine, String> {
    use windows::Media::Ocr::OcrEngine;
    OcrEngine::TryCreateFromUserProfileLanguages()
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
        .map_err(|e| format!("Windows 原生 OCR 不可用：{e}"))
}

fn with_thread_winrt_ocr_engine<F, R>(mut f: F) -> Result<R, String>
where
    F: FnMut(&windows::Media::Ocr::OcrEngine) -> Result<R, String>,
{
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    // Fast path: reuse already-initialized thread-local MTA OcrEngine (0ms startup).
    let cached_engine = CACHED_WINRT_OCR.with(|slot| {
        slot.try_borrow()
            .ok()
            .and_then(|g| g.as_ref().and_then(|s| s.engine.clone()))
    });
    if let Some(engine) = cached_engine {
        match f(&engine) {
            Ok(res) => return Ok(res),
            Err(first_err) => {
                // Invalidate cached engine on failure in case language packs changed at runtime.
                CACHED_WINRT_OCR.with(|slot| {
                    if let Ok(mut g) = slot.try_borrow_mut() {
                        if let Some(ref mut state) = *g {
                            state.engine = None;
                        }
                    }
                });
                let fresh = create_winrt_ocr_engine().map_err(|_| first_err)?;
                let retry = f(&fresh);
                if retry.is_ok() {
                    CACHED_WINRT_OCR.with(|slot| {
                        if let Ok(mut g) = slot.try_borrow_mut() {
                            if let Some(ref mut state) = *g {
                                state.engine = Some(fresh);
                            }
                        }
                    });
                }
                return retry;
            }
        }
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let owns_mta = hr.0 == 0 || hr.0 == 1; // S_OK / S_FALSE
    let engine = match create_winrt_ocr_engine() {
        Ok(e) => e,
        Err(err) => {
            if owns_mta {
                unsafe {
                    windows::Win32::System::Com::CoUninitialize();
                }
            }
            return Err(err);
        }
    };

    if owns_mta {
        // Keep MTA alive for this worker thread's lifetime so OcrEngine stays cached safely.
        let stored = CACHED_WINRT_OCR.with(|slot| {
            if let Ok(mut g) = slot.try_borrow_mut() {
                *g = Some(ThreadWinrtOcr {
                    engine: Some(engine.clone()),
                    _com: ThreadMtaGuard { should_uninit: true },
                });
                true
            } else {
                false
            }
        });
        let res = f(&engine);
        if !stored {
            drop(engine);
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
        res
    } else {
        // Running on an existing STA thread (RPC_E_CHANGED_MODE): do not cache across calls.
        f(&engine)
    }
}

/// Lock a newly allocated `Gray8` `SoftwareBitmap` via `IMemoryBufferByteAccess` and let `fill_rows`
/// write directly into its row buffer `(dst_ptr, stride_bytes, width, height)` with zero extra copies.
fn create_gray8_software_bitmap_with<F>(
    width: i32,
    height: i32,
    fill_rows: F,
) -> Result<windows::Graphics::Imaging::SoftwareBitmap, String>
where
    F: FnOnce(&mut [u8], usize),
{
    use windows::Graphics::Imaging::{BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap};
    use windows::Win32::System::WinRT::IMemoryBufferByteAccess;

    let bitmap = SoftwareBitmap::Create(BitmapPixelFormat::Gray8, width, height)
        .map_err(|e| format!("创建 WinRT 位图失败：{e}"))?;
    {
        let buffer = bitmap
            .LockBuffer(BitmapBufferAccessMode::Write)
            .map_err(|e| format!("锁定 WinRT 位图缓冲失败：{e}"))?;
        let plane = buffer
            .GetPlaneDescription(0)
            .map_err(|e| format!("读取 WinRT 位图步幅失败：{e}"))?;
        let reference = buffer
            .CreateReference()
            .map_err(|e| format!("获取 WinRT 位图引用失败：{e}"))?;
        let byte_access: IMemoryBufferByteAccess = reference
            .cast()
            .map_err(|e| format!("获取 WinRT 原始像素接口失败：{e}"))?;

        let mut raw_ptr: *mut u8 = std::ptr::null_mut();
        let mut raw_cap: u32 = 0;
        unsafe {
            byte_access
                .GetBuffer(&mut raw_ptr, &mut raw_cap)
                .map_err(|e| format!("访问 WinRT 位图内存失败：{e}"))?;
        }
        let start = plane.StartIndex.max(0) as usize;
        let stride = plane.Stride.max(width) as usize;
        let needed = start
            .checked_add(stride.saturating_mul(height as usize))
            .ok_or_else(|| "WinRT 位图缓冲偏移溢出。".to_string())?;
        if raw_ptr.is_null() || (raw_cap as usize) < needed {
            return Err("WinRT 位图内存容量不足。".into());
        }
        let dst = unsafe {
            std::slice::from_raw_parts_mut(raw_ptr.add(start), stride * (height as usize))
        };
        fill_rows(dst, stride);
    }
    Ok(bitmap)
}

fn recognize_winrt_bitmap(
    engine: &windows::Media::Ocr::OcrEngine,
    bitmap: &windows::Graphics::Imaging::SoftwareBitmap,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("已取消截图识别。".into());
    }
    let op = engine
        .RecognizeAsync(bitmap)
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
}

/// Check whether Windows 10/11 native WinRT `Windows.Media.Ocr` is available on this system.
pub fn winrt_ocr_available() -> bool {
    *WINRT_OCR_AVAILABLE.get_or_init(|| {
        use windows::Media::Ocr::OcrEngine;
        if OcrEngine::TryCreateFromUserProfileLanguages().is_ok() {
            return true;
        }
        OcrEngine::AvailableRecognizerLanguages()
            .map(|langs| langs.Size().unwrap_or(0) > 0)
            .unwrap_or(false)
    })
}

/// Run Windows 10/11 native WinRT `Windows.Media.Ocr` directly on an 8-bit grayscale buffer
/// using `SoftwareBitmap::LockBuffer` zero-copy write and thread-local `OcrEngine` reuse.
pub fn run_winrt_ocr(
    width: i32,
    height: i32,
    gray: &[u8],
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    if width <= 0 || height <= 0 || gray.len() < (width as usize) * (height as usize) {
        return Err("无效的截图区域。".into());
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("已取消截图识别。".into());
    }
    with_thread_winrt_ocr_engine(|engine| {
        let w = width as usize;
        let h = height as usize;
        let bitmap = create_gray8_software_bitmap_with(width, height, |dst, stride| {
            if stride == w {
                dst[..w * h].copy_from_slice(&gray[..w * h]);
            } else {
                for y in 0..h {
                    dst[y * stride..y * stride + w].copy_from_slice(&gray[y * w..(y + 1) * w]);
                }
            }
        })?;
        recognize_winrt_bitmap(engine, &bitmap, cancel)
    })
}

/// Run WinRT `Windows.Media.Ocr` with fused crop + BT.601 grayscale written directly into
/// `SoftwareBitmap::LockBuffer` from [`SharedMonitorSnapshot`]s (zero intermediate 4× BGRA
/// or grayscale `Vec<u8>` buffer!).
pub fn run_winrt_ocr_from_shared_snapshots(
    snapshots: &[SharedMonitorSnapshot],
    bounds: RECT,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    if snapshots.is_empty() {
        return Err("屏幕快照为空，将改用实时截取。".into());
    }
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width < 1 || height < 1 || (width as i64) * (height as i64) > MAX_PIXELS {
        return Err("截图范围过大，请分区域框选。".into());
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("已取消截图识别。".into());
    }

    with_thread_winrt_ocr_engine(|engine| {
        let mut copied_pixels: usize = 0;
        let bitmap = create_gray8_software_bitmap_with(width, height, |dst, stride| {
            dst.fill(255u8);
            for snap in snapshots {
                if snap.width <= 0 || snap.height <= 0 {
                    continue;
                }
                let src_bgra = snap.as_bgra_slice();
                let snap_px = (snap.width as usize).saturating_mul(snap.height as usize);
                if src_bgra.len() < snap_px.saturating_mul(4) {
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
                for row in top..bottom {
                    let src_px_off =
                        ((row - snap.bounds.top) * snap.width + (left - snap.bounds.left)) as usize;
                    let dst_y = (row - bounds.top) as usize;
                    let dst_x = (left - bounds.left) as usize;
                    let dst_row = &mut dst[dst_y * stride + dst_x..dst_y * stride + dst_x + row_len];
                    let src_bytes = &src_bgra[src_px_off * 4..(src_px_off + row_len) * 4];
                    for (d, px) in dst_row.iter_mut().zip(src_bytes.as_chunks::<4>().0) {
                        *d = bgra_pixel_to_gray(px[0], px[1], px[2]);
                    }
                    copied_pixels += row_len;
                }
            }
        })?;
        if copied_pixels == 0 {
            return Err("框选区域未与屏幕快照重叠，将改用实时截取。".into());
        }
        recognize_winrt_bitmap(engine, &bitmap, cancel)
    })
}

/// Run WinRT `Windows.Media.Ocr` directly from an opaque top-down 32-bit BGRA slice using fused
/// BT.601 grayscale conversion directly into `SoftwareBitmap::LockBuffer`.
pub fn run_winrt_ocr_from_bgra(
    width: i32,
    height: i32,
    bgra: &[u8],
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    if width <= 0 || height <= 0 {
        return Err("无效的截图区域。".into());
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "截图缓冲大小溢出。".to_string())?;
    if bgra.len() < expected {
        return Err("无效的截图缓冲长度。".into());
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("已取消截图识别。".into());
    }
    with_thread_winrt_ocr_engine(|engine| {
        let w = width as usize;
        let h = height as usize;
        let bitmap = create_gray8_software_bitmap_with(width, height, |dst, stride| {
            for y in 0..h {
                let src_row = &bgra[y * w * 4..(y + 1) * w * 4];
                let dst_row = &mut dst[y * stride..y * stride + w];
                for (d, px) in dst_row.iter_mut().zip(src_row.as_chunks::<4>().0) {
                    *d = bgra_pixel_to_gray(px[0], px[1], px[2]);
                }
            }
        })?;
        recognize_winrt_bitmap(engine, &bitmap, cancel)
    })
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
// Native WinRT Image File Decoder -> Opaque 32-bit BGRA (Item #6)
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
/// `BitmapDecoder` into opaque top-down 32-bit BGRA `(width, height, bgra)` composited
/// over white, suitable for Vision-LLM PNG encoding and instant grayscale OCR fallback.
pub fn decode_image_bytes_bgra(bytes: &[u8]) -> Result<(i32, i32, Vec<u8>), String> {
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
        let mut bgra = vec![0u8; bgra_len];
        // Fast path: read directly from SoftwareBitmap::LockBuffer (eliminates 2 full-frame copies).
        let locked_ok = (|| -> windows::core::Result<()> {
            use windows::Graphics::Imaging::BitmapBufferAccessMode;
            use windows::Win32::System::WinRT::IMemoryBufferByteAccess;
            let buffer = bgra_bmp.LockBuffer(BitmapBufferAccessMode::Read)?;
            let plane = buffer.GetPlaneDescription(0)?;
            let reference = buffer.CreateReference()?;
            let byte_access: IMemoryBufferByteAccess = reference.cast()?;
            let mut raw_ptr: *mut u8 = std::ptr::null_mut();
            let mut raw_cap: u32 = 0;
            unsafe {
                byte_access.GetBuffer(&mut raw_ptr, &mut raw_cap)?;
            }
            let start = plane.StartIndex.max(0) as usize;
            let row_bytes = (width as usize) * 4;
            let stride = plane.Stride.max(row_bytes as i32) as usize;
            let needed = start.saturating_add(stride.saturating_mul(height as usize));
            if raw_ptr.is_null() || (raw_cap as usize) < needed {
                return Err(windows::core::Error::empty());
            }
            let src = unsafe {
                std::slice::from_raw_parts(raw_ptr.add(start) as *const u8, stride * (height as usize))
            };
            if stride == row_bytes {
                bgra.copy_from_slice(&src[..bgra_len]);
            } else {
                for y in 0..height as usize {
                    bgra[y * row_bytes..(y + 1) * row_bytes]
                        .copy_from_slice(&src[y * stride..y * stride + row_bytes]);
                }
            }
            Ok(())
        })()
        .is_ok();

        if !locked_ok {
            let ibuf =
                Buffer::Create(bgra_len as u32).map_err(|e| format!("无法分配图像缓冲：{e}"))?;
            bgra_bmp
                .CopyToBuffer(&ibuf)
                .map_err(|e| format!("复制图像像素失败：{e}"))?;
            let reader =
                DataReader::FromBuffer(&ibuf).map_err(|e| format!("无法读取图像缓冲：{e}"))?;
            reader
                .ReadBytes(&mut bgra)
                .map_err(|e| format!("读取图像像素失败：{e}"))?;
        }

        for px in bgra.as_chunks_mut::<4>().0 {
            if has_alpha {
                let a = px[3];
                if a == 0 {
                    px[0] = 255;
                    px[1] = 255;
                    px[2] = 255;
                } else if a < 255 {
                    if premultiplied {
                        let inv_a = 255u8 - a;
                        px[0] = px[0].saturating_add(inv_a);
                        px[1] = px[1].saturating_add(inv_a);
                        px[2] = px[2].saturating_add(inv_a);
                    } else {
                        let a32 = a as u32;
                        let inv_a = 255u32 - a32;
                        px[0] = ((px[0] as u32 * a32 + 255 * inv_a + 127) / 255) as u8;
                        px[1] = ((px[1] as u32 * a32 + 255 * inv_a + 127) / 255) as u8;
                        px[2] = ((px[2] as u32 * a32 + 255 * inv_a + 127) / 255) as u8;
                    }
                }
            }
            px[3] = 255;
        }
        Ok((width, height, bgra))
    })();

    if need_uninit {
        unsafe {
            CoUninitialize();
        }
    }
    res
}

/// Decode a local image file (`.png`, `.jpg`, `.jpeg`, `.bmp`, `.webp`, `<= 20 MB`)
/// into opaque top-down 32-bit BGRA `(width, height, bgra)` using native Windows WinRT imaging.
pub fn decode_image_file_bgra(path: &Path) -> Result<(i32, i32, Vec<u8>), String> {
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
    decode_image_bytes_bgra(&bytes)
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
        let offscreen = MonitorSnapshot {
            bounds: rect(1000, 1000, 1100, 1100),
            width: 100,
            height: 100,
            gray: vec![42u8; 100 * 100],
            bgra: Vec::new(),
        };
        assert!(crop_snapshots_bgra_to_gray(&[offscreen], rect(10, 10, 30, 30)).is_err());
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
    fn decode_image_bytes_bgra_composites_transparent_rgba_png_over_white() {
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
        let (w, h, bgra) = decode_image_bytes_bgra(&png).expect("decode transparent PNG");
        assert_eq!((w, h), (4, 1));
        let gray = composite_bgra_over_white_to_gray(&bgra, false);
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

    #[test]
    fn opaque_fast_path_single_alloc_data_uri_and_area_downsampler_work() {
        // 1. Cow::Borrowed zero-copy fast path when every alpha byte is 255
        let opaque_in = [10u8, 20, 30, 255, 40, 50, 60, 255];
        assert!(matches!(
            composite_bgra_over_white_opaque(&opaque_in),
            Cow::Borrowed(_)
        ));
        let alpha_in = [0u8, 0, 0, 128, 40, 50, 60, 255];
        assert!(matches!(
            composite_bgra_over_white_opaque(&alpha_in),
            Cow::Owned(_)
        ));

        // 2. Single-alloc encode_png_data_uri matches base64_encode across all remainder lengths
        for len in 0..=64usize {
            let sample: Vec<u8> = (0..len).map(|i| (i * 37 + 13) as u8).collect();
            let expected = format!("data:image/png;base64,{}", base64_encode(&sample));
            assert_eq!(encode_png_data_uri(&sample), expected);
        }

        // 3. Separable f32 area downsampler: 4x4 (top half 0, bottom half 200) -> 2x2
        let mut img = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4 {
            let v = if y < 2 { 0u8 } else { 200u8 };
            for _ in 0..4 {
                img.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let ds = downsample_bgra_area(&img, 4, 4, 2, 2);
        assert_eq!(ds.len(), 2 * 2 * 4);
        assert_eq!(&ds[0..8], &[0, 0, 0, 255, 0, 0, 0, 255]);
        assert_eq!(&ds[8..16], &[200, 200, 200, 255, 200, 200, 200, 255]);

        // Vertical-only downsample (sw == dw borrows src without copying)
        let ds_v = downsample_bgra_area(&img, 4, 4, 4, 1);
        assert_eq!(ds_v.len(), 4 * 4);
        assert_eq!(&ds_v[0..4], &[100, 100, 100, 255]);
    }

    #[test]
    fn encode_bgra_to_png_roundtrips_alpha_and_downscales_preserving_aspect() {
        // 4x1 straight-alpha BGRA: opaque black, transparent black, 50% black, opaque white
        let bgra = [
            0u8, 0, 0, 255,
            0, 0, 0, 0,
            0, 0, 0, 128,
            255, 255, 255, 255,
        ];
        let png = encode_bgra_to_png_bytes(4, 1, &bgra, 1600).expect("encode PNG");
        assert!(png.starts_with(&PNG_SIGNATURE));
        let (w, h, dec_bgra) = decode_image_bytes_bgra(&png).expect("decode encoded PNG");
        assert_eq!((w, h), (4, 1));
        let gray = composite_bgra_over_white_to_gray(&dec_bgra, false);
        assert_eq!(gray[0], 0);
        assert_eq!(gray[1], 255);
        assert!((gray[2] as i32 - 127).abs() <= 2, "got {}", gray[2]);
        assert_eq!(gray[3], 255);

        let uri = encode_png_data_uri(&png);
        assert!(uri.starts_with("data:image/png;base64,"));

        // Downscaling 600x300 with max_edge=150 -> 150x75
        let big = [40u8, 80, 200, 255].repeat(600 * 300);
        let scaled_png = encode_bgra_to_png_bytes(600, 300, &big, 150).expect("encode scaled PNG");
        assert!(scaled_png.starts_with(&PNG_SIGNATURE));
        let (sw, sh, sbgra) = decode_image_bytes_bgra(&scaled_png).expect("decode scaled PNG");
        assert_eq!((sw, sh), (150, 75));
        let sgray = composite_bgra_over_white_to_gray(&sbgra, false);
        let expected_y = bgra_pixel_to_gray(40, 80, 200);
        assert!((sgray[0] as i32 - expected_y as i32).abs() <= 2);

        // Invalid dimensions / buffer length rejected
        assert!(encode_bgra_to_png_bytes(0, 10, &[], 1600).is_err());
        assert!(encode_bgra_to_png_bytes(4, 4, &[0u8; 16], 1600).is_err());
    }

    #[test]
    fn crop_snapshots_bgra_crops_full_color_and_sets_opaque_alpha() {
        let left_mon = MonitorSnapshotBgra {
            bounds: rect(0, 0, 2, 2),
            width: 2,
            height: 2,
            gray: Vec::new(),
            bgra: [10u8, 20, 30, 0].repeat(4),
        };
        let right_mon = MonitorSnapshotBgra {
            bounds: rect(2, 0, 4, 2),
            width: 2,
            height: 2,
            gray: Vec::new(),
            bgra: [40u8, 50, 60, 0].repeat(4),
        };
        let (w, h, cropped) =
            crop_snapshots_bgra(&[left_mon, right_mon], rect(1, 0, 3, 1)).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(cropped, vec![10, 20, 30, 255, 40, 50, 60, 255]);
        assert!(crop_snapshots_bgra(&[], rect(0, 0, 2, 2)).is_err());
    }

    fn make_test_png_header(width: u32, height: u32, color_type: u8, with_trns: bool) -> Vec<u8> {
        let mut out = Vec::from(PNG_SIGNATURE);
        let push_chunk = |buf: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            buf.extend_from_slice(kind);
            buf.extend_from_slice(data);
            buf.extend_from_slice(&0u32.to_be_bytes());
        };
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]);
        push_chunk(&mut out, b"IHDR", &ihdr);
        if with_trns {
            push_chunk(&mut out, b"tRNS", &[0u8; 2]);
        }
        push_chunk(&mut out, b"IDAT", &[0u8; 4]);
        push_chunk(&mut out, b"IEND", &[]);
        out
    }

    fn make_test_jpeg_sof(width: u16, height: u16, marker: u8) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        // APP0 segment (16 bytes including length)
        out.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        out.extend_from_slice(&[0u8; 14]);
        // SOF0 / SOF2 segment
        out.extend_from_slice(&[0xFF, marker, 0x00, 0x0B, 0x08]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[0x03, 0x01, 0x11, 0x00]);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    #[test]
    fn zero_decode_header_prober_handles_rgb_rgba_trns_png_and_jpeg_sof() {
        // 1. Opaque RGB PNG within max_edge -> direct passthrough
        let rgb_png = make_test_png_header(1200, 800, 2, false);
        let p = probe_encoded_image_header(&rgb_png).expect("probe RGB PNG");
        assert_eq!(p.mime, "image/png");
        assert_eq!((p.width, p.height), (1200, 800));
        assert!(!p.has_alpha);
        assert!(can_passthrough_encoded_image(&rgb_png, 1600).is_some());
        // Over max_edge -> must NOT passthrough (needs downscale)
        assert!(can_passthrough_encoded_image(&rgb_png, 1000).is_none());

        // 2. RGBA PNG (color_type=6) and Grayscale+Alpha (color_type=4) -> fallback to white composite
        let rgba_png = make_test_png_header(400, 300, 6, false);
        assert!(probe_encoded_image_header(&rgba_png).unwrap().has_alpha);
        assert!(can_passthrough_encoded_image(&rgba_png, 1600).is_none());

        let ga_png = make_test_png_header(400, 300, 4, false);
        assert!(probe_encoded_image_header(&ga_png).unwrap().has_alpha);
        assert!(can_passthrough_encoded_image(&ga_png, 1600).is_none());

        // 3. Indexed/RGB PNG with tRNS transparency chunk -> fallback to white composite
        let trns_png = make_test_png_header(400, 300, 3, true);
        assert!(probe_encoded_image_header(&trns_png).unwrap().has_alpha);
        assert!(can_passthrough_encoded_image(&trns_png, 1600).is_none());

        // 4. JPEG SOF0 (baseline) & SOF2 (progressive) -> opaque passthrough
        let jpg0 = make_test_jpeg_sof(1440, 960, 0xC0);
        let pj0 = can_passthrough_encoded_image(&jpg0, 1600).expect("JPEG SOF0 passthrough");
        assert_eq!(pj0.mime, "image/jpeg");
        assert_eq!((pj0.width, pj0.height), (1440, 960));
        assert!(!pj0.has_alpha);
        assert!(can_passthrough_encoded_image(&jpg0, 1280).is_none());

        let jpg2 = make_test_jpeg_sof(800, 600, 0xC2);
        let pj2 = can_passthrough_encoded_image(&jpg2, 1600).expect("JPEG SOF2 passthrough");
        assert_eq!(pj2.mime, "image/jpeg");
        assert_eq!((pj2.width, pj2.height), (800, 600));

        // 5. ImageInput::Encoded zero-decode passthrough returns exact original bytes
        let input = ImageInput::Encoded {
            bytes: jpg2.clone(),
            mime: "image/jpeg",
        };
        let (out_bytes, out_mime) = input.into_encoded_for_vision(1600).unwrap();
        assert_eq!(out_mime, "image/jpeg");
        assert_eq!(out_bytes, jpg2);
    }

    #[test]
    fn fast_wic_jpeg_encoder_roundtrips_and_downscales_cleanly() {
        let bgra = [30u8, 120, 210, 255].repeat(320 * 160);
        let jpg = encode_bgra_to_jpeg_bytes(320, 160, &bgra, 160, 0.92).expect("encode fast JPEG");
        assert!(jpg.starts_with(&JPEG_SOI));
        let probe = probe_encoded_image_header(&jpg).expect("probe encoded JPEG");
        assert_eq!(probe.mime, "image/jpeg");
        assert_eq!((probe.width, probe.height), (160, 80));
        assert!(!probe.has_alpha);

        let (dw, dh, _) = decode_image_bytes_bgra(&jpg).expect("decode WIC JPEG");
        assert_eq!((dw, dh), (160, 80));
    }

    #[test]
    fn shared_dib_section_exposes_hbitmap_readonly_slice_and_crops_consistently() {
        let left_bgra = [10u8, 20, 30, 0].repeat(4);
        let right_bgra = [40u8, 50, 60, 0].repeat(4);
        let d1 = Arc::new(SharedDibSection::from_bgra(2, 2, &left_bgra).expect("create dib 1"));
        let d2 = Arc::new(SharedDibSection::from_bgra(2, 2, &right_bgra).expect("create dib 2"));
        assert!(!d1.hbitmap().0.is_null());
        assert_eq!(d1.as_bgra_slice(), left_bgra.as_slice());

        let snaps = vec![
            SharedMonitorSnapshot {
                bounds: rect(0, 0, 2, 2),
                width: 2,
                height: 2,
                dib: d1,
            },
            SharedMonitorSnapshot {
                bounds: rect(2, 0, 4, 2),
                width: 2,
                height: 2,
                dib: d2,
            },
        ];

        let (cw, ch, cbgra) = crop_shared_snapshots_bgra(&snaps, rect(1, 0, 3, 1)).unwrap();
        assert_eq!((cw, ch), (2, 1));
        assert_eq!(cbgra, vec![10, 20, 30, 255, 40, 50, 60, 255]);

        let (gw, gh, gray) = crop_shared_snapshots_to_gray(&snaps, rect(1, 0, 3, 1)).unwrap();
        assert_eq!((gw, gh), (2, 1));
        assert_eq!(
            gray,
            vec![
                bgra_pixel_to_gray(10, 20, 30),
                bgra_pixel_to_gray(40, 50, 60)
            ]
        );
    }
}
