//! The right-hand workbench.
//!
//! Changes reviews per-turn checkpoints and undoes them; Context inspects and trims the transcript.
//! The Files tab shows the conversation's working folder and session data in a lazy file tree
//! with a filter; files open through the shell. The Git tab shows status, diffs, staging, commit,
//! history and branches. The Shell tab is the shell tool's console: one persistent PowerShell
//! ConPTY per conversation that the model's shell tool runs commands in (the person can type in
//! it). Every hidden shell is still pumped so switching conversations keeps the same terminal.
//! Browser embeds the system WebView2 for sites and local documents.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;

use barehand_core::config::{Language, TokenEstimation};
use barehand_core::script::ShellInstance;
use barehand_terminal::pipe::Pty as PtyTrait;
use barehand_terminal::{Dock, FRAME_BYTES, Io, Reduced, Terminal};
use barehand_ui::fonts;
use barehand_ui::motion;
use barehand_ui::theme::{self, Palette};
use barehand_ui::widgets::{self, ButtonKind, layout_text, paint_galley, truncated_line, wash};
use egui::{Color32, CursorIcon, FontId, Id, Pos2, Rect, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2};

use super::App;
use crate::gui::background;
use crate::gui::context_view::TrimMode;
use crate::gui::dropdown::{self, menu_item, menu_item_checked, menu_separator, section_label};
use crate::gui::i18n::t;
use crate::gui::preview::{
    self, PreviewState, WORKBENCH_FIELD_HEIGHT, WORKBENCH_FIELD_INSET_X, WORKBENCH_FIELD_RADIUS,
};
use crate::gui::shell_shared::{SharedTerminal, TerminalLaunch};
use crate::gui::workbench_header;

const MAX_TREE_ENTRIES: usize = 2000;
const MAX_FILTER_MATCHES: usize = 200;
const MAX_FILTER_VISITS: usize = 10_000;
const MAX_PROJECT_SCRIPTS: usize = 10;
const HEADER: f32 = super::HEADER_HEIGHT;

const TREE_ROW_HEIGHT: f32 = 30.0;
const TREE_ROW_GAP: f32 = 3.0;
const TREE_PITCH: f32 = TREE_ROW_HEIGHT + TREE_ROW_GAP;
const TREE_ARROW_X: f32 = 7.0;
const TREE_ICON_X: f32 = TREE_ARROW_X + 17.0;
const TREE_LEADING: f32 = TREE_ICON_X + 13.0;
const TREE_MIN_NAME: f32 = 48.0;
const TREE_META_GAP: f32 = 8.0;
const TREE_INSET: f32 = 4.0;
const TREE_INDENT: f32 = 14.0;

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug)]
pub(super) enum Tab {
    Changes,
    Context,
    #[default]
    Files,
    Git,
    Preview,
    Shell,
}

struct IdleTrim {
    session: String,
    worker: background::Worker<Result<bool, String>>,
}

/// Workbench state owned by one window.
#[derive(Default)]
pub(super) struct Workbench {
    pub open: bool,
    /// The selector chip painted this frame; it is a client-area control in the native title bar.
    pub(super) selector_rect: Option<Rect>,
    tab: Tab,
    /// The last permanent page, so closing the browser tab that owns the workbench returns there.
    last_page: Tab,
    tab_menu: bool,
    pending_open: Option<PathBuf>,
    /// A local link asked Files to select a path. It lives outside `FilesState` because the first
    /// draw binds the conversation and replaces that state, and it is applied after the bind.
    pending_reveal: Option<PathBuf>,
    files: FilesState,
    git: crate::gui::git_panel::GitState,
    changes: crate::gui::changes_panel::ChangesState,
    terminal: TerminalState,
    preview: PreviewState,
    painted_browser: Option<u64>,
    context: crate::gui::context_view::ContextState,
    trim: Option<IdleTrim>,
    /// The process's one background reader; `None` when its thread could not start.
    queue: Option<background::Queue>,
    /// A "Save a copy" running on its own worker: the destination dialog is synchronous by design
    /// (it is modal), but the copy itself never runs on the UI thread.
    save_copy: Option<CopyJob>,
}

/// One file copy in flight for the Files tab's "Save a copy". The copy runs on its own thread and
/// reports back through the worker's mailbox; dropping the job cancels it.
struct CopyJob {
    source: PathBuf,
    destination: PathBuf,
    worker: background::Worker<Result<(), String>>,
}

/// What a finished copy reports back to the app.
pub(super) enum CopyOutcome {
    Saved {
        destination: PathBuf,
    },
    Failed {
        source: PathBuf,
        destination: PathBuf,
        error: String,
    },
}

impl Workbench {
    /// The workbench's background pieces: the terminal's output waker (the host's coalesced wake)
    /// and the one worker all of its file, Git and checkpoint reads run on.
    pub(super) fn with_waker(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        // A worker that cannot start leaves every view drawing whatever it already holds.
        let queue = background::Queue::start(Arc::clone(&wake)).ok();
        Self {
            terminal: TerminalState {
                wake: Some(wake),
                ..Default::default()
            },
            queue,
            ..Default::default()
        }
    }

    /// Start the reads the frame's views asked for. Called once per frame before drawing, with
    /// the conversation's session data folder and working folder.
    pub(super) fn begin_frame(
        &mut self,
        ctx: &egui::Context,
        session: Option<&Path>,
        cwd: Option<&Path>,
        method: TokenEstimation,
    ) {
        self.git.ensure_context(cwd);
        self.changes.set_context(session, cwd);
        self.context.set_context(session, method);
        // Landed reads first: every view draws what its worker stored since the last frame.
        self.changes.collect();
        self.git.collect();
        self.context.collect();
        let visible = self.open && self.tab == Tab::Context;
        self.context.update(ctx, visible);
        let visible = self.open && self.tab == Tab::Changes;
        self.changes.update(ctx, self.queue.as_mut().filter(|_| visible));
        self.preview.collect_favicons(ctx);
        self.files.collect();
        if !self.open || self.tab != Tab::Git {
            self.git.suspend_reads();
        }
        if !self.open || self.tab != Tab::Files {
            self.files.cancel_listing();
        }
        let Some(queue) = &mut self.queue else {
            return;
        };
        // Hidden tabs retain their dirty bit, not a place ahead of the visible reader.
        if !self.open {
            return;
        }
        if self.tab == Tab::Git && !self.git.busy() {
            if std::mem::take(&mut self.git.needs_refresh) {
                self.git.request(queue);
            }
            self.git.request_patches(queue);
        }
        if self.tab == Tab::Files {
            if self.files.workspace_menu {
                self.files.request_scripts(queue);
            }
            // A second expansion can reuse the first read. Refresh, filter and
            // context changes already cancel the old slot at the point of invalidation.
            if self.files.requested && !self.files.slot.pending() {
                self.files.request(queue);
            }
        }
    }

    pub(super) fn update_preview_state(
        &mut self,
        state: barehand_platform::webview::PreviewSnapshot,
        language: Language,
    ) {
        self.preview.update(self.queue.as_ref(), state, language);
    }

    pub(super) fn preview_context(&mut self, session: Option<&str>) {
        self.preview.ensure_context(session);
    }

    pub(super) fn preview_tabs(&self) -> &PreviewState {
        &self.preview
    }

    pub(super) fn take_preview_notice(&mut self) -> Option<String> {
        self.preview.take_notice()
    }

    pub(super) fn edit_address(
        &mut self,
        ctx: &egui::Context,
        id: egui::Id,
        action: crate::gui::context_menu::EditAction,
        language: barehand_core::config::Language,
    ) -> Result<(), String> {
        if self.open && self.tab == Tab::Preview {
            self.preview.edit_address(ctx, id, action, language)?;
        }
        Ok(())
    }

    pub(super) fn show(&mut self, tab: Tab) {
        self.open = true;
        self.activate(tab);
    }

    /// The background reader, for a view outside the workbench that needs one job of its own.
    pub(super) fn queue_mut(&mut self) -> Option<&mut background::Queue> {
        self.queue.as_mut()
    }

    /// Open the workbench on the latest change and start its undo confirmation.
    pub(super) fn show_changes_undo(&mut self, session: Option<&Path>, cwd: Option<&Path>) {
        self.show(Tab::Changes);
        if let (Some(session), Some(cwd)) = (session, cwd) {
            self.changes.request_undo_latest(session, cwd);
        }
    }

    /// Defer shell dispatch until the workbench borrows have ended.
    pub(super) fn open_file(&mut self, path: PathBuf) {
        self.show(Tab::Files);
        self.pending_open = Some(path);
    }

    /// Open a link's destination in a Workbench browser tab. False means the bounded tab set is
    /// full; the caller owns the user-facing explanation.
    pub(super) fn open_preview_url(&mut self, url: String) -> bool {
        if !self.preview.add_tab(Some(url)) {
            return false;
        }
        self.show(Tab::Preview);
        true
    }

    /// Show a local link's file in the Files tree. The tree is lazy, so the reveal waits for the
    /// listing, expands the ancestors, clears a filter that hides the file and scrolls to it; the
    /// file is never opened in an external application.
    pub(super) fn show_file(&mut self, path: PathBuf) {
        self.show(Tab::Files);
        self.pending_reveal = Some(path);
    }

    fn take_pending_open_action(&mut self) -> Option<FileAction> {
        self.pending_open.take().map(FileAction::OpenDefault)
    }

    /// Drop shells whose context uses this workspace, before its files move.
    pub(super) fn stop_terminals_for_workspace(&mut self, cwd: &Path) {
        let prefix = format!("{:?}|", Some(cwd.to_path_buf()));
        self.terminal
            .sessions
            .retain(|context, _| !context.starts_with(&prefix));
        self.terminal.failed.retain(|context, _| !context.starts_with(&prefix));
        self.terminal.pending.retain(|context, _| !context.starts_with(&prefix));
    }

    /// Drop the shells of one conversation that was deleted. A running turn already keeps its own
    /// `Arc<SharedTerminal>`, so deleting a busy conversation is refused in the app before this.
    pub(super) fn stop_terminals_for_session(&mut self, session_id: &str) {
        self.terminal
            .sessions
            .retain(|context, _| !terminal_context_is_session(context, session_id));
        self.terminal
            .failed
            .retain(|context, _| !terminal_context_is_session(context, session_id));
        self.terminal
            .pending
            .retain(|context, _| !terminal_context_is_session(context, session_id));
    }

    /// Forget cached Files-tab folders so the next draw rereads the working folder.
    pub(super) fn refresh_files(&mut self) {
        // A background edit invalidates directory contents, not the person's selection,
        // expanded branches, query, or scroll position.
        self.files.refresh_tree();
        self.files.invalidate_scripts();
    }

    /// Start "Save a copy": pick the destination on the UI thread (the native picker is modal by
    /// design), then copy on a worker so a large file never freezes the window. Returns whether a
    /// copy started; nothing is queued when the picker was cancelled.
    fn start_save_copy(&mut self, ctx: &egui::Context, source: &Path) -> Result<bool, String> {
        if self.save_copy.is_some() {
            return Err("A copy is already being saved.".to_owned());
        }
        let Some(destination) = choose_copy_destination(source)? else {
            return Ok(false);
        };
        let from = source.to_path_buf();
        let to = destination.clone();
        let worker = background::Worker::spawn(ctx, "barehand-save-copy", move |_, done| {
            let result = barehand_core::paths::atomic_copy(&from, &to).map_err(|error| error.to_string());
            let _ = done.send(result);
        })
        .map_err(|error| error.to_string())?;
        self.save_copy = Some(CopyJob {
            source: source.to_path_buf(),
            destination,
            worker,
        });
        Ok(true)
    }

    pub(super) fn saving_copy(&self) -> bool {
        self.save_copy.is_some()
    }

    /// Poll the running copy. Called every frame by the app; the completion toast uses both paths
    /// on failure so it is clear which copy did not land.
    pub(super) fn poll_save_copy(&mut self) -> Option<CopyOutcome> {
        let job = self.save_copy.as_ref()?;
        let result = match job.worker.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("The copy worker stopped.".to_owned()),
        };
        let job = self.save_copy.take()?;
        Some(match result {
            Ok(()) => CopyOutcome::Saved {
                destination: job.destination,
            },
            Err(error) => CopyOutcome::Failed {
                source: job.source,
                destination: job.destination,
                error,
            },
        })
    }
}

impl Workbench {
    fn scroll_id(&self, cwd: Option<&Path>, session: Option<&Path>) -> Id {
        let id = Id::unique(("barehand-workbench-scroll", self.tab, cwd, session));
        match self.tab {
            Tab::Git => id.with(self.git.scroll_key()),
            _ => id,
        }
    }

    /// Show a tab and mark its data stale, so the next frame reads it on the worker.
    fn activate(&mut self, tab: Tab) {
        if self.tab == Tab::Files && tab != Tab::Files {
            self.files.close_menus();
            self.files.cancel_listing();
        }
        self.tab = tab;
        if tab != Tab::Preview {
            self.last_page = tab;
        }
        match tab {
            Tab::Git => self.git.request_refresh(),
            Tab::Files => self.refresh_files(),
            Tab::Changes | Tab::Context | Tab::Preview | Tab::Shell => {}
        }
    }

    /// Close the workbench as one logical action: `open` flips and every transient workbench-owned
    /// surface closes immediately, before the exit slide rather than when it finishes.
    pub(super) fn close(&mut self) {
        self.open = false;
        self.clear_transient_surfaces();
    }

    pub(super) fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.show(self.tab);
        }
    }

    /// Keep diff payloads until the exit slide finishes. Reopen at the same path and scroll offset.
    pub(super) fn release_closed_payloads(&mut self) {
        self.clear_transient_surfaces();
        self.changes.release_payloads();
        self.git.release_payloads();
    }

    /// Menus the workbench owns are transient surfaces: a hidden workbench must not reopen with one
    /// still showing, and the selector would otherwise come back after a keyboard dismissal.
    fn clear_transient_surfaces(&mut self) {
        self.tab_menu = false;
        self.files.close_menus();
        self.files.cancel_listing();
    }

    fn sync_open_state(&mut self) {
        if !self.open {
            self.clear_transient_surfaces();
        }
    }

    pub(super) fn selector_open(&self) -> bool {
        self.tab_menu
    }

    fn begin_page<'a>(&mut self, ctx: &egui::Context, context: &'a str) -> PageBodyKey<'a> {
        let key = workbench_page_body_key(self, context);
        let browser = match key {
            PageBodyKey::Browser(id) => Some(id),
            _ => None,
        };
        if let Some(previous) = self.painted_browser
            && browser != Some(previous)
            && !self.preview.retained().any(|id| id == previous)
        {
            // The HWND isn't in egui's exit snapshot. Replaying just its backdrop
            // over a fading-in replacement would expose a blank page on close.
            motion::cancel_slides(ctx, Id::unique("workbench-page-slides"));
            reveal_page(ctx, &key);
        }
        self.painted_browser = browser;
        key
    }

    fn restore_after_last_browser_tab(&mut self) {
        if self.tab == Tab::Preview && !self.preview.has_tabs() {
            self.activate(self.last_page);
            self.tab_menu = false;
        }
    }

    fn close_browser_tab(&mut self, index: usize) {
        self.preview.close_tab(index);
        self.restore_after_last_browser_tab();
    }

    /// A branch switch in the header must refresh the Git panel when it is open.
    pub(super) fn refresh_git(&mut self) {
        self.git.request_refresh();
    }

    pub(super) fn quick_git(&mut self, ctx: &egui::Context, cwd: Option<&Path>) -> crate::gui::git_panel::QuickAction {
        self.git.ensure_context(cwd);
        self.git.quick_cached(ctx)
    }

    /// Opening the overview asks for a fresh answer without blocking the opening frame.
    pub(super) fn invalidate_quick_git(&mut self) {
        self.git.invalidate_quick();
    }

    pub(super) fn quick_git_suggestion(&self, title: Option<&str>) -> String {
        self.git.suggested_commit_message(title)
    }

    pub(super) fn git_busy(&self) -> bool {
        self.git.busy()
    }

    pub(super) fn restoring(&self) -> bool {
        self.changes.busy()
    }

    pub(super) fn confirming(&self) -> bool {
        self.changes.confirming() || self.context.confirming()
    }

    pub(super) fn trimming(&self) -> bool {
        self.trim.is_some()
    }

    pub(super) fn poll_trim(&mut self) -> Option<(String, Result<bool, String>)> {
        let result = match self.trim.as_ref()?.worker.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("Context trim stopped unexpectedly.".into()),
        };
        Some((self.trim.take()?.session, result))
    }

    pub(super) fn poll_restore(&mut self) -> Option<crate::gui::changes_panel::RestoreReceipt> {
        let result = self.changes.poll_restore()?;
        self.refresh_files();
        self.refresh_git();
        Some(result)
    }

    pub(super) fn poll_git(&mut self, cwd: Option<&Path>) -> Option<crate::gui::git_panel::WriteResult> {
        self.git.poll_write(cwd)
    }

    pub(super) fn run_quick_git(
        &mut self,
        ctx: &egui::Context,
        action: crate::gui::git_panel::QuickAction,
        message: String,
    ) {
        self.git.dispatch_quick(ctx, action, message);
    }

    /// Keep every terminal child drained while the workbench is closed. The UI clears terminal focus
    /// because nothing in the workbench can own the keyboard then.
    pub(super) fn pump_terminals(&mut self) {
        self.terminal.focused = false;
        self.terminal.pump_all();
    }

    pub(super) fn terminal_focused(&self) -> bool {
        self.terminal.focused
    }

    pub(super) fn ensure_shared_shell(
        &mut self,
        context: &str,
        engine: Option<&ShellInstance>,
        cwd: &Path,
    ) -> Option<Arc<dyn barehand_shell::SharedShell>> {
        self.terminal.reserve(context, engine, cwd);
        self.terminal.shared_shell_for(context)
    }

    pub(super) fn terminal_error(&mut self, error: String) {
        self.terminal.error = Some(error);
    }

    /// Type a package.json script into the active shell terminal, the way a person would.
    pub(super) fn run_project_script(
        &mut self,
        command: &str,
        context: &str,
        engine: Option<&ShellInstance>,
        cwd: &Path,
    ) {
        self.activate(Tab::Shell);
        self.terminal.activate(context, engine, cwd);
        if let Some(pending) = self.terminal.pending.get_mut(context) {
            pending.scripts.push(command.to_owned());
        } else if let Some(session) = self.terminal.active_shell_mut() {
            self.terminal.error = session.type_script(command).err();
            self.terminal.focused = self.terminal.error.is_none();
        }
    }
}

struct PendingShell {
    launch: Arc<TerminalLaunch>,
    requested: bool,
    scripts: Vec<String>,
}

struct ShellSession {
    term: Terminal,
    bridge: Arc<SharedTerminal>,
    dock: Dock,
}

impl ShellSession {
    fn type_script(&self, command: &str) -> Result<(), String> {
        self.bridge
            .pty
            .write_line(command)
            .map_err(|error| format!("Could not run the project script: {error}"))?;
        self.bridge.note_user_input(command.as_bytes());
        self.bridge.note_user_input(b"\r");
        Ok(())
    }
}

struct SharedPty<'a> {
    bridge: &'a SharedTerminal,
    /// The last failed write, reported by the caller that owns the terminal state.
    write_error: Option<String>,
}

impl PtyTrait for SharedPty<'_> {
    fn read_bytes(&mut self, max: usize) -> Vec<u8> {
        self.bridge.pty.read_bytes(max)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        match self.bridge.pty.write_bytes(bytes) {
            Ok(_) => self.bridge.note_user_input(bytes),
            Err(error) => self.write_error = Some(error.to_string()),
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let _ = self.bridge.pty.resize(cols, rows);
    }
}

#[derive(Default)]
struct TerminalState {
    context: String,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    // A quiet prompt may still own user processes, variables and scrollback.
    // Retire only unstarted reservations or exited shells, never a live terminal.
    sessions: HashMap<String, ShellSession>,
    pending: HashMap<String, PendingShell>,
    error: Option<String>,
    error_ink: Option<Arc<egui::Galley>>,
    focused: bool,
    /// Contexts whose shell could not be started. Retried only when the person asks to retry,
    /// so a broken launch does not rebuild its setup file and spawn on every repaint.
    failed: HashMap<String, String>,
}

impl TerminalState {
    /// Make the visible tab's context active, keeping every context's shell alive.
    fn activate(&mut self, context: &str, engine: Option<&ShellInstance>, cwd: &Path) {
        if self.context != context {
            self.context = context.to_owned();
            // A background launch can fail before this conversation is ever shown. Restore
            // its reason and Retry control when switching back, without spawning every frame.
            self.error_ink = None;
            self.error = self.failed.get(context).cloned();
            self.focused = false;
        }
        self.reserve(context, engine, cwd);
        let Some(pending) = self.pending.get_mut(context) else {
            return;
        };
        if pending.requested || pending.launch.poll().is_some() {
            return;
        }
        pending.requested = true;
        let launch = Arc::clone(&pending.launch);
        if let Err(error) = std::thread::Builder::new()
            .name("barehand-terminal".into())
            .spawn(move || {
                let _ = launch.start();
            })
        {
            self.pending.remove(context);
            self.launch_failed(context, format!("The terminal worker could not start: {error}"));
        }
    }

    fn reserve(&mut self, context: &str, engine: Option<&ShellInstance>, cwd: &Path) {
        if let Some(session) = self.sessions.get(context) {
            if !session.bridge.pty.is_exit() {
                return;
            }
            self.sessions.remove(context);
        }
        if self.pending.contains_key(context) || self.failed.contains_key(context) {
            return;
        }
        if let Some(engine) = engine {
            self.pending.insert(
                context.to_owned(),
                PendingShell {
                    launch: Arc::new(TerminalLaunch::new(&engine.path, cwd, self.wake.clone())),
                    requested: false,
                    scripts: Vec::new(),
                },
            );
        } else if self.context == context {
            self.error
                .get_or_insert_with(|| "PowerShell 7 or Windows PowerShell 5.1 was not found.".into());
        }
    }

    fn poll_launches(&mut self) {
        self.pending.retain(|context, pending| {
            // If the turn dropped its last handle without a tool call there is no
            // process, screen buffer, setup script or worker to keep around.
            let unused = !pending.requested && Arc::strong_count(&pending.launch) == 1;
            let Some(result) = pending.launch.poll() else {
                return !unused;
            };
            let active = self.context == *context;
            match result {
                Ok(bridge) => {
                    let (cols, rows) = bridge.pty.size();
                    let mut dock = Dock::new();
                    dock.set_new_enabled(false);
                    let session = ShellSession {
                        term: Terminal::new(cols, rows),
                        bridge: Arc::clone(bridge),
                        dock,
                    };
                    let error = pending
                        .scripts
                        .iter()
                        .try_for_each(|command| session.type_script(command))
                        .err();
                    self.sessions.insert(context.clone(), session);
                    if active {
                        self.focused |= !pending.scripts.is_empty() && error.is_none();
                        self.error = error;
                    }
                }
                Err(error) => {
                    let message = format!("The terminal could not start: {error}");
                    if active {
                        self.error = Some(message.clone());
                    }
                    self.failed.insert(context.clone(), message);
                }
            }
            false
        });
    }

    fn launch_failed(&mut self, context: &str, message: String) {
        if self.context == context {
            self.error = Some(message.clone());
        }
        self.failed.insert(context.to_owned(), message);
    }

