//! Session folders.
//!
//! A session is a directory under `sessions/`:
//! `session.json`, `transcript.json`, `log/journal.jsonl`, `log/outputs/`, `.state/` and `images/`.
//! `session.json` is the index a sidebar scan reads; the transcript is the model's editable
//! context; the journal is the append-only record the human interface shows.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::models::ApiStyle;
use crate::paths::{Paths, atomic_write, is_safe_component, read_utf8_no_bom};
use crate::time::{now_rfc3339, now_unix};
use crate::transcript;

/// The connection settings one conversation started with.
///
/// A conversation keeps the address, wire API and extra request fields it was started against, so
/// editing a connection profile later only affects conversations started afterwards. Choosing a
/// model again in the conversation takes a fresh snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct SessionConnection {
    /// The connection id the conversation used.
    pub id: String,
    /// The service definition id behind that connection.
    pub service: String,
    /// The name the connection had when the conversation started.
    pub label: String,
    /// Base URL in effect.
    pub base_url: String,
    /// Wire API in effect.
    pub style: ApiStyle,
    /// Extra request-body fields merged into every request of this conversation.
    pub extra_request: BTreeMap<String, Value>,
}

impl SessionConnection {
    /// Whether this snapshot still describes the connection with `id`.
    pub fn matches(&self, id: &str, service: &str) -> bool {
        self.id == id && self.service == service
    }
}

/// Metadata saved beside a transcript.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SessionMeta {
    /// Folder name and stable id.
    pub id: String,
    /// Human title.
    pub title: String,
    /// True while the title is only the first-message fallback and may still be replaced by an
    /// automatically generated name. A manual rename clears it.
    pub title_auto: bool,
    /// Working directory for the shell tool.
    pub cwd: String,
    /// Optional project label.
    pub project: Option<String>,
    /// Creation time, RFC 3339 UTC.
    pub created: String,
    /// Last activity, Unix seconds.
    pub updated: f64,
    /// Whether a human opened this session in the GUI (headless transcripts are false).
    pub interactive: bool,
    /// Pinned to the top of its project.
    pub pinned: bool,
    /// Archived (hidden from the main list, still searchable).
    pub archived: bool,
    /// Connection id last used in this session.
    pub provider: Option<String>,
    /// Model id last used in this session.
    pub model: Option<String>,
    /// Reasoning effort last used in this session.
    pub effort: Option<String>,
    /// The connection settings this conversation was started with. Absent until the first turn
    /// snapshots the live profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<SessionConnection>,
}

impl Default for SessionMeta {
    fn default() -> Self {
        let now = now_unix();
        Self {
            id: String::new(),
            title: "New conversation".into(),
            title_auto: false,
            cwd: String::new(),
            project: None,
            created: now_rfc3339(),
            updated: now,
            interactive: true,
            pinned: false,
            archived: false,
            provider: None,
            model: None,
            effort: None,
            connection: None,
        }
    }
}

impl SessionMeta {
    /// `provider/model` for this session, when both are known.
    pub fn model_ref(&self) -> Option<crate::models::ModelRef> {
        Some(crate::models::ModelRef {
            provider: self.provider.clone()?,
            model: self.model.clone()?,
        })
    }
}

