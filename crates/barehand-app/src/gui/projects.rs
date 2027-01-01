//! Probe project folders off the UI thread. An explicit choice may still be
//! added to the menu after navigation, but must not replace a newer view.

use super::{App, Context, Language, Path, PathBuf, Project, ToastMark};
use crate::gui::background::Worker;
use crate::gui::search::contains_lower;
use crate::ui_state::UiState;
use std::collections::HashMap;

/// Lexical lookup for display only. `Path` handles separators and `.` components;
/// never canonicalize an offline project on the UI thread.
#[derive(Default)]
pub(super) struct FolderIndex<T> {
    paths: HashMap<PathBuf, T>,
    legacy: HashMap<String, (usize, T)>,
}

impl<T: Copy> FolderIndex<T> {
    pub fn new<'a>(projects: &'a [Project], mut value: impl FnMut(usize, &'a Project) -> T) -> Self {
        let mut paths = HashMap::with_capacity(projects.len());
        let mut legacy = HashMap::new();
        for (i, project) in projects.iter().enumerate() {
            let item = value(i, project);
            let path = project.path.trim();
            if !path.is_empty() {
                paths.insert(PathBuf::from(path.to_ascii_lowercase()), item);
            }
            // Sessions predating cwd only have a project label. Keep the same
            // tie break as the one-off display_project_index lookup.
            let len = path.trim_end_matches(['/', '\\']).len();
            if legacy.get(&project.name).is_none_or(|&(old, _)| len >= old) {
                legacy.insert(project.name.clone(), (len, item));
            }
        }
        Self { paths, legacy }
    }

    pub fn session(&self, meta: &super::SessionMeta) -> Option<T> {
        let cwd = meta.cwd.trim();
        if cwd.is_empty() {
            return self.legacy.get(meta.project.as_deref()?).map(|&(_, item)| item);
        }
        if self.paths.is_empty() {
            return None;
        }
        let key = cwd
            .bytes()
            .any(|b| b.is_ascii_uppercase())
            .then(|| cwd.to_ascii_lowercase());
        for parent in Path::new(key.as_deref().unwrap_or(cwd)).ancestors() {
            if parent.ends_with("..") {
                break;
            }
            if let Some(item) = self.paths.get(parent) {
                return Some(*item);
            }
        }
        None
    }
}

/// Resolve alias and folder matches once per project per query, not once per session.
/// A hidden alias remains searchable without reintroducing a removed project.
pub(super) fn search_names<'a>(projects: &'a [Project], ui: &'a UiState, query: &str) -> FolderIndex<(&'a str, bool)> {
    let label = |name: &'a str, folder: &str| {
        (
            name,
            contains_lower(name, query) || contains_lower(crate::file_label(folder), query),
        )
    };
    let mut names = FolderIndex::new(projects, |_, p| label(ui.project_label(p), &p.path));
    for (folder, name) in &ui.project_names {
        if !folder.trim().is_empty() {
            names
                .paths
                .entry(PathBuf::from(folder.trim().to_ascii_lowercase()))
                .or_insert_with(|| label(name, folder));
        }
    }
    names
}

pub(super) fn by_path<'a>(projects: &'a [Project], path: &str) -> Option<&'a Project> {
    let folder = Path::new(path);
    if !folder.is_absolute() {
        return None;
    }
    projects.iter().find(|p| Path::new(&p.path) == folder)
}

impl UiState {
    pub(super) fn project_label<'a>(&'a self, project: &'a Project) -> &'a str {
        self.project_names.get(&project.path).unwrap_or(&project.name)
    }

