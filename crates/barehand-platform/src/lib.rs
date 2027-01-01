//! Windows-native services used by the shell, kept behind small, tested functions.
//!
//! This is the only crate that reaches into Win32 for console attachment, Credential Manager,
//! process creation (the delegate cap), fonts, dialogs, clipboard, the taskbar and the optional
//! WebView2 preview. The HTTP, shell-execution and VRR boundaries have their own small unsafe
//! modules where they live.

#![allow(
    unsafe_code,
    reason = "this crate is the Win32 FFI boundary; its public functions are safe"
)]

pub mod audio;
pub mod capture;
pub mod clipboard;
pub mod console;
pub mod credentials;
pub mod dialog;
#[cfg(target_os = "windows")]
pub mod drag_out;
pub mod file_lock;
#[cfg(target_os = "windows")]
pub mod font_file;
pub mod instance_cap;
mod office;
pub mod power;
pub mod single_instance;
pub mod system;
pub mod thumbnail;
pub mod vrr;
pub mod webview;
pub mod window;
