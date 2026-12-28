//! Per-turn file checkpoints over the system git, used by the Changes tab and the agent's `Changes`
//! journal event.
//!
//! Before each turn the conversation's working folder is committed into a private repository shared by
//! sessions in that folder, with the session's own
//! `<session>/snapshots.json` turn list. After the turn a second commit closes the boundary. A turn is
//! then a commit range; a restore is a three-way merge between the files now, the files at the turn's
//! end and the files at its start, which lets a hand edit survive when the agent's edit is taken back.
//!
//! ```text
//! Store::prepare()                 create/verify the private repository and borrow project objects
//! Store::commit_workdir(turn)      before the turn runs  -> Snapshot { id, skipped, files, bytes }
//! Store::finish_turn(turn)         after the turn ran     -> the end boundary a merge needs
//! patch::diff(store, a, b)         statuses, line counts and the raw unified diff
//! restore::restore(store, turn, Policy::Merge)  Clean | Merged { conflicts } | Blocked { reason }
//! ```
//!
//! The port follows the upstream `snapshots.py` design. See `docs/user-guide.md` for the user-facing
//! behaviour of the Changes tab and undo policies.

#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::RwLock;

/// A process-wide reader/writer gate around snapshot I/O. The turn thread writes checkpoints while
/// the workbench reads diffs or restores a turn; git's index lock and `snapshots.json` must not
/// race. [`with_repo_io`] operations share the read side, so different repositories still run
/// concurrently, while [`with_io`] takes the write side and excludes every repository operation.
/// A poisoned lock is still taken so one panic does not permanently disable undo.
static IO: RwLock<()> = RwLock::new(());

/// Run `body` with the exclusive process-wide snapshot lock. Callers of a shared repository use
/// [`with_repo_io`] so another process cannot write the repository at the same time.
///
/// Neither this function nor [`with_repo_io`] may be nested inside the other: the gate is not
/// re-entrant, and a repository operation also holds a non-re-entrant file lock.
pub fn with_io<R>(body: impl FnOnce() -> R) -> R {
    let _guard = IO.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    body()
}

/// Run `body` with the shared process-wide gate and the repository's cross-process file lock.
///
/// The file lock is the upstream `freehand.lock` (`snapshots.py:117-145`), taken for one snapshot
/// read or write and released before the next model or tool call. A stale `index.lock` is cleared
/// only after the file lock is held. The same OS lock also serialises handles in one process:
/// `LockFileEx` blocks a second handle on the same repository, so no separate per-repository
/// mutex is needed. Different repositories take different files, so they run concurrently. If
/// the file lock cannot be opened, exclude *all* local operations, including those that did
/// acquire a file lock. In this case we cannot assume another process's index lock is stale.
pub fn with_repo_io<R>(repo_dir: &Path, body: impl FnOnce() -> R) -> R {
    let guard = IO.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Ok(_lock) = barehand_platform::file_lock::FileLock::exclusive(&repo_dir.join("freehand.lock")) else {
        drop(guard);
        return with_io(body);
    };
    let _ = std::fs::remove_file(repo_dir.join("index.lock"));
    body()
}

mod atomic;
mod env;
pub mod error;
pub mod git;
pub mod index;
pub mod patch;
pub mod refname;
pub mod restore;
pub mod store;
mod trim;

pub use error::{Error, Result};
pub use git::{Git, GitVersion, Output as GitOutput, PINS, Target};
pub use index::{Entry, Manifest, Skip, SnapshotId};
pub use patch::{FileStatus, Patch};
pub use refname::{InvalidRefName, Problem as RefNameProblem, RefKind};
pub use restore::{Blocked, Change, Conflict, ConflictKind, How, Policy, Restore, preview, restore, restore_paths};
pub use store::{Blob, IgnoredPaths, Layout, Snapshot, Status as StoreStatus, Store, Tree, folds_case};
pub use trim::{TrimReport, trim_snapshots};

