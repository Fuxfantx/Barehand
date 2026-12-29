//! Manual maintenance of Barehand's private stores. A checkpoint is a complete tree, not a
//! delta: undo needs its exact object id, but never needs to walk through its Git parents.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::git::Scratch;
use crate::store::{DEFAULT_BRANCH, repo_for_workdir};
use crate::{Git, Manifest, SnapshotId, Target};
use barehand_platform::file_lock::FileLock;

#[derive(Default, Debug)]
pub struct TrimReport {
    pub trimmed: usize,
    pub skipped: usize,
}

fn linked(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT, including junctions
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn plain(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) if linked(&meta) => Err(io::Error::other("linked snapshot or session data")),
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Skip busy or unrecognised stores. Never fall back to an unlocked mutation, even if the
/// lock file cannot be opened. Only the store being processed blocks checkpoint writers.
pub fn trim_snapshots(root: &Path) -> io::Result<TrimReport> {
    let mut report = TrimReport::default();
    let stores = root.join("snapshots");
    if plain(&stores)?.is_none() {
        return Ok(report);
    }
    let git = Git::discover()
        .map_err(io::Error::other)?
        .with_timeout(Duration::from_secs(120));
    let mut owners = Owners::new();
    for entry in fs::read_dir(stores)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let repo = entry.path();
        match trim_one(root, &repo, &git, &mut owners) {
            Ok(()) => report.trimmed += 1,
            Err(error) => {
                log::warn!("Skipping snapshot trim for {}: {error}", repo.display());
                report.skipped += 1;
            }
        }
    }
    Ok(report)
}

#[derive(Default)]
struct Live {
    commits: BTreeSet<SnapshotId>,
    ignored: BTreeSet<SnapshotId>,
}

// Session indexes are replaced atomically. Cache only which store an unchanged folder
// belongs to during this pass, never the live IDs: read those under their own store lock.
type Owners = HashMap<PathBuf, (SystemTime, PathBuf)>;

fn live_objects(root: &Path, repo: &Path, owners: &mut Owners) -> io::Result<Live> {
    let mut live = Live::default();
    // A restore from Trash can move a session between the two enumerations. Reject a
    // changing membership rather than inferring that the missing session was deleted.
    let folders = [root.join("sessions"), root.join("trash")];
    let stamps = || {
        folders
            .iter()
            .map(|p| plain(p)?.map(|m| m.modified()).transpose())
            .collect::<io::Result<Vec<_>>>()
    };
    let before = stamps()?;
    for (folder, present) in folders.iter().zip(&before) {
        if present.is_none() {
            continue;
        }
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if linked(&meta) {
                return Err(io::Error::other("linked session folder"));
            }
            if !meta.is_dir() {
                continue;
            }
            let session = entry.path();
            let stamp = meta.modified()?;
            if owners
                .get(&session)
                .is_some_and(|(saved, owner)| *saved == stamp && owner != repo)
            {
                continue;
            }
            let path = session.join("snapshots.json");
            if plain(&path)?.is_none() {
                continue;
            }
            let index = Manifest::load(&path).map_err(io::Error::other)?;
            let work = index
                .workdir
                .as_deref()
                .map(Path::new)
                .filter(|path| path.is_absolute() && !index.is_newer_than_us())
                .ok_or_else(|| io::Error::other("unknown snapshot index"))?;
            let owner = repo_for_workdir(root, work);
            let matches = owner == repo;
            owners.insert(session, (stamp, owner));
            if !matches {
                continue;
            }
            for checkpoint in index.entries {
                live.commits.insert(checkpoint.commit);
                live.commits.extend(checkpoint.end);
                live.ignored.extend(checkpoint.ignored);
            }
        }
    }
    if stamps()? != before {
        return Err(io::Error::other("session list changed"));
    }
    Ok(live)
}