    fn active_shell_mut(&mut self) -> Option<&mut ShellSession> {
        let Self { sessions, context, .. } = self;
        sessions.get_mut(context)
    }

    fn pump_session(session: &mut ShellSession) {
        let mut pty = SharedPty {
            bridge: &session.bridge,
            write_error: None,
        };
        let _ = barehand_terminal::pump(&mut session.term, &mut pty, &mut session.dock, FRAME_BYTES);
    }

    /// Keep every background shell alive while another conversation is on screen.
    fn pump_all(&mut self) {
        self.poll_launches();
        for session in self.sessions.values_mut() {
            Self::pump_session(session);
        }
    }

    fn pump_hidden(&mut self, active: &str) {
        self.poll_launches();
        for (context, session) in self.sessions.iter_mut() {
            if context != active {
                Self::pump_session(session);
            }
        }
    }

    fn shared_shell_for(&self, context: &str) -> Option<Arc<dyn barehand_shell::SharedShell>> {
        if let Some(session) = self.sessions.get(context) {
            return Some(session.bridge.clone());
        }
        self.pending
            .get(context)
            .map(|pending| pending.launch.clone() as Arc<dyn barehand_shell::SharedShell>)
    }
}

/// Terminal contexts are `format!("{cwd:?}|{session:?}")`; match the session half exactly so a
/// deleted conversation's shell can be dropped without touching the same folder's other shells.
fn terminal_context_is_session(context: &str, session_id: &str) -> bool {
    context
        .rsplit_once('|')
        .is_some_and(|(_, session)| session == format!("{:?}", Some(session_id)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootKind {
    Working,
    Session,
}

impl RootKind {
    fn label(self, language: Language) -> &'static str {
        match self {
            Self::Working => t(language, "Working folder", "工作文件夹"),
            Self::Session => t(language, "Session data", "对话数据"),
        }
    }
}

struct TreeRoot {
    kind: RootKind,
    path: PathBuf,
}

struct Entry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size: u64,
    modified: Option<u64>,
}

impl Entry {
    fn read(file: &std::fs::DirEntry, name: String, path: PathBuf, is_dir: bool) -> Self {
        let metadata = file.metadata().ok();
        let modified = metadata
            .as_ref()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|age| age.as_secs());
        Self {
            path,
            name,
            is_dir,
            size: metadata.map_or(0, |m| m.len()),
            modified,
        }
    }
}

// One owner for paths, names and metadata. A projection is invalidated before replacing its listing.
#[derive(Default)]
struct ListingCache {
    folders: HashMap<PathBuf, std::ops::Range<usize>>,
    entries: Vec<Entry>,
    recent: Vec<u16>,
    incomplete: bool,
}

impl ListingCache {
    fn insert(&mut self, folder: PathBuf, entries: Vec<Entry>) {
        let start = self.entries.len();
        if start == 0 {
            self.entries = entries;
        } else {
            self.entries.extend(entries);
        }
        self.finish_folder(folder, start);
    }

    // Directory-local offsets survive appending a worker result. Sort once off the UI thread;
    // the original name order is the tie-breaker in either view.
    fn finish_folder(&mut self, folder: PathBuf, start: usize) {
        let entries = &self.entries[start..];
        let count = u16::try_from(entries.len()).expect("folder reads and filter hits are capped");
        self.recent.extend(0..count);
        self.recent[start..].sort_unstable_by_key(|&offset| {
            let entry = &entries[usize::from(offset)];
            (!entry.is_dir, std::cmp::Reverse(entry.modified), offset)
        });
        self.folders.insert(folder, start..self.entries.len());
    }
}

#[derive(Clone, Copy)]
struct Row {
    entry: usize,
    root: usize,
    depth: usize,
    expanded: bool,
}

fn file_row_id(context: Option<Id>, root: usize, path: &Path) -> Id {
    Id::unique(("workbench-file", context, root, path))
}

struct TreeFold {
    path: PathBuf,
    open: bool,
    progress: f32,
    lines: std::ops::Range<usize>,
}

// Only changing subtrees split the fixed-pitch virtual list. Nested folds are
// measured inside-out so reversing a parent never jumps a partially open child.
#[derive(Clone)]
struct TreeSpan<'a> {
    lines: std::ops::Range<usize>,
    folds: &'a [TreeFold],
}

impl<'a> TreeSpan<'a> {
    fn split(&mut self) -> Option<(std::ops::Range<usize>, Self, f32)> {
        let (fold, rest) = self.folds.split_first()?;
        let n = rest.partition_point(|f| f.lines.start < fold.lines.end);
        let before = self.lines.start..fold.lines.start;
        self.lines.start = fold.lines.end;
        self.folds = &rest[n..];
        Some((
            before,
            Self {
                lines: fold.lines.clone(),
                folds: &rest[..n],
            },
            fold.progress,
        ))
    }

    fn height(mut self) -> f32 {
        let mut rows = 0.0;
        while let Some((before, children, progress)) = self.split() {
            rows += before.len() as f32 + children.height() * progress;
        }
        rows + self.lines.len() as f32
    }

    fn visit(
        mut self,
        mut top: f32,
        clip: f32,
        opacity: f32,
        draw: &mut impl FnMut(std::ops::Range<usize>, f32, f32, f32),
    ) {
        while let Some((before, children, progress)) = self.split() {
            if top >= clip {
                return;
            }
            let start = top + before.len() as f32;
            draw(before, top, start.min(clip), opacity);
            top = start + children.clone().height() * progress;
            if top > start && clip > start {
                children.visit(start, top.min(clip), opacity * progress, draw);
            }
        }
        if top < clip {
            draw(self.lines, top, clip, opacity);
        }
    }
}

#[derive(Default)]
struct FileMenu {
    open: Option<Id>,
    pending: background::Slot<Option<String>>,
    // Keep the menu's contents stable during its exit animation.
    preview: Option<(Id, String)>,
}

impl FileMenu {
    fn request(&mut self, id: Id, row: &Entry, queue: Option<&background::Queue>) {
        self.open = Some(id);
        self.preview = None;
        if !row.is_dir
            && let Some(queue) = queue
        {
            let path = row.path.clone();
            self.pending
                .request(queue, move |_| barehand_platform::webview::preview_file_url(&path));
        } else {
            self.pending = Default::default();
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if !self.pending.pending() {
            return;
        }
        if preview::menu_interrupted(ctx) {
            *self = Self::default();
        } else if let Some(url) = self.pending.take() {
            self.preview = self.open.zip(url);
        }
    }
}

struct FilesState {
    context: Option<Id>,
    roots: Vec<TreeRoot>,
    tree: ListingCache,
    expanded: HashSet<PathBuf>,
    folds: Vec<TreeFold>,
    refresh: bool,
    filter: String,
    matches: ListingCache,

    selected: Option<PathBuf>,
    /// A reveal asked for by a local link: the selected row is scrolled into view once it exists
    /// in the listing, regardless of whether it is inside the current virtualized slice.
    reveal_scroll: bool,
    recent: bool,
    row_menu: FileMenu,
    workspace_menu: bool,
    workspace_scripts: Option<ProjectScripts>,
    script_slot: background::Slot<ProjectScripts>,
    rows: Vec<Row>,
    rows_recent: Option<bool>,
    requested: bool,
    slot: background::Slot<Listing>,
}

#[derive(Debug)]
enum FileAction {
    CopyPath(String),
    OpenEditor(PathBuf),
    Reveal(PathBuf),
    OpenBrowser(String),
    OpenDefault(PathBuf),
    OpenInWorkbench(String),
    SaveCopy(PathBuf),
    RunScript(String),
}

impl Default for FilesState {
    fn default() -> Self {
        Self {
            context: None,
            roots: Vec::new(),
            tree: ListingCache::default(),
            expanded: HashSet::new(),
            folds: Vec::new(),
            refresh: true,
            filter: String::new(),
            matches: ListingCache::default(),
            selected: None,
            reveal_scroll: false,
            recent: false,
            row_menu: FileMenu::default(),
            workspace_menu: false,
            workspace_scripts: None,
            script_slot: background::Slot::empty(),
            rows: Vec::new(),
            rows_recent: None,
            requested: true,
            slot: background::Slot::empty(),
        }
    }
}

impl FilesState {
    /// Point the tab at this conversation's folders. Only a real change resets the tab.
    fn set_context(&mut self, cwd: Option<&Path>, session: Option<&Path>) {
        let session = session.filter(|&p| Some(p) != cwd);
        let key = Id::unique((cwd, session));
        if self.context == Some(key) {
            return;
        }
        // A project draft is already a working tree. Publishing its first message
        // adds one root, not a new project. Never reuse a listing from another view.
        if let Some(path) = session
            && let [root] = self.roots.as_slice()
            && root.kind == RootKind::Working
            && Some(root.path.as_path()) == cwd
        {
            self.cancel_listing();
            self.roots.push(TreeRoot {
                kind: RootKind::Session,
                path: path.to_path_buf(),
            });
            self.context = Some(key);
            self.rows_recent = None;
            self.requested = true;
            return;
        }
        self.reset();
        self.context = Some(key);
        for (kind, path) in [(RootKind::Working, cwd), (RootKind::Session, session)] {
            if let Some(path) = path {
                self.roots.push(TreeRoot {
                    kind,
                    path: path.to_path_buf(),
                });
            }
        }
    }

    /// Forget every folder listing and selection; the next frame rereads the roots on the worker.
    fn reset(&mut self) {
        *self = Self {
            recent: self.recent,
            ..Default::default()
        };
    }

    fn cancel_listing(&mut self) {
        if self.slot.pending() {
            self.slot = background::Slot::empty();
            self.requested = true;
        }
    }

    fn refresh_tree(&mut self) {
        // A queued refresh must not be acknowledged by an older listing landing next frame.
        self.cancel_listing();
        self.refresh = true;
        self.requested = true;
    }

    fn request(&mut self, queue: &background::Queue) {
        self.requested = false;
        if self.roots.is_empty() {
            return;
        }
        let query = self.filter.trim();
        if !query.is_empty() {
            let query = query.to_owned();
            let roots: Vec<_> = self.roots.iter().map(|root| root.path.clone()).collect();
            self.slot
                .request(queue, move |cancel| Listing::Filter(walk(&roots, &query, cancel)));
            return;
        }
        let replace = self.refresh;
        let folders: Vec<_> = self
            .roots
            .iter()
            .map(|root| &root.path)
            .chain(
                self.expanded
                    .iter()
                    .filter(|path| !self.roots.iter().any(|r| r.path == **path)),
            )
            .filter(|path| replace || !self.tree.folders.contains_key(*path))
            .cloned()
            .collect();
        if folders.is_empty() {
            return;
        }
        self.slot.request(queue, move |cancelled| {
            let mut listed = ListingCache::default();
            for folder in folders {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let (entries, more) = list_folder(&folder, cancelled);
                listed.incomplete |= more;
                listed.insert(folder, entries);
            }
            Listing::Tree { replace, listed }
        });
    }

    fn collect(&mut self) {
        if let Some(scripts) = self.script_slot.take() {
            self.workspace_scripts = Some(scripts);
        }
        let Some(listing) = self.slot.take() else { return };
        self.rows_recent = None;
        match listing {
            Listing::Tree { replace: true, listed } => {
                self.refresh = false;
                self.tree = listed;
            }
            Listing::Tree { replace: false, listed } => {
                // Incremental reads contain only missing folders; existing indices stay valid.
                let offset = self.tree.entries.len();
                self.tree.entries.extend(listed.entries);
                self.tree.recent.extend(listed.recent);
                self.tree.folders.extend(
                    listed
                        .folders
                        .into_iter()
                        .map(|(path, range)| (path, range.start + offset..range.end + offset)),
                );
                self.tree.incomplete |= listed.incomplete;
            }
            Listing::Filter(results) => self.matches = results,
        }
    }

    fn listing(&self) -> &ListingCache {
        if self.filter.trim().is_empty() {
            &self.tree
        } else {
            &self.matches
        }
    }

    fn prepare_rows(&mut self) {
        if self.rows_recent == Some(self.recent) {
            return;
        }
        self.rows_recent = Some(self.recent);
        for fold in &mut self.folds {
            fold.lines = 0..0;
        }
        let listing = if self.filter.trim().is_empty() {
            &self.tree
        } else {
            &self.matches
        };
        self.rows.clear();
        // Iterative DFS: a reveal may expand an entire long Windows path at once.
        // Only descended branches need stack space; the flat case allocates none.
        let mut parents = Vec::new();
        for (root, folder) in self.roots.iter().enumerate() {
            let Some(mut range) = listing.folders.get(&folder.path).cloned() else {
                continue;
            };
            let mut start = range.start;
            loop {
                let Some(i) = range.next() else {
                    let Some(parent) = parents.pop() else { break };
                    (start, range) = parent;
                    continue;
                };
                let index = if self.recent {
                    start + usize::from(listing.recent[i])
                } else {
                    i
                };
                let entry = &listing.entries[index];
                if entry.is_dir && self.roots.iter().any(|r| r.path == entry.path) {
                    continue;
                }
                let expanded = entry.is_dir
                    && (self.expanded.contains(&entry.path) || self.folds.iter().any(|f| f.path == entry.path));
                self.rows.push(Row {
                    entry: index,
                    depth: parents.len(),
                    root,
                    expanded,
                });
                if expanded
                    && let Some(children) = listing.folders.get(&entry.path)
                    && !children.is_empty()
                {
                    parents.push((start, range));
                    start = children.start;
                    range = children.clone();
                }
            }
        }
    }

    fn close_menus(&mut self) {
        self.workspace_menu = false;
        self.row_menu = FileMenu::default();
        self.invalidate_scripts();
    }

    fn invalidate_scripts(&mut self) {
        self.workspace_scripts = None;
        self.script_slot = background::Slot::empty();
    }

    fn request_scripts(&mut self, queue: &background::Queue) {
        if self.workspace_scripts.is_some() || self.script_slot.pending() {
            return;
        }
        let Some(root) = self.roots.iter().find(|root| root.kind == RootKind::Working) else {
            return;
        };
        let path = root.path.clone();
        self.script_slot.request(queue, move |_| ProjectScripts::read(&path));
    }

    fn toggle_folder(&mut self, path: PathBuf) {
        self.reveal_scroll = false;
        let open = !self.expanded.remove(&path);
        if open {
            self.requested |= !self.tree.folders.contains_key(&path);
            self.expanded.insert(path.clone());
        }
        if let Some(fold) = self.folds.iter_mut().find(|fold| fold.path == path) {
            fold.open = open;
        } else {
            if open {
                self.rows_recent = None;
            }
            self.folds.push(TreeFold {
                path,
                open,
                progress: f32::from(!open),
                lines: 0..0,
            });
        }
    }

    fn advance_folds(&mut self, ctx: &egui::Context) {
        let mut invalidate = false;
        self.folds.retain_mut(|fold| {
            if !self.tree.folders.contains_key(&fold.path) {
                invalidate |= !fold.open;
                return fold.open && (self.requested || self.slot.pending());
            }
            let id = Id::unique(("tree-fold", self.context, &fold.path));
            fold.progress = motion::fold_progress(ctx, id, fold.progress, fold.open, motion::SLIDE_SECONDS);
            let running = fold.progress != f32::from(fold.open);
            invalidate |= !running && !fold.open;
            running
        });
        if invalidate {
            self.rows_recent = None;
        }
    }

    fn status(&self, filter_active: bool, language: Language) -> Option<&'static str> {
        if !filter_active {
            return self.tree.incomplete.then(|| {
                t(
                    language,
                    "Some entries could not be read or exceeded the folder limit.",
                    "部分项目无法读取或超出文件夹显示上限。",
                )
            });
        }
        if self.requested || self.slot.pending() {
            return Some(t(language, "Finding files…", "正在查找文件…"));
        }
        if self.matches.incomplete {
            return Some(t(
                language,
                "Search incomplete. Some files may not be shown.",
                "搜索不完整，部分文件可能未显示。",
            ));
        }
        self.matches
            .entries
            .is_empty()
            .then(|| t(language, "No matching files.", "没有匹配的文件。"))
    }

    fn refresh_filter(&mut self) {
        self.folds.clear();
        self.reveal_scroll = false;
        self.rows_recent = None;
        self.row_menu = FileMenu::default();
        self.cancel_listing();
        self.matches = ListingCache::default();
        self.requested = !self.filter.trim().is_empty()
            || self.refresh
            || self.roots.iter().any(|r| !self.tree.folders.contains_key(&r.path))
            || self.expanded.iter().any(|p| !self.tree.folders.contains_key(p));
    }

    /// Select a path a local link asked to see: expand the folders between its root and the row,
    /// drop a filter that would hide it, and scroll it into view when the listing arrives.
    fn reveal(&mut self, path: &Path) {
        let root = self
            .roots
            .iter()
            .filter(|root| {
                path.strip_prefix(&root.path).is_ok_and(|relative| {
                    !relative.as_os_str().is_empty()
                        && relative
                            .components()
                            .all(|part| matches!(part, std::path::Component::Normal(_)))
                })
            })
            .max_by_key(|root| root.path.as_os_str().len())
            .map(|root| root.path.as_path());
        let Some(root) = root else {
            // A path outside every Files root cannot be shown in this tree: drop the
            // selection rather than leaving a highlight (or a scroll flag) behind for it.
            self.selected = None;
            self.reveal_scroll = false;
            return;
        };
        self.selected = Some(path.to_path_buf());
        self.folds.clear();
        let mut parent = path.parent();
        while let Some(dir) = parent {
            if dir == root {
                break;
            }
            self.expanded.insert(dir.to_path_buf());
            parent = dir.parent();
        }
        self.refresh_tree();
        if !self.filter.trim().is_empty() {
            self.filter.clear();
            self.refresh_filter();
        }
        self.rows_recent = None;
        self.reveal_scroll = true;
    }

    /// Only resolve against the requested listing. A stale hit would scroll to the
    /// wrong offset; scanning a missing path on every paint would never finish.
    fn take_reveal_row(&mut self) -> Option<usize> {
        if !self.reveal_scroll || self.requested || self.slot.pending() {
            return None;
        }
        self.reveal_scroll = false;
        let selected = self.selected.as_ref()?;
        let entries = &self.listing().entries;
        let index = self.rows.iter().position(|row| entries[row.entry].path == *selected);
        if index.is_none() {
            self.selected = None;
        }
        index
    }
}

/// What a click on a Files row means. Files only select on a single click; only files open on a
/// double click. Folders expand/collapse on a single click and never open through the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowAction {
    None,
    Select,
    ToggleFolder,
    OpenDefault,
}

fn row_action(is_dir: bool, filter_active: bool, clicked: bool, double_clicked: bool) -> RowAction {
    if !is_dir && double_clicked {
        return RowAction::OpenDefault;
    }
    if !clicked {
        return RowAction::None;
    }
    if is_dir {
        if filter_active {
            RowAction::None
        } else {
            RowAction::ToggleFolder
        }
    } else {
        RowAction::Select
    }
}

fn sort_entries(entries: &mut [Entry]) {
    if entries.iter().all(|e| e.name.is_ascii()) {
        entries.sort_unstable_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| {
                    a.name
                        .bytes()
                        .map(|c| c.to_ascii_lowercase())
                        .cmp(b.name.bytes().map(|c| c.to_ascii_lowercase()))
                })
                .then_with(|| a.name.cmp(&b.name))
        });
        return;
    }
    // Stable sorting after the exact-name pass preserves the original case-sensitive tie.
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    entries.sort_by_cached_key(|entry| (!entry.is_dir, entry.name.to_lowercase()));
}

fn typed_entry(entry: std::io::Result<std::fs::DirEntry>) -> std::io::Result<(std::fs::DirEntry, std::fs::FileType)> {
    let entry = entry?;
    let kind = entry.file_type()?;
    Ok((entry, kind))
}

fn list_folder(path: &Path, cancelled: &AtomicBool) -> (Vec<Entry>, bool) {
    let mut out = Vec::new();
    let Ok(read) = std::fs::read_dir(path) else {
        return (out, true);
    };
    let mut truncated = false;
    for entry in read {
        if cancelled.load(Ordering::Relaxed) {
            return (Vec::new(), false);
        }
        let Ok((entry, file_type)) = typed_entry(entry) else {
            truncated = true;
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if out.len() == MAX_TREE_ENTRIES {
            truncated = true;
            break;
        }
        let path = entry.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        out.push(Entry::read(&entry, name, path, file_type.is_dir()));
    }
    sort_entries(&mut out);
    (out, truncated)
}

enum Listing {
    Tree { replace: bool, listed: ListingCache },
    Filter(ListingCache),
}

/// The filter has a global visit budget, not the tree's per-folder display limit.
/// Read each folder once, without sorting or materializing unmatched rows.
fn walk(roots: &[PathBuf], query: &str, cancelled: &AtomicBool) -> ListingCache {
    let query = super::find::Query::new(&query.replace('/', "\\"));
    let mut result = ListingCache::default();
    let mut visits = 0;
    let mut pending = Vec::new();
    for root in roots {
        let start = result.entries.len();
        pending.push(root.clone());
        'folders: while let Some(folder) = pending.pop() {
            if cancelled.load(Ordering::Relaxed) {
                return ListingCache::default();
            }
            if visits == MAX_FILTER_VISITS {
                result.incomplete = true;
                break 'folders;
            }
            let Ok(entries) = std::fs::read_dir(folder) else {
                result.incomplete = true;
                continue;
            };
            for entry in entries {
                if cancelled.load(Ordering::Relaxed) {
                    return ListingCache::default();
                }
                if visits == MAX_FILTER_VISITS {
                    result.incomplete = true;
                    break 'folders;
                }
                visits += 1;
                let Ok((entry, kind)) = typed_entry(entry) else {
                    result.incomplete = true;
                    continue;
                };
                let path = entry.path();
                if kind.is_dir() {
                    // A session folder can contain the working root (or vice versa).
                    // Each gets its own relative paths and consumes the visit budget once.
                    if !path.file_name().is_some_and(|name| name.eq_ignore_ascii_case(".git")) && !roots.contains(&path)
                    {
                        pending.push(path);
                    }
                } else if kind.is_file() {
                    let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();
                    if !query.contains(&relative) {
                        continue;
                    }
                    if result.entries.len() == MAX_FILTER_MATCHES {
                        result.incomplete = true;
                        break 'folders;
                    }
                    result
                        .entries
                        .push(Entry::read(&entry, relative.into_owned(), path, false));
                }
            }
        }
        sort_entries(&mut result.entries[start..]);
        result.finish_folder(root.clone(), start);
        if result.incomplete && (visits == MAX_FILTER_VISITS || result.entries.len() == MAX_FILTER_MATCHES) {
            break;
        }
    }
    result
}

