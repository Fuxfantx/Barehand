//! The Git tab of the workbench.
//!
//! Git through the installed `git` binary: repository and branch summary, status and diffs,
//! staging, commit, recent history, branch switching, fetch/pull/push, stash/pop, discard,
//! commit-and-push, remote add/remove and worktrees. Reads run on the workbench's background
//! worker. An explicit write owns the panel state on a separate thread through completion;
//! a long fetch never holds the UI thread or queues unrelated file reads behind a network wait.

use barehand_platform::capture::{Capture, wait_bounded};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

use barehand_core::config::Language;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::motion;
use barehand_ui::theme::{self, Palette};
use barehand_ui::widgets::{self, ButtonKind, fold_body, small_button, wash};
use egui::{Color32, CursorIcon, FontId, Id, Pos2, Rect, Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2};

use super::{
    changes_diff::{RowCache, empty_panel, visible_rows},
    dropdown::{self, menu_item, menu_separator},
    review,
    review::text_row,
    selectable, workbench_header,
};
use crate::gui::background;
use crate::gui::i18n::t;

const MAX_LOG: usize = 30;
const MAX_PATCH_CHARS: usize = 400_000;
const MAX_UNTRACKED_BYTES: u64 = 1_000_000;
const GIT_LINK_ERROR: &str = "Git does not traverse symbolic links.";
/// How long any one `git` or `gh` run may take. Remote operations are reached only from an
/// explicit button; a read that stalls is reported instead of hanging the caller.
const BUDGET: Duration = Duration::from_secs(30);
/// Read-back ceiling for one run's stdout: above the 400 000 characters a patch view keeps.
const MAX_CAPTURE_BYTES: u64 = 16 * 1024 * 1024;
/// A failure message a person reads needs no more than this.
const MAX_DIAGNOSTIC_BYTES: u64 = 4 * 1024 * 1024;
const GIT_HEADER_LEFT_INSET: f32 = workbench_header::LEFT_INSET;
const FIELD_HEIGHT: f32 = 30.0;
const FIELD_RADIUS: f32 = 10.0;
const FIELD_INSET: i8 = 11;
const FORM_GAP: f32 = 6.0;
/// Create the child without a console window (`CREATE_NO_WINDOW`). The GUI subsystem has none.
#[cfg(windows)]
const NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug)]
enum GitView {
    #[default]
    Changes,
    History,
    Branches,
    Worktrees,
}

#[derive(Default)]
pub(crate) struct GitState {
    context: String,
    pub(crate) needs_refresh: bool,
    branch_changed: bool,
    root: Option<PathBuf>,
    branch: String,
    upstream: String,
    push_target: PushTarget,
    ahead: u32,
    behind: u32,
    files: Vec<GitFile>,
    /// The commit footer depends on the entire published list, not just its visible rows.
    file_summary: Option<FileSummary>,
    chosen: HashSet<String>,
    selected: Option<Selected>,
    diff: Option<DiffView>,
    /// Last painted selection, diff and discard path, retained so closing folds keep rendering
    /// their real body after `state` clears them (file switch, selection clear, discard).
    last_selected: Option<Selected>,
    last_diff: Option<DiffView>,
    last_discard_path: Option<String>,
    view: GitView,
    error: Option<String>,
    commits: Vec<CommitInfo>,
    /// The commit whose diff is open, by full object name, so a refresh keeps it.
    selected_commit: Option<String>,
    commit_diff: Option<DiffView>,
    branches: Vec<String>,
    remotes: Vec<String>,
    remote: String,
    default_branch: String,
    web: Option<String>,
    gh: bool,
    pr_open: bool,
    actions_menu: bool,
    notice: Option<String>,
    confirm_pr: bool,
    stashes: usize,
    worktrees: Vec<GitWorktree>,
    new_branch: String,
    new_worktree: String,
    confirm_worktree: Option<PathBuf>,
    new_remote: String,
    new_remote_url: String,
    removal: Option<Removal>,
    message: String,
    quick_message: String,
    confirm_commit: bool,
    confirm_discard: Option<String>,
    /// Where a queued repository read stores its outcome; empty while nothing is running.
    page: background::Slot<Result<GitCatalog, String>>,
    /// The folder and probe generation a queued repository read was started for, so a second ask
    /// for the same repository joins it instead of probing it twice.
    reading: Option<(PathBuf, u64)>,
    /// Where a queued patch read stores its outcome.
    patches: background::Slot<ReadPatches>,
    /// Set when the patch of the open selection is owed to the worker: a click, a refreshed file
    /// list, or a payload the closed workbench released.
    patch_wanted: bool,
    /// The Workspace overview's quick Git action. There is no repository read on the UI thread.
    quick: Option<QuickAction>,
    quick_read: Option<background::Worker<QuickAction>>,
    write: Option<background::Worker<Box<GitState>>>,
    created_worktree: Option<PathBuf>,
}

pub(crate) enum WriteResult {
    Done,
    Notice(String),
    Failed(String),
    OpenProject(PathBuf),
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct GitFile {
    index: char,
    worktree: char,
    path: String,
    from: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct Selected {
    path: String,
    side: DiffSide,
}

/// Part of the request identity: a working-tree patch, an untracked preview and a
/// conflict at the same path are not interchangeable, even after a refresh.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum DiffSide {
    Index,
    Worktree,
    Untracked,
    Conflict,
}

impl DiffSide {
    fn for_file(file: &GitFile, prefer_index: bool) -> Self {
        if conflicted(file) {
            Self::Conflict
        } else if is_untracked(file) {
            Self::Untracked
        } else if is_staged(file) && (prefer_index || !has_worktree_change(file)) {
            Self::Index
        } else {
            Self::Worktree
        }
    }

    fn discardable(self) -> bool {
        matches!(self, Self::Worktree | Self::Untracked)
    }
}

#[derive(Clone)]
struct DiffView {
    text: Arc<str>,
    cut: bool,
    layout: RowCache,
}

impl PartialEq for DiffView {
    fn eq(&self, other: &Self) -> bool {
        self.cut == other.cut && self.text == other.text
    }
}

impl Eq for DiffView {}

#[derive(Clone, PartialEq, Eq, Debug)]
struct CommitInfo {
    /// The full object name, used for `git show` and as the row's identity.
    hash: String,
    /// `git log`'s abbreviation, what the row shows.
    short: String,
    author: String,
    when: String,
    subject: String,
}

/// What the Git panel needs the app to do after a draw; the menu owns the project list.
pub(crate) enum GitOutcome {
    /// Add this worktree to the menu and start a new conversation in it.
    OpenProject(PathBuf),
}

/// What the workspace overview's one Git button offers next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuickKind {
    Commit,
    CommitPush,
    Pull,
    Push,
    CreatePr,
    ViewPr,
    Hint,
}

