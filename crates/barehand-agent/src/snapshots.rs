//! Per-turn file checkpoints, using the system git and the shared per-work-folder snapshot store.

use std::path::Path;
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use barehand_core::session::ChangedFile;
use barehand_snapshot::{Git, Layout, Store, patch};

static GIT: OnceLock<Result<Git, String>> = OnceLock::new();

fn git() -> Result<Git, String> {
    GIT.get_or_init(|| Git::discover().map_err(|error| error.to_string()))
        .clone()
}

/// Whether `session_dir` already has at least one completed (before-and-after closed) checkpoint.
/// The first turn of a session has none yet; every later turn must keep its undo guarantee.
/// A missing or unreadable list is the first turn.
#[cfg(test)]
pub(crate) fn has_completed_checkpoint(session_dir: &Path, work_dir: &Path) -> bool {
    let layout = Layout::for_session(session_dir, work_dir);
    if !layout.index_path.try_exists().unwrap_or(false) {
        return false;
    }
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let Ok(git) = git() else {
            return false;
        };
        let mut store = Store::with_layout(layout, work_dir, git);
        let _ = store.load();
        store.manifest().entries.iter().any(|entry| entry.end.is_some())
    })
}

/// Remove the newest open record when it is the only orphan; returns whether it changed anything.
fn settle_orphans(store: &mut Store) -> bool {
    let Some(newest) = store.manifest().entries.iter().map(|entry| entry.turn).max() else {
        return false;
    };
    let mut orphan = false;
    for entry in &store.manifest().entries {
        if entry.end.is_none() {
            if entry.turn != newest {
                // Never remove a record that is not the newest: it may be a concurrent turn's checkpoint.
                return false;
            }
            orphan = true;
        }
    }
    if !orphan {
        return false;
    }
    store.manifest_mut().entries.retain(|entry| entry.end.is_some());
    true
}

/// Settle an earlier launch that ended mid-turn: a before-checkpoint was recorded but its turn
/// never closed. Because turn numbers are allocated as the newest record plus one, such a record
/// always belongs to the *latest* recorded turn, a turn that did not finish and so could not be
/// undone anyway. The session's later turns must not inherit it, so it is removed. Called once
/// per session per process; failure is harmless because an orphan only blocks restores of that
/// undone turn.
#[cfg(test)]
pub(crate) fn settle_orphan_checkpoints(session_dir: &Path, work_dir: &Path) {
    let layout = Layout::for_session(session_dir, work_dir);
    if !layout.index_path.try_exists().unwrap_or(false) {
        return;
    }
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let Ok(git) = git() else {
            return;
        };
        let mut store = Store::with_layout(layout, work_dir, git);
        if store.load().is_err() {
            return;
        }
        if settle_orphans(&mut store) {
            let _ = store.save();
        }
    });
}

/// Load the session list once, settle an orphan, decide whether this is still the first turn, and
/// otherwise prepare this turn's before-checkpoint under the same repository lock. `None` means
/// the first checkpoint may overlap the first inference request.
pub(crate) fn open_snapshot(session_dir: &Path, work_dir: &Path, label: &str) -> Result<Option<TurnSnapshot>, String> {
    let layout = Layout::for_session(session_dir, work_dir);
    if !layout.index_path.try_exists().map_err(|error| error.to_string())? {
        return Ok(None);
    }
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let git = git()?;
        let mut store = Store::with_layout(layout, work_dir, git);
        // An unreadable existing index is not evidence that this session is new. In particular
        // do not silently lose the undo guarantee of a later turn after a partial external edit.
        store.load().map_err(|error| error.to_string())?;
        if settle_orphans(&mut store) {
            store.save().map_err(|error| error.to_string())?;
        }
        if !store.manifest().entries.iter().any(|entry| entry.end.is_some()) {
            return Ok(None);
        }
        // `prepare` performs the repository verification and attribute refresh every turn needs,
        // then reloads the same list; the earlier load was only to judge the session's state.
        store.prepare().map_err(|error| error.to_string())?;
        TurnSnapshot::from_prepared(store, label).map(Some)
    })
}

fn same_checkpoint(left: &barehand_snapshot::Entry, right: &barehand_snapshot::Entry) -> bool {
    left.commit == right.commit && left.at == right.at && left.owner == right.owner
}

