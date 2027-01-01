//! Message dispatch, outbox reservations, worker receipts and draft recovery.

use super::*;
use crate::gui::background::Worker;
use barehand_core::config::{SideChatContext, SideChatEffort, SideChatModel};
use barehand_core::models::{efforts_for_model, fit_side_chat_effort};

/// The outer turn boundary owns provisional attachments and the trim receipt.
/// Return only after the receipt has entered the same FIFO as the turn events.
fn guarded_turn(
    files: &barehand_core::session::SessionFiles,
    requests: &barehand_agent::TrimRequests,
    mut media: send_media::PendingMedia,
    mut send: impl FnMut(AgentEvent),
    run: impl FnOnce(&mut dyn FnMut(AgentEvent)) -> TurnOutcome,
) -> TurnOutcome {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(&mut |event| {
            if matches!(event, AgentEvent::InputAccepted) {
                media.commit();
            }
            send(event);
        })
    }))
    .unwrap_or_else(|_| {
        // A successful save may already reference the attachments.
        media.commit();
        let summary = "The turn failed unexpectedly (panic).".to_owned();
        persist_unexpected_failure(files, &summary);
        TurnOutcome {
            status: TurnStatus::Error,
            summary,
            final_text: String::new(),
            model_calls: 0,
        }
    });
    drop(media);
    if let Some(event) = requests.close_unserved() {
        send(event);
    }
    outcome
}

enum TitleInput {
    First(PathBuf),
    Latest(String),
}

impl TitleInput {
    fn generate(self, request: &mut CompletionRequest, cancel: &CancelToken) -> Option<String> {
        if cancel.is_cancelled() {
            return None;
        }
        let text = match self {
            Self::First(path) => titles::request_text(&path)?,
            Self::Latest(text) => text,
        };
        request.items = vec![
            transcript::system_message(titles::PROMPT),
            transcript::user_message(&text, &[]),
        ];
        let mut sink = IgnoreStreamText;
        let completion = complete(&WinHttpTransport::default(), request, cancel, &mut sink).ok()?;
        if completion.finish != FinishReason::Stop || !completion.tool_calls.is_empty() {
            return None;
        }
        let title = titles::clean(&completion.text);
        (!title.is_empty()).then_some(title)
    }
}

impl App {
    /// Continue the failed request against its saved transcript. No user input, media
    /// preparation, history truncation or composer swap belongs to a retry.
    pub(super) fn retry_turn(&mut self, failed_at: f64) {
        self.dismiss_model_picker();
        #[cfg(feature = "fiatlux")]
        if self.block_local_send() {
            return;
        }
        let Some(mut meta) = self.current_meta().cloned() else {
            return;
        };
        if self.conversation_busy(&meta.id) {
            self.notice_l(
                "Wait for the conversation to finish working before trying again.",
                "请等待对话结束后再重试。",
            );
            return;
        }
        let Some(choice) = self.current_model() else {
            if let Some(reference) = self.unavailable_model() {
                self.notice_unavailable_model(&reference, true);
            } else {
                self.notice_l("Connect a model before trying again.", "请先连接模型再重试。");
            }
            return;
        };
        if let Err(error) = self.validate_turnable(&choice) {
            self.notice(&error);
            return;
        }
        if !self.set_dispatch_target(&mut meta, &choice) {
            return;
        }
        if let Err(error) =
            self.spawn_session_turn(&meta, &choice, Start::Retry { failed_at }, &mut SendPrepared::default())
        {
            self.notice(&error);
            return;
        }
        self.clear_session_unread(&meta.id);
        self.index_session(meta);
        self.scroll_conversation_to_latest();
    }

    fn composer_audio_sources(&self) -> Vec<attachments::PendingAudio> {
        self.composer_attachments
            .iter()
            .filter_map(|attachment| match &attachment.kind {
                attachments::PendingKind::Audio(audio) => Some(audio.clone()),
                _ => None,
            })
            .collect()
    }

    fn queued_attachments(
        attachments: Vec<attachments::PendingAttachment>,
        names: Vec<String>,
    ) -> Vec<outbox::WaitingAttachment> {
        let mut names = names.into_iter();
        attachments
            .into_iter()
            .map(|attachment| match attachment.kind {
                attachments::PendingKind::File(file) => outbox::WaitingAttachment::File(file),
                attachments::PendingKind::Audio(audio) => outbox::WaitingAttachment::Audio(audio),
                attachments::PendingKind::ReturnedImage { name, stored, .. } => {
                    outbox::WaitingAttachment::Image { name, stored }
                }
                attachments::PendingKind::Image(image) => outbox::WaitingAttachment::Image {
                    name: image.name,
                    stored: names.next().expect("each image was stored"),
                },
            })
            .collect()
    }

    pub(super) fn queued_media_sources(
        attachments: &[outbox::WaitingAttachment],
        supports_audio: bool,
    ) -> (Vec<SendImage>, Vec<attachments::PendingAudio>) {
        let mut images = Vec::new();
        let mut audio = Vec::new();
        for attachment in attachments {
            match attachment {
                outbox::WaitingAttachment::Image { stored, .. } => images.push(SendImage::Stored(stored.clone())),
                outbox::WaitingAttachment::Audio(clip) if supports_audio => audio.push(clip.clone()),
                // A regular file must not turn into a native audio attachment just because
                // a later model supports audio. Its type is chosen when imported.
                _ => {}
            }
        }
        (images, audio)
    }

    fn compose_attachment_text(&self, typed: &str) -> String {
        let mut out = typed.to_owned();
        for attachment in &self.composer_attachments {
            if let attachments::PendingKind::File(file) = &attachment.kind {
                file.append_to(&mut out);
            }
        }
        out
    }

