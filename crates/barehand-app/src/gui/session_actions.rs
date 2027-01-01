//! Single and multi-session commands share one transfer and one index commit.
use super::*;
use crate::export::Format;
use barehand_core::paths::{PendingReplace, atomic_write};

pub(super) enum SessionAction {
    Archive,
    Trash,
    Export {
        format: Format,
        target: PathBuf,
        folder: bool,
    },
}

pub(super) struct Batch {
    action: SessionAction,
    failed: Vec<String>,
    first_error: Option<String>,
}

impl App {
    pub(super) fn pin_sessions(&mut self, ids: Vec<String>, pinned: bool) {
        if let [id] = &ids[..] {
            let Some(meta) = self.sessions.iter().find(|s| s.id == *id && s.pinned != pinned) else {
                return;
            };
            self.profile_writes.edits.entry(id.clone()).or_default().pinned = Some(pinned);
            self.index_session(meta.clone());
        } else {
            let mut selected: HashSet<_> = ids.into_iter().collect();
            let mut changed = false;
            for meta in &mut self.sessions {
                if meta.pinned != pinned
                    && let Some(id) = selected.take(&meta.id)
                {
                    meta.pinned = pinned;
                    self.profile_writes.edits.entry(id).or_default().pinned = Some(pinned);
                    changed = true;
                }
            }
            if !changed {
                return;
            }
            self.sessions.sort_unstable_by(SessionMeta::list_order);
            self.invalidate_session_index();
        }
        self.notify(
            if pinned {
                t(self.cfg.language, "pinned to the top", "已置顶")
            } else {
                t(self.cfg.language, "unpinned", "已取消置顶")
            },
            4.0,
            None,
        );
    }

    pub(super) fn retirement_busy(&self, id: &str) -> bool {
        self.workers.contains_key(id)
            || self.send_prep_for(id)
            || self.imports.pending(id)
            || self.waiting.contains_key(id)
            || self.side_running.contains_key(id)
            || self.queue_writes.iter().any(|write| write.session == id)
    }

    pub(super) fn transfer_available(&mut self) -> bool {
        if self.transfer.is_some() || self.file_operation_busy() {
            self.notice_l("Wait for the file operation to finish.", "请等待文件操作完成。");
            return false;
        }
        true
    }

    pub(super) fn export_sessions(&mut self, ctx: &Context, ids: Vec<String>, format: Format, folder: bool) {
        if ids.is_empty() || !self.transfer_available() {
            return;
        }
        let label = format.label();
        let title = match self.cfg.language {
            Language::English => format!("Export as {label}"),
            Language::Chinese => format!("导出为 {label}"),
        };
        let result = if folder {
            barehand_platform::dialog::pick_folder(&title)
        } else {
            let Some(meta) = self.sessions.iter().find(|meta| meta.id == ids[0]) else {
                return;
            };
            let ext = format.extension();
            barehand_platform::dialog::save_file(
                &title,
                &export_file_name(&meta.title, &meta.id, ext),
                &format!("{label} file"),
                &format!("*.{ext}"),
                ext,
            )
        };
        match result {
            Ok(Some(target)) => {
                self.start_batch(ctx, ids, SessionAction::Export { format, target, folder });
            }
            Ok(None) => {}
            Err(error) => self.notice_with("The export could not be saved", "无法保存导出文件", error),
        }
    }

    pub(super) fn start_batch(&mut self, ctx: &Context, ids: Vec<String>, action: SessionAction) -> bool {
        let exporting = matches!(action, SessionAction::Export { .. });
        if !self.transfer_available() {
            return false;
        }
        if matches!(action, SessionAction::Export { folder: false, .. }) && ids.len() != 1 {
            return false;
        }
        if ids.iter().any(|id| {
            if exporting {
                self.send_prep_for(id)
            } else {
                self.retirement_busy(id)
            }
        }) {
            self.notice_l(
                "Wait for replies and attachments to finish first.",
                "请先等待回复和附件处理完成。",
            );
            return false;
        }
        // A confirmation can outlive its menu. Check all targets before the first write.
        let sources: HashSet<_> = ids.iter().cloned().collect();
        let valid = match ids.as_slice() {
            [] => false,
            [id] => self.sessions.iter().any(|meta| meta.id == *id),
            _ => {
                sources.len() == ids.len()
                    && self.sessions.iter().filter(|m| sources.contains(&m.id)).count() == ids.len()
            }
        };
        if !valid {
            self.notice_l(
                "A selected conversation is no longer available.",
                "所选对话中有对话已不存在。",
            );
            return false;
        }
        let store = self.store.clone();
        let started = self.start_session_transfer(ctx, sources, move || {
            Ok(TransferResult::Batch(run_batch(&store, ids, action)))
        });
        if started && exporting {
            self.notify_l("Exporting…", "正在导出…", 2.0, None);
        }
        started
    }

