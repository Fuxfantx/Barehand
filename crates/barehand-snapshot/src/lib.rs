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
use std::sync::Mutex;

/// One process-wide lock around the private snapshot repository. The turn thread writes checkpoints
/// while the workbench reads diffs or restores a turn; git's index lock and `snapshots.json` must not
/// race. A poisoned lock is still taken so one panic does not permanently disable undo.
static IO: Mutex<()> = Mutex::new(());

/// Run `body` with the process-local snapshot lock only. Callers of a shared repository use
/// [`with_repo_io`] so another process cannot write the repository at the same time.
pub fn with_io<R>(body: impl FnOnce() -> R) -> R {
    let _guard = IO.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    body()
}

/// Run `body` with the process-local lock and the repository's cross-process file lock.
///
/// The file lock is the upstream `freehand.lock` (`snapshots.py:117-145`), taken for one snapshot
/// read or write and released before the next model or tool call. A stale `index.lock` is cleared
/// only after the file lock is held. If the OS lock is unavailable the operation still runs under
/// the process-local lock, as upstream does when `fcntl` is missing.
pub fn with_repo_io<R>(repo_dir: &Path, body: impl FnOnce() -> R) -> R {
    let _guard = IO.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let lock = barehand_platform::file_lock::FileLock::exclusive(&repo_dir.join("freehand.lock"));
    if lock.is_ok() {
        let _ = std::fs::remove_file(repo_dir.join("index.lock"));
    }
    let outcome = body();
    drop(lock);
    outcome
}

mod atomic;
pub mod error;
mod env;
pub mod git;
pub mod index;
pub mod patch;
pub mod refname;
pub mod restore;
pub mod store;

pub use error::{Error, Result};
pub use git::{Git, GitVersion, Output as GitOutput, PINS, Target};
pub use index::{Entry, Manifest, Skip, SnapshotId};
pub use patch::{FileStatus, Patch};
pub use refname::{InvalidRefName, Problem as RefNameProblem, RefKind};
pub use restore::{
    Blocked, Change, Conflict, ConflictKind, How, Policy, Restore, preview, restore, restore_paths,
};
pub use store::{Blob, Layout, Snapshot, Status as StoreStatus, Store, Tree, folds_case};

/// The turn loop's normal imports.
pub mod prelude {
    pub use crate::{
        Blocked, Change, Conflict, ConflictKind, Error, Git, How, Manifest, Policy, Restore,
        Result, Snapshot, SnapshotId, Store, Tree, patch, preview, restore as restore_turn,
    };
}
