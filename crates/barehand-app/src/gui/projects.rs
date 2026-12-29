//! Probe project folders off the UI thread. An explicit choice may still be
//! added to the sidebar after navigation, but must not replace a newer view.

use super::{App, Context, Language, Path, PathBuf, Project, ToastMark};
use crate::gui::background::Worker;
use crate::gui::search::contains_lower;
use crate::ui_state::UiState;
use std::collections::HashMap;

/// Search both the current alias and the actual folder, including archived conversations.
/// A hidden alias is searchable but never turns its folder back into a configured project.
pub(super) struct SearchNames<'a>(HashMap<String, (&'a str, &'a str)>);

impl<'a> SearchNames<'a> {
    pub fn new(projects: &'a [Project], ui: &'a UiState) -> Self {
        let mut names = HashMap::with_capacity(projects.len());
        for (folder, name) in projects.iter().map(|p| (p.path.as_str(), ui.project_label(p))).chain(
            ui.project_names
                .iter()
                .map(|(path, name)| (path.as_str(), name.as_str())),
        ) {
            if let Some(key) = super::normalized_path_key(folder) {
                names.entry(key).or_insert((name, crate::file_label(folder)));
            }
        }
        Self(names)
    }

    pub fn session(&self, meta: &'a super::SessionMeta, query: &str) -> (Option<&'a str>, bool) {
        if !self.0.is_empty()
            && let Some(path) = super::normalized_path_key(&meta.cwd)
        {
            for parent in Path::new(&path).ancestors() {
                if parent.ends_with("..") {
                    break;
                }
                if let Some(&(name, folder)) = parent.to_str().and_then(|key| self.0.get(key)) {
                    return (Some(name), contains_lower(name, query) || contains_lower(folder, query));
                }
            }
        }
        let name = meta.project.as_deref();
        (name, name.is_some_and(|n| contains_lower(n, query)))
    }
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
        let projects = self.cfg.projects.clone();
        let target = path.clone();
        match Worker::spawn(ctx, "barehand-project", move |_, tx| {
            let _ = tx.send(find_project(&target, &projects).map(|index| (projects, index)));
        }) {
            Ok(job) => self.project_check = Some(ProjectCheck { path, action, job }),
            Err(error) => self.notice_with("Could not check the folder", "无法检查文件夹", error),
        }
    }

    pub(super) fn keep_project_in_sidebar(&mut self) {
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
                    Language::Chinese => format!("{name} 已添加到侧栏"),
                    Language::English => format!("{name} added to the sidebar"),
                },
                4.0,
                Some(ToastMark::Success),
            );
        }
    }
}
