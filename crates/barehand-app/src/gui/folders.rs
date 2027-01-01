//! Project extras. A completion source is not permission to read a linked document.

use super::{App, Context, Path, PathBuf, confirmation, mentions::folder_key, t};
use crate::gui::{background::Worker, file_links};
use std::collections::BTreeMap;
use std::sync::mpsc::TryRecvError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Add,
    Remove,
    Allow,
    Revoke,
}

pub(super) struct Consent {
    file: PathBuf,
    project: String,
    description: String,
}

pub(super) struct Check {
    pub project: String,
    pub open_preview: bool,
    edit: Edit,
    worker: Worker<Option<Checked>>,
}

struct Checked {
    folder: String,
    url: Option<String>,
}

fn update(roots: &mut BTreeMap<String, Vec<String>>, project: &str, folder: &str, add: bool) -> bool {
    let target = folder_key(folder);
    if add && target == project {
        return false;
    }
    if let Some(folders) = roots.get_mut(project)
        && let Some(index) = folders.iter().position(|entry| folder_key(entry) == target)
    {
        if add {
            return false;
        }
        folders.remove(index);
        if folders.is_empty() {
            roots.remove(project);
        }
        return true;
    }
    if add {
        roots.entry(project.to_owned()).or_default().push(folder.to_owned());
    }
    add
}

impl App {
    pub(super) fn allows_preview(&self, file: &Path) -> bool {
        !self.cfg.preview_folders.is_empty()
            && self
                .current_folder()
                .and_then(|cwd| self.cfg.preview_folders.get(&folder_key(cwd)))
                .is_some_and(|roots| file_links::preview_allowed(file, roots))
    }

    pub(super) fn ask_preview(&mut self, file: PathBuf) {
        let (Some(project), Some(folder)) = (self.current_folder(), file_links::preview_parent(&file)) else {
            return;
        };
        let lang = self.cfg.language;
        let description = format!(
            "{}\n{}\n\n{}\n{}\n\n{}",
            t(lang, "Project", "项目"),
            project,
            t(
                lang,
                "Allow previews of linked files in this folder and its subfolders:",
                "允许预览此文件夹及其子文件夹中的链接文件："
            ),
            folder.display(),
            t(
                lang,
                "Use /revoke-dir to remove access. This does not add @ suggestions.",
                "可用 /revoke-dir 撤销。不会添加到 @ 补全。"
            )
        );
        self.preview_prompt = Some(Consent {
            file,
            project: folder_key(project),
            description,
        });
    }

    pub(super) fn confirm_preview(&mut self, ctx: &Context) {
        let Some(prompt) = &self.preview_prompt else { return };
        let lang = self.cfg.language;
        let Some(choice) = confirmation::choose(
            self,
            ctx,
            "allow-preview",
            confirmation::Prompt {
                title: t(lang, "Allow folder previews?", "允许预览文件夹中的文件？"),
                desc: &prompt.description,
                primary: t(lang, "Allow and preview", "允许并预览"),
                danger: None,
            },
            self.folder_check.is_none(),
        ) else {
            return;
        };
        if let Some(prompt) = self.preview_prompt.take()
            && choice == confirmation::Choice::Primary
            && self
                .current_folder()
                .is_some_and(|cwd| folder_key(cwd) == prompt.project)
            && let Some(folder) = file_links::preview_parent(&prompt.file)
        {
            self.check_folder(ctx, Edit::Allow, folder.to_owned(), Some(prompt.file));
        }
    }

    pub(super) fn edit_folders(&mut self, ctx: &Context, edit: Edit, argument: &str) {
        let Some(cwd) = self.current_folder() else {
            return self.notice_l("Choose a project first.", "请先选择项目。");
        };
        let argument = argument.trim().trim_matches('"');
        let folder = if argument.is_empty() {
            let lang = self.cfg.language;
            let title = match edit {
                Edit::Add => t(lang, "Add a folder to @ suggestions", "向 @ 补全添加文件夹"),
                Edit::Remove => t(lang, "Remove suggestions and previews", "移除补全并撤销预览"),
                Edit::Allow => t(lang, "Allow a folder for link previews", "允许预览此文件夹中的链接文件"),
                Edit::Revoke => t(lang, "Revoke folder previews", "撤销文件夹预览授权"),
            };
            match barehand_platform::dialog::pick_folder(title) {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(error) => return self.notice(&error),
            }
        } else {
            Path::new(cwd).join(argument)
        };
        let Ok(folder) = std::path::absolute(folder) else {
            return self.notice_l("Invalid folder path.", "文件夹路径无效。");
        };
        self.check_folder(ctx, edit, folder, None);
    }

