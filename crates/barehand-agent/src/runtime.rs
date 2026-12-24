//! The loop behind both the window and `barehand -d`.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use barehand_core::Error as CoreError;
use barehand_core::cancel::CancelToken;
use barehand_core::models::ApiStyle;
use barehand_core::session::{
    self, JournalEvent, RunState, SessionFiles, load_run_state, recover_run_state, save_run_state,
};
use barehand_core::time::now_unix;
use barehand_core::transcript::{self, TranscriptDocument};
use barehand_provider::{
    CompletionRequest, FinishReason, PreparedCompletion, PreparedKeepalive, ProviderError, ProviderErrorKind,
    StreamSink, ToolCall, ToolSpec, Usage,
};
use barehand_shell::{self, RunRequest, ShellError, tool_description};
use serde_json::Value;

use crate::snapshots::TurnSnapshot;
use crate::{AgentEvent, Start, SteerMessage, TurnConfig, TurnOutcome, TurnStatus, UserImage};

/// The model's one shell tool; its description never depends on interpreter availability.
pub fn shell_tool(cwd: &Path) -> ToolSpec {
    ToolSpec::shell(tool_description(cwd))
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
const TOOL_OUTPUT_CAP_BYTES: u64 = 4_000_000;
const TOOL_OUTPUT_HALF_BYTES: u64 = 2_000_000;
const TOOL_RESULT_PLACEHOLDER: &str = "[stopped by the person before this tool produced a result]";

/// A decoded chunk of tool output. Incomplete UTF-8 at the end is held for the next chunk.
struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    fn new() -> Self {
        Self { pending: Vec::new() }
    }

    fn push(&mut self, bytes: &[u8]) -> String {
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

struct UiSink<'a> {
    emit: &'a mut dyn FnMut(AgentEvent),
    produced: bool,
}

impl StreamSink for UiSink<'_> {
    fn on_text(&mut self, delta: &str) {
        self.produced = true;
        (self.emit)(AgentEvent::TextDelta { text: delta.to_owned() });
    }

    fn on_reasoning(&mut self, delta: &str) {
        self.produced = true;
        (self.emit)(AgentEvent::ReasoningDelta { text: delta.to_owned() });
    }

    fn on_reasoning_summary(&mut self, delta: &str) {
        self.produced = true;
        (self.emit)(AgentEvent::ReasoningSummaryDelta { text: delta.to_owned() });
    }

    fn on_tool_call(&mut self, _id: &str, _name: &str) {
        self.produced = true;
    }
}

struct ToolRun {
    result: String,
    exit_code: Option<i32>,
    killed: bool,
    cancelled: bool,
    duration_s: f64,
    output_path: Option<String>,
}

/// What the context-full reduction pass did to the in-memory transcript.
enum ContextReduction {
    /// Nothing could be summarized or pruned.
    Unchanged,
    /// The reduced transcript was installed and saved.
    Reduced {
        summarized_tools: bool,
        pruned_meters: bool,
    },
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
    /// `(items, tokens)` for the document as a request last carried it, so the meter adds only
    /// what was appended since instead of rescaling the whole history on every model call.
    estimated: Option<(usize, u64)>,
    last_bad_edit: Option<Vec<u8>>,
    state: RunState,
    /// A model always has a known context window before a turn starts.
    context_window: u32,
    started: Instant,
    emit: &'a mut dyn FnMut(AgentEvent),
    cancel: &'a CancelToken,
    steer: Option<&'a Receiver<SteerMessage>>,
    snapshots: Option<TurnSnapshot>,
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

/// What the last save left on disk: the bytes written and the file they went into.
#[derive(Default)]
struct TranscriptFile {
    bytes: Vec<u8>,
    /// The stamp that proves the file still holds those bytes, when one was taken.
    stamp: Option<FileStamp>,
}

/// The identity, size and modification time of the transcript file.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    volume: u64,
    file: u64,
    size: u64,
    modified_ticks: u128,
}
#[cfg(windows)]
#[allow(unsafe_code)] // One native identity query on a handle this process owns; no memory moved.
fn file_identity(file: &std::fs::File) -> std::io::Result<(u64, u64)> {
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
fn file_identity(_file: &std::fs::File) -> std::io::Result<(u64, u64)> {
    Ok((0, 0))
}

/// The stamp of `path`, recorded from the very handle that was read. A replacement of the file
/// during the read therefore cannot be mistaken for the file that was actually read.
fn stamp_of(file: &std::fs::File, bytes: usize) -> Option<FileStamp> {
    let (volume, file_id) = file_identity(file).ok()?;
    let modified = file.metadata().ok()?.modified().ok()?;
    let modified = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(FileStamp {
        volume,
        file: file_id,
        size: bytes as u64,
        modified_ticks: modified.as_nanos(),
    })
}

/// Read the transcript and its stamp through one handle.
fn read_with_stamp(path: &Path) -> std::io::Result<(Vec<u8>, Option<FileStamp>)> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    (&file).read_to_end(&mut bytes)?;
    let stamp = stamp_of(&file, bytes.len());

    Ok((bytes, stamp))
}

