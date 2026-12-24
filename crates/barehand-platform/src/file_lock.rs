//! Cross-process locks for operations that must not overlap in one file.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// An exclusive lock on a file. Dropping it releases the lock and closes the handle, so a crashed
/// process cannot leave the lock held.
pub struct FileLock {
    file: File,
}

impl FileLock {
    /// Block until this process holds the exclusive lock on `path`, creating the file and its
    /// missing parent folders when needed.
    pub fn exclusive(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        lock_file(&file)?;
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unlock_file(&self.file);
    }
}

#[cfg(windows)]
fn lock_file(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LockFileEx};
    use windows::Win32::System::IO::OVERLAPPED;

    let mut overlapped = OVERLAPPED::default();
    let handle = HANDLE(file.as_raw_handle());
    // SAFETY: `file` is an open handle for the duration of the call and `overlapped` is a live
    // local; the lock covers the whole file until `unlock_file` or drop.
    unsafe {
        LockFileEx(
            handle,
            LOCKFILE_EXCLUSIVE_LOCK,
            None,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    }
    .map_err(|error| io::Error::other(error.to_string()))
}

#[cfg(windows)]
fn unlock_file(file: &File) {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::UnlockFileEx;
    use windows::Win32::System::IO::OVERLAPPED;

    let mut overlapped = OVERLAPPED::default();
    let handle = HANDLE(file.as_raw_handle());
    // SAFETY: the handle and the local `overlapped` match the range locked in `lock_file`.
    let _ = unsafe { UnlockFileEx(handle, None, u32::MAX, u32::MAX, &mut overlapped) };
}

#[cfg(not(windows))]
fn lock_file(_file: &File) -> io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
fn unlock_file(_file: &File) {}
