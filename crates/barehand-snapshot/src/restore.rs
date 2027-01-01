//! Plan an entire restore before writing. Never clear a directory, cross a link or nested
//! repository, or interpret an excluded path as a deletion. Merge conflicts are reported
//! with their markers; I/O failures trigger a guarded rollback from the recovery commit.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::index::SnapshotId;
use crate::store::{Blob, MAX_FILE_BYTES, Store, Tree};

/// How to treat a file someone else changed after the turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Policy {
    /// Touch only the files nobody has edited since. Any local edit stops the restore.
    Safe,
    /// Take the turn's edit back with `git merge-file`, leaving markers where it cannot. The default, and
    /// the only setting under which an overlapping hand-edit survives at all.
    #[default]
    Merge,
    /// Overwrite local edits — upstream's `force=True` (`snapshots.py:486-489`). The bytes it replaces are
    /// in [`Restore::backup`] first, and a directory or a nested repository is still never removed.
    Force,
}

impl Policy {
    /// The name for the UI and the journal line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Merge => "merge",
            Self::Force => "force",
        }
    }
}

/// What happened to one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// Written from the snapshot with `git checkout`.
    Restored,
    /// Rewritten by the three-way merge.
    Merged,
    /// Removed, because the turn created it and nothing has edited it since.
    Removed,
    /// Deliberately left as it is.
    Kept,
}

/// One path's outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// Repo-relative path.
    pub path: String,
    /// What was done to it.
    pub how: How,
}

/// A file whose local edit could not be reconciled silently.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    /// Repo-relative path.
    pub path: String,
    /// Why it conflicts.
    pub kind: ConflictKind,
    /// How many `<<<<<<<` blocks the bytes we wrote contain — zero for a kind that wrote nothing.
    pub hunks: usize,
}

/// The kinds of disagreement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// `git merge-file` wrote overlapping hunks; the file on disk carries the markers.
    Markers,
    /// A side is binary, a symlink, a gitlink, or over the size cap: nothing to merge line-wise.
    NotText,
    /// The turn added the file and someone edited it since; deleting it would take their work too.
    AddedThenEdited,
    /// The turn deleted the file and someone recreated it since.
    DeletedThenEdited,
}

impl ConflictKind {
    /// A one-line explanation for the panel.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Markers => "changed in the same lines after the turn; markers left in the file",
            Self::NotText => "binary or too large to merge; not restored",
            Self::AddedThenEdited => "created by the turn and edited since; left in place",
            Self::DeletedThenEdited => "deleted by the turn and recreated since; left in place",
        }
    }
}

/// Why nothing was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blocked {
    /// Files someone changed after the turn, under [`Policy::Safe`].
    LocalEdits {
        /// The paths, in plan order.
        paths: Vec<String>,
    },
    /// A `.git` sits at or above a target: the checkpoint holds a commit id for that folder, not its files
    /// (upstream's `_check_restore`, `snapshots.py:522-533`).
    NestedRepo {
        /// The directory, repo-relative; empty means the work folder itself.
        path: String,
    },
    /// A directory is in the way of a file. Removing it is not this crate's call.
    DirectoryInWay {
        /// The path.
        path: String,
    },
    /// A file or link the snapshot repository does not hold (and so cannot back up) is at a path the
    /// restore would write. Overwriting it would lose bytes the recovery commit does not have.
    UnbackedFileInWay {
        /// The path.
        path: String,
    },
    /// The checkpoint has no recorded turn end, so the turn's edits cannot be told from later ones
    /// (upstream's `require_end`, `snapshots.py:437-439`).
    NoTurnEnd {
        /// The turn.
        turn: u32,
    },
}

impl Blocked {
    /// The message the shell shows. Upstream's phrasing is the model: say plainly that nothing was done
    /// (`snapshots.py:53-54`).
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::LocalEdits { paths } => {
                let shown = paths.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
                let more = paths
                    .len()
                    .checked_sub(5)
                    .map_or_else(String::new, |n| format!(" and {n} more"));
                format!("{shown}{more} changed after the turn; nothing was restored")
            }
            Self::NestedRepo { path } => format!(
                "cannot restore: {path} holds its own git repository, and the checkpoint does not contain \
                 its files. Nothing was restored."
            ),
            Self::DirectoryInWay { path } => format!(
                "cannot restore {path}: a directory is in the way, and this crate does not remove \
                 directories. Nothing was restored."
            ),
            Self::UnbackedFileInWay { path } => format!(
                "{path} holds a file excluded from snapshots, or a link; it cannot be backed up. \
                 Move it somewhere else, then try again. Nothing was restored."
            ),
            Self::NoTurnEnd { turn } => format!(
                "the checkpoint before turn {turn} has no recorded end, so its authorship cannot be \
                 established. Nothing was restored."
            ),
        }
    }
}

/// The result of a restore.
#[derive(Clone, Debug)]
pub enum Restore {
    /// Every path came straight out of the snapshot; no merge ran.
    Clean {
        /// What was written or removed, in plan order.
        changes: Vec<Change>,
        /// The commit of the folder taken before anything changed: `Some` for a restore, `None` for a
        /// preview, which reads the folder but never writes it.
        backup: Option<SnapshotId>,
        /// Paths left alone by design.
        kept: Vec<String>,
    },
    /// At least one path went through the three-way merge.
    Merged {
        /// What was written, merged, or removed.
        changes: Vec<Change>,
        /// Files left with markers, or refused as unmergeable. **Empty is normal here**: a successful
        /// three-way merge is still a merge, which is why this variant is chosen by mechanism and not by
        /// outcome.
        conflicts: Vec<Conflict>,
        /// The commit of the folder taken before anything changed: `Some` for a restore, `None` for a
        /// preview, which reads the folder but never writes it.
        backup: Option<SnapshotId>,
        /// Paths left alone by design.
        kept: Vec<String>,
    },
    /// Nothing was written, and this says why.
    Blocked {
        /// The reason.
        reason: Blocked,
    },
}

/// File counts for an applied restore. Conflicts may overlap merged and untouched files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub restored: usize,
    pub merged: usize,
    pub removed: usize,
    pub conflicts: usize,
    pub untouched: usize,
}

impl Restore {
    /// Blocked operations have no receipt, even if a preview listed conflicts.
    pub fn counts(&self) -> std::result::Result<Counts, &Blocked> {
        if let Self::Blocked { reason } = self {
            return Err(reason);
        }
        let mut counts = Counts {
            conflicts: self.conflicts().len(),
            untouched: self.kept().len(),
            ..Counts::default()
        };
        for change in self.changes() {
            match change.how {
                How::Restored => counts.restored += 1,
                How::Merged => counts.merged += 1,
                How::Removed => counts.removed += 1,
                How::Kept => {}
            }
        }
        Ok(counts)
    }

    /// Where the replaced bytes are, if anything was replaced.
    #[must_use]
    pub fn backup(&self) -> Option<&SnapshotId> {
        match self {
            Self::Clean { backup, .. } | Self::Merged { backup, .. } => backup.as_ref(),
            Self::Blocked { .. } => None,
        }
    }

    /// The paths written or removed.
    #[must_use]
    pub fn changes(&self) -> &[Change] {
        match self {
            Self::Clean { changes, .. } | Self::Merged { changes, .. } => changes,
            Self::Blocked { .. } => &[],
        }
    }

    /// The machine-readable conflict list.
    #[must_use]
    pub fn conflicts(&self) -> &[Conflict] {
        match self {
            Self::Merged { conflicts, .. } => conflicts,
            _ => &[],
        }
    }

    /// Whether the working tree was modified.
    #[must_use]
    pub fn applied(&self) -> bool {
        !matches!(self, Self::Blocked { .. })
    }

    /// Paths the plan refused to merge but did not block the whole restore on.
    #[must_use]
    pub fn kept(&self) -> &[String] {
        match self {
            Self::Clean { kept, .. } | Self::Merged { kept, .. } => kept,
            Self::Blocked { .. } => &[],
        }
    }

    /// One line for the transcript and the journal.
    #[must_use]
    pub fn summary(&self) -> String {
        match self.counts() {
            Err(reason) => reason.message(),
            Ok(Counts {
                restored,
                merged,
                removed,
                conflicts,
                untouched,
            }) => {
                format!(
                    "restored {restored} file(s), merged {merged}, removed {removed}, {conflicts} conflict(s), {untouched} untouched"
                )
            }
        }
    }
}

enum Write {
    Checkout,
    Merge(Vec<u8>),
    Remove,
}

struct Step {
    path: String,
    current_size: Option<u64>,
    write: Write,
}

impl From<Step> for Change {
    fn from(step: Step) -> Self {
        let how = match step.write {
            Write::Checkout => How::Restored,
            Write::Merge(_) => How::Merged,
            Write::Remove => How::Removed,
        };
        Self { path: step.path, how }
    }
}

#[derive(Default)]
struct Plan {
    steps: Vec<Step>,
    blocked: Option<Blocked>,
    conflicts: Vec<Conflict>,
    kept: Vec<String>,
}

impl Plan {
    /// Refuse the whole restore: nothing will be written.
    fn blocked(&mut self, reason: Blocked) -> &mut Self {
        self.blocked = Some(reason);
        self
    }

    fn keep(&mut self, path: String, conflict: Option<Conflict>) {
        if let Some(c) = conflict {
            self.conflicts.push(c);
        }
        self.kept.push(path);
    }

    fn replace(&mut self, path: String, current: Option<&Blob>, target: Option<&Blob>) {
        self.steps.push(Step {
            path,
            current_size: current.map(|blob| blob.size),
            write: if target.is_some() {
                Write::Checkout
            } else {
                Write::Remove
            },
        });
    }
}

/// Take turn `turn`'s edits back out of the folder.
///
/// A meaningful merge needs the turn to have been finished with [`Store::finish_turn`]; without that
/// boundary there is no way to tell the agent's edit from a later hand-edit, so the result is
/// [`Blocked::NoTurnEnd`] unless the caller passes [`Policy::Force`].
///
/// # Errors
/// [`Error::NoSnapshot`] when the turn was never checkpointed, plus runner and filesystem failures. A
/// *conflict* is not an error — it is [`Restore::Merged`].
pub fn restore(store: &mut Store, turn: u32, policy: Policy) -> Result<Restore> {
    restore_with(store, turn, policy, None)
}

/// The checkpoint and the exact file versions shown in a rewind dialog. Holds object ids, not
/// file contents. Only conflicting paths from that preview may bypass the three-way merge.
#[derive(Debug)]
pub struct RewindReview {
    turn: u32,
    before: SnapshotId,
    end: SnapshotId,
    ignored: Option<SnapshotId>,
    left_out: BTreeSet<String>,
    current: Tree,
    overwrite: BTreeSet<String>,
}

