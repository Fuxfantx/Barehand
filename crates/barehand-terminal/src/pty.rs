//! ConPTY: the Windows pseudoconsole, which is what replaces the POSIX `openpty` that made FreeHand
//! answer *"Integrated terminals currently require macOS or Linux"*.
//!
//! ```text
//!  app --WriteFile--> [in pipe] --> +-----------+ --> child's stdin
//!                                    |  conhost  |
//!  app <--ReadFile--- [out pipe] <-- +-----------+ <-- child's stdout+stderr
//! ```
//!
//! Five rules are followed here because each one is a hang, a blank pane, or an orphan, and each was
//! measured on the ARM64 device rather than read off a blog post:
//!
//! * **`CreatePseudoConsole` wants the console-side pipe ends** — the read end of the input pipe and the
//!   write end of the output pipe. Handing it the app-side pair (the intuitive wrong answer, and what
//!   this code did first) does not fail: the console is created, the child runs, and every read answers
//!   EOF at once. That is the silent blank terminal.
//! * **One thread drains output, another writes input.** `ReadFile` and `WriteFile` on these pipes block.
//!   A single thread doing both stops writing while it waits to read, and a shell waiting for input whose
//!   output buffer is full is exactly that deadlock.
//! * **`ResizePseudoConsole` is not concurrency-safe** with the other calls on the same `HPCON`, so a
//!   resize is queued onto the input thread rather than called from the UI thread.
//! * **`CREATE_NO_WINDOW` defeats the pseudoconsole.** Measured A/B with everything else equal: with the
//!   flag the child produced 0 bytes in five seconds; without it, 16. A process told to have no console
//!   does not get the console it was attached to. The flag's purpose (no console window) is already
//!   served by the pseudoconsole itself.
//! * **`PROC_THREAD_ATTRIBUTE_JOB_LIST` cannot share an attribute list with
//!   `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`.** On this machine `CreateProcessW` answers
//!   `ERROR_INVALID_HANDLE` (win32 6) when both are present, in either order, with or without the
//!   kill-on-close limit, with or without `CREATE_NO_WINDOW`. Each alone spawns fine. So the terminal's
//!   child is created `CREATE_SUSPENDED`, attached to its job with `AssignProcessToJobObject`, and only
//!   then resumed — suspension is what removes the window in which a forked helper could escape
//!   membership, which is the actual reason the script tool refuses to attach after the spawn.
//!
//! Bytes come back as UTF-8, not UTF-16: ConPTY's internal buffer is UTF-16 but the pipe encodes UTF-8,
//! so [`Pty::read`] decodes with a **carry buffer** for a sequence split across
//! two reads — the normal case for CJK at a read boundary, and mojibake if ignored.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvError, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole};
use windows::Win32::System::IO::CancelIoEx;
use windows::Win32::System::JobObjects::AssignProcessToJobObject;
use windows::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows::Win32::System::Threading::WaitForMultipleObjects;
use windows::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use crate::envblock::EnvBlock;
use crate::job::{AttrList, command_line, create_job_for, io_err, terminate_job, wide_path};
use crate::sys::{RawHandle, is_open, pid_in_job};

/// How much unread output one tab keeps: 1 MiB, so a `yes` cannot grow the app's working set, while a
/// real compile fits several times over.
pub const DEFAULT_RING_CAP: usize = 1 << 20;

/// How long the output thread sleeps when neither the pipe nor the child has changed. The pipe signals
/// itself when the console host queues bytes, so this timer is only the `stop` check and the end of the
/// post-exit drain window — nothing a person can see is ever waiting on it.
const WAIT_POLL: Duration = Duration::from_millis(250);

/// How long the console host is given to forward its last bytes after the child exits. Conhost writes
/// asynchronously, so the process's exit is not the pipe's end of file.
const QUIET_DRAIN: Duration = Duration::from_millis(150);

/// How long the teardown waits between `CancelIoEx` attempts for the first few tries: short enough that
/// a parked write is released within a frame.
const CANCEL_FAST: Duration = Duration::from_millis(2);

/// How long it waits after those tries have not released the worker. A worker parked in
/// `ResizePseudoConsole`, or in a wait of its own, is not in I/O at all — cancelling cannot help it,
/// and 500 Hz of it would be a busy loop on a background thread.
const CANCEL_SLOW: Duration = Duration::from_millis(100);

/// How many fast attempts come before the backoff. A write that starts late is still released: the
/// cancel never stops, only its rate changes.
const CANCEL_FAST_TRIES: u32 = 8;

/// A timeout in the milliseconds Win32's synchronous waits take (`u32::MAX` waits without a bound).
fn millis(timeout: Duration) -> u32 {
    u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX)
}

/// The `COORD` a requested grid becomes: at least one cell per axis, and inside the `i16` a `COORD`
/// holds.
///
/// One definition, because three call sites used to spell it out separately — and one of them
/// (`Pty::resize`) stored the *unclamped* request as the pty's size while this clamp was applied only
/// where the console is actually told, so `size()` could answer a grid the child never had.
fn coord(cols: u16, rows: u16) -> COORD {
    COORD {
        X: i16::try_from(cols).unwrap_or(80).clamp(1, i16::MAX),
        Y: i16::try_from(rows).unwrap_or(24).clamp(1, i16::MAX),
    }
}

/// `(cols << 16) | rows`, the packed form [`Pty::size`] reads back without a lock.
fn pack_size(size: COORD) -> u32 {
    (u32::from(u16::try_from(size.X).unwrap_or(80)) << 16) | u32::from(u16::try_from(size.Y).unwrap_or(24))
}

/// `CreatePseudoConsole` flags. The `windows` crate exports only `PSEUDOCONSOLE_INHERIT_CURSOR`, so the
/// others are named here with the values from the console API's own header.
///
/// **`PSEUDOCONSOLE_INHERIT_CURSOR` (0x1) is deliberately not used, and that is a measurement, not an
/// oversight.** With it, conhost begins by querying the *parent* for its cursor position — it emits
/// `ESC[6n` and waits for the report. A terminal emulator answers; this app is not one (the VT screen
/// lives above us in the shell, and no reply is written), so the child's first output is withheld:
/// measured on this machine, `0x1` present delivered 4 bytes (`\e[6n`) and no program output, while
/// `0x0`, `0x2` and `0x4` each delivered the full 88-byte stream including the command's own text and
/// its exit code 4. Any combination containing `0x1` fails the same way.
/// `RESIZE_QUIRK` avoids a repaint tear on resize and `WIN32_INPUT_MODE` gives the child real Win32
/// input events (arrows, Ctrl-C) instead of bare bytes, which is what a terminal panel wants; both are
/// harmless here and both are kept.
#[allow(
    dead_code,
    reason = "named so the test can assert it is never passed; the library only ever uses CPS_FLAGS"
)]
const PSEUDOCONSOLE_INHERIT_CURSOR: u32 = 0x1;
const PSEUDOCONSOLE_RESIZE_QUIRK: u32 = 0x2;
const PSEUDOCONSOLE_WIN32_INPUT_MODE: u32 = 0x4;
/// What this crate actually passes: the two safe flags, never the cursor-inheriting one.
const CPS_FLAGS: u32 = PSEUDOCONSOLE_RESIZE_QUIRK | PSEUDOCONSOLE_WIN32_INPUT_MODE;

/// Everything needed to open one pseudoconsole.
#[derive(Clone, Debug)]
pub struct PtyOpts<'a> {
    pub exe: &'a Path,
    /// Already built by [`the chosen interpreter::argv`] — this crate does not know what flags a shell
    /// needs, only how to start one.
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub env: &'a EnvBlock,
    pub cols: u16,
    pub rows: u16,
    /// Cap on buffered unread bytes; the oldest are dropped and counted ([`Pty::dropped`]).
    pub ring_cap: usize,
    /// Kill the whole tree when this `Pty` is dropped: true for a terminal tab the person closes.
    pub kill_on_close: bool,
}

impl<'a> PtyOpts<'a> {
    /// A 120x30 tab with the default ring cap, which is what the workbench opens.
    #[must_use]
    pub fn new(exe: &'a Path, args: &'a [String], cwd: &'a Path, env: &'a EnvBlock) -> Self {
        Self {
            exe,
            args,
            cwd,
            env,
            cols: 120,
            rows: 30,
            ring_cap: DEFAULT_RING_CAP,
            kill_on_close: true,
        }
    }
}

enum InMsg {
    Bytes(Input),
    Resize { cols: u16, rows: u16 },
    Close,
}

/// A write body with the one thing the guard needs to know: whether it completes a line of input.
struct Input {
    bytes: Vec<u8>,
    ends_line: bool,
}

/// The unread output, bounded.
#[derive(Debug)]
struct Ring {
    buf: VecDeque<u8>,
    cap: usize,
    dropped: u64,
    eof: bool,
}

impl Ring {
    fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            cap: cap.max(1024),
            dropped: 0,
            eof: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        // Keep a byte-exact tail, including when one OS read is larger than the whole ring.
        // Bulk eviction/append avoids a branch and a pop for every byte of a busy terminal.
        let keep = bytes.len().min(self.cap);
        let evict = self.buf.len().saturating_sub(self.cap - keep);
        let lost = evict.saturating_add(bytes.len() - keep);
        self.dropped = self.dropped.saturating_add(lost as u64);
        self.buf.drain(..evict);
        // Grow lazily and geometrically, but never reserve beyond the byte cap. An idle tap allocates
        // nothing, and a stream of tiny reads does not reallocate on every append.
        let needed = self.buf.len() + keep;
        if needed > self.buf.capacity() {
            let target = self.cap.min(needed.max(self.buf.capacity().saturating_mul(2)));
            self.buf.reserve_exact(target - self.buf.len());
        }
        self.buf.extend(&bytes[bytes.len() - keep..]);
    }

    fn take(&mut self, max: usize) -> Vec<u8> {
        let n = max.min(self.buf.len());
        self.buf.drain(..n).collect()
    }
}

/// A byte-bounded tap of a PTY's raw output, independent of the screen ring.
///
/// The newest bytes survive overflow, so a slow or idle consumer still sees the prompt tail.
/// Capacity follows [`PtyOpts::ring_cap`] (at least 1024 bytes); there is no per-read queue allocation
/// or unbounded chunk metadata. Receiving returns at most 64 KiB, and may change OS read boundaries.
///
/// **A successful receive does not imply a complete stream.** Callers capturing command output must
/// snapshot [`Self::dropped`] after discarding stale output, then check for increases while capturing
/// and before reporting success. An increase means the capture is incomplete, even if its final
/// prompt/exit marker survived. The count is cumulative and never reset by receiving.
///
/// Queued bytes drain before disconnection. The output thread's EOF disconnects the subscription
/// even if the [`Pty`] itself is still alive. Dropping this tap immediately frees its buffered bytes.
/// Receive methods use the same data/error shapes as `std::sync::mpsc::Receiver<Vec<u8>>`.
#[derive(Debug)]
pub struct PtySubscription {
    state: Arc<SubscriptionState>,
}

#[derive(Debug)]
struct SubscriptionState {
    ring: Mutex<Ring>,
    ready: Condvar,
}

/// Limit work under a tap lock, including allocations/copies on the receiving side.
const SUBSCRIPTION_READ_MAX: usize = 64 * 1024;