/// The before-commit and after-commit around one turn.
pub(crate) struct TurnSnapshot {
    store: Store,
    turn: u32,
    label: String,
    /// An asynchronous before-commit may finish after the first journaled message.
    pub(crate) user_ts: Option<f64>,
}

/// What one finished turn changed, ready for a `Changes` journal event.
pub(crate) struct TurnChanges {
    pub files: Vec<ChangedFile>,
    pub label: String,
}

impl TurnSnapshot {
    /// Commit the working folder before the model runs. A failure is reported to the caller and the
    /// turn still runs; a turn that cannot be rewound is degraded, not failed.
    pub(crate) fn begin(session_dir: &Path, work_dir: &Path, label: &str) -> Result<Self, String> {
        let layout = Layout::for_session(session_dir, work_dir);
        let repo = layout.repo_dir.clone();
        barehand_snapshot::with_repo_io(&repo, || {
            let git = git()?;
            let mut store = Store::with_layout(layout, work_dir, git);
            store.prepare().map_err(|error| error.to_string())?;
            Self::from_prepared(store, label)
        })
    }

    fn from_prepared(mut store: Store, label: &str) -> Result<Self, String> {
        let mut turn = 0u32;
        for entry in &store.manifest().entries {
            let next = entry
                .turn
                .checked_add(1)
                .ok_or_else(|| "the checkpoint turn number would overflow".to_owned())?;
            turn = turn.max(next);
        }
        let label: String = label.lines().next().unwrap_or("").trim().chars().take(200).collect();
        store.commit_workdir(turn, &label).map_err(|error| error.to_string())?;
        Ok(Self {
            store,
            turn,
            label,
            user_ts: None,
        })
    }

    /// Reload the list under the repository lock while keeping this turn's original before-entry.
    /// If the disk list lost that entry, restore it exactly (when its commit is still readable) so
    /// finishing this turn does not guess from commit messages. A different entry already using
    /// this turn number, or an unreadable list, is refused rather than overwritten.
    fn reload_holding_own_entry(&mut self) -> Result<(), String> {
        let mut held = std::mem::take(&mut self.store.manifest_mut().entries);
        let index = held
            .iter()
            .rposition(|entry| entry.turn == self.turn)
            .ok_or_else(|| "this turn's checkpoint record is no longer held".to_owned())?;
        let original = held.swap_remove(index);
        drop(held);
        self.store.load().map_err(|error| error.to_string())?;
        match self.store.manifest().entry(self.turn) {
            Some(current) if current.end.is_none() && same_checkpoint(current, &original) => {}
            Some(_) => {
                return Err(format!(
                    "the checkpoint record for turn {} was replaced by another launch; refusing to change it",
                    self.turn
                ));
            }
            None => {
                self.store
                    .cmd(["cat-file", "-e", original.commit.as_str()])
                    .run()
                    .map_err(|error| {
                        format!(
                            "the checkpoint commit for turn {} can no longer be read: {error}",
                            self.turn
                        )
                    })?;
                self.store.manifest_mut().record(original);
            }
        }
        if let Some(ts) = self.user_ts
            && let Some(entry) = self
                .store
                .manifest_mut()
                .entries
                .iter_mut()
                .rfind(|entry| entry.turn == self.turn)
        {
            entry.extra.insert("user_time".into(), ts.into());
        }
        Ok(())
    }

    /// Remove this snapshot's own still-open record, leaving a reused turn number or a closed
    /// record alone. Used when a late first-turn worker or a dropped handle gives up its result.
    pub(crate) fn discard(&mut self) -> bool {
        let repo = self.store.repo_dir().to_path_buf();
        barehand_snapshot::with_repo_io(&repo, || {
            let held = std::mem::take(&mut self.store.manifest_mut().entries);
            let Some(original) = held.iter().rfind(|entry| entry.turn == self.turn) else {
                return false;
            };
            if self.store.load().is_err() {
                return false;
            }
            let own_open = self
                .store
                .manifest()
                .entry(self.turn)
                .is_some_and(|current| current.end.is_none() && same_checkpoint(current, original));
            if !own_open {
                return false;
            }
            self.store
                .manifest_mut()
                .entries
                .retain(|entry| entry.turn != self.turn);
            self.store.save().is_ok()
        })
    }

