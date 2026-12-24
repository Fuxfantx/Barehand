//! Handle helpers shared by the ConPTY host.

use std::io;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::IsProcessInJob;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
};
use windows::core::BOOL;

/// A Win32 error with the operation and numeric code in its text.
pub(crate) fn io_err(error: windows::core::Error, what: &str) -> io::Error {
    let text = error.to_string();
    let code = windows::core::HRESULT::from(error).0 & 0xFFFF;
    io::Error::other(format!("{what}: {text} (win32 {code})"))
}

/// A raw handle that may be moved between threads.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawHandle(pub HANDLE);

// SAFETY: a HANDLE is process-global; ownership prevents close-after-use.
unsafe impl Send for RawHandle {}
// SAFETY: see the `Send` note.
unsafe impl Sync for RawHandle {}

/// Whether a handle names a real object.
pub(crate) fn is_open(handle: &HANDLE) -> bool {
    !handle.is_invalid() && !(handle.0).is_null()
}

/// Ask the kernel whether one process is a member of another's job.
pub(crate) fn in_job(process: &HANDLE, job: &HANDLE) -> io::Result<bool> {
    let mut result = BOOL::from(false);
    // SAFETY: both handles are live; `result` is an out parameter.
    unsafe { IsProcessInJob(*process, Some(*job), &mut result) }
        .map_err(|error| io_err(error, "IsProcessInJob"))?;
    Ok(result.as_bool())
}

/// Open a process for the job-membership query.
pub(crate) fn open_process(pid: u32) -> io::Result<HANDLE> {
    // SAFETY: the pid comes from a snapshot or from the caller's own spawn.
    unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SET_QUOTA,
            false,
            pid,
        )
    }
    .map_err(|error| io_err(error, &format!("OpenProcess({pid})")))
}

/// `pid_in_job`, opening and closing the process.
pub(crate) fn pid_in_job(pid: u32, job: &HANDLE) -> io::Result<bool> {
    let handle = open_process(pid)?;
    let answer = in_job(&handle, job);
    // SAFETY: the handle came from `open_process` above and is closed once.
    unsafe {
        let _ = CloseHandle(handle);
    }
    answer
}
