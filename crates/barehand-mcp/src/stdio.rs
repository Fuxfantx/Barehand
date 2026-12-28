//! A stdio MCP server: JSON-RPC lines over the child's stdin/stdout.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio as ProcessStdio};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use barehand_core::config::McpServerConfig;
use barehand_shell::process::JobChild;
use serde_json::Value;

use crate::client::Transport;
use crate::{McpError, spec::expand};

const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_QUEUED_MESSAGES: usize = 8;
const MAX_DIAGNOSTIC_BYTES: usize = 2048;
const REUSABLE_LINE_BYTES: usize = 64 * 1024;

/// A child process and its line-delimited JSON-RPC pipe.
pub(crate) struct Stdio {
    child: Option<JobChild>,
    writer: Option<SyncSender<Vec<u8>>>,
    written: Option<Receiver<std::io::Result<()>>>,
    timeout: Duration,
    rx: Option<Receiver<Option<Value>>>,
    said: Arc<Mutex<VecDeque<String>>>,
    readers: Vec<JoinHandle<()>>,
}

impl Stdio {
    pub(crate) fn spawn(spec: &McpServerConfig, timeout: Duration) -> Result<Self, McpError> {
        let command = spec
            .command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .ok_or_else(|| McpError::new("The server has no command."))?;
        let (program, use_cmd) = resolve_program(command);
        let comspec = std::env::var_os("ComSpec")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("cmd.exe"));
        let mut builder = if use_cmd {
            let mut builder = Command::new(comspec);
            builder.arg("/D").arg("/C");
            let line = script_line(&program, &spec.args);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                builder.raw_arg(line);
            }
            #[cfg(not(windows))]
            {
                builder.arg(line);
            }
            builder
        } else {
            let mut builder = Command::new(&program);
            builder.args(&spec.args);
            builder
        };
        if let Some(folder) = spec.cwd.as_deref().map(str::trim).filter(|folder| !folder.is_empty()) {
            builder.current_dir(folder);
        }
        for (name, value) in &spec.env {
            builder.env(name, expand(value));
        }
        builder
            .stdin(ProcessStdio::piped())
            .stdout(ProcessStdio::piped())
            .stderr(ProcessStdio::piped());
        let mut child = JobChild::spawn(&mut builder)
            .map_err(|error| McpError::new(format!("could not start `{}` ({error})", program.display())))?;
        let stdout = child.child_mut().stdout.take();
        let stderr = child.child_mut().stderr.take();
        let stdin = child.child_mut().stdin.take();
        let (writer, writes) = sync_channel::<Vec<u8>>(1);
        let (wrote, written) = sync_channel::<std::io::Result<()>>(1);
        let (tx, rx) = sync_channel::<Option<Value>>(MAX_QUEUED_MESSAGES);
        let said = Arc::new(Mutex::new(VecDeque::new()));
        // Install ownership before creating workers: every partial-start failure uses the same
        // disconnect / tree termination / bounded worker cleanup path as normal shutdown.
        let mut pipe = Self {
            child: Some(child),
            writer: Some(writer),
            written: Some(written),
            timeout,
            rx: Some(rx),
            said: Arc::clone(&said),
            readers: Vec::new(),
        };
        if let Some(mut stdin) = stdin {
            match thread::Builder::new().name("barehand-mcp-stdin".into()).spawn(move || {
                while let Ok(message) = writes.recv() {
                    let result = stdin.write_all(&message).and_then(|()| stdin.flush());
                    let failed = result.is_err();
                    if wrote.send(result).is_err() || failed {
                        break;
                    }
                }
            }) {
                Ok(handle) => pipe.readers.push(handle),
                Err(error) => {
                    return Err(McpError::new(format!("could not start the MCP writer ({error})")));
                }
            }
        }
        if let Some(stdout) = stdout {
            let said_out = Arc::clone(&said);
            if let Ok(handle) = thread::Builder::new()
                .name("barehand-mcp-stdout".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    let mut line = Vec::new();
                    loop {
                        match read_line_limited(&mut reader, &mut line, MAX_MESSAGE_BYTES, false) {
                            Ok(Some(false)) => {}
                            Ok(Some(true)) => {
                                push_said(&said_out, "MCP stdout message exceeds 8 MiB");
                                break;
                            }
                            Ok(None) => break,
                            Err(error) => {
                                push_said(&said_out, &format!("could not read MCP stdout ({error})"));
                                break;
                            }
                        }
                        let message = stdout_message(&mut line, &said_out);
                        // Backpressure a burst without retaining a one-off multi-MiB
                        // input buffer during a blocked send or the next idle read.
                        if let Some(value) = message
                            && tx.send(Some(value)).is_err()
                        {
                            break;
                        }
                    }
                    let _ = tx.send(None);
                })
            {
                pipe.readers.push(handle);
            }
        }
        if let Some(stderr) = stderr {
            let said_err = Arc::clone(&said);
            if let Ok(handle) = thread::Builder::new()
                .name("barehand-mcp-stderr".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    let mut line = Vec::new();
                    while let Ok(Some(_)) = read_line_limited(&mut reader, &mut line, MAX_DIAGNOSTIC_BYTES, true) {
                        let text = String::from_utf8_lossy(&line);
                        if !text.trim().is_empty() {
                            push_said(&said_err, text.trim());
                        }
                    }
                })
            {
                pipe.readers.push(handle);
            }
        }
        if pipe.readers.len() != 3 {
            return Err(McpError::new("could not start all MCP pipe workers"));
        }
        Ok(pipe)
    }

    // A blocked write cannot deliver stdin EOF, so waiting for graceful
    // shutdown here only adds two seconds to the configured deadline.
    fn abort(&mut self) {
        drop(self.child.take());
        self.close();
    }

    fn said(&self) -> String {
        let Ok(guard) = self.said.lock() else {
            return String::new();
        };
        // Select only the last 2000 scalar values, including trailing newlines, without
        // repeated front insertion or an intermediate character vector.
        let mut remaining = 2000;
        let mut suffixes = Vec::new();
        for line in guard.iter().rev() {
            if remaining == 0 {
                break;
            }
            remaining -= 1;
            let start = line
                .char_indices()
                .rev()
                .nth(remaining)
                .map_or(0, |(index, ch)| index + ch.len_utf8());
            let suffix = &line[start..];
            remaining -= suffix.chars().count();
            suffixes.push(suffix);
        }
        let mut tail = String::new();
        for suffix in suffixes.into_iter().rev() {
            tail.push_str(suffix);
            tail.push('\n');
        }
        if tail.trim().is_empty() {
            return String::new();
        }
        format!("; it said:\n{tail}")
    }
}