impl PtySubscription {
    /// Receive available bytes without waiting for output.
    ///
    /// # Errors
    /// `Empty` while connected with no bytes; `Disconnected` after EOF and the tail is drained.
    pub fn try_recv(&self) -> Result<Vec<u8>, TryRecvError> {
        let mut ring = self.state.ring.lock().unwrap_or_else(|e| e.into_inner());
        if !ring.buf.is_empty() {
            Ok(ring.take(SUBSCRIPTION_READ_MAX))
        } else if ring.eof {
            Err(TryRecvError::Disconnected)
        } else {
            Err(TryRecvError::Empty)
        }
    }

    /// Wait for bytes or output EOF.
    ///
    /// # Errors
    /// `RecvError` after EOF and the buffered tail is drained.
    pub fn recv(&self) -> Result<Vec<u8>, RecvError> {
        let mut ring = self.state.ring.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !ring.buf.is_empty() {
                return Ok(ring.take(SUBSCRIPTION_READ_MAX));
            }
            if ring.eof {
                return Err(RecvError);
            }
            ring = self.state.ready.wait(ring).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Wait up to `timeout` for bytes or output EOF. Spurious wakes do not restart the timeout.
    ///
    /// # Errors
    /// `Timeout` with no output by the deadline; `Disconnected` after EOF and the tail is drained.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, RecvTimeoutError> {
        let began = Instant::now();
        let mut ring = self.state.ring.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !ring.buf.is_empty() {
                return Ok(ring.take(SUBSCRIPTION_READ_MAX));
            }
            if ring.eof {
                return Err(RecvTimeoutError::Disconnected);
            }
            let remaining = timeout.saturating_sub(began.elapsed());
            if remaining.is_zero() {
                return Err(RecvTimeoutError::Timeout);
            }
            let (next, _) = self
                .state
                .ready
                .wait_timeout(ring, remaining)
                .unwrap_or_else(|e| e.into_inner());
            ring = next;
        }
    }

    /// Total bytes evicted from this tap (not the screen ring), saturating at `u64::MAX`.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.state.ring.lock().unwrap_or_else(|e| e.into_inner()).dropped
    }

    /// Currently buffered unread bytes, always at most [`Self::capacity`].
    #[must_use]
    pub fn pending(&self) -> usize {
        self.state.ring.lock().unwrap_or_else(|e| e.into_inner()).buf.len()
    }

    /// Maximum number of unread bytes retained by this tap.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.state.ring.lock().unwrap_or_else(|e| e.into_inner()).cap
    }
}

/// Only weak references are kept here: an abandoned tap cannot retain its idle output buffer.
struct Subscriptions {
    taps: Vec<Weak<SubscriptionState>>,
    cap: usize,
    eof: bool,
}

impl Subscriptions {
    fn new(cap: usize) -> Self {
        Self {
            taps: Vec::new(),
            cap,
            eof: false,
        }
    }

    fn subscribe(&mut self) -> PtySubscription {
        let mut ring = Ring::new(self.cap);
        ring.eof = self.eof;
        let state = Arc::new(SubscriptionState {
            ring: Mutex::new(ring),
            ready: Condvar::new(),
        });
        // Also prune without output, so subscribe/drop cycles on an idle terminal stay bounded.
        self.taps.retain(|tap| tap.strong_count() != 0);
        if !self.eof {
            self.taps.push(Arc::downgrade(&state));
        }
        PtySubscription { state }
    }

    fn snapshot(&mut self, live: &mut Vec<Arc<SubscriptionState>>) {
        self.taps.retain(|tap| {
            if let Some(tap) = tap.upgrade() {
                live.push(tap);
                true
            } else {
                false
            }
        });
    }
}

/// No channel send/backpressure, OS I/O or screen-ring lock while touching the tap queues.
/// The scratch vector reuses its allocation across pipe reads; no byte copy if there are no taps.
fn publish(subscribers: &Mutex<Subscriptions>, bytes: &[u8], live: &mut Vec<Arc<SubscriptionState>>) {
    subscribers.lock().unwrap_or_else(|e| e.into_inner()).snapshot(live);
    for tap in live.drain(..) {
        tap.ring.lock().unwrap_or_else(|e| e.into_inner()).push(bytes);
        tap.ready.notify_one();
    }
}

fn disconnect_subscribers(subscribers: &Mutex<Subscriptions>) {
    let taps = {
        let mut subscribers = subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subscribers.eof = true;
        std::mem::take(&mut subscribers.taps)
    };
    for tap in taps.into_iter().filter_map(|tap| tap.upgrade()) {
        tap.ring.lock().unwrap_or_else(|e| e.into_inner()).eof = true;
        tap.ready.notify_all();
    }
}

/// Everything `Pty::spawn` has opened, released on the way out unless the `Pty` adopted it.
///
/// The point is that no error path can leak a handle: each stage records what it created, and
/// [`Guards::release`] runs on every `return Err(..)` as well as at the end of scope.
#[derive(Default)]
struct Guards {
    con: Option<HPCON>,
    job: Option<HANDLE>,
    in_read: HANDLE,
    in_write: HANDLE,
    out_read: HANDLE,
    out_write: HANDLE,
    process: HANDLE,
    thread: HANDLE,
}

