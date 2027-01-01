//! Session folders.
//!
//! A session is a directory under `sessions/`:
//! `session.json`, `transcript.json`, `log/journal.jsonl`, `log/outputs/`, `.state/` and `images/`.
//! `session.json` is the index a menubar scan reads; the transcript is the model's editable
//! context; the journal is the append-only record the human interface shows.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::models::ApiStyle;
use crate::paths::{Paths, PendingReplace, atomic_write, entries, is_safe_component, read_utf8_no_bom, rename_dir};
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

/// Missing or ambiguous legacy titles are treated as manual, never overwritten.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TitleSource {
    #[default]
    Manual,
    Fallback,
    Generated,
}

impl<'de> Deserialize<'de> for TitleSource {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Ok(match Value::deserialize(deserializer)? {
            Value::Bool(true) => Self::Fallback,
            Value::String(s) if s == "fallback" => Self::Fallback,
            Value::String(s) if s == "generated" => Self::Generated,
            _ => Self::Manual,
        })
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
    #[serde(alias = "title_auto")]
    pub title_source: TitleSource,
    /// Working directory for the shell tool.
    pub cwd: String,
    /// Optional project label.
    pub project: Option<String>,
    /// Creation time, RFC 3339 UTC.
    #[serde(default)]
    pub created: String,
    /// Last activity, Unix seconds.
    #[serde(default)]
    pub updated: f64,
    /// Last accepted user input, independent of completion, title and badge changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<f64>,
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
            title_source: TitleSource::Manual,
            cwd: String::new(),
            project: None,
            created: now_rfc3339(),
            updated: now,
            asked: None,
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
    /// Legacy conversations use their saved activity until the next user message.
    pub fn asked_at(&self) -> f64 {
        self.asked.unwrap_or(self.updated)
    }

    /// Set only the model selection. Caller metadata may predate a rename, project
    /// detach, pin or another turn; those columns are owned by different edits.
    pub fn select_target(&mut self, source: &Self) -> bool {
        if self.provider == source.provider
            && self.model == source.model
            && self.effort == source.effort
            && self.connection == source.connection
        {
            return false;
        }
        self.provider.clone_from(&source.provider);
        self.model.clone_from(&source.model);
        self.effort.clone_from(&source.effort);
        self.connection.clone_from(&source.connection);
        true
    }

    /// Changing the level alone must leave a concurrently captured connection intact.
    pub fn set_effort(&mut self, effort: &Option<String>) -> bool {
        if self.effort == *effort {
            return false;
        }
        self.effort.clone_from(effort);
        true
    }

    pub fn rename(&mut self, title: &str, now: f64) -> bool {
        if self.title_source == TitleSource::Manual && self.title == title {
            return false;
        }
        title.clone_into(&mut self.title);
        self.title_source = TitleSource::Manual;
        if self.updated < now {
            self.touch(now);
        }
        true
    }

    /// Preserve the legacy fallback before recording non-message activity.
    pub fn touch(&mut self, now: f64) {
        self.asked.get_or_insert(self.updated);
        self.updated = now;
    }

    /// The on-disk listing and incremental menubar updates must agree even on tied timestamps.
    pub fn list_order(&self, other: &Self) -> std::cmp::Ordering {
        other
            .pinned
            .cmp(&self.pinned)
            .then_with(|| other.asked_at().total_cmp(&self.asked_at()))
            .then_with(|| self.id.cmp(&other.id))
    }

    /// `provider/model` for this session, when both are known.
    pub fn model_ref(&self) -> Option<crate::models::ModelRef> {
        Some(crate::models::ModelRef {
            provider: self.provider.clone()?,
            model: self.model.clone()?,
        })
    }
}

