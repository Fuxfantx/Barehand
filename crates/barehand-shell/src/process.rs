//! Race-free ownership of a Windows child process tree for pipe-based services.
//!
//! This is separate from the ordinary shell execution path.

use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::{ChildExt, CommandExt};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject,
};
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED, ResumeThread};

/// A child and its non-inheritable, kill-on-close Job. Descendants cannot break away.
///
/// The child starts suspended, enters the Job, then resumes its original main thread. Arguments,
/// environment, cwd and standard streams are still configured by `std::process::Command`.
/// Dropping this owner terminates the tree, including descendants of an already-exited root.
/// Requires Rust 1.100 for the stable `ChildExt::main_thread_handle` API.
pub struct JobChild {
    child: Child,
    job: OwnedHandle,
}

impl JobChild {
    /// Cancellable `Command::output` for small, non-interactive helpers.
    /// Drain both pipes without blocking on EOF from a surviving descendant.
    /// Dropping the owner on any exit path also stops the helper's descendants.
    pub fn capture(
        command: &mut Command,
        cancel: &barehand_core::CancelToken,
        timeout: Duration,
        limit: usize,
    ) -> io::Result<Output> {
        let start = Instant::now();
        remaining(start, timeout, cancel)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut owner = Self::spawn(command)?;
        let out = owner.child.stdout.take().expect("piped stdout");
        let err = owner.child.stderr.take().expect("piped stderr");
        drain_capture(
            &mut owner.child,
            HANDLE(out.as_raw_handle()),
            HANDLE(err.as_raw_handle()),
            cancel,
            timeout,
            limit,
            start,
        )
    }

    /// Start a hidden child with the supplied Command's arguments, environment and streams.
    /// Replaces creation flags with CREATE_NO_WINDOW | CREATE_SUSPENDED. Fails closed if the
    /// environment does not permit assignment to a nested Job; no uncontained child is resumed.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        // SAFETY: null security attributes make an unnamed, non-inheritable Job. On success the
        // returned handle is uniquely owned; OwnedHandle closes it on every subsequent path.
        let job = unsafe { CreateJobObjectW(None, None) }.map_err(win32_error)?;
        let job = unsafe { OwnedHandle::from_raw_handle(job.0) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: valid owned Job, correctly sized and initialized limits structure.
        unsafe {
            SetInformationJobObject(
                HANDLE(job.as_raw_handle()),
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .map_err(win32_error)?;
        command.creation_flags((CREATE_NO_WINDOW | CREATE_SUSPENDED).0);
        let mut child = command.spawn()?;
        // SAFETY: both handles remain live across the call. The process has not run user code.
        if let Err(error) =
            unsafe { AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(child.as_raw_handle())) }
        {
            // The suspended root cannot have created descendants. Never resume on failure.
            let _ = child.kill();
            return Err(win32_error(error));
        }
        let owned = Self { child, job };
        // SAFETY: std retains the original main thread handle for the lifetime of Child.
        if unsafe { ResumeThread(HANDLE(owned.child.main_thread_handle().as_raw_handle())) } == u32::MAX {
            return Err(io::Error::last_os_error()); // owner drops and kills the assigned tree
        }
        Ok(owned)
    }

    /// Access the root Child to take pipe endpoints or query its exit status.
    /// Moving the root's pipes out does not relinquish process-tree ownership.
    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Request termination of every member, even if the original root has already exited.
    /// Job closure on Drop is an independent kill-on-close safeguard.
    pub fn terminate(&self) -> io::Result<()> {
        // SAFETY: this owner keeps the Job handle live and owns the tree's lifetime.
        unsafe { TerminateJobObject(HANDLE(self.job.as_raw_handle()), 1) }.map_err(win32_error)
    }
}

impl Drop for JobChild {
    fn drop(&mut self) {
        let _ = self.terminate();
        // OwnedHandle then closes the Job; never wait indefinitely for a process here.
    }
}

fn remaining(start: Instant, timeout: Duration, cancel: &barehand_core::CancelToken) -> io::Result<Duration> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    timeout
        .checked_sub(start.elapsed())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
}

