//! One GUI instance per Windows session, with the existing window brought forward on a second launch.

use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HANDLE, SetLastError,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow};
use windows::core::{PCWSTR, w};

const MUTEX_NAME: &str = "Local\\Barehand.Gui.SingleInstance.v1";

/// The guard that keeps this process's single-instance mutex alive.
pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by CreateMutexW and is closed exactly once here.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The result of claiming the GUI instance slot.
pub enum Instance {
    /// This process owns the slot until the guard is dropped.
    Primary(InstanceGuard),
    /// Another GUI instance already owns it; its window was brought forward when possible.
    Existing,
    /// The named mutex was unavailable; the window may still start without the guard.
    Unavailable(String),
}

/// Claim the GUI instance slot, or return the existing instance after focusing its window.
pub fn acquire() -> Instance {
    // An isolated debug screenshot run must not focus or replace the user's live harness.
    let qa = cfg!(debug_assertions) && std::env::var("BAREHAND_QA_DPR").is_ok_and(|value| value == "1");
    let name = if qa {
        format!("{MUTEX_NAME}.QA.{}", std::process::id())
    } else {
        MUTEX_NAME.to_owned()
    };
    match acquire_named(&name, !qa) {
        Ok(Some(guard)) => Instance::Primary(guard),
        Ok(None) => Instance::Existing,
        Err(error) => Instance::Unavailable(error),
    }
}

fn acquire_named(name: &str, focus_existing: bool) -> Result<Option<InstanceGuard>, String> {
    let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // CreateMutexW reports an existing object through GetLastError rather than its return value.
    // Clear stale thread errors immediately before the call.
    // SAFETY: SetLastError has no pointer arguments.
    unsafe {
        SetLastError(ERROR_SUCCESS);
    }
    // SAFETY: the name is NUL terminated for the duration of the call.
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
        .map_err(|error| format!("The single-instance lock could not be created: {error}"))?;
    // SAFETY: CreateMutexW sets the thread's last error; read it without intervening Win32 calls.
    let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if existing {
        // SAFETY: this is a live duplicate handle to the existing mutex.
        unsafe {
            let _ = CloseHandle(handle);
        }
        if focus_existing {
            focus_existing_window();
        }
        return Ok(None);
    }
    Ok(Some(InstanceGuard(handle)))
}

fn focus_existing_window() {
    // A second launch can race the first window's creation; give it a short grace period.
    for _ in 0..20 {
        match unsafe { FindWindowW(None, w!("Barehand")) } {
            Ok(window) => {
                // SAFETY: the window handle was returned by FindWindowW and is alive for the
                // foreground calls.
                unsafe {
                    let _ = ShowWindow(window, SW_RESTORE);
                    let _ = SetForegroundWindow(window);
                }
                return;
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_is_detected_until_the_guard_drops() {
        let name = format!(
            "Local\\Barehand.SingleInstance.Test.{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let first = acquire_named(&name, false)
            .unwrap()
            .expect("the first holder should own the slot");
        assert!(acquire_named(&name, false).unwrap().is_none());
        drop(first);
        assert!(acquire_named(&name, false).unwrap().is_some());
    }
}