impl QuickKind {
    pub(crate) fn needs_message(self) -> bool {
        matches!(self, Self::Commit | Self::CommitPush)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct QuickAction {
    pub label: &'static str,
    pub kind: QuickKind,
    pub hint: Option<String>,
    pub branch: String,
    pub to: String,
    pub base: String,
    pub changes: usize,
    pub ahead: u32,
}

impl QuickAction {
    fn hint(self, label: &'static str, why: &str) -> Self {
        Self {
            label,
            kind: QuickKind::Hint,
            hint: Some(why.to_owned()),
            ..self
        }
    }
}

/// What one repository read produces. The background worker builds it and the panel publishes it;
/// no surface runs `git` itself.
#[derive(Clone, Debug, Default)]
pub(crate) struct GitCatalog {
    /// The repository's top folder, or `None` when the working folder is not inside a repository.
    pub(crate) root: Option<PathBuf>,
    error: Option<String>,
    /// The checked-out branch; empty on a detached HEAD.
    pub(crate) branch: String,
    local_branches: Vec<String>,
    commits: Vec<CommitInfo>,
    files: Vec<GitFile>,
    file_summary: Option<FileSummary>,
    upstream: String,
    push_target: PushTarget,
    ahead: u32,
    behind: u32,
    remotes: Vec<String>,
    remote: String,
    default_branch: String,
    web: Option<String>,
    gh: bool,
    stashes: usize,
    worktrees: Vec<GitWorktree>,
}

impl GitCatalog {
    /// The local branches: `for-each-ref` order, without the remote HEADs that share the list.
    pub(crate) fn branches(&self) -> Vec<String> {
        self.local_branches.clone()
    }
}

/// The patches a read brings back. Each keeps the selection it was computed for, so a selection
/// the person changed (or the catalogue retired) while the read ran is not answered.
#[derive(Default)]
struct ReadPatches {
    file: Option<(Selected, Result<DiffView, String>)>,
    commit: Option<(String, Result<DiffView, String>)>,
}

/// What the probe cache holds for one working folder.
enum Cached {
    /// A read in flight, with the number that orders it against the folder's other reads.
    Reading(u64),
    /// The answer of the read that started last, with that read's number.
    Ready(u64, Arc<GitCatalog>),
}

impl Cached {
    fn accepts(&self, seq: u64) -> bool {
        matches!(self, Cached::Reading(other) if *other == seq)
    }
}

/// Repositories already probed for a working folder, so switching between conversations in one
/// folder, or between a repository and its subfolders, does not re-run Git. One lock holds the
/// answers and the reads in flight, so an invalidation cannot land between a read's two halves.
#[derive(Default)]
struct ProbeCache {
    catalogs: HashMap<PathBuf, Cached>,
    writes: VecDeque<PathBuf>,
}

const PROBE_CAPACITY: usize = 32;
static PROBES: OnceLock<Mutex<ProbeCache>> = OnceLock::new();
static PROBE_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Orders the reads of one folder: a read that started later wins.
static READ_SEQ: AtomicU64 = AtomicU64::new(0);

fn probes() -> std::sync::MutexGuard<'static, ProbeCache> {
    PROBES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Shared repository probe for the Git tab and header chip, cached per working folder so both
/// reuse one `git` read instead of spawning separate probes. It runs on the workbench's
/// background worker, so its filesystem, index and object work never blocks a frame.
pub(crate) fn probe_shared(cwd: &Path) -> Arc<GitCatalog> {
    let seq = {
        let mut cache = probes();
        if let Some(Cached::Ready(_, catalog)) = cache.catalogs.get(cwd) {
            return Arc::clone(catalog);
        }
        // The UI may visit hundreds of working folders; retain only recent catalogues.
        if cache.catalogs.len() >= PROBE_CAPACITY
            && !cache.catalogs.contains_key(cwd)
            && let Some(oldest) = cache
                .catalogs
                .values()
                .filter_map(|entry| match entry {
                    Cached::Ready(seq, _) => Some(*seq),
                    Cached::Reading(_) => None,
                })
                .min()
        {
            cache
                .catalogs
                .retain(|_, entry| !matches!(entry, Cached::Ready(seq, _) if *seq == oldest));
        }
        let seq = READ_SEQ.fetch_add(1, Ordering::Relaxed);
        cache.catalogs.insert(cwd.to_path_buf(), Cached::Reading(seq));
        seq
    };
    let catalog = Arc::new(read_repository(cwd));
    let mut cache = probes();
    // No entry means an invalidation dropped this read while it ran: its answer describes the
    // repository before that write, so it is returned but never cached.
    if let Some(entry) = cache.catalogs.get_mut(cwd)
        && entry.accepts(seq)
    {
        *entry = Cached::Ready(seq, Arc::clone(&catalog));
    }
    catalog
}

/// The panel takes ownership of the lists, outside the shared cache lock. The header only
/// needs branch names and can borrow the catalogue without cloning patches and commit lists.
fn probe(cwd: &Path) -> GitCatalog {
    Arc::unwrap_or_clone(probe_shared(cwd))
}

/// An overview is a fresh read, not a write: never invalidate the global repository cache.
fn quick_probe(cwd: &Path, cancel: &barehand_core::CancelToken) -> QuickAction {
    let mut state = GitState {
        context: cwd.to_string_lossy().into_owned(),
        ..Default::default()
    };
    state.accept(read_repository(cwd));
    if !cancel.is_cancelled() {
        state.pr_open = state.open_pull_request();
    }
    state.quick_action()
}

fn quick_hint(label: &'static str, why: &str) -> QuickAction {
    QuickAction {
        label,
        kind: QuickKind::Hint,
        hint: Some(why.to_owned()),
        branch: String::new(),
        to: String::new(),
        base: String::new(),
        changes: 0,
        ahead: 0,
    }
}

/// Call after Git writes in a folder: every conversation in it or below it rereads its repository.
pub(crate) fn invalidate(cwd: &Path) {
    // Publish the generation only after invalidation. A reader that sees the new generation
    // must never obtain the old answer while the invalidator is still waiting for this lock.
    let mut cache = probes();
    cache
        .catalogs
        .retain(|probed, _| !probed.starts_with(cwd) && !cwd.starts_with(probed));
    // Keep the same bounded horizon as the catalogue. Older readers simply refresh.
    if cache.writes.len() == PROBE_CAPACITY {
        cache.writes.pop_front();
    }
    cache.writes.push_back(cwd.to_owned());
    PROBE_GENERATION.fetch_add(1, Ordering::Release);
}

/// Bumped by every [`invalidate`], so a view that caches a catalogue knows when to reread it.
pub(crate) fn probe_generation() -> u64 {
    PROBE_GENERATION.load(Ordering::Acquire)
}

/// Ignore writes to unrelated repositories without taking the cache lock on quiet frames.
pub(crate) fn invalidated(cwd: &Path, since: u64) -> bool {
    if since == probe_generation() {
        return false;
    }
    let cache = probes();
    let count = probe_generation().wrapping_sub(since);
    count > cache.writes.len() as u64
        || cache
            .writes
            .iter()
            .rev()
            .take(count as usize)
            .any(|path| path.starts_with(cwd) || cwd.starts_with(path))
}

fn read_repository(cwd: &Path) -> GitCatalog {
    let Ok(top) = git(cwd, &["rev-parse", "--show-toplevel"]) else {
        return absent();
    };
    let root = PathBuf::from(top.trim());
    if root.as_os_str().is_empty() {
        return absent();
    }
    repository_catalog(root)
}

fn absent() -> GitCatalog {
    GitCatalog {
        error: Some("No Git repository in this folder.".to_owned()),
        gh: gh_available(),
        ..Default::default()
    }
}

/// Only local heads can be switched or deleted. Remote HEADs describe their own
/// repository's base branch; a different remote's HEAD is not a valid fallback.
fn branches(root: &Path, remote: &str) -> (Vec<String>, String) {
    let mut local = Vec::new();
    let mut default = None;
    let prefix = format!("refs/remotes/{remote}/");
    let head = format!("{prefix}HEAD");
    let mut args = vec!["for-each-ref", "--format=%(refname)%09%(symref)", "refs/heads"];
    if !remote.is_empty() {
        args.push(&head);
    }
    for line in git(root, &args).unwrap_or_default().lines() {
        let (full, symref) = line.split_once('\t').unwrap_or((line, ""));
        if let Some(name) = full.strip_prefix("refs/heads/") {
            local.push(name.to_owned());
        } else if full == head {
            default = symref
                .strip_prefix(&prefix)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }
    let default = default.or_else(|| {
        ["main", "master", "trunk"]
            .into_iter()
            .find(|want| local.iter().any(|name| name == want))
            .map(str::to_owned)
    });
    (local, default.unwrap_or_default())
}

/// `gh` is looked up on `PATH`, at most once per process.
fn gh_available() -> bool {
    static GH: OnceLock<bool> = OnceLock::new();
    *GH.get_or_init(|| {
        let Some(path) = std::env::var_os("PATH") else {
            return false;
        };
        let exe = format!("gh{}", std::env::consts::EXE_SUFFIX);
        std::env::split_paths(&path).any(|folder| folder.join(&exe).is_file() || folder.join("gh").is_file())
    })
}

/// Non-empty, trimmed lines, one name each.
fn names(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
struct PushTarget {
    branch: String,
    track: bool,
}

/// The panel and the command must agree, especially when a new branch tracks origin/main.
fn push_target(branch: &str, remotes: &[String], config: &str) -> (String, PushTarget) {
    let get = |key: &str| {
        config
            .split_terminator('\0')
            .rev()
            .filter_map(|entry| entry.split_once('\n'))
            .find_map(|(name, value)| (name == key && !value.is_empty()).then_some(value))
    };
    let local = |suffix: &str| get(&format!("branch.{branch}.{suffix}"));
    let upstream = local("remote");
    let remote = local("pushremote")
        .or_else(|| get("remote.pushdefault"))
        .or(upstream)
        .or_else(|| remotes.iter().find(|name| *name == "origin").map(String::as_str))
        .or_else(|| (remotes.len() == 1).then(|| remotes[0].as_str()));
    let Some(remote) = remote.filter(|name| remotes.iter().any(|r| r == name)) else {
        return Default::default();
    };
    let tracked = local("merge").and_then(|name| name.strip_prefix("refs/heads/"));
    let same_remote = upstream == Some(remote);
    let destination = tracked
        .filter(|_| same_remote && matches!(get("push.default"), Some("upstream" | "tracking")))
        .unwrap_or(branch);
    let track = upstream.is_none() || (same_remote && tracked != Some(destination));
    (
        remote.to_owned(),
        PushTarget {
            branch: destination.to_owned(),
            track,
        },
    )
}

fn head_branch(root: &Path) -> Result<String, String> {
    let head = git(root, &["symbolic-ref", "--quiet", "HEAD"])?;
    match head.trim() {
        "" => Ok(String::new()), // detached HEAD
        name => name
            .strip_prefix("refs/heads/")
            .map(str::to_owned)
            .ok_or_else(|| "Unexpected Git HEAD.".into()),
    }
}

fn read_push_target(root: &Path, branch: &str, remotes: &[String]) -> Result<(String, PushTarget), String> {
    let config = git(
        root,
        &[
            "config",
            "--null",
            "--get-regexp",
            "^(branch\\..*\\.(remote|merge|pushremote)|remote\\.pushdefault|push\\.default)$",
        ],
    )?;
    Ok(push_target(branch, remotes, &config))
}

#[derive(Clone, Copy)]
enum CommitScope {
    Staged,
    All,
}

fn check_unmerged(root: &Path) -> Result<(), String> {
    // `add --all` would silently stage the conflict markers as their resolution.
    let unmerged = git(root, &["ls-files", "--unmerged", "-z"])?;
    if unmerged.is_empty() {
        return Ok(());
    }
    let mut paths: Vec<_> = unmerged
        .split_terminator('\0')
        .filter_map(|row| row.split_once('\t').map(|(_, path)| path))
        .collect();
    paths.dedup();
    let mut shown = paths[..paths.len().min(10)].join(", ");
    if paths.len() > 10 {
        shown.push_str(&format!(" and {} more", paths.len() - 10));
    }
    Err(format!(
        "Unresolved conflicts: {shown}. Resolve and stage these files before committing."
    ))
}

fn repository_catalog(root: PathBuf) -> GitCatalog {
    let mut catalog = GitCatalog {
        root: Some(root.clone()),
        gh: gh_available(),
        ..Default::default()
    };
    match head_branch(&root) {
        Ok(branch) => catalog.branch = branch,
        Err(error) => catalog.error = Some(error),
    }
    catalog.commits = git(
        &root,
        &[
            "log",
            "--no-color",
            "--no-show-signature",
            &format!("-{MAX_LOG}"),
            "--format=%H%x09%h%x09%an%x09%ar%x09%s",
            "--",
        ],
    )
    .map(|text| parse_log(&text, MAX_LOG))
    .unwrap_or_default();
    match git(&root, &["status", "--porcelain=v1", "-z", "--untracked-files=all"]) {
        Ok(text) => {
            catalog.files = parse_status(&text);
            catalog.file_summary = Some(FileSummary::count(&catalog.files));
        }
        Err(error) => catalog.error = Some(error),
    }
    if let Ok(upstream) = git(&root, &["rev-parse", "--abbrev-ref", "@{upstream}"]) {
        catalog.upstream = upstream.trim().to_owned();
        if let Ok(counts) = git(&root, &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"]) {
            let mut parts = counts.split_whitespace();
            catalog.ahead = parts.next().and_then(|count| count.parse().ok()).unwrap_or(0);
            catalog.behind = parts.next().and_then(|count| count.parse().ok()).unwrap_or(0);
        }
    }
    catalog.remotes = git(&root, &["remote"]).map(|text| names(&text)).unwrap_or_default();
    match read_push_target(&root, &catalog.branch, &catalog.remotes) {
        Ok(plan) => (catalog.remote, catalog.push_target) = plan,
        Err(error) => catalog.error = Some(error),
    }
    (catalog.local_branches, catalog.default_branch) = branches(&root, &catalog.remote);
    if !catalog.remote.is_empty() {
        catalog.web = git(&root, &["remote", "get-url", &catalog.remote])
            .ok()
            .and_then(|url| pull_request_web_url(&url));
    }
    catalog.stashes = git(&root, &["stash", "list", "--format=%gd"])
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0);
    catalog.worktrees = git(&root, &["worktree", "list", "--porcelain", "-z"])
        .map(|text| {
            let mut worktrees = parse_worktrees(&text);
            for worktree in &mut worktrees {
                worktree.current = same_path(&worktree.path, &root);
            }
            worktrees
        })
        .unwrap_or_default();
    catalog
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct GitWorktree {
    path: PathBuf,
    branch: String,
    detached: bool,
    current: bool,
}

impl GitState {
    pub(crate) fn busy(&self) -> bool {
        self.write.is_some()
    }

    /// Transfer ownership rather than cloning the status, histories, selected paths and diffs.
    /// Start the receiver first: a thread creation failure leaves every field in place.
    fn dispatch(&mut self, ctx: &egui::Context, action: impl FnOnce(&mut Self) + Send + 'static) {
        if self.busy() {
            return;
        }
        let (send, receive) = std::sync::mpsc::sync_channel::<Box<Self>>(1);
        let job = background::Worker::spawn(ctx, "barehand-git-action", move |_, done| {
            let Ok(mut panel) = receive.recv() else { return };
            panel.error = None;
            panel.notice = None;
            action(&mut panel);
            panel.invalidate_quick();
            let _ = done.send(panel);
        });
        let job = match job {
            Ok(job) => job,
            Err(error) => {
                self.error = Some(error.to_string());
                ctx.request_repaint();
                return;
            }
        };
        self.suspend_reads();
        let running = Self {
            context: self.context.clone(),
            write: Some(job),
            view: self.view,
            ..Default::default()
        };
        let panel = Box::new(std::mem::replace(self, running));
        if let Err(error) = send.send(panel) {
            *self = *error.0;
            self.error = Some("The Git worker stopped.".into());
        }
        ctx.request_repaint();
    }

    /// Also polled when the workbench is closed. An action keeps its original folder even if
    /// the user has switched conversations; its result must never replace another panel.
    pub(crate) fn poll_write(&mut self, current: Option<&Path>) -> Option<WriteResult> {
        use std::sync::mpsc::TryRecvError;
        let mut panel = match self.write.as_ref()?.try_recv() {
            Ok(panel) => panel,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => {
                self.write = None;
                self.request_refresh();
                return Some(WriteResult::Failed("The Git worker stopped.".into()));
            }
        };
        self.write = None;
        let same = current == panel.cwd();
        let result = if let Some(error) = &panel.error {
            WriteResult::Failed(error.clone())
        } else if let Some(path) = panel.created_worktree.take() {
            if same {
                WriteResult::OpenProject(path)
            } else {
                WriteResult::Notice(format!("Created {}", path.display()))
            }
        } else if let Some(text) = &panel.notice {
            WriteResult::Notice(text.clone())
        } else {
            WriteResult::Done
        };
        if same {
            *self = *panel;
        } else {
            self.quick_read = panel.quick_read.take();
            self.ensure_context(current);
            self.needs_refresh = true;
        }
        Some(result)
    }

    /// Keep the displayed snapshot, but yield the workbench queue to the visible
    /// tab. A still-relevant read must be retried on return.
    pub(super) fn suspend_reads(&mut self) {
        if self.page.pending() || self.patches.pending() {
            self.needs_refresh |= self.page.pending();
            self.patch_wanted |= self.patches.pending();
            self.cancel_reads();
        }
    }

    fn cancel_reads(&mut self) {
        self.reading = None;
        self.page = background::Slot::empty();
        self.patches = background::Slot::empty();
    }

    pub(super) fn scroll_key(&self) -> Id {
        // A selection made on a different tab must not reset this tab's scroll position.
        match self.view {
            GitView::Changes => Id::unique((self.view, &self.selected)),
            GitView::History => Id::unique((self.view, &self.selected_commit)),
            GitView::Branches | GitView::Worktrees => Id::unique(self.view),
        }
    }

    /// Mark this panel's data stale; the next frame reads it on the worker.
    pub(crate) fn request_refresh(&mut self) {
        if !self.needs_refresh
            && let Some(cwd) = self.cwd()
        {
            invalidate(self.root.as_deref().unwrap_or(cwd));
        }
        self.needs_refresh = true;
    }

    /// The header branch chip refreshes after a branch switch/create in this panel.
    pub(crate) fn take_branch_changed(&mut self) -> bool {
        std::mem::take(&mut self.branch_changed)
    }

    /// Whether the branch already has an open pull request. `gh pr view` is a network round trip,
    /// so it runs only when the workspace overview's own button asks for it.
    fn open_pull_request(&self) -> bool {
        let Some(root) = self.root.as_deref() else {
            return false;
        };
        if !self.gh || self.branch.is_empty() || self.remote.is_empty() || self.branch == self.default_branch {
            return false;
        }
        let Ok(output) = run_gh(root, &["pr", "view", &self.branch, "--json", "state"]) else {
            return false;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&output) else {
            return false;
        };
        value
            .get("state")
            .and_then(|state| state.as_str())
            .is_some_and(|state| state.eq_ignore_ascii_case("OPEN"))
    }

    pub(crate) fn quick_action(&self) -> QuickAction {
        let to = if self.remote.is_empty() || self.branch.is_empty() {
            String::new()
        } else {
            format!("{}/{}", self.remote, self.push_target.branch)
        };
        let base = QuickAction {
            label: "Commit",
            kind: QuickKind::Hint,
            hint: None,
            branch: self.branch.clone(),
            to,
            base: self.default_branch.clone(),
            changes: self.files.len(),
            ahead: self.ahead,
        };
        if self.root.is_none() || self.error.is_some() {
            let why = self
                .error
                .clone()
                .unwrap_or_else(|| "This folder is not a Git repository.".to_owned());
            return base.hint("Commit", &why);
        }
        if self.branch.is_empty() {
            return base.hint(
                "Commit",
                "Switch to a branch first (the repository is on a detached HEAD).",
            );
        }
        if self.files.iter().any(conflicted) {
            return base.hint("Commit", "Resolve conflicting files before committing.");
        }
        let on_default = self.branch == self.default_branch;
        if !self.files.is_empty() {
            if self.remote.is_empty() || self.behind > 0 {
                return QuickAction {
                    label: "Commit",
                    kind: QuickKind::Commit,
                    ..base
                };
            }
            return QuickAction {
                label: "Commit & push",
                kind: QuickKind::CommitPush,
                ..base
            };
        }
        if self.remote.is_empty() {
            return base.hint("Commit", "Nothing to commit, and no remote to push to.");
        }
        if self.behind > 0 && self.ahead > 0 {
            return base.hint(
                "Sync",
                "The branch and its upstream have diverged: pull or rebase in the terminal.",
            );
        }
        if self.behind > 0 {
            return QuickAction {
                label: "Pull",
                kind: QuickKind::Pull,
                ..base
            };
        }
        if self.ahead > 0 {
            return QuickAction {
                label: "Push",
                kind: QuickKind::Push,
                ..base
            };
        }
        if self.pr_open {
            return QuickAction {
                label: "View PR",
                kind: QuickKind::ViewPr,
                ..base
            };
        }
        if !on_default && !self.upstream.is_empty() && (self.gh || self.web.is_some()) {
            return QuickAction {
                label: "Create PR",
                kind: QuickKind::CreatePr,
                ..base
            };
        }
        base.hint("Up to date", "Nothing to commit or push.")
    }

    pub(crate) fn suggested_commit_message(&self, title: Option<&str>) -> String {
        if !self.quick_message.is_empty() {
            return self.quick_message.clone();
        }
        if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
            return title.chars().take(100).collect();
        }
        let names: Vec<&str> = self
            .files
            .iter()
            .take(3)
            .map(|file| file.path.rsplit(['/', '\\']).next().unwrap_or(file.path.as_str()))
            .collect();
        if names.is_empty() {
            return "Update files".to_owned();
        }
        let mut message = format!("Update {}", names.join(", "));
        if self.files.len() > 3 {
            message.push_str(&format!(" and {} more", self.files.len() - 3));
        }
        message
    }

    pub(crate) fn dispatch_quick(&mut self, ctx: &egui::Context, expected: QuickAction, message: String) {
        if expected.kind.needs_message() {
            self.quick_message = message;
        }
        self.dispatch(ctx, move |panel| {
            // The overview probe computes a button, not a full panel. In particular the workbench
            // may never have opened. Load the actual repository and revalidate the confirmation.
            panel.refresh();
            if panel.error.is_some() {
                return;
            }
            if matches!(expected.kind, QuickKind::CreatePr | QuickKind::ViewPr) {
                panel.pr_open = panel.open_pull_request();
            }
            let actual = panel.quick_action();
            if actual.kind != expected.kind
                || actual.branch != expected.branch
                || actual.to != expected.to
                || actual.base != expected.base
                || actual.changes != expected.changes
                || actual.ahead != expected.ahead
            {
                panel.error = Some("The Git state changed. Review the action again.".into());
                return;
            }
            match panel.run_quick(expected.kind) {
                Ok(notice) => panel.notice = Some(notice),
                Err(error) => panel.error = Some(error),
            }
        });
    }

    /// A probe may include a slow `gh` call. Keep at most one in flight,
    /// independent of the workbench queue, even across repository switches.
    pub(crate) fn quick_cached(&mut self, ctx: &egui::Context) -> QuickAction {
        if self.busy() {
            return quick_hint("Git", "Git is still working…");
        }
        if let Some(reader) = &self.quick_read {
            let result = match reader.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return quick_hint("Git", "Reading the repository…"),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    quick_hint("Git", "The Git overview read stopped unexpectedly.")
                }
                Ok(action) => action,
            };
            if !reader.cancelled() {
                self.quick = Some(result);
            }
            self.quick_read = None;
        }
        if let Some(action) = &self.quick {
            return action.clone();
        }
        let Some(cwd) = self.cwd().map(Path::to_path_buf) else {
            return quick_hint("Git", "No working folder for this conversation.");
        };
        match background::Worker::spawn(ctx, "barehand-git-quick", move |cancel, tx| {
            if !cancel.is_cancelled() {
                let _ = tx.send(quick_probe(&cwd, cancel));
            }
        }) {
            Ok(worker) => self.quick_read = Some(worker),
            Err(error) => self.quick = Some(quick_hint("Git", &format!("Could not start the Git reader: {error}"))),
        }
        self.quick
            .clone()
            .unwrap_or_else(|| quick_hint("Git", "Reading the repository…"))
    }

    pub(crate) fn invalidate_quick(&mut self) {
        self.quick = None;
        if let Some(reader) = &self.quick_read {
            reader.cancel();
        }
    }

    fn run_quick(&mut self, kind: QuickKind) -> Result<String, String> {
        self.error = None;
        self.notice = None;
        match kind {
            QuickKind::Commit | QuickKind::CommitPush => {
                let push = kind == QuickKind::CommitPush;
                self.commit(CommitScope::All, push);
                self.quick_finish(if push { "Committed and pushed" } else { "Committed" })
            }
            QuickKind::Pull => {
                self.pull();
                self.quick_finish("Pulled")
            }
            QuickKind::Push => {
                self.push();
                self.quick_finish("Pushed")
            }
            QuickKind::CreatePr => {
                self.create_pr();
                self.quick_finish("Pull request opened.")
            }
            QuickKind::ViewPr => {
                self.view_pr();
                self.quick_finish("Opened the pull request in your browser.")
            }
            QuickKind::Hint => Err("There is no Git action to run.".to_owned()),
        }
    }

    fn quick_finish(&mut self, ok: &str) -> Result<String, String> {
        if let Some(error) = self.error.take() {
            Err(error)
        } else {
            Ok(self.notice.take().unwrap_or_else(|| ok.to_owned()))
        }
    }

    /// Switch to another conversation's folder. Every view starts again from empty, and the
    /// repository-owned drafts (commit message, branch, worktree and remote names) are dropped:
    /// confirming a form in the new repository must never use text written for the old one.
    pub(crate) fn ensure_context(&mut self, cwd: Option<&Path>) {
        if cwd == self.cwd() {
            return;
        }
        self.cancel_reads();
        let key = cwd.map(|path| path.to_string_lossy().into_owned()).unwrap_or_default();
        self.invalidate_quick();
        *self = Self {
            context: key,
            quick_read: self.quick_read.take(),
            write: self.write.take(),
            ..Default::default()
        };
        self.needs_refresh = true;
    }
    /// Refresh on the command worker after a write.
    fn refresh(&mut self) {
        self.needs_refresh = false;
        self.notice = None;
        self.confirm_pr = false;
        self.pr_open = false;
        let Some(cwd) = self.cwd().map(Path::to_path_buf) else {
            self.root = None;
            self.error = Some("No working folder for this conversation.".to_owned());
            return;
        };
        invalidate(self.root.as_deref().unwrap_or(&cwd));
        self.accept(probe(&cwd));
    }

    /// Point this panel (and its writes) at a folder without the per-frame context key.
    #[cfg(test)]
    fn at(&mut self, cwd: &Path) {
        self.context = cwd.to_string_lossy().into_owned();
    }

    /// The working folder this panel shows, `None` for a conversation without one.
    pub(crate) fn cwd(&self) -> Option<&Path> {
        (!self.context.is_empty()).then(|| Path::new(&self.context))
    }
    /// Read this conversation's repository on the workbench worker, into this panel's slot.
    pub(crate) fn request(&mut self, queue: &mut background::Queue) {
        let Some(cwd) = self.cwd() else {
            self.nothing_to_read("No working folder for this conversation.");
            return;
        };
        // A read of this repository is already on its way and nothing has been written since:
        // its answer is this ask's answer, so the repository is not probed twice.
        if let Some((pending, since)) = &self.reading
            && pending == cwd
            && !invalidated(cwd, *since)
        {
            return;
        }
        let cwd = cwd.to_owned();
        let key = (cwd.clone(), probe_generation());
        // A read that fails unexpectedly still lands, so the panel never waits on it.
        self.page.request(queue, move |_| {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| probe(&cwd)));
            outcome.map_err(|_| "The repository read failed unexpectedly.".to_owned())
        });
        self.reading = Some(key);
    }

    /// Read the patch the panel owes its open selection on the workbench worker: the file or the
    /// commit a click chose, a file list that changed under it, or a payload the closed workbench
    /// released. A click never waits for `git diff` or `git show`.
    pub(crate) fn request_patches(&mut self, queue: &mut background::Queue) {
        if let Some(read) = self.patch_read() {
            self.patches.request(queue, move |_| read());
        }
    }

    // Read after a write on its existing worker, otherwise on the workbench queue.
    fn accept(&mut self, catalog: GitCatalog) {
        self.cancel_reads();
        self.publish(catalog);
        if let Some(read) = self.patch_read() {
            self.apply_patches(read());
        }
    }

    fn patch_read(&mut self) -> Option<impl FnOnce() -> ReadPatches + Send + 'static + use<>> {
        if !std::mem::take(&mut self.patch_wanted) {
            return None;
        }
        let root = self.root.clone()?;
        let selected = self.selected.clone();
        let from = selected.as_ref().filter(|s| s.side == DiffSide::Index).and_then(|s| {
            self.files
                .iter()
                .find(|file| file.path == s.path && file.index == 'R')?
                .from
                .clone()
        });
        let commit = self
            .selected_commit
            .as_ref()
            .filter(|_| self.commit_diff.is_none())
            .cloned();
        if selected.is_none() && commit.is_none() {
            return None;
        }
        Some(move || {
            std::panic::catch_unwind(|| read_patches(&root, selected.as_ref(), from.as_deref(), commit.as_deref()))
                .unwrap_or_else(|_| ReadPatches {
                    file: selected.map(|sel| (sel, Err("The file diff reader stopped unexpectedly.".to_owned()))),
                    commit: commit.map(|id| (id, Err("The commit diff reader stopped unexpectedly.".to_owned()))),
                })
        })
    }

    /// Drop the two large patch payloads while the workbench is closed. The selected file and
    /// commit stay; opening the workbench reads them again on the worker.
    pub(crate) fn release_payloads(&mut self) {
        // A running read may already have passed its cancellation check. Detach its landing slot
        // as well, so the next collect cannot reinstall the payload while the workbench is hidden.
        self.patches = background::Slot::empty();
        self.diff = None;
        self.commit_diff = None;
        self.last_diff = None;
        self.patch_wanted = true;
    }

    /// Publish what the worker landed, if anything. Called once per frame before drawing.
    pub(crate) fn collect(&mut self) {
        match self.page.take() {
            Some(Ok(catalog)) => {
                if self
                    .reading
                    .take()
                    .is_some_and(|(path, since)| invalidated(&path, since))
                {
                    self.needs_refresh = true;
                } else {
                    self.publish(catalog);
                }
            }
            Some(Err(error)) => self.nothing_to_read(&error),
            None => {}
        }
        if let Some(patches) = self.patches.take() {
            self.apply_patches(patches);
        }
    }

    /// Publish the patches a background read brought, each only while its selection is current.
    fn apply_patches(&mut self, patches: ReadPatches) {
        let mut failed = None;
        if let Some((selected, result)) = patches.file
            && self.selected.as_ref() == Some(&selected)
        {
            match result {
                Ok(diff) => publish(&mut self.diff, Some(diff)),
                Err(error) => {
                    failed = Some(error);
                    self.diff = None;
                }
            }
        }
        if let Some((hash, result)) = patches.commit
            && self.selected_commit.as_deref() == Some(hash.as_str())
        {
            match result {
                Ok(patch) => {
                    publish(&mut self.commit_diff, Some(patch));
                }
                Err(error) => {
                    self.commit_diff = None;
                    failed = Some(match failed {
                        Some(file) => format!("{file}\n{error}"),
                        None => error,
                    });
                }
            }
        }
        if failed.is_some() {
            self.error = failed;
        }
    }

    /// Nothing could be read at all: the panel shows why instead of waiting for an answer.
    fn nothing_to_read(&mut self, error: &str) {
        self.reading = None;
        self.error = Some(error.to_owned());
        self.diff = None;
        self.patch_wanted = self.selected.is_some();
    }

    fn publish(&mut self, catalog: GitCatalog) {
        // An outstanding diff can name the same path but refer to a previous index.
        self.patches = background::Slot::empty();
        self.confirm_commit = false;
        self.confirm_discard = None;
        self.removal = None;
        self.confirm_worktree = None;
        self.confirm_pr = false;
        let GitCatalog {
            root,
            error,
            branch,
            local_branches,
            commits,
            files,
            file_summary,
            upstream,
            push_target,
            ahead,
            behind,
            remotes,
            remote,
            default_branch,
            web,
            gh,
            stashes,
            worktrees,
            ..
        } = catalog;
        publish(&mut self.root, root);
        publish(&mut self.error, error.filter(|error| !error.is_empty()));
        publish(&mut self.branch, branch);
        publish(&mut self.branches, local_branches);
        publish(&mut self.commits, commits);
        publish(&mut self.upstream, upstream);
        publish(&mut self.push_target, push_target);
        self.ahead = ahead;
        self.behind = behind;
        publish(&mut self.remotes, remotes);
        publish(&mut self.remote, remote);
        publish(&mut self.default_branch, default_branch);
        publish(&mut self.web, web);
        self.gh = gh;
        self.stashes = stashes;
        publish(&mut self.worktrees, worktrees);
        if self
            .selected_commit
            .as_ref()
            .is_some_and(|hash| !self.commits.iter().any(|c| c.hash == *hash))
        {
            self.selected_commit = None;
            self.commit_diff = None;
        }
        // A path can move from one side of the index to the other, or have changes on both.
        if let Some(selected) = &mut self.selected {
            if let Some(file) = files.iter().find(|f| f.path == selected.path) {
                selected.side = DiffSide::for_file(file, selected.side == DiffSide::Index);
            } else {
                self.close_file();
            }
        }
        self.patch_wanted = self.selected.is_some() || (self.selected_commit.is_some() && self.commit_diff.is_none());
        if files == self.files {
            return;
        }
        self.diff = None;
        self.files = files;
        self.file_summary = file_summary;
        if !self.chosen.is_empty() {
            let paths: HashSet<_> = self.files.iter().map(|f| f.path.as_str()).collect();
            self.chosen.retain(|path| paths.contains(path.as_str()));
        }
    }

    fn close_file(&mut self) {
        self.confirm_discard = None;
        self.selected = None;
        self.diff = None;
    }

    fn show_file(&mut self, file: Selected) {
        self.confirm_discard = None;
        self.error = None;
        self.diff = None;
        self.selected = Some(file);
        // The patch is read on the worker by the next frame's `request_patches`.
        self.patch_wanted = true;
    }

    fn update_index(&mut self, stage: bool) {
        let Some(root) = self.root.clone() else { return };
        if self.chosen.is_empty() {
            self.error = Some("Select at least one file.".to_owned());
            return;
        }
        // One literal NUL-separated path list keeps a large selection atomic and
        // independent of Windows' process command-line limit.
        let mut paths = Vec::new();
        for file in &self.files {
            if !self.chosen.contains(&file.path)
                || !(if stage {
                    has_worktree_change(file)
                } else {
                    is_staged(file)
                })
            {
                continue;
            }
            let side = if stage { file.worktree } else { file.index };
            let rename = file.from.as_deref().filter(|_| side == 'R');
            for path in std::iter::once(file.path.as_str()).chain(rename) {
                if let Err(error) = git_entry(&root, path) {
                    self.error = Some(error);
                    return;
                }
                paths.extend_from_slice(path.as_bytes());
                paths.push(0);
            }
        }
        if paths.is_empty() {
            self.error = Some(
                if stage {
                    "No selected files need staging."
                } else {
                    "No selected files are staged."
                }
                .into(),
            );
            return;
        }
        let mut args = if stage {
            vec!["add"]
        } else if git(&root, &["rev-parse", "--verify", "HEAD"]).is_ok() {
            vec!["restore", "--staged"]
        } else {
            vec!["rm", "--cached"]
        };
        args.extend(["--pathspec-from-file=-", "--pathspec-file-nul"]);
        let result = Capture::input(&std::env::temp_dir(), &paths)
            .map_err(|e| e.to_string())
            .and_then(|input| {
                let mut command = command_for(&root, &args, "Git", &GIT_PINS);
                command.stdin(input);
                run(command, &args, "Git")
            });
        match result {
            Ok(_) => {
                self.chosen.clear();
                self.refresh();
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn verify_destination(&self, root: &Path, push: bool) -> Result<(), String> {
        if push {
            let remotes = names(&git(root, &["remote"])?);
            let (remote, target) = read_push_target(root, &self.branch, &remotes)?;
            if remote != self.remote || target != self.push_target {
                return Err("The Git push target changed. Refresh and review the action again.".into());
            }
            if !valid_git_name(&remote) || !valid_git_name(&target.branch) || !valid_git_name(&self.branch) {
                return Err("No usable push target is configured for this branch.".into());
            }
        }
        if head_branch(root)? != self.branch {
            return Err("The current branch changed. Refresh and review the action again.".into());
        }
        Ok(())
    }

    fn commit(&mut self, scope: CommitScope, push: bool) {
        self.confirm_commit = false;
        let Some(root) = self.root.as_deref() else { return };
        let draft = match scope {
            CommitScope::All => &self.quick_message,
            CommitScope::Staged => &self.message,
        };
        let message = draft.trim();
        if message.is_empty() {
            self.error = Some("Write a commit message.".into());
            return;
        }
        if commit_message_too_long(draft) {
            self.error = Some(commit_message_too_long_text(Language::English).into());
            return;
        }
        let result = (|| {
            if let CommitScope::All = scope {
                self.verify_destination(root, push)?;
                check_unmerged(root)?;
                git(root, &["add", "--all"])?;
            }
            self.verify_destination(root, push)?;
            git(root, &["commit", "-m", message])
        })();
        if let Err(error) = result {
            self.refresh();
            self.error = Some(error);
            return;
        }
        match scope {
            CommitScope::All => self.quick_message.clear(),
            CommitScope::Staged => self.message.clear(),
        }
        self.chosen.clear();
        // Keep the confirmed plan across hooks; refreshing here could silently retarget the push.
        if push {
            self.push();
            if let Some(error) = self.error.take() {
                self.refresh();
                self.error = Some(format!("Committed locally. Push failed: {error}"));
            }
        } else {
            self.refresh();
        }
    }

    fn switch_branch(&mut self, branch: &str) {
        let Some(root) = self.root.clone() else {
            return;
        };
        if !valid_git_name(branch) {
            self.error = Some("That is not a valid branch name.".to_owned());
            return;
        }
        match git(&root, &["switch", branch]) {
            Ok(_) => {
                self.new_branch.clear();
                self.branch_changed = true;
                self.refresh();
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn create_branch(&mut self) {
        let Some(root) = self.root.clone() else {
            return;
        };
        let branch = self.new_branch.trim();
        if branch.is_empty() || branch.starts_with('-') {
            self.error = Some("Enter a branch name.".to_owned());
            return;
        }
        if git(&root, &["check-ref-format", "--branch", branch]).is_err() {
            self.error = Some("That is not a valid branch name.".to_owned());
            return;
        }
        match git(&root, &["switch", "-c", branch]) {
            Ok(_) => {
                self.new_branch.clear();
                self.branch_changed = true;
                self.refresh();
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn delete_branch(&mut self, branch: &str) {
        self.removal = None;
        let Some(root) = self.root.clone() else {
            return;
        };
        match git(&root, &["branch", "--delete", "--", branch]) {
            Ok(_) => self.refresh(),
            Err(error) => self.error = Some(error),
        }
    }

    /// Open a commit's patch in the History view.
    fn show_commit(&mut self, index: usize) {
        let Some(commit) = self.commits.get(index) else {
            return;
        };
        self.selected_commit = Some(commit.hash.clone());
        self.commit_diff = None;
        // The patch is read on the worker by the next frame's `request_patches`.
        self.patch_wanted = true;
    }

    fn remote_command(&self, args: &[&str]) -> Result<String, String> {
        let Some(root) = self.root.as_deref() else {
            return Err("No Git repository in this folder.".to_owned());
        };
        git(root, args)
    }

    fn fetch(&mut self) {
        self.error = None;
        match self.remote_command(&["fetch", "--prune"]) {
            Ok(_) => self.refresh(),
            Err(error) => self.error = Some(error),
        }
    }

    fn pull(&mut self) {
        self.error = None;
        if self.upstream.is_empty() {
            self.error = Some("This branch has no upstream to pull from.".to_owned());
            return;
        }
        match self.remote_command(&["pull", "--ff-only"]) {
            Ok(_) => self.refresh(),
            Err(error) => self.error = Some(error),
        }
    }

    fn push(&mut self) {
        self.error = None;
        if self.branch.is_empty() {
            self.error = Some("Check out a branch before pushing.".to_owned());
            return;
        }
        let Some(root) = self.root.as_deref() else { return };
        if let Err(error) = self.verify_destination(root, true) {
            self.error = Some(error);
            return;
        }
        let remote = self.remote.as_str();
        let destination = self.push_target.branch.as_str();
        let refspec = format!("refs/heads/{}:refs/heads/{destination}", self.branch);
        let result = if self.push_target.track {
            self.remote_command(&["push", "--set-upstream", "--", remote, &refspec])
        } else {
            self.remote_command(&["push", "--", remote, &refspec])
        };
        match result {
            Ok(_) => self.refresh(),
            Err(error) => self.error = Some(error),
        }
    }

    fn request_create_pr(&mut self) {
        self.error = None;
        self.notice = None;
        if self.branch.is_empty() {
            self.error = Some("Check out a branch before opening a pull request.".to_owned());
            return;
        }
        if self.branch == self.default_branch {
            self.error = Some(format!(
                "Create a branch for this work first: pull requests go into {}.",
                if self.default_branch.is_empty() {
                    "the default branch"
                } else {
                    &self.default_branch
                }
            ));
            return;
        }
        if self.remote.is_empty() {
            self.error = Some("Add a remote in the Git panel before opening a pull request.".to_owned());
            return;
        }
        if !self.gh && self.web.is_none() {
            self.error = Some(
                "Install the GitHub CLI (gh), or add a GitHub remote, to open a pull request from here.".to_owned(),
            );
            return;
        }
        self.confirm_pr = true;
    }

    fn create_pr(&mut self) {
        self.confirm_pr = false;
        self.error = None;
        self.notice = None;
        let Some(root) = self.root.clone() else {
            return;
        };
        let branch = self.branch.clone();
        let base = self.default_branch.clone();
        if branch.is_empty() || branch == base {
            self.error =
                Some("Create a branch for this work first: pull requests go into the default branch.".to_owned());
            return;
        }
        if self.remote.is_empty() {
            self.error = Some("Add a remote in the Git panel before opening a pull request.".to_owned());
            return;
        }
        if self.upstream.is_empty() || self.ahead > 0 {
            self.push();
            if self.error.is_some() {
                return;
            }
        } else if let Err(error) = self.verify_destination(&root, true) {
            self.error = Some(error);
            return;
        }
        if self.branch != branch || self.default_branch != base {
            self.error = Some("The pull request branches changed. Review the action again.".into());
            return;
        }
        if self.gh {
            let mut args = vec!["pr", "create", "--head", branch.as_str()];
            if !base.is_empty() {
                args.push("--base");
                args.push(base.as_str());
            }
            args.push("--fill");
            match run_gh(&root, &args) {
                Ok(output) => {
                    let url = pull_request_url(&output);
                    let open = url.as_deref().map(barehand_platform::system::open_url);
                    self.refresh();
                    self.notice = Some(match &url {
                        Some(url) => format!("Pull request opened at {url}."),
                        None => "Pull request opened.".to_owned(),
                    });
                    if let Some(Err(error)) = open {
                        self.error = Some(format!(
                            "The pull request was created, but the browser could not be opened: {error}"
                        ));
                    }
                }
                Err(error) => self.error = Some(error),
            }
        } else if let Some(web) = self.web.clone() {
            let url = pull_request_compare_url(&web, &base, &branch);
            match barehand_platform::system::open_url(&url) {
                Ok(()) => {
                    self.refresh();
                    self.notice = Some(format!("Opened the pull request page at {url}."));
                }
                Err(error) => self.error = Some(error),
            }
        } else {
            self.error = Some(
                "Install the GitHub CLI (gh), or add a GitHub remote, to open a pull request from here.".to_owned(),
            );
        }
    }

    fn view_pr(&mut self) {
        self.error = None;
        self.notice = None;
        let Some(root) = self.root.clone() else {
            return;
        };
        if !self.gh {
            self.error = Some("Install the GitHub CLI (gh) to view a pull request from here.".to_owned());
            return;
        }
        if self.branch.is_empty() {
            self.error = Some("Check out a branch before viewing a pull request.".to_owned());
            return;
        }
        match run_gh(&root, &["pr", "view", self.branch.as_str(), "--web"]) {
            Ok(_) => self.notice = Some("Opened the pull request in your browser.".to_owned()),
            Err(error) => self.error = Some(error),
        }
    }

    fn stash(&mut self) {
        self.error = None;
        match self.remote_command(&["stash", "push", "--include-untracked"]) {
            Ok(_) => self.refresh(),
            Err(error) => self.error = Some(error),
        }
    }

    fn pop_stash(&mut self) {
        self.error = None;
        match self.remote_command(&["stash", "pop"]) {
            Ok(_) => self.refresh(),
            Err(error) => self.error = Some(error),
        }
    }

    fn add_remote(&mut self) {
        self.error = None;
        let name = self.new_remote.trim().to_owned();
        let url = self.new_remote_url.trim().to_owned();
        if name.is_empty() || url.is_empty() {
            self.error = Some("Enter a remote name and URL.".to_owned());
            return;
        }
        if !valid_git_name(&name) || url.starts_with('-') {
            self.error = Some("That remote name or URL is not safe to add.".to_owned());
            return;
        }
        match self.remote_command(&["remote", "add", &name, &url]) {
            Ok(_) => {
                self.new_remote.clear();
                self.new_remote_url.clear();
                self.refresh();
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn remove_remote(&mut self, remote: &str) {
        self.error = None;
        self.removal = None;
        if !valid_git_name(remote) {
            self.error = Some("That remote name is not safe to remove.".to_owned());
            return;
        }
        match self.remote_command(&["remote", "remove", remote]) {
            Ok(_) => self.refresh(),
            Err(error) => self.error = Some(error),
        }
    }

    fn create_worktree(&mut self, worktrees_root: &Path) -> Option<PathBuf> {
        self.error = None;
        let root = self.root.clone()?;
        let branch = self.new_worktree.trim().to_owned();
        if branch.is_empty() || branch.starts_with('-') {
            self.error = Some("Enter a branch name for the worktree.".to_owned());
            return None;
        }
        if git(&root, &["check-ref-format", "--branch", &branch]).is_err() {
            self.error = Some("That is not a valid branch name.".to_owned());
            return None;
        }
        if let Err(error) = std::fs::create_dir_all(worktrees_root) {
            self.error = Some(format!("Could not create {}: {error}", worktrees_root.display()));
            return None;
        }
        let target = worktrees_root.join(worktree_dir_name(&branch));
        match git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                branch.as_str(),
                target.to_string_lossy().as_ref(),
            ],
        ) {
            Ok(_) => {
                self.new_worktree.clear();
                self.refresh();
                Some(target)
            }
            Err(error) => {
                self.error = Some(error);
                None
            }
        }
    }

    fn remove_worktree(&mut self, target: &Path, in_use: &[PathBuf]) {
        self.error = None;
        self.confirm_worktree = None;
        let Some(root) = self.root.clone() else {
            return;
        };
        if same_path(&root, target) {
            self.error = Some("Cannot remove the worktree this conversation is using.".to_owned());
            return;
        }
        if !self.worktrees.iter().any(|worktree| same_path(&worktree.path, target)) {
            self.error = Some("That worktree is no longer registered.".to_owned());
            return;
        }
        if in_use.iter().any(|path| same_path(path, target)) {
            self.error = Some("Move conversations out of this worktree before removing it.".to_owned());
            return;
        }
        match git(&root, &["worktree", "remove", target.to_string_lossy().as_ref()]) {
            Ok(_) => self.refresh(),
            Err(error) => self.error = Some(error),
        }
    }

    fn discard(&mut self, path: &str) {
        self.error = None;
        self.confirm_discard = None;
        let Some(root) = self.root.clone() else {
            return;
        };
        let entry = match git_entry(&root, path) {
            Ok(entry) => entry,
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };
        let Some(file) = self
            .files
            .iter()
            .find(|file| file.path == path && has_worktree_change(file) && !conflicted(file))
        else {
            self.error = Some(format!("{path} has no discardable working-tree change."));
            return;
        };
        let result = if std::fs::symlink_metadata(&entry).is_ok_and(|meta| meta.is_dir()) {
            Err("Cannot discard a directory as a single file.".to_owned())
        } else if is_untracked(file) {
            git(&root, &["clean", "-f", "--", path])
        } else {
            // Discard belongs to the working-tree diff. A partially staged file
            // must be restored from its index entry, never from HEAD.
            git(&root, &["restore", "--worktree", "--", path])
        };
        match result {
            Ok(_) => {
                self.selected = None;
                self.diff = None;
                self.refresh();
            }
            Err(error) => self.error = Some(error),
        }
    }
}

/// One synchronous `git` invocation in a folder: the one runner the Git tab and the header
/// branch probe share, so its pins and limits cannot drift apart.
///
/// Every run is bounded: a repository holding a stale index lock, prompting for credentials or
/// waiting on a slow network path cannot pin a background read forever.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    run(command_for(dir, args, "Git", &GIT_PINS), args, "Git")
}

const GIT_PINS: [&str; 6] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.quotepath=false",
    "-c",
    "credential.interactive=false",
];

/// A display name is not an executable. In particular `gh` has no Git-style `-C` switch.
fn command_for(dir: &Path, args: &[&str], name: &str, pins: &[&str]) -> Command {
    let mut command = Command::new(if name == "Git" { "git" } else { "gh" });
    command.current_dir(dir).args(pins).args(args).stdin(Stdio::null());
    if name == "Git" {
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("GIT_"))
            {
                command.env_remove(key);
            }
        }
        command
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(NO_WINDOW);
    }
    command
}

fn run(mut command: Command, args: &[&str], name: &str) -> Result<String, String> {
    let captured = Capture::redirect(&mut command, &std::env::temp_dir())
        .map_err(|error| format!("Could not capture {name} output: {error}"))?;
    let mut child = command
        .spawn()
        .map_err(|_| format!("Could not start {name}. Is {name} installed?"))?;
    drop(command);
    let Some(status) =
        wait_bounded(&mut child, BUDGET).map_err(|error| format!("Could not wait for {name}: {error}"))?
    else {
        return Err(format!("{name} did not finish within {} seconds.", BUDGET.as_secs()));
    };
    let output = captured
        .read(MAX_CAPTURE_BYTES, MAX_DIAGNOSTIC_BYTES)
        .map_err(|error| format!("Could not read {name} output: {error}"))?;
    // These read-only queries distinguish "detached" / "no matching key" (1)
    // from an unreadable repository. Never infer a default push plan on error.
    if matches!(
        args,
        ["symbolic-ref", "--quiet", "HEAD"] | ["config", "--null", "--get-regexp", _]
    ) && status.code() == Some(1)
        && output.stdout.is_empty()
        && output.stderr.is_empty()
    {
        return Ok(String::new());
    }
    if !status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let text = if stderr.trim().is_empty() {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        } else {
            stderr.trim().to_owned()
        };
        return Err(if text.is_empty() {
            format!("{name} failed without a message.")
        } else {
            text
        });
    }
    if output.truncated
        && matches!(
            args.first(),
            Some(&("for-each-ref" | "remote" | "worktree" | "config" | "ls-files" | "symbolic-ref"))
        )
    {
        return Err(format!("{name} returned an incomplete list."));
    }
    if args.first() == Some(&"status") && args.contains(&"-z") {
        // A partial path must never become the target of a stage/discard action.
        if output.truncated || (!output.stdout.is_empty() && !output.stdout.ends_with(&[0])) {
            return Err("Git status output was incomplete. Narrow the working folder and refresh.".to_owned());
        }
        return String::from_utf8(output.stdout).map_err(|_| "Git status returned an unreadable path.".to_owned());
    }
    Ok(String::from_utf8(output.stdout).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

fn run_gh(root: &Path, args: &[&str]) -> Result<String, String> {
    const GH: &str = "GitHub CLI (gh)";
    run(command_for(root, args, GH, &[]), args, GH).map_err(|error| {
        if error.starts_with("Could not start") {
            "Could not start the GitHub CLI (gh). Install it from https://cli.github.com/.".to_owned()
        } else {
            error.replace("GitHub CLI (gh) failed", "The GitHub CLI failed")
        }
    })
}
/// The web page URL (`https://host/path`) for a remote's HTTP(S), SSH or SCP-style URL, if it
/// names a valid host and repository path.
fn pull_request_web_url(remote: &str) -> Option<String> {
    let remote = remote.trim();
    let (host, path) = if let Some(rest) = remote
        .strip_prefix("https://")
        .or_else(|| remote.strip_prefix("http://"))
        .or_else(|| remote.strip_prefix("ssh://"))
    {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = host.split(':').next().unwrap_or(host);
        (host.to_owned(), path.to_owned())
    } else {
        let (left, path) = remote.split_once(':')?;
        if !left.contains('@') {
            return None;
        }
        let host = left.rsplit('@').next().unwrap_or(left);
        (host.to_owned(), path.to_owned())
    };
    let path = path.trim_matches('/').trim_end_matches(".git").trim_end_matches('/');
    if host.is_empty()
        || path.is_empty()
        || path.contains('\\')
        || path.contains(' ')
        || (!host.contains('.') && host != "localhost")
    {
        return None;
    }
    Some(format!("https://{host}/{path}"))
}

fn quote_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn pull_request_compare_url(web: &str, base: &str, head: &str) -> String {
    let base = if base.is_empty() { "main" } else { base };
    format!(
        "{}/compare/{}...{}?expand=1",
        web.trim_end_matches('/'),
        quote_component(base),
        quote_component(head)
    )
}

fn pull_request_url(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .rev()
        .find(|word| word.starts_with("https://") || word.starts_with("http://"))
        .map(|word| word.trim_end_matches(['.', ',', ';', ')']).to_owned())
}

/// Names handed to Git must not look like options. Branch names get a stricter check from
/// `git check-ref-format`; this guard covers remotes and refspec halves before any command runs.
fn valid_git_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && !name.starts_with('-')
        && !name
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        && !name.contains('~')
        && !name.contains('^')
        && !name.contains(':')
        && !name.contains('?')
        && !name.contains('*')
        && !name.contains('[')
        && !name.contains('\\')
        && name != "@"
        && name != ".."
}
/// Replace `target` only when the rendered value differs, so equal refreshes keep their allocation.
fn publish<T: PartialEq>(target: &mut T, value: T) {
    if *target != value {
        *target = value;
    }
}

/// The patch a diff view shows: capped at [`MAX_PATCH_CHARS`] characters, and an empty result
/// says so instead of painting a blank block.
fn trim_patch(text: String) -> DiffView {
    let end = text.char_indices().nth(MAX_PATCH_CHARS).map(|(at, _)| at);
    let prefix = &text[..end.unwrap_or(text.len())];
    DiffView {
        text: Arc::from(if prefix.trim().is_empty() {
            "No textual difference."
        } else {
            prefix
        }),
        cut: end.is_some(),
        layout: RowCache::default(),
    }
}

fn describe(root: &Path, path: &str, side: DiffSide, from: Option<&str>) -> Result<DiffView, String> {
    let file = git_entry(root, path)?;
    let text = if side == DiffSide::Untracked {
        let meta = std::fs::symlink_metadata(&file).map_err(|error| format!("Could not read {path}: {error}"))?;
        if meta.file_type().is_symlink() {
            // Git tracks the link, not what it points at. Show its stored target so a diff can
            // explain a retargeted or broken link without reading the target's contents.
            let target = std::fs::read_link(&file).map_err(|error| format!("Could not read {path}: {error}"))?;
            format!("+{}", target.to_string_lossy())
        } else {
            if meta.len() > MAX_UNTRACKED_BYTES {
                return Err("This file is too large to show as a diff.".to_owned());
            }
            let mut bytes = Vec::with_capacity(meta.len() as usize + 1);
            std::fs::File::open(&file)
                .and_then(|file| file.take(MAX_UNTRACKED_BYTES + 1).read_to_end(&mut bytes))
                .map_err(|error| format!("Could not read {path}: {error}"))?;
            if bytes.len() as u64 > MAX_UNTRACKED_BYTES {
                return Err("This file is too large to show as a diff.".to_owned());
            }
            match String::from_utf8(bytes) {
                Ok(text) if !text.contains('\0') => {
                    let mut patch = String::with_capacity(text.len());
                    for line in text.lines() {
                        if !patch.is_empty() {
                            patch.push('\n');
                        }
                        patch.push('+');
                        patch.push_str(line);
                    }
                    patch
                }
                _ => "Binary file. Open the file preview instead.".to_owned(),
            }
        }
    } else {
        let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color"];
        if side == DiffSide::Index {
            args.push("--cached");
            if from.is_some() {
                args.push("--find-renames");
            }
        }
        args.push("--");
        // Limiting the pathspec to the new name turns a rename into a full addition.
        args.extend(from);
        args.push(path);
        git(root, &args)?
    };
    Ok(trim_patch(text))
}

/// The patch of one commit, as the History view shows it.
fn commit_patch(root: &Path, hash: &str) -> Result<DiffView, String> {
    git(
        root,
        &["show", "--no-ext-diff", "--no-textconv", "--no-color", hash, "--"],
    )
    .map(trim_patch)
}

/// The patches for the selections a read was queued with, computed on the worker so no frame
/// runs `git diff` or `git show` for them.
fn read_patches(root: &Path, selected: Option<&Selected>, from: Option<&str>, commit: Option<&str>) -> ReadPatches {
    ReadPatches {
        file: selected.map(|selected| (selected.clone(), describe(root, &selected.path, selected.side, from))),
        commit: commit.map(|hash| (hash.to_owned(), commit_patch(root, hash))),
    }
}

/// A selected Git entry, checked without following a link in any parent component.
///
/// Git tracks the link itself at `raw`; reading or discarding through a linked directory would act
/// on a path outside the repository. The selected link is allowed, but a child below it is not.
fn git_entry(root: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.chars().any(|character| character < '\u{20}') {
        return Err("Invalid path.".to_owned());
    }
    let root = root
        .canonicalize()
        .map_err(|error| format!("Could not resolve this working folder: {error}"))?;
    let mut relative = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            std::path::Component::Normal(part) => relative.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err("That path is outside this working folder.".to_owned());
            }
        }
    }
    let path = root.join(relative);
    if path == root {
        return Ok(path);
    }
    let mut ancestor = path.parent();
    while let Some(current) = ancestor {
        match std::fs::symlink_metadata(current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(GIT_LINK_ERROR.to_owned());
                }
                return match current.canonicalize() {
                    // A canonical root with normal ancestors leaves an existing parent equal to
                    // itself. A different answer means a symlink sits above the selected entry.
                    Ok(resolved) if resolved == current => Ok(path),
                    Ok(_) => Err(GIT_LINK_ERROR.to_owned()),
                    Err(error) => Err(format!("Could not resolve {raw}: {error}")),
                };
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ancestor = current.parent(),
            Err(error) => return Err(format!("Could not check {raw}: {error}")),
        }
    }
    Err(format!("Could not resolve {raw} inside this working folder."))
}

fn parse_status(text: &str) -> Vec<GitFile> {
    let mut fields = text.split('\0');
    let mut files = Vec::new();
    while let Some(row) = fields.next() {
        if row.is_empty() {
            continue;
        }
        let bytes = row.as_bytes();
        if bytes.len() <= 3 || bytes[2] != b' ' || !bytes[..2].is_ascii() {
            continue;
        }
        let index = bytes[0] as char;
        let worktree = bytes[1] as char;
        let path = row[3..].to_owned();
        let from = if matches!(index, 'R' | 'C') || matches!(worktree, 'R' | 'C') {
            let Some(old) = fields.next().filter(|old| !old.is_empty()) else {
                continue;
            };
            Some(old.to_owned())
        } else {
            None
        };
        files.push(GitFile {
            index,
            worktree,
            path,
            from,
        });
    }
    files
}

/// `--format=%H%x09%h%x09%an%x09%ar%x09%s`, one record per line, newest first. The full hash
/// identifies a commit (`--short` can grow when a repository holds colliding names).
fn parse_log(text: &str, limit: usize) -> Vec<CommitInfo> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(5, '\t');
            Some(CommitInfo {
                hash: parts.next()?.to_owned(),
                short: parts.next()?.to_owned(),
                author: parts.next()?.to_owned(),
                when: parts.next()?.to_owned(),
                subject: parts.next().unwrap_or("").to_owned(),
            })
        })
        .take(limit)
        .collect()
}