impl Guards {
    fn release(&mut self) {
        // The console first: it is what unblocks pipe I/O, and its own documentation wants the pipes to
        // outlive it rather than the reverse.
        if let Some(con) = self.con.take() {
            // SAFETY: an HPCON this scope created from CreatePseudoConsole, released exactly once because
            // the `Option` is taken here.
            unsafe { ClosePseudoConsole(con) };
        }
        if let Some(job) = self.job.take() {
            // SAFETY: a job handle that either has no process attached yet or whose process has already
            // been terminated by the caller.
            unsafe {
                let _ = CloseHandle(job);
            }
        }
        for h in [
            self.in_read,
            self.in_write,
            self.out_read,
            self.out_write,
            self.process,
            self.thread,
        ] {
            if is_open(&h) {
                // SAFETY: each of these is closed once, by whoever put it in the guard.
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
        }
        self.in_read = HANDLE::default();
        self.in_write = HANDLE::default();
        self.out_read = HANDLE::default();
        self.out_write = HANDLE::default();
        self.process = HANDLE::default();
        self.thread = HANDLE::default();
    }
}

impl Drop for Guards {
    fn drop(&mut self) {
        // Belt and braces with the explicit calls: `release` nulls what it has closed, so running it
        // twice — once by hand, once here — cannot double-close.
        self.release();
    }
}

/// Optional notification; callbacks run outside all queue and callback locks.
#[derive(Default)]
struct OutputWake {
    callback: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl OutputWake {
    fn notify(&self) {
        let callback = self.callback.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    fn set(&self, callback: Option<Arc<dyn Fn() + Send + Sync>>, ring: &Mutex<Ring>) {
        *self.callback.lock().unwrap_or_else(|e| e.into_inner()) = callback;
        let pending = {
            let ring = ring.lock().unwrap_or_else(|e| e.into_inner());
            !ring.buf.is_empty() || ring.eof
        };
        if pending {
            self.notify();
        }
    }

    fn push(&self, ring: &Mutex<Ring>, bytes: &[u8]) {
        let became_ready = {
            let mut ring = ring.lock().unwrap_or_else(|e| e.into_inner());
            let empty = ring.buf.is_empty();
            ring.push(bytes);
            empty && !ring.buf.is_empty()
        };
        if became_ready {
            self.notify();
        }
    }

    fn read(&self, ring: &Mutex<Ring>, max: usize) -> Vec<u8> {
        let (bytes, remaining) = {
            let mut ring = ring.lock().unwrap_or_else(|e| e.into_inner());
            let bytes = ring.take(max);
            let remaining = !ring.buf.is_empty();
            (bytes, remaining)
        };
        // Budgeted frames must catch up even after the child stops producing output.
        if remaining && !bytes.is_empty() {
            self.notify();
        }
        bytes
    }

    fn finish(&self, ring: &Mutex<Ring>) {
        ring.lock().unwrap_or_else(|e| e.into_inner()).eof = true;
        self.notify();
    }
}

/// A live pseudoconsole plus its child.
pub struct Pty {
    con: HPCON,
    process: RawHandle,
    thread: RawHandle,
    job: RawHandle,
    in_write: RawHandle,
    out_read: RawHandle,
    pid: u32,
    /// `(cols << 16) | rows`, so a size read from another thread needs no lock.
    size: AtomicU32,
    ring: Arc<Mutex<Ring>>,
    output_wake: Arc<OutputWake>,
    /// Live taps of the raw output stream, for callers that need a copy in addition to the screen ring
    /// (the shell tool reads the same terminal the person sees).
    subscribers: Arc<Mutex<Subscriptions>>,
    tx: Mutex<Option<Sender<InMsg>>>,
    input: Mutex<Option<JoinHandle<()>>>,
    output: Mutex<Option<JoinHandle<()>>>,
    /// A tail of a UTF-8 sequence that arrived split across two pipe reads.
    carry: Mutex<Vec<u8>>,
    /// Set before `Drop` joins the two threads, so neither can ever be waited on forever.
    stop: Arc<AtomicBool>,
    /// Did the kernel accept `AssignProcessToJobObject` for this child? The teardown guarantee is
    /// conditional on it, and [`Pty::job_attached`] says which side of the condition this tab is on.
    job_attached: bool,
    kill_on_close: bool,
    cwd: PathBuf,
}

// SAFETY: the raw console/process handles are used only by the input/output threads or by `Drop`; every
// method reachable through `&Pty` goes through an internal mutex, channel or atomic. Sharing the handle
// with the shell tool lets it write the same ConPTY the person sees without a second reader of the pipe.
unsafe impl Send for Pty {}
unsafe impl Sync for Pty {}

impl Pty {
    /// Create the console and start the child inside it.
    ///
    /// # Errors
    /// Pipe, ConPTY, job, `CreateProcessW`, or `ResumeThread` failure, with the Win32 code in the
    /// message. Nothing is left open and no thread is left running: see [`Guards`].
    pub fn spawn(opts: &PtyOpts) -> io::Result<Pty> {
        let mut guards = Guards::default();
        let mut in_read = HANDLE::default();
        let mut in_write = HANDLE::default();
        let mut out_read = HANDLE::default();
        let mut out_write = HANDLE::default();
        // SAFETY: four out-pointers into locals, and `None` security attributes, which is what makes
        // these handles non-inheritable — so a plain tool call's `CreateProcessW(bInheritHandles=true)`
        // cannot leak them into an unrelated child.
        let piped = unsafe {
            CreatePipe(&mut in_read, &mut in_write, None, 0)
                .and_then(|()| CreatePipe(&mut out_read, &mut out_write, None, 0))
        };
        guards.in_read = in_read;
        guards.in_write = in_write;
        guards.out_read = out_read;
        guards.out_write = out_write;
        if let Err(e) = piped {
            guards.release();
            return Err(io_err(e, "CreatePipe"));
        }

        let size = coord(opts.cols, opts.rows);
        // The console is given the **console-side** ends: conhost reads the typed input from `in_read`
        // and writes the screen's output to `out_write`. Our ends are `in_write` (to type) and
        // `out_read` (to read). Swapping them does not raise an error — the console is created, the
        // child runs, and every read answers EOF immediately, which presents as a blank pane.
        //
        // SAFETY: `in_read`/`out_write` are the live pipe handles created just above; the wrapper passes
        // a `*mut HPCON` into its own frame and returns the value or the HRESULT.
        let con = unsafe { CreatePseudoConsole(size, in_read, out_write, CPS_FLAGS) };
        let con = match con {
            Ok(c) => {
                guards.con = Some(c);
                c
            }
            Err(e) => {
                guards.release();
                return Err(io_err(e, "CreatePseudoConsole"));
            }
        };

        let job = match create_job_for(opts.kill_on_close) {
            Ok(j) => {
                guards.job = Some(j);
                j
            }
            Err(e) => {
                guards.release();
                return Err(e);
            }
        };
        let mut attrs = match AttrList::new(1) {
            Ok(a) => a,
            Err(e) => {
                guards.release();
                return Err(e);
            }
        };
        // The console handle is passed *as* the value; Microsoft's own sample reads
        // `UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, hPC, sizeof(hPC), 0, 0)`.
        //
        // `PROC_THREAD_ATTRIBUTE_JOB_LIST` is deliberately absent from this list, and that is a measured
        // constraint rather than a style choice: with both attributes present `CreateProcessW` fails with
        // `ERROR_INVALID_HANDLE` (win32 6) on this machine, in either order, with or without the
        // kill-on-close limit, with or without `CREATE_NO_WINDOW`. The pseudoconsole alone and the job
        // list alone each spawn fine. Job membership is therefore established by suspending the child,
        // attaching it, and only then resuming it — see below.
        if let Err(e) = attrs.add_handle(PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, con.0 as usize, size_of::<isize>()) {
            guards.release();
            return Err(e);
        }

        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        // The three standard handles are set to `INVALID_HANDLE_VALUE` *and* `STARTF_USESTDHANDLES` is
        // set, rather than leaving them zero and letting the child take the console. Leaving them zero is
        // what produced a blank pane here even with a correctly wired pseudoconsole: the child inherited
        // the **parent's** already-redirected stdio (the harness's captured pipes), so its output landed in
        // our own stdout instead of the console. Passing invalid handles closes that door explicitly.
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        si.lpAttributeList = attrs.raw();

        let mut cmdline = command_line(opts.exe, opts.args);
        let exe_wide = wide_path(opts.exe);
        let cwd_wide = wide_path(opts.cwd);
        let mut env = opts.env.clone();
        // A terminal without `TERM` is a terminal where nothing colours, pages or clears. FreeHand's
        // POSIX pty set `xterm-256color`; being explicit also survives a stripped parent environment.
        env.set_default("TERM", "xterm-256color".to_owned());
        let env_wide = env.wide();
        let mut pi = PROCESS_INFORMATION::default();

        // SAFETY: `si` declares itself a STARTUPINFOEXW because EXTENDED_STARTUPINFO_PRESENT is set;
        // `cmdline` is the mutable wide command line the API may edit in place; `exe_wide`/`cwd_wide` are
        // NUL-terminated UTF-16; `env_wide` is a CREATE_UNICODE_ENVIRONMENT block (each entry
        // NUL-terminated, then a final NUL). No handle inheritance is requested: the child reaches the
        // console through the pseudoconsole attribute, not through a duplicated pipe handle.
        let spawned = unsafe {
            CreateProcessW(
                PCWSTR(exe_wide.as_ptr()),
                Some(PWSTR(cmdline.as_mut_ptr())),
                None,
                None,
                false,
                // Three flags, each measured here rather than assumed:
                //  * EXTENDED_STARTUPINFO_PRESENT — the attribute list carrying the pseudoconsole.
                //  * CREATE_UNICODE_ENVIRONMENT — without it CreateProcessW reads our UTF-16 block as
                //    ANSI, calls it invalid, and answers ERROR_INVALID_PARAMETER (87). Missing it is
                //    exactly how the first run of this code failed on this machine.
                //  * CREATE_SUSPENDED — so the job is attached before the child runs an instruction.
                // `CREATE_NO_WINDOW` is left off deliberately, against what one would expect of a GUI
                // app: measured A/B here it makes the pseudoconsole deliver nothing at all (0 bytes versus
                // 16 with everything else equal). See the module note.
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                Some(env_wide.as_ptr().cast::<core::ffi::c_void>()),
                PCWSTR(cwd_wide.as_ptr()),
                core::ptr::from_ref(&si).cast::<windows::Win32::System::Threading::STARTUPINFOW>(),
                &mut pi,
            )
        };
        guards.process = pi.hProcess;
        guards.thread = pi.hThread;
        if let Err(e) = spawned {
            guards.release();
            return Err(io_err(e, &format!("CreateProcessW(pty) {}", opts.exe.display())));
        }

        // Born suspended, into the job, then released. A process that has not executed cannot yet have
        // forked a helper into a job it will never join, so this is the race-free form of the guarantee
        // that [`crate::job`] gets from `PROC_THREAD_ATTRIBUTE_JOB_LIST` at creation. The control
        // experiment in the test suite shows what attaching to an already-running process loses: the
        // children it had forked by then stay outside the job (`IsProcessInJob` answers false) and
        // survive its termination.
        //
        // SAFETY: `job` is this function's own job handle; `pi.hProcess`/`pi.hThread` belong to the
        // process created suspended a moment ago, and nothing has closed them.
        // Whether the kernel *accepted* the attach is the premise every teardown claim rests on, so it
        // is recorded rather than only logged: [`Pty::job_attached`] answers it, and the device test
        // asserts it before it asserts that a kill took the tree.
        let job_attached = match unsafe { AssignProcessToJobObject(job, pi.hProcess) } {
            Ok(()) => true,
            Err(e) => {
                // A child outside its job is a terminal that can orphan processes. Say so loudly, and
                // let `Pty::holds_pid` answer honestly instead of pretending the guarantee holds.
                log::warn!(
                    "barehand-terminal: the ConPTY child could not be attached to its job: {}",
                    io_err(e, "AssignProcessToJobObject")
                );
                false
            }
        };
        // SAFETY: the primary thread was created suspended by CREATE_SUSPENDED and its handle is live;
        // `ResumeThread` returns -1 only on failure.
        if unsafe { ResumeThread(pi.hThread) } == u32::MAX {
            let _ = terminate_job(job);
            guards.release();
            return Err(io::Error::other("ResumeThread failed for the ConPTY child"));
        }

        // Our copies of the console-facing ends close now. Left open, `ReadFile` on `out_read` would
        // never see the pipe break when the child exits and the drain thread would never end.
        // SAFETY: ConPTY holds its own duplicates of these two (it received them at
        // `CreatePseudoConsole`), and this process neither reads `in_read` nor writes `out_write`.
        unsafe {
            let _ = CloseHandle(in_read);
            let _ = CloseHandle(out_write);
        }
        guards.in_read = HANDLE::default();
        guards.out_write = HANDLE::default();

        let ring = Arc::new(Mutex::new(Ring::new(opts.ring_cap)));
        let (tx, rx) = channel::<InMsg>();
        let stop = Arc::new(AtomicBool::new(false));
        let subscribers = Arc::new(Mutex::new(Subscriptions::new(opts.ring_cap)));
        let output_wake = Arc::new(OutputWake::default());
        let out_wake = Arc::clone(&output_wake);
        let out_ring = Arc::clone(&ring);
        let out_subs = Arc::clone(&subscribers);
        let out_stop = Arc::clone(&stop);
        let in_stop = Arc::clone(&stop);
        // The `RawHandle` newtypes are built *outside* the closures: a bare `HANDLE` is a raw pointer and
        // would make the closure itself non-`Send`.
        let out_pipe = RawHandle(out_read);
        let out_process = RawHandle(pi.hProcess);
        let in_pipe = RawHandle(in_write);
        let output = std::thread::Builder::new()
            .name("bh-exec-pty-out".into())
            .spawn(move || drain_loop(out_pipe, out_process, &out_ring, &out_subs, &out_stop, &out_wake));
        let input = std::thread::Builder::new()
            .name("bh-exec-pty-in".into())
            .spawn(move || input_loop(in_pipe, con, rx, &in_stop));
        let (input, output) = match (input, output) {
            (Ok(i), Ok(o)) => (i, o),
            (i, o) => {
                // Disconnect a partially started input worker parked in recv before joining.
                stop.store(true, Ordering::Relaxed);
                drop(tx);
                // A thread could not start: tear the child down rather than run it unwatched, and join
                // whichever thread did start before closing the handles it was handed.
                let _ = terminate_job(job);
                // SAFETY: `pi.hProcess` is this function's own child, just created and resumed.
                unsafe {
                    let _ = TerminateProcess(pi.hProcess, 1);
                }
                // SAFETY: the console this function created, closed before its pipes and before the join
                // so a parked read returns instead of hanging the whole teardown.
                unsafe {
                    ClosePseudoConsole(con);
                }
                guards.con = None;
                if let Ok(h) = i {
                    let _ = h.join();
                }
                if let Ok(h) = o {
                    let _ = h.join();
                }
                guards.release();
                return Err(io::Error::other("could not start the ConPTY reader/writer threads"));
            }
        };

        // The `Pty` now owns the console, the job, the two pipe ends it uses and the two process
        // handles; nothing is left in the guard to release.
        guards.con = None;
        guards.job = None;
        guards.in_write = HANDLE::default();
        guards.out_read = HANDLE::default();
        guards.process = HANDLE::default();
        guards.thread = HANDLE::default();

        Ok(Pty {
            con,
            process: RawHandle(pi.hProcess),
            thread: RawHandle(pi.hThread),
            job: RawHandle(job),
            in_write: RawHandle(in_write),
            out_read: RawHandle(out_read),
            pid: pi.dwProcessId,
            size: AtomicU32::new(pack_size(size)),
            ring,
            output_wake,
            subscribers,
            tx: Mutex::new(Some(tx)),
            input: Mutex::new(Some(input)),
            output: Mutex::new(Some(output)),
            carry: Mutex::new(Vec::new()),
            stop,
            job_attached,
            kill_on_close: opts.kill_on_close,
            cwd: opts.cwd.to_path_buf(),
        })
    }

    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The directory this tab was opened in: the panel's title and its "new tab here" action.
    #[must_use]
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        let packed = self.size.load(Ordering::Relaxed);
        ((packed >> 16) as u16, packed as u16)
    }

    /// Is `pid` inside this terminal's job? See [`crate::job::Job::holds_pid`]: the kernel's own answer
    /// to "will closing this tab take it with us".
    ///
    /// **Membership is not liveness.** A process the job has already terminated still answers `true`
    /// while its object is pinned by a live handle — including this terminal's own child, whose handle
    /// `Pty` holds until it is dropped. Ask [`Self::is_running`] for "is it still
    /// there"; ask this for "would a `TerminateJobObject` reach it".
    ///
    /// # Errors
    /// The pid has exited, or access was refused.
    pub fn holds_pid(&self, pid: u32) -> io::Result<bool> {
        pid_in_job(pid, &self.job.0)
    }

    /// Did the kernel accept the child into its job while it was still suspended?
    ///
    /// This is the **premise** of [`Self::kill`]'s whole-tree claim, not a detail: `TerminateJobObject`
    /// and `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` only reach members. The attach is the one step of the
    /// teardown an OS policy can refuse (a parent job that forbids nesting answers
    /// `ERROR_ACCESS_DENIED`), so it is answered here rather than left in a log line, and the device
    /// suite asserts it before it asserts that a kill took the tree.
    ///
    /// `false` means the child is running outside the job: [`Self::kill`] still ends the child itself
    /// (`TerminateProcess`) but cannot promise the descendants, and [`Self::holds_pid`] will answer
    /// `false` for every one of them instead of pretending otherwise.
    #[must_use]
    pub fn job_attached(&self) -> bool {
        self.job_attached
    }

    /// Queue bytes to the child; returns how many were accepted, not how many were written. The input
    /// thread does the blocking `WriteFile`, which is why a paste cannot stall the caller.
    ///
    /// # Errors
    /// [`io::ErrorKind::BrokenPipe`] once the child or this tab is gone.
    pub fn write_bytes(&self, bytes: &[u8]) -> io::Result<usize> {
        self.send(InMsg::Bytes(Input {
            ends_line: ends_line(bytes),
            bytes: bytes.to_vec(),
        }))?;
        Ok(bytes.len())
    }

    pub fn write(&self, text: &str) -> io::Result<usize> {
        self.write_bytes(text.as_bytes())
    }

    /// Send a line the way a person would press Enter (`\r`, not `\n`: this is a terminal). It is always a
    /// complete line, which is what the input thread's clipboard guard needs to know.
    pub fn write_line(&self, text: &str) -> io::Result<usize> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(b'\r');
        self.send(InMsg::Bytes(Input { bytes, ends_line: true }))?;
        Ok(text.len() + 1)
    }

