//! Guarded edits shared by idle and running sessions and conversation rewind.

mod prefixes;
pub use prefixes::Prefixes;

use std::fs::File;
use std::path::Path;

use crate::{FileStamp, file_identity};
use barehand_core::{paths::PendingReplace, transcript};

/// Refuse outstanding writers and handles that disallow replacement *before* modifying
/// working files. Both the data and permission checks must precede the optional restore.
pub fn guard_history(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{DELETE, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ};
        barehand_core::paths::retry_file_busy(|| {
            std::fs::OpenOptions::new()
                .access_mode((FILE_GENERIC_READ | DELETE).0)
                .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
                .open(path)
        })?
    };
    #[cfg(not(windows))]
    let file = File::open(path)?;
    if file.metadata()?.permissions().readonly() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "History is read-only",
        ));
    }
    Ok(file)
}

/// Verify the path still names the file we protected against writes.
pub fn still_current(path: &Path, guarded: &std::fs::File) -> std::io::Result<bool> {
    let current = barehand_core::paths::open_reader(path)?;
    Ok(file_identity(&current)? == file_identity(guarded)?)
}

/// Like a manual transcript edit, trimming leaves the journal and the last
/// model-accepted revision intact. The normal next-turn recovery applies.
pub fn trim_context(path: &Path, expected: FileStamp) -> Result<bool, String> {
    let guard = guard_revision(path, expected)?;
    let text = std::io::read_to_string(&guard).map_err(|e| e.to_string())?;
    let mut doc = transcript::parse_str(&text).map_err(|e| e.to_string())?;
    drop(text);
    if transcript::trim_context(&mut doc.items).is_none() {
        return Ok(false);
    }
    commit(path, &guard, transcript::encode(&doc).as_bytes())?;
    Ok(true)
}

pub(crate) const CHANGED: &str = "The transcript changed. Review the updated context and try again.";

fn guard_revision(path: &Path, expected: FileStamp) -> Result<File, String> {
    let guard = guard_history(path).map_err(|e| e.to_string())?;
    if super::runtime::file_stamp(&guard) != Some(expected) {
        return Err(CHANGED.into());
    }
    Ok(guard)
}

fn commit(path: &Path, guard: &File, bytes: &[u8]) -> Result<Option<FileStamp>, String> {
    let staged = PendingReplace::stage(path, bytes).map_err(|e| e.to_string())?;
    let stamp = staged
        .open_staged()
        .ok()
        .and_then(|file| super::runtime::file_stamp(&file));
    if !still_current(path, guard).map_err(|e| e.to_string())? {
        return Err(CHANGED.into());
    }
    staged.commit().map_err(|e| e.to_string())?;
    Ok(stamp)
}

pub(crate) fn replace_revision(
    path: &Path,
    expected: Option<FileStamp>,
    bytes: &[u8],
) -> Result<Option<FileStamp>, String> {
    let guard = guard_revision(path, expected.ok_or(CHANGED)?)?;
    commit(path, &guard, bytes)
}

/// Load a view and identify the exact file it came from, even if a new revision
/// replaces the path during decoding. Never pair a pre-read stat with a later open.
pub fn read_context(path: &Path) -> Result<(transcript::TranscriptDocument, Option<FileStamp>), barehand_core::Error> {
    let (bytes, stamp) =
        super::runtime::read_with_stamp(path).map_err(|error| barehand_core::Error::io(path, error))?;
    let text = std::str::from_utf8(&bytes).map_err(|error| barehand_core::Error::invalid(error.to_string()))?;
    let doc = transcript::parse_str(text)?;
    Ok((doc, stamp))
}
