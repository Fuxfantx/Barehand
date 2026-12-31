//! The few Win32 process primitives the ConPTY host needs.
//!
//! The terminal's child is born suspended, attached to its job, and only then resumed. Suspension is
//! what removes the window in which a filter or profile helper could fork outside the job.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Threading::{
    DeleteProcThreadAttributeList, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    UpdateProcThreadAttribute,
};
use windows::core::PCWSTR;

/// A Win32 error with the operation and numeric code in its text.
pub(crate) fn io_err(error: windows::core::Error, what: &str) -> io::Error {
    let text = error.to_string();
    let code = windows::core::HRESULT::from(error).0 & 0xFFFF;
    io::Error::other(format!("{what}: {text} (win32 {code})"))
}

fn wide_nul(text: &str) -> Vec<u16> {
    let mut out: Vec<u16> = text.encode_utf16().filter(|c| *c != 0).collect();
    out.push(0);
    out
}

/// A path as exact UTF-16 with a trailing NUL.
pub(crate) fn wide_path(path: &Path) -> Vec<u16> {
    let mut out: Vec<u16> = path.as_os_str().encode_wide().filter(|c| *c != 0).collect();
    out.push(0);
    out
}

/// Quote one argument under the MSVCRT/`CommandLineToArgvW` rules.
pub(crate) fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\r', '"']) {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes.saturating_mul(2) {
                    out.push('\\');
                }
                backslashes = 0;
                out.push_str("\\\"");
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..backslashes.saturating_mul(2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// The command line for `CreateProcessW`.
pub(crate) fn command_line(exe: &Path, args: &[String]) -> Vec<u16> {
    let mut text = quote_arg(&exe.to_string_lossy());
    for arg in args {
        text.push(' ');
        text.push_str(&quote_arg(arg));
    }
    wide_nul(&text)
}

/// A process-thread attribute list sized for `count` attributes.
pub(crate) struct AttrList {
    _buf: Vec<u8>,
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl AttrList {
    pub(crate) fn new(count: u32) -> io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: documented sizing probe; the expected error is ERROR_INSUFFICIENT_BUFFER.
        unsafe {
            let _ = InitializeProcThreadAttributeList(None, count, None, &mut size);
        }
        if size == 0 {
            return Err(io::Error::other(
                "InitializeProcThreadAttributeList reported a zero size",
            ));
        }
        let mut buf = vec![0u8; size.saturating_add(16)];
        let addr = buf.as_mut_ptr() as usize;
        let off = (16_usize.wrapping_sub(addr & 15)) & 15;
        // SAFETY: `off` <= 15 and the allocation has 16 bytes of headroom; the list needs
        // pointer-sized alignment.
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(unsafe { buf.as_mut_ptr().add(off) }.cast());
        // SAFETY: `list` points into the live buffer for `count` attributes.
        unsafe { InitializeProcThreadAttributeList(Some(list), count, None, &mut size) }
            .map_err(|error| io_err(error, "InitializeProcThreadAttributeList"))?;
        Ok(Self { _buf: buf, list })
    }

    /// Add an attribute whose value is the pointer-sized datum itself.
    pub(crate) fn add_handle(&mut self, attribute: u32, value: usize, size: usize) -> io::Result<()> {
        // SAFETY: handle-shaped attributes take the datum, not a pointer to it.
        unsafe {
            UpdateProcThreadAttribute(
                self.list,
                0,
                attribute as usize,
                Some(value as *const core::ffi::c_void),
                size,
                None,
                None,
            )
        }
        .map_err(|error| io_err(error, "UpdateProcThreadAttribute(handle)"))
    }

    #[must_use]
    pub(crate) fn raw(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.list
    }
}

impl Drop for AttrList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized successfully and is deleted once.
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

/// A kill-on-close Job Object.
pub(crate) fn create_job_for(kill_on_close: bool) -> io::Result<HANDLE> {
    // SAFETY: unnamed job, no security descriptor.
    let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(|error| io_err(error, "CreateJobObjectW"))?;
    if !kill_on_close {
        return Ok(job);
    }
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `job` is live and `limits` has the advertised size.
    let set = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            core::ptr::from_ref(&limits).cast::<core::ffi::c_void>(),
            u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).unwrap_or(u32::MAX),
        )
    };
    if let Err(error) = set {
        // SAFETY: the job was created here and is not used again.
        unsafe {
            let _ = CloseHandle(job);
        }
        return Err(io_err(error, "SetInformationJobObject(KILL_ON_JOB_CLOSE)"));
    }
    Ok(job)
}

/// Kill every process in the job.
pub(crate) fn terminate_job(job: HANDLE) -> io::Result<()> {
    // SAFETY: job is a live handle owned by the caller.
    unsafe { TerminateJobObject(job, 1) }.map_err(|error| io_err(error, "TerminateJobObject"))
}
