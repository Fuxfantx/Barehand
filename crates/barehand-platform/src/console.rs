//! Console attachment and output for the GUI-subsystem `barehand` executable.
//!
//! A GUI-subsystem process has no console of its own. When `barehand -d` is started from a terminal
//! PowerShell, cmd or a parent that redirected stdout, the inherited handles already work; when
//! they do not, this module attaches to the parent console, or opens a console for help. All
//! writes go directly to Win32 handles so Rust's buffered `stdout` never swallows or reorders them.

use std::sync::OnceLock;

use barehand_core::CancelToken;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileType, OPEN_EXISTING,
    WriteFile, FILE_TYPE_UNKNOWN,
};
use windows::Win32::System::Console::{
    AllocConsole, AttachConsole, GetConsoleMode, GetStdHandle, SetConsoleCtrlHandler,
    SetConsoleOutputCP, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};
use windows::core::{BOOL, w};

const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
const CP_UTF8: u32 = 65001;
const CTRL_C_EVENT: u32 = 0;
const CTRL_BREAK_EVENT: u32 = 1;

static CANCEL_HANDLER: OnceLock<CancelToken> = OnceLock::new();

/// Handles to the standard streams. Kept alive for the length of the delegate command.
pub struct Console {
    stdout: Option<HANDLE>,
    stderr: Option<HANDLE>,
    /// Set only for the one handle this process opened itself; borrowed standard handles stay
    /// owned by the process and are never closed here.
    owned: Option<HANDLE>,
}

impl Console {
    /// Attach to the parent console when possible and capture already-inherited handles.
    pub fn attach() -> Self {
        // SAFETY: AttachConsole takes no pointers. Failure (already attached, no parent console) is
        // ignored; an inherited stdout/stderr pipe still works after a failed attach.
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        let stdout = valid_standard(STD_OUTPUT_HANDLE);
        let stderr = valid_standard(STD_ERROR_HANDLE);
        let mut console = Self {
            stdout,
            stderr,
            owned: None,
        };
        console.ensure_console_handles(false);
        console
    }

    fn ensure_console_handles(&mut self, allocate: bool) {
        if self.stdout.is_some() || self.stderr.is_some() {
            self.tune_code_page();
            return;
        }
        if allocate {
            // SAFETY: AllocConsole has no pointers; it fails harmlessly when a console already exists.
            unsafe {
                let _ = AllocConsole();
            }
        }
        if self.stdout.is_none() {
            // After AttachConsole/AllocConsole a GUI process may still lack valid std handles;
            // CONOUT$ is the console's output device.
            if let Some(handle) = open_console_out() {
                self.stdout = Some(handle);
                self.stderr = Some(handle);
                self.owned = Some(handle);
            }
        }
        self.tune_code_page();
    }

    /// Ensure there is somewhere to write (allocating a console only for an explicit help request).
    pub fn ensure_output(&mut self) {
        self.ensure_console_handles(true);
    }

    fn tune_code_page(&self) {
        for handle in [self.stdout, self.stderr].into_iter().flatten() {
            let mut mode = Default::default();
            // SAFETY: handle is a live standard handle; mode is a valid out-parameter.
            if unsafe { GetConsoleMode(handle, &mut mode) }.is_ok() {
                // SAFETY: changing the console code page to UTF-8 for correct non-ASCII help text.
                unsafe {
                    let _ = SetConsoleOutputCP(CP_UTF8);
                }
                break;
            }
        }
    }

    /// Write UTF-8 text to stdout. Returns false when there is no usable stdout.
    pub fn write_stdout(&mut self, text: &str) -> bool {
        let handle = self.stdout.or(self.stderr);
        handle.is_some_and(|handle| write_all(handle, text.as_bytes()))
    }

    /// Write UTF-8 text to stderr, falling back to stdout when necessary.
    pub fn write_stderr(&mut self, text: &str) -> bool {
        let handle = self.stderr.or(self.stdout);
        handle.is_some_and(|handle| write_all(handle, text.as_bytes()))
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        if let Some(handle) = self.owned.take() {
            // SAFETY: this is the handle open_console_out returned, and no one else holds it.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

fn valid_standard(which: windows::Win32::System::Console::STD_HANDLE) -> Option<HANDLE> {
    // SAFETY:GetStdHandle has no pointer arguments and returns a borrowed standard handle.
    let handle = unsafe { GetStdHandle(which) }.ok()?;
    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: handle is a live standard handle.
    let kind = unsafe { GetFileType(handle) };
    if kind == FILE_TYPE_UNKNOWN {
        return None;
    }
    Some(handle)
}

fn open_console_out() -> Option<HANDLE> {
    // SAFETY: the name and all optional pointers are valid; the returned handle is owned.
    let handle = unsafe {
        CreateFileW(
            w!("CONOUT$"),
            windows::Win32::Storage::FileSystem::FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .ok()?;
    if handle.is_invalid() { None } else { Some(handle) }
}

fn write_all(handle: HANDLE, mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        let chunk = &bytes[..bytes.len().min(u32::MAX as usize)];
        let mut written = 0u32;
        // SAFETY: handle is a live output handle and chunk is readable for its length.
        if unsafe { WriteFile(handle, Some(chunk), Some(&mut written), None) }.is_err() {
            return false;
        }
        if written == 0 {
            return false;
        }
        bytes = &bytes[written as usize..];
    }
    true
}

unsafe extern "system" fn ctrl_handler(event: u32) -> BOOL {
    if event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT {
        if let Some(token) = CANCEL_HANDLER.get() {
            token.cancel();
        }
        return BOOL(1);
    }
    BOOL(0)
}

/// Install a Ctrl+C/Ctrl+Break handler that cancels the delegate run. Returns false if the
/// handler could not be installed.
pub fn install_cancel_handler(token: CancelToken) -> bool {
    let _ = CANCEL_HANDLER.set(token);
    // SAFETY: the handler has the required ABI and outlives the process.
    unsafe { SetConsoleCtrlHandler(Some(ctrl_handler), true) }.is_ok()
}
