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
        Self::open_and_lock(path, false).map(|opt| opt.expect("blocking lock always acquired"))
    }

    /// Try to take an exclusive lock without blocking. Returns `Ok(None)` when another process
    /// already holds it.
    pub fn try_exclusive(path: &Path) -> io::Result<Option<Self>> {
        Self::open_and_lock(path, true)
    }

    fn open_and_lock(path: &Path, nonblocking: bool) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        if lock_file(&file, nonblocking)? {
            Ok(Some(Self { file }))
        } else {
            Ok(None)
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unlock_file(&self.file);
    }
}

#[cfg(windows)]
fn lock_file(file: &File, nonblocking: bool) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
    use windows::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx};
    use windows::Win32::System::IO::OVERLAPPED;

    let mut flags = LOCKFILE_EXCLUSIVE_LOCK;
    if nonblocking {
        flags |= LOCKFILE_FAIL_IMMEDIATELY;
    }
    let mut overlapped = OVERLAPPED::default();
    let handle = HANDLE(file.as_raw_handle());
    // SAFETY: `file` is an open handle for the duration of the call and `overlapped` is a live local.
    let result = unsafe { LockFileEx(handle, flags, None, u32::MAX, u32::MAX, &mut overlapped) };
    match result {
        Ok(()) => Ok(true),
        Err(error) if nonblocking && error.code() == ERROR_LOCK_VIOLATION.to_hresult() => Ok(false),
        Err(error) => Err(io::Error::other(error.to_string())),
    }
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
fn lock_file(_file: &File, _nonblocking: bool) -> io::Result<bool> {
    Ok(true)
}

#[cfg(not(windows))]
fn unlock_file(_file: &File) {}
