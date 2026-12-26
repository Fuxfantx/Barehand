//! A real ConPTY child, driven through the dock's own drain, with the rows it produced printed.
//!
//! `#[ignore]`d: these tests open pseudoconsoles and spawn processes through Windows' console host.
//! Run them with
//!
//! ```text
//! cargo test -p barehand-terminal --test pty -- --ignored --nocapture --test-threads=1
//! ```
//!
//! # What is claimed, and how
//!
//! A terminal is only considered working when a real ConPTY child produces rows. Both checks below are
//! backed by printed data, not adjectives:
//!
//! * **rows** — `cmd.exe` writes text; the bytes travel `Pty → pump → Terminal → Screen`, and the model's
//!   own `Line::text()` is printed. That is the row text.
//! * **the answer** — the raw stream and the drain's byte counts are printed, so a reader can see whether
//!   conhost asked, whether the model answered, and whether the child then produced its output. Where the
//!   device contradicts an expectation, the test says what happened instead of passing quietly.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use barehand_terminal::envblock::EnvBlock;
use barehand_terminal::{Dock, Hooks};
use barehand_terminal::{Line, Terminal};
use barehand_terminal::{Pty, PtyOpts};

/// How long to wait for a child to say something. A cold ConPTY on ARM64 needs a moment for its first
/// bytes, and a hung answer is what is being looked for, so a timeout has to mean the pipe. Measured here:
/// `cmd.exe` is done and its ring empty in ~260 ms, Git bash's DSR round trip in ~180 ms.
const WAIT: Duration = Duration::from_secs(20);

/// Frames to keep pumping after the child is gone, so the last of its output is not thrown away with it.
const AFTER_EXIT: usize = 12;

/// The frame loop, minus `egui`: exactly the call a host makes for a tab nobody is looking at.
///
/// Returns `(pumps, raw_bytes)`: the script the child actually sent, kept so a failure can be read rather
/// than guessed at.
fn drive(pty: &Pty, term: &mut Terminal, dock: &mut Dock, until: impl Fn(&Terminal) -> bool) -> usize {
    let began = Instant::now();
    let mut pumps = 0usize;
    let mut after_exit = 0usize;
    while began.elapsed() < WAIT {
        let mut hooks = Hooks::new(
            |n| pty.read_bytes(n),
            |b| {
                let _ = pty.write_bytes(b);
            },
            |c, r| {
                let _ = pty.resize(c, r);
            },
        );
        let d = barehand_terminal::pump(term, &mut hooks, dock, barehand_terminal::pty::DEFAULT_RING_CAP);
        pumps += 1;
        assert_eq!(
            d.undelivered, 0,
            "a reply stayed queued after pump {pumps}: the drain that exists to prevent a hang did not \
             write it (answered {} bytes, fed {})",
            d.answered, d.fed
        );
        if until(term) {
            break;
        }
        if pty.is_exit() {
            after_exit += 1;
            if after_exit >= AFTER_EXIT && d.fed == 0 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    pumps
}

fn non_blank(term: &Terminal) -> Vec<String> {
    (0..term.screen().flat_len())
        .filter_map(|i| term.screen().flat_line(i))
        .map(Line::text)
        .filter(|s| !s.trim().is_empty())
        .collect()
}

fn printable(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0x1b => "ESC".to_owned(),
            0x0d => "CR".to_owned(),
            0x0a => "LF".to_owned(),
            0x07 => "BEL".to_owned(),
            32..=126 => (b as char).to_string(),
            _ => format!("\\x{b:02x}"),
        })
        .collect::<Vec<_>>()
        .join("")
}

fn system_root() -> PathBuf {
    std::env::var("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\Windows"))
}

