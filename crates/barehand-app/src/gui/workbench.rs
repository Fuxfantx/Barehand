//! The right-hand workbench drawer.
//!
//! Changes reviews per-turn checkpoints and undoes them; Context inspects and trims the transcript.
//! The Files tab shows the conversation's working folder and session data in a lazy file tree
//! with a filter; files open through the shell. The Git tab shows status, diffs, staging, commit,
//! history and branches. The Shell tab is the shell tool's console: one persistent PowerShell
//! ConPTY per conversation that the model's shell tool runs commands in (the person can type in
//! it). Every hidden shell is still pumped so switching conversations keeps the same terminal.
//! Preview embeds WebView2 for local development sites and temporary HTTP(S) browsing.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;

use barehand_core::config::Language;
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

/// Files rows, section headings and the kebab hit target all use this height.
const TREE_ROW_HEIGHT: f32 = 30.0;
/// Gap between tree rows and section headings.
const TREE_ROW_GAP: f32 = 3.0;
const TREE_PITCH: f32 = TREE_ROW_HEIGHT + TREE_ROW_GAP;
const TREE_ARROW_X: f32 = 7.0;
const TREE_ICON_X: f32 = TREE_ARROW_X + 17.0;
const TREE_LEADING: f32 = TREE_ICON_X + 13.0;
const TREE_MIN_NAME: f32 = 48.0;
const TREE_META_GAP: f32 = 8.0;
const TREE_META_MAX: f32 = 64.0;
const KEBAB_WIDTH: f32 = 22.0;
const KEBAB_INSET: f32 = 4.0;
const KEBAB_SLOT: f32 = KEBAB_WIDTH + KEBAB_INSET + TREE_META_GAP;

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug)]
enum Tab {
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
    /// The last permanent page, so closing the browser tab that owns the drawer returns there.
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
    context: crate::gui::context_view::ContextState,
    trim: Option<IdleTrim>,
    /// The process's one background reader; `None` when its thread could not start.
    queue: Option<background::Queue>,
    /// Bind an Undo shortcut to the current conversation before resolving its latest turn.
    undo_on_open: bool,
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
    /// The drawer's background pieces: the terminal's output waker (the host's coalesced wake)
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
        language: Language,
    ) {
        self.git.ensure_context(cwd);
        self.changes.set_context(session, cwd);
        self.context.set_context(session);
        if std::mem::take(&mut self.undo_on_open) && self.tab == Tab::Changes {
            self.changes.request_undo_latest();
        }
        // Landed reads first: every view draws what its worker stored since the last frame.
        self.changes.collect();
        self.git.collect();
        self.context.collect();
        let visible = self.open && self.tab == Tab::Context;
        self.context.update(ctx, visible, language);
        let visible = self.open && self.tab == Tab::Changes;
        self.changes.update(ctx, self.queue.as_mut().filter(|_| visible));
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
            if std::mem::take(&mut self.files.requested) {
                self.files.request(queue);
            }
        }
    }

    pub(super) fn update_preview_state(
        &mut self,
        ctx: &egui::Context,
        state: barehand_platform::webview::PreviewSnapshot,
        language: Language,
    ) {
        if self.preview.update(ctx, state, language) {
            self.open = true;
            self.activate(Tab::Preview);
        }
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

    /// Open the drawer on the conversation's context viewer.
    pub(super) fn show_context(&mut self) {
        self.open = true;
        self.activate(Tab::Context);
    }

    /// Open the drawer on the conversation's recorded changes.
    pub(super) fn show_changes(&mut self) {
        self.open = true;
        self.activate(Tab::Changes);
    }

    /// Open the drawer on the conversation's files.
    pub(super) fn show_files(&mut self) {
        self.open = true;
        self.activate(Tab::Files);
    }

    /// Open the drawer on Git status and history.
    pub(super) fn show_git(&mut self) {
        self.open = true;
        self.activate(Tab::Git);
    }

    /// The background reader, for a view outside the drawer that needs one job of its own.
    pub(super) fn queue_mut(&mut self) -> Option<&mut background::Queue> {
        self.queue.as_mut()
    }

    /// Open the drawer on the conversation's terminal.
    pub(super) fn show_terminal(&mut self) {
        self.open = true;
        self.activate(Tab::Shell);
    }

    /// Open the drawer on the latest change and start its undo confirmation.
    pub(super) fn show_changes_undo(&mut self) {
        self.open = true;
        self.activate(Tab::Changes);
        self.undo_on_open = true;
    }

    /// Open a local file with the shell's registered application, like Explorer. The workbench
    /// drawer opens on Files so the action has a visible home; the file is dispatched on the next
    /// frame, after the drawer's borrows have ended.
    pub(super) fn open_file(&mut self, path: PathBuf) {
        self.open = true;
        self.activate(Tab::Files);
        self.pending_open = Some(path);
    }

    /// Open a link's destination in a Workbench browser tab. False means the bounded tab set is
    /// full; the caller owns the user-facing explanation.
    pub(super) fn open_preview_url(&mut self, url: String) -> bool {
        self.open = true;
        if !self.preview.add_tab(Some(url)) {
            return false;
        }
        self.activate(Tab::Preview);
        true
    }

    /// Show a local link's file in the Files tree. The tree is lazy, so the reveal waits for the
    /// listing, expands the ancestors, clears a filter that hides the file and scrolls to it; the
    /// file is never opened in an external application.
    pub(super) fn show_file(&mut self, path: PathBuf) {
        self.open = true;
        self.activate(Tab::Files);
        self.pending_reveal = Some(path);
    }

    /// Take a local link's pending reveal for this frame's Files tab.
    fn take_pending_reveal(&mut self) -> Option<PathBuf> {
        self.pending_reveal.take()
    }

    /// Take a file link's queued open as the shell action the next draw frame applies.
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
        self.files.refresh = true;
        self.files.requested = true;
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

    /// Close the drawer as one logical action: `open` flips and every transient drawer-owned
    /// surface closes immediately, before the exit slide rather than when it finishes.
    pub(super) fn close(&mut self) {
        self.open = false;
        self.clear_transient_surfaces();
    }

    /// Toggle the drawer, rereading Git and Changes when it opens because both may have changed
    /// while it was hidden.
    pub(super) fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open = true;
            self.activate(self.tab);
        }
        // Payloads are released by the host once the exit slide finishes, not on the click frame,
        // so the drawer keeps its real content while sliding away.
    }

    /// Drop the heavy payloads a hidden drawer does not paint. File paths, selections and scroll
    /// identity stay; a diff is read again when the drawer reopens.
    /// Safe to call after every close path, including the narrow drawer's scrim dismissal.
    pub(super) fn release_closed_payloads(&mut self) {
        self.clear_transient_surfaces();
        self.changes.release_payloads();
        self.git.release_payloads();
    }

    /// Menus the drawer owns are transient surfaces: a hidden drawer must not reopen with one
    /// still showing, and the selector would otherwise come back after a keyboard dismissal.
    fn clear_transient_surfaces(&mut self) {
        self.tab_menu = false;
        self.files.close_menus();
        self.files.cancel_listing();
    }

    /// Keep drawer-owned transient surfaces closed whenever the drawer is logically closed.
    /// Called at the top of `draw` before the selector reads `tab_menu`, so even a caller that
    /// only assigned `open = false` cannot reopen a selector mid-exit or on reopen.
    fn sync_open_state(&mut self) {
        if !self.open {
            self.clear_transient_surfaces();
        }
    }

    fn restore_after_last_browser_tab(&mut self) {
        if self.tab == Tab::Preview && !self.preview.has_tabs() {
            let fallback = self.last_page;
            self.activate(fallback);
        }
    }

    fn close_browser_tab(&mut self, index: usize) {
        self.preview.close_tab(index);
        let closes_view = !self.preview.has_tabs() && self.tab == Tab::Preview;
        self.restore_after_last_browser_tab();
        if closes_view {
            self.tab_menu = false;
        }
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

    /// Keep every terminal child drained while the drawer is closed. The UI clears terminal focus
    /// because nothing in the drawer can own the keyboard then.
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
            self.error = Some("PowerShell 7 or Windows PowerShell 5.1 was not found.".into());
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

struct TreeRoot {
    label: &'static str,
    path: PathBuf,
}

#[derive(Clone)]
struct Entry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size: u64,
    modified: Option<u64>,
}

