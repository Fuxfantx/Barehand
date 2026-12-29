//! The Git tab of the workbench.
//!
//! Git through the installed `git` binary: repository and branch summary, status and diffs,
//! staging, commit, recent history, branch switching, fetch/pull/push, stash/pop, discard,
//! commit-and-push, remote add/remove and worktrees. Reads run on the workbench's background
//! worker. An explicit write owns the panel state on a separate thread through completion;
//! a long fetch never holds the UI thread or queues unrelated file reads behind a network wait.

use barehand_platform::capture::{Capture, wait_bounded};
use std::collections::{HashMap, HashSet};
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
use barehand_ui::widgets::{
    self, ButtonKind, fold_body, layout_text, paint_galley, small_button, small_button_sized, wash,
};
use egui::epaint::ClippedShape;
use egui::{Color32, CursorIcon, FontId, Id, Pos2, Rect, Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2};

use super::{
    changes_diff::{RowCache, empty_panel, visible_rows},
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
/// Single-line form fields share the Workbench filter's compact height: 30 logical px outer
/// (28 px content plus the 1 px hairline on both sides), a 10 px radius, 12 px horizontal inset
/// and no vertical inner inset. The content height must be floored explicitly inside the frame,
/// because the app theme's 34 px `interact_size.y` would otherwise make the field 44 px tall.
const GIT_FIELD_RADIUS: f32 = 10.0;
/// The frame's 1 px stroke is drawn inside the field, so an 11 px inner margin puts the text at
/// the shared 12 px inset of the Files filter and Preview address field. The field's outer
/// overhead is therefore 2 × (11 + 1) = 24 px; add the 1 px stroke on both sides of layouts that
/// size fields from the row width (see GIT_FIELD_OVERHEAD_X).
const GIT_FIELD_INSET_X: i8 = 11;
/// Inner margin plus the hairline stroke on both sides: what a framed field adds to its content.
const GIT_FIELD_OVERHEAD_X: f32 = 2.0 * (GIT_FIELD_INSET_X as f32 + 1.0);
const GIT_FIELD_INSET_Y: i8 = 0;
const GIT_FIELD_CONTENT_HEIGHT: f32 = 28.0;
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
    file_summary: Option<(bool, bool)>,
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
    confirm_remote: Option<String>,
    message: String,
    confirm_commit: bool,
    confirm_branch: Option<String>,
    confirm_discard: Option<String>,
    /// Where a queued repository read stores its outcome; empty while nothing is running.
    page: background::Slot<Result<GitCatalog, String>>,
    /// The folder and probe generation a queued repository read was started for, so a second ask
    /// for the same repository joins it instead of probing it twice.
    reading: Option<(PathBuf, u64)>,
    /// Where a queued patch read stores its outcome.
    patches: background::Slot<ReadPatches>,
    /// Set when the patch of the open selection is owed to the worker: a click, a refreshed file
    /// list, or a payload the closed drawer released.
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
    staged: bool,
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

/// A paint-only snapshot of the last ready Git panel body, kept in egui temp data so it survives
/// `dispatch` moving `GitState` onto the worker. Replayed inside the closing `git-content` fold so
/// ready → busy folds the real panel out with its content instead of an empty height.
struct RetainedGitShapes {
    shapes: Vec<ClippedShape>,
    origin: Pos2,
    height: f32,
}

fn retained_git_shapes_id() -> Id {
    Id::unique("git-retained-content-shapes")
}

fn paint_retained_git_shapes(ui: &mut Ui, width: f32) {
    let snapshot = ui
        .ctx()
        .data(|data| data.get_temp::<Arc<RetainedGitShapes>>(retained_git_shapes_id()));
    let Some(snapshot) = snapshot else {
        return;
    };
    if snapshot.shapes.is_empty() || !snapshot.height.is_finite() || snapshot.height <= 0.0 {
        return;
    }
    let delta = ui.cursor().min - snapshot.origin;
    let clip_limit = ui.clip_rect();
    let mut painter = ui.painter().clone();
    for clipped in &snapshot.shapes {
        let clip = clipped.clip_rect.translate(delta).intersect(clip_limit);
        if !clip.is_positive() {
            continue;
        }
        let mut shape = clipped.shape.clone();
        shape.translate(delta);
        painter.set_clip_rect(clip);
        painter.add(shape);
    }
    ui.allocate_space(Vec2::new(width, snapshot.height));
}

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

/// What the Git panel needs the app to do after a draw; the sidebar owns the project list.
pub(crate) enum GitOutcome {
    /// Add this worktree to the sidebar and start a new conversation in it.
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
#[derive(Clone, Debug)]
pub(crate) struct GitCatalog {
    /// The repository's top folder, or `None` when the working folder is not inside a repository.
    pub(crate) root: Option<PathBuf>,
    error: Option<String>,
    /// The checked-out branch; empty on a detached HEAD.
    pub(crate) branch: String,
    /// Local branches and remote HEADs, in `for-each-ref` order.
    reference_names: Vec<String>,
    /// The local branches only (`refs/heads`), so a branch whose name begins with a remote's
    /// name (`original/fix`) is never taken for a remote ref.
    local_branches: Vec<String>,
    commits: Vec<CommitInfo>,
    files: Vec<GitFile>,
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
}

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
        if cache.catalogs.len() >= 32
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
    PROBE_GENERATION.fetch_add(1, Ordering::Release);
}

/// Bumped by every [`invalidate`], so a view that caches a catalogue knows when to reread it.
pub(crate) fn probe_generation() -> u64 {
    PROBE_GENERATION.load(Ordering::Acquire)
}

fn read_repository(cwd: &Path) -> GitCatalog {
    let Ok(top) = git(cwd, &["rev-parse", "--show-toplevel"]) else {
        return absent(cwd, top_error());
    };
    let root = PathBuf::from(top.trim());
    if root.as_os_str().is_empty() {
        return absent(cwd, top_error());
    }
    repository_catalog(cwd, root)
}

/// A working folder that Git could not place in a repository.
fn absent(_cwd: &Path, error: String) -> GitCatalog {
    GitCatalog {
        root: None,
        error: Some(error),
        branch: String::new(),
        reference_names: Vec::new(),
        local_branches: Vec::new(),
        commits: Vec::new(),
        files: Vec::new(),
        upstream: String::new(),
        push_target: PushTarget::default(),
        ahead: 0,
        behind: 0,
        remotes: Vec::new(),
        remote: String::new(),
        default_branch: String::new(),
        web: None,
        gh: gh_available(),
        stashes: 0,
        worktrees: Vec::new(),
    }
}

fn top_error() -> String {
    "No Git repository in this folder.".to_owned()
}

/// `git for-each-ref --format=%(refname) <patterns>`, one full ref name per line, so a caller
/// knows which namespace each name came from instead of guessing from the short name.
fn for_each_ref(root: &Path, patterns: &[&str]) -> Result<String, String> {
    let mut args: Vec<&str> = vec!["for-each-ref", "--format=%(refname)%09%(symref)"];
    args.extend_from_slice(patterns);
    git(root, &args)
}

/// The default branch: the branch a remote HEAD points at when the repository has one, otherwise
/// the first of `main`, `master` or `trunk` it has.
fn default_branch(references: &References) -> String {
    if let Some(branch) = references.remote_default.as_deref().filter(|branch| !branch.is_empty()) {
        return branch.to_owned();
    }
    ["main", "master", "trunk"]
        .into_iter()
        .find(|want| references.local.iter().any(|name| name == want))
        .unwrap_or_default()
        .to_owned()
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

/// Collect a repository's state, one `git` invocation per fact.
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

fn repository_catalog(cwd: &Path, root: PathBuf) -> GitCatalog {
    let mut catalog = GitCatalog {
        reference_names: Vec::new(),
        local_branches: Vec::new(),
        ..absent(cwd, String::new())
    };
    catalog.root = Some(root.clone());
    let references = reference_names(&root);
    catalog.default_branch = default_branch(&references);
    catalog.reference_names = references.all;
    catalog.local_branches = references.local;
    catalog.branch = git(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .map(|text| text.trim().to_owned())
        .unwrap_or_default();
    catalog.commits = git_pinned(
        &root,
        &[
            "log",
            "--no-color",
            "--no-show-signature",
            &format!("-{MAX_LOG}"),
            "--format=%H%x09%h%x09%an%x09%ar%x09%s",
            "--",
        ],
        &["-c", "log.showSignature=false"],
    )
    .map(|text| parse_log(&text, MAX_LOG))
    .unwrap_or_default();
    match git(&root, &["status", "--porcelain=v1", "-z", "--untracked-files=normal"]) {
        Ok(text) => catalog.files = parse_status(&text),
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
    let config = git(
        &root,
        &[
            "config",
            "--null",
            "--get-regexp",
            "^(branch\\..*\\.(remote|merge|pushremote)|remote\\.pushdefault|push\\.default)$",
        ],
    )
    .unwrap_or_default();
    (catalog.remote, catalog.push_target) = push_target(&catalog.branch, &catalog.remotes, &config);
    if !catalog.remote.is_empty() {
        catalog.web = git(&root, &["remote", "get-url", &catalog.remote])
            .ok()
            .and_then(|url| pull_request_web_url(&url));
    }
    catalog.stashes = git(&root, &["stash", "list", "--format=%gd"])
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0);
    catalog.worktrees = git(&root, &["worktree", "list", "--porcelain"])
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

/// What `for-each-ref` answers for a repository: every name the panel lists, the local branches
/// among them, and the branch a remote HEAD points at.
struct References {
    all: Vec<String>,
    local: Vec<String>,
    remote_default: Option<String>,
}

/// Local branches, then one `<remote>/HEAD` per remote HEAD.
fn reference_names(root: &Path) -> References {
    let mut references = References {
        all: Vec::new(),
        local: Vec::new(),
        remote_default: None,
    };
    // `refs/remotes/<remote>/HEAD` is a symbolic ref: its own short name says nothing about the
    // branch, so the target is read from the same line instead of guessed from the name.
    for line in for_each_ref(root, &["refs/heads", "refs/remotes/*/HEAD"])
        .unwrap_or_default()
        .lines()
    {
        let (full, symref) = line.split_once('\t').unwrap_or((line, ""));
        let full = full.trim();
        let Some(short) = full
            .strip_prefix("refs/heads/")
            .map(|name| (name, true))
            .or_else(|| full.strip_prefix("refs/remotes/").map(|name| (name, false)))
        else {
            continue;
        };
        let (short, local) = short;
        if short.is_empty() {
            continue;
        }
        if local {
            references.local.push(short.to_owned());
        } else if references.remote_default.is_none()
            && let Some(target) = symref
                .trim()
                .strip_prefix(full.rsplit_once('/').map_or("", |(parent, _)| parent))
            && !target.is_empty()
        {
            references.remote_default = Some(target.trim_matches('/').to_owned());
        }
        references.all.push(short.to_owned());
    }
    references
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
        self.cancel_reads();
        let running = Self {
            context: self.context.clone(),
            write: Some(job),
            ..Default::default()
        };
        let panel = Box::new(std::mem::replace(self, running));
        if let Err(error) = send.send(panel) {
            *self = *error.0;
            self.error = Some("The Git worker stopped.".into());
        }
        ctx.request_repaint();
    }

    /// Also polled when the drawer is closed. An action keeps its original folder even if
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
            invalidate(cwd);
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
        if self.root.is_none() {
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
        self.dispatch(ctx, move |panel| {
            // The overview probe computes a button, not a full panel. In particular the drawer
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
            match panel.run_quick(expected.kind, &message) {
                Ok(notice) => panel.notice = Some(notice),
                Err(error) => panel.error = Some(error),
            }
        });
    }

    /// A probe may include a slow `gh` call. Keep at most one in flight,
    /// independent of the drawer queue, even across repository switches.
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

    pub(crate) fn run_quick(&mut self, kind: QuickKind, message: &str) -> Result<String, String> {
        self.error = None;
        self.notice = None;
        match kind {
            QuickKind::Commit => {
                self.quick_commit_all(message)?;
                self.quick_finish("Committed")
            }
            QuickKind::CommitPush => {
                self.quick_commit_all(message)?;
                self.push();
                self.quick_finish("Committed and pushed")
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

    fn quick_commit_all(&mut self, message: &str) -> Result<(), String> {
        let root = self
            .root
            .clone()
            .ok_or_else(|| "No Git repository in this folder.".to_owned())?;
        let message = message.trim();
        if message.is_empty() {
            return Err("Write a commit message.".to_owned());
        }
        git(&root, &["add", "--all"])?;
        git(&root, &["commit", "-m", message])?;
        self.message.clear();
        self.chosen.clear();
        self.refresh();
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        Ok(())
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
        invalidate(&cwd);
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
        let Some(cwd) = self.cwd().map(Path::to_path_buf) else {
            self.nothing_to_read("No working folder for this conversation.");
            return;
        };
        // A read of this repository is already on its way and nothing has been written since:
        // its answer is this ask's answer, so the repository is not probed twice.
        let key = (cwd.clone(), probe_generation());
        if self.reading.as_ref() == Some(&key) {
            return;
        }
        // A read that fails unexpectedly still lands, so the panel never waits on it.
        self.page.request(queue, move |_| {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| probe(&cwd)));
            outcome.map_err(|_| "The repository read failed unexpectedly.".to_owned())
        });
        self.reading = Some(key);
    }

    /// Read the patch the panel owes its open selection on the workbench worker: the file or the
    /// commit a click chose, a file list that changed under it, or a payload the closed drawer
    /// released. A click never waits for `git diff` or `git show`.
    pub(crate) fn request_patches(&mut self, queue: &mut background::Queue) {
        if !self.patch_wanted {
            return;
        }
        self.patch_wanted = false;
        let Some(root) = self.root.clone() else {
            return;
        };
        let selected = self.selected.clone();
        let commit = self.selected_commit.clone();
        if selected.is_none() && commit.is_none() {
            return;
        }
        let untracked = selected
            .as_ref()
            .and_then(|selected| self.files.iter().find(|file| file.path == selected.path))
            .is_some_and(is_untracked);
        self.patches.request(queue, move |_| {
            let read =
                std::panic::catch_unwind(|| read_patches(&root, selected.as_ref(), commit.as_deref(), untracked));
            read.unwrap_or_else(|_| ReadPatches {
                file: selected.map(|sel| (sel, Err("The file diff reader stopped unexpectedly.".to_owned()))),
                commit: commit.map(|id| (id, Err("The commit diff reader stopped unexpectedly.".to_owned()))),
            })
        });
    }

    /// Land a sync read: a result that is newer but equal keeps its allocations.
    fn accept(&mut self, catalog: GitCatalog) {
        // A command may finish while a background read of the pre-command index is queued.
        self.cancel_reads();
        self.publish(catalog);
        // A read may have moved the index, HEAD or the files; the open patch is reread cheaply.
        self.reread();
        // The drawer releases these payloads while hidden. Re-read an already selected commit
        // so the History view comes back where the person left it.
        if self.commit_diff.is_none() && self.selected_commit.is_some() {
            self.reread_commit_diff();
        }
        // Both patches are settled here, so the worker is not asked for them again.
        self.patch_wanted = false;
    }

    /// Drop the two large patch payloads while the drawer is closed. The selected file and
    /// commit stay; opening the drawer reads them again on the worker.
    pub(crate) fn release_payloads(&mut self) {
        // A running read may already have passed its cancellation check. Detach its landing slot
        // as well, so the next collect cannot reinstall the payload while the drawer is hidden.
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
                self.reading = None;
                self.publish(catalog);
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

    /// Publish a probe. Everything whose rendered value is unchanged keeps its allocation, so a
    /// quiet refresh re-layouts nothing and the scroll positions stay put. Returns whether the
    /// file list changed.
    fn publish(&mut self, catalog: GitCatalog) -> bool {
        let GitCatalog {
            root,
            error,
            branch,
            reference_names,
            commits,
            files,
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
        // A read that a previous probe failed overrides the status it later reports.
        publish(&mut self.error, error.filter(|error| !error.is_empty()));
        publish(&mut self.branch, branch);
        publish(&mut self.branches, reference_names);
        publish(&mut self.commits, commits);
        publish(&mut self.upstream, upstream);
        publish(&mut self.push_target, push_target);
        self.ahead = ahead;
        self.behind = behind;
        publish(&mut self.remotes, remotes);
        publish(&mut self.remote, remote);
        publish(&mut self.default_branch, default_branch);
        if self.web != web {
            self.web = web;
        }
        self.gh = gh;
        self.stashes = stashes;
        publish(&mut self.worktrees, worktrees);
        // A file may have changed bytes without changing its status. The list itself can be
        // reused, but a refresh must still update the selected patch.
        self.patch_wanted |= self.selected.is_some();
        if files == self.files {
            return false;
        }
        self.diff = None;
        self.patch_wanted = true;
        self.files = files;
        self.file_summary = None;
        // Selections and confirmations describe files as they were; a different list retires them.
        if let Some(selected) = &self.selected
            && !self.files.iter().any(|file| file.path == selected.path)
        {
            self.selected = None;
        }
        if !self.chosen.is_empty() {
            let paths: HashSet<_> = self.files.iter().map(|f| f.path.as_str()).collect();
            self.chosen.retain(|path| paths.contains(path.as_str()));
        }
        self.confirm_commit = false;
        self.confirm_discard = None;
        true
    }

    /// Reread the selected file's patch. Cheap equality first, so repaints that follow an action
    /// do not run Git twice.
    fn reread(&mut self) {
        let Some((path, staged)) = self
            .selected
            .as_ref()
            .map(|selected| (selected.path.clone(), selected.staged))
        else {
            self.diff = None;
            return;
        };
        let Some(root) = self.root.clone() else {
            self.diff = None;
            return;
        };
        let untracked = self
            .files
            .iter()
            .find(|file| file.path == path)
            .is_some_and(is_untracked);
        match describe(&root, &path, staged, untracked) {
            Ok(diff) if Some(&diff) == self.diff.as_ref() => {}
            Ok(diff) => self.diff = Some(diff),
            Err(error) => {
                self.error = Some(error);
                self.diff = None;
            }
        }
    }
    /// Select a changed file in the Changes view and show its patch.
    fn show_file(&mut self, path: &str, staged: bool) {
        self.confirm_discard = None;
        self.error = None;
        self.diff = None;
        self.selected = Some(Selected {
            path: path.to_owned(),
            staged,
        });
        // The patch is read on the worker by the next frame's `request_patches`.
        self.patch_wanted = true;
    }

    fn update_index(&mut self, stage: bool) {
        let Some(root) = self.root.clone() else { return };
        if self.chosen.is_empty() {
            self.error = Some("Select at least one file.".to_owned());
            return;
        }
        let mut paths = self.chosen.iter().map(String::as_str).collect::<Vec<_>>();
        if !stage {
            // A rename stages a deletion and an addition. A copy leaves its source alone.
            paths.extend(
                self.files
                    .iter()
                    .filter(|file| file.index == 'R' && self.chosen.contains(&file.path))
                    .filter_map(|file| file.from.as_deref()),
            );
        }
        if let Some(error) = paths.iter().find_map(|path| git_entry(&root, path).err()) {
            self.error = Some(error);
            return;
        }
        let mut args = if stage {
            vec!["add", "--"]
        } else if git(&root, &["rev-parse", "--verify", "HEAD"]).is_ok() {
            vec!["restore", "--staged", "--"]
        } else {
            vec!["rm", "--cached", "--"]
        };
        args.extend(paths);
        match git(&root, &args) {
            Ok(_) => {
                self.chosen.clear();
                self.refresh();
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn commit(&mut self, push: bool) {
        let Some(root) = self.root.clone() else {
            return;
        };
        let message = self.message.trim();
        if message.is_empty() {
            self.error = Some("Write a commit message.".to_owned());
            return;
        }
        // Never cut the message: an overlong one is refused before dispatch, keeping the form and
        // saying why (the field shows the same explanation inline while the text is too long).
        if commit_message_too_long(&self.message) {
            self.confirm_commit = false;
            self.error = Some(commit_message_too_long_text(Language::English).to_owned());
            return;
        }
        let message = message.to_owned();
        self.confirm_commit = false;
        match git(&root, &["commit", "-m", &message]) {
            Ok(_) => {
                self.message.clear();
                self.chosen.clear();
                if push {
                    self.push();
                } else {
                    self.refresh();
                }
            }
            Err(error) => self.error = Some(error),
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
        let Some(root) = self.root.clone() else {
            return;
        };
        self.confirm_branch = None;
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

    /// Reload the selected commit's patch after a refresh or a hidden-drawer release.
    fn reread_commit_diff(&mut self) {
        let Some(hash) = self.selected_commit.clone() else {
            self.commit_diff = None;
            return;
        };
        let Some(root) = self.root.clone() else {
            self.commit_diff = None;
            return;
        };
        match commit_patch(&root, &hash) {
            Ok(patch) => {
                self.commit_diff = Some(patch);
                self.error = None;
            }
            Err(error) => {
                self.commit_diff = None;
                self.error = Some(error);
            }
        }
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
        let remote = self.remote.as_str();
        let destination = self.push_target.branch.as_str();
        if !valid_git_name(remote) || !valid_git_name(destination) || !valid_git_name(&self.branch) {
            self.error = Some("No usable push target is configured for this branch.".to_owned());
            return;
        }
        let refspec = format!("refs/heads/{}:refs/heads/{destination}", self.branch);
        let result = if self.push_target.track {
            self.remote_command(&["push", "--set-upstream", remote, &refspec])
        } else {
            self.remote_command(&["push", remote, &refspec])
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
        self.confirm_remote = None;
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
        if let Err(error) = git_entry(&root, path) {
            self.error = Some(error);
            return;
        }
        let Some(file) = self.files.iter().find(|file| file.path == path).cloned() else {
            self.error = Some(format!("{path} is no longer changed."));
            return;
        };
        let result = if is_untracked(&file) {
            git(&root, &["clean", "-f", "-d", "--", path])
        } else if is_staged(&file) {
            git(
                &root,
                &["restore", "--source=HEAD", "--staged", "--worktree", "--", path],
            )
        } else {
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
    run(dir, args, "Git", &GIT_PINS)
}

fn git_pinned(dir: &Path, args: &[&str], pins: &[&str]) -> Result<String, String> {
    run(dir, args, "Git", pins)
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

fn run(dir: &Path, args: &[&str], name: &str, pins: &[&str]) -> Result<String, String> {
    let mut command = command_for(dir, args, name, pins);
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
    run(root, args, "GitHub CLI (gh)", &[]).map_err(|error| {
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

/// The patch shown for a changed file: an untracked file's content prefixed with `+`, or
/// `git diff` against the index (staged) or `HEAD` (not staged).
fn describe(root: &Path, path: &str, staged: bool, untracked: bool) -> Result<DiffView, String> {
    let file = git_entry(root, path)?;
    let text = if untracked {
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
        if staged {
            args.push("--cached");
        }
        args.push("--");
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
fn read_patches(root: &Path, selected: Option<&Selected>, commit: Option<&str>, untracked: bool) -> ReadPatches {
    ReadPatches {
        file: selected.map(|selected| {
            (
                selected.clone(),
                describe(root, &selected.path, selected.staged, untracked),
            )
        }),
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
    let mut current: Option<(PathBuf, String, bool, bool)> = None;
    for line in text.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if let Some((path, branch, detached, bare)) = current.take()
                && !bare
            {
                worktrees.push(GitWorktree {
                    path,
                    branch,
                    detached,
                    current: false,
                });
            }
            continue;
        }
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "worktree" => current = Some((PathBuf::from(value), String::new(), false, false)),
            "branch" => {
                if let Some((_, branch, _, _)) = &mut current {
                    *branch = value.strip_prefix("refs/heads/").unwrap_or(value).to_owned();
                }
            }
            "detached" => {
                if let Some((_, _, detached, _)) = &mut current {
                    *detached = true;
                }
            }
            "bare" => {
                if let Some((_, _, _, bare)) = &mut current {
                    *bare = true;
                }
            }
            _ => {}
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

fn is_staged(file: &GitFile) -> bool {
    file.index != ' ' && file.index != '?'
}

fn is_untracked(file: &GitFile) -> bool {
    file.index == '?' && file.worktree == '?'
}

fn has_conflicts(files: &[GitFile]) -> bool {
    files.iter().any(|file| {
        file.index == 'U'
            || file.worktree == 'U'
            || (file.index == 'A' && file.worktree == 'A')
            || (file.index == 'D' && file.worktree == 'D')
    })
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

fn centered_square(rect: Rect, size: f32) -> Rect {
    Rect::from_center_size(rect.center(), Vec2::splat(size))
}

/// The status letter sits between the checkbox and the filename with the same gap on both
/// sides, so the three columns read as one evenly spaced row.
const CHANGED_FILE_GAP: f32 = 8.0;

fn changed_file_columns(checkbox_right: f32, status_width: f32) -> (f32, f32) {
    let status_x = checkbox_right + CHANGED_FILE_GAP;
    (status_x, status_x + status_width + CHANGED_FILE_GAP)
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
    message.chars().count() > MAX_COMMIT_MESSAGE_CHARS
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

/// One text row at the list's 18 px inset, as tall as its wrapped text. A `paint_galley` at the
/// cursor top inside `ui.horizontal` would sit at the top of the 34 px interact row with blank
/// below, and the horizontal would add its own item spacing before the first widget.
fn text_row(ui: &mut Ui, width: f32, text: &str, font: FontId, color: Color32, line_height: Option<f32>) {
    let galley = layout_text(ui.ctx(), text, font, color, width, line_height);
    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), galley.size().y), Sense::hover());
    paint_galley(
        &ui.painter().clone(),
        Pos2::new(row.left() + GIT_HEADER_LEFT_INSET, row.top()),
        galley,
    );
}

/// A compact segmented view segment: hover/selection wash and focus ring at the control radius.
/// Unlike `paint_selection_row` (fixed list-row radius), `theme::control_radius` keeps the
/// segment's corner radius consistent with neighbouring compact buttons.
fn paint_segment(ui: &Ui, rect: Rect, response: &egui::Response, active: bool, palette: Palette) -> Color32 {
    let radius = theme::control_radius(rect.height());
    let hover = barehand_ui::motion::row_hover(
        ui.ctx(),
        response.id.with("row-hover"),
        response.enabled() && (response.hovered() || response.has_focus()),
    );
    let selected = barehand_ui::motion::row_selected(ui.ctx(), response.id.with("row-selected"), active);
    let fill = Color32::TRANSPARENT
        .lerp_to_gamma(palette.hover, hover)
        .lerp_to_gamma(palette.raised, selected);
    ui.painter().rect_filled(rect, radius, fill);
    let focus = barehand_ui::motion::row_hover(
        ui.ctx(),
        response.id.with("focus-ring"),
        response.enabled() && response.has_focus(),
    );
    if focus > 0.0 {
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            radius,
            Stroke::new(1.0, palette.accent.gamma_multiply(focus)),
            StrokeKind::Inside,
        );
    }
    palette.soft.lerp_to_gamma(palette.ink, hover.max(selected))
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
        let galley = layout(line.strip_suffix('\r').unwrap_or(line));
        let line_rect = Rect::from_min_size(
            Pos2::new(rect.left(), rect.top() + top),
            Vec2::new(width, rows[index].bottom - top),
        );
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(line_rect));
        child.set_clip_rect(rect.intersect(ui.clip_rect()));
        selectable::galley(&mut child, line_rect, galley);
    }
    ui.skip_ahead_auto_ids(rows.len() - next);
}

/// One read-only patch block. The Git Changes page's working diff and the History page's commit
/// diff use the same block, inset and padding so switching views does not change the rhythm.
fn patch_block(ui: &mut Ui, diff: &DiffView, width: f32, palette: Palette, language: Language) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(GIT_HEADER_LEFT_INSET);
        // The same card as the Changes diff: a codebg surface with the 8 px list-card radius and
        // 10/8 padding. The TextEdit's own frame would take the 10 px input radius and the field
        // fill, so the surface is painted here instead.
        egui::Frame::new()
            .fill(palette.codebg)
            .corner_radius(theme::ROW_RADIUS)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                    let inner = (width - 20.0).max(1.0);
                    ui.set_width(inner);
                    patch_rows(ui, diff, inner, palette);
                    if diff.cut {
                        ui.label(
                            egui::RichText::new(t(language, "Diff truncated", "差异已截断"))
                                .size(11.0)
                                .color(palette.faint),
                        );
                    }
                });
            });
    });
}

/// One row of the Git actions menu, using the same fixed row height, rounded hover wash,
/// left-aligned icon and optical label midline as the shared Context Menu.
fn git_menu_item(ui: &mut Ui, icons: &mut IconCache, label: &str, icon: &str, palette: Palette) -> bool {
    crate::gui::dropdown::option_row(
        ui,
        ui.make_persistent_id(("git-menu-item", label)),
        label,
        false,
        true,
        Some((icon, icons)),
        palette,
    )
    .clicked()
}

/// The 9 px separator shared by every drawer popover: a hairline with 5 px side insets instead of
/// egui's default separator row, which reserves the theme's 34 px interact height.
pub(super) fn menu_separator(ui: &mut Ui, palette: Palette) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 9.0), Sense::hover());
    ui.painter().rect_filled(
        Rect::from_min_size(
            Pos2::new(rect.left() + 5.0, rect.center().y - 0.5),
            Vec2::new((rect.width() - 10.0).max(0.0), 1.0),
        ),
        0.0,
        palette.hair,
    );
}

/// The Git actions menu icon for a remote action. Fetch downloads objects into the local
/// repository, so it uses a tray-and-down-arrow glyph; Pull keeps the downward chevron (it also
/// brings the new commits into the working branch) and Push uses the upward chevron.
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

/// The busy / reading placeholder text. `kind` is 1 for a write in progress, 0 for the repository
/// read; it is remembered across frames so a closing placeholder keeps its last wording.
fn busy_placeholder_text(kind: u8, language: Language) -> &'static str {
    if kind == 1 {
        t(
            language,
            "Git is working… You can switch tabs.",
            "Git 正在工作…可切换到其他标签页。",
        )
    } else {
        t(language, "Reading the repository…", "正在读取仓库…")
    }
}

/// The folders a Git panel reads: the working folder, where managed worktrees live and which
/// worktrees an active worker is using.
pub(crate) struct GitScope<'a> {
    pub(crate) cwd: Option<&'a Path>,
    pub(crate) worktrees_root: &'a Path,
    pub(crate) in_use: &'a [barehand_core::session::SessionMeta],
}

pub(crate) fn draw(
    ui: &mut Ui,
    state: &mut GitState,
    scope: GitScope,
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
) -> Option<GitOutcome> {
    let GitScope {
        cwd,
        worktrees_root,
        in_use,
    } = scope;
    state.ensure_context(cwd);
    state.collect();
    let full_width = ui.available_width();
    // Which placeholder is showing: 0 = reading the repository, 1 = Git is working. Remembered so
    // the placeholder can keep its last wording while its height folds away.
    let busy = state.busy() || (state.root.is_none() && state.reading.is_some());
    let placeholder_kind = Id::unique("git-placeholder-kind");
    let absent_body_id = Id::unique("git-absent-body");
    if busy {
        let kind = u8::from(state.busy());
        ui.ctx().data_mut(|data| data.insert_temp(placeholder_kind, kind));
    } else if state.root.is_none() {
        let message = state.error.as_deref().unwrap_or_else(|| {
            t(
                language,
                "No working folder for this conversation.",
                "此对话没有工作文件夹。",
            )
        });
        let absent_text = match language {
            Language::Chinese => format!("{message} 在 Git 仓库中开始一个对话，就能在这里查看改动。"),
            Language::English => {
                format!("{message} Start a conversation in a Git repository to review changes here.")
            }
        };
        ui.ctx().data_mut(|data| data.insert_temp(absent_body_id, absent_text));
    }
    // Every path registers all three folds every frame: the busy/reading placeholder, the absent
    // repository message (itself an eased region, never drawn bare below a folding placeholder),
    // and the real panel content. Outgoing bodies keep their last retained content while closing.
    let available = ui.available_size();
    fold_body(ui, Id::unique("git-placeholder"), busy, full_width, 0.0, true, |ui| {
        let kind = ui.ctx().data(|data| data.get_temp::<u8>(placeholder_kind).unwrap_or(0));
        empty_panel(
            ui,
            icons,
            palette,
            "git",
            "Git",
            busy_placeholder_text(kind, language),
            available,
        );
    });
    let absent_open = !busy && state.root.is_none();
    fold_body(ui, Id::unique("git-absent"), absent_open, full_width, 0.0, true, |ui| {
        let absent_text = ui
            .ctx()
            .data(|data| data.get_temp::<String>(absent_body_id).unwrap_or_default());
        empty_panel(ui, icons, palette, "git", "Git", &absent_text, available);
    });

    // The real panel opens from the placeholder's height on the slide clock and closes back when a
    // write starts or a read removes the repository. While closing it replays its last painted
    // shapes (paint-only, no widgets or clicks), so the panel never vanishes in one frame.
    let mut outcome: Option<GitOutcome> = None;
    let content_open = !busy && state.root.is_some();
    let layer = ui.layer_id();
    let animate = motion::enabled(ui.ctx());
    let content = fold_body(
        ui,
        Id::unique("git-content"),
        content_open,
        full_width,
        0.0,
        true,
        |ui| {
            if content_open {
                let body_origin = ui.cursor().min;
                let body_mark = animate.then(|| motion::mark(ui.ctx(), layer));
                outcome = draw_git_body(ui, state, worktrees_root, in_use, icons, palette, language);
                let Some(body_mark) = body_mark else { return };
                let body_end = motion::mark(ui.ctx(), layer);
                let measured_height = ui.min_rect().height().max(1.0);
                let previous = ui
                    .ctx()
                    .data(|data| data.get_temp::<Arc<RetainedGitShapes>>(retained_git_shapes_id()));
                let captured = ui.ctx().graphics(|graphics| {
                    let list = graphics.get(layer)?;
                    let live = || {
                        list.all_entries()
                            .skip(body_mark)
                            .take(body_end.saturating_sub(body_mark).min(4096))
                            .filter(|clipped| !matches!(clipped.shape, egui::Shape::Noop))
                    };
                    if previous.as_ref().is_some_and(|snapshot| {
                        snapshot.origin == body_origin
                            && snapshot.height == measured_height
                            && motion::same_shapes(&snapshot.shapes, live())
                    }) {
                        return None;
                    }
                    Some(live().cloned().collect::<Vec<_>>())
                });
                if let Some(shapes) = captured {
                    let snapshot = RetainedGitShapes {
                        shapes,
                        origin: body_origin,
                        height: measured_height,
                    };
                    ui.ctx()
                        .data_mut(|data| data.insert_temp(retained_git_shapes_id(), Arc::new(snapshot)));
                }
            } else {
                paint_retained_git_shapes(ui, full_width);
            }
        },
    );
    if !animate || content.is_none() {
        ui.ctx()
            .data_mut(|data| data.remove::<Arc<RetainedGitShapes>>(retained_git_shapes_id()));
    }
    if ui.input(|input| input.pointer.any_click()) {
        ui.ctx().request_repaint();
    }
    outcome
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
    let width = (ui.available_width() - 36.0).max(120.0);
    let mut refresh = false;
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
    let head = workbench_header::Header {
        site: "git",
        title: branch,
        leading_icon: Some("branch"),
        subtitle: Some(&sync),
        action: Some(("more", t(language, "Git actions", "Git 操作"))),
    }
    .draw(ui, icons, palette);
    let mut menu_open = menu_open_after_click(state.actions_menu, head.clicked());
    let mut close_menu = false;
    let menu_out = crate::gui::dropdown::menu(
        ui,
        crate::gui::dropdown::MenuSpec::new(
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
                if git_menu_item(ui, icons, label, icon, palette) {
                    remote_action = Some(action);
                    close_menu = true;
                }
            }
            menu_separator(ui, palette);
            if git_menu_item(ui, icons, t(language, "Refresh", "刷新"), "refresh", palette) {
                refresh = true;
                close_menu = true;
            }
            menu_separator(ui, palette);
            if git_menu_item(
                ui,
                icons,
                t(language, "Stash (including untracked)", "贮藏（含未跟踪文件）"),
                "archive",
                palette,
            ) {
                remote_action = Some("stash");
                close_menu = true;
            }
            if state.stashes > 0 {
                let pop_label = format!("{} ({})", t(language, "Pop stash", "恢复最近的贮藏"), state.stashes);
                if git_menu_item(ui, icons, &pop_label, "restore", palette) {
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
    if refresh {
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
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(18.0);
            if small_button(ui, t(language, "Create PR", "创建 PR"), ButtonKind::Secondary, palette) {
                create_pr = true;
            }
            if state.gh {
                ui.add_space(4.0);
                if small_button(ui, t(language, "View PR", "查看 PR"), ButtonKind::Secondary, palette) {
                    view_pr = true;
                }
            }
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
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(18.0);
            if small_button(ui, t(language, "Continue", "继续"), ButtonKind::Primary, palette) {
                continue_pr = true;
            }
            ui.add_space(4.0);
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
    // View selector.
    ui.horizontal(|ui| {
        ui.add_space(GIT_HEADER_LEFT_INSET);
        let views = [
            (GitView::Changes, t(language, "Changes", "改动")),
            (GitView::History, t(language, "History", "历史")),
            (GitView::Branches, t(language, "Branches", "分支")),
            (GitView::Worktrees, t(language, "Worktrees", "工作树")),
        ];
        let widths = views.each_ref().map(|(_, label)| label_width(ui, label, 12.0) + 18.0);
        let budget =
            (ui.available_width() - GIT_HEADER_LEFT_INSET - ui.spacing().item_spacing.x * (views.len() - 1) as f32)
                .max(0.0);
        let scale = (budget / widths.iter().sum::<f32>()).min(1.0);
        for ((view, label), natural) in views.into_iter().zip(widths) {
            let active = state.view == view;
            let (rect, response) = ui.allocate_exact_size(Vec2::new(natural * scale, 26.0), Sense::click());
            let ink = paint_segment(ui, rect, &response, active, palette);
            let galley = widgets::truncated_line(
                ui.ctx(),
                label,
                FontId::new(12.0, fonts::regular()),
                Color32::WHITE,
                rect.width() - 8.0,
            );
            let pos =
                widgets::text_band_centered_top(&galley, rect.center().x - galley.size().x * 0.5, rect.center().y);
            ui.painter()
                .with_clip_rect(rect.intersect(ui.clip_rect()))
                .galley_with_override_text_color(pos, galley, ink);
            let response = if natural * scale < natural - 10.0 {
                response.on_hover_text(label)
            } else {
                response
            };
            if response.clicked() {
                state.view = view;
            }
            response.on_hover_cursor(CursorIcon::PointingHand);
        }
    });
    // The changed-file list and the sections below it use the same 12 px section gap on both
    // sides, so the list reads as one block between the view selector and Commit staged.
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
    let width = (full_width - 36.0).max(1.0);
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
        let mut show: Option<(String, bool)> = None;
        let mut toggle: Option<String> = None;
        let staged_label = t(language, "Staged", "已暂存");
        let staged_width = label_width(ui, staged_label, 10.5) + 12.0;
        for (index, rect) in visible_rows(ui, state.files.len(), 28.0) {
            let file = &state.files[index];
            let code = status_code(file);
            let staged = is_staged(file);
            let selected = state
                .selected
                .as_ref()
                .is_some_and(|selected| selected.path == file.path && !selected.staged);
            // The list content starts at the shared 18 px inset; the hover/selection wash must use
            // that same inset as the History and branch rows instead of running to the panel edge.
            let row_rect = Rect::from_min_max(
                Pos2::new(rect.left() + 18.0, rect.top()),
                Pos2::new(rect.right() - 18.0, rect.bottom()),
            );
            let row_response = ui.interact(row_rect, Id::unique(("git-file-row", &file.path)), Sense::hover());
            if ui.is_rect_visible(row_rect) {
                widgets::paint_selection_row(ui, row_rect, &row_response, selected, palette, palette.select);
            }
            let checkbox_rect =
                Rect::from_center_size(Pos2::new(rect.left() + 18.0 + 7.0, rect.center().y), Vec2::splat(14.0));
            let checked = state.chosen.contains(&file.path);
            let checkbox = ui.interact(checkbox_rect, Id::unique(("git-check", &file.path)), Sense::click());
            let painter = ui.painter().with_clip_rect(row_rect);
            let check = if ui.is_rect_visible(checkbox_rect) {
                barehand_ui::motion::toggle(ui.ctx(), checkbox.id.with("checked"), checked)
            } else {
                f32::from(checked)
            };
            painter.rect_filled(checkbox_rect, 3.0, palette.accent.gamma_multiply(check));
            painter.rect_stroke(
                checkbox_rect,
                3.0,
                egui::Stroke::new(1.0, palette.muted.lerp_to_gamma(palette.accent, check)),
                egui::StrokeKind::Inside,
            );
            if check > 0.0 {
                icons.paint(
                    ui.ctx(),
                    &painter,
                    "check",
                    centered_square(checkbox_rect, 11.0),
                    palette.on_accent.gamma_multiply(check),
                );
            }
            if checkbox.clicked() {
                toggle = Some(file.path.clone());
            }
            let code_galley = layout_text(
                ui.ctx(),
                &code,
                FontId::new(11.0, fonts::named(fonts::MONO)),
                status_color(&code, palette),
                24.0,
                None,
            );
            let (status_x, name_x) = changed_file_columns(checkbox_rect.right(), code_galley.size().x);
            widgets::paint_galley_midline_centered(&painter, status_x, rect.center().y, code_galley);
            let name = file.path.as_str();
            // The name stops 8 px before the Staged chip when there is one, otherwise at the same
            // 26 px chip gutter; the clickable name rect ends on the same edge as the text.
            let name_right = if staged {
                rect.right() - 26.0 - staged_width - 8.0
            } else {
                rect.right() - 34.0
            };
            let name_galley = widgets::truncated_line(
                ui.ctx(),
                name,
                FontId::new(12.5, fonts::regular()),
                palette.ink,
                (name_right - name_x).max(0.0),
            );
            let name_rect = Rect::from_min_max(
                Pos2::new(name_x - 2.0, rect.top()),
                Pos2::new(name_right.max(name_x - 2.0), rect.bottom()),
            );
            widgets::paint_galley_midline_centered(
                &painter.with_clip_rect(name_rect),
                name_x,
                rect.center().y,
                name_galley,
            );
            if staged {
                let staged_rect = Rect::from_min_size(
                    Pos2::new(rect.right() - staged_width - 26.0, rect.top() + 4.0),
                    Vec2::new(staged_width, 20.0),
                );
                let staged_response = ui.interact(staged_rect, Id::unique(("git-staged", &file.path)), Sense::click());
                // The chip eases between its resting and hover fill on the control clock instead
                // of switching in one frame under the pointer.
                let hover = barehand_ui::motion::hover(
                    ui.ctx(),
                    staged_response.id.with("chip-hover"),
                    staged_response.hovered() || staged_response.has_focus(),
                );
                wash(
                    &painter,
                    staged_rect,
                    theme::control_radius(staged_rect.height()),
                    palette.fill.lerp_to_gamma(palette.hover, hover),
                );
                let g = widgets::truncated_line(
                    ui.ctx(),
                    staged_label,
                    FontId::new(10.5, fonts::regular()),
                    palette.soft,
                    (staged_width - 8.0).max(10.0),
                );
                widgets::paint_galley_midline_centered(
                    &painter,
                    staged_rect.center().x - g.size().x * 0.5,
                    rect.center().y,
                    g,
                );
                if staged_response.clicked() {
                    show = Some((file.path.clone(), true));
                }
            }
            let name_response = ui.interact(name_rect, Id::unique(("git-file", &file.path)), Sense::click());
            let name_clicked = name_response.clicked();
            name_response
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_ui(|ui| {
                    ui.set_max_width(ui.spacing().tooltip_width);
                    if let Some(from) = &file.from {
                        ui.label(format!("{from} → {}", file.path));
                    } else {
                        ui.label(&file.path);
                    }
                });
            if name_clicked {
                show = Some((file.path.clone(), false));
            }
        }
        if let Some(path) = toggle
            && !state.chosen.remove(&path)
        {
            state.chosen.insert(path);
        }
        if let Some((path, staged)) = show {
            state.show_file(&path, staged);
        }
        // The selection action row eases in and out of the list on the slide clock instead of
        // pushing the diff below it down in one frame.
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
        ui.add_space(12.0);
        let (staged, conflicts) = *state
            .file_summary
            .get_or_insert_with(|| (state.files.iter().any(is_staged), has_conflicts(&state.files)));
        text_row(
            ui,
            width,
            match (language, !staged) {
                (Language::Chinese, true) => "提交已暂存（暂存区为空）",
                (Language::Chinese, false) => "提交已暂存",
                (Language::English, true) => "Commit staged (nothing staged)",
                (Language::English, false) => "Commit staged",
            },
            FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
            palette.muted,
            Some(18.0),
        );
        ui.add_space(4.0);
        let commit_label = t(language, "Commit", "提交");
        if field_action(
            ui,
            width,
            TextEdit::singleline(&mut state.message)
                .id(Id::unique("git-commit-message"))
                .hint_text(t(language, "Commit message", "提交信息")),
            commit_label,
            palette,
        ) {
            state.confirm_commit = true;
        }
        // An overlong message is refused before dispatch with an inline explanation. Nothing is
        // cut or cleared: the person sees why and can shorten it.
        let overlong = commit_message_too_long(&state.message);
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
        // The commit confirmation eases open and closed on the slide clock so the sections below
        // move with the fold instead of jumping.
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
                        if !small_button(ui, label, ButtonKind::Primary, palette) {
                            continue;
                        }
                        if overlong {
                            state.error = Some(commit_message_too_long_text(language).to_owned());
                        } else {
                            state.dispatch(ui.ctx(), move |git| git.commit(push));
                        }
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
            let label = if selected.staged {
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
            if !selected.staged {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_space(18.0);
                    if small_button(ui, t(language, "Discard", "放弃改动"), ButtonKind::Danger, palette) {
                        state.confirm_discard = Some(selected.path.clone());
                    }
                });
            }
        },
    );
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
                        Id::unique((
                            "git-diff-enter",
                            selected.path.as_str(),
                            selected.staged,
                            diff.text.len(),
                        )),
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
    let width = (ui.available_width() - 36.0).max(120.0);
    if state.commits.is_empty() {
        ui.horizontal(|ui| {
            ui.add_space(18.0);
            ui.label(
                egui::RichText::new(t(language, "No commits yet.", "还没有提交。"))
                    .size(12.5)
                    .color(palette.muted),
            );
        });
        return;
    }
    let mut choose: Option<usize> = None;
    for (index, outer) in visible_rows(ui, state.commits.len(), 28.0) {
        let commit = &state.commits[index];
        let rect = Rect::from_min_max(
            Pos2::new(outer.left() + GIT_HEADER_LEFT_INSET, outer.top()),
            Pos2::new(outer.right() - GIT_HEADER_LEFT_INSET, outer.bottom()),
        );
        let response = ui.interact(rect, Id::unique(("git-commit-row", index)), Sense::click());
        if ui.is_rect_visible(rect) {
            let selected = state.selected_commit.as_deref().is_some_and(|hash| hash == commit.hash);
            widgets::paint_selection_row(ui, rect, &response, selected, palette, palette.fill);
        }
        let hash = layout_text(
            ui.ctx(),
            &commit.short,
            FontId::new(11.0, fonts::named(fonts::MONO)),
            palette.violet,
            60.0,
            None,
        );
        // The hash and subject share the row's optical midline even though the mono hash and
        // proportional subject have different line boxes.
        widgets::paint_galley_midline_centered(ui.painter(), rect.left() + 18.0, rect.center().y, hash);
        let subject = widgets::truncated_line(
            ui.ctx(),
            &commit.subject,
            FontId::new(12.5, fonts::regular()),
            palette.ink,
            (width - 90.0).max(0.0),
        );
        widgets::paint_galley_midline_centered(ui.painter(), rect.left() + 78.0, rect.center().y, subject);
        let clicked = response.clicked();
        response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(format!("{} · {}\n{}", commit.author, commit.when, commit.subject));
        if clicked {
            choose = Some(index);
        }
    }
    if let Some(index) = choose {
        state.show_commit(index);
    }
    if let Some(diff) = &state.commit_diff {
        ui.add_space(6.0);
        patch_block(ui, diff, width, palette, language);
    }
}

fn draw_branches(ui: &mut Ui, state: &mut GitState, palette: Palette, language: Language) {
    let width = (ui.available_width() - 36.0).max(1.0);
    let mut switch: Option<String> = None;
    let mut delete: Option<String> = None;
    let switch_label = t(language, "Switch", "切换");
    let delete_label = t(language, "Delete", "删除");
    let button_max = ((width - 4.0) * 0.5).max(0.0);
    let switch_width = (label_width(ui, switch_label, 11.0) + 20.0).min(button_max);
    let delete_width = (label_width(ui, delete_label, 11.0) + 20.0).min(button_max);
    let action_width = switch_width + 4.0 + delete_width;
    let stacked = width < action_width + 52.0;
    let height = ui.spacing().interact_size.y.max(28.0) + if stacked { 22.0 } else { 0.0 };
    for (index, outer) in visible_rows(ui, state.branches.len(), height) {
        let branch = &state.branches[index];
        let current = branch == &state.branch;
        let center = outer.center() - Vec2::new(0.0, if stacked { 11.0 } else { 0.0 });
        let rect = Rect::from_center_size(center, Vec2::new(width, 28.0));
        let reserve = if current {
            52.0
        } else if stacked {
            0.0
        } else {
            action_width + 6.0
        };
        let branch_galley = widgets::truncated_line(
            ui.ctx(),
            branch,
            FontId::new(
                12.5,
                if current {
                    fonts::named(fonts::SEMIBOLD)
                } else {
                    fonts::regular()
                },
            ),
            if current { palette.ink } else { palette.soft },
            (width - reserve).max(0.0),
        );
        let branch_width = branch_galley.size().x;
        widgets::paint_galley_midline_centered(ui.painter(), rect.left(), rect.center().y, branch_galley);
        if current {
            let current_galley = layout_text(
                ui.ctx(),
                t(language, "current", "当前"),
                FontId::new(10.5, fonts::regular()),
                palette.faint,
                f32::INFINITY,
                None,
            );
            widgets::paint_galley_midline_centered(
                ui.painter(),
                rect.left() + branch_width + 6.0,
                rect.center().y,
                current_galley,
            );
        } else {
            let button_top = if stacked { rect.bottom() } else { rect.top() + 3.0 };
            let delete_rect = Rect::from_min_size(
                Pos2::new(rect.right() - delete_width, button_top),
                Vec2::new(delete_width, 22.0),
            );
            let switch_rect = Rect::from_min_size(
                Pos2::new(delete_rect.left() - switch_width - 4.0, button_top),
                Vec2::new(switch_width, 22.0),
            );
            let switch_response = ui.interact(switch_rect, Id::unique(("git-switch", branch)), Sense::click());
            widgets::paint_button_label(
                ui,
                switch_rect,
                &switch_response,
                switch_label,
                FontId::new(11.0, fonts::regular()),
                ButtonKind::Quiet,
                palette,
            );
            let delete_response = ui.interact(delete_rect, Id::unique(("git-delete", branch)), Sense::click());
            widgets::paint_button_label(
                ui,
                delete_rect,
                &delete_response,
                delete_label,
                FontId::new(11.0, fonts::regular()),
                ButtonKind::Danger,
                palette,
            );
            if switch_response.clicked() {
                switch = Some(branch.clone());
            }
            if delete_response.clicked() {
                delete = Some(branch.clone());
            }
        }
    }
    if let Some(branch) = switch {
        state.dispatch(ui.ctx(), move |git| git.switch_branch(&branch));
    }
    if let Some(branch) = delete {
        state.confirm_branch = Some(branch);
    }
    if let Some(branch) = state.confirm_branch.clone() {
        ui.add_space(8.0);
        // The sentence gets its own wrapped row: as an unwrapped label beside the buttons a long
        // branch name can push Delete and Cancel off the panel.
        let sentence = match language {
            Language::Chinese => {
                format!("删除 {branch} 吗？只能删除已合并的分支。")
            }
            Language::English => {
                format!("Delete {branch}? Only merged branches can be deleted.")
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
            if small_button(ui, t(language, "Delete", "删除"), ButtonKind::Danger, palette) {
                state.dispatch(ui.ctx(), move |git| git.delete_branch(&branch));
            }
            if small_button(ui, t(language, "Cancel", "取消"), ButtonKind::Secondary, palette) {
                state.confirm_branch = None;
            }
        });
    }
    ui.add_space(12.0);
    if field_action(
        ui,
        width,
        TextEdit::singleline(&mut state.new_branch)
            .id(Id::unique("git-new-branch"))
            .hint_text(t(language, "New branch name", "新分支名称")),
        t(language, "Create & switch", "创建并切换"),
        palette,
    ) {
        state.dispatch(ui.ctx(), GitState::create_branch);
    }
    ui.add_space(12.0);
    text_row(
        ui,
        width,
        t(language, "Remotes", "远程"),
        FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
        palette.muted,
        Some(18.0),
    );
    ui.add_space(4.0);
    let mut remove_remote = None;
    if state.remotes.is_empty() {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(18.0);
            ui.label(
                egui::RichText::new(t(language, "No remotes.", "没有远程。"))
                    .size(12.0)
                    .color(palette.faint),
            );
        });
    } else {
        let remove_label = t(language, "Remove", "移除");
        let remove_w = widgets::button_label_width(ui.ctx(), remove_label, FontId::new(12.0, fonts::regular()));
        for remote in &state.remotes {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(18.0);
                // A long URL is elided so the Remove button always stays inside the panel.
                let name = widgets::truncated_line(
                    ui.ctx(),
                    remote,
                    FontId::new(12.5, fonts::regular()),
                    palette.ink,
                    (width - remove_w - 6.0).max(20.0),
                );
                let (slot, _) = ui.allocate_exact_size(name.size(), Sense::hover());
                widgets::paint_galley_midline_centered(ui.painter(), slot.left(), slot.center().y, name);
                ui.add_space(6.0);
                if small_button(ui, remove_label, ButtonKind::Danger, palette) {
                    remove_remote = Some(remote.clone());
                }
            });
        }
    }
    if let Some(remote) = remove_remote {
        state.confirm_remote = Some(remote);
    }
    if let Some(remote) = state.confirm_remote.clone() {
        ui.add_space(4.0);
        let sentence = match language {
            Language::Chinese => {
                format!("移除远程 {remote} 吗？跟踪分支将失去对应的远程。")
            }
            Language::English => {
                format!("Remove remote {remote}? Tracking branches are left without a remote.")
            }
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
                state.dispatch(ui.ctx(), move |git| git.remove_remote(&remote));
            }
            if small_button(ui, t(language, "Cancel", "取消"), ButtonKind::Secondary, palette) {
                state.confirm_remote = None;
            }
        });
    }
    ui.add_space(8.0);
    let add_label = t(language, "Add", "添加");
    let add_w = widgets::button_label_width(ui.ctx(), add_label, FontId::new(12.0, fonts::regular()));
    let name = TextEdit::singleline(&mut state.new_remote)
        .id(Id::unique("git-remote-name"))
        .hint_text(t(language, "Remote name", "远程名称"));
    let url = TextEdit::singleline(&mut state.new_remote_url)
        .id(Id::unique("git-remote-url"))
        .hint_text("URL");
    let name_width = 110.0 + GIT_FIELD_OVERHEAD_X;
    let url_width = width - name_width - 8.0 - add_w;
    let add_remote = if url_width < MIN_FIELD_WIDTH {
        field_row(ui, |ui| text_field(ui, width, name, palette));
        field_action(ui, width, url, add_label, palette)
    } else {
        field_row(ui, |ui| {
            text_field(ui, name_width, name, palette);
            ui.add_space(4.0);
            text_field(ui, url_width, url, palette);
            ui.add_space(4.0);
            small_button_sized(ui, add_label, ButtonKind::Primary, palette, 30.0)
        })
    };
    if add_remote {
        state.dispatch(ui.ctx(), GitState::add_remote);
    }
}

