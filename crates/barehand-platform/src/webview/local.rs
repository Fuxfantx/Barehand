//! Local top-level navigation. Probe only on the reader, never while listing a directory.
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use image::ImageFormat;
use windows::Win32::UI::Shell::{ASSOCF_INIT_IGNOREUNKNOWN, ASSOCSTR_CONTENTTYPE, AssocQueryStringW};
use windows::core::{HSTRING, PWSTR};

use super::MarkdownRenderer;
use crate::{office, system};

const SAMPLE: usize = 4096;
const MAX_TEXT: u64 = 8 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Document {
    Markdown,
    Office(office::Format),
}

impl Document {
    fn renderer(ext: &str) -> Option<Self> {
        if ["md", "markdown", "mdown", "mkd", "mkdn"]
            .iter()
            .any(|suffix| ext.eq_ignore_ascii_case(suffix))
        {
            Some(Self::Markdown)
        } else {
            office::format(ext).map(Self::Office)
        }
    }
}

fn extension(path: &Path) -> &str {
    path.extension().and_then(|s| s.to_str()).unwrap_or("")
}

/// Only a registered markup type may opt text into active browser rendering. In
/// particular, never promote HTML-looking source in an unknown file to a web page.
fn native_text(ext: &str) -> bool {
    if ext.is_empty() {
        return false;
    }
    let mut mime = [0u16; 96];
    let mut len = mime.len() as u32;
    let status = unsafe {
        AssocQueryStringW(
            ASSOCF_INIT_IGNOREUNKNOWN,
            ASSOCSTR_CONTENTTYPE,
            &HSTRING::from(format!(".{ext}")),
            None,
            Some(PWSTR(mime.as_mut_ptr())),
            &mut len,
        )
    };
    if status.is_err() || len == 0 || len as usize > mime.len() {
        return false;
    }
    matches!(
        String::from_utf16_lossy(&mime[..len as usize - 1])
            .to_ascii_lowercase()
            .as_str(),
        "text/html"
            | "application/xhtml+xml"
            | "text/xml"
            | "application/xml"
            | "image/svg+xml"
            | "text/plain"
            | "application/json"
    )
}

// WebView2 handles these image and media containers directly. An association
// with a Windows player, by itself, says nothing about support in the browser.
fn native_binary(bytes: &[u8]) -> bool {
    use ImageFormat::*;
    if matches!(
        image::guess_format(bytes),
        Ok(Png | Jpeg | Gif | WebP | Bmp | Ico | Avif)
    ) {
        return true;
    }
    match bytes {
        [b'%', b'P', b'D', b'F', b'-', ..] => true,
        [0xff, frame, ..] if matches!(frame & 0xfe, 0xfa | 0xf2 | 0xe2) => true, // MPEG Layer III
        [0x1a, 0x45, 0xdf, 0xa3, ..] => bytes.windows(4).any(|w| w == b"webm"),
        _ if bytes.get(4..8) == Some(b"ftyp") => matches!(
            bytes.get(8..12),
            Some(b"isom" | b"iso2" | b"mp41" | b"mp42" | b"M4A " | b"M4V " | b"avc1" | b"avif")
        ),
        _ => {
            bytes.starts_with(b"OggS")
                || bytes.starts_with(b"fLaC")
                || bytes.starts_with(b"ID3")
                || bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE")
        }
    }
}

fn text_prefix(bytes: &[u8], more: bool) -> bool {
    if bytes.iter().any(|b| matches!(b, 0..=8 | 14..=26 | 28..=31)) {
        return false;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(error) => more && error.error_len().is_none(), // sample ended mid-codepoint
    }
}

/// A menu action carries the exact URL it checked. No directory-wide sniffing or
/// filesystem queries on the UI thread; at most one short read per menu request.
pub fn preview_file_url(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len();
    let mut buf = [0; SAMPLE];
    let bytes = &mut buf[..size.min(SAMPLE as u64) as usize];
    file.read_exact(bytes).ok()?;
    let ext = extension(path);
    let text = || text_prefix(bytes, size > SAMPLE as u64);
    let supported = match Document::renderer(ext) {
        Some(Document::Office(_)) => size <= office::MAX_PACKAGE && bytes.starts_with(b"PK\x03\x04"),
        Some(Document::Markdown) => size <= super::MAX_MARKDOWN_SOURCE as u64 && text(),
        None => native_binary(bytes) || (text() && (native_text(ext) || (1..=MAX_TEXT).contains(&size))),
    };
    supported.then(|| system::path_url(path).ok()).flatten()
}