/// Preview a merge and retain the version checks for [`RewindReview::confirm`].
///
/// # Errors
/// As [`preview`]. A blocked restore cannot be confirmed and is returned as an error.
pub fn review_rewind(store: &Store, turn: u32) -> Result<(Restore, RewindReview)> {
    let entry = store.manifest().entry(turn).ok_or(Error::NoSnapshot { turn })?;
    let end = entry
        .end
        .as_ref()
        .ok_or_else(|| Error::FileRestore(Blocked::NoTurnEnd { turn }.message()))?;
    let mut current = Tree::default();
    let result = preview_with(store, turn, Policy::Merge, Some(&mut current))?;
    if !result.applied() {
        return Err(Error::FileRestore(result.summary()));
    }
    let review = RewindReview {
        turn,
        before: entry.commit.clone(),
        end: end.clone(),
        ignored: entry.ignored.clone(),
        left_out: store.left_out_paths(turn),
        current,
        overwrite: result.conflicts().iter().map(|c| c.path.clone()).collect(),
    };
    Ok((result, review))
}

impl RewindReview {
    /// Apply a reviewed rewind, preserving non-conflicting hand edits even in a mixed restore.
    ///
    /// # Errors
    /// As [`restore`]. Rejects stale checkpoints, changed target files or new conflicts before writing.
    pub fn confirm(&self, store: &mut Store, turn: u32) -> Result<Restore> {
        restore_with(store, turn, Policy::Merge, Some(self))
    }
}

fn restore_with(store: &mut Store, turn: u32, policy: Policy, review: Option<&RewindReview>) -> Result<Restore> {
    let Some(entry) = store.manifest().entry(turn) else {
        return Err(Error::NoSnapshot { turn });
    };
    if review.is_some_and(|r| {
        r.turn != turn
            || r.before != entry.commit
            || entry.end.as_ref() != Some(&r.end)
            || r.ignored != entry.ignored
            || r.left_out != store.left_out_paths(turn)
    }) {
        return Err(Error::FileRestore(
            "The checkpoint changed. Review the files again.".into(),
        ));
    }
    if entry.end.is_none() && policy != Policy::Force {
        return Ok(Restore::Blocked {
            reason: Blocked::NoTurnEnd { turn },
        });
    }
    store.verify()?;
    let before = entry.commit.clone();
    let (now, owned, scoped) = if let Some(end) = &entry.end {
        let owned = owned_paths(store, &entry.commit, end)?;
        if owned.is_empty() {
            return Ok(outcome(Plan::default(), Some(end.clone())));
        }
        let tree = capture_rewind(store, store, &owned)?;
        (tree, owned, true)
    } else {
        // Legacy Force has no end: the current folder itself defines the affected set.
        let backup = store.commit_now("before safe restore")?;
        let owned = owned_paths(store, &before, &backup)?;
        (backup, owned, false)
    };
    let plan = plan(store, turn, owned, &now, policy, review.map(Check::Confirm))?;
    if let Some(reason) = plan.blocked {
        return Ok(Restore::Blocked { reason });
    }
    if review.is_some() && !plan.conflicts.is_empty() {
        return Err(stale_preview());
    }
    let backup = if scoped { store.save_recovery(&now)? } else { now };
    apply(store, &plan, &before, &backup)?;
    Ok(outcome(plan, Some(backup)))
}

/// Restore only the selected paths from `from`, ignoring edits made after the checkpoint.
///
/// Unlike a turn rewind, this always replaces the whole selected files and reports the commit taken
/// before the write, which the caller can keep as a recovery receipt. A directory in the way, a
/// nested repository, or a selected deletion whose current path is not a regular file is refused
/// before any file changes.
///
/// # Errors
/// Snapshot, path, and Git failures. The error message is written for the Changes panel.
pub fn restore_paths(
    store: &mut Store,
    from: &SnapshotId,
    paths: &[String],
    expected: Option<&SnapshotId>,
) -> Result<(SnapshotId, Vec<Change>)> {
    let mut wanted: Vec<String> = paths.iter().map(|path| path.replace('\\', "/")).collect();
    wanted.sort();
    wanted.dedup();
    for path in &wanted {
        if !crate::store::safe_rel(path) || path.ends_with('/') {
            return Err(Error::PathOutside { path: path.clone() });
        }
    }
    store.verify()?;
    let backup = store.commit_now("before file restore")?;
    if wanted.is_empty() {
        return Ok((backup, Vec::new()));
    }
    let backup_tree = store.tree_at(&backup, &wanted)?;
    if let Some(expected) = expected {
        let expected_tree = store.tree_at(expected, &wanted)?;
        let changed = wanted
            .iter()
            .any(|path| !same_blob(expected_tree.get(path), backup_tree.get(path)));
        if changed {
            return Err(Error::FileRestore(
                "The selected files changed. Review the latest changes and try again.".to_owned(),
            ));
        }
    }
    let work = store.work_dir();
    let from_tree = store.tree_at(from, &wanted)?;
    let ignored = store.ignored_at(from)?;
    let mut plan = Plan::default();
    for path in wanted {
        let before = backup_tree.get(&path);
        let after = from_tree.get(&path);
        if before.into_iter().chain(after).any(|blob| !blob.is_file()) {
            return Err(Error::FileRestore(format!(
                "Cannot restore {path}: not a regular file."
            )));
        }
        if let Some(reason) = obstruction(work, &path, before)? {
            if matches!(reason, Blocked::DirectoryInWay { .. }) {
                return Err(Error::FileRestore(format!(
                    "Cannot restore {path}: a folder is in the way."
                )));
            }
            return Err(Error::FileRestore(reason.message()));
        }
        if after.is_none() && ignored.was_left_out(&path) {
            // A selected file need not have come from the filtered Changes listing. Absence from a
            // checkpoint that explicitly ignored it is never evidence that we should delete it.
            plan.keep(path, None);
            continue;
        }
        if same_blob(before, after) {
            continue;
        }
        plan.replace(path, before, after);
    }
    apply(store, &plan, from, &backup)?;
    Ok((backup, plan.steps.into_iter().map(Change::from).collect()))
}

/// What a restore would do, without mutating the work tree or shared checkpoint state.
///
/// The returned [`Restore`] describes the plan, not the tree: no file moves, and nothing is committed
/// either. A temporary index and object store include edits made after the last checkpoint.
///
/// # Errors
/// As [`restore`].
pub fn preview(store: &mut Store, turn: u32, policy: Policy) -> Result<Restore> {
    preview_with(store, turn, policy, None)
}

fn preview_with(store: &Store, turn: u32, policy: Policy, capture: Option<&mut Tree>) -> Result<Restore> {
    let Some(entry) = store.manifest().entry(turn) else {
        return Err(Error::NoSnapshot { turn });
    };
    if entry.end.is_none() && policy != Policy::Force {
        return Ok(Restore::Blocked {
            reason: Blocked::NoTurnEnd { turn },
        });
    }
    store.verify()?;
    let owned = entry
        .end
        .as_ref()
        .map(|end| owned_paths(store, &entry.commit, end))
        .transpose()?;
    if owned.as_ref().is_some_and(Vec::is_empty) {
        return Ok(outcome(Plan::default(), None));
    }
    let plan = store.with_preview_store(entry, |view| {
        let (tree, owned) = if let Some(paths) = owned {
            (capture_rewind(store, view, &paths)?, paths)
        } else {
            let tree = view.full_preview_tree(store)?;
            let paths = owned_paths(view, &entry.commit, &tree)?;
            (tree, paths)
        };
        plan(view, turn, owned, &tree, policy, capture.map(Check::Capture))
    })?;
    Ok(match plan.blocked {
        Some(reason) => Restore::Blocked { reason },
        None => outcome(plan, None),
    })
}

fn outcome(plan: Plan, backup: Option<SnapshotId>) -> Restore {
    let kept = plan.kept;
    let changes: Vec<_> = plan.steps.into_iter().map(Change::from).collect();
    if !plan.conflicts.is_empty() || changes.iter().any(|c| c.how == How::Merged) {
        Restore::Merged {
            changes,
            conflicts: plan.conflicts,
            backup,
            kept,
        }
    } else {
        Restore::Clean { changes, backup, kept }
    }
}