/// Why the clock wait ended, independent of the model-facing result text.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepEnd {
    Elapsed,
    NewInput,
    Cancelled,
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
        /// Provider summary part count. Older journals kept only the flattened text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phases: Option<usize>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sleep_end: Option<SleepEnd>,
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
        /// Validated stream coverage. Legacy `decode_s` could be just buffer drain time;
        /// keep the output count but use the same fallback as an untimed live call.
        #[serde(default, rename = "stream_decode_s")]
        decode_s: f64,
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

    /// Shared pre-message prefixes displaced by non-append context changes.
    pub fn rewind_contexts(&self) -> PathBuf {
        self.state().join("rewind.jsonl")
    }

    /// Last API-accepted transcript. Unlike the live transcript this is never edited in place.
    pub fn accepted_transcript(&self) -> PathBuf {
        self.state().join("transcript.accepted.json")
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

    /// Persist a complete metadata snapshot.
    pub fn save_meta(&self, meta: &SessionMeta) -> Result<()> {
        save_meta(&self.paths.session_dir(&meta.id)?, meta)
    }

    /// Apply a field edit to the latest metadata. Another in-process writer can
    /// publish while the temp file is being flushed; in that case retry the edit,
    /// not the obsolete snapshot. The callback must tolerate being run again.
    pub fn update_meta(&self, id: &str, edit: impl Fn(&mut SessionMeta) -> bool) -> Result<bool> {
        self.apply_edit(id, edit).map(|(_, changed)| changed)
    }

    /// Return the resulting row even when the requested state was already on disk.
    pub fn edit_meta(&self, id: &str, edit: impl Fn(&mut SessionMeta) -> bool) -> Result<SessionMeta> {
        self.apply_edit(id, edit).map(|(meta, _)| meta)
    }

    fn apply_edit(&self, id: &str, edit: impl Fn(&mut SessionMeta) -> bool) -> Result<(SessionMeta, bool)> {
        let files = self.files(id)?;
        let path = files.meta();
        for _ in 0..8 {
            let revision = *metadata_revision(id);
            let mut meta = load_meta(&files.dir)?;
            let changed = edit(&mut meta);
            if meta.id != id {
                return Err(Error::invalid("Cannot change a conversation id."));
            }
            if !changed {
                if *metadata_revision(id) != revision {
                    continue;
                }
                return Ok((meta, false));
            }
            let write = stage_meta(&path, &meta)?;
            let mut current = metadata_revision(id);
            if *current != revision {
                continue;
            }
            write.commit().map_err(|e| Error::io(&path, e))?;
            *current = current.wrapping_add(1);
            return Ok((meta, true));
        }
        Err(Error::invalid(
            "The conversation changed repeatedly while saving. Please retry.",
        ))
    }

    /// List every session that has a readable `session.json`, newest first.
    pub fn list(&self) -> Result<Vec<SessionMeta>> {
        self.list_inner(None)
    }

    /// List readable metadata, stopping between entries when the caller is cancelled.
    pub fn list_cancellable(&self, cancel: &crate::CancelToken) -> Result<Vec<SessionMeta>> {
        self.list_inner(Some(cancel))
    }

    fn list_inner(&self, cancel: Option<&crate::CancelToken>) -> Result<Vec<SessionMeta>> {
        let mut metas = Vec::new();
        self.visit_metadata(cancel, |meta| metas.push(meta))?;
        metas.sort_unstable_by(SessionMeta::list_order);
        Ok(metas)
    }

    /// Stream readable sessions in filesystem order without materializing or
    /// sorting the entire index. Cancellation is checked between entries.
    pub fn visit_metadata(&self, cancel: Option<&crate::CancelToken>, visit: impl FnMut(SessionMeta)) -> Result<()> {
        Self::visit_folder(self.paths.sessions_dir(), cancel, visit)
    }

    pub fn visit_trash(&self, cancel: &crate::CancelToken, visit: impl FnMut(SessionMeta)) -> Result<()> {
        Self::visit_folder(self.paths.trash_dir(), Some(cancel), visit)
    }

    fn visit_folder(
        root: PathBuf,
        cancel: Option<&crate::CancelToken>,
        mut visit: impl FnMut(SessionMeta),
    ) -> Result<()> {
        if cancel.is_some_and(crate::CancelToken::is_cancelled) {
            return Ok(());
        }
        for entry in entries(&root).map_err(|e| Error::io(&root, e))? {
            if cancel.is_some_and(crate::CancelToken::is_cancelled) {
                break;
            }
            let entry = entry.map_err(|e| Error::io(&root, e))?;
            let file_name = entry.file_name();
            let Some(id) = file_name.to_str() else {
                continue;
            };
            if !is_safe_component(id) || !entry.file_type().map_err(|e| Error::io(entry.path(), e))?.is_dir() {
                continue;
            }
            match read_metadata(&entry.path(), id) {
                Ok(meta) => visit(meta),
                Err(Error::Io { path, source }) if source.kind() != std::io::ErrorKind::NotFound => {
                    return Err(Error::io(path, source));
                }
                // A concurrent move or one malformed record must not hide the other sessions.
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// Create an empty interactive session in `cwd`.
    pub fn create(&self, cwd: &str) -> Result<SessionMeta> {
        self.create_interactive(cwd, |_| Ok(()))
    }

    /// Allocate interactive metadata with a fresh id and no filesystem I/O.
    pub fn new_interactive_meta(&self, cwd: &str) -> SessionMeta {
        SessionMeta {
            id: Self::new_id(),
            cwd: cwd.to_owned(),
            ..SessionMeta::default()
        }
    }

    /// Stage an interactive session under a private `.pending` folder with caller-supplied metadata.
    ///
    /// The empty transcript and journal are created before `configure` runs with the pending
    /// [`SessionFiles`]. Metadata is written last. Nothing is published until
    /// [`StagedSession::publish`]; dropping the stage cleans up only that exclusive pending folder.
    pub fn stage_interactive(
        &self,
        meta: &SessionMeta,
        configure: impl FnOnce(&SessionFiles) -> Result<()>,
    ) -> Result<StagedSession> {
        let staged = StagedSession::reserve(&self.paths, &meta.id)?;
        init_interactive(&staged.files)?;
        configure(&staged.files)?;
        save_meta(&staged.files.dir, meta)?;
        Ok(staged)
    }

    /// Set the title, model and working directory before the first metadata save and publication.
    pub fn create_interactive(
        &self,
        cwd: &str,
        configure: impl FnOnce(&mut SessionMeta) -> Result<()>,
    ) -> Result<SessionMeta> {
        self.create_with(cwd, |files, meta| {
            init_interactive(files)?;
            configure(meta)
        })
    }

    /// Prepare files in a private sibling directory. A successful rename is
    /// the only point at which the session can appear in the menu. No
    /// empty transcript rewrite or recoverable-trash entry for failed copies.
    pub fn create_with(
        &self,
        cwd: &str,
        populate: impl FnOnce(&SessionFiles, &mut SessionMeta) -> Result<()>,
    ) -> Result<SessionMeta> {
        let mut meta = self.new_interactive_meta(cwd);
        let staged = StagedSession::reserve(&self.paths, &meta.id)?;
        populate(&staged.files, &mut meta)?;
        if self.paths.session_dir(&meta.id)? != staged.destination {
            return Err(Error::invalid("The new session id changed during creation."));
        }
        save_meta(&staged.files.dir, &meta)?;
        staged.publish()?;
        Ok(meta)
    }

    /// Move a session to the recoverable trash.
    pub fn trash(&self, id: &str) -> Result<()> {
        let from = self.paths.session_dir(id)?;
        let trash = self.paths.trash_dir();
        std::fs::create_dir_all(&trash).map_err(|e| Error::io(&trash, e))?;
        let to = trash.join(id);
        // In particular a repeated Delete must not erase the only remaining
        // copy and then fail because the original is already gone.
        if to.try_exists().map_err(|e| Error::io(&to, e))? {
            return Err(Error::invalid("A conversation with this id is already in the trash."));
        }
        rename_dir(&from, &to)
    }

    /// Restore an indexable conversation. Validate before the move so an unreadable entry
    /// remains available for recovery or permanent deletion rather than disappearing.
    pub fn restore(&self, id: &str) -> Result<SessionMeta> {
        let to = self.paths.session_dir(id)?;
        let from = self.paths.trash_dir().join(id);
        let meta = read_metadata(&from, id)?;
        if to.try_exists().map_err(|e| Error::io(&to, e))? {
            return Err(Error::invalid("A conversation with this id already exists."));
        }
        let sessions = self.paths.sessions_dir();
        std::fs::create_dir_all(&sessions).map_err(|e| Error::io(&sessions, e))?;
        rename_dir(&from, &to)?;
        Ok(meta)
    }

    /// A unique, filesystem-safe session id. Time plus pid plus nanoseconds is enough to make
    /// collisions implausible without a random-number dependency.
    fn new_id() -> String {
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

/// An unpublished session directory owned exclusively by this handle. Dropping it removes only
/// that `.pending` directory; [`Self::publish`] renames it into place and disarms the cleanup.
pub struct StagedSession {
    files: SessionFiles,
    destination: PathBuf,
    published: bool,
}

fn init_interactive(files: &SessionFiles) -> Result<()> {
    transcript::save(&files.transcript(), &transcript::TranscriptDocument::new(Vec::new()))?;
    let path = files.journal();
    crate::paths::create_append_log(&path).map_err(|e| Error::io(path, e))?;
    Ok(())
}

impl StagedSession {
    fn reserve(paths: &Paths, id: &str) -> Result<Self> {
        let destination = paths.session_dir(id)?;
        let parent = destination.parent().expect("session has a parent");
        std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        for _ in 0..16 {
            let dir = crate::paths::temp_sibling(&destination).with_extension("pending");
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    let stage = Self {
                        files: SessionFiles::new(dir),
                        destination,
                        published: false,
                    };
                    for child in [stage.files.state(), stage.files.outputs(), stage.files.images()] {
                        std::fs::create_dir_all(&child).map_err(|e| Error::io(child, e))?;
                    }
                    return Ok(stage);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(Error::io(&dir, error)),
            }
        }
        Err(Error::invalid("Could not allocate a session folder."))
    }

    /// Publish by a single atomic rename of the pending folder to its session directory.
    pub fn publish(mut self) -> Result<()> {
        rename_dir(&self.files.dir, &self.destination)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for StagedSession {
    fn drop(&mut self) {
        if !self.published {
            let _ = std::fs::remove_dir_all(&self.files.dir);
        }
    }
}

/// Load session metadata from a folder.
pub fn load_meta(dir: &Path) -> Result<SessionMeta> {
    // The directory is authoritative. A restored or renamed folder must
    // not point a later save, branch or delete at another conversation.
    let id = dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|id| is_safe_component(id))
        .ok_or_else(|| Error::invalid("Invalid session folder name."))?;
    read_metadata(dir, id)
}

fn read_metadata(dir: &Path, id: &str) -> Result<SessionMeta> {
    let path = dir.join("session.json");
    let text = read_utf8_no_bom(&path)?;
    let mut meta: SessionMeta = serde_json::from_str(&text).map_err(|e| Error::json(&path, e))?;
    if meta.id != id {
        id.clone_into(&mut meta.id);
    }
    if meta.title.trim().is_empty() {
        meta.title = "New conversation".into();
    }
    // Older metadata without `updated` or `created` must not borrow wall-clock `now` on every
    // scan (which would float it to the top of the menu and drift between loads).
    if (meta.updated <= 0.0 || meta.created.trim().is_empty())
        && let Ok(modified) = std::fs::metadata(&path).and_then(|m| m.modified())
        && let Ok(age) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        let secs = age.as_secs_f64();
        if meta.updated <= 0.0 {
            meta.updated = secs;
        }
        if meta.created.trim().is_empty() {
            meta.created = crate::time::rfc3339(age.as_secs());
        }
    }
    Ok(meta)
}

// Stripe by id, retaining no session names. Only the final rename is serialized;
// never hold a lock during a read, a flush, or a user-supplied callback.
fn metadata_revision(id: &str) -> std::sync::MutexGuard<'static, u64> {
    use std::sync::Mutex;
    static REVISIONS: [Mutex<u64>; 64] = [const { Mutex::new(0) }; 64];
    let bucket = id.bytes().fold(0usize, |hash, byte| {
        hash.wrapping_mul(31)
            .wrapping_add(usize::from(byte.to_ascii_lowercase()))
    });
    REVISIONS[bucket % REVISIONS.len()]
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn stage_meta<'a>(path: &'a Path, meta: &SessionMeta) -> Result<PendingReplace<'a>> {
    let mut bytes = serde_json::to_vec_pretty(meta).map_err(|e| Error::json(path, e))?;
    bytes.push(b'\n');
    PendingReplace::stage(path, &bytes).map_err(|e| Error::io(path, e))
}

/// Save session metadata atomically.
pub fn save_meta(dir: &Path, meta: &SessionMeta) -> Result<()> {
    let path = dir.join("session.json");
    let write = stage_meta(&path, meta)?;
    let mut revision = metadata_revision(dir.file_name().and_then(|name| name.to_str()).unwrap_or_default());
    write.commit().map_err(|e| Error::io(&path, e))?;
    *revision = revision.wrapping_add(1);
    Ok(())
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
    MediaFolder::images(files).store(bytes, extension)
}

/// Per-batch media names. A directory scan is shared by all files of one format; exclusive
/// creation, not a process-wide counter, arbitrates concurrent writers.
pub struct MediaFolder {
    dir: PathBuf,
    cursor: Option<(String, u64)>,
}

impl MediaFolder {
    /// Image destination for one existing session.
    pub fn images(files: &SessionFiles) -> Self {
        Self {
            dir: files.images(),
            cursor: None,
        }
    }

    /// Audio destination for one existing session.
    pub fn audio(files: &SessionFiles) -> Self {
        Self {
            dir: files.audio(),
            cursor: None,
        }
    }

    /// Store a file without overwriting existing media or recreating a trashed session.
    pub fn store(&mut self, bytes: &[u8], extension: &str) -> Result<String> {
        let dir = &self.dir;
        let extension = extension.trim_start_matches('.');
        if self
            .cursor
            .as_ref()
            .is_none_or(|(previous, _)| !extension.eq_ignore_ascii_case(previous))
        {
            self.cursor = Some((extension.to_ascii_lowercase(), next_media_index(dir, extension)?));
        }
        let (extension, next) = self.cursor.as_mut().expect("cursor initialized above");
        loop {
            let name = format!("{next:04}.{extension}");
            let path = dir.join(&name);
            match std::fs::File::create_new(&path) {
                Ok(mut file) => {
                    use std::io::Write;
                    if let Err(error) = file.write_all(bytes) {
                        drop(file);
                        let _ = std::fs::remove_file(&path);
                        return Err(Error::io(path, error));
                    }
                    *next = next.saturating_add(1);
                    return Ok(name);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    *next = next
                        .checked_add(1)
                        .ok_or_else(|| Error::invalid("media name space exhausted"))?;
                }
                Err(error) => return Err(Error::io(&path, error)),
            }
        }
    }
}

fn next_media_index(dir: &Path, extension: &str) -> Result<u64> {
    if extension.is_empty() || !extension.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(Error::invalid(format!("invalid media extension {extension:?}")));
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Only create the leaf. Another writer may have won the race.
            match std::fs::create_dir(dir) {
                Ok(()) => return Ok(1),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(1),
                Err(error) => return Err(Error::io(dir, error)),
            }
        }
        Err(error) => return Err(Error::io(dir, error)),
    };
    let mut next = 1u64;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if let Some(name) = file_name.to_str()
            && let Some(index) = media_index(name, extension)
        {
            next = next.max(index.saturating_add(1));
        }
    }
    Ok(next)
}

