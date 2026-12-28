//! `diff(a, b)` — the status/numstat listings and the raw unified diff for a turn pair.
//!
//! The flags mirror upstream's patch call (`_fh/FreeHand-main/src/freehand/snapshots.py:418`):
//!
//! ```python
//! patch = (self._git("diff", "--no-renames", "--no-color", "--no-ext-diff", "--unified=3", commit, to, *spec)
//!          if max_chars else "")
//! cut = len(patch) > max_chars          # :420
//! return {… "patch": patch[:max_chars], "cut": cut}   # :421
//! ```
//!
//! and the two listing calls beside it are `diff --name-status --no-renames -z` (`:408-409`) and
//! `diff --numstat --no-renames -z` (`:411`), with the character cap `max_chars = 400_000` (`:401`).
//!
//! A restore must know that this turn *deleted* one path and *added* another, because those are two
//! different writes. The store therefore asks git with `--no-renames`; a move is reported as a delete
//! plus an add. The Changes tab renders the raw patch and the per-file `added`/`deleted` counts.

use std::collections::BTreeMap;

use crate::error::{Error, Result};
use crate::index::SnapshotId;
use crate::store::Store;

/// Upstream's `max_chars = 400_000` (`snapshots.py:401`), counted in characters rather than bytes because
/// Python slices characters. The cut is reported, never hidden: [`Patch::cut`].
pub const MAX_PATCH_CHARS: usize = 400_000;

/// The flags on the patch call. `--no-textconv` is this crate's addition, and it matters on a default Git
/// for Windows install:
/// `C:\Program Files\Git\etc\gitattributes` maps `*.docx diff=astextplain` (measured with
/// `git check-attr -a -- a.docx`) and the system config gives that driver a `textconv`, so without it a
/// patch of an Office file would show a converted text body instead of the file's bytes.
pub const DIFF_FLAGS: &[&str] = &[
    "--no-renames",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--unified=3",
];

/// What changed between two commits, as listings plus the patch text.
#[derive(Clone, Debug)]
pub struct Patch {
    /// The older commit.
    pub from: SnapshotId,
    /// The newer commit.
    pub to: SnapshotId,
    /// Per-file status and line counts, in `--numstat` order (upstream's `files`, `snapshots.py:410-417`).
    pub files: Vec<FileStatus>,
    /// The unified diff, cut at [`MAX_PATCH_CHARS`].
    pub patch: String,
    /// Whether the patch was cut (`cut`, `snapshots.py:420`).
    pub cut: bool,
    /// Whether git's own output exceeded this command's capture ceiling, which means [`Self::patch`] is a
    /// prefix for a reason unrelated to the character cap.
    pub over_capture_limit: bool,
}

/// One file's row in the changed-files list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStatus {
    /// Repo-relative path, forward slashes, as git printed it.
    pub path: String,
    /// `A` added, `M` modified, `D` deleted, `T` type changed. Never `R`: see the module comment.
    pub status: char,
    /// Lines added, from `--numstat`.
    pub added: u64,
    /// Lines deleted.
    pub deleted: u64,
    /// `--numstat` printed `-` for both counts, which is git's "binary" answer (`snapshots.py:415`).
    pub binary: bool,
}

impl Patch {
    /// Total added lines, preferring the listings (which survive a cut patch) over the parsed hunks.
    #[must_use]
    pub fn added(&self) -> u64 {
        self.files.iter().map(|f| f.added).sum()
    }

    /// Total deleted lines, with the same preference.
    #[must_use]
    pub fn deleted(&self) -> u64 {
        self.files.iter().map(|f| f.deleted).sum()
    }
}

/// Per-file status/counts without generating a unified patch. Turn journaling only needs this
/// summary; materializing changed file bodies there wastes CPU, capture disk and memory.
///
/// A path with status `A` is omitted when the `from` checkpoint left it out because of ignore rules
/// (`from` here is a turn's `before` commit): it existed before the turn, so it was not added by it.
/// Old checkpoints have no such list and are unchanged.
///
/// # Errors
/// Git runner failures or truncated structured listings.
pub fn file_changes(store: &Store, from: &SnapshotId, to: &SnapshotId) -> Result<Vec<FileStatus>> {
    Ok(listed_changes(store, from, to)?.0)
}