enum Check<'a> {
    Capture(&'a mut Tree),
    Confirm(&'a RewindReview),
}

fn stale_preview() -> Error {
    Error::FileRestore("Files changed since the rewind preview. Review the files again.".into())
}

/// Decide everything, write nothing. A refusal to proceed short-circuits here so [`apply`] cannot half-run.
fn plan(
    store: &Store,
    turn: u32,
    owned: Vec<String>,
    now: &SnapshotId,
    policy: Policy,
    check: Option<Check<'_>>,
) -> Result<Plan> {
    let mut plan = Plan::default();
    let entry = store.manifest().entry(turn).ok_or(Error::NoSnapshot { turn })?;
    let before = &entry.commit;
    let end_id = entry.end.as_ref().unwrap_or(now);
    if owned.is_empty() {
        return Ok(plan);
    }
    let before_tree = store.tree_at(before, &owned)?;
    let end_tree = store.tree_at(end_id, &owned)?;
    let current = (now != end_id).then(|| store.tree_at(now, &owned)).transpose()?;
    let now_tree = current.as_ref().unwrap_or(&end_tree);
    // tree_at restricts the comparison to this turn. Unrelated edits must not invalidate the dialog.
    let overwrite = match check {
        Some(Check::Confirm(review)) if review.current.files != now_tree.files => return Err(stale_preview()),
        Some(Check::Confirm(review)) => Some(&review.overwrite),
        _ => None,
    };
    let left_out = store.left_out_paths(turn);
    let ignored = store.read_ignored(entry.ignored.as_ref())?;
    let work = store.work_dir();

    for path in owned {
        if !before_tree.contains(&path) && ignored.was_left_out(&path) {
            // Present on disk before the turn but ignored then; the turn un-ignored it (an edited
            // `.gitignore`, a branch switch). It is not the turn's creation, so leave it alone under
            // every policy and name it in `Restore::kept`. Before any guard or write, because we
            // touch nothing here.
            plan.keep(path, None);
            continue;
        }
        let b = before_tree.get(&path);
        let e = end_tree.get(&path);
        let n = now_tree.get(&path);
        if let Some(reason) = obstruction(work, &path, n)? {
            plan.blocked(reason);
            return Ok(plan);
        }
        if same_blob(b, n) {
            // A previous restore, or the user, already put this file back. In particular an
            // already-removed addition is not an AddedThenEdited conflict.
            continue;
        }
        if same_blob(n, e) || policy == Policy::Force || overwrite.is_some_and(|paths| paths.contains(&path)) {
            plan.replace(path, n, b);
            continue;
        }
        match policy {
            Policy::Safe | Policy::Force => {
                plan.blocked(Blocked::LocalEdits { paths: vec![path] });
                return Ok(plan);
            }
            Policy::Merge => {
                if b.is_none() {
                    // The turn added it and it has been edited: no `before` to merge towards.
                    plan.keep(
                        path.clone(),
                        Some(Conflict {
                            path,
                            kind: ConflictKind::AddedThenEdited,
                            hunks: 0,
                        }),
                    );
                    continue;
                }
                if e.is_none() {
                    plan.keep(
                        path.clone(),
                        Some(Conflict {
                            path,
                            kind: ConflictKind::DeletedThenEdited,
                            hunks: 0,
                        }),
                    );
                    continue;
                }
                if left_out.contains(&path) {
                    // We refused to snapshot this path, so our silence is not evidence about it.
                    plan.keep(path, None);
                    continue;
                }
                let bytes = match three_way(store, n, e, b)? {
                    Merge::Ok(bytes) => bytes,
                    Merge::Conflicted(bytes, hunks) => {
                        plan.conflicts.push(Conflict {
                            path: path.clone(),
                            kind: ConflictKind::Markers,
                            hunks,
                        });
                        bytes
                    }
                    Merge::NotText => {
                        plan.keep(
                            path.clone(),
                            Some(Conflict {
                                path,
                                kind: ConflictKind::NotText,
                                hunks: 0,
                            }),
                        );
                        continue;
                    }
                };
                plan.steps.push(Step {
                    path,
                    current_size: n.map(|blob| blob.size),
                    write: Write::Merge(bytes),
                });
            }
        }
    }
    if let Some(Check::Capture(tree)) = check {
        *tree = current.unwrap_or(end_tree);
    }
    Ok(plan)
}

/// The paths a turn changed — and nothing else (`snapshots.py:326-327`).
fn owned_paths(store: &Store, from: &SnapshotId, to: &SnapshotId) -> Result<Vec<String>> {
    if from == to {
        return Ok(Vec::new());
    }
    let out = store
        .cmd(["diff", "--name-only", "--no-renames", "-z", from.as_str(), to.as_str()])
        .run()?;
    out.require_complete(store.repo_dir())?;
    let paths = crate::git::split_z(&out.stdout);
    if let Some(path) = paths.iter().find(|path| !crate::store::safe_rel(path)) {
        return Err(Error::PathOutside { path: path.clone() });
    }
    Ok(paths)
}

/// Only stage regular files reachable without crossing a link or nested repository. Missing
/// and excluded paths stay absent in the temporary tree. The planner checks them again
/// against that tree, so an unbacked file in the way still blocks even an overwrite.
fn capture_rewind(store: &Store, destination: &Store, paths: &[String]) -> Result<SnapshotId> {
    let mut files = Vec::new();
    for path in paths {
        let TargetState::File(size) = target_state(store.work_dir(), path)? else {
            continue;
        };
        // The size limit applies to new files only, as in a full checkpoint.
        if size > MAX_FILE_BYTES
            && !store
                .cmd(["ls-files", "--cached", "--error-unmatch", "--"])
                .arg(format!(":(literal){path}"))
                .allow([1])
                .run()?
                .success()
        {
            continue;
        }
        files.push(path.as_str());
    }
    destination.rewind_tree(store, &files)
}

/// The three-way merge outcome for one path.
enum Merge {
    /// Clean merge, bytes ready to write.
    Ok(Vec<u8>),
    /// Bytes with markers, and how many conflict blocks they hold.
    Conflicted(Vec<u8>, usize),
    /// A side that cannot be merged line-wise: absent, binary, a link, a gitlink, or over the cap.
    NotText,
}

/// `current` with the turn's change reversed: ours = the folder now, base = the turn's end, theirs = the
/// turn's start (`snapshots.py:340`, `:377-391`).
fn three_way(store: &Store, ours: Option<&Blob>, base: Option<&Blob>, theirs: Option<&Blob>) -> Result<Merge> {
    // Upstream's `_text` (`snapshots.py:371-375`): mergeable only when it is a regular file with no NUL in
    // it. The size test happens before the read, because `ls-tree -l` already gave us the number.
    let sides = [ours, base, theirs];
    if sides
        .iter()
        .any(|s| !s.is_some_and(|b| b.is_file() && b.size <= MAX_FILE_BYTES))
    {
        return Ok(Merge::NotText);
    }
    let mut texts: [Vec<u8>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for (slot, side) in texts.iter_mut().zip(sides.iter().flatten()) {
        match store.blob(&side.oid)? {
            Some(bytes) if !bytes.contains(&0) => *slot = bytes,
            _ => return Ok(Merge::NotText),
        }
    }
    let [ours_t, base_t, theirs_t] = texts;
    merge_file(store, &ours_t, &base_t, &theirs_t)
}

/// One `git merge-file --diff3 -p`, with the three sides in files under **our** repository.
fn merge_file(store: &Store, ours: &[u8], base: &[u8], theirs: &[u8]) -> Result<Merge> {
    let dir = crate::git::Scratch::new(store.repo_dir(), "merge")?;
    let paths = [dir.0.join("ours"), dir.0.join("base"), dir.0.join("theirs")];
    for (path, data) in paths.iter().zip([ours, base, theirs]) {
        std::fs::write(path, data).map_err(|e| Error::io("write merge input", &e))?;
    }
    // `-L` labels instead of the temp paths, so a marker block names the roles: a person resolving it in
    // an editor is reading `current` / `after turn` / `before turn`, not a capture filename.
    let out = store
        .cmd([
            "merge-file",
            "--diff3",
            "-p",
            "-L",
            "current",
            "-L",
            "after turn",
            "-L",
            "before turn",
        ])
        .args(&paths)
        // Git caps the conflict count at 127. Exit 128/129/255 is a failure, not a successful
        // merge with an empty stdout that we should write over the user's file.
        .allow(1..=127)
        .run()?;
    out.require_complete(store.repo_dir())?;
    if out.success() {
        Ok(Merge::Ok(out.stdout))
    } else {
        // Marker-like text in the file is not evidence of a conflict: use Git's result. Only at
        // the saturation point do we need to count the generated markers ourselves.
        let count = out.code.unwrap_or_default() as usize;
        let hunks = if count < 127 {
            count
        } else {
            out.stdout
                .split(|&b| b == b'\n')
                .filter(|line| line.starts_with(b"<<<<<<< current"))
                .count()
                .max(count)
        };
        Ok(Merge::Conflicted(out.stdout, hunks))
    }
}

/// Check only targets we intend to change. A lock on a kept file must not block other paths.
/// Opening a Windows file for DELETE tests both the effective delete permission (including a
/// parent's delete-child grant) and other handles' sharing modes, without changing the file.
fn check_target(path: &Path, current_size: Option<u64>) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};

    let Some(size) = current_size else {
        return match path.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
            Ok(_) => Err(Error::new(ErrorKind::AlreadyExists, "a file appeared after the backup")),
        };
    };
    #[cfg(windows)]
    let meta = {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const DELETE: u32 = 0x0001_0000;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let meta = std::fs::OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?
            .metadata()?;
        if meta.permissions().readonly() || meta.file_attributes() & 0x400 != 0 {
            return Err(Error::new(ErrorKind::PermissionDenied, "read-only file or link"));
        }
        meta
    };
    #[cfg(not(windows))]
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || size != meta.len() {
        return Err(Error::other("file changed after the backup"));
    }
    Ok(())
}

/// A checkout or merged write needs a new directory entry. For a missing tree, only the first
/// directory creation can be checked without creating anything. Probe each destination parent once.
#[cfg(windows)]
fn check_parent(path: &Path, checked: &mut std::collections::HashSet<PathBuf>) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_ADD_FILE: u32 = 2;
    const FILE_ADD_SUBDIRECTORY: u32 = 4;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let parent = path.parent().ok_or_else(|| std::io::Error::other("missing parent"))?;
    if checked.contains(parent) {
        return Ok(());
    }
    let mut access = FILE_ADD_FILE;
    for dir in parent.ancestors() {
        match std::fs::OpenOptions::new()
            .access_mode(access)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
        {
            Ok(_) => {
                checked.insert(parent.to_owned());
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => access = FILE_ADD_SUBDIRECTORY,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("missing work folder"))
}

fn preflight(store: &Store, plan: &Plan) -> std::result::Result<(), String> {
    #[cfg(windows)]
    let mut checked = std::collections::HashSet::new();
    for step in &plan.steps {
        let path = store.work_dir().join(&step.path);
        let refused = |error| format!("Cannot restore {}: {error}", step.path);
        check_target(&path, step.current_size).map_err(refused)?;
        #[cfg(windows)]
        if !matches!(step.write, Write::Remove) {
            check_parent(&path, &mut checked).map_err(refused)?;
        }
    }
    Ok(())
}

fn apply(store: &Store, plan: &Plan, source: &SnapshotId, backup: &SnapshotId) -> Result<()> {
    preflight(store, plan).map_err(|error| Error::FileRestore(format!("{error}. No files were changed.")))?;
    let mut attempted = Vec::with_capacity(plan.steps.len());
    write_plan(store, plan, source, &mut attempted).map_err(|error| {
        let status = match rollback(store, &attempted, source, backup) {
            Ok(()) => "Rolled back file changes.".to_owned(),
            Err(e) => format!("Rollback incomplete; some files may have changed: {e}"),
        };
        Error::FileRestore(format!(
            "Restore interrupted: {error}. {status} Recovery snapshot: {backup}."
        ))
    })
}

fn write_plan<'a>(store: &Store, plan: &'a Plan, source: &SnapshotId, attempted: &mut Vec<&'a Step>) -> Result<()> {
    for step in &plan.steps {
        match &step.write {
            Write::Remove => remove_file(store.work_dir(), &step.path)?,
            Write::Merge(bytes) => write_file(store.work_dir(), &step.path, bytes)?,
            Write::Checkout => continue,
        }
        attempted.push(step);
    }
    let mut done = attempted.len();
    attempted.extend(plan.steps.iter().filter(|s| matches!(s.write, Write::Checkout)));
    while done < attempted.len() {
        // A failed checkout can have written any subset of this batch, but no later batch.
        let len = crate::store::path_batch_len(attempted[done..].iter().map(|s| s.path.as_str()));
        let result = store
            .cmd(["checkout", source.as_str(), "--"])
            .args(
                attempted[done..done + len]
                    .iter()
                    .map(|s| format!(":(literal){}", s.path)),
            )
            .run();
        done += len;
        if let Err(error) = result {
            attempted.truncate(done);
            return Err(error);
        }
    }
    Ok(())
}

