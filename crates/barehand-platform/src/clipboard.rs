//! Windows clipboard support for image viewer copies and composer pastes.

use std::path::PathBuf;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT, CF_WAVE};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

/// Observe changes without opening or reading the clipboard. Zero means unavailable.
pub fn sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Read the clipboard's Unicode text, when it has any.
pub fn read_text() -> Result<String, String> {
    let _session = ClipboardSession::open()?;
    read_text_inner()
}

fn read_text_inner() -> Result<String, String> {
    // A producer's HGLOBAL allocation size is not a string length: cap the scan so a block with
    // no NUL terminator cannot make the UI walk gigabytes of memory on a paste.
    const MAX_TEXT_BYTES: usize = 64 * 1024 * 1024;
    // SAFETY: called while ClipboardSession holds the clipboard open on this thread.
    unsafe {
        let handle =
            GetClipboardData(CF_UNICODETEXT.0 as u32).map_err(|error| format!("The clipboard has no text: {error}"))?;
        let shared = HGLOBAL(handle.0);
        let size = GlobalSize(shared);
        if size < 2 {
            return Ok(String::new());
        }
        let pointer = GlobalLock(shared);
        if pointer.is_null() {
            return Err("The clipboard text could not be read.".to_owned());
        }
        let units = std::slice::from_raw_parts(pointer.cast::<u16>(), size.min(MAX_TEXT_BYTES) / 2);
        let text = match units.iter().position(|unit| *unit == 0) {
            Some(end) => Ok(String::from_utf16_lossy(&units[..end])),
            None if size <= MAX_TEXT_BYTES => Ok(String::from_utf16_lossy(units)),
            None => Err("Clipboard text exceeds 64 MiB. Copy a smaller selection.".into()),
        };
        let _ = GlobalUnlock(shared);
        text
    }
}

/// An owned, unlocked DIB. Dropping a cancelled copy frees it without touching the clipboard.
pub struct PreparedImage(HGLOBAL);

// SAFETY: a movable global allocation belongs to the process, not an apartment or thread.
// Only the unique owner can publish/free it, and no locked pointer escapes preparation.
unsafe impl Send for PreparedImage {}

impl Drop for PreparedImage {
    fn drop(&mut self) {
        let _ = unsafe { GlobalFree(Some(self.0)) };
    }
}

impl PreparedImage {
    /// Publish a worker result only if no newer clipboard operation or loss of focus intervened.
    pub fn copy_if_unchanged(self, expected: u32) -> Result<bool, String> {
        if expected == 0 {
            return Ok(false);
        }
        // EmptyClipboard with a null owner would discard the old data and prevent publication.
        let owner = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow() };
        if owner.0.is_null() || unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } != owner {
            return Ok(false);
        }
        // SAFETY: this thread owns the active window and closes the clipboard on every exit.
        unsafe {
            OpenClipboard(Some(owner)).map_err(|error| format!("The clipboard could not be opened: {error}"))?;
            let _session = ClipboardSession;
            // The check and EmptyClipboard must be in the same open session.
            if expected != sequence_number() {
                return Ok(false);
            }
            EmptyClipboard().map_err(|error| format!("The clipboard could not be cleared: {error}"))?;
            SetClipboardData(CF_DIB.0 as u32, Some(HANDLE(self.0.0)))
                .map_err(|error| format!("The image could not be placed on the clipboard: {error}"))?;
            // Only a successful SetClipboardData transfers ownership to Windows.
            std::mem::forget(self);
        }
        Ok(true)
    }
}

/// Decode and encode directly into the final global allocation, suitable for a media worker.
pub fn prepare_image(bytes: &[u8]) -> Result<PreparedImage, String> {
    let image = image::load_from_memory(bytes).map_err(|error| format!("The image could not be decoded: {error}"))?;
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err("The image has invalid dimensions.".into());
    }
    let stride = (width as usize * 3).next_multiple_of(4);
    let size = stride * height as usize;
    if size > u32::MAX as usize {
        return Err("The image is too large for a clipboard bitmap.".into());
    }
    // Preserve the decoder's RGB/RGBA storage where possible; alpha is not part of a 24-bit DIB.
    let (pixels, channels) = match image {
        image::DynamicImage::ImageRgba8(rgba) => (rgba.into_raw(), 4),
        other => (other.into_rgb8().into_raw(), 3),
    };
    // SAFETY: the allocation is zeroed (including header fields and row padding) and exclusively
    // owned. The locked slice never escapes, and the HGLOBAL is unlocked before it can be sent.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 40 + size)
            .map_err(|error| format!("The clipboard memory could not be allocated: {error}"))?;
        let prepared = PreparedImage(memory);
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            return Err("The clipboard memory could not be locked.".to_owned());
        }
        let out = std::slice::from_raw_parts_mut(pointer.cast::<u8>(), 40 + size);
        write_dib(out, width, height, &pixels, channels);
        let _ = GlobalUnlock(memory);
        Ok(prepared)
    }
}

