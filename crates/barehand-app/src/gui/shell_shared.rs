//! The shell tool's view of the person's interactive terminal.
//!
//! PowerShell is not run once per tool call in the workbench: the command is typed into
//! the same ConPTY the person sees, the person can type while it runs, and the prompt's private OSC
//! marker tells the tool when the command finished and what its exit code was. The captured output is
//! whatever happened on that terminal during the call, including the person's keystrokes and their
//! commands' output.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, OnceLock};
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant};

use barehand_core::CancelToken;
use barehand_shell::{SharedShell, ShellError, ShellResult};
use barehand_terminal::{Pty, PtySubscription};

static NEXT_NONCE: AtomicU64 = AtomicU64::new(0);

/// A unique, shell-safe token for one terminal's prompt marker.
fn new_nonce() -> String {
    format!("{}-{}", std::process::id(), NEXT_NONCE.fetch_add(1, Ordering::Relaxed))
}

/// One reservation shared by the first shell tool and the Shell tab. Neither
/// sending a message nor polling this handle starts a PowerShell process.
pub(crate) struct TerminalLaunch {
    engine: PathBuf,
    cwd: PathBuf,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    result: OnceLock<Result<Arc<SharedTerminal>, ShellError>>,
}

impl TerminalLaunch {
    pub(crate) fn new(engine: &Path, cwd: &Path, wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self {
            engine: engine.into(),
            cwd: cwd.into(),
            wake,
            result: OnceLock::new(),
        }
    }

    pub(crate) fn poll(&self) -> Option<&Result<Arc<SharedTerminal>, ShellError>> {
        self.result.get()
    }

    // Worker only. The UI may race the first tool, but it only ever calls poll.
    pub(crate) fn start(&self) -> &Result<Arc<SharedTerminal>, ShellError> {
        if let Some(result) = self.poll() {
            return result;
        }
        let result = self.result.get_or_init(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let bridge = SharedTerminal::launch(&self.engine, &self.cwd)?;
                bridge.pty.set_output_waker(self.wake.clone());
                Ok(Arc::new(bridge))
            }))
            .unwrap_or_else(|_| {
                Err(ShellError::Spawn {
                    path: self.engine.clone(),
                    message: "The terminal worker stopped.".into(),
                })
            })
        });
        if let Some(wake) = &self.wake {
            wake();
        }
        result
    }
}

impl SharedShell for TerminalLaunch {
    fn prepare(&self) -> bool {
        self.start().is_ok()
    }

    fn run(
        &self,
        command: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[u8]),
    ) -> Result<ShellResult, ShellError> {
        if cancel.is_cancelled() {
            return Err(ShellError::Cancelled);
        }
        self.start()
            .as_ref()
            .map_err(Clone::clone)?
            .run(command, cancel, on_chunk)
    }
}

pub(crate) struct SharedTerminal {
    pub(crate) pty: Pty,
    _setup: barehand_shell::TerminalSetup,
    rx: Mutex<PtySubscription>,
    nonce: String,
    ready: AtomicBool,
    user_input: Mutex<String>,
    run_lock: Mutex<()>,
}

impl SharedTerminal {
    fn launch(engine: &Path, cwd: &Path) -> Result<Self, ShellError> {
        let nonce = new_nonce();
        let setup = barehand_shell::terminal_setup(std::env::current_exe().ok().as_deref(), &nonce);
        let setup = barehand_shell::terminal_setup_file(&setup)?;
        let args = barehand_shell::terminal_args(setup.path());
        let env = barehand_terminal::envblock::EnvBlock::from_process();
        let mut opts = barehand_terminal::PtyOpts::new(engine, &args, cwd, &env);
        opts.kill_on_close = true;
        let pty = Pty::spawn(&opts).map_err(|error| ShellError::Spawn {
            path: engine.into(),
            message: error.to_string(),
        })?;
        let rx = pty.subscribe();
        Ok(Self {
            pty,
            _setup: setup,
            rx: Mutex::new(rx),
            nonce,
            ready: AtomicBool::new(false),
            user_input: Mutex::new(String::new()),
            run_lock: Mutex::new(()),
        })
    }