fn parse_worktrees(text: &str) -> Vec<GitWorktree> {
    let mut worktrees = Vec::new();
    // `--porcelain -z` preserves spaces and non-ASCII paths verbatim, regardless of core.quotePath.
    let mut fields = text.split('\0');
    while let Some(field) = fields.next() {
        let Some(path) = field.strip_prefix("worktree ").filter(|p| !p.is_empty()) else {
            continue;
        };
        let mut entry = GitWorktree {
            path: PathBuf::from(path),
            branch: String::new(),
            detached: false,
            current: false,
        };
        let mut bare = false;
        for field in fields.by_ref().take_while(|f| !f.is_empty()) {
            match field {
                "bare" => bare = true,
                "detached" => entry.detached = true,
                _ => {
                    if let Some(branch) = field.strip_prefix("branch ") {
                        entry.branch = branch.strip_prefix("refs/heads/").unwrap_or(branch).to_owned();
                    }
                }
            }
        }
        if !bare {
            worktrees.push(entry);
        }
    }
    worktrees
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
    }
}

fn worktree_dir_name(branch: &str) -> String {
    let stem: String = branch
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-') {
                ch
            } else {
                '-'
            }
        })
        .take(60)
        .collect();
    let stem = if stem.is_empty() { "worktree".to_owned() } else { stem };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{stem}-{nanos}")
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct FileSummary {
    staged: usize,
    unstaged: usize,
    conflicts: bool,
}

impl FileSummary {
    fn count(files: &[GitFile]) -> Self {
        let mut summary = Self::default();
        for file in files {
            summary.staged += usize::from(is_staged(file));
            summary.unstaged += usize::from(has_worktree_change(file));
            summary.conflicts |= conflicted(file);
        }
        summary
    }
}

fn is_staged(file: &GitFile) -> bool {
    !matches!(file.index, ' ' | '?') && !conflicted(file)
}

fn has_worktree_change(file: &GitFile) -> bool {
    file.worktree != ' '
}

fn is_untracked(file: &GitFile) -> bool {
    file.index == '?' && file.worktree == '?'
}

fn conflicted(file: &GitFile) -> bool {
    matches!(
        (file.index, file.worktree),
        ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D')
    )
}

fn status_code(file: &GitFile) -> String {
    let code = format!("{}{}", file.index, file.worktree);
    let code = code.trim();
    if code.is_empty() {
        "M".to_owned()
    } else if code.starts_with('?') {
        "U".to_owned()
    } else {
        code.to_owned()
    }
}

fn status_color(code: &str, palette: Palette) -> Color32 {
    match code.chars().next().unwrap_or('M') {
        'U' | 'A' => palette.ok,
        'M' => palette.amber,
        'D' => palette.red,
        'R' | 'C' => palette.violet,
        _ => palette.muted,
    }
}

struct FileColumns {
    check: Rect,
    status: Rect,
    path: Rect,
    staged: Option<Rect>,
    check_hit: Rect,
    path_hit: Rect,
}

impl FileColumns {
    fn new(row: Rect, chip_width: Option<f32>) -> Self {
        let mut path = review::item(row);
        let leading = review::take_left(&mut path, review::NODE_SIZE, review::GAP);
        let check = widgets::centered(leading, Vec2::splat(leading.width().min(leading.height())));
        let status = review::take_left(&mut path, 22.0, review::GAP);
        let staged = chip_width.and_then(|width| {
            let limit = (path.width() - review::GAP).max(0.0) * 0.5;
            let slot = review::take_right(&mut path, width.min(limit), review::GAP);
            slot.is_positive()
                .then(|| widgets::centered(slot, Vec2::new(slot.width(), 20.0)))
        });
        // The empty half-gaps go to the adjoining controls, not an overlapping row button.
        let mut path_hit = row;
        let check_hit = review::take_left(&mut path_hit, (check.right() + status.left()) * 0.5 - row.left(), 0.0);
        if let Some(chip) = staged {
            path_hit.max.x = (path.right() + chip.left()) * 0.5;
        }
        Self {
            check,
            status,
            path,
            staged,
            check_hit,
            path_hit,
        }
    }
}

fn label_width(ui: &Ui, text: &str, size: f32) -> f32 {
    ui.painter()
        .layout_no_wrap(text.to_owned(), FontId::new(size, fonts::regular()), Color32::WHITE)
        .size()
        .x
}

/// The most characters a commit message may carry. Longer text is refused with an inline
/// explanation before anything is dispatched (never truncated, and the form is kept).
pub(crate) const MAX_COMMIT_MESSAGE_CHARS: usize = 10_000;