/// Keep the path records borrowed from Git's captures until we build the actual result. The flag
/// says whether the unified diff needs a path filter too, not just the summary shown in the UI.
fn listed_changes(store: &Store, from: &SnapshotId, to: &SnapshotId) -> Result<(Vec<FileStatus>, bool)> {
    // `--name-status` and `--numstat` with `-z`, in upstream's order (`snapshots.py:408-417`).
    let status = store
        .cmd([
            "diff",
            "--name-status",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "-z",
            from.as_str(),
            to.as_str(),
            "--",
        ])
        .run()?;
    status.require_complete(store.repo_dir())?;
    let numstat = store
        .cmd([
            "diff",
            "--numstat",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "-z",
            from.as_str(),
            to.as_str(),
            "--",
        ])
        .run()?;
    numstat.require_complete(store.repo_dir())?;
    let invalid_path = |_| Error::Repo {
        path: store.repo_dir().display().to_string(),
        detail: "git diff returned a path that cannot be represented as UTF-8".into(),
    };
    let statuses = parse_name_status(std::str::from_utf8(&status.stdout).map_err(invalid_path)?);
    let mut files = parse_numstat(std::str::from_utf8(&numstat.stdout).map_err(invalid_path)?, &statuses);
    drop(statuses);
    drop(status);
    drop(numstat);
    let total = files.len();
    if files.iter().any(|f| f.status == 'A') {
        let ignored = store.ignored_at(from)?;
        if !ignored.is_empty() {
            files.retain(|f| f.status != 'A' || !ignored.was_left_out(&f.path));
        }
    }
    let filtered = files.len() != total;
    Ok((files, filtered))
}

/// Diff two commits, including a bounded unified patch for the Changes view.
///
/// # Errors
/// Git runner failures or truncated structured listings.
pub fn diff(store: &Store, from: &SnapshotId, to: &SnapshotId) -> Result<Patch> {
    let (files, filtered) = listed_changes(store, from, to)?;
    let mut pending = files.as_slice();
    let mut patch = String::new();
    let mut over_capture_limit = false;
    let mut cut = false;
    while !pending.is_empty() {
        let mut cmd = store
            .cmd(["diff"])
            .args(DIFF_FLAGS)
            .args([from.as_str(), to.as_str(), "--"]);
        if filtered {
            // An ignored file that became visible during the turn must not appear in raw patch
            // text when it was deliberately omitted from the changed-files listing.
            let count = crate::store::path_batch_len(pending.iter().map(|f| f.path.as_str()));
            let (batch, rest) = pending.split_at(count);
            cmd = cmd.args(batch.iter().map(|f| format!(":(literal){}", f.path)));
            pending = rest;
        } else {
            pending = &[];
        }
        // Four UTF-8 bytes per character covers the displayed prefix without retaining 64 MiB.
        let out = cmd.stdout_limit((MAX_PATCH_CHARS * 4 - patch.len()) as u64).run()?;
        over_capture_limit = out.over_limit;
        let body = String::from_utf8(out.stdout).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        if patch.is_empty() {
            patch = body;
        } else {
            patch.push_str(&body);
        }
        if truncate_chars(&mut patch, MAX_PATCH_CHARS) || over_capture_limit {
            cut = true;
            break;
        }
    }
    Ok(Patch {
        from: from.clone(),
        to: to.clone(),
        files,
        patch,
        cut,
        over_capture_limit,
    })
}

// Locate the UTF-8 boundary without allocating Vec<char> for the entire captured patch.
fn truncate_chars(text: &mut String, limit: usize) -> bool {
    if let Some((end, _)) = text.char_indices().nth(limit) {
        text.truncate(end);
        true
    } else {
        false
    }
}

/// The change from a turn's checkpoint to the files as they are now: the caller commits the folder first
/// (upstream's `to = to or self._commit("now")`, `snapshots.py:407`) and diffs against that id, so this
/// crate never has to invent a separate "worktree vs commit" diff path.
///
/// # Errors
/// As [`Store::commit_now`], then as [`diff`].
pub fn diff_against_workdir(store: &mut Store, from: &SnapshotId) -> Result<Patch> {
    let now = store.commit_now("diff", Some(from))?;
    diff(store, from, &now)
}

/// The patch between two recorded turns, resolving the turn numbers through `snapshots.json`.
///
/// # Errors
/// [`crate::error::Error::NoSnapshot`] when either turn was never checkpointed, then as [`diff`].
pub fn diff_turns(store: &mut Store, turn_a: u32, turn_b: u32) -> Result<Patch> {
    let a = store
        .manifest()
        .entry(turn_a)
        .map(|e| e.commit.clone())
        .ok_or(crate::error::Error::NoSnapshot { turn: turn_a })?;
    let b = if let Some(e) = store.manifest().entry(turn_b) {
        e.commit.clone()
    } else {
        // The live folder is the sensible reading of "the later turn" when that turn never ran.
        return diff_against_workdir(store, &a);
    };
    diff(store, &a, &b)
}