/// One journal line. Unknown event kinds from future versions are skipped when reading.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JournalEvent {
    /// A person's message.
    User {
        /// Message text.
        text: String,
        /// Stored image file names.
        #[serde(default)]
        images: Vec<String>,
        /// Stored audio file names.
        #[serde(default)]
        audio: Vec<String>,
        /// Sent while a turn was running.
        #[serde(default)]
        queued: bool,
        /// Unix seconds.
        ts: f64,
    },
    /// A model reply (complete or partial at interruption).
    Assistant {
        /// Reply text.
        text: String,
        /// Unix seconds.
        ts: f64,
    },
    /// Hidden reasoning streamed by the model.
    Reasoning {
        /// Full reasoning text.
        text: String,
        /// True when the provider only supplied a summary rather than raw chain of thought.
        #[serde(default)]
        summary: bool,
        /// Unix seconds.
        ts: f64,
    },
    /// A process note: a retry, a connection problem or another non-tool event.
    Note {
        /// Text shown in the work block.
        text: String,
        /// Unix seconds.
        ts: f64,
    },
    /// A message the person sent into a running turn (steering).
    Steer {
        /// Message text.
        text: String,
        /// Stored image file names.
        #[serde(default)]
        images: Vec<String>,
        /// Stored audio file names.
        #[serde(default)]
        audio: Vec<String>,
        /// Display names of attached files.
        #[serde(default)]
        files: Vec<String>,
        /// Unix seconds.
        ts: f64,
    },
    /// The model asked for a tool call.
    ToolCall {
        /// Call id linking this to its result.
        id: String,
        /// Tool name.
        tool: String,
        /// Parsed arguments.
        args: Value,
        /// Unix seconds.
        ts: f64,
    },
    /// A tool call finished.
    ToolResult {
        /// Call id.
        id: String,
        /// Tool name.
        tool: String,
        /// Process exit code, when there was one.
        exit_code: Option<i32>,
        /// Killed because the timeout or a person stopped it.
        killed: bool,
        /// Wall-clock duration.
        duration_s: f64,
        /// Number of characters produced.
        chars: usize,
        /// Output file relative to the session folder, when saved.
        output_path: Option<String>,
        /// Text shown in the card (already clipped).
        result: String,
        /// Unix seconds.
        ts: f64,
    },
    /// One model request finished.
    Step {
        /// Model id.
        model: Option<String>,
        /// Input tokens reported.
        input_tokens: Option<u64>,
        /// Cached input tokens reported.
        cached_tokens: Option<u64>,
        /// Output tokens reported.
        output_tokens: Option<u64>,
    },
    /// A turn ended.
    TurnEnd {
        /// Replied, error, interrupted, ...
        status: String,
        /// Optional summary.
        summary: String,
        /// Unix seconds.
        ts: f64,
    },
    /// A person stopped the turn.
    Interrupt {
        /// Unix seconds.
        ts: f64,
    },
    /// The provider's safety system refused.
    Refusal {
        /// Provider explanation.
        details: String,
        /// Unix seconds.
        ts: f64,
    },
    /// Files the working directory changed during a turn.
    Changes {
        /// Changed paths and statuses.
        files: Vec<ChangedFile>,
        /// Comparison label, such as a git base.
        label: Option<String>,
    },
    /// The model or a person edited the transcript.
    Edit {
        /// Items before the edit.
        items_before: usize,
        /// Items after the edit.
        items_after: usize,
        /// Estimated tokens before.
        tokens_before: u64,
        /// Estimated tokens after.
        tokens_after: u64,
        /// Unix seconds.
        ts: f64,
    },
}

/// A changed file in the journal.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChangedFile {
    /// Repository-relative path.
    pub path: String,
    /// A, M, D, R, or ?.
    pub status: String,
    /// Added lines.
    #[serde(default)]
    pub added: u32,
    /// Removed lines.
    #[serde(default)]
    pub removed: u32,
}

impl JournalEvent {
    /// The event's timestamp, when it has one.
    pub fn ts(&self) -> Option<f64> {
        match self {
            Self::User { ts, .. }
            | Self::Steer { ts, .. }
            | Self::Assistant { ts, .. }
            | Self::Reasoning { ts, .. }
            | Self::Note { ts, .. }
            | Self::ToolCall { ts, .. }
            | Self::ToolResult { ts, .. }
            | Self::TurnEnd { ts, .. }
            | Self::Interrupt { ts }
            | Self::Refusal { ts, .. }
            | Self::Edit { ts, .. } => Some(*ts),
            Self::Step { .. } | Self::Changes { .. } => None,
        }
    }
}

/// The paths inside one session folder.
#[derive(Debug, Clone)]
pub struct SessionFiles {
    /// Session folder.
    pub dir: PathBuf,
}

impl SessionFiles {
    /// Paths for a folder.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `session.json`.
    pub fn meta(&self) -> PathBuf {
        self.dir.join("session.json")
    }

    /// `transcript.json`.
    pub fn transcript(&self) -> PathBuf {
        self.dir.join("transcript.json")
    }

    /// `log/journal.jsonl`.
    pub fn journal(&self) -> PathBuf {
        self.dir.join("log").join("journal.jsonl")
    }

    /// `log/outputs/`.
    pub fn outputs(&self) -> PathBuf {
        self.dir.join("log").join("outputs")
    }

    /// `.state/`.
    pub fn state(&self) -> PathBuf {
        self.dir.join(".state")
    }

    /// `.state/meta.json`.
    pub fn state_meta(&self) -> PathBuf {
        self.state().join("meta.json")
    }

    /// `.state/transcript.last_good.json`.
    pub fn last_good_transcript(&self) -> PathBuf {
        self.state().join("transcript.last_good.json")
    }

