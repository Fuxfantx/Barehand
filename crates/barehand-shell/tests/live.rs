//! Tests against the interpreters actually installed on this Windows machine.
//!
//! Each test skips politely when PowerShell is absent, so the suite stays green on a
//! machine with a different tool set. On a normal developer machine it exercises the Job Object,
//! the merged pipe, exit codes and cancellation end to end.

use std::path::Path;
use std::time::{Duration, Instant};

use barehand_core::CancelToken;
use barehand_shell::{RunRequest, ShellError, execute, registry};

fn engine() -> Option<barehand_core::script::ShellInstance> {
    let registry = registry();
    registry.resolve_default().cloned()
}

fn run(
    engine: &barehand_core::script::ShellInstance,
    command: &str,
    cancel: &CancelToken,
    session: Option<&str>,
) -> (Vec<u8>, Result<barehand_shell::ShellResult, ShellError>) {
    let mut output = Vec::new();
    let request = RunRequest {
        engine,
        command,
        cwd: Path::new(env!("CARGO_MANIFEST_DIR")),
        cancel,
        session_id: session,
        extra_env: &[],
        env_policy: None,
    };
    let result = execute(&request, &mut |chunk| output.extend_from_slice(chunk));
    (output, result)
}

#[test]
fn powershell_reports_output_and_exit_code() {
    let Some(engine) = engine() else {
        eprintln!("skipped: no PowerShell installed");
        return;
    };
    let script = "Write-Output 'hello'; Write-Output '世界'; [Console]::Error.WriteLine('oops'); exit 7";
    let cancel = CancelToken::new();
    let (bytes, result) = run(&engine, script, &cancel, Some("session-42"));
    let result = result.expect("the command should start");
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("hello"), "output was {text:?} for {}", engine.label());
    assert!(text.contains("世界"), "output was {text:?}");
    assert!(text.contains("oops"), "stderr should be merged: {text:?}");
    assert_eq!(result.exit_code, Some(7), "for {} output {text:?}", engine.label());
    assert!(!result.killed);
    assert!(result.output_bytes > 0);
}

#[test]
fn the_session_variable_reaches_the_script() {
    let Some(engine) = engine() else {
        eprintln!("skipped: no PowerShell installed");
        return;
    };
    let cancel = CancelToken::new();
    let (bytes, result) = run(
        &engine,
        "Write-Output $env:BAREHAND_SESSION",
        &cancel,
        Some("session-42"),
    );
    let result = result.unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert!(String::from_utf8_lossy(&bytes).contains("session-42"));
}

#[test]
fn cancelling_stops_a_long_command_quickly() {
    let Some(engine) = engine() else {
        eprintln!("skipped: no PowerShell installed");
        return;
    };
    let cancel = CancelToken::new();
    let stopper = cancel.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        stopper.cancel();
    });
    let started = Instant::now();
    let (_bytes, result) = run(&engine, "Start-Sleep -Seconds 20", &cancel, None);
    handle.join().unwrap();
    let result = result.unwrap();
    assert!(result.cancelled);
    assert!(result.killed);
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn a_cancel_before_start_does_not_spawn() {
    let Some(engine) = engine() else {
        eprintln!("skipped: no PowerShell installed");
        return;
    };
    let cancel = CancelToken::new();
    cancel.cancel();
    let (bytes, result) = run(&engine, "Write-Output never", &cancel, None);
    assert!(matches!(result, Err(ShellError::Cancelled)));
    assert!(bytes.is_empty());
}

#[test]
fn all_discovered_interpreters_are_described() {
    let registry = registry();
    let instances = registry.all();
    assert!(
        !instances.is_empty(),
        "this Windows machine should have at least one interpreter"
    );
    for instance in instances {
        println!("{}", instance.label());
        assert!(instance.path.is_file());
    }
}

#[test]
fn cancellation_is_not_starved_by_continuous_output_and_a_slow_consumer() {
    let Some(engine) = engine() else {
        return;
    };
    let cancel = CancelToken::new();
    let stopper = cancel.clone();
    let (began, output_started) = std::sync::mpsc::sync_channel(1);
    let handle = std::thread::spawn(move || {
        // Start measuring congestion only after the child actually writes. Process startup
        // under x64 emulation can exceed a fixed launch-relative timer.
        let active = output_started.recv_timeout(Duration::from_secs(10)).is_ok();
        if active {
            std::thread::sleep(Duration::from_millis(150));
        }
        stopper.cancel();
        active
    });
    let request = RunRequest {
        engine: &engine,
        command: "$s = 'x' * 32768; while ($true) { [Console]::Out.Write($s) }",
        cwd: Path::new(env!("CARGO_MANIFEST_DIR")),
        cancel: &cancel,
        session_id: None,
        extra_env: &[],
        env_policy: None,
    };
    let started = Instant::now();
    let mut bytes = 0u64;
    let mut first_output = None;
    let result = execute(&request, &mut |chunk| {
        if first_output.is_none() {
            first_output = Some(Instant::now());
            let _ = began.try_send(());
        }
        bytes += chunk.len() as u64;
        std::thread::sleep(Duration::from_millis(2));
    })
    .unwrap();
    assert!(handle.join().unwrap(), "child never started producing output");
    assert!(result.cancelled && result.killed);
    assert!(bytes > 0, "must exercise output congestion");
    assert_eq!(bytes, result.output_bytes);
    assert!(
        first_output.unwrap().elapsed() < Duration::from_secs(3),
        "cancellation starved by output"
    );
    assert!(started.elapsed() < Duration::from_secs(13), "{:?}", started.elapsed());
}

