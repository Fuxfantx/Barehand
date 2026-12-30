//! Local Markdown images belong to the reply that showed them. Only the small, decoded
//! preview survives a missing or reused source path; the session never copies the source.

use super::attachments::{
    LoadedImage, MAX_DECODE_BYTES, PREVIEW_PIXELS, color_image_from_rgba, decode_image, preview_pixels,
};
use super::file_links;
use barehand_core::paths::atomic_replace;
use image::{DynamicImage, ImageEncoder};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

const DIRECTORY: &str = "reply-thumbnails";
const MAX_PNG: usize = PREVIEW_PIXELS as usize * PREVIEW_PIXELS as usize * 4 + 8192;

#[derive(Clone)]
pub(super) struct ReplyImage {
    pub source: PathBuf,
    thumbnail: PathBuf,
    cwd: PathBuf,
}

fn plain(path: &Path, directory: bool) -> bool {
    path.symlink_metadata().is_ok_and(|m| {
        m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 && if directory { m.is_dir() } else { m.is_file() }
    })
}

fn read_thumbnail(path: &Path) -> Option<(Vec<u8>, DynamicImage)> {
    if !plain(path, false) {
        return None;
    }
    let bytes = crate::read_bounded(path, MAX_PNG).ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(PREVIEW_PIXELS);
    limits.max_image_height = Some(PREVIEW_PIXELS);
    limits.max_alloc = Some(4 * MAX_PNG as u64);
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(&bytes), image::ImageFormat::Png);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    Some((bytes, image))
}

fn save_thumbnail(path: &Path, pixels: &image::RgbaImage) {
    let Some(folder) = path.parent() else { return };
    // Only create the leaf. A late worker must not recreate a session moved to Trash.
    if !folder.parent().is_some_and(|session| plain(session, true)) {
        return;
    }
    if !plain(folder, true) && fs::create_dir(folder).is_err() {
        return;
    }
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
    {
        return;
    }
    let mut png = Vec::new();
    if image::codecs::png::PngEncoder::new(&mut png)
        .write_image(pixels, pixels.width(), pixels.height(), image::ExtendedColorType::Rgba8)
        .is_ok()
        && png.len() <= MAX_PNG
    {
        let _ = atomic_replace(path, &png);
    }
}

/// Stable across process restarts and branch copies. The link never becomes a filename.
pub(super) fn thumbnail_path(session: &Path, number: usize, user_stamp: u64, link: &str) -> PathBuf {
    let key = user_stamp
        .to_le_bytes()
        .into_iter()
        .chain(link.bytes())
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        });
    session.join(DIRECTORY).join(format!("{number}-{key:016x}.png"))
}

impl ReplyImage {
    pub fn new(thumbnail: PathBuf, source: PathBuf, cwd: &Path) -> Self {
        Self {
            source,
            thumbnail,
            cwd: cwd.to_owned(),
        }
    }

    fn cached(&self) -> Option<(Vec<u8>, DynamicImage)> {
        let dir = self.thumbnail.parent()?;
        if !plain(dir.parent()?, true) || !plain(dir, true) {
            return None;
        }
        read_thumbnail(&self.thumbnail)
    }

    fn original(&self) -> Result<(Vec<u8>, DynamicImage), String> {
        let session = self
            .thumbnail
            .parent()
            .and_then(Path::parent)
            .ok_or("Invalid session folder")?;
        let home = session
            .parent()
            .and_then(Path::parent)
            .ok_or("Invalid session folder")?;
        let roots = file_links::roots(Some(&self.cwd), Some(session), home);
        let primary = self.cwd.join(&self.source);
        let path = if primary.is_absolute() && !file_links::link_outside_roots(&primary, &roots) {
            file_links::resolve_file(&primary, &roots, false)
        } else {
            Err(file_links::RevealError::Outside)
        };
        let path = path
            .or_else(|error| {
                let candidate = file_links::session_candidate(&self.source, session).ok_or(error)?;
                file_links::session_fallback(&primary, &candidate, session).ok_or(error)
            })
            .map_err(|e| e.message().0)?;
        let bytes = crate::read_bounded(&path, MAX_DECODE_BYTES)?;
        let image = decode_image(&bytes)?;
        Ok((bytes, image))
    }

