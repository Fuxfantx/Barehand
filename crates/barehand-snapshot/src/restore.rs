//! `restore(turn, policy)` — take a turn's edits back out of the working tree.
//!
//! Two write paths, and the choice between them is the whole design:
//!
//! 1. **`git checkout <commit> -- <path>`** for a file nobody touched after the turn. Git writes the bytes
//!    it stored, including the mode, and it is the only thing that brings a deleted file back. Batched 200
//!    at a time, which is upstream's chunk size (`snapshots.py:505-506`, `:588-589`).
//! 2. **`git merge-file --diff3 -p`** for a file someone *did* touch: the three sides are the current bytes,
//!    the bytes at the turn's end, and the bytes at its start, so the turn's own edit is taken back *around*
//!    whatever happened afterwards (`snapshots.py:377-391` — `_merge(ours, base, theirs)` is documented
//!    there as "*ours* with the change from *base* to *theirs* applied").
//!
//! # A conflict is an answer, not an error
//!
//! `git merge-file` exits with the **number of conflicts**. Measured on this device (git 2.56.0.windows.4):
//! one overlapping hunk gives exit 1 and prints `<<<<<<< / ||||||| / ======= / >>>>>>>`; without `-p` it
//! edits the ours-file in place with the same markers. So the runner is told to accept non-zero
//! ([`crate::git::Cmd::allow`]) and a conflict never becomes an [`Error`]: the result is
//! [`Restore::Merged`] with the file left on disk **carrying markers** *and* a machine-readable
//! [`Conflict`] list (asserted by this module's tests), because the markers are the user's means of
//! resolving the conflict on disk and the list is the shell's means of pointing at them.
//!
//! # What this crate will not do
//!
//! - **Never destroy an untracked file.** The delete set is not "whatever is under a path the snapshot does
//!   not mention": it is only a path that (a) exists in the turn's *end* tree and not in its *before* tree —
//!   the turn demonstrably created it — and (b) was not edited after the turn unless the caller asked for
//!   [`Policy::Force`]. A file the user dropped into the folder, a build output, or anything over
//!   [`crate::store::MAX_FILE_BYTES`] is invisible to this function and stays on disk.
//! - **Never remove a directory.** Upstream's `_remove`/`_clear_dir` (`snapshots.py:556-575`) call
//!   `shutil.rmtree` to make room for a file. Here a directory in the way is reported as
//!   [`Blocked::DirectoryInWay`] instead: a rewind that quietly deletes a folder the user made is data loss,
//!   and no merge is worth that. Upstream's own refusal to restore through a nested repository
//!   (`_check_restore`, `snapshots.py:522-533`) is kept and generalised to every ancestor of a target.
//! - **Never overwrite a file the backup does not hold.** A path the restore would write is checked on
//!   disk before the plan is accepted. A link (symbolic link or Windows junction) at that path, or a
//!   file that exists on disk but is absent from the `now` tree — excluded by ignore rules, over
//!   [`crate::store::MAX_FILE_BYTES`], or otherwise never committed — is not in the recovery commit
//!   either, so overwriting it would lose its bytes. It is reported as [`Blocked::UnbackedFileInWay`]
//!   under every policy; [`restore_paths`] refuses the same way, before any file changes.
//! - **Nothing is written until the whole plan is checked**, so "half the files came back" cannot happen.
//! - **The folder is committed before anything moves** (upstream's `before safe restore`, `snapshots.py:325`)
//!   and that id is returned as [`Restore::backup()`] — under [`Policy::Force`] it is where the replaced
//!   bytes still live.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::index::SnapshotId;
use crate::store::{Blob, MAX_FILE_BYTES, Store};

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

impl Restore {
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
        match self {
            Self::Blocked { reason } => reason.message(),
            other => {
                let (mut wrote, mut merged, mut removed) = (0usize, 0usize, 0usize);
                for c in other.changes() {
                    match c.how {
                        How::Restored => wrote += 1,
                        How::Merged => merged += 1,
                        How::Removed => removed += 1,
                        How::Kept => {}
                    }
                }
                format!(
                    "restored {wrote} file(s), merged {merged}, removed {removed}, {} conflict(s), {} \
                     untouched",
                    other.conflicts().len(),
                    other.kept().len()
                )
            }
        }
    }
}

