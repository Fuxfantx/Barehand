//! ChatGPT plan quotas reported by the Codex CLI's app server.
//!
//! The reference reads these through `codex app-server` rather than an OpenAI API key. Barehand
//! does the same JSON-RPC handshake and caches the answer for a minute. Nothing is estimated: when
//! Codex is missing or cannot answer, the caller gets a state with an explanation.

use std::collections::BTreeSet;
use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use barehand_core::CancelToken;
use barehand_shell::process::JobChild;
use serde_json::{Value, json};

const CODEX_TIMEOUT: Duration = Duration::from_secs(15);
const CACHE_SECONDS: u64 = 60;
const INSTALL_COMMAND: &str = "npm install -g @openai/codex";
const LOGIN_COMMAND: &str = "codex login";
const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
#[cfg(test)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_LINE_BYTES: usize = 256 * 1024;
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const CANCEL_POLL: Duration = Duration::from_millis(25);
const WORKER_SHUTDOWN: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlanLimitState {
    Ok,
    Missing,
    SignedOut,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RateWindow {
    pub(crate) id: String,
    pub(crate) minutes: Option<u32>,
    pub(crate) used_percent: f32,
    pub(crate) resets_at: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlanLimit {
    pub(crate) id: String,
    pub(crate) name: String,
    /// The service label used by the Usage page's filter.
    pub(crate) service: String,
    pub(crate) source: String,
    pub(crate) state: PlanLimitState,
    pub(crate) plan: Option<String>,
    pub(crate) windows: Vec<RateWindow>,
    pub(crate) detail: Option<String>,
    pub(crate) install: Option<String>,
    pub(crate) login: Option<String>,
    pub(crate) manage: Option<String>,
}

static CACHE: Mutex<Option<(Instant, PlanLimit)>> = Mutex::new(None);

/// The ChatGPT plan limit, optionally bypassing the one-minute cache.
pub(crate) fn chatgpt(fresh: bool, cancel: &CancelToken) -> PlanLimit {
    if cancel.is_cancelled() {
        return unavailable("The Codex CLI query was cancelled.");
    }
    if !fresh
        && let Ok(cache) = CACHE.lock()
        && let Some((at, limit)) = cache.as_ref()
        && at.elapsed() < Duration::from_secs(CACHE_SECONDS)
    {
        return limit.clone();
    }
    let limit = read_chatgpt(cancel);
    // A closed/replaced UI owner must not poison the shared one-minute cache.
    if cancel.is_cancelled() {
        return unavailable("The Codex CLI query was cancelled.");
    }
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((Instant::now(), limit.clone()));
    }
    limit
}

/// A cached error for the UI when the worker disappears without sending an answer.
pub(crate) fn unavailable(detail: impl Into<String>) -> PlanLimit {
    let mut limit = base(PlanLimitState::Error);
    limit.detail = Some(detail.into());
    limit
}

fn read_chatgpt(cancel: &CancelToken) -> PlanLimit {
    let Some(codex) = find_program(&["codex.exe", "codex.cmd", "codex.bat"]) else {
        let mut limit = base(PlanLimitState::Missing);
        limit.install = Some(INSTALL_COMMAND.to_owned());
        limit.login = Some(LOGIN_COMMAND.to_owned());
        return limit;
    };
    match query_codex(&codex, cancel) {
        Ok(reply) => evaluate_limits_reply(&reply),
        Err(detail) => {
            let mut limit = base(PlanLimitState::Error);
            limit.detail = Some(detail);
            limit
        }
    }
}

fn base(state: PlanLimitState) -> PlanLimit {
    PlanLimit {
        id: "chatgpt".to_owned(),
        name: "ChatGPT".to_owned(),
        service: "ChatGPT plan".to_owned(),
        source: "Codex CLI".to_owned(),
        state,
        plan: None,
        windows: Vec::new(),
        detail: None,
        install: None,
        login: None,
        manage: Some(USAGE_URL.to_owned()),
    }
}

fn evaluate_limits_reply(reply: &Value) -> PlanLimit {
    if let Some(message) = error_message(reply) {
        let signed_out = signed_out_message(&message);
        let mut limit = base(if signed_out {
            PlanLimitState::SignedOut
        } else {
            PlanLimitState::Error
        });
        limit.login = Some(LOGIN_COMMAND.to_owned());
        limit.detail = Some(message);
        return limit;
    }
    let Some(result) = reply.get("result") else {
        let mut limit = base(PlanLimitState::Error);
        limit.detail = Some("Codex returned no limits for this account.".to_owned());
        return limit;
    };
    let snapshot = result
        .get("rateLimitsByLimitId")
        .and_then(|limits| limits.get("codex"))
        .or_else(|| result.get("rateLimits"))
        .unwrap_or(&Value::Null);
    let windows = windows(snapshot);
    if windows.is_empty() {
        let mut limit = base(PlanLimitState::Error);
        limit.detail = Some("Codex returned no limits for this account.".to_owned());
        return limit;
    }
    let mut limit = base(PlanLimitState::Ok);
    limit.plan = snapshot
        .get("planType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
        .map(str::to_owned);
    limit.windows = windows;
    limit
}

fn error_message(reply: &Value) -> Option<String> {
    let error = reply.get("error")?;
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    Some(if message.is_empty() {
        first_line(&error.to_string())
    } else {
        first_line(&message)
    })
}

fn first_line(message: &str) -> String {
    message.lines().next().unwrap_or("").trim().chars().take(200).collect()
}

fn signed_out_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ["401", "unauthorized", "not logged in", "auth"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn windows(snapshot: &Value) -> Vec<RateWindow> {
    let mut windows = Vec::new();
    for (id, key) in [("primary", "primary"), ("secondary", "secondary")] {
        let Some(window) = snapshot.get(key) else {
            continue;
        };
        let Some(used) = window.get("usedPercent").and_then(Value::as_f64) else {
            continue;
        };
        let minutes = window
            .get("windowDurationMins")
            .and_then(Value::as_f64)
            .filter(|minutes| *minutes > 0.0)
            .map(|minutes| minutes.round() as u32);
        let resets_at = window
            .get("resetsAt")
            .and_then(Value::as_f64)
            .filter(|resets| *resets > 0.0);
        windows.push(RateWindow {
            id: id.to_owned(),
            minutes,
            used_percent: used.clamp(0.0, 100.0) as f32,
            resets_at,
        });
    }
    windows
}

fn find_program(names: &[&str]) -> Option<PathBuf> {
    let mut directories: Vec<PathBuf> = Vec::new();
    if let Some(path) = env::var_os("PATH") {
        directories.extend(env::split_paths(&path).filter(|dir| !dir.as_os_str().is_empty()));
    }
    if let Some(appdata) = env::var_os("APPDATA") {
        directories.push(PathBuf::from(appdata).join("npm"));
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        directories.push(PathBuf::from(local).join("npm"));
    }
    if let Some(prefix) = env::var_os("NPM_CONFIG_PREFIX") {
        let prefix = PathBuf::from(prefix);
        directories.push(prefix.clone());
        directories.push(prefix.join("bin"));
    }
    directories.extend(node_directories());
    let mut seen = BTreeSet::new();
    for directory in directories {
        let key = directory.to_string_lossy().to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        for name in names {
            let candidate = directory.join(name);
            if is_program_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn node_directories() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            if dir.join("node.exe").is_file() {
                directories.push(dir);
            }
        }
    }
    for name in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = env::var_os(name) {
            directories.push(PathBuf::from(base).join("nodejs"));
        }
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        directories.push(PathBuf::from(local).join("Programs").join("nodejs"));
    }
    directories
}

fn augmented_path() -> Option<std::ffi::OsString> {
    let mut directories = node_directories();
    if let Some(path) = env::var_os("PATH") {
        directories.extend(env::split_paths(&path));
    }
    env::join_paths(directories).ok()
}

fn is_program_file(path: &Path) -> bool {
    path.is_file()
        && std::fs::metadata(path)
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false)
}

fn query_codex(path: &Path, cancel: &CancelToken) -> Result<Value, String> {
    query_command(
        tool_command(path, &["app-server"]),
        cancel,
        CODEX_TIMEOUT,
        codex_protocol,
    )
}

fn codex_protocol(rpc: &mut CodexRpc) -> Result<Value, String> {
    rpc.send(&json!({
        "id": 0,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "barehand",
                "title": "Barehand",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    }))?;
    let _ = rpc.receive(0)?;
    rpc.send(&json!({"method": "initialized"}))?;
    rpc.send(&json!({
        "id": 1,
        "method": "account/read",
        "params": {"refreshToken": true}
    }))?;
    let _ = rpc.receive(1)?;
    rpc.send(&json!({"id": 2, "method": "account/rateLimits/read"}))?;
    rpc.receive(2)
}

fn check_query(cancel: &CancelToken, deadline: Instant) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err("The Codex CLI query was cancelled.".to_owned())
    } else if Instant::now() >= deadline {
        Err("The Codex CLI did not answer in time.".to_owned())
    } else {
        Ok(())
    }
}