pub(super) enum Content {
    Native,
    Html(String),
    Text(Vec<u8>),
}

pub(super) fn read(
    uri: &str,
    workspace: Option<&Path>,
    markdown: MarkdownRenderer,
    cancel: &AtomicBool,
) -> Result<Content, String> {
    let path = system::file_path(uri)?;
    let ext = extension(&path);
    match Document::renderer(ext) {
        Some(Document::Markdown) => markdown(&path, workspace, cancel).map(Content::Html),
        Some(Document::Office(kind)) => {
            office::render(&path, kind, cancel)
                .map(Content::Html)
                .map_err(|error| match error {
                    office::Error::TooLarge => "This document is too large for an in-browser preview.".into(),
                    _ => "Could not preview this Office document. Open it with the system app instead.".into(),
                })
        }
        None => plain_text(&path, ext, cancel),
    }
}

// A browser can download text because of its name (e.g. source mistaken for
// video). Only override such responses with inert text, never binary streams.
fn plain_text(path: &Path, ext: &str, cancel: &AtomicBool) -> Result<Content, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if !(1..=MAX_TEXT).contains(&size) {
        return Ok(Content::Native);
    }
    let mut bytes = vec![0; size.min(SAMPLE as u64) as usize];
    file.read_exact(&mut bytes).map_err(|e| e.to_string())?;
    if native_binary(&bytes)
        || !text_prefix(&bytes, size > SAMPLE as u64)
        || native_text(ext)
        || cancel.load(Ordering::Relaxed)
    {
        return Ok(Content::Native);
    }
    if size > SAMPLE as u64 {
        bytes.resize(size as usize, 0);
        file.read_exact(&mut bytes[SAMPLE..]).map_err(|e| e.to_string())?;
        if !text_prefix(&bytes, false) {
            return Err("This file cannot be displayed as text.".into());
        }
    }
    Ok(Content::Text(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_tracks_the_renderer_and_the_bytes_not_an_attachment_suffix() {
        let dir = std::env::temp_dir().join(format!("barehand-preview-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let put = |name: &str, body: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            preview_file_url(&path)
        };
        assert!(preview_file_url(&dir).is_none());
        assert!(preview_file_url(&dir.join("absent.md")).is_none());
        for suffix in ["MD", "markdown", "mdown", "mkd", "mkdn"] {
            let url = put(&format!("report # %.{suffix}"), b"# Title").unwrap();
            assert!(matches!(
                read(
                    &url,
                    None,
                    |_, _, _| Ok("<h1>Title</h1>".into()),
                    &AtomicBool::default()
                ),
                Ok(Content::Html(_))
            ));
        }
        for suffix in ["docx", "docm", "xlsx", "xlsm", "PPTX", "PPTM"] {
            let name = format!("report.{suffix}");
            assert!(put(&name, b"PK\x03\x04\x00").is_some());
            assert!(put(&name, b"not an OPC package").is_none());
        }
        for name in ["README", "main.rs", "demo.csv", "demo.ts", "unregistered.abxyz"] {
            let url = put(name, b"<script>test</script>").unwrap();
            assert!(matches!(
                read(&url, None, |_, _, _| unreachable!(), &AtomicBool::default()),
                Ok(Content::Text(_) | Content::Native)
            ));
        }
        for name in [
            "archive.pdf",
            "source.txt",
            "fake.png",
            "bad.md",
            "a.bin",
            "a.pdf.exe",
            "a.zip",
        ] {
            assert!(put(name, b"PK\x03\x04\0").is_none(), "{name}");
        }
        for (name, bytes) in [
            ("a.PDF", &b"%PDF-1.6\n"[..]),
            ("a.PNG", b"\x89PNG\r\n\x1a\n"),
            ("a.webm", b"\x1a\x45\xdf\xa3\x00webm"),
        ] {
            let url = put(name, bytes).unwrap();
            assert!(
                matches!(
                    read(&url, None, |_, _, _| unreachable!(), &AtomicBool::default()),
                    Ok(Content::Native)
                ),
                "{name}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_text_probe_may_end_inside_a_code_point_but_not_hide_invalid_bytes() {
        assert!(text_prefix(b"a\xe4\xb8", true));
        assert!(!text_prefix(b"a\xe4\xb8", false));
        assert!(!text_prefix(b"a\xff", true));
        assert!(!text_prefix(b"a\0", true));
    }
}