/// Write a BITMAPINFOHEADER and bottom-up BGR rows into a zeroed, DWORD-padded buffer.
fn write_dib(out: &mut [u8], width: u32, height: u32, pixels: &[u8], channels: usize) {
    let size = out.len() - 40;
    out[..4].copy_from_slice(&40u32.to_le_bytes());
    out[4..8].copy_from_slice(&width.to_le_bytes());
    out[8..12].copy_from_slice(&height.to_le_bytes());
    out[12..14].copy_from_slice(&1u16.to_le_bytes());
    out[14..16].copy_from_slice(&24u16.to_le_bytes());
    out[20..24].copy_from_slice(&(size as u32).to_le_bytes());
    let rows = pixels.chunks_exact(width as usize * channels).rev();
    for (dst, src) in out[40..].chunks_exact_mut(size / height as usize).zip(rows) {
        for (bgr, rgb) in dst.as_chunks_mut::<3>().0.iter_mut().zip(src.chunks_exact(channels)) {
            *bgr = [rgb[2], rgb[1], rgb[0]];
        }
    }
}

/// Large formats can require another program to render the data on demand.
/// Queue a generation, never a borrowed clipboard handle. When Windows cannot
/// report a generation, capture the original bytes before closing the clipboard.
pub enum Media<T> {
    Captured(T),
    Deferred(std::num::NonZeroU32),
}

impl<T> Media<T> {
    fn select(available: bool, read: impl FnOnce() -> Option<T>) -> Option<Self> {
        if !available {
            return None;
        }
        match std::num::NonZeroU32::new(sequence_number()) {
            Some(generation) => Some(Self::Deferred(generation)),
            None => read().map(Self::Captured),
        }
    }

    fn load(self, read: impl FnOnce() -> Option<T>) -> Result<T, String> {
        match self {
            Self::Captured(value) => Ok(value),
            Self::Deferred(generation) => {
                let _session = ClipboardSession::open()?;
                if sequence_number() != generation.get() {
                    return Err("The clipboard changed. Copy the attachment and paste again.".into());
                }
                read().ok_or_else(|| "The clipboard attachment is invalid or too large.".to_owned())
            }
        }
    }
}

impl Media<ClipboardImage> {
    /// Materialize before decoding, on the attachment worker.
    pub fn image(self) -> Result<ClipboardImage, String> {
        self.load(read_native_image)
    }
}

impl Media<Vec<u8>> {
    /// Materialize before writing the local audio file, on the attachment worker.
    pub fn wave(self) -> Result<Vec<u8>, String> {
        self.load(read_audio_wav_inner)
    }
}

pub enum Paste {
    Files(Vec<PathBuf>),
    Image(Media<ClipboardImage>),
    Wave(Media<Vec<u8>>),
    Text(String),
}

