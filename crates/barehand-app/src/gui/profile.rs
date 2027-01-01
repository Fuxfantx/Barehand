//! Draft ownership, deferred attachment reads and ordered profile persistence.

use super::*;
use crate::gui::background::Worker;

impl App {
    pub(super) fn draft_id(&self) -> &str {
        if self.view_new {
            self.pending_folder.as_deref().unwrap_or_default()
        } else {
            self.view_session.as_deref().unwrap_or_default()
        }
    }

    pub(super) fn draft_key(&self) -> String {
        self.draft_id().to_owned()
    }

    pub(super) fn drafts_path(&self) -> PathBuf {
        self.paths.root().join("drafts.json")
    }

    // A history entry is only a preview. A command (e.g. insert path) can edit it
    // before the editor gets another frame to end history navigation.
    fn draft_text(&self) -> &str {
        self.history_nav
            .as_ref()
            .filter(|nav| nav.shown == self.composer)
            .map_or(&self.composer, |nav| &nav.draft)
    }

    pub(super) fn has_draft(&self, id: &str) -> bool {
        if self.draft_files.pending.contains_key(id) {
            return true;
        }
        if self.view_session.as_deref() == Some(id)
            && (!self.draft_text().trim().is_empty() || !self.composer_attachments.is_empty())
        {
            return true;
        }
        self.drafts
            .get(id)
            .is_some_and(|draft| !draft.text.trim().is_empty() || !draft.attachments.is_empty())
    }

    /// Move the active composer into the draft store, leaving it empty.
    pub(super) fn stash_draft(&mut self) {
        let key = self.draft_key();
        let ComposerDraft { text, attachments } = self.take_draft();
        if text.is_empty() && attachments.is_empty() {
            self.drafts.remove(&key);
        } else {
            self.drafts.insert(key, ComposerDraft { text, attachments });
        }
    }

    /// Put the target conversation's draft back in the composer.
    pub(super) fn restore_draft(&mut self) {
        self.draft_files.failed = None;
        let key = self.draft_key();
        if let Some(draft) = self.drafts.remove(&key) {
            self.composer = draft.text;
            self.composer_attachments = draft.attachments;
        } else {
            self.composer.clear();
            self.composer_attachments.clear();
        }
        self.history_nav = None;
    }

    pub(super) fn load_drafts(&mut self) {
        let drafts = crate::drafts::load(&self.drafts_path());
        self.profile_writes.drafts_on_disk = !drafts.is_empty();
        for (key, stored) in drafts {
            if !stored.files.is_empty() {
                self.draft_files.pending.insert(key.clone(), stored.files);
            }
            if !stored.text.is_empty() {
                self.drafts.entry(key).or_default().text = stored.text;
            }
        }
    }

    fn draft_attachments(&self, key: &str) -> &[attachments::PendingAttachment] {
        if key == self.draft_id() {
            &self.composer_attachments
        } else {
            self.drafts.get(key).map_or(&[], |draft| &draft.attachments)
        }
    }

    pub(super) fn needs_draft_read(&self, key: &str) -> bool {
        self.draft_files.pending.contains_key(key)
            || self.draft_attachments(key).iter().any(|item| {
                matches!(
                    item.kind,
                    attachments::PendingKind::ReturnedImage { missing: false, .. }
                )
            })
    }

    pub(super) fn attachment_block(&self) -> Option<AttachmentBlock> {
        let key = self.draft_id();
        if self.draft_files.failed.as_deref() == Some(key) && self.needs_draft_read(key) {
            Some(AttachmentBlock::Retry)
        } else if self
            .composer_attachments
            .iter()
            .any(|item| matches!(item.kind, attachments::PendingKind::ReturnedImage { missing: true, .. }))
        {
            Some(AttachmentBlock::Missing)
        } else {
            self.attachments_pending(key).then_some(AttachmentBlock::Loading)
        }
    }

    pub(super) fn attachments_pending(&self, key: &str) -> bool {
        self.imports.pending(key)
            || self.draft_files.pending.contains_key(key)
            || self
                .draft_attachments(key)
                .iter()
                .any(|item| matches!(item.kind, attachments::PendingKind::ReturnedImage { .. }))
    }