    fn check_folder(&mut self, ctx: &Context, edit: Edit, folder: PathBuf, file: Option<PathBuf>) {
        if self.folder_check.is_some() {
            return self.notice_l("Still checking the previous folder.", "仍在检查上一个文件夹。");
        }
        let Some(project) = self.current_folder().map(folder_key) else {
            return;
        };
        if matches!(edit, Edit::Remove | Edit::Revoke) {
            // A disconnected root must still be removable without probing it.
            self.apply_folder(&project, &folder.to_string_lossy(), edit);
            return;
        }
        let open_preview = file.is_some();
        match Worker::read(ctx, "barehand-check-folder", move |_| {
            let url = if let Some(file) = file {
                let path = file_links::direct_file(&file).ok()?;
                Some(barehand_platform::webview::preview_file_url(&path)?)
            } else {
                let valid = if edit == Edit::Allow {
                    file_links::direct_folder(&folder)
                } else {
                    folder.is_dir()
                };
                if !valid {
                    return None;
                }
                None
            };
            Some(Checked {
                folder: folder.into_os_string().into_string().ok()?,
                url,
            })
        }) {
            Ok(worker) => {
                self.folder_check = Some(Check {
                    project,
                    open_preview,
                    edit,
                    worker,
                })
            }
            Err(error) => self.notice(&error.to_string()),
        }
    }

    pub(super) fn poll_folder_check(&mut self) {
        let Some(check) = &self.folder_check else { return };
        let result = check.worker.try_recv();
        if matches!(result, Err(TryRecvError::Empty)) {
            return;
        }
        let check = self.folder_check.take().unwrap();
        match result {
            Ok(Some(Checked { folder, url })) => {
                self.apply_folder(&check.project, &folder, check.edit);
                if check.open_preview
                    && let Some(url) = url
                    && self
                        .current_folder()
                        .is_some_and(|cwd| folder_key(cwd) == check.project)
                {
                    self.open_in_workbench(url);
                }
            }
            Ok(None) if check.open_preview => self.notice_l(
                "Could not preview this file. No access was granted.",
                "无法预览此文件。未授予访问权限。",
            ),
            Ok(None) if check.edit == Edit::Allow => self.notice_l(
                "Preview unavailable. Choose a local folder, not a drive, share or alias.",
                "无法预览。请选择本地文件夹，不能是盘符根目录、共享目录或别名。",
            ),
            Ok(None) => self.notice_l("Folder not found.", "未找到该文件夹。"),
            Err(_) => self.notice_l("Folder check failed.", "无法检查文件夹。"),
        }
    }

    fn apply_folder(&mut self, project: &str, folder: &str, edit: Edit) {
        let suggestions = matches!(edit, Edit::Add | Edit::Remove)
            && update(&mut self.cfg.completion_folders, project, folder, edit == Edit::Add);
        let previews = edit != Edit::Add && update(&mut self.cfg.preview_folders, project, folder, edit == Edit::Allow);
        if previews {
            self.reply_link = Default::default();
        }
        if suggestions || previews {
            self.save_config();
            match edit {
                Edit::Add => self.notice_l("Updated @ suggestions.", "已更新 @ 文件补全范围。"),
                Edit::Remove => self.notice_l("Removed folder.", "已移除文件夹。"),
                Edit::Allow => self.notice_l("Folder previews allowed.", "已允许文件夹预览。"),
                Edit::Revoke => self.notice_l("Folder previews revoked.", "已撤销文件夹预览。"),
            }
        } else if matches!(edit, Edit::Add | Edit::Allow) {
            self.notice_l("Folder already included.", "已包含该文件夹。");
        } else {
            self.notice_l("Not an additional folder.", "该路径不是附加文件夹。");
        }
    }
}
