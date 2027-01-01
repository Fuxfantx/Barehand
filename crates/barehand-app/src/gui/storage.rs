//! Settings inventories and serialized folder operations. Directory walks run off the UI thread.

use super::{
    background::{Snapshot, Worker},
    i18n::t,
};
use barehand_core::{
    CancelToken,
    config::Language,
    paths::{entries, retry_file_busy},
    session::{SessionMeta, SessionStore, load_meta},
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
    Restored(Box<barehand_core::session::SessionMeta>),
    Trimmed(barehand_snapshot::TrimReport),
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
        Some(result)
    }

    // Invalidate before the write, never scan through it. A pending snapshot is
    // paint-only: the next successful read publishes the new rows and actions together.
    pub fn refresh_trash(&mut self, ctx: &egui::Context, store: &SessionStore) {
        if !self.busy() && self.trash.needs_load() {
            let store = store.clone();
            self.trash.update(ctx, move |_, cancel| collect_trash(&store, cancel));
        }
    }

    pub fn refresh_workspaces(&mut self, ctx: &egui::Context, store: &SessionStore) {
        if !self.busy() && self.workspaces.needs_load() {
            let store = store.clone();
            self.workspaces
                .update(ctx, move |_, cancel| collect_workspaces(&store, cancel));
        }
    }

    /// Re-read both inventories; the old rows stay visible until the new ones land.
    pub fn invalidate(&mut self) {
        self.workspaces.invalidate();
        self.trash.invalidate();
    }
}