/// The stamp `path` has now, without reading it: one open, one query, one close.
fn current_stamp(path: &Path) -> Option<FileStamp> {
    let file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    stamp_of(&file, length as usize)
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

pub(crate) fn run_turn(
    cfg: &TurnConfig,
    start: Start,
    cancel: &CancelToken,
    steer: Option<&Receiver<SteerMessage>>,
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
        Err(error) => return end_now(emit, TurnStatus::Error, format!("Could not open the turn journal: {error}"), 0),
    };
    let unchanged = match (stamp, &existing_bytes) {
        (Some(stamp), _) => current_stamp(transcript_path) == Some(stamp),
        (None, Some(bytes)) => std::fs::read(transcript_path).is_ok_and(|current| current == *bytes),
        (None, None) => matches!(transcript_path.try_exists(), Ok(false)),
    };
    if !unchanged {
        return end_now(emit, TurnStatus::Error, "The transcript changed while opening this turn. Try again.", 0);
    }
    let last_saved = existing_bytes.unwrap_or_else(|| transcript::encode(&doc).into_bytes());
    let context_size = barehand_core::models::format_context_window(Some(context_window));
    let injected = transcript::sync_system_prompt(
        &mut doc.items,
        transcript_path,
        &context_size,
        cfg.input_type,
    );
    let mut state = load_run_state(&files).unwrap_or_default();
    // A missing or stale counter file must not overwrite earlier command output or repeat turn
    // numbers. Recover what the journal, outputs and meter notes prove; a state saved against the
    // journal's current end already includes every record that recovery could find.
    if !state.checkpoint.take().is_some_and(|saved| Some(saved) == run_checkpoint(&files)) {
        let recovered = recover_run_state(&files);
        state.turns = state.turns.max(recovered.model_calls);
        state.input_tokens = state.input_tokens.max(recovered.input_tokens);
        state.cached_tokens = state.cached_tokens.max(recovered.cached_tokens);
        state.output_tokens = state.output_tokens.max(recovered.output_tokens);
        state.turn_number = state.turn_number.max(recovered.turns);
    }
    state.turn_number = state.turn_number.max(transcript::last_meter_turn(&doc.items));
    state.turn_number = state.turn_number.saturating_add(1);
    let mut runtime_cfg = cfg.clone();
    let new_user_audio = std::mem::take(&mut runtime_cfg.new_user_audio);
    let mut runtime = Runtime {
        cfg: runtime_cfg,
        files,
        doc,
        saved_file: TranscriptFile {
            // The bytes this turn starts from: a file that still carries them was not edited.
            bytes: last_saved,
            stamp,
        },
        estimated: None,
        last_bad_edit: None,
        state,
        context_window,
        started: Instant::now(),
        emit,
        cancel,
        steer,
        snapshots: None,
        tools_run: 0,
        last_cache_request: None,
        turn_uncached: 0,
        turn_output: 0,
        journal_file: Some(journal),
    };

    let snapshot_label = match &start {
        Start::NewUser { text, .. } => text.as_str(),
        Start::Existing => "delegate",
    };
    runtime.open_snapshots(snapshot_label);

    let existing_start = matches!(start, Start::Existing);
    let had_user = runtime
        .doc
        .items
        .iter()
        .any(|item| transcript::is_message(item, "user"));
    let mut changed = injected || !existed;
    if let Start::NewUser { text, images } = start {
        let mut image_names = Vec::with_capacity(images.len());
        let mut audio_names = Vec::with_capacity(new_user_audio.len());
        let images = images.into_iter().map(|UserImage { file_name, data_uri, detail }| {
            if !file_name.is_empty() { image_names.push(file_name); }
            transcript::image_part(data_uri, &detail)
        });
        let audios = new_user_audio.into_iter().map(|audio| {
            audio_names.push(audio.file_name);
            transcript::audio_part(audio.data_uri, &audio.format, &audio.name, audio.path.as_deref())
        });
        runtime.doc.items.push(transcript::user_message_with_parts(&text, images.chain(audios)));
        runtime.journal(JournalEvent::User {
            text,
            images: image_names,
            audio: audio_names,
            queued: false,
            ts: now_unix(),
        });
        changed = true;
    }
    if let Some(context) = runtime.cfg.first_message_context.as_ref() {
        let first_turn = if existing_start { had_user } else { !had_user };
        if first_turn && transcript::first_user_needs_context(&runtime.doc.items) {
            let context = context();
            if transcript::prepend_first_user_context(&mut runtime.doc.items, &context) {
                changed = true;
            }
        }
    }
    let outcome = if changed && let Err(error) = runtime.save() {
        runtime.finish_error(TurnStatus::Error, error, 0)
    } else {
        runtime.run_loop()
    };
    runtime.close_snapshots();
    // Windows finalizes the write timestamp when the writer closes. Only a
    // protected writer can attest to the counters for this journal.
    if runtime.journal_file.take().is_some() {
        runtime.state.checkpoint = run_checkpoint(&runtime.files);
    }
    runtime.save_state();
    outcome
}