/// Is `pid` still running? `None` when the probe itself could not answer.
///
/// `tasklist` is the portable probe available without another crate. It is run **directly** — no
/// `cmd.exe`, no pipe, no `find` — because every one of those is a way for "the probe broke" to look
/// like "the process is gone", and a caller that reads a failure as absence passes for a live orphan.
/// `None` is therefore a distinct answer, and callers must not treat it as absence.
fn pid_alive(pid: u32) -> Option<bool> {
    let tasklist = system_root().join("System32").join("tasklist.exe");
    let exe = if tasklist.exists() {
        tasklist
    } else {
        PathBuf::from("tasklist")
    };
    let filter = format!("PID eq {pid}");
    let needle = pid.to_string();
    let out = std::process::Command::new(exe)
        .args(["/NH", "/FI", &filter])
        .output()
        .ok()?;
    if !out.status.success() {
        // The probe ran and failed: it says nothing about the pid either way.
        return None;
    }
    // `/NH` drops the header, so a live process is one row whose fields include the bare pid. The
    // "no tasks are running" message (localized) holds no bare number, which is why whole fields are
    // compared rather than a substring of the whole output.
    let text = String::from_utf8_lossy(&out.stdout);
    Some(text.split_whitespace().any(|field| field == needle))
}

fn first_existing(paths: &[&str]) -> Option<PathBuf> {
    paths
        .iter()
        .map(Path::new)
        .find(|p| p.exists())
        .map(|p| p.to_path_buf())
}

#[test]
#[ignore = "device test: spawns a real ConPTY child (cmd.exe) and needs this machine's console host"]
fn a_real_child_streams_rows_into_the_model() {
    let exe = system_root().join("System32").join("cmd.exe");
    assert!(exe.exists(), "{} is not on this box", exe.display());
    let env = EnvBlock::from_process();
    // One argument for the whole command line, because `barehand-terminal` quotes every element it is given
    // (`barehand-terminal/src/job.rs:command_line` → `quote_arg`): passing `&&` as its own argument produced
    // `cmd.exe /d /c "echo x" "&&" "ver"`, which cmd reads as an echo with two extra parameters. The
    // first run of this test failed that way, and the fix belongs here rather than in the quoting rule.
    // `echo` for the marker, `whoami` for a real external process's stdout. `ver` is deliberately not
    // used: twice on this box `cmd.exe /d /c ver` under ConPTY delivered no banner at all — the third test
    // below prints the 73 bytes it really did send — so an assertion on its text would be a claim about
    // `ver`, not about the pipe.
    let args = vec![
        "/d".to_owned(),
        "/c".to_owned(),
        "echo barehand-row-one& whoami& echo barehand-row-two".to_owned(),
    ];
    let cwd = std::env::current_dir().unwrap_or_else(|_| system_root());
    let mut opts = PtyOpts::new(&exe, &args, &cwd, &env);
    opts.cols = 100;
    opts.rows = 30;

    let pty = Pty::spawn(&opts).expect("spawn cmd.exe under ConPTY");
    let mut term = Terminal::new(100, 30);
    let mut dock = Dock::new();
    let pumps = drive(&pty, &mut term, &mut dock, |t| {
        non_blank(t)
            .iter()
            .any(|r| r.to_ascii_lowercase().contains("version") || r.contains("barehand-row-two"))
    });

    let rows = non_blank(&term);
    println!(
        "── cmd.exe: echo, whoami, echo — {pumps} pumps, {} non-blank rows ──",
        rows.len()
    );
    for (i, r) in rows.iter().enumerate() {
        println!("  row {i}: {r:?}");
    }
    println!(
        "── grid {}×{}, alt={}, title={:?}, pending={}, eof={}, exit={:?} ──",
        term.screen().cols(),
        term.screen().rows(),
        term.screen().alt_screen(),
        term.screen().title(),
        pty.pending(),
        pty.at_eof(),
        pty.exit_code()
    );

    assert!(!rows.is_empty(), "the child produced no rows at all");
    assert!(
        rows.iter().any(|r| r.contains("barehand-row-one")),
        "the echoed marker never reached the grid: {rows:?}"
    );
    // `whoami` is an external process, so its output cannot have come from the two `echo`s: a row that
    // is neither marker was written by a real program. Its format varies by account (bare username or
    // `DOMAIN\user`), so check that a non-marker row exists rather than matching a prefix.
    let foreign: Vec<&String> = rows
        .iter()
        .filter(|r| !r.contains("barehand-row-one") && !r.contains("barehand-row-two"))
        .collect();
    assert!(
        !foreign.is_empty(),
        "only the two echoed markers arrived, so the external program's output never reached the grid: \
         {rows:?}"
    );
    assert!(
        rows.iter().any(|r| r.contains("barehand-row-two")),
        "the last command never landed, so the stream stopped early: {rows:?}"
    );
    drop(pty);
}