    /// `images/`.
    pub fn images(&self) -> PathBuf {
        self.dir.join("images")
    }

    /// `audio/`.
    pub fn audio(&self) -> PathBuf {
        self.dir.join("audio")
    }
}

/// Owns the data directories and creates/loads sessions.
#[derive(Debug, Clone)]
pub struct SessionStore {
    paths: Paths,
}

impl SessionStore {
    /// A store over the given roots.
    pub fn new(paths: Paths) -> Self {
        Self { paths }
    }

    /// The underlying roots.
    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// Files for one session, validating the id.
    pub fn files(&self, id: &str) -> Result<SessionFiles> {
        Ok(SessionFiles::new(self.paths.session_dir(id)?))
    }

    /// Load one session's metadata.
    pub fn load(&self, id: &str) -> Result<SessionMeta> {
        let files = self.files(id)?;
        load_meta(&files.dir)
    }

    /// Persist metadata, touching `updated` when the caller has not done so.
    pub fn save_meta(&self, meta: &SessionMeta) -> Result<()> {
        save_meta(&self.paths.session_dir(&meta.id)?, meta)
    }

    /// List every session that has a readable `session.json`, newest first.
    pub fn list(&self) -> Vec<SessionMeta> {
        self.list_inner(None)
    }

    /// List readable metadata, stopping between entries when the caller is cancelled.
    pub fn list_cancellable(&self, cancel: &crate::CancelToken) -> Vec<SessionMeta> {
        self.list_inner(Some(cancel))
    }

    fn list_inner(&self, cancel: Option<&crate::CancelToken>) -> Vec<SessionMeta> {
        if cancel.is_some_and(crate::CancelToken::is_cancelled) {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(self.paths.sessions_dir()) else {
            return Vec::new();
        };
        let mut metas = Vec::new();
        for entry in entries.flatten() {
            if cancel.is_some_and(crate::CancelToken::is_cancelled) {
                break;
            }
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_safe_component(&id) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if let Ok(meta) = load_meta(&entry.path()) {
                metas.push(meta);
            }
        }
        metas.sort_by(|a, b| b.pinned.cmp(&a.pinned).then_with(|| b.updated.total_cmp(&a.updated)));
        metas
    }

    /// Create an empty interactive session in `cwd`.
    pub fn create(&self, cwd: &str) -> Result<SessionMeta> {
        self.create_with(cwd, |files, _| {
            transcript::save(&files.transcript(), &transcript::TranscriptDocument::new(Vec::new()))?;
            std::fs::File::create_new(files.journal()).map_err(|e| Error::io(files.journal(), e))?;
            Ok(())
        })
    }

    /// Prepare files in a private sibling directory. A successful rename is
    /// the only point at which the session can appear in the sidebar. No
    /// empty transcript rewrite or recoverable-trash entry for failed copies.
    pub fn create_with(
        &self,
        cwd: &str,
        populate: impl FnOnce(&SessionFiles, &mut SessionMeta) -> Result<()>,
    ) -> Result<SessionMeta> {
        self.paths.ensure()?;
        let id = self.new_id();
        let destination = self.paths.session_dir(&id)?;
        let files = SessionFiles::new(self.paths.sessions_dir().join(format!(".{id}.pending")));
        std::fs::create_dir(&files.dir).map_err(|e| Error::io(&files.dir, e))?;
        let mut meta = SessionMeta {
            id,
            cwd: cwd.to_owned(),
            ..SessionMeta::default()
        };
        let publish = (|| {
            for dir in [files.state(), files.outputs(), files.images()] {
                std::fs::create_dir_all(&dir).map_err(|e| Error::io(dir, e))?;
            }
            populate(&files, &mut meta)?;
            if self.paths.session_dir(&meta.id)? != destination {
                return Err(Error::invalid("The new session id changed during creation."));
            }
            save_meta(&files.dir, &meta)?;
            std::fs::rename(&files.dir, &destination).map_err(|e| Error::io(&destination, e))
        })();
        if let Err(error) = publish {
            // create_dir above acquired this fresh path exclusively.
            let _ = std::fs::remove_dir_all(&files.dir);
            return Err(error);
        }
        Ok(meta)
    }

    /// Move a session to the recoverable trash.
    pub fn trash(&self, id: &str) -> Result<()> {
        let from = self.paths.session_dir(id)?;
        let trash = self.paths.root().join("trash");
        std::fs::create_dir_all(&trash).map_err(|e| Error::io(&trash, e))?;
        let to = trash.join(id);
        // In particular a repeated Delete must not erase the only remaining
        // copy and then fail because the original is already gone.
        if to.try_exists().map_err(|e| Error::io(&to, e))? {
            return Err(Error::invalid("A conversation with this id is already in the trash."));
        }
        std::fs::rename(&from, &to).map_err(|e| Error::io(&from, e))
    }

    /// Move a session out of the trash.
    pub fn restore(&self, id: &str) -> Result<()> {
        let from = self.paths.root().join("trash").join(id);
        let to = self.paths.session_dir(id)?;
        std::fs::rename(&from, &to).map_err(|e| Error::io(&from, e))
    }

    /// List ids in the trash.
    pub fn trashed(&self) -> Vec<String> {
        std::fs::read_dir(self.paths.root().join("trash"))
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| e.file_name().to_str().map(str::to_owned))
                    .filter(|id| is_safe_component(id))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A unique, filesystem-safe session id. Time plus pid plus nanoseconds is enough to make
    /// collisions implausible without a random-number dependency.
    fn new_id(&self) -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("s_{:x}_{:x}_{:x}", stamp, std::process::id(), count)
    }
}