struct Row {
    root: usize,
    path: PathBuf,
    name: String,
    depth: usize,
    is_dir: bool,
    expanded: bool,
    size: u64,
    modified: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
struct FilterHit {
    root: usize,
    path: PathBuf,
    label: String,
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

struct FilesState {
    context: Option<Id>,
    roots: Vec<TreeRoot>,
    children: HashMap<PathBuf, Vec<Entry>>,
    expanded: HashSet<PathBuf>,
    folds: Vec<TreeFold>,
    refresh: bool,
    filter: String,
    hits: Vec<FilterHit>,

    selected: Option<PathBuf>,
    /// A reveal asked for by a local link: the selected row is scrolled into view once it exists
    /// in `files.rows()`, regardless of whether it is inside the current virtualized slice.
    reveal_scroll: bool,
    recent: bool,
    row_menu: Option<PathBuf>,
    workspace_menu: bool,
    workspace_scripts: Option<ProjectScripts>,
    script_slot: background::Slot<ProjectScripts>,
    tree_rows: Option<Arc<[Row]>>,
    rows_recent: bool,
    /// A listed folder held more entries than the tab shows.
    truncated: bool,
    /// Set when the watched folders must be read on the next frame.
    requested: bool,

    /// Where a queued listing is stored; empty while nothing is running.
    slot: background::Slot<Listing>,
}

#[derive(Debug)]
enum FileAction {
    OpenEditor(PathBuf),
    Reveal(PathBuf),
    OpenBrowser(String),
    OpenDefault(PathBuf),
    OpenInWorkbench(PathBuf),
    SaveCopy(PathBuf),
    ShowTab(Tab),
    RunScript(String),
}

impl Default for FilesState {
    fn default() -> Self {
        Self {
            context: None,
            roots: Vec::new(),
            children: HashMap::new(),
            expanded: HashSet::new(),
            folds: Vec::new(),
            refresh: true,
            filter: String::new(),
            hits: Vec::new(),
            selected: None,
            reveal_scroll: false,
            recent: false,
            row_menu: None,
            workspace_menu: false,
            workspace_scripts: None,
            script_slot: background::Slot::empty(),
            tree_rows: None,
            rows_recent: false,
            truncated: false,
            requested: true,
            slot: background::Slot::empty(),
        }
    }
}

impl FilesState {
    /// Point the tab at this conversation's folders. Only a real change resets the tab.
    fn set_context(&mut self, cwd: Option<&Path>, session: Option<&Path>) {
        let key = Id::unique((cwd, session));
        if self.context == Some(key) {
            return;
        }
        self.reset();
        self.context = Some(key);
        for (label, path) in [("Working folder", cwd), ("Session data", session)] {
            if let Some(path) = path {
                self.roots.push(TreeRoot {
                    label,
                    path: path.to_path_buf(),
                });
            }
        }
    }

    /// Forget every folder listing and selection; the next frame rereads the roots on the worker.
    fn reset(&mut self) {
        self.cancel_listing();
        self.invalidate_scripts();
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

    fn request(&mut self, queue: &mut background::Queue) {
        self.cancel_listing();
        self.requested = false;
        if self.roots.is_empty() {
            return;
        }
        let query = self.filter.trim().to_lowercase();
        let searching = !query.is_empty();
        let replace = self.refresh || searching;
        let folders: Vec<_> = self
            .roots
            .iter()
            .map(|root| &root.path)
            .chain(&self.expanded)
            .filter(|path| replace || !self.children.contains_key(*path))
            .cloned()
            .collect();
        if folders.is_empty() {
            return;
        }
        let root_count = self.roots.len();
        self.slot.request(queue, move |cancelled| {
            let mut truncated = false;
            let mut listed = Vec::with_capacity(folders.len());
            for folder in folders {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let (entries, more) = list_folder(&folder, true, cancelled);
                truncated |= more;
                listed.push((folder, entries));
            }
            let hits = (searching && !cancelled.load(Ordering::Relaxed)).then(|| {
                let expanded: HashMap<_, _> = listed[root_count..]
                    .iter()
                    .map(|(path, entries)| (path.as_path(), entries.as_slice()))
                    .collect();
                walk(&listed[..root_count], &query, &expanded, cancelled)
            });
            Listing {
                replace,
                listed,
                query: searching.then_some(query),
                hits,
                truncated,
            }
        });
    }

    /// Publish the listing the worker stored, if one arrived. Called once per frame first.
    fn collect(&mut self) {
        if let Some(scripts) = self.script_slot.take() {
            self.workspace_scripts = Some(scripts);
        }
        let Some(listing) = self.slot.take() else {
            return;
        };
        self.tree_rows = None;
        if listing.replace {
            self.refresh = false;
            self.children.clear();
            self.truncated = false;
        }
        self.truncated |= listing.truncated;
        for (folder, entries) in listing.listed {
            self.children.insert(folder, entries);
        }
        // Hits belong to the query they were walked for. A listing that lands after the filter
        // changed is not shown under the new query: its matches are dropped and read again.
        match (listing.hits, listing.query) {
            (Some(hits), Some(query)) if query == self.filter.trim().to_lowercase() => self.hits = hits,
            (Some(_), _) => {
                self.hits.clear();
                self.requested = true;
            }
            (None, _) => {}
        }
    }

    fn rows(&mut self) -> Arc<[Row]> {
        if self.rows_recent != self.recent {
            self.rows_recent = self.recent;
            self.tree_rows = None;
        }
        if let Some(rows) = &self.tree_rows {
            return Arc::clone(rows);
        }
        for fold in &mut self.folds {
            fold.lines = 0..0;
        }
        let rows = Arc::from(self.build_rows());
        self.tree_rows = Some(Arc::clone(&rows));
        rows
    }

    fn build_rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        if !self.filter.trim().is_empty() {
            for hit in &self.hits {
                rows.push(Row {
                    root: hit.root,
                    path: hit.path.clone(),
                    name: hit.label.clone(),
                    depth: 0,
                    // Search produces file hits only; do not stat every hit on repaint.
                    is_dir: false,
                    expanded: false,
                    size: 0,
                    modified: None,
                });
            }
            return rows;
        }
        for (root, folder) in self.roots.iter().enumerate() {
            self.push_children(&folder.path, 0, root, &mut rows);
        }
        rows
    }

    fn push_children(&self, path: &Path, depth: usize, root: usize, rows: &mut Vec<Row>) {
        let Some(children) = self.children.get(path) else {
            return;
        };
        // Listings are already in name order. Recent mode stably sorts references only,
        // keeping the original alphabetical tie-break without copying the strings.
        if self.recent {
            let mut order: Vec<_> = children.iter().collect();
            order.sort_by_key(|entry| (!entry.is_dir, std::cmp::Reverse(entry.modified)));
            for child in order {
                self.push_row(child, depth, root, rows);
            }
        } else {
            for child in children {
                self.push_row(child, depth, root, rows);
            }
        }
    }

    fn push_row(&self, entry: &Entry, depth: usize, root: usize, rows: &mut Vec<Row>) {
        let expanded =
            entry.is_dir && (self.expanded.contains(&entry.path) || self.folds.iter().any(|f| f.path == entry.path));
        rows.push(Row {
            root,
            path: entry.path.clone(),
            name: entry.name.clone(),
            depth,
            is_dir: entry.is_dir,
            expanded,
            size: entry.size,
            modified: entry.modified,
        });
        if expanded {
            self.push_children(&entry.path, depth + 1, root, rows);
        }
    }

    fn close_menus(&mut self) {
        self.workspace_menu = false;
        self.row_menu = None;
        self.invalidate_scripts();
    }

    fn invalidate_scripts(&mut self) {
        self.workspace_scripts = None;
        self.script_slot = background::Slot::empty();
    }

    fn request_scripts(&mut self, queue: &mut background::Queue) {
        if self.workspace_scripts.is_some() || self.script_slot.pending() {
            return;
        }
        let Some(root) = self.roots.iter().find(|root| root.label == "Working folder") else {
            return;
        };
        let path = root.path.clone();
        self.script_slot.request(queue, move |_| ProjectScripts::read(&path));
    }

