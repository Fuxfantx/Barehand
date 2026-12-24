//! Windows Shell thumbnails for local files.
//!
//! The Shell's thumbnail providers render images and documents without launching their application.
//! Only content thumbnails are returned; files without a provider stay without a preview.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, SIZE};
use windows::Win32::Graphics::Gdi::{
    DeleteObject, DIBSECTION, GetObjectW, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_RESIZETOFIT,
    SIIGBF_THUMBNAILONLY,
};

/// A Shell thumbnail as premultiplied RGBA pixels, top row first.
pub struct Thumbnail {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

/// Ask the Windows Shell for a content thumbnail of `path`, fitted into `width`×`height`.
pub fn thumbnail(path: &Path, width: u32, height: u32) -> Result<Thumbnail, String> {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let uninitialize = initialized.is_ok();
    if initialized.is_err() && initialized != RPC_E_CHANGED_MODE {
        return Err(format!(
            "Windows could not start the thumbnail service: {initialized:?}"
        ));
    }
    let result = thumbnail_from_wide(&wide, width, height);
    if uninitialize {
        unsafe { CoUninitialize() };
    }
    result
}

fn thumbnail_from_wide(wide: &[u16], width: u32, height: u32) -> Result<Thumbnail, String> {
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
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
    if got == 0 {
        return Err("The Shell returned an unreadable thumbnail".to_owned());
    }
    let width = section.dsBmih.biWidth.unsigned_abs() as usize;
    let height = section.dsBmih.biHeight.unsigned_abs() as usize;
    let stride = section.dsBm.bmWidthBytes.max(0) as usize;
    if width == 0
        || height == 0
        || section.dsBmih.biBitCount != 32
        || section.dsBm.bmBits.is_null()
        || stride < width * 4
    {
        return Err("The Shell returned a thumbnail in an unsupported format".to_owned());
    }
    let needed = stride
        .checked_mul(height)
        .ok_or_else(|| "The Shell returned an oversized thumbnail".to_owned())?;
    let source = unsafe {
        std::slice::from_raw_parts(section.dsBm.bmBits.cast::<u8>(), needed)
    };
    let mut pixels = Vec::with_capacity(width * height);
    let mut opaque = false;
    let top_down = section.dsBmih.biHeight < 0;
    for y in 0..height {
        let row = if top_down { y } else { height - 1 - y };
        let row = &source[row * stride..row * stride + width * 4];
        for pixel in row.as_chunks::<4>().0 {
            // BGRA as the Shell stores it, RGBA as the renderer wants it.
            pixels.push([pixel[2], pixel[1], pixel[0], pixel[3]]);
            opaque |= pixel[3] != 0;
        }
    }
    // A provider that leaves every alpha byte zero returns a fully transparent picture, not an
    // invisible one: draw it opaque instead of losing the preview.
    if !opaque {
        for pixel in &mut pixels {
            pixel[3] = 255;
        }
    }
    let mut bytes = Vec::with_capacity(width * height * 4);
    for pixel in pixels {
        bytes.extend_from_slice(&pixel);
    }
    let pixels = bytes;
    Ok(Thumbnail {
        width,
        height,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_thumbnails_an_image_without_launching_its_app() {
        let root = std::env::temp_dir().join(format!(
            "barehand-thumbnail-test-{}",
            std::process::id()
        ));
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