    fn send(&self, msg: InMsg) -> io::Result<()> {
        let guard = self
            .tx
            .lock()
            .map_err(|_| io::Error::other("pty input lock poisoned"))?;
        match guard.as_ref() {
            Some(tx) => tx
                .send(msg)
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "terminal input thread stopped")),
            None => Err(io::Error::new(io::ErrorKind::BrokenPipe, "terminal closed")),
        }
    }

    /// Resize: queued onto the input thread, because `ResizePseudoConsole` must not race the I/O running
    /// against the same `HPCON`. The reported size updates at once so the layout does not lag.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        // The size reported is the one the console will be given, not the raw request: the input thread
        // clamps it to a legal `COORD`, and a `size()` that answered `0 × 0` for a console that is 1 × 1
        // has the pane lay out a grid the child never had.
        self.size.store(pack_size(coord(cols, rows)), Ordering::Relaxed);
        self.send(InMsg::Resize { cols, rows })
    }

    /// Everything buffered so far, decoded as UTF-8 across read boundaries.
    ///
    /// A trailing incomplete sequence stays in the carry buffer and is returned with the next read, so
    /// CJK split at a read boundary still arrives as the character rather than as two `U+FFFD`.
    ///
    /// # Errors
    /// Only a poisoned lock; decoding cannot fail — a bad byte becomes `U+FFFD`.
    pub fn read(&self, max_bytes: usize) -> io::Result<String> {
        let fresh = self.read_bytes(max_bytes);
        let mut carry = self
            .carry
            .lock()
            .map_err(|_| io::Error::other("pty carry lock poisoned"))?;
        Ok(decode_carry(&mut carry, &fresh))
    }

    /// The raw VT stream, for the screen model.
    #[must_use]
    pub fn read_bytes(&self, max_bytes: usize) -> Vec<u8> {
        self.output_wake.read(&self.ring, max_bytes)
    }

    /// Register an optional nonblocking output/EOF notification, invoked outside queue locks.
    /// Also notifies on registration with pending data and partial reads leaving backlog.
    /// Must not strongly capture this Pty. Removal cannot cancel an already-cloned callback.
    pub fn set_output_waker(&self, callback: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.output_wake.set(callback, &self.ring);
    }

    /// Bytes buffered and unread.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.ring.lock().map(|r| r.buf.len()).unwrap_or(0)
    }

    /// Register a tap of the raw output that arrives after this call.
    ///
    /// A tap keeps at most `ring_cap` bytes (minimum 1024), dropping and counting the oldest without
    /// waiting for its consumer. Independent of the screen ring. See [`PtySubscription::dropped`]:
    /// captures must check overflow before reporting success. After EOF, new taps are disconnected.
    #[must_use]
    pub fn subscribe(&self) -> PtySubscription {
        self.subscribers.lock().unwrap_or_else(|e| e.into_inner()).subscribe()
    }

    /// Bytes dropped because the ring cap was reached, so the panel can say "N bytes scrolled out of the
    /// buffer" rather than silently forgetting them.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.ring.lock().map(|r| r.dropped).unwrap_or(0)
    }

    /// True once the drain thread saw the pipe break or was told to stop.
    #[must_use]
    pub fn at_eof(&self) -> bool {
        self.ring.lock().map(|r| r.eof).unwrap_or(false)
    }

    /// `PeekNamedPipe`: is the console still attached, and how many bytes wait in the kernel buffer?
    /// A broken pipe answers `(false, 0)`, which is how a shell that exec'd away is noticed without
    /// blocking anywhere.
    #[must_use]
    pub fn available(&self) -> (bool, usize) {
        let mut avail = 0u32;
        // SAFETY: a live read handle for this pty's output pipe plus one local out parameter; every other
        // parameter is NULL, which the API documents as allowed.
        let ok = unsafe { PeekNamedPipe(self.out_read.0, None, 0, None, Some(&mut avail), None).is_ok() };
        (ok, usize::try_from(avail).unwrap_or(0))
    }

    #[must_use]
    pub fn alive(&self) -> bool {
        self.available().0
    }

    /// Has the child exited? `WaitForSingleObject(hProcess, 0)` is the only race-free way to ask.
    #[must_use]
    pub fn is_exit(&self) -> bool {
        !self.is_running()
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        // SAFETY: a live process handle returned by CreateProcessW.
        (unsafe { WaitForSingleObject(self.process.0, 0) }) == WAIT_TIMEOUT
    }

    /// The child's exit code, or `None` while it is still running.
    #[must_use]
    pub fn exit_code(&self) -> Option<u32> {
        if self.is_running() {
            return None;
        }
        let mut code = 0u32;
        // SAFETY: live process handle and a local out parameter.
        unsafe { GetExitCodeProcess(self.process.0, &mut code).ok() }?;
        Some(code)
    }

    /// Wait for the child to leave; true if it did within `timeout`.
    #[must_use]
    pub fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: live process handle.
            match unsafe { WaitForSingleObject(self.process.0, 50) } {
                WAIT_OBJECT_0 => return true,
                WAIT_TIMEOUT if Instant::now() < deadline => {}
                WAIT_TIMEOUT | WAIT_FAILED => return false,
                _ => return true,
            }
        }
    }

    /// Kill the child and everything it spawned, through the job.
    ///
    /// "Everything it spawned" is the job's answer, so the tree half holds only when
    /// [`Self::job_attached`] is true — the child itself is terminated either way. Membership can be
    /// checked with the kernel's `IsProcessInJob` through [`Self::holds_pid`].
    pub fn kill(&self) -> io::Result<()> {
        terminate_job(self.job.0)?;
        // Belt and braces for a child that never made it into the job.
        // SAFETY: this pty's own child handle; terminating a dead process is a no-op.
        unsafe {
            let _ = TerminateProcess(self.process.0, 1);
        }
        Ok(())
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Nothing here may block the thread that is closing a tab (the UI thread): it sets the flags,
        // kills the tree and hands everything else away.
        self.stop.store(true, Ordering::Relaxed);
        if self.kill_on_close {
            let _ = terminate_job(self.job.0);
        }
        // A poisoned `tx` must still give up its sender: without the `Close` (or the disconnect that
        // dropping the sender causes) the input thread is never told to stop.
        if let Some(tx) = take_slot(&mut self.tx) {
            let _ = tx.send(InMsg::Close);
        }
        // The two threads, the console and the five handles go to a `Teardown`, which owns them and
        // releases each one only after the thread that used it has been joined. That ownership is the
        // fix for the write-after-close this used to have: closing the input pipe while the input
        // thread could still write into it left a window where a write that had already passed its
        // `stop` check landed on a closed — and possibly recycled — handle value. `Teardown` cannot
        // open that window: the handle is not closed until the writer has been joined, and a write
        // parked on a full pipe is released by cancelling until the writer itself says it is done.
        let teardown = Teardown {
            con: Some(self.con),
            in_write: self.in_write,
            out_read: self.out_read,
            process: self.process,
            thread: self.thread,
            job: self.job,
            // Poisoned or not: a `JoinHandle` that is dropped instead of joined leaves its thread
            // running, and the teardown would then close the very handle that thread writes to.
            input: take_slot(&mut self.input),
            output: take_slot(&mut self.output),
        };
        // `Teardown::drop` runs the sequence, so even a spawn that fails — the closure is dropped
        // unrun — still releases everything, on this thread. That is the resource-exhaustion path,
        // not the normal one.
        let _ = std::thread::Builder::new()
            .name("bh-exec-pty-teardown".into())
            .spawn(move || drop(teardown));
    }
}

/// What a dropped [`Pty`] still owns: two threads, a console and five handles.
///
/// Everything here is released by [`Teardown::run`], and only after the thread that used it has been
/// joined. [`Drop`] runs `run`, so the sequence happens exactly once however the struct is dropped —
/// on the teardown thread normally, on the closing thread if that thread could not be started.
struct Teardown {
    con: Option<HPCON>,
    in_write: RawHandle,
    out_read: RawHandle,
    process: RawHandle,
    thread: RawHandle,
    job: RawHandle,
    input: Option<JoinHandle<()>>,
    output: Option<JoinHandle<()>>,
}

impl Teardown {
    fn run(&mut self) {
        // 1. The input thread may be parked inside `WriteFile` on a pipe the child stopped reading.
        //    Cancelling once is not enough — a write can start between the cancel and the thread
        //    noticing `stop` — so cancel until the thread itself reports that it is finished. The
        //    handle stays owned here, and is closed only after the join below, so every attempt and
        //    every write the thread still makes lands on a live handle.
        if let Some(worker) = self.input.take() {
            cancel_until_finished(self.in_write, worker);
        }
        close_handle(&mut self.in_write);
        // 2. The output thread's waits are bounded and it checks `stop` on every pass, so joining it
        //    cannot hang; its handle is closed after, not before.
        if let Some(worker) = self.output.take() {
            let _ = worker.join();
        }
        // 3. The handles nothing is using any more go now, *before* the console: `ClosePseudoConsole`
        //    can block for a long time on a console host that will not let go, and the child, thread
        //    and job handles are ours alone — nothing in the console's close path reads them, and both
        //    threads that could have waited on them are already joined.
        for h in [&mut self.thread, &mut self.process, &mut self.job] {
            close_handle(h);
        }
        // 4. The console, which owns its own duplicates of the pipe ends. Blocking here costs nothing:
        //    this is the teardown thread, never the one that closed the tab.
        if let Some(con) = self.con.take() {
            // SAFETY: the HPCON this struct was built from, closed exactly once because the `Option` is
            // taken here.
            unsafe { ClosePseudoConsole(con) };
        }
        // 5. Our read end last: the console host writes into that pipe, so closing it before the
        //    console would break the host's own shutdown rather than speed it up.
        close_handle(&mut self.out_read);
    }
}

impl Drop for Teardown {
    fn drop(&mut self) {
        self.run();
    }
}

/// Cancel `pipe`'s pending writes until `worker` reports that it has finished, then join it.
///
/// One `CancelIoEx` is not enough: a write can start between the cancel and the worker noticing
/// `stop`, so the cancel is repeated until the worker itself says it is done. The caller keeps the
/// handle open across the whole call, which is what makes every attempt — and every write the worker
/// still makes — land on a live handle. The rate backs off after the first few tries: a worker parked
/// in `ResizePseudoConsole` is not in I/O, so cancelling cannot release it and 500 Hz of it would be a
/// busy loop.
fn cancel_until_finished(pipe: RawHandle, worker: JoinHandle<()>) {
    let mut tries = 0u32;
    while !worker.is_finished() {
        // SAFETY: the caller owns `pipe` and does not close it until this returns; a call with no
        // pending I/O is a harmless error.
        unsafe {
            let _ = CancelIoEx(pipe.0, None);
        }
        std::thread::sleep(if tries < CANCEL_FAST_TRIES {
            CANCEL_FAST
        } else {
            CANCEL_SLOW
        });
        tries = tries.saturating_add(1);
    }
    let _ = worker.join();
}