/// The owner never performs pipe I/O. One worker runs the small sequential protocol, retaining
/// only its current bounded line and one final answer (not a queue of unsolicited notifications).
/// Killing the Job interrupts both blocked reads and blocked writes, including descendant pipes.
fn query_command(
    mut command: Command,
    cancel: &CancelToken,
    timeout: Duration,
    protocol: impl FnOnce(&mut CodexRpc) -> Result<Value, String> + Send + 'static,
) -> Result<Value, String> {
    let deadline = Instant::now() + timeout;
    check_query(cancel, deadline)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = JobChild::spawn(&mut command).map_err(|_| "The Codex CLI could not be started.".to_owned())?;
    let stdout = child
        .child_mut()
        .stdout
        .take()
        .ok_or_else(|| "The Codex CLI did not expose its output.".to_owned())?;
    let stdin = child
        .child_mut()
        .stdin
        .take()
        .ok_or_else(|| "The Codex CLI did not expose its input.".to_owned())?;
    check_query(cancel, deadline)?;
    let worker_cancel = cancel.clone();
    let (sender, replies) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("barehand-codex-rpc".to_owned())
        .spawn(move || {
            let result = {
                let mut rpc = CodexRpc {
                    stdin,
                    stdout: BufReader::new(stdout),
                    cancel: worker_cancel,
                    deadline,
                    output_bytes: 0,
                };
                protocol(&mut rpc)
            }; // Close both pipe ends before publishing the single result.
            let _ = sender.send(result);
        })
        .map_err(|error| format!("The Codex CLI reader could not start: {error}"))?;
    let _owner = QueryOwner { child, worker };
    loop {
        check_query(cancel, deadline)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        match replies.recv_timeout(remaining.min(CANCEL_POLL)) {
            Ok(result) => {
                check_query(cancel, deadline)?;
                return result;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err("The Codex CLI closed before it answered.".to_owned());
            }
        }
    }
}