fn commit_message_too_long(message: &str) -> bool {
    message.len() > MAX_COMMIT_MESSAGE_CHARS && message.chars().nth(MAX_COMMIT_MESSAGE_CHARS).is_some()
}

fn commit_message_too_long_text(language: Language) -> &'static str {
    t(
        language,
        "Commit messages can be at most 10,000 characters.",
        "提交信息最多 10,000 个字符。",
    )
}

/// Leave both list insets free, wrapping complete actions onto the next line before clipping them.
fn action_row(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(GIT_HEADER_LEFT_INSET);
        ui.scope(|ui| {
            ui.set_width(width);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::splat(4.0);
                add(ui);
            });
        });
    });
}

fn view_selector(ui: &mut Ui, view: &mut GitView, icons: &mut IconCache, palette: Palette, language: Language) {
    let views = [
        (GitView::Changes, "list", t(language, "Changes", "改动")),
        (GitView::History, "rewind", t(language, "History", "历史")),
        (GitView::Branches, "branch", t(language, "Branches", "分支")),
        (GitView::Worktrees, "columns", t(language, "Worktrees", "工作树")),
    ];
    let options = views.map(|(_, glyph, label)| widgets::SegOption {
        label,
        glyph: Some(glyph),
    });
    let track = review::row(ui, 36.0);
    if let Some(index) = widgets::paint_segmented(
        ui,
        track,
        widgets::SegControl {
            options: &options,
            selected: views.iter().position(|(page, _, _)| page == view).unwrap_or_default(),
            metrics: widgets::SegMetrics::compact(),
            id: "git-views",
        },
        palette,
        Some(icons),
        widgets::SegFit::FillIconLabels,
    ) {
        *view = views[index].0;
    }
}

/// Only the visible and selected rows need labels. Heights include all visual wraps, so the
/// scrollbar and the retained fold keep their exact extent even on a resize.
fn patch_rows(ui: &mut Ui, diff: &DiffView, width: f32, palette: Palette) {
    let font = FontId::new(12.0, fonts::named(fonts::MONO));
    let painter = ui.painter().clone();
    let layout = |text: &str| {
        let mut job = egui::text::LayoutJob::simple(text.to_owned(), font.clone(), palette.ink, width);
        job.wrap.break_anywhere = true;
        for section in &mut job.sections {
            section.format.line_height = Some(18.0);
        }
        painter.layout_job(job)
    };
    let measured = diff.layout.get(ui, width, &font, || {
        let mut rows = Vec::new();
        let count = diff.text.split('\n').count();
        selectable::measure_lines(&mut rows, &diff.text, count, |_, line| layout(line).size().y.max(18.0));
        rows
    });
    let rows = &measured.rows;
    let height = rows.last().map_or(0.0, |row| row.bottom);
    let (_, rect) = ui.allocate_space(Vec2::new(width, height));
    let mut next = 0;
    for index in selectable::LayoutBands::new(ui).lines(rows, rect.top()) {
        ui.skip_ahead_auto_ids(index - next);
        next = index + 1;
        let top = selectable::line_top(rows, index);
        let line = diff.text[rows[index].start..].split('\n').next().unwrap_or_default();
        let line = line.strip_suffix('\r').unwrap_or(line);
        let galley = layout(line);
        let line_rect = Rect::from_min_size(
            Pos2::new(rect.left(), rect.top() + top),
            Vec2::new(width, rows[index].bottom - top),
        );
        let band = line_rect.expand2(Vec2::new(8.0, 0.0));
        let mark = if line.starts_with("diff --git ") || line.starts_with("@@") {
            Some((palette.fill_strong, palette.violet))
        } else if line.starts_with("+++ ") || line.starts_with("--- ") {
            Some((palette.fill, palette.muted))
        } else if line.starts_with('+') {
            Some((palette.add, palette.ok))
        } else if line.starts_with('-') {
            Some((palette.del, palette.red))
        } else {
            None
        };
        if let Some((wash, ink)) = mark {
            painter.rect_filled(band, 0.0, wash);
            review::stripe(&painter, band, ink);
        }
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(line_rect));
        child.set_clip_rect(rect.intersect(ui.clip_rect()));
        selectable::galley(&mut child, line_rect, galley);
    }
    ui.skip_ahead_auto_ids(rows.len() - next);
}

/// One read-only patch block. The Git Changes page's working diff and the History page's commit
/// diff use the same block, inset and padding so switching views does not change the rhythm.
fn patch_block(ui: &mut Ui, diff: &DiffView, width: f32, palette: Palette, language: Language) {
    review::patch_frame(ui, width, palette, |ui, inner| {
        patch_rows(ui, diff, inner, palette);
        if diff.cut {
            ui.label(
                egui::RichText::new(t(language, "Diff truncated", "差异已截断"))
                    .size(11.0)
                    .color(palette.faint),
            );
        }
    });
}

fn git_remote_action_icon(action: &str) -> &'static str {
    match action {
        "fetch" => "download",
        "pull" => "down",
        "push" => "up",
        "stash" => "archive",
        "pop" => "restore",
        _ => "down",
    }
}

/// The Git actions button is a toggle: a click opens a closed menu or closes an open one. The
/// popup itself owns Escape and click-outside closing, and an action row closes it by state.
fn menu_open_after_click(open: bool, clicked: bool) -> bool {
    if clicked { !open } else { open }
}

/// These are alternate faces of the same Workbench page, not stacked disclosures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum GitPage {
    Reading,
    Working,
    Absent,
    Repository,
}

impl GitState {
    pub(super) fn page_face(&self) -> GitPage {
        if self.busy() {
            GitPage::Working
        } else if self.root.is_some() {
            GitPage::Repository
        } else if self.reading.is_some() {
            GitPage::Reading
        } else {
            GitPage::Absent
        }
    }
}

pub(super) fn draw(
    ui: &mut Ui,
    state: &mut GitState,
    worktrees_root: &Path,
    in_use: &[barehand_core::session::SessionMeta],
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
) -> Option<GitOutcome> {
    // Workbench::begin_frame has already collected worker results. Don't change the
    // face between choosing the page transition key and painting its contents.
    let absent_text;
    let message = match state.page_face() {
        GitPage::Repository => {
            let outcome = draw_git_body(ui, state, worktrees_root, in_use, icons, palette, language);
            if ui.input(|input| input.pointer.any_click()) {
                ui.ctx().request_repaint();
            }
            return outcome;
        }
        GitPage::Working => t(
            language,
            "Git is working… You can switch tabs.",
            "Git 正在工作…可切换到其他标签页。",
        ),
        GitPage::Reading => t(language, "Reading the repository…", "正在读取仓库…"),
        GitPage::Absent => {
            let message = state.error.as_deref().unwrap_or_else(|| {
                t(
                    language,
                    "No working folder for this conversation.",
                    "此对话没有工作文件夹。",
                )
            });
            absent_text = match language {
                Language::Chinese => format!("{message} 在 Git 仓库中开始一个对话，就能在这里查看改动。"),
                Language::English => {
                    format!("{message} Start a conversation in a Git repository to review changes here.")
                }
            };
            &absent_text
        }
    };
    empty_panel(ui, icons, palette, "git", "Git", message, ui.available_size());
    None
}

fn draw_git_body(
    ui: &mut Ui,
    state: &mut GitState,
    worktrees_root: &Path,
    in_use: &[barehand_core::session::SessionMeta],
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
) -> Option<GitOutcome> {
    let width = review::width(ui.available_width());
    let mut outcome: Option<GitOutcome> = None;
    let mut remote_action: Option<&'static str> = None;
    let branch = if state.branch.is_empty() {
        t(language, "Detached HEAD", "游离 HEAD")
    } else {
        state.branch.as_str()
    };
    let sync = if state.ahead > 0 || state.behind > 0 {
        format!("↑{} ↓{}", state.ahead, state.behind)
    } else if state.upstream.is_empty() {
        t(language, "No upstream", "没有上游分支").to_owned()
    } else {
        t(language, "Up to date", "已是最新").to_owned()
    };
    let (head, refresh_clicked) = workbench_header::Header {
        site: "git",
        title: branch,
        leading_icon: Some("branch"),
        subtitle: Some(&sync),
        action: Some(("more", t(language, "Git actions", "Git 操作"))),
    }
    .draw_actions(
        ui,
        icons,
        palette,
        Some(("refresh", t(language, "Refresh", "刷新"), true)),
    );
    let mut menu_open = menu_open_after_click(state.actions_menu, head.clicked());
    let mut close_menu = false;
    let menu_out = dropdown::menu(
        ui,
        dropdown::MenuSpec::new(
            egui::Id::unique("git-actions-menu"),
            head.rect,
            238.0,
            egui::RectAlign::BOTTOM_END,
        )
        .gap(4.0)
        .inset(5.0),
        menu_open,
        palette,
        |ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            for (action, label) in [
                ("fetch", t(language, "Fetch", "抓取")),
                ("pull", t(language, "Pull", "拉取")),
                ("push", t(language, "Push", "推送")),
            ] {
                let icon = git_remote_action_icon(action);
                if menu_item(ui, icons, icon, label, palette) {
                    remote_action = Some(action);
                    close_menu = true;
                }
            }
            menu_separator(ui, palette);
            if menu_item(
                ui,
                icons,
                "archive",
                t(language, "Stash (including untracked)", "贮藏（含未跟踪文件）"),
                palette,
            ) {
                remote_action = Some("stash");
                close_menu = true;
            }
            if state.stashes > 0 {
                let pop_label = format!("{} ({})", t(language, "Pop stash", "恢复最近的贮藏"), state.stashes);
                if menu_item(ui, icons, "restore", &pop_label, palette) {
                    remote_action = Some("pop");
                    close_menu = true;
                }
            }
        },
    );
    if close_menu || menu_out.close {
        menu_open = false;
    }
    state.actions_menu = menu_open;
    if refresh_clicked {
        state.request_refresh();
    }
    match remote_action {
        Some("fetch") => state.dispatch(ui.ctx(), GitState::fetch),
        Some("pull") => state.dispatch(ui.ctx(), GitState::pull),
        Some("push") => state.dispatch(ui.ctx(), GitState::push),
        Some("stash") => state.dispatch(ui.ctx(), GitState::stash),
        Some("pop") => state.dispatch(ui.ctx(), GitState::pop_stash),
        _ => {}
    }
    let pr_visible = !state.branch.is_empty()
        && !state.remote.is_empty()
        && state.branch != state.default_branch
        && (state.gh || state.web.is_some());
    let mut create_pr = false;
    let mut view_pr = false;
    let mut continue_pr = false;
    let mut cancel_pr = false;
    if pr_visible {
        ui.add_space(2.0);
        let base = if state.default_branch.is_empty() {
            t(language, "the default branch", "默认分支")
        } else {
            state.default_branch.as_str()
        };
        let heading = match language {
            Language::Chinese => {
                format!("拉取请求 · {} 合入 {base}", state.branch)
            }
            Language::English => {
                format!("Pull request · {} into {base}", state.branch)
            }
        };
        text_row(
            ui,
            width,
            &heading,
            FontId::new(11.5, fonts::regular()),
            palette.muted,
            Some(18.0),
        );
        action_row(ui, width, |ui| {
            create_pr = small_button(ui, t(language, "Create PR", "创建 PR"), ButtonKind::Secondary, palette);
            view_pr = state.gh && small_button(ui, t(language, "View PR", "查看 PR"), ButtonKind::Secondary, palette);
        });
    }
    if state.confirm_pr {
        let base = if state.default_branch.is_empty() {
            t(language, "the default branch", "默认分支")
        } else {
            state.default_branch.as_str()
        };
        ui.add_space(4.0);
        let warning = match language {
            Language::Chinese => {
                format!("推送 {} 并向 {base} 打开拉取请求吗？", state.branch)
            }
            Language::English => format!("Push {} and open a pull request into {base}?", state.branch),
        };
        text_row(
            ui,
            width,
            &warning,
            FontId::new(12.0, fonts::regular()),
            palette.soft,
            Some(18.0),
        );
        action_row(ui, width, |ui| {
            if small_button(ui, t(language, "Continue", "继续"), ButtonKind::Primary, palette) {
                continue_pr = true;
            }
            if small_button(ui, t(language, "Cancel", "取消"), ButtonKind::Secondary, palette) {
                cancel_pr = true;
            }
        });
    }
    if create_pr {
        state.request_create_pr();
    }
    if view_pr {
        state.dispatch(ui.ctx(), GitState::view_pr);
    }
    if continue_pr {
        state.dispatch(ui.ctx(), GitState::create_pr);
    }
    if cancel_pr {
        state.confirm_pr = false;
    }
    if let Some(error) = &state.error {
        ui.add_space(6.0);
        text_row(
            ui,
            width,
            error,
            FontId::new(12.0, fonts::regular()),
            palette.red,
            Some(18.0),
        );
    }
    if let Some(notice) = &state.notice {
        ui.add_space(6.0);
        text_row(
            ui,
            width,
            notice,
            FontId::new(12.0, fonts::regular()),
            palette.ok,
            Some(18.0),
        );
    }
    ui.add_space(6.0);
    let previous = state.view;
    view_selector(ui, &mut state.view, icons, palette, language);
    if state.view != previous {
        state.confirm_commit = false;
        state.confirm_discard = None;
        state.removal = None;
        state.confirm_worktree = None;
    }
    ui.add_space(12.0);
    match state.view {
        GitView::Changes => draw_changes(ui, state, icons, palette, language),
        GitView::History => draw_history(ui, state, palette, language),
        GitView::Branches => draw_branches(ui, state, palette, language),
        GitView::Worktrees => draw_worktrees(ui, state, palette, worktrees_root, in_use, &mut outcome, language),
    }
    outcome
}

fn draw_changes(ui: &mut Ui, state: &mut GitState, icons: &mut IconCache, palette: Palette, language: Language) {
    let full_width = ui.available_width();
    let width = review::width(full_width);
    if state.files.is_empty() {
        let available = ui.available_size();
        empty_panel(
            ui,
            icons,
            palette,
            "checkCircle",
            t(language, "Nothing to commit", "没有可提交的改动"),
            t(language, "Working tree clean.", "工作树是干净的。"),
            available,
        );
        // Even with no files left (for example after a discard), keep the selected-file folds
        // registered while their retained bodies ease closed.
        draw_selected_section(ui, state, palette, language, width);
    } else {
        let FileSummary {
            staged: staged_count,
            unstaged,
            conflicts,
        } = *state
            .file_summary
            .get_or_insert_with(|| FileSummary::count(&state.files));
        let staged = staged_count > 0;
        let count = state.files.len();
        let selected = state.chosen.len();
        let heading = if selected == 0 {
            format!("{} · {count}", t(language, "Files", "文件"))
        } else {
            format!("{} · {selected}/{count}", t(language, "Selected", "已选"))
        };
        let summary = review::overview(
            ui,
            &heading,
            [
                (
                    staged_count as u64,
                    format!("{} {staged_count}", t(language, "Staged", "已暂存")),
                    palette.ok,
                ),
                (
                    unstaged as u64,
                    format!("{} {unstaged}", t(language, "Unstaged", "未暂存")),
                    palette.amber,
                ),
            ],
            palette,
        );
        let all = selected == count;
        let select = ui
            .interact(summary, Id::unique("git-select-all"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let action = if all {
            t(language, "Clear selection", "清空选择")
        } else {
            t(language, "Select all files", "选择所有文件")
        };
        select.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, select.enabled(), action));
        select.clone().on_hover_text(action);
        let emphasis = motion::hover(ui.ctx(), select.id, select.hovered() || select.has_focus());
        ui.painter().rect_stroke(
            summary,
            11.0,
            Stroke::new(1.0, palette.violet.gamma_multiply(emphasis)),
            StrokeKind::Inside,
        );
        if select.clicked() {
            if all {
                state.chosen.clear();
            } else {
                state.chosen.extend(state.files.iter().map(|f| f.path.clone()));
            }
        }
        fold_body(
            ui,
            Id::unique("git-stage-selected"),
            !state.chosen.is_empty(),
            full_width,
            0.0,
            true,
            |ui| {
                ui.add_space(6.0);
                if state.chosen.is_empty() {
                    ui.disable();
                }
                action_row(ui, width, |ui| {
                    if small_button(
                        ui,
                        t(language, "Stage selected", "暂存所选项"),
                        ButtonKind::Primary,
                        palette,
                    ) {
                        state.dispatch(ui.ctx(), |state| state.update_index(true));
                    }
                    if small_button(ui, t(language, "Unstage", "取消暂存"), ButtonKind::Secondary, palette) {
                        state.dispatch(ui.ctx(), |state| state.update_index(false));
                    }
                });
            },
        );
        draw_selected_section(ui, state, palette, language, width);
        ui.add_space(9.0);
        let mut show = None;
        let mut toggle: Option<String> = None;
        let staged_label = t(language, "Staged", "已暂存");
        let staged_width = label_width(ui, staged_label, 10.5).ceil() + 2.0 * review::CHIP_PAD;
        for (index, rect) in visible_rows(ui, state.files.len(), review::ROW_HEIGHT) {
            let file = &state.files[index];
            let code = status_code(file);
            let staged = is_staged(file);
            let selected = state
                .selected
                .as_ref()
                .is_some_and(|selected| selected.path == file.path);
            let row_rect = review::inset(rect);
            let row_response = ui.interact(row_rect, Id::unique(("git-file-row", &file.path)), Sense::hover());
            widgets::paint_selection_row(ui, row_rect, &row_response, selected, palette, palette.select);
            let columns = FileColumns::new(row_rect, staged.then_some(staged_width));
            let checkbox_rect = columns.check;
            if !checkbox_rect.is_positive() {
                continue;
            }
            let checked = state.chosen.contains(&file.path);
            let checkbox = ui
                .interact(columns.check_hit, Id::unique(("git-check", &file.path)), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let painter = ui.painter().with_clip_rect(row_rect);
            checkbox.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::CheckBox, checkbox.enabled(), checked, &file.path)
            });
            let check = motion::toggle(ui.ctx(), checkbox.id.with("checked"), checked);
            widgets::focus_ring(
                ui,
                checkbox.id,
                checkbox_rect.expand(3.0),
                5.0,
                checkbox.has_focus(),
                palette,
            );
            painter.rect_filled(checkbox_rect, 3.0, palette.accent.gamma_multiply(check));
            painter.rect_stroke(
                checkbox_rect,
                3.0,
                egui::Stroke::new(1.0, palette.muted.lerp_to_gamma(palette.accent, check)),
                egui::StrokeKind::Inside,
            );
            if check > 0.0 {
                icons.paint_optical(
                    ui.ctx(),
                    &painter,
                    "check",
                    widgets::centered(checkbox_rect, Vec2::splat(11.0)),
                    palette.on_accent.gamma_multiply(check),
                );
            }
            if checkbox.clicked() {
                toggle = Some(file.path.clone());
            }
            let ink = if conflicted(file) {
                palette.red
            } else {
                status_color(&code, palette)
            };
            review::badge(&painter, columns.status, &code, ink);
            let name = file.path.as_str();
            let clipped = review::path(&painter, columns.path, name, palette);
            if let Some(staged_rect) = columns.staged {
                let staged_response = ui
                    .interact(staged_rect, Id::unique(("git-staged", &file.path)), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);
                let hover = barehand_ui::motion::hover(
                    ui.ctx(),
                    staged_response.id.with("chip-hover"),
                    staged_response.hovered() || staged_response.has_focus(),
                );
                wash(
                    &painter,
                    staged_rect,
                    theme::control_radius(staged_rect.height()),
                    palette.ok.gamma_multiply(0.10 + 0.10 * hover),
                );
                let g = widgets::truncated_line(
                    ui.ctx(),
                    staged_label,
                    FontId::new(10.5, fonts::regular()),
                    palette.ok,
                    (staged_rect.width() - 2.0 * review::CHIP_PAD).max(0.0),
                );
                let elided = g.elided;
                review::label(&painter, staged_rect, egui::Align::Center, g);
                staged_response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::Role::Button,
                        staged_response.enabled(),
                        selected && state.selected.as_ref().is_some_and(|s| s.side == DiffSide::Index),
                        format!("{staged_label} · {name}"),
                    )
                });
                if elided {
                    staged_response.clone().on_hover_text(staged_label);
                }
                if staged_response.clicked() {
                    show = Some(Selected {
                        path: file.path.clone(),
                        side: DiffSide::Index,
                    });
                }
            }
            let hit = columns.path_hit;
            let name_response = ui
                .interact(hit, Id::unique(("git-file", name)), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let primary = DiffSide::for_file(file, false);
            name_response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::Role::Button,
                    name_response.enabled(),
                    selected && state.selected.as_ref().is_some_and(|s| s.side == primary),
                    name,
                )
            });
            widgets::focus_ring(
                ui,
                name_response.id,
                hit,
                theme::ROW_RADIUS,
                name_response.has_focus(),
                palette,
            );
            if let Some(from) = &file.from {
                name_response.clone().on_hover_text(format!("{from} → {name}"));
            } else if clipped {
                name_response.clone().on_hover_text(name);
            }
            if name_response.clicked() {
                show = Some(Selected {
                    path: file.path.clone(),
                    side: primary,
                });
            }
        }
        if let Some(path) = toggle
            && !state.chosen.remove(&path)
        {
            state.chosen.insert(path);
        }
        if let Some(selection) = show {
            if state.selected.as_ref() == Some(&selection) {
                state.close_file();
            } else {
                state.show_file(selection);
            }
            if state.selected.is_some() {
                ui.scroll_to_rect(summary, Some(egui::Align::Min));
            }
        }
        ui.add_space(12.0);
        review::section(ui, t(language, "Commit staged", "提交已暂存"), staged_count, palette);
        if !staged {
            text_row(
                ui,
                width,
                t(language, "Stage files before committing.", "请先暂存要提交的文件。"),
                FontId::new(11.5, fonts::regular()),
                palette.faint,
                None,
            );
        }
        ui.add_space(4.0);
        let commit_label = t(language, "Commit", "提交");
        let can_commit = staged && !conflicts && !commit_message_too_long(&state.message);
        if field_action(
            ui,
            Field::new(
                "git-commit-message",
                &mut state.message,
                t(language, "Commit message", "提交信息"),
            ),
            None,
            commit_label,
            can_commit,
            palette,
        ) {
            state.confirm_commit = true;
        }
        let overlong = commit_message_too_long(&state.message);
        state.confirm_commit &= staged && !conflicts && !overlong && !state.message.trim().is_empty();
        fold_body(
            ui,
            Id::unique("git-message-too-long"),
            overlong,
            full_width,
            0.0,
            true,
            |ui| {
                ui.add_space(4.0);
                text_row(
                    ui,
                    width,
                    commit_message_too_long_text(language),
                    FontId::new(12.0, fonts::regular()),
                    palette.red,
                    Some(18.0),
                );
            },
        );
        fold_body(
            ui,
            Id::unique("git-confirm-commit"),
            state.confirm_commit,
            full_width,
            0.0,
            true,
            |ui| {
                ui.add_space(8.0);
                if !state.confirm_commit {
                    ui.disable();
                }
                text_row(
                    ui,
                    width,
                    t(
                        language,
                        "Commit staged files? Git hooks and signing run as configured. Only the index is committed.",
                        "要提交已暂存的文件吗？Git 钩子与签名按配置执行，只提交索引中的内容。",
                    ),
                    FontId::new(12.0, fonts::regular()),
                    palette.soft,
                    Some(18.0),
                );
                ui.add_space(4.0);
                action_row(ui, width, |ui| {
                    for (label, push) in [
                        (commit_label, false),
                        (t(language, "Commit & push", "提交并推送"), true),
                    ] {
                        if push && (state.branch.is_empty() || state.remote.is_empty()) {
                            continue;
                        }
                        if !small_button(ui, label, ButtonKind::Primary, palette) {
                            continue;
                        }
                        state.dispatch(ui.ctx(), move |git| git.commit(CommitScope::Staged, push));
                    }
                    if small_button(ui, t(language, "Cancel", "取消"), ButtonKind::Secondary, palette) {
                        state.confirm_commit = false;
                    }
                });
            },
        );
        if conflicts {
            ui.add_space(8.0);
            text_row(
                ui,
                width,
                t(
                    language,
                    "Resolve conflicting files in your editor, then stage.",
                    "请在编辑器中解决冲突文件，然后暂存。",
                ),
                FontId::new(11.5, fonts::regular()),
                palette.muted,
                None,
            );
        }
    }
}