/// Take what a slot holds, poisoned or not.
///
/// `Drop` has to hand the input thread's `Sender` and both `JoinHandle`s to the teardown. A poisoned
/// mutex must not silently give up neither: a `JoinHandle` that is dropped instead of joined leaves
/// its thread running, and the teardown would then close the very handle that thread writes to.
fn take_slot<T>(slot: &mut Mutex<Option<T>>) -> Option<T> {
    match slot.get_mut() {
        Ok(guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    }
}

/// Close a handle this crate owns, and null it so a second pass cannot close it again.
fn close_handle(h: &mut RawHandle) {
    if is_open(&h.0) {
        // SAFETY: a handle owned by the caller, closed once, after the thread that used it was joined.
        unsafe {
            let _ = CloseHandle(h.0);
        }
    }
    *h = RawHandle(HANDLE::default());
}

/// The output thread. It waits on the two handles that can change its answer — the output pipe and the
/// child process — and wakes only when one of them has news.
///
/// The pipe is signalled by the console host while bytes are queued, so a signal means a read will return
/// at once: the thread never parks inside `ReadFile`, which is what a `Drop` would have to interrupt (and
/// what a `ClosePseudoConsole` can keep parked). The child's handle is the second half — its exit is the
/// only moment the quiet drain window starts — so "one of these is signalled" is exactly "there is output,
/// or output could still arrive". `PeekNamedPipe` remains the liveness answer: a broken pipe is the console
/// host being gone, which the child's handle does not report.
///
/// The wait has a bound rather than an infinite timeout because the wait is also where `stop` is noticed: a
/// close sets `stop` and then closes the console, which releases the wait at once, so the bound only
/// matters for a stop that finds the console still there.
fn drain_loop(
    pipe: RawHandle,
    process: RawHandle,
    ring: &Arc<Mutex<Ring>>,
    subscribers: &Arc<Mutex<Subscriptions>>,
    stop: &Arc<AtomicBool>,
    wake: &OutputWake,
) {
    let handles = [pipe.0, process.0];
    let mut chunk = [0u8; 64 * 1024];
    let mut exited_quiet_since: Option<Instant> = None;
    let mut live = Vec::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let mut avail = 0u32;
        // SAFETY: a live read handle for this pty's output pipe plus one local out parameter; the NULL
        // buffer parameters are documented as allowed.
        let peeked = unsafe { PeekNamedPipe(pipe.0, None, 0, None, Some(&mut avail), None) };
        let available = match peeked {
            Ok(()) => usize::try_from(avail).unwrap_or(0),
            // ERROR_BROKEN_PIPE / ERROR_BAD_PIPE / ERROR_INVALID_HANDLE: the console is gone.
            Err(_) => break,
        };
        if available == 0 {
            // With the child gone and nothing queued, nothing more can be written: the console host
            // forwards its last bytes asynchronously after the process exits, so it gets a quiet window.
            // SAFETY: a live process handle for this pty's child; a zero timeout only reads its state.
            let child = (unsafe { WaitForSingleObject(process.0, 0) }) == WAIT_OBJECT_0;
            if child && exited_quiet_since.get_or_insert_with(Instant::now).elapsed() >= QUIET_DRAIN {
                break;
            }
            if !child {
                exited_quiet_since = None;
            }
            // SAFETY: both handles are live for this thread's whole life and only this thread waits on
            // them; `false` asks for either one. A timed-out wait only means nothing has happened yet.
            let state = unsafe { WaitForMultipleObjects(&handles, false, millis(WAIT_POLL)) };
            if state != WAIT_OBJECT_0 {
                continue;
            }
            // The pipe signalled and the peek above found nothing: the console host is between writes,
            // not finished. The next pass peeks again rather than reading a buffer it was not offered.
            continue;
        }
        exited_quiet_since = None;
        let want = available.min(chunk.len());
        let mut got = 0u32;
        // SAFETY: `pipe` is the read end of this pty's output pipe, `chunk` a live buffer, `got` a local
        // out parameter. The peek above says bytes are ready, so this read does not block.
        let read = unsafe { ReadFile(pipe.0, chunk.get_mut(..want), Some(&mut got), None) };
        match read {
            Ok(()) if got == 0 => break,
            Ok(()) => {
                let n = usize::try_from(got).unwrap_or(0).min(chunk.len());
                if let Some(bytes) = chunk.get(..n) {
                    wake.push(ring, bytes);
                    publish(subscribers, bytes, &mut live);
                }
            }
            Err(_) => break,
        }
    }
    disconnect_subscribers(subscribers);
    wake.finish(ring);
}

/// The input thread: it does the blocking write so the caller never blocks on the child, and it owns
/// every `ResizePseudoConsole` call so none of them can race.
fn input_loop(pipe: RawHandle, con: HPCON, rx: Receiver<InMsg>, stop: &Arc<AtomicBool>) {
    let mut guard = Guard::default();
    while let Ok(msg) = rx.recv() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match msg {
            InMsg::Close => break,
            InMsg::Bytes(input) => guard.write(pipe, &input.bytes, input.ends_line),
            InMsg::Resize { cols, rows } => {
                let size = coord(cols, rows);
                // SAFETY: `con` is this pty's pseudoconsole, and this thread is the only one that calls a
                // mutating ConPTY API — the documented requirement.
                unsafe {
                    let _ = ResizePseudoConsole(con, size);
                }
            }
        }
    }
    // Flush whatever the guard held back for the next write — a possible split paste-marker
    // prefix or an answer a line was holding — so shutting down never strands typed input. This is
    // safe to write: the handle is not closed until this thread has been joined (see `Teardown`), and
    // a write that parks here is cancelled by the teardown's retry loop.
    for out in guard.flush_pending() {
        write_body(pipe, &out);
    }
}

/// The leading byte of every answer body the terminal model queues: `OSC 52` clipboard data, cursor
/// reports, device attributes, the `OSC 10`/`11` colour answers are all OSC or CSI sequences, so a
/// body that starts with `ESC` is a reply and never typed text.
const REPLY_PREFIX: &[u8] = b"\x1b";

/// The bracketed-paste markers around a pasted body. Each is exactly six bytes, which is why a
/// split can leave at most five bytes pending at the end of a write.
const PASTE_OPEN: &[u8] = b"\x1b[200~";
const PASTE_CLOSE: &[u8] = b"\x1b[201~";

/// Whether a body completes a line of input: a return, a line feed, or a bracketed paste's closing marker.
fn ends_line(bytes: &[u8]) -> bool {
    bytes.ends_with(b"\r") || bytes.ends_with(b"\n") || bytes.ends_with(PASTE_CLOSE)
}

/// Keeps clipboard answers out of lines of queued commands, and outside bracketed pastes.
///
/// The shell tool types a whole command line while a person may still be typing, and the person's own
/// keystrokes are dropped while that runs — but the terminal's *replies* are not: a program can ask
/// `OSC 52` (or where the cursor is) and the answer reaches the child's stdin exactly like a key. Were it
/// written in the middle of a queued command, that command would read the clipboard as its own argument
/// text; were it written between a paste's opening and closing markers, the pasted program would read it
/// as pasted text. So while a line is in progress, an answer waits; it is written before the return that
/// completes that line, and after a paste's closing marker when a paste was holding it. A program waiting
/// for its own request still gets its answer either way.
///
/// A reply body is recognised by its leading `ESC` — replies are OSC/CSI and start with one, and no paste
/// marker does. A paste marker that is split across two writes is held as `pending` and put in front of
/// the next body, so the state still sees the whole marker.
#[derive(Default)]
struct Guard {
    /// A line of input is in progress: something has been written since the last return.
    partial: bool,
    /// A bracketed paste is open (`ESC [ 200 ~` written, `ESC [ 201 ~` not yet): its returns are text.
    paste: bool,
    /// Answers held while a line or a paste was in progress.
    answer: Vec<u8>,
    /// The tail of the last write that could be the start of a paste marker split across two writes:
    /// at most `PASTE_OPEN.len() - 1` bytes, put in front of the next body. A body that completes a
    /// line never holds a tail, so typed input is not lost on a flush boundary either.
    pending: Vec<u8>,
}

impl Guard {
    fn write(&mut self, pipe: RawHandle, body: &[u8], completes_line: bool) {
        for out in self.plan(body, completes_line) {
            write_body(pipe, &out);
        }
    }

    /// The bodies a write of `body` must issue, in order; the state advances exactly once.
    ///
    /// Separated from [`Self::write`] so the ordering is a value a test can read, not a side effect it has
    /// to observe through a pipe.
    fn plan(&mut self, body: &[u8], completes_line: bool) -> Vec<Vec<u8>> {
        // A reply is a whole sequence written by the terminal model: it never continues a split
        // paste marker, so it is recognised on `body` alone and a held marker tail is not glued to it.
        // A body that is only the start of a paste marker (`ESC`, `ESC [ 20`, ...) is typed input
        // waiting for its tail, not a reply.
        let is_reply = body.starts_with(REPLY_PREFIX)
            && longest_paste_prefix(body) != body.len()
            && !body.starts_with(PASTE_OPEN)
            && !body.starts_with(PASTE_CLOSE);
        if is_reply {
            // A held marker tail is typed text that was waiting for its next write; it must be
            // written before the reply, not swallowed into it.
            let tail = std::mem::take(&mut self.pending);
            if self.partial {
                // Held until the line in progress ends: written into it, it would be that command's
                // input. (A reply is an OSC/CSI starting with ESC; a paste marker also starts with ESC
                // but is typed input, not a reply, so it is tested first.)
                if !tail.is_empty() {
                    self.answer.extend_from_slice(&tail);
                }
                self.answer.extend_from_slice(body);
                return Vec::new();
            }
            let mut out = Vec::with_capacity(2);
            if !tail.is_empty() {
                out.push(tail);
            }
            out.push(body.to_vec());
            return out;
        }

        // A tail held from the previous write goes in front of this body, so a paste marker split
        // across two writes is still seen whole by the marker walk below.
        let mut full = std::mem::take(&mut self.pending);
        full.extend_from_slice(body);

        let was_paste = self.paste;
        // Hold the tail that may be the start of a paste marker split across the next write. A body
        // that completes the line has no next write to continue it.
        let hold = if completes_line { 0 } else { longest_paste_prefix(&full) };
        let split = full.len().saturating_sub(hold);
        let (head, tail) = full.split_at(split);
        self.pending = tail.to_vec();

        // Write the pieces in order, putting a held answer right after the closing marker that
        // ends a paste (outside the pasted text) and before any return that follows it. A queued
        // line's ending return releases the answer before the return, so it never becomes part of
        // the command; an idle terminal never holds anything at all.
        let mut out: Vec<Vec<u8>> = Vec::with_capacity(4);
        if self.partial && !was_paste && !self.answer.is_empty() && completes_line {
            out.push(std::mem::take(&mut self.answer));
        }
        let runs = paste_runs(head, was_paste);
        for (piece, paste_before, paste_after) in &runs {
            let closing = *paste_before && !*paste_after;
            out.push((*piece).to_vec());
            if closing && !self.answer.is_empty() {
                out.push(std::mem::take(&mut self.answer));
            }
        }
        // The held tail can hold only a prefix of a marker (a complete marker was never held), so
        // the state after `head` and after `full` agree; `track_paste` is the single definition of
        // that state and handles the split marker that the next write completes.
        self.paste = track_paste(was_paste, &full);
        self.partial = !completes_line && (!body.is_empty() || self.partial);
        if !self.paste && !self.partial && !self.answer.is_empty() {
            // Nothing holds the answer any more: an idle terminal after a closed paste or a line
            // that ended earlier without carrying it out.
            out.push(std::mem::take(&mut self.answer));
        }
        out.retain(|b| !b.is_empty());
        out
    }