    pub(super) fn finish_batch(&mut self, mut sources: HashSet<String>, batch: Batch) {
        let total = sources.len();
        for id in &batch.failed {
            sources.remove(id);
        }
        let done = sources.len();
        if done != 0 && !matches!(batch.action, SessionAction::Export { .. }) {
            self.finish_retirement(sources, matches!(batch.action, SessionAction::Trash));
        }
        let lang = self.cfg.language;
        if let Some(error) = batch.first_error {
            let reason = match batch.action {
                SessionAction::Archive => t(lang, "Could not archive", "归档失败"),
                SessionAction::Trash => t(lang, "Could not move to Trash", "移入回收站失败"),
                SessionAction::Export { .. } => t(lang, "Could not export", "导出失败"),
            };
            self.notice(&format!(
                "{reason} ({done}/{total} {}): {error}",
                t(lang, "completed", "已完成")
            ));
            return;
        }
        match batch.action {
            SessionAction::Archive => self.notify_l("archived", "已归档", 4.0, None),
            SessionAction::Trash => self.notify_l("moved to the trash", "已移入回收站", 4.0, None),
            SessionAction::Export { target, .. } => {
                let text = match lang {
                    Language::Chinese => format!("已导出到 {}", target.display()),
                    Language::English => format!("Exported to {}", target.display()),
                };
                self.notify(text, 4.0, Some(ToastMark::Success));
            }
        }
    }

    fn finish_retirement(&mut self, ids: HashSet<String>, trash: bool) {
        self.session_navigation = Default::default();
        let current = self.view_session.as_ref().is_some_and(|id| ids.contains(id));
        if current {
            if trash {
                self.composer.clear();
                self.composer_attachments.clear();
                self.history_nav = None;
            }
            self.new_conversation();
        }
        let mut reminders = false;
        for id in &ids {
            self.cancel_title(id);
            self.forget_draft_edit_state(id);
            reminders |= self.remove_reminder(id);
            if trash {
                self.clear_side_lane(id);
                self.workbench.stop_terminals_for_session(id);
                self.title_attempted.remove(id);
                self.profile_writes.edits.remove(id);
                self.profile_writes.unconfirmed.remove(id);
                self.failed_sessions.remove(id);
                self.hooks_started.remove(id);
                self.drafts.remove(id);
                self.draft_files.pending.remove(id);
                self.conv_cache.remove(id);
            }
        }
        if reminders {
            self.persist_unread();
        }
        self.sessions.retain(|meta| !ids.contains(&meta.id));
        if let Some(index) = &mut self.initial_index {
            index.removed.extend(ids);
        }
        self.invalidate_session_index();
        if trash {
            self.storage.invalidate();
            self.persist_drafts();
        } else {
            self.storage.workspaces.invalidate();
        }
    }
}

fn run_batch(store: &SessionStore, ids: Vec<String>, action: SessionAction) -> Batch {
    let mut failed = Vec::new();
    let mut first_error = None;
    let mut names = HashMap::new();
    for id in ids {
        let result = match &action {
            SessionAction::Archive => store
                .edit_meta(&id, |m| !std::mem::replace(&mut m.archived, true))
                .map(|_| ())
                .map_err(|e| e.to_string()),
            SessionAction::Trash => store.trash(&id).map_err(|e| e.to_string()),
            SessionAction::Export { format, target, folder } => {
                export_one(store, &id, *format, target, folder.then_some(&mut names))
            }
        };
        if let Err(error) = result {
            first_error.get_or_insert_with(|| format!("{id}: {error}"));
            failed.push(id);
        }
    }
    Batch {
        action,
        failed,
        first_error,
    }
}

fn export_one(
    store: &SessionStore,
    id: &str,
    format: Format,
    target: &Path,
    folder: Option<&mut HashMap<String, u64>>,
) -> Result<(), String> {
    let meta = store.load(id).map_err(|e| e.to_string())?;
    let files = store.files(id).map_err(|e| e.to_string())?;
    let content = crate::export::render_session(&meta, &files, format)?;
    let Some(names) = folder else {
        return atomic_write(target, content.as_bytes()).map_err(|e| e.to_string());
    };
    let ext = format.extension();
    let name = export_file_name(&meta.title, id, ext);
    let next = names.entry(name.to_lowercase()).or_insert(1);
    let path = target.join(&name);
    let pending = PendingReplace::stage(&path, content.as_bytes()).map_err(|e| e.to_string())?;
    // Only the final move decides availability. A collision never re-renders or
    // rewrites the document, even if another process is exporting here too.
    pending.publish_with(|temp, path| {
        let stem = &name[..name.len() - ext.len() - 1];
        loop {
            let n = *next;
            *next += 1;
            let alternate;
            let candidate = if n == 1 {
                path
            } else {
                alternate = target.join(format!("{stem} ({n}).{ext}"));
                &alternate
            };
            if barehand_platform::system::move_if_absent(temp, candidate)? {
                return Ok(());
            }
        }
    })
}

pub(super) fn export_file_name(title: &str, id: &str, extension: &str) -> String {
    let parts = title.split(|ch: char| {
        ch.is_control() || ch.is_whitespace() || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    });
    let mut name = String::with_capacity(16 + title.len().min(80));
    name.push_str("barehand-");
    let prefix = name.len();
    name.extend(
        parts
            .filter(|part| !part.is_empty())
            .flat_map(|part| std::iter::once('-').chain(part.chars()))
            .skip_while(|ch| matches!(ch, '.' | '-'))
            .take(80),
    );
    name.truncate(name.trim_end_matches(['.', '-']).len().max(prefix));
    if name.len() == prefix {
        name.push_str(id)
    }
    name.push('.');
    name.push_str(extension);
    name
}
