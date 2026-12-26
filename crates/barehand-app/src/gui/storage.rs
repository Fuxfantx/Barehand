//! Settings inventories and serialized folder operations. Directory walks run off the UI thread.

use super::{
    background::{Snapshot, Worker},
    i18n::t,
};
use barehand_core::{
    CancelToken,
    config::Language,
    session::{SessionStore, load_meta},
};
use barehand_platform::system::free_space;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct Storage {
    pub workspaces: Snapshot<WorkspaceListing>,
    pub trash: Snapshot<Vec<TrashItem>>,
    pending: Option<Worker<Result<Change, String>>>,
    transferring: Option<PathBuf>,
}

pub(super) enum Change {
    MoveReady { source: PathBuf, target: PathBuf },
    Project(PathBuf),
    Cleaned(bool),
    Deleted(Option<String>),
}

impl Storage {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub fn transferring(&self, cwd: &Path) -> bool {
        self.transferring
            .as_deref()
            .is_some_and(|path| crate::same_file_path(path, cwd))
    }

    /// The operation belongs to the window, not the current settings tab. Once a mutation
    /// starts, closing the sheet must neither interrupt it nor lose the completion notice.
    pub fn start(
        &mut self,
        ctx: &egui::Context,
        source: Option<&Path>,
        work: impl FnOnce() -> Result<Change, String> + Send + 'static,
    ) -> std::io::Result<()> {
        if self.busy() {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
        }
        self.pending = Some(Worker::spawn(ctx, "barehand-folders", move |_, tx| {
            let _ = tx.send(work());
        })?);
        self.transferring = source.map(Path::to_path_buf);
        self.invalidate();
        ctx.request_repaint();
        Ok(())
    }

    pub fn poll(&mut self) -> Option<Result<Change, String>> {
        use std::sync::mpsc::TryRecvError;
        let result = match self.pending.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("Folder operation stopped unexpectedly.".into()),
        };
        self.pending = None;
        self.transferring = None;
        // After a write the old rows may offer a destructive action against a retired ID.
        if matches!(result, Ok(Change::Project(_) | Change::Cleaned(_) | Change::Deleted(_))) {
            self.workspaces.clear();
            self.trash.clear();
        } else {
            self.invalidate();
        }
        Some(result)
    }

    /// Re-read both inventories; the old rows stay visible until the new ones land.
    pub fn invalidate(&mut self) {
        self.workspaces.invalidate();
        self.trash.invalidate();
    }
}

pub(super) struct WorkspaceListing {
    pub items: Vec<WorkspaceItem>,
    pub free: Option<u64>,
}

pub(super) struct TrashItem {
    pub id: String,
    title: String,
    detail: String,
}

impl TrashItem {
    pub fn title(&self, language: Language) -> &str {
        if self.title.trim().is_empty() {
            t(language, "Deleted conversation", "已删除的对话")
        } else {
            &self.title
        }
    }
    pub fn detail(&self, language: Language) -> &str {
        if self.detail.is_empty() {
            t(language, "Deleted conversation", "已删除的对话")
        } else {
            &self.detail
        }
    }
}