    /// Bytes still held for the next write: a possible partial paste marker and any answer a line
    /// held. A caller abandoning the write stream (the child is gone) flushes this, so input is
    /// never stranded in the guard.
    fn flush_pending(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let tail = std::mem::take(&mut self.pending);
        if !tail.is_empty() {
            out.push(tail);
        }
        let answer = std::mem::take(&mut self.answer);
        if !answer.is_empty() {
            out.push(answer);
        }
        out
    }
}

/// Track the bracketed-paste markers an input body writes.
///
/// `body` is the whole body after any carried tail has been put in front, so a marker split across
/// two writes is seen complete here. A body may contain several markers; the last one decides.
fn track_paste(open: bool, body: &[u8]) -> bool {
    paste_runs(body, open)
        .last()
        .map_or(open, |(_, _, paste_after)| *paste_after)
}

/// One piece of a body: the bytes, the paste state before and after it.
///
/// A body is cut at bracketed-paste markers: runs of text between markers, and each marker as its
/// own piece. A caller writes each piece in order and can place a held answer right after a piece
/// whose `paste_before` is true and whose `paste_after` is false (the closing marker, where the
/// paste body ends) while still keeping every byte the child receives.
fn paste_runs(body: &[u8], mut paste: bool) -> Vec<(&[u8], bool, bool)> {
    let mut runs = Vec::new();
    let mut at = 0usize;
    let mut cursor = 0usize;
    while cursor < body.len() {
        let Some(rest) = body.get(cursor..) else {
            break;
        };
        let marker = if rest.starts_with(PASTE_OPEN) {
            Some((PASTE_OPEN, true))
        } else if rest.starts_with(PASTE_CLOSE) {
            Some((PASTE_CLOSE, false))
        } else {
            None
        };
        let Some((marker, opens)) = marker else {
            cursor += 1;
            continue;
        };
        if let Some(text) = body.get(at..cursor)
            && !text.is_empty()
        {
            runs.push((text, paste, paste));
        }
        let before = paste;
        paste = opens;
        let end = cursor.saturating_add(marker.len());
        if let Some(piece) = body.get(cursor..end) {
            runs.push((piece, before, paste));
        }
        cursor = end;
        at = end;
    }
    if let Some(text) = body.get(at..)
        && !text.is_empty()
    {
        runs.push((text, paste, paste));
    }
    runs
}

/// The length of the longest suffix of `body` that could be the beginning of a bracketed-paste marker.
///
/// Both markers are six bytes long and the prefix test is meaningful for any length 1..=5; a complete
/// marker at the end is not a split tail and returns 0, because the marker was seen whole.
fn longest_paste_prefix(body: &[u8]) -> usize {
    if body.ends_with(PASTE_OPEN) || body.ends_with(PASTE_CLOSE) {
        // A complete marker at the end was already seen whole: there is no split tail.
        return 0;
    }
    let max = PASTE_OPEN.len().saturating_sub(1).min(body.len());
    for len in (1..=max).rev() {
        let Some(start) = body.len().checked_sub(len) else {
            continue;
        };
        let Some(tail) = body.get(start..) else {
            continue;
        };
        let Some(head) = PASTE_OPEN.get(..len) else {
            continue;
        };
        let Some(head_close) = PASTE_CLOSE.get(..len) else {
            continue;
        };
        if tail == head || tail == head_close {
            return len;
        }
    }
    0
}

/// Write `body` to the child, all of it or none: a short write is retried, never dropped.
///
/// This may park on a full pipe, which is why the handle must not be closed under the caller: the
/// teardown cancels a parked write and joins this thread *before* it closes the handle.
fn write_body(pipe: RawHandle, body: &[u8]) {
    let mut offset = 0usize;
    while offset < body.len() {
        let Some(rest) = body.get(offset..) else {
            break;
        };
        let mut written = 0u32;
        // SAFETY: `pipe` is the write end of this pty's input pipe; `rest` is a live slice owned by this
        // thread.
        match unsafe { WriteFile(pipe.0, Some(rest), Some(&mut written), None) } {
            Ok(()) if written == 0 => break,
            Ok(()) => offset = offset.saturating_add(usize::try_from(written).unwrap_or(0)),
            Err(_) => break,
        }
    }
}

