//! Read-only file mappings for installed data that the UI keeps for its whole lifetime.
//!
//! Windows fonts are large (Microsoft YaHei alone is ~19 MB, the emoji face ~13 MB) and only the
//! glyph outlines actually drawn need to be resident. Mapping the files read-only lets those pages
//! stay file-backed and be paged in on demand instead of committing every byte to the process.

use std::path::Path;
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY, UnmapViewOfFile,
};
use windows::core::PCWSTR;

/// A read-only mapping of a file. The mapping keeps the file alive; dropping it unmaps the view
/// and closes both handles. The bytes never change while the mapping exists because the file is
/// opened with sharing but cannot be truncated while a section is mapped.
pub struct MappedFile {
    view: *const u8,
    len: usize,
    mapping: HANDLE,
    file: HANDLE,
}

// The view is immutable for the lifetime of the mapping, so it is safe to share across threads.
unsafe impl Send for MappedFile {}
unsafe impl Sync for MappedFile {}

impl MappedFile {
    /// Map `path` read-only. Returns `None` when the file is missing, empty, or cannot be mapped.
    pub fn open(path: &Path) -> Option<Arc<Self>> {
        let len = std::fs::metadata(path).ok()?.len();
        let len = usize::try_from(len).ok()?;
        if len == 0 {
            return None;
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let file = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .ok()?;
        let mapping = match unsafe { CreateFileMappingW(file, None, PAGE_READONLY, 0, 0, PCWSTR::null()) } {
            Ok(mapping) => mapping,
            Err(_) => {
                let _ = unsafe { CloseHandle(file) };
                return None;
            }
        };
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        if view.Value.is_null() {
            let _ = unsafe { CloseHandle(mapping) };
            let _ = unsafe { CloseHandle(file) };
            return None;
        }
        Some(Arc::new(Self {
            view: view.Value.cast(),
            len,
            mapping,
            file,
        }))
    }

    pub fn bytes(&self) -> &[u8] {
        // The view is valid and immutable until `Drop`.
        unsafe { std::slice::from_raw_parts(self.view, self.len) }
    }
}

impl AsRef<[u8]> for MappedFile {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        let _ = unsafe {
            UnmapViewOfFile(windows::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.view.cast_mut().cast(),
            })
        };
        let _ = unsafe { CloseHandle(self.mapping) };
        let _ = unsafe { CloseHandle(self.file) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_a_file_read_only() {
        let path = std::env::temp_dir().join(format!("barehand-map-test-{}.txt", std::process::id()));
        std::fs::write(&path, b"mapped bytes").unwrap();
        let mapped = MappedFile::open(&path).expect("mapping");
        assert_eq!(mapped.bytes(), b"mapped bytes");
        drop(mapped);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn missing_and_empty_files_are_declined() {
        assert!(MappedFile::open(Path::new(r"C:\definitely-not-a-font-file.ttf")).is_none());
        let path = std::env::temp_dir().join(format!("barehand-map-empty-{}.txt", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        assert!(MappedFile::open(&path).is_none());
        std::fs::remove_file(&path).unwrap();
    }
}