    fn spawn_session_turn(
        &mut self,
        meta: &SessionMeta,
        choice: &ModelChoice,
        start: Start,
        prepared: &mut SendPrepared,
    ) -> Result<(), String> {
        if self.storage.transferring(Path::new(&meta.cwd)) {
            return Err(t(
                self.cfg.language,
                "Wait for the workspace transfer to finish.",
                "请等待工作区传输完成。",
            )
            .to_owned());
        }
        // Encoding can outlive a settings edit. Use the current limits and fitted
        // effort, but never send media encoded for a different set of modalities.
        let current = resolve_model(&self.connections, &choice.reference).map_err(|error| error.to_string())?;
        if current.model.input_type() != choice.model.input_type() {
            return Err(t(
                self.cfg.language,
                "Model inputs changed. Send the draft again.",
                "模型输入类型已更改，请重新发送草稿。",
            )
            .into());
        }
        let effort = fitted_session_effort(meta, &self.connections[current.connection_index], &current, &self.cfg);
        let files = self.store.files(&meta.id).map_err(|error| error.to_string())?;
        let mut turn = self.gui_turn(
            Some(meta),
            &current,
            |_| effort,
            files.transcript(),
            PathBuf::from(&meta.cwd),
            meta.id.clone(),
        )?;
        let prepare_context = crate::turn_context(&self.cfg, Some(files.journal()));
        let published = prepared.publish()?;
        let managed = self.paths.root().join("conversations").join(&meta.id) == turn.cwd;
        turn.new_user_audio = std::mem::take(&mut prepared.audio);
        turn.progress_updates = self.cfg.progress_updates;
        if !turn.tools.is_empty() && turn.shell_env_policy.is_none() {
            let context = format!("{:?}|{:?}", Some(&turn.cwd), Some(&meta.id));
            turn.shared_shell = self
                .workbench
                .ensure_shared_shell(&context, turn.engine.as_ref(), &turn.cwd);
        }
        let hook_runner = turn.attach_hooks(self.cfg.hooks.clone());
        let post_turn_hook = (!self.cfg.hooks.post_turn.is_empty()).then(|| Arc::clone(&hook_runner));
        let model_updates = Arc::new(Mutex::new(None::<ModelUpdate>));
        turn.model_updates = Some(Arc::clone(&model_updates));
        let trim_requests = barehand_agent::TrimRequests::default();
        turn.trim_requests = Some(trim_requests.clone());

        let queue = Arc::new(SteerQueue::default());
        let steer = Arc::downgrade(&queue);
        let cancel = queue.cancellation().clone();
        let tx = self.worker_tx.clone();
        let session_id = meta.id.clone();
        let media = prepared.take_media();
        let turn_requests = trim_requests.clone();
        let spawn = thread::Builder::new().name("barehand-turn".into()).spawn(move || {
            let event_session: Arc<str> = Arc::from(session_id.as_str());
            let started = Instant::now();
            let outcome = guarded_turn(
                &files,
                &turn_requests,
                media,
                |event| {
                    let _ = tx.send(WorkerMessage::Event {
                        session_id: Arc::clone(&event_session),
                        event,
                    });
                },
                |emit| {
                    // A missing project may be a disconnected drive. Only recreate folders
                    // which belong to this session in Barehand's managed workspace.
                    if !published && let Err(summary) = send_media::working_folder(&turn.cwd, managed) {
                        return TurnOutcome {
                            status: TurnStatus::Error,
                            summary,
                            final_text: String::new(),
                            model_calls: 0,
                        };
                    }
                    prepare_context(&mut turn);
                    run_turn_with_steer(turn, start, &queue, emit)
                },
            );
            if let Some(runner) = post_turn_hook {
                let status = outcome.status.as_str();
                let elapsed = started.elapsed().as_secs_f64();
                let _ = thread::Builder::new()
                    .name("barehand-hooks".into())
                    .spawn(move || runner.post_turn(status, elapsed));
            }
            let _ = tx.send(WorkerMessage::Done { session_id, outcome });
        });
        if let Err(error) = spawn {
            if published {
                let _ = self.store.trash(&meta.id);
            }
            return Err(format!("The turn worker could not start: {error}"));
        }
        prepared.commit();
        self.activity_badges = None;
        self.workers.insert(
            meta.id.clone(),
            WorkerHandle {
                cancel,
                steer,
                model_updates,
                trim_requests,
                unconfirmed: None,
            },
        );
        self.live.insert(
            meta.id.clone(),
            LiveTurn {
                started: now_unix(),
                ..LiveTurn::default()
            },
        );
        Ok(())
    }

    pub(super) fn draft_in_flight(&mut self) -> bool {
        let preparing = self.current_preparing();
        if preparing {
            self.notice_l(
                "The message is still being prepared. Wait, or press Stop to cancel.",
                "消息仍在准备中，请稍候，或按停止取消。",
            );
        }
        preparing
    }

    fn model_for_send(&mut self) -> Option<ModelChoice> {
        let Some(choice) = self.current_model() else {
            if let Some(reference) = self.unavailable_model() {
                self.notice_unavailable_model(&reference, false);
            } else {
                self.notice_l(
                    "Connect a model to send this. Your message stays here until you do.",
                    "请先连接模型再发送；在此之前消息会保留在这里。",
                );
            }
            return None;
        };
        Some(choice)
    }

    pub(super) fn send_current(&mut self, ctx: &Context) {
        if self.draft_in_flight() {
            return;
        }
        if let Some(reason) = self.attachment_block() {
            if reason == AttachmentBlock::Retry {
                self.draft_files.failed = None;
                ctx.request_repaint();
            } else {
                self.notice(reason.message(self.cfg.language));
            }
            return;
        }
        if self.history_mutating() || self.view_session.as_deref().is_some_and(|id| self.transfer_reads(id)) {
            self.notice_l(
                "Wait for the current file operation to finish.",
                "请等待当前文件操作完成。",
            );
            return;
        }
        let mut typed = self.composer.trim().to_owned();
        if typed.is_empty() && self.composer_attachments.is_empty() {
            return;
        }
        if self.composer.starts_with('/') {
            match slash::parse(&typed) {
                slash::Parsed::Command(command) => {
                    self.composer.clear();
                    self.mention.clear();
                    self.slash.clear();
                    self.history_nav = None;
                    self.focus_composer = true;
                    let argument = typed
                        .split_once(char::is_whitespace)
                        .map_or("", |(_, rest)| rest.trim());
                    self.execute_slash(ctx, command, argument);
                    ctx.request_repaint();
                    return;
                }
                slash::Parsed::Unknown { name, near } => {
                    // A local file can override /init or /review. Don't send an old body while
                    // the new catalogue is still being read, and never consume the draft on failure.
                    self.refresh_user_commands(ctx);
                    if self.user_commands.pending() {
                        self.notice_l(
                            "Still reading commands. Try again shortly.",
                            "正在读取命令，请稍后重试。",
                        );
                        return;
                    }
                    let commands = self.user_commands.value.as_deref().map_or(&[][..], Vec::as_slice);
                    match user_commands::expand(commands, &typed) {
                        Ok(Some(expanded)) => typed = expanded,
                        Ok(None) => {
                            self.notice(&slash::unknown_message(name, near));
                            return;
                        }
                        Err(user_commands::TooLarge) => {
                            self.notice_l("The expanded command exceeds 2 MiB.", "命令展开后超过 2 MiB。");
                            return;
                        }
                    }
                }
                slash::Parsed::Message => {}
            }
        }
        if typed.trim().is_empty() && self.composer_attachments.is_empty() {
            self.notice_l("That command has no text.", "该命令没有可发送的文本。");
            return;
        }
        // Sending is a dismissal too: a model picked in the still-open picker is the one this
        // message goes with.
        self.dismiss_model_picker();
        #[cfg(feature = "fiatlux")]
        if self.block_local_send() {
            return;
        }
        if let Some(id) = self.view_session.clone()
            && (self.workers.contains_key(&id) || self.queued_prep_for(&id) || self.waiting.contains_key(&id))
        {
            self.wait_current(ctx, &id, typed);
            return;
        }
        let Some(choice) = self.model_for_send() else { return };
        if let Err(message) = self.validate_turnable(&choice) {
            self.notice(&message);
            return;
        }
        let mut meta = if self.view_new {
            let mut meta = self.store.new_interactive_meta("");
            if let Some(folder) = &self.pending_folder {
                let Some(project) = projects::by_path(&self.cfg.projects, folder) else {
                    self.notice_l("That project is no longer in the menu.", "该项目已不在菜单中。");
                    return;
                };
                meta.project = Some(project.name.clone());
                meta.cwd.clone_from(&project.path);
            } else {
                meta.cwd = self
                    .paths
                    .root()
                    .join("conversations")
                    .join(&meta.id)
                    .to_string_lossy()
                    .into_owned();
            }
            let title_source = if typed.is_empty() {
                self.composer_attachments.first().map_or("", |a| a.display_name())
            } else {
                &typed
            };
            meta.title = title_from_message(title_source);
            meta.title_source = TitleSource::Fallback;
            meta
        } else if let Some(meta) = self.current_meta() {
            meta.clone()
        } else {
            self.notice_l("That conversation is no longer available.", "该对话已不存在。");
            return;
        };
        if !self.set_dispatch_target(&mut meta, &choice) {
            return;
        }
        self.start_direct_send(
            ctx,
            DirectSend {
                text: self.compose_attachment_text(&typed),
                typed,
                was_new: self.view_new,
                meta,
                choice,
                audio: self.composer_audio_sources(),
                input: DirectInput::Composer,
            },
        );
    }

    fn set_dispatch_target(&mut self, meta: &mut SessionMeta, choice: &ModelChoice) -> bool {
        meta.touch(now_unix());
        meta.interactive = true;
        meta.provider = Some(choice.reference.provider.clone());
        meta.model = Some(choice.reference.model.clone());
        meta.effort = self.effort_options(choice).1;
        self.capture_connection(meta, choice);
        self.view_new || self.save_dispatch_target(meta)
    }

