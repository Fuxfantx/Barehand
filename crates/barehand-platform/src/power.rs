//! Windows power execution state (`SetThreadExecutionState`) for leave mode.

use barehand_core::config::LeaveMode;
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE, SetThreadExecutionState,
};

/// RAII execution-state handle; dropping it restores normal Windows power policy.
pub struct PowerGuard {
    previous: EXECUTION_STATE,
    // SetThreadExecutionState applies to the calling thread. The guard must be released
    // there too; this zero-sized marker prevents sending it to another thread.
    _thread: std::marker::PhantomData<*mut ()>,
}

impl PowerGuard {
    pub fn acquire(mode: LeaveMode) -> Option<Self> {
        let flags = flags_for(mode)?;
        // SAFETY: the flag combination is valid and the call takes no pointers.
        let previous = unsafe { SetThreadExecutionState(flags) };
        (previous.0 != 0).then_some(Self {
            previous,
            _thread: std::marker::PhantomData,
        })
    }
}

impl Drop for PowerGuard {
    fn drop(&mut self) {
        if self.previous.0 != 0 {
            // SAFETY: same thread. Without ES_CONTINUOUS this call can only reset
            // an idle timer; it cannot clear a persistent power request.
            let _ = unsafe { SetThreadExecutionState(EXECUTION_STATE(self.previous.0 | ES_CONTINUOUS.0)) };
        }
    }
}

fn flags_for(mode: LeaveMode) -> Option<EXECUTION_STATE> {
    match mode {
        LeaveMode::Off => None,
        LeaveMode::PreventSleep => Some(EXECUTION_STATE(ES_CONTINUOUS.0 | ES_SYSTEM_REQUIRED.0)),
        LeaveMode::KeepAwake => Some(EXECUTION_STATE(
            ES_CONTINUOUS.0 | ES_SYSTEM_REQUIRED.0 | ES_DISPLAY_REQUIRED.0,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leave_modes_map_to_windows_execution_flags() {
        assert!(flags_for(LeaveMode::Off).is_none());
        assert_eq!(
            flags_for(LeaveMode::PreventSleep).map(|f| f.0),
            Some(ES_CONTINUOUS.0 | ES_SYSTEM_REQUIRED.0)
        );
        assert_eq!(
            flags_for(LeaveMode::KeepAwake).map(|f| f.0),
            Some(ES_CONTINUOUS.0 | ES_SYSTEM_REQUIRED.0 | ES_DISPLAY_REQUIRED.0)
        );
    }

    #[test]
    fn guard_restores_the_thread_execution_state_on_drop() {
        let outer = PowerGuard::acquire(LeaveMode::PreventSleep).unwrap();
        let inner = PowerGuard::acquire(LeaveMode::KeepAwake).unwrap();
        assert_ne!(inner.previous.0 & ES_SYSTEM_REQUIRED.0, 0);
        drop(inner);
        let probe = PowerGuard::acquire(LeaveMode::KeepAwake).unwrap();
        assert_eq!(probe.previous.0 & ES_DISPLAY_REQUIRED.0, 0);
        assert_ne!(probe.previous.0 & ES_SYSTEM_REQUIRED.0, 0);
        drop(probe);
        drop(outer);
    }
}