/// The turn loop's normal imports.
pub mod prelude {
    pub use crate::{
        Blocked, Change, Conflict, ConflictKind, Error, Git, How, Manifest, Policy, Restore, Result, Snapshot,
        SnapshotId, Store, Tree, patch, preview, restore as restore_turn,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;

    /// The locking tests share one process-wide gate; running them concurrently would make a
    /// pending `with_io` writer block a reader another test is waiting for. Serialise only these
    /// tests here; the rest of the suite never enters the gates.
    static LOCK_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serialise_lock_tests() -> std::sync::MutexGuard<'static, ()> {
        LOCK_TESTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn temporary_repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "barehand-repo-lock-{}-{name}-{}",
            std::process::id(),
            crate::git::next_seq()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn one_repository_serialises_its_own_operations() {
        let _serial = serialise_lock_tests();
        let first_repo = temporary_repo("same-first");
        let second_repo = first_repo.clone();
        let cleanup = first_repo.clone();
        let (first_entered_tx, first_entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first = std::thread::spawn(move || {
            with_repo_io(&first_repo, || {
                first_entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
        });
        first_entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("first holder entered");

        let (second_entered_tx, second_entered_rx) = mpsc::channel();
        let second = std::thread::spawn(move || {
            with_repo_io(&second_repo, || {
                second_entered_tx.send(()).unwrap();
            });
        });
        assert!(
            second_entered_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "a second operation on the same repository must wait for the first"
        );
        release_tx.send(()).unwrap();
        second_entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("second holder ran after release");
        first.join().unwrap();
        second.join().unwrap();
        let _ = std::fs::remove_dir_all(cleanup);
    }

    #[test]
    fn different_repositories_do_not_block_each_other() {
        let _serial = serialise_lock_tests();
        let first_repo = temporary_repo("different-first");
        let second_repo = temporary_repo("different-second");
        let cleanup = second_repo.clone();
        let held_repo = first_repo.clone();
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first = std::thread::spawn(move || {
            with_repo_io(&held_repo, || {
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
        });
        held_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("first repository is held");

        let (second_entered_tx, second_entered_rx) = mpsc::channel();
        let second = std::thread::spawn(move || {
            with_repo_io(&second_repo, || {
                second_entered_tx.send(()).unwrap();
            });
        });
        second_entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("a checkpoint in another repository must not be blocked by the held one");
        release_tx.send(()).unwrap();
        first.join().unwrap();
        second.join().unwrap();
        let _ = std::fs::remove_dir_all(first_repo);
        let _ = std::fs::remove_dir_all(cleanup);
    }

    #[test]
    fn unavailable_file_lock_excludes_normal_local_operations_and_leaves_the_index_lock_alone() {
        let _serial = serialise_lock_tests();
        let repo = temporary_repo("no-lock");
        std::fs::create_dir(repo.join("freehand.lock")).unwrap();
        std::fs::write(repo.join("index.lock"), "busy").unwrap();
        with_repo_io(&repo, || {
            assert!(matches!(IO.try_read(), Err(std::sync::TryLockError::WouldBlock)));
            assert_eq!(std::fs::read_to_string(repo.join("index.lock")).unwrap(), "busy");
        });
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn exclusive_io_excludes_repository_operations() {
        let _serial = serialise_lock_tests();
        let repo = temporary_repo("exclusive-io");
        let cleanup = repo.clone();
        let (exclusive_tx, exclusive_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let exclusive = std::thread::spawn(move || {
            with_io(|| {
                exclusive_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
        });
        exclusive_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the exclusive operation entered");

        let (repo_entered_tx, repo_entered_rx) = mpsc::channel();
        let repo_op = std::thread::spawn(move || {
            with_repo_io(&repo, || {
                repo_entered_tx.send(()).unwrap();
            });
        });
        assert!(
            repo_entered_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "a repository operation must wait while with_io holds the exclusive gate"
        );
        release_tx.send(()).unwrap();
        repo_entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the repository operation ran after with_io released");
        exclusive.join().unwrap();
        repo_op.join().unwrap();
        let _ = std::fs::remove_dir_all(cleanup);
    }
}