fn drain_capture(
    child: &mut Child,
    out: HANDLE,
    err: HANDLE,
    cancel: &barehand_core::CancelToken,
    timeout: Duration,
    limit: usize,
    start: Instant,
) -> io::Result<Output> {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut scratch = [0; 4096];
    let mut total = 0u64;
    let mut exit_status = None;
    let mut budget_left = limit;
    loop {
        remaining(start, timeout, cancel)?;
        if exit_status.is_none() {
            exit_status = child.try_wait()?;
        }
        let mut progress = false;
        let mut pipe_open = false;
        for (handle, bytes) in [(out, &mut stdout), (err, &mut stderr)] {
            let (open, consumed) = super::run::drain_available(
                handle,
                &mut scratch,
                &mut |chunk| {
                    let take = chunk.len().min(budget_left);
                    bytes.extend_from_slice(&chunk[..take]);
                    budget_left -= take;
                },
                &mut total,
                || cancel.is_cancelled() || start.elapsed() >= timeout,
            );
            pipe_open |= open;
            if total > limit as u64 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "helper output too large"));
            }
            progress |= consumed;
        }
        let wait = remaining(start, timeout, cancel)?;
        // Collect all buffered root output, without waiting on a surviving writer.
        // A deadline or byte limit during a drain must not return partial success.
        if let Some(status) = exit_status
            && (!progress || !pipe_open)
        {
            return Ok(Output { status, stdout, stderr });
        }
        if !progress {
            cancel.wait_timeout(wait.min(Duration::from_millis(10)));
        }
    }
}

fn win32_error(error: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error((error.code().0 as u32 & 0xffff) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::CancelToken;

    #[test]
    fn an_expired_or_cancelled_capture_never_attempts_to_spawn() {
        let mut command = Command::new("barehand-missing-executable-fixture.exe");
        let cancel = CancelToken::new();
        let error = JobChild::capture(&mut command, &cancel, Duration::ZERO, 1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        cancel.cancel();
        let error = JobChild::capture(&mut command, &cancel, Duration::from_secs(1), 1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn bounded_helpers_stop_on_output_budget_deadline_or_cancellation() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/D", "/C", "echo too-much-output"]);
        let result = JobChild::capture(&mut cmd, &CancelToken::new(), Duration::from_secs(5), 2);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        for stop in [false, true] {
            let cancel = CancelToken::new();
            let token = cancel.clone();
            let stopper = stop.then(|| {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(80));
                    token.cancel();
                })
            });
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/D", "/C", "ping -n 10 127.0.0.1 >nul"]);
            let started = Instant::now();
            let timeout = if stop {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(80)
            };
            let error = JobChild::capture(&mut cmd, &cancel, timeout, 4096).unwrap_err();
            assert_eq!(
                error.kind(),
                if stop {
                    io::ErrorKind::Interrupted
                } else {
                    io::ErrorKind::TimedOut
                }
            );
            assert!(started.elapsed() < Duration::from_secs(2));
            if let Some(thread) = stopper {
                thread.join().unwrap();
            }
        }
    }

    #[test]
    fn a_talking_descendant_after_root_exit_does_not_turn_success_into_timeout() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/d", "/c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut owner = JobChild::spawn(&mut cmd).unwrap();
        let out_pipe = owner.child_mut().stdout.take().unwrap();
        let err_pipe = owner.child_mut().stderr.take().unwrap();
        let (bg_reader, mut bg_writer) = std::io::pipe().unwrap();
        drop(out_pipe);
        std::io::Write::write_all(&mut bg_writer, b"descendant-noise\n").unwrap();
        let writer = std::thread::spawn(move || {
            use std::io::Write;
            let until = Instant::now() + Duration::from_secs(2);
            while Instant::now() < until {
                if bg_writer.write_all(b"descendant-noise\n").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let started = Instant::now();
        let result = drain_capture(
            &mut owner.child,
            HANDLE(bg_reader.as_raw_handle()),
            HANDLE(err_pipe.as_raw_handle()),
            &CancelToken::new(),
            Duration::from_millis(800),
            64 * 1024,
            started,
        );
        drop(bg_reader);
        writer.join().unwrap();
        let out = result.expect("completed root output must not be discarded because a descendant keeps the pipe open");
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("descendant-noise"), "{text:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
    }
}