fn draw_terminal(
    ui: &mut Ui,
    state: &mut TerminalState,
    dark: bool,
    palette: Palette,
    icons: &mut barehand_ui::icons::IconCache,
    language: Language,
) -> bool {
    let (pane, retry) = draw_terminal_error(ui, state, palette, language);
    let ui = &mut ui.new_child(egui::UiBuilder::new().id_salt("terminal-body").max_rect(pane));
    let Some(session) = state.active_shell_mut() else {
        state.focused = false;
        if state.pending.contains_key(&state.context) {
            empty_tab(
                ui,
                icons,
                palette,
                "terminal",
                "Shell",
                t(language, "Starting PowerShell…", "正在启动 PowerShell…"),
            );
        }
        return retry;
    };
    let mut pty = SharedPty {
        bridge: &session.bridge,
        write_error: None,
    };
    let mut io = Io {
        pty: &mut pty,
        dark,
        reduced: if motion::enabled(ui.ctx()) {
            Reduced::No
        } else {
            Reduced::Yes
        },
        read_limit: FRAME_BYTES,
        on_copy: None,
        caret_blink: None,
        open_links: false,
        open_needs_mod: true,
    };
    let outcome = barehand_terminal::draw(ui, &mut session.term, &mut session.dock, &mut io);
    let write_error = pty.write_error.take();
    state.focused = outcome.focused;
    // A failed write means the child stopped accepting input; say so instead of dropping the
    // keystrokes, and the exited child is retired on the next frame.
    if let Some(error) = write_error {
        state.error = Some(format!("The shell is not accepting input: {error}"));
    }
    retry
}

/// Translate the terminal with the banner but fit ConPTY to the destination
/// height just once. The parent clips the moving pane during the fold.
fn draw_terminal_error(ui: &mut Ui, state: &mut TerminalState, palette: Palette, language: Language) -> (Rect, bool) {
    const INSET: f32 = 18.0;
    const RETRY_HEIGHT: f32 = 26.0;
    let area = ui.available_rect_before_wrap();
    if state.error.is_none() && state.error_ink.is_none() {
        return (area, false);
    }
    let key = Id::unique(("workbench-terminal-error", &state.context));
    let font = FontId::new(12.0, fonts::regular());
    let failed = state.error.is_some() && state.failed.contains_key(&state.context);
    let target = if let Some(error) = &state.error {
        let width = (area.width() - 2.0 * INSET).max(0.0);
        let galley = layout_text(ui.ctx(), error, font.clone(), palette.red, width, Some(18.0));
        let height = galley.size().y + if failed { RETRY_HEIGHT } else { 0.0 } + 2.0;
        state.error_ink = Some(galley);
        height
    } else {
        0.0
    };
    let visible = motion::travel(ui.ctx(), key, 0.0, target, motion::SLIDE_SECONDS);
    let pane = Rect::from_min_size(
        area.min + Vec2::new(0.0, visible),
        Vec2::new(area.width(), (area.height() - target).max(0.0)),
    );
    if visible <= 0.01 {
        if target == 0.0 {
            state.error_ink = None;
        }
        return (pane, false);
    }
    let clip = area.with_max_y(pane.top()).intersect(ui.clip_rect());
    let galley = state.error_ink.as_ref().expect("current or fading error");
    let origin = area.min + Vec2::new(INSET, 0.0);
    paint_galley(&ui.painter().with_clip_rect(clip), origin, Arc::clone(galley));
    if !failed || origin.y + galley.size().y >= clip.bottom() {
        return (pane, false);
    }
    let label = t(language, "Retry", "重试");
    let width = widgets::line(ui.ctx(), label, font.clone(), Color32::PLACEHOLDER)
        .size()
        .x
        + 20.0;
    let rect = Rect::from_min_size(origin + Vec2::new(0.0, galley.size().y), Vec2::new(width, RETRY_HEIGHT));
    let hit = rect.intersect(clip);
    if !hit.is_positive() {
        return (pane, false);
    }
    let response = ui
        .interact(hit, key.with("retry"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let button = &mut ui.new_child(egui::UiBuilder::new().max_rect(clip));
    button.set_clip_rect(clip);
    widgets::paint_button_label(button, rect, &response, label, font, ButtonKind::Secondary, palette);
    (pane, response.clicked())
}

fn trim_mode(app: &App) -> TrimMode {
    let Some(id) = app.view_session.as_deref() else {
        return TrimMode::Blocked;
    };
    if let Some(worker) = app.workers.get(id) {
        TrimMode::Working(worker.trim_requests.clone())
    } else if app.conversation_busy(id) {
        TrimMode::Blocked
    } else {
        TrimMode::Idle
    }
}

pub(super) fn confirm(app: &mut App, ctx: &egui::Context) {
    use super::confirmation::{self, Choice};
    use barehand_snapshot::Policy;
    let language = app.cfg.language;
    if app.workbench.context.confirming() {
        let mode = trim_mode(app);
        if !app.workbench.context.trim_matches(&mode) {
            let _ = app.workbench.context.resolve_trim(ctx, false);
            app.notice_l(
                "The context changed. Review it and try again.",
                "上下文已变化。请检查后重试。",
            );
            return;
        }
        let working = matches!(mode, TrimMode::Working(_));
        let prompt = if working {
            t(
                language,
                "Trim earlier commands and outputs before the next model call or when this turn ends. Keep the last three tool groups, latest meter and session log. The current call won't be interrupted.",
                "在下一次模型请求前或本轮结束时精简早期命令与输出。保留最近三组工具调用、最新一条用量记录和会话日志。不会中断当前请求。",
            )
        } else {
            t(
                language,
                "Replace older tool commands with descriptions and outputs with exit codes. The last three tool groups and latest meter stay intact. The session log won't change.",
                "将较早的工具命令替换为描述、输出替换为退出码。保留最近三组工具调用和最新一条用量记录。会话日志不变。",
            )
        };
        if let Some(choice) = confirmation::choose(
            app,
            ctx,
            "context-trim",
            confirmation::Prompt {
                title: t(language, "Trim context?", "精简上下文？"),
                desc: prompt,
                primary: t(language, "Trim", "精简"),
                danger: None,
            },
            true,
        ) {
            match app.workbench.context.resolve_trim(ctx, choice == Choice::Primary) {
                Ok(Some(worker)) => {
                    if let Some(session) = app.view_session.clone() {
                        app.workbench.trim = Some(IdleTrim { session, worker });
                    }
                }
                Err(error) => app.notice(&error.to_string()),
                Ok(None) if working && choice == Choice::Primary => {
                    app.notice_l("Trim queued for this turn.", "已安排在本轮精简上下文。")
                }
                Ok(None) => {}
            }
        }
    } else if let Some((description, ready)) = app.workbench.changes.undo_prompt(language) {
        let choice = confirmation::choose(
            app,
            ctx,
            "changes-undo",
            confirmation::Prompt {
                title: t(language, "Undo these changes?", "撤销这些更改？"),
                desc: &description,
                primary: t(language, "Keep changes", "保留更改"),
                danger: Some(t(language, "Overwrite", "覆盖")),
            },
            ready,
        );
        if let Some(choice) = choice {
            app.workbench.changes.resolve_undo(
                ctx,
                match choice {
                    Choice::Cancel => None,
                    Choice::Primary => Some(Policy::Merge),
                    Choice::Danger => Some(Policy::Force),
                },
            );
        }
    }
}

/// The tab strip and body use separate hit regions on the moving layer so
/// the window controls in the top-right corner stay on the layer below.
pub(super) fn draw(app: &mut App, ui: &mut Ui, rect: Rect, tabs_right: f32, layer: egui::LayerId, slide_x: f32) {
    app.workbench.sync_open_state();
    app.preview_context();
    let language = app.cfg.language;
    let preview_interactive = app.workbench.open && app.preview_interactive();
    // Resolve Ctrl+W before preparing the permanent page or painting the selector.
    if app.workbench.tab == Tab::Preview && preview_interactive {
        app.workbench.preview.shortcuts(ui.ctx(), language);
    }
    app.workbench.restore_after_last_browser_tab();
    let mut address_menu = None;
    app.refresh_view_paths();
    let mut paths = std::mem::take(&mut app.view_paths);
    let cwd = paths.cwd.as_deref();
    let session = paths.images.parent();
    if paths.terminal.is_empty() {
        use std::fmt::Write as _;
        let _ = write!(paths.terminal, "{cwd:?}|{:?}", app.view_session);
    }
    let context = paths.terminal.as_str();
    if paths.worktrees.as_os_str().is_empty() {
        paths.worktrees = app.paths.root().join("worktrees");
    }
    let context_window = if app.workbench.tab == Tab::Context || app.workbench.tab_menu {
        app.model_chip = app.take_model_chip();
        app.model_chip.as_ref().and_then(|(_, chip)| chip.context_window)
    } else {
        None
    };
    let in_use = &app.sessions;
    let mutating_files = app.file_operation_busy();
    let trim = if app.workbench.tab == Tab::Context {
        trim_mode(app)
    } else {
        TrimMode::Blocked
    };
    let pending = app.workbench.take_pending_open_action();
    let mut page_action = None;
    let ctx = ui.ctx().clone();
    app.workbench.files.set_context(cwd, session);
    // A local link's reveal waits for the context to bind: binding replaces the Files state, so
    // the selection has to be applied after it, not when the link was clicked.
    if let Some(path) = app.workbench.pending_reveal.take() {
        app.workbench.files.reveal(&path);
    }
    let mut git_outcome: Option<crate::gui::git_panel::GitOutcome> = None;
    let App {
        workbench,
        icons,
        palette,
        engine,
        dark,
        preview_surface,
        ..
    } = app;
    let palette = *palette;
    let dark = *dark;
    let engine = engine.as_ref();
    workbench.begin_frame(ui.ctx(), session, cwd, app.cfg.token_estimation);
    // Every background shell must keep draining or a child blocked on a terminal query freezes.
    if workbench.tab == Tab::Shell {
        workbench.terminal.pump_hidden(context);
    } else {
        workbench.terminal.focused = false;
        workbench.terminal.pump_all();
    }
    let painter = ui.painter().clone().with_layer_id(layer);
    // Project the fixed caption boundary into the moving layer. Keep the selector's
    // layout stable and clip both paint and input while it slides behind the caption.
    let tabs = Rect::from_min_max(rect.min, Pos2::new(tabs_right, rect.top() + HEADER));
    let mut visible_tabs = tabs.intersect(ui.clip_rect());
    visible_tabs.max.x = visible_tabs.right().min(tabs_right - slide_x);
    let body = Rect::from_min_max(Pos2::new(rect.left() + 1.0, rect.top() + HEADER), rect.max);
    if visible_tabs.is_positive() {
        painter.rect_filled(visible_tabs, 0.0, palette.bg);
    }
    painter.rect_filled(body, 0.0, palette.bg);
    painter.line_segment(
        [
            Pos2::new(rect.left(), rect.top() + HEADER - 0.5),
            Pos2::new(rect.right(), rect.top() + HEADER - 0.5),
        ],
        egui::Stroke::new(1.0, palette.hair),
    );
    painter.line_segment(
        [
            Pos2::new(rect.left(), rect.top()),
            Pos2::new(rect.left(), rect.bottom()),
        ],
        egui::Stroke::new(1.0, palette.hair),
    );
    workbench.selector_rect = None;
    let selector_panel = if visible_tabs.is_positive() {
        ui.scope_builder(egui::UiBuilder::new().layer_id(layer).max_rect(visible_tabs), |ui| {
            ui.set_clip_rect(visible_tabs);
            draw_selector(ui, workbench, icons, palette, tabs, language)
        })
        .inner
    } else {
        None
    };
    // A pending launch keeps the empty face until its terminal has been attached.
    if workbench.tab == Tab::Shell {
        workbench
            .terminal
            .activate(context, engine, cwd.unwrap_or_else(|| Path::new(".")));
    }
    let page_key = workbench.begin_page(&ctx, context);
    draw_page_body_transition(ui, layer, body, rect, palette, &page_key, |ui| {
        if workbench.tab == Tab::Shell {
            let state = &mut workbench.terminal;
            if draw_terminal(ui, state, dark, palette, icons, language) {
                state.failed.remove(context);
                state.error = None;
                state.activate(context, engine, cwd.unwrap_or_else(|| Path::new(".")));
            }
        } else if workbench.tab == Tab::Preview {
            let output = preview::draw(
                ui,
                &mut workbench.preview,
                icons,
                palette,
                language,
                preview_interactive && !workbench.tab_menu,
            );
            address_menu = output.menu;
            *preview_surface = output.surface.map(|mut surface| {
                // Only the workbench travels on this layer. The dropdown already reports
                // screen coordinates from its own scale/rise transform.
                surface.rect = surface.rect.translate(Vec2::new(slide_x, 0.0));
                surface.menu = selector_panel;
                surface
            });
            if output.terminal {
                workbench.activate(Tab::Shell);
            }
            if let Some(url) = output.external {
                page_action = Some(FileAction::OpenBrowser(url));
            }
        } else if workbench.tab == Tab::Files {
            // The tree has its own viewport. An enclosing vertical scroll area gives
            // it infinite height, defeating row virtualization and scrolling the filter.
            // The Workspace row shares the 18 px top inset of the other pages' heading row.
            ui.add_space(workbench_header::TOP_INSET);
            page_action = draw_tree(
                ui,
                &mut workbench.files,
                workbench.queue.as_ref(),
                icons,
                palette,
                language,
            );
        } else {
            ScrollArea::vertical()
                .id_salt(workbench.scroll_id(cwd, session))
                .auto_shrink([false, false])
                .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                .show(ui, |ui| {
                    match workbench.tab {
                        Tab::Changes => {
                            if mutating_files {
                                ui.disable();
                            }
                            crate::gui::changes_panel::draw(
                                ui,
                                &mut workbench.changes,
                                session,
                                cwd,
                                icons,
                                palette,
                                language,
                            );
                        }
                        Tab::Context => crate::gui::context_view::draw(
                            ui,
                            icons,
                            &mut workbench.context,
                            context_window,
                            trim,
                            palette,
                            language,
                        ),
                        Tab::Git => {
                            if mutating_files {
                                ui.disable();
                            }
                            git_outcome = crate::gui::git_panel::draw(
                                ui,
                                &mut workbench.git,
                                &paths.worktrees,
                                in_use,
                                icons,
                                palette,
                                language,
                            );
                        }
                        Tab::Files | Tab::Preview | Tab::Shell => {}
                    }
                    ui.add_space(24.0);
                });
        }
        if workbench.tab == Tab::Changes && workbench.changes.showing_empty_patch() {
            Vec2::ZERO
        } else {
            PAGE_EXIT
        }
    });

    if let Some(menu) = address_menu {
        app.show_context_menu(&ctx, menu);
    }
    app.preview_notices();
    // A branch the panel switched invalidates the shared probe; the header chip notices the
    // generation and asks for it again on its own.
    let _ = app.workbench.git.take_branch_changed();

    for action in pending.into_iter().chain(page_action) {
        match action {
            FileAction::CopyPath(path) => ctx.copy_text(path),
            FileAction::OpenEditor(path) => app.open_in_editor(&ctx, path),
            FileAction::Reveal(path) => app.open_external(&ctx, path, barehand_platform::system::reveal_path),
            FileAction::OpenBrowser(url) => {
                if url.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:")) {
                    match barehand_platform::system::file_path(&url) {
                        Ok(path) => app.open_external(&ctx, path, barehand_platform::system::open_path),
                        Err(message) => app.notify(message, 4.0, Some(super::ToastMark::Failure)),
                    }
                } else {
                    app.open_browser(&ctx, url);
                }
            }
            FileAction::OpenDefault(path) => app.open_external(&ctx, path, barehand_platform::system::open_path),
            FileAction::OpenInWorkbench(url) => app.open_in_workbench(url),
            FileAction::SaveCopy(path) => match app.workbench.start_save_copy(&ctx, &path) {
                Ok(true) => app.notify(
                    match app.cfg.language {
                        barehand_core::config::Language::Chinese => "正在保存副本…",
                        barehand_core::config::Language::English => "Saving a copy…",
                    },
                    3.0,
                    None,
                ),
                Ok(false) => {}
                Err(error) => app.notify(
                    match app.cfg.language {
                        barehand_core::config::Language::Chinese => {
                            format!("无法保存副本：{error}")
                        }
                        barehand_core::config::Language::English => {
                            format!("Could not save a copy: {error}")
                        }
                    },
                    5.0,
                    None,
                ),
            },
            FileAction::RunScript(command) => {
                if let Some(cwd) = cwd {
                    app.workbench
                        .run_project_script(&command, context, app.engine.as_ref(), cwd);
                } else {
                    app.workbench.activate(Tab::Shell);
                    app.workbench
                        .terminal_error("This conversation has no working folder for project scripts.".to_owned());
                }
            }
        }
    }

    app.view_paths = paths;
    if let Some(crate::gui::git_panel::GitOutcome::OpenProject(path)) = git_outcome {
        app.check_project(&ctx, path, super::ProjectAction::Open);
    }
}

/// The destination half of "Save a copy": the native picker is modal and runs on the UI thread;
/// the bytes are copied by the worker started in [`Workbench::start_save_copy`].
fn choose_copy_destination(path: &Path) -> Result<Option<PathBuf>, String> {
    let name = path.file_name().unwrap_or_else(|| "file".as_ref()).to_string_lossy();
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    let (filter, pattern) = if extension.is_empty() {
        ("All files".to_owned(), "*.*".to_owned())
    } else {
        ("File".to_owned(), format!("*.{extension}"))
    };
    barehand_platform::dialog::save_file("Save a copy", &name, &filter, &pattern, extension)
}

const SELECTOR_WIDTH: f32 = 236.0;
/// The selector chip's label starts after its 14 px leading icon (centred at 15 px).
const SELECTOR_LABEL_LEFT: f32 = 27.0;
/// The chevron sits 12 px from the chip's right edge, its stroke reaches 3.8 px further in,
/// and the label keeps a 6 px gap before that ink, so a long page name never touches it.
const SELECTOR_LABEL_RIGHT_RESERVE: f32 = 12.0 + 3.8 + 6.0;

const PAGES: [(Tab, &str, &str, &str); 5] = [
    (Tab::Changes, "Changes", "改动", "activity"),
    (Tab::Context, "Context", "上下文", "overview"),
    (Tab::Files, "Files", "文件", "file"),
    (Tab::Git, "Git", "Git", "gitbranch"),
    (Tab::Shell, "Shell", "Shell", "terminal"),
];

fn page_label(page: Tab, language: Language) -> &'static str {
    PAGES
        .iter()
        .find(|(candidate, _, _, _)| *candidate == page)
        .map(|(_, en, zh, _)| t(language, en, zh))
        .unwrap_or("")
}

fn page_icon(page: Tab) -> &'static str {
    PAGES
        .iter()
        .find(|(candidate, _, _, _)| *candidate == page)
        .map(|(_, _, _, icon)| *icon)
        .unwrap_or("globe")
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PageBodyKey<'a> {
    Page(Tab),
    Git(crate::gui::git_panel::GitPage),
    Browser(u64),
    Shell { context: &'a str, live: bool },
}

fn workbench_page_body_key<'a>(workbench: &Workbench, context: &'a str) -> PageBodyKey<'a> {
    match workbench.tab {
        Tab::Git => PageBodyKey::Git(workbench.git.page_face()),
        Tab::Preview => PageBodyKey::Browser(workbench.preview.selected_id().unwrap_or(0)),
        Tab::Shell => PageBodyKey::Shell {
            context,
            live: workbench.terminal.sessions.contains_key(context),
        },
        other => PageBodyKey::Page(other),
    }
}

#[cfg(test)]
pub(in crate::gui) fn git_transition_frame(
    ui: &mut Ui,
    face: crate::gui::git_panel::GitPage,
    palette: Palette,
    draw: impl FnOnce(&mut Ui),
) {
    let body = ui.max_rect();
    draw_page_body_transition(ui, ui.layer_id(), body, body, palette, &PageBodyKey::Git(face), |ui| {
        draw(ui);
        PAGE_EXIT
    });
    motion::sweep_foreground(ui.ctx(), body);
}

#[derive(Clone, Copy)]
struct PageBodyOpacity {
    from: f32,
    started: f64,
    last_alpha: f32,
    last_time: f64,
    frame_dt: f64,
    last_frame: u64,
}

fn reveal_page(ctx: &egui::Context, key: &PageBodyKey) {
    let now = ctx.input(|input| input.time);
    let state = PageBodyOpacity {
        from: 1.0,
        started: now,
        last_alpha: 1.0,
        last_time: now,
        frame_dt: 0.0,
        last_frame: ctx.cumulative_frame_nr(),
    };
    ctx.data_mut(|data| data.insert_temp(Id::unique(("workbench-page-alpha", key)), state));
}

/// A returning page resumes at its exit ghost's current opacity.
fn page_body_opacity(ctx: &egui::Context, key: &PageBodyKey) -> f32 {
    if !motion::enabled(ctx) {
        reveal_page(ctx, key);
        return 1.0;
    }
    let now = ctx.input(|input| input.time);
    let frame = ctx.cumulative_frame_nr();
    let entry_key = Id::unique(("workbench-page-alpha", key));
    let (opacity, animating) = ctx.data_mut(|data| {
        let previous = data.get_temp::<PageBodyOpacity>(entry_key);
        let continuing = previous.is_some_and(|prev| frame <= prev.last_frame.saturating_add(1));
        let from = match previous {
            Some(prev) if continuing => prev.from,
            Some(prev) => {
                // The exit ghost starts on the first frame the page is absent (~one frame step
                // after its last live paint), not on the last frame it was painted.
                let absent_for = (now - prev.last_time - prev.frame_dt).max(0.0);
                if prev.last_alpha > 0.0 && absent_for < f64::from(motion::SLIDE_SECONDS) {
                    let ghost_t = motion::ease((absent_for / f64::from(motion::SLIDE_SECONDS)) as f32);
                    prev.last_alpha * (1.0 - ghost_t)
                } else {
                    0.0
                }
            }
            None => 0.0,
        };
        let started = if continuing {
            previous.map_or(now, |prev| prev.started)
        } else {
            now
        };
        let elapsed = (now - started).max(0.0);
        let eased = motion::ease((elapsed / f64::from(motion::ENTER_SECONDS)) as f32);
        let opacity = (from + (1.0 - from) * eased).clamp(0.0, 1.0);
        data.insert_temp(
            entry_key,
            PageBodyOpacity {
                from,
                started,
                last_alpha: opacity,
                frame_dt: if continuing {
                    previous.map_or(0.0, |prev| (now - prev.last_time).max(0.0))
                } else {
                    0.0
                },
                last_time: now,
                last_frame: frame,
            },
        );
        (opacity, opacity < 1.0)
    });
    if animating {
        ctx.request_repaint();
    }
    opacity
}

const PAGE_EXIT: Vec2 = Vec2::new(0.0, -motion::RISE_FROM);

/// The live page fades in place. Its paint pass chooses the offset for its exit snapshot.
fn draw_page_body_transition(
    ui: &mut Ui,
    layer: egui::LayerId,
    body: Rect,
    clip: Rect,
    palette: Palette,
    key: &PageBodyKey,
    draw_body: impl FnOnce(&mut Ui) -> Vec2,
) {
    ui.scope_builder(egui::UiBuilder::new().layer_id(layer).max_rect(body), |ui| {
        ui.set_clip_rect(clip);
        let start = motion::mark(ui.ctx(), layer);
        let opacity = page_body_opacity(ui.ctx(), key);
        let offset = ui
            .scope(|ui| {
                ui.multiply_opacity(opacity);
                // The opaque surface is the first captured shape so the exit ghost is a whole
                // page (background included) rather than a hole over the incoming page.
                ui.painter().rect_filled(body, 0.0, palette.bg);
                draw_body(ui)
            })
            .inner;
        let end = motion::mark(ui.ctx(), layer);
        // Capture every frame, not only once settled: a page replaced mid-entrance still leaves
        // an exit snapshot at its current painted alpha, so it never vanishes in one frame.
        motion::remember_slide_in(
            ui.ctx(),
            Id::unique("workbench-page-slides"),
            Id::unique(("workbench-page", key)),
            layer,
            start..end,
            offset,
            motion::SLIDE_SECONDS,
        );
    });
}