fn field_frame(palette: Palette) -> egui::Frame {
    egui::Frame::new()
        .fill(palette.fill)
        .corner_radius(GIT_FIELD_RADIUS)
        .inner_margin(egui::Margin::symmetric(GIT_FIELD_INSET_X, GIT_FIELD_INSET_Y))
        .stroke(Stroke::new(1.0, palette.hair))
}

/// A field frame whose content always lays out top-down. Inside a horizontal button row the
/// frame would otherwise inherit the horizontal layout, and its content height would be the
/// row's 34 px interact height instead of the 28 px field content. The inner 28 px floor also
/// overrides the theme's 34 px TextEdit minimum, so the frame is exactly 30 px outer.
fn field_frame_show<R>(
    palette: Palette,
    ui: &mut Ui,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> egui::InnerResponse<R> {
    let mut prepared = field_frame(palette).begin(ui);
    let inner = prepared
        .content_ui
        .with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.spacing_mut().interact_size.y = GIT_FIELD_CONTENT_HEIGHT;
            add_contents(ui)
        })
        .inner;
    let response = prepared.end(ui);
    egui::InnerResponse::new(inner, response)
}

/// A row whose only controls are 30 px fields (and their adjacent action buttons). Giving the
/// row an explicit 30 px height avoids the theme's 34 px interact-height floor reserving two
/// extra pixels above and below the row.
fn field_row<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 30.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(GIT_HEADER_LEFT_INSET);
            add_contents(ui)
        },
    )
    .inner
}