    pub(super) fn matches_project(&self, project: &Project, query: &str) -> bool {
        contains_lower(self.project_label(project), query) || contains_lower(crate::file_label(&project.path), query)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProjectAction {
    Add,
    Open,
    Promote,
}

pub(super) struct NewDraft {
    cwd: String,
    root: String,
    inside: bool,
}

pub(super) struct ProjectCheck {
    path: PathBuf,
    action: ProjectAction,
    job: Worker<std::io::Result<(Vec<Project>, Option<usize>)>>,
}

fn find_project(path: &Path, projects: &[Project]) -> std::io::Result<Option<usize>> {
    if !path.is_absolute() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    if !path.metadata()?.is_dir() {
        return Err(std::io::ErrorKind::NotADirectory.into());
    }
    if let Some(index) = projects.iter().position(|p| Path::new(&p.path) == path) {
        return Ok(Some(index));
    }
    if projects.is_empty() {
        return Ok(None);
    }
    let target = path.canonicalize();
    Ok(projects
        .iter()
        .position(|project| match (&target, Path::new(&project.path).canonicalize()) {
            (Ok(target), Ok(existing)) => target == &existing,
            _ => project.path.eq_ignore_ascii_case(&path.to_string_lossy()),
        }))
}

impl App {
    pub(super) fn pending_label(&self) -> Option<&str> {
        by_path(&self.cfg.projects, self.pending_folder.as_deref()?).map(|p| self.ui_state.project_label(p))
    }

    pub(super) fn open_project_rename(&mut self, path: &str) {
        let Some(project) = by_path(&self.cfg.projects, path) else {
            return;
        };
        self.rename_dialog = Some(super::overlays::RenameState::project(
            project.path.clone(),
            self.ui_state.project_label(project),
        ));
        self.overlay_suppress = true;
        self.dismiss_model_picker();
    }

    pub(super) fn rename_project(&mut self, path: &str, name: &str) {
        let Some(project) = by_path(&self.cfg.projects, path) else {
            return;
        };
        let name = name.trim();
        if name == self.ui_state.project_label(project) {
            return;
        }
        if name.is_empty() || name == project.name {
            self.ui_state.project_names.remove(&project.path);
        } else {
            self.ui_state
                .project_names
                .insert(project.path.clone(), name.to_owned());
        }
        self.save_ui_state();
        self.welcome_picker = None;
        self.invalidate_session_index();
    }

    pub(super) fn check_project(&mut self, ctx: &Context, path: PathBuf, action: ProjectAction) {
        // A workspace copy/move owns the next check until its new folder is registered.
        // workspace_busy also prevents starting a transfer during a check.
        if self.project_check.is_some() || self.storage.busy() {
            self.notice_l(
                "Wait for the current folder check to finish.",
                "请等待当前文件夹检查完成。",
            );
            return;
        }
        if action == ProjectAction::Open {
            self.cancel_navigation();
        }
        let projects = self.cfg.projects.clone();
        let target = path.clone();
        match Worker::read(ctx, "barehand-project", move |_| {
            find_project(&target, &projects).map(|index| (projects, index))
        }) {
            Ok(job) => self.project_check = Some(ProjectCheck { path, action, job }),
            Err(error) => self.notice_with("Could not check the folder", "无法检查文件夹", error),
        }
    }

    fn draft_source(&self) -> Option<(&str, &str)> {
        let meta = self.current_meta().filter(|meta| !meta.cwd.trim().is_empty())?;
        let index = super::display_project_index(meta, &self.cfg.projects)?;
        Some((&meta.cwd, &self.cfg.projects[index].path))
    }

    pub(super) fn new_conversation_like_current(&mut self, ctx: &Context) {
        let Some((cwd, root)) = self.draft_source() else {
            if let Some(folder) = self.pending_folder.clone() {
                self.new_conversation_in_project(folder);
            } else {
                self.new_conversation();
            }
            return;
        };
        if Path::new(root) == Path::new(cwd) {
            return self.new_conversation_in_project(root.to_owned());
        }
        // A descendant may cross a junction or live on an offline share. Coalesce
        // repeated shortcuts, but never serialize navigation behind another probe.
        if self.project_navigation.is_some() {
            return;
        }
        let (cwd, root) = (cwd.to_owned(), root.to_owned());
        self.cancel_navigation();
        match Worker::read(ctx, "barehand-draft-root", move |_| {
            let inside = crate::context_project(std::slice::from_ref(&root), Path::new(&cwd)).is_some();
            NewDraft { cwd, root, inside }
        }) {
            Ok(job) => self.project_navigation = Some(job),
            Err(error) => self.notice_with("Could not check the folder", "无法检查文件夹", error),
        }
    }

    pub(super) fn poll_project_navigation(&mut self) {
        let Some(job) = &self.project_navigation else { return };
        let result = job.try_recv();
        if matches!(result, Err(std::sync::mpsc::TryRecvError::Empty)) {
            return;
        }
        self.project_navigation = None;
        let Ok(NewDraft { cwd, root, inside }) = result else {
            return self.notice_l("Folder check failed.", "无法检查文件夹。");
        };
        if self.draft_source() != Some((&cwd, &root)) || self.current_preparing() {
            return;
        }
        if inside {
            self.new_conversation_in_project(root);
        } else {
            self.new_conversation();
        }
    }

    pub(super) fn cancel_navigation(&mut self) {
        // A newer navigation or send supersedes a pending destination, not its disk operation.
        if let Some(transfer) = &mut self.transfer {
            transfer.follow = false;
        }
        self.project_navigation = None;
        self.session_navigation = Default::default();
        if let Some(check) = &mut self.project_check
            && check.action == ProjectAction::Open
        {
            check.action = ProjectAction::Add;
        }
    }

    pub(super) fn poll_project_check(&mut self, ctx: &Context) {
        let Some(check) = &self.project_check else { return };
        let result = match check.job.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err(std::io::Error::other("The folder worker stopped."))
            }
        };
        let ProjectCheck { path, action, .. } = self.project_check.take().expect("pending project");
        let (projects, index) = match result {
            Ok(result) => result,
            Err(error) => return self.notice_with("That folder is unavailable", "该文件夹不可用", error),
        };
        if self.cfg.projects != projects {
            self.check_project(ctx, path, action);
            return;
        }
        let folder = if let Some(index) = index {
            if action != ProjectAction::Open {
                return self.notice_l("That folder is already a project.", "该文件夹已经是项目了。");
            }
            self.cfg.projects[index].path.clone()
        } else {
            self.register_project(&path, action);
            path.to_string_lossy().into_owned()
        };
        if action == ProjectAction::Open && !self.current_preparing() {
            self.new_conversation_with_project(Some(folder));
        }
    }

    fn register_project(&mut self, path: &Path, action: ProjectAction) {
        let base = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("Project");
        let mut name = base.to_owned();
        let mut suffix = 2;
        while self.cfg.projects.iter().any(|project| project.name == name) {
            name = format!("{base} {suffix}");
            suffix += 1;
        }
        self.cfg.projects.push(Project {
            name: name.clone(),
            path: path.to_string_lossy().into_owned(),
        });
        self.save_config();
        if action == ProjectAction::Promote {
            self.notify_l(
                "Project ready. Start a new conversation there; the original conversation history is preserved.",
                "项目已就绪。在那里新建对话即可；原对话历史会保留。",
                5.0,
                Some(ToastMark::Success),
            );
        } else {
            self.notify(
                match self.cfg.language {
                    Language::Chinese => format!("{name} 已添加到菜单"),
                    Language::English => format!("{name} added to the menu"),
                },
                4.0,
                Some(ToastMark::Success),
            );
        }
    }
}