/// `git diff --name-status --no-renames -z` fields: a flat `status NUL path NUL …` list
/// (`snapshots.py:424-426` pairs them the same way).
fn parse_name_status(list: &str) -> BTreeMap<&str, char> {
    let mut out = BTreeMap::new();
    let mut fields = list.split_terminator('\0');
    while let (Some(field), Some(path)) = (fields.next(), fields.next()) {
        // A score-suffixed status (`R100`) cannot appear because renames are off, but the digit tail is
        // dropped anyway so a caller that turns them on does not mis-key the map.
        let letter = field.chars().next().unwrap_or('M');
        out.insert(path, letter);
    }
    out
}

/// `git diff --numstat --no-renames -z` records: `added TAB deleted TAB path`
/// (`snapshots.py:412-413`).
fn parse_numstat(list: &str, statuses: &BTreeMap<&str, char>) -> Vec<FileStatus> {
    let mut out = Vec::with_capacity(statuses.len());
    for row in list.split_terminator('\0') {
        // The second split must take the *remainder*. Splitting the first field again yields nothing,
        // which is how every listing came back empty while the patch text was fine — the shape is
        // asserted in `tests below` because git gives no error for it.
        let Some((added, rest)) = row.split_once('\t') else {
            continue;
        };
        let Some((deleted, path)) = rest.split_once('\t') else {
            continue;
        };
        out.push(FileStatus {
            path: path.to_string(),
            status: *statuses.get(path).unwrap_or(&'M'),
            added: added.parse().unwrap_or(0),
            deleted: deleted.parse().unwrap_or(0),
            binary: added == "-" && deleted == "-",
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_counts_characters_not_bytes_and_reports_exact_limits() {
        for (input, limit, expected, cut) in [
            ("", 0, "", false),
            ("abc", 0, "", true),
            ("abc", 3, "abc", false),
            ("abc", 4, "abc", false),
            ("a\u{4e16}\u{1f600}z", 3, "a\u{4e16}\u{1f600}", true),
        ] {
            let mut text = input.to_owned();
            assert_eq!(truncate_chars(&mut text, limit), cut);
            assert_eq!(text, expected);
        }
    }

    /// Exactly the bytes measured from `git 2.56.0.windows.4` on a rename-shaped change.
    #[test]
    fn name_status_and_numstat_pair_up_the_measured_records() {
        let statuses = parse_name_status("A\0new.txt\0D\0old.txt\0");
        assert_eq!(statuses.get("new.txt"), Some(&'A'));
        assert_eq!(statuses.get("old.txt"), Some(&'D'));
        let files = parse_numstat("2\t0\tnew.txt\x000\t2\told.txt\0", &statuses);
        assert_eq!(files.len(), 2, "the listing must not come back empty: {files:?}");
        assert_eq!(
            files[0],
            FileStatus {
                path: "new.txt".into(),
                status: 'A',
                added: 2,
                deleted: 0,
                binary: false,
            }
        );
        assert_eq!(files[1].status, 'D');
        assert_eq!((files[1].added, files[1].deleted), (0, 2));
    }

    #[test]
    fn a_binary_row_is_dash_dash_and_keeps_its_status() {
        let statuses = parse_name_status("M\0logo.png\0");
        let files = parse_numstat("-\t-\tlogo.png\0", &statuses);
        assert_eq!(files.len(), 1);
        let f = &files[0];
        assert!(f.binary);
        assert_eq!((f.added, f.deleted), (0, 0));
        assert_eq!(f.status, 'M');
    }

    #[test]
    fn a_path_containing_tabs_and_spaces_is_not_invented() {
        // With `-z` git prints `added TAB deleted TAB path` unquoted; `split_once` takes the
        // remainder after the second tab, so spaces (and tabs, on volumes that allow them) in
        // the path stay intact.
        let statuses = parse_name_status("M\0two words.txt\0");
        let files = parse_numstat("1\t1\ttwo words.txt\0", &statuses);
        assert_eq!(files[0].path, "two words.txt");
        assert_eq!(files[0].status, 'M');
    }

    #[test]
    fn ragged_records_are_skipped_rather_than_guessed() {
        let empty = BTreeMap::new();
        assert!(parse_numstat("no tabs here\0", &empty).is_empty());
        assert!(parse_numstat("1\tonly-one-tab\0", &empty).is_empty());
        // A trailing status with no path leaves the map as it was.
        assert!(parse_name_status("A\0").is_empty());
        assert!(parse_name_status("").is_empty());
    }
}
