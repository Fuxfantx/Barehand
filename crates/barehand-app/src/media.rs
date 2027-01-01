//! Bounded raster decoding and Markdown destinations shared by the log and local documents.
use crate::math_render::restore_code_dollars;
use pulldown_cmark::Event;
use std::io::Cursor;
use std::path::PathBuf;

pub(crate) const MAX_DECODE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_DECODE_EDGE: u32 = 8192;
pub(crate) const MAX_DECODE_PIXELS: u64 = 16_000_000;
const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;

/// Header/dimension/output checks precede allocating the decoded pixel buffer. Decoder
/// max_alloc additionally bounds codec scratch memory on a best-effort basis.
pub(crate) fn decode_image(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    use image::ImageDecoder;
    if bytes.len() > MAX_DECODE_BYTES {
        return Err("Image exceeds the size limit".into());
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "Could not read this image")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_EDGE);
    limits.max_image_height = Some(MAX_DECODE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .map_err(|_| "Could not decode this image within limits")?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > MAX_DECODE_PIXELS
        || decoder.total_bytes() > MAX_DECODE_ALLOC
    {
        return Err("Image dimensions exceed the limit".into());
    }
    image::DynamicImage::from_decoder(decoder).map_err(|_| "Could not decode this image".into())
}

pub(crate) fn preview_pixels(image: &image::DynamicImage, max: u32) -> image::RgbaImage {
    if image.width() > max || image.height() > max {
        image.thumbnail(max, max).into_rgba8()
    } else {
        image.to_rgba8()
    }
}

pub(crate) fn is_local_link_syntax(url: &str) -> bool {
    let raw = url.trim();
    if raw.is_empty() || raw.starts_with('#') || raw.starts_with("//") {
        return false;
    }
    if raw.get(..5).is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:")) {
        return true;
    }
    let raw = raw.split(['#', '?']).next().unwrap_or(raw);
    !raw.is_empty() && !has_non_drive_scheme(raw)
}

/// Decode just the link, never the filesystem directory it is relative to.
pub(crate) fn local_link_source(url: &str) -> Option<PathBuf> {
    let raw = url.trim();
    if !is_local_link_syntax(raw) {
        return None;
    }
    barehand_platform::system::decode_link_path(raw)
}

fn has_non_drive_scheme(url: &str) -> bool {
    let bytes = url.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\') {
        return false;
    }
    let Some(colon) = url.find(':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    let scheme = &url[..colon];
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

pub(crate) fn collect_image_alt<'a, I>(events: &mut I) -> String
where
    I: Iterator<Item = Event<'a>>,
{
    let mut alt = String::new();
    let mut depth = 1usize;
    for event in events.by_ref() {
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Event::Text(text) => alt.push_str(&text),
            Event::Code(text) => alt.push_str(&restore_code_dollars(&text)),
            Event::SoftBreak | Event::HardBreak => alt.push(' '),
            _ => {}
        }
    }
    alt
}

pub(crate) fn encode_png(pixels: &image::RgbaImage) -> Option<Vec<u8>> {
    use image::ImageEncoder;
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(pixels, pixels.width(), pixels.height(), image::ExtendedColorType::Rgba8)
        .ok()?;
    Some(png)
}
