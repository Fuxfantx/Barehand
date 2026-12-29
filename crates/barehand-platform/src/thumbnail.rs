//! Windows Shell thumbnails for local files.
//!
//! The Shell's thumbnail providers render images and documents without launching their application.
//! Only content thumbnails are returned; files without a provider stay without a preview.

use std::ffi::c_void;
use std::path::Path;

use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{DIBSECTION, DeleteObject, GetObjectW, HBITMAP, HGDIOBJ};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY,
};
use windows::core::PCWSTR;

use crate::system::{shell_apartment, shell_path};

/// A Shell thumbnail as premultiplied RGBA pixels, top row first.
pub struct Thumbnail {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

/// Ask the Windows Shell for a content thumbnail of `path`, fitted into `width`×`height`.
pub fn thumbnail(path: &Path, width: u32, height: u32) -> Result<Thumbnail, String> {
    let wide = shell_path(path)?;
    let _apartment = shell_apartment()?;
    let factory: IShellItemImageFactory = unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
        .map_err(|error| format!("No Shell thumbnail is available: {error}"))?;
    let bitmap = unsafe {
        factory.GetImage(
            SIZE {
                cx: width.clamp(1, 1024) as i32,
                cy: height.clamp(1, 1024) as i32,
            },
            SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT,
        )
    }
    .map_err(|error| format!("No Shell thumbnail is available: {error}"))?;
    let pixels = unsafe { bitmap_pixels(bitmap) };
    unsafe {
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
    }
    pixels
}

unsafe fn bitmap_pixels(bitmap: HBITMAP) -> Result<Thumbnail, String> {
    let mut section = DIBSECTION::default();
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(bitmap.0),
            std::mem::size_of::<DIBSECTION>() as i32,
            Some((&mut section as *mut DIBSECTION).cast::<c_void>()),
        )
    };
    if got != std::mem::size_of::<DIBSECTION>() as i32 {
        return Err("The Shell returned an unreadable thumbnail".to_owned());
    }
    let width = section.dsBmih.biWidth.unsigned_abs() as usize;
    let height = section.dsBmih.biHeight.unsigned_abs() as usize;
    let stride = section.dsBm.bmWidthBytes.max(0) as usize;
    if !(1..=1024).contains(&width)
        || !(1..=1024).contains(&height)
        || section.dsBm.bmWidth != width as i32
        || section.dsBm.bmHeight.unsigned_abs() as usize != height
        || section.dsBmih.biBitCount != 32
        || section.dsBm.bmBits.is_null()
        || stride < width * 4
    {
        return Err("The Shell returned a thumbnail in an unsupported format".to_owned());
    }
    let needed = stride
        .checked_mul(height)
        .ok_or_else(|| "The Shell returned an oversized thumbnail".to_owned())?;
    let source = unsafe { std::slice::from_raw_parts(section.dsBm.bmBits.cast::<u8>(), needed) };
    let pixels = rgba_pixels(source, width, height, stride, section.dsBmih.biHeight < 0);
    Ok(Thumbnail { width, height, pixels })
}

fn rgba_pixels(source: &[u8], width: usize, height: usize, stride: usize, top_down: bool) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(width * height);
    let mut has_alpha = false;
    for y in 0..height {
        let row = if top_down { y } else { height - 1 - y };
        let row = &source[row * stride..row * stride + width * 4];
        for pixel in row.as_chunks::<4>().0 {
            // BGRA as the Shell stores it, RGBA as the renderer wants it.
            pixels.push([pixel[2], pixel[1], pixel[0], pixel[3]]);
            has_alpha |= pixel[3] != 0;
        }
    }
    // Some providers leave all reserved alpha bytes zero. Keep that preview visible.
    if !has_alpha {
        for pixel in &mut pixels {
            pixel[3] = 255;
        }
    }
    pixels.into_flattened()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bgra_with_pitch_orientation_and_reserved_alpha() {
        let mut source = [1, 2, 3, 0, 99, 99, 99, 99, 4, 5, 6, 0, 99, 99, 99, 99];
        assert_eq!(rgba_pixels(&source, 1, 2, 8, false), [6, 5, 4, 255, 3, 2, 1, 255]);
        source[11] = 128;
        assert_eq!(rgba_pixels(&source, 1, 2, 8, true), [3, 2, 1, 0, 6, 5, 4, 128]);
    }

    #[test]
    fn shell_thumbnails_an_image_without_launching_its_app() {
        let root = std::env::temp_dir().join(format!("barehand-thumbnail-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("sample.png");
        let image = image::RgbaImage::from_pixel(64, 64, image::Rgba([210, 30, 20, 255]));
        image.save(&path).unwrap();
        let thumb = thumbnail(&path, 320, 180).unwrap();
        assert!(thumb.width > 0 && thumb.height > 0);
        assert_eq!(thumb.pixels.len(), thumb.width * thumb.height * 4);
        let center = (thumb.height / 2 * thumb.width + thumb.width / 2) * 4;
        assert!(thumb.pixels[center] > 150, "red channel was {}", thumb.pixels[center]);
        assert!(thumb.pixels[center + 1] < 80);
        assert!(thumb.pixels[center + 2] < 80);
        let _ = std::fs::remove_dir_all(root);
    }
}