pub(super) struct WorkspaceListing {
    pub items: Vec<WorkspaceItem>,
    pub snapshot_bytes: u64,
    pub partial: bool,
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

pub(super) fn collect_trash(store: &SessionStore, cancel: &CancelToken) -> std::io::Result<Vec<TrashItem>> {
    let mut items = Vec::new();
    if cancel.is_cancelled() {
        return Ok(items);
    }
    for entry in entries(&store.paths().trash_dir())? {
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

/// Index folders once, then assign each conversation to its folder. Live rows precede Trash
/// so a single live owner stays openable even when older branches are in Trash.
fn bind_workspace_owners(
    store: &SessionStore,
    items: &mut [WorkspaceItem],
    cancel: &CancelToken,
) -> std::io::Result<()> {
    if items.is_empty() || cancel.is_cancelled() {
        return Ok(());
    }
    let mut by_path = HashMap::with_capacity(items.len());
    let mut by_name = HashMap::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let canonical = item.path.canonicalize().ok();
        by_name.insert(item.id.to_ascii_lowercase(), (i, canonical.is_some()));
        if let Some(path) = canonical {
            by_path.insert(path, i);
        }
    }
    let all_resolved = by_path.len() == items.len();
    let mut resolved = HashMap::new();
    let mut bind = |meta: SessionMeta, trashed: bool| {
        let Some(index) = *resolved.entry(meta.cwd).or_insert_with_key(|cwd| {
            let path = Path::new(cwd);
            let canonical = path.canonicalize().ok();
            if let Some(index) = canonical
                .as_deref()
                .and_then(|p| p.ancestors().find_map(|p| by_path.get(p)))
            {
                return Some(*index);
            }
            // Do not match two different resolved folders just because they have the same name.
            if all_resolved && canonical.is_some() {
                return None;
            }
            path.ancestors().find_map(|ancestor| {
                let name = ancestor.file_name()?.to_str()?.to_ascii_lowercase();
                let &(i, known) = by_name.get(&name)?;
                (!known || canonical.is_none()).then_some(i)
            })
        }) else {
            return;
        };
        let item = &mut items[index];
        if !trashed {
            item.can_promote |= meta.project.is_none();
            item.open = (item.owners == 0).then(|| WorkspaceOpen {
                id: meta.id.clone(),
                archived: meta.archived,
            });
        }
        item.labels.push(if meta.title.trim().is_empty() {
            meta.id
        } else {
            meta.title
        });
        item.owners += 1;
    };
    store
        .visit_metadata(Some(cancel), |meta| bind(meta, false))
        .map_err(std::io::Error::other)?;
    store
        .visit_trash(cancel, |meta| bind(meta, true))
        .map_err(std::io::Error::other)
}

pub(super) fn collect_workspaces(store: &SessionStore, cancel: &CancelToken) -> std::io::Result<WorkspaceListing> {
    let root = store.paths().root();
    let workspace_root = root.join("conversations");
    let mut items = Vec::new();
    for entry in entries(&workspace_root)? {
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
        let (bytes, files, partial) = workspace_inventory_with_limit(&path, WORKSPACE_INVENTORY_LIMIT, cancel);
        items.push(WorkspaceItem {
            id,
            path,
            labels: Vec::new(),
            owners: 0,
            open: None,
            bytes,
            files,
            partial,
            can_promote: false,
        });
    }
    bind_workspace_owners(store, &mut items, cancel)?;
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
    // One shared store can serve several conversations, including projects outside the
    // managed workspaces. Count it once, even when the workspace list is empty.
    let snapshots = root.join("snapshots");
    let (snapshot_bytes, _, partial) = match snapshots.try_exists() {
        Ok(false) => (0, 0, false),
        _ => workspace_inventory_with_limit(&snapshots, WORKSPACE_INVENTORY_LIMIT, cancel),
    };
    Ok(WorkspaceListing {
        partial: partial || items.iter().any(|item| item.partial),
        items,
        snapshot_bytes,
        free,
    })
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
    for (root, live) in [(store.paths().sessions_dir(), true), (store.paths().trash_dir(), false)] {
        for entry in entries(&root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let meta = load_meta(&entry.path()).map_err(std::io::Error::other)?;
            if live && except_live == Some(meta.id.as_str()) {
                continue;
            }
            let cwd = Path::new(&meta.cwd);
            // A child folder is removed along with the root. If it is offline, err on the side
            // of keeping the workspace, including when a path component has changed casing.
            let owned = match (cwd.canonicalize(), canonical.as_deref()) {
                (Ok(owner), Some(root)) => owner.starts_with(root),
                _ => cwd
                    .ancestors()
                    .any(|p| p.file_name().is_some_and(|name| name.eq_ignore_ascii_case(id))),
            };
            if owned {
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
    remove_directory(&store.paths().trash_dir().join(id))
}

pub(super) fn remove_directory(path: &Path) -> std::io::Result<()> {
    match retry_file_busy(|| std::fs::remove_dir_all(path)) {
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
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    for path in workspace.ancestors().take(2) {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        }
    }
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

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            Self(crate::test_support::temp_dir("storage"))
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
        assert!(!storage.busy() && storage.trash.value.is_some());
        assert!(storage.trash.pending());
        assert!(storage.trash.needs_load());
    }

    #[test]
    fn space_used_counts_private_stores_once_without_counting_project_files() {
        let f = Fixture::new();
        let store = f.store();
        let cancel = CancelToken::new();
        let listing = collect_workspaces(&store, &cancel).unwrap();
        assert_eq!((listing.snapshot_bytes, listing.partial), (0, false));
        let repo = f.0.join("snapshots/shared");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("example"), b"12345").unwrap();
        std::fs::write(f.0.join("outside"), b"not counted").unwrap();
        let listing = collect_workspaces(&store, &cancel).unwrap();
        assert!(listing.items.is_empty());
        assert_eq!((listing.snapshot_bytes, listing.partial), (5, false));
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
    fn permanent_delete_waits_for_a_reader_and_preserves_shared_workspaces() {
        use std::os::windows::fs::OpenOptionsExt;
        let f = Fixture::new();
        let store = f.store();
        let meta = store.create("C:/work").unwrap();
        let id = &meta.id;
        store.trash(id).unwrap();
        let folder = store.paths().trash_dir().join(id);
        let workspace = f.0.join("conversations").join(id);
        std::fs::create_dir_all(&workspace).unwrap();
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(folder.join("session.json"))
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(reader);
        });
        remove_trashed(&store, id).unwrap();
        release.join().unwrap();
        assert!(!folder.exists());
        assert!(workspace.is_dir());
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
    fn a_subfolder_owner_protects_the_workspace_but_a_same_named_external_folder_does_not() {
        let f = Fixture::new();
        let store = f.store();
        let root = f.0.join("conversations/owned");
        let child = root.join("sub");
        let other = f.0.join("elsewhere/owned");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        store.create(&other.to_string_lossy()).unwrap();
        let session = store.create(&child.to_string_lossy()).unwrap();
        let listing = collect_workspaces(&store, &CancelToken::new()).unwrap();
        assert_eq!(listing.items[0].owners, 1);
        assert_eq!(listing.items[0].open.as_ref().unwrap().id, session.id);
        assert!(!remove_unowned_workspace(&store, &[], "owned").unwrap());
        std::fs::remove_dir(&child).unwrap();
        assert_eq!(
            collect_workspaces(&store, &CancelToken::new()).unwrap().items[0].owners,
            1
        );
        assert!(!remove_unowned_workspace(&store, &[], "owned").unwrap());
        store.trash(&session.id).unwrap();
        assert!(!remove_unowned_workspace(&store, &[], "owned").unwrap());
        remove_trashed(&store, &session.id).unwrap();
        assert!(remove_unowned_workspace(&store, &[], "owned").unwrap());
        assert!(other.is_dir());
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