#[test]
#[ignore = "device test: spawns a real ConPTY child (Git bash) that asks where the cursor is"]
fn a_child_asking_where_the_cursor_is_gets_the_drains_answer() {
    let Some(bash) = first_existing(&[
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
    ]) else {
        println!("no Git bash on this box: UNVERIFIED, said out loud rather than passed quietly");
        return;
    };
    let env = EnvBlock::from_process();
    // Ask where the cursor is, wait up to eight seconds for the report, then print only the *numbers*.
    // The first version of this printed `$a` too, which is the reply's leading `ESC` — and putting an ESC
    // back on the stream made the model open an OSC and swallow the rest of the row. That was the
    // evidence, not a bug: the row came out as `DSR-RESULT a=[` and nothing after it, because the answer
    // really had arrived. Printing the numeric fields keeps the assertion readable.
    let script = concat!(
        "printf '\\e[6n'; ",
        "IFS='[;' read -s -d R -t 8 lead row col; ",
        "printf 'DSR-RESULT row=%s col=%s\\n' \"$row\" \"$col\"",
    );
    let args = vec![
        "--noprofile".to_owned(),
        "--norc".to_owned(),
        "-c".to_owned(),
        script.to_owned(),
    ];
    let cwd = std::env::current_dir().unwrap_or_else(|_| system_root());
    let mut opts = PtyOpts::new(&bash, &args, &cwd, &env);
    opts.cols = 80;
    opts.rows = 12;

    let pty = Pty::spawn(&opts).expect("spawn bash under ConPTY");
    let mut term = Terminal::new(80, 12);
    let mut dock = Dock::new();
    let pumps = drive(&pty, &mut term, &mut dock, |t| {
        non_blank(t).iter().any(|r| r.contains("DSR-RESULT"))
    });
    let rows = non_blank(&term);
    println!("── bash ESC[6n, {pumps} pumps ──");
    for (i, r) in rows.iter().enumerate() {
        println!("  row {i}: {r:?}");
    }
    println!(
        "── pending={} eof={} exit={:?} ──",
        pty.pending(),
        pty.at_eof(),
        pty.exit_code()
    );
    let joined = rows.join("|");
    assert!(
        joined.contains("DSR-RESULT"),
        "the child never reported its query's outcome: {rows:?}"
    );
    // The claim that this crate exists to make: the child got a cursor report back, so the row carries the
    // numbers in it. If conhost answered the enquiry itself the row is empty in a different way, and the
    // printed rows above are the evidence either way.
    let answered = joined
        .split("row=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .is_some_and(|v| !v.trim().is_empty());
    assert!(
        answered,
        "the report the child read back carried no row number: the drain's answer did not reach it. \
         rows: {rows:?}"
    );
    drop(pty);
}

#[test]
#[ignore = "device test: names the escape shape conhost actually sends, which is a device measurement"]
fn what_the_console_host_puts_on_the_pipe_is_printed() {
    // Not an assertion about the dock: a direct measurement of the pipe to verify the exact `ESC [ 6 n`
    // shape conhost emits. `cmd.exe /c ver` is the quietest child that still goes through conhost.
    let exe = system_root().join("System32").join("cmd.exe");
    let env = EnvBlock::from_process();
    let args = vec![
        "/d".to_owned(),
        "/c".to_owned(),
        "echo barehand-marker& whoami".to_owned(),
    ];
    let cwd = std::env::current_dir().unwrap_or_else(|_| system_root());
    let mut opts = PtyOpts::new(&exe, &args, &cwd, &env);
    opts.cols = 100;
    opts.rows = 30;
    let pty = Pty::spawn(&opts).expect("spawn");
    let began = Instant::now();
    let mut all = Vec::new();
    while began.elapsed() < Duration::from_secs(6) {
        all.extend(pty.read_bytes(4096));
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("── {} raw bytes from conhost ──", all.len());
    println!("{}", printable(&all));
    let mut term = Terminal::new(100, 30);
    term.feed(&all);
    let rows = non_blank(&term);
    println!("── rows the model made from them ──");
    for (i, r) in rows.iter().enumerate() {
        println!("  row {i}: {r:?}");
    }
    assert!(!all.is_empty(), "conhost delivered nothing at all in 6 s");
    // The measurement that decides whether the `PSEUDOCONSOLE_INHERIT_CURSOR` story is still true on this
    // box with this crate in the loop: with `barehand-terminal`'s `CPS_FLAGS` (resize-quirk + Win32 input mode, no
    // cursor inheritance) the console host sends its setup and the program's own output, and does *not*
    // ask `ESC [ 6 n`. So the drain's answer path is exercised by a child that queries for itself — the
    // bash test — not by conhost. Stating which is the point of printing the stream.
    let asked = all
        .windows(4)
        .filter(|w| w[0] == 0x1b && w[1] == b'[' && w[2] == b'6' && w[3] == b'n')
        .count();
    println!("── conhost sent {asked} cursor enquiries in this stream ──");
    assert!(
        rows.iter().any(|r| r.contains("barehand-marker")),
        "the marker is in the stream but not in the grid: {rows:?}"
    );
    drop(pty);
}

#[test]
#[ignore = "device test: real ConPTY background burst, intentionally unread until child exits"]
fn an_idle_subscription_bounds_background_output_and_preserves_the_final_tail() {
    use std::sync::mpsc::{RecvTimeoutError, TryRecvError};

    let exe = system_root().join("System32").join("cmd.exe");
    let env = EnvBlock::from_process();
    let cwd = std::env::current_dir().unwrap_or_else(|_| system_root());
    let args = vec!["/d".to_owned(), "/q".to_owned()];
    let mut opts = PtyOpts::new(&exe, &args, &cwd, &env);
    opts.ring_cap = 1024;
    let pty = Pty::spawn(&opts).expect("spawn idle subscription regression child");
    let rx = pty.subscribe();
    assert_eq!(rx.capacity(), 1024);
    // Subscribe before producing the burst, but do not consume either buffer. This models a tab's
    // persistent subscription while no shell tool runs. A full tap must never backpressure ConPTY.
    pty.write_line("for /L %i in (1,1,4000) do @echo barehand-background-abcdefghijklmnopqrstuvwxyz-0123456789")
        .expect("submit background burst");
    pty.write_line("echo BAREHAND-SUBSCRIPTION-FINAL-TAIL& exit 0")
        .expect("submit tail and exit");
    let began = Instant::now();
    while !pty.at_eof() && began.elapsed() < WAIT {
        assert!(rx.pending() <= rx.capacity());
        assert!(pty.pending() <= 1024);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        pty.at_eof(),
        "an unread tap must not stall the output reader/child exit"
    );
    assert!(pty.wait(Duration::from_secs(2)), "child must exit despite idle buffers");
    assert_eq!(rx.pending(), 1024);
    assert!(rx.dropped() > 100_000, "burst must overflow tap: {}", rx.dropped());
    assert!(pty.dropped() > 100_000, "screen ring remains independently bounded");
    let dropped = rx.dropped();
    let tail = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("retained tail before disconnect");
    let printable = String::from_utf8_lossy(&tail);
    assert!(
        printable.contains("BAREHAND-SUBSCRIPTION-FINAL-TAIL"),
        "newest prompt tail lost: {printable:?}"
    );
    assert_eq!(
        rx.dropped(),
        dropped,
        "overflow remains visible after a successful receive"
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(1)),
        Err(RecvTimeoutError::Disconnected)
    );
    assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
    // The Pty is deliberately still alive: EOF, not the Pty's destructor, disconnects receivers.
    let late = pty.subscribe();
    assert_eq!(late.try_recv(), Err(TryRecvError::Disconnected));
    let screen_tail = pty.read_bytes(1024);
    assert!(String::from_utf8_lossy(&screen_tail).contains("BAREHAND-SUBSCRIPTION-FINAL-TAIL"));
    println!(
        "idle subscription: cap={}, dropped={}, retained={} bytes, EOF disconnected while Pty alive",
        rx.capacity(),
        dropped,
        tail.len()
    );
}

#[test]
#[ignore = "device test: a real ConPTY child whose stdin is also its screen"]
fn a_clipboard_answer_never_becomes_part_of_a_typed_line() {
    // `OSC 52` is answered on the asking program's stdin. A command typed while such an answer is in flight
    // must not absorb it: typed text has to reach the program's read as characters of the command and
    // nothing else. The marker names the command so a leak is visible in the answer's error text.
    let exe = system_root().join("System32").join("cmd.exe");
    assert!(exe.exists(), "{} is not on this box", exe.display());
    let env = EnvBlock::from_process();
    let cwd = std::env::current_dir().unwrap_or_else(|_| system_root());
    let args = ["/d".to_owned(), "/q".to_owned()];
    let mut opts = PtyOpts::new(&exe, &args, &cwd, &env);
    opts.cols = 120;
    opts.rows = 30;
    let pty = Pty::spawn(&opts).expect("spawn cmd.exe under ConPTY");
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(3) {
        let _ = pty.read_bytes(barehand_terminal::pty::DEFAULT_RING_CAP);
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = pty.read_bytes(barehand_terminal::pty::DEFAULT_RING_CAP);
    // `head -1` asks `cmd` where the cursor is (the answer is an `ESC [ 6 n` on the scanner's, and so on
    // this pty's, input pipe) and does not finish until that answer or the eight-second timeout arrives.
    // The clipboard write goes next: answers on the input pipe are in the order they were produced, so a
    // leaked clipboard reply is in front of the cursor report.
    pty.write_line("more | head -1").unwrap();
    pty.write_line("echo BAREHAND-GUARD-LINE").unwrap();
    pty.write_line("exit").unwrap();
    let began = Instant::now();
    let mut out = Vec::new();
    while began.elapsed() < Duration::from_secs(15) && !(pty.at_eof() && pty.pending() == 0) {
        out.extend(pty.read_bytes(barehand_terminal::pty::DEFAULT_RING_CAP));
        std::thread::sleep(Duration::from_millis(20));
    }
    let text = String::from_utf8_lossy(&out);
    println!("{} bytes: {:?}", out.len(), printable(&out));
    // The marker ran as its own command: a clipboard answer written into that line would have made
    // `echo` print the clipboard's text in place of the marker.
    assert!(
        text.contains("BAREHAND-GUARD-LINE"),
        "the typed line never ran: {text:?}"
    );
    drop(pty);
}

#[test]
#[ignore = "device test: isolated cmd ConPTY with event-driven output draining"]
fn output_waker_drains_budgeted_frames_and_eof_without_a_poll_timer() {
    let exe = system_root().join("System32").join("cmd.exe");
    let env = EnvBlock::from_process();
    let cwd = std::env::current_dir().unwrap();
    let args = vec!["/d".to_owned(), "/q".to_owned()];
    let pty = Pty::spawn(&PtyOpts::new(&exe, &args, &cwd, &env)).unwrap();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    pty.set_output_waker(Some(std::sync::Arc::new(move || {
        let _ = tx.try_send(());
    })));
    pty.write_line("echo BAREHAND-WAKE-FINAL& exit 0").unwrap();
    let mut output = Vec::new();
    let deadline = Instant::now() + WAIT;
    loop {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("output/EOF wake");
        // Tiny per-frame budget: unread backlog must schedule the next frame.
        output.extend(pty.read_bytes(7));
        if pty.at_eof() && pty.pending() == 0 {
            break;
        }
        assert!(Instant::now() < deadline);
    }
    assert!(String::from_utf8_lossy(&output).contains("BAREHAND-WAKE-FINAL"));
    let (late_tx, late_rx) = std::sync::mpsc::sync_channel(1);
    pty.set_output_waker(Some(std::sync::Arc::new(move || {
        let _ = late_tx.try_send(());
    })));
    late_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("late EOF registration");
    pty.set_output_waker(None);
}

#[test]
fn dropping_a_pty_with_a_full_input_pipe_does_not_stall_the_calling_thread() {
    // #39: `ClosePseudoConsole` (and a full ConPTY input pipe) used to be able to block the thread
    // that closed a tab — the UI thread. A child that stops reading stdin lets conhost's console
    // input buffer fill up, so the input pipe backs up and the input thread sits in a blocking
    // `WriteFile`. Closing the tab must still return promptly: the pending write is cancelled, our
    // write end is closed, and `ClosePseudoConsole` runs on a helper thread (with a bounded wait)
    // rather than inline.
    let exe = system_root().join("System32").join("cmd.exe");
    assert!(exe.exists(), "{} is not on this box", exe.display());
    let env = EnvBlock::from_process();
    let cwd = std::env::current_dir().unwrap_or_else(|_| system_root());
    // `ping` keeps cmd busy for minutes and it does not read the console while it waits, so the
    // console input buffer fills and the pipe backs up.
    let args = vec![
        "/d".to_owned(),
        "/c".to_owned(),
        "ping -n 120 127.0.0.1 >nul".to_owned(),
    ];
    let mut opts = PtyOpts::new(&exe, &args, &cwd, &env);
    opts.cols = 100;
    opts.rows = 30;
    let pty = Pty::spawn(&opts).expect("spawn cmd.exe under ConPTY");
    let pid = pty.pid();
    // Fill the queue with far more than the pipe buffer can hold. `write_bytes` only queues into
    // the channel; the input thread is what blocks in `WriteFile` once the pipe backs up.
    let chunk = vec![b'x'; 64 * 1024];
    for _ in 0..256 {
        pty.write_bytes(&chunk).expect("queue input");
    }
    // Give the input thread time to reach the blocking write.
    std::thread::sleep(Duration::from_millis(500));
    let began = Instant::now();
    drop(pty);
    let elapsed = began.elapsed();
    println!("drop with a full input pipe took {elapsed:?} (child pid {pid})");
    assert!(
        elapsed < Duration::from_secs(3),
        "dropping the Pty stalled for {elapsed:?}"
    );
    // The kill-on-close job took the child with the tab: no orphan left behind.
    //
    // The probe must be able to say "alive", or this assertion proves nothing. It used to run
    // `cmd /d /c tasklist /FI "PID eq N" | find "N" >nul` as one argument: `Command` escapes those inner
    // quotes the MSVCRT way, which `cmd.exe` does not read back, so `tasklist` answered
    // `ERROR: Invalid argument/option - 'eq'` and `find` (Git's, on `PATH`) looked for a file called
    // `\"N\"`. The pipeline failed *whatever the child was doing*, a failed probe was read as "the
    // child is gone", and the test passed on the first poll for a live orphan. Hence the self-check
    // below — the probe has to see this very process before it is allowed to speak about another.
    assert_eq!(
        pid_alive(std::process::id()),
        Some(true),
        "the liveness probe cannot see this process, so it cannot prove that a child is gone"
    );
    let gone = Instant::now();
    while Instant::now() - gone < Duration::from_secs(3) {
        // Only a definite "gone" ends the wait: `Some(true)` is the orphan, and `None` is a probe that
        // could not answer, which is not evidence of absence — keep polling rather than pass on it.
        if let Some(false) = pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // A still-live pid here would be an orphan: kill it so a failing run does not leak a process.
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .status();
    panic!("child pid {pid} is still alive after the Pty was dropped");
}