/// Load session metadata from a folder.
pub fn load_meta(dir: &Path) -> Result<SessionMeta> {
    let path = dir.join("session.json");
    let text = read_utf8_no_bom(&path)?;
    let mut meta: SessionMeta = serde_json::from_str(&text).map_err(|e| Error::json(&path, e))?;
    // The directory is authoritative. A restored or renamed folder must
    // not point a later save, branch or delete at another conversation.
    let id = dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|id| is_safe_component(id))
        .ok_or_else(|| Error::invalid("Invalid session folder name."))?;
    if meta.id != id {
        meta.id = id.to_owned();
    }
    if meta.title.trim().is_empty() {
        meta.title = "New conversation".into();
    }
    Ok(meta)
}

/// Save session metadata atomically.
pub fn save_meta(dir: &Path, meta: &SessionMeta) -> Result<()> {
    let path = dir.join("session.json");
    let mut text = serde_json::to_string_pretty(meta).map_err(|e| Error::json(&path, e))?;
    text.push('\n');
    atomic_write(&path, text.as_bytes()).map_err(|e| Error::io(&path, e))
}

/// Read the journal. Blank lines and a torn final line are skipped rather than failing the whole
/// session: an interrupted process should still let the person see everything written before it.
pub fn read_journal(files: &SessionFiles) -> Vec<JournalEvent> {
    let mut events = Vec::new();
    visit_journal(files, |event| events.push(event));
    events
}

/// Visit readable journal events without retaining the whole file or event list. A malformed
/// line (even invalid UTF-8 from a torn write) cannot hide the surrounding valid history.
pub fn visit_journal(files: &SessionFiles, visit: impl FnMut(JournalEvent)) {
    crate::journal::visit(files, visit);
}

/// Append one event as one JSON line.
pub fn append_journal(files: &SessionFiles, event: &JournalEvent) -> Result<()> {
    crate::journal::Journal::open(&files.journal())?.append(event)
}

/// Store an image in the session and return its file name.
pub fn store_image(files: &SessionFiles, bytes: &[u8], extension: &str) -> Result<String> {
    store_media(&files.images(), bytes, extension)
}

/// Store an audio clip in the session and return its file name.
pub fn store_audio(files: &SessionFiles, bytes: &[u8], extension: &str) -> Result<String> {
    store_media(&files.audio(), bytes, extension)
}

fn store_media(dir: &Path, bytes: &[u8], extension: &str) -> Result<String> {
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let extension = extension.trim_start_matches('.').to_ascii_lowercase();
    if !extension.chars().all(|c| c.is_ascii_alphanumeric()) || extension.is_empty() {
        return Err(Error::invalid(format!("invalid media extension {extension:?}")));
    }
    let mut next = 1u64;
    loop {
        let name = format!("{next:04}.{extension}");
        let path = dir.join(&name);
        match std::fs::OpenOptions::new().create_new(true).write(true).open(&path) {
            Ok(mut file) => {
                use std::io::Write;
                if let Err(error) = file.write_all(bytes) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(Error::io(path, error));
                }
                return Ok(name);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => next += 1,
            Err(error) => return Err(Error::io(&path, error)),
        }
    }
}

