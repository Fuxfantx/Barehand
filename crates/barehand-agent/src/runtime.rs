//! The loop behind both the window and `barehand -d`.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use barehand_core::Error as CoreError;
use barehand_core::cancel::CancelToken;
use barehand_core::config::ProgressUpdates;
use barehand_core::models::ApiStyle;
use barehand_core::paths::PendingReplace;
use barehand_core::session::{
    self, JournalEvent, RunState, SessionFiles, SleepEnd, load_run_state, recover_run_state, save_run_state,
};
use barehand_core::time::now_unix;
use barehand_core::transcript::{self, MeterKind, TranscriptDocument};
use barehand_provider::MAX_SLEEP_DURATION_MS;
use barehand_provider::{
    CompletionRequest, FinishReason, PreparedCompletion, PreparedKeepalive, ProviderError, ProviderErrorKind,
    StreamSink, ToolCall, Usage,
};
use barehand_shell::{RunRequest, ShellError};
use serde_json::Value;

use crate::snapshots::{BackgroundSnapshot, TurnSnapshot};
use crate::{AgentEvent, Start, SteerQueue, TurnConfig, TurnOutcome, TurnStatus, UserImage};

/// How long the first turn of a session waits, at its first shell command, for the background
/// checkpoint to catch up with the model (issue #35: git on a cold Windows start is slow, and
/// the first model call must not wait for it). A later turn already has its checkpoints and
/// takes its own before-commit synchronously, so it never needs this wait.
#[cfg(test)]
const FIRST_TURN_CHECKPOINT_WAIT: Duration = Duration::from_secs(30);
#[cfg(not(test))]
const FIRST_TURN_CHECKPOINT_WAIT: Duration = Duration::from_secs(5);

/// Count silent model steps, not individual tools in a batch. Use turn-relative
/// time so a single slow tool can warrant a reminder as well.
#[derive(Default)]
struct ProgressWatch {
    since: Duration,
    steps: u8,
    reminders: u8,
}

impl ProgressWatch {
    fn due(&mut self, text: &str, elapsed: Duration) -> bool {
        if !text.trim().is_empty() {
            *self = Self {
                since: elapsed,
                ..Self::default()
            };
            return false;
        }
        if self.reminders >= 3 {
            return false;
        }
        self.steps += 1;
        if self.steps < 10 && elapsed.saturating_sub(self.since) < Duration::from_secs(120) {
            return false;
        }
        self.reminders += 1;
        self.since = elapsed;
        self.steps = 0;
        true
    }
}

const LEGACY_REMINDER: &str = "If work remains, briefly update the user on what you found and what comes next. If finished, just give the final answer.";

fn legacy_deadline(text: &str) -> bool {
    let text = text.trim();
    (text.starts_with("<persistent_mode>\n# Persistent mode\n\nYou are running in Persistent mode.")
        && text.ends_with("</persistent_mode>"))
        || text
            == "<persistent_mode>\nThe previously provided persistent-mode instructions no longer apply.\n</persistent_mode>"
        || text
            == "<developer_instructions>\nThe persistent-mode task deadline no longer applies.\n</developer_instructions>"
        || (text.starts_with("<developer_instructions>\nThe task deadline is ")
            && text.ends_with(" UTC.\n</developer_instructions>"))
}

// An editor may have added instructions or metadata. Only touch our exact envelope.
fn progress_text(item: &mut Value) -> Option<&mut String> {
    if item.as_object()?.len() != 3 {
        return None;
    }
    let [part] = item.get_mut("content")?.as_array_mut()?.as_mut_slice() else {
        return None;
    };
    if part["type"] != "input_text" || part.as_object()?.len() != 2 {
        return None;
    }
    match part.get_mut("text")? {
        Value::String(text) => Some(text),
        _ => None,
    }
}

fn retire_notes(items: &mut Vec<Value>, mode: ProgressUpdates) -> bool {
    let before = items.len();
    let mut changed = false;
    items.retain_mut(|item| {
        if !transcript::is_message(item, "developer") {
            return true;
        }
        if mode == ProgressUpdates::On
            && let Some(text) = progress_text(item)
        {
            if text == LEGACY_REMINDER {
                return false;
            }
            if transcript::strip_progress_instruction(text) {
                changed = true;
                return true;
            }
        }
        !legacy_deadline(&transcript::message_text(item))
    });
    changed || before != items.len()
}

/// Accept the namespaced wire name and legacy dotted, prefixed or bare function names.
pub fn clock_tool_name(name: &str) -> Option<&'static str> {
    let name = name.trim();
    let bare = match name.split_at_checked(6) {
        Some((prefix, rest)) if prefix.eq_ignore_ascii_case("clock.") || prefix.eq_ignore_ascii_case("clock_") => rest,
        _ => name,
    };
    ["sleep", "curr_time"]
        .into_iter()
        .find(|func| bare.eq_ignore_ascii_case(func))
}

pub fn sleep_duration(args: &Value) -> Option<Duration> {
    let ms = args.get("duration_ms")?.as_u64()?;
    (1..=MAX_SLEEP_DURATION_MS)
        .contains(&ms)
        .then(|| Duration::from_millis(ms))
}

fn is_local_base_url(base_url: &str) -> bool {
    let lower = base_url.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .unwrap_or(&lower);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    let host = host.trim_end_matches('.');
    host == "localhost"
        || host.ends_with(".localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
            std::net::IpAddr::V4(ip) => ip.is_loopback(),
            std::net::IpAddr::V6(ip) => ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|ip| ip.is_loopback()),
        })
}

const TOOL_OUTPUT_MAX_CHARS: usize = 40_000;
const TOOL_RESULT_PLACEHOLDER: &str = "[no result produced yet]";

/// A decoded chunk of tool output. Incomplete UTF-8 at the end is held for the next chunk.
struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    fn new() -> Self {
        Self { pending: Vec::new() }
    }

    fn push(&mut self, bytes: &[u8]) -> String {
        if self.pending.is_empty()
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            return text.to_owned();
        }
        self.pending.extend_from_slice(bytes);
        let mut out = String::with_capacity(self.pending.len());
        let mut consumed = 0;
        loop {
            match std::str::from_utf8(&self.pending[consumed..]) {
                Ok(text) => {
                    out.push_str(text);
                    consumed = self.pending.len();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    out.push_str(&String::from_utf8_lossy(&self.pending[consumed..consumed + valid]));
                    consumed += valid;
                    match error.error_len() {
                        Some(invalid) => {
                            out.push('\u{FFFD}');
                            consumed += invalid;
                        }
                        None => break,
                    }
                }
            }
        }
        // Drain only once: repeatedly shifting the rest of a binary chunk is quadratic.
        self.pending.drain(..consumed);
        out
    }

    fn finish(&mut self) -> String {
        let tail = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        tail
    }
}

/// One model call, including any retries on a replacement connection.
#[derive(Default)]
struct RetryState {
    attempts: u32,
    requests: u32,
    streams: u32,
    connections: u32,
    waited: Duration,
}

impl RetryState {
    fn next(&mut self, cfg: &TurnConfig, request: &CompletionRequest, error: &ProviderError) -> Option<Duration> {
        if !error.retryable {
            return None;
        }
        // An unreadable gateway body warrants one fresh request, not a full
        // outage retry loop. Permanent protocol errors never get this far.
        if error.kind == ProviderErrorKind::MalformedResponse && self.attempts != 0 {
            return None;
        }
        let mut policy = cfg.retry;
        let delay = if error.connection_failure
            && cfg.unbounded_connection_retries
            && !is_local_base_url(request.url.as_deref().unwrap_or(&request.base_url))
        {
            policy.max_attempts = u32::MAX;
            policy.base_delay = cfg.connection_retry_base_delay;
            policy.max_delay = Duration::from_secs(60);
            let delay = policy.delay(self.connections.min(4), None)?;
            self.connections = self.connections.saturating_add(1);
            delay
        } else if let Some((requests, streams)) = cfg.request_max_retries.zip(cfg.stream_max_retries) {
            let (limit, used) = match error.kind {
                ProviderErrorKind::Disconnected | ProviderErrorKind::Truncated => (streams, &mut self.streams),
                _ if request.style == ApiStyle::Anthropic && error.stream_event => (streams, &mut self.streams),
                _ => (requests, &mut self.requests),
            };
            policy.max_attempts = limit.saturating_add(1);
            let delay = policy.delay(*used, error.retry_after)?;
            *used += 1;
            delay
        } else {
            policy.delay(self.attempts, error.retry_after)?
        };
        self.waited = self.waited.saturating_add(delay);
        if cfg.retry_budget.is_some_and(|budget| self.waited > budget) {
            return None;
        }
        self.attempts = self.attempts.saturating_add(1);
        Some(delay)
    }
}

struct UiSink<'a> {
    emit: &'a mut dyn FnMut(AgentEvent),
    produced: bool,
    resettable: bool,
}

impl StreamSink for UiSink<'_> {
    fn can_reset(&self) -> bool {
        self.resettable
    }

    fn on_text(&mut self, delta: &str) {
        self.produced = true;
        (self.emit)(AgentEvent::TextDelta { text: delta.to_owned() });
    }

    fn on_reasoning(&mut self, delta: &str) {
        self.produced = true;
        (self.emit)(AgentEvent::ReasoningDelta { text: delta.to_owned() });
    }

    fn on_reasoning_summary(&mut self, delta: &str, phases: usize) {
        self.produced = true;
        (self.emit)(AgentEvent::ReasoningSummaryDelta {
            text: delta.to_owned(),
            phases,
        });
    }

    fn on_tool_call(&mut self, _id: &str, name: &str) {
        self.produced = true;
        (self.emit)(AgentEvent::ToolPreparing { name: name.to_owned() });
    }

    fn on_output_tokens(&mut self, tokens: u64) {
        (self.emit)(AgentEvent::OutputTokens { tokens });
    }

    fn on_partial_output(&mut self) {
        self.produced = true;
    }
}

struct ToolRun {
    result: String,
    exit_code: Option<i32>,
    killed: bool,
    cancelled: bool,
    sleep_end: Option<SleepEnd>,
    duration_s: f64,
    output_path: Option<String>,
}

/// What the context-full reduction pass did to the in-memory transcript.
enum ContextReduction {
    /// Nothing could be summarized or pruned.
    Unchanged,
    /// The reduced transcript was installed and saved.
    Reduced(transcript::ContextTrim),
    /// An external transcript edit arrived first; the trial reduction was discarded.
    DiscardedForEdit,
}

impl ToolRun {
    fn error(message: String) -> Self {
        Self {
            result: message,
            exit_code: None,
            killed: false,
            cancelled: false,
            sleep_end: None,
            duration_s: 0.0,
            output_path: None,
        }
    }

    /// A result from a non-shell (custom) tool.
    fn custom(result: String, duration_s: f64) -> Self {
        Self {
            result,
            exit_code: None,
            killed: false,
            cancelled: false,
            sleep_end: None,
            duration_s,
            output_path: None,
        }
    }
}

struct Runtime<'a> {
    cfg: TurnConfig,
    files: SessionFiles,
    doc: TranscriptDocument,
    saved_file: TranscriptFile,
    /// Editable prefix. Checkpointing an active batch never advances this boundary.
    saved_len: usize,
    /// An external edit has been adopted but the API has not accepted the transcript it sends yet.
    edited_pending: bool,
    /// Items added after the provisional edit (new messages with their attachments, steered or
    /// queued input, completed tool calls with their results) that a recovery must keep.
    edit_tail: Vec<Value>,
    /// The accepted prefix displaced by a provisional edit. While no edit is pending it is
    /// already the saved prefix of `doc`, so ordinary model calls retain no second document.
    accepted_items: Vec<Value>,
    /// Invalidate explicitly when replacing a pending tool result in place.
    saved_tail: Option<usize>,
    /// Whether `transcript.accepted.json` holds the same bytes as `saved_file.bytes`.
    accepted_current: bool,
    /// `(items, tokens)` for the document as a request last carried it, so the meter adds only
    /// what was appended since instead of rescaling the whole history on every model call.
    estimated: Option<(usize, transcript::TokenEstimate)>,
    last_bad_edit: Option<Vec<u8>>,
    state: RunState,
    /// A model always has a known context window before a turn starts.
    context_window: u32,
    started: Instant,
    emit: &'a mut dyn FnMut(AgentEvent),
    cancel: &'a CancelToken,
    steer: Option<&'a SteerQueue>,
    snapshots: Option<TurnSnapshot>,
    /// The first turn of a session prepares its checkpoint while the model is already being
    /// asked; the first shell command waits for it briefly. Later turns take it synchronously.
    first_turn_checkpoint: Option<BackgroundSnapshot>,
    /// Tools actually started in this turn. A text-only turn records an unchanged file boundary.
    tools_run: u32,
    /// Encoded refresh of the exact Anthropic prefix that last populated the prompt cache.
    last_cache_request: Option<(Arc<PreparedKeepalive>, Instant, u64)>,
    /// Uncached input tokens accumulated across this turn's model calls.
    turn_uncached: u64,
    /// Output tokens accumulated across this turn's model calls.
    turn_output: u64,
    /// One append handle for the whole turn, opened without write sharing. Readers still see the
    /// journal; no shell command or other process can alter it while the turn runs.
    journal_file: Option<barehand_core::journal::Journal>,
}

/// The recovery tail for a provisional edit lives in `.state/`, never in `transcript.json`,
/// so user-visible file edits and Rewind cannot accidentally carry or duplicate it.
fn edit_tail_path(files: &SessionFiles) -> PathBuf {
    files.state().join("transcript-edit.json")
}

/// Read the persisted recovery tail. `Some` (even an empty array) means an edit was pending when
/// the state was last written, so the sidecar's existence doubles as the durable pending flag.
fn load_edit_tail(path: &Path) -> std::io::Result<Option<Vec<Value>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Read the accepted sidecar at most once. The common equal case needs no JSON parse or
/// deep copy; a different sidecar proves an external edit even without a persisted tail.
/// Returns the displaced accepted prefix (when an edit is pending) and whether the accepted
/// sidecar already holds exactly `transcript` bytes.
fn recovery_prefix(
    files: &SessionFiles,
    transcript: &[u8],
    pending: bool,
    items: &[Value],
    mode: ProgressUpdates,
) -> (Option<Vec<Value>>, bool) {
    let accepted = std::fs::read(files.accepted_transcript()).ok();
    let accepted_matches = accepted.as_deref() == Some(transcript);
    if !pending && accepted.as_deref().is_none_or(|bytes| bytes == transcript) {
        return (None, accepted_matches);
    }
    (
        Some(
            accepted
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|text| transcript::parse_str(text).ok())
                .map_or_else(
                    || items.to_vec(),
                    |mut doc| {
                        // A rejected edit must not restore an old reminder. Keep the sidecar's
                        // own metadata and never promote the unverified working document.
                        if retire_notes(&mut doc.items, mode) && !accepted_matches {
                            let _ = transcript::save(&files.accepted_transcript(), &doc);
                        }
                        doc.items
                    },
                ),
        ),
        accepted_matches,
    )
}

/// The two sources used to reconstruct a transcript after a rejected edit. A rewind must
/// trim them before another turn can run, or a later rejection can resurrect removed input.
pub struct RewindRecovery {
    accepted: PathBuf,
    tail: PathBuf,
}

impl RewindRecovery {
    /// Resolve the sidecars without opening them.
    pub fn new(files: &SessionFiles) -> Self {
        Self {
            accepted: files.accepted_transcript(),
            tail: edit_tail_path(files),
        }
    }

    /// Targets the caller must guard against external edits until the histories commit.
    pub fn paths(&self) -> [&Path; 2] {
        [&self.accepted, &self.tail]
    }

    /// A saved context replaces, rather than truncates, a provisional edit. Do not
    /// append the abandoned tool/input tail if the next model call rejects it.
    pub fn stage_restored(&self, replacement: &[u8]) -> std::io::Result<Vec<PendingReplace<'_>>> {
        let mut writes = vec![PendingReplace::stage(&self.accepted, replacement)?];
        if self.tail.try_exists()? {
            writes.push(PendingReplace::stage(&self.tail, b"[]")?);
        }
        Ok(writes)
    }

    /// Prepare recovery from the same bytes as the main transcript. Never treat an
    /// unreadable pending tail as empty and silently discard provisional input.
    pub fn stage(
        &self,
        kept_users: usize,
        removed: &[Value],
        replacement: &[u8],
    ) -> std::io::Result<Vec<PendingReplace<'_>>> {
        let Some(mut tail) = load_edit_tail(&self.tail)? else {
            return Ok(vec![PendingReplace::stage(&self.accepted, replacement)?]);
        };
        for item in removed.iter().rev() {
            if tail.last() == Some(item) {
                tail.pop();
            }
        }
        let mut writes = vec![PendingReplace::stage(&self.tail, &serde_json::to_vec(&tail)?)?];
        // A pending edit stays provisional. Only cut its accepted prefix if the rewind
        // actually reached into it.
        if self.accepted.try_exists()? {
            let mut baseline = transcript::load(&self.accepted).map_err(std::io::Error::other)?;
            if let Some((cut, _)) = baseline
                .items
                .iter()
                .enumerate()
                .filter(|(_, item)| transcript::is_message(item, "user"))
                .nth(kept_users)
            {
                baseline.items.truncate(cut);
                writes.push(PendingReplace::stage(
                    &self.accepted,
                    transcript::encode(&baseline).as_bytes(),
                )?);
            }
        }
        Ok(writes)
    }
}

#[cfg(test)]
fn note_rewind_transcript(files: &SessionFiles, removed: &[Value]) {
    let kept = transcript::load(&files.transcript()).unwrap();
    let users = kept
        .items
        .iter()
        .filter(|item| transcript::is_message(item, "user"))
        .count();
    let recovery = RewindRecovery::new(files);
    for write in recovery
        .stage(users, removed, transcript::encode(&kept).as_bytes())
        .unwrap()
    {
        write.commit().unwrap();
    }
}

/// What the last save leaves on disk: the bytes written and the file they went into.
#[derive(Default)]
struct TranscriptFile {
    bytes: Vec<u8>,
    /// The stamp that proves the file still holds those bytes, when one was taken.
    stamp: Option<FileStamp>,
}

/// The identity, size and modification time of the transcript file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    volume: u64,
    file: u64,
    size: u64,
    modified_ticks: u128,
}