const MIN_FIELD_WIDTH: f32 = GIT_FIELD_OVERHEAD_X + 56.0;

fn text_field(ui: &mut Ui, width: f32, edit: TextEdit<'_>, palette: Palette) {
    let field = field_frame_show(palette, ui, |ui| {
        let inner = (width - GIT_FIELD_OVERHEAD_X).max(1.0);
        ui.set_width(inner);
        ui.add(
            edit.font(FontId::new(12.5, fonts::regular()))
                .desired_width(inner)
                .frame(egui::Frame::NONE),
        )
    });
    widgets::focus_ring(
        ui,
        field.inner.id,
        field.response.rect,
        GIT_FIELD_RADIUS,
        field.inner.has_focus(),
        palette,
    );
}

/// Stack the action rather than forcing a minimum-width input past the right inset. The edit's
/// explicit id stays the same across a reflow, so resizing preserves the caret and keyboard focus.
fn field_action(ui: &mut Ui, width: f32, edit: TextEdit<'_>, label: &str, palette: Palette) -> bool {
    let inline_width = width - widgets::button_label_width(ui.ctx(), label, FontId::new(12.0, fonts::regular())) - 6.0;
    if inline_width < MIN_FIELD_WIDTH {
        field_row(ui, |ui| text_field(ui, width, edit, palette));
        field_row(ui, |ui| {
            small_button_sized(ui, label, ButtonKind::Primary, palette, 30.0)
        })
    } else {
        field_row(ui, |ui| {
            text_field(ui, inline_width, edit, palette);
            ui.add_space(6.0);
            small_button_sized(ui, label, ButtonKind::Primary, palette, 30.0)
        })
    }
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
    let width = (ui.available_width() - 36.0).max(1.0);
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
    let mut open = None;
    let mut confirm = None;
    for worktree in &state.worktrees {
        let label = if worktree.detached || worktree.branch.is_empty() {
            t(language, "Detached HEAD", "游离 HEAD")
        } else {
            worktree.branch.as_str()
        };
        let label = widgets::truncated_line(
            ui.ctx(),
            label,
            FontId::new(12.5, fonts::regular()),
            if worktree.current { palette.ink } else { palette.soft },
            (width - 80.0).max(0.0),
        );
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(18.0);
            let (rect, _) = ui.allocate_exact_size(label.size(), Sense::hover());
            paint_galley(ui.painter(), rect.min, label);
            if worktree.current {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(t(language, "current", "当前"))
                        .size(10.5)
                        .color(palette.faint),
                );
            }
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(18.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(worktree.path.display().to_string())
                        .size(11.0)
                        .color(palette.faint),
                )
                .wrap(),
            );
        });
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
        width,
        TextEdit::singleline(&mut state.new_worktree)
            .id(Id::unique("git-new-worktree"))
            .hint_text(t(language, "New worktree branch", "新工作树分支")),
        t(language, "Create worktree", "创建工作树"),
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
    fn quick_commit_works_without_ever_opening_the_drawer() {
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
            staged: false,
        });
        let working = state.scroll_key();
        assert_ne!(changes, working);
        state.selected.as_mut().unwrap().staged = true;
        assert_ne!(working, state.scroll_key());
        state.selected.as_mut().unwrap().staged = false;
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
    fn changed_file_columns_keep_equal_gaps_around_the_status_letter() {
        for status_width in [6.0, 13.2, 22.0] {
            let (status_x, name_x) = changed_file_columns(32.0, status_width);
            assert!((status_x - 32.0 - CHANGED_FILE_GAP).abs() < 0.001);
            assert!((name_x - status_x - status_width - CHANGED_FILE_GAP).abs() < 0.001);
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
        let hash_axis = hash.pos.y + widgets::midline_center(&hash.galley);
        let subject_axis = subject.pos.y + widgets::midline_center(&subject.galley);
        assert!(
            (hash_axis - subject_axis).abs() < 0.1,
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
            let _ = git_menu_item(ui, &mut icons, "Fetch", "down", Palette::dark());
            row_height = ui.min_rect().height();
        });
        output.textures_delta.clear();
        assert!((row_height - crate::gui::dropdown::MENU_ITEM_HEIGHT).abs() < 0.01);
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
            crate::gui::dropdown::MENU_ITEM_FONT
        );
        assert!((glyph.pos.x - (row_left + crate::gui::dropdown::MENU_ITEM_TEXT_X)).abs() < 0.01);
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
            let _ = draw(
                ui,
                &mut state,
                GitScope {
                    cwd: None,
                    worktrees_root: Path::new(""),
                    in_use: &[],
                },
                &mut icons,
                palette,
                language,
            );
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
        assert_eq!(icon_centers.len(), 2, "branch and overflow icons");
        for center in icon_centers {
            assert!((center - row_center).abs() < 0.1, "icon center {center}");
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
        assert!(!has_conflicts(&untracked));
        let conflict = parse_status("UU both.txt\0");
        assert!(has_conflicts(&conflict));
    }

    #[test]
    fn worktree_porcelain_keeps_spaces_and_detached_entries() {
        let text = "worktree C:/work/main repo\nHEAD abc\nbranch refs/heads/main\n\n\
                    worktree C:/work/side repo\nHEAD def\ndetached\n\n\
                    worktree C:/work/bare\nbare\n\n";
        let parsed = parse_worktrees(text);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].path, PathBuf::from("C:/work/main repo"));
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
            let preview = describe(&root, "linkdir", false, true).unwrap();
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
        let preview = describe(&root, "link.md", false, true).unwrap();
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
        let catalog = probe(&root);
        let branches = catalog.branches();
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
            staged: false,
        };
        let (answered, result) = read_patches(&root, Some(&selected), None, false)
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
        state.apply_patches(read_patches(&root, Some(&selected), None, false));
        assert!(
            state.diff.is_none(),
            "a selection the panel no longer holds is not answered"
        );
        state.selected = Some(selected.clone());
        state.apply_patches(read_patches(&root, Some(&selected), None, false));
        assert!(state.diff.as_ref() == Some(&diff));
        assert!(read_patches(&root, None, None, false).file.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A click chooses a file and a commit; the worker reads both patches, so no frame runs
    /// `git diff` or `git show`.
    #[test]
    fn patch_errors_survive_an_unrelated_success_and_released_reads_cannot_land() {
        let selected = Selected {
            path: "file.txt".into(),
            staged: false,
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
        state.show_file("tracked.txt", false);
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
        assert!(!Cached::Ready(9, Arc::new(absent(Path::new("x"), String::new()))).accepts(7));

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
        let result = state.run_quick(QuickKind::Commit, "quick commit");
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
        state.show_file("tracked.txt", false);
        settle_patches(&mut state);
        assert!(state.diff.as_ref().is_some_and(|diff| diff.text.contains("-one")));
        state.chosen.insert("tracked.txt".into());
        state.chosen.insert("new.txt".into());
        state.update_index(true);
        assert!(state.files.iter().all(is_staged));
        state.message = "second".into();
        state.confirm_commit = true;
        state.commit(false);
        assert!(state.error.is_none(), "{:?}", state.error);
        assert!(state.files.is_empty());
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
        let mut catalog = absent(Path::new("."), String::new());
        catalog.files = (0..10_000)
            .map(|index| changed_file(&format!("file-{index}")))
            .collect();
        catalog.files[9999].index = 'U';
        for expected in [true, false] {
            if !expected {
                catalog.files[9999].index = ' ';
            }
            state.publish(catalog.clone());
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(320.0);
                ui.spacing_mut().item_spacing.y = 4.0;
                let top = ui.cursor().min + Vec2::new(0.0, 9_000.0 * 32.0);
                ui.set_clip_rect(Rect::from_min_size(top, Vec2::new(320.0, 64.0)));
                draw_changes(ui, &mut state, &mut icons, Palette::dark(), Language::English);
                assert!(ui.min_rect().height() > 320_000.0);
            });
            let paths: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text().starts_with("file-") => Some(text.galley.text()),
                    _ => None,
                })
                .collect();
            assert_eq!(paths, ["file-9000", "file-9001"]);
            assert_eq!(state.file_summary, Some((expected, expected)));
            output.drop_without_applying_deltas();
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
                    && matches!(text.galley.text(), "Create & switch" | "Add" | "Switch" | "Delete")
                {
                    actions += 1;
                    assert!(text.pos.x + text.galley.size().x <= width - GIT_HEADER_LEFT_INSET + 0.5);
                }
            }
            assert_eq!(actions, 4);
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn a_clean_repository_inside_the_content_fold_uses_finite_viewport_height() {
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
        let (height, texts) = draw_git_page(&ctx, 0.0, &mut state, cwd, &mut icons, Palette::dark());
        assert!(height.is_finite() && height <= 700.0, "{height}");
        assert!(texts.iter().any(|(text, _)| text == "Nothing to commit"));
    }

    #[test]
    fn git_single_line_fields_use_the_compact_workbench_metrics() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        for size in [12.0_f32, 12.5] {
            let mut value = String::new();
            let mut rect = None;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let field = field_frame_show(Palette::dark(), ui, |ui| {
                    ui.set_width(200.0);
                    ui.add(
                        TextEdit::singleline(&mut value)
                            .font(FontId::new(size, fonts::regular()))
                            .frame(egui::Frame::NONE)
                            .desired_width(f32::INFINITY),
                    );
                });
                rect = Some(field.response.rect);
            });
            output.textures_delta.clear();
            let rect = rect.expect("field was not drawn");
            assert!(
                (rect.height() - 30.0).abs() < 0.01,
                "font {size} field height {}",
                rect.height()
            );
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
            files: vec![changed_file("src/a.rs")],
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
        assert!((history[0].x - 96.0).abs() < 0.01, "{:?}", history[0]);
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
            let _ = git_menu_item(
                ui,
                &mut icons,
                "Fetch",
                git_remote_action_icon("fetch"),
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
    fn the_view_selector_segment_uses_the_compact_control_radius() {
        use egui::Shape;

        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, false);
        let palette = Palette::dark();
        let rect = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(80.0, 26.0));
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let response = ui.interact(rect, Id::unique("test-segment"), Sense::click());
            assert_eq!(paint_segment(ui, rect, &response, true, palette), palette.ink);
        });
        output.textures_delta.clear();
        let radius = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Rect(painted)
                    if (painted.rect.width() - rect.width()).abs() < 0.01
                        && (painted.rect.height() - rect.height()).abs() < 0.01 =>
                {
                    Some(painted.corner_radius.nw)
                }
                _ => None,
            })
            .expect("the active segment was not painted");
        assert_eq!(
            radius,
            theme::control_radius(rect.height()) as u8,
            "a 26 px segment takes the compact 7 px radius, not the 8 px list-row radius"
        );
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
                Shape::Text(text) if text.galley.text() == long => Some(text),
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

    /// The height the Git page allocated this frame, for measuring the busy/real swap.
    fn draw_git_page(
        ctx: &egui::Context,
        time: f64,
        state: &mut GitState,
        cwd: &Path,
        icons: &mut IconCache,
        palette: Palette,
    ) -> (f32, Vec<(String, f32)>) {
        let mut height = 0.0_f32;
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(520.0, 700.0))),
                ..Default::default()
            },
            |ui| {
                ui.set_width(520.0);
                let root = Path::new(r"C:\no-such-worktree-root");
                let _ = draw(
                    ui,
                    state,
                    GitScope {
                        cwd: Some(cwd),
                        worktrees_root: root,
                        in_use: &[],
                    },
                    icons,
                    palette,
                    Language::English,
                );
                height = ui.min_rect().height();
            },
        );
        let texts = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some((text.galley.text().to_owned(), text.opacity_factor)),
                _ => None,
            })
            .collect();
        output.textures_delta.clear();
        (height, texts)
    }

    #[test]
    fn the_reading_placeholder_swaps_with_the_real_git_panel_by_easing_height() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let cwd = Path::new(r"C:\barehand-git-swap-test");
        let mut icons = IconCache::new();
        let palette = Palette::dark();
        // Reading the repository: the placeholder is on screen, the real panel is not.
        let mut state = GitState {
            context: cwd.to_string_lossy().into_owned(),
            reading: Some((cwd.to_path_buf(), 0)),
            ..GitState::default()
        };
        let mut now = 0.0_f64;
        let mut step = |state: &mut GitState, icons: &mut IconCache| {
            now += 0.02;
            draw_git_page(&ctx, now, state, cwd, icons, palette)
        };
        let mut reading_height = 0.0;
        for _ in 0..30 {
            (reading_height, _) = step(&mut state, &mut icons);
        }
        let (_, reading_texts) = step(&mut state, &mut icons);
        assert!(
            reading_texts
                .iter()
                .any(|(text, _)| text.contains("Reading the repository")),
            "the reading placeholder must be painted: {reading_texts:?}"
        );
        assert!(reading_height > 100.0, "the placeholder has height: {reading_height}");

        // The read lands: the placeholder folds away and the real panel eases in.
        let mut real = GitState {
            context: cwd.to_string_lossy().into_owned(),
            root: Some(cwd.to_path_buf()),
            branch: "main".into(),
            files: vec![changed_file("src/a.rs"), changed_file("src/b.rs")],
            ..GitState::default()
        };
        let mut mid_heights = Vec::new();
        let mut mid_placeholders = 0;
        for _ in 0..4 {
            let (height, texts) = step(&mut real, &mut icons);
            mid_heights.push(height);
            if texts.iter().any(|(text, _)| text.contains("Reading the repository")) {
                mid_placeholders += 1;
            }
        }
        let _ = &mut state;
        let mut final_height = 0.0;
        let mut final_texts = Vec::new();
        for _ in 0..30 {
            (final_height, final_texts) = step(&mut real, &mut icons);
        }
        assert!(
            mid_placeholders > 0,
            "the placeholder must stay painted while it folds away: {mid_heights:?}"
        );
        assert!(
            mid_heights
                .iter()
                .any(|height| *height < reading_height - 0.5 && *height > final_height + 0.5),
            "the swap must pass through an intermediate height, not snap: reading {reading_height}, mid {mid_heights:?}, final {final_height}"
        );
        assert!(
            !final_texts
                .iter()
                .any(|(text, _)| text.contains("Reading the repository")),
            "the placeholder is released once the fold ends: {final_texts:?}"
        );
        assert!(
            final_texts.iter().any(|(text, _)| text == "src/a.rs")
                && final_texts.iter().any(|(text, _)| text == "Commit message"),
            "the real panel is painted: {final_texts:?}"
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
        state.commit(false);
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
                let _ = draw(
                    ui,
                    state,
                    GitScope {
                        cwd: Some(cwd),
                        worktrees_root: Path::new(r"C:\no-such-worktree-root"),
                        in_use: &[],
                    },
                    icons,
                    palette,
                    Language::English,
                );
                height = ui.min_rect().height();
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
    fn ready_to_busy_keeps_the_outgoing_git_body_painted_while_it_folds() {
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
        let content_progress = Id::unique("git-content").with("progress");
        assert!(barehand_ui::motion::fraction_at_rest(&ctx, content_progress, 1.0));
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

        let mut saw_outgoing_partial = false;
        let mut saw_placeholder = false;
        let mut busy_heights = Vec::new();
        // The filename has its own row clip at y=96. Sample the start of the fade while
        // that row still intersects the shrinking panel, then check the clipped phase.
        for _ in 0..4 {
            let (height, texts) = step(&mut state, &mut now, 0.005);
            busy_heights.push(height);
            let alpha = git_alpha_of(&texts, "src/a.rs").expect("outgoing real panel body painted on busy frame");
            assert!(alpha > 0, "outgoing body stays visible while its fold closes");
            if alpha < 255 {
                saw_outgoing_partial = true;
            }
        }
        assert!(
            saw_outgoing_partial,
            "outgoing body fades/folds rather than vanishing: {busy_heights:?}"
        );
        let (_, clipped) = step(&mut state, &mut now, 0.025);
        assert!(
            git_alpha_of(&clipped, "src/a.rs").is_none(),
            "closed rows must leave the clip"
        );
        assert!(!barehand_ui::motion::fraction_at_rest(&ctx, content_progress, 0.0));
        for _ in 0..25 {
            let (_, texts) = step(&mut state, &mut now, 0.02);
            if git_alpha_of(&texts, "Git is working").is_some() {
                saw_placeholder = true;
            }
        }
        assert!(saw_placeholder, "busy placeholder painted during busy state");
        let (_, busy_settled_texts) = step(&mut state, &mut now, 0.02);
        assert!(
            git_alpha_of(&busy_settled_texts, "src/a.rs").is_none(),
            "settled busy panel releases the closed git-content body"
        );
        assert!(barehand_ui::motion::fraction_at_rest(&ctx, content_progress, 0.0));
        assert!(ctx.data(|data| {
            data.get_temp::<Arc<RetainedGitShapes>>(retained_git_shapes_id())
                .is_none()
        }));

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
    fn reading_to_no_repository_eases_and_keeps_git_content_registered() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, true);
        let cwd = Path::new(r"C:\barehand-git-reading-absent-test");
        let mut icons = IconCache::new();
        let palette = Palette::dark();
        let mut state = GitState {
            context: cwd.to_string_lossy().into_owned(),
            reading: Some((cwd.to_path_buf(), 0)),
            ..GitState::default()
        };
        let mut now = 0.0_f64;
        let mut step = |state: &mut GitState, now: &mut f64| {
            *now += 0.02;
            git_step_detail(&ctx, *now, state, cwd, &mut icons, palette)
        };
        for _ in 0..30 {
            step(&mut state, &mut now);
        }
        assert!(git_alpha_of(&step(&mut state, &mut now).1, "Reading the repository").is_some());

        // The read finishes with no repository: the placeholder must keep folding out and the
        // error state itself must ease in inside its fold rather than popping at full size.
        let land = state.page.fill();
        land(Ok(absent(cwd, top_error())));
        let mut saw_placeholder_mid = false;
        let mut saw_error_partial = false;
        let mut saw_error_open_step = false;
        let mut prev_error_y: Option<f32> = None;
        for _ in 0..8 {
            let (_, texts) = step(&mut state, &mut now);
            if git_alpha_of(&texts, "Reading the repository").is_some() {
                saw_placeholder_mid = true;
            }
            if let Some((_, alpha, y)) = texts.iter().find(|(text, _, _)| text.contains("No Git repository")) {
                if *alpha > 0 && *alpha < 255 {
                    saw_error_partial = true;
                }
                if prev_error_y.is_some_and(|prev| (*y - prev).abs() > 0.1) {
                    saw_error_open_step = true;
                }
                prev_error_y = Some(*y);
            }
        }
        assert!(
            saw_placeholder_mid,
            "reading placeholder stays painted while folding out"
        );
        assert!(
            saw_error_partial,
            "no-repository message eases its opacity instead of popping"
        );
        assert!(
            saw_error_open_step,
            "no-repository message eases its position/height instead of jumping"
        );
        let content_progress = Id::unique("git-content").with("progress");
        for _ in 0..30 {
            step(&mut state, &mut now);
        }
        assert!(barehand_ui::motion::fraction_at_rest(&ctx, content_progress, 0.0));
        assert!(barehand_ui::motion::fraction_at_rest(
            &ctx,
            Id::unique("git-absent").with("progress"),
            1.0
        ));
        let (_, settled) = step(&mut state, &mut now);
        assert!(git_alpha_of(&settled, "Reading the repository").is_none());
        assert_eq!(git_alpha_of(&settled, "No Git repository in this folder"), Some(255));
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
                staged: false,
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