    pub fn preview(&self, max: u32) -> Result<egui::ColorImage, String> {
        let pixels = if let Some((_, image)) = self.cached() {
            image.into_rgba8()
        } else {
            let (_, source) = self.original()?;
            let pixels = preview_pixels(&source, PREVIEW_PIXELS);
            save_thumbnail(&self.thumbnail, &pixels);
            pixels
        };
        let pixels = if pixels.width().max(pixels.height()) > max {
            DynamicImage::ImageRgba8(pixels).thumbnail(max, max).into_rgba8()
        } else {
            pixels
        };
        Ok(color_image_from_rgba(pixels))
    }

    /// Only offer the current full-size file if it still produces this preview.
    pub fn open(&self, max: u32) -> Result<LoadedImage, String> {
        let cached = self.cached();
        let original = self.original();
        if let Some((bytes, preview)) = cached
            && !original
                .as_ref()
                .is_ok_and(|(_, full)| preview.as_rgba8() == Some(&preview_pixels(full, PREVIEW_PIXELS)))
        {
            return Ok(LoadedImage::new(bytes.into(), preview, max, true));
        }
        original.map(|(bytes, image)| LoadedImage::new(bytes.into(), image, max, false))
    }
}

fn visit(session: &Path, mut f: impl FnMut(usize, PathBuf)) {
    let dir = session.join(DIRECTORY);
    if !plain(session, true) || !plain(&dir, true) {
        return;
    }
    let Ok(files) = fs::read_dir(dir) else { return };
    for entry in files.flatten() {
        let name = entry.file_name();
        let Some((number, key)) = name
            .to_str()
            .and_then(|s| s.strip_suffix(".png"))
            .and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        if key.len() == 16
            && key.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(number) = number.parse()
        {
            f(number, entry.path());
        }
    }
}

pub(super) fn copy_prefix(from: &Path, to: &Path, last: usize) {
    visit(from, |number, path| {
        if number <= last
            && let Some((_, image)) = read_thumbnail(&path)
        {
            save_thumbnail(&to.join(DIRECTORY).join(path.file_name().unwrap()), &image.into_rgba8());
        }
    });
}