/// Selected-file heading, discard confirmation and selected-file diff: three folds registered on
/// every frame of the Changes view (even when `state.selected` becomes `None`). Each keeps painting
/// its last body while its height eases out, with closing controls disabled so fading buttons never
/// answer clicks.
fn draw_selected_section(ui: &mut Ui, state: &mut GitState, palette: Palette, language: Language, width: f32) {
    let full_width = ui.available_width();
    if state.selected.is_some() && state.selected != state.last_selected {
        // A closing preview may follow its own heading, never a different file's.
        state.last_diff = None;
        state.last_selected.clone_from(&state.selected);
    }
    if let Some(diff) = &state.diff
        && state
            .last_diff
            .as_ref()
            .is_none_or(|last| !Arc::ptr_eq(&last.text, &diff.text))
    {
        state.last_diff = Some(diff.clone());
    }

    let heading_open = state.selected.is_some();
    let mut close = false;
    let heading = fold_body(
        ui,
        Id::unique("git-selected-heading"),
        heading_open,
        full_width,
        0.0,
        true,
        |ui| {
            if !heading_open {
                ui.disable();
            }
            let Some(selected) = &state.last_selected else {
                return;
            };
            ui.add_space(10.0);
            let label = if selected.side == DiffSide::Index {
                match language {
                    Language::Chinese => format!("已暂存 · {}", selected.path),
                    Language::English => format!("Staged · {}", selected.path),
                }
            } else {
                match language {
                    Language::Chinese => format!("工作树 · {}", selected.path),
                    Language::English => format!("Working tree · {}", selected.path),
                }
            };
            text_row(
                ui,
                width,
                &label,
                FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
                palette.muted,
                Some(18.0),
            );
            ui.add_space(4.0);
            action_row(ui, width, |ui| {
                close = small_button(
                    ui,
                    t(language, "Back to files", "返回文件"),
                    ButtonKind::Secondary,
                    palette,
                );
                if selected.side.discardable()
                    && small_button(ui, t(language, "Discard", "放弃改动"), ButtonKind::Danger, palette)
                {
                    state.confirm_discard = Some(selected.path.clone());
                }
            });
        },
    );
    if close {
        state.close_file();
    }
    if heading.is_none() {
        state.last_selected = None;
    }

    let discard_open = state.confirm_discard.is_some();
    if discard_open && state.confirm_discard != state.last_discard_path {
        state.last_discard_path.clone_from(&state.confirm_discard);
    }
    let mut discard = None;
    let confirmation = fold_body(
        ui,
        Id::unique("git-confirm-discard"),
        discard_open,
        full_width,
        0.0,
        true,
        |ui| {
            if !discard_open {
                ui.disable();
            }
            let Some(path) = &state.last_discard_path else {
                return;
            };
            ui.add_space(4.0);
            let warning = match language {
                Language::Chinese => {
                    format!("放弃对 {path} 的改动吗？此操作无法撤销。")
                }
                Language::English => {
                    format!("Discard changes to {path}? This cannot be undone.")
                }
            };
            text_row(
                ui,
                width,
                &warning,
                FontId::new(12.0, fonts::regular()),
                palette.soft,
                Some(18.0),
            );
            action_row(ui, width, |ui| {
                if small_button(ui, t(language, "Discard", "放弃改动"), ButtonKind::Danger, palette) {
                    discard = Some(path.clone());
                }
                if small_button(ui, t(language, "Cancel", "取消"), ButtonKind::Secondary, palette) {
                    state.confirm_discard = None;
                }
            });
        },
    );
    if confirmation.is_none() {
        state.last_discard_path = None;
    }
    if let Some(path) = discard {
        state.dispatch(ui.ctx(), move |git| git.discard(&path));
    }

    // One stable fold region for the selected diff so clearing `selected` or switching files keeps
    // the fold registered and keeps painting the last diff until its fold ends.
    let diff_open = state.diff.is_some();
    let shown_diff = state.diff.as_ref().or(state.last_diff.as_ref());
    let body = fold_body(
        ui,
        Id::unique("git-file-diff"),
        diff_open,
        full_width,
        0.0,
        true,
        |ui| {
            if !diff_open {
                ui.disable();
            }
            let Some(diff) = shown_diff else {
                return;
            };
            ui.add_space(6.0);
            if diff_open {
                let entry = match &state.selected {
                    Some(selected) => motion::appear(
                        ui.ctx(),
                        Id::unique(("git-diff-enter", selected.path.as_str(), selected.side, diff.text.len())),
                    ),
                    None => 1.0,
                };
                ui.multiply_opacity(entry);
                if entry <= 0.0 {
                    ui.disable();
                }
            }
            patch_block(ui, diff, width, palette, language);
        },
    );
    if body.is_none() {
        state.last_diff = None;
    }
}

fn draw_history(ui: &mut Ui, state: &mut GitState, palette: Palette, language: Language) {
    let width = review::width(ui.available_width());
    if state.commits.is_empty() {
        text_row(
            ui,
            width,
            t(language, "No commits yet.", "还没有提交。"),
            FontId::new(12.5, fonts::regular()),
            palette.muted,
            None,
        );
        return;
    }
    if let Some(hash) = state.selected_commit.as_deref()
        && let Some(commit) = state.commits.iter().find(|c| c.hash == hash)
    {
        let back = review::row(ui, 28.0);
        let caption = format!("‹  {}   ·   {}", t(language, "History", "历史"), commit.short);
        let close = widgets::button_at(
            ui,
            back,
            &caption,
            ButtonKind::Secondary,
            Id::unique("git-history-back"),
            palette,
        );
        text_row(
            ui,
            width,
            &commit.subject,
            FontId::new(13.0, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            Some(19.0),
        );
        text_row(
            ui,
            width,
            &format!("{}    ·    {}", commit.author, commit.when),
            FontId::new(11.5, fonts::regular()),
            palette.muted,
            Some(17.0),
        );
        if let Some(diff) = &state.commit_diff {
            let alpha = motion::appear(ui.ctx(), Id::unique(("commit-patch", hash)));
            ui.scope(|ui| {
                ui.multiply_opacity(alpha);
                patch_block(ui, diff, width, palette, language);
            });
        }
        if close {
            state.selected_commit = None;
            state.commit_diff = None;
        }
        ui.add_space(10.0);
    }
    review::section(
        ui,
        t(language, "Recent commits", "最近提交"),
        state.commits.len(),
        palette,
    );
    let mut choose: Option<usize> = None;
    let hash_width = state
        .commits
        .iter()
        .max_by_key(|c| c.short.len())
        .map_or(0.0, |c| review::badge_width(ui, &c.short));
    for (index, outer) in visible_rows(ui, state.commits.len(), review::ROW_HEIGHT) {
        let commit = &state.commits[index];
        let rect = review::inset(outer);
        let response = ui.interact(rect, Id::unique(("git-commit-row", &commit.hash)), Sense::click());
        let selected = state.selected_commit.as_deref() == Some(commit.hash.as_str());
        review::timeline(
            ui,
            &response,
            selected,
            index == 0,
            index + 1 == state.commits.len(),
            palette,
        );
        let painter = ui.painter_at(rect);
        let (_, mut subject) = review::timeline_columns(rect);
        let hash_width = hash_width.min(subject.width() * 0.5);
        let hash = review::take_left(&mut subject, hash_width, review::GAP);
        review::badge(&painter, hash, &commit.short, palette.violet);
        let title = widgets::truncated_line(
            ui.ctx(),
            &commit.subject,
            FontId::new(12.5, fonts::regular()),
            palette.ink,
            subject.width(),
        );
        review::label(&painter, subject, egui::Align::Min, title);
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::Button, response.enabled(), selected, &commit.subject)
        });
        let clicked = response.clicked();
        response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(format!(
                "{} · {} · {}\n{}",
                commit.short, commit.author, commit.when, commit.subject
            ));
        if clicked {
            choose = Some(index);
        }
    }
    if let Some(index) = choose {
        if state.selected_commit.as_deref() == Some(state.commits[index].hash.as_str()) {
            state.selected_commit = None;
            state.commit_diff = None;
        } else {
            state.show_commit(index);
        }
    }
}

struct RowButton<'a> {
    label: &'a str,
    kind: ButtonKind,
    font: FontId,
    width: f32,
}

impl<'a> RowButton<'a> {
    fn new(ui: &Ui, label: &'a str, kind: ButtonKind, size: f32) -> Self {
        let font = FontId::new(size, fonts::regular());
        let width = widgets::button_label_width(ui.ctx(), label, font.clone());
        Self {
            label,
            kind,
            font,
            width,
        }
    }

    fn draw(&self, ui: &Ui, slot: Rect, id: Id, enabled: bool, palette: Palette) -> bool {
        let response = ui.interact_enabled(slot, id, Sense::click(), enabled);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, response.enabled(), self.label));
        if response.gained_focus() {
            widgets::scroll_to_me_now(&response, egui::Align::Center);
        }
        let ink = widgets::paint_button(ui, slot, &response, self.kind, palette);
        let label = widgets::truncated_line(
            ui.ctx(),
            self.label,
            self.font.clone(),
            Color32::WHITE,
            slot.width() - 4.0,
        );
        let pos = widgets::ink_centered_top(&label, slot.center().x - label.size().x * 0.5, slot.center().y);
        ui.painter_at(slot).galley_with_override_text_color(pos, label, ink);
        response.enabled() && response.on_hover_cursor(CursorIcon::PointingHand).clicked()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum RefKind {
    Local,
    Remote,
}

#[derive(Clone, Copy)]
struct Removal {
    kind: RefKind,
    index: usize,
    open: bool,
}

impl Removal {
    fn id(self) -> Id {
        Id::unique(("git-remove", self.kind, self.index))
    }
}

fn draw_refs(ui: &mut Ui, state: &mut GitState, kind: RefKind, palette: Palette, language: Language) {
    let remote = kind == RefKind::Remote;
    let (names, active, title, mark, remove) = if remote {
        (
            &state.remotes,
            &state.remote,
            t(language, "Remotes", "远程"),
            t(language, "Push target", "推送目标"),
            t(language, "Remove", "移除"),
        )
    } else {
        (
            &state.branches,
            &state.branch,
            t(language, "Local branches", "本地分支"),
            t(language, "current", "当前"),
            t(language, "Delete", "删除"),
        )
    };
    review::section(ui, title, names.len(), palette);
    let width = review::width(ui.available_width());
    if names.is_empty() {
        if remote {
            text_row(
                ui,
                width,
                t(
                    language,
                    "Add a remote to fetch and push.",
                    "添加远程仓库后即可抓取和推送。",
                ),
                FontId::new(12.0, fonts::regular()),
                palette.faint,
                Some(18.0),
            );
        }
        return;
    }
    let switch = RowButton::new(ui, t(language, "Switch", "切换"), ButtonKind::Quiet, 11.0);
    let delete = RowButton::new(ui, remove, ButtonKind::Danger, 11.0);
    let badge = review::badge_width(ui, mark);
    let actions = delete.width + if remote { 0.0 } else { switch.width + FORM_GAP };
    let leading = review::NODE_SIZE + review::GAP;
    let name_min = leading + 4.0 * 12.5 + review::GAP;
    let inner_width = (width - 2.0 * review::ITEM_PAD).max(0.0);
    let stacked = inner_width < name_min + actions + if remote { badge + review::GAP } else { 0.0 };
    let height = review::ROW_HEIGHT * if stacked { 2.0 } else { 1.0 };
    let pending = state.removal.filter(|p| p.kind == kind && p.index < names.len());
    // Split only around the active confirmation. It belongs immediately below its target,
    // even for a branch list much taller than the viewport.
    let split = pending.map_or(names.len(), |p| p.index + 1);
    let mut change = None;
    let mut request = None;
    let mut confirmed = None;
    for range in [0..split, split..names.len()] {
        let start = range.start;
        for (offset, outer) in visible_rows(ui, range.len(), height) {
            let index = start + offset;
            let name = &names[index];
            let current = name == active;
            let id = ui.make_persistent_id(("git-ref", kind, name));
            let row = review::inset(outer);
            let response = ui.interact(row, id, Sense::hover());
            widgets::paint_selection_row(ui, row, &response, current, palette, palette.select);
            let painter = ui.painter_at(row);
            let mut line = review::item(row);
            if stacked {
                line.max.y = line.top() + review::ROW_HEIGHT;
            }
            let mut buttons = line;
            if stacked {
                buttons = buttons.translate(Vec2::new(0.0, review::ROW_HEIGHT));
            }
            buttons = buttons.shrink2(Vec2::new(0.0, 3.0));
            let show_actions = remote || !current;
            if show_actions {
                let limit = if remote {
                    buttons.width()
                } else {
                    ((buttons.width() - FORM_GAP) * 0.5).max(0.0)
                };
                let last = review::take_right(&mut buttons, delete.width.min(limit), FORM_GAP);
                if delete.draw(ui, last, id.with("remove"), true, palette) {
                    request = Some(Removal {
                        kind,
                        index,
                        open: !pending.is_some_and(|p| p.index == index && p.open),
                    });
                }
                if !remote {
                    let first = review::take_right(&mut buttons, switch.width, FORM_GAP);
                    if switch.draw(ui, first, id.with("switch"), true, palette) {
                        change = Some(name.clone());
                    }
                }
                if !stacked {
                    line.max.x = buttons.right();
                }
            }
            let dot = review::take_left(&mut line, review::NODE_SIZE, review::GAP);
            painter.circle_filled(
                dot.center(),
                3.0_f32.min(dot.width() * 0.5),
                if current { palette.ok } else { palette.edge },
            );
            if current {
                let target = if stacked
                    && (!remote || (line.width() < badge + name_min - leading && buttons.width() >= badge))
                {
                    &mut buttons
                } else {
                    &mut line
                };
                let slot = review::take_right(target, badge, review::GAP);
                review::badge(&painter, slot, mark, palette.ok);
            }
            let font = FontId::new(
                12.5,
                if current {
                    fonts::named(fonts::SEMIBOLD)
                } else {
                    fonts::regular()
                },
            );
            let label = widgets::truncated_line(
                ui.ctx(),
                name,
                font,
                if current { palette.ink } else { palette.soft },
                line.width(),
            );
            if label.elided || current {
                response.on_hover_text(if current {
                    format!("{name} · {mark}")
                } else {
                    name.clone()
                });
            }
            review::label(&painter, line, egui::Align::Min, label);
        }
        if start == 0
            && let Some(pending) = pending
        {
            let name = &names[pending.index];
            let mut cancel = false;
            let body = fold_body(ui, pending.id(), pending.open, ui.available_width(), 0.0, true, |ui| {
                if !pending.open {
                    ui.disable();
                }
                let sentence = match (kind, language) {
                    (RefKind::Remote, Language::Chinese) => format!("移除远程 {name} 吗？跟踪分支将失去对应的远程。"),
                    (RefKind::Remote, Language::English) => {
                        format!("Remove remote {name}? Tracking branches are left without a remote.")
                    }
                    (RefKind::Local, Language::Chinese) => format!("删除 {name} 吗？只能删除已合并的分支。"),
                    (RefKind::Local, Language::English) => {
                        format!("Delete {name}? Only merged branches can be deleted.")
                    }
                };
                text_row(
                    ui,
                    width,
                    &sentence,
                    FontId::new(12.0, fonts::regular()),
                    palette.soft,
                    Some(18.0),
                );
                action_row(ui, width, |ui| {
                    if small_button(ui, remove, ButtonKind::Danger, palette) {
                        confirmed = Some(name.clone());
                    }
                    cancel = small_button(ui, t(language, "Cancel", "取消"), ButtonKind::Secondary, palette);
                });
            });
            if cancel {
                state.removal = Some(Removal { open: false, ..pending });
            }
            if !pending.open && body.is_none() {
                state.removal = None;
            }
        }
    }
    if let Some(request) = request {
        motion::fraction(ui.ctx(), request.id().with("progress"), 0.0);
        state.removal = Some(request);
    } else if let Some(branch) = change {
        state.dispatch(ui.ctx(), move |git| git.switch_branch(&branch));
    } else if let Some(name) = confirmed {
        state.dispatch(ui.ctx(), move |git| match kind {
            RefKind::Remote => git.remove_remote(&name),
            RefKind::Local => git.delete_branch(&name),
        });
    }
}

fn draw_branches(ui: &mut Ui, state: &mut GitState, palette: Palette, language: Language) {
    draw_refs(ui, state, RefKind::Local, palette, language);
    ui.add_space(review::GAP);
    if field_action(
        ui,
        Field::new(
            "git-new-branch",
            &mut state.new_branch,
            t(language, "New branch name", "新分支名称"),
        ),
        None,
        t(language, "Create & switch", "创建并切换"),
        true,
        palette,
    ) {
        state.dispatch(ui.ctx(), GitState::create_branch);
    }
    ui.add_space(12.0);
    draw_refs(ui, state, RefKind::Remote, palette, language);
    ui.add_space(review::GAP);
    if field_action(
        ui,
        Field::new("git-remote-url", &mut state.new_remote_url, "URL"),
        Some(Field::new(
            "git-remote-name",
            &mut state.new_remote,
            t(language, "Remote name", "远程名称"),
        )),
        t(language, "Add", "添加"),
        true,
        palette,
    ) {
        state.dispatch(ui.ctx(), GitState::add_remote);
    }
}

struct Field<'a> {
    id: Id,
    value: &'a mut String,
    hint: &'static str,
}

impl<'a> Field<'a> {
    fn new(id: &'static str, value: &'a mut String, hint: &'static str) -> Self {
        Self {
            id: Id::unique(id),
            value,
            hint,
        }
    }

    fn min_width(&self, ui: &Ui) -> f32 {
        label_width(ui, self.hint, 12.5).ceil().max(56.0) + 2.0 * (f32::from(FIELD_INSET) + 1.0)
    }

    fn draw(self, ui: &mut Ui, rect: Rect, palette: Palette) -> bool {
        let frame = egui::Frame::new()
            .fill(palette.fill)
            .corner_radius(FIELD_RADIUS)
            .inner_margin(egui::Margin::symmetric(FIELD_INSET, 0))
            .stroke(Stroke::new(1.0, palette.hair));
        let mut field = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        field.spacing_mut().interact_size.y = rect.height();
        let response = field.add(
            TextEdit::singleline(self.value)
                .id(self.id)
                .hint_text(self.hint)
                .font(FontId::new(12.5, fonts::regular()))
                .align(egui::Align2::LEFT_CENTER)
                .text_center_y(widgets::ink_center_y)
                .desired_width(rect.width())
                .min_size(rect.size())
                .frame(frame),
        );
        widgets::focus_ring(ui, self.id, rect, FIELD_RADIUS, response.has_focus(), palette);
        !self.value.trim().is_empty()
    }
}

/// Content determines the breakpoints. The editor and submit IDs survive all reflows.
fn field_action(
    ui: &mut Ui,
    main: Field<'_>,
    prefix: Option<Field<'_>>,
    label: &str,
    enabled: bool,
    palette: Palette,
) -> bool {
    let submit = RowButton::new(ui, label, ButtonKind::Primary, 12.0);
    let mut row = review::row(ui, FIELD_HEIGHT);
    let mut ready = enabled;
    let min = main.min_width(ui);
    if let Some(prefix) = prefix {
        let width = prefix.min_width(ui);
        let mut slot = row;
        if row.width() >= width + 2.0 * FORM_GAP + min.max(width) + submit.width {
            slot.max.x = slot.left() + width;
            row.min.x = slot.right() + FORM_GAP;
        } else {
            row = review::row(ui, FIELD_HEIGHT);
        }
        ready &= prefix.draw(ui, slot, palette);
    }
    let button = if row.width() >= min + FORM_GAP + submit.width {
        review::take_right(&mut row, submit.width, FORM_GAP)
    } else {
        let mut next = review::row(ui, FIELD_HEIGHT);
        review::take_right(&mut next, submit.width, 0.0)
    };
    let id = main.id.with("submit");
    ready &= main.draw(ui, row, palette);
    submit.draw(ui, button, id, ready, palette)
}

