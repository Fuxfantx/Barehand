//! Windows clipboard support for image viewer copies and composer pastes.

use std::path::PathBuf;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT, CF_WAVE};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

/// Read the clipboard's Unicode text, when it has any.
pub fn read_text() -> Result<String, String> {
    let _session = ClipboardSession::open()?;
    read_text_inner()
}

fn read_text_inner() -> Result<String, String> {
    // SAFETY: called while ClipboardSession holds the clipboard open on this thread.
    unsafe {
        let handle =
            GetClipboardData(CF_UNICODETEXT.0 as u32).map_err(|error| format!("The clipboard has no text: {error}"))?;
        let shared = HGLOBAL(handle.0);
        let size = GlobalSize(shared);
        if size == 0 {
            return Ok(String::new());
        }
        let pointer = GlobalLock(shared);
        if pointer.is_null() {
            return Err("The clipboard text could not be read.".to_owned());
        }
        let units = std::slice::from_raw_parts(pointer.cast::<u16>(), size / 2);
        let end = units.iter().position(|unit| *unit == 0).unwrap_or(units.len());
        let text = String::from_utf16_lossy(&units[..end]);
        let _ = GlobalUnlock(shared);
        Ok(text)
    }
}

/// Put an image on the clipboard as a 24-bit device-independent bitmap.
pub fn copy_image(bytes: &[u8]) -> Result<(), String> {
    let image = image::load_from_memory(bytes)
        .map_err(|error| format!("The image could not be decoded: {error}"))?
        .into_rgba8();
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return Err("The image is empty.".to_owned());
    }
    let dib = build_dib(&image);
    // Allocate and populate before clearing the previous clipboard. Only SetClipboardData
    // transfers ownership; every earlier failure must free our allocation.
    // SAFETY: the allocation is held exclusively on this thread, and unlocked before publication.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, dib.len())
            .map_err(|error| format!("The clipboard memory could not be allocated: {error}"))?;
        let result = (|| {
            let pointer = GlobalLock(memory);
            if pointer.is_null() {
                return Err("The clipboard memory could not be locked.".to_owned());
            }
            // SAFETY: `pointer` points at `dib.len()` writable bytes from the allocation above.
            std::ptr::copy_nonoverlapping(dib.as_ptr(), pointer.cast::<u8>(), dib.len());
            let _ = GlobalUnlock(memory);
            // EmptyClipboard needs a window owner when followed by SetClipboardData.
            let owner = windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow();
            OpenClipboard(Some(owner)).map_err(|error| format!("The clipboard could not be opened: {error}"))?;
            let _session = ClipboardSession;
            EmptyClipboard().map_err(|error| format!("The clipboard could not be cleared: {error}"))?;
            // SAFETY: memory is a live HGLOBAL and the system owns it after this succeeds.
            SetClipboardData(CF_DIB.0 as u32, Some(HANDLE(memory.0)))
                .map_err(|error| format!("The image could not be placed on the clipboard: {error}"))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = GlobalFree(Some(memory));
        }
        result
    }
}

/// Build a 24-bit CF_DIB: a 40-byte BITMAPINFOHEADER followed by bottom-up BGR rows padded to
/// four bytes. A 24-bit DIB avoids the alpha ambiguity some Windows consumers have with 32-bit
/// BI_RGB images.
pub(crate) fn build_dib(image: &image::RgbaImage) -> Vec<u8> {
    let (width, height) = image.dimensions();
    let (wide, tall) = (width as usize, height as usize);
    let row = wide * 3;
    let stride = row.next_multiple_of(4);
    let mut out = Vec::with_capacity(40 + stride * tall);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((stride * tall) as u32).to_le_bytes());
    for _ in 0..4 {
        out.extend_from_slice(&0u32.to_le_bytes());
    }
    // Rows are copied bottom-up in one pass per row instead of per channel per pixel.
    for pixels in image.rows().rev() {
        for pixel in pixels {
            out.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
        out.resize(out.len() + (stride - row), 0);
    }
    out
}

/// One selected clipboard format. DIB decoding and encoding must happen *after* the global
/// clipboard lock has been released, on the consumer's media worker.
pub enum Paste {
    Files(Vec<PathBuf>),
    Image(ClipboardImage),
    Wave(Vec<u8>),
    Text(String),
}

