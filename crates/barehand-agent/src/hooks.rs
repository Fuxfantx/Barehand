//! Lifecycle hooks configured only in the user's global `config.json`.
//!
//! Each hook is a command run through the operating system's shell with the event as JSON on
//! stdin. `pre_bash` can block a shell call by exiting non-zero; the other events are
//! observational and never fail a turn.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use barehand_core::config::{HOOK_DEFAULT_TIMEOUT_S, HOOK_MAX_TIMEOUT_S, HookSpec, HooksConfig};
use serde::Serialize;

const READ_LIMIT: u64 = 64 * 1024;
const REASON_CHARS: usize = 1000;

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum HookEvent<'a> {
    OnSessionStart,
    PreBash {
        command: &'a str,
    },
    PostBash {
        command: &'a str,
        exit_code: i32,
        duration_s: f64,
    },
    PostTurn {
        status: &'a str,
        elapsed_s: f64,
    },
}

/// Runs the user's lifecycle hooks for one conversation.
pub struct HookRunner {
    hooks: HooksConfig,
    session: String,
    cwd: PathBuf,
}

impl HookRunner {
    /// Build a runner for one conversation. `hooks` only comes from the user's global config.
    pub fn new(hooks: HooksConfig, session: &str, cwd: &Path) -> Self {
        Self {
            hooks,
            session: session.to_owned(),
            cwd: cwd.to_path_buf(),
        }
    }

    /// Whether any hook is configured at all.
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// Run the observational `on_session_start` hooks.
    pub fn on_session_start(&self) {
        self.run_event(HookEvent::OnSessionStart);
    }

    /// Run `pre_bash` hooks; the first failing hook returns the refusal reason.
    pub fn pre_bash(&self, command: &str) -> Option<String> {
        self.run_event(HookEvent::PreBash { command })
    }

    /// Run the observational `post_bash` hooks after a shell command attempted to run.
    pub fn post_bash(&self, command: &str, exit_code: i32, duration_s: f64) {
        self.run_event(HookEvent::PostBash {
            command,
            exit_code,
            duration_s: round_to(duration_s, 3),
        });
    }

    /// Run the observational `post_turn` hooks after a turn.
    pub fn post_turn(&self, status: &str, elapsed_s: f64) {
        self.run_event(HookEvent::PostTurn {
            status,
            elapsed_s: round_to(elapsed_s, 1),
        });
    }

    fn run_event(&self, event: HookEvent<'_>) -> Option<String> {
        let specs = match event {
            HookEvent::OnSessionStart => &self.hooks.on_session_start,
            HookEvent::PreBash { .. } => &self.hooks.pre_bash,
            HookEvent::PostBash { .. } => &self.hooks.post_bash,
            HookEvent::PostTurn { .. } => &self.hooks.post_turn,
        };
        if specs.is_empty() {
            return None;
        }
        let blocking = matches!(event, HookEvent::PreBash { .. });
        let body = self.event_body(event);
        for spec in specs {
            let outcome = run_hook(spec, &body, &self.cwd, blocking);
            if !blocking {
                continue;
            }
            let reason = match outcome {
                HookOutcome::Failed(reason) => Some(reason),
                HookOutcome::TimedOut => Some(format!("hook timed out after {}s", seconds_text(bounded_timeout(spec)))),
                HookOutcome::CouldNotRun(error) => Some(format!("hook could not run ({error})")),
                HookOutcome::Finished => None,
            };
            if let Some(reason) = reason {
                return Some(reason);
            }
        }
        None
    }

    fn event_body(&self, event: HookEvent<'_>) -> Vec<u8> {
        #[derive(Serialize)]
        struct Body<'a> {
            session: &'a str,
            cwd: &'a str,
            #[serde(flatten)]
            event: HookEvent<'a>,
        }
        let mut bytes = serde_json::to_vec(&Body {
            session: &self.session,
            cwd: &self.cwd.to_string_lossy(),
            event,
        })
        .expect("hook events contain only JSON scalar fields");
        bytes.push(b'\n');
        bytes
    }
}

enum HookOutcome {
    Finished,
    Failed(String),
    TimedOut,
    CouldNotRun(String),
}

fn run_hook(spec: &HookSpec, body: &[u8], cwd: &Path, blocking: bool) -> HookOutcome {
    let Ok(files) = TempFiles::new() else {
        return HookOutcome::CouldNotRun("could not create temporary files".into());
    };
    if let Err(error) = fs::write(&files.stdin, body) {
        return HookOutcome::CouldNotRun(format!("could not write the event: {error}"));
    }
    let stdin = match File::open(&files.stdin) {
        Ok(file) => file,
        Err(error) => return HookOutcome::CouldNotRun(format!("could not open stdin: {error}")),
    };
    let mut command = shell_command(&spec.command);
    if cwd.is_dir() {
        command.current_dir(cwd);
    }
    command.stdin(stdin);
    if blocking {
        let stdout = match File::create(&files.stdout) {
            Ok(file) => file,
            Err(error) => return HookOutcome::CouldNotRun(format!("could not open stdout: {error}")),
        };
        let stderr = match File::create(&files.stderr) {
            Ok(file) => file,
            Err(error) => return HookOutcome::CouldNotRun(format!("could not open stderr: {error}")),
        };
        command.stdout(stdout).stderr(stderr);
    } else {
        // Observational output is never consumed. Don't spool it to disk.
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return HookOutcome::CouldNotRun(error.to_string()),
    };
    let deadline = Instant::now() + Duration::from_secs_f64(bounded_timeout(spec));
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return HookOutcome::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return HookOutcome::CouldNotRun(error.to_string());
            }
        }
    };
    if code == 0 || !blocking {
        return HookOutcome::Finished;
    }
    let reason = [&files.stderr, &files.stdout]
        .into_iter()
        .map(|path| read_head(path))
        .find(|text| !text.trim().is_empty())
        .map(|text| truncate_reason(text.trim()))
        .unwrap_or_else(|| format!("hook exited with status {code}"));
    HookOutcome::Failed(reason)
}