    fn toggle_folder(&mut self, path: PathBuf) {
        let open = !self.expanded.remove(&path);
        if open {
            self.requested |= !self.children.contains_key(&path);
            self.expanded.insert(path.clone());
            if !self.folds.iter().any(|fold| fold.path == path) {
                self.tree_rows = None;
            }
        }
        if let Some(fold) = self.folds.iter_mut().find(|fold| fold.path == path) {
            fold.open = open;
        } else {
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
            if !self.children.contains_key(&fold.path) {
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
            self.tree_rows = None;
        }
    }

    fn refresh_filter(&mut self) {
        self.folds.clear();
        self.tree_rows = None;
        self.row_menu = None;
        self.cancel_listing();
        self.hits.clear();
        self.requested = !self.filter.trim().is_empty()
            || self.refresh
            || self.expanded.iter().any(|p| !self.children.contains_key(p));
    }

    /// Select a path a local link asked to see: expand the folders between its root and the row,
    /// drop a filter that would hide it, and scroll it into view when the listing arrives.
    fn reveal(&mut self, path: &Path) {
        let root = self
            .roots
            .iter()
            .filter(|root| path.starts_with(&root.path))
            .max_by_key(|root| root.path.as_os_str().len())
            .map(|root| root.path.clone());
        let Some(root) = root else {
            // A path outside every Files root cannot be shown in this tree: drop the
            // selection rather than leaving a highlight (or a scroll flag) behind for it.
            self.selected = None;
            self.reveal_scroll = false;
            return;
        };
        self.selected = Some(path.to_path_buf());
        self.folds.clear();
        self.refresh = true;
        self.reveal_scroll = true;
        let mut parent = path.parent();
        while let Some(dir) = parent {
            if dir == root || !dir.starts_with(&root) {
                break;
            }
            self.expanded.insert(dir.to_path_buf());
            parent = dir.parent();
        }
        if !self.filter.trim().is_empty() {
            self.filter.clear();
            self.refresh_filter();
        }
        self.tree_rows = None;
        self.requested = true;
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

fn sort_entries(mut entries: Vec<Entry>, recent: bool) -> Vec<Entry> {
    // Stable sorting after the exact-name pass preserves the original case-sensitive tie.
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    entries.sort_by_cached_key(|entry| {
        (
            !entry.is_dir,
            std::cmp::Reverse(if recent { entry.modified } else { None }),
            entry.name.to_lowercase(),
        )
    });
    entries
}

fn relative_age(modified: Option<u64>) -> String {
    let Some(modified) = modified else {
        return String::new();
    };
    let now = barehand_core::time::now_secs();
    let age = now.saturating_sub(modified);
    if age < 60 {
        "now".to_owned()
    } else if age < 60 * 60 {
        format!("{}m", age / 60)
    } else if age < 24 * 60 * 60 {
        format!("{}h", age / 60 / 60)
    } else {
        format!("{}d", age / 86_400)
    }
}

fn human_size(size: u64) -> String {
    if size < 1024 {
        format!("{size} B")
    } else if size < 1024 * 1024 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else {
        format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
    }
}

/// Directory entries for the filter walk: no per-file metadata stat and no sort, since search
/// only needs names, paths and the directory flag.
fn list_folder(path: &Path, details: bool, cancelled: &AtomicBool) -> (Vec<Entry>, bool) {
    let mut out = Vec::new();
    let Ok(read) = std::fs::read_dir(path) else {
        return (out, false);
    };
    let mut truncated = false;
    for entry in read.flatten() {
        if cancelled.load(Ordering::Relaxed) {
            return (Vec::new(), false);
        }
        if out.len() >= MAX_TREE_ENTRIES {
            truncated = true;
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let metadata = if details { entry.metadata().ok() } else { None };
        let size = if file_type.is_file() {
            metadata.as_ref().map(|meta| meta.len()).unwrap_or(0)
        } else {
            0
        };
        let modified = metadata
            .as_ref()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|age| age.as_secs());
        out.push(Entry {
            name,
            path,
            is_dir: file_type.is_dir(),
            size,
            modified,
        });
    }
    (sort_entries(out, false), truncated)
}

/// What the worker returns for the Files tab: freshly listed folders, and the filter's matches
/// when a filter is active.
struct Listing {
    replace: bool,
    listed: Vec<(PathBuf, Vec<Entry>)>,
    /// The query `hits` was walked for, so a listing that lands late is matched to the filter.
    query: Option<String>,
    hits: Option<Vec<FilterHit>>,
    /// At least one listed folder hit the entry cap, so per-file sizes are hidden.
    truncated: bool,
}

/// The filter walk: every file under the listed roots whose relative path contains `query`,
/// bounded by [`MAX_FILTER_VISITS`] entries and [`MAX_FILTER_MATCHES`] hits. Roots are searched
/// last to first so session-data matches come before working-folder matches.
fn walk(
    listed: &[(PathBuf, Vec<Entry>)],
    query: &str,
    expanded: &HashMap<&Path, &[Entry]>,
    cancelled: &AtomicBool,
) -> Vec<FilterHit> {
    let mut hits = Vec::new();
    let mut visits = 0usize;
    for (index, (root, _)) in listed.iter().enumerate().rev() {
        let mut pending = vec![root.clone()];
        while let Some(folder) = pending.pop() {
            if cancelled.load(Ordering::Relaxed) || visits >= MAX_FILTER_VISITS || hits.len() >= MAX_FILTER_MATCHES {
                return hits;
            }
            let loaded;
            let entries = if &folder == root {
                listed[index].1.as_slice()
            } else if let Some(entries) = expanded.get(folder.as_path()) {
                *entries
            } else {
                loaded = list_folder(&folder, false, cancelled).0;
                &loaded
            };
            for entry in entries {
                if cancelled.load(Ordering::Relaxed) || visits >= MAX_FILTER_VISITS || hits.len() >= MAX_FILTER_MATCHES
                {
                    return hits;
                }
                if entry.is_dir && entry.name == ".git" {
                    continue;
                }
                visits += 1;
                if entry.is_dir {
                    pending.push(entry.path.clone());
                    continue;
                }
                let relative = entry.path.strip_prefix(root).unwrap_or(&entry.path).to_string_lossy();
                if relative.to_lowercase().contains(query) {
                    hits.push(FilterHit {
                        root: index,
                        path: entry.path.clone(),
                        label: relative.into_owned(),
                    });
                }
            }
        }
    }
    hits
}

/// Which shell and folder a terminal pane is attached to.
struct TerminalTarget<'a> {
    context: &'a str,
    engine: Option<&'a ShellInstance>,
    cwd: Option<&'a Path>,
}

fn draw_terminal(
    ui: &mut Ui,
    state: &mut TerminalState,
    target: TerminalTarget,
    dark: bool,
    palette: Palette,
    icons: &mut barehand_ui::icons::IconCache,
    language: Language,
) {
    let TerminalTarget { context, engine, cwd } = target;
    let cwd = cwd.unwrap_or_else(|| Path::new("."));
    if draw_terminal_shell(ui, state, dark, palette, icons, language) {
        // The person asked to retry a launch that failed: forget it and start the shell again.
        state.failed.remove(context);
        state.activate(context, engine, cwd);
    }
}

fn draw_terminal_shell(
    ui: &mut Ui,
    state: &mut TerminalState,
    dark: bool,
    palette: Palette,
    icons: &mut barehand_ui::icons::IconCache,
    language: Language,
) -> bool {
    let mut retry = false;
    draw_terminal_error(ui, state, palette, language, &mut retry);
    let Some(session) = state.active_shell_mut() else {
        let launching = state.pending.contains_key(&state.context);
        empty_tab(
            ui,
            icons,
            palette,
            "terminal",
            t(language, "Shell", "Shell"),
            if launching {
                t(language, "Starting PowerShell…", "正在启动 PowerShell…")
            } else {
                t(
                    language,
                    "No usable PowerShell interpreter is found.",
                    "未找到可用的 PowerShell 解释器。",
                )
            },
        );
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

/// The Shell tab's error line and its Retry slot, folded in and out on the slide clock so the
/// terminal below travels instead of jumping. The fold target comes from the live error only;
/// the retained text is painted only while an existing banner folds out. Never clamp the eased
/// scalar against `target` — that snaps the closing half of the fold.
fn draw_terminal_error(ui: &mut Ui, state: &TerminalState, palette: Palette, language: Language, retry: &mut bool) {
    let ctx = ui.ctx().clone();
    let key = Id::unique(("workbench-terminal-error", &state.context));
    let font = FontId::new(12.0, fonts::regular());
    let label = t(language, "Retry", "重试");
    let height_key = key.with("height");
    // Remember the last error content so a dismissed error keeps its text while it folds away.
    let stored: Option<(String, bool)> = ctx.data(|data| {
        data.get_temp::<String>(key.with("text")).map(|text| {
            let failed = data.get_temp::<bool>(key.with("failed")).unwrap_or(false);
            (text, failed)
        })
    });
    let current = state
        .error
        .clone()
        .map(|text| (text, state.failed.contains_key(&state.context)));
    let shown = current.clone().or(stored);
    let width = (ui.available_width() - 36.0).max(0.0);
    let button_w = truncated_line(&ctx, label, font.clone(), Color32::WHITE, 400.0)
        .size()
        .x
        + 20.0;
    let (target, text_height) = match &current {
        Some((error, failed)) => {
            let galley = layout_text(&ctx, error, font.clone(), palette.red, width, Some(18.0));
            let text = galley.size().y;
            (text + if *failed { 26.0 } else { 0.0 } + 2.0, text)
        }
        None => (0.0, 0.0),
    };
    if let Some((error, failed)) = &current {
        ctx.data_mut(|data| {
            data.insert_temp(key.with("text"), error.clone());
            data.insert_temp(key.with("failed"), *failed);
        });
    }
    let visible = motion::scalar_with(&ctx, height_key, target, motion::SLIDE_SECONDS);
    if visible <= 0.01 {
        return;
    }
    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), visible), Sense::hover());
    let clip = Rect::from_min_max(row.min, Pos2::new(row.right(), row.top() + visible));
    let painter = ui.painter().with_clip_rect(clip);
    let Some((error, failed)) = &shown else {
        return;
    };
    // The same 12 px / 18 px error line the other drawer pages paint, at the shared 18 px
    // inset; a plain `ui.label` would inherit the 13 px body text and the 34 px row.
    let galley = layout_text(&ctx, error, font.clone(), palette.red, width, Some(18.0));
    paint_galley(&painter, Pos2::new(row.left() + 18.0, row.top()), galley);
    if *failed && current.is_some() {
        let rect = Rect::from_min_size(
            Pos2::new(row.left() + 18.0, row.top() + text_height),
            Vec2::new(button_w, 26.0),
        );
        let hit = rect.intersect(clip);
        if hit.is_positive() {
            let response = ui
                .interact(hit, Id::unique("workbench-terminal-retry"), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            ui.scope_builder(egui::UiBuilder::new().max_rect(clip), |ui| {
                ui.set_clip_rect(clip);
                widgets::paint_button_label(ui, rect, &response, label, font.clone(), ButtonKind::Secondary, palette);
            });
            *retry = response.clicked();
        }
    }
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

/// Draw the drawer, update its state, and apply file actions that need the app's notification
/// path after the drawer's borrows have ended.
///
/// `ui` is the page's own `Ui`; every scope here is built on `layer` instead, one per surface
/// (tab strip, body). A scope registers its own rectangle as a hover target and `layer` sorts
/// above the page's layer, so egui stops looking for widgets below it wherever it covers the
/// pointer. One scope spanning the whole drawer would therefore swallow the window controls in
/// the top-right corner, which belong to the title bar: the strip ends before that corner and
/// the body starts below the header, so neither surface covers it.
pub(super) fn draw(app: &mut App, ui: &mut Ui, rect: Rect, tabs_right: f32, layer: egui::LayerId, slide_x: f32) {
    app.workbench.sync_open_state();
    app.preview_context();
    let language = app.cfg.language;
    let context_menu_open = app.context_menu.is_some();
    let preview_interactive = !app.preview_blocked();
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
    // A file link or the activity view's transcript opens through the shell on this frame; the
    // request is taken before the drawer's fields are borrowed. The page can add its own action
    // in the same frame (a click on a menu row), so both are queued instead of one replacing the
    // other and the queued open going missing.
    let pending = app.workbench.take_pending_open_action();
    let mut page_action = None;
    let ctx = ui.ctx().clone();
    app.workbench.files.set_context(cwd, session);
    // A local link's reveal waits for the context to bind: binding replaces the Files state, so
    // the selection has to be applied after it, not when the link was clicked.
    if let Some(path) = app.workbench.take_pending_reveal() {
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
    // The views' own reads, and the worker's answers to the last frame's reads.
    workbench.begin_frame(ui.ctx(), session, cwd, language);
    // Preview exists only while a browser tab is selected.
    workbench.restore_after_last_browser_tab();
    // Every background shell must keep draining or a child blocked on a terminal query freezes.
    if workbench.tab == Tab::Shell {
        workbench.terminal.pump_hidden(context);
    } else {
        workbench.terminal.focused = false;
        workbench.terminal.pump_all();
    }
    // The drawer is drawn after the title bar. An `Area` here would create an invisible
    // click/hover surface over the title bar; plain scopes only register the widgets that are
    // actually drawn.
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
    let page_key = workbench_page_body_key(workbench, context);
    draw_page_body_transition(ui, layer, body, rect, palette, &page_key, |ui| {
        if workbench.tab == Tab::Shell {
            draw_terminal(
                ui,
                &mut workbench.terminal,
                TerminalTarget { context, engine, cwd },
                dark,
                palette,
                icons,
                language,
            );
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
            *preview_surface = output.surface.filter(|_| !context_menu_open).map(|mut surface| {
                // Only the drawer travels on this layer. The dropdown already reports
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
            page_action = draw_tree(ui, &mut workbench.files, icons, palette, language);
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
            FileAction::OpenInWorkbench(path) => match barehand_platform::system::path_url(&path) {
                Ok(url) => app.open_in_workbench(url),
                Err(error) => app.notify(error, 4.0, Some(super::ToastMark::Failure)),
            },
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
            FileAction::ShowTab(tab) => {
                app.workbench.activate(tab);
            }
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
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_owned();
    let (filter, pattern) = if extension.is_empty() {
        ("All files".to_owned(), "*.*".to_owned())
    } else {
        ("File".to_owned(), format!("*.{extension}"))
    };
    let Some(destination) = barehand_platform::dialog::save_file("Save a copy", &name, &filter, &pattern, &extension)?
    else {
        return Ok(None);
    };
    Ok(Some(destination))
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

fn select_tab(workbench: &mut Workbench, tab: Tab) {
    workbench.activate(tab);
}

/// Content identity of one Workbench body. Browser-tab → browser-tab selection, Shell face or
/// context switches and permanent-page switches all change this key.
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

/// Retargetable incoming opacity on `motion::ENTER_SECONDS` through `motion::ease`. Unlike an
/// `Entrance` cache entry, this state does not reset when a page returns after an absent frame:
/// if its exit ghost is still playing it resumes from the ghost's current alpha, and an
/// interrupted fade continues from its last painted alpha.
fn page_body_opacity(ctx: &egui::Context, key: &PageBodyKey) -> f32 {
    let now = ctx.input(|input| input.time);
    let frame = ctx.cumulative_frame_nr();
    let entry_key = Id::unique(("workbench-page-alpha", key));
    if !motion::enabled(ctx) {
        ctx.data_mut(|data| {
            data.insert_temp(
                entry_key,
                PageBodyOpacity {
                    from: 1.0,
                    started: now,
                    last_alpha: 1.0,
                    last_time: now,
                    frame_dt: 0.0,
                    last_frame: frame,
                },
            );
        });
        return 1.0;
    }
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
    let art_swap = chip_art_swap(&ctx, response.id.with("chip-art"), current_icon, &current_favicon);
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
    let mut paint_chip_art = |icon: &str, favicon: &Option<egui::TextureHandle>, alpha: f32| {
        if alpha <= 0.01 {
            return;
        }
        if let Some(texture) = favicon {
            paint_favicon_alpha(&painter, icon_rect, texture, alpha);
        } else {
            icons.paint_optical(&ctx, &painter, icon, icon_rect, icon_color.gamma_multiply(alpha));
        }
    };
    for (art, alpha) in &art_swap {
        paint_chip_art(art.icon, &art.favicon, *alpha);
    }
    for (text, alpha) in &label_swap {
        paint_chip_text(text, *alpha);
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
    let out = crate::gui::dropdown::menu(
        ui,
        crate::gui::dropdown::MenuSpec::new(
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
            select_tab(workbench, page);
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

impl PartialEq for ChipArt {
    fn eq(&self, other: &Self) -> bool {
        self.icon == other.icon && self.favicon.as_ref().map(|t| t.id()) == other.favicon.as_ref().map(|t| t.id())
    }
}

/// Retargetable crossfade layers for the chip glyph (outgoing layers first, current last), on
/// the same `motion::ENTER_SECONDS` clock and swap state as the chip label.
fn chip_art_swap(
    ctx: &egui::Context,
    id: Id,
    icon: &'static str,
    favicon: &Option<egui::TextureHandle>,
) -> Vec<(ChipArt, f32)> {
    let current = ChipArt {
        icon,
        favicon: favicon.clone(),
    };
    workbench_header::swap_layers(ctx, id, current)
}

fn label_text_width(ui: &Ui, text: &str, size: f32) -> f32 {
    ui.painter()
        .layout_no_wrap(
            text.to_owned(),
            FontId::new(size, fonts::named(fonts::SEMIBOLD)),
            Color32::WHITE,
        )
        .size()
        .x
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
    // top of a tall drawer.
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

fn menu_item(
    ui: &mut Ui,
    icons: &mut barehand_ui::icons::IconCache,
    icon: &str,
    label: &str,
    palette: Palette,
) -> bool {
    menu_item_checked(ui, icons, icon, label, palette, false)
}

/// A menu row with an optional trailing check. The check is a right-side icon rather than text in
/// the label, so the left icon and label origin stay the same on every row.
fn menu_item_checked(
    ui: &mut Ui,
    icons: &mut barehand_ui::icons::IconCache,
    icon: &str,
    label: &str,
    palette: Palette,
    checked: bool,
) -> bool {
    crate::gui::dropdown::option_row(
        ui,
        ui.make_persistent_id(("menu-item", label)),
        label,
        checked,
        true,
        Some((icon, icons)),
        palette,
    )
    .clicked()
}

/// A small section heading inside a popup. The popup frame already supplies the horizontal inset;
/// this adds the vertical rhythm a plain `ui.label` lacks.
fn menu_section_label(ui: &mut Ui, label: &str, palette: Palette) {
    crate::gui::dropdown::section_label(ui, label, palette);
}

/// The 9 px separator the drawer's popovers share (the Git actions menu's too).
fn menu_separator(ui: &mut Ui, palette: Palette) {
    crate::gui::git_panel::menu_separator(ui, palette);
}

fn draw_workspace_menu(
    ui: &mut Ui,
    files: &mut FilesState,
    icons: &mut barehand_ui::icons::IconCache,
    palette: Palette,
    language: Language,
) -> Option<FileAction> {
    let ctx = ui.ctx().clone();
    let root = files
        .roots
        .iter()
        .find(|root| root.label == "Working folder")
        .or_else(|| files.roots.first())
        .map(|root| (root.label, &root.path));
    let mut open = files.workspace_menu;
    let mut action: Option<FileAction> = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(18.0);
        let label = t(language, "Workspace", "工作区");
        let width = (ui.available_width() - 18.0).max(label_text_width(ui, label, 12.0) + 36.0);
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
                &ui.painter().clone(),
                rect,
                theme::ROW_RADIUS,
                palette.hover.gamma_multiply(heading_hover),
            );
        }
        icons.paint_optical(
            &ctx,
            &ui.painter().clone(),
            "folderOpen",
            Rect::from_center_size(Pos2::new(rect.left() + 15.0, rect.center().y), Vec2::splat(14.0)),
            palette.muted,
        );
        let galley = layout_text(
            &ctx,
            label,
            FontId::new(12.0, fonts::regular()),
            palette.soft,
            f32::INFINITY,
            None,
        );
        paint_galley(
            &ui.painter().clone(),
            Pos2::new(rect.left() + 27.0, rect.top() + 6.0),
            galley,
        );
        icons.paint(
            &ctx,
            &ui.painter().clone(),
            "more",
            Rect::from_center_size(Pos2::new(rect.right() - 18.0, rect.center().y), Vec2::splat(14.0)),
            palette.muted,
        );
        if response.clicked() {
            open = !open;
        }
        let mut close_menu = false;
        let out = crate::gui::dropdown::menu(
            ui,
            crate::gui::dropdown::MenuSpec::new(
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
                    .max_height(330.0)
                    .auto_shrink([false, true])
                    .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                    .show(ui, |ui| {
                        if let Some((label, path)) = root {
                            // Give the folder title and its path their own inset on top of the popup
                            // padding; the rows below keep their full-width hit targets.
                            egui::Frame::new()
                                .inner_margin(egui::Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(match label {
                                            "Working folder" => t(language, "Working folder", "工作文件夹"),
                                            other => other,
                                        })
                                        .size(12.0)
                                        .font(FontId::new(12.0, fonts::named(fonts::SEMIBOLD)))
                                        .color(palette.ink),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(path.display().to_string())
                                                .size(10.5)
                                                .color(palette.muted),
                                        )
                                        .wrap(),
                                    );
                                });
                            ui.add_space(4.0);
                        }
                        for (tab, icon, label) in [
                            (Tab::Files, "file", t(language, "Files", "文件")),
                            (Tab::Changes, "activity", t(language, "Changes", "改动")),
                            (Tab::Context, "overview", t(language, "Context", "上下文")),
                            (Tab::Git, "gitbranch", t(language, "Git", "Git")),
                            (Tab::Shell, "terminal", t(language, "Shell", "Shell")),
                        ] {
                            if menu_item(ui, icons, icon, label, palette) {
                                action = Some(FileAction::ShowTab(tab));
                                close_menu = true;
                            }
                        }
                        menu_separator(ui, palette);
                        menu_section_label(ui, t(language, "Sort by", "排序"), palette);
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
                        menu_separator(ui, palette);
                        if let Some((_, path)) = root {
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
                                menu_section_label(ui, t(language, "Project scripts", "项目脚本"), palette);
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
    let Some(value) = read_package_json(root) else {
        return Vec::new();
    };
    let Some(scripts) = value.get("scripts").and_then(|scripts| scripts.as_object()) else {
        return Vec::new();
    };
    scripts
        .iter()
        .filter(|(name, value)| value.is_string() && !name.chars().any(char::is_control))
        .map(|(name, _)| name.clone())
        .take(MAX_PROJECT_SCRIPTS)
        .collect()
}

fn read_package_json(root: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(root.join("package.json")).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).ok()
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

fn draw_tree(
    ui: &mut Ui,
    files: &mut FilesState,
    icons: &mut barehand_ui::icons::IconCache,
    palette: Palette,
    language: Language,
) -> Option<FileAction> {
    let ctx = ui.ctx().clone();
    if let Some(action) = draw_workspace_menu(ui, files, icons, palette, language) {
        return Some(action);
    }
    let inset = egui::Margin::symmetric(workbench_header::LEFT_INSET as i8, 0);
    ui.add_space(6.0);
    // The filter only makes sense when there is a working folder to filter. Sessions with no
    // folder (or only their own data folder) show the empty state without an orphaned input.
    let has_working_folder = files.roots.iter().any(|root| root.label == "Working folder");
    if has_working_folder {
        // The field is placed with an exact rect, like the Preview address field: a wrapping
        // horizontal layout lets a TextEdit row grow taller than its field paint.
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
        // The accent ring fades on the control clock through the shared helper; called every frame
        // so losing focus eases it out too.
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
    // A primary click on the page's empty area clears the single-click selection. This background
    // is registered before the tree so every file/folder row and the ScrollArea's own scrollbar
    // (both added afterwards) win the hit test; the filter and workspace menu sit above this rect,
    // and the row/workspace popups live on their own layer, so none of them reach this response.
    let tree_page = ui.available_rect_before_wrap();
    let blank = ui.interact(
        tree_page,
        ui.make_persistent_id(("workbench-tree-blank", &files.context)),
        Sense::click(),
    );
    let filter_active = !files.filter.trim().is_empty();
    let recent = files.recent;
    files.advance_folds(&ctx);
    let rows = files.rows();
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
        let Some(i) = rows.iter().position(|row| row.path == fold.path) else {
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
    let reveal_line = files
        .reveal_scroll
        .then(|| {
            let selected = files.selected.as_deref()?;
            let index = rows.iter().position(|row| row.path.as_path() == selected)?;
            Some(index + 1 + usize::from(second_header.is_some_and(|_| index >= split)))
        })
        .flatten();
    let mut toggle: Option<PathBuf> = None;
    let mut early_action: Option<FileAction> = None;
    // The tree fills the drawer's remaining height instead of a fixed fraction of the window.
    let tree_max =
        (ui.available_height() - if files.truncated && !filter_active { 64.0 } else { 8.0 }).max(TREE_ROW_HEIGHT);
    egui::Frame::NONE.outer_margin(inset).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = TREE_ROW_GAP;
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(("workbench-tree", &files.context))
            .max_height(tree_max)
            .auto_shrink([false, true])
            .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()));
        if files.reveal_scroll
            && let Some(line) = reveal_line
        {
            let viewport_h = tree_max.min(ui.available_height()).max(TREE_ROW_HEIGHT);
            let offset = (line as f32 * TREE_PITCH - (viewport_h - TREE_ROW_HEIGHT) * 0.5)
                .clamp(0.0, (height * TREE_PITCH - TREE_ROW_GAP - viewport_h).max(0.0));
            scroll = scroll.vertical_scroll_offset(offset);
            files.reveal_scroll = false;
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
                                match root.label {
                                    "Working folder" => t(language, "Working folder", "工作文件夹"),
                                    "Session data" => t(language, "Session data", "对话数据"),
                                    other => other,
                                },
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
                    let row = &rows[line - 1 - usize::from(second_header.is_some_and(|at| line > at))];
                    let remaining = width - TREE_LEADING - KEBAB_SLOT - TREE_MIN_NAME;
                    let indent =
                        (4.0 + row.depth as f32 * 14.0).min((remaining - TREE_META_GAP - TREE_META_MAX).max(4.0));
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::new(ui.available_width(), TREE_ROW_HEIGHT), Sense::hover());
                    let response = ui.interact(
                        rect,
                        ui.make_persistent_id(("file-row", row.root, &row.path)),
                        Sense::click(),
                    );
                    let painter = ui.painter().clone();
                    let selected = files.selected.as_deref() == Some(row.path.as_path());
                    widgets::paint_row(ui, rect, &response, selected, palette);
                    let y_center = rect.center().y;
                    if row.is_dir && !filter_active {
                        let progress = files
                            .folds
                            .iter()
                            .find(|f| f.path == row.path)
                            .map_or(f32::from(row.expanded), |fold| fold.progress);
                        widgets::fold_arrow(
                            icons,
                            &painter,
                            Pos2::new(rect.left() + indent + TREE_ARROW_X, y_center),
                            palette.faint,
                            progress,
                        );
                    }
                    let icon = if row.is_dir { "folder" } else { "file" };
                    icons.paint_optical(
                        &ctx,
                        &painter,
                        icon,
                        Rect::from_center_size(
                            Pos2::new(rect.left() + indent + TREE_ICON_X, y_center),
                            Vec2::splat(15.0),
                        ),
                        if row.is_dir { palette.violet } else { palette.muted },
                    );
                    let name_x = rect.left() + indent + TREE_LEADING;
                    let mut right = rect.right() - KEBAB_SLOT;
                    // A size without its unit is misleading. Drop the column before squeezing the name.
                    if !filter_active
                        && !row.is_dir
                        && !files.truncated
                        && right - name_x > TREE_MIN_NAME + TREE_META_GAP
                    {
                        let meta = if recent {
                            relative_age(row.modified)
                        } else {
                            human_size(row.size)
                        };
                        let galley = truncated_line(
                            &ctx,
                            &meta,
                            FontId::new(11.0, fonts::regular()),
                            palette.faint,
                            TREE_META_MAX,
                        );
                        let x = right - galley.size().x;
                        if !meta.is_empty() && !galley.elided && x - TREE_META_GAP - name_x >= TREE_MIN_NAME {
                            widgets::paint_galley_ink_centered(&painter, x, y_center, galley);
                            right = x - TREE_META_GAP;
                        }
                    }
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
                    let kebab_rect = Rect::from_min_size(
                        Pos2::new(rect.right() - KEBAB_INSET - KEBAB_WIDTH, rect.top()),
                        Vec2::new(KEBAB_WIDTH, TREE_ROW_HEIGHT),
                    );
                    let kebab_id = Id::unique(("workbench-row-menu", &row.path));
                    let kebab_focused = ctx.memory(|memory| memory.has_focus(kebab_id));
                    let mut menu_open = files.row_menu.as_deref() == Some(row.path.as_path());
                    if response.secondary_clicked() {
                        menu_open = true;
                    }
                    // The active button takes the row's hover. Count both to keep the reveal stable.
                    let pointer_on_kebab = ctx
                        .input(|input| input.pointer.hover_pos())
                        .is_some_and(|pos| kebab_rect.contains(pos) && ctx.layer_id_at(pos) == Some(ui.layer_id()));
                    let reveal = motion::hover(
                        &ctx,
                        Id::unique(("workbench-row-reveal", &row.path)),
                        response.hovered() || pointer_on_kebab || kebab_focused || menu_open || selected,
                    );
                    let kebab_active = reveal > 0.25;
                    let mut kebab_response = ui.interact(
                        kebab_rect,
                        kebab_id,
                        if kebab_active { Sense::click() } else { Sense::hover() },
                    );
                    if kebab_active {
                        kebab_response = kebab_response.on_hover_cursor(CursorIcon::PointingHand);
                    }
                    let kebab_clicked = kebab_active && kebab_response.clicked();
                    if kebab_clicked {
                        menu_open = !menu_open;
                    }
                    if reveal > 0.01 {
                        let color = widgets::paint_button(ui, kebab_rect, &kebab_response, ButtonKind::Quiet, palette);
                        let tint = if menu_open { palette.ink } else { color };
                        icons.paint_optical(
                            &ctx,
                            &painter,
                            "moreVertical",
                            Rect::from_center_size(kebab_rect.center(), Vec2::splat(14.0)),
                            tint.gamma_multiply(reveal),
                        );
                    }
                    let mut menu_action: Option<FileAction> = None;
                    let mut close_menu = false;
                    let out = crate::gui::dropdown::menu(
                        ui,
                        crate::gui::dropdown::MenuSpec::new(
                            Id::unique(("workbench-row-dropdown", &row.path)),
                            kebab_rect,
                            212.0,
                            egui::RectAlign::BOTTOM_END,
                        )
                        .max_height(280.0)
                        .gap(4.0)
                        .inset(theme::MENU_INSET),
                        menu_open,
                        palette,
                        |ui| {
                            if menu_item(ui, icons, "external", t(language, "Open", "打开"), palette) {
                                menu_action = Some(FileAction::OpenDefault(row.path.clone()));
                                close_menu = true;
                            }
                            if !row.is_dir
                                && menu_item(
                                    ui,
                                    icons,
                                    "globe",
                                    t(language, "Open in workbench", "在工作台中打开"),
                                    palette,
                                )
                            {
                                menu_action = Some(FileAction::OpenInWorkbench(row.path.clone()));
                                close_menu = true;
                            }
                            if menu_item(
                                ui,
                                icons,
                                "code",
                                t(language, "Open in editor", "在编辑器中打开"),
                                palette,
                            ) {
                                menu_action = Some(FileAction::OpenEditor(row.path.clone()));
                                close_menu = true;
                            }
                            if !row.is_dir
                                && menu_item(ui, icons, "down", t(language, "Save a copy", "保存副本"), palette)
                            {
                                menu_action = Some(FileAction::SaveCopy(row.path.clone()));
                                close_menu = true;
                            }
                            menu_separator(ui, palette);
                            if menu_item(
                                ui,
                                icons,
                                "folder",
                                t(language, "Show in Explorer", "在资源管理器中显示"),
                                palette,
                            ) {
                                menu_action = Some(FileAction::Reveal(row.path.clone()));
                                close_menu = true;
                            }
                            if menu_item(ui, icons, "copy", t(language, "Copy path", "复制路径"), palette) {
                                ui.ctx().copy_text(row.path.display().to_string());
                                close_menu = true;
                            }
                        },
                    );
                    if close_menu || out.close {
                        menu_open = false;
                    }
                    if menu_open {
                        files.row_menu = Some(row.path.clone());
                    } else if files.row_menu.as_deref() == Some(row.path.as_path()) {
                        files.row_menu = None;
                    }
                    if let Some(action) = menu_action {
                        early_action = Some(action);
                        continue;
                    }
                    let clicked = response.clicked() && !kebab_clicked;
                    let double_clicked = response.double_clicked() && !kebab_clicked;
                    response
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(&row.name);
                    match row_action(row.is_dir, filter_active, clicked, double_clicked) {
                        RowAction::None => {}
                        RowAction::Select => files.selected = Some(row.path.clone()),
                        RowAction::ToggleFolder => toggle = Some(row.path.clone()),
                        RowAction::OpenDefault => {
                            if early_action.is_none() {
                                files.selected = Some(row.path.clone());
                                early_action = Some(FileAction::OpenDefault(row.path.clone()));
                            }
                        }
                    }
                }
            });
        });
        if files.truncated && !filter_active {
            // Rows cut at the listing cap show names only, so say why.
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                let note = layout_text(
                    &ctx,
                    t(
                        language,
                        "A folder here has more entries than the Files tab lists; only the first are shown.",
                        "这里的某个文件夹条目过多，仅显示前一部分。",
                    ),
                    FontId::new(11.5, fonts::regular()),
                    palette.faint,
                    (ui.available_width() - 20.0).max(80.0),
                    Some(17.0),
                );
                paint_galley(&ui.painter().clone(), ui.cursor().min, note);
            });
            ui.add_space(6.0);
        }
        if filter_active && rows_empty {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                let empty = layout_text(
                    &ctx,
                    if files.requested || files.slot.pending() {
                        t(language, "Finding files…", "正在查找文件…")
                    } else {
                        t(language, "No matching files.", "没有匹配的文件。")
                    },
                    FontId::new(12.5, fonts::regular()),
                    palette.muted,
                    (ui.available_width() - 20.0).max(80.0),
                    Some(18.0),
                );
                paint_galley(&ui.painter().clone(), ui.cursor().min, empty);
            });
            ui.add_space(10.0);
        }
    });
    if let Some(action) = early_action {
        return Some(action);
    }
    if blank.clicked() {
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
    fn workspace_script_snapshot_survives_repaint_and_expires_on_close() {
        let mut files = FilesState::default();
        let mut queue = background::Queue::start(Arc::new(|| {})).unwrap();
        files.set_context(None, Some(Path::new("session-only")));
        files.request_scripts(&mut queue);
        assert!(!files.script_slot.pending(), "session data is not a project");
        files.set_context(Some(Path::new("project")), None);
        let snapshot = || ProjectScripts {
            names: vec!["fixture".into()],
            manager: "npm",
        };
        let land = files.script_slot.fill();
        files.request_scripts(&mut queue);
        land(snapshot());
        files.collect();
        assert_eq!(files.workspace_scripts.as_ref().unwrap().names, ["fixture"]);
        files.request_scripts(&mut queue);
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
        list_folder(path, true, &AtomicBool::new(false)).0
    }

    fn listed(root: &Path) -> Vec<(PathBuf, Vec<Entry>)> {
        vec![(root.to_path_buf(), list_dir(root))]
    }

    fn search(root: &Path, query: &str) -> Vec<FilterHit> {
        walk(&listed(root), query, &HashMap::new(), &AtomicBool::new(false))
    }

    #[test]
    fn filter_reuses_expanded_snapshot_and_honours_cancellation() {
        let root = Path::new("fixture");
        let dir = root.join("src");
        let entry = |path: PathBuf, is_dir| Entry {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            path,
            is_dir,
            size: 0,
            modified: None,
        };
        let roots = vec![(root.to_path_buf(), vec![entry(dir.clone(), true)])];
        let cached = [entry(dir.join("not-on-disk.rs"), false)];
        let expanded = HashMap::from([(dir.as_path(), cached.as_slice())]);
        let cancelled = AtomicBool::new(false);
        assert_eq!(walk(&roots, "not-on-disk", &expanded, &cancelled).len(), 1);
        cancelled.store(true, Ordering::Relaxed);
        assert!(walk(&roots, "not-on-disk", &expanded, &cancelled).is_empty());
    }

    #[test]
    fn file_rows_reuse_the_snapshot_until_an_actual_tree_change() {
        let root = temp_dir("row-cache");
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("z.txt"), "z").unwrap();
        let mut files = FilesState::default();
        files.roots.push(TreeRoot {
            label: "Working folder",
            path: root.clone(),
        });
        files.children = listed(&root).into_iter().collect();
        let collapsed = files.rows();
        assert_eq!(collapsed.len(), 2);
        // Painting between two listings consumes the cached rows, never the disk.
        assert!(Arc::ptr_eq(&collapsed, &files.rows()));
        files.expanded.insert(root.join("src"));
        files.tree_rows = None;
        assert_eq!(files.rows().len(), 2, "an unlisted folder contributes nothing");
        files.children = listed(&root).into_iter().collect();
        files.children.insert(root.join("src"), list_dir(&root.join("src")));
        files.tree_rows = None;
        let expanded = files.rows();
        assert_eq!(expanded.len(), 3);
        assert_eq!(expanded[1].depth, 1);
        assert!(Arc::ptr_eq(&expanded, &files.rows()));
        files.recent = true;
        let recent = files.rows();
        assert!(!Arc::ptr_eq(&expanded, &recent));
        assert!(Arc::ptr_eq(&recent, &files.rows()));
        // The filter walk matches relative paths and counts a subtree the tree never listed.
        let hits = search(&root, "main");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, root.join("src").join("main.rs"));
        assert_eq!(hits[0].root, 0);
        assert!(hits[0].label.ends_with("main.rs"));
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
        land(Listing {
            replace: true,
            listed: listed(&root),
            query: None,
            hits: None,
            truncated: false,
        });
        files.set_context(None, None);
        files.collect();
        assert!(
            files.children.is_empty(),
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
            label: "Working folder",
            path: root.clone(),
        });
        files.filter = "main".into();
        let land = files.slot.fill();
        land(Listing {
            replace: true,
            listed: listed(&root),
            query: Some("main".into()),
            hits: Some(search(&root, "main")),
            truncated: false,
        });
        // The person keeps typing before that listing lands.
        files.filter = "mainx".into();
        files.refresh_filter();
        assert!(files.hits.is_empty(), "the previous query's matches go at once");
        files.collect();
        assert!(files.hits.is_empty(), "a late listing is not shown under the new query");
        assert!(files.requested, "the new query is read again");
        assert!(files.rows().is_empty());
        // A listing for the query in the field is published, whatever the frame asked before.
        files.filter = "main".into();
        let land = files.slot.fill();
        land(Listing {
            replace: true,
            listed: listed(&root),
            query: Some("main".into()),
            hits: Some(search(&root, "main")),
            truncated: false,
        });
        files.collect();
        assert_eq!(files.hits.len(), 1, "a listing for the current query is published");
        assert_eq!(files.rows().len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_hidden_drawer_starts_no_git_read_and_keeps_the_request_for_when_it_opens() {
        let mut workbench = Workbench::with_waker(Arc::new(|| {}));
        workbench.git.request_refresh();
        workbench.begin_frame(&egui::Context::default(), None, None, Language::English);
        assert!(workbench.git.needs_refresh, "a hidden drawer reads nothing");
        workbench.open = true;
        workbench.begin_frame(&egui::Context::default(), None, None, Language::English);
        assert!(
            workbench.git.needs_refresh,
            "opening Files does not queue Git ahead of it"
        );
        workbench.show_git();
        workbench.begin_frame(&egui::Context::default(), None, None, Language::English);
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
        let sorted = sort_entries(
            vec![
                entry("old.txt", false, 10),
                entry("new.txt", false, 30),
                entry("folder", true, 20),
            ],
            true,
        );
        assert_eq!(
            sorted.iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>(),
            vec!["folder", "new.txt", "old.txt"]
        );
    }

    #[test]
    fn project_scripts_are_listed_and_use_the_lockfile_manager() {
        let root = temp_dir("scripts");
        std::fs::write(
            root.join("package.json"),
            r#"{"scripts":{"test":"vitest","build":"vite build","not-a-script":1}}"#,
        )
        .unwrap();
        let scripts = project_scripts(&root);
        assert!(scripts.contains(&"test".to_owned()));
        assert!(scripts.contains(&"build".to_owned()));
        assert!(!scripts.contains(&"not-a-script".to_owned()));
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut queue = background::Queue::start(Arc::new(move || {
            let _ = tx.send(());
        }))
        .unwrap();
        files.request_scripts(&mut queue);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        files.collect();
        assert_eq!(files.workspace_scripts.as_ref().unwrap().names, scripts);
        std::fs::remove_file(root.join("package.json")).unwrap();
        files.request_scripts(&mut queue);
        assert_eq!(files.workspace_scripts.as_ref().unwrap().names, scripts);
        files.close_menus();
        files.request_scripts(&mut queue);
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
        let mut files = FilesState::default();
        files.roots.push(TreeRoot {
            label: "Working folder",
            path: root.clone(),
        });
        files.filter = "main".into();
        let hits = search(&root, "main");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].label.contains("main.rs"));
        let _ = std::fs::remove_dir_all(root);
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
        assert!(hits[0].label.ends_with("lib.rs"));
        assert!(search(&root, ".git").iter().all(|hit| !hit.label.contains(".git")));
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
                    label: "Session data",
                    path: PathBuf::from(r"C:\tmp\session"),
                }],
                false,
            ),
            (
                "working folder",
                vec![TreeRoot {
                    label: "Working folder",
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
                draw_tree(ui, &mut files, &mut icons, Palette::dark(), Language::English);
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
            label: "Working folder",
            path: root.clone(),
        });
        files.children = listed(&root).into_iter().collect();
        let rows = files.rows();
        let row_names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        for name in names {
            assert!(
                row_names.contains(&name),
                "{name} is missing from Files rows: {row_names:?}"
            );
        }
        assert_eq!(rows.len(), names.len(), "no extension is hidden or synthesized");
        assert!(rows.iter().all(|row| !row.is_dir));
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
            files.children.insert(work.clone(), list_dir(&work));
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
                    draw_tree(ui, &mut files, &mut icons, Palette::dark(), Language::Chinese);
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
                    let size = text_center_y(shapes, &human_size(i as u64 + 1));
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
        files.children.insert(work.clone(), list_dir(&work));
        files.children.insert(session.clone(), list_dir(&session));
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
                draw_tree(ui, &mut files, &mut icons, Palette::dark(), Language::English);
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
                action = draw_tree(ui, files, icons, Palette::dark(), Language::English);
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
        files.children.insert(root.clone(), list_dir(&root));
        files.children.insert(folder.clone(), list_dir(&folder));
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
        let mut queue = background::Queue::start(Arc::new(move || {
            let _ = tx.send(());
        }))
        .unwrap();
        let mut settle = |files: &mut FilesState| {
            assert!(std::mem::take(&mut files.requested));
            files.request(&mut queue);
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            files.collect();
        };
        settle(&mut files);
        assert_eq!(files.rows().len(), 1);
        files.toggle_folder(src.clone());
        settle(&mut files);
        assert_eq!(files.rows()[1].path, src.join("readme.md"));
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
        files.children.insert(root.to_owned(), children);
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
            label: "Working folder",
            path: root.clone(),
        });
        files.children.insert(root.clone(), list_dir(&root));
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
            label: "Working folder",
            path: root.clone(),
        });
        files.children.insert(root.clone(), list_dir(&root));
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
                label: "Working folder",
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
                draw_tree(ui, &mut files, &mut icons, palette, Language::English);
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
        files.children.insert(root.clone(), children);
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, false);
        let mut icons = barehand_ui::icons::IconCache::new();

        // Without reveal, row 180 is virtualized out of the laid-out slice.
        let (before, _) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), Some(0.0));
        assert!(!has_text(&before, "file-0180.txt"));

        files.reveal(&target);
        assert!(files.reveal_scroll);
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
    fn a_row_kebab_stays_the_click_target_while_the_pointer_rests_on_it() {
        let root = PathBuf::from(r"C:\fixture-kebab-hover");
        let path = root.join("one.txt");
        let mut files = FilesState::default();
        files.set_context(Some(&root), None);
        files.children.insert(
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
        let kebab_id = Id::unique(("workbench-row-menu", &path));
        files_frame(&ctx, &mut files, &mut icons, Vec::new(), Some(0.0));
        let kebab = ctx
            .read_response(kebab_id)
            .expect("the kebab is registered on every frame")
            .rect;
        let mut time = 0.0;
        for step in 0..30 {
            time += 1.0 / 60.0;
            files_frame(
                &ctx,
                &mut files,
                &mut icons,
                vec![egui::Event::PointerMoved(kebab.center())],
                Some(time),
            );
            if step >= 10 {
                assert_eq!(
                    ctx.widget_hits_at(kebab.center()).click.map(|widget| widget.id),
                    Some(kebab_id),
                    "frame {step}: the kebab must stay the click target under the pointer"
                );
            }
        }
        // A click there opens the row menu and never selects the row underneath.
        let button = |pressed: bool| egui::Event::PointerButton {
            pos: kebab.center(),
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
        assert_eq!(
            files.row_menu.as_deref(),
            Some(path.as_path()),
            "the click opens the row menu"
        );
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
        files.children.insert(
            root.clone(),
            vec![Entry {
                path: root.join("sub"),
                name: "sub".into(),
                is_dir: true,
                size: 0,
                modified: None,
            }],
        );
        files.children.insert(
            root.join("sub"),
            vec![Entry {
                path: target.clone(),
                name: "deep.txt".into(),
                is_dir: false,
                size: 1,
                modified: None,
            }],
        );
        files.tree_rows = None;
        let (shapes, _) = files_frame(&ctx, &mut files, &mut icons, Vec::new(), Some(0.05));
        assert!(!files.reveal_scroll);
        assert!(has_text(&shapes, "deep.txt"));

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
        if let Some(path) = wb.take_pending_reveal() {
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
    fn closing_the_drawer_clears_transient_surfaces_even_on_direct_close_and_mid_exit_reopen() {
        let mut wb = Workbench {
            open: true,
            tab_menu: true,
            ..Workbench::default()
        };
        wb.files.workspace_menu = true;
        wb.files.row_menu = Some(PathBuf::from("row"));
        wb.close();
        assert!(!wb.open && !wb.tab_menu && !wb.files.workspace_menu && wb.files.row_menu.is_none());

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
                    layers = chip_art_swap(ui.ctx(), id, icon, &None);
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

    fn terminal_error_frame(ctx: &egui::Context, state: &TerminalState, time: f64) -> (f32, bool, bool) {
        let mut height = 0.0_f32;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 400.0))),
                time: Some(time),
                ..Default::default()
            },
            |ui| {
                ui.set_width(420.0);
                let scope = ui.scope(|ui| {
                    let mut retry = false;
                    draw_terminal_error(ui, state, Palette::dark(), Language::English, &mut retry);
                });
                height = scope.response.rect.height();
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
            let _ = terminal_error_frame(&ctx, &state, time);
        }
        let (open_h, painted_error, retry_open) = terminal_error_frame(&ctx, &state, 0.35);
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
        let (close_1, still_painted, retry_on_close) = terminal_error_frame(&ctx, &state, 0.36);
        assert!(
            close_1 > 1.0 && close_1 <= open_h + 0.01,
            "first close frame height {close_1} vs open {open_h}"
        );
        assert!(
            still_painted,
            "retained error text should paint while the banner folds out"
        );
        assert!(!retry_on_close, "Retry button should go away with the cleared error");
        let (close_2, _, _) = terminal_error_frame(&ctx, &state, 0.40);
        assert!(
            close_2 < close_1,
            "banner height did not ease down: {close_1} -> {close_2}"
        );
        let (closed, end_painted, _) = terminal_error_frame(&ctx, &state, 0.80);
        assert!(
            closed < 0.5 && !end_painted,
            "banner stayed open after exit clock: h={closed}"
        );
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