    /// Commit the after state and diff it against the before commit.
    pub(crate) fn finish(&mut self) -> Result<TurnChanges, String> {
        let repo = self.store.repo_dir().to_path_buf();
        barehand_snapshot::with_repo_io(&repo, || {
            // Another conversation in the same folder may have started or finished a turn since
            // this store loaded its manifest. Re-read it under the repo lock before the
            // read-modify-write, or the cached copy would drop those entries.
            self.reload_holding_own_entry()?;
            let before = self
                .store
                .manifest()
                .entry(self.turn)
                .map(|entry| entry.commit.clone())
                .ok_or_else(|| "the checkpoint record for this turn disappeared".to_owned())?;
            let end = self
                .store
                .finish_turn(self.turn)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "the checkpoint record for this turn disappeared".to_owned())?;
            let files = patch::file_changes(&self.store, &before, &end)
                .map_err(|error| error.to_string())?
                .into_iter()
                .map(|file| ChangedFile {
                    path: file.path,
                    status: file.status.to_string(),
                    added: file.added.min(u32::MAX as u64) as u32,
                    removed: file.deleted.min(u32::MAX as u64) as u32,
                })
                .collect();
            Ok(TurnChanges {
                files,
                label: std::mem::take(&mut self.label),
            })
        })
    }

    /// Close a turn that ran no tool without another Git write. The start commit is also its end.
    pub(crate) fn finish_unchanged(&mut self) -> Result<(), String> {
        let repo = self.store.repo_dir().to_path_buf();
        barehand_snapshot::with_repo_io(&repo, || {
            self.reload_holding_own_entry()?;
            self.store
                .finish_turn_unchanged(self.turn)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "the checkpoint record for this turn disappeared".to_owned())?;
            Ok(())
        })
    }

    /// The turn number this snapshot recorded.
    #[cfg(test)]
    pub(crate) fn turn(&self) -> u32 {
        self.turn
    }
}

/// A first-turn checkpoint prepared while the model is already being asked. The checkpoint is
/// taken on a background thread and waited for (bounded) before the first shell command.
pub(crate) struct BackgroundSnapshot {
    result: mpsc::Receiver<Result<Unclaimed, String>>,
    #[cfg(test)]
    finished: mpsc::Receiver<()>,
}

/// A dropped receiver can race either side of send. In both cases exactly one owner discards
/// the unclaimed record, without joining a Git worker on cancellation or losing a ready result.
struct Unclaimed(Option<TurnSnapshot>);

impl Drop for Unclaimed {
    fn drop(&mut self) {
        if let Some(snapshot) = &mut self.0 {
            snapshot.discard();
        }
    }
}

impl BackgroundSnapshot {
    /// Start the before-checkpoint of `session_dir`'s first turn on a worker thread.
    pub(crate) fn start(session_dir: &Path, work_dir: &Path, label: &str) -> Self {
        let (send, result) = mpsc::sync_channel(1);
        #[cfg(test)]
        let (finish, finished) = mpsc::channel();
        let worker_session = session_dir.to_path_buf();
        let worker_work = work_dir.to_path_buf();
        let worker_label = label.to_owned();
        let _ = thread::Builder::new()
            .name("barehand-checkpoint".into())
            .spawn(move || {
                let entry = TurnSnapshot::begin(&worker_session, &worker_work, &worker_label)
                    .map(|snapshot| Unclaimed(Some(snapshot)));
                let _ = send.send(entry);
                drop(send);
                #[cfg(test)]
                let _ = finish.send(());
            });
        Self {
            result,
            #[cfg(test)]
            finished,
        }
    }