    pub(super) fn poll_draft_files(&mut self, ctx: &Context) {
        if let Some((key, job)) = &self.draft_files.active {
            let result = match job.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.draft_files.failed = Some(key.clone());
                    self.draft_files.active = None;
                    self.notice_l("The draft reader stopped.", "草稿读取线程已停止。");
                    return;
                }
                Ok(result) => result,
            };
            let (key, _) = self.draft_files.active.take().expect("active read");
            let current = key == self.draft_id();
            let missing = match result {
                DraftRead::Saved(result) => {
                    let Some(files) = self.draft_files.pending.remove(&key) else {
                        return;
                    };
                    let missing = result.len() != files.len()
                        || result.iter().any(|item| {
                            matches!(item.kind, attachments::PendingKind::ReturnedImage { missing: true, .. })
                        });
                    let target = if current {
                        &mut self.composer_attachments
                    } else {
                        &mut self.drafts.entry(key).or_default().attachments
                    };
                    target.splice(..0, result);
                    missing
                }
                DraftRead::Returned(mut result) => {
                    let target = if current {
                        &mut self.composer_attachments
                    } else if let Some(draft) = self.drafts.get_mut(&key) {
                        &mut draft.attachments
                    } else {
                        return;
                    };
                    let mut missing = false;
                    // The editor may have removed an item or taken back another message.
                    // Never splice by old positions or resurrect an attachment by name.
                    for item in target {
                        if let attachments::PendingKind::ReturnedImage { missing: failed, .. } = &mut item.kind
                            && let Some(ready) = result.remove(&item.id)
                        {
                            if let Some(kind) = ready {
                                item.kind = kind;
                            } else {
                                *failed = true;
                                missing = true;
                            }
                        }
                    }
                    missing
                }
            };
            if missing {
                self.notice_l(
                    "Some saved attachments are no longer available.",
                    "部分已保存的附件不再可用。",
                );
            }
        }
        let key = self
            .imports
            .next_draft()
            .filter(|key| self.needs_draft_read(key))
            .unwrap_or_else(|| self.draft_id());
        if self.draft_files.failed.as_deref() == Some(key) {
            return;
        }
        if !self.needs_draft_read(key) {
            return;
        }
        let key = key.to_owned();
        let images = self.store.files(&key).ok().map(|files| files.images());
        let textures = ctx.clone();
        let job = if let Some(files) = self.draft_files.pending.get(&key) {
            let mut next = self.next_attachment_id;
            self.next_attachment_id = next.wrapping_add(files.len() as u64);
            let draft = crate::drafts::StoredDraft {
                text: String::new(),
                files: files.clone(),
            };
            Worker::spawn(ctx, "barehand-draft-files", move |_, tx| {
                let ready = restore_stored_draft(draft, &mut next, images.as_deref().map(|dir| (&textures, dir)));
                let _ = tx.send(DraftRead::Saved(ready.map(|d| d.attachments).unwrap_or_default()));
            })
        } else {
            let returned: Vec<_> = self
                .draft_attachments(&key)
                .iter()
                .filter_map(|item| match &item.kind {
                    attachments::PendingKind::ReturnedImage {
                        name,
                        stored,
                        missing: false,
                    } => Some((item.id, name.clone(), stored.clone())),
                    _ => None,
                })
                .collect();
            Worker::spawn(ctx, "barehand-draft-images", move |cancel, tx| {
                let mut results = HashMap::with_capacity(returned.len());
                for (id, name, stored) in returned {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let kind = images
                        .as_deref()
                        .and_then(|dir| returned_image(&textures, id, dir, name, stored).ok())
                        .map(|item| item.kind);
                    results.insert(id, kind);
                }
                let _ = tx.send(DraftRead::Returned(results));
            })
        };
        match job {
            Ok(job) => self.draft_files.active = Some((key, job)),
            Err(error) => {
                self.draft_files.failed = Some(key);
                self.notice_with("Could not load draft attachments", "无法加载草稿附件", error);
            }
        }
    }

    pub(super) fn persist_drafts(&mut self) {
        self.profile_writes.drafts |= self.profile_writes.drafts_on_disk
            || !self.draft_text().is_empty()
            || !self.composer_attachments.is_empty()
            || !self.drafts.is_empty()
            || !self.draft_files.pending.is_empty()
            || self
                .workers
                .values()
                .any(|worker| matches!(worker.unconfirmed, Some(Submitted::Draft(..))));
    }

    /// Snapshot the store plus the active composer without copying image bytes.
    pub(super) fn stored_drafts(&self) -> HashMap<String, crate::drafts::StoredDraft> {
        let mut stored = HashMap::with_capacity(self.drafts.len());
        let active = self.draft_id();
        for (key, draft) in &self.drafts {
            if key == active {
                continue;
            }
            if let Some(snapshot) = store_draft(&draft.text, &draft.attachments) {
                stored.insert(key.clone(), snapshot);
            }
        }
        if let Some(snapshot) = store_draft(self.draft_text(), &self.composer_attachments) {
            stored.insert(active.to_owned(), snapshot);
        }
        for (key, files) in &self.draft_files.pending {
            stored
                .entry(key.clone())
                .or_default()
                .files
                .splice(..0, files.iter().cloned());
        }
        // Pending direct input still belongs to this conversation until the agent commits it.
        // Keep it out of the editable draft: the user may already be composing the next message.
        for (key, worker) in &self.workers {
            if let Some(Submitted::Draft(original, _)) = &worker.unconfirmed
                && let Some(mut pending) = store_draft(&original.text, &original.attachments)
            {
                if let Some(later) = stored.remove(key) {
                    append_draft_text(&mut pending.text, later.text);
                    pending.files.extend(later.files);
                }
                stored.insert(key.clone(), pending);
            }
        }
        stored
    }

    pub(super) fn ui_state_path(&self) -> PathBuf {
        self.paths.root().join("ui.json")
    }

    pub(super) fn load_ui_state(&mut self) {
        let (state, dirty) = crate::ui_state::load(&self.ui_state_path());
        self.ui_state = state;
        self.profile_writes.ui |= dirty;
        self.folded_conversations = self.ui_state.folded_conversations;
        self.manual_unread = self.ui_state.manual_unread.iter().cloned().collect();
        self.unread = self.ui_state.unread.iter().cloned().collect();
        self.unread.extend(self.manual_unread.iter().cloned());
        if self.initial_index.is_none() {
            self.prune_unread();
        } else if let Some(id) = &self.ui_state.last_session
            && let Ok(meta) = self.store.load(id)
            && !meta.archived
        {
            // Open the last conversation immediately, independently of the profile size.
            self.sessions.push(meta);
        }
    }

    pub(super) fn prune_unread(&mut self) {
        if self.unread.is_empty() {
            return;
        }
        let known: HashSet<_> = self
            .sessions
            .iter()
            .map(|s| s.id.as_str())
            .filter(|id| self.unread.contains(*id))
            .collect();
        let before = self.unread.len();
        self.unread.retain(|id| known.contains(id.as_str()));
        self.manual_unread.retain(|id| known.contains(id.as_str()));
        if self.unread.len() != before {
            self.persist_unread();
        }
    }

    pub(super) fn save_ui_state(&mut self) {
        self.profile_writes.ui = true;
    }

    pub(super) fn flush_profile(&mut self, ctx: &Context) {
        if let Some(job) = &self.profile_writes.pending {
            match job.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.profile_writes.open = false;
                    self.profile_writes.retry_ui_on_exit = true;
                    if self.profile_writes.writing_config {
                        self.config_error = Some(
                            t(
                                self.cfg.language,
                                "The profile writer stopped.",
                                "用户数据保存线程已停止。",
                            )
                            .into(),
                        );
                    }
                    self.notice_l("The profile writer stopped.", "用户数据保存线程已停止。")
                }
                Ok(result) => {
                    #[cfg(feature = "fiatlux")]
                    if let Some(saved) = result.local {
                        self.local.unconfirmed = saved.is_err();
                        if let Err(error) = saved {
                            self.notice_with("Could not save Fiatlux settings", "无法保存 Fiatlux 设置", error);
                        }
                    }
                    if let Some(failed) = result.failed_edits {
                        self.profile_writes.unconfirmed = failed;
                    }
                    if let Some(version) = result.version {
                        self.config_version = version;
                    }
                    if let Some(config) = result.config {
                        if let Err(error) = &config {
                            self.notice_with("Settings could not be saved", "无法保存设置", error);
                        }
                        self.config_error = config.err().map(|error| error.to_string());
                    }
                    if let Err(error) = result.state {
                        self.profile_writes.retry_ui_on_exit = true;
                        self.notice_with(
                            "Could not save conversation or window state",
                            "无法保存对话或窗口状态",
                            error,
                        );
                    }
                    // A newer save may have arrived while the first one ran. Open only
                    // after that one lands, not the file it is about to replace.
                    if let Some(editor) = result.editor
                        && !self.profile_writes.config
                    {
                        self.profile_writes.open = false;
                        match editor {
                            Ok(path) => self.open_external(ctx, path, barehand_platform::system::open_path),
                            Err(error) => self.notice_with("Could not open config.json", "无法打开 config.json", error),
                        }
                    }
                }
            }
            self.profile_writes.pending = None;
        }
        #[cfg(feature = "fiatlux")]
        let local = std::mem::take(&mut self.local.dirty).then(|| {
            self.local.unconfirmed = true;
            (self.paths.clone(), self.local.prefs.clone())
        });
        if !self.profile_writes.ui
            && !self.profile_writes.drafts
            && !self.profile_writes.config
            && !self.profile_writes.open
            && self.profile_writes.edits.is_empty()
        {
            #[cfg(feature = "fiatlux")]
            if local.is_none() {
                return;
            }
            #[cfg(not(feature = "fiatlux"))]
            return;
        }
        self.profile_writes.writing_config = self.profile_writes.config;
        let config = std::mem::take(&mut self.profile_writes.config).then(|| self.cfg.clone());
        let open = self.profile_writes.open;
        let settings =
            (config.is_some() || open).then(|| (self.paths.clone(), std::mem::take(&mut self.config_version)));
        let ui = std::mem::take(&mut self.profile_writes.ui).then(|| (self.ui_state_path(), self.ui_state.clone()));
        let drafts =
            std::mem::take(&mut self.profile_writes.drafts).then(|| (self.drafts_path(), self.stored_drafts()));
        if let Some((_, snapshot)) = &drafts {
            self.profile_writes.drafts_on_disk = !snapshot.is_empty();
        }
        // Retry only with another edit or on exit, never on every repaint.
        let writes = &mut self.profile_writes;
        let edits = (!writes.edits.is_empty()).then(|| {
            session_index::merge_older(&mut writes.edits, std::mem::take(&mut writes.unconfirmed));
            writes.unconfirmed = std::mem::take(&mut writes.edits);
            (self.store.clone(), writes.unconfirmed.clone())
        });
        let writer = Worker::spawn(ctx, "barehand-profile", move |_, sender| {
            // Each file is independent. A failed config write must not discard a draft.
            let (version, config, editor) = if let Some((paths, mut version)) = settings {
                let config = config.map(|cfg| version.save(&cfg, &paths));
                let editor = open.then(|| version.prepare_editor(&paths));
                (Some(version), config, editor)
            } else {
                (None, None, None)
            };
            let ui = ui.map_or(Ok(()), |(path, state)| crate::ui_state::save(&path, &state));
            let drafts = drafts.map_or(Ok(()), |(path, stored)| crate::drafts::save(&path, &stored));
            let (metadata, failed_edits) = edits.map_or_else(
                || (Ok(()), None),
                |(store, mut edits)| (session_index::save_edits(&store, &mut edits), Some(edits)),
            );
            let _ = sender.send(ProfileResult {
                #[cfg(feature = "fiatlux")]
                local: local.map(|(paths, prefs)| prefs.save(&paths)),
                version,
                config,
                state: ui.and(drafts).and(metadata),
                failed_edits,
                editor,
            });
        });
        match writer {
            Ok(job) => self.profile_writes.pending = Some(job),
            Err(error) => {
                self.profile_writes.open = false;
                self.profile_writes.retry_ui_on_exit = true;
                if self.profile_writes.writing_config {
                    self.config_error = Some(error.to_string());
                }
                self.notice_with("Could not start the profile writer", "无法启动用户数据保存线程", error);
            }
        }
    }

    pub(super) fn persist_unread(&mut self) {
        self.activity_badges = None;
        let mut unread: Vec<String> = self.unread.iter().cloned().collect();
        unread.sort_unstable();
        self.ui_state.unread = unread;
        let mut manual: Vec<String> = self.manual_unread.iter().cloned().collect();
        manual.sort_unstable();
        self.ui_state.manual_unread = manual;
        self.save_ui_state();
    }

    /// Manual reminders survive a focus change; persist the whole set just once per action.
    pub(super) fn mark_sessions_unread(&mut self, ids: Vec<String>) {
        if ids.iter().any(|id| self.workers.contains_key(id)) {
            self.notice_l("Wait for replies to finish first.", "请先等待回复完成。");
            return;
        }
        let mut changed = false;
        let mut selected: std::collections::HashSet<_> = ids.into_iter().collect();
        for meta in &self.sessions {
            if let Some(id) = selected.take(&meta.id) {
                if !self.unread.contains(&id) {
                    self.unread.insert(id.clone());
                    changed = true;
                }
                changed |= self.manual_unread.insert(id);
                if selected.is_empty() {
                    break;
                }
            }
        }
        if changed {
            self.persist_unread();
        }
    }

    pub(super) fn remove_reminder(&mut self, id: &str) -> bool {
        self.activity_details.remove(id);
        self.unread.remove(id) | self.manual_unread.remove(id)
    }

    pub(super) fn clear_session_unread(&mut self, id: &str) {
        if self.remove_reminder(id) {
            self.persist_unread();
        }
    }

    /// Remember which conversation (or which new-conversation folder) the person is looking at.
    pub(super) fn remember_view(&mut self) {
        let session = if self.view_new {
            None
        } else {
            self.view_session.as_deref()
        };
        if self.ui_state.last_session.as_deref() != session {
            self.ui_state.last_session = session.map(str::to_owned);
            self.save_ui_state();
        }
        let folder = self.current_folder();
        if self.ui_state.last_folder.as_deref() != folder {
            self.ui_state.last_folder = folder.map(str::to_owned);
            self.save_ui_state();
        }
    }

    pub(super) fn restore_last_view(&mut self) {
        if let Some(id) = self.ui_state.last_session.clone()
            && self.sessions.iter().any(|session| session.id == id)
        {
            // open_session parks the outgoing loose draft, even on the very first switch.
            self.restore_draft();
            self.open_session(&id);
            return;
        }
        if let Some(folder) = self.ui_state.last_folder.as_deref()
            && let Some(project) = projects::by_path(&self.cfg.projects, folder)
        {
            self.pending_folder = Some(project.path.clone());
        }
        self.restore_draft();
        self.remember_view();
    }

    fn take_draft(&mut self) -> ComposerDraft {
        if let Some(nav) = self.history_nav.take().filter(|nav| nav.shown == self.composer) {
            self.composer = nav.draft;
        }
        self.replace_composer(ComposerDraft::default())
    }

    pub(super) fn replace_composer(&mut self, draft: ComposerDraft) -> ComposerDraft {
        self.history_nav = None;
        ComposerDraft {
            text: std::mem::replace(&mut self.composer, draft.text),
            attachments: std::mem::replace(&mut self.composer_attachments, draft.attachments),
        }
    }

    pub(super) fn restore_submitted_draft(&mut self, session: &str, mut original: ComposerDraft) {
        if self.draft_id() == session {
            original.append_draft(self.take_draft());
            self.composer = original.text;
            self.composer_attachments = original.attachments;
        } else {
            if let Some(later) = self.drafts.remove(session) {
                original.append_draft(later);
            }
            self.drafts.insert(session.to_owned(), original);
        }
        self.persist_drafts();
    }
}