    /// Note bytes typed into the visible terminal. The UI's terminal adapter calls this; the bridge's
    /// own command writes go straight to the PTY and are not user intervention.
    pub(crate) fn note_user_input(&self, bytes: &[u8]) {
        if bytes.starts_with(&[0x1b]) {
            // A terminal reply (cursor position, DA, ...), not typing.
            return;
        }
        let Ok(mut input) = self.user_input.lock() else {
            return;
        };
        for ch in String::from_utf8_lossy(bytes).chars() {
            match ch {
                '\r' | '\n' => input.push('\n'),
                '\u{8}' | '\u{7f}' => {
                    input.pop();
                }
                '\u{3}' => input.push_str("[Ctrl+C]"),
                '\u{4}' => input.push_str("[Ctrl+D]"),
                ch if ch.is_control() => {}
                ch => input.push(ch),
            }
        }
        let mut excess = input.len().saturating_sub(8_000);
        while !input.is_char_boundary(excess) {
            excess += 1;
        }
        if excess > 0 {
            input.drain(..excess);
        }
    }

    fn take_user_input(&self) -> String {
        self.user_input
            .lock()
            .map(|mut input| std::mem::take(&mut *input))
            .unwrap_or_default()
    }

    fn write_command(&self, path: &Path) -> Result<(), ShellError> {
        let input = script_invocation(path);
        self.pty
            .write_bytes(input.as_bytes())
            .map(drop)
            .map_err(|error| ShellError::Io {
                path: PathBuf::from("<shared-terminal>"),
                message: error.to_string(),
            })
    }

    fn prefix(&self) -> Vec<u8> {
        format!("\u{1b}]1337;barehand={};", self.nonce).into_bytes()
    }
}

fn report_capture_loss(rx: &PtySubscription, before: u64) -> Result<(), ShellError> {
    let lost = rx.dropped().saturating_sub(before);
    if lost == 0 {
        return Ok(());
    }
    Err(ShellError::Io {
        path: PathBuf::from("<shared-terminal>"),
        message: format!(
            "terminal output exceeded its capture buffer; {lost} bytes were dropped, so this result is incomplete"
        ),
    })
}

fn script_invocation(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\'', "''");
    format!(
        "$env:GIT_PAGER='cat'; $env:PAGER='cat'; $env:SYSTEMD_PAGER='cat'; $global:LASTEXITCODE=0; try {{ . '{path}' }} catch {{ $global:LASTEXITCODE=1; Write-Error -ErrorRecord $_ }}\r"
    )
}

/// Snapshot final statement status inside the script, before dot-sourcing resets it.
/// Explicit `exit N` leaves the script, not the interactive session, retaining its native code.
fn tool_script(command: &str) -> String {
    format!(
        "{command}\n$__barehand_tool_ok = $?\nif ($__barehand_tool_ok) {{ $global:LASTEXITCODE = 0 }} elseif ($LASTEXITCODE -eq 0) {{ $global:LASTEXITCODE = 1 }}\n"
    )
}