    pub(crate) fn wait(self, budget: Duration) -> Result<TurnSnapshot, String> {
        match self.result.recv_timeout(budget) {
            Ok(Ok(mut entry)) => Ok(entry.0.take().expect("checkpoint consumed only once")),
            Ok(Err(error)) => Err(error),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("the checkpoint worker stopped".into()),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "the file checkpoint was not ready within {}s; this turn cannot be undone",
                budget.as_secs()
            )),
        }
    }

    #[cfg(test)]
    pub(crate) fn discard_and_wait(self, budget: Duration) -> bool {
        drop(self.result);
        self.finished.recv_timeout(budget).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remove_record(session: &Path, work: &Path, turn: u32) {
        let layout = Layout::for_session(session, work);
        let repo = layout.repo_dir.clone();
        barehand_snapshot::with_repo_io(&repo, || {
            let mut store = Store::with_layout(layout, work, git().unwrap());
            store.load().unwrap();
            store.manifest_mut().entries.retain(|entry| entry.turn != turn);
            store.save().unwrap();
        });
    }

    #[test]
    fn a_turn_snapshot_records_file_changes() {
        let root = std::env::temp_dir().join(format!("barehand-turn-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        let mut snapshot = TurnSnapshot::begin(&session, &work, "change a file").unwrap();
        std::fs::write(work.join("tracked.txt"), "two\n").unwrap();
        std::fs::write(work.join("added.txt"), "new\n").unwrap();
        let changes = snapshot.finish().unwrap();
        assert_eq!(changes.label, "change a file");
        assert!(
            changes
                .files
                .iter()
                .any(|file| file.path == "tracked.txt" && file.status == "M")
        );
        assert!(
            changes
                .files
                .iter()
                .any(|file| file.path == "added.txt" && file.status == "A")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_text_only_turn_keeps_its_start_commit_as_the_end() {
        let root = std::env::temp_dir().join(format!("barehand-turn-unchanged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        let mut snapshot = TurnSnapshot::begin(&session, &work, "just answer").unwrap();
        let turn = snapshot.turn;
        // Someone else's edit during a text-only turn is not attributed to this turn.
        std::fs::write(work.join("later.txt"), "mine\n").unwrap();
        snapshot.finish_unchanged().unwrap();
        let entry = snapshot.store.manifest().entry(turn).cloned().unwrap();
        assert_eq!(entry.end.as_ref(), Some(&entry.commit));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn two_sessions_share_the_repository_but_keep_their_turn_lists() {
        let root = std::env::temp_dir().join(format!("barehand-shared-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("work");
        let one = root.join("sessions").join("one");
        let two = root.join("sessions").join("two");
        for dir in [&work, &one, &two] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        let mut first = TurnSnapshot::begin(&one, &work, "first turn").unwrap();
        std::fs::write(work.join("tracked.txt"), "two\n").unwrap();
        first.finish().unwrap();
        let mut second = TurnSnapshot::begin(&two, &work, "second turn").unwrap();
        std::fs::write(work.join("tracked.txt"), "three\n").unwrap();
        second.finish().unwrap();

        let git = git().unwrap();
        let first_layout = Layout::for_session(&one, &work);
        let second_layout = Layout::for_session(&two, &work);
        assert_eq!(first_layout.repo_dir, second_layout.repo_dir);
        assert_ne!(first_layout.index_path, second_layout.index_path);
        let mut first_store = Store::with_layout(first_layout, &work, git.clone());
        first_store.load().unwrap();
        let first_entries = &first_store.manifest().entries;
        assert_eq!(first_entries.len(), 1);
        assert_eq!(first_entries[0].turn, 0);
        assert_eq!(first_entries[0].owner.as_deref(), Some("one"));
        let mut second_store = Store::with_layout(second_layout, &work, git);
        second_store.load().unwrap();
        let second_entries = &second_store.manifest().entries;
        assert_eq!(second_entries.len(), 1);
        assert_eq!(second_entries[0].turn, 0);
        assert_eq!(second_entries[0].owner.as_deref(), Some("two"));
        assert_ne!(first_entries[0].commit, second_entries[0].commit);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn overlapping_turn_snapshots_in_one_session_keep_each_checkpoint() {
        let root = std::env::temp_dir().join(format!("barehand-overlapping-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        // Both stores loaded the manifest before writing; the second begin already added its
        // checkpoint. Finishing them out of order must not write back a stale entry list.
        let mut first = TurnSnapshot::begin(&session, &work, "first").unwrap();
        let mut second = TurnSnapshot::begin(&session, &work, "second").unwrap();
        std::fs::write(work.join("tracked.txt"), "two\n").unwrap();
        first.finish().unwrap();
        second.finish().unwrap();

        let layout = Layout::for_session(&session, &work);
        let mut store = Store::with_layout(layout, &work, git().unwrap());
        store.load().unwrap();
        let entries = &store.manifest().entries;
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.end.is_some()));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_completed_checkpoint_marks_later_turns_and_dropping_a_record_leaves_no_orphan() {
        let root = std::env::temp_dir().join(format!("barehand-completed-snap-{}-a", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        assert!(
            !has_completed_checkpoint(&session, &work),
            "a new session has no completed checkpoint yet"
        );
        let mut first = TurnSnapshot::begin(&session, &work, "first").unwrap();
        assert!(
            !has_completed_checkpoint(&session, &work),
            "a before-checkpoint alone is not an undo guarantee"
        );
        first.finish().unwrap();
        assert!(has_completed_checkpoint(&session, &work));
        let mut second = TurnSnapshot::begin(&session, &work, "second").unwrap();
        assert!(second.discard());
        let layout = Layout::for_session(&session, &work);
        let mut store = Store::with_layout(layout, &work, git().unwrap());
        store.load().unwrap();
        assert_eq!(store.manifest().entries.len(), 1);
        assert!(store.manifest().entries.iter().all(|entry| entry.end.is_some()));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_background_checkpoint_finishes_normally_when_taken_in_time() {
        let root = std::env::temp_dir().join(format!("barehand-bg-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        let pending = BackgroundSnapshot::start(&session, &work, "first turn");
        let mut snapshot = pending
            .wait(Duration::from_secs(120))
            .expect("the checkpoint is ready in time");
        std::fs::write(work.join("tracked.txt"), "two\n").unwrap();
        let changes = snapshot.finish().unwrap();
        assert!(changes.files.iter().any(|file| file.path == "tracked.txt"));
        assert!(has_completed_checkpoint(&session, &work));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_timed_out_background_checkpoint_leaves_no_orphan_record() {
        let root = std::env::temp_dir().join(format!("barehand-bg-timeout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        // Hold the repository so the worker cannot finish before the zero budget expires.
        let layout = Layout::for_session(&session, &work);
        let repo = layout.repo_dir.clone();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = thread::spawn(move || {
            barehand_snapshot::with_repo_io(&repo, || {
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
        });
        held_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the test holds the checkpoint repository");
        {
            let mut pending = BackgroundSnapshot::start(&session, &work, "first turn");
            let finished = std::mem::replace(&mut pending.finished, mpsc::channel().1);
            // A zero budget expires at once; the held worker cannot have finished.
            assert!(pending.wait(Duration::ZERO).is_err());
            release_tx.send(()).unwrap();
            holder.join().unwrap();
            assert!(
                finished.recv_timeout(Duration::from_secs(30)).is_ok(),
                "the discarded worker did not finish its own cleanup"
            );
        }
        // The worker has finished, so no record may stay open.
        let mut store = Store::with_layout(layout, &work, git().unwrap());
        store.load().unwrap();
        assert!(store.manifest().entries.iter().all(|entry| entry.end.is_some()));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_launch_orphan_is_settled_before_the_next_turn() {
        let root = std::env::temp_dir().join(format!("barehand-orphan-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        // A first run that finished, then a second run that armed its checkpoint and died.
        let mut first = TurnSnapshot::begin(&session, &work, "first turn").unwrap();
        first.finish().unwrap();
        let armed = TurnSnapshot::begin(&session, &work, "crashed turn").unwrap();
        let orphan = armed.turn;
        drop(armed);
        // The next launch settles the dead run's open record; the completed one stays.
        settle_orphan_checkpoints(&session, &work);
        let layout = Layout::for_session(&session, &work);
        let mut store = Store::with_layout(layout, &work, git().unwrap());
        store.load().unwrap();
        assert!(store.manifest().entry(orphan).is_none(), "the orphan was removed");
        assert_eq!(store.manifest().entries.len(), 1);
        assert!(store.manifest().entries.iter().all(|entry| entry.end.is_some()));
        // The next turn takes the freed number again.
        let next = TurnSnapshot::begin(&session, &work, "next turn").unwrap();
        assert_eq!(next.turn, orphan);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn consecutive_turns_are_numbered_once_without_gaps() {
        let root = std::env::temp_dir().join(format!("barehand-turn-numbers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        for expected in 0..3u32 {
            let mut snapshot = TurnSnapshot::begin(&session, &work, "numbered").unwrap();
            assert_eq!(snapshot.turn(), expected);
            snapshot.finish_unchanged().unwrap();
        }
        let layout = Layout::for_session(&session, &work);
        let mut store = Store::with_layout(layout, &work, git().unwrap());
        store.load().unwrap();
        assert_eq!(
            store
                .manifest()
                .entries
                .iter()
                .map(|entry| entry.turn)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(store.manifest().entries.iter().all(|entry| entry.end.is_some()));

        // One record already at the largest turn number must fail the next allocation, not wrap.
        let mut extreme = store.manifest().entry(2).unwrap().clone();
        extreme.turn = u32::MAX;
        extreme.end = None;
        store.manifest_mut().record(extreme);
        store.save().unwrap();
        let error = TurnSnapshot::begin(&session, &work, "one too many")
            .err()
            .expect("the overflowing turn must be refused");
        assert!(error.contains("overflow"), "{error}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn two_sessions_with_the_same_turn_and_label_keep_their_own_checkpoints() {
        let root = std::env::temp_dir().join(format!("barehand-same-label-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let one = root.join("one");
        let two = root.join("two");
        let work = root.join("work");
        for dir in [&one, &two, &work] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(work.join("a.txt"), "a\n").unwrap();
        let mut first = TurnSnapshot::begin(&one, &work, "same label").unwrap();
        let turn = first.turn();
        let first_commit = first.store.manifest().entry(turn).unwrap().commit.clone();
        std::fs::write(work.join("b.txt"), "b\n").unwrap();
        let mut second = TurnSnapshot::begin(&two, &work, "same label").unwrap();
        let second_commit = second.store.manifest().entry(second.turn()).unwrap().commit.clone();
        assert_eq!(second.turn(), turn, "each session numbers its own turns");
        assert_ne!(first_commit, second_commit);

        // Losing the first session's record must not make it adopt the second session's commit.
        remove_record(&one, &work, turn);
        first.finish_unchanged().unwrap();
        second.finish_unchanged().unwrap();
        let git = git().unwrap();
        let mut first_store = Store::with_layout(Layout::for_session(&one, &work), &work, git.clone());
        first_store.load().unwrap();
        let first_entry = first_store.manifest().entry(turn).expect("the first turn is closed");
        assert_eq!(first_entry.commit, first_commit);
        assert_eq!(first_entry.end.as_ref(), Some(&first_commit));
        let first_tree = first_store.tree(&first_commit).unwrap();
        assert!(first_tree.files.contains_key("a.txt"));
        assert!(!first_tree.files.contains_key("b.txt"));
        let mut second_store = Store::with_layout(Layout::for_session(&two, &work), &work, git);
        second_store.load().unwrap();
        let second_entry = second_store.manifest().entry(turn).expect("the second turn is closed");
        assert_eq!(second_entry.commit, second_commit);
        assert_eq!(second_entry.end.as_ref(), Some(&second_commit));
        let second_tree = second_store.tree(&second_commit).unwrap();
        assert!(second_tree.files.contains_key("a.txt"));
        assert!(second_tree.files.contains_key("b.txt"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_missing_index_record_is_restored_with_its_original_fields() {
        let root = std::env::temp_dir().join(format!("barehand-missing-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        {
            let big = std::fs::File::create(work.join("big.bin")).unwrap();
            big.set_len(barehand_snapshot::store::MAX_FILE_BYTES + 1).unwrap();
        }
        let mut snapshot = TurnSnapshot::begin(&session, &work, "restore me").unwrap();
        let turn = snapshot.turn();
        let original = snapshot.store.manifest().entry(turn).unwrap().clone();
        assert!(
            !original.skipped.is_empty(),
            "the oversized file is recorded as skipped"
        );
        remove_record(&session, &work, turn);

        std::fs::write(work.join("tracked.txt"), "two\n").unwrap();
        let changes = snapshot.finish().expect("a used turn reports its file changes");
        assert!(
            changes
                .files
                .iter()
                .any(|file| file.path == "tracked.txt" && file.status == "M")
        );
        let layout = Layout::for_session(&session, &work);
        let mut store = Store::with_layout(layout, &work, git().unwrap());
        store.load().unwrap();
        let entry = store.manifest().entry(turn).expect("the held entry was restored");
        assert_eq!(entry.commit, original.commit);
        assert_eq!(entry.owner, original.owner);
        assert_eq!(entry.at, original.at);
        assert_eq!(entry.skipped, original.skipped);
        assert_eq!(entry.label, original.label);
        assert!(entry.end.is_some(), "the restored record is closed for later undo");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_conflicting_index_record_is_not_overwritten() {
        let root = std::env::temp_dir().join(format!("barehand-conflicting-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let other_session = root.join("other");
        let work = root.join("work");
        for dir in [&session, &other_session, &work] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        let mut snapshot = TurnSnapshot::begin(&session, &work, "mine").unwrap();
        let turn = snapshot.turn();
        let other = TurnSnapshot::begin(&other_session, &work, "theirs").unwrap();
        let theirs = other.store.manifest().entry(other.turn()).unwrap().clone();
        assert_ne!(snapshot.store.manifest().entry(turn).unwrap().commit, theirs.commit);

        let layout = Layout::for_session(&session, &work);
        let repo = layout.repo_dir.clone();
        let conflict = theirs.clone();
        barehand_snapshot::with_repo_io(&repo, || {
            let mut store = Store::with_layout(layout, &work, git().unwrap());
            store.load().unwrap();
            store.manifest_mut().entries.retain(|entry| entry.turn != turn);
            store.manifest_mut().record(conflict);
            store.save().unwrap();
        });
        let error = snapshot.finish().err().expect("a conflicting record must be refused");
        assert!(error.contains("replaced"), "{error}");
        let layout = Layout::for_session(&session, &work);
        let mut store = Store::with_layout(layout, &work, git().unwrap());
        store.load().unwrap();
        let entry = store.manifest().entry(turn).expect("the conflicting record stays");
        assert_eq!(entry.commit, theirs.commit);
        assert_eq!(entry.owner, theirs.owner);
        assert_eq!(entry.at, theirs.at);
        assert_eq!(entry.label, "theirs");
        assert!(
            entry.end.is_none(),
            "the conflicting record was not closed or overwritten"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_unreadable_index_is_not_overwritten() {
        let root = std::env::temp_dir().join(format!("barehand-unreadable-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        let mut snapshot = TurnSnapshot::begin(&session, &work, "keep the file").unwrap();
        let index = session.join("snapshots.json");
        let corrupt = b"not a checkpoint list";
        std::fs::write(&index, corrupt).unwrap();
        snapshot.finish_unchanged().unwrap_err();
        assert_eq!(std::fs::read(&index).unwrap(), corrupt);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_stale_snapshot_discard_does_not_remove_a_reused_turn_record() {
        let root = std::env::temp_dir().join(format!("barehand-stale-discard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("session");
        let work = root.join("work");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("tracked.txt"), "one\n").unwrap();
        let mut first = TurnSnapshot::begin(&session, &work, "first").unwrap();
        let turn = first.turn();
        let first_commit = first.store.manifest().entry(turn).unwrap().commit.clone();
        remove_record(&session, &work, turn);
        std::fs::write(work.join("tracked.txt"), "two\n").unwrap();
        let mut second = TurnSnapshot::begin(&session, &work, "second").unwrap();
        assert_eq!(second.turn(), turn, "the next turn reused the freed number");
        let second_commit = second.store.manifest().entry(turn).unwrap().commit.clone();
        assert_ne!(first_commit, second_commit);

        assert!(
            !first.discard(),
            "a stale snapshot must not remove a newer record at the same turn number"
        );
        let layout = Layout::for_session(&session, &work);
        let mut store = Store::with_layout(layout, &work, git().unwrap());
        store.load().unwrap();
        let entry = store.manifest().entry(turn).expect("the reused record survives");
        assert_eq!(entry.commit, second_commit);
        assert_eq!(entry.label, "second");
        assert!(entry.end.is_none());
        second.finish_unchanged().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}