pub(crate) fn discard_after(session: &Path, last: usize) {
    visit(session, |number, path| {
        if number > last && plain(&path, false) {
            let _ = fs::remove_file(path);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    fn chart(path: &Path, width: u32, height: u32, color: [u8; 4]) {
        image::RgbaImage::from_pixel(width, height, image::Rgba(color))
            .save(path)
            .unwrap();
    }

    #[test]
    fn relative_images_prefer_work_then_fall_back_to_the_session() {
        let root = temp_dir("relative-image");
        let session = root.join("sessions").join("first");
        fs::create_dir_all(&session).unwrap();
        let image = |path: &Path| ReplyImage::new(thumbnail_path(&session, 1, 0, "plot.png"), path.to_owned(), &root);
        chart(&session.join("plot.png"), 4, 4, [0, 0, 0, 255]);
        let relative = image(Path::new("plot.png"));
        assert_eq!(relative.original().unwrap().1.width(), 4);
        assert!(image(&root.join("plot.png")).original().is_err());
        chart(&root.join("plot.png"), 8, 8, [0, 0, 0, 255]);
        assert_eq!(relative.original().unwrap().1.width(), 8);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_and_reused_sources_never_change_an_earlier_reply() {
        let root = temp_dir("reply-thumbnails");
        let session = root.join("sessions").join("first");
        fs::create_dir_all(&session).unwrap();
        let source = root.join("figure.png");
        let reply =
            |dir: &Path, number| ReplyImage::new(thumbnail_path(dir, number, 0, "figure.png"), source.clone(), &root);
        let first = reply(&session, 1);
        assert_ne!(first.thumbnail, thumbnail_path(&session, 1, 1, "figure.png"));
        chart(&source, 1280, 640, [25, 150, 30, 255]);
        let mut original = fs::read(&source).unwrap();
        original.extend_from_slice(b"trailing source bytes must not survive");
        fs::write(&source, &original).unwrap();
        let thumbnail = first.preview(PREVIEW_PIXELS).unwrap();
        assert_eq!(thumbnail.size, [384, 192]);
        let full = first.open(4096).unwrap();
        assert!(!full.thumbnail_only);
        assert_eq!(full.original, [1280, 640]);
        assert_eq!(*full.bytes, original);
        assert_eq!(fs::read_dir(&session).unwrap().count(), 1);
        assert_eq!(fs::read_dir(session.join(DIRECTORY)).unwrap().count(), 1);
        assert!(!session.join("images").exists());
        let saved = fs::read(&first.thumbnail).unwrap();
        assert!(!saved.ends_with(b"trailing source bytes must not survive"));
        assert_eq!(image::image_dimensions(&first.thumbnail).unwrap(), (384, 192));

        fs::remove_file(&source).unwrap();
        assert_eq!(reply(&session, 1).preview(PREVIEW_PIXELS).unwrap(), thumbnail);
        assert!(reply(&session, 2).preview(PREVIEW_PIXELS).is_err());
        assert!(reply(&root.join("other"), 1).preview(PREVIEW_PIXELS).is_err());
        let fallback = first.open(4096).unwrap();
        assert!(fallback.thumbnail_only);
        assert_eq!(*fallback.bytes, saved);
        chart(&source, 80, 90, [200, 40, 0, 255]);
        assert_eq!(reply(&session, 2).preview(PREVIEW_PIXELS).unwrap().size, [80, 90]);
        assert_eq!(first.open(4096).unwrap().preview, thumbnail);
        assert_eq!(fs::read(&first.thumbnail).unwrap(), saved);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn redirected_cache_is_not_read_written_copied_or_pruned() {
        let root = temp_dir("reply-cache-link");
        let session = root.join("session");
        let other = root.join("elsewhere");
        fs::create_dir(&session).unwrap();
        fs::create_dir(&other).unwrap();
        let folder = session.join(DIRECTORY);
        if std::os::windows::fs::symlink_dir(&other, &folder).is_err() {
            assert!(
                std::process::Command::new("cmd")
                    .args(["/D", "/C", "mklink", "/J"])
                    .arg(&folder)
                    .arg(&other)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
        let path = thumbnail_path(&session, 1, 0, "plot.png");
        let external = other.join(path.file_name().unwrap());
        chart(&external, 11, 10, [1, 2, 3, 255]);
        let reply = ReplyImage::new(path, root.join("plot.png"), &root);
        assert!(reply.cached().is_none());
        chart(&reply.source, 24, 12, [1, 2, 3, 255]);
        assert_eq!(reply.preview(384).unwrap().size, [24, 12]);
        copy_prefix(&session, &root, 1);
        discard_after(&session, 0);
        assert!(!root.join(DIRECTORY).exists());
        assert_eq!(image::image_dimensions(&external).unwrap(), (11, 10));
        fs::remove_dir(&folder).unwrap();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn corrupt_missing_or_unwritable_cache_does_not_break_valid_images() {
        let root = temp_dir("reply-cache-errors");
        let session = root.join("session");
        let source = root.join("plot.png");
        let reply = ReplyImage::new(thumbnail_path(&session, 1, 0, "plot.png"), source.clone(), &root);
        chart(&source, 40, 20, [10, 20, 30, 255]);
        assert_eq!(reply.preview(32).unwrap().size, [32, 16]);
        assert!(!session.exists(), "never resurrect a trashed session");
        fs::create_dir(&session).unwrap();
        fs::write(session.join(DIRECTORY), b"not a directory").unwrap();
        assert_eq!(reply.preview(384).unwrap().size, [40, 20]);
        fs::remove_file(session.join(DIRECTORY)).unwrap();
        fs::create_dir(session.join(DIRECTORY)).unwrap();
        chart(&reply.thumbnail, PREVIEW_PIXELS + 1, 1, [1, 2, 3, 255]);
        assert!(reply.cached().is_none(), "oversized cache entries must not be decoded");
        fs::write(&reply.thumbnail, b"broken").unwrap();
        assert_eq!(reply.preview(384).unwrap().size, [40, 20]);
        assert!(reply.cached().is_some());
        fs::remove_file(&reply.thumbnail).unwrap();
        fs::write(&source, b"not an image").unwrap();
        assert!(reply.preview(384).is_err());
        assert!(!reply.thumbnail.exists());
        let _ = fs::remove_dir_all(root);
    }
}