impl Runtime<'_> {
    fn notice(&mut self, text: String) {
        (self.emit)(AgentEvent::Notice { text });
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

    fn open_snapshots(&mut self, label: &str) {
        match TurnSnapshot::begin(&self.files.dir, &self.cfg.cwd, label) {
            Ok(snapshot) => self.snapshots = Some(snapshot),
            Err(error) => self.notice(format!("Per-turn undo is unavailable: {error}")),
        }
    }

    fn close_snapshots(&mut self) {
        let Some(mut snapshot) = self.snapshots.take() else {
            return;
        };
        let outcome = if self.tools_run == 0 {
            snapshot.finish_unchanged().map(|()| None)
        } else {
            snapshot.finish()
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
        let mut changed = false;
        while let Ok(message) = steer.try_recv() {
            self.doc.items.push(transcript::user_message(&message.text, &[]));
            self.journal(JournalEvent::User {
                text: message.text.clone(),
                images: Vec::new(),
                audio: Vec::new(),
                queued: false,
                ts: now_unix(),
            });
            (self.emit)(AgentEvent::UserSteer {
                id: message.id,
                text: message.text,
            });
            changed = true;
        }
        if changed {
            self.save()?;
        }
        Ok(changed)
    }

    /// Replace the transcript file with the current document. The rename is the durable commit;
    /// the restore copy is kept beside it. A failure is reported, never swallowed.
    fn save(&mut self) -> Result<(), String> {
        let path = &self.cfg.transcript_path;
        let encoded = transcript::encode(&self.doc).into_bytes();

        if self.transcript_holds(&encoded) {
            return Ok(());
        }
        barehand_core::paths::atomic_write(path, &encoded)
            .map_err(|error| format!("{}: the transcript could not be saved: {error}", path.display()))?;
        self.saved_file = TranscriptFile {
            bytes: encoded,
            stamp: current_stamp(path),
        };
        self.last_bad_edit = None;

        // The bytes are already on disk: the checkpoint needs no read-back, only the link. A
        // link that cannot be made is reported; the transcript itself is already durable.
        if !session::checkpoint_saved_transcript(&self.files) {
            self.notice(format!(
                "{}: the restore copy of the transcript could not be kept",
                self.files.last_good_transcript().display()
            ));
        }
        Ok(())
    }

    fn save_state(&mut self) {
        if let Err(error) = save_run_state(&self.files, &self.state) {
            self.notice(format!("the run state could not be saved: {error}"));
        }
    }

    /// Whether the transcript on disk already holds exactly `encoded`: the saved stamp proves
    /// nothing touched it since the last save, and the bytes prove that save wrote this document.
    fn transcript_holds(&self, encoded: &[u8]) -> bool {
        let path = &self.cfg.transcript_path;
        self.saved_file
            .stamp
            .is_some_and(|stamp| Some(stamp) == current_stamp(path))
            && self.saved_file.bytes == encoded
    }

    /// Try the context-full fallback on a copy of the transcript. An external edit that landed
    /// while the reduction was prepared wins: the trial is discarded rather than merged over it,
    /// and the caller re-evaluates the adopted transcript. The journal is never rewritten.
    fn reduce_context(&mut self) -> Result<ContextReduction, String> {
        let before = self.doc.clone();
        let mut summarized = before.items.clone();
        let summarized_tools = transcript::summarize_old_tool_calls(&mut summarized, 3);
        let pruned_meters = transcript::prune_meter_notes(&mut summarized, 1);
        if !summarized_tools && !pruned_meters {
            return Ok(ContextReduction::Unchanged);
        }
        self.adopt_edits();
        if self.doc != before {
            self.forget_estimate();
            return Ok(ContextReduction::DiscardedForEdit);
        }
        self.doc.items = summarized;
        self.forget_estimate();
        self.save()?;
        Ok(ContextReduction::Reduced {
            summarized_tools,
            pruned_meters,
        })
    }

    /// Pick up a transcript someone else wrote. Returns whether the document changed.
    ///
    /// The file is this harness's own editable transcript: the model edits it with a PowerShell
    /// command, and a person (or the GUI) replaces it atomically. Its identity, size and modification
    /// time therefore identify its content: Windows stamps a modification from the wall clock and
    /// never invents a time, so a write made after the save is stamped later than it; an atomic
    /// replacement (the only way `save` or the GUI writes this file) brings a new file id besides.
    /// A stamp equal to the saved one therefore means the file still holds the saved bytes, and a
    /// read could only re-prove it.
    fn adopt_edits(&mut self) -> bool {
        self.adopt_edits_during(None)
    }

    fn adopt_edits_during(&mut self, round: Option<(usize, &mut Vec<Value>)>) -> bool {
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
                let items_before = self.doc.items.len();
                let items_after = doc.items.len();
                let tokens_before = transcript::estimate_tokens(&self.doc.items);
                let tokens_after = transcript::estimate_tokens(&doc.items);
                // The disk prefix predates the in-flight calls. Only a pure image
                // append belongs after their outputs; history rewrites still win.
                if let Some((prefix, images)) = round
                    && items_after > prefix
                    && doc.items.starts_with(&self.doc.items[..prefix])
                    && doc.items[prefix..].iter().all(image_message)
                {
                    *images = doc.items.split_off(prefix);
                    doc.items = std::mem::take(&mut self.doc.items);
                }
                self.doc = doc;
                self.saved_file = TranscriptFile { bytes, stamp };
                self.forget_estimate();
                self.last_bad_edit = None;
                self.journal(JournalEvent::Edit {
                    items_before,
                    items_after,
                    tokens_before,
                    tokens_after,
                    ts: now_unix(),
                });
                self.notice(format!(
                    "loaded the edited transcript ({items_before} -> {items_after} items)"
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
        let Some(slot) = self.cfg.model_updates.clone() else {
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
        self.cfg.base_url = update.base_url;
        self.cfg.api_key = update.api_key;
        self.cfg.model = update.model;
        self.cfg.context_window = Some(update.context_window);
        self.cfg.input_type = update.input_type;
        self.cfg.effort = update.effort;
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
        request.extra_headers = self.cfg.extra_headers.clone();
        request.tools = self.cfg.tools.clone();
        request.effort = self.cfg.effort.clone();
        request.extra_body = self.cfg.extra_body.clone();
        request.max_output_tokens = self.cfg.max_output_tokens;
        request.include_usage = true;
        request.parallel_tool_calls = true;
        request.prompt_cache_key = self.cfg.prompt_cache_key.clone();
        request.timeouts = self.cfg.timeouts;
        // The request owns the items now; note what they measure so the meter does not walk them
        // again once the model has replied.
        self.estimated = Some((request.items.len(), transcript::estimate_tokens(&request.items)));
        request
    }

    fn record_usage(&mut self, usage: &Usage) -> u32 {
        self.state.turns = self.state.turns.saturating_add(1);
        self.state.input_tokens = self.state.input_tokens.saturating_add(usage.input_tokens);
        self.state.cached_tokens = self.state.cached_tokens.saturating_add(usage.cached_tokens);
        self.state.output_tokens = self.state.output_tokens.saturating_add(usage.output_tokens);
        self.turn_uncached = self
            .turn_uncached
            .saturating_add(usage.input_tokens.saturating_sub(usage.cached_tokens));
        self.turn_output = self.turn_output.saturating_add(usage.output_tokens);
        let call = self.state.turns;
        self.journal(JournalEvent::Step {
            model: Some(self.cfg.model.clone()),
            input_tokens: Some(usage.input_tokens),
            cached_tokens: Some(usage.cached_tokens),
            output_tokens: Some(usage.output_tokens),
        });
        (self.emit)(AgentEvent::Step {
            model_call: call,
            usage: *usage,
            cumulative_input: self.state.input_tokens,
            cumulative_cached: self.state.cached_tokens,
            cumulative_output: self.state.output_tokens,
        });
        call
    }

    fn record_keepalive_usage(&mut self, usage: &Usage) {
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
        let mut due = *started + Duration::from_secs(interval);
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
                            if usage.cached_tokens.saturating_mul(2) < usage.input_tokens {
                                misses = misses.saturating_add(1);
                                if misses >= 2 {
                                    break;
                                }
                            } else {
                                misses = 0;
                            }
                            due = Instant::now() + Duration::from_secs(interval);
                        }
                        Err(error) => {
                            failures = failures.saturating_add(1);
                            if matches!(error.status, Some(400 | 404 | 422))
                                || error.kind == ProviderErrorKind::Cancelled
                                || failures >= 2
                            {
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
            self.record_keepalive_usage(&usage);
            if let Some((_, started, _)) = self.last_cache_request.as_mut() {
                *started = Instant::now();
            }
            self.save_state();
        }
    }

    /// The context estimate for the current document: the one noted when a request carried it, plus
    /// only the items appended since. Every item contributes its own charge, so an unchanged prefix
    /// keeps its total; a different length or a replaced document simply walks the whole list again.
    fn estimated_tokens(&mut self) -> u64 {
        let length = self.doc.items.len();
        let tokens = match self.estimated {
            Some((seen, tokens)) if seen <= length => {
                transcript::estimate_tokens(&self.doc.items[seen..]).saturating_add(tokens)
            }
            _ => transcript::estimate_tokens(&self.doc.items),
        };
        self.estimated = Some((length, tokens));
        tokens
    }

    /// Forget what was noted about the document; the next meter walks it whole.
    fn forget_estimate(&mut self) {
        self.estimated = None;
    }

    fn append_meter(&mut self, usage: &Usage) {
        let estimate = self.estimated_tokens();
        let context_tokens = if self.cfg.service_id == "copilot" {
            // The direct Copilot provider imports the whole transcript on every call; the local
            // estimate is the prompt it will actually send, rather than the SDK's summarized view.
            estimate
        } else {
            usage.context_after().max(estimate)
        };
        let text = transcript::meter_note(
            self.state.turn_number,
            context_tokens,
            self.context_window,
            self.turn_uncached,
            self.turn_output,
            self.started.elapsed().as_secs_f64(),
        );
        self.doc.items.push(transcript::developer_note(&text));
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
        self.journal(JournalEvent::Interrupt { ts: now_unix() });
        self.journal(JournalEvent::TurnEnd {
            status: TurnStatus::Interrupted.as_str().into(),
            summary: String::new(),
            ts: now_unix(),
        });
        (self.emit)(AgentEvent::TurnEnd {
            status: TurnStatus::Interrupted,
            summary: String::new(),
            final_text: String::new(),
        });
        TurnOutcome {
            status: TurnStatus::Interrupted,
            summary: String::new(),
            final_text: String::new(),
            model_calls,
        }
    }

    fn finish_refused(&mut self, summary: String, model_calls: u32) -> TurnOutcome {
        self.finish_error(TurnStatus::Refused, summary, model_calls)
    }

    fn run_loop(&mut self) -> TurnOutcome {
        let start_turns = self.state.turns;
        self.turn_uncached = 0;
        self.turn_output = 0;
        let mut empty_replies: u32 = 0;
        loop {
            if self.cancel.is_cancelled() {
                return self.finish_interrupted(self.state.turns - start_turns);
            }
            self.adopt_edits();
            if let Err(error) = self.inject_steers() {
                return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
            }
            self.apply_model_updates();
            // The prompt names the window and the model's input tier, so a model switch queued
            // for this call, an edit that removed it, or an edit that rewrote it all converge on
            // the one prompt this call needs. A duplicate system entry is never allowed.
            let context_size = barehand_core::models::format_context_window(Some(self.context_window));
            if transcript::sync_system_prompt(
                &mut self.doc.items,
                &self.cfg.transcript_path,
                &context_size,
                self.cfg.input_type,
            ) {
                self.forget_estimate();
                if let Err(error) = self.save() {
                    return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
                }
            }
            // The system prompt now names the window; stop before a doomed call and leave the
            // transcript untouched for the person (or the model, at its next edit) to trim.
            let mut estimate = self.estimated_tokens();
            if estimate > u64::from(self.context_window) {
                match self.reduce_context() {
                    Err(error) => {
                        return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
                    }
                    Ok(ContextReduction::DiscardedForEdit) => continue,
                    Ok(ContextReduction::Reduced {
                        summarized_tools,
                        pruned_meters,
                    }) => {
                        estimate = self.estimated_tokens();
                        if estimate <= u64::from(self.context_window) {
                            let message = match (summarized_tools, pruned_meters) {
                                (true, true) => {
                                    "The context window was full; older tool calls were summarized and older meter notes were pruned."
                                }
                                (true, false) => {
                                    "The context window was full; older tool calls were summarized."
                                }
                                (false, true) => {
                                    "The context window was full; older meter notes were pruned."
                                }
                                (false, false) => unreachable!(),
                            };
                            self.notice(message.into());
                        }
                    }
                    Ok(ContextReduction::Unchanged) => {}
                }
                if estimate > u64::from(self.context_window) {
                    let label = barehand_core::models::format_context_window(Some(self.context_window));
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
            let mut request = self.request();
            let prepared = match PreparedCompletion::new(&request, self.cancel) {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.doc.items = std::mem::take(&mut request.items);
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
            });
            let mut retry_index = 0u32;
            let mut request_retries = 0u32;
            let mut stream_retries = 0u32;
            let mut connection_retries = 0u32;
            let mut retry_waited = Duration::ZERO;
            let mut produced_output = false;
            // Temporarily lend the owned item vector to the provider. Restore it on *every*
            // exit from the retry loop before merging edits or handling the result.
            let completion = loop {
                if self.cancel.is_cancelled() {
                    break Err(None);
                }
                let mut sink = UiSink {
                    emit: &mut *self.emit,
                    produced: false,
                };
                let result = prepared.complete(self.cfg.transport.as_ref(), self.cancel, &mut sink);
                let produced = sink.produced;
                produced_output |= produced;
                match result {
                    Ok(completion) => break Ok(completion),
                    Err(error) => {
                        if self.cancel.is_cancelled() || error.kind == ProviderErrorKind::Cancelled {
                            break Err(None);
                        }
                        // One decision: how long to wait, and whether this failure has a budget
                        // for that wait. Connection failures on a remote endpoint wait without a
                        // fixed limit; everything else draws on the request or stream limit, or on
                        // the single limit when the person did not split them.
                        let connection_failure = error.connection_failure
                            && self.cfg.unbounded_connection_retries
                            && !is_local_base_url(request.url.as_deref().unwrap_or(&request.base_url));
                        let stream_failure = produced || error.kind == ProviderErrorKind::Truncated;
                        let separate_limits = self.cfg.request_max_retries.zip(self.cfg.stream_max_retries);
                        let wait = error.retryable.then(|| {
                            if connection_failure {
                                let policy = barehand_http::RetryPolicy {
                                    max_attempts: u32::MAX,
                                    base_delay: self.cfg.connection_retry_base_delay,
                                    max_delay: Duration::from_secs(60),
                                    ..self.cfg.retry
                                };
                                policy.delay(connection_retries.min(4), None)
                            } else if let Some((request_limit, stream_limit)) = separate_limits {
                                let (limit, index) = if stream_failure {
                                    (stream_limit, stream_retries)
                                } else {
                                    (request_limit, request_retries)
                                };
                                barehand_http::RetryPolicy {
                                    max_attempts: limit.saturating_add(1),
                                    ..self.cfg.retry
                                }
                                .delay(index, error.retry_after)
                            } else {
                                self.cfg.retry.delay(retry_index, error.retry_after)
                            }
                        });
                        let delay = wait.flatten().filter(|delay| {
                            self.cfg
                                .retry_budget
                                .is_none_or(|budget| retry_waited.saturating_add(*delay) <= budget)
                        });
                        let Some(delay) = delay else {
                            break Err(Some(error));
                        };
                        // Count the attempt before waiting for it, so a cancelled wait still spent
                        // this attempt's budget for any later attempt of the same call.
                        if connection_failure {
                            connection_retries = connection_retries.saturating_add(1);
                        } else if separate_limits.is_some() {
                            let counter = if stream_failure {
                                &mut stream_retries
                            } else {
                                &mut request_retries
                            };
                            *counter = counter.saturating_add(1);
                        }
                        retry_index = retry_index.saturating_add(1);
                        retry_waited = retry_waited.saturating_add(delay);
                        let label = if connection_failure {
                            "Connection problem"
                        } else {
                            "Provider error"
                        };
                        self.journal(JournalEvent::Note {
                            text: format!(
                                "{label} — retrying in {}s (attempt {retry_index}): {error}",
                                delay.as_secs().max(1)
                            ),
                            ts: now_unix(),
                        });
                        (self.emit)(AgentEvent::Retrying {
                            retry: retry_index,
                            delay_ms: delay.as_millis().min(u128::from(u64::MAX)) as u64,
                            message: error.to_string(),
                        });
                        if self.cancel.wait_timeout(delay) {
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
            self.doc.items = std::mem::take(&mut request.items);
            drop(request);
            let completion = match completion {
                Ok(completion) => completion,
                Err(Some(error)) => return self.finish_provider_error(error, self.state.turns - start_turns),
                Err(None) => return self.finish_interrupted(self.state.turns - start_turns),
            };
            if self.cancel.is_cancelled() {
                return self.finish_interrupted(self.state.turns - start_turns);
            }
            self.adopt_edits();

            if completion.finish == FinishReason::ContentFilter {
                self.record_usage(&completion.usage);
                return self.finish_refused(
                    "The provider's safety classifier stopped this response; nothing from it was kept.".into(),
                    self.state.turns - start_turns,
                );
            }
            if completion.finish == FinishReason::ToolCalls && completion.tool_calls.is_empty() {
                self.record_usage(&completion.usage);
                return self.finish_error(
                    TurnStatus::Error,
                    "the provider reported tool calls but returned none".into(),
                    self.state.turns - start_turns,
                );
            }

            for (text, summary) in [(&completion.reasoning, false), (&completion.reasoning_summary, true)] {
                if !text.trim().is_empty() {
                    self.journal(JournalEvent::Reasoning {
                        text: text.clone(),
                        summary,
                        ts: now_unix(),
                    });
                }
            }

            // Empty replies get two more chances, matching FreeHand's empty-reply guard, and do not
            // add empty assistant items to the transcript.
            let empty = completion.tool_calls.is_empty() && completion.text.trim().is_empty();
            if empty && completion.finish != FinishReason::Length {
                self.record_usage(&completion.usage);
                // The empty-answer guard must not bypass the provider's no-replay policy.
                // Reasoning/summary-only calls have output even without a final answer.
                if produced_output || !completion.reasoning.is_empty() || !completion.reasoning_summary.is_empty() {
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
                let wait = Duration::from_millis(700);
                self.journal(JournalEvent::Note {
                    text: format!("The model sent an empty reply — retrying (attempt {empty_replies})"),
                    ts: now_unix(),
                });
                (self.emit)(AgentEvent::Retrying {
                    retry: empty_replies,
                    delay_ms: 700,
                    message: "the model sent an empty reply".into(),
                });
                if self.cancel.wait_timeout(wait) {
                    return self.finish_interrupted(self.state.turns - start_turns);
                }
                continue;
            }
            empty_replies = 0;
            self.record_usage(&completion.usage);
            if let Some(request) = cache_request {
                self.last_cache_request = Some((request, cache_started, completion.usage.input_tokens));
            }
            let model_call = self.state.turns;
            let no_tools = completion.tool_calls.is_empty();
            let round_start = self.doc.items.len();
            let assistant_added = !completion.text.is_empty();
            if assistant_added {
                self.doc.items.push(transcript::assistant_message(&completion.text));
                self.journal(JournalEvent::Assistant {
                    text: completion.text.clone(),
                    ts: now_unix(),
                });
            }
            for call in &completion.tool_calls {
                self.doc
                    .items
                    .push(transcript::function_call(&call.id, &call.name, &call.arguments));
            }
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

            // The calls already written above are what the next request carries, so there is no
            // reason to save them on their own: the round's results are written together with them
            // once every tool has finished.
            // Reserve output numbers before starting tools. A tool-free final step
            // is already in the journal and needs only the end-of-turn save.
            self.save_state();
            let mut interrupted = false;
            let mut runs: Vec<ToolRun> = Vec::new();
            for (position, call) in completion.tool_calls.iter().enumerate() {
                if self.cancel.is_cancelled() {
                    interrupted = true;
                    break;
                }
                let run = self.run_tool(call, position + 1, model_call);
                let cancelled = run.cancelled;
                runs.push(run);
                if cancelled {
                    interrupted = true;
                    break;
                }
            }

            self.last_cache_request = None;
            let mut images = Vec::new();
            self.adopt_edits_during(Some((round_start, &mut images)));
            append_tool_results(&mut self.doc.items, &completion.tool_calls, &runs);
            self.doc.items.extend(images);
            // One save for the round, whether it finished or was stopped: the file always holds the
            // calls with their results, never calls a person cannot see answered.
            if let Err(error) = self.save() {
                return self.finish_error(TurnStatus::Error, error, self.state.turns - start_turns);
            }
            if interrupted {
                return self.finish_interrupted(self.state.turns - start_turns);
            }
        }
    }

    fn finish_provider_error(&mut self, error: ProviderError, model_calls: u32) -> TurnOutcome {
        match error.kind {
            ProviderErrorKind::Cancelled => self.finish_interrupted(model_calls),
            ProviderErrorKind::ContextLength => {
                let label = barehand_core::models::format_context_window(self.cfg.context_window);
                self.finish_error(
                    TurnStatus::ContextFull,
                    format!(
                        "The conversation no longer fits this model's {label} context window. The transcript is unchanged; edit it to continue."
                    ),
                    model_calls,
                )
            }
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
        (self.emit)(AgentEvent::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            args: args_value.clone(),
        });

        let run = if call.name == "shell" {
            self.run_shell(&call.id, &args_value, position, model_call)
        } else if let Some(custom) = self.cfg.custom_tool.clone() {
            let started = std::time::Instant::now();
            let keepalive = self.begin_cache_keepalive();

            let result = custom(&call.name, &args_value);
            self.finish_cache_keepalive(keepalive);
            ToolRun::custom(result, started.elapsed().as_secs_f64())
        } else {
            let offered: Vec<&str> = self.cfg.tools.iter().map(|tool| tool.name.as_str()).collect();
            ToolRun::error(format!(
                "unknown tool {}: this session offers {}; nothing was run",
                call.name,
                offered.join(", ")
            ))
        };
        let chars = run.result.chars().count();
        self.journal(JournalEvent::ToolResult {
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
        let mut file = match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) => {
                return ToolRun::error(format!(
                    "shell: could not create the output file {}: {error}",
                    path.display()
                ));
            }
        };
        let prefix = format!("$ {command}\n");
        if let Err(error) = file.write_all(prefix.as_bytes()) {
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
        let mut utf8 = Utf8Stream::new();
        let mut write_error: Option<String> = None;
        let started = Instant::now();
        let mut on_chunk = |chunk: &[u8]| {
            if write_error.is_none()
                && let Err(error) = file.write_all(chunk)
            {
                write_error = Some(error.to_string());
            }
            let text = utf8.push(chunk);
            if !text.is_empty() {
                (emit)(AgentEvent::ToolOutput {
                    id: call_id.clone(),
                    text,
                });
            }
        };
        let outcome = match self.cfg.shared_shell.as_ref() {
            Some(shared) => shared.run(command, self.cancel, &mut on_chunk),
            None => barehand_shell::execute(&request, &mut on_chunk),
        };
        let tail = utf8.finish();
        if !tail.is_empty() {
            (emit)(AgentEvent::ToolOutput {
                id: call_id,
                text: tail,
            });
        }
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
                duration_s,
                output_path: Some(relative),
            },
            Err(error) => ToolRun {
                result: format!("shell: {error}"),
                exit_code: None,
                killed: false,
                cancelled: false,
                duration_s,
                output_path: Some(relative),
            },
            Ok(result) => {
                let mut text = match read_output(&path, prefix.as_bytes()) {
                    Ok(value) => value,
                    Err(error) => format!("[shell: the command's output could not be read: {error}]"),
                };
                if let Some(error) = write_error {
                    text.push_str(&format!(
                        "\n[shell: the output file could not be written completely: {error}]"
                    ));
                }
                let text = truncate_middle(&text, TOOL_OUTPUT_MAX_CHARS, &relative);
                let cleaned = text.trim_end_matches(['\n', '\r']).to_owned();
                let status = if result.killed {
                    "[stopped]".into()
                } else if let Some(code) = result.exit_code {
                    format!("[exit {code}, {:.1}s]", result.duration.as_secs_f64())
                } else {
                    format!("[exit unknown, {:.1}s]", result.duration.as_secs_f64())
                };
                let combined = if cleaned.is_empty() {
                    status
                } else {
                    format!("{cleaned}\n{status}")
                };
                ToolRun {
                    result: combined,
                    exit_code: if result.killed { None } else { result.exit_code },
                    killed: result.killed,
                    cancelled: result.cancelled,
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

fn image_message(item: &Value) -> bool {
    if item.get("role").and_then(Value::as_str) != Some("user")
        || item.get("type").is_some_and(|kind| kind != "message")
    {
        return false;
    }
    let Some(parts) = item.get("content").and_then(Value::as_array) else {
        return false;
    };
    let mut image = false;
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("input_image") if part.get("image_url").is_some_and(Value::is_string) => image = true,
            Some("input_text" | "text") if part.get("text").is_some_and(Value::is_string) => {}
            _ => return false,
        }
    }
    image
}

/// Reconcile a batch in one history pass, not one pass per call. Calls and outputs pair by
/// `call_id`; only ids in this batch are indexed, so memory depends on the new calls, not on the
/// session's entire tool history.
fn append_tool_results(items: &mut Vec<Value>, calls: &[ToolCall], runs: &[ToolRun]) {
    let mut states: HashMap<&str, (bool, bool)> = calls.iter().map(|call| (call.id.as_str(), (false, false))).collect();
    for item in items.iter() {
        let Some(id) = item.get("call_id").and_then(Value::as_str) else {
            continue;
        };
        let Some((exists, answered)) = states.get_mut(id) else {
            continue;
        };
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => *exists = true,
            Some("function_call_output") => *answered = true,
            _ => {}
        }
    }
    for (index, call) in calls.iter().enumerate() {
        let Some((exists, answered)) = states.get_mut(call.id.as_str()) else {
            continue;
        };
        if !*exists || *answered {
            continue;
        }
        let output = runs
            .get(index)
            .filter(|run| !run.cancelled)
            .map(|run| run.result.as_str())
            .unwrap_or(TOOL_RESULT_PLACEHOLDER);
        items.push(transcript::function_call_output(&call.id, output));
        *answered = true;
    }
}

fn read_output(path: &Path, prefix: &[u8]) -> std::io::Result<String> {
    let size = std::fs::metadata(path)?.len();
    if size <= TOOL_OUTPUT_CAP_BYTES {
        let mut bytes = std::fs::read(path)?;
        if bytes.starts_with(prefix) {
            bytes.drain(..prefix.len());
        }
        return Ok(barehand_shell::decode_output(&bytes));
    }
    let mut file = std::fs::File::open(path)?;
    let mut head = vec![0u8; TOOL_OUTPUT_HALF_BYTES as usize];
    file.read_exact(&mut head)?;
    if head.starts_with(prefix) {
        head.drain(..prefix.len());
    }
    file.seek(SeekFrom::End(-(TOOL_OUTPUT_HALF_BYTES as i64)))?;
    let mut tail = vec![0u8; TOOL_OUTPUT_HALF_BYTES as usize];
    file.read_exact(&mut tail)?;
    let omitted = size.saturating_sub(TOOL_OUTPUT_HALF_BYTES * 2);
    let mut text = barehand_shell::decode_output(&head);
    text.push_str(&format!(
        "\n…[{omitted} bytes omitted here; full output: {}]…\n",
        path.display()
    ));
    text.push_str(&barehand_shell::decode_output(&tail));
    Ok(text)
}

fn truncate_middle(text: &str, max_chars: usize, output_path: &str) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let head_count = max_chars / 2;
    let tail_count = max_chars.saturating_sub(head_count);
    let head_end = text.char_indices().nth(head_count).map_or(text.len(), |(i, _)| i);
    let tail_start = if tail_count == 0 {
        text.len()
    } else {
        text.char_indices().rev().nth(tail_count - 1).map_or(0, |(i, _)| i)
    };
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    let notice = format!(
        "\n…[{} characters omitted here; full output: {}]…\n",
        count.saturating_sub(head_count + tail_count),
        output_path
    );
    format!("{head}{notice}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::channel;

    use barehand_http::{HttpError, HttpErrorKind, HttpRequest, ResponseSink, RetryPolicy};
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
        Runtime {
            cfg: cfg.clone(),
            files,
            saved_file: TranscriptFile {
                bytes: transcript::encode(&doc).into_bytes(),
                stamp: None,
            },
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
            tools_run: 0,
            last_cache_request: None,
            turn_uncached: 0,
            turn_output: 0,
            journal_file: None,
        }
    }

    #[test]
    fn twenty_thousand_tool_results_reconcile_in_one_history_pass() {
        let mut items = Vec::new();
        for index in 0..20_000 {
            let id = format!("old-{index}");
            items.push(transcript::function_call(&id, "shell", "{}"));
            items.push(transcript::function_call_output(&id, "old output"));
        }
        let calls: Vec<_> = (0..20_000)
            .map(|index| ToolCall {
                id: format!("new-{index}"),
                name: "echo".into(),
                arguments: "{}".into(),
            })
            .collect();
        for (index, call) in calls.iter().enumerate() {
            if index != 2 {
                items.push(transcript::function_call(&call.id, &call.name, &call.arguments));
            }
        }
        items.push(transcript::function_call_output(
            &calls[1].id,
            "editor's own answer",
        ));
        let mut runs: Vec<_> = (0..19_999)
            .map(|index| ToolRun::custom(format!("result {index}"), 0.0))
            .collect();
        runs[3].cancelled = true;
        let before = items.len();
        append_tool_results(&mut items, &calls, &runs);
        let added = &items[before..];
        assert_eq!(added.len(), 19_998);
        assert_eq!(added[0]["call_id"], "new-0");
        assert_eq!(added[0]["output"], "result 0");
        assert_eq!(added[1]["call_id"], "new-3");
        assert_eq!(added[1]["output"], TOOL_RESULT_PLACEHOLDER);
        assert_eq!(added.last().unwrap()["output"], TOOL_RESULT_PLACEHOLDER);
        let final_len = items.len();
        append_tool_results(&mut items, &calls, &runs);
        assert_eq!(
            items.len(),
            final_len,
            "already answered calls cannot get duplicate outputs"
        );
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
        let mut request = runtime.request();
        assert!(runtime.doc.items.is_empty());
        assert_eq!(
            request.items.as_ptr(),
            ptr,
            "request must move, not clone, the full context"
        );
        runtime.doc.items = std::mem::take(&mut request.items);
        let outcome = runtime.run_loop();
        assert_eq!(outcome.status, TurnStatus::Error);
        assert_eq!(runtime.doc.items.as_ptr(), ptr);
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
        runtime.doc.items = std::mem::take(&mut request.items);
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
        let mut request = runtime.request();
        let prepared = PreparedKeepalive::new(&request, &cancel).unwrap();
        runtime.doc.items = std::mem::take(&mut request.items);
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
            reasoning_tokens: 0,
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
        let context_size =
            barehand_core::models::format_context_window(Some(cfg.context_window.unwrap_or(0)));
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
        let mut cfg = config(&dir, transport.clone());
        let transcript = cfg.transcript_path.clone();
        let seen = files.clone();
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
        // The turn start already wrote the derived System Prompt over the seeded one, so the bytes
        // the failed save must leave alone are that prompt plus the user message.
        let before = transcript::encode(&TranscriptDocument::new(vec![
            transcript::system_message(&prompt_for(&cfg)),
            transcript::user_message("work", &[]),
        ]))
        .into_bytes();
        assert_eq!(outcome.status, TurnStatus::Error);
        assert!(outcome.summary.contains("could not be saved"), "{}", outcome.summary);
        assert!(
            outcome.summary.contains(&cfg.transcript_path.display().to_string()),
            "the message names the file it could not write"
        );
        assert_eq!(std::fs::read(&cfg.transcript_path).unwrap(), before);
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
        let replaced = doc.clone();
        let (outcome, cfg, files) = tool_round_around(Arc::new(move |path: &Path, _| {
            let mut edited = replaced.clone();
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
        let mut runtime = runtime_for_test(&cfg, files.clone(), doc.clone(), &cancel, &mut ignore);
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
            transcript::system_prompt(&items)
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
        let transport = Arc::new(FakeTransport { responses: Default::default(), calls: AtomicUsize::new(0) });
        let cfg = config(&dir, transport.clone());
        let locked = barehand_core::journal::Journal::open_protected(&files.journal()).unwrap();
        let original = br#"{"items":[]}"#;
        std::fs::write(&cfg.transcript_path, original).unwrap();
        let result = crate::run_turn(&cfg, Start::NewUser { text: "second".into(), images: vec![] },
            &CancelToken::new(), &mut |_| {});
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
                if interrupt { cancel.cancel(); }
                Err("synthetic authentication failure".into())
            }));
            let outcome = crate::run_turn(
                &cfg,
                Start::NewUser { text: "keep me".into(), images: Vec::new() },
                &CancelToken::new(),
                &mut |event| assert!(!matches!(event, AgentEvent::TurnStarted { .. } | AgentEvent::Retrying { .. })),
            );
            assert_eq!(outcome.status, if interrupt { TurnStatus::Interrupted } else { TurnStatus::Error });
            assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
            let journal = session::read_journal(&files);
            assert_eq!(journal.iter().filter(|e| matches!(e, JournalEvent::User { text, .. } if text == "keep me")).count(), 1);
            assert!(matches!(journal.last(), Some(JournalEvent::TurnEnd { .. })));
            let _ = std::fs::remove_dir_all(&dir);
        }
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
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Retrying { .. })));
        let _ = std::fs::remove_dir_all(&dir);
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
        cfg.request_max_retries = Some(3);
        cfg.stream_max_retries = Some(3);
        cfg.retry_budget = Some(Duration::ZERO);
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
        // A real PowerShell is needed; skip when absent rather than pretending.
        let mut registry = barehand_core::script::ShellRegistry::new();
        registry.extend(barehand_shell::discover_all());
        let Some(engine) = registry.resolve_default().cloned() else {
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
            prompt.contains("Tool: shell with `barehand -h`."),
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
        assert!(text.contains("[exit 3"), "{text}");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hooks_can_block_a_shell_call_and_observe_a_completed_one() {
        let mut registry = barehand_core::script::ShellRegistry::new();
        registry.extend(barehand_shell::discover_all());
        let Some(engine) = registry.resolve_default().cloned() else {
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
        let mut cfg = config(&dir, transport.clone());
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
        let mut registry = barehand_core::script::ShellRegistry::new();
        registry.extend(barehand_shell::discover_all());
        let Some(engine) = registry.resolve_default().cloned() else {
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
        let prompt = transcript::system_prompt(&items).expect("one system prompt");
        assert!(prompt.starts_with("You are an agent inside Barehand"));
        assert!(!prompt.contains("my own prompt"));
        assert_eq!(
            items.iter().filter(|i| transcript::is_message(i, "system")).count(),
            1
        );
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
            let output = if index == 0 {
                "output ".repeat(20_000)
            } else {
                "short output".to_owned()
            };
            items.push(transcript::function_call_output(
                &id,
                &format!("{output}\n[exit {index}, 0.1s]"),
            ));
        }
        items
    }

    #[test]
    fn a_full_context_summarizes_old_tool_calls_in_the_transcript_but_not_the_journal() {
        let (dir, files) = temporary_session();
        let items = tool_history_for_context_test();
        let before = transcript::estimate_tokens(&items);
        let mut summarized = items.clone();
        assert!(transcript::summarize_old_tool_calls(&mut summarized, 3));
        let after = transcript::estimate_tokens(&summarized);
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
        assert_eq!(outputs[0]["output"], "Exit 0, see journal.jsonl");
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
        let mut edited = doc.clone();
        edited.items.push(transcript::user_message("edited while reducing", &[]));
        transcript::save(&files.transcript(), &edited).unwrap();

        assert!(matches!(
            runtime.reduce_context().unwrap(),
            ContextReduction::DiscardedForEdit
        ));
        assert_eq!(runtime.doc.items, edited.items);
        let saved = transcript::load(&files.transcript()).unwrap();
        assert_eq!(saved.items, edited.items);
        assert!(
            !saved
                .items
                .iter()
                .any(|item| item.get("arguments").and_then(Value::as_str).is_some_and(|args| args.contains("[summarized]")))
        );
        let journal = session::read_journal(&files);
        assert!(journal.iter().any(|event| matches!(event, JournalEvent::Edit { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_context_prunes_old_meter_notes_to_the_latest_turn() {
        let (dir, _files) = temporary_session();
        let mut items = vec![transcript::user_message("old work", &[])];
        items.push(transcript::developer_note(&format!(
            "{} {}",
            transcript::meter_note(1, 10_000, 100_000, 100, 5, 1.0),
            "filler ".repeat(20_000)
        )));
        items.push(transcript::developer_note(&transcript::meter_note(
            2,
            20_000,
            100_000,
            100,
            5,
            1.0,
        )));
        items.push(transcript::developer_note(&transcript::meter_note(
            3,
            30_000,
            100_000,
            100,
            5,
            1.0,
        )));
        let before = transcript::estimate_tokens(&items);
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
        let cfg = config(&dir, transport.clone());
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
        let cancel = CancelToken::new();
        let (steer_tx, steer_rx) = std::sync::mpsc::channel();
        steer_tx
            .send(crate::SteerMessage {
                id: 9,
                text: "steer me".into(),
            })
            .unwrap();
        let mut events = Vec::new();
        let outcome = crate::run_turn_with_steer(
            &cfg,
            Start::NewUser {
                text: "first".into(),
                images: Vec::new(),
            },
            &cancel,
            &steer_rx,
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
        assert_eq!(users, vec!["first", "steer me"]);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, crate::AgentEvent::UserSteer { id: 9, .. }))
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
        let (dir, _files) = temporary_session();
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
                if let JournalEvent::Reasoning { text, summary, .. } = event {
                    Some((text.as_str(), *summary))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(reasoning, [("Raw fixture", false), ("Public fixture", true)]);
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
            &config(&dir, transport.clone()),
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
                assert_eq!(request.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("x-setup") && v == "new"), call != 0);
                if call == 0 {
                    *self.slot.lock().unwrap() = Some(self.update.clone());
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
                context_window: 128_000,
                input_type: barehand_core::models::InputType::TextImages,
                effort: Some("high".into()),
                extra_body: Vec::new(),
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
        assert_eq!(outcome.status, TurnStatus::Replied);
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
        assert!(events.iter().any(
            |event| matches!(event, AgentEvent::Notice { text } if text.contains("Model switch during work"))
        ));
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
}