#[derive(Clone, Copy)]
enum SelectorAction {
    Page(Tab),
    Tab(usize),
    Close(usize),
    NewTab,
}

/// The Workbench's page and browser-tab selector: the five permanent pages lead, then the open
/// browser tabs (none at launch), and a `New tab` row closes the list. Its chip and menu share
/// the header branch selector's height, radius, icon inset and 300-px menu geometry.
fn draw_selector(
    ui: &mut Ui,
    workbench: &mut Workbench,
    icons: &mut barehand_ui::icons::IconCache,
    palette: Palette,
    rect: Rect,
    language: Language,
) -> Option<Rect> {
    let ctx = ui.ctx().clone();
    let painter = ui.painter().clone();
    let available = (rect.width() - 12.0).max(0.0);
    let width = SELECTOR_WIDTH.min(available);
    let y = rect.top() + (HEADER - 28.0) * 0.5;
    let chip_rect = Rect::from_min_size(Pos2::new(rect.left() + 12.0, y), Vec2::new(width, 28.0));
    let visible = chip_rect.intersect(ui.clip_rect());
    workbench.selector_rect = visible.is_positive().then_some(visible);

    let (current_label, current_favicon, current_icon) = if workbench.tab == Tab::Preview {
        let label = workbench
            .preview
            .selected_label(language)
            .unwrap_or_else(|| t(language, "New tab", "新标签页"));
        (label, workbench.preview.selected_favicon(), "globe")
    } else {
        (page_label(workbench.tab, language), None, page_icon(workbench.tab))
    };
    let response = ui.interact(chip_rect, Id::unique("workbench-selector"), Sense::click());
    let emphasis = motion::hover(
        &ctx,
        response.id.with("hover"),
        response.hovered() || workbench.tab_menu,
    );
    let radius = barehand_ui::theme::control_radius(chip_rect.height());
    wash(&painter, chip_rect, radius, palette.raised_state(emphasis, 0.0));
    painter.rect_stroke(chip_rect, radius, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
    let menu_ink = motion::toggle(&ctx, response.id.with("menu-ink"), workbench.tab_menu);
    let icon_color = palette.muted.lerp_to_gamma(palette.ink, menu_ink);
    let icon_rect = Rect::from_center_size(
        Pos2::new(chip_rect.left() + 15.0, chip_rect.center().y),
        Vec2::splat(14.0),
    );
    // The label and the leading glyph crossfade when the page (or browser tab) changes, over the
    // same swift window as the page entrance. The outgoing pair fades out while the incoming pair
    // fades in, so the chip never swaps its wording in one frame.
    let label_swap = workbench_header::text_swap(&ctx, response.id.with("chip-label"), current_label);
    let art_swap = chip_art_swap(&ctx, response.id.with("chip-art"), current_icon, current_favicon);
    let label_font = FontId::new(12.0, fonts::regular());
    let label_limit = (chip_rect.width() - SELECTOR_LABEL_LEFT - SELECTOR_LABEL_RIGHT_RESERVE).max(0.0);
    let paint_chip_text = |text: &str, alpha: f32| {
        if alpha <= 0.01 || label_limit < 1.0 {
            return;
        }
        let galley = truncated_line(
            &ctx,
            text,
            label_font.clone(),
            palette.soft.gamma_multiply(alpha),
            label_limit,
        );
        widgets::paint_galley_midline_centered(
            &painter,
            chip_rect.left() + SELECTOR_LABEL_LEFT,
            chip_rect.center().y,
            galley,
        );
    };
    let mut paint_chip_art = |icon: &str, favicon: Option<&egui::TextureHandle>, alpha: f32| {
        if alpha <= 0.01 {
            return;
        }
        if let Some(texture) = favicon {
            paint_favicon_alpha(&painter, icon_rect, texture, alpha);
        } else {
            icons.paint_optical(&ctx, &painter, icon, icon_rect, icon_color.gamma_multiply(alpha));
        }
    };
    for (art, alpha) in &art_swap.outgoing {
        paint_chip_art(art.icon, art.favicon.as_ref(), *alpha);
    }
    paint_chip_art(current_icon, current_favicon, art_swap.alpha);
    for (text, alpha) in label_swap.labels(current_label) {
        paint_chip_text(text, alpha);
    }
    crate::gui::dropdown::paint_chevron(
        &ctx,
        &painter,
        Id::unique("workbench-selector-chevron"),
        chip_rect.right() - 12.0,
        chip_rect.center().y,
        workbench.tab_menu,
        palette.faint,
    );

    let mut open = workbench.tab_menu;
    if response.clicked() {
        open = !open;
    } else if response.secondary_clicked() {
        open = true;
    }
    let mut action = None;
    let out = dropdown::menu(
        ui,
        dropdown::MenuSpec::new(
            Id::unique("workbench-selector-menu"),
            response.rect,
            300.0,
            egui::RectAlign::BOTTOM_START,
        )
        .max_height(380.0)
        .inset(theme::MENU_INSET),
        open,
        palette,
        |ui| {
            let browser_tabs = workbench.preview.selector_tabs(language);
            let tabs_full = workbench.preview.at_tab_limit();
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::ScrollArea::vertical()
                .id_salt("workbench-selector-list")
                .max_height(360.0)
                .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                .show(ui, |ui| {
                    for (page, label_en, label_zh, icon) in PAGES {
                        let label = t(language, label_en, label_zh);
                        if crate::gui::dropdown::option_row(
                            ui,
                            Id::unique(("workbench-page", page)).with("select"),
                            label,
                            workbench.tab == page,
                            true,
                            Some((icon, icons)),
                            palette,
                        )
                        .clicked()
                        {
                            action = Some(SelectorAction::Page(page));
                        }
                    }
                    if workbench.preview.has_tabs() {
                        menu_separator(ui, palette);
                        for mut tab in browser_tabs {
                            tab.selected &= workbench.tab == Tab::Preview;
                            if let Some(row_action) = browser_tab_row(ui, icons, palette, language, tab) {
                                action = Some(row_action);
                            }
                        }
                    }
                    menu_separator(ui, palette);
                    let new_tab = crate::gui::dropdown::option_row(
                        ui,
                        Id::unique("workbench-new-tab").with("select"),
                        t(language, "New tab", "新标签页"),
                        false,
                        !tabs_full,
                        Some(("plus", icons)),
                        palette,
                    );
                    if tabs_full {
                        new_tab.on_hover_text(t(
                            language,
                            "Eight tabs are already open. Close one first.",
                            "已打开八个标签页。请先关闭一个。",
                        ));
                    } else if new_tab.clicked() {
                        action = Some(SelectorAction::NewTab);
                    }
                });
        },
    );
    if out.close {
        open = false;
    }
    workbench.tab_menu = open;

    if matches!(action, Some(SelectorAction::NewTab)) && !workbench.preview.add_tab(None) {
        action = None;
    }
    match action {
        Some(SelectorAction::Page(page)) => {
            workbench.activate(page);
            workbench.tab_menu = false;
        }
        Some(SelectorAction::Tab(index)) => {
            workbench.preview.select(index);
            workbench.activate(Tab::Preview);
            workbench.tab_menu = false;
        }
        Some(SelectorAction::Close(index)) => {
            workbench.close_browser_tab(index);
        }
        Some(SelectorAction::NewTab) => {
            workbench.activate(Tab::Preview);
            workbench.tab_menu = false;
        }
        None => {}
    }
    response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(t(
        language,
        "Choose a page or browser tab",
        "选择页面或浏览器标签页",
    ));
    out.panel
}

/// Key by tab identity, not its position: closing a sibling must not transfer focus or hover.
fn browser_tab_row(
    ui: &mut Ui,
    icons: &mut barehand_ui::icons::IconCache,
    palette: Palette,
    language: Language,
    tab: preview::BrowserTabView<'_>,
) -> Option<SelectorAction> {
    let id = Id::unique(("workbench-browser-tab", tab.id));
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::hover());
    let close_rect = Rect::from_center_size(Pos2::new(rect.right() - 15.0, rect.center().y), Vec2::splat(22.0));
    let select_rect = Rect::from_min_max(rect.min, Pos2::new(close_rect.left(), rect.bottom()));
    let response = ui.interact(select_rect, id.with("select"), Sense::click());
    let ctx = ui.ctx();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tab.label));
    // Same grammar as the permanent page rows (`dropdown::option_row`): the row's hover lights up
    // and releases on the row clock, and the selected row keeps its press wash on the same clock,
    // so a browser tab and a page row in one menu move together. The wash spans the full row,
    // including the trailing close column, just like a page row's.
    let hover = motion::row_hover(
        ctx,
        response.id.with("row-hover"),
        response.hovered() || response.has_focus(),
    );
    let active = motion::row_selected(ctx, response.id.with("row-selected"), tab.selected);
    let fill = Color32::TRANSPARENT
        .lerp_to_gamma(palette.hover, hover)
        .lerp_to_gamma(palette.press, active);
    if fill.a() > 0 {
        ui.painter().rect_filled(rect, theme::MENU_ITEM_RADIUS, fill);
    }
    let icon_rect = Rect::from_center_size(Pos2::new(rect.left() + 15.0, rect.center().y), Vec2::splat(14.0));
    if let Some(texture) = tab.favicon {
        paint_favicon(ui.painter(), icon_rect, texture);
    } else {
        icons.paint_optical(
            ctx,
            ui.painter(),
            "globe",
            icon_rect,
            palette.muted.lerp_to_gamma(palette.ink, active),
        );
    }
    let text_left = rect.left() + 28.0;
    let text_right = close_rect.left() - 4.0;
    // Crossfade the label weight on the control clock, matching `dropdown::option_row`.
    let selected_t = motion::toggle(ctx, id.with("label-weight"), tab.selected);
    let text_width = (text_right - text_left).max(0.0);
    let base = palette.soft.lerp_to_gamma(palette.ink, active);
    let clipped = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    for (family, opacity) in [
        (fonts::regular(), 1.0 - selected_t),
        (fonts::named(fonts::SEMIBOLD), selected_t),
    ] {
        if opacity <= 0.001 {
            continue;
        }
        let galley = truncated_line(ctx, tab.label, FontId::new(12.0, family), base, text_width);
        let pos = widgets::text_band_centered_top(&galley, text_left, rect.center().y);
        clipped.add(egui::Shape::Text(
            egui::epaint::TextShape::new(pos, galley, Color32::PLACEHOLDER).with_opacity_factor(opacity),
        ));
    }
    let close_label = t(language, "Close tab", "关闭标签页");
    let close_response = ui
        .interact(close_rect, id.with("close"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(close_label);
    close_response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, close_label));
    let close_color = widgets::paint_button(ui, close_rect, &close_response, ButtonKind::Quiet, palette);
    icons.paint_optical(
        ui.ctx(),
        ui.painter(),
        "close",
        Rect::from_center_size(close_rect.center(), Vec2::splat(12.0)),
        close_color,
    );
    if close_response.clicked() {
        return Some(SelectorAction::Close(tab.index));
    }
    response
        .on_hover_cursor(CursorIcon::PointingHand)
        .clicked()
        .then_some(SelectorAction::Tab(tab.index))
}

fn paint_favicon(painter: &egui::Painter, rect: Rect, texture: &egui::TextureHandle) {
    paint_favicon_alpha(painter, rect, texture, 1.0);
}

fn paint_favicon_alpha(painter: &egui::Painter, rect: Rect, texture: &egui::TextureHandle, alpha: f32) {
    let size = texture.size_vec2();
    if size.x <= 0.0 || size.y <= 0.0 || alpha <= 0.01 {
        return;
    }
    let scale = (rect.width() / size.x).min(rect.height() / size.y);
    let fitted = Rect::from_center_size(rect.center(), size * scale);
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    painter.add(egui::Shape::image(
        texture.id(),
        fitted,
        uv,
        Color32::WHITE.gamma_multiply(alpha),
    ));
}

/// The selector chip's leading glyph: a page icon name, or a browser tab's favicon.
#[derive(Clone)]
struct ChipArt {
    icon: &'static str,
    favicon: Option<egui::TextureHandle>,
}

fn chip_art_swap(
    ctx: &egui::Context,
    id: Id,
    icon: &'static str,
    favicon: Option<&egui::TextureHandle>,
) -> workbench_header::Swap<ChipArt> {
    let key = favicon.map(egui::TextureHandle::id);
    workbench_header::swap_layers(
        ctx,
        id,
        |old: &ChipArt| old.icon == icon && old.favicon.as_ref().map(egui::TextureHandle::id) == key,
        || ChipArt {
            icon,
            favicon: favicon.cloned(),
        },
    )
}

fn empty_tab(
    ui: &mut Ui,
    icons: &mut barehand_ui::icons::IconCache,
    palette: Palette,
    icon: &str,
    title: &str,
    message: &str,
) {
    let ctx = ui.ctx().clone();
    let available = ui.available_size();
    // Centre the empty state in the space the tab actually has, instead of pinning it near the
    // top of a tall workbench.
    ui.add_space(((available.y - 150.0) * 0.5).max(24.0));
    let rect = Rect::from_min_size(ui.cursor().min, Vec2::new(available.x, 150.0));
    let painter = ui.painter().clone();
    icons.paint(
        &ctx,
        &painter,
        icon,
        Rect::from_center_size(Pos2::new(rect.center().x, rect.top() + 28.0), Vec2::splat(28.0)),
        palette.muted,
    );
    let title_galley = layout_text(
        &ctx,
        title,
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        available.x - 32.0,
        Some(20.0),
    );
    paint_galley(
        &painter,
        Pos2::new(rect.center().x - title_galley.size().x * 0.5, rect.top() + 58.0),
        title_galley,
    );
    let body = layout_text(
        &ctx,
        message,
        FontId::new(12.5, fonts::regular()),
        palette.muted,
        (available.x - 56.0).max(120.0),
        Some(18.0),
    );
    let body_top = rect.top() + 86.0;
    paint_galley(
        &painter,
        Pos2::new(rect.center().x - body.size().x.min(available.x - 56.0) * 0.5, body_top),
        body,
    );
    ui.allocate_space(Vec2::new(available.x, 150.0));
}

fn draw_workspace_menu(
    ui: &mut Ui,
    files: &mut FilesState,
    icons: &mut barehand_ui::icons::IconCache,
    palette: Palette,
    language: Language,
) -> Option<FileAction> {
    let ctx = ui.ctx().clone();
    let root = files.roots.first();
    let mut open = files.workspace_menu;
    let mut action: Option<FileAction> = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(workbench_header::LEFT_INSET);
        let label = t(language, "Workspace", "工作区");
        let width = (ui.available_width() - workbench_header::LEFT_INSET).max(0.0);
        let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::click());
        // The heading is a row control: its hover lights up and releases on the row clock like
        // the tree rows below it, instead of a one-frame wash.
        let heading_hover = motion::row_hover(
            &ctx,
            response.id.with("row-hover"),
            response.hovered() || response.has_focus(),
        );
        if heading_hover > 0.0 {
            wash(
                ui.painter(),
                rect,
                theme::ROW_RADIUS,
                palette.hover.gamma_multiply(heading_hover),
            );
        }
        icons.paint_optical(
            &ctx,
            ui.painter(),
            "folderOpen",
            Rect::from_center_size(Pos2::new(rect.left() + 15.0, rect.center().y), Vec2::splat(14.0)),
            palette.muted,
        );
        let name_x = rect.left() + 27.0;
        let name_width = (rect.right() - 30.0 - name_x).max(0.0);
        let galley = truncated_line(
            &ctx,
            label,
            FontId::new(12.0, fonts::regular()),
            palette.soft,
            name_width,
        );
        widgets::paint_galley_ink_centered(ui.painter(), name_x, rect.center().y, galley);
        icons.paint(
            &ctx,
            ui.painter(),
            "more",
            Rect::from_center_size(Pos2::new(rect.right() - 18.0, rect.center().y), Vec2::splat(14.0)),
            palette.muted,
        );
        if response.clicked() {
            open = !open;
        }
        let mut close_menu = false;
        let out = dropdown::menu(
            ui,
            dropdown::MenuSpec::new(
                Id::unique("workbench-workspace-menu"),
                response.rect,
                260.0,
                egui::RectAlign::BOTTOM_START,
            )
            .max_height(360.0)
            .gap(4.0)
            .inset(theme::MENU_INSET),
            open,
            palette,
            |ui| {
                egui::ScrollArea::vertical()
                    .min_scrolled_height(0.0)
                    .max_height(ui.available_height())
                    .auto_shrink([false, true])
                    .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                    .show(ui, |ui| {
                        if let Some(root) = root {
                            // Give the folder title and its path their own inset on top of the popup
                            // padding; the rows below keep their full-width hit targets.
                            egui::Frame::new()
                                .inner_margin(egui::Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(root.kind.label(language))
                                            .font(FontId::new(12.0, fonts::named(fonts::SEMIBOLD)))
                                            .color(palette.ink),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(root.path.display().to_string())
                                                .size(10.5)
                                                .color(palette.muted),
                                        )
                                        .wrap(),
                                    );
                                });
                            ui.add_space(4.0);
                        }
                        menu_separator(ui, palette);
                        section_label(ui, t(language, "Sort by", "排序"), palette);
                        if menu_item_checked(ui, icons, "file", t(language, "Name", "名称"), palette, !files.recent) {
                            files.recent = false;
                            close_menu = true;
                        }
                        if menu_item_checked(
                            ui,
                            icons,
                            "activity",
                            t(language, "Recently modified", "最近修改"),
                            palette,
                            files.recent,
                        ) {
                            files.recent = true;
                            close_menu = true;
                        }
                        if let Some(root) = root {
                            menu_separator(ui, palette);
                            let path = &root.path;
                            if menu_item(
                                ui,
                                icons,
                                "external",
                                t(language, "Open folder in Explorer", "在资源管理器中打开"),
                                palette,
                            ) {
                                action = Some(FileAction::OpenDefault(path.clone()));
                                close_menu = true;
                            }
                            if menu_item(
                                ui,
                                icons,
                                "code",
                                t(language, "Open folder in editor", "在编辑器中打开"),
                                palette,
                            ) {
                                action = Some(FileAction::OpenEditor(path.clone()));
                                close_menu = true;
                            }
                            if menu_item(
                                ui,
                                icons,
                                "copy",
                                t(language, "Copy folder path", "复制文件夹路径"),
                                palette,
                            ) {
                                ui.ctx().copy_text(path.display().to_string());
                                close_menu = true;
                            }
                            if let Some(scripts) = &files.workspace_scripts
                                && !scripts.names.is_empty()
                            {
                                section_label(ui, t(language, "Project scripts", "项目脚本"), palette);
                                for name in &scripts.names {
                                    let run_label = match language {
                                        Language::Chinese => format!("运行 {name}"),
                                        Language::English => format!("Run {name}"),
                                    };
                                    if menu_item(ui, icons, "play", &run_label, palette) {
                                        action = Some(FileAction::RunScript(scripts.command(name)));
                                        close_menu = true;
                                    }
                                }
                            }
                        }
                    });
            },
        );
        if close_menu || out.close {
            open = false;
        }
    });
    if open && !files.workspace_menu {
        // The next frame queues the manifest read, even with reduced motion enabled.
        ctx.request_repaint();
    } else if !open && files.workspace_menu {
        files.invalidate_scripts();
    }
    files.workspace_menu = open;
    action
}

fn project_scripts(root: &Path) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct Package {
        scripts: serde_json::Map<String, serde_json::Value>,
    }
    let Ok(bytes) = crate::read_bounded(&root.join("package.json"), 4 * 1024 * 1024) else {
        return Vec::new();
    };
    let json = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let Ok(package) = serde_json::from_slice::<Package>(json) else {
        return Vec::new();
    };
    package
        .scripts
        .into_iter()
        .filter(|(name, value)| value.is_string() && !name.trim().is_empty() && !name.chars().any(char::is_control))
        .map(|(name, _)| name)
        .take(MAX_PROJECT_SCRIPTS)
        .collect()
}

struct ProjectScripts {
    names: Vec<String>,
    manager: &'static str,
}

impl ProjectScripts {
    fn read(root: &Path) -> Self {
        let names = project_scripts(root);
        let manager = if names.is_empty() {
            "npm"
        } else if root.join("pnpm-lock.yaml").exists() {
            "pnpm"
        } else if root.join("yarn.lock").exists() {
            "yarn"
        } else if root.join("bun.lockb").exists() || root.join("bun.lock").exists() {
            "bun"
        } else {
            "npm"
        };
        Self { names, manager }
    }

    fn command(&self, name: &str) -> String {
        // JSON strings are not PowerShell literals: double quotes expand `$` and backticks.
        let mut command = format!("{} run '", self.manager);
        for ch in name.chars() {
            if matches!(ch, '\'' | '\u{2018}'..='\u{201b}') {
                command.push('\'');
            }
            command.push(ch);
        }
        command.push('\'');
        command
    }
}

fn file_menu_items(
    ui: &mut Ui,
    icons: &mut barehand_ui::icons::IconCache,
    row: &Entry,
    preview_url: Option<&str>,
    palette: Palette,
    language: Language,
) -> Option<FileAction> {
    let mut action = None;
    if menu_item(ui, icons, "external", t(language, "Open", "打开"), palette) {
        action = Some(FileAction::OpenDefault(row.path.clone()));
    }
    if let Some(url) = preview_url
        && menu_item(ui, icons, "globe", preview::open_label(language), palette)
    {
        action = Some(FileAction::OpenInWorkbench(url.to_owned()));
    }
    if menu_item(
        ui,
        icons,
        "code",
        t(language, "Open in editor", "在编辑器中打开"),
        palette,
    ) {
        action = Some(FileAction::OpenEditor(row.path.clone()));
    }
    if !row.is_dir && menu_item(ui, icons, "down", t(language, "Save a copy", "保存副本"), palette) {
        action = Some(FileAction::SaveCopy(row.path.clone()));
    }
    menu_separator(ui, palette);
    if menu_item(
        ui,
        icons,
        "folder",
        t(language, "Show in Explorer", "在资源管理器中显示"),
        palette,
    ) {
        action = Some(FileAction::Reveal(row.path.clone()));
    }
    if menu_item(ui, icons, "copy", t(language, "Copy path", "复制路径"), palette) {
        action = Some(FileAction::CopyPath(row.path.display().to_string()));
    }
    action
}

