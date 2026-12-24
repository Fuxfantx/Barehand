//! Windows clipboard support for image viewer copies.

use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};

/// Read the clipboard's Unicode text, when it has any.
pub fn read_text() -> Result<String, String> {
    // SAFETY: the clipboard is opened and closed on this thread; the returned handle stays owned
    // by the system and is only read while the clipboard is open.
    unsafe {
        OpenClipboard(None)
            .map_err(|error| format!("The clipboard could not be opened: {error}"))?;
        let result: Result<String, String> = (|| {
            let handle =
                GetClipboardData(CF_UNICODETEXT.0 as u32).map_err(|error| {
                    format!("The clipboard has no text: {error}")
                })?;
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
            let end = units
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(units.len());
            let text = String::from_utf16_lossy(&units[..end]);
            let _ = GlobalUnlock(shared);
            Ok(text)
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Put an image on the clipboard as a 24-bit device-independent bitmap.
pub fn copy_image(bytes: &[u8]) -> Result<(), String> {
    let image = image::load_from_memory(bytes)
        .map_err(|error| format!("The image could not be decoded: {error}"))?
        .to_rgba8();
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return Err("The image is empty.".to_owned());
    }
    let dib = build_dib(&image);
    // SAFETY: the clipboard is opened, filled and closed on this thread; the system takes ownership
    // of the HGLOBAL when SetClipboardData succeeds.
    unsafe {
        OpenClipboard(None).map_err(|error| format!("The clipboard could not be opened: {error}"))?;
        let result = (|| {
            EmptyClipboard()
                .map_err(|error| format!("The clipboard could not be cleared: {error}"))?;
            let memory = GlobalAlloc(GMEM_MOVEABLE, dib.len())
                .map_err(|error| format!("The clipboard memory could not be allocated: {error}"))?;
            let pointer = GlobalLock(memory);
            if pointer.is_null() {
                return Err("The clipboard memory could not be locked.".to_owned());
            }
            // SAFETY: `pointer` points at `dib.len()` writable bytes from the allocation above.
            std::ptr::copy_nonoverlapping(dib.as_ptr(), pointer.cast::<u8>(), dib.len());
            let _ = GlobalUnlock(memory);
            // SAFETY: memory is a live HGLOBAL and the system owns it after this succeeds.
            SetClipboardData(CF_DIB.0 as u32, Some(HANDLE(memory.0)))
                .map_err(|error| format!("The image could not be placed on the clipboard: {error}"))?;
            Ok(())
        })();
        let _ = CloseClipboard();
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
    for y in (0..tall).rev() {
        for pixel in image.pixels().skip(y * wide).take(wide) {
            out.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
        out.resize(out.len() + (stride - row), 0);
    }
    out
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
}