    // A model change must be durable before dispatch. Ordinary sends change only
    // the activity timestamp, which is already persisted at the end of the turn.
    fn save_dispatch_target(&mut self, meta: &SessionMeta) -> bool {
        if !self.sessions.iter().any(|current| same_target(current, meta))
            && let Err(error) = self.store.update_meta(&meta.id, |saved| saved.select_target(meta))
        {
            self.notice_with("The conversation could not be saved", "无法保存对话", error);
            return false;
        }
        true
    }

    /// Whether a direct send for this draft is waiting on the media worker.
    pub(super) fn direct_prep_for(&self, key: &str) -> bool {
        self.send_preps
            .iter()
            .any(|prep| matches!(&prep.kind, SendPrepKind::Direct(send) if send.draft() == key))
    }

    pub(super) fn send_prep_for(&self, key: &str) -> bool {
        self.send_preps.iter().any(|prep| prep.kind.key() == key)
    }

    /// Whether a queued follow-up is being prepared for `session_id` right now.
    pub(super) fn queued_prep_for(&self, session_id: &str) -> bool {
        self.send_preps
            .iter()
            .any(|prep| matches!(&prep.kind, SendPrepKind::Queued(send) if send.meta.id == session_id))
    }

    pub(super) fn poll_send_preps(&mut self, ctx: &Context) {
        let mut index = 0;
        while index < self.send_preps.len() {
            let result = match self.send_preps[index].job.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => {
                    index += 1;
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => Err("The message worker stopped.".into()),
            };
            let prep = self.send_preps.swap_remove(index);
            self.complete_send_prep(ctx, prep, result);
        }
    }

    fn complete_send_prep(&mut self, ctx: &Context, prep: SendPrep, result: Result<SendPrepared, String>) {
        // Titles, pins and project labels may have changed during encoding. They belong
        // to the live index. A changed dispatch target, however, invalidates this payload.
        let target = match &prep.kind {
            SendPrepKind::Direct(send) if !send.was_new => Some(&send.meta),
            SendPrepKind::Queued(send) => Some(&send.meta),
            _ => None,
        };
        let result = result.and_then(|ready| {
            let valid = match target {
                Some(sent) => self.sessions.iter().any(|current| same_target(current, sent)),
                None => match &prep.kind {
                    SendPrepKind::Direct(send) => {
                        self.view_new
                            && self.draft_id() == send.draft()
                            && self
                                .pending_folder
                                .as_ref()
                                .is_none_or(|path| projects::by_path(&self.cfg.projects, path).is_some())
                    }
                    _ => true,
                },
            };
            if !valid {
                return Err(t(
                    self.cfg.language,
                    "The model or working folder changed. Send the draft again.",
                    "模型或工作目录已更改，请重新发送草稿。",
                )
                .into());
            }
            Ok(ready)
        });
        match prep.kind {
            SendPrepKind::Direct(send) => {
                if send.draft() != self.draft_id() {
                    return;
                }
                match result {
                    Ok(prepared) => self.finish_direct_send(*send, prepared),
                    Err(error) => self.notice_with("The message could not be prepared", "无法准备消息", error),
                }
            }
            SendPrepKind::Queued(send) => {
                self.complete_queued_prep(*send, result);
            }
            SendPrepKind::Steer(send) => {
                self.complete_steer_prep(ctx, send, result);
            }
        }
    }

    /// Finish a queued follow-up once its media has been prepared. The message stays unsent if
    /// the session is occupied or gone; otherwise the turn is spawned.
    pub(super) fn complete_queued_prep(&mut self, send: QueuedSend, result: Result<SendPrepared, String>) {
        let id = &send.meta.id;
        if self.workers.contains_key(id) {
            self.waiting.entry(send.meta.id).or_default().insert(0, send.message);
            return;
        }
        let result = result.and_then(|mut prepared| {
            let mut text = queued_outgoing_text(&send.message, send.choice.model.supports_audio());
            prepared.append_paths(&mut text);
            self.spawn_session_turn(&send.meta, &send.choice, prepared.new_user(text), &mut prepared)
        });
        if let Err(error) = result {
            self.waiting.entry(id.clone()).or_default().insert(0, send.message);
            self.notice_with("The queued message was not sent", "未发送排队消息", error);
            self.abandon_waiting(id);
        } else if let Some(worker) = self.workers.get_mut(id) {
            worker.unconfirmed = Some(Submitted::Queued(send.message));
        }
    }