pub enum ClipboardImage {
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

/// Read only the highest-priority format. A text-only paste never fetches media, including
/// expensive synthesized Windows bitmap formats for HTML with a text representation.
pub fn read_paste(plain: bool) -> Result<Paste, String> {
    let _session = ClipboardSession::open()?;
    if !plain {
        let files = read_files_inner()?;
        if !files.is_empty() {
            return Ok(Paste::Files(files));
        }
        if let Some(image) = read_native_image() {
            return Ok(Paste::Image(image));
        }
        if let Some(wav) = read_audio_wav_inner() {
            return Ok(Paste::Wave(wav));
        }
    }
    Ok(Paste::Text(read_text_inner().unwrap_or_default()))
}

/// Snapshot of pasteable clipboard content in one open/close session.
pub struct ClipboardContent {
    pub files: Vec<PathBuf>,
    pub image_png: Option<Vec<u8>>,
    pub audio_wav: Option<Vec<u8>>,
    pub text: String,
}

impl ClipboardContent {
    pub fn read() -> Self {
        let Ok(_session) = ClipboardSession::open() else {
            return Self {
                files: Vec::new(),
                image_png: None,
                audio_wav: None,
                text: String::new(),
            };
        };
        let files = read_files_inner().unwrap_or_default();
        let image_png = read_image_png_inner().ok().flatten();
        let audio_wav = read_audio_wav_inner();
        let text = read_text_inner().unwrap_or_default();
        Self {
            files,
            image_png,
            audio_wav,
            text,
        }
    }
}

struct ClipboardSession;

impl ClipboardSession {
    fn open() -> Result<Self, String> {
        // SAFETY: pairing OpenClipboard with CloseClipboard on this thread via Drop.
        unsafe { OpenClipboard(None) }.map_err(|error| format!("The clipboard could not be opened: {error}"))?;
        Ok(Self)
    }
}

impl Drop for ClipboardSession {
    fn drop(&mut self) {
        // SAFETY: this thread opened the clipboard and closes it exactly once.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Read a clipboard global-memory block while the session holds the clipboard open.
fn read_hglobal_bytes(format: u32, limit: usize) -> Result<Vec<u8>, String> {
    // SAFETY: called inside an active ClipboardSession on this thread; handle is borrowed only
    // for the duration of the copy and stays owned by the system.
    unsafe {
        let handle = GetClipboardData(format).map_err(|error| format!("{error}"))?;
        let memory = HGLOBAL(handle.0);
        let size = GlobalSize(memory);
        if size == 0 {
            return Ok(Vec::new());
        }
        if size > limit {
            return Err("Clipboard item exceeds the size limit".into());
        }
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            return Err("The clipboard memory could not be locked.".to_owned());
        }
        let bytes = std::slice::from_raw_parts(pointer.cast::<u8>(), size).to_vec();
        let _ = GlobalUnlock(memory);
        Ok(bytes)
    }
}

/// Full paths placed on the clipboard as `CF_HDROP` (e.g. files copied in Explorer).
pub fn read_files() -> Result<Vec<PathBuf>, String> {
    let _session = ClipboardSession::open()?;
    read_files_inner()
}

fn read_files_inner() -> Result<Vec<PathBuf>, String> {
    // SAFETY: session keeps clipboard open; HGLOBAL is read-only for the calls below.
    unsafe {
        let Ok(handle) = GetClipboardData(CF_HDROP.0 as u32) else {
            return Ok(Vec::new());
        };
        let hdrop = HDROP(handle.0);
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        let mut paths = Vec::new();
        let mut buffer = Vec::new();
        for index in 0..count {
            let length = DragQueryFileW(hdrop, index, None) as usize;
            if length == 0 || length > 32_768 {
                continue;
            }
            buffer.resize(length + 1, 0u16);
            let copied = DragQueryFileW(hdrop, index, Some(&mut buffer)) as usize;
            if copied > 0 {
                use std::os::windows::ffi::OsStringExt;
                paths.push(PathBuf::from(std::ffi::OsString::from_wide(&buffer[..copied])));
            }
        }
        Ok(paths)
    }
}

/// A PNG-encoded image on the clipboard, from native `"PNG"` or `CF_DIB`/`CF_DIBV5`.
pub fn read_image_png() -> Result<Option<Vec<u8>>, String> {
    let _session = ClipboardSession::open()?;
    read_image_png_inner()
}

fn read_native_image() -> Option<ClipboardImage> {
    // SAFETY: session keeps clipboard open while querying registered format and data.
    let png_format = unsafe { windows::Win32::System::DataExchange::RegisterClipboardFormatW(windows_core::w!("PNG")) };
    if png_format != 0
        && let Ok(bytes) = read_hglobal_bytes(png_format, 16 * 1024 * 1024)
        && bytes.starts_with(b"\x89PNG\r\n\x1a\n")
    {
        return Some(ClipboardImage::Png(bytes));
    }
    for format in [CF_DIBV5.0 as u32, CF_DIB.0 as u32] {
        if let Ok(bytes) = read_hglobal_bytes(format, 65 * 1024 * 1024)
            && bytes.len() >= 40
        {
            return Some(ClipboardImage::Dib(bytes));
        }
    }
    None
}

fn read_image_png_inner() -> Result<Option<Vec<u8>>, String> {
    match read_native_image() {
        None => Ok(None),
        Some(ClipboardImage::Png(bytes)) => Ok(Some(bytes)),
        Some(ClipboardImage::Dib(bytes)) => {
            let mut png = Vec::new();
            dib_to_rgba(&bytes)
                .ok_or("Invalid clipboard bitmap")?
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .map_err(|error| format!("The image could not be encoded: {error}"))?;
            Ok(Some(png))
        }
    }
}

/// Raw WAV bytes placed on the clipboard (`CF_WAVE`).
pub fn read_audio_wav() -> Result<Option<Vec<u8>>, String> {
    let _session = ClipboardSession::open()?;
    Ok(read_audio_wav_inner())
}

fn read_audio_wav_inner() -> Option<Vec<u8>> {
    match read_hglobal_bytes(CF_WAVE.0 as u32, 20_000_000) {
        Ok(bytes) if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") => Some(bytes),
        _ => None,
    }
}

/// Decode a packed Windows bitmap without following links to external color profiles.
pub fn dib_to_rgba(dib: &[u8]) -> Option<image::RgbaImage> {
    if dib.len() < 40 {
        return None;
    }
    let u32_at =
        |offset: usize| -> Option<u32> { Some(u32::from_le_bytes(dib.get(offset..offset + 4)?.try_into().ok()?)) };
    let i32_at =
        |offset: usize| -> Option<i32> { Some(i32::from_le_bytes(dib.get(offset..offset + 4)?.try_into().ok()?)) };
    let header_size = u32_at(0)? as usize;
    if header_size < 40 || dib.len() < header_size {
        return None;
    }
    let width = i32_at(4)?;
    let height_signed = i32_at(8)?;
    let planes = u16::from_le_bytes(dib.get(12..14)?.try_into().ok()?);
    let bpp = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?) as usize;
    let compression = u32_at(16)?;
    if width <= 0
        || height_signed == 0
        || planes != 1
        || width as u64 * height_signed.unsigned_abs() as u64 > 67_108_864
    {
        return None;
    }
    let top_down = height_signed < 0;
    let height = height_signed.unsigned_abs() as usize;
    let width = width as usize;
    let masks = match compression {
        0 if matches!(bpp, 8 | 24 | 32) => match bpp {
            32 => (0x00ff_0000, 0x0000_ff00, 0x0000_00ff),
            _ => (0, 0, 0),
        },
        3 if bpp == 32 && (header_size == 40 || header_size >= 52) => (u32_at(40)?, u32_at(44)?, u32_at(48)?),
        _ => return None,
    };
    let palette_start = header_size + if compression == 3 && header_size == 40 { 12 } else { 0 };
    let declared = u32_at(32)? as usize;
    if bpp == 8 && declared > 256 {
        return None;
    }
    let palette_entries = if bpp == 8 && declared == 0 { 256 } else { declared };
    let pixel_offset = palette_start + palette_entries * 4;
    let stride = (width * bpp).div_ceil(32) * 4;
    let pixels_end = pixel_offset + stride * height;
    if pixels_end > dib.len() {
        return None;
    }
    // A BI_RGB DIB has no formal alpha mask. Some producers leave the whole reserved
    // byte plane at zero; others publish BGRA. Decide once, never turn just the transparent
    // pixels opaque. An explicit V3/V4/V5 alpha mask is authoritative even for all-zero alpha.
    let alpha_mask = if compression == 3 && header_size >= 56 {
        u32_at(52)?
    } else if bpp == 32
        && compression == 0
        && dib[pixel_offset..pixels_end]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] != 0)
    {
        0xff00_0000
    } else {
        0
    };
    if compression == 3 {
        let mut occupied = 0;
        for mask in [masks.0, masks.1, masks.2, alpha_mask]
            .into_iter()
            .take(if alpha_mask == 0 { 3 } else { 4 })
        {
            if mask == 0 || mask & occupied != 0 {
                return None;
            }
            let bits = mask >> mask.trailing_zeros();
            if bits & bits.wrapping_add(1) != 0 {
                return None;
            }
            occupied |= mask;
        }
    }
    let mask_shift = |mask: u32| mask.trailing_zeros();
    let extract = |pixel: u32, mask: u32| -> u8 {
        if mask == 0 {
            return 255;
        }
        let shift = mask_shift(mask);
        let bits = (mask >> shift).count_ones();
        let value = (pixel & mask) >> shift;
        if bits == 8 {
            value as u8
        } else {
            ((value as u64 * 255 + ((1u64 << bits) - 1) / 2) / ((1u64 << bits) - 1)) as u8
        }
    };
    let (rm, gm, bm) = masks;
    let mut out = image::RgbaImage::new(width as u32, height as u32);
    for y in 0..height {
        let source_y = if top_down { y } else { height - 1 - y };
        let row = &dib[pixel_offset + source_y * stride..pixel_offset + source_y * stride + stride];
        for x in 0..width {
            let pixel = match bpp {
                8 => {
                    let index = row[x] as usize;
                    if index >= palette_entries {
                        return None;
                    }
                    let base = palette_start + index * 4;
                    let rgb = [dib[base + 2], dib[base + 1], dib[base], 255];
                    out.put_pixel(x as u32, y as u32, image::Rgba(rgb));
                    continue;
                }
                24 => u32::from_le_bytes([row[x * 3], row[x * 3 + 1], row[x * 3 + 2], 0]),
                _ => u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().ok()?),
            };
            let (r, g, b) = if compression == 0 {
                (pixel.to_le_bytes()[2], pixel.to_le_bytes()[1], pixel.to_le_bytes()[0])
            } else {
                (extract(pixel, rm), extract(pixel, gm), extract(pixel, bm))
            };
            let a = extract(pixel, alpha_mask);
            out.put_pixel(x as u32, y as u32, image::Rgba([r, g, b, a]));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_dib_row_is_bottom_up_bgr_and_padded_to_four_bytes() {
        for (width, height) in [(1, 1), (2, 2), (3, 4), (5, 3)] {
            let image = image::RgbaImage::from_fn(width, height, |x, y| {
                image::Rgba([x as u8, y as u8, (x + y) as u8, 255])
            });
            let dib = build_dib(&image);
            let stride = (width as usize * 3).next_multiple_of(4);
            assert_eq!(dib.len(), 40 + stride * height as usize);
            assert_eq!(&dib[0..4], &40u32.to_le_bytes());
            assert_eq!(&dib[4..8], &(width as i32).to_le_bytes());
            assert_eq!(&dib[8..12], &(height as i32).to_le_bytes());
            assert_eq!(&dib[14..16], &24u16.to_le_bytes());
            for row in 0..height {
                // The first stored row is the image's bottom row.
                let y = height - 1 - row;
                let start = 40 + row as usize * stride;
                for x in 0..width {
                    let pixel = &dib[start + x as usize * 3..start + x as usize * 3 + 3];
                    // A DIB stores blue, green, red.
                    assert_eq!(pixel, [(x + y) as u8, y as u8, x as u8], "{width}x{height}");
                }
                assert!(
                    dib[start + width as usize * 3..start + stride].iter().all(|b| *b == 0),
                    "{width}x{height}"
                );
            }
        }
    }

    #[test]
    fn reserved_and_explicit_alpha_are_resolved_for_the_whole_bitmap() {
        let mut dib = build_dib(&image::RgbaImage::new(2, 1));
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        let alpha = |bytes: &[u8]| {
            let decoded = dib_to_rgba(bytes).unwrap();
            [decoded.get_pixel(0, 0)[3], decoded.get_pixel(1, 0)[3]]
        };
        assert_eq!(alpha(&dib), [255, 255]);
        dib[47] = 192;
        assert_eq!(alpha(&dib), [0, 192]);
        dib.truncate(40);
        dib[..4].copy_from_slice(&124u32.to_le_bytes());
        dib[16..20].copy_from_slice(&3u32.to_le_bytes());
        for mask in [0xff0000u32, 0xff00, 0xff, 0xff000000] {
            dib.extend_from_slice(&mask.to_le_bytes());
        }
        dib.resize(132, 0);
        assert_eq!(alpha(&dib), [0, 0]);
        dib[52..56].copy_from_slice(&0xffu32.to_le_bytes());
        assert!(dib_to_rgba(&dib).is_none(), "overlapping blue and alpha masks");
    }

    #[test]
    fn bit32_bi_rgb_dib_decodes_to_rgba() {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&16u32.to_le_bytes());
        dib.resize(40, 0);
        dib.extend_from_slice(&[30, 20, 10, 255].repeat(8));
        let decoded = dib_to_rgba(&dib).unwrap();
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [10, 20, 30, 255]);
    }
}