pub enum ClipboardImage {
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

fn png_format() -> u32 {
    static PNG: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *PNG.get_or_init(|| unsafe {
        windows::Win32::System::DataExchange::RegisterClipboardFormatW(windows_core::w!("PNG"))
    })
}

fn available(format: u32) -> bool {
    format != 0 && unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

/// Read only the highest-priority format. A text-only paste never fetches media, including
/// expensive synthesized Windows bitmap formats for HTML with a text representation.
pub fn read_paste(plain: bool, max_files: usize) -> Result<Paste, String> {
    let _session = ClipboardSession::open()?;
    if !plain {
        if available(CF_HDROP.0 as u32) {
            let files = read_files_inner(max_files)?;
            if !files.is_empty() {
                return Ok(Paste::Files(files));
            }
        }
        let image = available(png_format()) || available(CF_DIBV5.0 as u32) || available(CF_DIB.0 as u32);
        if let Some(image) = Media::select(image, read_native_image) {
            return Ok(Paste::Image(image));
        }
        if let Some(wav) = Media::select(available(CF_WAVE.0 as u32), read_audio_wav_inner) {
            return Ok(Paste::Wave(wav));
        }
    }
    if !available(CF_UNICODETEXT.0 as u32) {
        return Ok(Paste::Text(String::new()));
    }
    let text = read_text_inner()?;
    // Browsers may put only the label in CF_UNICODETEXT. A plain paste must
    // still give exactly that text, and must not request delayed HTML data.
    if !plain && !text.is_empty() && text.len() <= 8192 && !text.contains(['\r', '\n']) {
        // SAFETY: register a static NUL-terminated name while the session owns the clipboard.
        let html =
            unsafe { windows::Win32::System::DataExchange::RegisterClipboardFormatW(windows_core::w!("HTML Format")) };
        if html != 0
            && let Some(bytes) = read_hglobal_bytes(html, 128 * 1024)
            && let Some(url) = copied_link(&bytes, &text)
        {
            return Ok(Paste::Text(url));
        }
    }
    Ok(Paste::Text(text))
}

/// Recognize a single, text-only anchor in the Windows CF_HTML fragment. Don't
/// guess from SourceURL, surrounding HTML, mixed selections or nested markup.
fn copied_link(bytes: &[u8], text: &str) -> Option<String> {
    let header = bytes.get(..bytes.iter().position(|&b| b == b'<')?)?;
    let header = std::str::from_utf8(header).ok()?;
    let offset = |name: &str| {
        header
            .lines()
            .find_map(|line| line.strip_prefix(name))?
            .trim()
            .parse::<usize>()
            .ok()
    };
    let fragment = bytes.get(offset("StartFragment:")?..offset("EndFragment:")?)?;
    let (tag, label) = std::str::from_utf8(fragment).ok()?.trim().split_once('>')?;
    let label = label.strip_suffix("</a>")?.trim();
    if label.is_empty() || label.contains('<') || label.replace("&amp;", "&") != text.trim() {
        return None;
    }
    let mut attrs = tag.strip_prefix("<a")?;
    let mut href = None;
    while !attrs.trim().is_empty() {
        if !attrs.starts_with(char::is_whitespace) {
            return None;
        }
        let (name, value) = attrs.trim_start().split_once('=')?;
        let value = value.trim_start();
        let quote = value.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
        let (value, rest) = value[1..].split_once(quote)?;
        if name.trim_end().eq_ignore_ascii_case("href") && href.replace(value).is_some() {
            return None;
        }
        attrs = rest;
    }
    let url = href?.replace("&amp;", "&");
    let mail = url.len() > 7 && url.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("mailto:"));
    (url != text.trim()
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
        && (mail || crate::system::is_web_address(&url)))
    .then_some(url)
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
fn read_hglobal_bytes(format: u32, limit: usize) -> Option<Vec<u8>> {
    // SAFETY: called inside an active ClipboardSession on this thread; handle is borrowed only
    // for the duration of the copy and stays owned by the system.
    unsafe {
        // Missing optional formats are normal. Don't format a system error for each probe.
        let memory = HGLOBAL(GetClipboardData(format).ok()?.0);
        let size = GlobalSize(memory);
        if size == 0 || size > limit {
            return None;
        }
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(pointer.cast::<u8>(), size).to_vec();
        let _ = GlobalUnlock(memory);
        Some(bytes)
    }
}

/// Full paths placed on the clipboard as `CF_HDROP` (e.g. files copied in Explorer).
fn read_files_inner(limit: usize) -> Result<Vec<PathBuf>, String> {
    // SAFETY: session keeps clipboard open; HGLOBAL is read-only for the calls below.
    unsafe {
        let Ok(handle) = GetClipboardData(CF_HDROP.0 as u32) else {
            return Ok(Vec::new());
        };
        let hdrop = HDROP(handle.0);
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        // DragQueryFileW walks the list for each index. Reject the entire batch
        // before doing that work while the UI thread holds the global clipboard.
        if count as usize > limit {
            return Err("Too many files to paste. Try a smaller batch.".into());
        }
        let mut paths = Vec::with_capacity(count as usize);
        let mut buffer = Vec::new();
        for index in 0..count {
            let length = DragQueryFileW(hdrop, index, None) as usize;
            if length == 0 || length > 32_768 {
                return Err("Invalid file path on the clipboard.".into());
            }
            buffer.resize(length + 1, 0u16);
            let copied = DragQueryFileW(hdrop, index, Some(&mut buffer)) as usize;
            if copied != length {
                return Err("The clipboard file list could not be read in full.".into());
            }
            use std::os::windows::ffi::OsStringExt;
            paths.push(PathBuf::from(std::ffi::OsString::from_wide(&buffer[..copied])));
        }
        Ok(paths)
    }
}

fn read_native_image() -> Option<ClipboardImage> {
    let png_format = png_format();
    if png_format != 0
        && let Some(bytes) = read_hglobal_bytes(png_format, 16 * 1024 * 1024)
        && bytes.starts_with(b"\x89PNG\r\n\x1a\n")
    {
        return Some(ClipboardImage::Png(bytes));
    }
    for format in [CF_DIBV5.0 as u32, CF_DIB.0 as u32] {
        if let Some(bytes) = read_hglobal_bytes(format, 65 * 1024 * 1024)
            && bytes.len() >= 40
        {
            return Some(ClipboardImage::Dib(bytes));
        }
    }
    None
}

fn read_audio_wav_inner() -> Option<Vec<u8>> {
    match read_hglobal_bytes(CF_WAVE.0 as u32, 20_000_000) {
        Some(bytes) if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") => Some(bytes),
        _ => None,
    }
}

/// Decode a packed Windows bitmap without following links to external color profiles.
pub fn dib_to_rgba(dib: &[u8]) -> Option<image::RgbaImage> {
    dib_to_rgba_with_limits(dib, u32::MAX, u64::MAX)
}

/// Bound the expanded pixel buffer before scanning alpha or allocating RGBA storage.
pub fn dib_to_rgba_with_limits(dib: &[u8], max_edge: u32, max_pixels: u64) -> Option<image::RgbaImage> {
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
        || width as u32 > max_edge
        || height_signed.unsigned_abs() > max_edge
        || width as u64 * u64::from(height_signed.unsigned_abs()) > max_pixels.min(67_108_864)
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
    let extract = |pixel: u32, mask: u32| -> u8 {
        if mask == 0 {
            return 255;
        }
        let shift = mask.trailing_zeros();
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
    let palette = dib[palette_start..pixel_offset].as_chunks::<4>().0;
    let mut rows = dib[pixel_offset..pixels_end].chunks_exact(stride);
    for dest in out.rows_mut() {
        let row = if top_down { rows.next()? } else { rows.next_back()? };
        // Dispatch once per scanline. Zipping with the output skips DWORD padding.
        match bpp {
            8 => {
                for (pixel, &index) in dest.zip(row) {
                    let &[b, g, r, _] = palette.get(usize::from(index))?;
                    pixel.0 = [r, g, b, 255];
                }
            }
            24 => {
                for (pixel, &[b, g, r]) in dest.zip(row.as_chunks::<3>().0) {
                    pixel.0 = [r, g, b, 255];
                }
            }
            _ if compression == 0 => {
                for (pixel, &[b, g, r, a]) in dest.zip(row.as_chunks::<4>().0) {
                    pixel.0 = [r, g, b, if alpha_mask == 0 { 255 } else { a }];
                }
            }
            _ => {
                for (pixel, &bytes) in dest.zip(row.as_chunks::<4>().0) {
                    let value = u32::from_le_bytes(bytes);
                    pixel.0 = [rm, gm, bm, alpha_mask].map(|mask| extract(value, mask));
                }
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_only_substitutes_a_single_matching_hyperlink() {
        let paste = |fragment: &str| {
            let header = "StartFragment:00000000\r\nEndFragment:00000000\r\n<!--StartFragment-->";
            let n = header.len();
            let html = format!(
                "StartFragment:{n:08}\r\nEndFragment:{:08}\r\n<!--StartFragment-->{fragment}<!--EndFragment-->",
                n + fragment.len()
            );
            copied_link(html.as_bytes(), "搜索 & docs")
        };
        let link = r#"<a title="hello" href="https://example.org/?a=1&amp;b=2">搜索 &amp; docs</a>"#;
        assert_eq!(paste(link).as_deref(), Some("https://example.org/?a=1&b=2"));
        assert!(paste(&format!("{link}{link}")).is_none());
        assert!(paste(&link.replace("docs", "other")).is_none());
        assert!(paste(&link.replace("https:", "file:")).is_none());
        assert!(paste(&link.replace("title", "href")).is_none());
        assert!(copied_link(b"StartFragment:100\nEndFragment:4\n<a>", "test").is_none());
    }

    fn build_dib(image: &image::RgbaImage) -> Vec<u8> {
        let (width, height) = image.dimensions();
        let stride = (width as usize * 3).next_multiple_of(4);
        let mut out = vec![0; 40 + stride * height as usize];
        write_dib(&mut out, width, height, image.as_raw(), 4);
        out
    }

    #[test]
    fn worker_prepares_rgb_and_rgba_without_opening_the_clipboard() {
        for channels in [3, 4] {
            let prepared = std::thread::spawn(move || {
                let image = image::RgbaImage::from_fn(3, 2, |x, y| image::Rgba([10 + x as u8, 20 + y as u8, 30, 88]));
                let expected = build_dib(&image);
                let mut image = image::DynamicImage::ImageRgba8(image);
                if channels == 3 {
                    image = image.into_rgb8().into();
                }
                let mut encoded = std::io::Cursor::new(Vec::new());
                image.write_to(&mut encoded, image::ImageFormat::Png).unwrap();
                (prepare_image(encoded.get_ref()).unwrap(), expected)
            });
            let (prepared, expected) = prepared.join().unwrap();
            // Inspect only our private, still-unpublished allocation.
            unsafe {
                let ptr = GlobalLock(prepared.0);
                assert!(!ptr.is_null());
                assert_eq!(std::slice::from_raw_parts(ptr.cast::<u8>(), expected.len()), expected);
                let _ = GlobalUnlock(prepared.0);
            }
            assert!(!prepared.copy_if_unchanged(0).unwrap());
        }
        assert!(prepare_image(b"invalid").is_err());
    }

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

    #[test]
    fn dib_palette_bounds_top_down_orientation_and_bitfield_masks_are_checked() {
        // 8-bit top-down 2x2 image: 40-byte BITMAPINFOHEADER + 2 palette entries + two 4-byte rows.
        let mut pal = vec![0u8; 56];
        pal[0..4].copy_from_slice(&40u32.to_le_bytes());
        pal[4..8].copy_from_slice(&2i32.to_le_bytes());
        pal[8..12].copy_from_slice(&(-2i32).to_le_bytes()); // top-down
        pal[12..14].copy_from_slice(&1u16.to_le_bytes());
        pal[14..16].copy_from_slice(&8u16.to_le_bytes());
        pal[20..24].copy_from_slice(&8u32.to_le_bytes()); // sizeImage
        pal[32..36].copy_from_slice(&2u32.to_le_bytes()); // clrUsed = 2
        pal[40..44].copy_from_slice(&[10, 20, 30, 0]); // palette 0: BGR
        pal[44..48].copy_from_slice(&[40, 50, 60, 0]); // palette 1: BGR
        pal[52..56].copy_from_slice(&[1, 1, 0, 0]); // row 1 uses palette 1
        assert!(dib_to_rgba(&pal[..55]).is_none(), "truncated last row");
        pal[52] = 2; // palette index 2 is outside clrUsed = 2
        assert!(dib_to_rgba(&pal).is_none());
        pal[52] = 1;
        assert!(dib_to_rgba_with_limits(&pal, 1, 4).is_none());
        assert!(dib_to_rgba_with_limits(&pal, 2, 3).is_none());
        let decoded = dib_to_rgba_with_limits(&pal, 2, 4).expect("valid 2-entry top-down palette");
        assert_eq!(decoded.get_pixel(0, 0).0, [30, 20, 10, 255]);
        assert_eq!(decoded.get_pixel(0, 1).0, [60, 50, 40, 255]);

        // 32-bit BI_BITFIELDS with non-contiguous red mask is rejected.
        let mut bf = vec![0u8; 56];
        bf[0..4].copy_from_slice(&40u32.to_le_bytes());
        bf[4..8].copy_from_slice(&1i32.to_le_bytes());
        bf[8..12].copy_from_slice(&1i32.to_le_bytes());
        bf[12..14].copy_from_slice(&1u16.to_le_bytes());
        bf[14..16].copy_from_slice(&32u16.to_le_bytes());
        bf[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        bf[20..24].copy_from_slice(&4u32.to_le_bytes());
        bf[40..44].copy_from_slice(&0x0011_0000u32.to_le_bytes()); // non-contiguous red mask
        bf[44..48].copy_from_slice(&0x0000_ff00u32.to_le_bytes());
        bf[48..52].copy_from_slice(&0x0000_00ffu32.to_le_bytes());
        assert!(dib_to_rgba(&bf).is_none());
    }
}