/// One path in the plan, decided before anything is written.
#[derive(Clone, Debug)]
struct Step {
    path: String,
    how: How,
    /// The commit to `checkout` from, for [`How::Restored`].
    from: Option<SnapshotId>,
    /// Bytes to write, for [`How::Merged`].
    merged: Option<Vec<u8>>,
}

#[derive(Default)]
struct Plan {
    steps: Vec<Step>,
    blocked: Option<Blocked>,
    merged_any: bool,
    conflicts: Vec<Conflict>,
    kept: Vec<String>,
}

impl Plan {
    /// Refuse the whole restore: nothing will be written.
    fn blocked(&mut self, reason: Blocked) -> &mut Self {
        self.blocked = Some(reason);
        self
    }

    /// Record a path we decided not to write, with the reason if there was one.
    fn keep(&mut self, path: &str, conflict: Option<Conflict>) {
        if let Some(c) = conflict {
            self.conflicts.push(c);
        }
        self.kept.push(path.to_string());
        self.steps.push(Step {
            path: path.to_string(),
            how: How::Kept,
            from: None,
            merged: None,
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
    let Some(entry) = store.manifest().entry(turn).cloned() else {
        return Err(Error::NoSnapshot { turn });
    };
    let backup = store.commit_now("before safe restore", None)?;
    let plan = plan(store, turn, &entry.commit, entry.end.as_ref(), &backup, policy)?;
    if let Some(reason) = plan.blocked.clone() {
        return Ok(Restore::Blocked { reason });
    }
    let changes = apply(store, &plan)?;
    Ok(outcome(plan, changes, Some(backup)))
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
        if !crate::store::safe_rel(path) {
            return Err(Error::PathOutside { path: path.clone() });
        }
    }
    let backup = store.commit_now("before file restore", None)?;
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
    let mut plan = Plan::default();
    for path in wanted {
        let before = backup_tree.get(&path);
        let after = from_tree.get(&path);
        if before.into_iter().chain(after).any(|blob| !blob.is_file()) {
            return Err(Error::FileRestore(format!(
                "Cannot restore {path}: not a regular file."
            )));
        }
        // Check parents before looking through them, including Windows directory junctions.
        // The target itself is classified by [`unbacked_file_in_way`] below.
        let mut target = work.to_path_buf();
        let mut exists = true;
        let mut parts = path.split('/').peekable();
        let mut meta = None;
        while let Some(part) = parts.next() {
            target.push(part);
            let found = match target.symlink_metadata() {
                Ok(found) => found,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    exists = false;
                    break;
                }
                Err(e) => return Err(Error::io(format!("inspect {path}"), &e)),
            };
            if parts.peek().is_none() {
                meta = Some(found);
                continue;
            }
            #[cfg(windows)]
            let linked = std::os::windows::fs::MetadataExt::file_attributes(&found) & 0x400 != 0;
            #[cfg(not(windows))]
            let linked = found.is_symlink();
            if linked || !found.is_dir() {
                return Err(Error::FileRestore(format!(
                    "Cannot restore {path}: a folder, link or other object is in the way."
                )));
            }
        }
        let current = meta.as_ref();
        #[cfg(windows)]
        let linked = current.is_some_and(|m| std::os::windows::fs::MetadataExt::file_attributes(m) & 0x400 != 0);
        #[cfg(not(windows))]
        let linked = current.is_some_and(|m| m.is_symlink());
        if current.is_some_and(|m| !m.is_file()) || linked {
            return Err(Error::FileRestore(format!(
                "Cannot restore {path}: a folder, link or other object is in the way."
            )));
        }
        if let Some(dir) = nested_repo_on(work, &path) {
            return Err(Error::FileRestore(format!(
                "Cannot restore {path}: {dir} holds its own git repository. No files were changed."
            )));
        }
        if exists != before.is_some() {
            return Err(Error::FileRestore(format!(
                "Cannot restore {path}: the current file does not match the recovery snapshot."
            )));
        }
        // A missing snapshot entry can mean an ignored or over-cap file. Never
        // replace something for which the recovery commit has no bytes.
        if exists && unbacked_file_in_way(work, &path, before).is_some() {
            return Err(Error::FileRestore(format!(
                "Cannot restore {path}: a file excluded from snapshots or a link is in the way, and the \
                 recovery snapshot has no copy of it. No files were changed."
            )));
        }
        if same_blob(before, after) {
            continue;
        }
        if after.is_some() {
            plan.steps.push(Step {
                path,
                how: How::Restored,
                from: Some(from.clone()),
                merged: None,
            });
        } else {
            plan.steps.push(Step {
                path,
                how: How::Removed,
                from: None,
                merged: None,
            });
        }
    }
    let changes = apply(store, &plan)?;
    Ok((backup, changes))
}

/// What a restore would do, with no writes at all — the panel's "3 files, 1 conflict" line.
///
/// The returned [`Restore`] describes the plan, not the tree: no file moves, and nothing is committed
/// either. The comparison reads the index as it stands, which only counts a file the user removed behind
/// git's back; every other edit shows in the index exactly as it shows in the folder.
///
/// # Errors
/// As [`restore`].
pub fn preview(store: &mut Store, turn: u32, policy: Policy) -> Result<Restore> {
    let Some(entry) = store.manifest().entry(turn).cloned() else {
        return Err(Error::NoSnapshot { turn });
    };
    let backup = store.head()?;
    let plan = plan(store, turn, &entry.commit, entry.end.as_ref(), &backup, policy)?;
    Ok(match plan.blocked.clone() {
        Some(reason) => Restore::Blocked { reason },
        None => {
            let changes = plan
                .steps
                .iter()
                .filter(|s| s.how != How::Kept)
                .map(|s| Change {
                    path: s.path.clone(),
                    how: s.how,
                })
                .collect();
            outcome(plan, changes, None)
        }
    })
}

fn outcome(plan: Plan, changes: Vec<Change>, backup: Option<SnapshotId>) -> Restore {
    let kept = plan.kept.clone();
    // A conflict has to reach the caller whatever else happened: `Clean` carries no list, so choosing the
    // variant by mechanism alone would drop an `AddedThenEdited` (or any kept path) on the floor — which is
    // how a rewind could claim to be clean while a file it refused to touch went unmentioned.
    if plan.merged_any || !plan.conflicts.is_empty() {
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

/// Decide everything, write nothing. A refusal to proceed short-circuits here so [`apply`] cannot half-run.
fn plan(
    store: &mut Store,
    turn: u32,
    before: &SnapshotId,
    end: Option<&SnapshotId>,
    now: &SnapshotId,
    policy: Policy,
) -> Result<Plan> {
    let mut plan = Plan::default();
    let Some(end_id) = end else {
        if policy == Policy::Force {
            // Force means "put it back as it was before that turn, whatever happened after": the blunt
            // before↔now diff, which is upstream's `_restore` for an entry with no boundary
            // (`snapshots.py:577-590`).
            return plan_blunt(store, before, now, plan);
        }
        plan.blocked(Blocked::NoTurnEnd { turn });
        return Ok(plan);
    };

    let owned = owned_paths(store, before, end_id)?;
    let before_tree = store.tree(before)?;
    let end_tree = store.tree(end_id)?;
    let now_tree = store.tree(now)?;
    let left_out = store.left_out_paths(turn);
    let work = store.work_dir().to_path_buf();

    for path in owned {
        if !crate::store::safe_rel(&path) {
            return Err(Error::PathOutside { path });
        }
        if let Some(dir) = nested_repo_on(store.work_dir(), &path) {
            plan.blocked(Blocked::NestedRepo { path: dir });
            return Ok(plan);
        }
        // A directory where a file has to go. Writing it would mean removing it first, and this crate does
        // not remove directories (`snapshots.py:571-575` does, with `shutil.rmtree`).
        if work.join(&path).is_dir() {
            plan.blocked(Blocked::DirectoryInWay { path });
            return Ok(plan);
        }
        let b = before_tree.get(&path);
        let e = end_tree.get(&path);
        let n = now_tree.get(&path);

        if same_blob(n, e) {
            // Nobody has touched it since the turn ended: straight out of the snapshot, or removed if the
            // turn created it. Putting a file back at a path where something sits that the `now` commit
            // does not hold (not in the backup either) would overwrite bytes nobody can recover.
            match b {
                Some(_) => {
                    if unbacked_file_in_way(&work, &path, n).is_some() {
                        plan.blocked(Blocked::UnbackedFileInWay { path });
                        return Ok(plan);
                    }
                    plan.steps.push(Step {
                        path,
                        how: How::Restored,
                        from: Some(before.clone()),
                        merged: None,
                    });
                }
                None => plan.steps.push(Step {
                    path,
                    how: How::Removed,
                    from: None,
                    merged: None,
                }),
            }
            continue;
        }

        match policy {
            Policy::Safe => {
                plan.blocked(Blocked::LocalEdits { paths: vec![path] });
                return Ok(plan);
            }
            Policy::Force => {
                // The replaced bytes are supposed to be in the backup; a file the `now` commit does not
                // hold is not, so even Force refuses rather than overwrite it.
                if b.is_some() && unbacked_file_in_way(&work, &path, n).is_some() {
                    plan.blocked(Blocked::UnbackedFileInWay { path });
                    return Ok(plan);
                }
                plan.steps.push(Step {
                    from: b.map(|_| before.clone()),
                    how: if b.is_some() { How::Restored } else { How::Removed },
                    path,
                    merged: None,
                });
            }
            Policy::Merge => {
                if b.is_none() {
                    // The turn added it and it has been edited: no `before` to merge towards.
                    plan.keep(
                        &path,
                        Some(Conflict {
                            path: path.clone(),
                            kind: ConflictKind::AddedThenEdited,
                            hunks: 0,
                        }),
                    );
                    continue;
                }
                if e.is_none() {
                    plan.keep(
                        &path,
                        Some(Conflict {
                            path: path.clone(),
                            kind: ConflictKind::DeletedThenEdited,
                            hunks: 0,
                        }),
                    );
                    continue;
                }
                if left_out.contains(&path) {
                    // We refused to snapshot this path, so our silence is not evidence about it.
                    plan.keep(&path, None);
                    continue;
                }
                match three_way(store, n, e, b) {
                    Merge::Ok(bytes) => {
                        plan.merged_any = true;
                        plan.steps.push(Step {
                            path,
                            how: How::Merged,
                            from: None,
                            merged: Some(bytes),
                        });
                    }
                    Merge::Conflicted(bytes, hunks) => {
                        plan.merged_any = true;
                        plan.conflicts.push(Conflict {
                            path: path.clone(),
                            kind: ConflictKind::Markers,
                            hunks,
                        });
                        plan.steps.push(Step {
                            path,
                            how: How::Merged,
                            from: None,
                            merged: Some(bytes),
                        });
                    }
                    Merge::NotText => {
                        plan.merged_any = true;
                        plan.keep(
                            &path,
                            Some(Conflict {
                                path: path.clone(),
                                kind: ConflictKind::NotText,
                                hunks: 0,
                            }),
                        );
                    }
                }
            }
        }
    }
    Ok(plan)
}

/// The force-without-a-boundary plan: every difference between the checkpoint and now goes back.
fn plan_blunt(store: &mut Store, before: &SnapshotId, now: &SnapshotId, mut plan: Plan) -> Result<Plan> {
    let owned = owned_paths(store, before, now)?;
    let before_tree = store.tree(before)?;
    let work = store.work_dir().to_path_buf();
    for path in owned {
        if !crate::store::safe_rel(&path) {
            return Err(Error::PathOutside { path });
        }
        if let Some(dir) = nested_repo_on(store.work_dir(), &path) {
            plan.blocked(Blocked::NestedRepo { path: dir });
            return Ok(plan);
        }
        if work.join(&path).is_dir() {
            plan.blocked(Blocked::DirectoryInWay { path });
            return Ok(plan);
        }
        if before_tree.contains(&path) {
            if unbacked_file_in_way(&work, &path, None).is_some() {
                plan.blocked(Blocked::UnbackedFileInWay { path });
                return Ok(plan);
            }
            plan.steps.push(Step {
                path,
                how: How::Restored,
                from: Some(before.clone()),
                merged: None,
            });
        } else {
            plan.steps.push(Step {
                path,
                how: How::Removed,
                from: None,
                merged: None,
            });
        }
    }
    Ok(plan)
}

/// The paths a turn changed — and nothing else (`snapshots.py:326-327`).
fn owned_paths(store: &Store, from: &SnapshotId, to: &SnapshotId) -> Result<Vec<String>> {
    let out = store
        .cmd(["diff", "--name-only", "--no-renames", "-z", from.as_str(), to.as_str()])
        .run()?;
    out.require_complete(store.repo_dir())?;
    Ok(crate::git::split_z(&out.stdout))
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
fn three_way(store: &Store, ours: Option<&Blob>, base: Option<&Blob>, theirs: Option<&Blob>) -> Merge {
    // Upstream's `_text` (`snapshots.py:371-375`): mergeable only when it is a regular file with no NUL in
    // it. The size test happens before the read, because `ls-tree -l` already gave us the number.
    let sides = [ours, base, theirs];
    if sides
        .iter()
        .any(|s| !s.is_some_and(|b| b.is_file() && b.size <= MAX_FILE_BYTES))
    {
        return Merge::NotText;
    }
    let mut texts: [Vec<u8>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for (slot, side) in texts.iter_mut().zip(sides.iter().flatten()) {
        match store.blob(&side.oid) {
            Ok(Some(bytes)) if !bytes.contains(&0) => *slot = bytes,
            _ => return Merge::NotText,
        }
    }
    let [ours_t, base_t, theirs_t] = texts;
    merge_file(store, &ours_t, &base_t, &theirs_t)
}

/// One `git merge-file --diff3 -p`, with the three sides in files under **our** repository.
fn merge_file(store: &Store, ours: &[u8], base: &[u8], theirs: &[u8]) -> Merge {
    let dir = store.repo_dir().join("bh-capture");
    // One subdirectory per merge, numbered from the same counter the runner uses: two merges in one store
    // must never see each other's inputs, and the runner deletes files under this same tree after every
    // git run. `create_dir_all` makes both levels.
    let seq = crate::git::next_seq();
    let dir = dir.join(format!("m-{}-{seq}", std::process::id()));
    if std::fs::create_dir_all(&dir).is_err() {
        return Merge::NotText;
    }
    let mut paths: [PathBuf; 3] = [dir.join("0-ours"), dir.join("1-base"), dir.join("2-theirs")];
    for (path, data) in paths.iter_mut().zip([ours, base, theirs]) {
        if std::fs::write(path, data).is_err() {
            remove_all(&paths);
            return Merge::NotText;
        }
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
            &paths[0].to_string_lossy(),
            &paths[1].to_string_lossy(),
            &paths[2].to_string_lossy(),
        ])
        .allow(1..=4096)
        .run();
    remove_all(&paths);
    let Ok(out) = out else {
        return Merge::NotText;
    };
    let merged = out.stdout;
    let hunks = merged.windows(8).filter(|w| *w == b"<<<<<<< ").count();
    if hunks == 0 {
        Merge::Ok(merged)
    } else {
        Merge::Conflicted(merged, hunks)
    }
}

fn remove_all(paths: &[PathBuf]) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
    if let Some(dir) = paths.first().and_then(|p| p.parent()) {
        // Short retry loop: a child git process may still hold the directory it read from.
        for _ in 0..5 {
            if std::fs::remove_dir(dir).is_ok() || !dir.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// Write the plan. Returns the changes that actually happened.
fn apply(store: &mut Store, plan: &Plan) -> Result<Vec<Change>> {
    let mut changes: Vec<Change> = Vec::new();
    let work = store.work_dir().to_path_buf();
    // One `checkout` per source commit, chunked at 200 (upstream's chunk size).
    let mut restore_paths: Vec<String> = Vec::new();
    let mut source: Option<SnapshotId> = None;
    for step in &plan.steps {
        match step.how {
            How::Restored => {
                // A different source commit means the previous batch has to go out first. In practice a
                // plan restores from exactly one commit.
                if !restore_paths.is_empty() && source != step.from {
                    flush_checkout(store, &mut restore_paths, source.as_ref(), &mut changes)?;
                }
                source = step.from.clone();
                restore_paths.push(step.path.clone());
            }
            How::Removed => {
                remove_file(&work, &step.path)?;
                changes.push(Change {
                    path: step.path.clone(),
                    how: How::Removed,
                });
            }
            How::Merged => {
                if let Some(bytes) = &step.merged {
                    write_file(&work, &step.path, bytes)?;
                    changes.push(Change {
                        path: step.path.clone(),
                        how: How::Merged,
                    });
                }
            }
            How::Kept => {}
        }
    }
    flush_checkout(store, &mut restore_paths, source.as_ref(), &mut changes)?;
    Ok(changes)
}

/// `git checkout <commit> -- <paths…>`, 200 at a time.
fn flush_checkout(
    store: &mut Store,
    paths: &mut Vec<String>,
    from: Option<&SnapshotId>,
    changes: &mut Vec<Change>,
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let Some(from) = from else {
        paths.clear();
        return Ok(());
    };
    for chunk in paths.chunks(200) {
        let mut args: Vec<String> = vec!["checkout".into(), from.as_str().into(), "--".into()];
        // Every user-derived path is prefixed `:(literal)`, the same form upstream uses for its exclusions
        // (`snapshots.py:194`, `:405`). Without it a folder containing both `[ab].txt` and `a.txt` would
        // have `a.txt` checked out by a restore that was only ever asked to touch `[ab].txt`.
        args.extend(chunk.iter().map(|p| format!(":(literal){p}")));
        store.cmd(&args).run()?;
        // Recorded here rather than by the caller, because this function empties the list.
        changes.extend(chunk.iter().map(|p| Change {
            path: p.clone(),
            how: How::Restored,
        }));
    }
    paths.clear();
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
    crate::atomic::write(&full, |file| file.write_all(bytes))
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

/// What sits on disk at `path` when a restore would write a file there, if nothing the recovery commit
/// holds is there to describe.
///
/// The second argument is the entry in the commit the restore backs up with and plans against: for a
/// turn restore the backup commit [`restore`] took, for a preview the head, for the blunt Force plan
/// the `now` commit, for [`restore_paths`] the recovery commit. A path that is **absent** from that
/// tree while something exists on disk is a file git's snapshot left out: ignored by an ignore rule
/// the user added, or over [`crate::store::MAX_FILE_BYTES`] and so written to `info/exclude`.
/// `git checkout` from `before` would then replace bytes no commit in this repository holds. A link
/// is refused on its own: it is never written through, and a link the tree does record holds the
/// link target as its bytes, which is not the contents of the thing it points at.
///
/// Returns the kind of thing on disk (`"a link"`, `"a file excluded from snapshots"`, …) when writing
/// there would not be recoverable, `None` when it is safe (nothing on disk, or a plain file the
/// backup holds).
fn unbacked_file_in_way(work: &Path, path: &str, backed: Option<&Blob>) -> Option<&'static str> {
    let full = work.join(path);
    let meta = match full.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::warn!(
                "could not inspect {}: {e}; refusing to treat it as absent",
                full.display()
            );
            return Some("a path that could not be inspected");
        }
    };
    #[cfg(windows)]
    let linked = std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0;
    #[cfg(not(windows))]
    let linked = meta.is_symlink();
    if linked {
        return Some("a link");
    }
    if !meta.is_file() {
        // A directory is reported earlier as `DirectoryInWay`; anything else (a device, a stray
        // reparse the attribute test missed) cannot be backed up as a file.
        return Some("an object that is not a regular file");
    }
    if backed.is_none() {
        return Some("a file excluded from snapshots");
    }
    None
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

        let shown = store.commit_now("shown", None).unwrap();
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
}
