//! Per-turn file checkpoints, using the system git and the shared per-work-folder snapshot store.

use std::path::Path;
use std::sync::OnceLock;

use barehand_core::session::ChangedFile;
use barehand_snapshot::{Git, Layout, Store, patch};

static GIT: OnceLock<Result<Git, String>> = OnceLock::new();

fn git() -> Result<Git, String> {
    GIT.get_or_init(|| Git::discover().map_err(|error| error.to_string()))
        .clone()
}

/// The before-commit and after-commit around one turn.
pub(crate) struct TurnSnapshot {
    store: Store,
    turn: u32,
    label: String,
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
            let turn = store
                .manifest()
                .entries
                .iter()
                .map(|entry| entry.turn.saturating_add(1))
                .max()
                .unwrap_or(0);
            let label: String = label.lines().next().unwrap_or("").trim().chars().take(200).collect();
            store.commit_workdir(turn, &label).map_err(|error| error.to_string())?;
            Ok(Self { store, turn, label })
        })
    }

    /// Commit the after state and diff it against the before commit.
    pub(crate) fn finish(&mut self) -> Result<Option<TurnChanges>, String> {
        let repo = self.store.repo_dir().to_path_buf();
        barehand_snapshot::with_repo_io(&repo, || {
            // Another conversation in the same folder may have started or finished a turn since
            // this store loaded its manifest. Re-read it under the repo lock before the
            // read-modify-write, or the cached copy would drop those entries.
            self.store.load().map_err(|error| error.to_string())?;
            let before = self.store.manifest().entry(self.turn).map(|entry| entry.commit.clone());
            let end = self.store.finish_turn(self.turn).map_err(|error| error.to_string())?;
            let (Some(before), Some(end)) = (before, end) else {
                return Ok(None);
            };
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
            Ok(Some(TurnChanges {
                files,
                label: self.label.clone(),
            }))
        })
    }

    /// Close a turn that ran no tool without another Git write. The start commit is also its end.
    pub(crate) fn finish_unchanged(&mut self) -> Result<(), String> {
        let repo = self.store.repo_dir().to_path_buf();
        barehand_snapshot::with_repo_io(&repo, || {
            self.store.load().map_err(|error| error.to_string())?;
            self.store
                .finish_turn_unchanged(self.turn)
                .map_err(|error| error.to_string())?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let changes = snapshot.finish().unwrap().unwrap();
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
        let root = std::env::temp_dir().join(format!(
            "barehand-overlapping-snap-{}",
            std::process::id()
        ));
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
}