#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut line = Command::new("cmd");
    line.arg("/C");
    line.raw_arg(command);
    line.creation_flags(CREATE_NO_WINDOW);
    line
}

#[cfg(not(windows))]
fn shell_command(command: &str) -> Command {
    let mut line = Command::new("sh");
    line.arg("-c").arg(command);
    line
}

fn read_head(path: &Path) -> String {
    let Ok(file) = File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let mut head = file.take(READ_LIMIT);
    let _ = head.read_to_end(&mut buf);
    String::from_utf8_lossy_owned(buf)
}

fn truncate_reason(text: &str) -> String {
    text.chars().take(REASON_CHARS).collect()
}

fn seconds_text(seconds: f64) -> String {
    if seconds.fract() == 0.0 {
        format!("{}", seconds as i64)
    } else {
        format!("{seconds}")
    }
}

fn bounded_timeout(spec: &HookSpec) -> f64 {
    if spec.timeout_s.is_finite() {
        spec.timeout_s.clamp(1.0, HOOK_MAX_TIMEOUT_S)
    } else {
        HOOK_DEFAULT_TIMEOUT_S
    }
}

fn round_to(value: f64, places: i32) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let factor = 10f64.powi(places);
    (value * factor).round() / factor
}

struct TempFiles {
    dir: PathBuf,
    stdin: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl TempFiles {
    fn new() -> std::io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join("barehand-hooks");
        fs::create_dir_all(&base)?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = base.join(format!(
            "{}-{nonce}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self {
            stdin: dir.join("stdin"),
            stdout: dir.join("stdout"),
            stderr: dir.join("stderr"),
            dir,
        })
    }
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(event: &str, command: String) -> HooksConfig {
        let spec = vec![HookSpec {
            command,
            timeout_s: 15.0,
        }];
        let mut hooks = HooksConfig::default();
        match event {
            "pre_bash" => hooks.pre_bash = spec,
            "post_bash" => hooks.post_bash = spec,
            "post_turn" => hooks.post_turn = spec,
            "on_session_start" => hooks.on_session_start = spec,
            _ => {}
        }
        hooks
    }

    #[test]
    fn event_body_keeps_the_flat_json_contract_and_escapes_command_newlines() {
        let runner = HookRunner::new(HooksConfig::default(), "s", Path::new("."));
        let body = runner.event_body(HookEvent::PostBash {
            command: "one\n二",
            exit_code: 7,
            duration_s: 1.25,
        });
        assert_eq!(body.last(), Some(&b'\n'));
        assert_eq!(body.iter().filter(|&&b| b == b'\n').count(), 1);
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "session": "s", "cwd": ".", "event": "post_bash", "command": "one\n二", "exit_code": 7, "duration_s": 1.25
            })
        );
        let start: serde_json::Value = serde_json::from_slice(&runner.event_body(HookEvent::OnSessionStart)).unwrap();
        assert_eq!(start["event"], "on_session_start");
    }

    #[test]
    fn no_hooks_do_nothing() {
        let runner = HookRunner::new(HooksConfig::default(), "s", Path::new("."));
        assert!(runner.is_empty());
        assert!(runner.pre_bash("echo hi").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn blocking_hooks_return_their_stderr_or_exit_status() {
        let dir = std::env::temp_dir().join(format!("barehand-hook-runner-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("hook.cmd");
        fs::write(&script, "@echo off\r\nfindstr \"^\" 1>&2\r\nexit /b 2\r\n").unwrap();
        let runner = HookRunner::new(
            config("pre_bash", format!("call \"{}\"", script.display())),
            "session-one",
            &dir,
        );
        let reason = runner.pre_bash("echo hi").unwrap();
        assert!(reason.contains("\"event\":\"pre_bash\""), "{reason}");
        assert!(reason.contains("\"session\":\"session-one\""), "{reason}");
        assert!(reason.contains("\"command\":\"echo hi\""), "{reason}");

        let runner = HookRunner::new(config("pre_bash", "exit /b 9".into()), "session-one", &dir);
        assert_eq!(runner.pre_bash("echo hi").as_deref(), Some("hook exited with status 9"));

        let runner = HookRunner::new(config("pre_bash", "exit /b 0".into()), "session-one", &dir);
        assert!(runner.pre_bash("echo hi").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn observational_hooks_never_report_a_failure() {
        let dir = std::env::temp_dir().join(format!("barehand-hook-observe-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let runner = HookRunner::new(config("post_turn", "exit /b 4".into()), "session-one", &dir);
        runner.post_turn("replied", 1.25);
        let runner = HookRunner::new(config("post_bash", "exit /b 5".into()), "session-one", &dir);
        runner.post_bash("echo hi", 0, 0.25);
        let _ = fs::remove_dir_all(&dir);
    }
}