/// Decode `fresh` appended to `carry`: return the text that is now complete and leave any incomplete
/// tail in `carry` for the next read.
fn decode_carry(carry: &mut Vec<u8>, fresh: &[u8]) -> String {
    carry.extend_from_slice(fresh);
    // The whole buffer is complete, valid UTF-8 on nearly every read. Hand the buffer itself to the
    // `String` — one validation pass, no copy and no second allocation — instead of draining a copy out
    // of it and pushing that into another buffer. `from_utf8` gives the buffer back on failure, so the
    // torn-sequence and bad-byte paths below still start from exactly what they used to.
    match String::from_utf8(std::mem::take(carry)) {
        Ok(text) => return text,
        Err(e) => *carry = e.into_bytes(),
    }
    let mut out = String::new();
    loop {
        // Decide first, then mutate: `from_utf8` borrows the buffer, so its verdict has to be reduced to
        // plain numbers before anything is drained out from under it.
        let (valid_up_to, bad_len) = match std::str::from_utf8(carry.as_slice()) {
            Ok(_) => (carry.len(), None),
            Err(e) => (e.valid_up_to(), e.error_len()),
        };
        if valid_up_to > 0 {
            let head: Vec<u8> = carry.drain(..valid_up_to).collect();
            out.push_str(&String::from_utf8_lossy(&head));
        }
        match bad_len {
            None => {
                // Either all of it decoded, or the remainder is a sequence waiting for its tail. A run of
                // lone continuations must not grow the carry without bound.
                if carry.len() > 8 {
                    let lost = std::mem::take(carry);
                    out.push_str(&String::from_utf8_lossy(&lost));
                }
                return out;
            }
            Some(n) => {
                let n = n.max(1).min(carry.len());
                let lost: Vec<u8> = carry.drain(..n).collect();
                out.push_str(&String::from_utf8_lossy(&lost));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test stand-in for the input thread: feeds bodies through the guard and keeps everything it
    /// decided to write, in order. `flush` models the thread stopping.
    #[derive(Default)]
    struct Recorder {
        guard: Guard,
        bodies: Vec<Vec<u8>>,
    }

    impl Recorder {
        fn write(&mut self, body: &[u8], completes_line: bool) {
            self.bodies.extend(self.guard.plan(body, completes_line));
        }

        fn flush(&mut self) {
            self.bodies.extend(self.guard.flush_pending());
        }

        fn bodies(&self) -> Vec<Vec<u8>> {
            self.bodies.clone()
        }

        /// Everything the guard ever emitted, concatenated: what the child's stdin saw.
        fn joined(&self) -> Vec<u8> {
            self.bodies.iter().flatten().copied().collect()
        }
    }

    /// The body of an `OSC 52` answer as the terminal model produces it.
    const CLIPBOARD_ANSWER: &[u8] = b"\x1b]52;";

    #[test]
    fn a_clipboard_answer_is_never_what_completes_a_queued_line() {
        // The line is being typed when the answer arrives: it must not be in front of the return, or the
        // command would read the clipboard as its own input. The answer is written at the end of that line
        // instead — before the return completes it — and the next line is clean again.
        let mut pipe = Recorder::default();
        pipe.write(b"echo secret", false);
        pipe.write(CLIPBOARD_ANSWER, false);
        pipe.write(b"\r", true);
        pipe.write(b"echo LATER\r", true);
        let joined = pipe.joined();
        let first_line_end = joined.iter().position(|b| *b == b'\r').unwrap_or(joined.len());
        let answer_at = joined
            .windows(CLIPBOARD_ANSWER.len())
            .position(|w| w == CLIPBOARD_ANSWER)
            .expect("the answer must still be written");
        assert!(
            answer_at < first_line_end,
            "the answer was held but the line still ended first: {:?}",
            pipe.bodies()
        );
        assert!(
            joined.starts_with(b"echo secret\x1b]52;\r"),
            "the line's text, then its answer, then the return: {joined:?}"
        );
    }

    #[test]
    fn an_answer_with_no_line_in_progress_is_written_at_once() {
        // The ordinary case: the person's terminal is idle between commands, so nothing has to wait.
        let mut pipe = Recorder::default();
        pipe.write(b"\r", true);
        pipe.write(CLIPBOARD_ANSWER, false);
        assert!(pipe.bodies().iter().any(|b| b.starts_with(CLIPBOARD_ANSWER)));
    }

    #[test]
    fn a_pastes_returns_do_not_complete_the_line_that_holds_it() {
        let mut pipe = Recorder::default();
        // The opening marker, text with returns inside, then the answer arrives mid-paste, then the
        // closing marker and the return that submits the pasted command.
        pipe.write(b"\x1b[200~line one\rline two", false);
        pipe.write(CLIPBOARD_ANSWER, false);
        pipe.write(b"\x1b[201~", false);
        pipe.write(b"\r", true);
        let joined = pipe.joined();
        let close = joined
            .windows(PASTE_CLOSE.len())
            .rposition(|w| w == PASTE_CLOSE)
            .expect("the closing marker must be written");
        let answer_at = joined
            .windows(CLIPBOARD_ANSWER.len())
            .position(|w| w == CLIPBOARD_ANSWER)
            .expect("the answer must still be written");
        assert!(
            close < answer_at,
            "the answer must land after the closing marker, outside the paste body: {joined:?}"
        );
        assert!(
            joined.ends_with(b"\x1b[201~\x1b]52;\r"),
            "close marker, then the answer, then the return: {joined:?}"
        );
    }

    #[test]
    fn a_reply_held_during_a_paste_lands_after_the_closing_marker_and_before_the_final_return() {
        // The whole paste arrives as one body from the paste encoder, but a reply can still be written
        // between its opening and closing markers when the model answers a query (OSC 52, DSR, ...).
        // The reply must not be pasted text: the pasted program would read it as input. It goes out
        // after `ESC [ 201 ~` and before the `\r` that submits the pasted command.
        let mut pipe = Recorder::default();
        pipe.write(b"\x1b[200~echo one\r", false);
        pipe.write(b"\x1b]11;rgb:1111/1111/1313\x1b\\", false);
        pipe.write(b"echo two", false);
        // Closing marker and the return can arrive as one body (`write_line`).
        pipe.write(b"\x1b[201~\r", true);
        let joined = pipe.joined();
        let close = joined
            .windows(PASTE_CLOSE.len())
            .rposition(|w| w == PASTE_CLOSE)
            .expect("the closing marker must be written");
        let answer_at = joined
            .windows(b"\x1b]11;".len())
            .position(|w| w == b"\x1b]11;")
            .expect("the answer must still be written");
        let cr = joined.iter().rposition(|b| *b == b'\r').expect("the return");
        assert!(
            close < answer_at,
            "the answer must be outside the paste body: {joined:?}"
        );
        assert!(
            answer_at < cr,
            "the answer must precede the submitting return: {joined:?}"
        );
        assert_eq!(
            &joined[close..],
            b"\x1b[201~\x1b]11;rgb:1111/1111/1313\x1b\\\r",
            "the tail must be marker, answer, return"
        );
    }

    #[test]
    fn a_paste_marker_split_across_writes_is_still_tracked() {
        // The bug the 5-byte slice hid: `ESC[200~` / `ESC[201~` written in two pieces (a 3-byte chunk
        // plus the rest) used to be invisible, so the paste state never opened or never closed. The
        // state must survive the split, and the held tail must go out with the next write.
        assert!(track_paste(false, b"\x1b[200~"));
        assert!(!track_paste(true, b"\x1b[201~"));
        assert!(!track_paste(false, b"\x1b[200~\x1b[201~"));
        assert!(track_paste(true, b"\x1b[200~x\x1b[201~\x1b[200~"));

        // Through the guard, cut the *text* between the markers at every point: a reply written in
        // the middle of the paste must hold until the closing marker, and land after it and before
        // the submitting return. (The paste marker bytes themselves are split in the test below.)
        let text = b"echo hi\r";
        for cut in 0..=text.len() {
            let mut pipe = Recorder::default();
            pipe.write(b"\x1b[200~", false);
            pipe.write(&text[..cut], false);
            pipe.write(CLIPBOARD_ANSWER, false);
            pipe.write(&text[cut..], false);
            pipe.write(b"\x1b[201~", false);
            pipe.write(b"\r", true);
            let joined = pipe.joined();
            assert_eq!(
                joined,
                b"\x1b[200~echo hi\r\x1b[201~\x1b]52;\r".to_vec(),
                "text cut at {cut}: {joined:?}"
            );
            assert!(
                pipe.guard.pending.is_empty(),
                "nothing may be left pending after a return, cut {cut}"
            );
        }
    }

    #[test]
    fn a_marker_split_across_writes_still_opens_and_closes_the_paste() {
        // The marker bytes themselves arrive in two pieces and are rejoined: the paste opens at the
        // right write, a reply written inside stays held, and the closing marker (also split)
        // releases the reply after it and before the return. Without the hold-and-prepend tail a
        // split `ESC [ 20 | 0 ~` was invisible and the reply became pasted text.
        for open_cut in 1..PASTE_OPEN.len() {
            for close_cut in 1..PASTE_CLOSE.len() {
                let mut pipe = Recorder::default();
                pipe.write(&PASTE_OPEN[..open_cut], false);
                pipe.write(&PASTE_OPEN[open_cut..], false);
                pipe.write(b"echo hi\r", false);
                pipe.write(CLIPBOARD_ANSWER, false);
                pipe.write(&PASTE_CLOSE[..close_cut], false);
                pipe.write(&PASTE_CLOSE[close_cut..], false);
                pipe.write(b"\r", true);
                let joined = pipe.joined();
                assert_eq!(
                    joined,
                    b"\x1b[200~echo hi\r\x1b[201~\x1b]52;\r".to_vec(),
                    "open cut {open_cut}, close cut {close_cut}: {joined:?}"
                );
            }
        }
    }

    #[test]
    fn a_marker_split_inside_a_closing_marker_still_closes_the_paste() {
        // The closing marker arrives in two pieces: the guard holds the first part and rejoins it, so
        // the paste closes and the held reply goes out after the marker, before the submitting return.
        let mut pipe = Recorder::default();
        pipe.write(b"\x1b[200~echo hi\r", false);
        pipe.write(CLIPBOARD_ANSWER, false);
        pipe.write(b"\x1b[20", false);
        pipe.write(b"1~\r", true);
        let joined = pipe.joined();
        assert_eq!(joined, b"\x1b[200~echo hi\r\x1b[201~\x1b]52;\r".to_vec(), "{joined:?}");
    }

    #[test]
    fn a_held_marker_tail_is_flushed_so_typed_input_is_not_lost() {
        // A write that ends in something that could be the start of a paste marker is held for the
        // next write — but the input thread stopping (or a caller flushing) must emit it rather than
        // swallow it. And a write that completes a line never holds a tail at all.
        let mut pipe = Recorder::default();
        pipe.write(b"echo ab\x1b", false);
        assert!(pipe.guard.pending == b"\x1b", "the tail waits for its next write");
        assert_eq!(pipe.joined(), b"echo ab", "the ready part is out at once");
        pipe.flush();
        assert_eq!(pipe.joined(), b"echo ab\x1b", "flush releases the held tail");

        // A body that completes the line carries no hold: its trailing bytes are typed input, not a
        // split marker.
        let mut pipe = Recorder::default();
        pipe.write(b"echo ab\x1b", true);
        assert!(pipe.guard.pending.is_empty(), "a line-ending body holds nothing");
        assert_eq!(pipe.joined(), b"echo ab\x1b");
    }
    #[test]
    fn output_wakes_coalesce_and_rearm_for_backlog_and_eof() {
        use std::sync::atomic::AtomicUsize;
        let ring = Mutex::new(Ring::new(1024));
        let wake = OutputWake::default();
        let count = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&count);
        let callback: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        });
        wake.set(Some(Arc::clone(&callback)), &ring);
        assert_eq!(count.load(Ordering::SeqCst), 0);
        wake.push(&ring, &[1, 2, 3]);
        wake.push(&ring, &[4, 5, 6]);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(wake.read(&ring, 0).is_empty());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(wake.read(&ring, 2), [1, 2]);
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(wake.read(&ring, 100), [3, 4, 5, 6]);
        assert_eq!(count.load(Ordering::SeqCst), 2);
        wake.push(&ring, &[7]);
        assert_eq!(count.load(Ordering::SeqCst), 3);
        wake.set(None, &ring);
        wake.push(&ring, &[8]);
        assert_eq!(count.load(Ordering::SeqCst), 3);
        wake.set(Some(Arc::clone(&callback)), &ring);
        assert_eq!(count.load(Ordering::SeqCst), 4);
        assert_eq!(wake.read(&ring, 100), [7, 8]);
        wake.finish(&ring);
        assert_eq!(count.load(Ordering::SeqCst), 5);
        wake.set(Some(callback), &ring);
        assert_eq!(count.load(Ordering::SeqCst), 6);
        wake.set(None, &ring);
    }

    #[test]
    fn output_callback_can_unregister_itself_outside_both_locks() {
        let ring = Arc::new(Mutex::new(Ring::new(1024)));
        let wake = Arc::new(OutputWake::default());
        let weak = Arc::downgrade(&wake);
        let output = Arc::clone(&ring);
        wake.set(
            Some(Arc::new(move || {
                let wake = weak.upgrade().unwrap();
                assert!(output.try_lock().is_ok());
                assert!(wake.callback.try_lock().is_ok());
                wake.set(None, &output);
            })),
            &ring,
        );
        wake.push(&ring, &[1]);
        assert!(wake.callback.lock().unwrap().is_none());
        wake.finish(&ring);
    }

    #[test]
    fn concurrent_registration_with_output_or_eof_never_loses_a_wake() {
        use std::sync::{Barrier, atomic::AtomicUsize};
        for eof in [false, true] {
            for _ in 0..64 {
                let ring = Arc::new(Mutex::new(Ring::new(1024)));
                let wake = Arc::new(OutputWake::default());
                let barrier = Arc::new(Barrier::new(2));
                let count = Arc::new(AtomicUsize::new(0));
                let r = Arc::clone(&ring);
                let w = Arc::clone(&wake);
                let b = Arc::clone(&barrier);
                let writer = std::thread::spawn(move || {
                    b.wait();
                    if eof {
                        w.finish(&r);
                    } else {
                        w.push(&r, &[1]);
                    }
                });
                let observed = Arc::clone(&count);
                barrier.wait();
                wake.set(
                    Some(Arc::new(move || {
                        observed.fetch_add(1, Ordering::SeqCst);
                    })),
                    &ring,
                );
                writer.join().unwrap();
                assert!(count.load(Ordering::SeqCst) >= 1);
            }
        }
    }

    #[test]
    fn partial_startup_disconnect_releases_an_idle_input_worker() {
        let (tx, rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let (done, finished) = channel();
        let worker = std::thread::spawn(move || {
            // No message can reach OS I/O; this tests the parked receive used during startup.
            input_loop(RawHandle(HANDLE::default()), HPCON::default(), rx, &worker_stop);
            done.send(()).unwrap();
        });
        stop.store(true, Ordering::Relaxed);
        drop(tx);
        assert!(finished.recv_timeout(Duration::from_secs(2)).is_ok());
        worker.join().unwrap();
    }

    #[test]
    fn a_write_parked_on_a_full_pipe_is_cancelled_until_the_worker_is_finished() {
        // The teardown's contract: it may not close the input thread's handle while that thread can
        // still write, and it may not hang waiting for a write parked on a full pipe. Both halves are
        // here — a worker parked inside `WriteFile` with nobody draining the pipe, and a handle that is
        // still usable afterwards.
        let mut read = HANDLE::default();
        let mut write = HANDLE::default();
        // SAFETY: two out-pointers into locals; `None` security attributes make both non-inheritable.
        unsafe { CreatePipe(&mut read, &mut write, None, 1024).expect("CreatePipe") };
        let pipe = RawHandle(write);
        let (started_tx, started_rx) = channel();
        let worker = std::thread::spawn(move || {
            let _ = started_tx.send(());
            // Far more than the pipe holds, with nobody draining it: this parks inside `WriteFile`.
            write_body(pipe, &vec![b'x'; 4 * 1024 * 1024]);
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the worker started");
        // Let it reach the blocking write before the cancel loop starts.
        std::thread::sleep(Duration::from_millis(100));

        // Run the teardown's loop on a thread of its own, so a hang fails the assertion instead of
        // hanging the suite.
        let (done_tx, done_rx) = channel();
        let closer = std::thread::spawn(move || {
            cancel_until_finished(pipe, worker);
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_secs(10)).is_ok(),
            "a write parked on a full pipe was never cancelled"
        );
        let _ = closer.join();
        // The handle is still ours and still valid: the teardown closes it only after the join.
        let mut queued = 0u32;
        // SAFETY: this test's own live read end plus one local out parameter.
        let peeked = unsafe { PeekNamedPipe(read, None, 0, None, Some(&mut queued), None) };
        assert!(peeked.is_ok(), "the pipe must still be usable after the cancel loop");
        // SAFETY: this test's own handles, each closed once.
        unsafe {
            let _ = CloseHandle(read);
            let _ = CloseHandle(write);
        }
    }

    #[test]
    fn the_reported_size_is_the_grid_the_console_is_given() {
        // `resize` used to store the raw request while only the console-side call clamped it, so
        // `size()` could answer a grid the child never had: a pane laying out zero columns over a
        // one-column console.
        let packed = pack_size(coord(0, 0));
        assert_eq!(((packed >> 16) as u16, packed as u16), (1, 1));
        let packed = pack_size(coord(120, 40));
        assert_eq!(((packed >> 16) as u16, packed as u16), (120, 40));
        // Past `i16::MAX` the `COORD` cannot hold the request, and the fallback is the same one `spawn`
        // has always used rather than a silent wrap.
        assert_eq!(coord(u16::MAX, u16::MAX).X, 80);
        assert_eq!(coord(u16::MAX, u16::MAX).Y, 24);
    }

    #[test]
    fn a_poisoned_slot_still_gives_up_what_it_holds() {
        // `Drop` reads three of these. A poisoned mutex must not hide the sender (the input thread is
        // then never told to stop) or a `JoinHandle` (the teardown then closes the handle that thread
        // writes to without joining it first).
        let mut slot = Mutex::new(Some(7u32));
        std::thread::scope(|scope| {
            let panicking = std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    let _held = slot.lock().unwrap();
                    panic!("poison the slot");
                })
                .expect("spawn the panicking thread");
            assert!(
                panicking.join().is_err(),
                "the thread must panic while holding the lock"
            );
        });
        assert!(slot.is_poisoned(), "the test must actually poison the slot");
        assert_eq!(
            take_slot(&mut slot),
            Some(7),
            "a poisoned slot must still give up what it holds"
        );
        assert_eq!(take_slot(&mut slot), None, "and only once");
    }

    #[test]
    fn a_complete_buffer_is_handed_over_whole() {
        // The fast path `decode_carry` takes on every read that needs no repair: the text comes back
        // exactly, and nothing is left behind in the carry for the next read to re-decode.
        let mut carry = Vec::new();
        let out = decode_carry(&mut carry, b"plain ascii \xe4\xb8\xad\xe6\x96\x87");
        assert_eq!(out, "plain ascii \u{4e2d}\u{6587}");
        assert!(carry.is_empty(), "a complete buffer leaves nothing behind");
        // A torn sequence still waits for its tail rather than becoming a replacement character.
        let mut carry = Vec::new();
        assert_eq!(decode_carry(&mut carry, b"ok \xe4"), "ok ");
        assert_eq!(carry.len(), 1, "the leading byte waits for its tail");
        assert_eq!(decode_carry(&mut carry, b"\xb8\xad"), "\u{4e2d}");
        assert!(carry.is_empty());
    }

    fn drain_subscription(rx: &PtySubscription) -> Vec<u8> {
        let mut bytes = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            assert!(chunk.len() <= SUBSCRIPTION_READ_MAX);
            bytes.extend_from_slice(&chunk);
        }
        bytes
    }

    #[test]
    fn subscription_overflow_keeps_exact_newest_bytes_and_prompt_tail() {
        let subscribers = Mutex::new(Subscriptions::new(1024));
        let rx = subscribers.lock().unwrap().subscribe();
        let mut live = Vec::new();
        publish(&subscribers, &vec![b'a'; 900], &mut live);
        publish(&subscribers, &vec![b'b'; 500], &mut live);
        assert_eq!(rx.pending(), 1024);
        assert_eq!(rx.dropped(), 376);
        let mut expected = vec![b'a'; 524];
        expected.extend_from_slice(&vec![b'b'; 500]);
        assert_eq!(drain_subscription(&rx), expected);
        assert_eq!(rx.dropped(), 376, "receiving must not reset overflow history");

        let mut burst: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        burst.extend_from_slice(b"\x1b]133;D;0\x07PS C:\\> ");
        publish(&subscribers, &burst, &mut live);
        assert_eq!(rx.pending(), rx.capacity());
        assert_eq!(rx.dropped(), 376 + (burst.len() - 1024) as u64);
        assert_eq!(drain_subscription(&rx), burst[burst.len() - 1024..]);
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
        assert!(live.is_empty(), "scratch vector must not retain subscriber ownership");
    }

    #[test]
    fn idle_subscription_is_byte_bounded_even_for_one_byte_writes() {
        let subscribers = Mutex::new(Subscriptions::new(1024));
        let rx = subscribers.lock().unwrap().subscribe();
        let mut live = Vec::new();
        // No receiving while background/interactive output arrives; no chunk-count loophole.
        for i in 0..100_000 {
            publish(&subscribers, &[(i % 251) as u8], &mut live);
        }
        assert_eq!(rx.pending(), 1024);
        assert_eq!(rx.dropped(), 100_000 - 1024);
        let ring = rx.state.ring.lock().unwrap();
        assert!(ring.buf.capacity() <= ring.cap);
        drop(ring);
        let expected: Vec<u8> = (100_000 - 1024..100_000).map(|i| (i % 251) as u8).collect();
        assert_eq!(drain_subscription(&rx), expected);
    }

    #[test]
    fn independent_taps_do_not_share_consumption_or_overflow_counts() {
        let subscribers = Mutex::new(Subscriptions::new(1024));
        let slow = subscribers.lock().unwrap().subscribe();
        let fast = subscribers.lock().unwrap().subscribe();
        let mut live = Vec::new();
        for _ in 0..20 {
            publish(&subscribers, &vec![b'x'; 256], &mut live);
            assert_eq!(fast.recv().unwrap(), vec![b'x'; 256]);
        }
        assert_eq!(fast.dropped(), 0);
        assert_eq!(slow.dropped(), 20 * 256 - 1024);
        assert_eq!(slow.pending(), 1024);
        let late = subscribers.lock().unwrap().subscribe();
        assert_eq!(late.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(late.dropped(), 0, "a tap starts at subscription, not screen history");
    }

    #[test]
    fn dropping_idle_taps_releases_buffers_and_registration_metadata_stays_bounded() {
        let subscribers = Mutex::new(Subscriptions::new(1024));
        let rx = subscribers.lock().unwrap().subscribe();
        assert_eq!(rx.state.ring.lock().unwrap().buf.capacity(), 0);
        let weak = Arc::downgrade(&rx.state);
        publish(&subscribers, &vec![b'x'; 2048], &mut Vec::new());
        drop(rx);
        assert!(
            weak.upgrade().is_none(),
            "no output needed to free abandoned buffered bytes"
        );
        for _ in 0..10_000 {
            let rx = subscribers.lock().unwrap().subscribe();
            assert_eq!(rx.pending(), 0);
            assert_eq!(rx.state.ring.lock().unwrap().buf.capacity(), 0);
            drop(rx);
        }
        assert!(subscribers.lock().unwrap().taps.len() <= 1);
        let mut live = Vec::new();
        publish(&subscribers, b"no listeners", &mut live);
        assert!(subscribers.lock().unwrap().taps.is_empty());
        assert!(live.is_empty());
        assert_eq!(live.capacity(), 0, "no fanout allocation without subscribers");
    }

    #[test]
    fn recv_timeout_and_disconnect_drain_the_tail_before_errors() {
        let subscribers = Mutex::new(Subscriptions::new(0));
        let rx = subscribers.lock().unwrap().subscribe();
        assert_eq!(rx.capacity(), 1024, "same minimum as screen ring");
        assert_eq!(rx.recv_timeout(Duration::ZERO), Err(RecvTimeoutError::Timeout));
        let began = Instant::now();
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(15)),
            Err(RecvTimeoutError::Timeout)
        );
        assert!(began.elapsed() >= Duration::from_millis(15));
        publish(&subscribers, b"last prompt", &mut Vec::new());
        disconnect_subscribers(&subscribers);
        assert_eq!(rx.recv_timeout(Duration::ZERO).unwrap(), b"last prompt");
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)),
            Err(RecvTimeoutError::Disconnected)
        );
        assert_eq!(rx.recv(), Err(RecvError));
        let late = subscribers.lock().unwrap().subscribe();
        assert_eq!(late.try_recv(), Err(TryRecvError::Disconnected));
        assert!(subscribers.lock().unwrap().taps.is_empty());
    }

    #[test]
    fn waiting_receiver_wakes_for_data_and_disconnect() {
        let subscribers = Arc::new(Mutex::new(Subscriptions::new(1024)));
        let rx = subscribers.lock().unwrap().subscribe();
        let (started, ready) = channel();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), b"wake");
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(2)),
                Err(RecvTimeoutError::Disconnected)
            );
        });
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        publish(&subscribers, b"wake", &mut Vec::new());
        disconnect_subscribers(&subscribers);
        worker.join().unwrap();
    }

    #[test]
    fn receiving_large_tail_uses_bounded_chunks_without_loss() {
        let subscribers = Mutex::new(Subscriptions::new(200_000));
        let rx = subscribers.lock().unwrap().subscribe();
        let bytes: Vec<u8> = (0..150_000).map(|i| (i % 251) as u8).collect();
        publish(&subscribers, &bytes, &mut Vec::new());
        assert_eq!(rx.pending(), bytes.len());
        disconnect_subscribers(&subscribers);
        assert_eq!(drain_subscription(&rx), bytes);
        assert_eq!(rx.dropped(), 0);
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
    }

    #[test]
    fn ring_bulk_eviction_matches_a_bytewise_model_across_wrap_and_reads() {
        let mut ring = Ring::new(1024);
        let mut model = VecDeque::new();
        let mut dropped = 0u64;
        let mut seed = 37u32;
        for i in 0..500 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let bytes: Vec<u8> = (0..seed as usize % 4096).map(|n| (n % 251) as u8).collect();
            ring.push(&bytes);
            for &byte in &bytes {
                if model.len() == 1024 {
                    model.pop_front();
                    dropped += 1;
                }
                model.push_back(byte);
            }
            let take = (i * 71) % 1200;
            assert_eq!(
                ring.take(take),
                model.drain(..take.min(model.len())).collect::<Vec<_>>()
            );
            assert_eq!(ring.dropped, dropped);
            assert_eq!(ring.buf, model);
            assert!(ring.buf.capacity() <= ring.cap);
        }
        ring.dropped = u64::MAX - 1;
        ring.push(&vec![0; 4096]);
        assert_eq!(ring.dropped, u64::MAX);
    }
    #[test]
    fn the_cursor_inheriting_flag_is_never_passed() {
        // A regression guard for the measurement in the constant's comment: with 0x1 the child's output
        // is withheld behind a cursor-position report this app does not answer.
        assert_eq!(CPS_FLAGS & PSEUDOCONSOLE_INHERIT_CURSOR, 0);
        assert_eq!(CPS_FLAGS, 0x2 | 0x4);
    }

    #[test]
    fn carry_buffer_holds_a_split_sequence() {
        let mut carry = Vec::new();
        let bytes = "ok 中文".as_bytes();
        // Cut in the middle of the first Chinese character, whose UTF-8 is three bytes.
        let cut = 4;
        let first = decode_carry(&mut carry, bytes.get(..cut).unwrap_or(&[]));
        assert_eq!(first, "ok ");
        assert_eq!(carry.len(), 1, "the leading byte waits for its tail");
        let second = decode_carry(&mut carry, bytes.get(cut..).unwrap_or(&[]));
        assert_eq!(first + &second, "ok 中文");
        assert!(carry.is_empty());
    }

    #[test]
    fn a_bad_byte_becomes_a_replacement_not_an_error() {
        let mut carry = Vec::new();
        let out = decode_carry(&mut carry, b"ab\xff\xfeok");
        assert!(out.contains("ab") && out.contains("ok"), "{out:?}");
        assert!(out.contains('\u{FFFD}'));
        assert!(carry.is_empty());
        // Same printable content as a whole-buffer lossy decode.
        assert_eq!(
            out.replace('\u{FFFD}', ""),
            String::from_utf8_lossy(b"ab\xff\xfeok").replace('\u{FFFD}', "")
        );
    }

    #[test]
    fn carry_cannot_grow_without_bound() {
        let mut carry = Vec::new();
        for _ in 0..40 {
            let _ = decode_carry(&mut carry, &[0x80]);
        }
        assert!(carry.len() <= 8, "carry grew to {}", carry.len());
    }

    #[test]
    fn ring_drops_oldest_first_and_counts_it() {
        let mut ring = Ring::new(1024);
        let blob: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        ring.push(&blob);
        assert_eq!(ring.buf.len(), 1024);
        assert_eq!(ring.dropped, 3000 - 1024);
        let head = ring.take(4);
        // The survivors are the newest bytes, so a screen model still sees the end of the stream.
        assert_eq!(head, blob[blob.len() - 1024..blob.len() - 1020].to_vec());
        assert_eq!(ring.buf.len(), 1020);
    }
}