struct QueryOwner {
    child: JobChild,
    worker: thread::JoinHandle<()>,
}

impl Drop for QueryOwner {
    fn drop(&mut self) {
        // Always terminate the Job, even when the root already exited. Never wait on Child::wait
        // or join a worker still blocked in an OS call. The single result slot cannot block send.
        let _ = self.child.terminate();
        let until = Instant::now() + WORKER_SHUTDOWN;
        while !self.worker.is_finished() && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

struct CodexRpc {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    cancel: CancelToken,
    deadline: Instant,
    output_bytes: usize,
}

impl CodexRpc {
    fn send(&mut self, message: &Value) -> Result<(), String> {
        check_query(&self.cancel, self.deadline)?;
        let mut line =
            serde_json::to_vec(message).map_err(|error| format!("Could not encode a Codex CLI message: {error}"))?;
        if line.len() > MAX_LINE_BYTES {
            return Err("The Codex CLI request was too large.".to_owned());
        }
        line.push(b'\n');
        self.stdin
            .write_all(&line)
            .and_then(|()| self.stdin.flush())
            .map_err(|_| "The Codex CLI stopped accepting messages.".to_owned())?;
        check_query(&self.cancel, self.deadline)
    }

    fn receive(&mut self, id: u64) -> Result<Value, String> {
        let mut line = Vec::new();
        loop {
            check_query(&self.cancel, self.deadline)?;
            line.clear();
            // Take bounds even a newline-free stream before read_until can grow its buffer.
            let count = self
                .stdout
                .by_ref()
                .take((MAX_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut line)
                .map_err(|_| "The Codex CLI output could not be read.".to_owned())?;
            if count == 0 {
                return Err("The Codex CLI closed before it answered.".to_owned());
            }
            if count > MAX_LINE_BYTES {
                return Err("The Codex CLI output line was too large.".to_owned());
            }
            self.output_bytes += count;
            if self.output_bytes > MAX_OUTPUT_BYTES {
                return Err("The Codex CLI output was too large.".to_owned());
            }
            check_query(&self.cancel, self.deadline)?;
            if line.iter().copied().find(|byte| !byte.is_ascii_whitespace()) != Some(b'{') {
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(value);
            }
        }
    }
}

fn tool_command(path: &Path, args: &[&str]) -> Command {
    #[cfg(windows)]
    {
        let batch = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat"));
        if batch {
            let mut command = Command::new("cmd.exe");
            command.arg("/D").arg("/C");
            if let Some(name) = path.file_name() {
                command.arg(name);
            } else {
                command.arg(path);
            }
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                command.current_dir(parent);
            }
            if let Some(path) = augmented_path() {
                command.env("PATH", path);
            }
            command.args(args);
            return command;
        }
    }
    let mut command = Command::new(path);
    command.args(args);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_limits_reply_becomes_windows() {
        let reply = json!({
            "id": 2,
            "result": {
                "rateLimits": {
                    "planType": "plus",
                    "primary": {
                        "usedPercent": 4.0,
                        "windowDurationMins": 300,
                        "resetsAt": 1796487151
                    },
                    "secondary": {
                        "usedPercent": 88,
                        "windowDurationMins": 10080,
                        "resetsAt": 1796487151
                    }
                }
            }
        });
        let limit = evaluate_limits_reply(&reply);
        assert_eq!(limit.state, PlanLimitState::Ok);
        assert_eq!(limit.plan.as_deref(), Some("plus"));
        assert_eq!(limit.windows.len(), 2);
        assert_eq!(limit.windows[0].id, "primary");
        assert_eq!(limit.windows[0].minutes, Some(300));
        assert!((limit.windows[0].used_percent - 4.0).abs() < f32::EPSILON);
        assert_eq!(limit.windows[0].resets_at, Some(1796487151.0));
        assert_eq!(limit.windows[1].minutes, Some(10080));
    }

    #[test]
    fn per_limit_codex_snapshot_is_preferred() {
        let reply = json!({
            "id": 2,
            "result": {
                "rateLimitsByLimitId": {
                    "codex": {
                        "planType": "pro",
                        "primary": {"usedPercent": 25, "windowDurationMins": 60}
                    }
                },
                "rateLimits": {
                    "primary": {"usedPercent": 99, "windowDurationMins": 60}
                }
            }
        });
        let limit = evaluate_limits_reply(&reply);
        assert_eq!(limit.state, PlanLimitState::Ok);
        assert_eq!(limit.plan.as_deref(), Some("pro"));
        assert_eq!(limit.windows.len(), 1);
        assert_eq!(limit.windows[0].used_percent, 25.0);
    }

    #[test]
    fn error_replies_and_missing_limits_are_explained() {
        let signed_out = json!({
            "id": 2,
            "error": {"message": "401 Unauthorized: not logged in\nsecond line"}
        });
        let limit = evaluate_limits_reply(&signed_out);
        assert_eq!(limit.state, PlanLimitState::SignedOut);
        assert_eq!(limit.login.as_deref(), Some(LOGIN_COMMAND));
        assert_eq!(limit.detail.as_deref(), Some("401 Unauthorized: not logged in"));

        let other = json!({"id": 2, "error": {"message": "service unavailable"}});
        let limit = evaluate_limits_reply(&other);
        assert_eq!(limit.state, PlanLimitState::Error);
        assert_eq!(limit.detail.as_deref(), Some("service unavailable"));
        assert_eq!(limit.login.as_deref(), Some(LOGIN_COMMAND));

        let empty = json!({"id": 2, "result": {"rateLimits": {}}});
        let limit = evaluate_limits_reply(&empty);
        assert_eq!(limit.state, PlanLimitState::Error);
        assert!(limit.windows.is_empty());
    }

    const FIXTURE_MODE: &str = "BAREHAND_PLAN_LIMITS_TEST_FIXTURE";

    fn fixture_command(mode: &str) -> Command {
        let mut command = tool_command(
            &std::env::current_exe().unwrap(),
            &["--exact", "plan_limits::tests::rpc_fixture", "--nocapture"],
        );
        command.env(FIXTURE_MODE, mode);
        command
    }

    // Only invoked with authored fixture input, never real Codex or profile data.
    #[test]
    fn rpc_fixture() {
        let Ok(mode) = std::env::var(FIXTURE_MODE) else { return };
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        match mode.as_str() {
            "success" => {
                let stdin = std::io::stdin();
                for (index, line) in stdin.lock().lines().enumerate() {
                    let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
                    let (method, id) = [
                        ("initialize", Some(0)),
                        ("initialized", None),
                        ("account/read", Some(1)),
                        ("account/rateLimits/read", Some(2)),
                    ][index];
                    assert_eq!(message["method"], method);
                    assert_eq!(message.get("id").and_then(Value::as_u64), id);
                    if method == "account/read" {
                        assert_eq!(message["params"]["refreshToken"], true);
                    }
                    if let Some(id) = message.get("id") {
                        let result = if id == 2 {
                            json!({"rateLimits": {"planType": "plus", "primary": {"usedPercent": 12}}})
                        } else {
                            json!({})
                        };
                        writeln!(out, "{}", json!({"id": id, "result": result})).unwrap();
                        out.flush().unwrap();
                        if id == 2 {
                            break;
                        }
                    }
                }
            }
            "flood" => {
                let line = b"{\"method\":\"notification\"}\n";
                for _ in 0..(MAX_OUTPUT_BYTES / line.len() + 2) {
                    if out.write_all(line).is_err() {
                        break;
                    }
                }
            }
            "oversized" => {
                let _ = out.write_all(&vec![b'x'; MAX_LINE_BYTES + 1]);
                let _ = out.flush();
                thread::sleep(Duration::from_secs(60));
            }
            "disconnect" => {}
            "hold" | "descendant-hold" => {
                if mode == "descendant-hold" {
                    // Wait for the owner to receive the root's PID reply before publishing ours.
                    let mut request = String::new();
                    std::io::stdin().read_line(&mut request).unwrap();
                }
                writeln!(out, "{}", json!({"id": 9, "result": "ready"})).unwrap();
                out.flush().unwrap();
                thread::sleep(Duration::from_secs(60));
            }
            "descendant" => {
                let child = fixture_command("descendant-hold")
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let child_id = child.id();
                // The fixture reports its child and then waits; the test releases the child.
                writeln!(
                    out,
                    "{}",
                    json!({"id": 8, "result": {"child": child_id, "root": std::process::id()}})
                )
                .unwrap();
                out.flush().unwrap();
                // A short hold, then the fixture exits and leaves nothing to wait for; the
                // grandchild keeps the pipe until the test's cleanup kills it.
                thread::sleep(Duration::from_millis(200));
                drop(child);
            }
            _ => panic!("unknown fixture mode"),
        }
    }

    #[test]
    fn fixture_completes_existing_handshake_and_limits() {
        let reply = query_command(
            fixture_command("success"),
            &CancelToken::new(),
            Duration::from_secs(10),
            codex_protocol,
        )
        .unwrap();
        let limit = evaluate_limits_reply(&reply);
        assert_eq!(limit.state, PlanLimitState::Ok);
        assert_eq!(limit.plan.as_deref(), Some("plus"));
        assert_eq!(limit.windows[0].used_percent, 12.0);
    }

    #[test]
    fn fixture_output_budgets_and_disconnect_are_terminal() {
        for (mode, expected) in [
            ("oversized", "output line was too large"),
            ("flood", "output was too large"),
            ("disconnect", "closed before it answered"),
        ] {
            let error = query_command(
                fixture_command(mode),
                &CancelToken::new(),
                Duration::from_secs(10),
                |rpc| rpc.receive(2),
            )
            .unwrap_err();
            assert!(error.contains(expected), "{mode}: {error}");
        }
    }

    #[test]
    fn precancelled_query_never_starts_and_does_not_replace_cache() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let expected = "The Codex CLI query was cancelled.";
        let result = query_command(
            Command::new("nonexistent-plan-fixture"),
            &cancel,
            CODEX_TIMEOUT,
            codex_protocol,
        );
        assert_eq!(result.unwrap_err(), expected);
        let before = CACHE.lock().unwrap().clone();
        assert_eq!(chatgpt(true, &cancel).detail.as_deref(), Some(expected));
        assert_eq!(*CACHE.lock().unwrap(), before);
    }

    #[test]
    fn cancellation_interrupts_blocked_read_and_write_and_releases_worker() {
        for write in [false, true] {
            let cancel = CancelToken::new();
            let worker_cancel = cancel.clone();
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let (done_tx, done_rx) = mpsc::sync_channel(1);
            let owner = thread::spawn(move || {
                query_command(
                    fixture_command("hold"),
                    &worker_cancel,
                    Duration::from_secs(10),
                    move |rpc| {
                        rpc.receive(9)?;
                        ready_tx.send(()).unwrap();
                        let result = if write {
                            rpc.send(&json!({"padding": "x".repeat(MAX_LINE_BYTES - 100)}))
                                .map(|()| Value::Null)
                        } else {
                            rpc.receive(2)
                        };
                        let _ = done_tx.send(());
                        result
                    },
                )
            });
            ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            thread::sleep(Duration::from_millis(50));
            let at = Instant::now();
            cancel.cancel();
            let error = owner.join().unwrap().unwrap_err();
            assert!(error.contains("cancelled"), "{error}");
            assert!(at.elapsed() < Duration::from_secs(3));
            done_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("pipe worker remained blocked");
        }
    }

    #[test]
    fn deadline_interrupts_pipe_wait() {
        let started = Instant::now();
        for write in [false, true] {
            let error = query_command(
                fixture_command("hold"),
                &CancelToken::new(),
                Duration::from_millis(300),
                move |rpc| {
                    rpc.receive(9)?;
                    if write {
                        rpc.send(&json!({"padding": "x".repeat(MAX_LINE_BYTES - 100)}))
                            .map(|()| Value::Null)
                    } else {
                        rpc.receive(2)
                    }
                },
            )
            .unwrap_err();
            assert!(error.contains("did not answer in time"), "{error}");
        }
        assert!(started.elapsed() < Duration::from_secs(6));
    }

    #[cfg(windows)]
    #[test]
    #[allow(
        unsafe_code,
        reason = "wait on the test child's process handles so PID reuse cannot fake survival"
    )]
    fn cleanup_kills_pipe_holding_descendant_after_root_exit() {
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

        fn alive(pid: u32) -> bool {
            use std::os::windows::process::CommandExt;
            let output = Command::new("tasklist.exe")
                .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
        }
        struct BackupCleanup(u32);
        impl Drop for BackupCleanup {
            fn drop(&mut self) {
                use std::os::windows::process::CommandExt;
                if alive(self.0) {
                    let _ = Command::new("taskkill.exe")
                        .args(["/PID", &self.0.to_string(), "/T", "/F"])
                        .creation_flags(CREATE_NO_WINDOW)
                        .output();
                }
            }
        }
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let owner = thread::spawn(move || {
            query_command(
                fixture_command("descendant"),
                &worker_cancel,
                Duration::from_secs(15),
                move |rpc| {
                    let reply = rpc.receive(8)?;
                    let pid = reply["result"]["child"].as_u64().unwrap() as u32;
                    let root = reply["result"]["root"].as_u64().unwrap() as u32;
                    rpc.send(&json!({"method": "fixture-ready"}))?;
                    rpc.receive(9)?;
                    ready_tx.send((pid, root)).unwrap();
                    let result = rpc.receive(2);
                    let _ = done_tx.send(());
                    result
                },
            )
        });
        let (pid, root) = ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let _backup = BackupCleanup(pid);
        // Keep handles to the two fixture processes. Polling `tasklist` by PID races with PID
        // reuse when the rest of the test binary is spawning processes in parallel.
        // SAFETY: only synchronizing with this test's fixture processes, never modifying them.
        let child = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.expect("descendant handle");
        // The root may finish between reporting its PID and this point; a missing handle means it
        // already exited.
        // SAFETY: as above.
        let root_handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, root) }.ok();
        // SAFETY: both handles came from OpenProcess and are only waited on or closed here.
        assert_eq!(
            unsafe { WaitForSingleObject(child, 0) },
            WAIT_TIMEOUT,
            "fixture descendant must be live before cleanup"
        );
        if let Some(root_handle) = root_handle {
            // SAFETY: the root handle is owned by this test.
            let state = unsafe { WaitForSingleObject(root_handle, 10_000) };
            // SAFETY: the root handle is owned by this test and not used again.
            let _ = unsafe { CloseHandle(root_handle) };
            assert_eq!(state, WAIT_OBJECT_0, "fixture root must exit before cleanup");
        }
        // SAFETY: the child handle is owned by this test.
        assert_eq!(
            unsafe { WaitForSingleObject(child, 0) },
            WAIT_TIMEOUT,
            "descendant must still hold pipes after root exit"
        );
        cancel.cancel();
        assert!(owner.join().unwrap().unwrap_err().contains("cancelled"));
        done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("descendant pipe held worker alive");
        // SAFETY: the handle remains valid for the original process even if its PID is reused.
        let state = unsafe { WaitForSingleObject(child, 10_000) };
        // SAFETY: the child handle is owned by this test and not used again.
        let _ = unsafe { CloseHandle(child) };
        assert_eq!(state, WAIT_OBJECT_0, "descendant must be terminated with its Job");
    }

    #[cfg(windows)]
    #[test]
    fn batch_tools_are_started_through_the_command_interpreter() {
        use std::os::windows::process::CommandExt;

        let root = std::env::temp_dir().join(format!(
            "barehand-plan-limits-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("fake tool.cmd");
        std::fs::write(&path, "@echo off\r\necho %1\r\n").unwrap();
        let mut command = tool_command(&path, &["hello"]);
        let output = command
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hello");
        let _ = std::fs::remove_dir_all(root);
    }
}