#[test]
fn a_background_descendant_holding_output_does_not_block_return() {
    let Some(engine) = engine() else {
        return;
    };
    let cancel = CancelToken::new();
    let started = Instant::now();
    // Start the pipe-drain clock after the quiet descendant has inherited
    // the pipe, not during a cold PowerShell launch under x64 emulation.
    let request = RunRequest {
        engine: &engine,
        command: "Start-Process -FilePath $env:ComSpec -ArgumentList '/d /c ping -n 7 127.0.0.1 >nul' -NoNewWindow; [Console]::Out.WriteLine('parent-done')",
        cwd: Path::new(env!("CARGO_MANIFEST_DIR")),
        cancel: &cancel,
        session_id: None,
        extra_env: &[],
        env_policy: None,
    };
    let mut bytes = Vec::new();
    let mut done = None;
    let result = execute(&request, &mut |chunk| {
        bytes.extend_from_slice(chunk);
        if done.is_none() && bytes.windows(11).any(|part| part == b"parent-done") {
            done = Some(Instant::now());
        }
    })
    .unwrap();
    assert_eq!(result.exit_code, Some(0));
    let drain = done.expect("the parent did not write its completion marker").elapsed();
    assert!(drain < Duration::from_secs(2), "pipe held for {drain:?}");
    assert!(started.elapsed() < Duration::from_secs(12), "{:?}", started.elapsed());
}

#[test]
fn large_output_is_complete_and_byte_accounting_matches() {
    let Some(engine) = engine() else {
        return;
    };
    let cancel = CancelToken::new();
    let (bytes, result) = run(
        &engine,
        "$s = 'x' * 32768; for ($i = 0; $i -lt 128; $i++) { [Console]::Out.Write($s) }",
        &cancel,
        None,
    );
    let result = result.unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(bytes.len(), 4 * 1024 * 1024);
    assert!(bytes.iter().all(|byte| *byte == b'x'));
    assert_eq!(result.output_bytes, bytes.len() as u64);
}

#[test]
fn tool_environment_blocks_pagers_even_when_policy_and_overrides_request_one() {
    let Some(engine) = engine() else {
        return;
    };
    let cancel = CancelToken::new();
    let overrides = [
        ("GIT_PAGER".into(), "less".into()),
        ("PAGER".into(), "less".into()),
        ("SYSTEMD_PAGER".into(), "less".into()),
    ];
    let policy = barehand_core::config::ShellEnvironmentPolicy {
        set: std::collections::BTreeMap::from([("GIT_PAGER".into(), "less".into())]),
        ..Default::default()
    };
    let request = RunRequest {
        engine: &engine,
        command: "Write-Output ('pager-values:' + $env:GIT_PAGER + ',' + $env:PAGER + ',' + $env:SYSTEMD_PAGER)",
        cwd: Path::new(env!("CARGO_MANIFEST_DIR")),
        cancel: &cancel,
        session_id: None,
        extra_env: &overrides,
        env_policy: Some(&policy),
    };
    let mut bytes = Vec::new();
    let result = execute(&request, &mut |chunk| bytes.extend_from_slice(chunk)).unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert!(String::from_utf8_lossy(&bytes).contains("pager-values:cat,cat,cat"));
}

#[test]
#[allow(unsafe_code, reason = "observe and close a test child process handle")]
fn cancellation_terminates_a_started_descendant() {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    let Some(engine) = engine() else {
        return;
    };
    let cancel = CancelToken::new();
    let timeout_cancel = cancel.clone();
    let fallback = std::thread::spawn(move || {
        // Startup watchdog only. Cancellation latency is measured from the
        // observed child PID, not from PowerShell process creation.
        timeout_cancel.wait_timeout(Duration::from_secs(10));
        timeout_cancel.cancel();
    });
    let request = RunRequest {
        engine: &engine,
        command: "$child = Start-Process -FilePath ($env:SystemRoot + '/System32/ping.exe') -ArgumentList '-t 127.0.0.1' -NoNewWindow -PassThru; [Console]::Out.WriteLine('child:' + $child.Id); Start-Sleep -Seconds 20",
        cwd: Path::new(env!("CARGO_MANIFEST_DIR")),
        cancel: &cancel,
        session_id: None,
        extra_env: &[],
        env_policy: None,
    };
    let mut output = Vec::new();
    let mut child_handle = None;
    let result = execute(&request, &mut |chunk| {
        output.extend_from_slice(chunk);
        // A chunk may end in the middle of the PID. Do not open an unrelated
        // process or stop before the line is complete.
        for line in String::from_utf8_lossy(&output)
            .split_inclusive('\n')
            .filter(|line| line.ends_with('\n'))
        {
            if let Some(pid) = line.strip_prefix("child:").and_then(|id| id.trim().parse::<u32>().ok()) {
                if child_handle.is_none() {
                    // SAFETY: only synchronizing with the test's child process, never modifying it.
                    child_handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
                        .ok()
                        .map(|handle| (handle, Instant::now()));
                }
                cancel.cancel();
            }
        }
    })
    .unwrap();
    fallback.join().unwrap();
    assert!(result.cancelled);
    let (child, cancelled_at) = child_handle.expect("must observe the running descendant before stopping");
    // SAFETY: the test owns this handle and closes it after the bounded wait.
    let stopped = unsafe {
        let state = WaitForSingleObject(child, 2000);
        let _ = CloseHandle(child);
        state
    };
    assert_eq!(stopped, WAIT_OBJECT_0, "descendant must be terminated with the job");
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(2),
        "the descendant outlived cancellation"
    );
}