fn media_index(name: &str, extension: &str) -> Option<u64> {
    let (stem, ext) = name.split_once('.')?;
    if !ext.eq_ignore_ascii_case(extension) || stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

/// Load an image file name from a session, refusing traversal.
pub fn load_image(files: &SessionFiles, name: &str) -> Result<Vec<u8>> {
    if !is_safe_component(name) {
        return Err(Error::invalid(format!("invalid image name {name:?}")));
    }
    let path = files.images().join(name);
    std::fs::read(&path).map_err(|e| Error::io(&path, e))
}

/// Turn the first user message into a menubar title.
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
    /// Only sessions that started with a developer prefix keep using it on resume or branch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub responses_developer_prefix: bool,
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
    /// (Journal timestamp, transcript cut) since the last non-append edit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rewind: Vec<(f64, usize)>,
    /// Identifies a still-provisional edit left by a stopped turn. An earlier
    /// accepted baseline is not evidence that this edit was made between turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisional: Option<[u8; 32]>,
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
    // A flat projection lets serde skip unknown values, including large tool arguments,
    // without buffering all the fields as an internally tagged enum would.
    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Kind {
        Step,
        TurnEnd,
        #[serde(other)]
        Other,
    }
    #[derive(Deserialize)]
    struct MeterRecord {
        kind: Kind,
        input_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        output_tokens: Option<u64>,
        ts: Option<f64>,
    }

    let mut recovered = RecoveredRunState::default();
    if let Ok(file) = crate::paths::open_reader(&files.journal()) {
        let _ = crate::journal::scan(&file, &mut Vec::new(), |record: MeterRecord| {
            match record.kind {
                Kind::Step => {
                    recovered.model_calls = recovered.model_calls.saturating_add(1);
                    recovered.input_tokens = recovered
                        .input_tokens
                        .saturating_add(record.input_tokens.unwrap_or_default());
                    recovered.cached_tokens = recovered
                        .cached_tokens
                        .saturating_add(record.cached_tokens.unwrap_or_default());
                    recovered.output_tokens = recovered
                        .output_tokens
                        .saturating_add(record.output_tokens.unwrap_or_default());
                }
                Kind::TurnEnd if record.ts.is_some() => recovered.turns = recovered.turns.saturating_add(1),
                _ => {}
            }
            true
        });
    }
    if let Ok(entries) = std::fs::read_dir(files.outputs()) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let file_name = entry.file_name();
            if let Some(name) = file_name.to_str()
                && let Some(index) = output_model_call(name)
            {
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

/// Use only the immutable accepted copy as a link source. On volumes without hard
/// links, publish the same bytes rather than re-reading the editable transcript.
pub fn checkpoint_accepted(files: &SessionFiles, bytes: &[u8]) -> Result<()> {
    let to = files.last_good_transcript();
    match PendingReplace::link(&to, &files.accepted_transcript()) {
        Ok(link) => link.commit(),
        Err(_) => atomic_write(&to, bytes),
    }
    .map_err(|e| Error::io(&to, e))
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
        checkpoint_accepted(&files, saved).unwrap();
        assert_eq!(std::fs::read(files.last_good_transcript()).unwrap(), saved);
        assert_eq!(
            std::fs::read(files.transcript()).unwrap(),
            b"malformed edit in progress"
        );
        // A failed replacement must leave neither half a checkpoint nor an abandoned temp file.
        std::fs::remove_file(files.last_good_transcript()).unwrap();
        std::fs::create_dir(files.last_good_transcript()).unwrap();
        assert!(checkpoint_accepted(&files, b"new").is_err());
        assert_eq!(std::fs::read_dir(files.state()).unwrap().count(), 1);
        std::fs::remove_dir_all(files.last_good_transcript()).unwrap();
        let accepted = files.accepted_transcript();
        let bytes = b"{\"items\":[]}\n";
        atomic_write(&accepted, bytes).unwrap();
        checkpoint_accepted(&files, bytes).unwrap();
        std::fs::write(files.transcript(), b"edited in place").unwrap();
        atomic_write(&accepted, b"replaced later").unwrap();
        assert_eq!(
            std::fs::read(files.last_good_transcript()).unwrap(),
            b"{\"items\":[]}\n"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn session_connections_round_trip_and_stay_optional() {
        let mut snapshot = SessionConnection {
            id: "local-work".into(),
            service: "custom".into(),
            label: "Local work".into(),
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
        assert!(snapshot.matches("local-work", "custom"));
        assert!(!snapshot.matches("local-work", "openai"));
        assert!(!snapshot.matches("custom", "custom"));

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
        assert_eq!(loaded.title_source, TitleSource::Manual);
        for (flag, source) in [(true, TitleSource::Fallback), (false, TitleSource::Manual)] {
            let legacy: SessionMeta = serde_json::from_value(serde_json::json!({"title_auto":flag})).unwrap();
            assert_eq!(legacy.title_source, source);
        }

        let new = root.join("new");
        std::fs::create_dir_all(&new).unwrap();
        let mut meta = SessionMeta {
            id: "new".into(),
            title: "Derived".into(),
            title_source: TitleSource::Fallback,
            ..SessionMeta::default()
        };
        save_meta(&new, &meta).unwrap();
        meta = load_meta(&new).unwrap();
        assert_eq!(meta.title_source, TitleSource::Fallback);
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
        assert!(
            !raw.contains("suggestions"),
            "retired flag must not be written back: {raw}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_session_round_trips_through_its_folder() {
        let root = std::env::temp_dir().join(format!("barehand-session-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = SessionStore::new(Paths::rooted(&root));
        let meta = store.create(r"C:\work").unwrap();
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, meta.id);
        let cancel = crate::CancelToken::new();
        assert_eq!(store.list_cancellable(&cancel).unwrap(), listed);
        cancel.cancel();
        assert!(store.list_cancellable(&cancel).unwrap().is_empty());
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
        assert!(store.list().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(store.paths().trash_dir()).unwrap().count(), 1);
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
            assert_eq!(store.list().unwrap().len(), 1);
            Err(Error::invalid("copy failed"))
        });
        assert!(failed.is_err());
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(entries(&store.paths().trash_dir()).unwrap().next().is_none());
        assert_eq!(std::fs::read_dir(store.paths.sessions_dir()).unwrap().count(), 1);

        let interactive_failed = store.stage_interactive(&store.new_interactive_meta("work"), |pending| {
            assert!(pending.dir.to_string_lossy().contains(".pending"));
            store_image(pending, b"first-turn image", "png")?;
            Err(Error::invalid("send failed before publish"))
        });
        assert!(interactive_failed.is_err());
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(std::fs::read_dir(store.paths.sessions_dir()).unwrap().count(), 1);

        let mut gui_meta = store.new_interactive_meta("work");
        gui_meta.title = "With media".into();
        let staged = store
            .stage_interactive(&gui_meta, |pending| {
                assert!(pending.dir.to_string_lossy().contains(".pending"));
                assert!(!store.paths().session_dir(&gui_meta.id)?.exists());
                assert!(!pending.dir.join("session.json").exists());
                store_image(pending, b"kept", "png")?;
                Ok(())
            })
            .unwrap();
        assert!(staged.files.meta().is_file());
        let pending_dir = staged.files.dir.clone();
        staged.publish().unwrap();
        assert!(!pending_dir.exists());
        let published = store.files(&gui_meta.id).unwrap();
        assert_eq!(load_image(&published, "0001.png").unwrap(), b"kept");
        assert_eq!(store.load(&gui_meta.id).unwrap().title, "With media");
        assert_eq!(store.list().unwrap().len(), 2);
        assert_eq!(std::fs::read_dir(store.paths.sessions_dir()).unwrap().count(), 2);

        // A drop without publish removes only its own pending folder; an existing target is never replaced.
        let duplicate = store.stage_interactive(&gui_meta, |_| Ok(()));
        assert!(duplicate.is_ok());
        assert!(duplicate.unwrap().publish().is_err());
        assert_eq!(store.list().unwrap().len(), 2);
        let unstaged = store
            .stage_interactive(&store.new_interactive_meta("work"), |_| Ok(()))
            .unwrap();
        let unstaged_dir = unstaged.files.dir.clone();
        drop(unstaged);
        assert!(!unstaged_dir.exists());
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
                    decode_s: 0.0,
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

    fn temp_root(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("barehand-{tag}-{}-{nonce}", std::process::id()))
    }

    #[test]
    fn media_storage_starts_after_existing_names_and_rejects_bad_extensions_early() {
        let root = temp_root("media-names");
        let files = SessionFiles::new(&root);
        assert!(store_image(&files, b"x", "../png").is_err());
        assert!(store_image(&files, b"x", "").is_err());
        assert!(!files.images().exists(), "invalid extensions create no folder");

        std::fs::create_dir_all(files.images()).unwrap();
        std::fs::write(files.images().join("0007.png"), b"old").unwrap();
        std::fs::write(files.images().join("0099.jpg"), b"other ext").unwrap();
        assert_eq!(store_image(&files, b"new", ".PNG").unwrap(), "0008.png");
        assert_eq!(store_image(&files, b"next", "png").unwrap(), "0009.png");
        let mut batch = MediaFolder::images(&files);
        assert_eq!(batch.store(b"a", "png").unwrap(), "0010.png");
        assert_eq!(store_image(&files, b"other", "png").unwrap(), "0011.png");
        assert_eq!(batch.store(b"b", ".PNG").unwrap(), "0012.png");
        assert_eq!(batch.store(b"c", "JPG").unwrap(), "0100.jpg");
        assert_eq!(load_image(&files, "0011.png").unwrap(), b"other");
        assert_eq!(load_image(&files, "0007.png").unwrap(), b"old");
        assert_eq!(MediaFolder::audio(&files).store(b"a", "WAV").unwrap(), "0001.wav");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn model_changes_never_revive_an_old_title_project_or_archive_flag() {
        let root = temp_root("model-fields");
        let store = SessionStore::new(Paths::rooted(&root));
        let mut view = store.create("work").unwrap();
        let id = view.id.clone();
        view.model = Some("chosen".into());
        view.effort = Some("high".into());
        store
            .update_meta(&id, |meta| {
                meta.archived = true;
                meta.project = Some("different".into());
                meta.rename("manual", 12.0)
            })
            .unwrap();
        let committed = store.edit_meta(&id, |meta| meta.select_target(&view)).unwrap();
        assert!(committed.archived && committed.title_source == TitleSource::Manual);
        assert_eq!(committed.title, "manual");
        assert_eq!(committed.project.as_deref(), Some("different"));
        assert_eq!(committed.model, view.model);
        assert_eq!(committed.effort, view.effort);
        assert_eq!(store.load(&id).unwrap(), committed);
        assert!(!store.update_meta(&id, |meta| meta.select_target(&view)).unwrap());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_field_edit_retries_after_a_concurrent_title_write_without_losing_the_title() {
        let root = temp_root("metadata-retry");
        let store = SessionStore::new(Paths::rooted(&root));
        let initial = store
            .create_interactive("work", |meta| {
                meta.project = Some("old".into());
                Ok(())
            })
            .unwrap();
        let once = std::sync::Once::new();
        let changed = store
            .update_meta(&initial.id, |meta| {
                once.call_once(|| {
                    let mut renamed = initial.clone();
                    renamed.title = "renamed while detaching".into();
                    renamed.pinned = true;
                    store.save_meta(&renamed).unwrap();
                });
                meta.project.take().is_some()
            })
            .unwrap();
        assert!(changed);
        let final_meta = store.load(&initial.id).unwrap();
        assert_eq!(final_meta.title, "renamed while detaching");
        assert!(final_meta.pinned && final_meta.project.is_none());
        assert!(
            !store
                .update_meta(&initial.id, |meta| meta.project.take().is_some())
                .unwrap()
        );
        assert!(
            store
                .update_meta(&initial.id, |meta| {
                    meta.id.clear();
                    true
                })
                .is_err()
        );
        assert_eq!(store.load(&initial.id).unwrap(), final_meta);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_missing_catalogue_is_empty_but_an_inaccessible_one_is_an_error() {
        let root = temp_root("catalogue");
        let store = SessionStore::new(Paths::rooted(&root));
        assert!(store.list().unwrap().is_empty());
        std::fs::create_dir_all(&root).unwrap();
        let parent = store.paths().sessions_dir();
        std::fs::write(&parent, "blocked").unwrap();
        assert!(matches!(store.list(), Err(Error::Io {path, ..}) if path == parent));
        std::fs::remove_file(&parent).unwrap();
        std::fs::write(root.join("logs"), "unrelated").unwrap();
        let meta = store.create("C:/work").unwrap();
        assert_eq!(store.list().unwrap(), [meta]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn short_lived_readers_do_not_break_saves_trash_or_restore() {
        use std::os::windows::fs::OpenOptionsExt;
        fn release_soon(reader: std::fs::File) -> std::thread::JoinHandle<()> {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(30));
                drop(reader);
            })
        }
        let root = temp_root("busy-session");
        let store = SessionStore::new(Paths::rooted(&root));
        let id = store.create("C:/work").unwrap().id;
        let files = store.files(&id).unwrap();
        let path = files.transcript();
        atomic_write(&path, b"initial").unwrap();
        let reader = release_soon(
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&path)
                .unwrap(),
        );
        atomic_write(&path, b"complete").unwrap();
        reader.join().unwrap();
        let reader = release_soon(std::fs::File::open(&path).unwrap());
        store.trash(&id).unwrap();
        reader.join().unwrap();
        let reader = release_soon(std::fs::File::open(root.join("trash").join(&id).join("session.json")).unwrap());
        assert_eq!(store.restore(&id).unwrap().id, id);
        reader.join().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"complete");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn restore_keeps_unreadable_or_conflicting_entries_in_trash() {
        let root = temp_root("restore-checked");
        let store = SessionStore::new(Paths::rooted(&root));
        let id = store.create("work").unwrap().id;
        store.trash(&id).unwrap();
        let original = store.paths().sessions_dir().join(&id);
        let entry = root.join("trash").join(&id).join("session.json");
        std::fs::create_dir(&original).unwrap();
        assert!(store.restore(&id).is_err());
        std::fs::remove_dir(&original).unwrap();
        let bytes = std::fs::read(&entry).unwrap();
        std::fs::write(&entry, b"{").unwrap();
        assert!(store.restore(&id).is_err());
        assert!(!original.exists() && entry.exists());
        std::fs::write(&entry, bytes).unwrap();
        std::fs::remove_dir(store.paths().sessions_dir()).unwrap();
        assert_eq!(store.restore(&id).unwrap().id, id);
        assert_eq!(store.load(&id).unwrap().id, id);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn late_metadata_saves_cannot_resurrect_a_trashed_session() {
        let root = temp_root("save-meta-no-resurrect");
        let store = SessionStore::new(Paths::rooted(&root));
        let meta = store.create("work").unwrap();
        let files = store.files(&meta.id).unwrap();
        store.trash(&meta.id).unwrap();
        assert!(store.save_meta(&meta).is_err());
        assert!(store_image(&files, b"late", "png").is_err());
        assert!(MediaFolder::audio(&files).store(b"late", "wav").is_err());
        assert!(!store.paths().sessions_dir().join(&meta.id).exists());
        assert!(store.list().unwrap().is_empty());
        assert!(store.paths().trash_dir().join(&meta.id).is_dir());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn legacy_metadata_without_updated_uses_file_mtime_stably() {
        let root = temp_root("legacy-updated");
        let dir = root.join("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("session.json"), br#"{"id":"legacy","title":"Old"}"#).unwrap();
        let first = load_meta(&dir).unwrap();
        let second = load_meta(&dir).unwrap();
        assert!(first.updated > 0.0);
        assert_eq!(first.updated, second.updated);
        assert_eq!(first.created, second.created);
        assert!(!first.created.is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_locked_checkpoint_keeps_the_previous_backup_and_discards_the_temporary_link() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = temp_root("locked-checkpoint");

        let files = SessionFiles::new(&root);
        let backup = files.last_good_transcript();
        atomic_write(&backup, b"first good").unwrap();
        atomic_write(&files.accepted_transcript(), b"second").unwrap();
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&backup)
            .unwrap();
        assert!(checkpoint_accepted(&files, b"second").is_err());
        assert_eq!(std::fs::read(backup).unwrap(), b"first good");
        assert_eq!(std::fs::read_dir(files.state()).unwrap().count(), 2);
        drop(reader);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recover_run_state_reads_batches_and_skips_heavy_and_malformed_records() {
        let root = temp_root("recover-batches");
        let files = SessionFiles::new(&root);
        std::fs::create_dir_all(files.outputs()).unwrap();
        let batch = serde_json::json!([
            {"kind":"assistant","text":"long reply ".repeat(200),"ts":1.0},
            {"kind":"tool_call","id":"c1","tool":"shell","args":{"command":"echo hi"},"ts":1.5},
            {"kind":"step","input_tokens":40,"cached_tokens":7,"output_tokens":6,"model":"m"},
            {"kind":"turn_end","status":"replied","summary":"done","ts":2.0}
        ]);
        let mut journal = Vec::new();
        journal.extend_from_slice(serde_json::to_string(&batch).unwrap().as_bytes());
        journal.push(b'\n');
        journal.extend_from_slice(b"not json\n\xff\xfe\n{\"kind\":\"future_event\",\"data\":1}\n");
        journal.extend_from_slice(b"{\"kind\":\"step\",\"input_tokens\":9,\"output_tokens\":2}\n");
        journal.extend_from_slice(b"[{\"kind\":\"step\",\"input_tokens\":999,\"output_tokens\":1},{\"kind\":\"broken");
        std::fs::write(files.journal(), journal).unwrap();
        // A directory that looks like an output file must not inflate model calls.
        std::fs::create_dir(files.outputs().join("t050_c01.txt")).unwrap();
        std::fs::write(files.outputs().join("t010_c01.txt"), "x").unwrap();

        let recovered = recover_run_state(&files);
        assert_eq!(recovered.model_calls, 10);
        assert_eq!(recovered.turns, 1);
        assert_eq!(recovered.input_tokens, 49);
        assert_eq!(recovered.cached_tokens, 7);
        assert_eq!(recovered.output_tokens, 8);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
