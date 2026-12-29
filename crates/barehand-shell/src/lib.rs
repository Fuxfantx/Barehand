//! The shell tool's interpreter discovery and process execution.
//!
//! FreeHand gives the model one bash tool. Barehand gives the model one PowerShell tool instead:
//! PowerShell 7 when installed, otherwise Windows PowerShell 5.1. The tool named `shell` runs the
//! script in that interpreter and returns its merged output and exit code.

#![allow(
    unsafe_code,
    reason = "Win32 process, pipe and job APIs are called directly; public functions are safe"
)]

mod discover;
mod run;

use std::path::PathBuf;

pub use discover::{discover_all, find_version, host_architecture, pe_architecture, probe_path};
pub use run::{
    RunRequest, TerminalSetup, decode_output, terminal_args, terminal_setup, terminal_setup_file, tool_description,
};

/// PowerShell instances discovered at startup, ready for the shell tool and the terminal.
pub fn registry() -> barehand_core::script::ShellRegistry {
    let mut registry = barehand_core::script::ShellRegistry::new();
    registry.extend(discover_all());
    registry
}

/// What went wrong launching or stopping the shell.
#[derive(Debug, Clone)]
pub enum ShellError {
    /// The run was stopped before or during execution.
    Cancelled,
    /// The interpreter or pipe could not be started.
    Spawn {
        /// Interpreter path.
        path: PathBuf,
        /// OS or Win32 detail.
        message: String,
    },
    /// A filesystem operation failed.
    Io {
        /// Path involved.
        path: PathBuf,
        /// OS detail.
        message: String,
    },
}

impl std::fmt::Display for ShellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("the command was stopped"),
            Self::Spawn { path, message } => write!(f, "{}: {message}", path.display()),
            Self::Io { path, message } => write!(f, "{}: {message}", path.display()),
        }
    }
}

impl std::error::Error for ShellError {}

/// The result of one shell invocation.
#[derive(Debug, Clone)]
pub struct ShellResult {
    /// Exit code when the process ended by itself.
    pub exit_code: Option<i32>,
    /// True when the timeout or a stop ended the process tree.
    pub killed: bool,
    /// True when a person or parent stopped it.
    pub cancelled: bool,
    /// Wall-clock duration.
    pub duration: std::time::Duration,
    /// Bytes written to the merged output.
    pub output_bytes: u64,
}

/// A shared terminal replaces its previous screen on each update. Only `history` may be
/// appended to a file; the last update commits the remaining screen to history as well.
pub struct SharedOutput<'a> {
    /// Clear previously committed history (ED 3 or a terminal reset).
    pub reset: bool,
    /// Newly committed, decoded output.
    pub history: &'a str,
    /// Current, still editable screen.
    pub screen: &'a str,
}

/// A shell that already exists as the person's interactive terminal.
///
/// The shell tool uses this instead of [`execute`] when the workbench
/// terminal is visible: the command enters that terminal, the person can type while it runs, and the
/// captured output (including what they type) is the tool result.
pub trait SharedShell: Send + Sync {
    /// Called on the tool worker before the first write. A deferred terminal can
    /// decline here if launch failed; never retry a command after `run` starts.
    fn prepare(&self) -> bool {
        true
    }

    /// Run one command in the shared terminal and copy its output to `on_chunk`.
    fn run(
        &self,
        command: &str,
        cancel: &barehand_core::CancelToken,
        on_chunk: &mut dyn FnMut(SharedOutput<'_>),
    ) -> Result<ShellResult, ShellError>;
}

/// Execute one command with PowerShell.
pub fn execute(request: &RunRequest<'_>, on_chunk: &mut dyn FnMut(&[u8])) -> Result<ShellResult, ShellError> {
    run::run(request, on_chunk)
}

/// Safe Windows process-tree ownership for pipe-based services.
pub mod process;