/// Volume and file index of the open history file. Unlike timestamps these distinguish a
/// journal or transcript that was atomically replaced while an older handle was live.
#[cfg(windows)]
#[allow(unsafe_code, reason = "Win32 file identity query on a borrowed, open handle")]
pub fn file_identity(file: &std::fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` owns a live handle for the duration of the call and `info` is writable storage.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.map_err(std::io::Error::from)?;
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[cfg(not(windows))]
pub fn file_identity(_file: &std::fs::File) -> std::io::Result<(u64, u64)> {
    Ok((0, 0))
}

/// The stamp of `path`, recorded from the very handle that was read. A replacement of the file
/// during the read therefore cannot be mistaken for the file that was actually read.
fn stamp_of(file: &std::fs::File, meta: &std::fs::Metadata, size: u64) -> Option<FileStamp> {
    let (volume, file_id) = file_identity(file).ok()?;
    let modified = meta.modified().ok()?;
    let modified = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(FileStamp {
        volume,
        file: file_id,
        size,
        modified_ticks: modified.as_nanos(),
    })
}

/// Read the transcript and its stamp through one handle.
pub(crate) fn read_with_stamp(path: &Path) -> std::io::Result<(Vec<u8>, Option<FileStamp>)> {
    let file = barehand_core::paths::open_reader(path)?;
    let mut bytes = Vec::new();
    (&file).read_to_end(&mut bytes)?;
    let meta = file.metadata().ok();
    let stamp = meta.as_ref().and_then(|meta| stamp_of(&file, meta, bytes.len() as u64));

    Ok((bytes, stamp))
}

pub(crate) fn file_stamp(file: &std::fs::File) -> Option<FileStamp> {
    let meta = file.metadata().ok()?;
    stamp_of(file, &meta, meta.len())
}

/// The stamp `path` has now, without reading it: one open, one query, one close.
pub fn current_stamp(path: &Path) -> Option<FileStamp> {
    let file = std::fs::File::open(path).ok()?;
    file_stamp(&file)
}

fn run_checkpoint(files: &SessionFiles) -> Option<session::RunCheckpoint> {
    let stamp = current_stamp(&files.journal())?;
    let outputs_modified = match std::fs::metadata(files.outputs()) {
        Ok(meta) => Some(meta.modified().ok()?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    Some(session::RunCheckpoint {
        journal_id: (stamp.volume, stamp.file),
        bytes: stamp.size,
        modified: stamp.modified_ticks,
        outputs_modified,
    })
}

/// A prompt-cache warming worker for the command that is running.
struct CacheKeepalive {
    cancel: CancelToken,
    usage: Arc<Mutex<Option<Usage>>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl CacheKeepalive {
    fn stop(&mut self) {
        self.cancel.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for CacheKeepalive {
    fn drop(&mut self) {
        self.stop();
    }
}

fn end_now(
    emit: &mut dyn FnMut(AgentEvent),
    status: TurnStatus,
    summary: impl Into<String>,
    model_calls: u32,
) -> TurnOutcome {
    let summary = summary.into();
    emit(AgentEvent::TurnEnd {
        status,
        summary: summary.clone(),
        final_text: String::new(),
    });
    TurnOutcome {
        status,
        summary,
        final_text: String::new(),
        model_calls,
    }
}

/// Do not round a model's instructions (e.g. 8192 and 8000 must not both say 8K).
/// Keep the conventional label only when it represents the exact token count.
fn prompt_window(tokens: u32) -> String {
    let unit = if tokens >= 1_000_000 { 10_000 } else { 1_000 };
    if tokens.is_multiple_of(unit) {
        barehand_core::models::format_context_window(Some(tokens))
    } else {
        tokens.to_string()
    }
}

pub(crate) fn run_turn(
    cfg: TurnConfig,
    start: Start,
    cancel: &CancelToken,
    steer: Option<&SteerQueue>,
    emit: &mut dyn FnMut(AgentEvent),
) -> TurnOutcome {
    // Early setup errors can return before a Runtime exists. Even these turns
    // must close their mailbox and acknowledge every accepted request.
    let requests = cfg.trim_requests.clone();
    let outcome = run_turn_inner(cfg, start, cancel, steer, emit);
    if let Some(receipt) = requests.as_ref().and_then(crate::TrimRequests::close_unserved) {
        emit(receipt);
    }
    outcome
}

fn run_turn_inner(
    mut cfg: TurnConfig,
    start: Start,
    cancel: &CancelToken,
    steer: Option<&SteerQueue>,
    emit: &mut dyn FnMut(AgentEvent),
) -> TurnOutcome {
    if let Start::NewUser { text, images } = &start
        && text.trim().is_empty()
        && images.is_empty()
        && cfg.new_user_audio.is_empty()
    {
        return end_now(emit, TurnStatus::Error, "the message is empty", 0);
    }
    let Some(context_window) = cfg.context_window.filter(|window| *window > 0) else {
        return end_now(
            emit,
            TurnStatus::Error,
            "this model has no context window; set one in Settings → Models.",
            0,
        );
    };
    cfg.token_estimation.prewarm();
    let transcript_path = &cfg.transcript_path;
    let parent = transcript_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let files = SessionFiles::new(parent);
    let (existing_bytes, stamp) = match read_with_stamp(transcript_path) {
        Ok((bytes, stamp)) => (Some(bytes), stamp),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(error) => {
            return end_now(
                emit,
                TurnStatus::Error,
                format!("{}: could not read the transcript: {error}", transcript_path.display()),
                0,
            );
        }
    };
    let existed = existing_bytes.is_some();
    let loaded = match &existing_bytes {
        Some(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => transcript::parse_str(text).map_err(|error| error.to_string()),
            Err(_) => Err("the transcript is not valid UTF-8".to_owned()),
        },
        None => Err("missing".to_owned()),
    };
    let new_user = matches!(start, Start::NewUser { .. });
    let mut doc = match loaded {
        Ok(doc) => doc,
        Err(error) => {
            if !existed && new_user {
                TranscriptDocument::new(Vec::new())
            } else if !existed {
                return end_now(
                    emit,
                    TurnStatus::Error,
                    format!("{}: the transcript file does not exist", transcript_path.display()),
                    0,
                );
            } else {
                return end_now(
                    emit,
                    TurnStatus::Error,
                    format!("{}: {error}", transcript_path.display()),
                    0,
                );
            }
        }
    };
    // Validate before creating any files. Claim the journal before changing
    // mutable session state, then check that validation is still current.
    let journal = match barehand_core::journal::Journal::open_protected(&files.journal()) {
        Ok(journal) => journal,
        Err(error) => {
            return end_now(
                emit,
                TurnStatus::Error,
                format!("Could not open the turn journal: {error}"),
                0,
            );
        }
    };
    let unchanged = match (stamp, &existing_bytes) {
        (Some(stamp), _) => current_stamp(transcript_path) == Some(stamp),
        (None, Some(bytes)) => std::fs::read(transcript_path).is_ok_and(|current| current == *bytes),
        (None, None) => matches!(transcript_path.try_exists(), Ok(false)),
    };
    if !unchanged {
        return end_now(
            emit,
            TurnStatus::Error,
            "The transcript changed while opening this turn. Try again.",
            0,
        );
    }
    // A menu can outlive its receipt. Check the durable tail under the same writer claim
    // as the turn, not just the GUI cache. Snapshot change lists can follow TurnEnd.
    if let Start::Retry { failed_at } = start {
        let mut current = false;
        if let Err(error) = barehand_core::journal::try_visit(&files, |event| match event {
            JournalEvent::Changes { .. } => {}
            JournalEvent::TurnEnd { status, ts, .. } => {
                current = ts == failed_at && matches!(status.as_str(), "error" | "refused" | "context_full");
            }
            _ => current = false,
        }) {
            return end_now(
                emit,
                TurnStatus::Error,
                format!("Could not verify the failed turn: {error}"),
                0,
            );
        }
        if !current || !doc.items.iter().any(|item| transcript::is_message(item, "user")) {
            return end_now(emit, TurnStatus::Error, "The failed turn is no longer current.", 0);
        }
    }
    let last_saved = existing_bytes.unwrap_or_else(|| transcript::encode(&doc).into_bytes());
    let persisted_tail = match load_edit_tail(&edit_tail_path(&files)) {
        Ok(tail) => tail,
        Err(error) => {
            return end_now(
                emit,
                TurnStatus::Error,
                format!(
                    "{}: could not read pending transcript edits: {error}. The transcript was not changed.",
                    edit_tail_path(&files).display()
                ),
                0,
            );
        }
    };
    let retired = retire_notes(&mut doc.items, cfg.progress_updates);
    let saved_len = doc.items.len();
    let (recovery, accepted_current) = recovery_prefix(
        &files,
        &last_saved,
        persisted_tail.is_some(),
        &doc.items,
        cfg.progress_updates,
    );
    let edited_pending = recovery.is_some();
    let mut saved_tail = persisted_tail.as_ref().map(Vec::len);
    let mut edit_tail = persisted_tail.unwrap_or_default();
    if retire_notes(&mut edit_tail, cfg.progress_updates) {
        saved_tail = None;
    }
    let accepted_items = recovery.unwrap_or_default();
    let context_size = prompt_window(context_window);
    let injected = transcript::sync_system_prompt(&mut doc.items, transcript_path, &context_size, cfg.input_type);
    let mut state = load_run_state(&files).unwrap_or_default();
    let provisional = state
        .provisional
        .take()
        .is_some_and(|digest| digest == barehand_core::digest::sha256(&last_saved));
    if edited_pending
        && !accepted_current
        && !provisional
        && let Err(error) = crate::history::Prefixes::edited(&files, &mut state, &accepted_items, Some(&doc.items))
    {
        return end_now(
            emit,
            TurnStatus::Error,
            format!("Could not apply the manual edit to rewind history: {error}"),
            0,
        );
    }
    // A missing or stale counter file must not overwrite earlier command output or repeat turn
    // numbers. Recover what the journal, outputs and meter notes prove; a state saved against the
    // journal's current end already includes every record that recovery could find.
    if !state
        .checkpoint
        .take()
        .is_some_and(|saved| Some(saved) == run_checkpoint(&files))
    {
        let recovered = recover_run_state(&files);
        state.turns = state.turns.max(recovered.model_calls);
        state.input_tokens = state.input_tokens.max(recovered.input_tokens);
        state.cached_tokens = state.cached_tokens.max(recovered.cached_tokens);
        state.output_tokens = state.output_tokens.max(recovered.output_tokens);
        state.turn_number = state.turn_number.max(recovered.turns);
    }
    state.turn_number = state.turn_number.max(transcript::last_meter_turn(&doc.items));
    // A delegate supplies its first user message in the input file. Never infer a fresh
    // start from missing counters alone: older sessions already have a wire prefix.
    if cfg.style == ApiStyle::Responses && state.turn_number == 0 && state.turns == 0 {
        let mut history = doc.items.iter().filter(|item| !transcript::is_message(item, "system"));
        state.responses_developer_prefix = match history.next() {
            None => true,
            Some(first) => !new_user && transcript::is_message(first, "user") && history.next().is_none(),
        };
    }
    state.turn_number = state.turn_number.saturating_add(1);
    let new_user_audio = std::mem::take(&mut cfg.new_user_audio);
    let mut runtime = Runtime {
        cfg,
        files,
        doc,
        saved_file: TranscriptFile {
            // The bytes this turn starts from: a file that still carries them was not edited.
            bytes: last_saved,
            stamp,
        },
        saved_len,
        edited_pending,
        edit_tail,
        accepted_items,
        saved_tail,
        accepted_current,
        estimated: None,
        last_bad_edit: None,
        state,
        context_window,
        started: Instant::now(),
        emit,
        cancel,
        steer,
        snapshots: None,
        first_turn_checkpoint: None,
        tools_run: 0,
        last_cache_request: None,
        turn_uncached: 0,
        turn_output: 0,
        journal_file: Some(journal),
    };

    // A new headless task is supplied in the file, not through append_input. Give it
    // the same journal/checkpoint association, without replaying history on resume.
    let existing_start = matches!(start, Start::Existing);
    let task = if existing_start
        && runtime.state.turn_number == 1
        && runtime.state.turns == 0
        && std::fs::metadata(runtime.files.journal()).is_ok_and(|meta| meta.len() == 0)
    {
        let mut history = runtime
            .doc
            .items
            .iter()
            .filter(|item| !transcript::is_message(item, "system"));
        history
            .next()
            .filter(|item| transcript::is_message(item, "user") && history.next().is_none())
            .map(transcript::text_of)
    } else {
        None
    };
    let snapshot_label = match &start {
        Start::NewUser { text, .. } => text.as_str(),
        Start::Existing => task.as_deref().unwrap_or("delegate"),
        Start::Retry { .. } => "Try again",
    };
    if let Err(summary) = runtime.open_snapshots(snapshot_label) {
        return runtime.finish_error(TurnStatus::Error, summary, 0);
    }

    if edited_pending && saved_tail.is_none() {
        let tokens_after = runtime.context_estimate().tokens();
        runtime.journal(JournalEvent::Edit {
            items_before: runtime.accepted_items.len(),
            items_after: runtime.doc.items.len(),
            tokens_before: runtime.cfg.token_estimation.items(&runtime.accepted_items).tokens(),
            tokens_after,
            ts: now_unix(),
        });
        runtime.persist_edit_tail();
    }
    let had_user = runtime
        .doc
        .items
        .iter()
        .any(|item| transcript::is_message(item, "user"));
    let mut changed = injected || retired || !existed;
    let mut pending_user = task.map(|text| (text, Vec::new(), Vec::new()));
    if let Start::NewUser { text, images } = start {
        let (image_names, audio_names) = runtime.append_input(&text, images, new_user_audio);
        pending_user = Some((text, image_names, audio_names));
        changed = true;
    }
    if let Some(context) = runtime.cfg.first_message_context.as_ref() {
        let first_turn = if existing_start { had_user } else { !had_user };
        if first_turn && transcript::first_user_needs_context(&runtime.doc.items) {
            let context = context();
            if transcript::prepend_first_user_context(&mut runtime.doc.items, &context) {
                runtime.forget_estimate();
                changed = true;
            }
        }
    }
    let mut user_ts = None;
    let outcome = if changed && let Err(error) = runtime.save() {
        // No input was committed and no tool ran. Do not leave a phantom turn for undo.
        if let Some(mut snapshot) = runtime.snapshots.take() {
            snapshot.discard();
        }
        runtime.finish_error(TurnStatus::Error, error, 0)
    } else {
        // The host can offer the original draft again if the transcript could not be saved.
        // In that case publishing a user row in the journal would duplicate it on retry.
        if let Some((text, images, audio)) = pending_user {
            let ts = now_unix();
            user_ts = Some(ts);
            runtime.state.rewind.push((ts, runtime.doc.items.len() - 1));
            runtime.journal(JournalEvent::User {
                text,
                images,
                audio,
                queued: false,
                ts,
            });
            (runtime.emit)(AgentEvent::InputAccepted);
        }
        runtime.run_loop()
    };
    runtime.service_trim(true);
    runtime.close_snapshots(outcome.status == TurnStatus::Replied, user_ts);
    // Windows finalizes the write timestamp when the writer closes. Only a
    // protected writer can attest to the counters for this journal.
    if runtime.journal_file.take().is_some() {
        runtime.state.checkpoint = run_checkpoint(&runtime.files);
    }
    if runtime.edited_pending {
        runtime.state.provisional = Some(barehand_core::digest::sha256(&runtime.saved_file.bytes));
    }
    runtime.save_state();
    outcome
}

impl Runtime<'_> {
    fn notice(&mut self, text: String) {
        (self.emit)(AgentEvent::Notice { text });
    }

    fn wait_for_retry(&mut self, retry: u32, delay: Duration, message: String) -> bool {
        let started_at = Instant::now();
        (self.emit)(AgentEvent::Retrying {
            started_at,
            retry,
            delay_ms: delay.as_millis().min(u128::from(u64::MAX)) as u64,
            message: message.clone(),
        });
        if self.cancel.wait_timeout(delay.saturating_sub(started_at.elapsed())) {
            return false;
        }
        self.journal(JournalEvent::Note {
            text: format!("Retry {retry}: {message}"),
            ts: now_unix(),
        });
        true
    }

    fn journal(&mut self, event: JournalEvent) {
        let result = match self.journal_file.as_mut() {
            Some(journal) => journal.append(&event),
            None => session::append_journal(&self.files, &event),
        };
        if let Err(error) = result {
            self.notice(format!("the journal could not be written: {error}"));
        }
    }

    // Count the immutable prefix while Git prepares undo. New input extends it;
    // edits invalidate it as usual. Never delay a small first turn for a worker.
    fn open_snapshots(&mut self, label: &str) -> Result<(), String> {
        let open = || crate::snapshots::open_snapshot(&self.files.dir, &self.cfg.cwd, label);
        let method = self.cfg.token_estimation;
        const PRECOUNT_BYTES: usize = 32 * 1024;
        let items = &self.doc.items;
        let snapshot =
            if self.saved_file.bytes.len() >= PRECOUNT_BYTES && method.encoding_bytes(items) >= PRECOUNT_BYTES {
                thread::scope(|scope| {
                    let count = thread::Builder::new().spawn_scoped(scope, || method.items(items));
                    let snapshot = open();
                    if let Ok(job) = count {
                        self.estimated = Some((items.len(), job.join().unwrap()));
                    }
                    snapshot
                })
            } else {
                open()
            };
        match snapshot {
            Ok(None) => {
                self.first_turn_checkpoint = Some(BackgroundSnapshot::start(&self.files.dir, &self.cfg.cwd, label));
            }
            Ok(Some(snapshot)) => self.snapshots = Some(snapshot),
            Err(error) => {
                return Err(format!(
                    "Could not prepare the file checkpoint for this turn, so it was not started (undo would be unavailable): {error}"
                ));
            }
        }
        Ok(())
    }

    /// Wait for the background first-turn checkpoint, up to `budget`. When it is ready it becomes
    /// this turn's snapshot; when it is not, the turn runs degraded and the late result is
    /// discarded. Returns whether a checkpoint is now attached.
    fn wait_first_turn_checkpoint(&mut self, budget: Duration) -> bool {
        let Some(pending) = self.first_turn_checkpoint.take() else {
            return self.snapshots.is_some();
        };
        match pending.wait(budget) {
            Ok(snapshot) => {
                self.snapshots = Some(snapshot);
                true
            }
            Err(error) => {
                let text = format!("Per-turn undo is unavailable: {error}");
                self.journal(JournalEvent::Note {
                    text: text.clone(),
                    ts: now_unix(),
                });
                self.notice(text);
                false
            }
        }
    }

    /// Close this turn's checkpoint. `replied` is whether the turn ended with a final answer: a
    /// first turn that replied is worth waiting for its background checkpoint (that closed
    /// checkpoint is what gives every following turn its undo guarantee); an interrupted or
    /// failed turn is not.
    fn close_snapshots(&mut self, replied: bool, user_ts: Option<f64>) {
        // Tests remove their temporary data as soon as the turn returns; a failed first turn
        // gives up its background checkpoint without waiting in production, so let the test
        // environment join that worker before teardown instead.
        #[cfg(test)]
        if !replied && let Some(pending) = self.first_turn_checkpoint.take() {
            assert!(
                pending.discard_and_wait(FIRST_TURN_CHECKPOINT_WAIT),
                "the background checkpoint worker did not finish before test teardown"
            );
        }
        if replied && self.snapshots.is_none() && self.first_turn_checkpoint.is_some() {
            self.wait_first_turn_checkpoint(FIRST_TURN_CHECKPOINT_WAIT);
        }
        let Some(mut snapshot) = self.snapshots.take() else {
            return;
        };
        snapshot.user_ts = user_ts;
        let outcome = if self.tools_run == 0 {
            snapshot.finish_unchanged().map(|()| None)
        } else {
            snapshot.finish().map(Some)
        };
        match outcome {
            Ok(Some(changes)) => self.journal(JournalEvent::Changes {
                files: changes.files,
                label: Some(changes.label),
            }),
            Ok(None) => {}
            Err(error) => self.notice(format!("Changes could not be recorded: {error}")),
        }
    }

    /// Place every message typed while the previous model call was running into the transcript.
    /// This is the next-step form of steering: the model sees the message on the call that starts
    /// after the check, not in the middle of a response that is already streaming.
    fn inject_steers(&mut self) -> Result<bool, String> {
        let Some(steer) = self.steer else {
            return Ok(false);
        };
        let messages = std::mem::take(&mut *steer.messages());
        let mut pending = Vec::with_capacity(messages.len());
        for message in messages {
            // What the model receives: the person's text, then the host's attachment blocks (file
            // contents, fallback paths for media the model cannot take natively). The journal and
            // `UserSteer` carry only the original text plus the attachment names.
            let attachments = message.attachments_text.trim_end();
            let combined;
            let model_text = if attachments.is_empty() {
                message.text.as_str()
            } else if message.text.is_empty() {
                attachments
            } else {
                combined = format!("{}\n\n{attachments}", message.text);
                &combined
            };
            let (image_names, audio_names) = self.append_input(model_text, message.images, message.audio);
            pending.push((message.id, message.text, image_names, audio_names, message.files));
        }
        if pending.is_empty() {
            return Ok(false);
        }
        // The GUI removes a queued message as soon as it receives UserSteer. A failed
        // save must therefore acknowledge none of the batch, just as for the initial draft.
        self.save()?;
        for (id, text, images, audio, files) in pending {
            self.journal(JournalEvent::Steer {
                text: text.clone(),
                images,
                audio,
                files,
                ts: now_unix(),
            });
            (self.emit)(AgentEvent::UserSteer { id, text });
        }
        Ok(true)
    }

    /// Move each data URI into its one transcript part. The journal needs only its filename.
    fn append_input(
        &mut self,
        text: &str,
        images: Vec<UserImage>,
        audio: Vec<crate::UserAudio>,
    ) -> (Vec<String>, Vec<String>) {
        let mut image_names = Vec::with_capacity(images.len());
        let mut audio_names = Vec::with_capacity(audio.len());
        let images = images.into_iter().map(|image| {
            if !image.file_name.is_empty() {
                image_names.push(image.file_name);
            }
            transcript::image_part(image.data_uri, &image.detail)
        });
        let audio = audio.into_iter().map(|clip| {
            if !clip.file_name.is_empty() {
                audio_names.push(clip.file_name);
            }
            transcript::audio_part(clip.data_uri, &clip.format, &clip.name, clip.path.as_deref())
        });
        self.append_turn_item(transcript::user_message_with_parts(text, images.chain(audio)));
        (image_names, audio_names)
    }

    /// Turn-owned items survive rejection of a simultaneous history edit.
    fn append_turn_item(&mut self, message: Value) -> usize {
        let index = self.doc.items.len();
        if self.edited_pending {
            self.edit_tail.push(message.clone());
        }
        self.doc.items.push(message);
        index
    }

    /// Even an empty array marks an edit as provisional. Keep the marker until
    /// both the working transcript and the accepted baseline are durable.
    fn persist_edit_tail(&mut self) {
        if self.saved_tail == self.edited_pending.then_some(self.edit_tail.len()) {
            return;
        }
        let path = edit_tail_path(&self.files);
        if self.edited_pending {
            let result = serde_json::to_vec(&self.edit_tail)
                .map_err(std::io::Error::other)
                .and_then(|bytes| barehand_core::paths::atomic_write(&path, &bytes));
            match result {
                Ok(()) => self.saved_tail = Some(self.edit_tail.len()),
                Err(error) => self.notice(format!(
                    "the pending transcript edit could not be saved to {}: {error}",
                    path.display()
                )),
            }
        } else if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            self.notice(format!(
                "the pending transcript edit marker could not be removed from {}: {error}",
                path.display()
            ));
        } else {
            self.saved_tail = None;
        }
    }

    fn save_accepted(&mut self) -> Result<(), String> {
        if !self.accepted_current {
            let to = self.files.accepted_transcript();
            barehand_core::paths::atomic_write(&to, &self.saved_file.bytes).map_err(|error| {
                format!(
                    "{}: the last accepted transcript could not be kept ({error})",
                    to.display()
                )
            })?;
            self.accepted_current = true;
            if let Err(error) = session::checkpoint_accepted(&self.files, &self.saved_file.bytes) {
                self.notice(format!("The restore copy of the transcript could not be kept: {error}"));
            }
        }
        Ok(())
    }

    /// A second edit can land while the provider is answering. Commit the bytes
    /// that were sent, never replace the live file with that older snapshot.
    fn accept_pending(&mut self) -> Result<(), String> {
        if self.edited_pending {
            self.save_accepted()?;
            self.edited_pending = false;
            self.accepted_items = Vec::new();
            self.edit_tail = Vec::new();
            self.persist_edit_tail();
        }
        Ok(())
    }

    fn write_live(&mut self) -> Result<(), String> {
        let path = &self.cfg.transcript_path;
        let encoded = transcript::encode(&self.doc).into_bytes();
        let same = self.saved_file.bytes == encoded;
        let write = !same
            || self
                .saved_file
                .stamp
                .is_none_or(|stamp| Some(stamp) != current_stamp(path));
        if write {
            // The file may change again after adoption (including during a
            // callback). Never publish a checkpoint over an unseen revision.
            let stamp = if self.saved_file.stamp.is_some() {
                crate::history::replace_revision(path, self.saved_file.stamp, &encoded)
                    .map_err(|error| format!("{}: the transcript could not be saved: {error}", path.display()))?
            } else {
                barehand_core::paths::atomic_write(path, &encoded)
                    .map_err(|error| format!("{}: the transcript could not be saved: {error}", path.display()))?;
                current_stamp(path)
            };
            self.accepted_current &= same;
            self.saved_file = TranscriptFile { bytes: encoded, stamp };
            self.last_bad_edit = None;
        }
        Ok(())
    }

    fn save(&mut self) -> Result<(), String> {
        self.write_live()?;
        self.record_saved();
        Ok(())
    }

    fn record_saved(&mut self) {
        self.saved_len = self.doc.items.len();
        if !self.edited_pending
            && let Err(error) = self.save_accepted()
        {
            self.notice(error);
        } else {
            // This also retires the recovery file, but only after the accepted copy is durable.
            self.persist_edit_tail();
        }
    }

    fn save_state(&mut self) {
        if let Err(error) = save_run_state(&self.files, &self.state) {
            self.notice(format!("the run state could not be saved: {error}"));
        }
    }

    // The provider borrows the whole context and the tool executor holds indices
    // into it. Only service trims between batches, or once the loop has unwound.
    fn service_trim(&mut self, closing: bool) {
        let Some(requests) = self.cfg.trim_requests.as_ref() else {
            return;
        };
        if !requests.begin_trim(closing) {
            return;
        }
        let requests = requests.clone();
        // Cancellation can bypass the post-provider adoption point. Use the same
        // boundary as an ordinary between-batches trim, but never merge an
        // unsaved tail here or treat a failed checkpoint as authoritative.
        if closing && self.saved_len == self.doc.items.len() {
            self.adopt_edits();
        }
        let result = self.manual_trim();
        requests.finish_trim(closing);
        (self.emit)(AgentEvent::ContextTrimmed(result));
    }

    fn remember_prefix(&mut self, manual: Option<&[Value]>) {
        if let Err(e) = crate::history::Prefixes::edited(&self.files, &mut self.state, &self.doc.items, manual) {
            self.notice(format!("Could not save the rewind context: {e}"));
        }
    }

    fn manual_trim(&mut self) -> Result<bool, String> {
        // A failed save can leave an unsaved tail, which must not be committed
        // incidentally by a user action on the context viewer.
        if self.saved_len != self.doc.items.len() {
            return Err("The current turn has unsaved changes.".into());
        }
        let mut reduced = self.doc.items.clone();
        if transcript::trim_context(&mut reduced).is_none() {
            return Ok(false);
        }
        self.commit_reduction(reduced, true)?;
        Ok(true)
    }

    // Publish in memory only after a guarded, durable replace. A manual edit is
    // provisional until the next successful model call, just like an idle trim.
    fn commit_reduction(&mut self, items: Vec<Value>, manual: bool) -> Result<(), String> {
        let doc = transcript::TranscriptDocument {
            items,
            extra: self.doc.extra.clone(),
            bare: self.doc.bare,
        };
        let bytes = transcript::encode(&doc).into_bytes();
        let stamp = crate::history::replace_revision(&self.cfg.transcript_path, self.saved_file.stamp, &bytes)?;
        self.remember_prefix(manual.then_some(doc.items.as_slice()));
        if manual && !self.edited_pending {
            self.accepted_items = std::mem::take(&mut self.doc.items);
            self.edited_pending = true;
        }
        self.doc = doc;
        self.forget_estimate();
        self.accepted_current = false;
        self.last_bad_edit = None;
        self.saved_file = TranscriptFile { bytes, stamp };
        self.record_saved();
        Ok(())
    }

    /// Try the context-full fallback on a copy of the transcript. An external edit that landed
    /// while the reduction was prepared wins: the trial is discarded rather than merged over it,
    /// and the caller re-evaluates the adopted transcript. The journal is never rewritten.
    fn reduce_context(&mut self) -> Result<ContextReduction, String> {
        let mut summarized = self.doc.items.clone();
        let Some(trim) = transcript::trim_context(&mut summarized) else {
            return Ok(ContextReduction::Unchanged);
        };
        if self.adopt_edits() {
            self.forget_estimate();
            return Ok(ContextReduction::DiscardedForEdit);
        }
        self.commit_reduction(summarized, false)?;
        Ok(ContextReduction::Reduced(trim))
    }

    /// Check identity as well as size and modification time: an editor can replace a transcript
    /// with a same-length document in one clock tick.
    fn adopt_edits(&mut self) -> bool {
        self.adopt_edits_during(&[], 0)
    }

    fn adopt_edits_during(&mut self, calls: &[ToolCall], result_start: usize) -> bool {
        let path = &self.cfg.transcript_path;
        let current = current_stamp(path);
        if self.saved_file.stamp.is_some_and(|stamp| Some(stamp) == current) {
            return false;
        }
        let Ok((bytes, stamp)) = read_with_stamp(path) else {
            // Gone or unreadable: nothing to adopt. The next save reports what it cannot do.
            return false;
        };
        if bytes == self.saved_file.bytes {
            self.last_bad_edit = None;
            self.saved_file.stamp = stamp;
            return false;
        }
        if self.last_bad_edit.as_deref() == Some(bytes.as_slice()) {
            return false;
        }
        let parsed = std::str::from_utf8(&bytes)
            .map_err(|_| CoreError::invalid("the transcript is not valid UTF-8"))
            .and_then(transcript::parse_str);
        match parsed {
            Ok(mut doc) => {
                let retired = retire_notes(&mut doc.items, self.cfg.progress_updates);
                let items_before = self.doc.items.len();
                let items_after = doc.items.len();
                let bytes_before = self.saved_file.bytes.len();
                let tokens_before = self.context_estimate().tokens();
                let before = self.saved_len.min(self.doc.items.len());
                self.remember_prefix(None);
                let mut tail = self.doc.items.split_off(before);
                // An editor can start from the live checkpoint or from an older snapshot.
                // The batch belongs to this turn in both cases, exactly once. Anything
                // appended beyond it (including images) remains part of the edit.
                let after = if calls.is_empty() {
                    Vec::new()
                } else {
                    tail.truncate(result_start + calls.len());
                    take_batch_suffix(&mut doc.items, calls, &tail[..result_start])
                };
                if !self.edited_pending {
                    self.accepted_items = std::mem::take(&mut self.doc.items);
                    self.edit_tail.clear();
                }
                // A meter note may follow already tracked items. Merge the overlapping
                // prefix only on an actual external edit, never on the per-tool hot path.
                let overlap = (0..=tail.len().min(self.edit_tail.len()))
                    .rev()
                    .find(|&n| self.edit_tail.ends_with(&tail[..n]))
                    .unwrap_or(0);
                self.edit_tail.extend_from_slice(&tail[overlap..]);
                let saved_after = doc.items.len();
                let edited_estimate = self.cfg.token_estimation.items(&doc.items);
                doc.items.extend(tail);
                doc.items.extend(after);
                self.doc = doc;
                self.estimated = Some((saved_after, edited_estimate));
                self.saved_file = TranscriptFile { bytes, stamp };
                self.saved_len = saved_after;
                self.accepted_current = false;
                // Within a batch the next checkpoint publishes the cleaned document.
                // Between batches the provider can accept it before another save.
                if retired
                    && calls.is_empty()
                    && let Err(error) = self.write_live()
                {
                    self.notice(error);
                }
                if !self.edited_pending {
                    self.saved_tail = None;
                }
                self.edited_pending = true;
                self.persist_edit_tail();
                self.last_bad_edit = None;
                self.journal(JournalEvent::Edit {
                    items_before,
                    items_after,
                    tokens_before,
                    tokens_after: edited_estimate.tokens(),
                    ts: now_unix(),
                });
                self.notice(format!(
                    "loaded the edited transcript ({items_before} -> {items_after} items, {bytes_before} -> {} bytes)",
                    self.saved_file.bytes.len()
                ));
                true
            }
            Err(error) => {
                self.last_bad_edit = Some(bytes);
                self.notice(format!(
                    "the edited transcript could not be loaded; the previous context is kept ({error})"
                ));
                false
            }
        }
    }

    /// Apply a model/connection switch queued by the host. It is checked immediately before each
    /// model call, so the call already in flight keeps its model and the next one uses the new one.
    fn apply_model_updates(&mut self) {
        let Some(slot) = &self.cfg.model_updates else {
            return;
        };
        let pending = slot.lock().ok().and_then(|mut pending| pending.take());
        let Some(update) = pending else {
            return;
        };
        if update.context_window == 0 {
            return;
        }
        self.cfg.setup = update.setup;
        self.cfg.service_id = update.service_id;
        self.cfg.style = update.style;
        self.cfg.supports_websockets = update.supports_websockets;
        self.cfg.base_url = update.base_url;
        self.cfg.api_key = update.api_key;
        self.cfg.model = update.model;
        self.cfg.context_window = Some(update.context_window);
        self.cfg.max_output_tokens = update.max_output_tokens;
        self.cfg.input_type = update.input_type;
        self.cfg.effort = update.effort;
        self.cfg.tools = update.tools;
        self.cfg.extra_body = update.extra_body;
        self.cfg.extra_headers = update.extra_headers;
        self.cfg.url = update.url;
        self.cfg.cache_keepalive_s = update.cache_keepalive_s;
        self.cfg.cache_keepalive_max = update.cache_keepalive_max;
        self.context_window = update.context_window;
        self.last_cache_request = None;
        if let Some(notice) = update.notice {
            self.journal(JournalEvent::Note {
                text: notice.clone(),
                ts: now_unix(),
            });
            self.notice(notice);
        }
    }

    fn request(&mut self) -> CompletionRequest {
        let mut request = CompletionRequest::new(
            self.cfg.style,
            self.cfg.base_url.clone(),
            self.cfg.model.clone(),
            std::mem::take(&mut self.doc.items),
        );
        request.service_id = self.cfg.service_id.clone();
        request.api_key = self.cfg.api_key.clone();
        request.url = self.cfg.url.clone();
        request.extra_headers = std::mem::take(&mut self.cfg.extra_headers);
        request.tools = std::mem::take(&mut self.cfg.tools);
        // The transcript is never filtered: everything stays in the editable history. The wire
        // adapter drops image/audio parts a model cannot take based on this input type, so
        // switching back to a multimodal model restores them in the same context.
        request.input_type = self.cfg.input_type;
        request.effort = self.cfg.effort.clone();
        request.extra_body = std::mem::take(&mut self.cfg.extra_body);
        request.max_output_tokens = self.cfg.max_output_tokens;
        request.include_usage = true;
        request.parallel_tool_calls = true;
        request.prompt_cache_key = self.cfg.prompt_cache_key.clone();
        // A connection can explicitly supply its own top-level instructions. Keep that
        // override authoritative rather than adding a second set of instructions.
        request.responses_developer_prefix = self.cfg.style == ApiStyle::Responses
            && self.state.responses_developer_prefix
            && !request.extra_body.iter().any(|(key, _)| key.trim() == "instructions");
        request.timeouts = self.cfg.timeouts;
        request
    }

    fn restore_request(&mut self, request: CompletionRequest) {
        self.doc.items = request.items;
        self.cfg.tools = request.tools;
        self.cfg.extra_headers = request.extra_headers;
        self.cfg.extra_body = request.extra_body;
    }

    fn record_usage(&mut self, usage: &Usage) {
        self.state.turns = self.state.turns.saturating_add(1);
        self.accumulate_usage(usage);
        self.journal(JournalEvent::Step {
            model: Some(self.cfg.model.clone()),
            input_tokens: Some(usage.input_tokens),
            cached_tokens: Some(usage.cached_tokens),
            output_tokens: Some(usage.output_tokens),
            decode_s: usage.decode_time.as_secs_f64(),
        });
        (self.emit)(AgentEvent::Step {
            model_call: self.state.turns,
            usage: *usage,
            cumulative_input: self.state.input_tokens,
            cumulative_cached: self.state.cached_tokens,
            cumulative_output: self.state.output_tokens,
        });
    }

    fn accumulate_usage(&mut self, usage: &Usage) {
        self.state.input_tokens = self.state.input_tokens.saturating_add(usage.input_tokens);
        self.state.cached_tokens = self.state.cached_tokens.saturating_add(usage.cached_tokens);
        self.state.output_tokens = self.state.output_tokens.saturating_add(usage.output_tokens);
        self.turn_uncached = self
            .turn_uncached
            .saturating_add(usage.input_tokens.saturating_sub(usage.cached_tokens));
        self.turn_output = self.turn_output.saturating_add(usage.output_tokens);
    }

    fn cache_keepalive_limit(&self) -> u32 {
        self.cfg.cache_keepalive_max.unwrap_or(12)
    }

    /// Start warming the cache while a command runs. The snapshot is the exact request that last
    /// populated it; `max_tokens: 0` changes only the reply budget, not the cached prefix.
    fn begin_cache_keepalive(&self) -> Option<CacheKeepalive> {
        let interval = self.cfg.cache_keepalive_s;
        if interval == 0 || self.cfg.style != ApiStyle::Anthropic {
            return None;
        }
        let (request, started, cached_tokens) = self.last_cache_request.as_ref()?;
        // A prompt below Anthropic's cacheable minimum has nothing to keep warm.
        if *cached_tokens < 1_024 {
            return None;
        }
        let limit = self.cache_keepalive_limit();
        if limit == 0 {
            return None;
        }
        let keepalive_request = Arc::clone(request);
        let transport = Arc::clone(&self.cfg.transport);
        // This worker owns its cancellation token. Finishing a tool cancels an in-flight refresh
        // without cancelling the turn; joining it releases its potentially huge request promptly.
        let cancel = self.cancel.child_token();
        let worker_cancel = cancel.clone();
        let interval = Duration::from_secs(interval);
        let mut due = started.checked_add(interval)?;
        // Aggregate in constant space even when a configured command refreshes thousands of times.
        let usage = Arc::new(Mutex::new(None::<Usage>));
        let worker_usage = Arc::clone(&usage);
        let spawn = thread::Builder::new()
            .name("barehand-cache-keepalive".into())
            .spawn(move || {
                let mut sent = 0u32;
                let mut failures = 0u32;
                let mut misses = 0u32;
                loop {
                    if worker_cancel.is_cancelled() || sent >= limit {
                        break;
                    }
                    let wait = due.saturating_duration_since(Instant::now());
                    if worker_cancel.wait_timeout(wait) {
                        break;
                    }
                    match keepalive_request.send(transport.as_ref(), &worker_cancel) {
                        Ok(usage) => {
                            let mut total = worker_usage.lock().unwrap_or_else(|e| e.into_inner());
                            let total = total.get_or_insert_with(Usage::default);
                            total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
                            total.cached_tokens = total.cached_tokens.saturating_add(usage.cached_tokens);
                            total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
                            total.reasoning_tokens = total.reasoning_tokens.saturating_add(usage.reasoning_tokens);
                            sent = sent.saturating_add(1);
                            failures = 0;
                            if usage.cached_tokens < usage.input_tokens.div_ceil(2) {
                                misses = misses.saturating_add(1);
                                if misses >= 2 {
                                    break;
                                }
                            } else {
                                misses = 0;
                            }
                            let Some(next) = Instant::now().checked_add(interval) else {
                                break;
                            };
                            due = next;
                        }
                        Err(error) => {
                            failures = failures.saturating_add(1);
                            if !error.is_retryable() || failures >= 2 {
                                break;
                            }
                            due = Instant::now() + Duration::from_secs(15);
                        }
                    }
                }
            });
        Some(CacheKeepalive {
            cancel,
            usage,
            worker: Some(spawn.ok()?),
        })
    }

    fn finish_cache_keepalive(&mut self, keepalive: Option<CacheKeepalive>) {
        let Some(mut keepalive) = keepalive else {
            return;
        };
        keepalive.stop();
        let usage = keepalive.usage.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(usage) = usage {
            self.accumulate_usage(&usage);
            if let Some((_, started, _)) = self.last_cache_request.as_mut() {
                *started = Instant::now();
            }
            self.save_state();
        }
    }

    /// Extend only a known unchanged prefix. Keep unrounded charges across calls:
    /// rounding each tool batch separately would gradually overcount the context.
    fn context_estimate(&mut self) -> transcript::TokenEstimate {
        let length = self.doc.items.len();
        let (seen, prefix) = self.estimated.filter(|(seen, _)| *seen <= length).unwrap_or_default();
        let estimate = prefix + self.cfg.token_estimation.items(&self.doc.items[seen..]);
        self.estimated = Some((length, estimate));
        estimate
    }

    fn forget_estimate(&mut self) {
        self.estimated = None;
    }

    fn meter_context(&mut self, context_after: u64) -> transcript::TokenEstimate {
        let estimate = self.context_estimate();
        if self.cfg.service_id == "copilot" {
            // The direct Copilot provider imports the whole transcript on every call; the local
            // estimate is the prompt it will actually send, rather than the SDK's summarized view.
            estimate
        } else {
            transcript::TokenEstimate::whole(context_after).max(estimate)
        }
    }

    fn meter(&self, kind: MeterKind, context: transcript::TokenEstimate, uncached: u64) -> Value {
        transcript::developer_note(&transcript::meter_note(
            kind,
            context.tokens(),
            self.context_window,
            uncached,
            self.turn_output,
            self.started.elapsed().as_secs_f64(),
        ))
    }

    fn append_meter(&mut self, usage: &Usage) {
        let context = self.meter_context(usage.context_after());
        let note = self.meter(MeterKind::Turn(self.state.turn_number), context, self.turn_uncached);
        self.doc.items.push(note);
    }

    // Optional progress must never push an otherwise valid request over the context limit.
    fn reminder(&mut self, context_after: u64, last_uncached: u64) -> Option<Value> {
        let context = self.meter_context(context_after);
        let note = self.meter(
            MeterKind::Reminder,
            context,
            self.turn_uncached.saturating_sub(last_uncached),
        );
        ((context + self.cfg.token_estimation.item(&note)).tokens() <= u64::from(self.context_window)).then_some(note)
    }

    fn finish_error(&mut self, status: TurnStatus, summary: String, model_calls: u32) -> TurnOutcome {
        self.journal(JournalEvent::TurnEnd {
            status: status.as_str().into(),
            summary: summary.clone(),
            ts: now_unix(),
        });
        (self.emit)(AgentEvent::TurnEnd {
            status,
            summary: summary.clone(),
            final_text: String::new(),
        });
        TurnOutcome {
            status,
            summary,
            final_text: String::new(),
            model_calls,
        }
    }

    fn finish_interrupted(&mut self, model_calls: u32) -> TurnOutcome {
        let summary = "interrupted by the user".to_owned();
        self.journal(JournalEvent::Interrupt { ts: now_unix() });
        self.journal(JournalEvent::TurnEnd {
            status: TurnStatus::Interrupted.as_str().into(),
            summary: summary.clone(),
            ts: now_unix(),
        });
        (self.emit)(AgentEvent::TurnEnd {
            status: TurnStatus::Interrupted,
            summary: summary.clone(),
            final_text: String::new(),
        });
        TurnOutcome {
            status: TurnStatus::Interrupted,
            summary,
            final_text: String::new(),
            model_calls,
        }
    }

    fn finish_refused(&mut self, summary: String, model_calls: u32) -> TurnOutcome {
        self.finish_error(TurnStatus::Refused, summary, model_calls)
    }

    fn run_loop(&mut self) -> TurnOutcome {
        let start_turns = self.state.turns;
        let mut progress = ProgressWatch::default();
        let mut pending_reminder = None;
        // Visible text resets the silence clock, not the usage interval.
        let mut last_uncached = 0;
        self.turn_uncached = 0;
        self.turn_output = 0;
        let mut empty_replies: u32 = 0;
        let mut websocket = barehand_provider::ResponsesTurn::default();
        loop {
            if self.cancel.is_cancelled() {
                return self.finish_interrupted(self.state.turns - start_turns);
            }
            self.adopt_edits();
            if let Err(error) = self.inject_steers() {
                return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
            }
            self.service_trim(false);
            self.apply_model_updates();
            // The prompt names the window and the model's input tier, so a model switch queued
            // for this call, an edit that removed it, or an edit that rewrote it all converge on
            // the one prompt this call needs. A duplicate system entry is never allowed.
            let context_size = prompt_window(self.context_window);
            {
                let prompt_changed = transcript::sync_system_prompt(
                    &mut self.doc.items,
                    &self.cfg.transcript_path,
                    &context_size,
                    self.cfg.input_type,
                );
                if prompt_changed {
                    self.forget_estimate();
                    if let Err(error) = self.save() {
                        return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
                    }
                }
            }
            let mut estimate = self.context_estimate().tokens();
            if estimate > u64::from(self.context_window) {
                match self.reduce_context() {
                    Err(error) => {
                        return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
                    }
                    Ok(ContextReduction::DiscardedForEdit) => continue,
                    Ok(ContextReduction::Reduced(trim)) => {
                        estimate = self.context_estimate().tokens();
                        if estimate <= u64::from(self.context_window) {
                            let message = match trim {
                                transcript::ContextTrim::Both => {
                                    "The context window was full; older tool calls were summarized and older meter notes were pruned."
                                }
                                transcript::ContextTrim::Tools => {
                                    "The context window was full; older tool calls were summarized."
                                }
                                transcript::ContextTrim::Meters => {
                                    "The context window was full; older meter notes were pruned."
                                }
                            };
                            self.notice(message.into());
                        }
                    }
                    Ok(ContextReduction::Unchanged) => {}
                }
                if estimate > u64::from(self.context_window) {
                    let label = prompt_window(self.context_window);
                    return self.finish_error(
                        TurnStatus::ContextFull,
                        format!(
                            "The transcript is estimated at {estimate} tokens, beyond this model's {label} context window. Nothing was sent; edit the transcript to continue."
                        ),
                        self.state.turns - start_turns,
                    );
                }
            }
            // Authentication may involve the network. Run it after durable input
            // and context validation, outside the update mutex and retry loop.
            if let Some(setup) = self.cfg.setup.take() {
                let result = setup(&mut self.cfg, self.cancel);
                if self.cancel.is_cancelled() {
                    return self.finish_interrupted(self.state.turns - start_turns);
                }
                if let Err(error) = result {
                    return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
                }
            }
            // The previous cache prefix is no longer useful once another model call starts.
            self.last_cache_request = None;
            let mut reminder = pending_reminder
                .take()
                .and_then(|context| self.reminder(context, last_uncached));
            let mut request = self.request();
            let use_socket = self.cfg.supports_websockets && request.style == ApiStyle::Responses;
            // Retry with the full instruction, but commit only the meter with the reply.
            let cancel = self.cancel;
            let mut prepare = |request: &mut CompletionRequest| {
                let Some(note) = reminder.take() else {
                    return PreparedCompletion::for_turn(request, cancel, use_socket);
                };
                request.items.push(note);
                let result = PreparedCompletion::for_turn(request, cancel, use_socket);
                reminder = request.items.pop();
                result
            };
            let mut prepared = match prepare(&mut request) {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.restore_request(request);
                    return if self.cancel.is_cancelled() {
                        self.finish_interrupted(self.state.turns - start_turns)
                    } else {
                        self.finish_provider_error(error, self.state.turns - start_turns)
                    };
                }
            };
            let cache_started = Instant::now();
            let planned_call = self.state.turns.saturating_add(1);
            (self.emit)(AgentEvent::TurnStarted {
                model_call: planned_call,
                journal_bytes: self.journal_file.as_ref().and_then(|file| file.byte_len()),
            });
            let mut retries = RetryState::default();
            let mut produced_output = false;
            let started_with_prefix = request.responses_developer_prefix;
            let completion = loop {
                if self.cancel.is_cancelled() {
                    break Err(None);
                }
                let mut sink = UiSink {
                    emit: &mut *self.emit,
                    produced: false,
                    resettable: self.cfg.resettable_stream,
                };
                let result = prepared.complete_in_turn(
                    self.cfg.transport.as_ref(),
                    self.cancel,
                    &mut sink,
                    Some(&mut websocket),
                );
                produced_output = sink.produced;
                match result {
                    Ok(completion) => {
                        // A transient stall alone does not prove incompatibility. Remember
                        // the alternative only if it worked or the prefix was rejected.
                        if started_with_prefix && !request.responses_developer_prefix {
                            self.state.responses_developer_prefix = false;
                        }
                        break Ok(completion);
                    }
                    Err(error) => {
                        if self.cancel.is_cancelled() || error.kind == ProviderErrorKind::Cancelled {
                            break Err(None);
                        }
                        if !produced_output
                            && error.kind == ProviderErrorKind::DeadlineExceeded
                            && prepared.renew_after_rejection(&mut request)
                        {
                            (self.emit)(AgentEvent::Retrying {
                                started_at: Instant::now(),
                                retry: 1,
                                delay_ms: 0,
                                message: "Renewing the Persistent reasoning deadline".into(),
                            });
                            prepared = match prepare(&mut request) {
                                Ok(next) => next,
                                Err(error) => break Err(Some(error)),
                            };
                            continue;
                        }
                        // A gateway can accept the HTTP request yet never start the answer.
                        // Probe the other layout once, before output, not on generic HTTP errors.
                        let rejected = error.rejects_developer_prefix();
                        if request.responses_developer_prefix
                            && !produced_output
                            && (rejected || (error.kind == ProviderErrorKind::Truncated && error.retryable))
                        {
                            if rejected {
                                self.state.responses_developer_prefix = false;
                            }
                            request.responses_developer_prefix = false;
                            (self.emit)(AgentEvent::Retrying {
                                started_at: Instant::now(),
                                retry: 1,
                                delay_ms: 0,
                                message: "Responses: switching to top-level instructions".into(),
                            });
                            prepared = match prepare(&mut request) {
                                Ok(legacy) => legacy,
                                Err(error) => break Err(Some(error)),
                            };
                            continue;
                        }
                        let Some(delay) = retries.next(&self.cfg, &request, &error) else {
                            break Err(Some(error));
                        };
                        if !self.wait_for_retry(retries.attempts, delay, error.to_string()) {
                            break Err(None);
                        }
                    }
                }
            };
            drop(prepared); // Release wire bytes before restoring/editing history or running tools.
            let keep_cache = completion.as_ref().is_ok_and(|completion| {
                self.cfg.style == ApiStyle::Anthropic
                    && self.cfg.cache_keepalive_s > 0
                    && self.cache_keepalive_limit() > 0
                    && completion.usage.input_tokens >= 1_024
                    && completion.finish == FinishReason::ToolCalls
                    && !completion.tool_calls.is_empty()
            });
            let cache_request = if keep_cache {
                request.timeouts.idle_ms = request.timeouts.idle_ms.min(30_000);
                request.timeouts.send_ms = request.timeouts.send_ms.min(30_000);
                request.timeouts.connect_ms = request.timeouts.connect_ms.min(30_000);
                request.timeouts.resolve_ms = request.timeouts.resolve_ms.min(30_000);
                match PreparedKeepalive::new(&request, self.cancel) {
                    Ok(request) => Some(Arc::new(request)),
                    Err(error) => {
                        self.notice(format!("Prompt-cache keep-alive is unavailable: {error}"));
                        None
                    }
                }
            } else {
                None
            };
            self.restore_request(request);
            let completion = match completion {
                Ok(completion) => {
                    if let Err(error) = self.accept_pending() {
                        return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
                    }
                    completion
                }
                Err(Some(error)) => {
                    // An external edit sent to the API and rejected (an invalid tool call or a
                    // malformed message in it) restores the last accepted transcript, keeping
                    // what was added since: new messages with their attachments, shared context
                    // and completed tool calls with their results. Context-full is left to the
                    // normal handling; only a genuine transcript rejection triggers recovery.
                    if !produced_output
                        && self.edited_pending
                        && is_transcript_edit_rejection(&error)
                        && self.restore_rejected_edit(&error)
                    {
                        continue;
                    }
                    return self.finish_provider_error(error, self.state.turns - start_turns);
                }
                Err(None) => return self.finish_interrupted(self.state.turns - start_turns),
            };
            if self.cancel.is_cancelled() {
                return self.finish_interrupted(self.state.turns - start_turns);
            }
            self.adopt_edits();

            // Only advance on an accepted request, before charging its reply to the next interval.
            if reminder.is_some() {
                last_uncached = self.turn_uncached;
            }
            self.record_usage(&completion.usage);
            if completion.finish == FinishReason::ContextFull {
                return self.finish_context_full(self.state.turns - start_turns);
            }
            if completion.finish == FinishReason::ContentFilter {
                return self.finish_refused(
                    "The provider's safety classifier stopped this response; nothing from it was kept.".into(),
                    self.state.turns - start_turns,
                );
            }
            if completion.finish == FinishReason::ToolCalls && completion.tool_calls.is_empty() {
                return self.finish_error(
                    TurnStatus::Error,
                    "the provider reported tool calls but returned none".into(),
                    self.state.turns - start_turns,
                );
            }
            // A syntactically valid prefix does not prove that the provider
            // finished the batch. Never run tools from a token-limited reply.
            if completion.finish == FinishReason::Length && !completion.tool_calls.is_empty() {
                return self.finish_error(
                    TurnStatus::Error,
                    "the model hit the output-token limit during tool calls; no tools were run".into(),
                    self.state.turns - start_turns,
                );
            }
            if completion.tool_calls.len() > 1 {
                let mut ids = std::collections::HashSet::with_capacity(completion.tool_calls.len());
                if completion.tool_calls.iter().any(|call| !ids.insert(call.id.as_str())) {
                    return self.finish_error(
                        TurnStatus::Error,
                        "the provider returned duplicate tool call ids; no tools were run".into(),
                        self.state.turns - start_turns,
                    );
                }
            }
            // An `incomplete` terminal other than a token limit or safety stop ends the turn
            // here: it is a real failure with a named reason, never a silent retry loop and never
            // a half-reply treated as the final answer.
            if let FinishReason::Other(reason) = &completion.finish {
                if reason == "reasoning_deadline_exceeded" {
                    return self.finish_error(
                        TurnStatus::Error,
                        "The Persistent reasoning deadline expired.".into(),
                        self.state.turns - start_turns,
                    );
                }
                return self.finish_error(
                    TurnStatus::Error,
                    format!("the provider ended the response as incomplete ({reason}); no final answer was received"),
                    self.state.turns - start_turns,
                );
            }

            let has_reasoning = !completion.reasoning.is_empty() || !completion.reasoning_summary.is_empty();
            for (text, summary) in [(completion.reasoning, false), (completion.reasoning_summary, true)] {
                if !text.trim().is_empty() {
                    self.journal(JournalEvent::Reasoning {
                        text,
                        summary,
                        phases: summary.then_some(completion.summary_phases),
                        ts: now_unix(),
                    });
                }
            }

            // Empty replies get two more chances, matching FreeHand's empty-reply guard, and do not
            // add empty assistant items to the transcript.
            let empty = completion.tool_calls.is_empty()
                && completion.text.trim().is_empty()
                && completion.finish != FinishReason::Length;
            if let Some(mut note) = reminder
                && let Some(text) = progress_text(&mut note)
                && transcript::strip_progress_instruction(text)
            {
                self.append_turn_item(note);
                // Normally the reply checkpoints the meter. An empty reply skips that batch.
                if empty && let Err(error) = self.save() {
                    return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
                }
            }
            if empty {
                // The empty-answer guard must not bypass the provider's no-replay policy.
                // Reasoning/summary-only calls have output even without a final answer.
                if produced_output || has_reasoning {
                    return self.finish_error(
                        TurnStatus::Error,
                        "the model returned output but no assistant answer or tool calls; not retrying to avoid replaying it".into(),
                        self.state.turns - start_turns,
                    );
                }
                empty_replies = empty_replies.saturating_add(1);
                if empty_replies >= 3 {
                    return self.finish_error(
                        TurnStatus::Error,
                        "the model returned no assistant text or tool calls in 3 consecutive responses; no final answer was received".into(),
                        self.state.turns - start_turns,
                    );
                }
                // A terminal but empty response already gets a bounded retry. Use
                // that attempt for compatibility instead of issuing an extra call.
                if started_with_prefix {
                    self.state.responses_developer_prefix = false;
                }
                if !self.wait_for_retry(
                    empty_replies,
                    Duration::from_millis(700),
                    "the model sent an empty reply".into(),
                ) {
                    return self.finish_interrupted(self.state.turns - start_turns);
                }
                continue;
            }
            empty_replies = 0;
            if let Some(request) = cache_request {
                self.last_cache_request = Some((request, cache_started, completion.usage.input_tokens));
            }
            let model_call = self.state.turns;
            let no_tools = completion.tool_calls.is_empty();
            let assistant_added = !completion.text.is_empty();
            if assistant_added {
                self.journal(JournalEvent::Assistant {
                    text: completion.text.clone(),
                    ts: now_unix(),
                });
            }
            // The server can interleave clock records, reasoning and several commentary
            // messages with tool calls. Keep that order; the result slots always come last.
            let calls = &completion.tool_calls;
            if completion.replay.is_empty() {
                if assistant_added {
                    self.append_turn_item(transcript::assistant_message(&completion.text));
                }
                for call in calls {
                    self.append_turn_item(transcript::function_call(&call.id, &call.name, &call.arguments));
                }
            } else {
                for item in completion.replay {
                    self.append_turn_item(item);
                }
            }
            let result_start = self.doc.items.len() - self.saved_len;
            if no_tools {
                if completion.finish == FinishReason::Length {
                    self.notice("the model's reply hit the output-token limit".into());
                }
                self.append_meter(&completion.usage);
                if let Err(error) = self.save() {
                    return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
                }
                self.journal(JournalEvent::TurnEnd {
                    status: TurnStatus::Replied.as_str().into(),
                    summary: String::new(),
                    ts: now_unix(),
                });
                (self.emit)(AgentEvent::TurnEnd {
                    status: TurnStatus::Replied,
                    summary: String::new(),
                    final_text: completion.text.clone(),
                });
                return TurnOutcome {
                    status: TurnStatus::Replied,
                    summary: String::new(),
                    final_text: completion.text,
                    model_calls: self.state.turns - start_turns,
                };
            }

            // A crash always leaves a valid batch. Only the live file advances between
            // tools, never the accepted prefix or its undo checkpoint.
            for call in calls {
                self.append_turn_item(transcript::function_call_output(&call.id, TOOL_RESULT_PLACEHOLDER));
            }
            self.save_state();
            let mut interrupted = false;
            for (position, call) in calls.iter().enumerate() {
                if self.cancel.is_cancelled() {
                    interrupted = true;
                    break;
                }
                self.adopt_edits_during(calls, result_start);
                if let Err(error) = self.write_live() {
                    return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
                }
                if self.edited_pending {
                    self.persist_edit_tail();
                }
                let run = self.run_tool(call, position + 1, model_call);
                // A cancelled command may be incomplete, but Sleep has a final elapsed time
                // and a specific wake reason. Keep that result in the transcript as well.
                interrupted = run.cancelled;
                if interrupted && run.sleep_end.is_none() {
                    break;
                }
                let result = Value::String(run.result);
                if self.edited_pending {
                    let index = self.edit_tail.len() - calls.len() + position;
                    self.edit_tail[index]["output"] = result.clone();
                    self.saved_tail = None;
                }
                let index = self.saved_len + result_start + position;
                self.doc.items[index]["output"] = result;
                if self.estimated.is_some_and(|(len, _)| len > index) {
                    self.forget_estimate();
                }
                if interrupted {
                    break;
                }
            }
            self.last_cache_request = None;
            self.adopt_edits_during(calls, result_start);
            if !interrupted
                && self.cfg.progress_updates != ProgressUpdates::Off
                && progress.due(&completion.text, self.started.elapsed())
            {
                let context = completion.usage.context_after();
                if self.cfg.progress_updates == ProgressUpdates::On {
                    pending_reminder = Some(context);
                } else if let Some(note) = self.reminder(context, last_uncached) {
                    last_uncached = self.turn_uncached;
                    self.append_turn_item(note);
                }
            }
            if let Err(error) = self.save() {
                return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
            }
            if interrupted {
                return self.finish_interrupted(self.state.turns - start_turns);
            }
        }
    }

    /// Put back the last accepted transcript after the API rejected an edited one, keeping the
    /// items added since the edit (new messages and attachments, shared context, completed tool
    /// calls with their results). The recovered transcript is saved and a developer note tells
    /// the model what happened; the caller retries the model call. A second rejection cannot
    /// re-enter this path: `edited_pending` is cleared before the retry.
    fn restore_rejected_edit(&mut self, error: &ProviderError) -> bool {
        if self.accepted_items.is_empty() {
            return false;
        }
        // The rejection applies to the request we sent, not to a newer edit. This path is
        // rare and destructive: compare bytes even on filesystems with coarse timestamps.
        if !std::fs::read(&self.cfg.transcript_path).is_ok_and(|current| current == self.saved_file.bytes) {
            self.notice("The transcript changed or became unavailable during the request. Review it before retrying; no recovery was written.".into());
            return false;
        }
        // The error message is already sanitized and capped by the provider layer; keep the
        // note short anyway so a long body never crowds the context.
        let detail = truncate_middle(&error.message, 1500, "");
        let note = format!(
            "{} The API rejected your edited transcript (HTTP {}); the last accepted transcript was restored. Error: {detail}",
            transcript::NOTE_PREFIX,
            error.status.unwrap_or(400)
        );
        let mut items = std::mem::take(&mut self.accepted_items);
        items.append(&mut self.edit_tail);
        items.push(transcript::developer_note(&note));
        self.doc.items = items;
        self.edited_pending = false;
        self.forget_estimate();
        self.journal(JournalEvent::Note {
            text: note,
            ts: now_unix(),
        });
        if let Err(save_error) = self.save() {
            self.notice(save_error);
        }
        true
    }

    fn finish_context_full(&mut self, model_calls: u32) -> TurnOutcome {
        let label = prompt_window(self.context_window);
        self.finish_error(
            TurnStatus::ContextFull,
            format!("The conversation no longer fits this model's {label} context window. The transcript is unchanged; edit it to continue."),
            model_calls,
        )
    }

    fn finish_provider_error(&mut self, error: ProviderError, model_calls: u32) -> TurnOutcome {
        match error.kind {
            ProviderErrorKind::Cancelled => self.finish_interrupted(model_calls),
            ProviderErrorKind::PayloadTooLarge => self.finish_error(
                TurnStatus::Error,
                format!("The request exceeds the provider's size limit. Earlier images count too. Try fewer or smaller attachments, or start a new conversation. {error}"),
                model_calls,
            ),
            ProviderErrorKind::ContextLength => self.finish_context_full(model_calls),
            ProviderErrorKind::Refusal => self.finish_refused(
                "The provider's safety classifier stopped this response; nothing from it was kept.".into(),
                model_calls,
            ),
            _ => self.finish_error(TurnStatus::Error, error.to_string(), model_calls),
        }
    }

    fn run_tool(&mut self, call: &ToolCall, position: usize, model_call: u32) -> ToolRun {
        self.tools_run = self.tools_run.saturating_add(1);
        let args_value: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
        self.journal(JournalEvent::ToolCall {
            id: call.id.clone(),
            tool: call.name.clone(),
            args: args_value.clone(),
            ts: now_unix(),
        });
        let started_at = Instant::now();
        (self.emit)(AgentEvent::ToolCall {
            started_at,
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            args: args_value.clone(),
        });

        let run = if call.name == "sleep"
            && self.cfg.style == ApiStyle::Responses
            && self
                .cfg
                .effort
                .as_deref()
                .is_some_and(barehand_core::models::is_persistent_effort)
        {
            self.run_sleep(&args_value, started_at)
        } else if self.cancel.is_cancelled() {
            ToolRun {
                cancelled: true,
                killed: true,
                ..ToolRun::error("[stopped]".into())
            }
        } else if !self.cfg.tools.iter().any(|tool| tool.name == call.name) {
            let offered: Vec<&str> = self.cfg.tools.iter().map(|tool| tool.name.as_str()).collect();
            ToolRun::error(format!(
                "unknown tool {}: this session offers {}; nothing was run",
                call.name,
                offered.join(", ")
            ))
        } else if call.name == "shell" {
            // The first shell command of a session is the latest harmless point to wait for the
            // background checkpoint; later turns already hold theirs synchronously.
            if self.snapshots.is_none() && self.first_turn_checkpoint.is_some() {
                self.wait_first_turn_checkpoint(FIRST_TURN_CHECKPOINT_WAIT);
            }
            self.run_shell(&call.id, &args_value, position, model_call)
        } else if !args_value.is_object() {
            ToolRun::error(format!(
                "{}: arguments are not a valid JSON object; nothing was run",
                call.name
            ))
        } else if let Some(custom) = &self.cfg.custom_tool {
            let started = std::time::Instant::now();
            let keepalive = self.begin_cache_keepalive();

            let result = custom(&call.name, &args_value);
            self.finish_cache_keepalive(keepalive);
            ToolRun::custom(result, started.elapsed().as_secs_f64())
        } else {
            ToolRun::error(format!("no handler for tool {}; nothing was run", call.name))
        };
        let chars = run.result.chars().count();
        self.journal(JournalEvent::ToolResult {
            sleep_end: run.sleep_end,
            id: call.id.clone(),
            tool: call.name.clone(),
            exit_code: run.exit_code,
            killed: run.killed,
            duration_s: run.duration_s,
            chars,
            output_path: run.output_path.clone(),
            result: run.result.clone(),
            ts: now_unix(),
        });
        (self.emit)(AgentEvent::ToolEnd {
            sleep_end: run.sleep_end,
            id: call.id.clone(),
            name: call.name.clone(),
            exit_code: run.exit_code,
            killed: run.killed,
            cancelled: run.cancelled,
            duration_s: run.duration_s,
            chars,
            output_path: run.output_path.clone(),
            result: run.result.clone(),
        });
        run
    }

    fn run_sleep(&self, args: &Value, started: Instant) -> ToolRun {
        let Some(duration) = sleep_duration(args) else {
            return ToolRun::error(format!("duration_ms must be between 1 and {MAX_SLEEP_DURATION_MS}"));
        };
        let mut new_input = false;
        let stopped = self.cancel.wait_while(duration.saturating_sub(started.elapsed()), || {
            new_input = self.steer.is_some_and(|queue| !queue.is_empty());
            !new_input
        });
        let (reason, status) = if stopped {
            (SleepEnd::Cancelled, "Sleep interrupted by cancellation.")
        } else if new_input {
            (SleepEnd::NewInput, "Sleep interrupted by new input.")
        } else {
            (SleepEnd::Elapsed, "Sleep completed.")
        };
        let elapsed = started.elapsed().as_secs_f64();
        ToolRun {
            sleep_end: Some(reason),
            killed: stopped,
            cancelled: stopped,
            ..ToolRun::custom(format!("Wall time: {elapsed:.4} seconds\n{status}"), elapsed)
        }
    }

    fn run_shell(&mut self, call_id: &str, args: &Value, position: usize, model_call: u32) -> ToolRun {
        if !args.is_object() {
            return ToolRun::error("shell: arguments are not a valid JSON object; nothing was run".into());
        }
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return ToolRun::error("shell: `command` must be a string; nothing was run".into());
        };
        if command.trim().is_empty() {
            return ToolRun::error("shell: `command` is empty; nothing was run".into());
        }
        if let Err(error) = check_description(args) {
            return ToolRun::error(error);
        }
        let Some(engine) = &self.cfg.engine else {
            return ToolRun::error("shell: PowerShell is not available; nothing was run".into());
        };
        if let Some(hook) = &self.cfg.pre_bash_hook
            && let Some(reason) = hook(command)
        {
            return ToolRun::error(format!("shell: blocked by hook: {reason}"));
        }
        let outputs = self.files.outputs();
        if let Err(error) = std::fs::create_dir_all(&outputs) {
            return ToolRun::error(format!("shell: could not create the output folder: {error}"));
        }
        let file_name = format!("t{model_call:03}_c{position:02}.txt");
        let path = outputs.join(&file_name);
        let relative = format!("log/outputs/{file_name}");
        let mut file = match std::fs::OpenOptions::new().create_new(true).write(true).open(&path) {
            Ok(file) => file,
            Err(error) => {
                return ToolRun::error(format!(
                    "shell: could not create the output file {}: {error}",
                    path.display()
                ));
            }
        };
        let header = format!("$ {command}\n");
        if let Err(error) = file.write_all(header.as_bytes()) {
            return ToolRun::error(format!("shell: could not write the output file: {error}"));
        }

        let request = RunRequest {
            engine,
            command,
            cwd: &self.cfg.cwd,
            cancel: self.cancel,
            session_id: Some(&self.cfg.session_id),
            extra_env: &self.cfg.shell_env,
            env_policy: self.cfg.shell_env_policy.as_ref(),
        };
        let keepalive = self.begin_cache_keepalive();
        let call_id = call_id.to_owned();
        let emit = &mut *self.emit;
        let header_len = header.len() as u64;
        drop(header);
        let mut preview = OutputPreview::default();
        let mut write_error: Option<String> = None;
        let started = Instant::now();
        let mut output = |reset: bool, bytes: &[u8], text: &str| {
            if reset {
                preview = OutputPreview::default();
            }
            preview.push(text);
            if write_error.is_none() {
                let written = if reset {
                    file.set_len(header_len)
                        .and_then(|()| file.seek(SeekFrom::End(0)))
                        .map(|_| ())
                } else {
                    Ok(())
                };
                write_error = written
                    .and_then(|()| file.write_all(bytes))
                    .err()
                    .map(|error| error.to_string());
            }
        };
        let mut live = |replace_from, text| {
            emit(AgentEvent::ToolOutput {
                id: call_id.clone(),
                replace_from,
                text,
            })
        };
        let outcome = match self.cfg.shared_shell.as_ref() {
            _ if self.cancel.is_cancelled() => Err(ShellError::Cancelled),
            Some(shared) if shared.prepare() => {
                let mut tail = TerminalTail::default();
                shared.run(command, self.cancel, &mut |chunk| {
                    output(chunk.reset, chunk.history.as_bytes(), chunk.history);
                    if let Some((from, text)) = tail.update(chunk) {
                        live(Some(from), text);
                    }
                })
            }
            _ => {
                let mut utf8 = Utf8Stream::new();
                let outcome = barehand_shell::execute(&request, &mut |bytes| {
                    let text = utf8.push(bytes);
                    output(false, bytes, &text);
                    if !text.is_empty() {
                        live(None, text);
                    }
                });
                let text = utf8.finish();
                if !text.is_empty() {
                    output(false, &[], &text);
                    live(None, text);
                }
                outcome
            }
        };
        self.finish_cache_keepalive(keepalive);
        if let Err(error) = file.flush() {
            write_error.get_or_insert_with(|| error.to_string());
        }
        drop(file);

        let duration_s = started.elapsed().as_secs_f64();
        let run = match outcome {
            Err(ShellError::Cancelled) => ToolRun {
                result: "[stopped]".into(),
                exit_code: None,
                killed: true,
                cancelled: true,
                sleep_end: None,
                duration_s,
                output_path: Some(relative),
            },
            Err(error) => ToolRun {
                result: format!("shell: {error}"),
                exit_code: None,
                killed: false,
                cancelled: false,
                sleep_end: None,
                duration_s,
                output_path: Some(relative),
            },
            Ok(result) => {
                let mut text = preview.finish(&relative);
                text.truncate(text.trim_end_matches(['\n', '\r']).len());
                if let Some(error) = write_error {
                    use std::fmt::Write;
                    write!(
                        text,
                        "\n[shell: the output file could not be written completely: {error}]"
                    )
                    .unwrap();
                }
                if !text.is_empty() {
                    text.push('\n');
                }
                if result.killed {
                    text.push_str("[stopped]");
                } else {
                    self.cfg
                        .token_estimation
                        .append_exit(&mut text, result.exit_code, result.duration);
                }
                ToolRun {
                    result: text,
                    exit_code: if result.killed { None } else { result.exit_code },
                    killed: result.killed,
                    cancelled: result.cancelled,
                    sleep_end: None,
                    duration_s: result.duration.as_secs_f64(),
                    output_path: Some(relative),
                }
            }
        };
        if let Some(hook) = &self.cfg.post_bash_hook {
            hook(command, run.exit_code.unwrap_or(-1), run.duration_s);
        }
        run
    }
}

fn check_description(args: &Value) -> Result<(), String> {
    let Some(description) = args.get("description").and_then(Value::as_str) else {
        return Err("shell: `description` must be a string; nothing was run".into());
    };
    if description.trim().is_empty() {
        return Err("shell: `description` is empty; nothing was run".into());
    }
    Ok(())
}

/// Roll back a pending edit only for an explicit rejection of the conversation structure.
/// A generic bad request (e.g. a model's output-token limit) says nothing about the edit.
fn is_transcript_edit_rejection(error: &ProviderError) -> bool {
    let request = matches!(error.status, Some(400 | 422)) && error.kind == ProviderErrorKind::InvalidRequest;
    let stream = matches!(error.status, None | Some(200))
        && matches!(
            error.kind,
            ProviderErrorKind::InvalidRequest | ProviderErrorKind::MalformedResponse
        );
    if !request && !stream {
        return false;
    }
    let lower = error.message.to_ascii_lowercase();
    let unpaired = lower.contains("no tool call found")
        || lower.contains("no tool output found")
        || lower.contains("unpaired")
        || lower.contains("orphan tool")
        || (lower.contains("validation") && lower.contains("tool") && lower.contains("output"));
    unpaired
        || (request
            && ["messages[", "messages.", "input[", "input."]
                .iter()
                .any(|path| lower.contains(path))
            && [
                "missing field",
                "invalid type",
                "unknown variant",
                "unknown field",
                "invalid value",
            ]
            .iter()
            .any(|reason| lower.contains(reason)))
}

/// Detach just this batch, even if the editor rewrote history before it.
fn take_batch_suffix(items: &mut Vec<Value>, calls: &[ToolCall], output: &[Value]) -> Vec<Value> {
    let belongs = |item: &Value| {
        matches!(item["type"].as_str(), Some("function_call" | "function_call_output"))
            && calls.iter().any(|call| item["call_id"] == call.id)
    };
    let Some(start) = items.iter().position(belongs) else {
        return Vec::new();
    };
    let header = output.iter().position(belongs).unwrap_or(0);
    let mut suffix = items.split_off(start);
    if items.ends_with(&output[..header]) {
        items.truncate(items.len() - header);
    }
    // When the editor changed just a result or the preceding context, detach the entire
    // original output in one pass. Never count a result placeholder as a second call.
    if let Some(original) = output.get(header..)
        && suffix.starts_with(original)
    {
        suffix.drain(..original.len());
    }
    suffix.retain(|item| !belongs(item));
    suffix
}

/// Track only the mutable screen, not the entire command. Send the changed suffix even when
/// it is empty: that is how a progress line disappears without any subsequent printable text.
#[derive(Default)]
struct TerminalTail {
    committed: usize,
    screen: String,
}

impl TerminalTail {
    fn update(&mut self, chunk: barehand_shell::SharedOutput<'_>) -> Option<(usize, String)> {
        let mut prefix = 0;
        if chunk.reset {
            self.committed = 0;
        } else {
            for (old, new) in self
                .screen
                .chars()
                .zip(chunk.history.chars().chain(chunk.screen.chars()))
            {
                if old != new {
                    break;
                }
                prefix += old.len_utf8();
            }
        }
        let changed = chunk.reset || prefix != self.screen.len() || prefix != chunk.history.len() + chunk.screen.len();
        let offset = self.committed + prefix;
        self.committed += chunk.history.len();
        self.screen.clear();
        self.screen.push_str(chunk.screen);
        changed.then(|| {
            let suffix = if prefix < chunk.history.len() {
                [&chunk.history[prefix..], chunk.screen].concat()
            } else {
                chunk.screen[prefix - chunk.history.len()..].to_owned()
            };
            (offset, suffix)
        })
    }
}

/// The durable log receives raw pipe bytes or the settled terminal text. The model gets a bounded
/// preview of the same decoded stream as the UI, without reopening the log,
/// rereading the command prefix or cutting UTF-8 at arbitrary byte offsets.
#[derive(Default)]
struct OutputPreview {
    text: String,
    omitted: usize,
    started: bool,
}

impl OutputPreview {
    fn push(&mut self, mut text: &str) {
        if !self.started && !text.is_empty() {
            self.started = true;
            text = text.strip_prefix('\u{feff}').unwrap_or(text);
        }
        // Compact in batches, not on every packet beyond the limit. Even in
        // all-four-byte UTF-8 this frees at least one full batch each time.
        const BATCH: usize = 4 * TOOL_OUTPUT_MAX_CHARS;
        while !text.is_empty() {
            let (part, rest) = text.split_at(text.floor_char_boundary(BATCH));
            self.text.push_str(part);
            if self.text.len() >= 2 * BATCH {
                let middle = omitted_range(&self.text, TOOL_OUTPUT_MAX_CHARS);
                self.omitted += self.text[middle.clone()].chars().count();
                self.text.replace_range(middle, "");
            }
            text = rest;
        }
    }

    fn finish(self, output_path: &str) -> String {
        truncated(self.text, TOOL_OUTPUT_MAX_CHARS, output_path, self.omitted)
    }
}

fn truncate_middle(text: &str, max_chars: usize, output_path: &str) -> String {
    truncated(text.to_owned(), max_chars, output_path, 0)
}

fn truncated(mut text: String, max_chars: usize, output_path: &str, omitted: usize) -> String {
    let count = text.chars().count() + omitted;
    if count > max_chars {
        let middle = omitted_range(&text, max_chars);
        let notice = format!(
            "\n…[{} characters omitted here; full output: {output_path}]…\n",
            count - max_chars
        );
        text.replace_range(middle, &notice);
        text.shrink_to_fit();
    }
    text
}

fn omitted_range(text: &str, max_chars: usize) -> std::ops::Range<usize> {
    let head_count = max_chars / 2;
    let tail_count = max_chars.saturating_sub(head_count);
    let head_end = text.char_indices().nth(head_count).map_or(text.len(), |(i, _)| i);
    let tail_start = if tail_count == 0 {
        text.len()
    } else {
        text.char_indices().rev().nth(tail_count - 1).map_or(0, |(i, _)| i)
    };
    head_end..tail_start
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::config::TokenEstimation;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::channel;

    use barehand_http::{HttpError, HttpErrorKind, HttpRequest, ResponseSink, RetryPolicy};
    use barehand_provider::ToolSpec;
    use serde_json::json;

    use crate::{Start, TurnConfig, TurnStatus};

    /// Plays the model editing the transcript while a tool runs.
    type DuringTool = Arc<dyn Fn(&Path, &SessionFiles) + Send + Sync>;

    fn runtime_for_test<'a>(
        cfg: &TurnConfig,
        files: SessionFiles,
        doc: TranscriptDocument,
        cancel: &'a CancelToken,
        emit: &'a mut dyn FnMut(AgentEvent),
    ) -> Runtime<'a> {
        let saved_len = doc.items.len();
        Runtime {
            cfg: cfg.clone(),
            files,
            saved_file: TranscriptFile {
                bytes: transcript::encode(&doc).into_bytes(),
                stamp: None,
            },
            saved_len,
            edited_pending: false,
            edit_tail: Vec::new(),
            accepted_items: doc.items.clone(),
            saved_tail: None,
            accepted_current: false,
            estimated: None,
            doc,
            last_bad_edit: None,
            state: RunState::default(),
            context_window: 1_050_000,
            started: Instant::now(),
            emit,
            cancel,
            steer: None,
            snapshots: None,
            first_turn_checkpoint: None,
            tools_run: 0,
            last_cache_request: None,
            turn_uncached: 0,
            turn_output: 0,
            journal_file: None,
        }
    }

    #[test]
    fn progress_watch_counts_silent_steps_and_resets_on_visible_text() {
        let mut watch = ProgressWatch::default();
        for step in 1..=40 {
            assert_eq!(watch.due(" ", Duration::from_secs(step)), matches!(step, 10 | 20 | 30));
        }
        assert!(!watch.due("", Duration::from_secs(180)));
        assert!(!watch.due("news", Duration::from_secs(200)));
        assert!(!watch.due("", Duration::from_secs(319)));
        assert!(watch.due("", Duration::from_secs(320)));
        assert!(!watch.due("", Duration::from_secs(439)));
        assert!(watch.due("", Duration::from_secs(440)));
    }

    #[test]
    fn progress_uses_the_same_context_policy_and_never_overflows_the_window() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(Vec::<String>::new());
        let cfg = config(&dir, transport);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let doc = TranscriptDocument::new(vec![transcript::user_message("task", &[])]);
        let mut runtime = runtime_on_saved_transcript(&cfg, &files, &doc, &cancel, &mut ignore);
        runtime.context_window = 1000;
        let usage = Usage {
            input_tokens: 400,
            cached_tokens: 350,
            output_tokens: 56,
            ..Usage::default()
        };
        runtime.accumulate_usage(&usage);
        let note = runtime.reminder(usage.context_after(), 0).unwrap();
        assert!(
            transcript::message_text(&note).starts_with("[Reminder] Context 45.6% · Uncached 50 · Out 56 · Elapsed ")
        );
        runtime.accumulate_usage(&usage);
        assert!(runtime.reminder(999, 50).is_none());
        runtime.cfg.service_id = "copilot".into();
        let note = runtime.reminder(usage.context_after(), 50).unwrap();
        assert!(
            transcript::message_text(&note).starts_with("[Reminder] Context 0.5% · Uncached 50 · Out 112 · Elapsed ")
        );
        runtime.context_window = 10;
        assert!(runtime.reminder(usage.context_after(), 0).is_none());
        assert_eq!(runtime.doc.items, doc.items);
        assert_eq!(runtime.context_estimate().tokens(), 5);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn precounted_history_extends_on_append_and_yields_to_edits() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(Vec::<String>::new());
        let cfg = config(&dir, transport);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut doc = TranscriptDocument::new(vec![transcript::user_message(&"历史 abc ".repeat(4000), &[])]);
        let mut runtime = runtime_on_saved_transcript(&cfg, &files, &doc, &cancel, &mut ignore);
        runtime.open_snapshots("precount").unwrap();
        runtime.close_snapshots(false, None);
        assert_eq!(runtime.estimated, Some((1, TokenEstimation::Typical.items(&doc.items))));
        runtime.append_turn_item(transcript::assistant_message("added"));
        assert_eq!(
            runtime.context_estimate(),
            TokenEstimation::Typical.items(&runtime.doc.items)
        );
        doc.items[0] = transcript::user_message("edited", &[]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        assert!(runtime.adopt_edits());
        assert_eq!(
            runtime.context_estimate(),
            TokenEstimation::Typical.items(&runtime.doc.items)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn meter_rounds_once_across_batches_and_replaces_same_length_edited_prefixes() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(Vec::<String>::new());
        let mut cfg = config(&dir, transport);
        cfg.token_estimation = TokenEstimation::Fast;
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let doc = TranscriptDocument::new(Vec::new());
        let mut runtime = runtime_on_saved_transcript(&cfg, &files, &doc, &cancel, &mut ignore);
        for _ in 0..50 {
            runtime.doc.items.push(transcript::user_message("新", &[]));
            assert_eq!(
                runtime.context_estimate().tokens(),
                cfg.token_estimation.items(&runtime.doc.items).tokens()
            );
        }
        runtime.save().unwrap();
        let mut edited = transcript::load(&cfg.transcript_path).unwrap();
        edited.items[0] = transcript::user_message(&"🌎".repeat(125), &[]);
        transcript::save(&cfg.transcript_path, &edited).unwrap();
        runtime.doc.items.push(transcript::assistant_message("tail"));
        assert!(runtime.adopt_edits());
        assert_eq!(
            runtime.context_estimate().tokens(),
            cfg.token_estimation.items(&runtime.doc.items).tokens()
        );
        assert_eq!(runtime.doc.items.len(), 51);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_clock_migration_preserves_developer_and_user_text() {
        let clock =
            "<developer_instructions>\nThe task deadline is 2025-01-01 00:00:00 UTC.\n</developer_instructions>";
        let mut items = vec![
            transcript::system_message("sys"),
            transcript::developer_note("The task deadline is my own"),
            transcript::developer_note(
                "<persistent_mode>\n# Persistent mode\n\nYou are running in Persistent mode.\n</persistent_mode>",
            ),
        ];
        for _ in 0..10_000 {
            items.push(transcript::developer_note(clock));
            items.push(transcript::user_message(clock, &[]));
        }
        assert!(retire_notes(&mut items, ProgressUpdates::Off));
        assert!(!retire_notes(&mut items, ProgressUpdates::Off));
        assert_eq!(items.len(), 10_002);
        assert!(items[2..].iter().all(|item| transcript::is_message(item, "user")));
    }

    #[test]
    fn batch_checkpoints_keep_the_previous_result_and_adopt_edits_once() {
        let (dir, _) = temporary_session();
        let calls = (0..3).map(|n| json!({"index":n,"id":format!("id{n}"),"function":{"name":"work","arguments":json!({"n":n}).to_string()}})).collect::<Vec<_>>();
        let batch = sse_chunks(&[
            &json!({"choices":[{"delta":{"content":"working","tool_calls":calls},"finish_reason":"tool_calls"}]})
                .to_string(),
            "[DONE]",
        ]);
        let (transport, _) = scripted(vec![batch, plain_reply()]);
        let mut cfg = config(&dir, transport);
        let path = cfg.transcript_path.clone();
        offer_mock(&mut cfg, "work");
        cfg.custom_tool = Some(Arc::new(move |_, args: &Value| {
            let n = args["n"].as_u64().unwrap();
            let mut doc = transcript::load(&path).unwrap();
            let outputs: Vec<_> = doc
                .items
                .iter()
                .filter(|i| i["type"] == "function_call_output")
                .collect();
            assert_eq!(outputs.len(), 3);
            for (index, output) in outputs.iter().enumerate() {
                let expected = if (index as u64) < n {
                    format!("result {index}")
                } else {
                    TOOL_RESULT_PLACEHOLDER.into()
                };
                assert_eq!(output["output"], expected);
            }
            doc.items.push(transcript::user_message(&format!("note {n}"), &[]));
            transcript::save(&path, &doc).unwrap();
            format!("result {n}")
        }));
        let turn = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "go".into(),
                images: vec![],
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(turn.status, TurnStatus::Replied, "{}", turn.summary);
        let saved = transcript::load(&cfg.transcript_path).unwrap();
        assert_eq!(saved.items.iter().filter(|i| i["type"] == "function_call").count(), 3);
        assert_eq!(
            saved
                .items
                .iter()
                .filter(|i| transcript::text_of(i).starts_with("note "))
                .count(),
            3
        );
        assert_eq!(
            saved
                .items
                .iter()
                .filter(|i| transcript::text_of(i) == "working")
                .count(),
            1
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn utf8_stream_handles_every_split_and_large_binary_chunks() {
        let bytes = b"hello \xf0\x9f\xa6\x80 \xe6\xbc\xa2\xff\x80 \xe2\x82";
        for split in 0..=bytes.len() {
            let mut stream = Utf8Stream::new();
            let mut text = stream.push(&bytes[..split]);
            text.push_str(&stream.push(&bytes[split..]));
            text.push_str(&stream.finish());
            assert_eq!(text, String::from_utf8_lossy(bytes), "split {split}");
            assert!(stream.pending.is_empty());
        }
        let bytes = vec![0xff; 256 * 1024];
        let mut stream = Utf8Stream::new();
        assert_eq!(stream.push(&bytes), String::from_utf8_lossy(&bytes));
        assert!(stream.pending.is_empty());
    }

    #[test]
    fn streamed_preview_strips_a_split_bom_and_replaces_bad_utf8() {
        let mut utf8 = Utf8Stream::new();
        let mut preview = OutputPreview::default();
        for chunk in b"\xef\xbb\xbfok\xff".chunks(2) {
            preview.push(&utf8.push(chunk));
        }
        preview.push(&utf8.finish());
        assert_eq!(preview.finish("out.txt"), "ok\u{fffd}");
    }

    #[test]
    fn streamed_preview_is_bounded_and_matches_the_whole_decoded_output() {
        let source = format!("\u{feff}head{}\u{feff}tail", "a🦀本é".repeat(510_000));
        let expected = truncate_middle(&source['\u{feff}'.len_utf8()..], TOOL_OUTPUT_MAX_CHARS, "out.txt");
        for chunk_size in [511, 64 * 1024, source.len()] {
            let mut utf8 = Utf8Stream::new();
            let mut preview = OutputPreview::default();
            for chunk in source.as_bytes().chunks(chunk_size) {
                preview.push(&utf8.push(chunk));
                assert!(preview.text.len() < 8 * TOOL_OUTPUT_MAX_CHARS);
            }
            preview.push(&utf8.finish());
            assert_eq!(preview.finish("out.txt"), expected);
        }
        let mut preview = OutputPreview::default();
        for part in ["", "\u{feff}", "\u{feff}hi", "\n"] {
            preview.push(part);
        }
        assert_eq!(preview.finish("out.txt"), "\u{feff}hi\n");
    }

    #[test]
    fn output_truncation_preserves_unicode_boundaries_with_tiny_limits() {
        let text = "\u{6f22}\u{1f980}a\u{e9}\u{7d42}";
        for limit in 0..=text.chars().count() {
            let actual = truncate_middle(text, limit, "output.txt");
            if actual == text {
                assert!(text.chars().count() <= limit);
            } else {
                let head: String = text.chars().take(limit / 2).collect();
                let tail: String = text.chars().skip(text.chars().count() - (limit - limit / 2)).collect();
                assert!(actual.starts_with(&format!("{head}\n")));
                assert!(actual.ends_with(&format!("\n{tail}")));
                assert!(actual.contains("output.txt"));
            }
        }
    }

    #[test]
    fn model_request_moves_the_twenty_thousand_turn_context_and_restores_on_error() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec!["STATUS 400".into()]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        // The System Prompt is derived state: every model step rewrites it from the current model.
        // A transcript that already carries the prompt it needs is left byte-for-byte alone, so the
        // pointer identity below is about the move, not about the prompt sync.
        let mut items: Vec<_> = (0..20_000)
            .map(|index| transcript::user_message(&format!("turn {index}"), &[]))
            .collect();
        items.insert(0, transcript::system_message(&prompt_for(&cfg)));
        let doc = TranscriptDocument::new(items);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_for_test(&cfg, files, doc, &cancel, &mut ignore);
        let ptr = runtime.doc.items.as_ptr();
        let schemas = runtime.cfg.tools.as_ptr();
        let request = runtime.request();
        assert_eq!(request.tools.as_ptr(), schemas);
        assert!(runtime.doc.items.is_empty());
        assert_eq!(
            request.items.as_ptr(),
            ptr,
            "request must move, not clone, the full context"
        );
        runtime.restore_request(request);
        let outcome = runtime.run_loop();
        assert_eq!(outcome.status, TurnStatus::Error);
        assert_eq!(runtime.doc.items.as_ptr(), ptr);
        assert_eq!(runtime.cfg.tools.as_ptr(), schemas);
        assert_eq!(runtime.doc.items.len(), 20_001);
        assert_eq!(transcript::load(&cfg.transcript_path).unwrap().items, runtime.doc.items);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cancellation_during_retry_restores_context_and_does_not_wait_out_backoff() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec!["CONNECT".into()]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.unbounded_connection_retries = true;
        cfg.connection_retry_base_delay = Duration::from_secs(60);
        let doc = TranscriptDocument::new(vec![
            transcript::system_message(&prompt_for(&cfg)),
            transcript::user_message("keep me", &[]),
        ]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let cancel = CancelToken::new();
        let mut emit = |event| {
            if matches!(event, AgentEvent::Retrying { .. }) {
                cancel.cancel();
            }
        };
        let mut runtime = runtime_for_test(&cfg, files, doc, &cancel, &mut emit);
        let ptr = runtime.doc.items.as_ptr();
        let started = Instant::now();
        let outcome = runtime.run_loop();
        assert_eq!(outcome.status, TurnStatus::Interrupted);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(runtime.doc.items.as_ptr(), ptr);
        assert_eq!(transcript::text_of(&runtime.doc.items[1]), "keep me");
        std::fs::remove_dir_all(dir).unwrap();
    }

    struct BlockingKeepalive {
        entered: std::sync::mpsc::Sender<()>,
        exited: AtomicUsize,
    }

    impl barehand_http::Transport for BlockingKeepalive {
        fn send(
            &self,
            _request: &HttpRequest,
            cancel: &CancelToken,
            _sink: &mut dyn ResponseSink,
        ) -> Result<(), HttpError> {
            self.entered.send(()).unwrap();
            assert!(
                cancel.wait_timeout(Duration::from_secs(10)),
                "worker must cancel an in-flight refresh"
            );
            self.exited.fetch_add(1, Ordering::SeqCst);
            Err(HttpError::new(HttpErrorKind::Cancelled, "refresh stopped"))
        }
    }

    #[test]
    fn congested_keepalive_is_cancelled_joined_and_releases_shared_context() {
        let (dir, files) = temporary_session();
        let (entered, entered_rx) = channel();
        let transport = Arc::new(BlockingKeepalive {
            entered,
            exited: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Anthropic;
        cfg.cache_keepalive_s = 1;
        let doc = TranscriptDocument::new(vec![transcript::user_message("context", &[])]);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_for_test(&cfg, files, doc, &cancel, &mut ignore);
        let mut request = runtime.request();
        request.style = ApiStyle::Anthropic;
        let prepared = PreparedKeepalive::new(&request, &cancel).unwrap();
        runtime.restore_request(request);
        let request = Arc::new(prepared);
        runtime.last_cache_request = Some((Arc::clone(&request), Instant::now() - Duration::from_secs(2), 2_000));
        for _ in 0..8 {
            let keepalive = runtime.begin_cache_keepalive().unwrap();
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(
                Arc::strong_count(&request),
                3,
                "worker shares rather than clones history"
            );
            let started = Instant::now();
            runtime.finish_cache_keepalive(Some(keepalive));
            assert!(started.elapsed() < Duration::from_secs(2));
            assert_eq!(Arc::strong_count(&request), 2, "joined worker releases its context");
            assert!(!cancel.is_cancelled(), "ending a refresh cannot cancel the turn");
        }
        assert_eq!(transport.exited.load(Ordering::SeqCst), 8);
        // Drop is also a stop-and-join boundary (e.g. unwinding a failed tool).
        let keepalive = runtime.begin_cache_keepalive().unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(keepalive);
        assert_eq!(transport.exited.load(Ordering::SeqCst), 9);
        assert_eq!(Arc::strong_count(&request), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parent_stop_cancels_an_inflight_keepalive_without_waiting_for_tool_completion() {
        let (dir, files) = temporary_session();
        let (entered, entered_rx) = channel();
        let transport = Arc::new(BlockingKeepalive {
            entered,
            exited: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Anthropic;
        cfg.cache_keepalive_s = 1;
        let doc = TranscriptDocument::new(vec![transcript::user_message("context", &[])]);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_for_test(&cfg, files, doc, &cancel, &mut ignore);
        let request = runtime.request();
        let prepared = PreparedKeepalive::new(&request, &cancel).unwrap();
        runtime.restore_request(request);
        runtime.last_cache_request = Some((Arc::new(prepared), Instant::now() - Duration::from_secs(2), 2_000));
        let mut keepalive = runtime.begin_cache_keepalive().unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel.cancel();
        // Join directly, not via stop(), so only the parent can have signalled the transport.
        let started = Instant::now();
        keepalive.worker.take().unwrap().join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(transport.exited.load(Ordering::SeqCst), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn aggregated_refresh_usage_is_metered_and_persisted_even_if_tool_is_last_operation() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_for_test(
            &cfg,
            files.clone(),
            TranscriptDocument::new(vec![]),
            &cancel,
            &mut ignore,
        );
        let usage = Usage {
            input_tokens: 100_000,
            cached_tokens: 90_000,
            output_tokens: 25,
            ..Usage::default()
        };
        let keepalive = CacheKeepalive {
            cancel: cancel.child_token(),
            usage: Arc::new(Mutex::new(Some(usage))),
            worker: None,
        };
        runtime.finish_cache_keepalive(Some(keepalive));
        assert_eq!(runtime.turn_uncached, 10_000);
        assert_eq!(runtime.turn_output, 25);
        let state = load_run_state(&files).unwrap();
        assert_eq!(state.input_tokens, 100_000);
        assert_eq!(state.cached_tokens, 90_000);
        assert_eq!(state.output_tokens, 25);
        assert_eq!(state.turns, 0, "refreshes are not model calls");
        assert!(!cancel.is_cancelled());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn emitted_partial_stream_is_not_retried_or_saved_as_a_completed_reply() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[r#"{"choices":[{"delta":{"content":"half"}}]}"#])]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.stream_max_retries = Some(10);
        cfg.request_max_retries = Some(10);
        let doc = TranscriptDocument::new(vec![
            transcript::system_message(&prompt_for(&cfg)),
            transcript::user_message("original", &[]),
        ]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let cancel = CancelToken::new();
        let mut retries = 0;
        let mut emit = |event| {
            if matches!(event, AgentEvent::Retrying { .. }) {
                retries += 1;
            }
        };
        let mut runtime = runtime_for_test(&cfg, files.clone(), doc, &cancel, &mut emit);
        let ptr = runtime.doc.items.as_ptr();
        assert_eq!(runtime.run_loop().status, TurnStatus::Error);
        assert_eq!(runtime.doc.items.as_ptr(), ptr);
        assert_eq!(runtime.doc.items.len(), 2);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert!(
            !session::read_journal(&files)
                .iter()
                .any(|event| matches!(event, JournalEvent::Assistant { .. }))
        );
        drop(runtime);
        assert_eq!(retries, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn external_edit_during_model_call_survives_owned_request_handoff() {
        struct EditingTransport {
            path: PathBuf,
        }
        impl barehand_http::Transport for EditingTransport {
            fn send(
                &self,
                _request: &HttpRequest,
                _cancel: &CancelToken,
                sink: &mut dyn ResponseSink,
            ) -> Result<(), HttpError> {
                let mut edited = transcript::load(&self.path).unwrap();
                // The transcript opens with the derived System Prompt; the editor replaces the
                // user message that follows it.
                let user = edited
                    .items
                    .iter()
                    .position(|item| transcript::is_message(item, "user"))
                    .expect("a user message");
                edited.items[user] = transcript::user_message("editor replaced the prefix", &[]);
                edited.extra.insert("external".into(), json!(true));
                transcript::save(&self.path, &edited).unwrap();
                sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])?;
                sink.on_data(
                    sse_chunks(&[
                        r#"{"choices":[{"delta":{"content":"reply"},"finish_reason":"stop"}]}"#,
                        "[DONE]",
                    ])
                    .as_bytes(),
                )?;
                sink.on_end()
            }
        }
        let (dir, files) = temporary_session();
        let cfg = config(
            &dir,
            Arc::new(EditingTransport {
                path: files.transcript(),
            }),
        );
        let doc = TranscriptDocument::new(vec![transcript::user_message("old prefix", &[])]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_for_test(&cfg, files.clone(), doc, &cancel, &mut ignore);
        assert_eq!(runtime.run_loop().status, TurnStatus::Replied);
        let saved = transcript::load(&cfg.transcript_path).unwrap();
        let user = saved
            .items
            .iter()
            .position(|item| transcript::is_message(item, "user"))
            .expect("a user message");
        assert_eq!(transcript::text_of(&saved.items[user]), "editor replaced the prefix");
        assert_eq!(saved.extra["external"], true);
        assert_eq!(transcript::text_of(&saved.items[user + 1]), "reply");
        assert!(
            session::read_journal(&files)
                .iter()
                .any(|event| matches!(event, JournalEvent::Edit { .. }))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn malformed_edits_are_reported_once_and_valid_same_length_edits_are_adopted() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let doc = TranscriptDocument::new(vec![transcript::user_message("aaa", &[])]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let cancel = CancelToken::new();
        let mut notices = 0;
        let mut emit = |event| {
            if matches!(event, AgentEvent::Notice { .. }) {
                notices += 1;
            }
        };
        let mut runtime = runtime_for_test(&cfg, files, doc, &cancel, &mut emit);
        let original_size = std::fs::metadata(&cfg.transcript_path).unwrap().len();
        std::fs::write(&cfg.transcript_path, b"{").unwrap();
        assert!(!runtime.adopt_edits());
        assert!(!runtime.adopt_edits());
        assert_eq!(transcript::text_of(&runtime.doc.items[0]), "aaa");
        let edited = TranscriptDocument::new(vec![transcript::user_message("bbb", &[])]);
        transcript::save(&cfg.transcript_path, &edited).unwrap();
        assert_eq!(std::fs::metadata(&cfg.transcript_path).unwrap().len(), original_size);
        assert!(runtime.adopt_edits());
        assert!(!runtime.adopt_edits());
        assert_eq!(transcript::text_of(&runtime.doc.items[0]), "bbb");
        // The same document is already on disk (the adopted edit), so this save writes nothing.
        runtime.save().unwrap();
        assert_eq!(runtime.saved_file.bytes, std::fs::read(&cfg.transcript_path).unwrap());
        drop(runtime);
        assert_eq!(notices, 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unreadable_existing_transcript_is_not_treated_as_a_new_session() {
        let (dir, files) = temporary_session();
        std::fs::create_dir(files.transcript()).unwrap();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport.clone());
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "do not replace unreadable history".into(),
                images: vec![],
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Error);
        assert!(outcome.summary.contains("could not read the transcript"));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
        assert!(files.transcript().is_dir());
        assert!(
            !files.journal().exists(),
            "do not journal a new turn against unreadable history"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn anthropic_refresh_keeps_the_exact_sent_prefix_when_the_transcript_is_edited() {
        struct CacheTransport {
            path: PathBuf,
            calls: AtomicUsize,
            refreshes: AtomicUsize,
            failure: Mutex<Option<String>>,
        }
        impl barehand_http::Transport for CacheTransport {
            fn send(
                &self,
                request: &HttpRequest,
                _cancel: &CancelToken,
                sink: &mut dyn ResponseSink,
            ) -> Result<(), HttpError> {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                if body.get("stream") == Some(&json!(false)) {
                    let prompt = body.to_string();
                    if !prompt.contains("original cache prefix") || prompt.contains("external replacement") {
                        *self.failure.lock().unwrap() = Some(prompt);
                    }
                    self.refreshes.fetch_add(1, Ordering::SeqCst);
                    sink.on_head(200, &[("content-type".into(), "application/json".into())])?;
                    sink.on_data(br#"{"usage":{"input_tokens":0,"cache_read_input_tokens":2048,"output_tokens":0}}"#)?;
                    return sink.on_end();
                }
                let index = self.calls.fetch_add(1, Ordering::SeqCst);
                let data = if index == 0 {
                    let mut edited = transcript::load(&self.path).unwrap();
                    // The transcript opens with the derived System Prompt; the editor replaces the
                    // user message that follows it.
                    let user = edited
                        .items
                        .iter()
                        .position(|item| transcript::is_message(item, "user"))
                        .expect("a user message");
                    edited.items[user] = transcript::user_message("external replacement", &[]);
                    transcript::save(&self.path, &edited).unwrap();
                    sse_chunks(&[
                        r#"{"type":"message_start","message":{"usage":{"input_tokens":2048}}}"#,
                        r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"echo-1","name":"echo","input":{"text":"hi"}}}"#,
                        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}"#,
                        r#"{"type":"message_stop"}"#,
                    ])
                } else {
                    if !body.to_string().contains("external replacement") {
                        *self.failure.lock().unwrap() = Some("next model call lost the edit".into());
                    }
                    sse_chunks(&[
                        r#"{"type":"message_start","message":{"usage":{"input_tokens":2048}}}"#,
                        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"done"}}"#,
                        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
                        r#"{"type":"message_stop"}"#,
                    ])
                };
                sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])?;
                sink.on_data(data.as_bytes())?;
                sink.on_end()
            }
        }
        let (dir, files) = temporary_session();
        let transport = Arc::new(CacheTransport {
            path: files.transcript(),
            calls: AtomicUsize::new(0),
            refreshes: AtomicUsize::new(0),
            failure: Mutex::new(None),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Anthropic;
        cfg.cache_keepalive_s = 1;
        cfg.cache_keepalive_max = Some(1);
        let observer = Arc::clone(&transport);
        offer_mock(&mut cfg, "echo");
        cfg.custom_tool = Some(Arc::new(move |_, _| {
            let started = Instant::now();
            while observer.refreshes.load(Ordering::SeqCst) == 0 && started.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(10));
            }
            "result".into()
        }));
        let doc = TranscriptDocument::new(vec![transcript::user_message("original cache prefix", &[])]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_for_test(&cfg, files.clone(), doc, &cancel, &mut ignore);
        assert_eq!(runtime.run_loop().status, TurnStatus::Replied);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        assert_eq!(transport.refreshes.load(Ordering::SeqCst), 1);
        assert_eq!(*transport.failure.lock().unwrap(), None);
        assert!(
            runtime.last_cache_request.is_none(),
            "the prior prefix is released after tools finish"
        );
        let user = runtime
            .doc
            .items
            .iter()
            .position(|item| transcript::is_message(item, "user"))
            .expect("a user message");
        assert_eq!(transcript::text_of(&runtime.doc.items[user]), "external replacement");
        assert_eq!(load_run_state(&files).unwrap().cached_tokens, 2048);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_shell_call_needs_a_description() {
        assert!(check_description(&json!({"command": "x", "description": "Inspect files"})).is_ok());
        assert!(check_description(&json!({"command": "x"})).is_err());
        assert!(check_description(&json!({"command": "x", "description": "  "})).is_err());
    }

    struct FakeTransport {
        responses: std::sync::Mutex<Vec<String>>,
        calls: AtomicUsize,
    }

    impl barehand_http::Transport for FakeTransport {
        fn send(
            &self,
            _request: &HttpRequest,
            _cancel: &CancelToken,
            sink: &mut dyn ResponseSink,
        ) -> Result<(), HttpError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut queue = self.responses.lock().unwrap();
            let next = if queue.is_empty() {
                String::new()
            } else {
                queue.remove(0)
            };
            drop(queue);
            if next == "CONNECT" {
                return Err(HttpError::new(HttpErrorKind::Connect, "synthetic outage"));
            }
            if let Some(body) = next.strip_prefix("CTX ") {
                sink.on_head(400, &[("content-type".into(), "application/json".into())])?;
                sink.on_data(body.as_bytes())?;
                sink.on_end()?;
                return Ok(());
            }
            if let Some(rest) = next.strip_prefix("STATUS ") {
                let status: u16 = rest.trim().parse().unwrap_or(500);
                sink.on_head(status, &[("content-type".into(), "application/json".into())])?;
                sink.on_data(br#"{"error":{"message":"synthetic failure"}}"#)?;
                sink.on_end()?;
                return Ok(());
            }
            sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])?;
            sink.on_data(next.as_bytes())?;
            sink.on_end()
        }
    }

    fn temporary_session() -> (PathBuf, SessionFiles) {
        use std::sync::atomic::AtomicU64;
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "barehand-agent-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let files = SessionFiles::new(dir.clone());
        (dir, files)
    }

    fn offer_mock(cfg: &mut TurnConfig, name: &str) {
        cfg.tools.push(ToolSpec {
            name: name.into(),
            description: String::new(),
            parameters: json!({"type":"object"}),
        });
    }

    fn config(dir: &Path, transport: Arc<dyn barehand_http::Transport>) -> TurnConfig {
        let mut cfg = TurnConfig::base(
            dir.join("transcript.json"),
            dir.to_path_buf(),
            "test-session".into(),
            barehand_core::models::ApiStyle::Chat,
            "https://example.invalid/v1".into(),
            "test-model".into(),
            transport,
        );
        cfg.tools.push(barehand_provider::ToolSpec::shell(
            barehand_core::config::DEFAULT_TOOL_OUTPUT_SUGGESTION,
        ));
        cfg.context_window = Some(1_050_000);
        cfg.retry = RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
            retry_after_cap: Duration::from_millis(5),
            jitter: false,
        };
        cfg
    }

    /// The exact System Prompt the runtime derives for `cfg`, so a test can seed a transcript that
    /// the loop-top sync will then leave byte-for-byte alone.
    fn prompt_for(cfg: &TurnConfig) -> String {
        let context_size = prompt_window(cfg.context_window.unwrap_or(0));
        barehand_core::prompt::expand_prompt_for(
            &cfg.transcript_path.display().to_string(),
            &context_size,
            cfg.input_type,
        )
    }

    fn sse_chunks(parts: &[&str]) -> String {
        let mut out = String::new();
        for part in parts {
            out.push_str("data: ");
            out.push_str(part);
            out.push_str("\n\n");
        }
        out
    }

    /// A tool call that succeeds, as the chat dialect streams it.
    fn chat_tool_call(id: &str, name: &str, arguments: Value) -> String {
        sse_chunks(&[
            &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":arguments.to_string()}}]}}]}).to_string(),
            &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
            "[DONE]",
        ])
    }

    /// Runs a turn around `during_tool`, which plays the model editing the transcript.
    fn tool_round_around(during_tool: DuringTool) -> (TurnOutcome, TurnConfig, SessionFiles) {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                chat_tool_call("call_1", "rewrite", json!({"text": "closing"})),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        let transcript = cfg.transcript_path.clone();
        let seen = files.clone();
        offer_mock(&mut cfg, "rewrite");
        cfg.custom_tool = Some(Arc::new(move |_, args: &Value| {
            during_tool(&transcript, &seen);
            format!("edited: {args}")
        }));
        let doc = TranscriptDocument::new(vec![
            transcript::system_message("my prompt"),
            transcript::user_message("work", &[]),
        ]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_for_test(&cfg, files.clone(), doc, &cancel, &mut ignore);
        let outcome = runtime.run_loop();
        drop(runtime);
        (outcome, cfg, files)
    }

    #[test]
    fn a_save_that_cannot_write_reports_itself_and_leaves_the_previous_transcript_intact() {
        // A file that cannot be replaced (the shape a full disk, a refused permission or a
        // vanished folder all take) never reaches the rename, so the transcript keeps the bytes it
        // had and the turn names the file it could not write instead of carrying on half saved.
        let (outcome, cfg, files) = tool_round_around(Arc::new(|path: &Path, _| {
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(path, permissions).unwrap();
        }));
        assert_eq!(outcome.status, TurnStatus::Error);
        assert!(outcome.summary.contains("could not be saved"), "{}", outcome.summary);
        assert!(
            outcome.summary.contains(&cfg.transcript_path.display().to_string()),
            "the message names the file it could not write"
        );
        let saved = transcript::load(&cfg.transcript_path).unwrap();
        assert_eq!(saved.items.last().unwrap()["output"], TOOL_RESULT_PLACEHOLDER);
        // The tool did run and its result is in the journal; it was the save that failed.
        assert!(session::read_journal(&files).iter().any(|event| matches!(
            event,
            JournalEvent::ToolResult { id, .. } if id == "call_1"
        )),);
        let _ = std::fs::remove_dir_all(cfg.transcript_path.parent().unwrap());
    }

    #[test]
    fn appended_images_follow_the_current_call_and_result() {
        let (outcome, cfg, _) = tool_round_around(Arc::new(|path, _| {
            let mut doc = transcript::load(path).unwrap();
            let image = json!({"type":"message","role":"user","content":[
                {"type":"input_text","text":"long caption ".repeat(200)},
                {"type":"input_image","image_url":"data:image/png;base64,AAAA"}
            ]});
            doc.items.extend([image.clone(), image]);
            transcript::save(path, &doc).unwrap();
        }));
        assert_eq!(outcome.status, TurnStatus::Replied);
        let saved = transcript::load(&cfg.transcript_path).unwrap();
        let call = saved
            .items
            .iter()
            .position(|item| item["type"] == "function_call")
            .unwrap();
        assert_eq!(saved.items[call + 1]["type"], "function_call_output");
        assert!(saved.items[call + 2..call + 4].iter().all(image_message));
        let _ = std::fs::remove_dir_all(cfg.transcript_path.parent().unwrap());
    }

    #[test]
    fn a_transcript_replaced_during_a_tool_is_adopted_not_overwritten() {
        let doc = TranscriptDocument::new(vec![
            transcript::system_message("my prompt"),
            transcript::user_message("work", &[]),
        ]);
        let (outcome, cfg, files) = tool_round_around(Arc::new(move |path: &Path, _| {
            let mut edited = doc.clone();
            edited
                .items
                .push(transcript::user_message("a note from the model", &[]));
            transcript::save(path, &edited).unwrap();
        }));
        assert_eq!(outcome.status, TurnStatus::Replied);
        let saved = transcript::load(&cfg.transcript_path).unwrap();
        let texts: Vec<String> = saved.items.iter().map(transcript::text_of).collect();
        assert!(texts.iter().any(|text| text == "a note from the model"), "{texts:?}");
        assert!(texts.iter().any(|text| text == "done"), "{texts:?}");
        // The round's own items were written with the adopted note, not instead of it.
        assert!(saved.items.iter().any(|item| item["role"] == "assistant"), "{texts:?}");
        assert!(
            session::read_journal(&files)
                .iter()
                .any(|event| matches!(event, JournalEvent::Edit { .. }))
        );
        let _ = std::fs::remove_dir_all(cfg.transcript_path.parent().unwrap());
    }

    #[test]
    fn saving_a_transcript_that_has_not_changed_writes_nothing() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let doc = TranscriptDocument::new(vec![transcript::user_message("aaa", &[])]);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_for_test(&cfg, files, doc, &cancel, &mut ignore);
        runtime.save().unwrap();

        let before = current_stamp(&cfg.transcript_path).unwrap();
        runtime.save().unwrap();
        assert!(
            current_stamp(&cfg.transcript_path) == Some(before),
            "nothing was rewritten"
        );
        runtime.doc.items.push(transcript::user_message("bbb", &[]));
        runtime.save().unwrap();
        assert!(
            current_stamp(&cfg.transcript_path) != Some(before),
            "a real save replaces the file"
        );
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_final_reply_is_appended_metered_and_journaled() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
                r#"{"choices":[{"delta":{"content":"lo"},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":2}}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport.clone());
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "say hello".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        assert_eq!(outcome.final_text, "Hello");
        assert_eq!(outcome.model_calls, 1);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        assert_eq!(items[0]["role"], "system");
        assert!(
            transcript::all_system_text(&items)
                .is_some_and(|text| text.starts_with("You are an agent inside Barehand"))
        );
        assert_eq!(items[1]["role"], "user");
        assert_eq!(items[2]["role"], "assistant");
        assert_eq!(items[3]["role"], "developer");
        assert!(
            items[3]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("[Turn 1] Context ")
        );
        assert_eq!(session::load_run_state(&files).unwrap().turn_number, 1);
        let journal = session::read_journal(&files);
        assert!(journal.iter().any(|e| matches!(e, JournalEvent::User { .. })));
        assert!(
            journal
                .iter()
                .any(|e| matches!(e, JournalEvent::Assistant { text, .. } if text == "Hello"))
        );
        assert!(
            journal
                .iter()
                .any(|e| matches!(e, JournalEvent::TurnEnd { status, .. } if status == "replied"))
        );
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::TurnEnd {
                status: TurnStatus::Replied,
                ..
            }
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turn_meter_counts_only_uncached_input_since_the_previous_turn() {
        let (dir, files) = temporary_session();
        let reply = |input, cached| {
            sse_chunks(&[&json!({
            "choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":input, "prompt_tokens_details":{"cached_tokens":cached}, "completion_tokens":2}
        }).to_string(), "[DONE]"])
        };
        let cfg = config(
            &dir,
            Arc::new(FakeTransport {
                responses: std::sync::Mutex::new(vec![reply(100, 10), reply(120, 117), reply(140, 140)]),
                calls: AtomicUsize::new(0),
            }),
        );
        for (turn, delta) in [(1, 90), (2, 3), (3, 0)] {
            let start = Start::NewUser {
                text: "next".into(),
                images: Vec::new(),
            };
            let result = crate::run_turn(&cfg, start, &CancelToken::new(), &mut |_| {});
            assert_eq!(result.status, TurnStatus::Replied, "{}", result.summary);
            let doc = transcript::load(&cfg.transcript_path).unwrap();
            let meter = transcript::message_text(doc.items.last().unwrap());
            assert!(meter.starts_with(&format!("[Turn {turn}] Context ")), "{meter}");
            assert!(meter.contains(&format!(" · Uncached {delta} · Out 2 · ")), "{meter}");
        }
        let state = session::load_run_state(&files).unwrap();
        assert_eq!((state.input_tokens, state.cached_tokens), (360, 267));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_counter_file_recovers_previous_outputs_and_turn_numbers() {
        let (dir, files) = temporary_session();
        let doc = transcript::TranscriptDocument::new(vec![
            transcript::developer_note("[Turn 4] Context 20% · Uncached 1.0k · Out 5 · Elapsed 0:01"),
            transcript::user_message("old question", &[]),
            transcript::assistant_message("old answer"),
        ]);
        std::fs::write(dir.join("transcript.json"), transcript::encode(&doc)).unwrap();
        std::fs::create_dir_all(files.outputs()).unwrap();
        let previous_output = files.outputs().join("t007_c01.txt");
        std::fs::write(&previous_output, "keep this output").unwrap();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "new question".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let state = session::load_run_state(&files).unwrap();
        assert_eq!(
            state.turns, 8,
            "the next model call follows the recovered output numbering"
        );
        assert_eq!(state.turn_number, 5, "the next turn follows the transcript meter");
        assert_eq!(std::fs::read_to_string(previous_output).unwrap(), "keep this output");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_finished_turn_marks_its_saved_state_current_for_the_next_turn() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "new question".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let saved = load_run_state(&files).unwrap().checkpoint.unwrap();
        assert_eq!(Some(saved), run_checkpoint(&files));
        std::fs::create_dir_all(files.outputs()).unwrap();
        std::fs::write(files.outputs().join("t007_c01.txt"), b"preserve").unwrap();
        let updated = run_checkpoint(&files).unwrap();
        assert_ne!(saved, updated, "output numbering changed");
        let bytes = std::fs::read(files.journal()).unwrap();
        barehand_core::paths::atomic_write(&files.journal(), &bytes).unwrap();
        let replaced = run_checkpoint(&files).unwrap();
        assert_ne!(updated.journal_id, replaced.journal_id);
        // Any later journal append invalidates the marker and restores the full recovery path.
        session::append_journal(
            &files,
            &JournalEvent::TurnEnd {
                status: "note".into(),
                summary: String::new(),
                ts: 1.0,
            },
        )
        .unwrap();
        assert_ne!(Some(replaced), run_checkpoint(&files));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_turn_cannot_overwrite_a_live_sessions_transcript() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: Default::default(),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport.clone());
        let locked = barehand_core::journal::Journal::open_protected(&files.journal()).unwrap();
        let original = br#"{"items":[]}"#;
        std::fs::write(&cfg.transcript_path, original).unwrap();
        let result = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "second".into(),
                images: vec![],
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(result.status, TurnStatus::Error);
        assert!(result.summary.contains("journal"));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read(&cfg.transcript_path).unwrap(), original);
        assert!(!files.state_meta().exists());
        drop(locked);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn setup_failure_or_cancellation_keeps_the_input_and_never_sends_a_request() {
        for interrupt in [false, true] {
            let (dir, files) = temporary_session();
            let transport = Arc::new(FakeTransport {
                responses: std::sync::Mutex::default(),
                calls: AtomicUsize::new(0),
            });
            let mut cfg = config(&dir, transport.clone());
            cfg.setup = Some(Arc::new(move |cfg, cancel| {
                let doc = transcript::load(&cfg.transcript_path).unwrap();
                assert_eq!(doc.items.last(), Some(&transcript::user_message("keep me", &[])));
                if interrupt {
                    cancel.cancel();
                }
                Err("synthetic authentication failure".into())
            }));
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "keep me".into(),
                    images: Vec::new(),
                },
                &CancelToken::new(),
                &mut |event| {
                    assert!(!matches!(
                        event,
                        AgentEvent::TurnStarted { .. } | AgentEvent::Retrying { .. }
                    ))
                },
            );
            assert_eq!(
                outcome.status,
                if interrupt {
                    TurnStatus::Interrupted
                } else {
                    TurnStatus::Error
                }
            );
            assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
            let journal = session::read_journal(&files);
            assert_eq!(
                journal
                    .iter()
                    .filter(|e| matches!(e, JournalEvent::User { text, .. } if text == "keep me"))
                    .count(),
                1
            );
            assert!(matches!(journal.last(), Some(JournalEvent::TurnEnd { .. })));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn unsafe_tool_batches_are_metered_but_never_dispatched_or_saved() {
        for batch in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"t","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"length"}],"usage":{"prompt_tokens":17,"completion_tokens":7}}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"t","function":{"name":"lookup","arguments":"{}"}},{"index":1,"id":"t","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"completion_tokens":7}}"#,
        ] {
            let (dir, files) = temporary_session();
            let response = sse_chunks(&[batch, "[DONE]"]);
            let transport = Arc::new(FakeTransport {
                responses: Mutex::new(vec![response]),
                calls: AtomicUsize::new(0),
            });
            let mut cfg = config(&dir, transport.clone());
            cfg.custom_tool = Some(Arc::new(|_, _| panic!("unexpected tool execution")));
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "test".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |event| assert!(!matches!(event, AgentEvent::ToolCall { .. })),
            );
            assert_eq!(outcome.status, TurnStatus::Error);
            assert_eq!(outcome.model_calls, 1);
            assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
            assert_eq!(load_run_state(&files).unwrap().output_tokens, 7);
            let doc = transcript::load(&cfg.transcript_path).unwrap();
            assert!(!doc.items.iter().any(|item| item.get("call_id").is_some()));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn cancellation_during_tool_notification_stops_before_custom_dispatch() {
        let (dir, _) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: Mutex::new(vec![chat_tool_call("a", "lookup", json!({}))]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.custom_tool = Some(Arc::new(|_, _| panic!("dispatch after cancellation")));
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "test".into(),
                images: vec![],
            },
            &cancel,
            &mut |event| {
                if matches!(event, AgentEvent::ToolCall { .. }) {
                    cancel.cancel();
                }
            },
        );
        assert_eq!(outcome.status, TurnStatus::Interrupted);
        let doc = transcript::load(&cfg.transcript_path).unwrap();
        assert_eq!(doc.items.last().unwrap()["output"], TOOL_RESULT_PLACEHOLDER);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn context_and_policy_http_400_errors_do_not_undo_an_edit() {
        for kind in [ProviderErrorKind::ContextLength, ProviderErrorKind::Refusal] {
            let error = ProviderError::new(kind, "not an edit failure").with_status(400);
            assert!(!is_transcript_edit_rejection(&error));
        }
        assert!(is_transcript_edit_rejection(
            &ProviderError::new(ProviderErrorKind::InvalidRequest, "invalid type: input[0].content").with_status(400)
        ));
        assert!(!is_transcript_edit_rejection(
            &ProviderError::new(ProviderErrorKind::InvalidRequest, "bad request").with_status(400)
        ));
    }

    #[test]
    fn a_retryable_error_is_retried_and_partial_output_belongs_to_the_failed_attempt() {
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                "STATUS 503".into(),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        let setups = Arc::new(AtomicUsize::new(0));
        let count = setups.clone();
        cfg.setup = Some(Arc::new(move |_, _| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }));
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "retry".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        assert_eq!(outcome.final_text, "ok");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        assert_eq!(setups.load(Ordering::SeqCst), 1);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, AgentEvent::TurnStarted { .. }))
                .count(),
            1
        );
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Retrying { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_gateway_replies_get_at_most_one_configured_retry() {
        for (limit, expected) in [(0, 1), (5, 2)] {
            let (dir, _files) = temporary_session();
            let transport = Arc::new(FakeTransport {
                responses: std::sync::Mutex::new(vec!["data: invalid\n\n".to_owned(); 3]),
                calls: AtomicUsize::new(0),
            });
            let mut cfg = config(&dir, transport.clone());
            cfg.request_max_retries = Some(limit);
            cfg.stream_max_retries = Some(5);
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "retry".into(),
                    images: Vec::new(),
                },
                &CancelToken::new(),
                &mut |_| {},
            );
            assert_eq!(outcome.status, TurnStatus::Error);
            assert_eq!(transport.calls.load(Ordering::SeqCst), expected);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn request_retry_limit_is_separate_from_stream_retries() {
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec!["STATUS 503".into()]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.request_max_retries = Some(0);
        cfg.stream_max_retries = Some(1);
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "retry".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Error);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert!(!events.iter().any(|event| matches!(event, AgentEvent::Retrying { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn anthropic_stream_failures_only_replay_discardable_output_within_the_stream_limit() {
        let partial = sse_chunks(&[r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"half"}}"#]);
        let busy = format!(
            "{partial}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"api_error\",\"message\":\"busy\"}}}}\n\n"
        );
        let plain = format!("{partial}event: error\ndata: gateway busy\n\n");
        let permanent = busy.replace("api_error", "invalid_request_error");
        let ok = sse_chunks(&[
            r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}"#,
            r#"{"type":"message_stop"}"#,
        ]);
        for (fault, resettable, retries, success) in [
            ("", false, 1, true),
            (&busy, true, 1, true),
            (&plain, true, 1, true),
            (&busy, false, 1, false),
            (&permanent, true, 1, false),
            (&busy, true, 0, false),
            (&partial, true, 1, false),
        ] {
            let (dir, files) = temporary_session();
            let transport = Arc::new(FakeTransport {
                responses: std::sync::Mutex::new(vec![fault.to_owned(), ok.clone()]),
                calls: AtomicUsize::new(0),
            });
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Anthropic;
            cfg.resettable_stream = resettable;
            cfg.request_max_retries = Some(0);
            cfg.stream_max_retries = Some(retries);
            let mut output = String::new();
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "test".into(),
                    images: Vec::new(),
                },
                &CancelToken::new(),
                &mut |event| match event {
                    AgentEvent::Retrying { .. } => output.clear(),
                    AgentEvent::TextDelta { text } => output.push_str(&text),
                    _ => {}
                },
            );
            assert_eq!(
                outcome.status == TurnStatus::Replied,
                success,
                "{fault}: {}",
                outcome.summary
            );
            assert_eq!(transport.calls.load(Ordering::SeqCst), 1 + usize::from(success));
            if success {
                assert_eq!(output, "ok");
            }
            assert!(
                !session::read_journal(&files)
                    .iter()
                    .any(|event| matches!(event, JournalEvent::Assistant { text, .. } if text.contains("half")))
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_truncated_stream_uses_the_stream_retry_limit() {
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                sse_chunks(&[r#"{"choices":[{"delta":{"role":"assistant"}}]}"#]),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.request_max_retries = Some(0);
        cfg.stream_max_retries = Some(1);
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "retry".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        assert_eq!(outcome.final_text, "ok");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        assert!(events.iter().any(|event| matches!(event, AgentEvent::Retrying { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retry_budget_stops_before_a_wait_that_exceeds_it() {
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                "STATUS 503".into(),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        for (input, expected) in [
            (None, None),
            (Some(0.25), Some(Duration::from_millis(250))),
            (Some(90_000.0), Some(Duration::from_secs(90_000))),
            (Some(f64::MAX), Some(Duration::MAX)),
            (Some(0.0), Some(Duration::ZERO)),
        ] {
            cfg.set_network_limits(3, 3, 10_000, input, false);
            assert_eq!(cfg.retry_budget, expected);
        }
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "retry".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Error);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert!(!events.iter().any(|event| matches!(event, AgentEvent::Retrying { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_remote_connection_failure_can_wait_for_the_network() {
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                "CONNECT".into(),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.request_max_retries = Some(0);
        cfg.stream_max_retries = Some(0);
        cfg.unbounded_connection_retries = true;
        cfg.connection_retry_base_delay = Duration::from_millis(1);
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "retry".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        assert_eq!(outcome.final_text, "ok");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        assert!(events.iter().any(|event| matches!(event, AgentEvent::Retrying { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_local_connection_failure_keeps_the_bounded_retry_limit() {
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                "CONNECT".into(),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.base_url = "http://127.0.0.1:11434/v1".into();
        cfg.request_max_retries = Some(0);
        cfg.stream_max_retries = Some(0);
        cfg.unbounded_connection_retries = true;
        cfg.connection_retry_base_delay = Duration::from_millis(1);
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "retry".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Error);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert!(!events.iter().any(|event| matches!(event, AgentEvent::Retrying { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connection_retry_locality_uses_the_effective_url_override() {
        for local in [true, false] {
            let (dir, _) = temporary_session();
            let transport = Arc::new(FakeTransport {
                responses: std::sync::Mutex::new(vec![
                    "CONNECT".into(),
                    sse_chunks(&[
                        r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                        "[DONE]",
                    ]),
                ]),
                calls: AtomicUsize::new(0),
            });
            let mut cfg = config(&dir, transport.clone());
            cfg.base_url = if local {
                "https://remote.example/v1"
            } else {
                "http://localhost/v1"
            }
            .into();
            cfg.url = Some(
                if local {
                    "http://127.0.0.2:8000/v1/chat/completions"
                } else {
                    "https://remote.example/v1/chat/completions"
                }
                .into(),
            );
            cfg.request_max_retries = Some(0);
            cfg.stream_max_retries = Some(0);
            cfg.unbounded_connection_retries = true;
            cfg.connection_retry_base_delay = Duration::from_millis(1);
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "retry".into(),
                    images: Vec::new(),
                },
                &CancelToken::new(),
                &mut |_| {},
            );
            assert_eq!(transport.calls.load(Ordering::SeqCst), if local { 1 } else { 2 });
            assert_eq!(
                outcome.status,
                if local { TurnStatus::Error } else { TurnStatus::Replied }
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_custom_tool_call_is_dispatched_and_its_text_reaches_the_transcript() {
        let (dir, _files) = temporary_session();
        let first = sse_chunks(&[
            &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_mcp","function":{"name":"mcp_echo_echo","arguments":"{\"text\":\"hi\"}"}}]}}]}).to_string(),
            &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
            "[DONE]",
        ]);
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                first,
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.tools = vec![ToolSpec {
            name: "mcp_echo_echo".into(),
            description: "Echo the given text.".into(),
            parameters: json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        }];
        cfg.custom_tool = Some(Arc::new(|name: &str, args: &Value| {
            format!(
                "custom {name}: {}",
                args.get("text").and_then(Value::as_str).unwrap_or("")
            )
        }));
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "use the server".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        assert_eq!(outcome.final_text, "done");
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let call = items.iter().find(|i| i["type"] == "function_call").expect("call item");
        assert_eq!(call["name"], "mcp_echo_echo");
        let output = items
            .iter()
            .find(|i| i["type"] == "function_call_output")
            .expect("output item");
        let text = output["output"].as_str().unwrap();
        assert!(text.contains("custom mcp_echo_echo: hi"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_base_urls_are_recognised() {
        assert!(is_local_base_url("http://localhost:11434/v1"));
        assert!(is_local_base_url("http://127.0.0.1:8080/v1"));
        assert!(is_local_base_url("https://[::1]:443/v1"));
        assert!(!is_local_base_url("https://api.openai.com/v1"));
    }

    #[test]
    fn a_tool_call_is_executed_and_its_result_reaches_the_transcript() {
        let Some(engine) = barehand_shell::registry().resolve_default().cloned() else {
            eprintln!("skipped: no PowerShell installed");
            return;
        };
        let (dir, _files) = temporary_session();
        let first = sse_chunks(&[
                    &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"shell","arguments":"{\"command\":\"Write-Output 'tool-ok'; exit 3\",\"description\":\"Print a test line\"}"}}]}}]}).to_string(),
                    &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
                    "[DONE]",
                ]);
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                first,
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.engine = Some(engine);
        cfg.token_estimation = TokenEstimation::Fast;
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "run it".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        assert_eq!(outcome.final_text, "done");
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let prompt = items[0]["content"][0]["text"].as_str().unwrap_or_default();
        assert!(
            prompt.contains("Tool: shell with `barehand -h`, when available."),
            "the prompt names the shell tool and the help suggestion: {prompt}"
        );
        let call = items.iter().find(|i| i["type"] == "function_call").expect("call item");
        assert_eq!(call["name"], "shell");
        let output = items
            .iter()
            .find(|i| i["type"] == "function_call_output")
            .expect("output item");
        let text = output["output"].as_str().unwrap();
        assert!(text.contains("tool-ok"), "{text}");
        assert!(
            text.contains(&format!(
                "\n[exit 3, {}tok, ",
                cfg.token_estimation.item(output).tokens()
            )),
            "{text}"
        );
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn terminal_edits_reach_the_live_card_model_and_saved_output() {
        use barehand_shell::{SharedOutput, SharedShell, ShellResult};
        struct Redraw;
        impl SharedShell for Redraw {
            fn run(
                &self,
                _: &str,
                _: &CancelToken,
                send: &mut dyn FnMut(SharedOutput<'_>),
            ) -> Result<ShellResult, ShellError> {
                for (reset, history, screen) in [
                    (false, "stale\n", "10%"),
                    (false, "", ""),
                    (true, "new\n", "机"),
                    (false, "", "极"),
                    (false, "极", ""),
                ] {
                    send(SharedOutput { reset, history, screen });
                }
                Ok(ShellResult {
                    exit_code: Some(0),
                    killed: false,
                    cancelled: false,
                    duration: Duration::ZERO,
                    output_bytes: 0,
                })
            }
        }
        let (dir, files) = temporary_session();
        let mut cfg = config(
            &dir,
            Arc::new(FakeTransport {
                responses: std::sync::Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
            }),
        );
        cfg.engine = barehand_shell::registry().resolve_default().cloned();
        cfg.shared_shell = Some(Arc::new(Redraw));
        let cancel = CancelToken::new();
        let mut screen = String::new();
        let mut frames = Vec::new();
        let mut emit = |event| {
            if let AgentEvent::ToolOutput { replace_from, text, .. } = event {
                screen.truncate(replace_from.unwrap());
                screen.push_str(&text);
                frames.push(screen.clone());
            }
        };
        let doc = TranscriptDocument::new(Vec::new());
        let mut rt = runtime_for_test(&cfg, files, doc, &cancel, &mut emit);
        let run = rt.run_shell("test", &json!({"command":"run", "description":"Test progress"}), 0, 1);
        assert_eq!(frames, ["stale\n10%", "stale\n", "new\n机", "new\n极"]);
        assert!(run.result.starts_with("new\n极\n"), "{}", run.result);
        assert_eq!(
            std::fs::read_to_string(dir.join(run.output_path.unwrap())).unwrap(),
            "$ run\nnew\n极"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hooks_can_block_a_shell_call_and_observe_a_completed_one() {
        let Some(engine) = barehand_shell::registry().resolve_default().cloned() else {
            eprintln!("skipped: no PowerShell installed");
            return;
        };
        let (dir, _files) = temporary_session();
        let tool_call = |id: &str, command: &str| {
            sse_chunks(&[
                &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":"shell","arguments":json!({"command": command, "description": "Hook test"}).to_string()}}]}}]}).to_string(),
                &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
                "[DONE]",
            ])
        };
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                tool_call("call_allowed", "Write-Output 'allowed'; exit 3"),
                tool_call("call_blocked", "Write-Output 'should-not-run'"),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.engine = Some(engine);
        let pre_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let pre_seen_for_hook = Arc::clone(&pre_seen);
        cfg.pre_bash_hook = Some(Arc::new(move |command: &str| {
            pre_seen_for_hook.lock().unwrap().push(command.to_owned());
            command.contains("should-not-run").then(|| "not today".to_owned())
        }));
        let post_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let post_seen_for_hook = Arc::clone(&post_seen);
        cfg.post_bash_hook = Some(Arc::new(move |command: &str, exit_code: i32, _duration_s: f64| {
            post_seen_for_hook.lock().unwrap().push((command.to_owned(), exit_code));
        }));
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "run both".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let outputs: Vec<&str> = items
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .filter_map(|item| item["output"].as_str())
            .collect();
        assert_eq!(outputs.len(), 2);
        assert!(outputs.iter().any(|text| text.contains("allowed")), "{outputs:?}");
        assert!(
            outputs.iter().any(|text| text.contains("blocked by hook: not today")),
            "{outputs:?}"
        );
        assert_eq!(pre_seen.lock().unwrap().len(), 2, "both commands reach pre_bash");
        let post = post_seen.lock().unwrap();
        assert_eq!(post.len(), 1, "the blocked command did not run");
        assert!(post[0].0.contains("allowed"));
        assert_eq!(post[0].1, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shell_tool_uses_the_environment_policy() {
        let Some(engine) = barehand_shell::registry().resolve_default().cloned() else {
            eprintln!("skipped: no PowerShell installed");
            return;
        };
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                sse_chunks(&[
                    &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_env","function":{"name":"shell","arguments":json!({"command": "Write-Output \"value=$env:BAREHAND_POLICY_TEST\"", "description": "Read the policy value"}).to_string()}}]}}]}).to_string(),
                    &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
                    "[DONE]",
                ]),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.engine = Some(engine);
        cfg.shell_env_policy = Some(barehand_core::config::ShellEnvironmentPolicy {
            set: std::collections::BTreeMap::from([("BAREHAND_POLICY_TEST".into(), "from-policy".into())]),
            ..barehand_core::config::ShellEnvironmentPolicy::default()
        });
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "read the variable".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let output = items
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .and_then(|item| item["output"].as_str())
            .expect("tool output");
        assert!(output.contains("value=from-policy"), "{output}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_custom_system_prompt_is_replaced_by_the_derived_one() {
        let (dir, _files) = temporary_session();
        std::fs::write(
            dir.join("transcript.json"),
            serde_json::to_vec(
                &json!({"items":[transcript::system_message("my own prompt"), transcript::user_message("hi", &[])]}),
            )
            .unwrap(),
        )
        .unwrap();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"x"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let cancel = CancelToken::new();
        let _ = crate::run_turn(&cfg, Start::Existing, &cancel, &mut |_| {});
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let prompt = transcript::all_system_text(&items).expect("one system prompt");
        assert!(prompt.starts_with("You are an agent inside Barehand"));
        assert!(!prompt.contains("my own prompt"));
        assert_eq!(items.iter().filter(|i| transcript::is_message(i, "system")).count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_context_overflow_is_named_not_retried_forever() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                r#"CTX {"error":{"message":"This model's maximum context length is 128000 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#.into(),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.context_window = Some(128_000);
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "hi".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::ContextFull);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert!(outcome.summary.contains("128K"));
        assert!(outcome.summary.contains("unchanged"));
        let journal = session::read_journal(&files);
        assert!(journal.iter().any(|event| matches!(
            event,
            JournalEvent::TurnEnd { status, .. } if status == "context_full"
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_over_window_transcript_stops_before_any_request() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.context_window = Some(1);
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "hi".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::ContextFull);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
        assert!(outcome.summary.contains("Nothing was sent"));
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        assert!(items.iter().any(|item| transcript::is_message(item, "user")));
        assert!(!items.iter().any(|item| transcript::is_message(item, "assistant")));
        let journal = session::read_journal(&files);
        assert!(journal.iter().any(|event| matches!(
            event,
            JournalEvent::TurnEnd { status, .. } if status == "context_full"
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_model_without_a_context_window_cannot_start_a_turn() {
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.context_window = None;
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "hi".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Error);
        assert!(outcome.summary.contains("no context window"));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    const TRIMMED_FIRST_OUTPUT: &str = "[exit 0, 35013tok, 0.1s] see journal.jsonl";

    fn tool_history_for_context_test() -> Vec<serde_json::Value> {
        let mut items = vec![transcript::user_message("old work", &[])];
        for index in 0..4 {
            let id = format!("call_{index}");
            let command = if index == 0 {
                "x".repeat(100_000)
            } else {
                "short command".to_owned()
            };
            items.push(transcript::function_call(
                &id,
                "shell",
                &json!({"command": command, "description": format!("Command {index}")}).to_string(),
            ));
            let mut output = if index == 0 {
                "output ".repeat(20_000)
            } else {
                "short output".to_owned()
            };
            output.push('\n');
            TokenEstimation::Fast.append_exit(&mut output, Some(index), Duration::from_millis(100));
            items.push(transcript::function_call_output(&id, &output));
        }
        items
    }

    #[test]
    fn working_trim_is_acknowledged_once_on_stop_or_unwind() {
        for panic in [false, true] {
            let (dir, _) = temporary_session();
            let (transport, _) = scripted(Vec::<String>::new());
            let mut cfg = config(&dir, transport);
            let mut history = tool_history_for_context_test();
            // Five batches, with a multi-call batch and out-of-order meter notes.
            let mut last = history[7..9].to_vec();
            for item in &mut last {
                item["call_id"] = "fifth".into();
            }
            history.extend(last);
            let mut pair = history[9..11].to_vec();
            for item in &mut pair {
                item["call_id"] = "parallel".into();
            }
            history.insert(10, pair.remove(0));
            history.extend(pair);
            let newest = transcript::developer_note(&transcript::meter_note(MeterKind::Turn(8), 300, 1000, 12, 3, 2.0));
            let older = transcript::developer_note(&transcript::meter_note(MeterKind::Turn(7), 200, 1000, 10, 2, 1.0));
            history.extend([newest.clone(), older.clone()]);
            transcript::save(
                &cfg.transcript_path,
                &transcript::TranscriptDocument::new(history.clone()),
            )
            .unwrap();
            let requests = crate::TrimRequests::default();
            cfg.trim_requests = Some(requests.clone());
            let queue = requests.clone();
            cfg.setup = Some(Arc::new(move |_, cancel| {
                assert!(queue.request());
                if panic {
                    panic!("simulated setup panic");
                }
                cancel.cancel();
                Err("stopped".into())
            }));
            let mut results = Vec::new();
            let mut emit = |event| {
                if let AgentEvent::ContextTrimmed(result) = event {
                    results.push(result)
                }
            };
            let turn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::run_turn(
                    &cfg,
                    Start::NewUser {
                        text: "stop".into(),
                        images: vec![],
                    },
                    &CancelToken::new(),
                    &mut emit,
                )
            }));
            if let Some(receipt) = requests.close_unserved() {
                emit(receipt);
            }
            assert_eq!(turn.is_err(), panic);
            let saved = transcript::load(&cfg.transcript_path).unwrap().items;
            // Setup may prepend its own environment note. Anchor the protected
            // region at the first original call, not at a fixed document offset.
            let first = saved
                .iter()
                .position(|item| item.get("call_id") == history[1].get("call_id"))
                .unwrap();
            let batches = &saved[first..first + 12];
            if panic {
                assert!(matches!(results.as_slice(), [Err(_)]));
                assert_eq!(batches, &history[1..13]);
            } else {
                assert_eq!(results, [Ok(true)]);
                assert!(saved.contains(&newest) && !saved.contains(&older));
                assert_eq!(&batches[4..], &history[5..13]);
                assert_eq!(batches[1]["output"], TRIMMED_FIRST_OUTPUT);
                assert_eq!(batches[3]["output"], "[exit 1, 15tok, 0.1s] see journal.jsonl");
            }
            assert!(requests.close_unserved().is_none());
            assert!(!requests.request());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn final_trim_is_not_lost_if_the_write_unwinds() {
        let requests = crate::TrimRequests::default();
        assert!(requests.request() && requests.begin_trim(true));
        assert!(!requests.request());
        assert!(matches!(
            requests.close_unserved(),
            Some(AgentEvent::ContextTrimmed(Err(_)))
        ));
        assert!(requests.close_unserved().is_none());
    }

    #[test]
    fn working_trim_waits_for_the_tool_batch_and_reaches_the_next_request() {
        let (dir, _) = temporary_session();
        let call = sse_chunks(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_live","function":{"name":"echo","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let (transport, _) = scripted(vec![call, plain_reply()]);
        let mut cfg = config(&dir, transport.clone());
        let requests = crate::TrimRequests::default();
        cfg.trim_requests = Some(requests.clone());
        cfg.tools = vec![ToolSpec {
            name: "echo".into(),
            description: "Echo".into(),
            parameters: json!({"type":"object"}),
        }];
        let controls = requests.clone();
        cfg.custom_tool = Some(Arc::new(move |_: &str, _: &Value| {
            assert!(controls.request());
            assert!(!controls.request());
            "the complete tool output".into()
        }));
        let history = tool_history_for_context_test();
        transcript::save(&cfg.transcript_path, &TranscriptDocument::new(history.clone())).unwrap();
        let mut results = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "continue".into(),
                images: vec![],
            },
            &CancelToken::new(),
            &mut |event| {
                if let AgentEvent::ContextTrimmed(result) = event {
                    results.push(result);
                }
            },
        );
        assert_eq!(outcome.status, TurnStatus::Replied, "{}", outcome.summary);
        assert_eq!(results, [Ok(true)]);
        assert!(!requests.request());
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 2);
        assert!(request_has_tool_output(
            &bodies[0],
            history[2]["output"].as_str().unwrap()
        ));
        assert!(request_has_tool_output(&bodies[1], TRIMMED_FIRST_OUTPUT));
        assert!(request_has_tool_output(&bodies[1], "the complete tool output"));
        let mut saved = transcript::load(&cfg.transcript_path).unwrap().items;
        assert!(saved.iter().any(|item| item["output"] == "the complete tool output"));
        assert!(saved.iter().any(|item| item["output"] == TRIMMED_FIRST_OUTPUT));
        assert!(transcript::trim_context(&mut saved).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn queued_trim_stop_and_restart_preserve_journal_tail_and_the_latest_external_edit() {
        for during_tool in [false, true] {
            let (dir, files) = temporary_session();
            let response = if during_tool {
                chat_tool_call("running", "work", json!({}))
            } else {
                plain_reply()
            };
            let (transport, _) = scripted(vec![response, plain_reply()]);
            let mut cfg = config(&dir, transport.clone());
            let requests = crate::TrimRequests::default();
            cfg.trim_requests = Some(requests.clone());
            let initial = TranscriptDocument::new(tool_history_for_context_test());
            transcript::save(&cfg.transcript_path, &initial).unwrap();
            transcript::save(&files.accepted_transcript(), &initial).unwrap();
            let cancel = CancelToken::new();
            let mut results = vec![];
            let mut interrupted = false;
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "interrupt here".into(),
                    images: vec![],
                },
                &cancel,
                &mut |event| {
                    if !interrupted
                        && matches!(
                            (&event, during_tool),
                            (AgentEvent::TextDelta { .. }, false) | (AgentEvent::ToolCall { .. }, true)
                        )
                    {
                        assert!(requests.request());
                        let mut external = transcript::load(&cfg.transcript_path).unwrap();
                        external.items.push(transcript::user_message("external marker", &[]));
                        transcript::save(&cfg.transcript_path, &external).unwrap();
                        interrupted = true;
                        cancel.cancel();
                    }
                    if let AgentEvent::ContextTrimmed(result) = event {
                        results.push(result);
                    }
                },
            );
            assert_eq!(outcome.status, TurnStatus::Interrupted, "tool={during_tool}");
            assert_eq!(results, [Ok(true)], "tool={during_tool}");
            assert!(requests.close_unserved().is_none());
            let journal = session::read_journal(&files);
            // A closing trim may journal the adopted edit after TurnEnd.
            let lifecycle: Vec<_> = journal
                .iter()
                .filter(|e| matches!(e, JournalEvent::Interrupt { .. } | JournalEvent::TurnEnd { .. }))
                .collect();
            assert!(matches!(
                lifecycle.as_slice(),
                [JournalEvent::Interrupt { .. }, JournalEvent::TurnEnd { .. }]
            ));
            assert!(edit_tail_path(&files).exists());
            let mut next = config(&dir, transport.clone());
            next.trim_requests = Some(Default::default());
            let resumed = crate::run_turn(
                &next,
                Start::NewUser {
                    text: "resume".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |e| assert!(!matches!(e, AgentEvent::ContextTrimmed(_))),
            );
            assert_eq!(resumed.status, TurnStatus::Replied);
            let bodies = transport.bodies();
            assert_eq!(bodies.len(), 2);
            let texts = request_user_texts(&bodies[1]);
            for text in ["interrupt here", "external marker", "resume"] {
                assert_eq!(texts.iter().filter(|s| s.as_str() == text).count(), 1, "{text}");
            }
            assert!(!edit_tail_path(&files).exists());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn working_trim_at_final_reply_is_not_lost_or_forwarded_to_the_next_turn() {
        let (dir, _) = temporary_session();
        let (transport, _) = scripted(vec![plain_reply()]);
        let mut cfg = config(&dir, transport);
        let requests = crate::TrimRequests::default();
        cfg.trim_requests = Some(requests.clone());
        transcript::save(
            &cfg.transcript_path,
            &TranscriptDocument::new(tool_history_for_context_test()),
        )
        .unwrap();
        let mut results = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "finish".into(),
                images: vec![],
            },
            &CancelToken::new(),
            &mut |event| match event {
                AgentEvent::TurnEnd { .. } => assert!(requests.request()),
                AgentEvent::ContextTrimmed(result) => results.push(result),
                _ => {}
            },
        );
        assert_eq!(outcome.status, TurnStatus::Replied, "{}", outcome.summary);
        assert_eq!(results, [Ok(true)]);
        assert!(!requests.request());
        let saved = transcript::load(&cfg.transcript_path).unwrap();
        assert!(saved.items.iter().any(|item| item["output"] == TRIMMED_FIRST_OUTPUT));
        assert!(saved.items.iter().any(|item| transcript::text_of(item) == "reply"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn working_trim_conflict_leaves_both_revisions_intact() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(vec![plain_reply()]);
        let cfg = config(&dir, transport);
        let doc = TranscriptDocument::new(tool_history_for_context_test());
        let cancel = CancelToken::new();
        let mut emit = |_| {};
        let mut runtime = runtime_on_saved_transcript(&cfg, &files, &doc, &cancel, &mut emit);
        let other = TranscriptDocument::new(vec![transcript::user_message("edited", &[])]);
        transcript::save(&cfg.transcript_path, &other).unwrap();
        assert!(runtime.manual_trim().is_err());
        assert_eq!(runtime.doc, doc);
        assert_eq!(transcript::load(&cfg.transcript_path).unwrap(), other);
        assert!(!runtime.edited_pending);
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn working_trim_early_failure_acknowledges_and_closes_requests() {
        let (dir, _) = temporary_session();
        let (transport, _) = scripted(vec![plain_reply()]);
        let mut cfg = config(&dir, transport);
        let requests = crate::TrimRequests::default();
        cfg.trim_requests = Some(requests.clone());
        assert!(requests.request());
        let mut results = Vec::new();
        crate::run_turn(
            &cfg,
            Start::NewUser {
                text: String::new(),
                images: vec![],
            },
            &CancelToken::new(),
            &mut |event| {
                if let AgentEvent::ContextTrimmed(result) = event {
                    results.push(result);
                }
            },
        );
        assert!(matches!(results.as_slice(), [Err(_)]));
        assert!(!requests.request());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_full_context_summarizes_old_tool_calls_in_the_transcript_but_not_the_journal() {
        let (dir, files) = temporary_session();
        let items = tool_history_for_context_test();
        let before = TokenEstimation::default().items(&items).tokens();
        let mut summarized = items.clone();
        assert!(transcript::trim_context(&mut summarized).is_some());
        let after = TokenEstimation::default().items(&summarized).tokens();
        assert!(before > after + 10_000, "before={before} after={after}");
        transcript::save(
            &dir.join("transcript.json"),
            &transcript::TranscriptDocument::new(items),
        )
        .unwrap();
        session::append_journal(
            &files,
            &JournalEvent::ToolCall {
                id: "call_0".into(),
                tool: "shell".into(),
                args: json!({"command": "full command", "description": "Command 0"}),
                ts: 1.0,
            },
        )
        .unwrap();
        session::append_journal(
            &files,
            &JournalEvent::ToolResult {
                sleep_end: None,
                id: "call_0".into(),
                tool: "shell".into(),
                exit_code: Some(0),
                killed: false,
                duration_s: 0.1,
                chars: 11,
                output_path: None,
                result: "full old result".into(),
                ts: 1.1,
            },
        )
        .unwrap();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.context_window = Some((before - 1) as u32);
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "continue".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let first_call = items
            .iter()
            .find(|item| item["type"] == "function_call" && item["call_id"] == "call_0")
            .unwrap();
        let arguments: serde_json::Value = serde_json::from_str(first_call["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments["command"], "[summarized] Command 0");
        let outputs: Vec<_> = items
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .collect();
        assert_eq!(outputs[0]["output"], TRIMMED_FIRST_OUTPUT);
        for output in &outputs[1..] {
            assert!(output["output"].as_str().unwrap().contains("short output"));
        }
        let journal = session::read_journal(&files);
        assert!(
            !journal.iter().any(|event| matches!(event, JournalEvent::Edit { .. })),
            "context reduction must not journal a transcript edit"
        );
        assert!(journal.iter().any(|event| matches!(
            event,
            JournalEvent::ToolResult { id, result, .. }
                if id == "call_0" && result == "full old result"
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_context_reduction_discards_its_trial_when_the_transcript_was_edited() {
        let (dir, files) = temporary_session();
        let doc = TranscriptDocument::new(tool_history_for_context_test());
        transcript::save(&files.transcript(), &doc).unwrap();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let cancel = CancelToken::new();
        let mut ignore = |_event: crate::AgentEvent| {};
        let mut runtime = runtime_for_test(&cfg, files.clone(), doc.clone(), &cancel, &mut ignore);
        let mut edited = doc;
        edited
            .items
            .push(transcript::user_message("edited while reducing", &[]));
        transcript::save(&files.transcript(), &edited).unwrap();

        assert!(matches!(
            runtime.reduce_context().unwrap(),
            ContextReduction::DiscardedForEdit
        ));
        assert_eq!(runtime.doc.items, edited.items);
        let saved = transcript::load(&files.transcript()).unwrap();
        assert_eq!(saved.items, edited.items);
        assert!(!saved.items.iter().any(|item| {
            item.get("arguments")
                .and_then(Value::as_str)
                .is_some_and(|args| args.contains("[summarized]"))
        }));
        let journal = session::read_journal(&files);
        assert!(journal.iter().any(|event| matches!(event, JournalEvent::Edit { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_context_prunes_old_meter_notes_to_the_latest_turn() {
        let (dir, _files) = temporary_session();
        let mut items = vec![transcript::user_message("old work", &[])];
        // Pressure from actual meter lines, not free-form text appended to a meter.
        let old = transcript::developer_note(&transcript::meter_note(
            MeterKind::Turn(1),
            10_000,
            100_000,
            100,
            5,
            1.0,
        ));
        items.extend(std::iter::repeat_n(old, 600));
        items.push(transcript::developer_note(&transcript::meter_note(
            MeterKind::Turn(2),
            20_000,
            100_000,
            100,
            5,
            1.0,
        )));
        items.push(transcript::developer_note(&transcript::meter_note(
            MeterKind::Turn(3),
            30_000,
            100_000,
            100,
            5,
            1.0,
        )));
        let before = TokenEstimation::default().items(&items).tokens();
        transcript::save(
            &dir.join("transcript.json"),
            &transcript::TranscriptDocument::new(items),
        )
        .unwrap();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.context_window = Some((before - 1) as u32);
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "continue".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let meters: Vec<String> = items
            .iter()
            .filter(|item| transcript::is_message(item, "developer"))
            .map(transcript::text_of)
            .filter(|text| text.starts_with("[Turn ") && text.contains("] Context "))
            .collect();
        assert!(meters.iter().any(|text| text.starts_with("[Turn 3] ")), "{meters:?}");
        assert!(meters.iter().any(|text| text.starts_with("[Turn 4] ")), "{meters:?}");
        assert!(!meters.iter().any(|text| text.starts_with("[Turn 1] ")), "{meters:?}");
        assert!(!meters.iter().any(|text| text.starts_with("[Turn 2] ")), "{meters:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_context_that_still_does_not_fit_uses_the_original_error() {
        let (dir, _files) = temporary_session();
        let items = tool_history_for_context_test();
        transcript::save(
            &dir.join("transcript.json"),
            &transcript::TranscriptDocument::new(items),
        )
        .unwrap();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.context_window = Some(1);
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "continue".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::ContextFull);
        assert!(outcome.summary.contains("Nothing was sent"));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let first_call = items
            .iter()
            .find(|item| item["type"] == "function_call" && item["call_id"] == "call_0")
            .unwrap();
        assert!(
            first_call["arguments"]
                .as_str()
                .unwrap()
                .contains("[summarized] Command 0")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_ordinary_bad_request_is_not_retried() {
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec!["STATUS 400".into()]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport.clone());
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "hi".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Error);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_tools_become_an_error_result_the_model_can_see() {
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                sse_chunks(&[
                    &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_9","function":{"name":"nope","arguments":"{}"}}]}}]}).to_string(),
                    &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
                    "[DONE]",
                ]),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.custom_tool = Some(Arc::new(|_, _| panic!("unadvertised tool reached host")));
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "use nope".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let output = items.iter().find(|i| i["type"] == "function_call_output").unwrap();
        assert!(output["output"].as_str().unwrap().contains("unknown tool nope"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(windows)]
    fn a_failed_input_save_publishes_neither_the_row_nor_its_acknowledgement() {
        use std::os::windows::fs::OpenOptionsExt;

        for block_initial in [true, false] {
            let (dir, files) = temporary_session();
            let (transport, _) = scripted(Vec::<String>::new());
            let cfg = config(&dir, transport.clone());
            let doc = TranscriptDocument::new(vec![transcript::system_message(&prompt_for(&cfg))]);
            transcript::save(&cfg.transcript_path, &doc).unwrap();
            // Allow reads, but deny the atomic replacement. Acquire the same handle after
            // InputAccepted in the second case, so only the batch of steers fails to save.
            let hold = || {
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(1)
                    .open(&cfg.transcript_path)
                    .unwrap()
            };
            let mut held = block_initial.then(hold);
            let queue = SteerQueue::default();
            for id in [3, 4] {
                queue.push(crate::SteerMessage {
                    id,
                    text: format!("queued {id}"),
                    ..Default::default()
                });
            }
            let mut events = Vec::new();
            let outcome = crate::run_turn_with_steer(
                &cfg,
                Start::NewUser {
                    text: "initial".into(),
                    images: vec![],
                },
                &queue,
                &mut |event| {
                    if matches!(event, AgentEvent::InputAccepted) {
                        held = Some(hold());
                    }
                    events.push(event);
                },
            );
            drop(held);
            assert_eq!(outcome.status, TurnStatus::Error, "{}", outcome.summary);
            assert!(outcome.summary.contains("could not be saved"), "{}", outcome.summary);
            assert!(transport.bodies().is_empty());
            assert_eq!(
                events.iter().any(|event| matches!(event, AgentEvent::InputAccepted)),
                !block_initial
            );
            assert!(!events.iter().any(|event| matches!(event, AgentEvent::UserSteer { .. })));
            let journal = session::read_journal(&files);
            assert_eq!(
                journal.iter().any(|event| matches!(event, JournalEvent::User { .. })),
                !block_initial
            );
            assert!(!journal.iter().any(|event| matches!(event, JournalEvent::Steer { .. })));
            let saved = transcript::load(&cfg.transcript_path).unwrap();
            assert_eq!(
                saved
                    .items
                    .iter()
                    .filter(|item| transcript::is_message(item, "user"))
                    .count(),
                usize::from(!block_initial)
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_steering_message_joins_the_next_model_call() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"seen"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let queue = SteerQueue::default();
        queue.push(crate::SteerMessage {
            id: 9,
            text: "steer me".into(),
            ..Default::default()
        });
        let mut events = Vec::new();
        let outcome = crate::run_turn_with_steer(
            &cfg,
            Start::NewUser {
                text: "first".into(),
                images: Vec::new(),
            },
            &queue,
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let journal = barehand_core::session::read_journal(&files);
        let users: Vec<&str> = journal
            .iter()
            .filter_map(|event| match event {
                JournalEvent::User { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            users,
            vec!["first"],
            "a steer is its own journal event, not a user message"
        );
        let steers: Vec<&str> = journal
            .iter()
            .filter_map(|event| match event {
                JournalEvent::Steer { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(steers, vec!["steer me"]);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, crate::AgentEvent::UserSteer { id: 9, .. }))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_steer_with_attachments_carries_them_to_the_model_but_journals_the_original_text() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"seen"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let queue = SteerQueue::default();
        queue.push(crate::SteerMessage {
            id: 12,
            text: "look at this".into(),
            attachments_text: "<file name=\"notes.md\">\nhello notes\n</file>".into(),
            images: vec![crate::UserImage {
                file_name: "img-1.png".into(),
                data_uri: "data:image/png;base64,AAAA".into(),
                detail: "auto".into(),
            }],
            audio: vec![crate::UserAudio {
                file_name: "clip-1.wav".into(),
                name: "clip.wav".into(),
                data_uri: "data:audio/wav;base64,BBBB".into(),
                format: "wav".into(),
                path: Some("C:\\work\\clip.wav".into()),
            }],
            files: vec!["notes.md".into()],
        });
        let mut events = Vec::new();
        let outcome = crate::run_turn_with_steer(
            &cfg,
            Start::NewUser {
                text: "first".into(),
                images: Vec::new(),
            },
            &queue,
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let steer_message = items
            .iter()
            .filter(|item| transcript::is_message(item, "user"))
            .find(|item| transcript::text_of(item).contains("look at this"))
            .expect("the steer reached the transcript");
        let text = transcript::text_of(steer_message);
        assert!(text.contains("look at this"), "{text}");
        assert!(
            text.contains("hello notes"),
            "the attached file body reaches the model: {text}"
        );
        let content = steer_message["content"].as_array().unwrap();
        assert!(
            content.iter().any(|part| part["type"] == "input_image"
                && part["image_url"].as_str() == Some("data:image/png;base64,AAAA")),
            "{content:?}"
        );
        assert!(
            content
                .iter()
                .any(|part| part["type"] == "input_audio" && part["format"] == "wav" && part["name"] == "clip.wav"),
            "{content:?}"
        );
        let journal = barehand_core::session::read_journal(&files);
        let steer = journal
            .iter()
            .find_map(|event| match event {
                JournalEvent::Steer {
                    text,
                    images,
                    audio,
                    files,
                    ..
                } => Some((text.clone(), images.clone(), audio.clone(), files.clone())),
                _ => None,
            })
            .expect("a steer journal event");
        assert_eq!(steer.0, "look at this", "the journal shows only the original text");
        assert_eq!(steer.1, vec!["img-1.png"]);
        assert_eq!(steer.2, vec!["clip-1.wav"]);
        assert_eq!(steer.3, vec!["notes.md"]);
        assert!(
            !journal.iter().any(|event| matches!(
                event,
                JournalEvent::User { text, .. } if text.contains("look at this")
            )),
            "a steer must not be journaled as a user message"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, crate::AgentEvent::UserSteer { id: 12, text } if text == "look at this"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_delegate_adopts_an_external_transcript_edit() {
        // The Orchestrator's write must not be blocked by a lock held by the delegate, and the
        // delegate must pick it up from the file at the next loop boundary.
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let doc = transcript::TranscriptDocument::new(vec![
            transcript::system_message("my prompt"),
            transcript::user_message("first", &[]),
        ]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let last_saved = std::fs::read(&cfg.transcript_path).unwrap();
        let cancel = CancelToken::new();
        let mut ignore = |_event: crate::AgentEvent| {};
        let mut runtime = Runtime {
            cfg: cfg.clone(),
            files: files.clone(),
            saved_len: doc.items.len(),
            edited_pending: false,
            edit_tail: Vec::new(),
            accepted_items: doc.items.clone(),
            saved_tail: None,
            accepted_current: true,
            doc,
            saved_file: TranscriptFile {
                bytes: last_saved,
                stamp: None,
            },
            estimated: None,
            last_bad_edit: None,
            state: RunState::default(),
            context_window: 1_050_000,
            started: Instant::now(),
            emit: &mut ignore,
            cancel: &cancel,
            steer: None,
            snapshots: None,
            first_turn_checkpoint: None,
            tools_run: 0,
            last_cache_request: None,
            turn_uncached: 0,
            turn_output: 0,
            journal_file: None,
        };
        let mut edited = transcript::load(&cfg.transcript_path).unwrap();
        edited
            .items
            .push(transcript::user_message("from the Orchestrator", &[]));
        transcript::save(&cfg.transcript_path, &edited).unwrap();
        assert!(runtime.adopt_edits());
        assert_eq!(runtime.doc.items.len(), 3);
        let journal = barehand_core::session::read_journal(&files);
        assert!(journal.iter().any(|event| matches!(
            event,
            JournalEvent::Edit {
                items_before: 2,
                items_after: 3,
                ..
            }
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_first_message_context_is_prepended_once() {
        let (dir, _files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"one"},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ]),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"two"},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        let context_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&context_calls);
        cfg.first_message_context = Some(Arc::new(move || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            "<context>\nagents-md: none\ncwd: C:\\work\ndate: 2026-01-02\n</context>".to_owned()
        }));
        let cancel = CancelToken::new();
        for text in ["first", "second"] {
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: text.into(),
                    images: Vec::new(),
                },
                &cancel,
                &mut |_| {},
            );
            assert_eq!(outcome.status, TurnStatus::Replied);
        }
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let users: Vec<&serde_json::Value> = items
            .iter()
            .filter(|item| transcript::is_message(item, "user"))
            .collect();
        assert_eq!(users.len(), 2);
        let first = transcript::text_of(users[0]);
        let second = transcript::text_of(users[1]);
        assert!(first.starts_with("<context>"));
        assert!(first.ends_with("first"));
        assert!(!second.contains("<context>"));
        assert!(second.contains("second"));
        assert_eq!(
            context_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "later turns must not build the one-time context"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_delegates_existing_first_user_message_gets_the_context() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.first_message_context = Some(Arc::new(|| {
            "<context>\nagents-md: none\ncwd: C:\\work\ndate: 2026-01-02\n</context>".to_owned()
        }));
        let doc = transcript::TranscriptDocument::new(vec![
            transcript::system_message("custom prompt"),
            transcript::user_message("task", &[]),
        ]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(&cfg, Start::Existing, &cancel, &mut |_| {});
        assert_eq!(outcome.status, TurnStatus::Replied);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let user = items.iter().find(|item| transcript::is_message(item, "user")).unwrap();
        let text = transcript::text_of(user);
        assert!(text.starts_with("<context>"));
        assert!(text.ends_with("task"));
        let journal = session::read_journal(&files);
        let [ts] = journal
            .iter()
            .filter_map(|e| match e {
                JournalEvent::User { text, ts, .. } if text == "task" => Some(*ts),
                _ => None,
            })
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected one original task")
        };
        let manifest = barehand_snapshot::Manifest::load(&dir.join("snapshots.json")).unwrap();
        assert_eq!(manifest.entries[0].label, "task");
        assert_eq!(manifest.entries[0].extra["user_time"].as_f64(), Some(ts));
        assert_eq!(
            items
                .iter()
                .filter(|item| transcript::is_message(item, "system"))
                .count(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw_reasoning_and_summary_keep_distinct_journal_nodes() {
        let (dir, files) = temporary_session();
        let input = [
            json!({"type":"response.reasoning_text.delta","delta":"Raw fixture"}),
            json!({"type":"response.reasoning_summary_text.delta","delta":"Public fixture"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"message","content":[{"type":"output_text","text":"Answer"}]}]}}),
        ]
        .iter()
        .map(|v| format!("data: {v}\n\n"))
        .collect::<String>();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![input]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.style = ApiStyle::Responses;
        let mut events = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "test".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let rows = session::read_journal(&files);
        let reasoning: Vec<_> = rows
            .iter()
            .filter_map(|event| {
                if let JournalEvent::Reasoning {
                    text, summary, phases, ..
                } = event
                {
                    Some((text.as_str(), *summary, *phases))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            reasoning,
            [("Raw fixture", false, None), ("Public fixture", true, Some(1))]
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::ReasoningSummaryDelta { phases: 1, .. }))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn loopback_aliases_keep_bounded_retries_even_with_remote_wait_enabled() {
        for url in [
            "http://127.0.0.2:8000",
            "https://LOCALHOST./v1",
            "http://model.localhost/v1",
            "http://[0:0:0:0:0:0:0:1]:8000/v1",
            "http://[::ffff:127.0.0.1]/v1",
        ] {
            assert!(is_local_base_url(url), "{url}");
        }
        for url in [
            "https://localhost.example/v1",
            "https://notlocalhost/v1",
            "https://192.168.1.1/v1",
        ] {
            assert!(!is_local_base_url(url), "{url}");
        }
    }

    #[test]
    fn an_empty_filtered_reply_is_not_retried_as_an_empty_answer() {
        let (dir, _) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{},"finish_reason":"content_filter"}]}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let mut retries = 0;
        let outcome = crate::run_turn(
            config(&dir, transport.clone()),
            Start::NewUser {
                text: "test".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |event| {
                if matches!(event, AgentEvent::Retrying { .. }) {
                    retries += 1;
                }
            },
        );
        assert_eq!(outcome.status, TurnStatus::Refused);
        assert_eq!(retries, 0);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn reasoning_only_success_is_not_replayed_by_the_empty_answer_guard() {
        for summary in [false, true] {
            let (dir, files) = temporary_session();
            let first = if summary {
                [
                    json!({"type":"response.reasoning_summary_text.delta","delta":"visible fixture"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
                ]
                .iter()
                .map(|v| format!("data: {v}\n\n"))
                .collect()
            } else {
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"reasoning_content":"visible fixture"},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ])
            };
            let transport = Arc::new(FakeTransport {
                responses: std::sync::Mutex::new(vec![first]),
                calls: AtomicUsize::new(0),
            });
            let mut cfg = config(&dir, transport.clone());
            if summary {
                cfg.style = ApiStyle::Responses;
            }
            let mut retries = 0;
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "test".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |event| {
                    if matches!(event, AgentEvent::Retrying { .. }) {
                        retries += 1;
                    }
                },
            );
            assert_eq!(outcome.status, TurnStatus::Error);
            assert_eq!(
                transport.calls.load(Ordering::SeqCst),
                1,
                "must not replay visible reasoning"
            );
            assert_eq!(retries, 0);
            assert_eq!(outcome.model_calls, 1);
            assert!(session::read_journal(&files).iter().any(|event| matches!(event,
                JournalEvent::Reasoning { text, summary: actual, .. } if text == "visible fixture" && *actual == summary)));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn runtime_retries_borrow_one_encoded_prompt_and_restore_history_after_prepare_error() {
        struct RetryBody {
            pointer: Mutex<Option<usize>>,
            calls: AtomicUsize,
        }
        impl barehand_http::Transport for RetryBody {
            fn send(
                &self,
                request: &HttpRequest,
                _: &CancelToken,
                sink: &mut dyn ResponseSink,
            ) -> Result<(), HttpError> {
                let ptr = request.body.as_ref().unwrap().as_ptr() as usize;
                let mut previous = self.pointer.lock().unwrap();
                if let Some(previous) = *previous {
                    assert_eq!(previous, ptr);
                }
                *previous = Some(ptr);
                drop(previous);
                if self.calls.fetch_add(1, Ordering::SeqCst) < 2 {
                    return Err(HttpError::new(HttpErrorKind::Connect, "authored outage"));
                }
                sink.on_head(200, &[("Content-Type".into(), "text/event-stream".into())])?;
                sink.on_data(
                    sse_chunks(&[
                        r#"{"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}]}"#,
                        "[DONE]",
                    ])
                    .as_bytes(),
                )
            }
        }
        let (dir, files) = temporary_session();
        let transport = Arc::new(RetryBody {
            pointer: Mutex::new(None),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        let doc = TranscriptDocument::new(vec![transcript::user_message("original prompt", &[])]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_for_test(&cfg, files.clone(), doc, &cancel, &mut ignore);
        assert_eq!(runtime.run_loop().status, TurnStatus::Replied);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 3);
        let doc = runtime.doc;
        let ptr = doc.items.as_ptr();
        let original = doc.items.len();
        cfg.base_url.clear();
        let mut runtime = runtime_for_test(&cfg, files, doc, &cancel, &mut ignore);
        assert_eq!(runtime.run_loop().status, TurnStatus::Error);
        assert_eq!(
            runtime.doc.items.as_ptr(),
            ptr,
            "preparation failure restores the moved context"
        );
        assert_eq!(runtime.doc.items.len(), original);
        assert_eq!(
            transport.calls.load(Ordering::SeqCst),
            3,
            "invalid preparation never reaches transport"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_mid_turn_model_switch_applies_before_the_next_model_call() {
        switched_turn(128_123, TurnStatus::Replied);
    }

    #[test]
    fn shrinking_a_live_window_syncs_the_prompt_but_never_sends_an_overfull_request() {
        switched_turn(1, TurnStatus::ContextFull);
    }

    fn switched_turn(window: u32, expected: TurnStatus) {
        struct SwitchTransport {
            slot: Arc<std::sync::Mutex<Option<crate::ModelUpdate>>>,
            update: crate::ModelUpdate,
            models: std::sync::Mutex<Vec<String>>,
            calls: AtomicUsize,
        }

        impl barehand_http::Transport for SwitchTransport {
            fn send(
                &self,
                request: &HttpRequest,
                _cancel: &CancelToken,
                sink: &mut dyn ResponseSink,
            ) -> Result<(), HttpError> {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let model = body.get("model").and_then(Value::as_str).unwrap_or("").to_owned();
                self.models.lock().unwrap().push(model);
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    request
                        .headers
                        .iter()
                        .any(|(k, v)| k.eq_ignore_ascii_case("x-setup") && v == "new"),
                    call != 0
                );
                if call == 0 {
                    *self.slot.lock().unwrap() = Some(self.update.clone());
                } else {
                    let messages = body["messages"].as_array().unwrap();
                    let prompt = messages.iter().find(|m| m["role"] == "system").unwrap()["content"].to_string();
                    assert!(
                        prompt.contains("Context 128123") && prompt.contains("input_audio"),
                        "{prompt}"
                    );
                    assert_eq!(body["max_tokens"], 4096);
                }
                let response = if call == 0 {
                    chat_tool_call("call_switch", "mcp_echo", json!({"text": "hi"}))
                } else {
                    sse_chunks(&[
                        r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}"#,
                        "[DONE]",
                    ])
                };
                sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])?;
                sink.on_data(response.as_bytes())?;
                sink.on_end()
            }
        }

        let (dir, files) = temporary_session();
        let slot = Arc::new(std::sync::Mutex::new(None));
        let transport = Arc::new(SwitchTransport {
            slot: Arc::clone(&slot),
            update: crate::ModelUpdate {
                setup: Some(Arc::new(|cfg, _| {
                    assert_eq!(cfg.model, "switched-model");
                    assert!(cfg.model_updates.as_ref().unwrap().try_lock().is_ok());
                    cfg.extra_headers.push(("X-Setup".into(), "new".into()));
                    Ok(())
                })),
                service_id: "switched-service".into(),
                style: ApiStyle::Chat,
                base_url: "https://example.invalid/v2".into(),
                api_key: Some("switched-key".into()),
                model: "switched-model".into(),
                tools: Vec::new(),
                context_window: window,
                max_output_tokens: Some(4096.min(window)),
                input_type: barehand_core::models::InputType::Full,
                effort: Some("high".into()),
                extra_body: Vec::new(),
                supports_websockets: false,
                extra_headers: Vec::new(),
                url: None,
                cache_keepalive_s: 0,
                cache_keepalive_max: None,
                notice: Some("Model switch during work: test-model → switched-model.".into()),
            },
            models: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.model_updates = Some(Arc::clone(&slot));
        cfg.tools = vec![ToolSpec {
            name: "mcp_echo".into(),
            description: "Echo the given text.".into(),
            parameters: json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        }];
        cfg.custom_tool = Some(Arc::new(|_, _| "custom result".into()));
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "switch models".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, expected, "{}", outcome.summary);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let prompt = transcript::all_system_text(&items).unwrap();
        assert!(prompt.contains(&format!("Context {window}")) && prompt.contains("input_audio"));
        assert_eq!(
            items
                .iter()
                .filter(|item| transcript::is_message(item, "system"))
                .count(),
            1
        );
        if expected == TurnStatus::ContextFull {
            assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
            assert!(outcome.summary.contains("Nothing was sent"));
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        assert_eq!(
            transport.models.lock().unwrap().as_slice(),
            ["test-model", "switched-model"]
        );
        let journal = session::read_journal(&files);
        assert!(
            journal.iter().any(|event| matches!(
                event,
                JournalEvent::Note { text, .. } if text.contains("Model switch during work")
            )),
            "the switch note is visible in the journal"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Notice { text } if text.contains("Model switch during work")))
        );
        let step_models: Vec<&str> = journal
            .iter()
            .filter_map(|event| match event {
                JournalEvent::Step { model: Some(model), .. } => Some(model.as_str()),
                _ => None,
            })
            .collect();
        assert!(step_models.contains(&"test-model"), "{step_models:?}");
        assert!(step_models.contains(&"switched-model"), "{step_models:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn responses_tool_call(id: &str, name: &str, arguments: Value) -> String {
        sse_chunks(&[
            &json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"type": "function_call", "id": format!("fc-{id}"), "call_id": id, "name": name, "arguments": arguments.to_string()}
            }).to_string(),
            &json!({
                "type": "response.completed",
                "response": {"status": "completed", "output": [{"type": "function_call", "id": format!("fc-{id}"), "call_id": id, "name": name, "arguments": arguments.to_string()}], "usage": {"input_tokens": 5, "output_tokens": 1}}
            }).to_string(),
        ])
    }

    fn responses_completed(text: &str) -> String {
        sse_chunks(&[&json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [{"type": "message", "id": "m1", "content": [{"type": "output_text", "text": text}]}],
                "usage": {"input_tokens": 5, "output_tokens": 1}
            }
        })
        .to_string()])
    }

    #[test]
    fn persistent_uses_hosted_clock_and_local_sleep_without_a_shell() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(vec![
            responses_tool_call("call_sleep", "sleep", json!({"duration_ms": 30})),
            responses_completed("done"),
        ]);
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Responses;
        cfg.effort = Some("persistent".into());
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "rest".into(),
                images: vec![],
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied, "{}", outcome.summary);
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 2);
        for body in &bodies {
            assert_eq!(body["reasoning"]["experimental"]["persistent"]["deadline"], "24h");
            let tools = body["tools"].as_array().unwrap();
            assert_eq!(tools.iter().filter(|item| item["type"] == "clock").count(), 1);
            assert_eq!(tools.iter().filter(|item| item["name"] == "sleep").count(), 1);
            assert!(!tools.iter().any(|item| item["type"] == "namespace"));
            assert!(!body.to_string().contains("<persistent_mode>"));
        }
        assert!(bodies[1].to_string().contains("Sleep completed."));
        let journal = session::read_journal(&files);
        assert!(journal.iter().any(|event| matches!(
            event,
            JournalEvent::ToolResult {
                sleep_end: Some(SleepEnd::Elapsed),
                ..
            }
        )));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn renews_after_the_completed_batch_and_only_on_a_confirmed_deadline() {
        const EXPIRED: &str = "2023-01-01T00:00:00.123Z";
        const FUTURE: &str = "2099-01-01T00:00:00Z";
        const REFUSAL: &str = r#"BOOM 400 {"code":"reasoning_deadline_exceeded","message":"too late"}"#;
        let sleep = |id: &str| {
            json!({"type":"function_call","id":format!("fc_{id}"),"name":"sleep",
            "call_id":id,"arguments":r#"{"duration_ms":1}"#})
        };
        let updated = json!({"status":"completed","output":[
            {"type":"reasoning_deadline","id":"d2","deadline":FUTURE,"reason":"updated"}, sleep("late")
        ]})
        .to_string();
        for (expiry, denied, expect_ok) in [
            (EXPIRED, false, true),
            (FUTURE, true, true),
            (FUTURE, true, false),
            (EXPIRED, true, false),
        ] {
            let (dir, files) = temporary_session();
            let output = json!([
                {"type":"reasoning_deadline","id":"d1","deadline":expiry,"reason":"activated"},
                {"type":"reasoning","id":"r1","encrypted_content":"opaque","content":[{"text":"discard"}]},
                {"type":"message","id":"m1","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Waiting"}]},
                sleep("call_x"),
                {"type":"current_time_reminder","id":"t1","current_time":EXPIRED},
                {"type":"clock_call","id":"cc1","call_id":"hosted"},
                {"type":"clock_call_output","id":"cc2","call_id":"hosted","output":EXPIRED},
                sleep("call_y")
            ]);
            let mut replies = vec![sse_chunks(&[
                &json!({"type":"response.completed","response":{"status":"completed","output":output}}).to_string(),
            ])];
            if denied && expiry == FUTURE {
                replies.push(REFUSAL.into());
            }
            if expect_ok {
                replies.extend([updated.clone(), responses_completed("done")]);
            } else {
                replies.push(REFUSAL.into());
            }
            let count = replies.len();
            let (transport, _) = scripted(replies);
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            cfg.effort = Some("persistent".into());
            let result = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "test renewal".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |_| {},
            );
            let bodies = transport.bodies();
            assert_eq!(
                result.status,
                if expect_ok {
                    TurnStatus::Replied
                } else {
                    TurnStatus::Error
                },
                "{}",
                result.summary
            );
            assert_eq!(bodies.len(), count);
            let renewal = 1 + usize::from(expiry == FUTURE);
            for (n, body) in bodies.iter().enumerate() {
                let items = body["input"].as_array().unwrap();
                assert_eq!(
                    items.iter().filter(|v| v["type"] == "configuration_update").count(),
                    usize::from(n == renewal)
                );
                if n == 0 {
                    continue;
                }
                let encoded = body.to_string();
                assert!(!encoded.contains("_barehand_scope") && !encoded.contains("discard"));
                let start = items.iter().position(|v| v["id"] == "d1").unwrap();
                let batch = &items[start..];
                assert_eq!(batch[1]["encrypted_content"], "opaque");
                assert_eq!(batch[2]["phase"], "commentary");
                assert_eq!(batch[3]["call_id"], "call_x");
                assert_eq!(&batch[4..7], &output.as_array().unwrap()[4..7]);
                assert_eq!(batch[7]["call_id"], "call_y");
                for (result, id) in batch[8..10].iter().zip(["call_x", "call_y"]) {
                    assert_eq!(result["type"], "function_call_output");
                    assert_eq!(result["call_id"], id);
                }
                if n == renewal {
                    assert_eq!(
                        batch[10..],
                        [
                            json!({"type":"configuration_update","reasoning":{"experimental":{"persistent":{"deadline":"24h"}}}})
                        ]
                    );
                } else if n > renewal {
                    assert_eq!(batch[10]["reason"], "updated");
                    assert_eq!(batch.last().unwrap()["call_id"], "late");
                }
            }
            let journal = session::read_journal(&files);
            assert_eq!(
                journal
                    .iter()
                    .filter(|v| matches!(v, JournalEvent::ToolResult { .. }))
                    .count(),
                2 + usize::from(expect_ok)
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn steer_wakes_sleep_and_is_acknowledged_once_after_the_tool_output() {
        for delayed in [false, true] {
            let (dir, files) = temporary_session();
            let (transport, _) = scripted(vec![
                responses_tool_call("call_sleep", "sleep", json!({"duration_ms": 5000})),
                responses_completed("done"),
            ]);
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            cfg.effort = Some("persistent".into());
            let queue = Arc::new(SteerQueue::default());
            let mut sender = None;
            let mut acks = 0;
            let mut started = None;
            let outcome = crate::run_turn_with_steer(
                &cfg,
                Start::NewUser {
                    text: "wait".into(),
                    images: vec![],
                },
                &queue,
                &mut |event| match event {
                    AgentEvent::ToolCall { .. } => {
                        started = Some(Instant::now());
                        let queue = Arc::clone(&queue);
                        let wake = move || {
                            queue.push(crate::SteerMessage {
                                id: 7,
                                text: "wake-now".into(),
                                ..Default::default()
                            })
                        };
                        if delayed {
                            sender = Some(thread::spawn(move || {
                                thread::sleep(Duration::from_millis(30));
                                wake();
                            }));
                        } else {
                            wake();
                        }
                    }
                    AgentEvent::ToolEnd {
                        cancelled,
                        killed,
                        result,
                        ..
                    } => {
                        assert!(!cancelled && !killed);
                        assert!(started.unwrap().elapsed() < Duration::from_secs(2));
                        assert!(result.contains("Sleep interrupted by new input."));
                        assert!(!queue.is_empty());
                    }
                    AgentEvent::UserSteer { id: 7, .. } => acks += 1,
                    _ => {}
                },
            );
            if let Some(sender) = sender {
                sender.join().unwrap();
            }
            assert_eq!(outcome.status, TurnStatus::Replied, "{}", outcome.summary);
            assert_eq!(acks, 1);
            assert!(queue.is_empty());
            let bodies = transport.bodies();
            assert_eq!(bodies.len(), 2);
            let body = bodies[1].to_string();
            assert_eq!(body.matches("wake-now").count(), 1);
            assert!(body.find("Sleep interrupted by new input").unwrap() < body.find("wake-now").unwrap());
            let journal = session::read_journal(&files);
            assert_eq!(
                journal
                    .iter()
                    .filter(|event| matches!(event, JournalEvent::Steer { .. }))
                    .count(),
                1
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_long_clock_sleep_is_interrupted_by_cancel() {
        let (dir, _) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![responses_tool_call(
                "call_sleep",
                "sleep",
                json!({"duration_ms": 60_000}),
            )]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.style = ApiStyle::Responses;
        cfg.effort = Some("persistent".into());
        let cancel = CancelToken::new();
        let canceller = cancel.clone();
        let cancelled_at = std::sync::Arc::new(std::sync::Mutex::new(None::<std::time::Instant>));
        let cancelled_at_in_thread = std::sync::Arc::clone(&cancelled_at);
        let (sleep_started_tx, sleep_started_rx) = std::sync::mpsc::channel();
        let starter = std::thread::spawn(move || {
            // Cancel once the runtime announces the sleep tool, rather than after a guessed delay:
            // under load the model call can take longer than the guess, and cancelling before the
            // tool starts would test a different interruption point.
            let started = sleep_started_rx.recv_timeout(Duration::from_secs(60)).is_ok();
            canceller.cancel();
            *cancelled_at_in_thread.lock().unwrap() = Some(std::time::Instant::now());
            started
        });
        let mut events = Vec::new();
        let mut stopped_at = None;
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "wait".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |event| {
                if matches!(&event, AgentEvent::ToolCall { name, .. } if name == "sleep") {
                    let _ = sleep_started_tx.send(());
                }
                if matches!(
                    &event,
                    AgentEvent::TurnEnd {
                        status: TurnStatus::Interrupted,
                        ..
                    }
                ) {
                    stopped_at = Some(std::time::Instant::now());
                }
                events.push(event);
            },
        );
        assert!(
            starter.join().unwrap(),
            "the sleep tool must start before its cancellation is tested"
        );
        assert_eq!(outcome.status, TurnStatus::Interrupted);
        let cancelled = cancelled_at.lock().unwrap().expect("the canceller ran");
        let stopped = stopped_at.expect("the interrupted turn reported its end");
        assert!(
            stopped.saturating_duration_since(cancelled) < Duration::from_secs(1),
            "the sleep must stop promptly after cancel, took {:?}",
            stopped.saturating_duration_since(cancelled)
        );
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let output = items
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .and_then(|item| item["output"].as_str())
            .unwrap_or_default();
        assert!(output.contains("Sleep interrupted by cancellation."), "{output}");
        assert!(events.iter().any(|event| matches!(event,
            AgentEvent::ToolEnd { killed: true, cancelled: true, result, .. } if result == output
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::TurnEnd { status: TurnStatus::Interrupted, summary, .. }
                if summary == "interrupted by the user"
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_clock_sleep_rejects_an_out_of_range_duration() {
        let (dir, _) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                responses_tool_call("call_sleep", "sleep", json!({"duration_ms": 43_200_001})),
                responses_completed("done"),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.style = ApiStyle::Responses;
        cfg.effort = Some("persistent".into());
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "sleep too long".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let output = items
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .and_then(|item| item["output"].as_str())
            .unwrap();
        assert!(
            output.contains("duration_ms must be between 1 and 43200000"),
            "{output}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_reasoning_deadline_exceeded_ends_the_turn_after_one_request() {
        let (dir, _) = temporary_session();
        // A Responses `incomplete` with the persistent-mode deadline reason.
        let terminal = format!(
            "data: {}\n\n",
            json!({
                "type": "response.incomplete",
                "response": {
                    "status": "incomplete",
                    "incomplete_details": {"reason": "reasoning_deadline_exceeded"},
                    "output": [{"type": "message", "content": [{"type": "output_text", "text": "partial"}]}]
                }
            })
        );
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![terminal]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Responses;
        cfg.effort = Some("persistent".into());
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "keep going".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Error);
        assert_eq!(outcome.summary, "The Persistent reasoning deadline expired.");
        assert_eq!(
            transport.calls.load(Ordering::SeqCst),
            1,
            "the deadline must not be retried"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_window_never_runs_or_replays_partial_tools() {
        for reason in [
            "context_length_exceeded",
            "context_window_exceeded",
            "model_context_window_exceeded",
        ] {
            let (dir, _) = temporary_session();
            let terminal = json!({"type":"response.incomplete", "response":{
                "status":"incomplete", "incomplete_details":{"reason":reason},
                "usage":{"input_tokens":1200,"output_tokens":12},
                "output":[{"type":"function_call","name":"shell","call_id":"partial","arguments":"{}"}]
            }});
            let transport = Arc::new(FakeTransport {
                responses: std::sync::Mutex::new(vec![format!("data: {terminal}\n\n")]),
                calls: AtomicUsize::new(0),
            });
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            let result = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "go".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |_| {},
            );
            assert_eq!(result.status, TurnStatus::ContextFull, "{}", result.summary);
            assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
            assert!(
                !transcript::load(&cfg.transcript_path)
                    .unwrap()
                    .items
                    .iter()
                    .any(|item| item["call_id"] == "partial")
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn an_unknown_incomplete_reason_is_a_named_error_not_a_retry() {
        let (dir, _) = temporary_session();
        let terminal = format!(
            "data: {}\n\n",
            json!({
                "type": "response.incomplete",
                "response": {
                    "status": "incomplete",
                    "incomplete_details": {"reason": "server_shutdown"},
                    "output": [{"type": "message", "content": [{"type": "output_text", "text": "half"}]}]
                }
            })
        );
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![terminal]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Responses;
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "go".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Error);
        assert!(outcome.summary.contains("server_shutdown"), "{}", outcome.summary);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_first_turn_snapshot_is_attached_when_its_worker_is_ready() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "hello".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        // The before-checkpoint is closed at the end of a text-only turn.
        let manifest = barehand_core::paths::read_utf8_no_bom(&dir.join("snapshots.json")).unwrap_or_default();
        assert!(manifest.contains("\"end\""), "snapshots.json: {manifest}");
        let manifest = barehand_snapshot::Manifest::load(&dir.join("snapshots.json")).unwrap();
        let user_ts = session::read_journal(&files)
            .into_iter()
            .find_map(|event| match event {
                JournalEvent::User { ts, .. } => Some(ts),
                _ => None,
            })
            .unwrap();
        assert_eq!(manifest.entries[0].extra["user_time"].as_f64(), Some(user_ts));
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_crashed_first_turn_checkpoint_is_settled_before_the_next_turn() {
        let (dir, files) = temporary_session();
        // A launch that armed its first checkpoint and died leaves an open record but no completed
        // checkpoint: the session is still a "first turn" and must not inherit the orphan.
        let crashed = TurnSnapshot::begin(&dir, &dir, "crashed first turn").unwrap();
        drop(crashed);
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "hello again".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let layout = barehand_snapshot::Layout::for_session(&dir, &dir);
        let mut store =
            barehand_snapshot::Store::with_layout(layout, &dir, barehand_snapshot::Git::discover().unwrap());
        store.load().unwrap();
        assert_eq!(store.manifest().entries.len(), 1);
        assert!(store.manifest().entries.iter().all(|entry| entry.end.is_some()));
        assert_eq!(
            store.manifest().entries[0].label,
            "hello again",
            "only the new turn's closed checkpoint remains"
        );
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_first_turn_snapshot_that_times_out_degrades_with_a_journal_note_and_no_orphan() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let doc = TranscriptDocument::new(vec![transcript::user_message("hi", &[])]);
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let mut emit = |event| events.push(event);
        let mut runtime = runtime_for_test(&cfg, files.clone(), doc, &cancel, &mut emit);
        // Hold the repository so the worker cannot win a race against the zero budget: the expiry
        // path must be exercised whether the machine is fast or slow.
        let layout = barehand_snapshot::Layout::for_session(&dir, &cfg.cwd);
        let repo = layout.repo_dir.clone();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            barehand_snapshot::with_repo_io(&repo, || {
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
        });
        held_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the test holds the checkpoint repository");
        runtime.first_turn_checkpoint = Some(crate::snapshots::BackgroundSnapshot::start(&dir, &cfg.cwd, "first"));
        // A zero budget: the worker is held, so it cannot have finished yet.
        assert!(!runtime.wait_first_turn_checkpoint(Duration::ZERO));
        assert!(runtime.snapshots.is_none(), "an expired checkpoint is never attached");
        assert!(
            runtime.first_turn_checkpoint.is_none(),
            "the pending handle is released"
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let journal = session::read_journal(&files);
        assert!(
            journal.iter().any(|event| matches!(
                event,
                JournalEvent::Note { text, .. } if text.contains("Per-turn undo is unavailable")
            )),
            "the degradation is visible in the journal"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Notice { text } if text.contains("Per-turn undo is unavailable")
        )));
        // The worker may still finish: whatever it does, no open record may survive.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let mut store = barehand_snapshot::Store::with_layout(
                layout.clone(),
                &cfg.cwd,
                barehand_snapshot::Git::discover().unwrap(),
            );
            if store.load().is_ok() && store.manifest().entries.iter().all(|entry| entry.end.is_some()) {
                break;
            }
            if Instant::now() >= deadline {
                // The worker is still running its own cleanup; it is not this test's assertion to wait.
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_first_turn_snapshot_that_times_out_still_runs_the_shell_command_and_leaves_no_orphan() {
        let (dir, files) = temporary_session();
        let Some(engine) = barehand_shell::registry().resolve_default().cloned() else {
            eprintln!("skipped: no PowerShell installed");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![
                chat_tool_call(
                    "call_1",
                    "shell",
                    json!({"command": "Write-Output 'ran'", "description": "Run a command"}),
                ),
                sse_chunks(&[
                    r#"{"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ]),
            ]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport);
        cfg.engine = Some(engine);
        let cancel = CancelToken::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "run it".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        let output = items
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .and_then(|item| item["output"].as_str())
            .unwrap_or_default();
        assert!(
            output.contains("ran"),
            "the command ran whatever the checkpoint did: {output}"
        );
        // No record may be left open when the turn ends, and any `Changes` note is complete.
        let manifest = barehand_core::paths::read_utf8_no_bom(&dir.join("snapshots.json")).unwrap_or_default();
        assert!(
            !manifest.contains("\"end\": null"),
            "snapshots.json must not hold an entry without an end: {manifest}"
        );
        let journal = session::read_journal(&files);
        assert!(journal.iter().any(|event| matches!(
            event,
            JournalEvent::TurnEnd { status, .. } if status == "replied"
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_later_turn_whose_checkpoint_cannot_be_prepared_stops_before_the_model() {
        let (dir, _) = temporary_session();
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![sse_chunks(&[
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ])]),
            calls: AtomicUsize::new(0),
        });
        let mut cfg = config(&dir, transport.clone());
        cfg.cwd = work.clone();
        // First turn completes a checkpoint, so the session is no longer a first turn.
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "first".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied);
        assert!(dir.join("snapshots.json").exists());
        let calls_before = transport.calls.load(Ordering::SeqCst);
        // Break the checkpoint: the shared repository directory becomes a plain file.
        let layout = barehand_snapshot::Layout::for_session(&dir, &work);
        std::fs::remove_dir_all(&layout.repo_dir).unwrap();
        std::fs::write(&layout.repo_dir, b"not a directory").unwrap();
        let mut events = Vec::new();
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "second".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |event| events.push(event),
        );
        assert_eq!(outcome.status, TurnStatus::Error);
        assert!(outcome.summary.contains("file checkpoint"), "{}", outcome.summary);
        assert_eq!(
            transport.calls.load(Ordering::SeqCst),
            calls_before,
            "no model request was sent for a turn that cannot be undone"
        );
        assert!(
            !events.iter().any(|event| matches!(event, AgentEvent::InputAccepted)),
            "the GUI must keep the unsent draft"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::TurnEnd {
                status: TurnStatus::Error,
                ..
            }
        )));
        let items = transcript::load(&cfg.transcript_path).unwrap().items;
        assert!(
            !items
                .iter()
                .any(|item| transcript::is_message(item, "user") && transcript::text_of(item).contains("second")),
            "the user message was not written into the transcript"
        );
        assert_eq!(std::fs::read_to_string(work.join("tracked.txt")).unwrap(), "one\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A shared response queue for a transport that outlives one turn of a session.
    type Script = Arc<std::sync::Mutex<std::collections::VecDeque<String>>>;

    /// Plays JSON, SSE, stalled streams and `BOOM <status> <message or error object>` replies.
    struct ScriptedTransport {
        queue: Script,
        requests: std::sync::Mutex<Vec<Value>>,
        calls: AtomicUsize,
    }

    impl barehand_http::Transport for ScriptedTransport {
        fn send(
            &self,
            request: &HttpRequest,
            _cancel: &CancelToken,
            sink: &mut dyn ResponseSink,
        ) -> Result<(), HttpError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let body = request
                .body
                .as_ref()
                .map(|bytes| serde_json::from_slice::<Value>(bytes).unwrap_or(Value::Null))
                .unwrap_or(Value::Null);
            self.requests.lock().unwrap().push(body);
            let next = self.queue.lock().unwrap().pop_front().unwrap_or_default();
            if next == "STALL" {
                sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])?;
                let start = sink.idle_since().unwrap();
                sink.on_data(b"data: {\"type\":\"response.created\"}\n\n")?;
                for n in 1..=40 {
                    sink.on_data(format!(": ping\n\ndata: {{\"type\":\"response.in_progress\",\"response\":{{\"usage\":{{\"output_tokens\":{n}}}}}}}\n\n").as_bytes())?;
                }
                assert_eq!(sink.idle_since(), Some(start));
                return Err(HttpError::new(barehand_http::HttpErrorKind::Timeout, "idle").with_partial(true));
            }
            if let Some(rest) = next.strip_prefix("BOOM ") {
                let (status, message) = rest
                    .trim()
                    .split_once(' ')
                    .unwrap_or((rest.trim(), "synthetic failure"));
                let status: u16 = status.parse().unwrap_or(500);
                sink.on_head(status, &[("content-type".into(), "application/json".into())])?;
                let error = serde_json::from_str::<Value>(message).unwrap_or_else(|_| json!({"message":message}));
                sink.on_data(json!({"error":error}).to_string().as_bytes())?;
                return sink.on_end();
            }
            if next.is_empty() {
                sink.on_head(400, &[("content-type".into(), "application/json".into())])?;
                sink.on_data(br#"{"error":{"message":"no reply was scripted for this request"}}"#)?;
                return sink.on_end();
            }
            let content_type = if next.starts_with('{') {
                "application/json"
            } else {
                "text/event-stream"
            };
            sink.on_head(200, &[("content-type".into(), content_type.into())])?;
            sink.on_data(next.as_bytes())?;
            sink.on_end()
        }
    }

    fn scripted(initial: Vec<impl Into<String>>) -> (Arc<ScriptedTransport>, Script) {
        let initial: Vec<String> = initial.into_iter().map(Into::into).collect();
        let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from_iter(initial)));
        let transport = Arc::new(ScriptedTransport {
            queue: Arc::clone(&queue),
            requests: std::sync::Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        (transport, queue)
    }

    impl ScriptedTransport {
        fn bodies(&self) -> Vec<Value> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[test]
    fn winhttp_12152_retries_before_model_output_but_never_replays_it() {
        struct BrokenReply(AtomicUsize, &'static [u8]);
        impl barehand_http::Transport for BrokenReply {
            fn send(&self, _: &HttpRequest, _: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    if !self.1.is_empty() {
                        sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])?;
                        sink.on_data(self.1)?;
                    }
                    return Err(
                        HttpError::new(HttpErrorKind::Protocol, "could not read the HTTP response")
                            .with_win32(12152)
                            .with_partial(!self.1.is_empty()),
                    );
                }
                sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])?;
                sink.on_data(responses_completed("ok").as_bytes())?;
                sink.on_end()
            }
        }
        for (data, request_budget, stream_budget, retry) in [
            ("", 1, 0, true),
            ("", 0, 1, false),
            (": ping\n\n", 0, 1, true),
            ("data: {\"type\":\"response.created\"}\n\n", 1, 0, false),
            (
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
                1,
                1,
                false,
            ),
            (
                "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"name\":\"shell\",\"call_id\":\"c\"}}\n\n",
                1,
                1,
                false,
            ),
        ] {
            let (dir, _) = temporary_session();
            let transport = Arc::new(BrokenReply(AtomicUsize::new(0), data.as_bytes()));
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            cfg.unbounded_connection_retries = true;
            cfg.request_max_retries = Some(request_budget);
            cfg.stream_max_retries = Some(stream_budget);
            let mut warnings = vec![];
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "test".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |event| {
                    if let AgentEvent::Retrying { message, .. } = event {
                        warnings.push(message);
                    }
                },
            );
            assert_eq!(
                transport.0.load(Ordering::SeqCst),
                1 + usize::from(retry),
                "{data:?}: {}",
                outcome.summary
            );
            assert_eq!(warnings.len(), usize::from(retry));
            if retry {
                assert!(warnings[0].contains("12152"));
                assert_eq!(outcome.final_text, "ok");
            } else {
                assert_eq!(outcome.status, TurnStatus::Error);
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn responses_disconnect_spends_only_the_stream_budget_without_changing_layout() {
        use barehand_http::{Upgrade, WebSocket};
        #[derive(Default)]
        struct Endpoint(AtomicUsize);
        struct Socket(bool);
        impl WebSocket for Socket {
            fn send_text(&mut self, frame: String, _: &CancelToken) -> Result<(), HttpError> {
                assert_eq!(
                    serde_json::from_str::<Value>(&frame).unwrap()["input"][0]["role"],
                    "developer"
                );
                Ok(())
            }
            fn receive_text(&mut self, _: Instant, _: &CancelToken) -> Result<String, HttpError> {
                if self.0 {
                    return Err(HttpError::new(HttpErrorKind::Network, "reset"));
                }
                Ok(responses_completed("ok")
                    .trim()
                    .strip_prefix("data: ")
                    .unwrap()
                    .to_owned())
            }
        }
        impl barehand_http::Transport for Endpoint {
            fn upgrade(&self, _: &HttpRequest, _: &CancelToken) -> Result<Upgrade, HttpError> {
                let first = self.0.fetch_add(1, Ordering::SeqCst) == 0;
                Ok(Upgrade::Connected(Box::new(Socket(first)), vec![]))
            }
            fn send(&self, _: &HttpRequest, _: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
                sink.on_head(200, &[("content-type".into(), "text/event-stream".into())])?;
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    sink.on_data(b"data: {\"type\":\"response.created\"}\n\n")?;
                    return Err(HttpError::new(HttpErrorKind::Network, "reset").with_partial(true));
                }
                sink.on_data(responses_completed("ok").as_bytes())?;
                sink.on_end()
            }
        }
        for socket in [false, true] {
            for limit in [0, 1] {
                let (dir, files) = temporary_session();
                let endpoint = Arc::new(Endpoint::default());
                let mut cfg = config(&dir, endpoint.clone());
                cfg.style = ApiStyle::Responses;
                cfg.supports_websockets = socket;
                cfg.unbounded_connection_retries = true;
                cfg.request_max_retries = Some(0);
                cfg.stream_max_retries = Some(limit);
                let mut retries = vec![];
                let outcome = crate::run_turn(
                    &cfg,
                    Start::NewUser {
                        text: "one".into(),
                        images: vec![],
                    },
                    &CancelToken::new(),
                    &mut |e| {
                        if let AgentEvent::Retrying { retry, message, .. } = e {
                            retries.push((retry, message));
                        }
                    },
                );
                assert_eq!(endpoint.0.load(Ordering::SeqCst), 1 + limit as usize);
                assert_eq!(retries.len(), limit as usize);
                if limit == 0 {
                    assert_eq!(outcome.status, TurnStatus::Error);
                } else {
                    assert_eq!(outcome.final_text, "ok", "{}", outcome.summary);
                    assert_eq!(retries, [(1, "reset".to_owned())]);
                    assert!(
                        session::read_journal(&files)
                            .iter()
                            .any(|event| matches!(event, JournalEvent::Note { text, .. } if text == "Retry 1: reset"))
                    );
                }
                assert!(load_run_state(&files).unwrap().responses_developer_prefix);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[test]
    fn declared_upstream_break_withdraws_only_resettable_output_and_spends_one_stream_retry() {
        let partial = r#"{"type":"response.output_text.delta","delta":"discard this"}"#;
        let failed = r#"{"type":"response.failed","response":{"error":{"code":"upstream_stream_break","message":"Upstream stream ended prematurely; safe to retry","status":502}}}"#;
        let envelope = r#"{"type":"error","code":"upstream_stream_break","message":"Upstream stream ended prematurely; safe to retry (status 502)"}"#;
        let tool = r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"one","name":"shell"}}"#;
        for (frames, resettable, limit, recover) in [
            (&[partial, failed][..], true, 1, true),
            (&[tool, envelope], true, 1, true),
            (&[failed], false, 1, true),
            (&[partial, failed], false, 1, false),
            (&[partial, failed], true, 0, false),
            (
                &[
                    partial,
                    r#"{"type":"error","code":"upstream_stream_break","status":401}"#,
                ],
                true,
                1,
                false,
            ),
            (
                &[
                    partial,
                    r#"{"type":"error","code":"server_error","message":"safe to retry","status":502}"#,
                ],
                true,
                1,
                false,
            ),
        ] {
            let (dir, _) = temporary_session();
            let (transport, _) = scripted(vec![sse_chunks(frames), responses_completed("recovered")]);
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            cfg.resettable_stream = resettable;
            cfg.request_max_retries = Some(0);
            cfg.stream_max_retries = Some(limit);
            let mut warnings = Vec::new();
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "one".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |event| {
                    if let AgentEvent::Retrying { retry, message, .. } = event {
                        assert_eq!(retry, 1);
                        warnings.push(message);
                    }
                },
            );
            let requests = transport.bodies();
            assert_eq!(warnings.len(), usize::from(recover), "{frames:?}: {}", outcome.summary);
            assert_eq!(requests.len(), 1 + warnings.len());
            if recover {
                assert!(warnings[0].contains("upstream_stream_break"));
                assert_eq!(requests[0], requests[1]);
                assert_eq!(outcome.final_text, "recovered");
                let transcript = std::fs::read_to_string(dir.join("transcript.json")).unwrap();
                assert!(!transcript.contains("discard this"));
                assert!(!transcript.contains("function_call_output"));
            } else {
                assert_eq!(outcome.status, TurnStatus::Error);
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn responses_stream_without_usable_output_switches_layout_only_once() {
        for first in [
            "STALL".to_owned(),
            sse_chunks(&[r#"{"type":"response.created"}"#, "[DONE]"]),
            sse_chunks(&[r#"{"type":"response.failed","response":{"error":{"message":"Instructions are required"}}}"#]),
            sse_chunks(&[r#"{"type":"error","code":"missing_required_parameter","param":"instructions"}"#]),
            responses_completed(""),
        ] {
            let (dir, files) = temporary_session();
            let stalled = first == "STALL";
            let (transport, _) = scripted(vec![first, responses_completed("recovered")]);
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            cfg.request_max_retries = Some(0);
            cfg.stream_max_retries = Some(0);
            let mut events = vec![];
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "one".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |e| events.push(e),
            );
            assert_eq!(outcome.final_text, "recovered", "{}", outcome.summary);
            let bodies = transport.bodies();
            assert_eq!(bodies.len(), 2);
            assert_eq!(bodies[0]["input"][0]["content"][0]["text"], bodies[1]["instructions"]);
            assert_eq!(bodies[0]["input"][1], bodies[1]["input"][0]);
            let saved = load_run_state(&files).unwrap();
            assert!(!saved.responses_developer_prefix);
            if stalled {
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e, AgentEvent::OutputTokens { tokens: 40 }))
                );
                assert_eq!(saved.output_tokens, 1, "provisional usage must not be billed twice");
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn responses_never_switch_layout_after_output_or_on_cancellation() {
        for frame in [
            r#"{"type":"response.output_text.delta","delta":"part"}"#,
            r#"{"type":"response.reasoning.delta","delta":"thinking"}"#,
            r#"{"type":"response.reasoning_summary_part.done","part":{"text":"summary"}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{"}"#,
            r#"{"type":"response.refusal.delta","delta":"no"}"#,
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"one","name":"shell"}}"#,
            r#"{"type":"response.created"}"#,
        ] {
            let (dir, _) = temporary_session();
            let (transport, _) = scripted(vec![sse_chunks(&[
                frame,
                r#"{"type":"error","message":"Instructions required"}"#,
            ])]);
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            let cancel = CancelToken::new();
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "one".into(),
                    images: vec![],
                },
                &cancel,
                &mut |event| {
                    if matches!(event, AgentEvent::Retrying { .. }) {
                        assert!(frame.contains("response.created"), "replayed {frame}");
                        cancel.cancel();
                    }
                },
            );
            assert_eq!(
                outcome.status,
                if frame.contains("response.created") {
                    TurnStatus::Interrupted
                } else {
                    TurnStatus::Error
                }
            );
            assert_eq!(transport.bodies().len(), 1);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn retry_after_repeated_parameter_errors_keeps_the_journal_and_context() {
        let (dir, files) = temporary_session();
        let bad = "BOOM 400 invalid_parameter: Field 'max_output_tokens' must be at most 128000";
        let (transport, _) = scripted(vec![
            responses_completed("previous reply"),
            bad.into(),
            bad.into(),
            responses_completed("fixed"),
        ]);
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Responses;
        let run = |start| crate::run_turn(&cfg, start, &CancelToken::new(), &mut |_| {});
        let user = |text: &str| Start::NewUser {
            text: text.into(),
            images: vec![],
        };
        assert_eq!(run(user("previous")).status, TurnStatus::Replied);
        assert_eq!(run(user("keep this input")).status, TurnStatus::Error);
        let retry = || {
            let journal = session::read_journal(&files);
            let Some(JournalEvent::TurnEnd { ts, .. }) = journal.last() else {
                panic!("missing receipt")
            };
            Start::Retry { failed_at: *ts }
        };
        let before = std::fs::read(files.journal()).unwrap();
        let context = std::fs::read(files.transcript()).unwrap();
        let failed = run(retry());
        assert!(failed.summary.contains("max_output_tokens"), "{}", failed.summary);
        assert_eq!(failed.status, TurnStatus::Error);
        assert_eq!(std::fs::read(files.transcript()).unwrap(), context);
        let after = std::fs::read(files.journal()).unwrap();
        assert!(after.starts_with(&before) && after.len() > before.len());
        let stale = retry();
        assert_eq!(run(retry()).final_text, "fixed");
        assert_eq!(run(stale).status, TurnStatus::Error);
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 4);
        assert_eq!(bodies[1], bodies[2]);
        assert_eq!(bodies[2], bodies[3]);
        assert_eq!(
            session::read_journal(&files)
                .iter()
                .filter(|e| matches!(e, JournalEvent::User { .. }))
                .count(),
            2
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn responses_layout_and_explicit_fallback_survive_resume() {
        for reject in [false, true] {
            let (dir, files) = temporary_session();
            let mut script = vec![responses_completed("first"), responses_completed("second")];
            if reject {
                script.insert(0, "BOOM 400 Instructions are required".into());
            }
            let (transport, _) = scripted(script);
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            cfg.request_max_retries = Some(0);
            cfg.stream_max_retries = Some(0);
            let prompt = prompt_for(&cfg);
            for text in ["one", "two"] {
                let result = crate::run_turn(
                    &cfg,
                    Start::NewUser {
                        text: text.into(),
                        images: vec![],
                    },
                    &CancelToken::new(),
                    &mut |_| {},
                );
                assert_eq!(result.status, TurnStatus::Replied, "{}", result.summary);
                assert_eq!(result.model_calls, 1);
                assert_eq!(load_run_state(&files).unwrap().responses_developer_prefix, !reject);
            }
            let bodies = transport.bodies();
            assert_eq!(bodies.len(), 2 + usize::from(reject));
            for (n, body) in bodies.iter().enumerate() {
                if n == 0 || !reject {
                    assert!(body.get("instructions").is_none());
                    assert_eq!(body["input"][0]["role"], "developer");
                    assert_eq!(body["input"][0]["content"][0]["text"], prompt);
                    assert_eq!(body["input"][1]["role"], "user");
                } else {
                    assert_eq!(body["instructions"], prompt);
                    assert_eq!(body["input"][0]["role"], "user");
                }
            }
            let doc = transcript::load(&files.transcript()).unwrap();
            assert_eq!(
                transcript::all_system_text(&doc.items).as_deref(),
                Some(prompt.as_str())
            );
            assert_eq!(
                doc.items
                    .iter()
                    .filter(|i| transcript::message_text(i) == prompt)
                    .count(),
                1
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn is_reminder(item: &Value) -> bool {
        transcript::is_message(item, "developer") && transcript::is_progress_reminder(&transcript::message_text(item))
    }

    #[test]
    fn only_standalone_progress_notes_are_retired_in_on_mode() {
        let text = transcript::meter_note(MeterKind::Reminder, 1, 100, 0, 0, 3.0);
        let note = transcript::developer_note(&text);
        let mut annotated = note.clone();
        annotated["extra"] = json!(1);
        let mut more = note.clone();
        more["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"input_text","text":"Keep this"}));
        let mut other = note.clone();
        other.as_object_mut().unwrap().remove("content");
        other["extra"] = json!(1);
        let mut keep = vec![
            other,
            transcript::user_message(&text, &[]),
            transcript::developer_note(&format!("{text}\nOther instructions")),
            transcript::developer_note(&text.replace("1%", "keep this")),
            annotated,
            more,
            transcript::developer_note("Other notes"),
        ];
        let mut items = keep.clone();
        items.extend([note.clone(), note, transcript::developer_note(LEGACY_REMINDER)]);
        assert!(!retire_notes(&mut items, ProgressUpdates::Off));
        assert!(!retire_notes(&mut items, ProgressUpdates::InjectOnly));
        assert!(retire_notes(&mut items, ProgressUpdates::On));
        let meter = transcript::developer_note(text.lines().next().unwrap());
        keep.extend([meter.clone(), meter]);
        assert_eq!(items, keep);
        assert!(!retire_notes(&mut items, ProgressUpdates::On));
        let mut unchanged_len = vec![transcript::developer_note(&text)];
        assert!(retire_notes(&mut unchanged_len, ProgressUpdates::On));
        assert_eq!(unchanged_len, keep[keep.len() - 1..]);
    }

    #[test]
    fn reminder_intervals_survive_visible_progress_but_turn_usage_stays_cumulative() {
        for mode in [ProgressUpdates::InjectOnly, ProgressUpdates::On] {
            let (dir, files) = temporary_session();
            let mut replies: Vec<_> = (0..21)
                .map(|i| responses_tool_call(&format!("c{i}"), "echo", json!({})))
                .collect();
            replies[10] = sse_chunks(&[&json!({
                "type": "response.completed",
                "response": {"status": "completed", "output": [
                    {"type":"message", "id":"m", "content":[{"type":"output_text", "text":"Working"}]},
                    {"type":"function_call", "id":"fc10", "call_id":"c10", "name":"echo", "arguments":"{}"}
                ], "usage":{"input_tokens":30,"input_tokens_details":{"cached_tokens":23},"output_tokens":2}}
            })
            .to_string()]);
            replies.push(responses_completed("done"));
            let (transport, _) = scripted(replies);
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            cfg.progress_updates = mode;
            offer_mock(&mut cfg, "echo");
            cfg.custom_tool = Some(Arc::new(|_, _| "ok".into()));
            let result = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "hello".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |_| {},
            );
            assert_eq!(result.status, TurnStatus::Replied, "{}", result.summary);
            let bodies = transport.bodies();
            for (i, expected) in [(10, " · Uncached 50 · Out 10 · "), (21, " · Uncached 57 · Out 22 · ")] {
                let item = bodies[i]["input"].as_array().unwrap().last().unwrap();
                assert!(
                    is_reminder(item) && transcript::message_text(item).contains(expected),
                    "{item}"
                );
            }
            let doc = transcript::load(&files.transcript()).unwrap();
            let end = transcript::message_text(doc.items.last().unwrap());
            assert!(
                end.starts_with("[Turn ") && end.contains(" · Uncached 112 · Out 23 · "),
                "{end}"
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn progress_modes_persist_the_exact_meter_with_or_without_the_instruction() {
        for mode in [ProgressUpdates::Off, ProgressUpdates::InjectOnly, ProgressUpdates::On] {
            let (dir, files) = temporary_session();
            let mut replies: Vec<_> = (0..11)
                .map(|i| responses_tool_call(&format!("c{i}"), "echo", json!({})))
                .collect();
            replies.push(responses_completed("done"));
            let (transport, _) = scripted(replies);
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            cfg.progress_updates = mode;
            offer_mock(&mut cfg, "echo");
            cfg.custom_tool = Some(Arc::new(|_, _| "ok".into()));
            let result = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "hello".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |_| {},
            );
            assert_eq!(result.status, TurnStatus::Replied, "{}", result.summary);
            let bodies = transport.bodies();
            let has = |i: usize| bodies[i]["input"].as_array().unwrap().iter().any(is_reminder);
            assert_eq!(has(10), mode != ProgressUpdates::Off);
            assert_eq!(has(11), mode == ProgressUpdates::InjectOnly);
            let expected = match mode {
                ProgressUpdates::Off => Vec::new(),
                ProgressUpdates::InjectOnly => vec![bodies[10]["input"].as_array().unwrap().last().unwrap().clone()],
                ProgressUpdates::On => {
                    let sent = bodies[10]["input"].as_array().unwrap().last().unwrap();
                    vec![transcript::developer_note(
                        transcript::message_text(sent).lines().next().unwrap(),
                    )]
                }
            };
            let check = |items: &[Value]| {
                let meters: Vec<_> = items
                    .iter()
                    .filter(|item| transcript::message_text(item).starts_with("[Reminder]"))
                    .cloned()
                    .collect();
                assert_eq!(meters, expected);
            };
            check(bodies[11]["input"].as_array().unwrap());
            for path in [files.transcript(), files.accepted_transcript()] {
                check(&transcript::load(&path).unwrap().items);
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn progress_instructions_never_enter_a_checkpoint_even_during_external_pruning_and_cancellation() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(
            (1..=33)
                .map(|i| responses_tool_call(&format!("c{i}"), "echo", json!({})))
                .collect(),
        );
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Responses;
        cfg.progress_updates = ProgressUpdates::On;
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        let checkpoints = [files.transcript(), files.accepted_transcript(), edit_tail_path(&files)];
        let check = |paths: &[PathBuf]| {
            for path in paths {
                if let Ok(bytes) = std::fs::read_to_string(path) {
                    assert!(!bytes.contains(transcript::PROGRESS_REMINDER), "{}", path.display());
                }
            }
        };
        let paths = checkpoints.clone();
        let count = AtomicUsize::new(0);
        offer_mock(&mut cfg, "echo");
        cfg.custom_tool = Some(Arc::new(move |_, _| {
            let i = count.fetch_add(1, Ordering::Relaxed) + 1;
            check(&paths);
            if matches!(i, 10 | 11 | 20 | 30 | 33) {
                let mut doc = transcript::load(&paths[0]).unwrap();
                doc.items.retain(|v| v["call_id"] != format!("c{}", i - 2));
                // Simulate an editor working from an older version of the same file.
                doc.items.insert(2, transcript::developer_note(LEGACY_REMINDER));
                transcript::save(&paths[0], &doc).unwrap();
            }
            if i == 33 {
                stop.cancel();
            }
            "ok".into()
        }));
        let result = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "test".into(),
                images: vec![],
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(result.status, TurnStatus::Interrupted, "{}", result.summary);
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 33);
        for (i, body) in bodies.iter().enumerate() {
            let input = body["input"].as_array().unwrap();
            assert_eq!(
                input.iter().filter(|v| is_reminder(v)).count(),
                usize::from(matches!(i, 10 | 20 | 30)),
                "request {}",
                i + 1
            );
        }
        check(&checkpoints);
        assert!(checkpoints[2].exists());
        let doc = transcript::load(&checkpoints[0]).unwrap();
        assert_eq!(
            doc.items
                .iter()
                .filter(|v| transcript::message_text(v).starts_with("[Reminder]"))
                .count(),
            3
        );
        for i in [11, 21, 31] {
            let input = bodies[i]["input"].as_array().unwrap();
            let [.., meter, call, result] = input.as_slice() else {
                panic!("missing tool batch")
            };
            assert!(transcript::message_text(meter).starts_with("[Reminder]"));
            assert_eq!(call["type"], "function_call");
            assert_eq!(result["call_id"], call["call_id"]);
            assert_eq!(result["output"], "ok");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn progress_reminder_expires_before_the_next_tool_even_without_visible_text() {
        let (dir, files) = temporary_session();
        let mut replies: Vec<_> = (0..11)
            .map(|i| responses_tool_call(&format!("c{i}"), "echo", json!({})))
            .collect();
        replies.push(sse_chunks(&[&json!({
            "type": "response.completed",
            "response": {"status": "completed", "output": [
                {"type":"message", "id":"m", "content":[{"type":"output_text", "text":"Checking now"}]},
                {"type":"function_call", "id":"fc11", "call_id":"c11", "name":"echo", "arguments":"{}"}
            ]}
        })
        .to_string()]));
        replies.push(responses_completed("done"));
        let (transport, _) = scripted(replies);
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Responses;
        cfg.progress_updates = ProgressUpdates::On;
        let path = files.transcript();
        offer_mock(&mut cfg, "echo");
        cfg.custom_tool = Some(Arc::new(move |_, _| {
            let live = std::fs::read_to_string(&path).unwrap();
            assert!(!live.contains(transcript::PROGRESS_REMINDER));
            "result".into()
        }));
        transcript::save(
            &files.transcript(),
            &TranscriptDocument::new(vec![transcript::user_message("task", &[])]),
        )
        .unwrap();
        let result = crate::run_turn(&cfg, Start::Existing, &CancelToken::new(), &mut |_| {});
        assert_eq!(result.status, TurnStatus::Replied, "{}", result.summary);
        let bodies = transport.bodies();
        let input = |index: usize| bodies[index]["input"].as_array().unwrap();
        assert!((0..10).all(|index| !input(index).iter().any(is_reminder)));
        let reminder = input(10).last().unwrap();
        assert!(is_reminder(reminder));
        assert!(transcript::message_text(reminder).contains(" · Uncached 50 · Out 10 · Elapsed "));
        assert!(input(11).starts_with(&input(10)[..input(10).len() - 1]));
        assert!(!input(11).iter().any(is_reminder));
        let mut prefix = input(11).clone();
        prefix.push(transcript::assistant_message("Checking now"));
        assert!(input(12).starts_with(&prefix));
        assert!(!input(12).iter().any(is_reminder));
        assert!(
            !std::fs::read_to_string(files.transcript())
                .unwrap()
                .contains(transcript::PROGRESS_REMINDER)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn responses_tool_continuation_uses_one_stable_prefix() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(vec![
            responses_tool_call("call_echo", "echo", json!({})),
            responses_completed("done"),
        ]);
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Responses;
        offer_mock(&mut cfg, "echo");
        cfg.custom_tool = Some(Arc::new(|_, _| "result".into()));
        transcript::save(
            &files.transcript(),
            &TranscriptDocument::new(vec![transcript::user_message("task", &[])]),
        )
        .unwrap();
        let result = crate::run_turn(&cfg, Start::Existing, &CancelToken::new(), &mut |_| {});
        assert_eq!(result.status, TurnStatus::Replied, "{}", result.summary);
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 2);
        let prefix = bodies[0]["input"].as_array().unwrap();
        assert_eq!(prefix[0], transcript::developer_note(&prompt_for(&cfg)));
        assert!(bodies[1]["input"].as_array().unwrap().starts_with(prefix));
        assert!(bodies.iter().all(|body| body.get("instructions").is_none()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn responses_fallback_is_not_a_general_retry() {
        for (error, attempts) in [
            ("BOOM 422 developer role not supported", 2),
            ("BOOM 400 invalid tool call", 1),
        ] {
            let (dir, _) = temporary_session();
            let (transport, _) = scripted(vec![error, error]);
            let mut cfg = config(&dir, transport.clone());
            cfg.style = ApiStyle::Responses;
            let result = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "one".into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |_| {},
            );
            assert_eq!(result.status, TurnStatus::Error);
            assert_eq!(transport.calls.load(Ordering::SeqCst), attempts);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn existing_responses_history_keeps_top_level_instructions_even_without_counters() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(vec![responses_completed("done")]);
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Responses;
        transcript::save(
            &files.transcript(),
            &TranscriptDocument::new(vec![
                transcript::user_message("previous", &[]),
                transcript::assistant_message("answer"),
            ]),
        )
        .unwrap();
        let result = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "next".into(),
                images: vec![],
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(result.status, TurnStatus::Replied);
        let body = &transport.bodies()[0];
        assert_eq!(body["instructions"], prompt_for(&cfg));
        assert_eq!(body["input"][0]["role"], "user");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn plain_reply() -> String {
        sse_chunks(&[
            r#"{"choices":[{"delta":{"content":"reply"},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ])
    }

    /// The chat-wire user texts of a recorded request body, in order. A message with image parts
    /// carries its text in a `{"type":"text"}` part of a content array; a plain one is a string.
    fn request_user_texts(body: &Value) -> Vec<String> {
        body.get("messages")
            .and_then(Value::as_array)
            .map(|messages| {
                messages
                    .iter()
                    .filter(|message| message.get("role").and_then(Value::as_str) == Some("user"))
                    .filter_map(|message| match message.get("content") {
                        Some(Value::String(text)) => Some(text.clone()),
                        Some(Value::Array(parts)) => Some(
                            parts
                                .iter()
                                .filter_map(|part| part.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n"),
                        ),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether a recorded request body carries a tool result with `content` equal to `output`.
    /// (The chat wire shortens call ids, so identifying a result by its text is unambiguous.)
    fn request_has_tool_output(body: &Value, output: &str) -> bool {
        body.get("messages").and_then(Value::as_array).is_some_and(|messages| {
            messages.iter().any(|message| {
                message.get("role").and_then(Value::as_str) == Some("tool")
                    && message.get("content").and_then(Value::as_str) == Some(output)
            })
        })
    }

    #[test]
    fn a_second_edit_before_a_save_does_not_repeat_or_drop_items() {
        for drop_first in [true, false] {
            // `true` drops the leading item from the grown list; `false` keeps the whole list.
            let (dir, files) = temporary_session();
            let transport = Arc::new(FakeTransport {
                responses: std::sync::Mutex::new(vec![]),
                calls: AtomicUsize::new(0),
            });
            let cfg = config(&dir, transport);
            let doc = TranscriptDocument::new(vec![
                transcript::system_message(&prompt_for(&cfg)),
                transcript::user_message("u1", &[]),
                transcript::assistant_message("a1"),
            ]);
            let cancel = CancelToken::new();
            let mut ignore = |_| {};
            let mut runtime = runtime_on_saved_transcript(&cfg, &files, &doc, &cancel, &mut ignore);
            // The first edit grows the transcript on disk (u1,a1 -> u1,a1,u2,a2); it is adopted.
            let grown = vec![
                transcript::system_message(&prompt_for(&cfg)),
                transcript::user_message("u1", &[]),
                transcript::assistant_message("a1"),
                transcript::user_message("u2", &[]),
                transcript::assistant_message("a2"),
            ];
            transcript::save(&cfg.transcript_path, &TranscriptDocument::new(grown.clone())).unwrap();
            assert!(runtime.adopt_edits(), "the grown edit is adopted");
            assert_eq!(runtime.saved_len, grown.len(), "the saved length follows the file");
            // The current turn appends its own output, not saved yet...
            runtime.doc.items.push(transcript::user_message("u3", &[]));
            // ...and a second edit arrives on disk before the next save: either the grown list
            // minus its first item or the unchanged grown list.
            let second: Vec<Value> = if drop_first { grown[1..].to_vec() } else { grown };
            // The second write carries different formatting (as an editor's write does), so even
            // the unchanged-list case is a real external edit rather than an identical rewrite.
            let mut text = transcript::encode(&TranscriptDocument::new(second.clone()));
            text = text.replace("\n\t", "\n ");
            let path = &cfg.transcript_path;
            barehand_core::paths::atomic_write(path, text.as_bytes()).unwrap();
            assert!(runtime.adopt_edits(), "the second edit is adopted");
            let texts: Vec<String> = runtime.doc.items.iter().map(transcript::text_of).collect();
            let mut expected: Vec<String> = second.iter().map(transcript::text_of).collect();
            expected.push("u3".into());
            assert_eq!(texts, expected, "drop_first={drop_first}");
            assert_eq!(runtime.saved_len, second.len());
            drop(runtime);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_second_non_append_edit_preserves_the_unsaved_image_tail() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let base = vec![
            transcript::system_message(&prompt_for(&cfg)),
            transcript::user_message("question", &[]),
            transcript::assistant_message("answer"),
        ];
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_on_saved_transcript(
            &cfg,
            &files,
            &TranscriptDocument::new(base.clone()),
            &cancel,
            &mut ignore,
        );
        // First edit: the file is replaced with an edited prefix and two images appended.
        let mut edited = base;
        edited[1] = transcript::user_message("edited question", &[]);
        let image = json!({"type":"message","role":"user","content":[
            {"type":"input_text","text":"caption"},
            {"type":"input_image","image_url":"data:image/png;base64,AAAA"}
        ]});
        let mut on_disk = edited.clone();
        on_disk.extend([image.clone(), image]);
        transcript::save(&cfg.transcript_path, &TranscriptDocument::new(on_disk.clone())).unwrap();
        assert!(runtime.adopt_edits());
        assert_eq!(runtime.doc.items, on_disk);
        // The current turn appends its own unsaved item, then a second edit rewrites the file's
        // prefix while keeping the images. The unsaved item must be kept at the end, after the
        // edited file content.
        runtime.doc.items.push(transcript::user_message("current turn", &[]));
        let mut second = on_disk.clone();
        second[1] = transcript::user_message("second edited question", &[]);
        transcript::save(&cfg.transcript_path, &TranscriptDocument::new(second.clone())).unwrap();
        assert!(runtime.adopt_edits());
        let mut expected = second.clone();
        expected.push(transcript::user_message("current turn", &[]));
        assert_eq!(runtime.doc.items, expected);
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_second_edit_after_shortening_history_keeps_the_unsaved_tool_call_and_result() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let mut doc = TranscriptDocument::new(vec![
            transcript::system_message(&prompt_for(&cfg)),
            transcript::user_message("question", &[]),
            transcript::assistant_message("old answer"),
        ]);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_on_saved_transcript(&cfg, &files, &doc, &cancel, &mut ignore);
        // The first edit shortens history to just the question (the system prompt stays in this
        // transcript because the runtime derives it).
        doc.items = vec![
            transcript::system_message(&prompt_for(&cfg)),
            transcript::user_message("question", &[]),
        ];
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        assert!(runtime.adopt_edits());
        // The runtime runs a tool call and appends its call and result, unsaved.
        let call = transcript::function_call("c1", "bash", "{}");
        let result = transcript::function_call_output("c1", "done");
        runtime.doc.items.extend([call.clone(), result.clone()]);
        // A second edit replaces the question with a revised one.
        doc.items = vec![
            transcript::system_message(&prompt_for(&cfg)),
            transcript::user_message("revised question", &[]),
        ];
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        assert!(runtime.adopt_edits());
        let expected = vec![
            transcript::system_message(&prompt_for(&cfg)),
            transcript::user_message("revised question", &[]),
            call,
            result,
        ];
        assert_eq!(runtime.doc.items, expected);
        assert_eq!(runtime.saved_len, 2);
        assert_eq!(runtime.edit_tail, expected[2..].to_vec());
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn image_message(item: &Value) -> bool {
        item["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|p| p["type"] == "input_image"))
    }

    #[test]
    fn rejecting_an_image_appended_during_a_tool_keeps_the_call_and_its_result_together() {
        let (dir, _) = temporary_session();
        let (transport, _) = scripted(vec![
            chat_tool_call("call_image", "work", json!({})),
            "BOOM 400 no tool call found for output".into(),
            plain_reply(),
        ]);
        let mut cfg = config(&dir, transport.clone());
        let path = cfg.transcript_path.clone();
        offer_mock(&mut cfg, "work");
        cfg.custom_tool = Some(Arc::new(move |_, _| {
            let mut doc = transcript::load(&path).unwrap();
            doc.items.push(json!({"type":"message","role":"user","content":[
                {"type":"input_image","image_url":"data:image/png;base64,AAAA"}
            ]}));
            transcript::save(&path, &doc).unwrap();
            "captured".to_owned()
        }));
        let outcome = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "inspect".into(),
                images: vec![],
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(outcome.status, TurnStatus::Replied, "{}", outcome.summary);
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 3);
        assert!(request_has_tool_output(&bodies[2], "captured"));
        let saved = transcript::load(&cfg.transcript_path).unwrap();
        assert!(!saved.items.iter().any(image_message));
        let pair: Vec<_> = saved
            .items
            .iter()
            .filter(|item| item["call_id"] == "call_image")
            .map(|item| &item["type"])
            .collect();
        assert_eq!(pair, ["function_call", "function_call_output"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_rejected_edit_restores_last_accepted_and_keeps_new_message_and_tool_results() {
        let (dir, _files) = temporary_session();
        let (transport, _queue) = scripted(vec![
            chat_tool_call("call_bash_1", "work", json!({"text": "go"})),
            plain_reply(),
            "BOOM 400 no tool call found for output".into(),
            plain_reply(),
        ]);
        let mut cfg = config(&dir, transport.clone());
        cfg.cwd = dir.clone();
        offer_mock(&mut cfg, "work");
        cfg.custom_tool = Some(Arc::new(|_: &str, _: &Value| "done".into()));
        let cancel = CancelToken::new();
        let first = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "first".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(first.status, TurnStatus::Replied, "{}", first.summary);
        // An external edit adds an orphan tool output: the next request will be rejected with 400.
        let mut doc = transcript::load(&cfg.transcript_path).unwrap();
        doc.items
            .push(json!({"type": "function_call_output", "call_id": "orphan", "output": "invalid edit"}));
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let image = UserImage {
            file_name: "pic.png".into(),
            data_uri: "data:image/png;base64,AAAA".into(),
            detail: "auto".into(),
        };
        let second = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "next".into(),
                images: vec![image],
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(second.status, TurnStatus::Replied, "{}", second.summary);
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 4, "two turns plus the rejected request and retry");
        let rejected = &bodies[2];
        let retry = &bodies[3];
        assert!(
            request_has_tool_output(rejected, "invalid edit"),
            "the edited transcript with the orphan was sent: {rejected}"
        );
        assert!(
            !request_has_tool_output(retry, "invalid edit"),
            "the orphan output is gone from the retry: {retry}"
        );
        assert!(
            request_has_tool_output(retry, "done"),
            "the completed tool call and result are kept in the retry: {retry}"
        );
        assert!(
            request_user_texts(retry).iter().any(|text| text == "next"),
            "the new user message is kept: {:?}",
            request_user_texts(retry)
        );
        assert!(
            retry.to_string().contains("data:image/png;base64,AAAA"),
            "the attachment is still in the retry"
        );
        assert!(
            request_user_texts(retry)
                .iter()
                .any(|text| text.starts_with("[BH] The API rejected")
                    && text.contains("last accepted transcript was restored")),
            "the harness note reaches the model: {:?}",
            request_user_texts(retry)
        );
        // The saved transcript holds the restored history, the new message, the tool round, no orphan.
        let saved = transcript::load(&cfg.transcript_path).unwrap();
        assert!(
            !saved
                .items
                .iter()
                .any(|item| item.get("call_id") == Some(&json!("orphan")))
        );
        assert!(saved.items.iter().any(|item| transcript::text_of(item) == "next"));
        assert!(
            saved
                .items
                .iter()
                .any(|item| item["type"] == "function_call_output" && item["call_id"] == "call_bash_1")
        );
        assert!(
            !edit_tail_path(&SessionFiles::new(dir.clone())).exists(),
            "the recovery tail is cleared"
        );
        assert!(saved.items.iter().any(|item| transcript::is_message(item, "developer")
            && transcript::text_of(item).contains("last accepted transcript was restored")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_rejected_edit_recovery_survives_a_fresh_agent_instance() {
        let (dir, files) = temporary_session();
        let (transport, queue) = scripted(vec![
            // turn 1: first exchange
            plain_reply(),
            // turn 2: the edited transcript is sent, the API fails before judging it (401)
            "BOOM 401".into(),
            // turn 3: the edit is sent again and rejected with 400; the retry succeeds
            "BOOM 400 no tool call found for output".into(),
            plain_reply(),
        ]);
        let mut cfg = config(&dir, transport.clone());
        cfg.cwd = dir.clone();
        let cancel = CancelToken::new();
        let first = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "first".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(first.status, TurnStatus::Replied);
        // External edit: an orphan output appended to the accepted transcript.
        let mut doc = transcript::load(&cfg.transcript_path).unwrap();
        doc.items
            .push(json!({"type": "function_call_output", "call_id": "orphan", "output": "invalid edit"}));
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        // Turn 2 adds a new message; its request is not judged (401), so the edit stays pending.
        let second = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "next".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(second.status, TurnStatus::Error);
        // The pending flag and tail are persisted beside the transcript.
        let persisted = transcript::load(&cfg.transcript_path).unwrap();
        assert!(
            persisted
                .items
                .iter()
                .any(|item| item.get("call_id") == Some(&json!("orphan"))),
            "the unaccepted edit is still on disk"
        );
        assert!(edit_tail_path(&files).exists(), "the pending tail is persisted");
        assert_eq!(
            std::fs::read(files.last_good_transcript()).unwrap(),
            std::fs::read(files.accepted_transcript()).unwrap()
        );
        assert_eq!(
            session::read_journal(&files)
                .iter()
                .filter(|e| matches!(e, JournalEvent::Edit { .. }))
                .count(),
            1
        );
        // A fresh runtime (new process) starts on the same session; its next turn is rejected and
        // must still restore the accepted copy, keeping the tail.
        let third = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "again".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(third.status, TurnStatus::Replied, "{}", third.summary);
        let bodies = transport.bodies();
        let retry = bodies.last().unwrap();
        assert!(
            !request_has_tool_output(retry, "invalid edit"),
            "orphan not resurrected"
        );
        let texts = request_user_texts(retry);
        for expected in ["first", "next", "again"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "message {expected} survives restart recovery: {texts:?}"
            );
        }
        // The accepted copy was not overwritten by the failed edit and the retry was accepted.
        let saved = transcript::load(&cfg.transcript_path).unwrap();
        assert!(
            !saved
                .items
                .iter()
                .any(|item| item.get("call_id") == Some(&json!("orphan")))
        );
        assert!(!edit_tail_path(&SessionFiles::new(dir.clone())).exists());
        let _ = std::sync::Arc::strong_count(&queue);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_rewound_message_stays_removed_when_an_earlier_edit_is_rejected() {
        let (dir, files) = temporary_session();
        let (transport, _queue) = scripted(vec![
            plain_reply(),
            "BOOM 401".into(),
            "BOOM 400 no tool call found for output".into(),
            plain_reply(),
        ]);
        let mut cfg = config(&dir, transport.clone());
        cfg.cwd = dir.clone();
        let cancel = CancelToken::new();
        let first = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "first".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(first.status, TurnStatus::Replied);
        let mut doc = transcript::load(&cfg.transcript_path).unwrap();
        doc.items
            .push(json!({"type": "function_call_output", "call_id": "orphan", "output": "invalid edit"}));
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let second = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "rewound".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(second.status, TurnStatus::Error);
        // The pending edit's tail is persisted in `.state/`, outside transcript.json.
        assert!(edit_tail_path(&files).exists(), "the rewound turn left a recovery tail");
        let pending_tail = std::fs::read(edit_tail_path(&files)).unwrap();
        assert!(
            String::from_utf8_lossy(&pending_tail).contains("rewound"),
            "the rewound message was recorded in the recovery tail"
        );
        // Rewind, as the GUI does: rewrite the transcript without the message, then prune that
        // message from the recovery tail. The earlier orphan edit stays provisional until the API
        // judges it, so the accepted baseline and pending flag are kept.
        let mut current = transcript::load(&cfg.transcript_path).unwrap();
        let cut = current
            .items
            .iter()
            .position(|item| transcript::is_message(item, "user") && transcript::text_of(item) == "rewound")
            .expect("the rewound message");
        let removed = current.items.split_off(cut);
        transcript::save(&cfg.transcript_path, &current).unwrap();
        note_rewind_transcript(&files, &removed);
        let tail_after = load_edit_tail(&edit_tail_path(&files))
            .unwrap()
            .expect("the earlier edit is still pending");
        assert!(
            !tail_after.iter().any(|item| transcript::text_of(item) == "rewound"),
            "rewind removes the message from the recovery tail: {tail_after:?}"
        );
        // The next turn's message goes in; the request carries the pending edit, which is now
        // rejected, and the retry must not bring the rewound message back.
        let third = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "again".into(),
                images: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(third.status, TurnStatus::Replied, "{}", third.summary);
        let bodies = transport.bodies();
        let retry = bodies.last().unwrap();
        let texts = request_user_texts(retry);
        assert!(
            !texts.iter().any(|text| text == "rewound"),
            "the rewound message stays removed: {texts:?}"
        );
        assert!(texts.iter().any(|text| text == "first"), "{texts:?}");
        assert!(texts.iter().any(|text| text == "again"), "{texts:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rewinding_into_the_accepted_prefix_cuts_both_recovery_sources() {
        let (dir, files) = temporary_session();
        let mut accepted = TranscriptDocument::new(vec![
            transcript::user_message("keep", &[]),
            transcript::assistant_message("one"),
            transcript::user_message("removed", &[]),
            transcript::assistant_message("two"),
        ]);
        transcript::save(&files.accepted_transcript(), &accepted).unwrap();
        let mut removed = accepted.items.split_off(2);
        let pending = transcript::user_message("pending", &[]);
        barehand_core::paths::atomic_write(&edit_tail_path(&files), &serde_json::to_vec(&[&pending]).unwrap()).unwrap();
        removed.push(pending);
        transcript::save(&files.transcript(), &accepted).unwrap();
        note_rewind_transcript(&files, &removed);
        assert!(load_edit_tail(&edit_tail_path(&files)).unwrap().unwrap().is_empty());
        assert_eq!(transcript::load(&files.accepted_transcript()).unwrap(), accepted);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rewind_without_a_pending_edit_updates_the_accepted_baseline() {
        let (dir, files) = temporary_session();
        let accepted = TranscriptDocument::new(vec![
            transcript::user_message("first", &[]),
            transcript::assistant_message("one"),
            transcript::user_message("second", &[]),
        ]);
        std::fs::create_dir_all(files.state()).unwrap();
        barehand_core::paths::atomic_write(&files.accepted_transcript(), transcript::encode(&accepted).as_bytes())
            .unwrap();
        let kept = &accepted.items[..2];
        let mut doc = TranscriptDocument::new(accepted.items.clone());
        doc.items = kept.to_vec();
        transcript::save(&files.transcript(), &doc).unwrap();
        note_rewind_transcript(&files, &accepted.items[2..]);
        assert!(load_edit_tail(&edit_tail_path(&files)).unwrap().is_none());
        let baseline = std::fs::read(files.accepted_transcript()).unwrap();
        assert_eq!(std::str::from_utf8(&baseline).unwrap(), transcript::encode(&doc));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn http_413_keeps_earlier_images_and_manual_edits_without_replaying_the_request() {
        let (dir, files) = temporary_session();
        let detail = "Payload too large (independent of context window)";
        let (transport, _) = scripted(vec![
            format!("BOOM 413 {detail}"),
            "BOOM 413 Copilot prompt token limit exceeded".into(),
        ]);
        let mut cfg = config(&dir, transport.clone());
        cfg.style = ApiStyle::Responses;
        let image = "data:image/png;base64,iVBORw0KGgo=";
        let mut doc = TranscriptDocument::new(vec![
            transcript::system_message(&prompt_for(&cfg)),
            transcript::user_message("<context>test</context>\nfirst", &[(image.into(), "auto".into())]),
            transcript::assistant_message("accepted"),
        ]);
        std::fs::create_dir_all(files.state()).unwrap();
        transcript::save(&files.accepted_transcript(), &doc).unwrap();
        let accepted = std::fs::read(files.accepted_transcript()).unwrap();
        doc.items.push(transcript::user_message("manual edit", &[]));
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let original = std::fs::read(&cfg.transcript_path).unwrap();
        for (attempt, status) in [(1, TurnStatus::Error), (2, TurnStatus::ContextFull)] {
            let result = crate::run_turn(&cfg, Start::Existing, &CancelToken::new(), &mut |_| {});
            assert_eq!(result.status, status, "{}", result.summary);
            if status == TurnStatus::Error {
                for expected in ["HTTP 413", detail, "images", "attachments"] {
                    assert!(result.summary.contains(expected), "{}", result.summary);
                }
            }
            assert_eq!(transport.calls.load(Ordering::SeqCst), attempt);
            assert!(transport.bodies()[attempt - 1].to_string().contains(image));
            assert_eq!(std::fs::read(&cfg.transcript_path).unwrap(), original);
            assert_eq!(std::fs::read(files.accepted_transcript()).unwrap(), accepted);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_rejection_errors_do_not_trigger_edit_recovery() {
        for status in [401u16, 403, 429, 500] {
            let (dir, _files) = temporary_session();
            let (transport, _queue) = scripted(vec![plain_reply(), format!("BOOM {status}")]);
            let mut cfg = config(&dir, transport.clone());
            cfg.cwd = dir.clone();
            // Rate-limit and server errors are retryable; without a retry budget the single error
            // is the turn's end (the point is that it does not trigger edit recovery).
            cfg.request_max_retries = Some(0);
            cfg.stream_max_retries = Some(0);
            let cancel = CancelToken::new();
            let first = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "first".into(),
                    images: Vec::new(),
                },
                &cancel,
                &mut |_| {},
            );
            assert_eq!(first.status, TurnStatus::Replied);
            let mut doc = transcript::load(&cfg.transcript_path).unwrap();
            doc.items
                .push(json!({"type": "function_call_output", "call_id": "orphan", "output": "invalid edit"}));
            transcript::save(&cfg.transcript_path, &doc).unwrap();
            let second = crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: "next".into(),
                    images: Vec::new(),
                },
                &cancel,
                &mut |_| {},
            );
            assert_eq!(
                second.status,
                TurnStatus::Error,
                "status {status} keeps its own handling"
            );
            let bodies = transport.bodies();
            assert_eq!(
                bodies.len(),
                2,
                "no retry after status {status}: one request for turn 2"
            );
            assert!(
                request_has_tool_output(bodies.last().unwrap(), "invalid edit"),
                "the edited transcript is left as the person wrote it: {bodies:?}"
            );
            // The pending state is not consumed by a non-rejection failure: a later rejection can
            // still recover the last accepted transcript.
            let saved = transcript::load(&cfg.transcript_path).unwrap();
            assert!(
                saved
                    .items
                    .iter()
                    .any(|item| item.get("call_id") == Some(&json!("orphan"))),
                "the edit is kept on disk"
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_second_edit_does_not_duplicate_a_tracked_prefix_of_the_unsaved_tail() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let prompt = prompt_for(&cfg);
        let base = vec![
            transcript::system_message(&prompt),
            transcript::user_message("u1", &[]),
            transcript::assistant_message("a1"),
        ];
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_on_saved_transcript(
            &cfg,
            &files,
            &TranscriptDocument::new(base.clone()),
            &cancel,
            &mut ignore,
        );

        // First external edit opens a provisional baseline; a user message then joins the tail.
        let mut first_edit = base.clone();
        first_edit[1] = transcript::user_message("u1 edited", &[]);
        transcript::save(&cfg.transcript_path, &TranscriptDocument::new(first_edit)).unwrap();
        assert!(runtime.adopt_edits());
        let tail_user = transcript::user_message("kept tail", &[]);
        runtime.append_turn_item(tail_user);

        // `append_meter` appends to the document without adding the note to `edit_tail`, so the
        // unsaved document tail is `[tail_user, meter]` while `edit_tail` already holds `tail_user`.
        runtime.append_meter(&Usage::default());
        let unsaved_tail = runtime.doc.items[runtime.saved_len..].to_vec();
        assert_eq!(unsaved_tail.len(), 2);

        // A second external edit of the saved prefix must merge `[tail_user, meter]` once, not
        // duplicate `tail_user` into `edit_tail` (which recovery later appends after the baseline).
        let mut second_edit = base.clone();
        second_edit[1] = transcript::user_message("u1 edited twice", &[]);
        transcript::save(&cfg.transcript_path, &TranscriptDocument::new(second_edit)).unwrap();
        assert!(runtime.adopt_edits());
        assert_eq!(runtime.edit_tail, unsaved_tail);

        let error = ProviderError::new(ProviderErrorKind::InvalidRequest, "orphan output").with_status(400);
        assert!(runtime.restore_rejected_edit(&error));
        let recovered_tail = &runtime.doc.items[base.len()..runtime.doc.items.len() - 1];
        assert_eq!(recovered_tail, unsaved_tail, "rejection restores each tail item once");
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_running_edit_spills_the_shared_pre_message_context_only_once() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(vec![
            plain_reply(),
            chat_tool_call("call_edit", "edit", json!({})),
            plain_reply(),
        ]);
        let mut cfg = config(&dir, transport);
        cfg.cwd = dir.clone();
        offer_mock(&mut cfg, "edit");
        let path = cfg.transcript_path.clone();
        cfg.custom_tool = Some(Arc::new(move |_, _| {
            let mut doc = transcript::load(&path).unwrap();
            doc.items.retain(|v| !transcript::is_message(v, "user"));
            transcript::save(&path, &doc).unwrap();
            "ok".into()
        }));
        let send = |text: &str| {
            crate::run_turn(
                &cfg,
                Start::NewUser {
                    text: text.into(),
                    images: vec![],
                },
                &CancelToken::new(),
                &mut |_| {},
            )
        };
        assert_eq!(send("first").status, TurnStatus::Replied);
        assert!(!files.rewind_contexts().exists());
        let before = transcript::load(&cfg.transcript_path).unwrap();
        assert_eq!(send("second").status, TurnStatus::Replied);
        let mut state = load_run_state(&files).unwrap();
        assert!(state.rewind.is_empty());
        let live = transcript::load(&cfg.transcript_path).unwrap();
        let saved = crate::history::Prefixes::open(&files, &mut state, &live).unwrap();
        let ts = session::read_journal(&files)
            .into_iter()
            .find_map(|event| match event {
                JournalEvent::User { text, ts, .. } if text == "second" => Some(ts),
                _ => None,
            })
            .unwrap();
        assert_eq!(saved.before(ts), Some(before.items.as_slice()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_accepted_edit_is_committed_as_the_disk_baseline_before_tools_run() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(vec![
            plain_reply(),
            chat_tool_call("call_after_edit", "work", json!({})),
            plain_reply(),
        ]);
        let mut cfg = config(&dir, transport);
        cfg.cwd = dir.clone();
        let first = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "first".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(first.status, TurnStatus::Replied);

        // An external edit lands between turns and is pending when turn 2 starts.
        let mut doc = transcript::load(&cfg.transcript_path).unwrap();
        doc.items
            .push(json!({"type":"function_call_output","call_id":"orphan","output":"edited"}));
        transcript::save(&cfg.transcript_path, &doc).unwrap();

        // While the tool runs, the edited request has already been accepted by the API. The disk
        // state at that instant must be consistent so a crash here cannot resurrect recovery.
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_in_tool = Arc::clone(&observed);
        let transcript_path = cfg.transcript_path.clone();
        let session_files = files.clone();
        offer_mock(&mut cfg, "work");
        cfg.custom_tool = Some(Arc::new(move |_, _| {
            let tail_exists = edit_tail_path(&session_files).exists();
            let accepted = transcript::load(&session_files.accepted_transcript()).unwrap();
            let live = transcript::load(&transcript_path).unwrap();
            assert_eq!(live.items.last().unwrap()["output"], TOOL_RESULT_PLACEHOLDER);
            observed_in_tool
                .lock()
                .unwrap()
                .push((tail_exists, live.items.starts_with(&accepted.items)));
            "ok".into()
        }));
        let second = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "next".into(),
                images: Vec::new(),
            },
            &CancelToken::new(),
            &mut |_| {},
        );
        assert_eq!(second.status, TurnStatus::Replied, "{}", second.summary);
        let observed = observed.lock().unwrap();
        assert!(!observed.is_empty());
        assert!(
            observed.iter().all(|entry| *entry == (false, true)),
            "during tools after acceptance, tail marker is gone and accepted baseline precedes live batch: {observed:?}"
        );
        assert_eq!(
            std::fs::read(files.accepted_transcript()).unwrap(),
            std::fs::read(&cfg.transcript_path).unwrap()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn accepting_a_live_edit_never_overwrites_an_edit_that_arrived_during_the_call() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(Vec::<String>::new());
        let cfg = config(&dir, transport);
        let version = |text| {
            TranscriptDocument::new(vec![
                transcript::system_message(&prompt_for(&cfg)),
                transcript::user_message(text, &[]),
            ])
        };
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_on_saved_transcript(&cfg, &files, &version("base"), &cancel, &mut ignore);
        runtime.save().unwrap();
        assert!(runtime.accepted_current);
        transcript::save(&cfg.transcript_path, &version("first")).unwrap();
        assert!(runtime.adopt_edits());
        assert!(!runtime.accepted_current);
        transcript::save(&cfg.transcript_path, &version("second")).unwrap();
        runtime.accept_pending().unwrap();
        assert_eq!(
            transcript::load(&files.accepted_transcript()).unwrap(),
            version("first")
        );
        assert_eq!(transcript::load(&cfg.transcript_path).unwrap(), version("second"));
        assert!(!edit_tail_path(&files).exists());
        assert!(runtime.adopt_edits());
        assert_eq!(runtime.accepted_items, version("first").items);
        let error = ProviderError::new(ProviderErrorKind::InvalidRequest, "rejected").with_status(400);
        assert!(runtime.restore_rejected_edit(&error));
        assert!(runtime.doc.items.starts_with(&version("first").items));
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejection_preserves_a_later_edit_and_its_pending_recovery_record() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(Vec::<String>::new());
        let cfg = config(&dir, transport);
        let version = |text| TranscriptDocument::new(vec![transcript::user_message(text, &[])]);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_on_saved_transcript(&cfg, &files, &version("base"), &cancel, &mut ignore);
        runtime.save().unwrap();
        transcript::save(&cfg.transcript_path, &version("bad1")).unwrap();
        assert!(runtime.adopt_edits());
        let error = ProviderError::new(ProviderErrorKind::InvalidRequest, "orphan output").with_status(400);
        for bytes in [transcript::encode(&version("good")).into_bytes(), b"{".to_vec()] {
            std::fs::write(&cfg.transcript_path, &bytes).unwrap();
            assert!(!runtime.restore_rejected_edit(&error));
            assert_eq!(std::fs::read(&cfg.transcript_path).unwrap(), bytes);
            assert!(runtime.edited_pending && edit_tail_path(&files).is_file());
            assert_eq!(transcript::load(&files.accepted_transcript()).unwrap(), version("base"));
        }
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unreadable_pending_input_is_never_treated_as_an_empty_recovery_tail() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(Vec::<String>::new());
        let cfg = config(&dir, transport.clone());
        let doc = TranscriptDocument::new(vec![transcript::user_message("keep", &[])]);
        transcript::save(&cfg.transcript_path, &doc).unwrap();
        let path = edit_tail_path(&files);
        std::fs::create_dir_all(files.state()).unwrap();
        std::fs::write(&path, b"[{").unwrap();
        let mut events = Vec::new();
        let result = crate::run_turn(
            &cfg,
            Start::NewUser {
                text: "next".into(),
                images: vec![],
            },
            &CancelToken::new(),
            &mut |event| events.push(event),
        );
        assert_eq!(result.status, TurnStatus::Error);
        assert!(result.summary.contains("pending transcript edits"));
        assert!(!events.iter().any(|event| matches!(event, AgentEvent::InputAccepted)));
        assert!(transport.bodies().is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"[{");
        assert_eq!(transcript::load(&cfg.transcript_path).unwrap(), doc);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_checkpoint_cannot_overwrite_an_edit_that_arrived_after_adoption() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(Vec::<String>::new());
        let cfg = config(&dir, transport);
        let doc = TranscriptDocument::new(vec![transcript::user_message("before", &[])]);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_on_saved_transcript(&cfg, &files, &doc, &cancel, &mut ignore);
        runtime.append_turn_item(transcript::user_message("local", &[]));
        let external = TranscriptDocument::new(vec![transcript::user_message("new revision", &[])]);
        transcript::save(&cfg.transcript_path, &external).unwrap();
        assert!(runtime.save().unwrap_err().contains(crate::history::CHANGED));
        assert_eq!(transcript::load(&cfg.transcript_path).unwrap(), external);
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_baseline_write_keeps_the_pending_recovery_marker() {
        let (dir, files) = temporary_session();
        let (transport, _) = scripted(Vec::<String>::new());
        let cfg = config(&dir, transport);
        let doc = TranscriptDocument::new(vec![transcript::user_message("initial", &[])]);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_on_saved_transcript(&cfg, &files, &doc, &cancel, &mut ignore);
        let edited = TranscriptDocument::new(vec![transcript::user_message("new", &[])]);
        transcript::save(&cfg.transcript_path, &edited).unwrap();
        assert!(runtime.adopt_edits());
        let baseline = files.accepted_transcript();
        std::fs::create_dir(&baseline).unwrap();
        assert!(runtime.accept_pending().is_err());
        assert!(runtime.edited_pending && edit_tail_path(&files).exists());
        assert_eq!(runtime.accepted_items, doc.items);
        std::fs::remove_dir(&baseline).unwrap();
        runtime.accept_pending().unwrap();
        assert_eq!(transcript::load(&baseline).unwrap(), edited);
        assert!(!runtime.edited_pending && !edit_tail_path(&files).exists());
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unchanged_recovery_sidecars_are_not_rewritten_on_repeated_saves() {
        let (dir, files) = temporary_session();
        let transport = Arc::new(FakeTransport {
            responses: std::sync::Mutex::new(vec![]),
            calls: AtomicUsize::new(0),
        });
        let cfg = config(&dir, transport);
        let doc = TranscriptDocument::new(vec![
            transcript::system_message(&prompt_for(&cfg)),
            transcript::user_message("hello", &[]),
        ]);
        let cancel = CancelToken::new();
        let mut ignore = |_| {};
        let mut runtime = runtime_on_saved_transcript(&cfg, &files, &doc, &cancel, &mut ignore);

        // First save writes the accepted sidecar; a second identical save rewrites neither file.
        runtime.save().unwrap();
        let accepted_path = files.accepted_transcript();
        let first_accepted = current_stamp(&accepted_path).unwrap();
        runtime.save().unwrap();
        assert_eq!(current_stamp(&accepted_path), Some(first_accepted));

        // A pending edit writes its tail sidecar once, then skips identical rewrites.
        let mut edited = doc.items.clone();
        edited[1] = transcript::user_message("edited hello", &[]);
        transcript::save(&cfg.transcript_path, &TranscriptDocument::new(edited)).unwrap();
        assert!(runtime.adopt_edits());
        let tail_path = edit_tail_path(&files);
        assert!(tail_path.exists());
        let first_tail = current_stamp(&tail_path).unwrap();
        runtime.save().unwrap();
        assert_eq!(current_stamp(&tail_path), Some(first_tail));

        // Changing the tail persists the new tail again.
        runtime.append_turn_item(transcript::user_message("added", &[]));
        runtime.save().unwrap();
        assert_ne!(current_stamp(&tail_path), Some(first_tail));

        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn runtime_on_saved_transcript<'a>(
        cfg: &TurnConfig,
        files: &SessionFiles,
        doc: &TranscriptDocument,
        cancel: &'a CancelToken,
        emit: &'a mut dyn FnMut(AgentEvent),
    ) -> Runtime<'a> {
        let mut runtime = runtime_for_test(cfg, files.clone(), doc.clone(), cancel, emit);
        barehand_core::paths::atomic_write(&cfg.transcript_path, &runtime.saved_file.bytes).unwrap();
        runtime.saved_file.stamp = current_stamp(&cfg.transcript_path);
        runtime
    }
}