/// Load an image file name from a session, refusing traversal.
pub fn load_image(files: &SessionFiles, name: &str) -> Result<Vec<u8>> {
    if !is_safe_component(name) {
        return Err(Error::invalid(format!("invalid image name {name:?}")));
    }
    let path = files.images().join(name);
    std::fs::read(&path).map_err(|e| Error::io(&path, e))
}

/// Load an audio clip file name from a session, refusing traversal.
pub fn load_audio(files: &SessionFiles, name: &str) -> Result<Vec<u8>> {
    if !is_safe_component(name) {
        return Err(Error::invalid(format!("invalid audio name {name:?}")));
    }
    let path = files.audio().join(name);
    std::fs::read(&path).map_err(|e| Error::io(&path, e))
}

/// Turn the first user message into a sidebar title.
pub fn title_from_message(text: &str) -> String {
    let mut title = String::new();
    let mut space = false;
    let mut count = 0;
    for ch in text.chars() {
        if ch == '\n' && count > 0 {
            break;
        }
        if ch.is_whitespace() {
            space = count > 0;
            continue;
        }
        if count + usize::from(space) >= 80 {
            title.push('…');
            break;
        }
        if space {
            title.push(' ');
            space = false;
            count += 1;
        }
        title.push(ch);
        count += 1;
    }
    if title.is_empty() {
        "New conversation".into()
    } else {
        title
    }
}

/// Totals kept in `.state/meta.json`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RunState {
    /// Model calls completed in this session.
    #[serde(default)]
    pub turns: u32,
    /// Completed conversation turns (each turn may make several model calls).
    #[serde(default)]
    pub turn_number: u32,
    /// Input tokens across model calls.
    #[serde(default)]
    pub input_tokens: u64,
    /// Cached input tokens.
    #[serde(default)]
    pub cached_tokens: u64,
    /// Output tokens.
    #[serde(default)]
    pub output_tokens: u64,
    /// Valid only after completing a turn. A mid-turn save has no checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<RunCheckpoint>,
}

/// Invalidate saved counters on journal replacement, edits, or a change to
/// the set of output files. Legacy files without a checkpoint recover normally.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunCheckpoint {
    pub journal_id: (u64, u64),
    pub bytes: u64,
    pub modified: u128,
    pub outputs_modified: Option<std::time::SystemTime>,
}

/// Load `.state/meta.json`.
pub fn load_run_state(files: &SessionFiles) -> Result<RunState> {
    let path = files.state_meta();
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| Error::json(&path, e)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(RunState::default()),
        Err(error) => Err(Error::io(&path, error)),
    }
}

/// Save `.state/meta.json` atomically.
pub fn save_run_state(files: &SessionFiles, state: &RunState) -> Result<()> {
    let path = files.state_meta();
    let mut text = serde_json::to_string_pretty(state).map_err(|e| Error::json(&path, e))?;
    text.push('\n');
    atomic_write(&path, text.as_bytes()).map_err(|e| Error::io(&path, e))
}

/// Counters recovered from the journal and command outputs when `.state/meta.json` is missing,
/// malformed or behind the latest write. History and output files are the authority; a missing
/// counter is not proof that nothing happened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveredRunState {
    /// Model calls recorded by journal steps or output file names.
    pub model_calls: u32,
    /// Completed turns recorded by journal turn ends.
    pub turns: u32,
    /// Token totals reported by journal steps.
    pub input_tokens: u64,
    /// Cached input tokens reported by journal steps.
    pub cached_tokens: u64,
    /// Output tokens reported by journal steps.
    pub output_tokens: u64,
}

/// Rebuild the counters that can be proved from the session's own durable records.
pub fn recover_run_state(files: &SessionFiles) -> RecoveredRunState {
    let mut recovered = RecoveredRunState::default();
    visit_journal(files, |event| match event {
        JournalEvent::Step {
            input_tokens,
            cached_tokens,
            output_tokens,
            ..
        } => {
            recovered.model_calls = recovered.model_calls.saturating_add(1);
            recovered.input_tokens = recovered.input_tokens.saturating_add(input_tokens.unwrap_or_default());
            recovered.cached_tokens = recovered
                .cached_tokens
                .saturating_add(cached_tokens.unwrap_or_default());
            recovered.output_tokens = recovered
                .output_tokens
                .saturating_add(output_tokens.unwrap_or_default());
        }
        JournalEvent::TurnEnd { .. } => {
            recovered.turns = recovered.turns.saturating_add(1);
        }
        _ => {}
    });
    if let Ok(entries) = std::fs::read_dir(files.outputs()) {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if let Some(index) = output_model_call(&name) {
                recovered.model_calls = recovered.model_calls.max(index);
            }
        }
    }
    recovered
}