/// Only reverse our own writes. In particular, don't overwrite a concurrent edit, or
/// interpret a newly ignored file, junction or oversized replacement as an absence.
fn rollback(store: &Store, attempted: &[&Step], source: &SnapshotId, backup: &SnapshotId) -> Result<()> {
    if attempted.is_empty() {
        return Ok(());
    }
    let paths: Vec<_> = attempted.iter().map(|s| s.path.clone()).collect();
    let old = store.tree_at(backup, &paths)?;
    let now = store.tree_at(&capture_rewind(store, store, &paths)?, &paths)?;
    let expected = if attempted.iter().any(|s| matches!(s.write, Write::Checkout)) {
        // A missing checkout source must not stop us from reversing earlier removals.
        store.tree_at(source, &paths).ok()
    } else {
        None
    };
    let mut undo = Plan::default();
    let mut unknown = None;
    for (step, path) in attempted.iter().zip(paths) {
        let before = old.get(&path);
        let current = now.get(&path);
        if obstruction(store.work_dir(), &path, current)?.is_some() {
            unknown.get_or_insert(path);
            continue;
        }
        if same_blob(before, current) {
            continue;
        }
        let ours = match &step.write {
            Write::Remove => current.is_none(),
            Write::Checkout => {
                current.is_none()
                    || expected
                        .as_ref()
                        .is_some_and(|tree| same_blob(tree.get(&path), current))
            }
            Write::Merge(bytes) => {
                current.is_some_and(|file| file.size == bytes.len() as u64)
                    && std::fs::read(store.work_dir().join(&path)).is_ok_and(|data| data == *bytes)
            }
        };
        if ours {
            undo.replace(path, current, before);
        } else {
            unknown.get_or_insert(path);
        }
    }
    preflight(store, &undo).map_err(Error::FileRestore)?;
    write_plan(store, &undo, backup, &mut Vec::new())?;
    if let Some(path) = unknown {
        return Err(Error::FileRestore(format!("Unexpected file state: {path}")));
    }
    Ok(())
}

/// Remove one file, never a tree. Already-gone is success.
fn remove_file(work: &Path, path: &str) -> Result<()> {
    let full = work.join(path);
    match std::fs::remove_file(&full) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(format!("remove {}", full.display()), &e)),
    }
}

/// Write merged bytes, temp + fsync + rename in the target's own directory.
fn write_file(work: &Path, path: &str, bytes: &[u8]) -> Result<()> {
    let full = work.join(path);
    barehand_core::paths::atomic_write_with(&full, |file| file.write_all(bytes))
        .map_err(|e| Error::io(format!("replace {}", full.display()), &e))
}

/// The directories a write to `path` would land in, deepest first, **never including the work folder
/// itself** — which is what upstream's `_check_restore` does when it breaks out of the parent walk at
/// `self.workdir` (`snapshots.py:542-545`).
///
/// Omitting the root is not an optimisation: the folder being snapshotted is normally a git repository,
/// and its `.git` is the user's own store that we only borrow objects from. If it counted, every restore
/// in every real project would be blocked. What counts is a repository *nested one level down*, whose
/// files the checkpoint does not hold.
fn nested_repo_on(work: &Path, path: &str) -> Option<String> {
    let unified = path.replace('\\', "/");
    let mut dirs: Vec<&str> = Vec::new();
    let mut rest = unified.as_str();
    while let Some(i) = rest.rfind('/') {
        rest = rest.get(..i).unwrap_or("");
        if rest.is_empty() {
            break; // the work root
        }
        dirs.push(rest);
    }
    // The target itself, which may have become a directory holding a repository since the snapshot.
    if !unified.is_empty() {
        dirs.push(unified.as_str());
    }
    dirs.into_iter()
        .find(|d| work.join(d).join(".git").symlink_metadata().is_ok())
        .map(str::to_string)
}

/// Two tree entries are the same file when both are absent, or both have one id and one mode.
fn same_blob(a: Option<&Blob>, b: Option<&Blob>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.oid == y.oid && x.mode == y.mode,
        _ => false,
    }
}

/// Check the recovery tree against the actual path, from the work root outwards. Checking the
/// final component alone cannot detect a link, junction or regular file in place of a parent.
/// Use this for removals as well as writes, even under Force: an ignored replacement has no backup.
fn obstruction(work: &Path, path: &str, backed: Option<&Blob>) -> Result<Option<Blocked>> {
    Ok(match target_state(work, path)? {
        TargetState::Blocked(reason) => Some(reason),
        TargetState::Missing if backed.is_none() => None,
        TargetState::File(size) if backed.is_some_and(|b| b.is_file() && b.size == size) => None,
        _ => Some(Blocked::UnbackedFileInWay { path: path.to_owned() }),
    })
}

enum TargetState {
    Missing,
    File(u64),
    Blocked(Blocked),
}