    /// Finish a steering insertion once its media has been prepared.
    pub(super) fn complete_steer_prep(&mut self, ctx: &Context, send: SteerSend, result: Result<SendPrepared, String>) {
        let Some(existing) = self.waiting.get_mut(&send.session_id).and_then(|queue| {
            queue
                .iter_mut()
                .find(|entry| entry.id == send.message_id && entry.mode == outbox::WaitingMode::Queue)
        }) else {
            return;
        };
        let mut prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                self.notice_with("The steer attachments could not be prepared", "无法准备插话附件", error);
                return;
            }
        };
        // The runtime prepends `text` itself. Passing the entire follow-up here would
        // duplicate the message on the wire while the journal displayed only one copy.
        let mut attachments_text = String::new();
        append_queued_attachments(&mut attachments_text, existing, send.supports_audio);
        prepared.append_paths(&mut attachments_text);
        let mut files = Vec::new();
        for attachment in &existing.attachments {
            match attachment {
                outbox::WaitingAttachment::File(file) => files.push(match &file.content {
                    attachments::PendingFileContent::Path(path) => path.to_string_lossy().into_owned(),
                    attachments::PendingFileContent::Text(_, path) => path
                        .as_ref()
                        .map_or_else(|| file.name.clone(), |p| p.to_string_lossy().into_owned()),
                }),
                outbox::WaitingAttachment::Audio(clip) if !send.supports_audio => {
                    files.push(clip.path.to_string_lossy().into_owned())
                }
                _ => {}
            }
        }
        for stored in &prepared.image_names {
            if !prepared.images.iter().any(|image| image.file_name == *stored)
                && !files.iter().any(|name| name == stored)
            {
                files.push(stored.clone());
            }
        }
        let message = SteerMessage {
            id: existing.id,
            text: existing.prompt().to_owned(),
            attachments_text,
            images: std::mem::take(&mut prepared.images),
            audio: std::mem::take(&mut prepared.audio),
            files,
        };
        let Some(queue) = self
            .workers
            .get(&send.session_id)
            .and_then(|worker| worker.steer.upgrade())
        else {
            self.notice_l(
                "That conversation is no longer working. The message is still queued.",
                "该对话已不再运行，消息仍在队列中。",
            );
            return;
        };
        queue.push(message);
        prepared.commit();
        existing.mode = outbox::WaitingMode::Steer;
        ctx.request_repaint();
    }

    /// Only direct sends belong to the current editor. A follow-up already removed from
    /// its queue must still run if the user changes conversations or edits a new draft.
    pub(super) fn cancel_direct_prep(&mut self) {
        let Some(index) = self
            .send_preps
            .iter()
            .position(|prep| matches!(&prep.kind, SendPrepKind::Direct(send) if send.draft() == self.draft_id()))
        else {
            return;
        };
        self.send_preps.swap_remove(index);
    }

    // The turn can no longer accept this steer. Its message still belongs to the outbox.
    pub(super) fn cancel_steer_preps(&mut self, session_id: &str) {
        self.send_preps
            .retain(|prep| !matches!(&prep.kind, SendPrepKind::Steer(send) if send.session_id == session_id));
    }

    fn pending_images(&self) -> Vec<SendImage> {
        self.composer_attachments
            .iter()
            .filter_map(|attachment| {
                if let attachments::PendingKind::Image(image) = &attachment.kind {
                    Some(SendImage::Pending {
                        bytes: Arc::clone(&image.bytes),
                        extension: image.extension,
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    pub(super) fn start_direct_send(&mut self, ctx: &Context, mut send: DirectSend) {
        let images = self.pending_images();
        let audio = send.choice.model.supports_audio();
        if !send.was_new && images.is_empty() && (!audio || send.audio.is_empty()) {
            let mut ready = SendPrepared::default();
            ready
                .audio_fallback
                .extend(send.audio.iter().map(|source| attachments::quote_path(&source.path)));
            self.finish_direct_send(send, ready);
            return;
        }
        let mode = MediaMode::Send {
            image: send.choice.model.supports_image(),
            audio,
        };
        let spawned = self.spawn_media_worker(
            ctx,
            &send.meta.id,
            std::mem::take(&mut send.audio),
            images,
            mode,
            send.was_new.then_some(&send.meta),
        );
        match spawned {
            Ok(job) => {
                if !send.was_new {
                    self.index_session(send.meta.clone());
                }
                send.input = DirectInput::Pending {
                    verbatim: (self.composer != send.typed).then(|| self.composer.clone()),
                    ids: self
                        .composer_attachments
                        .iter()
                        .map(|attachment| attachment.id)
                        .collect(),
                };
                self.track_send_prep(SendPrepKind::Direct(Box::new(send)), job);
            }
            Err(error) => self.notice_with("The message could not be prepared", "无法准备消息", error),
        }
    }

    fn track_send_prep(&mut self, kind: SendPrepKind, job: Worker<Result<SendPrepared, String>>) {
        debug_assert!(!self.send_prep_for(kind.key()));
        self.send_preps.push(SendPrep { kind, job });
    }

    fn spawn_media_worker(
        &self,
        ctx: &Context,
        session_id: &str,
        audio: Vec<attachments::PendingAudio>,
        images: Vec<SendImage>,
        mode: MediaMode,
        new: Option<&SessionMeta>,
    ) -> std::io::Result<Worker<Result<SendPrepared, String>>> {
        let store = self.store.clone();
        let session_id = session_id.to_owned();
        let new = new.cloned();
        Worker::spawn(ctx, "barehand-message-prep", move |cancel, tx| {
            let result = MediaBatch {
                clips: &audio,
                images: &images,
                mode,
            }
            .prepare(&store, &session_id, new.as_ref(), cancel);
            if !cancel.is_cancelled() {
                let _ = tx.send(result);
            }
        })
    }

    fn finish_direct_send(&mut self, send: DirectSend, mut prepared: SendPrepared) {
        self.cancel_navigation();
        // First-send images belong to the published session even before InputAccepted.
        // Preserve their names before direct_text moves non-native images into the prompt.
        let published_images = send.was_new.then(|| prepared.image_names.clone());
        let outgoing_text = prepared.direct_text(send.text);
        if let Err(error) = self.spawn_session_turn(
            &send.meta,
            &send.choice,
            prepared.new_user(outgoing_text.clone()),
            &mut prepared,
        ) {
            self.notice(&error);
            return;
        }
        let user_index = if send.was_new {
            self.view_new = false;
            self.view_session = Some(send.meta.id.clone());
            self.refresh_history(&send.meta.id);
            self.conversation_ui = ConversationUiState::default();
            self.start_session_hooks(&send.meta.id, Path::new(&send.meta.cwd));
            let folder = self.pending_folder.take().unwrap_or_default();
            self.adopt_side_lane(&folder, &send.meta.id);
            self.imports.adopt_draft(&folder, &send.meta.id);
            self.adopt_new_draft_owner(&folder, &send.meta.id);
            self.drafts.remove(&folder);
            self.next_model = None;
            self.next_effort = None;
            0
        } else {
            self.view_items
                .iter()
                .rev()
                .find_map(|item| match item {
                    ConvItem::User { user_index, .. } => Some(user_index.saturating_add(1)),
                    _ => None,
                })
                .unwrap_or(0)
        };
        self.append_view_item(ConvItem::User {
            text: outgoing_text,
            images: prepared.image_names,
            audio: prepared.audio_names,
            queued: false,
            ts: send.meta.updated,
            user_index,
        });
        self.clear_session_unread(&send.meta.id);
        self.history_nav = None;
        let publish = send.was_new || matches!(send.input, DirectInput::Composer);
        let mut original = self.consume_direct_input(send.input, &send.typed);
        if let Some(names) = published_images {
            let mut names = names.into_iter();
            for item in &mut original.attachments {
                if let attachments::PendingKind::Image(image) = &mut item.kind {
                    image.returned_file = names.next();
                }
            }
        }
        if let Some(worker) = self.workers.get_mut(&send.meta.id) {
            let typed = (self.cfg.auto_titles == AutoTitles::PerMessage && original.text.trim() != send.typed)
                .then(|| titles::excerpt(&send.typed).into());
            worker.unconfirmed = Some(Submitted::Draft(original, typed));
        }
        self.remember_sent(send.typed);
        if publish {
            self.index_session(send.meta);
        }
        self.scroll_conversation_to_latest();
        self.remember_view();
        self.persist_drafts();
    }

    /// A media worker borrows the editor while it prepares the message. Consume only
    /// the submitted parts; an edit or a later attachment belongs to the next draft.
    pub(super) fn consume_direct_input(&mut self, input: DirectInput, typed: &str) -> ComposerDraft {
        let original = match input {
            DirectInput::Composer => self.replace_composer(ComposerDraft::default()),
            DirectInput::Pending { verbatim, ids } => {
                let attachments = if self.composer_attachments.iter().map(|a| a.id).eq(ids.iter().copied()) {
                    std::mem::take(&mut self.composer_attachments)
                } else {
                    self.composer_attachments
                        .extract_if(.., |a| ids.contains(&a.id))
                        .collect()
                };
                if self.composer != verbatim.as_deref().unwrap_or(typed) {
                    // The edited text is still in the editor, including on a preflight error.
                    return ComposerDraft {
                        text: String::new(),
                        attachments,
                    };
                }
                ComposerDraft {
                    text: std::mem::take(&mut self.composer),
                    attachments,
                }
            }
        };
        self.mention.clear();
        self.slash.clear();
        self.focus_composer = true;
        self.nav_open = false;
        original
    }

    /// Ctrl+Enter: ask a temporary Side Chat question without interrupting the main turn.
    pub(super) fn send_side_current(&mut self, ctx: &Context) {
        if self.draft_in_flight() {
            return;
        }
        if self
            .current_folder()
            .is_some_and(|cwd| self.storage.transferring(Path::new(cwd)))
        {
            self.notice_l("Wait for the workspace transfer to finish.", "请等待工作区传输完成。");
            return;
        }
        let key = self.draft_key();
        let mut typed = self.composer.trim().to_owned();
        if self.side_running.contains_key(&key) || self.side_chats.get(&key).is_some_and(side_chat::Chat::is_running) {
            self.notice_l(
                "The side chat is still working. Wait for its reply, or clear the input and press Ctrl+Enter to stop it.",
                "过问仍在运行。等待回复，或清空输入后按 Ctrl+Enter 停止。",
            );
            return;
        }
        if !self.composer_attachments.is_empty() || self.attachments_pending(self.draft_id()) {
            self.notice_l(
                "Side chat is text-only. Remove the attachments or send them with Enter.",
                "过问只支持文本。请移除附件，或用 Enter 发送。",
            );
            return;
        }
        if typed.is_empty() {
            let Some(message) = self.side_chat_default_message() else {
                return;
            };
            typed = message;
        }
        let Some(choice) = self.side_model_for_send() else {
            return;
        };
        let worker_id = self.next_side_worker;
        self.next_side_worker = worker_id.wrapping_add(1).max(1);
        let cancel = match self.spawn_side_worker(&choice, &key, worker_id, typed) {
            Ok(cancel) => cancel,
            Err(error) => {
                self.notice(&error);
                return;
            }
        };
        self.side_chats
            .entry(key.clone())
            .or_default()
            .begin_turn(cancel, std::mem::take(&mut self.composer));
        self.side_running.insert(key, worker_id);
        self.mention.clear();
        self.slash.clear();
        self.history_nav = None;
        self.focus_composer = true;
        self.persist_drafts();
        ctx.request_repaint();
    }

    pub(super) fn current_side_chat(&self) -> Option<&side_chat::Chat> {
        self.side_chats.get(self.draft_id())
    }

    /// The message Ctrl+Enter sends when the composer is empty. `None` means the shortcut is
    /// deliberately disabled by an empty configured prompt.
    fn side_chat_default_message(&self) -> Option<String> {
        match self.cfg.side_chat_default_prompt.as_deref() {
            Some(prompt) if !prompt.trim().is_empty() => Some(side_chat::custom_message(prompt, self.cfg.language)),
            Some(_) => None,
            None => Some(side_chat::default_message(self.cfg.language)),
        }
    }

    pub(super) fn stop_side_current(&mut self) {
        if let Some(chat) = self.current_side_chat()
            && chat.is_running()
        {
            chat.cancel();
        }
    }

    pub(super) fn side_model_for_send(&mut self) -> Option<ModelChoice> {
        #[cfg(feature = "fiatlux")]
        {
            self.dismiss_model_picker();
            if self.local.prefs.side_chat {
                self.notice_l(
                    "Local Side Chat is not supported yet. Nothing was sent.",
                    "过问暂不支持本地推理。消息未发送。",
                );
                return None;
            }
            if self.cfg.side_chat_model == SideChatModel::Session && self.block_local_send() {
                return None;
            }
        }
        if self.cfg.side_chat_model == SideChatModel::Session {
            return self.model_for_send();
        }
        // Never send inherited conversation history to a fallback provider if the
        // configured default has become unavailable.
        let choice = match self.cfg.default_model() {
            Some(reference) => resolve_model(&self.connections, &reference).ok(),
            None => default_model(&self.connections, &self.cfg),
        };
        if choice.is_none() {
            self.notice_l(
                "Set up a default model for Side Chat in Settings.",
                "请在设置中为过问配置可用的默认模型。",
            );
        }
        choice
    }

    pub(super) fn prepare_side_turn(
        &self,
        choice: &ModelChoice,
        key: &str,
        temp_dir: &Path,
        name: &str,
    ) -> Result<(TurnConfig, Option<barehand_core::session::SessionFiles>), String> {
        let meta = self.current_meta().filter(|meta| meta.id == key);
        if !self.view_new && meta.is_none() {
            return Err(t(
                self.cfg.language,
                "That conversation is no longer available.",
                "该对话已不存在。",
            )
            .into());
        }
        let source = if !self.view_new && self.cfg.side_chat_context == SideChatContext::Inherit {
            Some(self.store.files(key).map_err(|error| error.to_string())?)
        } else {
            None
        };
        // Only the session model uses its pinned connection. Default uses the live profile,
        // even when the two models belong to the same provider.
        let session = self.cfg.side_chat_model == SideChatModel::Session;
        let turn = self.gui_turn(
            meta.filter(|_| session),
            choice,
            |style| {
                let fit = |level| fit_side_chat_effort(level, &efforts_for_model(style, &choice.model.efforts));
                match self.cfg.side_chat_effort {
                    SideChatEffort::Medium => fit("medium"),
                    SideChatEffort::Current if session => self.effort_options(choice).1,
                    SideChatEffort::Current => self.current_effort().as_deref().and_then(fit),
                }
            },
            temp_dir.join("transcript.json"),
            self.current_folder().map(PathBuf::from).unwrap_or_default(),
            format!("side-chat-{name}"),
        )?;
        Ok((turn, source))
    }

    fn spawn_side_worker(
        &self,
        choice: &ModelChoice,
        key: &str,
        worker_id: u64,
        text: String,
    ) -> Result<CancelToken, String> {
        let name = format!("{}-{worker_id}", std::process::id());
        let temp_dir = self.paths.root().join("side-chat").join(&name);
        let (mut turn, source) = self.prepare_side_turn(choice, key, &temp_dir, &name)?;
        let prepare_context = crate::turn_context(&self.cfg, source.as_ref().map(|files| files.journal()));
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let tx = self.worker_tx.clone();
        let language = self.cfg.language;
        thread::Builder::new()
            .name("barehand-side-chat".into())
            .spawn(move || {
                let work = || -> Result<TurnOutcome, String> {
                    let workspace = side_chat::Workspace::create(temp_dir).map_err(|e| {
                        detail_text(
                            language,
                            "The side chat folder could not be created",
                            "无法创建过问文件夹",
                            &e.to_string(),
                        )
                    })?;
                    turn.cwd = workspace.resolve_cwd(std::mem::take(&mut turn.cwd)).map_err(|e| {
                        detail_text(
                            language,
                            "The side chat working folder is unavailable",
                            "过问的工作目录不可用",
                            &e.to_string(),
                        )
                    })?;
                    if let Some(files) = source
                        && !worker_cancel.is_cancelled()
                    {
                        side_chat::seed_context(&files.transcript(), &turn.transcript_path).map_err(|error| {
                            detail_text(
                                language,
                                "The side chat could not read this conversation",
                                "过问无法读取此对话",
                                &error,
                            )
                        })?;
                    }
                    prepare_context(&mut turn);
                    let mut emit = |event: AgentEvent| {
                        if matches!(
                            event,
                            AgentEvent::InputAccepted
                                | AgentEvent::ReasoningDelta { .. }
                                | AgentEvent::ToolCall { .. }
                                | AgentEvent::Retrying { .. }
                        ) {
                            let _ = tx.send(WorkerMessage::SideEvent {
                                side_id: worker_id,
                                event,
                            });
                        }
                    };
                    Ok(run_turn(
                        turn,
                        Start::NewUser {
                            text: side_chat::wrap_user_input(&text),
                            images: Vec::new(),
                        },
                        &worker_cancel,
                        &mut emit,
                    ))
                };
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                    .unwrap_or_else(|_| Err(t(language, "The side chat failed unexpectedly.", "过问意外中止。").into()))
                    .unwrap_or_else(|summary| TurnOutcome {
                        status: TurnStatus::Error,
                        summary,
                        final_text: String::new(),
                        model_calls: 0,
                    });
                let _ = tx.send(WorkerMessage::SideDone {
                    side_id: worker_id,
                    outcome,
                });
            })
            .map_err(|error| format!("The side chat worker could not start: {error}"))?;
        Ok(cancel)
    }

    pub(super) fn finish_side_turn(&mut self, side_id: u64, outcome: TurnOutcome) {
        let Some((key, _)) = self.side_running.extract_if(|_, id| *id == side_id).next() else {
            return;
        };
        let current = key == self.draft_id();
        let Some(chat) = self.side_chats.get_mut(&key) else {
            return;
        };
        if let Some(text) = chat.finish(outcome) {
            let error = chat.display().map(|(text, _)| text.to_owned()).unwrap_or_default();
            self.restore_submitted_draft(
                &key,
                ComposerDraft {
                    text,
                    ..ComposerDraft::default()
                },
            );
            self.notice(&error);
        }
        if !current {
            self.side_chats.remove(&key);
        }
    }

    pub(super) fn wait_current(&mut self, ctx: &Context, session_id: &str, text: String) {
        let id = self.next_waiting_id;
        let images = self.pending_images();
        let (mode, attachments) = if images.is_empty() {
            (
                outbox::WaitingMode::Queue,
                Self::queued_attachments(std::mem::take(&mut self.composer_attachments), Vec::new()),
            )
        } else {
            if self.queue_writes.len() >= 4 {
                self.notice_l(
                    "Wait for the queued images to finish saving.",
                    "请等待排队中的图片保存完成。",
                );
                return;
            }
            // Saving a queue entry is independent of preparing the previous head or a
            // steering insertion. No encoding until we know which model will receive it.
            let job = match self.spawn_media_worker(ctx, session_id, Vec::new(), images, MediaMode::Store, None) {
                Ok(job) => job,
                Err(error) => {
                    self.notice_with("The attachments could not be queued", "无法将附件加入队列", error);
                    return;
                }
            };
            self.queue_writes.push(QueueWrite {
                session: session_id.to_owned(),
                id,
                job,
                attachments: std::mem::take(&mut self.composer_attachments),
            });
            (outbox::WaitingMode::Storing, Vec::new())
        };
        let text = if self.composer.trim() == text {
            self.remember_sent(text);
            std::mem::take(&mut self.composer)
        } else {
            // A custom slash command has already expanded to its actual message.
            self.composer.clear();
            self.remember_sent(text.clone());
            text
        };
        self.next_waiting_id = self.next_waiting_id.wrapping_add(1);
        self.waiting
            .entry(session_id.to_owned())
            .or_default()
            .push(outbox::WaitingMessage {
                id,
                text,
                mode,
                attachments,
            });
        self.history_nav = None;
        self.mention.clear();
        self.slash.clear();
        self.focus_composer = true;
        self.nav_open = false;
        self.persist_drafts();
    }

    pub(super) fn poll_queue_writes(&mut self, ctx: &Context) {
        let mut i = 0;
        while i < self.queue_writes.len() {
            // Resolve a session's reservations in FIFO order. A failure must be able to
            // recover later input before any of it has been handed to another turn.
            if self.queue_writes[..i]
                .iter()
                .any(|earlier| earlier.session == self.queue_writes[i].session)
            {
                i += 1;
                continue;
            }
            let result = match self.queue_writes[i].job.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => {
                    i += 1;
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => Err("The image writer stopped.".into()),
            };
            let write = self.queue_writes.remove(i);
            self.finish_queue_write(&write.session, write.id, write.attachments, result);
            if !self.start_next_waiting(ctx, &write.session) {
                self.abandon_waiting(&write.session);
            }
        }
    }

    pub(super) fn finish_queue_write(
        &mut self,
        session: &str,
        id: u64,
        attachments: Vec<attachments::PendingAttachment>,
        result: Result<SendPrepared, String>,
    ) {
        let Some(queue) = self.waiting.get_mut(session) else {
            return;
        };
        let Some(index) = queue.iter().position(|message| message.id == id) else {
            return;
        };
        match result {
            Ok(mut ready) => {
                ready.commit();
                queue[index].attachments = Self::queued_attachments(attachments, ready.image_names);
                queue[index].mode = outbox::WaitingMode::Queue;
            }
            Err(error) => {
                let text = queue.remove(index).text;
                let mut draft = ComposerDraft { text, attachments };
                self.waiting_expanded.remove(&id);
                // Leave already-delivered steers alone; their receipts decide ownership.
                // Newer image writes cannot have published names ahead of this one.
                for message in queue.extract_if(index.., |m| m.mode != outbox::WaitingMode::Steer) {
                    self.waiting_expanded.remove(&message.id);
                    if let Some(i) = self.queue_writes.iter().position(|w| w.id == message.id) {
                        draft.append_draft(ComposerDraft {
                            text: message.text,
                            attachments: self.queue_writes.remove(i).attachments,
                        });
                    } else {
                        draft.append_waiting(message, &mut self.next_attachment_id);
                    }
                }
                if queue.is_empty() {
                    self.waiting.remove(session);
                }
                self.restore_submitted_draft(session, draft);
                self.notice_with("The attachments could not be queued", "无法将附件加入队列", error);
            }
        }
    }

    pub(super) fn send_waiting_now(&mut self, session_id: &str, id: u64, ctx: &Context) {
        if self.send_prep_for(session_id) {
            return;
        }
        let Some(message) = self.waiting.get(session_id).and_then(|queue| {
            queue
                .iter()
                .find(|m| m.id == id && m.mode == outbox::WaitingMode::Queue)
        }) else {
            return;
        };
        if !self.workers.contains_key(session_id) {
            self.notice_l(
                "That conversation is no longer working. The message is still queued.",
                "该对话已不再运行，消息仍在队列中。",
            );
            return;
        }
        // Use the running session's saved model capabilities, not a replacement default.
        let model = match self.sessions.iter().find(|session| session.id == session_id) {
            Some(meta) if meta.model_ref().is_some() => session_choice(&self.connections, &self.cfg, meta).ok(),
            _ => default_model(&self.connections, &self.cfg),
        };
        let supports_image = model.as_ref().is_some_and(|choice| choice.model.supports_image());
        let supports_audio = model.as_ref().is_some_and(|choice| choice.model.supports_audio());
        let (images, audio) = Self::queued_media_sources(&message.attachments, supports_audio);
        let send = SteerSend {
            session_id: session_id.into(),
            message_id: id,
            supports_audio,
        };
        if images.is_empty() && audio.is_empty() {
            self.complete_steer_prep(ctx, send, Ok(SendPrepared::default()));
            return;
        }
        match self.spawn_media_worker(
            ctx,
            session_id,
            audio,
            images,
            MediaMode::Send {
                image: supports_image,
                audio: supports_audio,
            },
            None,
        ) {
            Ok(job) => self.track_send_prep(SendPrepKind::Steer(send), job),
            Err(error) => self.notice_with("The steer attachments could not be prepared", "无法准备插话附件", error),
        }
    }

    pub(super) fn take_back_waiting(&mut self, session_id: &str, id: u64, ctx: &Context) {
        let Some(waiting) = self.waiting.get_mut(session_id) else {
            return;
        };
        let Some(index) = waiting
            .iter()
            .position(|message| message.id == id && message.mode == outbox::WaitingMode::Queue)
        else {
            return;
        };
        let message = waiting.remove(index);
        if waiting.is_empty() {
            self.waiting.remove(session_id);
        }
        if self.send_preps.iter().any(|prep| {
            matches!(&prep.kind, SendPrepKind::Steer(send) if send.session_id == session_id && send.message_id == id)
        }) {
            self.cancel_steer_preps(session_id);
        }
        self.waiting_expanded.remove(&id);
        let mut draft = ComposerDraft::default();
        draft.append_waiting(message, &mut self.next_attachment_id);
        self.restore_submitted_draft(session_id, draft);
        self.focus_composer = true;
        ctx.request_repaint();
    }

    pub(super) fn restore_unsent(&mut self, session_id: &str, messages: Vec<outbox::WaitingMessage>) {
        let current = self.draft_id() == session_id;
        let mut draft = if current {
            self.history_nav = None;
            ComposerDraft {
                text: std::mem::take(&mut self.composer),
                attachments: std::mem::take(&mut self.composer_attachments),
            }
        } else {
            self.drafts.remove(session_id).unwrap_or_default()
        };
        for message in messages {
            self.waiting_expanded.remove(&message.id);
            if message.mode == outbox::WaitingMode::Storing
                && let Some(index) = self.queue_writes.iter().position(|write| write.id == message.id)
            {
                let write = self.queue_writes.remove(index);
                draft.append_draft(ComposerDraft {
                    text: message.text,
                    attachments: write.attachments,
                });
                continue;
            }
            draft.append_waiting(message, &mut self.next_attachment_id);
        }
        if current {
            self.composer = draft.text;
            self.composer_attachments = draft.attachments;
        } else {
            self.drafts.insert(session_id.to_owned(), draft);
        }
        self.persist_drafts();
    }
}

impl ComposerDraft {
    pub(super) fn append_draft(&mut self, other: Self) {
        append_draft_text(&mut self.text, other.text);
        self.attachments.extend(other.attachments);
    }

    pub(super) fn append_waiting(&mut self, message: outbox::WaitingMessage, next_id: &mut u64) {
        append_draft_text(&mut self.text, message.text);
        self.attachments
            .extend(message.attachments.into_iter().map(|attachment| {
                let id = *next_id;
                *next_id = next_id.wrapping_add(1);
                let kind = match attachment {
                    outbox::WaitingAttachment::File(file) => attachments::PendingKind::File(file),
                    outbox::WaitingAttachment::Audio(audio) => attachments::PendingKind::Audio(audio),
                    outbox::WaitingAttachment::Image { name, stored } => attachments::PendingKind::ReturnedImage {
                        name,
                        stored,
                        missing: false,
                    },
                };
                attachments::PendingAttachment { id, kind }
            }));
    }
}

impl App {
    pub(super) fn stop_current(&mut self) {
        if let Some(id) = self.view_session.as_deref()
            && let Some(worker) = self.workers.get(id)
        {
            worker.cancel.cancel();
        }
        // Esc while a direct send is being prepared cancels that preparation; the composer keeps
        // its text and attachments.
        self.cancel_direct_prep();
        if let Some(id) = self.view_session.clone() {
            self.cancel_steer_preps(&id);
        }
    }

    pub(super) fn finish_turn(&mut self, ctx: &Context, session_id: String, outcome: TurnOutcome) {
        if self.closing {
            // FIFO guarantees all acceptance events precede Done. Anything still present
            // was not injected. Leave media in its stored form for the shutdown snapshot.
            if let Some(unconfirmed) = self.workers.remove(&session_id).and_then(|worker| worker.unconfirmed) {
                match unconfirmed {
                    Submitted::Draft(draft, _) => self.restore_submitted_draft(&session_id, draft),
                    Submitted::Queued(message) => {
                        self.waiting.entry(session_id.clone()).or_default().insert(0, message)
                    }
                }
            }
            if let Some(messages) = self.waiting.get_mut(&session_id) {
                for message in messages {
                    if message.mode == outbox::WaitingMode::Steer {
                        message.mode = outbox::WaitingMode::Queue;
                    }
                }
            }
            return;
        }
        let current = self.view_session.as_deref() == Some(session_id.as_str());
        let away = !self.focused;
        self.activity_details.remove(&session_id);
        if current {
            self.refresh_workbench_files();
            self.workbench.refresh_git();
            self.acknowledge_optimistic_final();
        }
        let final_text = (current && outcome.status == TurnStatus::Replied && !outcome.final_text.trim().is_empty())
            .then_some(outcome.final_text.as_str());
        let finish_anchor = if current
            && let Some(final_text) = final_text
            && !self.conversation_at_bottom
            && let Some(reply) = self.conversation_ui.live_reply_rect
            && let Some(viewport) = self.conversation_viewport
            && reply.bottom() > viewport.top()
            && reply.top() < viewport.bottom()
        {
            Some(FinishAnchor {
                session: session_id.clone(),
                final_text: final_text.to_owned(),
                old_content_top: reply.top() + self.conversation_scroll_offset,
                started: Instant::now(),
            })
        } else {
            None
        };

        self.activity_badges = None;
        // Stop can arrive after the final reply while the checkpoint comparison is running.
        // The reply is still valid, but it must not authorize another turn.
        let worker = self.workers.remove(&session_id);
        let stopped = worker.as_ref().is_some_and(|worker| worker.cancel.is_cancelled());
        if let Some(input) = worker.and_then(|handle| handle.unconfirmed) {
            // Local preflight failed before the user message entered either history. Recover
            // the actual composer contents (including unexpanded slash commands and media).
            match input {
                Submitted::Draft(original, _) => {
                    self.restore_submitted_draft(&session_id, original);
                    if current
                        && let Some(index) = self
                            .history
                            .optimistic
                            .iter()
                            .rposition(|item| matches!(item, ConvItem::User { queued: false, .. }))
                    {
                        self.history.optimistic.remove(index);
                        let items = Arc::make_mut(&mut self.view_items);
                        items.truncate(self.history.rows);
                        items.extend_from_slice(&self.history.optimistic);
                        self.bump_view_items_revision();
                    }
                }
                Submitted::Queued(message) => self.waiting.entry(session_id.clone()).or_default().insert(0, message),
            }
            self.notice_with(
                "Message not sent; restored to drafts",
                "消息未发送，已放回草稿",
                &outcome.summary,
            );
        }
        let finished = now_unix();
        let decode_tps = self
            .live
            .remove(&session_id)
            .and_then(|turn| turn.decode.tps(turn.started, finished));
        if current {
            self.history.handoff = None;
        }
        // A steering message whose media is still being prepared cannot reach the finished
        // turn; leave it in the outbox for the normal queue handling below.
        self.cancel_steer_preps(&session_id);
        if matches!(
            outcome.status,
            TurnStatus::Error | TurnStatus::ContextFull | TurnStatus::Refused
        ) {
            self.failed_sessions.insert(session_id.clone());
        } else {
            self.failed_sessions.remove(&session_id);
        }

        // Only Activity follows completion. The conversation's slot and age
        // still belong to the last user message.
        if let Some(meta) = self.sessions.iter_mut().find(|session| session.id == session_id) {
            meta.touch(now_unix());
            self.profile_writes.edits.entry(session_id.clone()).or_default().updated = Some(meta.updated);
            self.invalidate_session_queries();
        }
        if current {
            self.refresh_history(&session_id);
            if let Some(text) = final_text
                && final_reply_after_last_user(&self.view_items, text).is_none()
                && self.pending_final.is_none()
            {
                let before = persisted_final_replies(&self.view_items, self.history.rows, text);
                self.append_view_item(ConvItem::Assistant {
                    text: text.to_owned(),
                    ts: finished,
                    final_reply: true,
                    decode_tps,
                });
                self.pending_final = Some(PendingFinalReply {
                    text: text.to_owned(),
                    persisted_finals_before: before,
                });
            }
            let finish_anchor =
                if final_text.is_some_and(|text| final_reply_after_last_user(&self.view_items, text).is_some()) {
                    finish_anchor
                } else {
                    None
                };
            if finish_anchor.is_some() {
                self.reading_jump = None;
                self.conversation_scroll_override = None;
            }
            self.finish_anchor = finish_anchor;
        }
        if outcome.status == TurnStatus::Replied
            && self.cfg.auto_titles == AutoTitles::FirstMessage
            && !self.title_attempted.contains(&session_id)
        {
            self.request_title(&session_id, None);
        }
        // A queued follow-up is not a finished conversation: keep the busy indicator and wait
        // for the last turn in the chain before drawing attention to it.
        if stopped || outcome.status != TurnStatus::Replied || !self.start_next_waiting(ctx, &session_id) {
            // UserSteer acknowledgements precede Done on the same FIFO; only unsent entries remain.
            // A preflight failure (missing connection, unreadable attachment,
            // worker startup) leaves the entire batch unsent too.
            if let Some(messages) = self.waiting.remove(&session_id) {
                self.restore_unsent(&session_id, messages);
            }
            if !(self.focused && current) {
                self.activity_details.insert(session_id.clone(), outcome.status);
                self.unread.insert(session_id.clone());
                self.persist_unread();
                if self.cfg.notifications.sound {
                    barehand_platform::system::notice_sound();
                }
                if self.cfg.notifications.toast {
                    let title = self.sessions.iter().find(|meta| meta.id == session_id).map_or_else(
                        || t(self.cfg.language, "a conversation", "一段对话"),
                        |meta| meta.title.as_str(),
                    );
                    let (text, mark) = turn_notification(self.cfg.language, title, &outcome);
                    self.notify_open(text, 5.0, mark, &session_id);
                }
            }
            if away && self.cfg.notifications.taskbar_flash {
                self.request_attention = true;
            }
        }
    }

    /// Name a new conversation once after its first successful reply. Manual renames and
    /// branched copies are never overwritten.
    pub(super) fn cancel_title(&mut self, id: &str) {
        if let Some(cancel) = self.title_workers.remove(id) {
            cancel.cancel();
        }
    }

    pub(super) fn cancel_titles(&mut self) {
        for (_, cancel) in self.title_workers.drain() {
            cancel.cancel();
        }
    }

    pub(super) fn title_for_input(&mut self, id: &str, text: &str) {
        if self.cfg.auto_titles == AutoTitles::PerMessage {
            self.cancel_title(id);
            self.request_title(id, Some(text));
        }
    }

    fn request_title(&mut self, id: &str, input: Option<&str>) {
        if self.closing {
            return;
        }
        let Some(meta) = self.sessions.iter().find(|s| s.id == id) else {
            return;
        };
        if !titles::eligible(meta.title_source, self.cfg.auto_titles) {
            return;
        }
        #[cfg(feature = "fiatlux")]
        if self.local.prefs.auto_titles {
            self.notice_l(
                "Local conversation naming is not supported yet.",
                "暂不支持使用本地模型命名对话。",
            );
            return;
        }
        let Some(target) = auto_title_target(&self.connections, &self.cfg) else {
            return;
        };
        let Some(connection) = self.connections.get(target.connection_index) else {
            return;
        };
        let source = if let Some(text) = input {
            let Some(prompt) = titles::latest(&meta.title, text) else {
                return;
            };
            TitleInput::Latest(prompt)
        } else {
            let Ok(files) = self.store.files(id) else { return };
            TitleInput::First(files.journal())
        };
        let mut request = auxiliary_request(connection, &target.model, target.effort.as_deref(), Vec::new());
        let expected_title = meta.title.clone();
        let session_id = id.to_owned();
        let tx = self.worker_tx.clone();
        let cancel = CancelToken::with_timeout(Duration::from_secs(15));
        let receipt = cancel.clone();
        let worker = thread::Builder::new().name("barehand-title".into()).spawn(move || {
            let title = source.generate(&mut request, &receipt);
            let _ = tx.send(WorkerMessage::TitleDone {
                session_id,
                expected_title,
                cancel: receipt,
                title,
            });
        });
        if worker.is_ok() {
            if input.is_none() {
                self.title_attempted.insert(id.to_owned());
            }
            self.title_workers.insert(id.to_owned(), cancel);
        }
    }

    pub(super) fn finish_title(&mut self, id: &str, expected: String, cancel: &CancelToken, title: Option<String>) {
        if !self
            .title_workers
            .get(id)
            .is_some_and(|active| active.same_operation(cancel))
        {
            return;
        }
        self.title_workers.remove(id);
        if !cancel.is_cancelled()
            && let Some(title) = title
        {
            self.apply_auto_title(id, expected, title);
        }
    }

    pub(super) fn apply_auto_title(&mut self, session_id: &str, expected: String, title: String) {
        let Some(meta) = self.sessions.iter_mut().find(|session| session.id == session_id) else {
            return;
        };
        if !titles::eligible(meta.title_source, self.cfg.auto_titles) || !titles::apply(meta, &expected, &title) {
            return;
        }
        self.profile_writes
            .edits
            .entry(meta.id.clone())
            .or_default()
            .generated(expected, title);
        self.menubar_rows.update_one(meta);
        self.invalidate_session_queries();
    }

    /// Return every queued message of `session_id` to the composer, unsent.
    fn abandon_waiting(&mut self, session_id: &str) {
        if let Some(messages) = self.waiting.remove(session_id) {
            self.restore_unsent(session_id, messages);
        }
    }

    /// Unacknowledged steers become ordinary follow-ups. Never send a queued
    /// message through a fallback connection if its chosen model is unavailable.
    pub(super) fn start_next_waiting(&mut self, ctx: &Context, session_id: &str) -> bool {
        if self.workers.contains_key(session_id) || self.send_prep_for(session_id) {
            return true;
        }
        let Some(waiting) = self.waiting.get_mut(session_id) else {
            return false;
        };
        for message in waiting.iter_mut() {
            if message.mode == outbox::WaitingMode::Steer {
                message.mode = outbox::WaitingMode::Queue;
            }
        }
        if waiting
            .first()
            .is_some_and(|message| message.mode == outbox::WaitingMode::Storing)
        {
            return true;
        }
        if waiting.is_empty() {
            self.waiting.remove(session_id);
            return false;
        }
        let Some(meta) = self.sessions.iter().find(|session| session.id == session_id).cloned() else {
            self.abandon_waiting(session_id);
            self.notice_l(
                "The queued message belongs to a conversation that is no longer available.",
                "排队消息所属的对话已不存在。",
            );
            return false;
        };
        let prepared = match prepare_next_waiting(
            meta,
            &self.connections,
            &self.cfg,
            self.engine.is_some() || self.ui_state.tools_disabled,
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.abandon_waiting(session_id);
                self.notice_with(
                    "The queued message was not sent; it is back in the composer",
                    "排队消息未发送，已放回输入框",
                    error,
                );
                return false;
            }
        };
        let PreparedNextTurn { meta, choice } = prepared;
        if !self.save_dispatch_target(&meta) {
            return false;
        }
        let Some(waiting) = self.waiting.get_mut(session_id) else {
            return false;
        };
        let next = waiting.remove(0);
        if waiting.is_empty() {
            self.waiting.remove(session_id);
        }
        self.waiting_expanded.remove(&next.id);

        self.index_session(meta.clone());
        let supports_image = choice.model.supports_image();
        let supports_audio = choice.model.supports_audio();
        let (images, audio) = Self::queued_media_sources(&next.attachments, supports_audio);
        let send = QueuedSend {
            message: next,
            meta,
            choice,
        };
        if images.is_empty() && audio.is_empty() {
            self.complete_queued_prep(send, Ok(SendPrepared::default()));
            return true;
        }
        let mode = MediaMode::Send {
            image: supports_image,
            audio: supports_audio,
        };
        match self.spawn_media_worker(ctx, session_id, audio, images, mode, None) {
            Ok(job) => {
                self.track_send_prep(SendPrepKind::Queued(Box::new(send)), job);
                true
            }
            Err(error) => {
                self.waiting.entry(send.meta.id).or_default().insert(0, send.message);
                self.notice_with("The queued message could not be prepared", "无法准备排队消息", error);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn worker_unwind_receipts_precede_completion_and_seal_the_turn() {
        use barehand_core::session::{JournalEvent, SessionFiles, read_journal};
        let root = crate::test_support::temp_dir("worker-unwind");
        let files = SessionFiles::new(&root);
        let requests = barehand_agent::TrimRequests::default();
        assert!(requests.request());
        let (tx, rx) = mpsc::sync_channel(3);
        thread::scope(|scope| {
            scope.spawn(|| {
                let outcome = guarded_turn(
                    &files,
                    &requests,
                    Default::default(),
                    |event| {
                        tx.send(WorkerMessage::Event {
                            session_id: "test".into(),
                            event,
                        })
                        .unwrap();
                    },
                    |emit| {
                        emit(AgentEvent::InputAccepted);
                        panic!("test panic after input acceptance")
                    },
                );
                tx.send(WorkerMessage::Done {
                    session_id: "test".into(),
                    outcome,
                })
                .unwrap();
            });
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerMessage::Event {
                event: AgentEvent::InputAccepted,
                ..
            })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerMessage::Event {
                event: AgentEvent::ContextTrimmed(Err(_)),
                ..
            })
        ));
        assert!(matches!(rx.try_recv(), Ok(WorkerMessage::Done{outcome,..}) if outcome.status == TurnStatus::Error));
        assert!(requests.close_unserved().is_none() && !requests.request());
        assert!(matches!(read_journal(&files).as_slice(), [JournalEvent::TurnEnd{status,..}] if status == "error"));
        let _ = std::fs::remove_dir_all(root);
    }
}