/// `t000_c00.txt` is the model call the command ran in; recover that number.
fn output_model_call(name: &str) -> Option<u32> {
    let rest = name.strip_prefix('t')?;
    let (call, command) = rest.split_once("_c")?;
    let command = command.strip_suffix(".txt")?;
    if call.is_empty()
        || command.is_empty()
        || !call.bytes().all(|byte| byte.is_ascii_digit())
        || !command.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    call.parse().ok()
}

/// Keep a recoverable copy of the current transcript in `.state/`.
pub fn checkpoint_transcript(files: &SessionFiles) -> Result<()> {
    let from = files.transcript();
    let bytes = std::fs::read(&from).map_err(|e| Error::io(&from, e))?;
    checkpoint_transcript_bytes(files, &bytes)
}

/// Keep the exact bytes just saved, without rereading the transcript (which an external editor
/// may already have changed). Atomic replacement leaves the previous checkpoint intact on error.
pub fn checkpoint_transcript_bytes(files: &SessionFiles, bytes: &[u8]) -> Result<()> {
    let to = files.last_good_transcript();
    // The caller has just written exactly these bytes to the transcript. That is the check made
    // here, by reading the file back; a caller that already knows its bytes are on disk can use
    // `checkpoint_saved_transcript` and skip even this read.
    let from = files.transcript();
    if std::fs::read(&from).is_ok_and(|saved| saved == bytes) && checkpoint_saved_transcript(files) {
        return Ok(());
    }
    atomic_write(&to, bytes).map_err(|e| Error::io(&to, e))
}

/// Keep the transcript exactly as it stands on disk as the restore checkpoint, for a caller that has
/// just written it itself. Returns true when the checkpoint is in place.
///
/// The checkpoint becomes a hard link to the transcript: two directory operations and no copy, which
/// is what made every save of a long conversation rewrite the whole transcript twice.
///
/// A link shares the bytes with the transcript file *as it is now*. A later write that opens the file
/// in place (`Set-Content`, `>>`, some editors) reaches the checkpoint through it; a write that replaces
/// the file (the agent's and the GUI's `atomic_write`) does not. Files a person edits by hand with either
/// tool are files this harness is documented to handle by checking what a save actually put on disk.
pub fn checkpoint_saved_transcript(files: &SessionFiles) -> bool {
    let to = files.last_good_transcript();
    let from = files.transcript();
    let cleared = match std::fs::remove_file(&to) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    };
    cleared && std::fs::hard_link(&from, &to).is_ok()
}