fn target_state(work: &Path, path: &str) -> Result<TargetState> {
    let unbacked = || TargetState::Blocked(Blocked::UnbackedFileInWay { path: path.to_owned() });
    let mut state = TargetState::Missing;
    let mut full = work.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        full.push(part);
        let meta = match full.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(Error::io(format!("inspect {path}"), &e)),
        };
        #[cfg(windows)]
        let linked = std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0;
        #[cfg(not(windows))]
        let linked = meta.is_symlink();
        if linked || (parts.peek().is_some() && !meta.is_dir()) {
            return Ok(unbacked());
        }
        if parts.peek().is_none() {
            if meta.is_dir() {
                return Ok(TargetState::Blocked(if full.join(".git").symlink_metadata().is_ok() {
                    Blocked::NestedRepo { path: path.to_owned() }
                } else {
                    Blocked::DirectoryInWay { path: path.to_owned() }
                }));
            }
            if !meta.is_file() {
                return Ok(unbacked());
            }
            state = TargetState::File(meta.len());
        }
    }
    Ok(nested_repo_on(work, path).map_or(state, |path| TargetState::Blocked(Blocked::NestedRepo { path })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn refused_merged_file_replace_keeps_the_users_original_bytes() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = std::env::temp_dir().join(format!(
            "bh-snap-merge-replace-{}-{}",
            std::process::id(),
            crate::git::next_seq()
        ));
        let path = dir.join("file.txt");
        write_file(&dir, "file.txt", b"original later edit\r\n").unwrap();
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&path)
            .unwrap();
        assert!(write_file(&dir, "file.txt", b"merged bytes\r\n").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original later edit\r\n");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        drop(reader);
        write_file(&dir, "file.txt", b"merged bytes\r\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"merged bytes\r\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_walk_never_probes_the_work_folder_itself() {
        // A plain temp folder: no nested repository anywhere, so a restore is not blocked. This is the
        // regression guard for the bug where the root's own `.git` counted, which would have blocked every
        // restore in every real project.
        let dir = std::env::temp_dir().join(format!("bh-snap-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/app")).expect("mkdir");
        assert_eq!(nested_repo_on(&dir, "src/main.rs"), None);
        assert_eq!(nested_repo_on(&dir, "src/app/main.rs"), None);
        assert_eq!(nested_repo_on(&dir, "a.txt"), None);
        // A repository nested one level down *is* found, and the deepest one is reported.
        std::fs::create_dir_all(dir.join("vendor/deep/.git")).expect("mkdir .git");
        assert_eq!(
            nested_repo_on(&dir, "vendor/deep/pkg/mod.rs").as_deref(),
            Some("vendor/deep")
        );
        assert_eq!(nested_repo_on(&dir, "vendor/other.rs"), None);
        // The target itself turned into a directory holding a repository.
        std::fs::create_dir_all(dir.join("turned/.git")).expect("mkdir .git");
        assert_eq!(nested_repo_on(&dir, "turned").as_deref(), Some("turned"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_blob_treats_two_absences_as_equal() {
        assert!(same_blob(None, None));
        assert!(!same_blob(None, Some(&blob('a'))));
        assert!(same_blob(Some(&blob('a')), Some(&blob('a'))));
        assert!(!same_blob(Some(&blob('a')), Some(&blob('b'))));
    }

    fn blob(c: char) -> Blob {
        Blob {
            mode: "100644".to_string(),
            oid: SnapshotId::parse(&c.to_string().repeat(40)).expect("hex"),
            size: 1,
        }
    }

    #[test]
    fn blocked_messages_all_say_nothing_was_restored() {
        for reason in [
            Blocked::LocalEdits {
                paths: vec!["a.txt".into(), "b.txt".into()],
            },
            Blocked::NestedRepo {
                path: "vendor/x".into(),
            },
            Blocked::DirectoryInWay { path: "src".into() },
            Blocked::UnbackedFileInWay { path: "foo".into() },
            Blocked::NoTurnEnd { turn: 7 },
        ] {
            let text = reason.message();
            assert!(
                text.contains("Nothing was restored") || text.contains("nothing was restored"),
                "{text}"
            );
        }
    }

    #[test]
    fn local_edits_message_caps_the_list() {
        let paths: Vec<String> = (0..9).map(|i| format!("f{i}.txt")).collect();
        let text = Blocked::LocalEdits { paths }.message();
        assert!(text.contains("f0.txt, f1.txt"), "{text}");
        assert!(text.contains("and 4 more"), "{text}");
    }

    #[test]
    fn policy_names_are_stable() {
        assert_eq!(Policy::default(), Policy::Merge);
        assert_eq!(Policy::Safe.as_str(), "safe");
        assert_eq!(Policy::Merge.as_str(), "merge");
        assert_eq!(Policy::Force.as_str(), "force");
    }

    #[test]
    fn conflict_kinds_explain_themselves() {
        for k in [
            ConflictKind::Markers,
            ConflictKind::NotText,
            ConflictKind::AddedThenEdited,
            ConflictKind::DeletedThenEdited,
        ] {
            assert!(!k.message().is_empty());
        }
    }

    fn paths_to_restore(store: &mut Store, from: &SnapshotId, paths: &[&str]) -> Result<(SnapshotId, Vec<Change>)> {
        let wanted: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
        restore_paths(store, from, &wanted, None)
    }

    #[test]
    fn selected_restore_replaces_whole_files_and_records_recovery() {
        let root = std::env::temp_dir().join(format!(
            "bh-snap-file-restore-{}-{}",
            std::process::id(),
            crate::git::next_seq()
        ));
        let work = root.join("work");
        let session = root.join("session");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("a.txt"), b"original\n").unwrap();
        std::fs::write(work.join("b.txt"), b"keep\n").unwrap();
        let git = crate::git::Git::discover().expect("system git");
        let mut store = Store::with_layout(crate::Layout::for_session(&session, &work), &work, git);
        store.prepare().unwrap();
        let before = store.commit_workdir(0, "edit files").unwrap().id;
        std::fs::write(work.join("a.txt"), b"agent\n").unwrap();
        std::fs::write(work.join("added.txt"), b"agent added\n").unwrap();
        store.finish_turn(0).unwrap();
        std::fs::write(work.join("a.txt"), b"manual\n").unwrap();

        let (recovery, changes) = paths_to_restore(&mut store, &before, &["a.txt"]).unwrap();
        assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "original\n");
        assert_eq!(std::fs::read_to_string(work.join("b.txt")).unwrap(), "keep\n");
        assert_eq!(
            std::fs::read_to_string(work.join("added.txt")).unwrap(),
            "agent added\n"
        );
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].how, How::Restored);

        let (_, changed) = restore_paths(&mut store, &recovery, &["a.txt".into()], None).unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "manual\n");

        let (_, removed) = paths_to_restore(&mut store, &before, &["added.txt"]).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].how, How::Removed);
        assert!(!work.join("added.txt").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn selected_restore_refuses_a_directory_and_a_stale_snapshot() {
        let root = std::env::temp_dir().join(format!(
            "bh-snap-file-refuse-{}-{}",
            std::process::id(),
            crate::git::next_seq()
        ));
        let work = root.join("work");
        let session = root.join("session");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("notes"), b"original").unwrap();
        std::fs::write(work.join("a.txt"), b"keep").unwrap();
        let git = crate::git::Git::discover().expect("system git");
        let mut store = Store::with_layout(crate::Layout::for_session(&session, &work), &work, git);
        store.prepare().unwrap();
        let before = store.commit_workdir(0, "edit").unwrap().id;
        std::fs::remove_file(work.join("notes")).unwrap();
        std::fs::write(work.join("a.txt"), b"agent").unwrap();
        store.finish_turn(0).unwrap();
        std::fs::create_dir_all(work.join("notes")).unwrap();
        std::fs::write(work.join("notes/mine.txt"), b"mine").unwrap();
        let error = paths_to_restore(&mut store, &before, &["a.txt", "notes"]).unwrap_err();
        assert!(error.to_string().contains("notes"), "{error}");
        assert_eq!(std::fs::read(work.join("a.txt")).unwrap(), b"agent");
        assert_eq!(std::fs::read(work.join("notes/mine.txt")).unwrap(), b"mine");

        let shown = store.commit_now("shown").unwrap();
        std::fs::write(work.join("a.txt"), b"newer").unwrap();
        let error = restore_paths(&mut store, &before, &["a.txt".into()], Some(&shown)).unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
        assert_eq!(std::fs::read(work.join("a.txt")).unwrap(), b"newer");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn selected_restore_never_replaces_a_new_directory() {
        let root = std::env::temp_dir().join(format!(
            "bh-snap-file-dir-{}-{}",
            std::process::id(),
            crate::git::next_seq()
        ));
        let work = root.join("work");
        let session = root.join("session");
        std::fs::create_dir_all(&work).unwrap();
        let git = crate::git::Git::discover().expect("system git");
        let mut store = Store::with_layout(crate::Layout::for_session(&session, &work), &work, git);
        store.prepare().unwrap();
        let before = store.commit_workdir(0, "add notes").unwrap().id;
        std::fs::write(work.join("notes"), b"new").unwrap();
        store.finish_turn(0).unwrap();
        let (recovery, _) = paths_to_restore(&mut store, &before, &["notes"]).unwrap();
        assert!(!work.join("notes").exists());
        std::fs::create_dir_all(work.join("notes")).unwrap();
        std::fs::write(work.join("notes/mine.txt"), b"keep").unwrap();
        let error = restore_paths(&mut store, &recovery, &["notes".into()], None).unwrap_err();
        assert!(error.to_string().contains("folder"), "{error}");
        assert_eq!(std::fs::read(work.join("notes/mine.txt")).unwrap(), b"keep");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A folder with one tracked file `foo` that turn 0 deletes and finishes: restoring turn 0 puts `foo`
    /// back from its `before` checkpoint.
    fn deleted_in_turn(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, Store) {
        let root = std::env::temp_dir().join(format!(
            "bh-snap-{tag}-{}-{}",
            std::process::id(),
            crate::git::next_seq()
        ));
        let work = root.join("work");
        let session = root.join("session");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("foo"), b"original\n").unwrap();
        let git = crate::git::Git::discover().expect("system git");
        let mut store = Store::with_layout(crate::Layout::for_session(&session, &work), &work, git);
        store.prepare().unwrap();
        store.commit_workdir(0, "edit foo").unwrap();
        std::fs::remove_file(work.join("foo")).unwrap();
        store.finish_turn(0).unwrap();
        assert!(!work.join("foo").exists());
        (root, work, store)
    }

    #[test]
    fn blocked_message_names_the_path_for_an_unbacked_file() {
        let text = Blocked::UnbackedFileInWay { path: "foo".into() }.message();
        assert!(text.contains("foo"), "{text}");
        assert!(text.contains("excluded from snapshots"), "{text}");
        assert!(text.contains("Nothing was restored"), "{text}");
    }

    #[test]
    fn a_newly_ignored_file_at_the_deleted_path_blocks_every_policy_and_survives() {
        for policy in [Policy::Merge, Policy::Force] {
            let (root, work, mut store) = deleted_in_turn("ignored");
            // The user adds an ignore rule and then drops their own file at the old path: `git add -A`
            // leaves it out, so neither the `now` tree nor the backup commit holds it.
            std::fs::write(work.join(".gitignore"), b"foo\n").unwrap();
            std::fs::write(work.join("foo"), b"mine\n").unwrap();

            let outcome = restore(&mut store, 0, policy).unwrap();
            let Restore::Blocked { reason } = outcome else {
                panic!("{policy:?}: the ignored file was not protected: {outcome:?}");
            };
            assert!(
                matches!(&reason, Blocked::UnbackedFileInWay { path } if path == "foo"),
                "{policy:?}: {reason:?}"
            );
            assert!(
                reason.message().contains("Nothing was restored"),
                "{policy:?}: {}",
                reason.message()
            );
            assert_eq!(std::fs::read(work.join("foo")).unwrap(), b"mine\n", "{policy:?}");
            assert_eq!(std::fs::read(work.join(".gitignore")).unwrap(), b"foo\n", "{policy:?}");

            // Once the user moves their file aside (to a name nothing ignores), the restore goes ahead
            // and the file itself is left alone.
            std::fs::rename(work.join("foo"), work.join("aside.txt")).unwrap();
            let outcome = restore(&mut store, 0, policy).unwrap();
            assert!(!matches!(outcome, Restore::Blocked { .. }), "{policy:?}: {outcome:?}");
            assert_eq!(std::fs::read(work.join("foo")).unwrap(), b"original\n", "{policy:?}");
            assert_eq!(std::fs::read(work.join("aside.txt")).unwrap(), b"mine\n", "{policy:?}");
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn an_over_cap_file_at_the_deleted_path_blocks_even_force() {
        let (root, work, mut store) = deleted_in_turn("over-cap");
        // Sparse, so writing a 1 MiB + 1 file costs no disk: `set_len` gives the length git measures.
        let big = std::fs::File::create(work.join("foo")).unwrap();
        big.set_len(MAX_FILE_BYTES + 1).unwrap();

        let outcome = restore(&mut store, 0, Policy::Force).unwrap();
        let Restore::Blocked { reason } = outcome else {
            panic!("the over-cap file was not protected: {outcome:?}");
        };
        assert!(
            matches!(&reason, Blocked::UnbackedFileInWay { path } if path == "foo"),
            "{reason:?}"
        );
        assert!(
            reason.message().contains("Nothing was restored"),
            "{}",
            reason.message()
        );
        assert_eq!(std::fs::metadata(work.join("foo")).unwrap().len(), MAX_FILE_BYTES + 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_plain_untracked_file_at_the_deleted_path_is_still_kept_under_merge() {
        // The ordinary case the guard must not change: not ignored, not over the cap, so the backup
        // commit holds it and Merge leaves the user's recreation alone as `DeletedThenEdited`.
        let (root, work, mut store) = deleted_in_turn("deleted-then-edited");
        std::fs::write(work.join("foo"), b"mine\n").unwrap();

        let outcome = restore(&mut store, 0, Policy::Merge).unwrap();
        assert!(outcome.applied(), "{outcome:?}");
        assert_eq!(std::fs::read(work.join("foo")).unwrap(), b"mine\n");
        assert!(
            outcome
                .conflicts()
                .iter()
                .any(|c| { c.path == "foo" && c.kind == ConflictKind::DeletedThenEdited }),
            "{outcome:?}"
        );
        assert!(outcome.kept().iter().any(|p| p == "foo"), "{outcome:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_at_the_deleted_path_blocks_every_policy() {
        let (root, work, mut store) = deleted_in_turn("junction");
        let target = root.join("elsewhere");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("precious.txt"), b"precious\n").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(work.join("foo"))
            .arg(&target)
            .output();
        let Ok(out) = made else { return };
        if !out.status.success() {
            // No junction rights on this host: nothing to test.
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        // `is_dir()` follows a junction, so the earlier `DirectoryInWay` guard may be the one that
        // answers; either block is a refusal, and nothing pointed at is touched either way.
        for policy in [Policy::Merge, Policy::Force, Policy::Safe] {
            let outcome = restore(&mut store, 0, policy).unwrap();
            assert!(matches!(outcome, Restore::Blocked { .. }), "{policy:?}: {outcome:?}");
            assert_eq!(
                std::fs::read(target.join("precious.txt")).unwrap(),
                b"precious\n",
                "{policy:?}"
            );
        }
        assert_eq!(std::fs::read(target.join("precious.txt")).unwrap(), b"precious\n");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn selected_restore_replaces_tracked_bytes_that_git_still_adds_despite_an_ignore_rule() {
        // Measured on this box: an ignore rule (`info/exclude`) does NOT stop `git add -A` from
        // staging new bytes of a *tracked* path with an unmerged worktree change. So the recovery
        // commit the selected restore takes still holds the user's latest bytes, and restoring over
        // them is recoverable (the recovery id is returned). The guard only refuses what the
        // recovery commit does not hold — see `restore_paths` and `unbacked_file_in_way`.
        let (root, work, mut store) = deleted_in_turn("file-tracked");
        let before = store.manifest().entry(0).unwrap().commit.clone();
        let (_, changes) = restore_paths(&mut store, &before, &["foo".into()], None).unwrap();
        assert_eq!(changes.len(), 1);
        std::fs::write(work.join(".gitignore"), b"foo\n").unwrap();
        std::fs::write(work.join("foo"), b"mine, now ignored\n").unwrap();
        let (recovery, restored) = restore_paths(&mut store, &before, &["foo".into()], None).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(std::fs::read(work.join("foo")).unwrap(), b"original\n");
        // The recovery commit is where the user's previous bytes live.
        let tree = store.tree(&recovery).unwrap();
        let blob = tree
            .files
            .get("foo")
            .expect("the recovery commit holds the user's bytes");
        assert_eq!(store.blob(&blob.oid).unwrap().unwrap(), b"mine, now ignored\n");
        // Restoring back from that recovery commit is a plain file restore of its bytes.
        restore_paths(&mut store, &recovery, &["foo".into()], None).unwrap();
        assert_eq!(std::fs::read(work.join("foo")).unwrap(), b"mine, now ignored\n");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A scratch folder with a session `Store` prepared, for the ignored-at-`before` regressions.
    struct IgnoredFixture {
        root: PathBuf,
        work: PathBuf,
        layout: crate::Layout,
        store: Store,
    }

    impl IgnoredFixture {
        fn new(tag: &str, gitignore: &str, ignored_files: &[&str]) -> Self {
            let root = std::env::temp_dir().join(format!(
                "bh-snap-{tag}-{}-{}",
                std::process::id(),
                crate::git::next_seq()
            ));
            let work = root.join("work");
            let session = root.join("session");
            std::fs::create_dir_all(&work).unwrap();
            std::fs::write(work.join("tracked.txt"), b"base\n").unwrap();
            std::fs::write(work.join(".gitignore"), gitignore).unwrap();
            for rel in ignored_files {
                let full = work.join(rel);
                std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                std::fs::write(full, b"pre-existing\n").unwrap();
            }
            let git = crate::git::Git::discover().expect("system git");
            let layout = crate::Layout::for_session(&session, &work);
            let mut store = Store::with_layout(layout.clone(), &work, git);
            store.prepare().unwrap();
            Self {
                root,
                work,
                layout,
                store,
            }
        }

        /// A fresh `Store` over the same repository and `snapshots.json`, proving persistence.
        fn reopened(&self) -> Store {
            let mut store = Store::with_layout(
                self.layout.clone(),
                &self.work,
                crate::git::Git::discover().expect("system git"),
            );
            store.prepare().unwrap();
            store
        }
    }

    impl Drop for IgnoredFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_live_diff_includes_untracked_and_staged_only_changes() {
        let mut fx = IgnoredFixture::new("live-diff", "", &[]);
        let before = fx.store.commit_workdir(1, "before").unwrap().id;
        std::fs::write(fx.work.join("new.txt"), b"created\n").unwrap();
        let diff = crate::patch::diff_against_workdir(&mut fx.store, &before).unwrap();
        assert_ne!(diff.to, before);
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].path, "new.txt");
        assert_eq!(diff.files[0].status, 'A');
        assert_eq!(fx.store.commit_now("no-op").unwrap(), diff.to);

        // A snapshot checkout changes the private index and work tree together, so a stat-only
        // refresh sees a clean index even though the folder no longer matches HEAD.
        std::fs::write(fx.work.join("tracked.txt"), b"different\n").unwrap();
        fx.store.cmd(["add", "--", "tracked.txt"]).run().unwrap();
        let newer = fx.store.commit_now("staged").unwrap();
        assert_ne!(newer, diff.to);
        let tree = fx.store.tree(&newer).unwrap();
        assert_eq!(
            fx.store.blob(&tree.get("tracked.txt").unwrap().oid).unwrap().unwrap(),
            b"different\n"
        );
    }

    #[test]
    fn rewind_scopes_preview_and_backup_to_literal_changed_paths() {
        let mut fx = IgnoredFixture::new("scoped-rewind", "", &["src/[ab].txt", "src/a.txt"]);
        let path = fx.work.join("src/[ab].txt");
        let sibling = fx.work.join("src/a.txt");
        fx.store.commit_workdir(1, "edit one file").unwrap();
        std::fs::write(&path, b"turn\n").unwrap();
        let end = fx.store.finish_turn(1).unwrap().unwrap();
        let exclude = fx.store.repo_dir().join("info/exclude");
        let original = std::fs::read(&exclude).unwrap();
        std::fs::File::create(fx.work.join("large.bin"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        std::fs::write(&sibling, b"unrelated pending edit\n").unwrap();
        #[cfg(windows)]
        let _lock = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&sibling)
                .unwrap()
        };
        let (preview, review) = review_rewind(&fx.store, 1).unwrap();
        assert_eq!(preview.changes().len(), 1);
        assert_eq!(preview.changes()[0].path, "src/[ab].txt");
        std::fs::write(fx.work.join("new"), b"irrelevant\n").unwrap();
        let result = review.confirm(&mut fx.store, 1).unwrap();
        assert_eq!(result.changes(), preview.changes());
        let backup = fx.store.tree(result.backup().unwrap()).unwrap();
        assert_eq!(backup.len(), 1);
        let file = backup.get("src/[ab].txt").unwrap();
        assert_eq!(fx.store.blob(&file.oid).unwrap().unwrap(), b"turn\n");
        assert_eq!(fx.store.head().unwrap(), end);
        assert_eq!(std::fs::read(exclude).unwrap(), original);
        assert_eq!(std::fs::read(path).unwrap(), b"pre-existing\n");
        #[cfg(windows)]
        drop(_lock);
        assert_eq!(std::fs::read(sibling).unwrap(), b"unrelated pending edit\n");
    }

    #[test]
    fn rewind_rechecks_same_size_edits_after_preview_before_writing_any_path() {
        let mut fx = IgnoredFixture::new("rewind-stale", "", &[]);
        let file = fx.work.join("tracked.txt");
        fx.store.commit_workdir(1, "edit").unwrap();
        std::fs::write(&file, b"turn\n").unwrap();
        std::fs::write(fx.work.join("a"), b"created").unwrap();
        fx.store.finish_turn(1).unwrap();
        std::fs::write(&file, b"mine\n").unwrap();
        let (preview, review) = review_rewind(&fx.store, 1).unwrap();
        assert_eq!(preview.conflicts().len(), 1);
        let stamp = file.metadata().unwrap().modified().unwrap();
        std::fs::write(&file, b"next\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        let error = review.confirm(&mut fx.store, 1).unwrap_err();
        assert!(error.to_string().contains("changed since"), "{error}");
        assert_eq!(std::fs::read(file).unwrap(), b"next\n");
        assert_eq!(std::fs::read(fx.work.join("a")).unwrap(), b"created");
    }

    #[test]
    fn rewind_with_no_changes_does_not_need_the_working_folder_or_index() {
        let mut fx = IgnoredFixture::new("empty-rewind", "", &[]);
        let start = fx.store.commit_workdir(1, "text").unwrap().id;
        fx.store.finish_turn_unchanged(1).unwrap();
        std::fs::remove_dir_all(&fx.work).unwrap();
        std::fs::remove_file(fx.store.repo_dir().join("index")).unwrap();
        let (preview, review) = review_rewind(&fx.store, 1).unwrap();
        assert!(preview.changes().is_empty());
        let result = review.confirm(&mut fx.store, 1).unwrap();
        assert!(result.changes().is_empty());
        assert_eq!(result.backup(), Some(&start));
        assert!(!fx.work.exists());
    }

    #[test]
    fn preview_reads_fresh_edits_without_publishing_git_state_or_exclusions() {
        let mut fx = IgnoredFixture::new("live-preview", "", &[]);
        fx.store.commit_workdir(1, "edit").unwrap();
        let path = fx.work.join("tracked.txt");
        std::fs::write(&path, b"turn\n").unwrap();
        let end = fx.store.finish_turn(1).unwrap().unwrap();
        std::fs::write(&path, b"later manual edit\n").unwrap();
        std::fs::File::create(fx.work.join("huge.bin"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 10)
            .unwrap();
        let index = fx.store.repo_dir().join("index");
        let exclude = fx.store.repo_dir().join("info/exclude");
        let index_before = std::fs::read(&index).unwrap();
        let exclude_before = std::fs::read(&exclude).unwrap();
        let safe = preview(&mut fx.store, 1, Policy::Safe).unwrap();
        assert!(matches!(
            safe,
            Restore::Blocked {
                reason: Blocked::LocalEdits { .. }
            }
        ));
        let merge = preview(&mut fx.store, 1, Policy::Merge).unwrap();
        assert_eq!(merge.conflicts().len(), 1);
        assert_eq!(merge.conflicts()[0].kind, ConflictKind::Markers);
        assert_eq!(merge.conflicts()[0].hunks, 1);
        assert!(merge.backup().is_none());
        assert_eq!(fx.store.head().unwrap(), end);
        assert_eq!(std::fs::read(&path).unwrap(), b"later manual edit\n");
        assert_eq!(std::fs::read(index).unwrap(), index_before);
        assert_eq!(std::fs::read(exclude).unwrap(), exclude_before);
        assert!(
            !std::fs::read_dir(fx.store.repo_dir())
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("bh-preview-"))
        );
        let applied = restore(&mut fx.store, 1, Policy::Merge).unwrap();
        assert_eq!(applied.conflicts(), merge.conflicts());
        assert_eq!(applied.changes(), merge.changes());
    }

    #[test]
    fn force_without_an_end_restores_backed_edits_and_preserves_a_recovery_commit() {
        let mut fx = IgnoredFixture::new("unfinished", "", &[]);
        let before = fx.store.commit_workdir(1, "unfinished").unwrap().id;
        std::fs::write(fx.work.join("tracked.txt"), b"edited\n").unwrap();
        let blocked = restore(&mut fx.store, 1, Policy::Merge).unwrap();
        assert!(matches!(
            blocked,
            Restore::Blocked {
                reason: Blocked::NoTurnEnd { .. }
            }
        ));
        assert_eq!(fx.store.head().unwrap(), before);
        let result = restore(&mut fx.store, 1, Policy::Force).unwrap();
        assert!(result.applied(), "{result:?}");
        assert_eq!(std::fs::read(fx.work.join("tracked.txt")).unwrap(), b"base\n");
        let recovery = fx.store.tree(result.backup().unwrap()).unwrap();
        assert_eq!(
            fx.store
                .blob(&recovery.get("tracked.txt").unwrap().oid)
                .unwrap()
                .unwrap(),
            b"edited\n"
        );
    }

    #[test]
    fn missing_saved_blob_stops_both_kinds_of_restore_before_any_write() {
        let mut fx = IgnoredFixture::new("missing-blob", "", &[]);
        let before = fx.store.commit_workdir(1, "edit").unwrap().id;
        let tree = fx.store.tree(&before).unwrap();
        let oid = tree.get("tracked.txt").unwrap().oid.as_str();
        std::fs::write(fx.work.join("added"), b"new").unwrap();
        std::fs::write(fx.work.join("tracked.txt"), b"current").unwrap();
        fx.store.finish_turn(1).unwrap();
        let blob = fx.store.repo_dir().join("objects").join(&oid[..2]).join(&oid[2..]);
        std::fs::rename(&blob, fx.root.join("lost")).unwrap();

        assert!(paths_to_restore(&mut fx.store, &before, &["added", "tracked.txt"]).is_err());
        assert!(restore(&mut fx.store, 1, Policy::Force).is_err());
        assert_eq!(std::fs::read(fx.work.join("added")).unwrap(), b"new");
        assert_eq!(std::fs::read(fx.work.join("tracked.txt")).unwrap(), b"current");
        assert_eq!(fx.store.manifest().entry(1).unwrap().commit, before);
    }

    #[test]
    fn force_cannot_remove_an_unbacked_replacement_or_partially_apply_the_plan() {
        let mut fx = IgnoredFixture::new("force-delete", "", &[]);
        fx.store.commit_workdir(1, "add files").unwrap();
        std::fs::write(fx.work.join("a"), b"turn\n").unwrap();
        std::fs::write(fx.work.join("z"), b"turn\n").unwrap();
        fx.store.finish_turn(1).unwrap();
        std::fs::remove_file(fx.work.join("z")).unwrap();
        fx.store.commit_now("removed").unwrap();
        std::fs::write(fx.work.join(".gitignore"), b"z\n").unwrap();
        std::fs::write(fx.work.join("z"), b"untracked replacement\n").unwrap();
        let result = restore(&mut fx.store, 1, Policy::Force).unwrap();
        assert!(matches!(result, Restore::Blocked { reason: Blocked::UnbackedFileInWay { ref path } } if path == "z"));
        assert_eq!(std::fs::read(fx.work.join("z")).unwrap(), b"untracked replacement\n");
        assert_eq!(std::fs::read(fx.work.join("a")).unwrap(), b"turn\n");
    }

    #[cfg(windows)]
    #[test]
    fn locked_second_removal_preserves_both_files_and_the_same_selection_can_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        let mut fx = IgnoredFixture::new("locked-removal", "", &[]);
        let before = fx.store.commit_workdir(1, "add two files").unwrap().id;
        let wanted = [String::from("a"), String::from("z")];
        for path in &wanted {
            std::fs::write(fx.work.join(path), path.as_bytes()).unwrap();
        }
        let shown = fx.store.finish_turn(1).unwrap().unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2) // readable by Git, but not removable
            .open(fx.work.join("z"))
            .unwrap();
        let err = restore_paths(&mut fx.store, &before, &wanted, Some(&shown)).unwrap_err();
        assert!(err.to_string().contains("Cannot restore z:"), "{err}");
        for path in &wanted {
            assert_eq!(std::fs::read(fx.work.join(path)).unwrap(), path.as_bytes());
        }
        drop(lock);
        let (_, changes) = restore_paths(&mut fx.store, &before, &wanted, Some(&shown)).unwrap();
        assert_eq!(changes.len(), 2);
        assert!(wanted.iter().all(|path| !fx.work.join(path).exists()));
    }

    #[cfg(windows)]
    #[test]
    fn locked_checkout_or_merge_prevents_an_earlier_removal_in_a_turn() {
        use std::os::windows::fs::OpenOptionsExt;
        let mut fx = IgnoredFixture::new("locked-replace", "", &[]);
        let tracked = fx.work.join("tracked.txt");
        let added = fx.work.join("a");
        fx.store.commit_workdir(1, "modify and add").unwrap();
        std::fs::write(&added, b"added").unwrap();
        std::fs::write(&tracked, b"changed\n").unwrap();
        fx.store.finish_turn(1).unwrap();
        std::fs::write(&tracked, b"hand edit\n").unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&tracked)
            .unwrap();
        for policy in [Policy::Force, Policy::Merge] {
            let err = restore(&mut fx.store, 1, policy).unwrap_err();
            assert!(err.to_string().contains("Cannot restore tracked.txt:"), "{err}");
            assert_eq!(std::fs::read(&added).unwrap(), b"added");
            assert_eq!(std::fs::read(&tracked).unwrap(), b"hand edit\n");
        }
        drop(lock);
        let original = std::fs::metadata(&tracked).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&tracked, readonly).unwrap();
        let result = restore(&mut fx.store, 1, Policy::Force);
        std::fs::set_permissions(&tracked, original).unwrap();
        assert!(result.is_err());
        assert_eq!(std::fs::read(&added).unwrap(), b"added");
        assert_eq!(std::fs::read(&tracked).unwrap(), b"hand edit\n");
        assert!(restore(&mut fx.store, 1, Policy::Force).unwrap().applied());
        assert!(!added.exists());
        assert_eq!(std::fs::read(&tracked).unwrap(), b"base\n");
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_kept_file_does_not_block_recreating_a_missing_directory() {
        use std::os::windows::fs::OpenOptionsExt;
        let mut fx = IgnoredFixture::new("locked-kept", "", &[]);
        let original = fx.work.join("sub/nested/old.txt");
        let added = fx.work.join("new.txt");
        std::fs::create_dir_all(original.parent().unwrap()).unwrap();
        std::fs::write(&original, b"original").unwrap();
        fx.store.commit_workdir(1, "replace files").unwrap();
        std::fs::remove_dir_all(fx.work.join("sub")).unwrap();
        std::fs::write(&added, b"added").unwrap();
        fx.store.finish_turn(1).unwrap();
        std::fs::write(&added, b"hand edit").unwrap();
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&added)
            .unwrap();
        let result = restore(&mut fx.store, 1, Policy::Merge).unwrap();
        assert_eq!(result.kept(), &["new.txt"]);
        assert_eq!(std::fs::read(&added).unwrap(), b"hand edit");
        assert_eq!(std::fs::read(&original).unwrap(), b"original");
    }

    #[test]
    fn interrupted_checkout_rolls_back_an_earlier_removal() {
        let mut fx = IgnoredFixture::new("late-checkout", "", &[]);
        let backup = fx.store.commit_workdir(1, "before").unwrap().id;
        let tree = fx.store.tree(&backup).unwrap();
        let mut plan = Plan::default();
        plan.replace("tracked.txt".into(), tree.get("tracked.txt"), None);
        // Simulate an execution error after the removal: there is no such checkout source.
        plan.replace("missing".into(), None, tree.get("tracked.txt"));
        let err = apply(&fx.store, &plan, &backup, &backup).unwrap_err();
        assert!(err.to_string().contains(backup.as_str()), "{err}");
        assert!(err.to_string().contains("Rolled back"), "{err}");
        assert_eq!(std::fs::read(fx.work.join("tracked.txt")).unwrap(), b"base\n");
    }

    #[test]
    fn rollback_reverses_only_the_written_subset_and_keeps_concurrent_edits() {
        let mut fx = IgnoredFixture::new("rollback-subset", "", &[]);
        let path = |name: &str| fx.work.join(name);
        for name in ["changed", "new", "untouched"] {
            std::fs::write(path(name), b"turn").unwrap();
        }
        let source = fx.store.commit_workdir(1, "source").unwrap().id;
        std::fs::remove_file(path("new")).unwrap();
        for name in ["changed", "untouched", "merged"] {
            std::fs::write(path(name), b"mine").unwrap();
        }
        let backup = fx.store.commit_workdir(2, "backup").unwrap().id;
        let before = fx.store.tree(&backup).unwrap();
        let after = fx.store.tree(&source).unwrap();
        let mut plan = Plan::default();
        for name in ["changed", "new", "untouched", "tracked.txt"] {
            plan.replace(name.into(), before.get(name), after.get(name));
        }
        plan.steps.push(Step {
            path: "merged".into(),
            current_size: Some(4),
            write: Write::Merge(b"merge".to_vec()),
        });
        // The checkout created one path, replaced one and left one alone. Another editor
        // replaced a fourth with the same length. Only our writes may be reversed.
        std::fs::write(path("new"), b"turn").unwrap();
        std::fs::write(path("changed"), b"turn").unwrap();
        std::fs::write(path("merged"), b"merge").unwrap();
        std::fs::write(path("tracked.txt"), b"edit\n").unwrap();
        let err = rollback(&fx.store, &plan.steps.iter().collect::<Vec<_>>(), &source, &backup).unwrap_err();
        assert!(err.to_string().contains("tracked.txt"), "{err}");
        for name in ["changed", "untouched", "merged"] {
            assert_eq!(std::fs::read(path(name)).unwrap(), b"mine");
        }
        assert!(!path("new").exists());
        assert_eq!(std::fs::read(path("tracked.txt")).unwrap(), b"edit\n");
    }

    #[test]
    fn a_selected_restore_cannot_delete_an_originally_ignored_file() {
        let mut fx = IgnoredFixture::new("ignored-selected", "keep.txt\n", &["keep.txt"]);
        let before = fx.store.commit_workdir(1, "rules").unwrap().id;
        std::fs::write(fx.work.join(".gitignore"), "").unwrap();
        fx.store.finish_turn(1).unwrap();
        let (_, changes) = paths_to_restore(&mut fx.store, &before, &["keep.txt"]).unwrap();
        assert!(changes.is_empty());
        assert_eq!(std::fs::read(fx.work.join("keep.txt")).unwrap(), b"pre-existing\n");
    }

    #[test]
    fn preexisting_marker_text_is_not_a_merge_conflict() {
        let fx = IgnoredFixture::new("marker-like", "", &[]);
        let content = b"text with <<<<<<< a literal example\n";
        let merged = merge_file(&fx.store, content, content, content).unwrap();
        assert!(matches!(merged, Merge::Ok(bytes) if bytes == content));
    }

    #[test]
    fn manifest_workdir_and_repository_marker_must_both_match() {
        let mut fx = IgnoredFixture::new("wrong-workdir", "", &[]);
        let before = fx.store.commit_workdir(1, "add").unwrap().id;
        let added = fx.work.join("a");
        std::fs::write(&added, b"added").unwrap();
        let end = fx.store.finish_turn(1).unwrap().unwrap();
        let marker = fx.store.repo_dir().join("workdir");
        let here = fx.work.display().to_string();
        let other = fx.root.join("other").display().to_string();
        for (manifest, repo) in [(&other, &here), (&here, &other)] {
            fx.store.manifest_mut().workdir = Some(manifest.clone());
            std::fs::write(&marker, repo).unwrap();
            assert!(matches!(
                preview(&mut fx.store, 1, Policy::Merge),
                Err(Error::Repo { .. })
            ));
            assert!(matches!(
                restore(&mut fx.store, 1, Policy::Force),
                Err(Error::Repo { .. })
            ));
            assert!(matches!(
                paths_to_restore(&mut fx.store, &before, &["a"]),
                Err(Error::Repo { .. })
            ));
            assert_eq!(fx.store.head().unwrap(), end);
            assert_eq!(std::fs::read(&added).unwrap(), b"added");
        }
        // Older manifests lack workdir, and branches retain the original session's owner.
        fx.store.manifest_mut().workdir = None;
        fx.store.manifest_mut().entries[0].owner = Some("another-session".into());
        std::fs::write(&marker, here).unwrap();
        assert!(restore(&mut fx.store, 1, Policy::Force).unwrap().applied());
        assert!(!added.exists());
    }

    #[test]
    fn a_file_in_place_of_a_parent_blocks_the_whole_turn_before_any_removal() {
        let mut fx = IgnoredFixture::new("ancestor-file", "", &[]);
        std::fs::create_dir(fx.work.join("dir")).unwrap();
        std::fs::write(fx.work.join("dir/old"), b"old").unwrap();
        fx.store.commit_workdir(1, "delete").unwrap();
        std::fs::remove_file(fx.work.join("dir/old")).unwrap();
        std::fs::remove_dir(fx.work.join("dir")).unwrap();
        std::fs::write(fx.work.join("a"), b"added").unwrap();
        fx.store.finish_turn(1).unwrap();
        std::fs::write(fx.work.join("dir"), b"manual").unwrap();
        let result = restore(&mut fx.store, 1, Policy::Force).unwrap();
        assert!(matches!(result, Restore::Blocked { .. }));
        assert_eq!(std::fs::read(fx.work.join("dir")).unwrap(), b"manual");
        assert_eq!(std::fs::read(fx.work.join("a")).unwrap(), b"added");
    }

    #[test]
    fn equal_git_trees_do_not_reuse_incompatible_ignore_records() {
        let mut fx = IgnoredFixture::new("ignore-changed", "local.txt\n", &[]);
        let a = fx.store.commit_workdir(1, "empty ignore list").unwrap().id;
        fx.store.finish_turn_unchanged(1).unwrap();
        std::fs::write(fx.work.join("local.txt"), b"manual\n").unwrap();
        let b = fx.store.commit_workdir(2, "ignored file exists").unwrap().id;
        assert_ne!(a, b);
        assert!(!fx.store.ignored_at(&a).unwrap().was_left_out("local.txt"));
        assert!(fx.store.ignored_at(&b).unwrap().was_left_out("local.txt"));
        fx.store.finish_turn_unchanged(2).unwrap();
        let c = fx.store.commit_workdir(3, "same ignore list").unwrap().id;
        assert_eq!(b, c);
        std::fs::write(fx.work.join(".gitignore"), "").unwrap();
        fx.store.finish_turn(3).unwrap();
        let (preview, review) = review_rewind(&fx.store, 3).unwrap();
        assert!(preview.kept().iter().any(|path| path == "local.txt"));
        fx.store.manifest_mut().entries[2].ignored = None;
        assert!(review.confirm(&mut fx.store, 3).is_err());
        assert_eq!(std::fs::read(fx.work.join("local.txt")).unwrap(), b"manual\n");
        assert_eq!(std::fs::read(fx.work.join(".gitignore")).unwrap(), b"");
    }

    #[test]
    fn ignored_file_unignored_by_the_turn_survives_every_policy_and_added_files_still_go() {
        for policy in [Policy::Safe, Policy::Merge, Policy::Force] {
            let mut fx = IgnoredFixture::new("unignored-file", "secret.txt\n", &["secret.txt"]);
            let before = fx.store.commit_workdir(1, "unignore secret").unwrap().id;
            let before_tree = fx.store.tree(&before).unwrap();
            assert!(!before_tree.contains("secret.txt"), "{policy:?}");
            assert!(fx.store.manifest().entry(1).unwrap().ignored.is_some());

            // The turn un-ignores `secret.txt`, edits a tracked file and adds a genuinely new one.
            std::fs::write(fx.work.join(".gitignore"), "# changed rules\n").unwrap();
            std::fs::write(fx.work.join("tracked.txt"), b"turn edit\n").unwrap();
            std::fs::write(fx.work.join("brand-new.txt"), b"turn added\n").unwrap();
            fx.store.finish_turn(1).unwrap().unwrap();

            // Reopen from disk so the test exercises the stored blob, not in-memory state.
            let mut store = fx.reopened();
            let listed = store.ignored_at(&before).unwrap();
            assert!(listed.was_left_out("secret.txt"));

            let planned = preview(&mut store, 1, policy).unwrap();
            assert!(planned.applied(), "{policy:?}: {planned:?}");
            assert!(
                planned.kept().iter().any(|p| p == "secret.txt"),
                "{policy:?}: {planned:?}"
            );
            assert!(!planned.changes().iter().any(|c| c.path == "secret.txt"), "{planned:?}");

            let outcome = restore(&mut store, 1, policy).unwrap();
            assert!(outcome.applied(), "{policy:?}: {outcome:?}");
            assert!(
                outcome.kept().iter().any(|p| p == "secret.txt"),
                "{policy:?}: {outcome:?}"
            );
            assert!(
                !outcome
                    .changes()
                    .iter()
                    .any(|c| c.path == "secret.txt" && c.how == How::Removed),
                "{policy:?}: {outcome:?}"
            );
            assert_eq!(std::fs::read(fx.work.join("secret.txt")).unwrap(), b"pre-existing\n");
            assert_eq!(std::fs::read(fx.work.join(".gitignore")).unwrap(), b"secret.txt\n");
            assert_eq!(std::fs::read(fx.work.join("tracked.txt")).unwrap(), b"base\n");
            assert!(
                !fx.work.join("brand-new.txt").exists(),
                "{policy:?}: turn-created file kept"
            );
            assert!(
                outcome
                    .changes()
                    .iter()
                    .any(|c| c.path == "brand-new.txt" && c.how == How::Removed),
                "{policy:?}: {outcome:?}"
            );
        }
    }

    #[test]
    fn wholly_ignored_directory_and_nested_gitignore_survive_but_sibling_adds_go() {
        for policy in [Policy::Safe, Policy::Merge, Policy::Force] {
            // `cache_dir/` is ignored whole (`!! cache_dir/`); `logs/*.log` ignores one file inside
            // `logs/` without ignoring `logs/` itself, so a new `logs/new.txt` really is new.
            let mut fx = IgnoredFixture::new(
                "unignored-dir",
                "cache_dir/\nlogs/*.log\n",
                &["cache_dir/sub/data.bin", "logs/old.log"],
            );
            std::fs::create_dir_all(fx.work.join("sub")).unwrap();
            std::fs::write(fx.work.join("sub/.gitignore"), "local.cfg\n").unwrap();
            std::fs::write(fx.work.join("sub/local.cfg"), b"nested pre-existing\n").unwrap();
            fx.store.commit_workdir(1, "before rules change").unwrap();

            std::fs::write(fx.work.join(".gitignore"), "").unwrap();
            std::fs::write(fx.work.join("sub/.gitignore"), "# all visible\n").unwrap();
            std::fs::write(fx.work.join("logs/new.txt"), b"new unignored sibling\n").unwrap();
            fx.store.finish_turn(1).unwrap().unwrap();

            let mut store = fx.reopened();
            let outcome = restore(&mut store, 1, policy).unwrap();
            assert!(outcome.applied(), "{policy:?}: {outcome:?}");
            assert_eq!(
                std::fs::read(fx.work.join("cache_dir/sub/data.bin")).unwrap(),
                b"pre-existing\n"
            );
            assert_eq!(
                std::fs::read(fx.work.join("sub/local.cfg")).unwrap(),
                b"nested pre-existing\n"
            );
            assert_eq!(std::fs::read(fx.work.join("logs/old.log")).unwrap(), b"pre-existing\n");
            for kept in ["cache_dir/sub/data.bin", "sub/local.cfg", "logs/old.log"] {
                assert!(
                    outcome.kept().iter().any(|p| p == kept),
                    "{policy:?} missing {kept}: {outcome:?}"
                );
            }
            assert_eq!(std::fs::read(fx.work.join("sub/.gitignore")).unwrap(), b"local.cfg\n");
            assert!(
                !fx.work.join("logs/new.txt").exists(),
                "{policy:?}: unrelated new file kept"
            );
        }
    }

    #[test]
    fn legacy_checkpoint_without_an_ignored_list_keeps_the_old_behaviour() {
        for policy in [Policy::Safe, Policy::Merge, Policy::Force] {
            let mut fx = IgnoredFixture::new("legacy-no-list", "secret.txt\n", &["secret.txt"]);
            fx.store.commit_workdir(1, "before").unwrap();
            std::fs::write(fx.work.join(".gitignore"), "").unwrap();
            fx.store.finish_turn(1).unwrap().unwrap();

            // Strip the field the way a pre-change `snapshots.json` on disk lacks it.
            let raw = std::fs::read(&fx.layout.index_path).unwrap();
            let mut json: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            json["entries"][0].as_object_mut().unwrap().remove("ignored");
            std::fs::write(&fx.layout.index_path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();

            let mut store = fx.reopened();
            assert!(store.manifest().entry(1).unwrap().ignored.is_none());
            let outcome = restore(&mut store, 1, policy).unwrap();
            assert!(outcome.applied(), "{policy:?}: {outcome:?}");
            assert!(
                outcome
                    .changes()
                    .iter()
                    .any(|c| c.path == "secret.txt" && c.how == How::Removed),
                "{policy:?}: legacy checkpoint changed behaviour: {outcome:?}"
            );
            assert!(!fx.work.join("secret.txt").exists());
        }
    }

    #[test]
    fn changed_files_listings_do_not_report_a_left_out_path_as_added() {
        let mut fx = IgnoredFixture::new(
            "left-out-diff",
            "secret.txt\ncache_dir/\n",
            &["secret.txt", "cache_dir/a.bin"],
        );
        let before = fx.store.commit_workdir(1, "diff before").unwrap().id;
        std::fs::write(fx.work.join(".gitignore"), "").unwrap();
        std::fs::write(fx.work.join("genuinely-new.txt"), b"new\n").unwrap();
        let end = fx.store.finish_turn(1).unwrap().unwrap();

        let store = fx.reopened();
        let check = |files: &[crate::patch::FileStatus]| {
            assert!(
                !files
                    .iter()
                    .any(|f| f.path == "secret.txt" || f.path == "cache_dir/a.bin"),
                "left-out file reported as changed: {files:?}"
            );
            assert!(
                files.iter().any(|f| f.path == "genuinely-new.txt" && f.status == 'A'),
                "{files:?}"
            );
            assert!(
                files.iter().any(|f| f.path == ".gitignore" && f.status == 'M'),
                "{files:?}"
            );
        };
        check(&crate::patch::file_changes(&store, &before, &end).unwrap());
        let patch = crate::patch::diff(&store, &before, &end).unwrap();
        check(&patch.files);
        assert!(patch.patch.contains("genuinely-new.txt"));
        assert!(!patch.patch.contains("pre-existing"));
        assert!(!patch.patch.contains("diff --git a/secret.txt"));

        let mut live = fx.reopened();
        let now = live.commit_now("for diff").unwrap();
        check(&crate::patch::diff(&live, &before, &now).unwrap().files);

        // Without the record (legacy), the same diff reports `secret.txt` as `A` again.
        let mut legacy = fx.reopened();
        for entry in &mut legacy.manifest_mut().entries {
            entry.ignored = None;
        }
        legacy.save().unwrap();
        let legacy = fx.reopened();
        let files = crate::patch::file_changes(&legacy, &before, &end).unwrap();
        assert!(
            files.iter().any(|f| f.path == "secret.txt" && f.status == 'A'),
            "{files:?}"
        );
    }
}
