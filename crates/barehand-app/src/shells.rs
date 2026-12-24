//! Shared interpreter resolution for the window and the delegate command.

use barehand_core::script::ShellInstance;

/// Discover the one shell Barehand runs: PowerShell 7 when installed, otherwise 5.1.
pub fn default_engine() -> Option<ShellInstance> {
    barehand_shell::registry().resolve_default().cloned()
}