impl Transport for Stdio {
    fn set_send_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    fn send(&mut self, message: &Value) -> Result<(), McpError> {
        let started = Instant::now();
        let Some(writer) = self.writer.as_ref() else {
            return Err(McpError::new(format!("the server stopped{}", self.said())));
        };
        let mut message = serde_json::to_vec(message)
            .map_err(|error| McpError::new(format!("could not encode the request ({error})")))?;
        if message.len() >= MAX_MESSAGE_BYTES {
            return Err(McpError::new("the MCP request exceeds 8 MiB"));
        }
        message.push(b'\n');
        if started.elapsed() >= self.timeout {
            self.abort();
            return Err(McpError::new(
                "the server did not read the request before the send deadline",
            ));
        }
        if writer.try_send(message).is_err() {
            self.abort();
            return Err(McpError::new(format!("the MCP writer stopped{}", self.said())));
        }
        match self
            .written
            .as_ref()
            .expect("live writer has acknowledgements")
            .recv_timeout(self.timeout.saturating_sub(started.elapsed()))
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.abort();
                Err(McpError::new(format!("the server stopped ({error}){}", self.said())))
            }
            Err(error) => {
                // A plugin that stops reading stdin must not hang the helper on a pipe write.
                // Close the client on timeout so a late write cannot be mistaken for a later ack.
                self.abort();
                Err(McpError::new(format!(
                    "the server did not read the request ({error}){}",
                    self.said()
                )))
            }
        }
    }

    fn receive(&mut self, timeout: Duration) -> Result<Value, McpError> {
        let Some(rx) = &self.rx else {
            return Err(McpError::new(format!("the server stopped{}", self.said())));
        };
        match rx.recv_timeout(timeout) {
            Ok(Some(value)) => Ok(value),
            Ok(None) => {
                self.close();
                Err(McpError::new(format!(
                    "the server closed its output before replying{}",
                    self.said()
                )))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                self.abort();
                Err(McpError::new(format!(
                    "no answer from the server in {} seconds{}",
                    timeout.as_secs_f64(),
                    self.said()
                )))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.close();
                Err(McpError::new(format!("the server stopped{}", self.said())))
            }
        }
    }

    fn close(&mut self) {
        // Disconnect both bounded output queues before waiting: stdout may be blocked sending
        // a reply, and stdin may be blocked sending an acknowledgement.
        self.writer.take();
        self.written.take();
        self.rx.take();
        if let Some(mut child) = self.child.take() {
            // An idle writer drops stdin promptly, allowing a cooperative server to shut down.
            // A blocked write gets only the same fixed grace period, never an unbounded join.
            let started = Instant::now();
            loop {
                match child.child_mut().try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) if started.elapsed() >= Duration::from_secs(2) => break,
                    Ok(None) => thread::sleep(Duration::from_millis(10)),
                }
            }
            // Always close the Job, even when the root has exited: descendants can still own
            // all three anonymous pipes. Tree termination releases their synchronous pipe I/O.
            drop(child);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.readers.iter().any(|handle| !handle.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        for handle in self.readers.drain(..) {
            // Normally all workers have exited after Job closure and queue disconnection. Keep
            // shutdown bounded even if the OS fails to release an outstanding synchronous I/O.
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for Stdio {
    fn drop(&mut self) {
        self.close();
    }
}

fn stdout_message(line: &mut Vec<u8>, said: &Mutex<VecDeque<String>>) -> Option<Value> {
    // Parse valid JSON directly, without a second UTF-8 pass. Only the bounded
    // diagnostic excerpt may be decoded lossily, never a protocol message.
    let bytes = line.trim_ascii();
    let message = if bytes.first() == Some(&b'{') {
        serde_json::from_slice(line).ok()
    } else {
        None
    };
    if message.is_none() && !bytes.is_empty() {
        let excerpt = &bytes[..bytes.len().min(MAX_DIAGNOSTIC_BYTES)];
        push_said(said, String::from_utf8_lossy(excerpt).trim());
    }
    if line.capacity() > REUSABLE_LINE_BYTES {
        *line = Vec::new();
    }
    message
}

fn push_said(buffer: &Mutex<VecDeque<String>>, line: &str) {
    if let Ok(mut guard) = buffer.lock() {
        if guard.len() >= 40 {
            guard.pop_front();
        }
        let end = line.floor_char_boundary(MAX_DIAGNOSTIC_BYTES);
        guard.push_back(line[..end].to_owned());
    }
}

/// Read and consume a line without ever allocating more than `limit` bytes. Oversized stderr
/// lines are clipped while the remainder is drained, so a noisy plugin cannot block on stderr.
/// Returns Some(truncated), or None at EOF. The byte buffer is reused between messages.
fn read_line_limited(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    limit: usize,
    drain: bool,
) -> std::io::Result<Option<bool>> {
    line.clear();
    let mut truncated = false;
    let mut any = false;
    loop {
        let bytes = match reader.fill_buf() {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if bytes.is_empty() {
            return Ok(any.then_some(truncated));
        }
        any = true;
        let newline = bytes.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(bytes.len(), |index| index + 1);
        let take = count.min(limit.saturating_sub(line.len()));
        line.extend_from_slice(&bytes[..take]);
        truncated |= take < count;
        reader.consume(count);
        if newline.is_some() || (truncated && !drain) {
            return Ok(Some(truncated));
        }
    }
}

fn resolve_program(command: &str) -> (PathBuf, bool) {
    let path = Path::new(command);
    if command.contains(['\\', '/']) || path.extension().is_some() {
        return (path.to_path_buf(), is_batch(command));
    }
    let extensions: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned())
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if let Some(paths) = std::env::var_os("PATH") {
        for folder in std::env::split_paths(&paths) {
            for extension in &extensions {
                let candidate = folder.join(format!("{command}{extension}"));
                if candidate.is_file() {
                    let batch = matches!(extension.as_str(), ".bat" | ".cmd");
                    return (candidate, batch);
                }
            }
        }
    }
    (path.to_path_buf(), false)
}

fn is_batch(command: &str) -> bool {
    Path::new(command)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat"))
}

fn script_line(program: &Path, args: &[String]) -> String {
    let mut line = quote_arg(&program.to_string_lossy());
    for arg in args {
        line.push(' ');
        line.push_str(&quote_arg(arg));
    }
    line
}

fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes.saturating_mul(2) {
                    out.push('\\');
                }
                backslashes = 0;
                out.push_str("\\\"");
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..backslashes.saturating_mul(2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Seek};

    #[test]
    fn stdout_keeps_valid_json_strict_and_releases_large_scratch_before_waiting() {
        let said = Mutex::new(VecDeque::new());
        let mut line = format!(" {{\"result\":\"{}\"}}\r\n", "字".repeat(REUSABLE_LINE_BYTES)).into_bytes();
        let value = stdout_message(&mut line, &said).unwrap();
        assert_eq!(value["result"].as_str().unwrap().len(), 3 * REUSABLE_LINE_BYTES);
        assert_eq!(line.capacity(), 0);
        assert!(said.lock().unwrap().is_empty());
        line.extend_from_slice(b"{\"id\":7,\"result\":\"\xff\"}\n");
        assert!(stdout_message(&mut line, &said).is_none());
        line.resize(MAX_MESSAGE_BYTES, 0xff);
        assert!(stdout_message(&mut line, &said).is_none());
        assert_eq!(line.capacity(), 0);
        assert!(
            said.lock()
                .unwrap()
                .iter()
                .all(|line| line.len() <= MAX_DIAGNOSTIC_BYTES)
        );
    }

    #[test]
    fn interrupted_reads_preserve_a_partly_read_line() {
        struct Interrupted(u8);
        impl std::io::Read for Interrupted {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                self.0 += 1;
                let bytes: &[u8] = match self.0 {
                    1 => b"left",
                    2 => return Err(std::io::ErrorKind::Interrupted.into()),
                    3 => b"right\n",
                    _ => b"",
                };
                out[..bytes.len()].copy_from_slice(bytes);
                Ok(bytes.len())
            }
        }
        let mut input = BufReader::new(Interrupted(0));
        let mut line = Vec::new();
        assert_eq!(
            read_line_limited(&mut input, &mut line, 64, false).unwrap(),
            Some(false)
        );
        assert_eq!(line, b"leftright\n");
    }

    #[test]
    fn oversized_lines_are_bounded_and_the_next_line_survives() {
        let mut input = vec![b'x'; 128 * 1024];
        input.extend_from_slice(b"\nnext\n");
        let mut reader = BufReader::with_capacity(17, Cursor::new(input));
        let mut line = Vec::new();
        assert_eq!(read_line_limited(&mut reader, &mut line, 64, true).unwrap(), Some(true));
        assert_eq!(line.len(), 64);
        assert_eq!(
            read_line_limited(&mut reader, &mut line, 64, true).unwrap(),
            Some(false)
        );
        assert_eq!(line, b"next\n");
        assert_eq!(read_line_limited(&mut reader, &mut line, 64, true).unwrap(), None);
    }

    #[test]
    fn unterminated_final_lines_are_returned_once() {
        let mut reader = Cursor::new(b"final");
        let mut line = Vec::new();
        assert_eq!(read_line_limited(&mut reader, &mut line, 5, true).unwrap(), Some(false));
        assert_eq!(line, b"final");
        assert_eq!(read_line_limited(&mut reader, &mut line, 5, true).unwrap(), None);
    }

    #[test]
    fn diagnostics_are_bounded_by_count_and_utf8_byte_size() {
        let said = Arc::new(Mutex::new(VecDeque::new()));
        for _ in 0..100 {
            push_said(&said, &"🌍".repeat(10_000));
        }
        let buffer = said.lock().unwrap();
        assert_eq!(buffer.len(), 40);
        assert!(buffer.iter().all(|line| line.len() <= MAX_DIAGNOSTIC_BYTES));
    }
    #[test]
    fn oversized_stdout_is_rejected_without_waiting_for_a_newline() {
        let mut reader = BufReader::with_capacity(32, Cursor::new(vec![b'x'; 1024]));
        let mut line = Vec::new();
        assert_eq!(
            read_line_limited(&mut reader, &mut line, 64, false).unwrap(),
            Some(true)
        );
        assert_eq!(line.len(), 64);
        assert!(reader.stream_position().unwrap() < 1024);
    }
    // Run this test in a subprocess to exercise the real anonymous pipes without depending on
    // PowerShell, Python, or any plugin installation. The test harness's own text is diagnostic.
    #[test]
    #[ignore = "subprocess fixture"]
    #[allow(
        clippy::zombie_processes,
        reason = "Windows fixture intentionally leaves a descendant to the owning Job; its process handle is closed normally"
    )]
    fn child_fixture() {
        match std::env::var("BAREHAND_MCP_TEST_CHILD").as_deref() {
            Ok("echo") => {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line).unwrap();
                print!("{line}");
                std::io::stdout().flush().unwrap();
            }
            Ok("burst") => {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line).unwrap();
                for id in 0..40 {
                    println!("{}", serde_json::json!({"jsonrpc":"2.0", "id":id, "result":{}}));
                }
                std::io::stdout().flush().unwrap();
            }
            Ok(mode @ ("tree-live" | "tree-exited" | "tree-burst")) => {
                let child = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "stdio::tests::child_fixture", "--ignored", "--nocapture"])
                    .env("BAREHAND_MCP_TEST_CHILD", "leaf")
                    .stdin(ProcessStdio::inherit())
                    .stdout(ProcessStdio::inherit())
                    .stderr(ProcessStdio::inherit())
                    .spawn()
                    .unwrap();
                println!("{}", serde_json::json!({"descendant": child.id()}));
                if mode == "tree-burst" {
                    for id in 0..40 {
                        println!("{}", serde_json::json!({"id": id}));
                    }
                }
                std::io::stdout().flush().unwrap();
                if mode == "tree-exited" {
                    std::process::exit(0);
                }
                std::thread::sleep(Duration::from_secs(60));
            }
            Ok("leaf") => {
                eprint!("descendant holding stderr");
                std::io::stderr().flush().unwrap();
                std::thread::sleep(Duration::from_secs(60));
            }
            Ok("graceful") => {
                let mut line = String::new();
                assert_eq!(std::io::stdin().read_line(&mut line).unwrap(), 0);
                std::fs::write(std::env::var_os("BAREHAND_MCP_EOF_MARKER").unwrap(), "eof").unwrap();
            }
            Ok("blocked") => std::thread::sleep(Duration::from_secs(20)),
            _ => {}
        }
    }

    fn fixture_spec(mode: &str) -> McpServerConfig {
        McpServerConfig {
            command: Some(std::env::current_exe().unwrap().to_string_lossy().into_owned()),
            args: vec![
                "--exact".into(),
                "stdio::tests::child_fixture".into(),
                "--ignored".into(),
                "--nocapture".into(),
            ],
            env: [("BAREHAND_MCP_TEST_CHILD".into(), mode.into())].into_iter().collect(),
            ..McpServerConfig::default()
        }
    }

    #[test]
    fn stdio_round_trip_with_a_real_child() {
        let mut pipe = Stdio::spawn(&fixture_spec("echo"), Duration::from_secs(5)).unwrap();
        let value = serde_json::json!({"jsonrpc": "2.0", "id": 9, "result": {"ok": true}});
        pipe.send(&value).unwrap();
        assert_eq!(pipe.receive(Duration::from_secs(5)).unwrap(), value);
        pipe.close();
    }

    #[test]
    fn receive_timeout_releases_the_job_and_all_workers_before_returning() {
        let mut pipe = Stdio::spawn(&fixture_spec("blocked"), Duration::from_secs(5)).unwrap();
        let error = pipe.receive(Duration::ZERO).unwrap_err();
        assert!(error.0.contains("no answer"));
        assert!(pipe.child.is_none() && pipe.readers.is_empty());
        assert!(pipe.writer.is_none() && pipe.rx.is_none());
    }

    #[test]
    fn a_plugin_that_never_reads_stdin_cannot_hang_a_large_write() {
        let mut pipe = Stdio::spawn(&fixture_spec("blocked"), Duration::from_millis(100)).unwrap();
        let started = Instant::now();
        let error = pipe
            .send(&serde_json::json!({"payload": "x".repeat(1024 * 1024)}))
            .unwrap_err();
        assert!(error.0.contains("did not read"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(pipe.child.is_none());
    }
    #[test]
    fn reply_bursts_are_backpressured_without_dropping_messages() {
        let mut pipe = Stdio::spawn(&fixture_spec("burst"), Duration::from_secs(5)).unwrap();
        pipe.send(&serde_json::json!({"method":"start"})).unwrap();
        // Give the child time to fill the eight-message queue before consuming anything.
        std::thread::sleep(Duration::from_millis(100));
        for id in 0..40 {
            let message = pipe.receive(Duration::from_secs(5)).unwrap();
            assert_eq!(message["id"], id);
        }
        assert!(pipe.receive(Duration::from_secs(5)).is_err());
        pipe.close();
    }

    #[test]
    fn closing_a_full_reply_queue_releases_its_reader() {
        let mut pipe = Stdio::spawn(&fixture_spec("burst"), Duration::from_secs(5)).unwrap();
        pipe.send(&serde_json::json!({"method":"start"})).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        pipe.close();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(pipe.rx.is_none());
        assert!(pipe.receive(Duration::from_secs(5)).unwrap_err().0.contains("stopped"));
    }
    // Independent cleanup even if assertions fail after dropping the transport under test.
    struct DescendantCleanup(u32);
    impl DescendantCleanup {
        fn alive(&self) -> bool {
            let output = Command::new("tasklist.exe")
                .args(["/FI", &format!("PID eq {}", self.0), "/NH", "/FO", "CSV"])
                .output()
                .expect("tasklist must be available on Windows");
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).contains(&format!("\",\"{}\",", self.0))
        }
    }
    impl Drop for DescendantCleanup {
        fn drop(&mut self) {
            let _ = Command::new("taskkill.exe")
                .args(["/PID", &self.0.to_string(), "/T", "/F"])
                .stdout(ProcessStdio::null())
                .stderr(ProcessStdio::null())
                .status();
        }
    }

    fn tree(mode: &str) -> (DescendantCleanup, Stdio) {
        let mut pipe = Stdio::spawn(&fixture_spec(mode), Duration::from_millis(100)).unwrap();
        let ready = pipe.receive(Duration::from_secs(5)).unwrap();
        let cleanup = DescendantCleanup(ready["descendant"].as_u64().unwrap() as u32);
        assert!(cleanup.alive(), "fixture descendant must start alive");
        (cleanup, pipe)
    }
    fn root_exited(pipe: &mut Stdio) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while pipe.child.as_mut().unwrap().child_mut().try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "fixture root failed to exit");
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn workers_finished(workers: Vec<JoinHandle<()>>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while workers.iter().any(|worker| !worker.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            workers.iter().all(JoinHandle::is_finished),
            "pipe worker retained after shutdown"
        );
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[test]
    fn shutdown_kills_descendants_and_releases_all_inherited_pipe_workers() {
        let (cleanup, mut pipe) = tree("tree-live");
        let workers = std::mem::take(&mut pipe.readers);
        let started = Instant::now();
        pipe.close();
        workers_finished(workers);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!cleanup.alive(), "descendant survived shutdown");
    }
    #[test]
    fn drop_kills_descendants_even_after_the_root_has_exited() {
        let (cleanup, mut pipe) = tree("tree-exited");
        root_exited(&mut pipe);
        let workers = std::mem::take(&mut pipe.readers);
        let started = Instant::now();
        drop(pipe);
        workers_finished(workers);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!cleanup.alive(), "descendant survived Drop of exited root");
    }
    #[test]
    fn blocked_write_timeout_kills_exited_roots_pipe_holding_descendant() {
        let (cleanup, mut pipe) = tree("tree-exited");
        root_exited(&mut pipe);
        let workers = std::mem::take(&mut pipe.readers);
        let started = Instant::now();
        let error = pipe
            .send(&serde_json::json!({"payload": "x".repeat(1024 * 1024)}))
            .unwrap_err();
        assert!(error.0.contains("did not read"), "{error}");
        workers_finished(workers);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!cleanup.alive(), "descendant survived write timeout");
    }

    #[test]
    fn full_reply_and_ack_queues_do_not_retain_workers_or_descendants() {
        let (cleanup, mut pipe) = tree("tree-burst");
        // Leave replies unconsumed; also fill the ack queue, blocking the next ack send.
        for _ in 0..3 {
            pipe.writer.as_ref().unwrap().try_send(b"{}\n".to_vec()).unwrap();
            thread::sleep(Duration::from_millis(100));
        }
        assert!(matches!(
            pipe.writer.as_ref().unwrap().try_send(b"{}\n".to_vec()),
            Err(std::sync::mpsc::TrySendError::Full(_))
        ));
        let workers = std::mem::take(&mut pipe.readers);
        let started = Instant::now();
        pipe.close();
        workers_finished(workers);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!cleanup.alive(), "descendant survived full-queue shutdown");
        pipe.close();
    }
    #[test]
    fn shutdown_preserves_graceful_stdin_eof_opportunity() {
        let path = std::env::temp_dir().join(format!(
            "barehand-mcp-eof-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        struct Marker(PathBuf);
        impl Drop for Marker {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let marker = Marker(path);
        let mut spec = fixture_spec("graceful");
        spec.env.insert(
            "BAREHAND_MCP_EOF_MARKER".into(),
            marker.0.to_string_lossy().into_owned(),
        );
        let mut pipe = Stdio::spawn(&spec, Duration::from_secs(5)).unwrap();
        pipe.close();
        assert_eq!(std::fs::read_to_string(&marker.0).unwrap(), "eof");
    }

    #[test]
    fn diagnostic_tail_preserves_the_last_2000_unicode_scalars() {
        let mut pipe = Stdio::spawn(&fixture_spec("echo"), Duration::from_secs(5)).unwrap();
        pipe.close();
        let lines = ["a".repeat(2048), "界".repeat(600), "z".repeat(1000)];
        for line in &lines {
            push_said(&pipe.said, line);
        }
        let buffer = pipe.said.lock().unwrap();
        let all: String = buffer.iter().map(|line| format!("{line}\n")).collect();
        drop(buffer);
        let expected: String = all.chars().skip(all.chars().count().saturating_sub(2000)).collect();
        assert_eq!(pipe.said(), format!("; it said:\n{expected}"));
    }
}