impl SharedShell for SharedTerminal {
    fn run(
        &self,
        command: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[u8]),
    ) -> Result<ShellResult, ShellError> {
        // Waiting for another caller must not make cancellation unresponsive.
        let _run = loop {
            if cancel.is_cancelled() {
                return Err(ShellError::Cancelled);
            }
            match self.run_lock.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(ShellError::Io {
                        path: PathBuf::from("<shared-terminal>"),
                        message: "the terminal run lock was poisoned".to_owned(),
                    });
                }
            }
        };
        let mut rx = self.rx.lock().map_err(|_| ShellError::Io {
            path: PathBuf::from("<shared-terminal>"),
            message: "the terminal subscription lock was poisoned".to_owned(),
        })?;
        if !self.ready.load(Ordering::Acquire) {
            wait_for_armed(&mut rx, self.prefix(), cancel)?;
            self.ready.store(true, Ordering::Release);
        }
        // Drop bytes left over from the previous prompt. They are terminal noise, not output from
        // this command, and are what made captures start with a stale prompt or repeated command.
        let mut stale = rx.pending();
        while stale > 0 {
            if cancel.is_cancelled() {
                return Err(ShellError::Cancelled);
            }
            let Ok(chunk) = rx.try_recv() else {
                break;
            };
            stale = stale.saturating_sub(chunk.len());
        }
        // Anything typed before this call belongs to the terminal's previous moment, not to this
        // command; only what happens while the command runs is part of its record.
        let _ = self.take_user_input();
        let dropped_before = rx.dropped();
        if cancel.is_cancelled() {
            return Err(ShellError::Cancelled);
        }
        // One file is one prompt boundary, including here-strings and blank lines.
        // Raw newlines can finish early and leave later commands in the terminal input queue.
        let script = barehand_shell::terminal_setup_file(&tool_script(command))?;
        self.ready.store(false, Ordering::Release);
        self.write_command(script.path())?;
        let started = Instant::now();
        let mut filter = MarkerFilter::new(self.prefix());
        let mut text = VtText::default();
        let mut interrupted = false;
        let mut grace_until = None;
        loop {
            if !interrupted && cancel.is_cancelled() {
                interrupted = true;
                let _ = self.pty.write_bytes(&[0x03]);
                grace_until = Some(Instant::now() + Duration::from_secs(2));
            }
            if let Some(until) = grace_until
                && Instant::now() >= until
            {
                break;
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(chunk) => {
                    if let Some(marker) = filter.push(&chunk, &mut |raw| text.push(raw, on_chunk)) {
                        self.ready.store(marker.ready, Ordering::Release);
                        report_capture_loss(&rx, dropped_before)?;
                        let typed = self.take_user_input();
                        if !typed.trim().is_empty() {
                            let note = format!("\n[person input during the call: {typed}]\n");
                            on_chunk(note.as_bytes());
                        }
                        return Ok(ShellResult {
                            exit_code: if interrupted { None } else { marker.exit_code },
                            killed: interrupted,
                            cancelled: interrupted,
                            duration: started.elapsed(),
                            output_bytes: filter.bytes,
                        });
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            // Overflow may evict the completion marker itself; never wait forever for it.
            report_capture_loss(&rx, dropped_before)?;
        }
        report_capture_loss(&rx, dropped_before)?;
        if !interrupted {
            return Err(ShellError::Io {
                path: PathBuf::from("<shared-terminal>"),
                message: "the terminal closed without a completion marker; command completion is unknown".into(),
            });
        }
        let typed = self.take_user_input();
        if !typed.trim().is_empty() {
            let note = format!("\n[person input during the call: {typed}]\n");
            on_chunk(note.as_bytes());
        }
        Ok(ShellResult {
            exit_code: None,
            killed: interrupted,
            cancelled: interrupted,
            duration: started.elapsed(),
            output_bytes: filter.bytes,
        })
    }
}

/// Remove terminal control sequences from the record while the live terminal keeps them.
///
/// The terminal is the person's coloured screen; the shell tool's result is the plain text of that
/// screen. `clear` used to put its SGR/cursor sequences (and the colored prompt around them) into
/// the conversation. The parser here mirrors the reference terminal's plain `text()`.
#[derive(Default)]
struct VtText {
    state: VtState,
    last_cr: bool,
    clean: Vec<u8>,
}

#[derive(Default)]
enum VtState {
    #[default]
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
    String,
    StringEscape,
}

impl VtText {
    fn push(&mut self, raw: &[u8], on_chunk: &mut dyn FnMut(&[u8])) {
        let clean = &mut self.clean;
        clean.clear();
        clean.reserve(raw.len());
        for byte in raw {
            match self.state {
                VtState::Ground => match *byte {
                    0x1b => {
                        self.state = VtState::Escape;
                        self.last_cr = false;
                    }
                    b'\r' => {
                        clean.push(b'\n');
                        self.last_cr = true;
                    }
                    b'\n' => {
                        if self.last_cr {
                            self.last_cr = false;
                        } else {
                            clean.push(b'\n');
                        }
                    }
                    b'\t' => {
                        clean.push(b'\t');
                        self.last_cr = false;
                    }
                    byte if byte < 0x20 || byte == 0x7f => {
                        self.last_cr = false;
                    }
                    byte => {
                        clean.push(byte);
                        self.last_cr = false;
                    }
                },
                VtState::Escape => match *byte {
                    b'[' => self.state = VtState::Csi,
                    b']' => self.state = VtState::Osc,
                    b'P' | b'X' | b'^' | b'_' => self.state = VtState::String,
                    0x20..=0x2f => {}
                    0x30..=0x7e => self.state = VtState::Ground,
                    _ => self.state = VtState::Ground,
                },
                VtState::Csi => match *byte {
                    0x40..=0x7e => self.state = VtState::Ground,
                    0x1b => self.state = VtState::Escape,
                    _ => {}
                },
                VtState::Osc => match *byte {
                    0x07 => self.state = VtState::Ground,
                    0x1b => self.state = VtState::OscEscape,
                    _ => {}
                },
                VtState::OscEscape => match *byte {
                    b'\\' => self.state = VtState::Ground,
                    0x07 => self.state = VtState::Ground,
                    0x1b => {}
                    _ => self.state = VtState::Osc,
                },
                VtState::String => {
                    if *byte == 0x1b {
                        self.state = VtState::StringEscape;
                    }
                }
                VtState::StringEscape => match *byte {
                    b'\\' => self.state = VtState::Ground,
                    0x1b => {}
                    _ => self.state = VtState::String,
                },
            }
        }
        if !clean.is_empty() {
            on_chunk(clean);
        }
    }
}

/// Discard the setup's output and wait for the first prompt marker emitted after the setup armed.
fn wait_for_armed(rx: &mut PtySubscription, prefix: Vec<u8>, cancel: &CancelToken) -> Result<(), ShellError> {
    let started = Instant::now();
    let mut filter = MarkerFilter::new(prefix);
    loop {
        if cancel.is_cancelled() {
            return Err(ShellError::Cancelled);
        }
        if started.elapsed() > Duration::from_secs(30) {
            return Err(ShellError::Spawn {
                path: PathBuf::from("<shared-terminal>"),
                message: "the shell did not return to its prompt; exit the interactive program in Shell or restart it before retrying".to_owned(),
            });
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(chunk) => {
                if filter.push_until(&chunk, &mut |_| {}, true).is_some() {
                    return Ok(());
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(ShellError::Spawn {
                    path: PathBuf::from("<shared-terminal>"),
                    message: "the terminal closed before the shell became ready".to_owned(),
                });
            }
        }
    }
}

/// The incremental filter that streams output but stops at the prompt's private OSC marker.
struct MarkerFilter {
    prefix: Vec<u8>,
    pending: Vec<u8>,
    bytes: u64,
}

impl MarkerFilter {
    fn new(prefix: Vec<u8>) -> Self {
        Self {
            prefix,
            pending: Vec::new(),
            bytes: 0,
        }
    }

    /// Feed a raw chunk. Returns the parsed marker when the prompt closes the run.
    fn push(&mut self, chunk: &[u8], on_chunk: &mut dyn FnMut(&[u8])) -> Option<Marker> {
        self.push_until(chunk, on_chunk, false)
    }

    fn push_until(&mut self, chunk: &[u8], on_chunk: &mut dyn FnMut(&[u8]), armed_only: bool) -> Option<Marker> {
        self.pending.extend_from_slice(chunk);
        let mut search = 0;
        let mut emit_len = self.pending.len();
        let mut found = None;
        while let Some(offset) = find(&self.pending[search..], &self.prefix) {
            let at = search + offset;
            search = at + self.prefix.len();
            let after = &self.pending[search..];
            // Never consume a later valid marker as part of a corrupt or overlong candidate.
            // Bound each scan and drain once, even when a chunk holds many false starts.
            if let Some(end) = after.iter().take(129).position(|byte| *byte == 0x07) {
                if let Ok(payload) = std::str::from_utf8(&after[..end])
                    && let Some(marker) = parse_payload(payload)
                    && (!armed_only || marker.ready)
                {
                    emit_len = at;
                    found = Some(marker);
                    break;
                }
            } else if after.len() <= 128 {
                emit_len = at;
                break;
            }
        }
        if emit_len == self.pending.len() {
            emit_len -= longest_suffix_prefix(&self.pending, &self.prefix);
        }
        if emit_len > 0 {
            self.bytes += emit_len as u64;
            on_chunk(&self.pending[..emit_len]);
        }
        if found.is_some() {
            self.pending.clear();
        } else {
            self.pending.drain(..emit_len);
        }
        found
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Marker {
    exit_code: Option<i32>,
    ready: bool,
}

fn parse_payload(payload: &str) -> Option<Marker> {
    let mut parts = payload.split(';');
    let code = parts.next()?.trim();
    let ok = parts.next()?.trim();
    let ready = parts.next()?.trim();
    if !matches!(ok, "0" | "1") || !matches!(ready, "0" | "1") || parts.next().is_some() {
        return None;
    }
    let code = if code.is_empty() { 0 } else { code.parse::<i32>().ok()? };
    // A dot-source boundary can succeed after native failure; normalized nonzero code wins.
    Some(Marker {
        exit_code: Some(if code == 0 && ok == "0" { 1 } else { code }),
        ready: ready == "1",
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn longest_suffix_prefix(pending: &[u8], prefix: &[u8]) -> usize {
    let max = prefix.len().saturating_sub(1).min(pending.len());
    for length in (1..=max).rev() {
        if pending.ends_with(&prefix[..length]) {
            return length;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(filter: &mut MarkerFilter, chunk: &[u8], output: &mut Vec<u8>) -> Option<Marker> {
        let mut sink = |bytes: &[u8]| output.extend_from_slice(bytes);
        filter.push(chunk, &mut sink)
    }

    #[test]
    fn the_marker_filters_escape_splits_and_reads_the_exit_code() {
        let prefix = b"\x1b]1337;barehand=7-0;".to_vec();
        let mut filter = MarkerFilter::new(prefix);
        let mut output = Vec::new();
        assert!(push(&mut filter, b"hello ", &mut output).is_none());
        assert!(push(&mut filter, b"\x1b]1337;barehand=7-0;", &mut output).is_none());
        assert_eq!(output, b"hello ");
        let marker = push(&mut filter, b"2;0;1\x07prompt", &mut output).expect("marker");
        assert_eq!(marker.exit_code, Some(2));
        assert!(marker.ready);
        assert_eq!(output, b"hello ");
        let prefix = b"\x1b]1337;barehand=9-0;".to_vec();
        let mut filter = MarkerFilter::new(prefix);
        let marker = push(&mut filter, b"out\x1b]1337;barehand=9-0;3;0;0\x07", &mut output).expect("marker");
        assert_eq!(marker.exit_code, Some(3));
        assert!(!marker.ready);
    }

    #[test]
    fn malformed_and_overlong_candidates_never_hide_the_next_prompt_at_any_split() {
        let prefix = b"\x1b]1337;barehand=7-0;";
        for damaged in [b"bad\x07".as_slice(), b"truncated", &[b'x'; 129], b"0;1;1;bad\x07"] {
            let noise = [b"before".as_slice(), prefix, damaged].concat();
            let stream = [noise.as_slice(), prefix, b"-9;0;1\x07"].concat();
            for split in 0..=stream.len() {
                let mut filter = MarkerFilter::new(prefix.to_vec());
                let mut output = Vec::new();
                let marker = push(&mut filter, &stream[..split], &mut output)
                    .or_else(|| push(&mut filter, &stream[split..], &mut output))
                    .expect("the valid marker must survive");
                assert_eq!(marker.exit_code, Some(-9), "split {split}");
                assert!(marker.ready);
                assert_eq!(output, noise, "split {split}");
                assert_eq!(filter.bytes, noise.len() as u64);
            }
        }
    }

    #[test]
    fn startup_ignores_unarmed_prompts_without_losing_the_ready_marker_in_the_same_chunk() {
        let mut filter = MarkerFilter::new(b"marker;".to_vec());
        let marker = filter
            .push_until(b"marker;0;1;0\x07setup marker;2;0;1\x07", &mut |_| {}, true)
            .unwrap();
        assert!(marker.ready);
        assert_eq!(marker.exit_code, Some(2));
    }

    #[test]
    fn the_ready_marker_is_read_from_the_last_field() {
        assert_eq!(
            parse_payload("0;0;1").unwrap(),
            Marker {
                exit_code: Some(1),
                ready: true
            }
        );
        assert_eq!(
            parse_payload(";1;0").unwrap(),
            Marker {
                exit_code: Some(0),
                ready: false
            }
        );
    }

    #[test]
    fn the_tool_text_drops_colour_cursor_and_clear_sequences() {
        let mut text = VtText::default();
        let mut out = Vec::new();
        text.push(
            b"\x1b[93mStart\x1b[0m\r\n\x1b[2J\x1b[?25l\x1b]0;title\x07tail",
            &mut |bytes| out.extend_from_slice(bytes),
        );
        assert_eq!(String::from_utf8_lossy(&out), "Start\ntail");
        let mut split = VtText::default();
        let mut out = Vec::new();
        split.push(b"a\x1b[9", &mut |bytes| out.extend_from_slice(bytes));
        split.push(b"3mb", &mut |bytes| out.extend_from_slice(bytes));
        assert_eq!(String::from_utf8_lossy(&out), "ab");
    }

    fn test_terminal() -> Option<SharedTerminal> {
        let engine = barehand_shell::discover_all().into_iter().next()?;
        let cwd = std::env::current_dir().unwrap();
        Some(SharedTerminal::launch(&engine.path, &cwd).expect("spawn terminal"))
    }

    /// Device tests must not hang on a missing exit marker. Cancellation also exercises recovery.
    fn device_run(bridge: &SharedTerminal, command: &str) -> (ShellResult, String) {
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        let (done, wait) = std::sync::mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            if wait.recv_timeout(Duration::from_secs(20)).is_err() {
                stop.cancel();
            }
        });
        let mut output = Vec::new();
        let result = bridge.run(command, &cancel, &mut |chunk| output.extend_from_slice(chunk));
        let _ = done.send(());
        watchdog.join().unwrap();
        let result = result.expect("shared terminal run");
        assert!(!result.cancelled, "completion marker timed out: {output:?}");
        (result, String::from_utf8(output).expect("valid UTF-8 output"))
    }

    #[test]
    fn a_nonzero_normalized_code_wins_over_dot_source_success() {
        assert_eq!(parse_payload("7;1;1").unwrap().exit_code, Some(7));
        assert_eq!(parse_payload("-9;1;1").unwrap().exit_code, Some(-9));
        assert_eq!(parse_payload("0;0;1").unwrap().exit_code, Some(1));
    }

    #[test]
    #[ignore = "device test: real PowerShell ConPTY status and shared scope"]
    fn final_native_and_powershell_errors_do_not_become_success_at_dot_source_boundary() {
        let bridge = test_terminal().expect("PowerShell is installed");
        for (command, expected) in [
            ("cmd.exe /d /c exit 7", 7),
            ("Write-Error 'expected-nonterminating-error'", 1),
            ("throw 'expected-terminating-error'", 1),
            ("$broken = (", 1),
            ("cmd.exe /d /c exit 0", 0),
            ("cmd.exe /d /c exit 8\nWrite-Output 'later-success'", 0),
            ("Write-Output 'no-stale-status'", 0),
            ("exit 13", 13),
            ("Write-Output 'alive-after-exit'", 0),
        ] {
            let (result, output) = device_run(&bridge, command);
            assert_eq!(result.exit_code, Some(expected), "{command}: {output:?}");
        }
        device_run(&bridge, "$shared_regression_value = 'shared-value'");
        let (_, output) = device_run(&bridge, "Write-Output $shared_regression_value");
        assert!(output.contains("shared-value"), "{output:?}");
    }

    #[test]
    #[ignore = "device test: real PowerShell ConPTY unicode and long output"]
    fn unicode_and_long_output_keep_the_final_completion_marker() {
        let bridge = test_terminal().expect("PowerShell is installed");
        let (result, output) = device_run(
            &bridge,
            "1..1200 | ForEach-Object { Write-Output ('row-' + $_ + '-漢字-😀-' + ('x' * 80)) }\nWrite-Output 'UNICODE-FINAL-TAIL'",
        );
        assert_eq!(result.exit_code, Some(0), "{output:?}");
        assert!(output.contains("漢字-😀"), "missing Unicode");
        assert!(output.contains("UNICODE-FINAL-TAIL"), "missing final tail");
        assert!(output.len() > 100_000, "short capture: {}", output.len());
        assert!(!output.contains('\u{fffd}'));
    }

    fn run_in_shared_terminal(command: &str, expected: &str) {
        let Some(bridge) = test_terminal() else {
            return;
        };
        let cancel = CancelToken::new();
        let mut output = Vec::new();
        let result = bridge
            .run(command, &cancel, &mut |chunk| output.extend_from_slice(chunk))
            .expect("shared run");
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains(expected), "{text:?}");
        assert_eq!(result.exit_code, Some(0), "{text:?}");
        let mut output = Vec::new();
        let result = bridge
            .run(command, &cancel, &mut |chunk| output.extend_from_slice(chunk))
            .expect("second shared run");
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains(expected), "{text:?}");
        assert_eq!(result.exit_code, Some(0), "{text:?}");
    }

    #[test]
    #[ignore = "device test: spawns a real PowerShell ConPTY"]
    fn a_shared_terminal_runs_the_model_command_and_waits_for_the_next_prompt() {
        run_in_shared_terminal("Write-Output 'shared-ok'", "shared-ok");
    }
    #[test]
    fn submission_is_a_single_command_even_for_quoted_paths() {
        let command = script_invocation(Path::new("C:/a'b/tool.ps1"));
        assert!(command.contains(". 'C:/a''b/tool.ps1'"));
        assert!(command.contains("$env:GIT_PAGER='cat'"));
        assert_eq!(command.bytes().filter(|byte| *byte == b'\r').count(), 1);
        assert!(!command.contains('\n'));
    }

    #[test]
    #[ignore = "device test: spawns a real PowerShell ConPTY"]
    fn a_multiline_tool_executes_through_its_last_line() {
        run_in_shared_terminal(
            "Write-Output 'first-line'\nStart-Sleep -Milliseconds 80\nWrite-Output 'last-line'",
            "last-line",
        );
    }

    #[test]
    #[ignore = "device test: spawns a real PowerShell ConPTY"]
    fn here_strings_and_blank_lines_do_not_require_an_extra_return() {
        run_in_shared_terminal(
            "$value = @'\nalpha\n\nbeta\n'@\nWrite-Output $value\nWrite-Output 'script-finished'",
            "script-finished",
        );
    }

    #[test]
    #[ignore = "device test: spawns a real PowerShell ConPTY"]
    fn git_output_never_stops_in_an_implicit_pager() {
        run_in_shared_terminal(
            "git -c core.pager=less log -20 --oneline\nWrite-Output 'pager-finished'",
            "pager-finished",
        );
    }

    #[test]
    #[ignore = "device test: spawns a real PowerShell ConPTY"]
    fn large_output_does_not_wait_for_return() {
        run_in_shared_terminal(
            "1..2000 | ForEach-Object { Write-Output ('row-' + $_) }\nWrite-Output 'output-finished'",
            "output-finished",
        );
    }

    #[test]
    fn unterminated_prompt_marker_cannot_grow_capture_memory() {
        let mut filter = MarkerFilter::new(b"marker;".to_vec());
        let mut bytes = 0usize;
        assert!(filter.push(b"marker;", &mut |_| {}).is_none());
        for _ in 0..1000 {
            assert!(filter.push(&[b'x'; 1024], &mut |chunk| bytes += chunk.len()).is_none());
            assert!(filter.pending.len() <= filter.prefix.len() + 128);
        }
        assert_eq!(bytes, 1_024_007);
    }

    #[test]
    #[ignore = "device test: spawns a real PowerShell ConPTY"]
    fn cancellation_recovers_the_prompt_before_the_next_tool() {
        let Some(bridge) = test_terminal() else {
            return;
        };
        bridge
            .run("Write-Output 'ready'", &CancelToken::new(), &mut |_| {})
            .unwrap();
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            stop.cancel();
        });
        let started = Instant::now();
        let result = bridge.run("Start-Sleep -Seconds 60", &cancel, &mut |_| {}).unwrap();
        timer.join().unwrap();
        assert!(result.cancelled);
        assert!(started.elapsed() < Duration::from_secs(4));
        let mut output = Vec::new();
        let result = bridge
            .run("Write-Output 'recovered'", &CancelToken::new(), &mut |chunk| {
                output.extend_from_slice(chunk)
            })
            .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(String::from_utf8_lossy(&output).contains("recovered"));
        bridge.note_user_input("界".repeat(3000).as_bytes());
        assert!(bridge.take_user_input().len() <= 8000);
    }

    #[test]
    #[ignore = "device test: spawns a real PowerShell ConPTY"]
    fn cancellation_does_not_wait_for_another_call_to_release_the_terminal() {
        let Some(bridge) = test_terminal() else {
            return;
        };
        let guard = bridge.run_lock.lock().unwrap();
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            stop.cancel();
        });
        let started = Instant::now();
        assert!(matches!(
            bridge.run("Write-Output 'must not run'", &cancel, &mut |_| {}),
            Err(ShellError::Cancelled)
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        timer.join().unwrap();
        drop(guard);
    }
}