/// Grouping helper for the sidebar: project cwd -> sessions.
pub fn group_by_cwd(metas: &[SessionMeta]) -> BTreeMap<String, Vec<&SessionMeta>> {
    let mut grouped: BTreeMap<String, Vec<&SessionMeta>> = BTreeMap::new();
    for meta in metas {
        grouped.entry(meta.cwd.clone()).or_default().push(meta);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_streams_twenty_thousand_turns_past_corrupt_lines() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("barehand-journal-scale-{}", std::process::id()));
        let files = SessionFiles::new(root.clone());
        std::fs::create_dir_all(files.journal().parent().unwrap()).unwrap();
        let mut file = std::io::BufWriter::new(std::fs::File::create(files.journal()).unwrap());
        for turn in 0..20_000 {
            for event in [
                JournalEvent::User {
                    text: format!("turn {turn}"),
                    images: vec![],
                    audio: vec![],
                    queued: false,
                    ts: 1.0,
                },
                JournalEvent::Assistant {
                    text: "reply".into(),
                    ts: 2.0,
                },
                JournalEvent::TurnEnd {
                    status: "replied".into(),
                    summary: String::new(),
                    ts: 3.0,
                },
            ] {
                serde_json::to_writer(&mut file, &event).unwrap();
                file.write_all(b"\n").unwrap();
            }
            if turn == 10_000 {
                file.write_all(b"not json\n\xff\n\n").unwrap();
            }
        }
        file.write_all(b"{\"type\":\"").unwrap();
        file.flush().unwrap();
        drop(file);
        let mut count = 0;
        visit_journal(&files, |_| count += 1);
        assert_eq!(count, 60_000);
        assert_eq!(read_journal(&files).len(), count);
        append_journal(
            &files,
            &JournalEvent::Assistant {
                text: "after torn tail".into(),
                ts: 4.0,
            },
        )
        .unwrap();
        let events = read_journal(&files);
        assert_eq!(events.len(), 60_001);
        assert!(matches!(events.last(), Some(JournalEvent::Assistant { text, .. }) if text == "after torn tail"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn checkpoint_keeps_saved_bytes_not_a_later_external_edit() {
        let root = std::env::temp_dir().join(format!("barehand-checkpoint-bytes-{}", std::process::id()));
        let files = SessionFiles::new(root.clone());
        std::fs::create_dir_all(&root).unwrap();
        let saved = b"{\"items\":[]}\n";
        std::fs::write(files.transcript(), b"malformed edit in progress").unwrap();
        checkpoint_transcript_bytes(&files, saved).unwrap();
        assert_eq!(std::fs::read(files.last_good_transcript()).unwrap(), saved);
        assert_eq!(
            std::fs::read(files.transcript()).unwrap(),
            b"malformed edit in progress"
        );
        // A failed replacement must leave neither half a checkpoint nor an abandoned temp file.
        std::fs::remove_file(files.last_good_transcript()).unwrap();
        std::fs::create_dir(files.last_good_transcript()).unwrap();
        assert!(checkpoint_transcript_bytes(&files, b"new").is_err());
        assert_eq!(std::fs::read_dir(files.state()).unwrap().count(), 1);
        std::fs::remove_dir_all(files.last_good_transcript()).unwrap();
        // The bytes just written become the checkpoint, linked rather than copied.
        std::fs::write(files.transcript(), b"{\"items\":[]}\n").unwrap();
        assert!(checkpoint_saved_transcript(&files));
        assert_eq!(
            std::fs::read(files.last_good_transcript()).unwrap(),
            std::fs::read(files.transcript()).unwrap()
        );
        // A writer that replaces the transcript (the agent's own atomic write) leaves the checkpoint
        // exactly as it was.
        atomic_write(&files.transcript(), b"replaced later").unwrap();
        assert_eq!(
            std::fs::read(files.last_good_transcript()).unwrap(),
            b"{\"items\":[]}\n"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn session_connections_round_trip_and_stay_optional() {
        let mut snapshot = SessionConnection {
            id: "ollama-work".into(),
            service: "ollama".into(),
            label: "Ollama work".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            style: ApiStyle::Anthropic,
            ..SessionConnection::default()
        };
        snapshot
            .extra_request
            .insert("temperature".into(), serde_json::json!(0.2));
        let meta = SessionMeta {
            connection: Some(snapshot.clone()),
            ..SessionMeta::default()
        };
        let text = serde_json::to_string(&meta).unwrap();
        assert!(text.contains("\"connection\""));
        let back: SessionMeta = serde_json::from_str(&text).unwrap();
        assert_eq!(back.connection, Some(snapshot.clone()));
        assert!(snapshot.matches("ollama-work", "ollama"));
        assert!(!snapshot.matches("ollama-work", "openai"));
        assert!(!snapshot.matches("ollama", "ollama"));

        // A session without a snapshot reads as following the live profile.
        let legacy: SessionMeta = serde_json::from_str("{\"id\":\"old\",\"cwd\":\"/tmp\"}").unwrap();
        assert_eq!(legacy.connection, None);
        assert!(!serde_json::to_string(&legacy).unwrap().contains("\"connection\""));
    }

    #[test]
    fn titles_come_from_the_first_non_empty_line() {
        assert_eq!(title_from_message("  hello   world \nsecond"), "hello world");
        assert_eq!(title_from_message(""), "New conversation");
        let long = "x".repeat(100);
        let title = title_from_message(&long);
        assert!(title.ends_with('…'));
        assert_eq!(title.chars().count(), 81);
    }

    #[test]
    fn auto_title_flag_defaults_off_for_older_session_files() {
        let root = std::env::temp_dir().join(format!("barehand-title-flag-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let old = root.join("old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("session.json"), br#"{"id":"old","title":"Old"}"#).unwrap();
        let loaded = load_meta(&old).unwrap();
        assert!(!loaded.title_auto);

        let new = root.join("new");
        std::fs::create_dir_all(&new).unwrap();
        let mut meta = SessionMeta {
            id: "new".into(),
            title: "Derived".into(),
            title_auto: true,
            ..SessionMeta::default()
        };
        save_meta(&new, &meta).unwrap();
        meta = load_meta(&new).unwrap();
        assert!(meta.title_auto);
        assert_eq!(meta.title, "Derived");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_retired_suggestions_flag_in_old_metadata_is_ignored_and_not_saved_back() {
        let root = std::env::temp_dir().join(format!("barehand-suggestion-flag-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let old = root.join("old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(
            old.join("session.json"),
            br#"{"id":"old","title":"Old","suggestions":true}"#,
        )
        .unwrap();
        let meta = load_meta(&old).unwrap();
        save_meta(&old, &meta).unwrap();
        let raw = std::fs::read_to_string(old.join("session.json")).unwrap();
        assert!(!raw.contains("suggestions"), "retired flag must not be written back: {raw}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_session_round_trips_through_its_folder() {
        let root = std::env::temp_dir().join(format!("barehand-session-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = SessionStore::new(Paths::rooted(&root));
        let meta = store.create(r"C:\work").unwrap();
        let listed = store.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, meta.id);
        let cancel = crate::CancelToken::new();
        assert_eq!(store.list_cancellable(&cancel), listed);
        cancel.cancel();
        assert!(store.list_cancellable(&cancel).is_empty());
        let files = store.files(&meta.id).unwrap();
        append_journal(
            &files,
            &JournalEvent::User {
                text: "hi".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: 1.0,
            },
        )
        .unwrap();
        append_journal(
            &files,
            &JournalEvent::Assistant {
                text: "hello".into(),
                ts: 2.0,
            },
        )
        .unwrap();
        let events = read_journal(&files);
        assert_eq!(events.len(), 2);
        store.trash(&meta.id).unwrap();
        assert!(store.list().is_empty());
        assert_eq!(store.trashed().len(), 1);
        assert!(store.trash(&meta.id).is_err());
        store.restore(&meta.id).unwrap();
        assert_eq!(read_journal(&files), events);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_creation_is_not_published_and_restored_metadata_cannot_redirect_writes() {
        let root = std::env::temp_dir().join(format!("barehand-publish-{}", std::process::id()));
        let store = SessionStore::new(Paths::rooted(&root));
        let first = store.create("work").unwrap();
        let files = store.files(&first.id).unwrap();
        let mut stale = first.clone();
        stale.id = "other-conversation".into();
        save_meta(&files.dir, &stale).unwrap();
        assert_eq!(store.load(&first.id).unwrap().id, first.id);
        let failed = store.create_with("work", |pending, _| {
            std::fs::write(pending.transcript(), b"partial").unwrap();
            assert_eq!(store.list().len(), 1);
            Err(Error::invalid("copy failed"))
        });
        assert!(failed.is_err());
        assert_eq!(store.list().len(), 1);
        assert!(store.trashed().is_empty());
        assert_eq!(std::fs::read_dir(store.paths.sessions_dir()).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn image_storage_allocates_a_new_name() {
        let root = std::env::temp_dir().join(format!("barehand-image-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = SessionStore::new(Paths::rooted(&root));
        let meta = store.create(r"C:\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        assert_eq!(store_image(&files, b"a", "png").unwrap(), "0001.png");
        assert_eq!(store_image(&files, b"b", "png").unwrap(), "0002.png");
        assert_eq!(load_image(&files, "0002.png").unwrap(), b"b");
        assert!(load_image(&files, "../session.json").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_counters_are_recovered_from_journal_and_outputs() {
        let root = std::env::temp_dir().join(format!("barehand-recover-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = SessionStore::new(Paths::rooted(&root));
        let meta = store.create(r"C:\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        for (input, cached, output) in [(100u64, 20u64, 5u64), (50, 10, 3)] {
            append_journal(
                &files,
                &JournalEvent::Step {
                    model: Some("test".into()),
                    input_tokens: Some(input),
                    cached_tokens: Some(cached),
                    output_tokens: Some(output),
                },
            )
            .unwrap();
        }
        append_journal(
            &files,
            &JournalEvent::TurnEnd {
                status: "replied".into(),
                summary: String::new(),
                ts: 1.0,
            },
        )
        .unwrap();
        std::fs::write(files.outputs().join("t007_c1.txt"), "old").unwrap();
        std::fs::write(files.outputs().join("t012_c02.txt"), "newer").unwrap();
        std::fs::write(files.outputs().join("notes.txt"), "ignored").unwrap();
        let recovered = recover_run_state(&files);
        assert_eq!(recovered.model_calls, 12);
        assert_eq!(recovered.turns, 1);
        assert_eq!(recovered.input_tokens, 150);
        assert_eq!(recovered.cached_tokens, 30);
        assert_eq!(recovered.output_tokens, 8);
        let _ = std::fs::remove_dir_all(&root);
    }
}