fn draw_tree(
    ui: &mut Ui,
    files: &mut FilesState,
    queue: Option<&background::Queue>,
    icons: &mut barehand_ui::icons::IconCache,
    palette: Palette,
    language: Language,
) -> Option<FileAction> {
    let ctx = ui.ctx().clone();
    files.row_menu.poll(&ctx);
    if let Some(action) = draw_workspace_menu(ui, files, icons, palette, language) {
        return Some(action);
    }
    let inset = egui::Margin::symmetric(workbench_header::LEFT_INSET as i8, 0);
    ui.add_space(6.0);
    let has_working_folder = files.roots.iter().any(|root| root.kind == RootKind::Working);
    if has_working_folder {
        let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), WORKBENCH_FIELD_HEIGHT), Sense::hover());
        let field = row - inset;
        let painter = ui.painter().clone();
        painter.rect_filled(field, f32::from(WORKBENCH_FIELD_RADIUS), palette.fill);
        painter.rect_stroke(
            field,
            f32::from(WORKBENCH_FIELD_RADIUS),
            Stroke::new(1.0, palette.hair),
            StrokeKind::Inside,
        );
        let response = ui
            .scope_builder(egui::UiBuilder::new().max_rect(field), |ui| {
                ui.spacing_mut().interact_size.y = WORKBENCH_FIELD_HEIGHT;
                ui.put(
                    field,
                    TextEdit::singleline(&mut files.filter)
                        .hint_text(t(language, "Filter this folder", "筛选此文件夹"))
                        .font(FontId::new(12.5, fonts::regular()))
                        .frame(
                            egui::Frame::NONE.inner_margin(egui::Margin::symmetric(WORKBENCH_FIELD_INSET_X as i8, 0)),
                        )
                        .align(egui::Align2::LEFT_CENTER)
                        .desired_width(field.width()),
                )
            })
            .inner;
        widgets::focus_ring(
            ui,
            Id::unique(("workbench-filter", &files.context)),
            field,
            f32::from(WORKBENCH_FIELD_RADIUS),
            response.has_focus(),
            palette,
        );
        if response.changed() {
            files.refresh_filter();
            ctx.request_repaint();
        }
        ui.add_space(8.0);
    }
    if files.roots.is_empty() {
        empty_tab(
            ui,
            icons,
            palette,
            "folder",
            t(language, "No folder", "没有文件夹"),
            t(
                language,
                "Start a conversation in a project to browse its working folder here.",
                "在项目中开始一个对话后，就能在这里浏览它的工作文件夹。",
            ),
        );
        return None;
    }
    // Register first: rows and the scrollbar must win over blank-area deselection.
    let tree_page = ui.available_rect_before_wrap();
    let blank = ui.interact(
        tree_page,
        ui.make_persistent_id(("workbench-tree-blank", &files.context)),
        Sense::click(),
    );
    let filter_active = !files.filter.trim().is_empty();
    let recent = files.recent;
    files.advance_folds(&ctx);
    files.prepare_rows();
    let reveal = files.take_reveal_row();
    let rows = &files.rows;
    let entries = if filter_active {
        &files.matches.entries
    } else {
        &files.tree.entries
    };
    let now = recent.then(barehand_core::time::now_secs);
    let rows_empty = rows.is_empty();
    // There are at most two contiguous sections (workspace and session). Account for
    // each header as a real line so screen and scroll coordinates use the same pitch.
    let split = rows
        .first()
        .map_or(0, |first| rows.partition_point(|row| row.root == first.root));
    let second_header = (split < rows.len()).then_some(split + 1);
    let total = rows.len() + usize::from(!rows_empty) + usize::from(second_header.is_some());
    let mut changed = false;
    for fold in &mut files.folds {
        if fold.lines.start != 0 {
            continue;
        }
        let Some(i) = rows.iter().position(|row| entries[row.entry].path == fold.path) else {
            continue;
        };
        let row = &rows[i];
        let n = rows[i + 1..]
            .iter()
            .take_while(|r| r.root == row.root && r.depth > row.depth)
            .count();
        let first = i + 2 + usize::from(second_header.is_some() && i >= split);
        fold.lines = first..first + n;
        changed = true;
    }
    if changed {
        files.folds.sort_unstable_by_key(|f| f.lines.start);
    }
    let tree = TreeSpan {
        lines: 0..total,
        folds: &files.folds,
    };
    let height = tree.clone().height();
    let reveal_line = reveal.map(|index| index + 1 + usize::from(index >= split));
    let mut toggle = None;
    let mut early_action = None;
    let mut menu_visible = false;
    let status = files.status(filter_active, language).map(|text| {
        layout_text(
            &ctx,
            text,
            FontId::new(12.0, fonts::regular()),
            palette.muted,
            (tree_page.width() - inset.sum().x - 20.0).max(1.0),
            Some(18.0),
        )
    });
    let footer = status.as_ref().map_or(0.0, |note| note.size().y + 8.0);
    let tree_max = (tree_page.height() - footer - 8.0).max(TREE_ROW_HEIGHT);
    egui::Frame::NONE.outer_margin(inset).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = TREE_ROW_GAP;
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(("workbench-tree", &files.context))
            .max_height(tree_max)
            .auto_shrink([false, true])
            .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()));
        if let Some(line) = reveal_line {
            let viewport_h = tree_max.min(ui.available_height()).max(TREE_ROW_HEIGHT);
            let offset = (line as f32 * TREE_PITCH - (viewport_h - TREE_ROW_HEIGHT) * 0.5)
                .clamp(0.0, (height * TREE_PITCH - TREE_ROW_GAP - viewport_h).max(0.0));
            scroll = scroll.vertical_scroll_offset(offset);
        }
        scroll.show_viewport(ui, |ui, viewport| {
            let origin = ui.max_rect().min;
            let width = ui.available_width();
            ui.set_height((height * TREE_PITCH - TREE_ROW_GAP).max(0.0));
            tree.visit(0.0, height, 1.0, &mut |lines, top, bottom, opacity| {
                let y = top * TREE_PITCH;
                let end = bottom * TREE_PITCH;
                if lines.is_empty() || end <= viewport.top() || y >= viewport.bottom() {
                    return;
                }
                let first = ((viewport.top() - y) / TREE_PITCH).floor().max(0.0) as usize;
                let last = (((viewport.bottom().min(end) - y) / TREE_PITCH).ceil() as usize).min(lines.len());
                if first >= last {
                    return;
                }
                let min = origin + Vec2::new(0.0, y + first as f32 * TREE_PITCH);
                let max = origin + Vec2::new(width, end);
                let mut visible_ui = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_max(min, max)));
                let ui = &mut visible_ui;
                ui.shrink_clip_rect(Rect::from_min_max(origin + Vec2::new(0., y), max));
                ui.multiply_opacity(opacity);
                ui.skip_ahead_auto_ids(first);
                for line in lines.start + first..lines.start + last {
                    if line == 0 || second_header == Some(line) {
                        let first = if line == 0 { 0 } else { split };
                        if let Some(root) = files.roots.get(rows[first].root) {
                            let label = layout_text(
                                &ctx,
                                root.kind.label(language),
                                FontId::new(11.0, fonts::named(fonts::SEMIBOLD)),
                                palette.muted,
                                ui.available_width() - 4.0,
                                Some(16.0),
                            );
                            let (rect, _) = ui
                                .allocate_exact_size(Vec2::new(ui.available_width(), TREE_ROW_HEIGHT), Sense::hover());
                            widgets::paint_galley_ink_centered(ui.painter(), rect.left() + 4.0, rect.center().y, label);
                        }
                        continue;
                    }
                    let item = rows[line - 1 - usize::from(second_header.is_some_and(|at| line > at))];
                    let row = &entries[item.entry];
                    let (_, rect) = ui.allocate_space(Vec2::new(width, TREE_ROW_HEIGHT));
                    let id = file_row_id(files.context, item.root, &row.path);
                    let response = ui.interact(rect, id, Sense::click());
                    let mut slot = widgets::TrailingMenu::new(ui, &response);
                    let menu_id = slot.button.id;
                    // Siblings share one indent. A long size must not move the file icon.
                    let name_start = rect.left() + TREE_INSET + TREE_LEADING;
                    let available = slot.left() - TREE_META_GAP - name_start - TREE_MIN_NAME;
                    let indent = TREE_INSET + (item.depth as f32 * TREE_INDENT).min(available.max(0.0));
                    let name_x = rect.left() + indent + TREE_LEADING;
                    let min_meta = name_x + TREE_MIN_NAME + TREE_META_GAP;
                    if !row.is_dir && slot.left() >= min_meta {
                        let font = FontId::new(11.0, fonts::regular());
                        if let Some(now) = now {
                            if let Some(time) = row.modified {
                                let age = super::relative_when(now.saturating_sub(time) as f64, language);
                                slot.set_label(widgets::value_line(&ctx, age, font, palette.faint), min_meta);
                            }
                        } else {
                            slot.set_label(
                                widgets::value_line(&ctx, crate::binary_size(row.size), font, palette.faint),
                                min_meta,
                            );
                        }
                    }
                    let right = slot.left() - TREE_META_GAP;
                    let y_center = slot.button.rect.center().y;
                    let painter = ui.painter();
                    let selected = files.selected.as_ref() == Some(&row.path);
                    widgets::paint_row(ui, rect, &response.union(slot.button.clone()), selected, palette);
                    if row.is_dir && !filter_active {
                        let progress = files
                            .folds
                            .iter()
                            .find(|f| f.path == row.path)
                            .map_or(f32::from(item.expanded), |fold| fold.progress);
                        widgets::fold_arrow(
                            icons,
                            painter,
                            Pos2::new(rect.left() + indent + TREE_ARROW_X, y_center),
                            palette.faint,
                            progress,
                        );
                    }
                    let icon = if row.is_dir { "folder" } else { "file" };
                    icons.paint_optical(
                        &ctx,
                        painter,
                        icon,
                        Rect::from_center_size(
                            Pos2::new(rect.left() + indent + TREE_ICON_X, y_center),
                            Vec2::splat(15.0),
                        ),
                        if row.is_dir { palette.violet } else { palette.muted },
                    );
                    if right > name_x {
                        let galley = truncated_line(
                            &ctx,
                            &row.name,
                            FontId::new(13.0, fonts::regular()),
                            palette.ink,
                            right - name_x,
                        );
                        let clip = Rect::from_x_y_ranges(name_x..=right, rect.y_range());
                        widgets::paint_galley_ink_centered(&painter.with_clip_rect(clip), name_x, y_center, galley);
                    }
                    let was_open = files.row_menu.open == Some(menu_id);
                    let more = slot.paint(ui, painter, icons, &response, was_open, palette);
                    let anchor = more.rect;
                    if more.clicked() && was_open {
                        files.row_menu.open = None;
                        files.row_menu.pending = background::Slot::empty();
                    } else if more.clicked() || more.secondary_clicked() || response.secondary_clicked() {
                        files.row_menu.request(menu_id, row, queue);
                        ctx.request_repaint();
                    }
                    let active = files.row_menu.open == Some(menu_id);
                    menu_visible |= active;
                    let menu_open = active && !files.row_menu.pending.pending();
                    if !active {
                        more.on_hover_text(if row.is_dir {
                            t(language, "Folder menu", "文件夹菜单")
                        } else {
                            t(language, "File menu", "文件菜单")
                        });
                    }
                    let mut menu_action = None;
                    let out = dropdown::menu(
                        ui,
                        dropdown::MenuSpec::new(menu_id.with("dropdown"), anchor, 212.0, egui::RectAlign::BOTTOM_END)
                            .max_height(280.0)
                            .gap(4.0)
                            .inset(theme::MENU_INSET),
                        menu_open,
                        palette,
                        |ui| {
                            let url = files
                                .row_menu
                                .preview
                                .as_ref()
                                .filter(|(id, _)| *id == menu_id)
                                .map(|(_, url)| url.as_str());
                            menu_action = file_menu_items(ui, icons, row, url, palette, language);
                        },
                    );
                    if menu_open && (menu_action.is_some() || out.close) {
                        files.row_menu.open = None;
                        ctx.request_repaint();
                    }
                    if let Some(action) = menu_action {
                        early_action = Some(action);
                        continue;
                    }
                    let clicked = response.clicked();
                    let double_clicked = response.double_clicked();
                    response
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(&row.name);
                    match row_action(row.is_dir, filter_active, clicked, double_clicked) {
                        RowAction::None => {}
                        RowAction::ToggleFolder => toggle = Some(row.path.clone()),
                        action @ (RowAction::Select | RowAction::OpenDefault) => {
                            files.reveal_scroll = false;
                            files.selected = Some(row.path.clone());
                            if action == RowAction::OpenDefault && early_action.is_none() {
                                early_action = Some(FileAction::OpenDefault(row.path.clone()));
                            }
                        }
                    }
                }
            });
        });
        if let Some(note) = status {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), footer), Sense::hover());
            paint_galley(ui.painter(), rect.min + Vec2::new(10.0, 4.0), note);
        }
    });
    // A virtualized or deleted anchor must not reopen when its path returns.
    if !menu_visible && files.row_menu.open.is_some() {
        files.row_menu = FileMenu::default();
    }
    if let Some(action) = early_action {
        return Some(action);
    }
    if blank.clicked() {
        files.reveal_scroll = false;
        files.selected = None;
    }
    if let Some(path) = toggle {
        files.toggle_folder(path);
        ctx.request_repaint();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;
    use egui::{pos2, vec2};

    #[test]
    fn singleline_text_and_selected_glyphs_stay_inside_the_field() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let id = egui::Id::unique("overflow-test");
        let mut text = "dddd中文".repeat(100);
        for (focus, select) in [(false, false), (true, false), (true, true)] {
            let mut slot = Rect::NOTHING;
            let mut input = egui::RawInput::default();
            if select {
                input.events.push(egui::Event::Key {
                    key: egui::Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                });
            }
            let mut output = ctx.run_ui(input, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(180.0);
                    let parent = ui.clip_rect();
                    if focus {
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                    let edit = egui::TextEdit::singleline(&mut text)
                        .id(id)
                        .desired_width(120.0)
                        .show(ui);
                    slot = edit.text_clip_rect.intersect(parent);
                    assert!(edit.galley.size().x > slot.width() * 10.0);
                    assert_eq!(ui.clip_rect(), parent);
                });
            });
            let mut count = 0;
            for shape in &output.shapes {
                if let egui::Shape::Text(t) = &shape.shape
                    && t.galley.text() == text
                {
                    assert!(
                        slot.contains_rect(shape.clip_rect),
                        "{:?} outside {slot:?}",
                        shape.clip_rect
                    );
                    count += 1;
                }
            }
            assert!(
                count > usize::from(select),
                "focus={focus}, select={select}, layers={count}"
            );
            output.textures_delta.clear();
        }
    }

    #[test]
    fn publishing_a_project_draft_only_adds_the_session_root() {
        let mut files = FilesState::default();
        let project = Path::new("draft");
        let selected = project.join("src").join("lib.rs");
        files.set_context(Some(project), None);
        assert_eq!(files.roots.len(), 1);
        files.tree.insert(project.to_owned(), vec![]);
        files.refresh = false;
        files.requested = false;
        files.filter = "lib".into();
        files.expanded.insert(project.join("src"));
        files.selected = Some(selected.clone());
        files.set_context(Some(project), None);
        assert!(!files.requested);
        files.set_context(Some(project), Some(Path::new("session")));
        assert_eq!(files.roots.len(), 2);
        assert!(files.requested && !files.refresh && files.tree.folders.contains_key(project));
        assert_eq!(files.filter, "lib");
        assert!(files.expanded.contains(&project.join("src")));
        assert_eq!(files.selected, Some(selected));
        files.set_context(Some(Path::new("elsewhere")), None);
        assert!(files.filter.is_empty() && files.selected.is_none() && files.tree.folders.is_empty());
    }

    #[test]
    fn workspace_script_snapshot_survives_repaint_and_expires_on_close() {
        let mut files = FilesState::default();
        let queue = background::Queue::start(Arc::new(|| {})).unwrap();
        files.set_context(None, Some(Path::new("session-only")));
        files.request_scripts(&queue);
        assert!(!files.script_slot.pending(), "session data is not a project");
        files.set_context(Some(Path::new("project")), None);
        let snapshot = || ProjectScripts {
            names: vec!["fixture".into()],
            manager: "npm",
        };
        let land = files.script_slot.fill();
        files.request_scripts(&queue);
        land(snapshot());
        files.collect();
        assert_eq!(files.workspace_scripts.as_ref().unwrap().names, ["fixture"]);
        files.request_scripts(&queue);
        assert!(!files.script_slot.pending(), "a repaint must not queue another read");
        files.close_menus();
        assert!(files.workspace_scripts.is_none());
        let stale = files.script_slot.fill();
        files.set_context(Some(Path::new("other")), None);
        stale(snapshot());
        files.collect();
        assert!(files.workspace_scripts.is_none());
    }

    #[test]
    fn the_workbench_selector_has_five_permanent_pages_and_no_preview_page() {
        let labels: Vec<&str> = PAGES.iter().map(|(_, en, _, _)| *en).collect();
        assert_eq!(labels, ["Changes", "Context", "Files", "Git", "Shell"]);
        assert_eq!(page_label(Tab::Shell, Language::English), "Shell");
        assert_eq!(page_icon(Tab::Shell), "terminal");
        assert!(
            PAGES.iter().all(|(tab, _, _, _)| *tab != Tab::Preview),
            "browser pages are tabs, not permanent pages"
        );
        assert_eq!(PreviewState::default().selector_tabs(Language::English).len(), 0);
    }

    /// List one folder the way the worker does, for a scratch directory.
    fn list_dir(path: &Path) -> Vec<Entry> {
        list_folder(path, &AtomicBool::new(false)).0
    }

    fn listed(root: &Path) -> ListingCache {
        let mut tree = ListingCache::default();
        tree.insert(root.to_path_buf(), list_dir(root));
        tree
    }

    fn search(root: &Path, query: &str) -> Vec<Entry> {
        walk(&[root.to_path_buf()], query, &AtomicBool::new(false)).entries
    }

    impl FilesState {
        fn rows(&mut self) -> &[Row] {
            self.prepare_rows();
            &self.rows
        }

        fn row_entries(&mut self) -> impl Iterator<Item = &Entry> {
            self.prepare_rows();
            let listing = self.listing();
            self.rows.iter().map(|r| &listing.entries[r.entry])
        }
    }

    #[test]
    fn filter_honours_cancellation_and_reports_unreadable_roots() {
        let root = temp_dir("missing").join("absent");
        let roots = [root];
        assert!(walk(&roots, "file", &AtomicBool::new(false)).incomplete);
        assert!(!walk(&roots, "file", &AtomicBool::new(true)).incomplete);
    }

    #[test]
    fn file_rows_reuse_the_snapshot_until_an_actual_tree_change() {
        let root = temp_dir("row-cache");
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("z.txt"), "z").unwrap();
        let mut files = FilesState::default();
        files.roots.push(TreeRoot {
            kind: RootKind::Working,
            path: root.clone(),
        });
        files.tree = listed(&root);
        let collapsed = files.rows();
        assert_eq!(collapsed.len(), 2);
        // Painting between two listings consumes the cached rows, never the disk.
        let data = collapsed.as_ptr();
        assert_eq!(data, files.rows().as_ptr());
        files.expanded.insert(root.join("src"));
        files.rows_recent = None;
        assert_eq!(files.rows().len(), 2, "an unlisted folder contributes nothing");
        files.tree = listed(&root);
        files.tree.insert(root.join("src"), list_dir(&root.join("src")));
        files.rows_recent = None;
        let expanded = files.rows();
        assert_eq!(expanded.len(), 3);
        assert_eq!(expanded[1].depth, 1);
        let data = expanded.as_ptr();
        assert_eq!(data, files.rows().as_ptr());
        files.recent = true;
        let recent = files.rows();
        assert_eq!(recent.len(), 3);
        let data = recent.as_ptr();
        assert_eq!(data, files.rows().as_ptr());
        // The filter walk matches relative paths and counts a subtree the tree never listed.
        let hits = search(&root, "main");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, root.join("src").join("main.rs"));
        assert!(hits[0].name.ends_with("main.rs"));
        files.filter = "main".into();
        files.refresh_filter();
        assert!(files.requested, "a filter rereads the folders it searches");
        files.set_context(None, None);
        assert!(files.rows().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    // The two tests below pin what a late answer may not do: a listing that landed for the
    // folder (or the query) the tab has already left is never published under the new one.

    #[test]
    fn a_landed_listing_for_the_previous_folder_is_not_published_after_a_context_change() {
        let root = temp_dir("stale-listing");
        std::fs::write(root.join("old.txt"), "x").unwrap();
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        // The worker answered for this folder before the conversation changed.
        let land = files.slot.fill();
        land(Listing::Tree {
            replace: true,
            listed: listed(&root),
        });
        files.set_context(None, None);
        files.collect();
        assert!(
            files.tree.folders.is_empty(),
            "the folder that was left must not populate the new context's tree"
        );
        assert!(files.rows().is_empty());
        assert!(files.requested, "the new context is still owed a read");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn filter_hits_never_outlive_the_query_they_were_walked_for() {
        let root = temp_dir("stale-hits");
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("main.rs"), "fn main() {}").unwrap();
        let mut files = FilesState::default();
        files.roots.push(TreeRoot {
            kind: RootKind::Working,
            path: root.clone(),
        });
        files.filter = "main".into();
        let land = files.slot.fill();
        land(Listing::Filter(walk(
            std::slice::from_ref(&root),
            "main",
            &AtomicBool::new(false),
        )));
        // The person keeps typing before that listing lands.
        files.filter = "mainx".into();
        files.refresh_filter();
        assert!(
            files.matches.entries.is_empty(),
            "the previous query's matches go at once"
        );
        files.collect();
        assert!(
            files.matches.entries.is_empty(),
            "a late listing is not shown under the new query"
        );
        assert!(files.requested, "the new query is read again");
        assert!(files.rows().is_empty());
        // A listing for the query in the field is published, whatever the frame asked before.
        files.filter = "main".into();
        let land = files.slot.fill();
        land(Listing::Filter(walk(
            std::slice::from_ref(&root),
            "main",
            &AtomicBool::new(false),
        )));
        files.collect();
        assert_eq!(
            files.matches.entries.len(),
            1,
            "a listing for the current query is published"
        );
        assert_eq!(files.rows().len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_hidden_workbench_starts_no_git_read_and_keeps_the_request_for_when_it_opens() {
        let mut workbench = Workbench::with_waker(Arc::new(|| {}));
        let ctx = egui::Context::default();
        let frame = |view: &mut Workbench| view.begin_frame(&ctx, None, None, TokenEstimation::default());
        workbench.git.request_refresh();
        frame(&mut workbench);
        assert!(workbench.git.needs_refresh, "a hidden workbench reads nothing");
        workbench.open = true;
        frame(&mut workbench);
        assert!(
            workbench.git.needs_refresh,
            "opening Files does not queue Git ahead of it"
        );
        workbench.show(Tab::Git);
        frame(&mut workbench);
        assert!(!workbench.git.needs_refresh, "the read starts when Git opens");
    }

    #[test]
    fn folder_listing_puts_directories_first_and_skips_nothing_readable() {
        let root = temp_dir("list");
        std::fs::create_dir(root.join("b-folder")).unwrap();
        std::fs::write(root.join("a.txt"), "hello").unwrap();
        let entries = list_dir(&root);
        assert_eq!(entries[0].name, "b-folder");
        assert!(entries[0].is_dir);
        assert!(entries.iter().any(|entry| entry.name == "a.txt"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn recent_order_sorts_by_modified_time_with_folders_first() {
        let entry = |name: &str, is_dir: bool, modified: u64| Entry {
            name: name.to_owned(),
            path: PathBuf::from(name),
            is_dir,
            size: 0,
            modified: Some(modified),
        };
        let root = Path::new("root");
        let mut files = FilesState::default();
        files.set_context(Some(root), None);
        let mut entries = vec![
            entry("old.txt", false, 10),
            entry("new.txt", false, 30),
            entry("folder", true, 20),
        ];
        sort_entries(&mut entries);
        files.tree.insert(root.into(), entries);
        files.recent = true;
        assert_eq!(
            files.row_entries().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            vec!["folder", "new.txt", "old.txt"]
        );
    }

    #[test]
    fn project_scripts_are_listed_and_use_the_lockfile_manager() {
        let root = temp_dir("scripts");
        std::fs::write(
            root.join("package.json"),
            r#"{"scripts":{"test":"vitest","build":"vite build","not-a-script":1,"   ":"blank","bad\nkey":"newline"}}"#,
        )
        .unwrap();
        let scripts = project_scripts(&root);
        assert!(scripts.contains(&"test".to_owned()));
        assert!(scripts.contains(&"build".to_owned()));
        assert_eq!(scripts.len(), 2);
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        let (tx, rx) = std::sync::mpsc::channel();
        let queue = background::Queue::start(Arc::new(move || {
            let _ = tx.send(());
        }))
        .unwrap();
        files.request_scripts(&queue);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        files.collect();
        assert_eq!(files.workspace_scripts.as_ref().unwrap().names, scripts);
        std::fs::remove_file(root.join("package.json")).unwrap();
        files.request_scripts(&queue);
        assert_eq!(files.workspace_scripts.as_ref().unwrap().names, scripts);
        files.close_menus();
        files.request_scripts(&queue);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        files.collect();
        assert!(files.workspace_scripts.as_ref().unwrap().names.is_empty());
        std::fs::write(
            root.join("package.json"),
            "\u{feff}{\"scripts\":{\"start\":\"node index.js\"}}",
        )
        .unwrap();
        assert_eq!(project_scripts(&root), vec!["start"]);
        std::fs::write(root.join("package.json"), r#"{"scripts":{"test":"vitest"}}"#).unwrap();
        let before = ProjectScripts::read(&root);
        assert_eq!(before.command("test"), "npm run 'test'");
        assert_eq!(before.command("$test's `task`"), "npm run '$test''s `task`'");
        std::fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(before.command("test"), "npm run 'test'");
        assert_eq!(ProjectScripts::read(&root).command("test"), "pnpm run 'test'");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn failed_shell_keeps_its_retry_reason_across_context_switches_and_forgets_deleted_sessions() {
        let mut wb = Workbench::default();
        let a = r#"None|Some("a")"#;
        let b = r#"None|Some("b")"#;
        wb.terminal.launch_failed(a, "failure a".into());
        wb.terminal.launch_failed(b, "failure b".into());
        for (context, reason) in [(a, "failure a"), (b, "failure b"), (a, "failure a")] {
            wb.terminal.activate(context, None, Path::new("."));
            assert_eq!(wb.terminal.error.as_deref(), Some(reason));
            assert!(wb.terminal.failed.contains_key(context));
        }
        wb.stop_terminals_for_session("a");
        assert!(!wb.terminal.failed.contains_key(a));
        assert!(wb.terminal.failed.contains_key(b));
    }

    #[test]
    fn terminal_session_cleanup_matches_only_that_conversations_shells() {
        let work = format!("{:?}", Some(std::path::PathBuf::from(r"C:\work")));
        let a = format!("{work}|{:?}", Some("session-a"));
        let b = format!("{work}|{:?}", Some("session-b"));
        assert!(terminal_context_is_session(&a, "session-a"));
        assert!(!terminal_context_is_session(&b, "session-a"));
        assert!(!terminal_context_is_session("session-a", "session-a"));
    }

    #[test]
    fn the_filter_matches_relative_paths_and_respects_the_cap() {
        let root = temp_dir("filter");
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("other.txt"), "x").unwrap();
        let hits = search(&root, "SRC/Main");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].name.contains("main.rs"));
        for i in 0..=MAX_FILTER_MATCHES {
            std::fs::write(root.join(format!("match-{i}.txt")), []).unwrap();
        }
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        files.filter = "match-".into();
        files.requested = false;
        files.matches = walk(std::slice::from_ref(&root), &files.filter, &AtomicBool::new(false));
        assert_eq!(files.rows().len(), MAX_FILTER_MATCHES);
        assert!(files.matches.incomplete);
        assert!(files.status(true, Language::English).unwrap().contains("incomplete"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_keeps_the_sort_section_not_the_tab_selector() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let mut icons = barehand_ui::icons::IconCache::default();
        let mut files = FilesState::default();
        let work = Path::new("workspace");
        files.set_context(Some(work), Some(work));
        assert_eq!(files.roots.len(), 1);
        files.workspace_menu = true;
        let (shapes, _) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), None);
        for text in ["Sort by", "Name", "Recently modified"] {
            assert!(has_text(&shapes, text), "missing {text}");
        }
        for text in ["Files", "Changes", "Terminal", "Preview", "Browser", "Git", "Editor"] {
            assert!(!has_text(&shapes, text), "duplicate tab {text}");
        }
        let heading = shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == "Sort by" => Some(t.pos.y),
                _ => None,
            })
            .unwrap();
        assert!(shapes.iter().any(|shape| matches!(&shape.shape, egui::Shape::Rect(line)
            if line.fill == Palette::dark().hair && line.rect.height() == 1.0 &&
                line.rect.width() > 100.0 && (0.0..20.0).contains(&(heading - line.rect.center().y)))));
    }

    #[test]
    fn filter_keeps_root_priority_metadata_and_resorts_without_another_walk() {
        let work = temp_dir("workbench-filter-work");
        let session = temp_dir("workbench-filter-session");
        for name in ["z.rs", "A.rs", "b.rs"] {
            std::fs::write(work.join(name), "Rust").unwrap();
        }
        std::fs::write(session.join("1.rs"), "session").unwrap();
        let mut files = FilesState::default();
        files.set_context(Some(&work), Some(&session));
        files.filter = ".rs".into();
        files.matches = walk(&[work.clone(), session.clone()], ".rs", &AtomicBool::new(false));
        assert!(!files.matches.incomplete);
        assert_eq!(files.matches.entries[1].size, 4);
        assert!(files.matches.entries.iter().all(|e| e.modified.is_some()));
        assert_eq!(
            files.row_entries().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["A.rs", "b.rs", "z.rs", "1.rs"]
        );
        let mut entries = std::mem::take(&mut files.matches).entries;
        let last = entries.split_off(3);
        for (entry, modified) in entries.iter_mut().zip([1, 1, 2]) {
            entry.modified = Some(modified);
        }
        files.matches.insert(work.clone(), entries);
        files.matches.insert(session.clone(), last);
        let index = files.matches.recent.as_ptr();
        files.recent = true;
        assert_eq!(
            files.row_entries().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["z.rs", "A.rs", "b.rs", "1.rs"]
        );
        assert_eq!(files.matches.recent.as_ptr(), index);
        assert_eq!(files.rows.iter().map(|r| r.root).collect::<Vec<_>>(), [0, 0, 0, 1]);
        files.filter.clear();
        files.refresh_filter();
        assert!(files.rows().is_empty());
        assert!(files.requested, "a filter may interrupt the first tree read");
        std::fs::remove_dir_all(work).unwrap();
        std::fs::remove_dir_all(session).unwrap();
    }

    #[test]
    fn unreadable_folders_are_not_silently_reported_as_empty() {
        let root = temp_dir("missing-listing");
        let missing = root.join("missing");
        let (entries, incomplete) = list_folder(&missing, &AtomicBool::new(false));
        assert!(entries.is_empty() && incomplete);
        assert!(walk(&[missing], "test", &AtomicBool::new(false)).incomplete);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn landing_a_new_directory_does_not_copy_existing_entry_strings() {
        let root = temp_dir("workbench-append");
        let child = root.join("sub");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(child.join("file.txt"), "data").unwrap();
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        files.tree = listed(&root);
        files.recent = true;
        let name = files.row_entries().next().unwrap().name.as_ptr();
        files.expanded.insert(child.clone());
        files.slot.fill()(Listing::Tree {
            replace: false,
            listed: listed(&child),
        });
        files.collect();
        assert_eq!(files.row_entries().next().unwrap().name.as_ptr(), name);
        assert_eq!(files.row_entries().nth(1).unwrap().path, child.join("file.txt"));
        assert_eq!(files.rows()[1].depth, 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_refresh_cannot_be_consumed_by_an_older_listing() {
        let mut files = FilesState::default();
        files.set_context(Some(Path::new("work")), None);
        files.slot.fill()(Listing::Tree {
            replace: true,
            listed: ListingCache::default(),
        });
        files.refresh_tree();
        files.collect();
        assert!(files.refresh && files.requested && !files.slot.pending());
    }

    #[test]
    fn a_text_only_turn_reserves_but_never_spawns_a_terminal() {
        let Some(engine) = barehand_shell::discover_all().into_iter().next() else {
            return;
        };
        let mut workbench = Workbench::default();
        let cwd = std::env::temp_dir();
        let shell = workbench.ensure_shared_shell("text-only", Some(&engine), &cwd).unwrap();
        workbench.pump_terminals();
        let pending = &workbench.terminal.pending["text-only"];
        assert!(pending.launch.poll().is_none() && !pending.requested);
        assert!(workbench.terminal.sessions.is_empty());
        let cancel = barehand_core::CancelToken::new();
        cancel.cancel();
        assert!(matches!(
            shell.run("must not run", &cancel, &mut |_| {}),
            Err(barehand_shell::ShellError::Cancelled)
        ));
        assert!(pending.launch.poll().is_none());
        drop(shell);
        workbench.pump_terminals();
        assert!(workbench.terminal.pending.is_empty());
        assert!(workbench.terminal.sessions.is_empty());
        assert!(workbench.terminal.failed.is_empty());
    }

    #[test]
    fn filter_skips_git_internals_and_still_reaches_sibling_sources() {
        let root = temp_dir("filter-git");
        std::fs::create_dir_all(root.join(".git").join("objects")).unwrap();
        std::fs::write(root.join(".git").join("config"), "x").unwrap();
        for i in 0..50 {
            std::fs::write(root.join(".git").join("objects").join(format!("obj-{i}")), "x").unwrap();
        }
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("lib.rs"), "pub fn lib() {}").unwrap();
        let hits = search(&root, "lib.rs");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].name.ends_with("lib.rs"));
        assert!(search(&root, ".git").iter().all(|hit| !hit.name.contains(".git")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_files_filter_is_hidden_without_a_working_folder() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let cases = [
            ("no folder", Vec::new(), false),
            (
                "session data only",
                vec![TreeRoot {
                    kind: RootKind::Session,
                    path: PathBuf::from(r"C:\tmp\session"),
                }],
                false,
            ),
            (
                "working folder",
                vec![TreeRoot {
                    kind: RootKind::Working,
                    path: PathBuf::from(r"C:\tmp\project"),
                }],
                true,
            ),
        ];
        for (name, roots, expected) in cases {
            let mut files = FilesState {
                roots,
                ..Default::default()
            };
            let mut icons = barehand_ui::icons::IconCache::new();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(360.0);
                draw_tree(ui, &mut files, None, &mut icons, Palette::dark(), Language::English);
            });
            let visible = output.shapes.iter().any(|shape| {
                matches!(
                    &shape.shape,
                    egui::Shape::Text(text)
                        if text.galley.text().contains("Filter this folder")
                )
            });
            assert_eq!(visible, expected, "{name}: filter visibility");
            output.textures_delta.clear();
        }
    }

    #[test]
    fn files_list_every_extension_without_a_preview_whitelist() {
        let root = temp_dir("extensions");
        let names = [
            "README.md",
            "rust-toolchain.toml",
            "rustfmt.toml",
            "blob.bin",
            "data.xyz",
            "Makefile",
            "script.ps1",
            "photo.HEIC",
        ];
        for name in names {
            std::fs::write(root.join(name), "x").unwrap();
        }
        let mut files = FilesState::default();
        files.roots.push(TreeRoot {
            kind: RootKind::Working,
            path: root.clone(),
        });
        files.tree = listed(&root);
        let row_names: Vec<&str> = files.row_entries().map(|row| row.name.as_str()).collect();
        for name in names {
            assert!(
                row_names.contains(&name),
                "{name} is missing from Files rows: {row_names:?}"
            );
        }
        assert_eq!(row_names.len(), names.len(), "no extension is hidden or synthesized");
        assert!(files.row_entries().all(|row| !row.is_dir));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn files_menu_is_probed_once_per_request_and_never_reuses_another_rows_result() {
        let root = temp_dir("row-menu");
        std::fs::write(root.join("notes.unknown"), "text").unwrap();
        std::fs::write(root.join("fake.jpg"), b"PK\x03\x04\0").unwrap();
        std::fs::create_dir(root.join("folder.pdf")).unwrap();
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        files.tree = listed(&root);
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, false);
        let mut icons = barehand_ui::icons::IconCache::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let queue = background::Queue::start(Arc::new(move || {
            let _ = tx.send(());
        }))
        .unwrap();
        files.prepare_rows();
        let open = |files: &mut FilesState, name: &str| {
            let row = files.tree.entries.iter().find(|row| row.name == name).unwrap();
            let id = file_row_id(files.context, 0, &row.path).with("more");
            files.row_menu.request(id, row, Some(&queue));
            if !row.is_dir {
                rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
            }
        };
        for (name, preview) in [("notes.unknown", true), ("fake.jpg", false), ("folder.pdf", false)] {
            open(&mut files, name);
            files_frame(&ctx, &mut files, &mut icons, Vec::new(), None);
            let (shapes, _) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), None);
            assert!(has_text(&shapes, "Open in editor"));
            assert_eq!(has_text(&shapes, "Open in workbench"), preview, "{name}");
        }
        open(&mut files, "notes.unknown");
        files.close_menus();
        files.row_menu.poll(&ctx);
        assert!(files.row_menu.open.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn files_rows_select_on_one_click_and_open_default_only_on_a_file_double_click() {
        // Files select on one click and open only on double click.
        assert_eq!(row_action(false, false, true, false), RowAction::Select);
        assert_eq!(row_action(false, true, true, false), RowAction::Select);
        assert_eq!(row_action(false, false, false, true), RowAction::OpenDefault);
        assert_eq!(row_action(false, true, true, true), RowAction::OpenDefault);
        // Folders: one click toggles, and even a double click never opens them through the shell.
        assert_eq!(row_action(true, false, true, false), RowAction::ToggleFolder);
        assert_eq!(row_action(true, false, true, true), RowAction::ToggleFolder);
        assert_eq!(row_action(true, true, true, false), RowAction::None);
        assert_eq!(row_action(false, false, false, false), RowAction::None);
        assert_eq!(row_action(true, false, false, false), RowAction::None);
    }

    #[test]
    fn file_links_queue_a_default_open_and_have_no_detail_view() {
        let mut workbench = Workbench::default();
        let path = PathBuf::from(r"C:\work\report.pdf");
        workbench.open_file(path.clone());
        assert!(workbench.open);
        assert_eq!(workbench.tab, Tab::Files);
        match workbench.take_pending_open_action() {
            Some(FileAction::OpenDefault(queued)) => assert_eq!(queued, path),
            _ => panic!("a file link must dispatch the shell's default open, not a detail view"),
        }
        assert!(
            workbench.take_pending_open_action().is_none(),
            "the queued open runs once"
        );
    }

    fn visible_axis(text: &egui::epaint::TextShape) -> f32 {
        let mut span = egui::Rangef::NOTHING;
        for row in &text.galley.rows {
            for glyph in &row.glyphs {
                let [first, last] = glyph.uv_rect.ink_rows;
                if first < last {
                    let y = text.pos.y + row.pos.y + glyph.pos.y + glyph.uv_rect.offset.y;
                    for edge in [first, last] {
                        let point = y + f32::from(edge) / text.galley.pixels_per_point;
                        span.min = span.min.min(point);
                        span.max = span.max.max(point);
                    }
                }
            }
        }
        span.center()
    }

    fn text_center_y(shapes: &[egui::epaint::ClippedShape], label: &str) -> f32 {
        shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == label => Some(visible_axis(text)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no text shape for {label:?}"))
    }

    #[test]
    fn file_ink_shares_the_icon_axis_across_fonts_widths_and_scale_factors() {
        let work = temp_dir("file-axis");
        let names = [
            "部署说明.md",
            "README.txt",
            "py批处理.gyp",
            "中文排版",
            "very-long-name-混合并截断-2026.zip",
        ];
        for (i, name) in names.iter().enumerate() {
            std::fs::write(work.join(name), vec![0; i + 1]).unwrap();
        }
        for (scale, width) in [(1.0, 320.0), (1.25, 210.0), (1.5, 138.0), (2.0, 380.0)] {
            let mut files = FilesState::default();
            files.set_context(Some(&work), None);
            files.tree.insert(work.clone(), list_dir(&work));
            let ctx = egui::Context::default();
            barehand_ui::install(&ctx, true);
            barehand_ui::motion::set_enabled(&ctx, false);
            ctx.set_pixels_per_point(scale);
            let mut icons = barehand_ui::icons::IconCache::new();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 600.0))),
                    ..Default::default()
                },
                |ui| {
                    draw_tree(ui, &mut files, None, &mut icons, Palette::dark(), Language::Chinese);
                },
            );
            output.textures_delta.clear();
            let shapes = &output.shapes;
            let axes: Vec<_> = shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Mesh(mesh) if (mesh.calc_bounds().width() - 15.0).abs() < 0.01 => {
                        Some(mesh.calc_bounds().center().y)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(axes.len(), names.len());
            for (i, name) in names.iter().enumerate() {
                let axis = text_center_y(shapes, name);
                assert!(
                    axes.iter().any(|y| (axis - y).abs() < 0.1),
                    "{scale}: {name}, {axis}, {axes:?}"
                );
                if width > 150.0 {
                    let size = text_center_y(shapes, &crate::binary_size(i as u64 + 1).to_string());
                    assert!((size - axis).abs() < 0.05, "{scale}: {name}, {size}, {axis}");
                }
            }
        }
        std::fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn files_rows_and_section_headings_share_one_vertical_rhythm() {
        let work = temp_dir("rhythm-work");
        let session = temp_dir("rhythm-session");
        for name in ["README.md", "rust-toolchain.toml", "rustfmt.toml"] {
            std::fs::write(work.join(name), "x").unwrap();
        }
        std::fs::create_dir(session.join(".state")).unwrap();
        std::fs::create_dir(session.join("images")).unwrap();
        std::fs::write(session.join("log"), "x").unwrap();
        let mut files = FilesState::default();
        files.set_context(Some(&work), Some(&session));
        files.tree.insert(work.clone(), list_dir(&work));
        files.tree.insert(session.clone(), list_dir(&session));
        files.selected = Some(session.join("images"));
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut icons = barehand_ui::icons::IconCache::new();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 700.0))),
                ..Default::default()
            },
            |ui| {
                ui.set_width(420.0);
                draw_tree(ui, &mut files, None, &mut icons, Palette::dark(), Language::English);
            },
        );
        let surface = |fill, height| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Rect(r) if r.fill == fill && r.rect.height() == height => Some(r.rect.x_range()),
                    _ => None,
                })
                .expect("painted surface")
        };
        let palette = Palette::dark();
        assert_eq!(
            surface(palette.fill, WORKBENCH_FIELD_HEIGHT),
            surface(palette.press, TREE_ROW_HEIGHT)
        );
        let pitch = TREE_ROW_HEIGHT + TREE_ROW_GAP;
        let readme = text_center_y(&output.shapes, "README.md");
        let toolchain = text_center_y(&output.shapes, "rust-toolchain.toml");
        let rustfmt = text_center_y(&output.shapes, "rustfmt.toml");
        let session_heading = text_center_y(&output.shapes, "Session data");
        let state = text_center_y(&output.shapes, ".state");
        let images = text_center_y(&output.shapes, "images");
        for (above, below, what) in [
            (readme, toolchain, "file to file"),
            (toolchain, rustfmt, "file to file"),
            (rustfmt, session_heading, "file to section heading"),
            (session_heading, state, "section heading to first row"),
            (state, images, "folder to folder"),
        ] {
            assert!(
                (below - above - pitch).abs() < 0.05,
                "{what}: expected a {pitch} px centre pitch, got {}",
                below - above
            );
        }
        output.textures_delta.clear();
        let _ = std::fs::remove_dir_all(work);
        let _ = std::fs::remove_dir_all(session);
    }

    fn files_frame(
        ctx: &egui::Context,
        files: &mut FilesState,
        icons: &mut barehand_ui::icons::IconCache,
        events: Vec<egui::Event>,
        time: Option<f64>,
    ) -> (Vec<egui::epaint::ClippedShape>, Option<FileAction>) {
        let mut action = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 700.0))),
                time,
                events,
                ..Default::default()
            },
            |ui| {
                ui.set_width(420.0);
                action = draw_tree(ui, files, None, icons, Palette::dark(), Language::English);
            },
        );
        output.textures_delta.clear();
        (output.shapes, action)
    }

    #[test]
    fn nested_tree_folds_clip_only_their_descendants() {
        let fold = |lines| TreeFold {
            lines,
            progress: 0.5,
            path: PathBuf::new(),
            open: true,
        };
        let folds = [fold(2..8), fold(3..7), fold(9..11)];
        let tree = TreeSpan {
            lines: 0..12,
            folds: &folds,
        };
        let height = tree.clone().height();
        assert_eq!(height, 7.);
        let mut visible = Vec::new();
        tree.visit(0., height, 1., &mut |lines, y, end, alpha| {
            if !lines.is_empty() {
                visible.push((lines, y, end, alpha));
            }
        });
        assert_eq!(
            visible,
            [
                (0..2, 0., 2., 1.),
                (2..3, 2., 3., 0.5),
                (3..7, 3., 4., 0.25),
                (8..9, 4., 5., 1.),
                (9..11, 5., 6., 0.5),
                (11..12, 6., 7., 1.)
            ]
        );
    }

    #[test]
    fn tree_folds_reverse_without_jumping_and_respect_disabled_motion() {
        let root = temp_dir("reverse");
        let folder = root.join("src");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("readme.md"), "ok").unwrap();
        std::fs::write(root.join("tail.md"), "ok").unwrap();
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        files.tree.insert(root.clone(), list_dir(&root));
        files.tree.insert(folder.clone(), list_dir(&folder));
        files.requested = false;
        let ctx = egui::Context::default();
        let mut icons = barehand_ui::icons::IconCache::default();
        let mut y = |t, files: &mut FilesState| {
            let (shapes, _) = files_frame(&ctx, files, &mut icons, Vec::new(), Some(t));
            shapes
                .iter()
                .find_map(|cs| match &cs.shape {
                    egui::Shape::Text(text) if text.galley.text() == "tail.md" => Some(text.pos.y),
                    _ => None,
                })
                .unwrap()
        };
        let closed = y(0., &mut files);
        files.toggle_folder(folder.clone());
        assert_eq!(closed, y(0.01, &mut files));
        let mid = y(0.10, &mut files);
        assert!(mid > closed + TREE_PITCH / 2. && mid < closed + TREE_PITCH);
        files.toggle_folder(folder.clone());
        assert_eq!(mid, y(0.10, &mut files));
        assert_eq!(closed, y(0.35, &mut files));
        assert!(files.folds.is_empty() && !files.requested);
        motion::set_enabled(&ctx, false);
        files.toggle_folder(folder);
        assert!((y(0.4, &mut files) - closed - TREE_PITCH).abs() < 0.1);
        assert!(files.folds.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn first_expansion_loads_a_new_folder_and_filtering_never_walks_it_twice() {
        let root = temp_dir("first-expand");
        let src = root.join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("readme.md"), "sample").unwrap();
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        let (tx, rx) = std::sync::mpsc::channel();
        let queue = background::Queue::start(Arc::new(move || {
            let _ = tx.send(());
        }))
        .unwrap();
        let settle = |files: &mut FilesState| {
            assert!(std::mem::take(&mut files.requested));
            files.request(&queue);
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            files.collect();
        };
        settle(&mut files);
        assert_eq!(files.rows().len(), 1);
        files.toggle_folder(src.clone());
        settle(&mut files);
        assert_eq!(files.row_entries().nth(1).unwrap().path, src.join("readme.md"));
        files.filter = "readme".into();
        files.refresh_filter();
        settle(&mut files);
        let rows = files.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].root, 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_large_file_tree_lays_out_only_its_visible_single_line_rows() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        let mut icons = barehand_ui::icons::IconCache::new();
        let mut files = FilesState::default();
        let root = Path::new(r"C:\fixture");
        files.set_context(Some(root), None);
        let children = (0..MAX_TREE_ENTRIES)
            .map(|index| {
                let name = format!("file-{index:04}-{}.txt", "中文-gyp".repeat(20));
                Entry {
                    path: root.join(&name),
                    name,
                    is_dir: false,
                    size: 1,
                    modified: None,
                }
            })
            .collect();
        files.tree.insert(root.to_owned(), children);
        let (shapes, _) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), None);
        let names: Vec<_> = shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text().starts_with("file-") => Some(text),
                _ => None,
            })
            .collect();
        assert!(
            !names.is_empty() && names.len() < 30,
            "{} texts for a 700px viewport",
            names.len()
        );
        assert!(names.iter().all(|text| text.galley.rows.len() == 1));
    }

    #[test]
    fn files_ui_click_selects_a_file_toggles_a_folder_and_double_click_opens_default() {
        let root = temp_dir("click-work");
        std::fs::write(root.join("README.md"), "x").unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        let readme = root.join("README.md");
        let src = root.join("src");
        let mut files = FilesState::default();
        files.roots.push(TreeRoot {
            kind: RootKind::Working,
            path: root.clone(),
        });
        files.tree.insert(root.clone(), list_dir(&root));
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut icons = barehand_ui::icons::IconCache::new();
        let button = |pos: Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };

        let (shapes, action) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), None);
        assert!(action.is_none());
        let file_pos = Pos2::new(120.0, text_center_y(&shapes, "README.md"));
        files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![egui::Event::PointerMoved(file_pos), button(file_pos, true)],
            Some(0.05),
        );
        let (shapes, action) = files_frame(&ctx, &mut files, &mut icons, vec![button(file_pos, false)], Some(0.06));
        assert!(action.is_none(), "a single click must not open a file");
        assert_eq!(files.selected.as_deref(), Some(readme.as_path()));

        let folder_pos = Pos2::new(120.0, text_center_y(&shapes, "src"));
        files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![egui::Event::PointerMoved(folder_pos), button(folder_pos, true)],
            Some(0.20),
        );
        let (shapes, action) = files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![button(folder_pos, false)],
            Some(0.21),
        );
        assert!(action.is_none(), "a folder click must not open the shell");
        assert!(files.expanded.contains(&src));
        assert_eq!(
            files.selected.as_deref(),
            Some(readme.as_path()),
            "a folder click leaves selection alone"
        );

        let file_pos = Pos2::new(120.0, text_center_y(&shapes, "README.md"));
        files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![egui::Event::PointerMoved(file_pos), button(file_pos, true)],
            Some(1.00),
        );
        files_frame(&ctx, &mut files, &mut icons, vec![button(file_pos, false)], Some(1.01));
        files_frame(&ctx, &mut files, &mut icons, vec![button(file_pos, true)], Some(1.10));
        let (_, action) = files_frame(&ctx, &mut files, &mut icons, vec![button(file_pos, false)], Some(1.11));
        assert!(
            matches!(action, Some(FileAction::OpenDefault(ref path)) if path == &readme),
            "a double click must dispatch the shell default open, got {action:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_blank_click_in_the_files_page_clears_the_selection_but_row_and_filter_clicks_do_not() {
        let root = temp_dir("blank-work");
        std::fs::write(root.join("README.md"), "x").unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        let readme = root.join("README.md");
        let mut files = FilesState::default();
        files.roots.push(TreeRoot {
            kind: RootKind::Working,
            path: root.clone(),
        });
        files.tree.insert(root.clone(), list_dir(&root));
        files.selected = Some(readme.clone());
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut icons = barehand_ui::icons::IconCache::new();
        let button = |pos: Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };

        let (shapes, action) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), None);
        assert!(action.is_none());
        let file_pos = Pos2::new(120.0, text_center_y(&shapes, "README.md"));
        let filter_pos = Pos2::new(120.0, text_center_y(&shapes, "Filter this folder"));

        // A row click must not be mistaken for a blank click.
        files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![egui::Event::PointerMoved(file_pos), button(file_pos, true)],
            Some(0.05),
        );
        files_frame(&ctx, &mut files, &mut icons, vec![button(file_pos, false)], Some(0.06));
        assert_eq!(files.selected.as_deref(), Some(readme.as_path()));

        // The filter is above the blank-area interaction and must keep the selection too.
        files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![egui::Event::PointerMoved(filter_pos), button(filter_pos, true)],
            Some(0.20),
        );
        files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![button(filter_pos, false)],
            Some(0.21),
        );
        assert_eq!(
            files.selected.as_deref(),
            Some(readme.as_path()),
            "a filter click must leave the selection alone"
        );

        // A click well below the rows, still inside the tree page, clears the selection.
        let blank_pos = Pos2::new(120.0, 620.0);
        files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![egui::Event::PointerMoved(blank_pos), button(blank_pos, true)],
            Some(0.40),
        );
        let (_, action) = files_frame(&ctx, &mut files, &mut icons, vec![button(blank_pos, false)], Some(0.41));
        assert!(action.is_none(), "a blank click must not open a file");
        assert!(files.selected.is_none(), "a blank click must clear the selection");
        assert!(files.expanded.is_empty(), "a blank click must not change folders");
        let _ = std::fs::remove_dir_all(root);
    }

    fn measured_field(shapes: &[egui::epaint::ClippedShape], hint: &str, palette: Palette) -> (f32, f32, u8) {
        let (text_pos, text_center) = shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == hint => {
                    Some((text.pos, Pos2::new(text.pos.x, text.pos.y + text.galley.size().y * 0.5)))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no hint text for {hint:?}"));
        shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect)
                    if rect.fill == palette.fill
                        && rect.rect.contains(text_center)
                        && (rect.rect.height() - WORKBENCH_FIELD_HEIGHT).abs() < 0.51
                        && rect.corner_radius.nw == WORKBENCH_FIELD_RADIUS =>
                {
                    Some((rect.rect.height(), text_pos.x - rect.rect.left(), rect.corner_radius.nw))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no field rect for {hint:?}"))
    }

    #[test]
    fn workbench_single_line_fields_share_height_radius_and_inset() {
        let palette = Palette::dark();

        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut files = FilesState {
            roots: vec![TreeRoot {
                kind: RootKind::Working,
                path: PathBuf::from(r"C:\tmp\project"),
            }],
            ..Default::default()
        };
        let mut icons = barehand_ui::icons::IconCache::new();
        let mut filter_output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 600.0))),
                ..Default::default()
            },
            |ui| {
                ui.set_width(420.0);
                draw_tree(ui, &mut files, None, &mut icons, palette, Language::English);
            },
        );
        let filter = measured_field(&filter_output.shapes, "Filter this folder", palette);

        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut state = PreviewState::default();
        assert!(state.add_tab(None));
        let mut icons = barehand_ui::icons::IconCache::new();
        let mut address_output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(520.0, 600.0))),
                ..Default::default()
            },
            |ui| {
                ui.set_width(520.0);
                let _ = preview::draw(ui, &mut state, &mut icons, palette, Language::English, false);
            },
        );
        let address = measured_field(&address_output.shapes, "example.com / localhost:3000", palette);
        filter_output.textures_delta.clear();
        address_output.textures_delta.clear();

        assert!(
            (filter.0 - WORKBENCH_FIELD_HEIGHT).abs() < 0.01,
            "filter height {:?}",
            filter
        );
        assert!(
            (address.0 - WORKBENCH_FIELD_HEIGHT).abs() < 0.01,
            "address height {:?}",
            address
        );
        assert!(
            (address.0 - filter.0).abs() < 0.01,
            "fields disagree: {filter:?} vs {address:?}"
        );
        assert_eq!(filter.2, WORKBENCH_FIELD_RADIUS);
        assert_eq!(address.2, WORKBENCH_FIELD_RADIUS);
        assert!(
            (filter.1 - WORKBENCH_FIELD_INSET_X).abs() < 0.01,
            "filter inset {:?}",
            filter
        );
        assert!(
            (address.1 - WORKBENCH_FIELD_INSET_X).abs() < 0.01,
            "address inset {:?}",
            address
        );
    }

    #[test]
    #[ignore = "device test: spawns real ConPTY shells"]
    fn switching_terminal_contexts_keeps_each_conpty() {
        let Some(engine) = barehand_shell::discover_all().into_iter().next() else {
            return;
        };
        let cwd = std::env::temp_dir();
        let mut state = TerminalState::default();
        state.reserve("session-a", Some(&engine), &cwd);
        let tool = state.shared_shell_for("session-a").expect("turn reservation");
        let launch = Arc::clone(&state.pending["session-a"].launch);
        let worker = std::thread::spawn(move || tool.prepare());
        state.activate("session-a", Some(&engine), &cwd);
        assert!(worker.join().unwrap());
        state.pump_all();
        let bridge = launch.poll().unwrap().as_ref().unwrap();
        assert!(Arc::ptr_eq(&state.sessions["session-a"].bridge, bridge));
        let a = state.shared_shell_for("session-a").expect("session a shell");
        state.activate("session-b", Some(&engine), &cwd);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while state.pending.contains_key("session-b") {
            state.pump_all();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let b = state.shared_shell_for("session-b").expect("session b shell");
        let a_kept = state
            .shared_shell_for("session-a")
            .expect("session a kept while hidden");
        assert!(Arc::ptr_eq(&a, &a_kept));
        assert!(!Arc::ptr_eq(&a, &b));
        state.pump_hidden("session-b");
        state.activate("session-a", Some(&engine), &cwd);
        let a_returned = state.shared_shell_for("session-a").expect("session a returned");
        assert!(Arc::ptr_eq(&a, &a_returned));
        state.pump_all();
    }

    #[test]
    #[ignore = "device test: spawns a real ConPTY shell"]
    fn a_project_script_is_typed_into_the_active_shell() {
        let Some(engine) = barehand_shell::discover_all().into_iter().next() else {
            return;
        };
        let cwd = temp_dir("script-terminal");
        let mut workbench = Workbench::default();
        workbench.run_project_script("echo barehand-script-ok", "script-context", Some(&engine), &cwd);
        assert!(workbench.terminal.error.is_none());
        assert!(workbench.tab == Tab::Shell);
        let mut seen = false;
        for _ in 0..200 {
            workbench.terminal.pump_all();
            if workbench
                .terminal
                .sessions
                .get("script-context")
                .is_some_and(|session| {
                    let screen = session.term.screen();
                    (0..screen.rows() as usize).any(|row| {
                        screen
                            .visible_line(row)
                            .is_some_and(|line| line.text().contains("barehand-script-ok"))
                    })
                })
            {
                seen = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(seen, "the typed command should run in the shell");
        let _ = std::fs::remove_dir_all(cwd);
    }

    fn has_text(shapes: &[egui::epaint::ClippedShape], label: &str) -> bool {
        shapes
            .iter()
            .any(|shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == label))
    }

    fn text_alpha_in(shapes: &[egui::epaint::ClippedShape], label: &str) -> Option<u8> {
        shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == label => text
                .galley
                .rows
                .first()
                .and_then(|row| row.row.visuals.mesh.vertices.first())
                .map(|vertex| vertex.color.a()),
            _ => None,
        })
    }

    #[test]
    fn a_revealed_row_outside_the_visible_slice_is_scrolled_into_view() {
        let root = PathBuf::from(r"C:\fixture-reveal-scroll");
        let target = root.join("file-0180.txt");
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        let children = (0..200)
            .map(|index| {
                let name = format!("file-{index:04}.txt");
                Entry {
                    path: root.join(&name),
                    name,
                    is_dir: false,
                    size: 1,
                    modified: None,
                }
            })
            .collect();
        files.tree.insert(root.clone(), children);
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, false);
        let mut icons = barehand_ui::icons::IconCache::new();

        // Without reveal, row 180 is virtualized out of the laid-out slice.
        let (before, _) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), Some(0.0));
        assert!(!has_text(&before, "file-0180.txt"));

        files.reveal(&target);
        assert!(files.reveal_scroll);
        assert!(
            files.take_reveal_row().is_none(),
            "the previous listing is not authoritative"
        );
        files.requested = false;
        let (revealed, _) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), Some(0.05));
        assert!(!files.reveal_scroll, "reveal flag must clear once the row scrolled");
        assert!(
            has_text(&revealed, "file-0180.txt"),
            "target row never entered the painted slice"
        );
        let y = text_center_y(&revealed, "file-0180.txt");
        assert!(y > 0.0 && y < 700.0, "target painted outside viewport at y={y}");
        // The scroll position persists on the next frame without re-arming reveal.
        let (next_frame, _) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), Some(0.10));
        assert!(has_text(&next_frame, "file-0180.txt"));
    }

    #[test]
    fn size_and_age_share_one_fixed_menu_slot_even_for_a_selected_file() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, false);
        let root = PathBuf::from(r"C:\files");
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        let name = "部署_py.gyp".repeat(12);
        let path = root.join(&name);
        files.selected = Some(path.clone());
        let id = file_row_id(files.context, 0, &path).with("more");
        files.tree.insert(
            root,
            vec![Entry {
                name: name.clone(),
                path,
                is_dir: false,
                size: 1536,
                modified: Some(barehand_core::time::now_secs()),
            }],
        );
        let mut icons = barehand_ui::icons::IconCache::new();
        let bounds = |shapes: &[egui::epaint::ClippedShape], label: &str| {
            shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => Some((t.pos, t.galley.size(), s.clip_rect)),
                _ => None,
            })
        };
        for (recent, meta) in [(false, "1.5 KB"), (true, "now")] {
            files.recent = recent;
            let (rest, _) = files_frame(
                &ctx,
                &mut files,
                &mut icons,
                vec![egui::Event::PointerMoved(Pos2::ZERO)],
                None,
            );
            let button = ctx.read_response(id).unwrap().rect;
            let (pos, size, _) = bounds(&rest, meta).expect("selection must not hide metadata");
            assert!(button.intersects(Rect::from_min_size(pos, size)));
            let title = bounds(&rest, &name).unwrap();
            assert!(title.2.right() <= pos.x.min(button.left()) - TREE_META_GAP);
            for pointer in [button.center(), pos2(90.0, button.center().y)] {
                let (over, _) = files_frame(
                    &ctx,
                    &mut files,
                    &mut icons,
                    vec![egui::Event::PointerMoved(pointer)],
                    None,
                );
                assert_eq!(ctx.read_response(id).unwrap().rect, button);
                assert_eq!(bounds(&over, &name), Some(title));
                assert!(bounds(&over, meta).is_none());
                assert!(
                    over.iter().any(
                        |s| matches!(&s.shape, egui::Shape::Mesh(m) if m.calc_bounds().center() == button.center())
                    )
                );
            }
        }
        ctx.memory_mut(|m| m.request_focus(id));
        let (focused, _) = files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![egui::Event::PointerMoved(Pos2::ZERO)],
            None,
        );
        assert!(!has_text(&focused, "now"));
    }

    #[test]
    fn a_cold_menu_click_cannot_select_the_row_or_outlive_its_anchor() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        let root = PathBuf::from(r"C:\files");
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        let path = root.join("file");
        let id = file_row_id(files.context, 0, &path).with("more");
        files.tree.insert(
            root,
            vec![Entry {
                path,
                name: "file".into(),
                is_dir: false,
                size: 3,
                modified: None,
            }],
        );
        let mut icons = barehand_ui::icons::IconCache::new();
        for button in [egui::PointerButton::Primary, egui::PointerButton::Secondary] {
            files_frame(&ctx, &mut files, &mut icons, vec![egui::Event::PointerGone], None);
            let pos = ctx.read_response(id).unwrap().rect.center();
            let mut events = crate::test_support::click_at(pos);
            for event in &mut events {
                if let egui::Event::PointerButton { button: b, .. } = event {
                    *b = button;
                }
            }
            let (_, action) = files_frame(&ctx, &mut files, &mut icons, events, None);
            assert!(action.is_none() && files.selected.is_none());
            assert_eq!(files.row_menu.open, Some(id));
            let tree = std::mem::take(&mut files.tree);
            files.rows_recent = None;
            files_frame(&ctx, &mut files, &mut icons, vec![], None);
            assert!(files.row_menu.open.is_none());
            files.tree = tree;
            files.rows_recent = None;
        }
    }

    #[test]
    fn nested_roots_and_recent_subtrees_only_project_each_entry_once() {
        let root = temp_dir("nested-roots");
        let nested = root.join("workspace");
        let folder = nested.join("dir");
        std::fs::create_dir_all(&folder).unwrap();
        for file in [root.join("state.rs"), nested.join("main.rs"), folder.join("lib.rs")] {
            std::fs::write(file, b"x").unwrap();
        }
        for roots in [[root.clone(), nested.clone()], [nested.clone(), root.clone()]] {
            let hits = walk(&roots, ".rs", &AtomicBool::new(false));
            assert_eq!(hits.entries.len(), 3);
            assert!(hits.entries.iter().any(|e| e.name == r"dir\lib.rs"));
            let mut files = FilesState::default();
            files.set_context(Some(&roots[0]), Some(&roots[1]));
            files.recent = true;
            for dir in [&root, &nested, &folder] {
                files.tree.insert(dir.clone(), list_dir(dir));
                files.expanded.insert(dir.clone());
            }
            let names: Vec<_> = files.row_entries().map(|e| e.name.as_str()).collect();
            assert_eq!(names.len(), 4);
            assert!(names.windows(3).any(|seq| seq == ["dir", "lib.rs", "main.rs"]));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_menu_stays_the_click_target_throughout_the_slide() {
        let root = PathBuf::from(r"C:\fixture-button-hover");
        let path = root.join("one.txt");
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        files.tree.insert(
            root.clone(),
            vec![Entry {
                path: path.clone(),
                name: "one.txt".to_owned(),
                is_dir: false,
                size: 1,
                modified: None,
            }],
        );
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, true);
        let mut icons = barehand_ui::icons::IconCache::new();
        let menu_id = file_row_id(files.context, 0, &path).with("more");
        files_frame(&ctx, &mut files, &mut icons, Vec::new(), Some(0.0));
        let button = ctx
            .read_response(menu_id)
            .expect("the button is registered on every frame")
            .rect;
        let mut time = 0.0;
        for step in 0..30 {
            time += 1.0 / 60.0;
            files_frame(
                &ctx,
                &mut files,
                &mut icons,
                vec![egui::Event::PointerMoved(button.center())],
                Some(time),
            );
            assert_eq!(
                ctx.widget_hits_at(button.center()).click.map(|widget| widget.id),
                Some(menu_id),
                "frame {step}: a moving glyph must not move its hit target"
            );
        }
        // A click there opens the row menu and never selects the row underneath.
        let button = |pressed: bool| egui::Event::PointerButton {
            pos: button.center(),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![button(true)],
            Some(time + 1.0 / 60.0),
        );
        files_frame(
            &ctx,
            &mut files,
            &mut icons,
            vec![button(false)],
            Some(time + 2.0 / 60.0),
        );
        assert_eq!(files.row_menu.open, Some(menu_id), "the click opens the row menu");
        assert_ne!(
            files.selected.as_deref(),
            Some(path.as_path()),
            "the row underneath is not selected"
        );
    }

    #[test]
    fn reveal_waits_for_missing_listings_and_ignores_paths_outside_roots() {
        let root = PathBuf::from(r"C:\fixture-reveal-pending");
        let target = root.join("sub").join("deep.txt");
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        files.reveal(&target);
        assert!(files.expanded.contains(&root.join("sub")));
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, false);
        let mut icons = barehand_ui::icons::IconCache::new();
        // The child listing has not landed yet: the reveal must stay pending, not time out or drop.
        let _ = files_frame(&ctx, &mut files, &mut icons, Vec::new(), Some(0.0));
        assert!(files.reveal_scroll && files.selected.as_deref() == Some(target.as_path()));
        // Land the two directory listings; the next draw finds the row and consumes the scroll.
        files.tree.insert(
            root.clone(),
            vec![Entry {
                path: root.join("sub"),
                name: "sub".into(),
                is_dir: true,
                size: 0,
                modified: None,
            }],
        );
        files.tree.insert(
            root.join("sub"),
            vec![Entry {
                path: target.clone(),
                name: "deep.txt".into(),
                is_dir: false,
                size: 1,
                modified: None,
            }],
        );
        files.rows_recent = None;
        files.requested = false;
        let (shapes, _) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), Some(0.05));
        assert!(!files.reveal_scroll);
        assert!(has_text(&shapes, "deep.txt"));

        files.reveal(&root.join("missing.txt"));
        files.requested = false;
        files.prepare_rows();
        assert!(files.take_reveal_row().is_none());
        assert!(!files.reveal_scroll && files.selected.is_none());
        files.reveal(&target);
        files.filter = "another".into();
        files.refresh_filter();
        assert!(!files.reveal_scroll);
        files.reveal(&root.join("..").join("other").join("outside.txt"));
        assert!(!files.reveal_scroll && files.selected.is_none());

        // A target outside every root must not leave a stale selection or pending scroll.
        files.selected = Some(root.join("other.txt"));
        files.reveal(Path::new(r"C:\outside-root\stray.txt"));
        assert!(files.selected.is_none());
        assert!(!files.reveal_scroll);
        let mut wb = Workbench::default();
        wb.files.set_context(Some(&root), None);
        wb.show_file(PathBuf::from(r"C:\outside-root\via-link.txt"));
        assert!(
            wb.files.selected.is_none(),
            "show_file must not pre-select an unbound/outside path"
        );
        if let Some(path) = wb.pending_reveal.take() {
            wb.files.reveal(&path);
        }
        assert!(wb.files.selected.is_none());
    }

    #[test]
    fn every_shell_entry_path_updates_last_page_for_last_tab_close() {
        for start in [Tab::Files, Tab::Git, Tab::Changes] {
            // Project script entry (`run_project_script`).
            let mut wb = Workbench::default();
            wb.activate(start);
            wb.run_project_script("echo barehand", "ctx-script", None, Path::new(r"C:\work"));
            assert_eq!(wb.tab, Tab::Shell, "script path tab from {start:?}");
            assert_eq!(wb.last_page, Tab::Shell, "script path last_page from {start:?}");
            assert!(wb.preview.add_tab(None));
            wb.activate(Tab::Preview);
            assert_eq!(wb.last_page, Tab::Shell);
            wb.tab_menu = true;
            wb.close_browser_tab(0);
            assert_eq!(
                wb.tab,
                Tab::Shell,
                "closing sole browser tab after script must return to Shell"
            );

            // Direct Shell activation (`activate(Tab::Shell)`).
            let mut wb = Workbench::default();
            wb.activate(start);
            wb.activate(Tab::Shell);
            assert_eq!(wb.last_page, Tab::Shell);
            assert!(wb.preview.add_tab(None));
            wb.activate(Tab::Preview);
            wb.close_browser_tab(0);
            assert_eq!(
                wb.tab,
                Tab::Shell,
                "closing sole browser tab after Open Shell must return to Shell"
            );
        }

        // Exercise Preview's real "Open Shell" button end to end.
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, false);
        let mut state = PreviewState::default();
        assert!(state.add_tab(None));
        let mut icons = barehand_ui::icons::IconCache::new();
        let mut wb = Workbench::default();
        wb.activate(Tab::Files);
        let mut clicked_shell = false;
        let mut pos = None;
        for step in 0..8 {
            let time = 0.1 + step as f64 * 0.05;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(520.0, 600.0))),
                    time: Some(time),
                    events: match (step, pos) {
                        (2, Some(p)) => vec![
                            egui::Event::PointerMoved(p),
                            egui::Event::PointerButton {
                                pos: p,
                                button: egui::PointerButton::Primary,
                                pressed: true,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                        (3, Some(p)) => vec![egui::Event::PointerButton {
                            pos: p,
                            button: egui::PointerButton::Primary,
                            pressed: false,
                            modifiers: egui::Modifiers::NONE,
                        }],
                        _ => Vec::new(),
                    },
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(500.0);
                    let result = preview::draw(ui, &mut state, &mut icons, Palette::dark(), Language::English, true);
                    if result.terminal {
                        clicked_shell = true;
                        wb.activate(Tab::Shell);
                    }
                },
            );
            if pos.is_none() {
                pos = output.shapes.iter().find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == "Open Shell" => {
                        Some(pos2(text.pos.x + 12.0, text.pos.y + 8.0))
                    }
                    _ => None,
                });
            }
            output.textures_delta.clear();
            if clicked_shell {
                break;
            }
        }
        assert!(
            clicked_shell,
            "clicking Preview's Open Shell button should set output.terminal"
        );
        assert_eq!(wb.tab, Tab::Shell);
        assert_eq!(
            wb.last_page,
            Tab::Shell,
            "Open Shell button branch must record Shell in last_page"
        );
        assert!(wb.preview.add_tab(None));
        wb.activate(Tab::Preview);
        wb.close_browser_tab(0);
        assert_eq!(wb.tab, Tab::Shell);
    }

    #[test]
    fn selector_glyphs_follow_the_hit_layer_without_pixel_steps() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
            let ctx = egui::Context::default();
            barehand_ui::install(&ctx, true);
            ctx.set_pixels_per_point(scale);
            motion::set_enabled(&ctx, true);
            let mut wb = Workbench {
                tab: Tab::Changes,
                open: true,
                tab_menu: true,
                ..Default::default()
            };
            let mut icons = barehand_ui::icons::IconCache::new();
            let layer = egui::LayerId::new(
                egui::Order::Tooltip,
                Id::unique("workbench-selector-menu").with("dropdown-layer"),
            );
            let strip = Rect::from_min_size(Pos2::new(311.0, 11.0), Vec2::new(480.0, HEADER));
            let mut origins = None;
            let mut animated = false;
            for time in [0.0, 0.025, 0.050, 0.075, 0.100, 0.125, 0.35] {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        time: Some(time),
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                        ..Default::default()
                    },
                    |ui| {
                        draw_selector(ui, &mut wb, &mut icons, Palette::dark(), strip, Language::English);
                    },
                );
                out.textures_delta.clear();
                if time == 0.0 {
                    continue;
                }
                let transform = ctx.layer_transform_to_global(layer).unwrap_or_default();
                animated |= transform.scaling < 1.0;
                // Compare actual glyph vertices in menu space, not the pre-snap text
                // origins. The selected label is also on the chip, behind the menu.
                let positions = ["Changes", "Context"].map(|label| {
                    let shape = out
                        .shapes
                        .iter()
                        .rev()
                        .find(|s| {
                            matches!(
                                &s.shape, egui::Shape::Text(t) if t.galley.text() == label
                            )
                        })
                        .unwrap();
                    let mesh = ctx.tessellate(vec![shape.clone()], out.pixels_per_point);
                    let egui::epaint::Primitive::Mesh(mesh) = &mesh[0].primitive else {
                        panic!("expected glyphs")
                    };
                    transform.inverse() * mesh.vertices[0].pos
                });
                for (pos, origin) in positions.iter().zip(origins.get_or_insert(positions).iter()) {
                    assert!(
                        pos.distance(*origin) * scale < 0.01,
                        "{scale}x, t={time}: {origin:?} -> {pos:?}"
                    );
                }
            }
            assert!(animated);
        }
    }

    #[test]
    fn closing_the_workbench_clears_transient_surfaces_even_on_direct_close_and_mid_exit_reopen() {
        let mut wb = Workbench {
            open: true,
            tab_menu: true,
            ..Workbench::default()
        };
        wb.files.workspace_menu = true;
        wb.files.row_menu.open = Some(Id::unique("row"));
        wb.close();
        assert!(!wb.open && !wb.tab_menu && !wb.files.workspace_menu && wb.files.row_menu.open.is_none());

        // A caller that only writes `open = false` is cleaned up by `sync_open_state` in draw.
        wb.tab_menu = true;
        wb.files.workspace_menu = true;
        wb.open = false;
        wb.sync_open_state();
        assert!(!wb.tab_menu && !wb.files.workspace_menu);

        // Full draw_selector round trip: open selector, close mid-exit via open=false only,
        // advance an exit frame, then reopen mid-exit and confirm the selector stays closed.
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, true);
        let mut icons = barehand_ui::icons::IconCache::new();
        let strip = Rect::from_min_size(Pos2::ZERO, Vec2::new(480.0, HEADER));
        let mut selector_frame = |wb: &mut Workbench, time: f64| -> (Vec<egui::epaint::ClippedShape>, bool) {
            wb.sync_open_state();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(700.0, 600.0))),
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(480.0);
                    draw_selector(ui, wb, &mut icons, Palette::dark(), strip, Language::English);
                },
            );
            let shapes = output.shapes;
            output.textures_delta.clear();
            let new_tab_row = has_text(&shapes, "New tab");
            (shapes, new_tab_row)
        };

        wb.open = true;
        wb.tab_menu = true;
        // The dropdown's own entrance starts from progress 0, so advance a few open frames.
        let mut visible = false;
        for time in [0.0, 0.05, 0.10, 0.30] {
            let (_, now_visible) = selector_frame(&mut wb, time);
            visible = now_visible;
        }
        assert!(visible, "selector menu should open initially");
        // Scrim / Ctrl+B style direct close (only `open = false`).
        wb.open = false;
        let _ = selector_frame(&mut wb, 0.35);
        assert!(
            !wb.tab_menu,
            "first closed draw frame must clear tab_menu before selector seeds from it"
        );
        // Reopen before the exit clock reaches rest.
        wb.toggle();
        assert!(wb.open);
        for step in 0..10 {
            let time = 0.40 + step as f64 * 0.05;
            let (_, visible) = selector_frame(&mut wb, time);
            assert!(!wb.tab_menu, "tab_menu must stay false after reopening mid-exit");
            if time >= 0.40 + f64::from(motion::ENTER_SECONDS) + 0.01 {
                assert!(!visible, "selector menu visually reappeared after reopening mid-exit");
            }
        }
    }

    /// Draw a Workbench body page through `draw_page_body_transition` + `sweep_foreground` and
    /// return `(incoming marker alpha on the page layer, all text strings painted incl. ghosts)`.
    fn page_transition_frame(
        ctx: &egui::Context,
        layer: egui::LayerId,
        key: &PageBodyKey,
        label: &str,
        time: f64,
    ) -> (u8, Vec<String>) {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(480.0, 520.0));
        let body = Rect::from_min_size(pos2(0.0, 40.0), vec2(480.0, 480.0));
        let marker = Rect::from_min_size(body.min + vec2(30.0, 30.0), vec2(20.0, 20.0));
        let mut live_alpha = 0_u8;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                ..Default::default()
            },
            |ui| {
                draw_page_body_transition(ui, layer, body, body, Palette::dark(), key, |ui| {
                    // Paint on the exact marker rect so `ui.multiply_opacity` scales its fill alpha.
                    ui.painter().rect_filled(marker, 0.0, Color32::WHITE);
                    ui.label(label);
                    PAGE_EXIT
                });
                motion::sweep_foreground(ui.ctx(), screen);
                ctx.graphics(|graphics| {
                    if let Some(list) = graphics.get(layer) {
                        for clipped in list.all_entries() {
                            if let egui::Shape::Rect(rect) = &clipped.shape
                                && rect.rect == marker
                            {
                                live_alpha = live_alpha.max(rect.fill.a());
                            }
                        }
                    }
                });
            },
        );
        output.textures_delta.clear();
        let texts = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        (live_alpha, texts)
    }

    #[cfg(windows)]
    #[test]
    fn ctrl_w_restores_the_permanent_page_on_the_close_frame() {
        let (mut app, root) = super::super::tests::test_app("browser-close");
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        barehand_ui::fonts::install(&ctx);
        app.splash = None;
        app.splash_considered = true;
        app.workbench.show(Tab::Files);
        app.open_in_workbench("https://first.invalid/".into());
        app.open_in_workbench("https://second.invalid/".into());
        let frame = |app: &mut App, time, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| app.ui(ui),
            )
            .drop_without_applying_deltas();
        };
        frame(&mut app, 0.0, vec![]);
        frame(&mut app, 0.3, vec![]);
        let second = app.preview_surface().unwrap().id;
        app.update_preview_state(
            &ctx,
            barehand_platform::webview::PreviewSnapshot {
                shortcut: Some((second, barehand_platform::webview::PreviewShortcut::CloseTab)),
                ..Default::default()
            },
        );
        frame(&mut app, 0.32, vec![]);
        assert_ne!(app.preview_surface().unwrap().id, second);
        let key = |pressed| egui::Event::Key {
            key: egui::Key::W,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        };
        frame(&mut app, 0.34, vec![key(true), key(false)]);
        assert!(app.preview_surface().is_none());
        assert_eq!(app.workbench.tab, Tab::Files);
        assert_eq!(page_body_opacity(&ctx, &PageBodyKey::Page(Tab::Files)), 1.0);
        app.shutdown();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn closing_a_painted_browser_reveals_the_replacement_without_an_empty_ghost() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, true);
        let layer = egui::LayerId::new(egui::Order::Background, Id::unique("wb-close"));
        let mut wb = Workbench::default();
        wb.activate(Tab::Files);
        wb.open_preview_url("https://first.invalid".into());
        wb.open_preview_url("https://second.invalid".into());
        let page = wb.begin_page(&ctx, "ctx");
        for t in [0.0, 0.3] {
            page_transition_frame(&ctx, layer, &page, "second", t);
        }
        wb.close_browser_tab(1);
        let page = wb.begin_page(&ctx, "ctx");
        let (alpha, text) = page_transition_frame(&ctx, layer, &page, "first", 0.31);
        assert_eq!(alpha, 255);
        assert!(!text.iter().any(|s| s == "second"));
        wb.close_browser_tab(0);
        let page = wb.begin_page(&ctx, "ctx");
        assert_eq!(page, PageBodyKey::Page(Tab::Files));
        let (alpha, text) = page_transition_frame(&ctx, layer, &page, "files", 0.32);
        assert_eq!(alpha, 255);
        assert!(!text.iter().any(|s| s == "first"));
    }

    #[test]
    fn browser_tab_switches_and_mid_entrance_interruptions_crossfade_and_keep_ghosts() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, true);
        let layer = egui::LayerId::new(egui::Order::Background, Id::unique("wb-browser-page-test"));
        let mut wb = Workbench::default();
        assert!(wb.preview.add_tab(None));
        assert!(wb.preview.add_tab(None));
        wb.activate(Tab::Preview);
        wb.preview.select(0);
        let key_a = workbench_page_body_key(&wb, "ctx");
        wb.preview.select(1);
        let key_b = workbench_page_body_key(&wb, "ctx");
        assert_ne!(
            key_a, key_b,
            "browser tab identity must include the selected browser tab"
        );

        for time in [0.0, 0.05, 0.10, 0.30] {
            let _ = page_transition_frame(&ctx, layer, &key_a, "page-A", time);
        }
        let (settled_a, _) = page_transition_frame(&ctx, layer, &key_a, "page-A", 0.35);
        assert_eq!(settled_a, 255);

        // A -> B: B eases in (partial alpha), A leaves as a retained ghost.
        let _ = page_transition_frame(&ctx, layer, &key_b, "page-B", 0.40);
        let (mid_b, texts_b) = page_transition_frame(&ctx, layer, &key_b, "page-B", 0.45);
        assert!(
            mid_b > 5 && mid_b < 250,
            "browser-tab switch did not ease: alpha={mid_b}"
        );
        assert!(
            texts_b.iter().any(|text| text == "page-A"),
            "outgoing page A has no exit ghost: {texts_b:?}"
        );

        // Mid-entrance interruption B -> C (a third value before B ever settled): B must not cut out.
        let key_c = PageBodyKey::Page(Tab::Files);
        let (mid_c, texts_c) = page_transition_frame(&ctx, layer, &key_c, "page-C", 0.50);
        assert!(mid_c < 250, "interrupted incoming C must also fade in");
        assert!(
            texts_c.iter().any(|text| text == "page-B"),
            "mid-entrance B vanished without a ghost: {texts_c:?}"
        );

        // Return to A while A's ghost is still playing: A resumes above zero rather than 0.
        let (return_a, _) = page_transition_frame(&ctx, layer, &key_a, "page-A", 0.53);
        assert!(return_a > 0, "returning to A reset its entrance to blank opacity");
        let (later_a, _) = page_transition_frame(&ctx, layer, &key_a, "page-A", 0.90);
        assert_eq!(later_a, 255);
    }

    #[test]
    fn chip_art_swaps_keep_continuity_on_reversal_and_third_icon() {
        let ctx = egui::Context::default();
        motion::set_enabled(&ctx, true);
        let run = |id: Id, time: f64, icon: &'static str| -> Vec<(ChipArt, f32)> {
            let mut layers = Vec::new();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    layers = chip_art_swap(ui.ctx(), id, icon, None).with_current(ChipArt { icon, favicon: None });
                },
            );
            output.textures_delta.clear();
            layers
        };
        let alpha_of = |layers: &[(ChipArt, f32)], icon: &str| -> f32 {
            layers
                .iter()
                .find(|(art, _)| art.icon == icon)
                .map_or(0.0, |(_, alpha)| *alpha)
        };
        let id = Id::unique("chip-art-reversal-test");
        let _ = run(id, 0.0, "file");
        let _ = run(id, 1.0, "globe");
        let ab = run(id, 1.05, "globe");
        let ba = run(id, 1.05, "file");
        assert!((alpha_of(&ba, "file") - alpha_of(&ab, "file")).abs() < 1e-5);
        assert!((alpha_of(&ba, "globe") - alpha_of(&ab, "globe")).abs() < 1e-5);
        let sum: f32 = ba.iter().map(|(_, alpha)| *alpha).sum();
        assert!((sum - 1.0).abs() < 1e-4);

        let id3 = Id::unique("chip-art-third-test");
        let _ = run(id3, 5.0, "file");
        let _ = run(id3, 6.0, "globe");
        let ab3 = run(id3, 6.05, "globe");
        let abc = run(id3, 6.05, "terminal");
        assert_eq!(abc.len(), 3);
        assert!((alpha_of(&abc, "file") - alpha_of(&ab3, "file")).abs() < 1e-5);
        assert!((alpha_of(&abc, "globe") - alpha_of(&ab3, "globe")).abs() < 1e-5);
        let sum3: f32 = abc.iter().map(|(_, alpha)| *alpha).sum();
        assert!((sum3 - 1.0).abs() < 1e-4);
    }

    fn terminal_error_frame(ctx: &egui::Context, state: &mut TerminalState, time: f64) -> (f32, bool, bool) {
        let mut height = 0.0_f32;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 400.0))),
                time: Some(time),
                ..Default::default()
            },
            |ui| {
                ui.set_width(420.0);
                let area = ui.available_rect_before_wrap();
                let (pane, _) = draw_terminal_error(ui, state, Palette::dark(), Language::English);
                height = pane.top() - area.top();
                if state.error.is_none() {
                    assert_eq!(
                        pane.height(),
                        area.height(),
                        "the terminal must not resize on every fold frame"
                    );
                }
            },
        );
        let painted_error = has_text(&output.shapes, "PowerShell launch failed");
        let painted_retry = has_text(&output.shapes, "Retry");
        output.textures_delta.clear();
        (height, painted_error, painted_retry)
    }

    #[test]
    fn shell_error_banner_folds_out_when_the_error_clears() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, true);
        let mut state = TerminalState {
            context: "shell-error-test".to_owned(),
            error: Some("PowerShell launch failed".to_owned()),
            failed: HashMap::from([("shell-error-test".to_owned(), "PowerShell launch failed".to_owned())]),
            ..Default::default()
        };
        for time in [0.0, 0.05, 0.10, 0.30] {
            let _ = terminal_error_frame(&ctx, &mut state, time);
        }
        let (open_h, painted_error, retry_open) = terminal_error_frame(&ctx, &mut state, 0.35);
        assert!(
            open_h > 20.0 && painted_error,
            "banner never opened: h={open_h}, text={painted_error}"
        );
        assert!(
            retry_open,
            "Retry button should be visible while failed error is present"
        );

        // Clearing the error must fold the banner to zero, not pin it open via stored text or snap it.
        state.error = None;
        let (close_1, still_painted, retry_on_close) = terminal_error_frame(&ctx, &mut state, 0.36);
        assert!(
            close_1 > 1.0 && close_1 <= open_h + 0.01,
            "first close frame height {close_1} vs open {open_h}"
        );
        assert!(
            still_painted,
            "retained error text should paint while the banner folds out"
        );
        assert!(!retry_on_close, "Retry button should go away with the cleared error");
        let (close_2, _, _) = terminal_error_frame(&ctx, &mut state, 0.40);
        assert!(
            close_2 < close_1,
            "banner height did not ease down: {close_1} -> {close_2}"
        );
        let (closed, end_painted, _) = terminal_error_frame(&ctx, &mut state, 0.80);
        assert!(
            closed < 0.5 && !end_painted,
            "banner stayed open after exit clock: h={closed}"
        );
        assert!(state.error_ink.is_none());
    }

    fn shell_face_frame(
        ctx: &egui::Context,
        layer: egui::LayerId,
        key: &PageBodyKey,
        live: bool,
        time: f64,
        icons: &mut barehand_ui::icons::IconCache,
    ) -> (u8, Vec<String>, Option<u8>) {
        // Reuse the page-body transition helper: live face paints a white marker block, empty
        // face uses production `empty_tab` (no marker rect at `marker`).
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(480.0, 520.0));
        let body = Rect::from_min_size(pos2(0.0, 40.0), vec2(480.0, 480.0));
        let marker = Rect::from_min_size(body.min + vec2(30.0, 30.0), vec2(20.0, 20.0));
        let mut live_alpha = 0_u8;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                ..Default::default()
            },
            |ui| {
                draw_page_body_transition(ui, layer, body, body, Palette::dark(), key, |ui| {
                    if live {
                        ui.painter().rect_filled(marker, 0.0, Color32::WHITE);
                        ui.label("live-terminal-surface");
                    } else {
                        empty_tab(
                            ui,
                            icons,
                            Palette::dark(),
                            "terminal",
                            "Shell",
                            "No usable PowerShell interpreter is found.",
                        );
                    }
                    PAGE_EXIT
                });
                motion::sweep_foreground(ui.ctx(), screen);
                ctx.graphics(|graphics| {
                    if let Some(list) = graphics.get(layer) {
                        for clipped in list.all_entries() {
                            if let egui::Shape::Rect(rect) = &clipped.shape
                                && rect.rect == marker
                            {
                                live_alpha = live_alpha.max(rect.fill.a());
                            }
                        }
                    }
                });
            },
        );
        output.textures_delta.clear();
        let texts = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        let empty_alpha = text_alpha_in(&output.shapes, "No usable PowerShell interpreter is found.");
        (live_alpha, texts, empty_alpha)
    }

    #[test]
    fn shell_empty_and_terminal_ease_between_each_other_and_across_contexts() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, true);
        let layer = egui::LayerId::new(egui::Order::Background, Id::unique("wb-shell-face-test"));
        let mut icons = barehand_ui::icons::IconCache::new();

        // Content keys separate faces AND terminal contexts.
        let mut wb = Workbench::default();
        wb.activate(Tab::Shell);
        let key_ctx_a = workbench_page_body_key(&wb, "ctx-a");
        let key_ctx_b = workbench_page_body_key(&wb, "ctx-b");
        assert_ne!(key_ctx_a, key_ctx_b, "Shell page key must include the terminal context");
        let empty_a = PageBodyKey::Shell {
            context: "ctx-a",
            live: false,
        };
        let live_a = PageBodyKey::Shell {
            context: "ctx-a",
            live: true,
        };
        let live_b = PageBodyKey::Shell {
            context: "ctx-b",
            live: true,
        };
        assert_ne!(empty_a, live_a);

        // Empty settles, then switches to live terminal: terminal eases in, empty stays as ghost.
        for time in [0.0, 0.05, 0.10, 0.30] {
            let _ = shell_face_frame(&ctx, layer, &empty_a, false, time, &mut icons);
        }
        let _ = shell_face_frame(&ctx, layer, &live_a, true, 0.40, &mut icons);
        let (mid_live, texts_live, _) = shell_face_frame(&ctx, layer, &live_a, true, 0.45, &mut icons);
        assert!(
            mid_live > 5 && mid_live < 250,
            "live terminal arrival snapped: alpha={mid_live}"
        );
        assert!(
            texts_live
                .iter()
                .any(|text| text.contains("No usable PowerShell interpreter")),
            "outgoing empty state was not retained while terminal arrived: {texts_live:?}"
        );
        let (settled_live, _, _) = shell_face_frame(&ctx, layer, &live_a, true, 0.70, &mut icons);
        assert_eq!(settled_live, 255);

        // Live -> empty: live terminal leaves as ghost and empty text eases in (partial alpha).
        let (_, _, first_empty_alpha) = shell_face_frame(&ctx, layer, &empty_a, false, 0.80, &mut icons);
        assert!(
            first_empty_alpha.is_none_or(|alpha| alpha < 255),
            "incoming empty state popped in at full opacity on switch frame: {first_empty_alpha:?}"
        );
        let (mid_back, texts_back, _) = shell_face_frame(&ctx, layer, &empty_a, false, 0.85, &mut icons);
        assert_eq!(mid_back, 0, "live marker should already be off the live layer");
        assert!(
            texts_back.iter().any(|text| text == "live-terminal-surface"),
            "outgoing live terminal was not retained on live->empty: {texts_back:?}"
        );
        assert!(
            texts_back
                .iter()
                .any(|text| text.contains("No usable PowerShell interpreter")),
            "incoming empty text missing mid-fade: {texts_back:?}"
        );

        // Context switch live A -> live B also transitions on a distinct key.
        let live_b_key = live_b;
        let _ = shell_face_frame(&ctx, layer, &live_a, true, 1.00, &mut icons);
        let _ = shell_face_frame(&ctx, layer, &live_b_key, true, 1.05, &mut icons);
        let (mid_ctx, _, _) = shell_face_frame(&ctx, layer, &live_b_key, true, 1.10, &mut icons);
        assert!(
            mid_ctx > 5 && mid_ctx < 250,
            "context switch of Shell must ease, got alpha {mid_ctx}"
        );
    }
}