fn trim_one(root: &Path, repo: &Path, git: &Git, owners: &mut Owners) -> io::Result<()> {
    plain(repo)?;
    if plain(&repo.join("workdir"))?.is_none() || plain(&repo.join("HEAD"))?.is_none() {
        return Err(io::Error::other("not a snapshot store"));
    }
    plain(&repo.join("freehand.lock"))?;
    let _gate = crate::IO
        .try_read()
        .map_err(|_| io::Error::other("snapshot I/O busy"))?;
    let _lock = FileLock::try_exclusive(&repo.join("freehand.lock"))?.ok_or_else(|| io::Error::other("store busy"))?;
    // The Git adapter also accepts ordinary work trees. Maintenance must never do so, or
    // follow a redirected object database, linked worktree or nested directory junction.
    if plain(&repo.join(".git"))?.is_some() || plain(&repo.join("commondir"))?.is_some() {
        return Err(io::Error::other("not a private snapshot store"));
    }
    let mut pending = vec![repo.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if linked(&meta) {
                return Err(io::Error::other("linked snapshot data"));
            }
            if meta.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    let marker = fs::read_to_string(repo.join("workdir"))?;
    let work = Path::new(marker.trim_end_matches(['\r', '\n']));
    let branch = format!("refs/heads/{DEFAULT_BRANCH}");
    if !work.is_absolute()
        || repo_for_workdir(root, work) != repo
        || fs::read_to_string(repo.join("HEAD"))?.trim() != format!("ref: {branch}")
        || !fs::read_to_string(repo.join("info/attributes"))?.starts_with("# bh-snap:")
    {
        return Err(io::Error::other("unrecognised snapshot store"));
    }
    let live = live_objects(root, repo, owners)?;
    let target = Target::Store {
        git_dir: repo,
        work_dir: repo,
    };
    let cmd = || git.cmd(target).config("core.hooksPath", "NUL").config("gc.auto", "0");
    let refs = cmd()
        .args(["for-each-ref", "--format=%(refname) %(objectname) %(symref)"])
        .run()
        .map_err(io::Error::other)?;
    refs.require_complete(repo).map_err(io::Error::other)?;
    const PIN: &str = "refs/barehand/";
    let mut updates = String::new();
    let mut needed: BTreeSet<_> = live.commits.union(&live.ignored).map(SnapshotId::as_str).collect();
    let mut reset_index = false;
    for line in refs.text().lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(oid), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(io::Error::other("unexpected snapshot reference"));
        };
        let id = SnapshotId::parse(oid).ok_or_else(|| io::Error::other("invalid snapshot id"))?;
        if name != branch && name.strip_prefix(PIN) != Some(oid) {
            return Err(io::Error::other("foreign reference in snapshot store"));
        }
        if name == branch {
            if live.commits.contains(&id) {
                continue;
            }
            reset_index = true;
        } else if needed.remove(oid) {
            continue;
        }
        updates.push_str(&format!("delete {name} {oid}\n"));
    }
    for oid in needed {
        updates.push_str(&format!("create {PIN}{oid} {oid}\n"));
    }
    // One Git transaction verifies every new object before releasing a stale root. An
    // interrupted run can leave extra objects behind, never an unpinned live checkpoint.
    if !updates.is_empty() {
        let tmp = Scratch::new(repo, "trim").map_err(io::Error::other)?;
        let file = tmp.0.join("refs");
        fs::write(&file, updates)?;
        cmd()
            .args(["update-ref", "--stdin"])
            .stdin(fs::File::open(file)?)
            .run()
            .map_err(io::Error::other)?;
    }
    // Git's shallow boundary cuts obsolete ancestry without rewriting a single checkpoint
    // id, session manifest or project file. Later commits still use ordinary HEAD reuse.
    barehand_core::paths::atomic_write_with(&repo.join("shallow"), |file| {
        for oid in &live.commits {
            writeln!(file, "{oid}")?;
        }
        Ok(())
    })?;
    if reset_index || live.commits.is_empty() {
        cmd().args(["read-tree", "--empty"]).run().map_err(io::Error::other)?;
    }
    cmd()
        .config("gc.reflogExpire", "now")
        .config("gc.reflogExpireUnreachable", "now")
        .config("pack.threads", "2")
        .config("pack.windowMemory", "64m")
        .args(["gc", "--quiet", "--prune=now"])
        .run()
        .map_err(io::Error::other)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Layout, Store};

    fn fixture() -> (Scratch, Store) {
        let root = Scratch::new(&std::env::temp_dir(), "manual-trim").unwrap();
        let work = root.0.join("project");
        fs::create_dir(&work).unwrap();
        let layout = Layout::for_session(root.0.join("sessions/first"), &work);
        let git = Git::discover().unwrap();
        git.cmd(Target::Bare).args(["init", "-q"]).arg(&work).run().unwrap();
        fs::write(work.join("file"), "original").unwrap();
        git.cmd(Target::Project(&work)).args(["add", "file"]).run().unwrap();
        let mut store = Store::with_layout(layout, &work, git);
        store.prepare().unwrap();
        (root, store)
    }

    #[test]
    fn trim_preserves_exact_shared_boundaries_and_ignored_blobs_but_drops_dead_ancestors() {
        let (root, mut store) = fixture();
        let work = store.work_dir().to_owned();
        let index = fs::read(work.join(".git/index")).unwrap();
        let file = work.join("file");
        let dead = store.commit_now("unused", None).unwrap();
        fs::write(work.join(".gitignore"), "ignored\n").unwrap();
        fs::write(work.join("ignored"), "keep").unwrap();
        fs::write(&file, "previous").unwrap();
        let before = store.commit_workdir(1, "old").unwrap().id;
        fs::write(&file, "after").unwrap();
        let end = store.finish_turn(1).unwrap().unwrap();
        let trash = root.0.join("trash/branch");
        fs::create_dir_all(&trash).unwrap();
        fs::copy(store.index_path(), trash.join("snapshots.json")).unwrap();
        store.manifest_mut().truncate_from(1);
        fs::write(&file, "live boundary").unwrap();
        let live = store.commit_workdir(2, "live").unwrap().id;
        let saved = fs::read(store.index_path()).unwrap();
        for _ in 0..2 {
            trim_one(&root.0, store.repo_dir(), store.git(), &mut Owners::new()).unwrap();
            assert!(store.tree(&dead).is_err());
            assert!(store.tree(&before).unwrap().contains("file"));
            assert!(store.tree(&end).unwrap().contains("file"));
            assert!(store.ignored_at(&live).unwrap().was_left_out("ignored"));
            assert_eq!(store.head().unwrap(), live);
            assert_eq!(fs::read(store.index_path()).unwrap(), saved);
            assert_eq!(fs::read(work.join(".git/index")).unwrap(), index);
            assert_eq!(fs::read_to_string(&file).unwrap(), "live boundary");
        }
        fs::remove_file(trash.join("snapshots.json")).unwrap();
        fs::write(&file, "another turn").unwrap();
        let latest = store.finish_turn(2).unwrap().unwrap();
        trim_one(&root.0, store.repo_dir(), store.git(), &mut Owners::new()).unwrap();
        assert!(store.tree(&before).is_err());
        assert_eq!(crate::patch::diff(&store, &live, &latest).unwrap().files.len(), 1);
        assert!(crate::restore(&mut store, 2, crate::Policy::Merge).unwrap().applied());
        assert_eq!(fs::read_to_string(&file).unwrap(), "live boundary");
    }

    #[test]
    fn trim_skips_busy_bad_or_foreign_stores_and_can_reuse_an_empty_store() {
        let (root, mut store) = fixture();
        let before = store.commit_workdir(1, "keep").unwrap().id;
        let lock = FileLock::exclusive(&store.repo_dir().join("freehand.lock")).unwrap();
        assert_eq!(trim_snapshots(&root.0).unwrap().skipped, 1);
        drop(lock);
        fs::write(store.index_path(), b"{").unwrap();
        assert_eq!(trim_snapshots(&root.0).unwrap().skipped, 1);
        store.manifest_mut().entries[0].commit = SnapshotId::parse(&"f".repeat(40)).unwrap();
        store.save().unwrap();
        assert_eq!(trim_snapshots(&root.0).unwrap().skipped, 1);
        assert_eq!(
            store.head().unwrap(),
            before,
            "a failed pin must not release the old HEAD"
        );
        fs::remove_file(store.index_path()).unwrap();
        fs::write(store.repo_dir().join(".git"), "gitdir: elsewhere").unwrap();
        assert_eq!(trim_snapshots(&root.0).unwrap().skipped, 1);
        assert_eq!(store.head().unwrap(), before);
        fs::remove_file(store.repo_dir().join(".git")).unwrap();
        trim_one(&root.0, store.repo_dir(), store.git(), &mut Owners::new()).unwrap();
        assert!(store.tree(&before).is_err());
        store.prepare().unwrap();
        assert!(store.commit_workdir(1, "new").is_ok());
    }
}