fn draw_worktrees(
    ui: &mut Ui,
    state: &mut GitState,
    palette: Palette,
    worktrees_root: &Path,
    in_use: &[barehand_core::session::SessionMeta],
    outcome: &mut Option<GitOutcome>,
    language: Language,
) {
    let width = review::width(ui.available_width());
    text_row(
        ui,
        width,
        t(
            language,
            "Parallel conversations sharing a folder can overlap. A worktree isolates files and the Git index while sharing repository history.",
            "共用同一文件夹的并行对话可能互相干扰。工作树隔离文件与 Git 索引，同时共享仓库历史。",
        ),
        FontId::new(11.5, fonts::regular()),
        palette.faint,
        None,
    );
    ui.add_space(6.0);
    review::section(ui, t(language, "Worktrees", "工作树"), state.worktrees.len(), palette);
    let mut open = None;
    let mut confirm = None;
    for worktree in &state.worktrees {
        let label = if worktree.detached || worktree.branch.is_empty() {
            t(language, "Detached HEAD", "游离 HEAD")
        } else {
            worktree.branch.as_str()
        };
        let border = if worktree.current {
            palette.ok.gamma_multiply(0.45)
        } else {
            palette.hair
        };
        let (rect, mut top, path_slot) = review::two_line_card(ui, palette, border);
        let painter = ui.painter_at(rect);
        if worktree.current {
            let mark = t(language, "current", "当前");
            let slot = review::take_right(&mut top, review::badge_width(ui, mark), review::GAP);
            review::badge(&painter, slot, mark, palette.ok);
        }
        let title = widgets::truncated_line(
            ui.ctx(),
            label,
            FontId::new(12.5, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            top.width(),
        );
        review::label(&painter, top, egui::Align::Min, title);
        let path = worktree.path.to_string_lossy();
        review::path(&painter, path_slot, &path, palette);
        ui.interact(rect, ui.scope_id().with(&worktree.path), Sense::hover())
            .on_hover_text(format!("{label}\n{path}"));
        action_row(ui, width, |ui| {
            if small_button(
                ui,
                t(language, "Open project", "打开项目"),
                ButtonKind::Secondary,
                palette,
            ) {
                open = Some(worktree.path.clone());
            }
            if !worktree.current && small_button(ui, t(language, "Remove", "移除"), ButtonKind::Danger, palette) {
                confirm = Some(worktree.path.clone());
            }
        });
        ui.add_space(8.0);
    }
    if let Some(path) = open {
        *outcome = Some(GitOutcome::OpenProject(path));
    }
    if let Some(path) = confirm {
        state.confirm_worktree = Some(path);
    }
    if let Some(path) = state.confirm_worktree.clone() {
        let label = state
            .worktrees
            .iter()
            // The confirmation path is copied directly from this snapshot.
            .find(|worktree| worktree.path == path)
            .map(|worktree| {
                if worktree.branch.is_empty() {
                    t(language, "the detached worktree", "游离工作树").to_owned()
                } else {
                    match language {
                        Language::Chinese => format!("工作树 {}", worktree.branch),
                        Language::English => format!("the {} worktree", worktree.branch),
                    }
                }
            })
            .unwrap_or_else(|| t(language, "this worktree", "此工作树").to_owned());
        let sentence = match language {
            Language::Chinese => format!("移除 {label} 吗？只有干净且没有对话的工作树才能移除；分支会保留。"),
            Language::English => format!(
                "Remove {label}? Only a clean worktree without conversations can be removed; \
                 the branch is kept."
            ),
        };
        text_row(
            ui,
            width,
            &sentence,
            FontId::new(11.5, fonts::regular()),
            palette.soft,
            Some(18.0),
        );
        action_row(ui, width, |ui| {
            if small_button(ui, t(language, "Remove", "移除"), ButtonKind::Danger, palette) {
                let protected: Vec<_> = in_use.iter().map(|meta| PathBuf::from(&meta.cwd)).collect();
                state.dispatch(ui.ctx(), move |git| git.remove_worktree(&path, &protected));
            }
            if small_button(ui, t(language, "Cancel", "取消"), ButtonKind::Secondary, palette) {
                state.confirm_worktree = None;
            }
        });
        ui.add_space(8.0);
    }
    if field_action(
        ui,
        Field::new(
            "git-new-worktree",
            &mut state.new_worktree,
            t(language, "New worktree branch", "新工作树分支"),
        ),
        None,
        t(language, "Create worktree", "创建工作树"),
        true,
        palette,
    ) {
        let parent = worktrees_root.to_owned();
        state.dispatch(ui.ctx(), move |git| git.created_worktree = git.create_worktree(&parent));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finish_write(state: &mut GitState, cwd: &Path) -> WriteResult {
        let start = Instant::now();
        loop {
            if let Some(result) = state.poll_write(Some(cwd)) {
                return result;
            }
            assert!(start.elapsed() < BUDGET, "Git action timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn gh_is_launched_by_its_executable_name_inside_the_repository() {
        let path = Path::new(r"C:\two words");
        let command = command_for(path, &["pr", "view"], "GitHub CLI (gh)", &[]);
        assert_eq!(command.get_program(), "gh");
        assert_eq!(command.get_current_dir(), Some(path));
        assert!(command.get_args().eq(["pr", "view"]));
    }

    #[test]
    fn a_git_write_does_not_block_or_publish_into_a_different_repository() {
        let mut state = GitState::default();
        let ctx = egui::Context::default();
        let here = Path::new(r"C:\here");
        let there = Path::new(r"C:\there");
        state.at(here);
        state.chosen.insert("same.txt".into());
        let (release, wait) = std::sync::mpsc::channel();
        state.dispatch(&ctx, move |panel| {
            wait.recv_timeout(BUDGET).unwrap();
            panel.branch = "old repository".into();
        });
        assert!(state.busy());
        assert!(state.poll_write(Some(here)).is_none());
        state.ensure_context(Some(there));
        state.dispatch(&ctx, |_| panic!("a second write must not overlap the first"));
        release.send(()).unwrap();
        assert!(matches!(finish_write(&mut state, there), WriteResult::Done));
        assert_eq!(state.cwd(), Some(there));
        assert!(state.branch.is_empty() && state.chosen.is_empty());
        assert!(state.needs_refresh && !state.busy());
    }

    #[test]
    fn quick_cached_uses_a_dedicated_thread_and_delivers_without_a_queue() {
        let mut state = GitState::default();
        state.at(Path::new(r"C:\barehand-nonexistent-quick-cwd"));
        let ctx = egui::Context::default();
        let first = state.quick_cached(&ctx);
        assert_eq!(first.kind, QuickKind::Hint);
        assert!(state.quick_read.is_some());
        state.ensure_context(Some(Path::new(r"C:\barehand-nonexistent-next-cwd")));
        assert!(state.quick_read.as_ref().unwrap().cancelled());
        let deadline = Instant::now() + Duration::from_secs(10);
        let action = loop {
            let next = state.quick_cached(&ctx);
            if state.quick_read.is_none() && state.quick.is_some() {
                break next;
            }
            assert!(Instant::now() < deadline, "quick probe did not land without a Queue");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(action.kind, QuickKind::Hint);
        assert!(state.quick_read.is_none());
    }

    #[test]
    fn rejected_quick_commit_keeps_its_own_message_until_committed_or_rebound() {
        let Some(root) = temp_repo("quick-retry") else { return };
        std::fs::write(
            root.join("tracked.txt"),
            "new
",
        )
        .unwrap();
        let lock = root.join(".git/HEAD.lock");
        std::fs::write(&lock, "").unwrap();
        let mut state = GitState::default();
        state.ensure_context(Some(&root));
        state.message = "staged only".into();
        let action = quick_probe(&root, &barehand_core::CancelToken::new());
        let ctx = egui::Context::default();
        let draft = "  new explanation  ";
        state.dispatch_quick(&ctx, action, draft.into());
        assert!(matches!(finish_write(&mut state, &root), WriteResult::Failed(_)));
        assert_eq!(state.suggested_commit_message(Some("title")), draft);
        std::fs::remove_file(lock).unwrap();
        let action = quick_probe(&root, &barehand_core::CancelToken::new());
        state.dispatch_quick(&ctx, action, state.suggested_commit_message(None));
        assert!(matches!(finish_write(&mut state, &root), WriteResult::Notice(_)));
        assert_eq!(state.suggested_commit_message(Some("title")), "title");
        assert_eq!(state.message, "staged only");
        state.quick_message = draft.into();
        state.ensure_context(None);
        assert!(state.quick_message.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn quick_commit_works_without_ever_opening_the_workbench() {
        let Some(root) = temp_repo("closed-quick") else { return };
        std::fs::write(root.join("tracked.txt"), "a change\n").unwrap();
        let mut state = GitState::default();
        state.ensure_context(Some(&root));
        assert!(state.root.is_none());
        let action = quick_probe(&root, &barehand_core::CancelToken::new());
        assert_eq!(action.kind, QuickKind::Commit);
        state.dispatch_quick(&egui::Context::default(), action, "background commit".into());
        assert!(matches!(finish_write(&mut state, &root), WriteResult::Notice(_)));
        assert!(state.files.is_empty());
        assert_eq!(
            git(&root, &["log", "-1", "--format=%s"]).unwrap().trim(),
            "background commit"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn git_scroll_key_tracks_the_view_and_selected_diff() {
        let mut state = GitState::default();
        let changes = state.scroll_key();
        state.view = GitView::History;
        assert_ne!(changes, state.scroll_key());
        state.view = GitView::Changes;
        state.selected = Some(Selected {
            path: "one.rs".into(),
            side: DiffSide::Worktree,
        });
        let working = state.scroll_key();
        assert_ne!(changes, working);
        state.selected.as_mut().unwrap().side = DiffSide::Index;
        assert_ne!(working, state.scroll_key());
        state.selected.as_mut().unwrap().side = DiffSide::Worktree;
        assert_eq!(working, state.scroll_key());
        state.selected_commit = Some("commit-a".into());
        assert_eq!(working, state.scroll_key(), "History must not reset Changes");
        state.view = GitView::History;
        let history = state.scroll_key();
        state.selected = None;
        assert_eq!(history, state.scroll_key(), "Changes must not reset History");
        state.selected_commit = Some("commit-b".into());
        assert_ne!(history, state.scroll_key());
    }

    #[test]
    fn git_actions_button_toggles_its_popup() {
        assert!(menu_open_after_click(false, true), "a click opens a closed menu");
        assert!(!menu_open_after_click(true, true), "a click closes an open menu");
        assert!(
            menu_open_after_click(true, false),
            "an idle frame preserves the open state"
        );
        assert!(
            !menu_open_after_click(false, false),
            "an idle frame preserves the closed state"
        );
    }

    #[test]
    fn the_selected_side_tracks_conflicts_untracked_and_partial_staging() {
        let mut panel = GitState::default();
        panel.show_file(Selected {
            path: "x".into(),
            side: DiffSide::Worktree,
        });
        for (status, expected, discard) in [
            ("??", DiffSide::Untracked, true),
            ("AA", DiffSide::Conflict, false),
            ("MM", DiffSide::Worktree, true),
            ("M ", DiffSide::Index, false),
            ("MM", DiffSide::Index, false),
            (" M", DiffSide::Worktree, true),
        ] {
            panel.publish(GitCatalog {
                files: parse_status(&format!("{status} x\0")),
                ..Default::default()
            });
            let side = panel.selected.as_ref().unwrap().side;
            assert_eq!(side, expected);
            assert_eq!(side.discardable(), discard);
        }
    }

    #[test]
    fn changed_file_columns_keep_padding_and_hit_targets_separate() {
        for width in [0.0, 5.0, 20.0, 38.0, 60.0, 90.0, 120.0, 240.0, 430.0] {
            let row = Rect::from_min_size(Pos2::new(18.0, 10.0), Vec2::new(width, review::ROW_HEIGHT));
            for chip in [None, Some(60.0)] {
                let c = FileColumns::new(row, chip);
                let inner = review::item(row);
                for slot in [c.check, c.status, c.path].into_iter().chain(c.staged) {
                    assert!(inner.contains_rect(slot) && slot.width() >= 0.0, "{inner:?} {slot:?}");
                }
                assert!(row.contains_rect(c.check_hit) && row.contains_rect(c.path_hit));
                assert!(c.check_hit.right() <= c.path_hit.left());
                if let Some(chip) = c.staged {
                    assert!(c.path_hit.right() <= chip.left());
                    assert_eq!(row.right() - chip.right(), review::ITEM_PAD);
                }
                if width >= 120.0 {
                    assert_eq!(c.check.left() - row.left(), review::ITEM_PAD);
                    assert_eq!(c.status.left() - c.check.right(), review::GAP);
                    assert_eq!(c.path.left() - c.status.right(), review::GAP);
                }
            }
        }
    }

    #[test]
    fn history_rows_put_hash_and_subject_on_one_optical_midline() {
        use egui::Shape;

        let mut state = GitState::default();
        state.commits.push(CommitInfo {
            hash: "abcdef1234567890".into(),
            short: "abcdef1".into(),
            author: "Ada".into(),
            when: "now".into(),
            subject: "Fix the thing".into(),
        });
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw_history(ui, &mut state, Palette::dark(), Language::English);
        });
        output.textures_delta.clear();
        let mut hash = None;
        let mut subject = None;
        for shape in &output.shapes {
            let Shape::Text(text) = &shape.shape else {
                continue;
            };
            if text.galley.job.text == "abcdef1" {
                hash = Some(text);
            } else if text.galley.job.text == "Fix the thing" {
                subject = Some(text);
            }
        }
        let hash = hash.expect("hash was not painted");
        let subject = subject.expect("subject was not painted");
        let atlas = ctx.fonts(|fonts| fonts.image());
        let hash_axis = crate::test_support::text_axis(hash, &atlas, 1.0);
        let subject_axis = crate::test_support::text_axis(subject, &atlas, 1.0);
        assert!(
            (hash_axis - subject_axis).abs() <= 0.5,
            "hash midline {hash_axis}, subject midline {subject_axis}"
        );
    }

    #[test]
    fn git_actions_menu_rows_use_the_context_menu_metrics() {
        use egui::Shape;

        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::new();
        let mut row_height = 0.0;
        let mut row_left = 0.0;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(238.0);
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            row_left = ui.cursor().min.x;
            let _ = menu_item(ui, &mut icons, "down", "Fetch", Palette::dark());
            row_height = ui.min_rect().height();
        });
        output.textures_delta.clear();
        assert!((row_height - dropdown::MENU_ITEM_HEIGHT).abs() < 0.01);
        let glyph = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.job.text == "Fetch" => Some(text),
                _ => None,
            })
            .expect("menu label was not painted");
        assert_eq!(
            glyph.galley.job.sections[0].format.font_id.size,
            dropdown::MENU_ITEM_FONT
        );
        assert!((glyph.pos.x - (row_left + dropdown::MENU_ITEM_TEXT_X)).abs() < 0.01);
    }

    #[test]
    fn git_branch_icon_title_sync_and_overflow_share_the_head_axis() {
        use egui::Shape;

        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let palette = Palette::dark();
        let language = Language::English;
        let mut icons = IconCache::new();
        let mut state = GitState {
            root: Some(PathBuf::from("repo")),
            branch: "feature".into(),
            ..GitState::default()
        };
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            let _ = draw(ui, &mut state, Path::new(""), &[], &mut icons, palette, language);
        });
        output.textures_delta.clear();
        let row_center = workbench_header::TOP_INSET + workbench_header::ROW_HEIGHT * 0.5;
        let mut title = None;
        let mut sync = None;
        let mut icon_centers = Vec::new();
        for shape in &output.shapes {
            match &shape.shape {
                Shape::Text(text) if text.galley.job.text == "feature" => title = Some(text),
                Shape::Text(text) if text.galley.job.text == "No upstream" => sync = Some(text),
                Shape::Mesh(mesh) => {
                    let bounds = mesh.calc_bounds();
                    if (bounds.width() - 15.0).abs() < 0.1 && (bounds.height() - 15.0).abs() < 0.1 {
                        icon_centers.push(bounds.center().y);
                    }
                }
                _ => {}
            }
        }
        let title = title.expect("branch title was not painted");
        let sync = sync.expect("sync text was not painted");
        assert_eq!(title.galley.job.sections[0].format.font_id.size, 15.0);
        // 18 px left inset + 18 px icon slot + 8 px gap.
        assert!((title.pos.x - 44.0).abs() < 0.01, "{}", title.pos.x);
        let atlas = ctx.fonts(|f| f.image());
        for text in [title, sync] {
            let axis = crate::test_support::text_body(text, &atlas, 1.0).center().y;
            assert!((axis - row_center).abs() <= 0.51, "{}: {axis}", text.galley.text());
        }
        assert_eq!(icon_centers.len(), 3, "branch, overflow and refresh icons");
        for center in icon_centers {
            // Optical centering can shift an odd-size refresh mesh by half a pixel.
            assert!((center - row_center).abs() <= 0.51, "icon center {center}");
        }
        // The 24 px row still contains the ink of the larger title and the smaller sync label.
        for (text, label) in [(&title, "title"), (&sync, "sync")] {
            let ink = widgets::ink_bounds(&text.galley).translate(text.pos.to_vec2());
            assert!(
                ink.top() >= workbench_header::TOP_INSET,
                "{label} ink top {}",
                ink.top()
            );
            assert!(
                ink.bottom() <= workbench_header::TOP_INSET + workbench_header::ROW_HEIGHT,
                "{label} ink bottom {}",
                ink.bottom()
            );
        }
    }

    #[test]
    fn git_names_cannot_look_like_options() {
        assert!(valid_git_name("origin"));
        assert!(valid_git_name("main"));
        assert!(valid_git_name("feature/x"));
        assert!(!valid_git_name("--upload-pack=calc"));
        assert!(!valid_git_name("-x"));
        assert!(!valid_git_name("a b"));
        assert!(!valid_git_name("refs/heads/a:b"));
        assert!(!valid_git_name("a*"));
    }

    #[test]
    fn status_rows_include_renames_and_untracked_files() {
        let parsed = parse_status(" M src/a.rs\0?? new file.txt\0R  new.rs\0old.rs\0A  added.rs\0");
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].index, ' ');
        assert_eq!(parsed[0].worktree, 'M');
        assert_eq!(parsed[0].path, "src/a.rs");
        assert!(is_untracked(&parsed[1]));
        assert_eq!(parsed[2].path, "new.rs");
        assert_eq!(parsed[2].from.as_deref(), Some("old.rs"));
        assert!(is_staged(&parsed[2]));
        assert_eq!(status_code(&parsed[0]), "M");
        assert_eq!(status_code(&parsed[1]), "U");
    }

    #[test]
    fn commit_log_lines_keep_tabs_inside_the_subject() {
        let line = "4d5e6f\t4d5e6f0\tAda\t2 hours ago\tfixed\tthe thing\n";
        let commits = parse_log(line, MAX_LOG);
        assert_eq!(commits.len(), 1);
        let commit = &commits[0];
        assert_eq!(commit.hash, "4d5e6f");
        assert_eq!(commit.short, "4d5e6f0");
        assert_eq!(commit.subject, "fixed\tthe thing", "a tab inside the subject stays");
        assert_eq!(commit.author, "Ada");
    }

    #[test]
    fn untracked_files_are_not_reported_as_conflicts() {
        let untracked = parse_status("?? new.txt\0");
        assert!(!untracked.iter().any(conflicted));
        let conflict = parse_status("UU both.txt\0");
        assert!(conflict.iter().any(conflicted));
    }

    #[test]
    fn worktree_porcelain_keeps_spaces_and_detached_entries() {
        let text = "worktree C:/work/项目 main repo\0HEAD abc\0branch refs/heads/main\0\0\
                    worktree C:/work/side repo\0HEAD def\0detached\0\0\
                    worktree C:/work/bare\0bare\0\0";
        let parsed = parse_worktrees(text);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].path, PathBuf::from("C:/work/项目 main repo"));
        assert_eq!(parsed[0].branch, "main");
        assert!(!parsed[0].detached);
        assert!(parsed[1].path.ends_with("side repo"));
        assert_eq!(parsed[1].branch, "");
        assert!(parsed[1].detached);
    }

    /// A temporary repository. Its probes are the folder's, so its cache is discarded first.
    fn temp_repo(name: &str) -> Option<PathBuf> {
        if !Command::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?
            .success()
        {
            return None;
        }
        let root = crate::test_support::temp_dir(name);
        invalidate(&root);
        git(&root, &["init"]).ok()?;
        git(&root, &["config", "user.email", "test@example.com"]).ok()?;
        git(&root, &["config", "user.name", "Test User"]).ok()?;
        std::fs::write(root.join("tracked.txt"), "one\n").unwrap();
        git(&root, &["add", "--", "tracked.txt"]).ok()?;
        git(&root, &["commit", "-m", "first"]).ok()?;
        Some(root)
    }

    #[cfg(unix)]
    fn link_file(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn link_file(target: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }

    #[cfg(not(any(unix, windows)))]
    fn link_file(_: &Path, _: &Path) -> bool {
        false
    }

    #[cfg(unix)]
    fn link_directory(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn link_directory(target: &Path, link: &Path) -> bool {
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return true;
        }
        // Directory junctions need no developer-mode privilege, so the parent-link guard still has
        // a real reparse point to check on a stock Windows machine.
        Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(not(any(unix, windows)))]
    fn link_directory(_: &Path, _: &Path) -> bool {
        false
    }

    fn remove_link(link: &Path) {
        let _ = std::fs::remove_file(link);
        let _ = std::fs::remove_dir(link);
    }

    /// Queue the patch read the panel owes and wait for the worker, as the frame loop does.
    fn settle_patches(state: &mut GitState) {
        let mut queue = background::Queue::start(Arc::new(|| {})).unwrap();
        state.request_patches(&mut queue);
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Some(patches) = state.patches.take() {
                state.apply_patches(patches);
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("the patch read did not land");
    }

    #[test]
    fn git_entries_reject_escape_and_parent_links() {
        let Some(root) = temp_repo("git-entry") else {
            return;
        };
        assert!(git_entry(&root, "tracked.txt").is_ok());
        assert!(git_entry(&root, ".").is_ok());
        for raw in ["../outside", "folder/../../outside", "/tracked.txt", "bad\0name"] {
            assert!(git_entry(&root, raw).is_err(), "{raw:?} was accepted");
        }
        let absolute = root.join("tracked.txt");
        assert!(
            git_entry(&root, absolute.to_string_lossy().as_ref()).is_err(),
            "an absolute path is outside the selected repository entry"
        );

        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("keep.txt"), "keep\n").unwrap();
        let link = root.join("linkdir");
        if link_directory(&real, &link) {
            assert!(
                git_entry(&root, "linkdir").is_ok(),
                "the selected link itself is allowed"
            );
            assert_eq!(git_entry(&root, "linkdir/keep.txt").unwrap_err(), GIT_LINK_ERROR);
            assert_eq!(
                git_entry(&root, "linkdir/missing/keep.txt").unwrap_err(),
                GIT_LINK_ERROR
            );

            // Showing the link reads its target string, never the edited file behind it.
            let preview = describe(&root, "linkdir", DiffSide::Untracked, None).unwrap();
            // Windows can store a junction target with a namespace prefix absent from `real`.
            let target = std::fs::read_link(&link).unwrap();
            assert_eq!(preview.text.as_ref(), format!("+{}", target.display()));

            // Discarding another path below that link is refused before Git sees it.
            let mut state = GitState::default();
            state.at(&root);
            state.refresh();
            state.discard("linkdir/keep.txt");
            assert_eq!(state.error.as_deref(), Some(GIT_LINK_ERROR));
            assert_eq!(std::fs::read_to_string(real.join("keep.txt")).unwrap(), "keep\n");
            remove_link(&link);
        } else {
            eprintln!("skipping the parent-link check: this host did not permit a directory link");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn untracked_file_links_show_their_target_instead_of_contents() {
        let Some(root) = temp_repo("untracked-link") else {
            return;
        };
        std::fs::write(root.join("target.md"), "the target's private contents\n").unwrap();
        let link = root.join("link.md");
        if !link_file(Path::new("target.md"), &link) {
            eprintln!("skipping the untracked-link diff check: this host did not permit a file link");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let preview = describe(&root, "link.md", DiffSide::Untracked, None).unwrap();
        assert_eq!(preview.text.as_ref(), "+target.md");
        assert!(!preview.text.contains("private contents"));
        remove_link(&link);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discarding_an_untracked_link_keeps_its_target() {
        let Some(root) = temp_repo("untracked-link-discard") else {
            return;
        };
        let target = root.join("target.md");
        std::fs::write(&target, "independent edit\n").unwrap();
        let link = root.join("link.md");
        if !link_file(Path::new("target.md"), &link) {
            eprintln!("skipping the untracked-link discard check: this host did not permit a file link");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        assert!(state.files.iter().any(|file| file.path == "link.md"));
        state.discard("link.md");
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "independent edit\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discarding_a_retargeted_link_keeps_its_new_target_edit() {
        let Some(root) = temp_repo("retargeted-link") else {
            return;
        };
        std::fs::write(root.join("first.txt"), "first\n").unwrap();
        let target = root.join("second.txt");
        std::fs::write(&target, "original\n").unwrap();
        let link = root.join("current");
        if !link_file(Path::new("first.txt"), &link) {
            eprintln!("skipping the retargeted-link discard check: this host did not permit a file link");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        assert!(git(&root, &["add", "--", "first.txt", "second.txt", "current"]).is_ok());
        assert!(git(&root, &["commit", "-m", "links"]).is_ok());
        std::fs::remove_file(&link).unwrap();
        if !link_file(Path::new("second.txt"), &link) {
            eprintln!("skipping the retargeted-link discard check: the host refused the replacement link");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        std::fs::write(&target, "independent edit\n").unwrap();

        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(state.files.iter().any(|file| file.path == "current"));
        state.discard("current");
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "independent edit\n");
        assert_eq!(std::fs::read_link(&link).unwrap(), PathBuf::from("first.txt"));
        remove_link(&link);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// One probe answers everything the tab and the header chip need: no surface runs git itself.
    #[test]
    fn one_probe_answers_the_whole_repository() {
        let Some(root) = temp_repo("probe") else {
            return;
        };
        let catalog = probe(&root);
        assert_eq!(catalog.root.as_deref(), Some(root.as_path()), "{:?}", catalog.error);
        assert!(!catalog.branch.is_empty());
        assert!(catalog.branches().contains(&catalog.branch));
        assert_eq!(catalog.commits.len(), 1);
        assert_eq!(catalog.commits[0].subject, "first");
        assert!(!catalog.default_branch.is_empty() || catalog.branches().len() == 1);
        // The second read is the cache: a file created afterwards is not in its status yet.
        std::fs::write(root.join("after.txt"), "x").unwrap();
        let cached = probe(&root);
        assert!(
            cached.files.is_empty(),
            "the probe is cached until something invalidates it"
        );
        invalidate(&root);
        let fresh = probe(&root);
        assert_eq!(fresh.files.len(), 1);
        // A subfolder answers from the parent the process already probed.
        std::fs::create_dir_all(root.join("deep")).unwrap();
        let nested = probe(&root.join("deep"));
        assert_eq!(nested.root.as_deref(), Some(root.as_path()));
        assert_eq!(nested.branch, fresh.branch);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A branch whose name begins with a remote's name is a local branch, and the default branch
    /// is what the remote HEAD points at — its own short name is only `origin/HEAD`.
    #[test]
    fn local_branches_come_from_refs_heads_and_the_default_branch_from_the_remote_head() {
        let Some(root) = temp_repo("refs") else {
            return;
        };
        git(&root, &["remote", "add", "origin", "https://example.invalid/repo.git"]).unwrap();
        git(&root, &["branch", "original/fix"]).unwrap();
        git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        git(
            &root,
            &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"],
        )
        .unwrap();
        invalidate(&root);
        git(
            &root,
            &["remote", "add", "alternate", "https://example.invalid/other.git"],
        )
        .unwrap();
        git(&root, &["update-ref", "refs/remotes/alternate/wrong", "HEAD"]).unwrap();
        git(
            &root,
            &[
                "symbolic-ref",
                "refs/remotes/alternate/HEAD",
                "refs/remotes/alternate/wrong",
            ],
        )
        .unwrap();
        let catalog = probe(&root);
        let branches = catalog.branches();
        let mut panel = GitState::default();
        panel.publish(catalog.clone());
        assert_eq!(panel.branches, branches);
        assert!(branches.contains(&"original/fix".to_owned()), "{branches:?}");
        assert!(branches.contains(&catalog.branch), "{branches:?}");
        assert!(!branches.iter().any(|name| name == "origin/HEAD"), "{branches:?}");
        assert_eq!(catalog.default_branch, "main");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A run that overruns its budget must not leave the child holding its scratch output files
    /// (which the capture guard removes) or a repository lock.
    #[test]
    fn an_overrunning_child_is_killed_and_reaped_instead_of_being_orphaned() {
        let Ok(mut child) = Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            eprintln!("skipping the overrun check: this host has no ping");
            return;
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            child.try_wait().unwrap().is_none(),
            "the fixture child must still be running"
        );
        assert!(wait_bounded(&mut child, Duration::from_millis(50)).unwrap().is_none());
        assert!(
            child.try_wait().unwrap().is_some(),
            "an overrunning child must not outlive the call"
        );
    }

    /// The patch for the open selection is computed on the worker, and one for a selection the
    /// panel no longer holds is not published.
    #[test]
    fn a_background_read_answers_the_open_patch_and_ignores_a_retired_selection() {
        let Some(root) = temp_repo("read-patches") else {
            return;
        };
        std::fs::write(root.join("tracked.txt"), "two\n").unwrap();
        invalidate(&root);
        let selected = Selected {
            path: "tracked.txt".to_owned(),
            side: DiffSide::Worktree,
        };
        let (answered, result) = read_patches(&root, Some(&selected), None, None)
            .file
            .expect("the selected file is answered");
        assert_eq!(answered, selected);
        let diff = result.expect("a tracked file diffs");
        assert!(
            diff.text.contains("-one") && diff.text.contains("+two"),
            "{}",
            diff.text
        );

        let mut state = GitState::default();
        state.apply_patches(read_patches(&root, Some(&selected), None, None));
        assert!(
            state.diff.is_none(),
            "a selection the panel no longer holds is not answered"
        );
        state.selected = Some(selected.clone());
        state.apply_patches(read_patches(&root, Some(&selected), None, None));
        assert!(state.diff.as_ref() == Some(&diff));
        assert!(read_patches(&root, None, None, None).file.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A click chooses a file and a commit; the worker reads both patches, so no frame runs
    /// `git diff` or `git show`.
    #[test]
    fn patch_errors_survive_an_unrelated_success_and_released_reads_cannot_land() {
        let selected = Selected {
            path: "file.txt".into(),
            side: DiffSide::Worktree,
        };
        let mut state = GitState {
            selected: Some(selected.clone()),
            selected_commit: Some("hash".into()),
            ..Default::default()
        };
        state.apply_patches(ReadPatches {
            file: Some((selected.clone(), Err("file read failed".into()))),
            commit: Some(("hash".into(), Ok(trim_patch("visible".into())))),
        });
        assert_eq!(state.error.as_deref(), Some("file read failed"));
        assert!(state.commit_diff.is_some());
        let land = state.patches.fill();
        state.release_payloads();
        land(ReadPatches {
            file: Some((selected, Ok(trim_patch("late".into())))),
            commit: None,
        });
        state.collect();
        assert!(state.diff.is_none() && state.commit_diff.is_none());
        assert!(state.patch_wanted);
    }

    #[test]
    fn patch_views_share_text_and_clamp_on_unicode_boundaries() {
        let diff = trim_patch("😀".repeat(MAX_PATCH_CHARS + 1));
        assert!(diff.cut);
        assert_eq!(diff.text.chars().count(), MAX_PATCH_CHARS);
        assert!(Arc::ptr_eq(&diff.clone().text, &diff.text));
        assert!(!trim_patch("a".repeat(MAX_PATCH_CHARS)).cut);
        assert!(parse_status("😀\0?? \0R  path\0").is_empty());
    }

    #[test]
    fn a_clicked_file_and_commit_are_read_on_the_worker_not_in_the_click() {
        let Some(root) = temp_repo("click") else {
            return;
        };
        std::fs::write(root.join("tracked.txt"), "two\n").unwrap();
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        assert!(state.error.is_none(), "{:?}", state.error);
        state.show_file(Selected {
            path: "tracked.txt".into(),
            side: DiffSide::Worktree,
        });
        assert!(state.diff.is_none(), "the click itself reads nothing");
        state.show_commit(0);
        assert!(state.commit_diff.is_none());
        assert!(state.patch_wanted);

        let mut queue = background::Queue::start(Arc::new(|| {})).unwrap();
        state.request_patches(&mut queue);
        assert!(!state.patch_wanted, "the ask is queued once");
        state.request_patches(&mut queue);
        settle_patches(&mut state);
        assert!(
            state.diff.as_ref().is_some_and(|diff| diff.text.contains("+two")),
            "{:?}",
            state.error
        );
        assert!(
            state
                .commit_diff
                .as_ref()
                .is_some_and(|patch| patch.text.contains("first")),
            "{:?}",
            state.error
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Two asks for one repository are one read; a Git write in between supersedes the read that
    /// would answer from before the write.
    #[test]
    fn a_second_ask_for_the_same_repository_joins_the_read_in_flight() {
        let Some(root) = temp_repo("coalesce") else {
            return;
        };
        let mut state = GitState::default();
        state.at(&root);
        let mut queue = background::Queue::start(Arc::new(|| {})).unwrap();
        state.request(&mut queue);
        let first = state.page.ticket().expect("a read is queued");
        let key = state.reading.clone().expect("the read in flight is remembered");
        invalidate(&root.with_file_name("unrelated-repository"));
        state.request(&mut queue);
        assert!(!first.load(Ordering::Relaxed), "the same ask does not supersede it");
        assert_eq!(state.reading.as_ref(), Some(&key));
        invalidate(&root);
        state.request(&mut queue);
        assert!(first.load(Ordering::Relaxed), "a write supersedes the read in flight");
        assert_ne!(state.reading.as_ref(), Some(&key));
        let _ = std::fs::remove_dir_all(root);
    }

    /// The read that started last answers for a folder, an older one finishing late does not
    /// replace it, and one an invalidation dropped is not cached at all.
    #[test]
    fn an_older_read_never_replaces_a_newer_answer_and_an_invalidated_one_is_not_cached() {
        assert!(Cached::Reading(7).accepts(7), "a read replaces its own marker");
        assert!(!Cached::Reading(9).accepts(7), "a newer read is still in flight");
        assert!(!Cached::Ready(9, Arc::new(GitCatalog::default())).accepts(7));

        let Some(root) = temp_repo("in-flight") else {
            return;
        };
        let seq = READ_SEQ.fetch_add(1, Ordering::Relaxed);
        probes().catalogs.insert(root.clone(), Cached::Reading(seq));
        invalidate(&root);
        assert!(
            !probes().catalogs.contains_key(&root),
            "an invalidation drops the read in flight with the answer"
        );
        let _ = probe(&root);
        assert!(matches!(probes().catalogs.get(&root), Some(Cached::Ready(_, _))));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A repository nested in another answers for itself, and a write in either drops the
    /// answers that could describe it.
    #[test]
    fn a_write_in_a_nested_repository_drops_both_caches() {
        let Some(root) = temp_repo("nested") else {
            return;
        };
        let child = root.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let nested = git(&child, &["init"]).is_ok()
            && git(&child, &["config", "user.email", "test@example.com"]).is_ok()
            && git(&child, &["config", "user.name", "Test User"]).is_ok();
        if !nested {
            eprintln!("skipping the nested repository check: this host could not create one");
            let _ = std::fs::remove_dir_all(root);
            return;
        }
        std::fs::write(child.join("inner.txt"), "x\n").unwrap();
        git(&child, &["add", "--", "inner.txt"]).unwrap();
        git(&child, &["commit", "-m", "inner"]).unwrap();
        invalidate(&root);
        let parent = probe(&root);
        let inner = probe(&child);
        assert_eq!(parent.root.as_deref(), Some(root.as_path()));
        assert_eq!(
            inner.root.as_deref(),
            Some(child.as_path()),
            "the nested repository answers for itself"
        );
        // The parent's tree holds the child, so a write in the child invalidates both.
        invalidate(&child);
        assert!(!probes().catalogs.contains_key(&root));
        assert!(!probes().catalogs.contains_key(&child));
        let _ = (probe(&root), probe(&child));
        invalidate(&root);
        assert!(!probes().catalogs.contains_key(&root));
        assert!(!probes().catalogs.contains_key(&child));
        let _ = std::fs::remove_dir_all(root);
    }

    fn quick_state() -> GitState {
        GitState {
            root: Some(PathBuf::from("C:\\repo")),
            branch: "feature".into(),
            upstream: "origin/feature".into(),
            push_target: PushTarget {
                branch: "feature".into(),
                track: false,
            },
            remote: "origin".into(),
            default_branch: "main".into(),
            gh: true,
            web: Some("https://github.com/example/repo".into()),
            ..GitState::default()
        }
    }

    fn changed_file(path: &str) -> GitFile {
        GitFile {
            index: ' ',
            worktree: 'M',
            path: path.to_owned(),
            from: None,
        }
    }

    #[test]
    fn push_is_not_implicitly_redirected_to_the_branch_point() {
        let remotes = ["origin".to_owned(), "fork".to_owned()];
        let config = "branch.topic.remote\norigin\0branch.topic.merge\nrefs/heads/main\0";
        for (extra, remote, branch, track) in [
            ("", "origin", "topic", true),
            ("push.default\nupstream\0", "origin", "main", false),
            (
                "push.default\ntracking\0remote.pushdefault\nfork\0",
                "fork",
                "topic",
                false,
            ),
            (
                "remote.pushdefault\nfork\0branch.topic.pushremote\norigin\0",
                "origin",
                "topic",
                true,
            ),
        ] {
            let (name, target) = push_target("topic", &remotes, &format!("{config}{extra}"));
            assert_eq!(
                (name.as_str(), target.branch.as_str(), target.track),
                (remote, branch, track)
            );
        }
    }

    #[test]
    fn quick_actions_follow_the_branch_state() {
        assert_eq!(GitState::default().quick_action().kind, QuickKind::Hint);
        let mut state = quick_state();
        state.files.push(changed_file("src/a.rs"));
        let quick = state.quick_action();
        assert_eq!((quick.kind, quick.label), (QuickKind::CommitPush, "Commit & push"));
        state.remote.clear();
        let quick = state.quick_action();
        assert_eq!((quick.kind, quick.label), (QuickKind::Commit, "Commit"));

        let mut state = quick_state();
        state.behind = 2;
        let quick = state.quick_action();
        assert_eq!((quick.kind, quick.label), (QuickKind::Pull, "Pull"));
        state.ahead = 1;
        let quick = state.quick_action();
        assert_eq!((quick.kind, quick.label), (QuickKind::Hint, "Sync"));
        assert!(quick.hint.as_deref().is_some_and(|hint| hint.contains("diverged")));

        let mut state = quick_state();
        state.ahead = 3;
        assert_eq!(state.quick_action().kind, QuickKind::Push);
        state.ahead = 0;
        assert_eq!(state.quick_action().kind, QuickKind::CreatePr);
        state.pr_open = true;
        assert_eq!(state.quick_action().kind, QuickKind::ViewPr);
        state.branch = "main".into();
        state.pr_open = false;
        let quick = state.quick_action();
        assert_eq!(quick.kind, QuickKind::Hint);
        assert_eq!(quick.label, "Up to date");
    }

    #[test]
    fn quick_commit_stages_and_commits_everything() {
        let Some(root) = temp_repo("quick-commit") else {
            return;
        };
        std::fs::write(root.join("tracked.txt"), "two\n").unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        let quick = state.quick_action();
        assert_eq!(quick.kind, QuickKind::Commit, "{:?} {:?}", state.root, state.error);
        assert_eq!(quick.changes, 2);
        assert_eq!(state.suggested_commit_message(None), "Update tracked.txt, new.txt");
        assert_eq!(state.suggested_commit_message(Some("My title")), "My title");
        state.quick_message = "quick commit".into();
        let result = state.run_quick(QuickKind::Commit);
        assert_eq!(result.as_deref(), Ok("Committed"));
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(state.files.is_empty());
        assert!(
            git(&root, &["log", "-1", "--format=%s"])
                .unwrap()
                .contains("quick commit")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn quick_commit_never_stages_unmerged_entries_even_after_a_clean_probe() {
        let Some(root) = temp_repo("unmerged") else { return };
        let branch = head_branch(&root).unwrap();
        let change = |text: &str| {
            std::fs::write(root.join("tracked.txt"), text).unwrap();
            git(&root, &["commit", "-am", text]).unwrap();
        };
        git(&root, &["switch", "-c", "conflict"]).unwrap();
        change("theirs");
        git(&root, &["switch", &branch]).unwrap();
        change("ours");
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        state.quick_message = "keep this draft".into();
        assert!(git(&root, &["merge", "conflict"]).is_err());
        let index = || git(&root, &["ls-files", "--unmerged", "-z"]).unwrap();
        let before = index();
        assert!(!before.is_empty());
        let error = state.run_quick(QuickKind::Commit).unwrap_err();
        assert!(error.contains("tracked.txt"), "{error}");
        assert_eq!(state.quick_message, "keep this draft");
        assert_eq!(index(), before);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn stale_branch_or_push_target_stops_before_index_and_commit() {
        let Some(root) = temp_repo("stale-plan") else { return };
        git(&root, &["remote", "add", "origin", "../unused"]).unwrap();
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        std::fs::write(root.join("tracked.txt"), "edit").unwrap();
        let head = || git(&root, &["rev-parse", "HEAD"]).unwrap();
        let original = head();
        git(&root, &["remote", "add", "fork", "../unused"]).unwrap();
        git(&root, &["config", "remote.pushDefault", "fork"]).unwrap();
        state.quick_message = "quick".into();
        let error = state.run_quick(QuickKind::CommitPush).unwrap_err();
        assert!(error.contains("push target changed"), "{error}");
        assert!(git(&root, &["diff", "--cached", "--name-only"]).unwrap().is_empty());
        git(&root, &["add", "tracked.txt"]).unwrap();
        git(&root, &["switch", "-c", "other"]).unwrap();
        state.message = "staged".into();
        state.commit(CommitScope::Staged, false);
        assert!(state.error.as_deref().unwrap().contains("branch changed"));
        assert_eq!(state.message, "staged");
        assert_eq!(head(), original);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn local_git_status_stage_and_commit_work() {
        let Some(root) = temp_repo("local") else {
            return;
        };
        std::fs::write(root.join("tracked.txt"), "two\n").unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(state.files.len(), 2);
        state.show_file(Selected {
            path: "tracked.txt".into(),
            side: DiffSide::Worktree,
        });
        settle_patches(&mut state);
        assert!(state.diff.as_ref().is_some_and(|diff| diff.text.contains("-one")));
        state.chosen.insert("tracked.txt".into());
        state.chosen.insert("new.txt".into());
        state.update_index(true);
        assert!(state.files.iter().all(is_staged));
        state.message = "second".into();
        state.confirm_commit = true;
        state.commit(CommitScope::Staged, false);
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(state.files.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn discard_only_restores_the_worktree_and_selection_follows_the_index() {
        let Some(root) = temp_repo("partial-stage") else { return };
        let path = "tracked.txt";
        std::fs::write(root.join(path), "staged\n").unwrap();
        git(&root, &["add", "--", path]).unwrap();
        std::fs::write(root.join(path), "later\n").unwrap();
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        assert_eq!(
            FileSummary::count(&state.files),
            FileSummary {
                staged: 1,
                unstaged: 1,
                conflicts: false
            }
        );
        state.show_file(Selected {
            path: path.into(),
            side: DiffSide::Worktree,
        });
        state.discard(path);
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(std::fs::read_to_string(root.join(path)).unwrap().trim(), "staged");
        assert_eq!(git(&root, &["show", ":tracked.txt"]).unwrap().trim(), "staged");
        state.discard(path);
        assert!(state.error.is_some());
        state.show_file(Selected {
            path: path.into(),
            side: DiffSide::Index,
        });
        state.chosen.insert(path.into());
        state.update_index(false);
        assert_eq!(state.selected.as_ref().unwrap().side, DiffSide::Worktree);
        state.chosen.insert(path.into());
        state.update_index(true);
        assert_eq!(state.selected.as_ref().unwrap().side, DiffSide::Index);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn pathspec_input_is_literal_and_not_limited_by_create_process() {
        let Some(root) = temp_repo("long-pathspecs") else {
            return;
        };
        let mut state = GitState::default();
        state.at(&root);
        std::fs::create_dir(root.join("nested")).unwrap();
        for i in 0..300 {
            let path = format!("nested/未跟踪 [{i}] {}.txt", "a".repeat(100));
            std::fs::write(root.join(&path), "new").unwrap();
            state.chosen.insert(path);
        }
        state.refresh();
        assert_eq!(state.files.len(), 300);
        state.update_index(true);
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(FileSummary::count(&state.files).staged, 300);
        std::fs::write(root.join("untouched"), "other").unwrap();
        state.refresh();
        state.chosen.extend(state.files.iter().map(|f| f.path.clone()));
        state.update_index(false);
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(FileSummary::count(&state.files).staged, 0);
        assert!(root.join("untouched").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unstage_rename_keeps_the_worktree_and_clears_both_index_entries() {
        let Some(root) = temp_repo("unstage-rename") else {
            return;
        };
        let original = git(&root, &["ls-files"]).unwrap().lines().next().unwrap().to_owned();
        git(&root, &["mv", "--", &original, "moved.txt"]).unwrap();
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        state.show_file(Selected {
            path: "moved.txt".into(),
            side: DiffSide::Index,
        });
        let result = state.patch_read().unwrap()().file.unwrap().1.unwrap();
        assert!(
            result.text.contains("rename from") && result.text.contains("rename to moved.txt"),
            "{}",
            result.text
        );
        state.chosen.insert("moved.txt".into());
        state.update_index(false);
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(git(&root, &["diff", "--cached"]).unwrap().is_empty());
        assert!(root.join("moved.txt").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn remote_fetch_pull_push_stash_and_discard_work() {
        let Some(root) = temp_repo("remote") else {
            return;
        };
        let remote = std::env::temp_dir().join(format!("barehand-git-bare-{}", std::process::id()));
        let other = std::env::temp_dir().join(format!("barehand-git-other-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&remote);
        let _ = std::fs::remove_dir_all(&other);
        let remote_text = remote.to_string_lossy().into_owned();
        let other_text = other.to_string_lossy().into_owned();
        assert!(
            git(&root, &["init", "--bare", remote_text.as_str()]).is_ok(),
            "bare remote"
        );
        assert!(git(&root, &["remote", "add", "origin", remote_text.as_str()]).is_ok());
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(state.remotes, vec!["origin".to_owned()]);
        state.push();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(state.upstream.starts_with("origin/"), "upstream {:?}", state.upstream);
        let original = state.branch.clone();
        git(&root, &["switch", "-c", "topic", "--track", &state.upstream]).unwrap();
        state.refresh();
        assert_eq!(state.quick_action().to, "origin/topic");
        state.push();
        assert_eq!(state.upstream, "origin/topic");
        git(&root, &["switch", &original]).unwrap();
        state.refresh();

        assert!(
            git(&root, &["clone", remote_text.as_str(), other_text.as_str()]).is_ok(),
            "clone"
        );
        assert!(git(&other, &["config", "user.email", "test@example.com"]).is_ok());
        assert!(git(&other, &["config", "user.name", "Test User"]).is_ok());
        std::fs::write(other.join("other.txt"), "from other\n").unwrap();
        assert!(git(&other, &["add", "--", "other.txt"]).is_ok());
        assert!(git(&other, &["commit", "-m", "other"]).is_ok());
        assert!(git(&other, &["push"]).is_ok());
        state.fetch();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(state.behind >= 1, "behind {} ahead {}", state.behind, state.ahead);
        state.pull();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(root.join("other.txt").is_file());

        std::fs::write(root.join("tracked.txt"), "working\n").unwrap();
        state.refresh();
        state.stash();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(std::fs::read_to_string(root.join("tracked.txt")).unwrap().trim(), "one");
        assert_eq!(state.stashes, 1);
        state.pop_stash();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap().trim(),
            "working"
        );
        state.discard("tracked.txt");
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(std::fs::read_to_string(root.join("tracked.txt")).unwrap().trim(), "one");
        std::fs::write(root.join("scratch.txt"), "x\n").unwrap();
        state.refresh();
        state.discard("scratch.txt");
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(!root.join("scratch.txt").exists());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(remote);
        let _ = std::fs::remove_dir_all(other);
    }

    #[test]
    fn pull_request_urls_follow_the_supported_remotes() {
        assert_eq!(
            pull_request_web_url("git@github.com:owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert_eq!(
            pull_request_web_url("https://github.com/owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert_eq!(
            pull_request_web_url("ssh://git@github.com/owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert_eq!(
            pull_request_web_url("https://github.com:443/owner/repo").as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert_eq!(pull_request_web_url("C:\\work\\repo"), None);
        assert_eq!(pull_request_web_url("file:///c:/work/repo"), None);
        assert_eq!(
            pull_request_compare_url("https://github.com/owner/repo", "main", "feature/a"),
            "https://github.com/owner/repo/compare/main...feature%2Fa?expand=1"
        );
        assert_eq!(
            pull_request_url("Creating pull request\nhttps://github.com/owner/repo/pull/7\n").as_deref(),
            Some("https://github.com/owner/repo/pull/7")
        );
    }

    #[test]
    fn git_summary_prepares_a_pull_request_into_the_default_branch() {
        let Some(root) = temp_repo("pull-request") else {
            return;
        };
        git(&root, &["branch", "-m", "main"]).unwrap();
        git(&root, &["remote", "add", "origin", "https://github.com/owner/repo.git"]).unwrap();
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(state.remote, "origin");
        assert_eq!(state.default_branch, state.branch);
        assert_eq!(state.web.as_deref(), Some("https://github.com/owner/repo"));
        state.request_create_pr();
        assert!(
            state
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Create a branch")),
            "{:?}",
            state.error
        );
        state.new_branch = "feature/pr".into();
        state.create_branch();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(state.branch, "feature/pr");
        state.request_create_pr();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(state.confirm_pr);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn remotes_can_be_added_and_removed() {
        let Some(root) = temp_repo("remote-manage") else {
            return;
        };
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        assert!(state.error.is_none(), "{:?}", state.error);
        state.new_remote = "upstream".into();
        state.new_remote_url = "https://example.invalid/upstream.git".into();
        state.add_remote();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(state.remotes, vec!["upstream".to_owned()]);
        assert_eq!(
            git(&root, &["remote", "get-url", "upstream"]).unwrap().trim(),
            "https://example.invalid/upstream.git"
        );
        state.remove_remote("upstream");
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(state.remotes.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn branch_switches_notify_the_header_chip() {
        let Some(root) = temp_repo("branch-chip") else {
            return;
        };
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        let initial = state.branch.clone();
        assert!(!state.take_branch_changed());
        state.new_branch = "feature/header".into();
        state.create_branch();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(state.branch, "feature/header");
        assert!(state.take_branch_changed());
        assert!(!state.take_branch_changed());
        state.switch_branch(&initial);
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(state.branch, initial);
        assert!(state.take_branch_changed());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn worktrees_can_be_created_and_removed_without_deleting_the_branch() {
        let Some(root) = temp_repo("worktree") else {
            return;
        };
        let parent = std::env::temp_dir().join(format!("barehand-git-worktrees-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        let mut state = GitState::default();
        state.at(&root);
        state.refresh();
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(state.worktrees.iter().any(|worktree| worktree.current));
        state.new_worktree = "feature/one".into();
        let target = state.create_worktree(&parent).expect("create worktree");
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(target.is_dir());
        let created = state
            .worktrees
            .iter()
            .find(|worktree| worktree.branch == "feature/one")
            .expect("listed worktree");
        assert!(same_path(&created.path, &target));
        assert!(!created.current);
        assert!(
            git(&root, &["branch", "--list", "feature/one"])
                .unwrap()
                .contains("feature/one")
        );
        state.remove_worktree(&target, std::slice::from_ref(&target));
        assert!(
            state
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Move conversations")),
            "{:?}",
            state.error
        );
        assert!(target.is_dir());
        state.remove_worktree(&target, &[]);
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(!target.exists());
        assert!(
            git(&root, &["branch", "--list", "feature/one"])
                .unwrap()
                .contains("feature/one")
        );
        let _ = std::fs::remove_dir_all(&parent);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn large_status_lists_only_paint_the_viewport_but_summarize_the_entire_catalog() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let mut icons = IconCache::default();
        let mut state = GitState::default();
        let mut catalog = GitCatalog {
            files: (0..10_000)
                .map(|index| changed_file(&format!("file-{index}")))
                .collect(),
            ..Default::default()
        };
        catalog.files[9999].index = 'U';
        for expected in [true, false] {
            if !expected {
                catalog.files[9999].index = ' ';
            }
            state.publish(catalog.clone());
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(320.0);
                ui.spacing_mut().item_spacing.y = 4.0;
                let top = ui.cursor().min
                    + Vec2::new(
                        0.0,
                        review::OVERVIEW_HEIGHT + 4.0 + 9.0 + 9_000.0 * (review::ROW_HEIGHT + 4.0),
                    );
                ui.set_clip_rect(Rect::from_min_size(top, Vec2::new(320.0, 64.0)));
                draw_changes(ui, &mut state, &mut icons, Palette::dark(), Language::English);
                assert!(ui.min_rect().height() > 320_000.0);
            });
            output.textures_delta.clear();
            let paths: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text().starts_with("file-") => Some(text.galley.text()),
                    _ => None,
                })
                .collect();
            assert_eq!(paths, ["file-9000", "file-9001"]);
            assert_eq!(
                state.file_summary,
                Some(FileSummary {
                    staged: 0,
                    unstaged: 10_000,
                    conflicts: expected
                })
            );
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn remote_rows_share_trailing_actions_and_center_actual_ink_across_fallbacks() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for language in [Language::English, Language::Chinese] {
                let ctx = egui::Context::default();
                fonts::install(&ctx);
                ctx.set_pixels_per_point(scale);
                theme::apply(&ctx, true);
                motion::set_enabled(&ctx, false);
                let first = "My项目/typography";
                let mut state = GitState {
                    remotes: vec![first.into(), "very-long-remote-name".repeat(8)],
                    remote: first.into(),
                    ..Default::default()
                };
                let output = ctx.run_ui(Default::default(), |ui| {
                    ui.set_width(400.0);
                    draw_refs(ui, &mut state, RefKind::Remote, Palette::dark(), language);
                });
                let atlas = ctx.fonts(|f| f.image());
                let mut right = Vec::new();
                let mut axes = Vec::new();
                for shape in &output.shapes {
                    if let egui::Shape::Text(txt) = &shape.shape {
                        let name = txt.galley.text();
                        let button = name == t(language, "Remove", "移除");
                        if name == first
                            || name == t(language, "Push target", "推送目标")
                            || (button && right.is_empty())
                        {
                            assert!(!txt.galley.elided);
                            axes.push(crate::test_support::text_axis(txt, &atlas, scale));
                        }
                        if button {
                            right.push(txt.pos.x);
                        }
                    }
                }
                output.drop_without_applying_deltas();
                assert_eq!(axes.len(), 3);
                assert!(axes.iter().all(|a| (a - axes[0]).abs() <= 1.01), "{scale}x: {axes:?}");
                assert_eq!(right.len(), 2);
                assert_eq!(right[0], right[1]);
            }
        }
    }

    #[test]
    fn narrow_branch_and_remote_fields_keep_their_actions_in_bounds() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        theme::apply(&ctx, true);
        motion::set_enabled(&ctx, false);
        let mut state = GitState {
            branches: vec!["very-long-branch-name-on-a-narrow-panel".into()],
            remotes: vec!["very-long-remote-name".repeat(10)],
            remote: "very-long-remote-name".repeat(10),
            ..Default::default()
        };
        for width in [166.0, 220.0, 420.0] {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(width);
                draw_branches(ui, &mut state, Palette::dark(), Language::English);
                assert!(ui.min_rect().width() <= width + 0.5, "{:?}", ui.min_rect());
            });
            let mut actions = 0;
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape
                    && matches!(
                        text.galley.text(),
                        "Create & switch" | "Add" | "Switch" | "Delete" | "Remove"
                    )
                {
                    actions += 1;
                    assert!(text.pos.x + text.galley.size().x <= width - GIT_HEADER_LEFT_INSET + 0.5);
                }
            }
            assert_eq!(actions, 5);
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn a_clean_repository_uses_finite_viewport_height() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let cwd = Path::new("work");
        let mut icons = IconCache::default();
        let mut state = GitState {
            context: "work".into(),
            root: Some(cwd.to_path_buf()),
            ..Default::default()
        };
        let (height, texts) = git_step_detail(&ctx, 0.0, &mut state, cwd, &mut icons, Palette::dark());
        assert!(height.is_finite() && height <= 700.0, "{height}");
        assert!(texts.iter().any(|(text, _, _)| text == "Nothing to commit"));
    }

    #[test]
    fn git_single_line_fields_use_the_compact_workbench_metrics() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        for content in ["", "新分支 feat/typography"] {
            let mut value = content.to_owned();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(236.0);
                let rect = review::row(ui, FIELD_HEIGHT);
                Field::new("test-field", &mut value, "新分支名称").draw(ui, rect, Palette::dark());
            });
            output.textures_delta.clear();
            let field = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Rect(shape)
                        if shape.fill == Palette::dark().fill && (shape.rect.height() - 30.0).abs() < 0.01 =>
                    {
                        Some(shape.corner_radius)
                    }
                    _ => None,
                })
                .expect("field background was not painted");
            let atlas = ctx.fonts(|f| f.image());
            let text = output
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t),
                    _ => None,
                })
                .unwrap();
            let axis = crate::test_support::text_axis(text, &atlas, 1.0);
            assert!((axis - FIELD_HEIGHT * 0.5).abs() <= 0.51, "{content}: {axis}");
            assert_eq!(field, egui::CornerRadius::same(10));
        }
    }

    #[test]
    fn commit_button_matches_the_field_height_in_the_same_row() {
        use egui::Shape;

        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        let palette = Palette::dark();
        let mut icons = IconCache::new();
        let mut state = GitState {
            files: vec![GitFile {
                index: 'M',
                worktree: ' ',
                ..changed_file("src/a.rs")
            }],
            message: "ready".into(),
            ..GitState::default()
        };
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw_changes(ui, &mut state, &mut icons, palette, Language::English);
        });
        output.textures_delta.clear();
        let mut field = None;
        let mut button = None;
        for shape in &output.shapes {
            let Shape::Rect(rect) = &shape.shape else {
                continue;
            };
            if (rect.rect.height() - 30.0).abs() > 0.01 {
                continue;
            }
            if rect.fill == palette.fill {
                field = Some(rect.rect);
            } else if rect.fill == palette.ink {
                button = Some(rect.rect);
            }
        }
        let field = field.expect("commit field was not painted");
        let button = button.expect("commit button was not painted");
        assert!((field.top() - button.top()).abs() < 0.01, "{field:?} {button:?}");
        assert!((field.bottom() - button.bottom()).abs() < 0.01, "{field:?} {button:?}");
    }

    #[test]
    fn history_rows_use_the_changes_row_rhythm_and_inset() {
        use egui::Shape;

        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        let mut icons = IconCache::new();
        let mut state = GitState {
            files: vec![changed_file("src/one.rs"), changed_file("src/two.rs")],
            ..GitState::default()
        };
        // The file names and commit subjects are the same strings and style: the y difference is
        // then a pure row-pitch measurement, not a difference in each label's optical midline.
        for (short, subject) in [("abcdef1", "src/one.rs"), ("abcdef2", "src/two.rs")] {
            state.commits.push(CommitInfo {
                hash: format!("{short}0000000000"),
                short: short.into(),
                author: "Ada".into(),
                when: "now".into(),
                subject: subject.into(),
            });
        }
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw_changes(ui, &mut state, &mut icons, Palette::dark(), Language::English);
        });
        output.textures_delta.clear();
        let changes = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.job.text.starts_with("src/") => Some(text.pos),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(changes.len(), 2);
        // The path follows the 18 px list inset, the 14 px checkbox and the status column.
        assert!(changes[0].x >= 44.0, "{:?}", changes[0]);

        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw_history(ui, &mut state, Palette::dark(), Language::English);
        });
        output.textures_delta.clear();
        let history = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.job.text.starts_with("src/") => Some(text.pos),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(history.len(), 2);
        let changes_pitch = changes[1].y - changes[0].y;
        let history_pitch = history[1].y - history[0].y;
        assert!(
            (changes_pitch - history_pitch).abs() < 0.01,
            "Changes pitch {changes_pitch}, History pitch {history_pitch}"
        );
        let hash = output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                Shape::Text(t) if t.galley.text() == "abcdef1" => Some(t),
                _ => None,
            })
            .unwrap();
        assert!(history[0].x >= hash.pos.x + hash.galley.size().x + review::GAP);
        assert_eq!(history[0].x, history[1].x);
    }

    #[test]
    fn fetch_uses_the_download_glyph_and_the_other_actions_do_not() {
        use egui::Shape;

        assert_eq!(git_remote_action_icon("fetch"), "download");
        for action in ["pull", "push", "stash", "pop"] {
            assert_ne!(
                git_remote_action_icon(action),
                "download",
                "{action} must keep its own glyph"
            );
        }
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(238.0);
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let _ = menu_item(
                ui,
                &mut icons,
                git_remote_action_icon("fetch"),
                "Fetch",
                Palette::dark(),
            );
        });
        output.textures_delta.clear();
        assert!(
            output.shapes.iter().any(|shape| matches!(shape.shape, Shape::Mesh(_))),
            "the download glyph did not render"
        );
    }

    #[test]
    fn view_selector_shares_the_pill_and_keeps_icon_titles_on_one_axis() {
        use crate::test_support::{icon_axis, text_axis};
        use egui::Shape;
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for (width, language, expected_icons, expected_words) in [
                (420.0, Language::English, 4, 4),
                (340.0, Language::English, 0, 4),
                (320.0, Language::Chinese, 4, 4),
                (166.0, Language::English, 4, 0),
            ] {
                let ctx = egui::Context::default();
                fonts::install(&ctx);
                ctx.set_pixels_per_point(scale);
                motion::set_enabled(&ctx, false);
                let palette = Palette::dark();
                let mut icons = IconCache::new();
                let mut view = GitView::History;
                let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    ui.set_width(width);
                    ui.add_space(3.37);
                    view_selector(ui, &mut view, &mut icons, palette, language);
                });
                let plate = output
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        Shape::Rect(r) if r.fill == widgets::seg_thumb_color(palette) => Some(r),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(plate.corner_radius.nw, (plate.rect.height() * 0.5).round() as u8);
                let axis = plate.rect.center().y * scale;
                let track = output
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        Shape::Rect(r) if r.fill == palette.fill => Some(r.rect),
                        _ => None,
                    })
                    .unwrap();
                assert!((track.center().y * scale - axis).abs() < 0.01);
                let mut glyphs = 0;
                let mut words = 0;
                for shape in &output.shapes {
                    match &shape.shape {
                        Shape::Mesh(m) => {
                            glyphs += 1;
                            assert!((icon_axis(m, &output, scale) - axis).abs() <= 0.51);
                        }
                        Shape::Text(t) => {
                            words += 1;
                            assert!(!t.galley.elided, "{}", t.galley.text());
                            let atlas = ctx.fonts(|f| f.image());
                            assert!((text_axis(t, &atlas, scale) - axis).abs() <= 0.51);
                        }
                        _ => {}
                    }
                }
                assert_eq!((glyphs, words), (expected_icons, expected_words), "{width} @ {scale}");
                output.drop_without_applying_deltas();
            }
        }
    }

    #[test]
    fn a_long_staged_file_name_stops_before_its_chip() {
        use egui::Shape;

        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, false);
        let palette = Palette::dark();
        let mut icons = IconCache::new();
        let long = "src/a-very-long-staged-path-that-has-to-be-elided/another/deep/folder/file.rs";
        let mut state = GitState {
            files: vec![GitFile {
                index: 'M',
                worktree: ' ',
                path: long.to_owned(),
                from: None,
            }],
            ..GitState::default()
        };
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw_changes(ui, &mut state, &mut icons, palette, Language::English);
        });
        output.textures_delta.clear();
        let chip = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Rect(painted) if (painted.rect.height() - 20.0).abs() < 0.01 => Some(painted.rect),
                _ => None,
            })
            .expect("the Staged chip was not painted");
        assert_eq!(
            output.shapes.iter().find_map(|shape| match &shape.shape {
                Shape::Rect(painted) if (painted.rect.height() - 20.0).abs() < 0.01 => {
                    Some(painted.corner_radius.nw)
                }
                _ => None,
            }),
            Some(theme::control_radius(20.0) as u8),
            "the 20 px chip takes the 6 px control radius"
        );
        let name = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.text() == "file.rs" => Some(text),
                _ => None,
            })
            .expect("the file name was not painted");
        let right = name.pos.x + name.galley.size().x;
        assert!(
            right <= chip.left() - 8.0 + 0.01,
            "the name ends at {right}, chip starts at {}",
            chip.left()
        );
    }

    #[test]
    fn an_overlong_commit_message_is_refused_before_dispatch_instead_of_cut() {
        let long = "x".repeat(MAX_COMMIT_MESSAGE_CHARS + 1);
        assert!(commit_message_too_long(&long));
        assert!(!commit_message_too_long(&"x".repeat(MAX_COMMIT_MESSAGE_CHARS)));
        let Some(root) = temp_repo("overlong-message") else {
            return;
        };
        let mut state = GitState::default();
        state.ensure_context(Some(&root));
        state.root = Some(root.clone());
        state.message = long.clone();
        state.commit(CommitScope::Staged, false);
        assert!(
            state.message == long,
            "the form keeps the overlong text instead of clearing it"
        );
        assert_eq!(
            state.error.as_deref(),
            Some("Commit messages can be at most 10,000 characters."),
            "the refusal is explained inline"
        );
        assert!(!state.confirm_commit);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Step the Git page with motion enabled, returning `(page height, (galley text, first vertex
    /// alpha, galley y) for every painted text shape)`. Transparent shapes become `Noop` and drop out.
    fn git_step_detail(
        ctx: &egui::Context,
        time: f64,
        state: &mut GitState,
        cwd: &Path,
        icons: &mut IconCache,
        palette: Palette,
    ) -> (f32, Vec<(String, u8, f32)>) {
        let mut height = 0.0_f32;
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(520.0, 700.0))),
                ..Default::default()
            },
            |ui| {
                ui.set_width(520.0);
                state.ensure_context(Some(cwd));
                state.collect();
                crate::gui::app::git_transition_frame(ui, state.page_face(), palette, |ui| {
                    draw(
                        ui,
                        state,
                        Path::new(r"C:\no-such-worktree-root"),
                        &[],
                        icons,
                        palette,
                        Language::English,
                    );
                    height = ui.min_rect().height();
                });
            },
        );
        let texts = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => text
                    .galley
                    .rows
                    .first()
                    .and_then(|row| row.row.visuals.mesh.vertices.first())
                    .map(|vertex| (text.galley.text().to_owned(), vertex.color.a(), text.pos.y)),
                _ => None,
            })
            .collect();
        output.textures_delta.clear();
        (height, texts)
    }

    fn git_alpha_of(texts: &[(String, u8, f32)], needle: &str) -> Option<u8> {
        texts
            .iter()
            .find(|(text, _, _)| text.contains(needle))
            .map(|(_, alpha, _)| *alpha)
    }

    #[test]
    fn ready_to_busy_crossfades_the_outgoing_git_body_without_live_controls() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, true);
        let cwd = Path::new(r"C:\barehand-git-ready-busy-test");
        let mut icons = IconCache::new();
        let palette = Palette::dark();
        let mut state = GitState {
            context: cwd.to_string_lossy().into_owned(),
            root: Some(cwd.to_path_buf()),
            branch: "main".into(),
            files: vec![changed_file("src/a.rs"), changed_file("src/b.rs")],
            needs_refresh: false,
            ..GitState::default()
        };
        let mut now = 0.0_f64;
        let mut step = |state: &mut GitState, now: &mut f64, dt: f64| {
            *now += dt;
            git_step_detail(&ctx, *now, state, cwd, &mut icons, palette)
        };
        for _ in 0..30 {
            step(&mut state, &mut now, 0.02);
        }
        let (ready_height, ready_texts) = step(&mut state, &mut now, 0.02);
        assert_eq!(git_alpha_of(&ready_texts, "src/a.rs"), Some(255));

        // Real `dispatch` moves the populated `GitState` onto the worker and leaves a default
        // `running` shell behind, so the outgoing body can only be painted from retention.
        let (release, gate) = std::sync::mpsc::channel::<()>();
        state.dispatch(&ctx, move |_panel| {
            let _ = gate.recv_timeout(Duration::from_secs(5));
        });
        assert!(state.busy());
        assert!(state.root.is_none(), "busy shell has no repository data of its own");

        step(&mut state, &mut now, 0.02);
        let (_, mid) = step(&mut state, &mut now, 0.05);
        for label in ["src/a.rs", "Git is working"] {
            assert!(matches!(git_alpha_of(&mid, label), Some(1..=254)), "{label}: {mid:?}");
        }
        let (_, settled) = step(&mut state, &mut now, 0.5);
        assert_eq!(git_alpha_of(&settled, "Git is working"), Some(255));
        assert_eq!(git_alpha_of(&settled, "src/a.rs"), None);

        release.send(()).unwrap();
        let _ = finish_write(&mut state, cwd);
        assert!(!state.busy());
        let mut ready_again = Vec::new();
        for _ in 0..30 {
            let (_, texts) = step(&mut state, &mut now, 0.02);
            ready_again = texts;
        }
        assert_eq!(
            git_alpha_of(&ready_again, "src/a.rs"),
            Some(255),
            "panel returns after busy ends"
        );
        assert!(git_alpha_of(&ready_again, "Git is working").is_none());
        assert!(ready_height > 100.0);
    }

    #[test]
    fn git_read_results_fade_in_at_their_final_position() {
        for repository in [true, false] {
            let ctx = egui::Context::default();
            fonts::install(&ctx);
            barehand_ui::theme::apply(&ctx, true);
            motion::set_enabled(&ctx, true);
            let cwd = Path::new(r"C:\barehand-git-reading-test");
            let mut icons = IconCache::new();
            let mut state = GitState {
                context: cwd.to_string_lossy().into_owned(),
                reading: Some((cwd.to_path_buf(), 0)),
                ..GitState::default()
            };
            let mut frame =
                |state: &mut GitState, time| git_step_detail(&ctx, time, state, cwd, &mut icons, Palette::dark()).1;
            frame(&mut state, 0.0);
            let reading = frame(&mut state, 0.4);
            assert_eq!(git_alpha_of(&reading, "Reading the repository"), Some(255));
            let label = if repository {
                state.reading = None;
                state.root = Some(cwd.to_owned());
                state.branch = "main".into();
                state.files = vec![changed_file("src/a.rs")];
                "src/a.rs"
            } else {
                state.page.fill()(Ok(absent()));
                "No Git repository"
            };
            frame(&mut state, 0.42);
            let mid = frame(&mut state, 0.47);
            let settled = frame(&mut state, 0.9);
            assert!(matches!(git_alpha_of(&mid, "Reading the repository"), Some(1..=254)));
            assert!(matches!(git_alpha_of(&mid, label), Some(1..=254)), "{mid:?}");
            assert_eq!(git_alpha_of(&settled, "Reading the repository"), None);
            assert_eq!(git_alpha_of(&settled, label), Some(255));
            let y = |texts: &[(String, u8, f32)]| texts.iter().find(|(s, _, _)| s.contains(label)).unwrap().2;
            assert_eq!(
                y(&mid),
                y(&settled),
                "{label} must not rise with a collapsing placeholder"
            );
        }
    }

    #[test]
    fn git_diff_discard_and_heading_keep_painting_when_selection_clears() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, true);
        let cwd = Path::new(r"C:\barehand-git-selection-close-test");
        let mut icons = IconCache::new();
        let palette = Palette::dark();
        let mut state = GitState {
            context: cwd.to_string_lossy().into_owned(),
            root: Some(cwd.to_path_buf()),
            branch: "main".into(),
            files: vec![changed_file("src/a.rs")],
            selected: Some(Selected {
                path: "src/a.rs".into(),
                side: DiffSide::Worktree,
            }),
            diff: Some(trim_patch("+marker diff line\n".to_owned())),
            confirm_discard: Some("src/a.rs".to_owned()),
            needs_refresh: false,
            ..GitState::default()
        };
        let mut now = 0.0_f64;
        let mut step = |state: &mut GitState| {
            now += 0.02;
            git_step_detail(&ctx, now, state, cwd, &mut icons, palette)
        };
        for _ in 0..35 {
            step(&mut state);
        }
        let heading_fold = Id::unique("git-selected-heading").with("progress");
        let discard_fold = Id::unique("git-confirm-discard").with("progress");
        let diff_fold = Id::unique("git-file-diff").with("progress");
        for fold in [heading_fold, discard_fold, diff_fold] {
            assert!(barehand_ui::motion::fraction_at_rest(&ctx, fold, 1.0));
        }
        let (_, open_texts) = step(&mut state);
        assert_eq!(git_alpha_of(&open_texts, "Working tree · src/a.rs"), Some(255));
        assert_eq!(git_alpha_of(&open_texts, "Discard changes to src/a.rs?"), Some(255));
        assert_eq!(git_alpha_of(&open_texts, "+marker diff line"), Some(255));

        // Discard completion / selection removal clears all three at once. Every fold must stay
        // registered and keep painting its retained body on the closing frames.
        state.selected = None;
        state.diff = None;
        state.confirm_discard = None;
        for close_frame in 0..3 {
            let (_, texts) = step(&mut state);
            assert!(
                git_alpha_of(&texts, "Working tree · src/a.rs").is_some_and(|a| a > 0),
                "heading body painted on close frame {close_frame}"
            );
            assert!(
                git_alpha_of(&texts, "Discard changes to src/a.rs?").is_some_and(|a| a > 0),
                "discard body painted on close frame {close_frame}"
            );
            assert!(
                git_alpha_of(&texts, "+marker diff line").is_some_and(|a| a > 0),
                "diff body painted on close frame {close_frame}"
            );
            for fold in [heading_fold, discard_fold, diff_fold] {
                // On frame 0 `fraction` retargets at `started = now`, so `sample(now)` is still
                // `from` (1.0); from frame 1 onward it must be easing between 0 and 1 (not frozen).
                let still_open = barehand_ui::motion::fraction_at_rest(&ctx, fold, 1.0);
                assert!(
                    !barehand_ui::motion::fraction_at_rest(&ctx, fold, 0.0) && (close_frame == 0 || !still_open),
                    "every fold is actively closing (registered and retargeted to 0), frame {close_frame}"
                );
            }
        }
        for _ in 0..25 {
            step(&mut state);
        }
        for fold in [heading_fold, discard_fold, diff_fold] {
            assert!(barehand_ui::motion::fraction_at_rest(&ctx, fold, 0.0));
        }
        let (_, settled) = step(&mut state);
        assert!(state.last_selected.is_none() && state.last_discard_path.is_none() && state.last_diff.is_none());
        assert!(git_alpha_of(&settled, "Working tree · src/a.rs").is_none());
        assert!(git_alpha_of(&settled, "Discard changes to src/a.rs?").is_none());
        assert!(git_alpha_of(&settled, "+marker diff line").is_none());
    }
}