fn entries(path: &Path) -> std::io::Result<Option<std::fs::ReadDir>> {
    match std::fs::read_dir(path) {
        Ok(entries) => Ok(Some(entries)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn trash_dir(store: &SessionStore) -> PathBuf {
    store.paths().root().join("trash")
}

pub(super) fn collect_trash(store: &SessionStore, cancel: &CancelToken) -> std::io::Result<Vec<TrashItem>> {
    let mut items = Vec::new();
    if cancel.is_cancelled() {
        return Ok(items);
    }
    for entry in entries(&trash_dir(store))?.into_iter().flatten() {
        if cancel.is_cancelled() {
            break;
        }
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        if !barehand_core::paths::is_safe_component(&id) {
            continue;
        }
        let meta = load_meta(&entry.path()).ok();
        let detail = meta
            .as_ref()
            .and_then(|m| {
                m.provider.as_ref().map(|provider| match &m.model {
                    Some(model) => format!("{provider} · {model}"),
                    None => provider.clone(),
                })
            })
            .unwrap_or_default();
        let title = meta.map(|m| m.title).unwrap_or_default();
        items.push(TrashItem { id, title, detail });
    }
    Ok(items)
}

const WORKSPACE_INVENTORY_LIMIT: u64 = 200_000;

pub(super) fn workspace_inventory_with_limit(path: &Path, limit: u64, cancel: &CancelToken) -> (u64, u64, bool) {
    if cancel.is_cancelled() {
        return (0, 0, true);
    }
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut visits = 0u64;
    let mut partial = false;
    let mut folders = vec![path.to_path_buf()];
    // Never follow a workspace root junction/symlink into a user's unrelated tree.
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return (0, 0, true);
    }
    while let Some(folder) = folders.pop() {
        if cancel.is_cancelled() {
            return (bytes, files, true);
        }
        let Ok(entries) = std::fs::read_dir(&folder) else {
            partial = true;
            continue;
        };
        for entry in entries {
            if cancel.is_cancelled() || visits >= limit {
                return (bytes, files, true);
            }
            visits += 1;
            let Ok(entry) = entry else {
                partial = true;
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                partial = true;
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                match entry.metadata() {
                    Ok(meta) => bytes = bytes.saturating_add(meta.len()),
                    Err(_) => partial = true,
                }
                files += 1;
            }
        }
    }
    (bytes, files, partial)
}
struct WorkspaceOwner {
    id: String,
    title: String,
    cwd: String,
    archived: bool,
    trashed: bool,
    project: Option<String>,
}

#[derive(Clone)]
pub(super) struct WorkspaceOpen {
    pub id: String,
    pub archived: bool,
}

pub(super) struct WorkspaceItem {
    pub id: String,
    pub path: PathBuf,
    pub labels: Vec<String>,
    pub owners: usize,
    pub open: Option<WorkspaceOpen>,
    pub bytes: u64,
    pub files: u64,
    pub partial: bool,
    pub can_promote: bool,
}

pub(super) fn collect_workspaces(store: &SessionStore, cancel: &CancelToken) -> std::io::Result<WorkspaceListing> {
    let root = store.paths().root();
    let workspace_root = root.join("conversations");
    // Resolve each distinct folder once per scan. A failed resolution or a redirected folder
    // must not survive a refresh and silently remove an owner from the next listing.
    let mut resolved: HashMap<String, Option<PathBuf>> = HashMap::new();
    let mut owners: Vec<WorkspaceOwner> = Vec::new();
    for meta in store.list_cancellable(cancel) {
        if cancel.is_cancelled() {
            break;
        }
        resolved
            .entry(meta.cwd.clone())
            .or_insert_with(|| Path::new(&meta.cwd).canonicalize().ok());
        owners.push(WorkspaceOwner {
            id: meta.id,
            title: meta.title,
            cwd: meta.cwd,
            archived: meta.archived,
            trashed: false,
            project: meta.project,
        });
    }
    for id in store.trashed() {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(meta) = load_meta(&trash_dir(store).join(&id)) else {
            continue;
        };
        resolved
            .entry(meta.cwd.clone())
            .or_insert_with(|| Path::new(&meta.cwd).canonicalize().ok());
        owners.push(WorkspaceOwner {
            id,
            title: meta.title,
            cwd: meta.cwd,
            archived: false,
            trashed: true,
            project: meta.project,
        });
    }
    let mut items = Vec::new();
    for entry in entries(&workspace_root)?.into_iter().flatten() {
        if cancel.is_cancelled() {
            break;
        }
        let entry = entry?;
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        if !barehand_core::paths::is_safe_component(&id) {
            continue;
        }
        let path = entry.path();
        let own_canonical = path.canonicalize().ok();
        let matched: Vec<_> = owners
            .iter()
            .filter(|owner| {
                owner_matches(
                    &owner.cwd,
                    resolved[&owner.cwd].as_deref(),
                    &id,
                    own_canonical.as_deref(),
                )
            })
            .collect();
        let mut live = matched.iter().filter(|owner| !owner.trashed);
        let open = live
            .next()
            .filter(|_| live.next().is_none())
            .map(|owner| WorkspaceOpen {
                id: owner.id.clone(),
                archived: owner.archived,
            });
        let can_promote = matched.iter().any(|owner| !owner.trashed && owner.project.is_none());
        let labels = matched
            .iter()
            .map(|owner| {
                if owner.title.trim().is_empty() {
                    owner.id.clone()
                } else {
                    owner.title.clone()
                }
            })
            .collect();
        let (bytes, files, partial) = workspace_inventory_with_limit(&path, WORKSPACE_INVENTORY_LIMIT, cancel);
        items.push(WorkspaceItem {
            id,
            path,
            labels,
            owners: matched.len(),
            open,
            bytes,
            files,
            partial,
            can_promote,
        });
    }
    items.sort_by_cached_key(|item| {
        (
            item.labels
                .first()
                .map(|label| label.to_lowercase())
                .unwrap_or_default(),
            item.id.clone(),
        )
    });
    let free = if cancel.is_cancelled() {
        None
    } else {
        free_space(&workspace_root).or_else(|| free_space(root))
    };
    Ok(WorkspaceListing { items, free })
}

/// Same-file ownership: the folder itself, or the same canonical folder. Canonical paths are
/// what the settings inventory compares; without one only the workspace id identifies a folder
/// created by this application, so unrelated user folders are never treated as owned.
fn owner_matches(cwd: &str, owner_canonical: Option<&Path>, id: &str, workspace_canonical: Option<&Path>) -> bool {
    match (owner_canonical, workspace_canonical) {
        (Some(a), Some(b)) => a == b,
        _ => Path::new(cwd)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(id)),
    }
}

/// A destructive action rechecks ownership instead of trusting its earlier UI inventory.
/// Unreadable metadata is not evidence that a workspace is unowned.
pub(super) fn workspace_has_other_owner(
    store: &SessionStore,
    workspace: &Path,
    except_live: Option<&str>,
) -> std::io::Result<bool> {
    let canonical = workspace.canonicalize().ok();
    let id = workspace.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    for (root, live) in [(store.paths().sessions_dir(), true), (trash_dir(store), false)] {
        for entry in entries(&root)?.into_iter().flatten() {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let meta = load_meta(&entry.path()).map_err(std::io::Error::other)?;
            if live && except_live == Some(meta.id.as_str()) {
                continue;
            }
            let owner_canonical = Path::new(&meta.cwd).canonicalize().ok();
            if owner_matches(&meta.cwd, owner_canonical.as_deref(), id, canonical.as_deref()) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn remove_trashed(store: &SessionStore, id: &str) -> std::io::Result<()> {
    if !barehand_core::paths::is_safe_component(id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid conversation ID",
        ));
    }
    remove_directory(&trash_dir(store).join(id))
}

pub(super) fn remove_directory(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Returns false when a live/trash conversation or configured project still owns this folder.
pub(super) fn remove_unowned_workspace(
    store: &SessionStore,
    projects: &[barehand_core::config::Project],
    id: &str,
) -> std::io::Result<bool> {
    if !barehand_core::paths::is_safe_component(id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid workspace ID",
        ));
    }
    let workspace = store.paths().root().join("conversations").join(id);
    if projects.iter().any(|project| {
        let project = Path::new(&project.path);
        crate::folder_is_inside_or_equal(project, &workspace) || crate::folder_is_inside_or_equal(&workspace, project)
    }) || workspace_has_other_owner(store, &workspace, None)?
    {
        return Ok(false);
    }
    remove_directory(&workspace)?;
    Ok(true)
}
#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::{
        config::Project,
        paths::Paths,
        session::{SessionMeta, save_meta},
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "barehand-storage-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn store(&self) -> SessionStore {
            SessionStore::new(Paths::rooted(&self.0))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn folder_jobs_are_serialized_and_committed_rows_cannot_be_reused() {
        let ctx = egui::Context::default();
        let mut storage = Storage::default();
        storage.trash.value = Some(Default::default());
        let (release, wait) = std::sync::mpsc::channel();
        storage
            .start(&ctx, None, move || {
                wait.recv().unwrap();
                Ok(Change::Deleted(None))
            })
            .unwrap();
        assert!(storage.busy());
        assert!(storage.poll().is_none());
        assert!(
            storage
                .start(&ctx, None, || panic!("another mutation overlapped"))
                .is_err()
        );
        assert!(storage.trash.value.is_some());
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while storage.poll().is_none() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(!storage.busy() && storage.trash.value.is_none());
        assert!(storage.trash.needs_load());
    }

    #[test]
    fn directory_only_trees_are_bounded_and_cancelled_reads_stop() {
        let f = Fixture::new();
        for i in 0..30 {
            std::fs::create_dir_all(f.0.join(format!("dir{i}/child"))).unwrap();
        }
        assert_eq!(
            workspace_inventory_with_limit(&f.0, 2, &CancelToken::new()),
            (0, 0, true)
        );
        let cancel = CancelToken::new();
        cancel.cancel();
        assert_eq!(workspace_inventory_with_limit(&f.0, 100, &cancel), (0, 0, true));
        assert_eq!(
            workspace_inventory_with_limit(&f.0, 100, &CancelToken::new()),
            (0, 0, false)
        );
    }

    #[test]
    fn incomplete_inventory_is_never_reported_as_an_empty_complete_folder() {
        let f = Fixture::new();
        assert_eq!(
            workspace_inventory_with_limit(&f.0.join("missing"), 100, &CancelToken::new()),
            (0, 0, true)
        );
    }

    #[test]
    fn trash_failure_does_not_remove_a_workspace_or_claim_success() {
        let f = Fixture::new();
        let store = f.store();
        std::fs::create_dir_all(f.0.join("trash")).unwrap();
        std::fs::write(f.0.join("trash/session"), "not a directory").unwrap();
        std::fs::create_dir_all(f.0.join("conversations/session")).unwrap();
        assert!(remove_trashed(&store, "session").is_err());
        assert!(f.0.join("conversations/session").is_dir());
        assert!(remove_trashed(&store, "../escape").is_err());
        assert!(remove_trashed(&store, "missing").is_ok());
    }

    #[test]
    fn destructive_cleanup_rechecks_owners_projects_and_unreadable_metadata() {
        let f = Fixture::new();
        let store = f.store();
        let workspace = f.0.join("conversations/orphan");
        std::fs::create_dir_all(&workspace).unwrap();
        let meta = SessionMeta {
            id: "owner".into(),
            cwd: workspace.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let owner = f.0.join("sessions/owner");
        std::fs::create_dir_all(&owner).unwrap();
        save_meta(&owner, &meta).unwrap();
        assert!(!remove_unowned_workspace(&store, &[], "orphan").unwrap());
        std::fs::write(owner.join("session.json"), "{").unwrap();
        assert!(remove_unowned_workspace(&store, &[], "orphan").is_err());
        std::fs::remove_dir_all(owner).unwrap();
        let project = Project {
            name: "saved".into(),
            path: workspace.to_string_lossy().into_owned(),
        };
        assert!(!remove_unowned_workspace(&store, &[project], "orphan").unwrap());
        assert!(workspace.is_dir());
        assert!(remove_unowned_workspace(&store, &[], "orphan").unwrap());
        assert!(!workspace.exists());
    }

    #[test]
    fn inventory_preserves_shared_live_and_trash_ownership() {
        let f = Fixture::new();
        let store = f.store();
        let workspace = f.0.join("conversations/shared");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("file.txt"), b"hello").unwrap();
        for (area, id) in [("sessions", "live"), ("trash", "deleted")] {
            let folder = f.0.join(area).join(id);
            std::fs::create_dir_all(&folder).unwrap();
            save_meta(
                &folder,
                &SessionMeta {
                    id: id.into(),
                    cwd: workspace.to_string_lossy().into_owned(),
                    title: id.into(),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let listing = collect_workspaces(&store, &CancelToken::new()).unwrap();
        let item = &listing.items[0];
        assert_eq!((item.owners, item.bytes, item.files), (2, 5, 1));
        assert_eq!(item.open.as_ref().unwrap().id, "live");
        assert!(workspace_has_other_owner(&store, &workspace, Some("live")).unwrap());
        let again = collect_workspaces(&store, &CancelToken::new()).unwrap();
        assert_eq!(again.items[0].owners, 2);
        assert_eq!(again.items[0].labels, item.labels);
        remove_trashed(&store, "deleted").unwrap();
        assert!(!workspace_has_other_owner(&store, &workspace, Some("live")).unwrap());
        assert!(!remove_unowned_workspace(&store, &[], "shared").unwrap());
        assert_eq!(collect_trash(&store, &CancelToken::new()).unwrap().len(), 0);
    }
}
