//! The right-hand workbench drawer.
//!
//! The Files tab shows the conversation's working folder and session data in a lazy file tree
//! with a filter; files open through the shell. The Git tab shows status, diffs, staging, commit, history and
//! branches. The Shell tab is the shell tool's console: one persistent PowerShell ConPTY per
//! conversation that the model's shell tool runs commands in (the person can type in it). Every
//! hidden shell is still pumped so switching conversations keeps the same terminal. Preview embeds
//! WebView2 for local development sites and temporary HTTP(S) browsing.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use barehand_core::config::Language;
use barehand_core::script::{ScriptCategory, ShellInstance};
use barehand_terminal::envblock::EnvBlock;
use barehand_terminal::pipe::Pty as PtyTrait;
use barehand_terminal::{Dock, FRAME_BYTES, Io, Pty, PtyOpts, Reduced, Terminal};
use barehand_ui::fonts;
use barehand_ui::motion;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, ButtonKind, layout_text, paint_galley, truncated_line, wash};
use egui::{
    Color32, CursorIcon, FontId, Id, Pos2, Rect, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2,
};

use super::App;
use crate::gui::background;
use crate::gui::i18n::t;
use crate::gui::preview::{
    self, PreviewState, WORKBENCH_FIELD_HEIGHT, WORKBENCH_FIELD_INSET_X, WORKBENCH_FIELD_RADIUS,
};
use crate::gui::shell_shared::{SharedTerminal, new_nonce};

const MAX_TREE_ENTRIES: usize = 2000;
const MAX_FILTER_MATCHES: usize = 200;
const MAX_FILTER_VISITS: usize = 10_000;
const MAX_PROJECT_SCRIPTS: usize = 10;
const HEADER: f32 = super::HEADER_HEIGHT;

/// Files rows, section headings and the kebab hit target all use this height.
const TREE_ROW_HEIGHT: f32 = 30.0;
/// The consistent gap between tree rows and section headings.
const TREE_ROW_GAP: f32 = 3.0;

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
    files: FilesState,
    git: crate::gui::git_panel::GitState,
    changes: crate::gui::changes_panel::ChangesState,
    terminal: TerminalState,
    preview: PreviewState,
    context: crate::gui::context_view::ContextState,
    /// The process's one background reader; `None` when its thread could not start.
    queue: Option<background::Queue>,
    /// Bind an Undo shortcut to the current conversation before resolving its latest turn.
    undo_on_open: bool,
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
    pub(super) fn begin_frame(&mut self, session: Option<&Path>, cwd: Option<&Path>, language: Language) {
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
        self.files.collect();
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
        if self.tab == Tab::Context {
            if std::mem::take(&mut self.context.needs_refresh) {
                self.context.request(queue, language);
            }
            self.context.request_full(queue);
        }
        if self.tab == Tab::Changes && !self.changes.busy() && std::mem::take(&mut self.changes.needs_refresh) {
            self.changes.request(queue);
        }
        if self.tab == Tab::Files && std::mem::take(&mut self.files.requested) {
            self.files.request(queue);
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
            self.tab = Tab::Preview;
        }
    }

    pub(super) fn preview_context(&mut self, session: Option<&str>) {
        self.preview.ensure_context(session);
    }

    pub(super) fn preview_retained(&self) -> Vec<u64> {
        self.preview.retained()
    }

    pub(super) fn preview_covered(&self) -> bool {
        self.open && (self.tab_menu || (self.tab == Tab::Files && self.files.workspace_menu))
    }

    /// Open the drawer on the conversation's context viewer.
    pub(super) fn show_context(&mut self) {
        self.open = true;
        self.tab = Tab::Context;
        self.context.request_refresh();
    }

    /// Open the drawer on the conversation's recorded changes.
    pub(super) fn show_changes(&mut self) {
        self.open = true;
        self.tab = Tab::Changes;
        self.changes.request_refresh();
    }

    /// Open the drawer on the conversation's files.
    pub(super) fn show_files(&mut self) {
        self.open = true;
        self.tab = Tab::Files;
    }

    /// Open the drawer on Git status and history.
    pub(super) fn show_git(&mut self) {
        self.open = true;
        self.tab = Tab::Git;
        self.git.request_refresh();
    }

    /// The background reader, for a view outside the drawer that needs one job of its own.
    pub(super) fn queue_mut(&mut self) -> Option<&mut background::Queue> {
        self.queue.as_mut()
    }

    /// Open the drawer on the conversation's terminal.
    pub(super) fn show_terminal(&mut self) {
        self.open = true;
        self.tab = Tab::Shell;
    }

    /// Open the drawer on the latest change and start its undo confirmation.
    pub(super) fn show_changes_undo(&mut self) {
        self.open = true;
        self.tab = Tab::Changes;
        self.undo_on_open = true;
    }

    /// Open a local file with the shell's registered application, like Explorer. The workbench
    /// drawer opens on Files so the action has a visible home; the file is dispatched on the next
    /// frame, after the drawer's borrows have ended.
    pub(super) fn open_file(&mut self, path: PathBuf) {
        self.open = true;
        self.tab = Tab::Files;
        self.pending_open = Some(path);
    }

    /// Open a link's destination in a Workbench browser tab. False means the bounded tab set is
    /// full; the caller owns the user-facing explanation.
    pub(super) fn open_preview_url(&mut self, url: String) -> bool {
        self.open = true;
        if !self.preview.add_tab(Some(url)) {
            return false;
        }
        self.tab = Tab::Preview;
        true
    }

    /// Show a local link's file in the Files tree. The tree is lazy, so this selects the path
    /// without opening it in an external application.
    pub(super) fn show_file(&mut self, path: PathBuf) {
        self.open = true;
        self.tab = Tab::Files;
        self.files.selected = Some(path);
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
    }

    /// Drop the shells of one conversation that was deleted. A running turn already keeps its own
    /// `Arc<SharedTerminal>`, so deleting a busy conversation is refused in the app before this.
    pub(super) fn stop_terminals_for_session(&mut self, session_id: &str) {
        self.terminal
            .sessions
            .retain(|context, _| !terminal_context_is_session(context, session_id));
    }

    /// Forget cached Files-tab folders so the next draw rereads the working folder.
    pub(super) fn refresh_files(&mut self) {
        // A background edit invalidates directory contents, not the person's selection,
        // expanded branches, query, or scroll position.
        self.files.requested = true;
        self.files.workspace_scripts = None;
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
        self.tab = tab;
        if tab != Tab::Preview {
            self.last_page = tab;
        }
        match tab {
            Tab::Changes => self.changes.request_refresh(),
            Tab::Context => self.context.request_refresh(),
            Tab::Git => self.git.request_refresh(),
            Tab::Files => self.files.requested = true,
            Tab::Preview | Tab::Shell => {}
        }
    }

    /// Toggle the drawer, rereading Git and Changes when it opens because both may have changed
    /// while it was hidden.
    pub(super) fn toggle(&mut self) {
        self.open = !self.open;
        if self.open {
            self.activate(self.tab);
        }
        // Payloads are released by the host once the exit slide finishes, not on the click frame,
        // so the drawer keeps its real content while sliding away.
    }

    /// Drop the heavy payloads a hidden drawer does not paint. File paths, selections and scroll
    /// identity stay; a diff is read again when the drawer reopens.
    /// Safe to call after every close path, including the narrow drawer's scrim dismissal.
    pub(super) fn release_closed_payloads(&mut self) {
        self.changes.release_payloads();
        self.git.release_payloads();
    }

    /// A branch switch in the header must refresh the Git panel when it is open.
    pub(super) fn refresh_git(&mut self) {
        self.git.request_refresh();
    }

    /// The Workspace overview's Git button. The read runs on the workbench worker; this frame
    /// gets the last answer, or a short "Reading the repository…" hint until it lands.
    pub(super) fn quick_git(&mut self, cwd: Option<&Path>) -> crate::gui::git_panel::QuickAction {
        self.git.ensure_context(cwd);
        let Workbench { git, queue, .. } = self;
        git.quick_cached(queue.as_mut())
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

    pub(super) fn poll_restore(&mut self) -> Option<Result<Option<String>, String>> {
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

    /// Refresh the Changes checkpoints after a rewind or file restore.
    pub(super) fn refresh_changes(&mut self) {
        self.changes.request_refresh();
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
        self.terminal.ensure_session(context, engine, cwd);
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
        self.tab = Tab::Shell;
        self.terminal.activate(context, engine, cwd);
        let Some(session) = self.terminal.active_shell_mut() else {
            self.terminal.error = Some("The terminal could not start.".to_owned());
            return;
        };
        if let Err(error) = session.pty.write_line(command) {
            self.terminal.error = Some(format!("Could not run the project script: {error}"));
            return;
        }
        let mut typed = command.to_owned();
        typed.push('\r');
        session.bridge.note_user_input(typed.as_bytes());
        self.terminal.focused = true;
        self.terminal.error = None;
    }
}

struct ShellSession {
    term: Terminal,
    pty: Arc<Pty>,
    bridge: Arc<SharedTerminal>,
    dock: Dock,
    /// Removes the startup script when the shell session is replaced or the app closes.
    _setup: barehand_shell::TerminalSetup,
}

struct SharedPty {
    pty: Arc<Pty>,
    bridge: Arc<SharedTerminal>,
}

impl PtyTrait for SharedPty {
    fn read_bytes(&mut self, max: usize) -> Vec<u8> {
        self.pty.read_bytes(max)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        let _ = self.pty.write_bytes(bytes);
        self.bridge.note_user_input(bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let _ = self.pty.resize(cols, rows);
    }
}

#[derive(Default)]
struct TerminalState {
    context: String,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    /// One persistent ConPTY per working folder/session, so switching conversations never drops a
    /// shell the model is still using or replaces the terminal the person already has.
    sessions: HashMap<String, ShellSession>,
    error: Option<String>,
    focused: bool,
}

impl TerminalState {
    /// Make the visible tab's context active, keeping every context's shell alive.
    fn activate(&mut self, context: &str, engine: Option<&ShellInstance>, cwd: &Path) {
        if self.context != context {
            self.context = context.to_owned();
            self.error = None;
            self.focused = false;
        }
        self.ensure_session(context, engine, cwd);
    }

    /// Ensure a shell exists for a context without changing which session is on screen. A turn uses
    /// this so a model command in one conversation keeps the same terminal even while the person
    /// looks at another conversation.
    fn ensure_session(&mut self, context: &str, engine: Option<&ShellInstance>, cwd: &Path) {
        if self.sessions.contains_key(context) {
            return;
        }
        match engine {
            Some(engine) => self.spawn(engine, cwd, context),
            None => {
                if self.context == context {
                    self.error = Some("PowerShell 7 or Windows PowerShell 5.1 was not found.".to_owned());
                }
            }
        }
    }

    fn spawn(&mut self, engine: &ShellInstance, cwd: &Path, context: &str) {
        let nonce = new_nonce();
        let barehand = std::env::current_exe().ok();
        let setup_text = barehand_shell::terminal_setup(barehand.as_deref(), &nonce);
        let setup = match barehand_shell::terminal_setup_file(&setup_text) {
            Ok(setup) => setup,
            Err(error) => {
                if self.context == context {
                    self.error = Some(format!("Could not start {}: {error}", engine.label()));
                }
                return;
            }
        };
        let args = barehand_shell::terminal_args(setup.path());
        let env = EnvBlock::from_process();
        let mut opts = PtyOpts::new(&engine.path, &args, cwd, &env);
        opts.kill_on_close = true;
        match Pty::spawn(&opts) {
            Ok(pty) => {
                let mut dock = Dock::new();
                dock.set_new_enabled(false);
                let pty = Arc::new(pty);
                pty.set_output_waker(self.wake.clone());
                let bridge = Arc::new(SharedTerminal::new(Arc::clone(&pty), nonce));
                self.sessions.insert(
                    context.to_owned(),
                    ShellSession {
                        term: Terminal::new(opts.cols, opts.rows),
                        pty,
                        bridge,
                        dock,
                        _setup: setup,
                    },
                );
                if self.context == context {
                    self.error = None;
                }
            }
            Err(error) => {
                if self.context == context {
                    self.error = Some(format!("Could not start {}: {error}", engine.label()));
                }
            }
        }
    }

    fn active_shell_mut(&mut self) -> Option<&mut ShellSession> {
        let Self { sessions, context, .. } = self;
        sessions.get_mut(context)
    }

    fn pump_session(session: &mut ShellSession) {
        let mut pty = SharedPty {
            pty: Arc::clone(&session.pty),
            bridge: Arc::clone(&session.bridge),
        };
        let _ = barehand_terminal::pump(&mut session.term, &mut pty, &mut session.dock, FRAME_BYTES);
    }

    /// Keep every background shell alive while another conversation is on screen.
    fn pump_all(&mut self) {
        for session in self.sessions.values_mut() {
            Self::pump_session(session);
        }
    }

    fn pump_hidden(&mut self, active: &str) {
        for (context, session) in self.sessions.iter_mut() {
            if context != active {
                Self::pump_session(session);
            }
        }
    }

    fn shared_shell_for(&self, context: &str) -> Option<Arc<dyn barehand_shell::SharedShell>> {
        self.sessions
            .get(context)
            .map(|session| Arc::clone(&session.bridge) as Arc<dyn barehand_shell::SharedShell>)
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

struct FilesState {
    context: Option<Id>,
    roots: Vec<TreeRoot>,
    /// Folders whose children are loaded. The worker always maintains the roots; an expanded
    /// folder is loaded when it is expanded and after every refresh, so a reread is never
    /// missed.
    children: HashMap<PathBuf, Vec<Entry>>,
    expanded: HashSet<PathBuf>,
    filter: String,
    hits: Vec<FilterHit>,

    selected: Option<PathBuf>,
    recent: bool,
    row_menu: Option<PathBuf>,
    workspace_menu: bool,
    workspace_scripts: Option<Vec<String>>,
    tree_rows: Option<Arc<[Row]>>,
    rows_recent: bool,
    /// A listed folder held more entries than the tab shows.
    truncated: bool,
    /// Set when the watched folders must be read on the next frame.
    requested: bool,

    /// Where a queued listing is stored; empty while nothing is running.
    slot: background::Slot<Listing>,
    /// A listing queued for a conversation that may have moved on.
    queued: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

#[derive(Debug)]
enum FileAction {
    OpenEditor(PathBuf),
    Reveal(PathBuf),
    OpenBrowser(String),
    OpenDefault(PathBuf),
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
            filter: String::new(),
            hits: Vec::new(),
            selected: None,
            recent: false,
            row_menu: None,
            workspace_menu: false,
            workspace_scripts: None,
            tree_rows: None,
            rows_recent: false,
            truncated: false,
            requested: true,
            slot: background::Slot::empty(),
            queued: None,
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
        if let Some(queued) = &self.queued {
            queued.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        *self = Self {
            recent: self.recent,
            ..Default::default()
        };
        self.requested = true;
    }

    /// Every expanded folder is due, including one that has never been listed. Search starts
    /// only at the actual roots, not again at every expanded descendant.
    fn request(&mut self, queue: &mut background::Queue) {
        if let Some(previous) = self.queued.take() {
            previous.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let root_count = self.roots.len();
        let folders: Vec<PathBuf> = self
            .roots
            .iter()
            .map(|root| root.path.clone())
            .chain(self.expanded.iter().cloned())
            .collect();
        let query = self.filter.trim().to_lowercase();
        let searching = !query.is_empty();
        let land = self.slot.fill();
        self.queued = Some(queue.push_cancellable(Box::new(move || {
            let mut truncated = false;
            let listed: Vec<(PathBuf, Vec<Entry>)> = folders
                .into_iter()
                .map(|folder| {
                    let (entries, more) = list_folder(&folder);
                    truncated |= more;
                    (folder, entries)
                })
                .collect();
            let hits = searching.then(|| walk(&listed[..root_count], &query));
            land(Listing {
                listed,
                query: searching.then_some(query),
                hits,
                truncated,
            });
        })));
    }

    /// Publish the listing the worker stored, if one arrived. Called once per frame first.
    fn collect(&mut self) {
        let Some(listing) = self.slot.take() else {
            return;
        };
        self.queued = None;
        self.tree_rows = None;
        self.truncated = listing.truncated;
        self.children.clear();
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
        let rows = Arc::from(self.build_rows());
        self.tree_rows = Some(Arc::clone(&rows));
        rows
    }

    /// Rows from the loaded listings: the filter's matches, or the tree. Absent listings
    /// contribute nothing; the worker is fetching them.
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
        let expanded = entry.is_dir && self.expanded.contains(&entry.path);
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

    fn update_workspace_scripts(&mut self, open: bool) {
        if !open {
            self.workspace_scripts = None;
        } else if self.workspace_scripts.is_none() {
            let root = self
                .roots
                .iter()
                .find(|root| root.label == "Working folder")
                .or_else(|| self.roots.first());
            self.workspace_scripts = Some(root.map(|root| project_scripts(&root.path)).unwrap_or_default());
        }
    }

    /// Expand or collapse a folder. Expanding one that was never read asks the worker for it;
    /// collapsing keeps its listing, which the next refresh rereads anyway.
    fn toggle_folder(&mut self, path: PathBuf) {
        self.tree_rows = None;
        if self.expanded.remove(&path) {
            return;
        }
        if !self.children.contains_key(&path) {
            self.requested = true;
        }
        self.expanded.insert(path);
    }

    /// The filter text changed. The hits are recomputed from the folder listing, which the worker
    /// rereads, so a result never outlives the filesystem snapshot it was found in.
    fn refresh_filter(&mut self) {
        self.tree_rows = None;
        // The previous query's matches say nothing about this one; never paint them under it.
        self.hits.clear();
        if self.filter.trim().is_empty() {
            if let Some(queued) = self.queued.take() {
                queued.store(true, std::sync::atomic::Ordering::Relaxed);
                self.slot = background::Slot::empty();
                self.requested = true;
            }
            return;
        }
        // The tree only holds loaded folders; a filter searches the whole folder.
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

fn list_dir(path: &Path) -> Vec<Entry> {
    list_folder(path).0
}

/// One folder's entries and whether the listing stopped at the tab's entry cap.
fn list_folder(path: &Path) -> (Vec<Entry>, bool) {
    let mut out = Vec::new();
    let Ok(read) = std::fs::read_dir(path) else {
        return (out, false);
    };
    let mut truncated = false;
    for entry in read.flatten() {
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
        let metadata = entry.metadata().ok();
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
    listed: Vec<(PathBuf, Vec<Entry>)>,
    /// The query `hits` was walked for, so a listing that lands late is matched to the filter.
    query: Option<String>,
    hits: Option<Vec<FilterHit>>,
    /// A folder held more entries than the tab shows, so it also reports sizes offscreen.
    truncated: bool,
}

/// The filter walk: every file under the listed roots whose relative path contains `query`,
/// bounded by [`MAX_FILTER_VISITS`] entries and [`MAX_FILTER_MATCHES`] hits. Roots are searched
/// last to first, as the tab has always listed session data before the working folder.
fn walk(listed: &[(PathBuf, Vec<Entry>)], query: &str) -> Vec<FilterHit> {
    let mut hits = Vec::new();
    let mut visits = 0usize;
    for (index, (root, _)) in listed.iter().enumerate().rev() {
        let mut pending = vec![root.clone()];
        while let Some(folder) = pending.pop() {
            let loaded;
            let entries = if &folder == root {
                &listed[index].1
            } else {
                loaded = list_dir(&folder);
                &loaded
            };
            for entry in entries {
                if visits >= MAX_FILTER_VISITS || hits.len() >= MAX_FILTER_MATCHES {
                    return hits;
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
    state.activate(context, engine, cwd);
    draw_terminal_shell(ui, state, dark, palette, icons, language);
}

fn draw_terminal_shell(
    ui: &mut Ui,
    state: &mut TerminalState,
    dark: bool,
    palette: Palette,
    icons: &mut barehand_ui::icons::IconCache,
    language: Language,
) {
    if let Some(error) = &state.error {
        let error = error.clone();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(18.0);
            ui.label(egui::RichText::new(error).color(palette.red));
        });
        ui.add_space(6.0);
    }
    let Some(session) = state.active_shell_mut() else {
        empty_tab(
            ui,
            icons,
            palette,
            "terminal",
            t(language, "Shell", "Shell"),
            t(
                language,
                "No usable PowerShell interpreter is found.",
                "未找到可用的 PowerShell 解释器。",
            ),
        );
        return;
    };
    let mut pty = SharedPty {
        pty: Arc::clone(&session.pty),
        bridge: Arc::clone(&session.bridge),
    };
    let mut io = Io {
        pty: &mut pty,
        dark,
        reduced: Reduced::No,
        read_limit: FRAME_BYTES,
        on_copy: None,
        caret_blink: None,
        open_links: false,
        open_needs_mod: true,
    };
    let outcome = barehand_terminal::draw(ui, &mut session.term, &mut session.dock, &mut io);
    state.focused = outcome.focused;
}

/// Draw the drawer, update its state, and apply file actions that need the app's notification
/// path after the drawer's borrows have ended.
pub(super) fn draw(app: &mut App, ui: &mut Ui, rect: Rect, tabs_right: f32) {
    app.preview_context();
    let language = app.cfg.language;
    let preview_interactive = !app.preview_blocked();
    let cwd = app
        .current_working_directory()
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from);
    let session = app
        .view_session
        .as_deref()
        .and_then(|id| app.paths.session_dir(id).ok());
    let worktrees_root = app.paths.root().join("worktrees");
    let context_window = app.current_model().and_then(|choice| choice.model.context_window);
    let in_use = &app.sessions;
    let mutating_files = app.file_operation_busy();
    // A file link or the activity view's transcript opens through the shell on this frame; the
    // request is taken before the drawer's fields are borrowed.
    let mut pending: Option<FileAction> = app.workbench.take_pending_open_action();
    app.workbench.files.set_context(cwd.as_deref(), session.as_deref());
    let mut git_outcome: Option<crate::gui::git_panel::GitOutcome> = None;
    let App {
        workbench,
        icons,
        cfg,
        palette,
        engine,
        view_items: _,
        live: _,
        view_session,
        dark,
        preview_surface,
        preview_host_error,
        ..
    } = app;
    let palette = *palette;
    let dark = *dark;
    let engine = engine.as_ref();
    let mode = ScriptCategory::PowerShell;
    let context = format!("{cwd:?}|{view_session:?}");
    // The views' own reads, and the worker's answers to the last frame's reads.
    workbench.begin_frame(session.as_deref(), cwd.as_deref(), language);
    // Preview is no longer a permanent page: it exists only while a browser tab is selected.
    if workbench.tab == Tab::Preview && !workbench.preview.has_tabs() {
        let fallback = workbench.last_page;
        workbench.activate(fallback);
    }
    // Every background shell must keep draining or a child blocked on a terminal query freezes.
    if workbench.tab == Tab::Shell {
        workbench.terminal.pump_hidden(&context);
    } else {
        workbench.terminal.focused = false;
        workbench.terminal.pump_all();
    }
    // Draw the drawer in the normal UI layer, after the title bar. An `Area` here creates an
    // invisible click/hover surface over the title bar; that interaction used to swallow the
    // window controls, the six tabs' clicks and the header drag. A plain scope only registers
    // the widgets that are actually drawn.
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        ui.set_min_size(rect.size());
        ui.set_max_size(rect.size());
        let painter = ui.painter().clone();
        let tabs = Rect::from_min_max(rect.min, Pos2::new(tabs_right, rect.top() + HEADER));
        let body = Rect::from_min_max(Pos2::new(rect.left() + 1.0, rect.top() + HEADER), rect.max);
        painter.rect_filled(tabs, 0.0, palette.bg);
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
        draw_selector(ui, workbench, icons, palette, tabs, language);
        ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
            if workbench.tab == Tab::Shell {
                draw_terminal(
                    ui,
                    &mut workbench.terminal,
                    TerminalTarget {
                        context: &context,
                        engine,
                        cwd: cwd.as_deref(),
                    },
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
                    preview_host_error.as_deref(),
                    preview_interactive,
                );
                *preview_surface = output.surface;
                if output.terminal {
                    workbench.tab = Tab::Shell;
                }
                if let Some(url) = output.external {
                    pending = Some(FileAction::OpenBrowser(url));
                }
            } else if workbench.tab == Tab::Files {
                // The tree has its own viewport. An enclosing vertical scroll area gives
                // it infinite height, defeating row virtualization and scrolling the filter.
                ui.add_space(12.0);
                pending = draw_files(
                    ui,
                    &mut FilesView {
                        files: &mut workbench.files,
                        icons: &mut *icons,
                        cfg,
                        palette,
                        mode,
                    },
                );
            } else {
                ScrollArea::vertical()
                    .id_salt(workbench.scroll_id(cwd.as_deref(), session.as_deref()))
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
                                    session.as_deref(),
                                    cwd.as_deref(),
                                    icons,
                                    palette,
                                    language,
                                );
                            }
                            Tab::Context => crate::gui::context_view::draw(
                                ui,
                                icons,
                                &mut workbench.context,
                                session.as_deref(),
                                context_window,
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
                                    crate::gui::git_panel::GitScope {
                                        cwd: cwd.as_deref(),
                                        worktrees_root: &worktrees_root,
                                        in_use,
                                    },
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
        });
    });

    // A branch the panel switched invalidates the shared probe; the header chip notices the
    // generation and asks for it again on its own.
    let _ = app.workbench.git.take_branch_changed();

    if let Some(action) = pending {
        match action {
            FileAction::OpenEditor(path) => {
                let program = app.cfg.editor.as_str();
                match barehand_platform::system::open_with(program, &path) {
                    Ok(_) => app.notify(
                        format!("Opening {} in {}", path.display(), editor_name(&app.cfg.editor)),
                        4.0,
                        None,
                    ),
                    Err(error) => app.notify(format!("Could not open {}: {error}", path.display()), 5.0, None),
                }
            }
            FileAction::Reveal(path) => {
                if let Err(error) = barehand_platform::system::reveal_path(&path) {
                    app.notify(format!("Could not reveal {}: {error}", path.display()), 5.0, None);
                }
            }
            FileAction::OpenBrowser(url) => {
                if let Err(error) = barehand_platform::system::open_url(&url) {
                    app.notify(
                        match app.cfg.language {
                            barehand_core::config::Language::Chinese => {
                                format!("无法打开浏览器：{error}")
                            }
                            barehand_core::config::Language::English => {
                                format!("Could not open the browser: {error}")
                            }
                        },
                        5.0,
                        None,
                    );
                }
            }
            FileAction::OpenDefault(path) => {
                if let Err(error) = barehand_platform::system::open_path(&path) {
                    app.notify(format!("Could not open {}: {error}", path.display()), 5.0, None);
                }
            }
            FileAction::SaveCopy(path) => match save_copy(&path) {
                Ok(Some(destination)) => app.notify(format!("Saved a copy to {}", destination.display()), 4.0, None),
                Ok(None) => {}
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
                app.workbench.tab = tab;
                app.workbench.activate(tab);
            }
            FileAction::RunScript(command) => {
                if let Some(cwd) = cwd.as_deref() {
                    let engine = app.engine.clone();
                    app.workbench
                        .run_project_script(&command, &context, engine.as_ref(), cwd);
                } else {
                    app.workbench.tab = Tab::Shell;
                    app.workbench
                        .terminal_error("This conversation has no working folder for project scripts.".to_owned());
                }
            }
        }
    }

    if let Some(crate::gui::git_panel::GitOutcome::OpenProject(path)) = git_outcome {
        app.open_project_path(path);
    }
}

fn editor_name(value: &str) -> &'static str {
    match value {
        "code" => "Visual Studio Code",
        "cursor" => "Cursor",
        "windsurf" => "Windsurf",
        "zed" => "Zed",
        _ => "the editor",
    }
}

fn save_copy(path: &Path) -> Result<Option<PathBuf>, String> {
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
    std::fs::copy(path, &destination).map_err(|error| format!("The file could not be copied: {error}"))?;
    Ok(Some(destination))
}

const SELECTOR_WIDTH: f32 = 236.0;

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

#[derive(Clone, Copy)]
enum SelectorAction {
    Page(Tab),
    Tab(usize),
    Close(usize),
    NewTab,
}

/// The Workbench's one selector. It replaces both the old tab strip and Preview's private tab
/// strip: the five permanent pages always lead, then the browser tabs (none at launch), and a
/// `New tab` row closes the list. Its chip and menu intentionally share the header branch
/// selector's height, radius, icon inset and 300-px menu geometry.
fn draw_selector(
    ui: &mut Ui,
    workbench: &mut Workbench,
    icons: &mut barehand_ui::icons::IconCache,
    palette: Palette,
    rect: Rect,
    language: Language,
) {
    let ctx = ui.ctx().clone();
    let painter = ui.painter().clone();
    let available = (rect.width() - 12.0).max(0.0);
    let width = SELECTOR_WIDTH.min(available);
    let y = rect.top() + (HEADER - 28.0) * 0.5;
    let chip_rect = Rect::from_min_size(Pos2::new(rect.left() + 12.0, y), Vec2::new(width, 28.0));
    workbench.selector_rect = Some(chip_rect);

    let (current_label, current_favicon, current_icon) = if workbench.tab == Tab::Preview {
        let label = workbench
            .preview
            .selected_label(language)
            .unwrap_or_else(|| t(language, "New tab", "新标签页").to_owned());
        (label, workbench.preview.selected_favicon(), "globe")
    } else {
        (
            page_label(workbench.tab, language).to_owned(),
            None,
            page_icon(workbench.tab),
        )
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
    let icon_color = if workbench.tab_menu { palette.ink } else { palette.muted };
    let icon_rect = Rect::from_center_size(
        Pos2::new(chip_rect.left() + 15.0, chip_rect.center().y),
        Vec2::splat(14.0),
    );
    if let Some(texture) = current_favicon {
        paint_favicon(&painter, icon_rect, &texture);
    } else {
        icons.paint_optical(&ctx, &painter, current_icon, icon_rect, icon_color);
    }
    let label = truncated_line(
        &ctx,
        &current_label,
        FontId::new(12.0, fonts::regular()),
        palette.soft,
        (chip_rect.width() - 46.0).max(0.0),
    );
    widgets::paint_galley_midline_centered(&painter, chip_rect.left() + 27.0, chip_rect.center().y, label);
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
        .inset(7.0),
        open,
        palette,
        |ui| {
        let browser_tabs = workbench.preview.selector_tabs(language);
                ui.spacing_mut().item_spacing.y = 0.0;
                egui::ScrollArea::vertical()
                    .id_salt("workbench-selector-list")
                    .max_height(360.0)
                    .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                    .show(ui, |ui| {
                        for (page, label_en, label_zh, icon) in PAGES {
                            let label = t(language, label_en, label_zh);
                            if let Some(row_action) = selector_row(
                                ui,
                                icons,
                                &ctx,
                                palette,
                                Id::unique(("workbench-page", label)),
                                Some(icon),
                                None,
                                label,
                                language,
                                SelectorAction::Page(page),
                                workbench.tab == page,
                                None,
                            ) {
                                action = Some(row_action);
                            }
                        }
                        if !browser_tabs.is_empty() {
                            ui.add_space(4.0);
                            ui.separator();
                            ui.add_space(4.0);
                            for tab in &browser_tabs {
                                if let Some(row_action) = selector_row(
                                    ui,
                                    icons,
                                    &ctx,
                                    palette,
                                    Id::unique(("workbench-browser-tab", tab.index)),
                                    None,
                                    tab.favicon.as_ref(),
                                    &tab.label,
                                    language,
                                    SelectorAction::Tab(tab.index),
                                    tab.selected && workbench.tab == Tab::Preview,
                                    Some(tab.index),
                                ) {
                                    action = Some(row_action);
                                }
                            }
                        }
                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);
                        if let Some(row_action) = selector_row(
                            ui,
                            icons,
                            &ctx,
                            palette,
                            Id::unique("workbench-new-tab"),
                            Some("plus"),
                            None,
                            t(language, "New tab", "新标签页"),
                            language,
                            SelectorAction::NewTab,
                            false,
                            None,
                        ) {
                            action = Some(row_action);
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
            workbench.tab = Tab::Preview;
            workbench.tab_menu = false;
        }
        Some(SelectorAction::Close(index)) => {
            workbench.preview.close_tab(index);
            if !workbench.preview.has_tabs() && workbench.tab == Tab::Preview {
                let fallback = workbench.last_page;
                select_tab(workbench, fallback);
                workbench.tab_menu = false;
            }
        }
        Some(SelectorAction::NewTab) => {
            workbench.tab = Tab::Preview;
            workbench.tab_menu = false;
        }
        None => {}
    }
    response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(t(
        language,
        "Choose a page or browser tab",
        "选择页面或浏览器标签页",
    ));
}

/// One selector row. Pages use the shared dropdown row (with a check mark); browser tabs keep
/// their favicon and close affordance so row and close hit boxes never overlap.
#[allow(clippy::too_many_arguments)]
fn selector_row(
    ui: &mut Ui,
    icons: &mut barehand_ui::icons::IconCache,
    ctx: &egui::Context,
    palette: Palette,
    id: Id,
    icon: Option<&str>,
    favicon: Option<&egui::TextureHandle>,
    label: &str,
    language: Language,
    action: SelectorAction,
    selected: bool,
    close: Option<usize>,
) -> Option<SelectorAction> {
    if close.is_none() {
        return crate::gui::dropdown::option_row(ui, id.with("select"), label, selected, false, true, icon, Some(icons), palette)
            .clicked()
            .then_some(action);
    }
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::hover());
    let close_rect =
        close.map(|_| Rect::from_center_size(Pos2::new(rect.right() - 15.0, rect.center().y), Vec2::splat(22.0)));
    let select_rect = close_rect.map_or(rect, |close| {
        Rect::from_min_max(rect.min, Pos2::new(close.left(), rect.bottom()))
    });
    let response = ui.interact(select_rect, id.with("select"), Sense::click());
    let mut out = None;
    if selected {
        wash(ui.painter(), rect, 6.0, palette.press);
    } else if response.hovered() || response.has_focus() {
        wash(ui.painter(), rect, 6.0, palette.hover);
    }
    let icon_rect = Rect::from_center_size(Pos2::new(rect.left() + 15.0, rect.center().y), Vec2::splat(14.0));
    if let Some(texture) = favicon {
        paint_favicon(ui.painter(), icon_rect, texture);
    } else if let Some(icon) = icon {
        icons.paint_optical(
            ctx,
            ui.painter(),
            icon,
            icon_rect,
            if selected { palette.ink } else { palette.muted },
        );
    }
    let text_left = rect.left() + 28.0;
    let text_right = close_rect.map_or(rect.right() - 8.0, |close| close.left() - 4.0);
    let family = if selected {
        fonts::named(fonts::SEMIBOLD)
    } else {
        fonts::regular()
    };
    let galley = truncated_line(
        ctx,
        label,
        FontId::new(12.0, family),
        if selected { palette.ink } else { palette.soft },
        (text_right - text_left).max(0.0),
    );
    widgets::paint_galley_midline_centered(ui.painter(), text_left, rect.center().y, galley);
    if response.clicked() {
        out = Some(action);
    }
    if let Some(index) = close
        && let Some(close_rect) = close_rect
    {
        let close_response = ui.interact(close_rect, id.with("close"), Sense::click());
        let close_color = widgets::paint_button(ui, close_rect, &close_response, ButtonKind::Quiet, palette);
        icons.paint(
            ctx,
            ui.painter(),
            "close",
            Rect::from_center_size(close_rect.center(), Vec2::splat(12.0)),
            close_color,
        );
        if close_response.clicked() {
            out = Some(SelectorAction::Close(index));
        }
        close_response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(t(language, "Close tab", "关闭标签页"));
    }
    response.on_hover_cursor(CursorIcon::PointingHand);
    out
}

fn paint_favicon(painter: &egui::Painter, rect: Rect, texture: &egui::TextureHandle) {
    let size = texture.size_vec2();
    if size.x <= 0.0 || size.y <= 0.0 {
        return;
    }
    let scale = (rect.width() / size.x).min(rect.height() / size.y);
    let fitted = Rect::from_center_size(rect.center(), size * scale);
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    painter.add(egui::Shape::image(texture.id(), fitted, uv, Color32::WHITE));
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
#[allow(clippy::too_many_arguments)]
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
        false,
        true,
        Some(icon),
        Some(icons),
        palette,
    )
    .clicked()
}

/// A small section heading inside a popup. The popup frame already supplies the horizontal inset;
/// this adds the vertical rhythm the plain `ui.label` calls were missing.
fn menu_section_label(ui: &mut Ui, label: &str, palette: Palette) {
    crate::gui::dropdown::section_label(ui, label, palette);
}

fn draw_workspace_menu(
    ui: &mut Ui,
    files: &mut FilesState,
    icons: &mut barehand_ui::icons::IconCache,
    palette: Palette,
    _mode: ScriptCategory,
    language: Language,
) -> Option<FileAction> {
    let ctx = ui.ctx().clone();
    let root = files
        .roots
        .iter()
        .find(|root| root.label == "Working folder")
        .or_else(|| files.roots.first())
        .map(|root| (root.label, root.path.clone()));
    let mut open = files.workspace_menu;
    let mut action: Option<FileAction> = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(18.0);
        let label = t(language, "Workspace", "工作区");
        let width = (ui.available_width() - 18.0).max(label_text_width(ui, label, 12.0) + 36.0);
        let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::click());
        if response.hovered() {
            wash(&ui.painter().clone(), rect, 6.0, palette.hover);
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
            Rect::from_center_size(Pos2::new(rect.right() - 14.0, rect.center().y), Vec2::splat(14.0)),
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
            .inset(6.0),
            open,
            palette,
            |ui| {
                egui::ScrollArea::vertical()
                    .max_height(330.0)
                    .auto_shrink([false, true])
                    .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                    .show(ui, |ui| {
                if let Some((label, path)) = &root {
                    // Give the folder title and its path their own inset on top of the popup
                    // padding; the rows below keep their full-width hit targets.
                    egui::Frame::new()
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(match *label {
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
                ui.add_space(3.0);
                ui.separator();
                ui.add_space(3.0);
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
                ui.add_space(3.0);
                ui.separator();
                ui.add_space(3.0);
                if let Some((_, path)) = &root {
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
                    let scripts = files.workspace_scripts.as_deref().unwrap_or_default();
                    if !scripts.is_empty() {
                        menu_section_label(ui, t(language, "Project scripts", "项目脚本"), palette);
                        for name in scripts {
                            let run_label = match language {
                                Language::Chinese => format!("运行 {name}"),
                                Language::English => format!("Run {name}"),
                            };
                            if menu_item(ui, icons, "play", &run_label, palette) {
                                action = Some(FileAction::RunScript(project_command(path, name)));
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
        files.update_workspace_scripts(open);
    });
    files.workspace_menu = open;
    if !open {
        files.update_workspace_scripts(false);
    }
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
        .filter(|(_, value)| value.is_string())
        .map(|(name, _)| name.clone())
        .take(MAX_PROJECT_SCRIPTS)
        .collect()
}

fn read_package_json(root: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(root.join("package.json")).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).ok()
}

fn project_command(root: &Path, script: &str) -> String {
    let manager = if root.join("pnpm-lock.yaml").exists() {
        "pnpm"
    } else if root.join("yarn.lock").exists() {
        "yarn"
    } else if root.join("bun.lockb").exists() || root.join("bun.lock").exists() {
        "bun"
    } else {
        "npm"
    };
    let name = serde_json::to_string(script).unwrap_or_else(|_| "\"\"".to_owned());
    format!("{manager} run {name}")
}

/// The shared state a file-browser view paints from.
struct FilesView<'a> {
    files: &'a mut FilesState,
    icons: &'a mut barehand_ui::icons::IconCache,
    cfg: &'a barehand_core::config::Config,
    palette: Palette,
    mode: ScriptCategory,
}

fn draw_files(ui: &mut Ui, view: &mut FilesView) -> Option<FileAction> {
    draw_tree(ui, view.files, view.icons, view.palette, view.mode, view.cfg.language)
}

fn draw_tree(
    ui: &mut Ui,
    files: &mut FilesState,
    icons: &mut barehand_ui::icons::IconCache,
    palette: Palette,
    mode: ScriptCategory,
    language: Language,
) -> Option<FileAction> {
    let ctx = ui.ctx().clone();
    let width = (ui.available_width() - 36.0).max(120.0);
    if let Some(action) = draw_workspace_menu(ui, files, icons, palette, mode, language) {
        return Some(action);
    }
    // The list owns 18px outer margins on both sides. Keep that footprint while using the shared
    // filled, 10-radius input treatment instead of hand-painting a second style.
    let filter_width = (ui.available_width() - 36.0).max(40.0);
    ui.add_space(6.0);
    // The filter only makes sense when there is a working folder to filter. Sessions with no
    // folder (or only their own data folder) show the empty state without an orphaned input.
    let has_working_folder = files.roots.iter().any(|root| root.label == "Working folder");
    if has_working_folder {
        // The field is placed with an exact rect, like the Preview address field: a wrapping
        // horizontal layout lets a TextEdit row grow taller than its field paint.
        let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), WORKBENCH_FIELD_HEIGHT), Sense::hover());
        let field = Rect::from_min_size(
            Pos2::new(row.left() + 18.0, row.top()),
            Vec2::new(filter_width, WORKBENCH_FIELD_HEIGHT),
        );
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
        if response.has_focus() {
            painter.rect_stroke(
                field,
                f32::from(WORKBENCH_FIELD_RADIUS),
                Stroke::new(1.0, palette.accent),
                StrokeKind::Inside,
            );
        }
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
    let rows = files.rows();
    let rows_empty = rows.is_empty();
    // There are at most two contiguous sections (workspace and session). Account for
    // each header as a real line so screen and scroll coordinates use the same pitch.
    let split = rows
        .first()
        .map_or(0, |first| rows.partition_point(|row| row.root == first.root));
    let second_header = (split < rows.len()).then_some(split + 1);
    let total = rows.len() + usize::from(!rows_empty) + usize::from(second_header.is_some());
    let mut toggle: Option<PathBuf> = None;
    let mut early_action: Option<FileAction> = None;
    // The tree is the whole tab, so it uses the drawer's remaining height instead of stopping at
    // 40% of the window and leaving dead space underneath.
    let tree_max =
        (ui.available_height() - if files.truncated && !filter_active { 64.0 } else { 8.0 }).max(TREE_ROW_HEIGHT);
    let tree_frame = egui::Frame::new()
        .inner_margin(egui::Margin::ZERO)
        .outer_margin(egui::Margin {
            left: 12,
            right: 12,
            top: 0,
            bottom: 0,
        });
    let _ = tree_frame.show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = TREE_ROW_GAP;
        egui::ScrollArea::vertical()
            .id_salt(("workbench-tree", &files.context))
            .max_height(tree_max)
            .auto_shrink([false, true])
            .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
            .show_rows(ui, TREE_ROW_HEIGHT, total, |ui, visible| {
                for line in visible {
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
                                width,
                                Some(16.0),
                            );
                            let (rect, _) = ui
                                .allocate_exact_size(Vec2::new(ui.available_width(), TREE_ROW_HEIGHT), Sense::hover());
                            paint_galley(
                                &ui.painter().clone(),
                                barehand_ui::widgets::text_band_centered_top(
                                    &label,
                                    rect.left() + 4.0,
                                    rect.center().y,
                                ),
                                label,
                            );
                        }
                        continue;
                    }
                    let row = &rows[line - 1 - usize::from(second_header.is_some_and(|at| line > at))];
                    let indent = (4.0 + row.depth as f32 * 14.0).min((ui.available_width() - 164.0).max(4.0));
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::new(ui.available_width(), TREE_ROW_HEIGHT), Sense::hover());
                    let response = ui.interact(rect, ui.make_persistent_id(("file-row", &row.path)), Sense::click());
                    let painter = ui.painter().clone();
                    let selected = files.selected.as_deref() == Some(row.path.as_path());
                    widgets::paint_row(ui, rect, &response, selected, palette);
                    let y_center = rect.center().y;
                    if row.is_dir && !filter_active {
                        widgets::disclosure(
                            ui,
                            &painter,
                            response.id.with(&row.path),
                            Pos2::new(rect.left() + indent + 7.0, y_center),
                            row.expanded,
                            palette.faint,
                        );
                    }
                    let icon = if row.is_dir { "folder" } else { "file" };
                    icons.paint_optical(
                        &ctx,
                        &painter,
                        icon,
                        Rect::from_center_size(Pos2::new(rect.left() + indent + 22.0, y_center), Vec2::splat(15.0)),
                        if row.is_dir { palette.violet } else { palette.muted },
                    );
                    let name_x = rect.left() + indent + 34.0;
                    let mut name_right = rect.right() - 34.0;
                    // A listing cut at the entry cap has no size or age per file; the row shows
                    // the name only, as it always did.
                    if !filter_active && !row.is_dir && !files.truncated {
                        let meta = if recent {
                            relative_age(row.modified)
                        } else {
                            human_size(row.size)
                        };
                        let meta_galley =
                            truncated_line(&ctx, &meta, FontId::new(11.0, fonts::regular()), palette.faint, 64.0);
                        name_right -= meta_galley.size().x + 10.0;
                        widgets::paint_galley_midline_centered(
                            &painter,
                            rect.right() - meta_galley.size().x - 34.0,
                            y_center,
                            meta_galley,
                        );
                    }
                    let max_name = (name_right - name_x).max(0.0);
                    let galley = truncated_line(
                        &ctx,
                        &row.name,
                        FontId::new(13.0, fonts::regular()),
                        palette.ink,
                        max_name,
                    );
                    widgets::paint_galley_midline_centered(&painter, name_x, y_center, galley);
                    let kebab_rect = Rect::from_min_size(
                        Pos2::new(rect.right() - 26.0, rect.top()),
                        Vec2::new(22.0, TREE_ROW_HEIGHT),
                    );
                    let kebab_response = ui.interact(
                        kebab_rect,
                        Id::unique(("workbench-row-menu", &row.path)),
                        Sense::click(),
                    );
                    let mut menu_open = files.row_menu.as_deref() == Some(row.path.as_path());
                    if kebab_response.clicked() {
                        menu_open = !menu_open;
                    }
                    if response.secondary_clicked() {
                        menu_open = true;
                    }
                    if response.hovered() || menu_open || selected {
                        if kebab_response.hovered() {
                            wash(&painter, kebab_rect, 5.0, palette.hover);
                        }
                        icons.paint(
                            &ctx,
                            &painter,
                            "moreVertical",
                            Rect::from_center_size(kebab_rect.center(), Vec2::splat(14.0)),
                            if menu_open { palette.ink } else { palette.muted },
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
                        .inset(5.0),
                        menu_open,
                        palette,
                        |ui| {
                                if menu_item(ui, icons, "external", t(language, "Open", "打开"), palette) {
                                    menu_action = Some(FileAction::OpenDefault(row.path.clone()));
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
                                    && menu_item(ui, icons, "down", t(language, "Save a copy…", "保存副本…"), palette)
                                {
                                    menu_action = Some(FileAction::SaveCopy(row.path.clone()));
                                    close_menu = true;
                                }
                                ui.add_space(3.0);
                                ui.separator();
                                ui.add_space(3.0);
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
                        break;
                    }
                    let clicked = response.clicked() && !kebab_response.clicked();
                    let double_clicked = response.double_clicked() && !kebab_response.clicked();
                    response
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(&row.name);
                    kebab_response.on_hover_cursor(CursorIcon::PointingHand);
                    match row_action(row.is_dir, filter_active, clicked, double_clicked) {
                        RowAction::None => {}
                        RowAction::Select => files.selected = Some(row.path.clone()),
                        RowAction::ToggleFolder => toggle = Some(row.path.clone()),
                        RowAction::OpenDefault => {
                            files.selected = Some(row.path.clone());
                            early_action = Some(FileAction::OpenDefault(row.path.clone()));
                            break;
                        }
                    }
                }
            });
        if files.truncated && !filter_active {
            // A folder was cut at the listing cap; its rows show names only, so say why.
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
                    key: egui::Key::A, physical_key: None, pressed: true, repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                });
            }
            let mut output = ctx.run_ui(input, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(180.0);
                    let parent = ui.clip_rect();
                    if focus { ui.memory_mut(|m| m.request_focus(id)); }
                    let edit = egui::TextEdit::singleline(&mut text).id(id).desired_width(120.0).show(ui);
                    slot = edit.text_clip_rect.intersect(parent);
                    assert!(edit.galley.size().x > slot.width() * 10.0);
                    assert_eq!(ui.clip_rect(), parent);
                });
            });
            let mut count = 0;
            for shape in &output.shapes {
                if let egui::Shape::Text(t) = &shape.shape && t.galley.text() == text {
                    assert!(slot.contains_rect(shape.clip_rect), "{:?} outside {slot:?}", shape.clip_rect);
                    count += 1;
                }
            }
            assert!(count > usize::from(select), "focus={focus}, select={select}, layers={count}");
            output.textures_delta.clear();
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("barehand-workbench-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn workspace_script_snapshot_survives_repaint_and_expires_on_close() {
        let mut files = FilesState::default();
        files.update_workspace_scripts(true);
        assert!(files.workspace_scripts.as_ref().unwrap().is_empty());
        files.workspace_scripts = Some(vec!["fixture".into()]);
        let snapshot = files.workspace_scripts.as_ref().unwrap().as_ptr();
        files.update_workspace_scripts(true);
        assert_eq!(snapshot, files.workspace_scripts.as_ref().unwrap().as_ptr());
        files.update_workspace_scripts(false);
        assert!(files.workspace_scripts.is_none());
        files.update_workspace_scripts(true);
        assert!(files.workspace_scripts.as_ref().unwrap().is_empty());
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
    fn listed(root: &Path) -> Vec<(PathBuf, Vec<Entry>)> {
        vec![(root.to_path_buf(), list_dir(root))]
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
        let hits = walk(&listed(&root), "main");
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
            listed: listed(&root),
            query: Some("main".into()),
            hits: Some(walk(&listed(&root), "main")),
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
            listed: listed(&root),
            query: Some("main".into()),
            hits: Some(walk(&listed(&root), "main")),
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
        workbench.begin_frame(None, None, Language::English);
        assert!(workbench.git.needs_refresh, "a hidden drawer reads nothing");
        workbench.open = true;
        workbench.begin_frame(None, None, Language::English);
        assert!(
            workbench.git.needs_refresh,
            "opening Files does not queue Git ahead of it"
        );
        workbench.show_git();
        workbench.begin_frame(None, None, Language::English);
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
        files.update_workspace_scripts(true);
        assert_eq!(files.workspace_scripts.as_ref().unwrap(), &scripts);
        std::fs::remove_file(root.join("package.json")).unwrap();
        files.update_workspace_scripts(true);
        assert_eq!(files.workspace_scripts.as_ref().unwrap(), &scripts);
        files.update_workspace_scripts(false);
        files.update_workspace_scripts(true);
        assert!(files.workspace_scripts.as_ref().unwrap().is_empty());
        std::fs::write(
            root.join("package.json"),
            "\u{feff}{\"scripts\":{\"start\":\"node index.js\"}}",
        )
        .unwrap();
        assert_eq!(project_scripts(&root), vec!["start"]);
        std::fs::write(root.join("package.json"), r#"{"scripts":{"test":"vitest"}}"#).unwrap();
        assert_eq!(project_command(&root, "test"), "npm run \"test\"");
        std::fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(project_command(&root, "test"), "pnpm run \"test\"");
        let _ = std::fs::remove_dir_all(root);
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
        let hits = walk(&listed(&root), "main");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].label.contains("main.rs"));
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
                draw_tree(
                    ui,
                    &mut files,
                    &mut icons,
                    Palette::dark(),
                    ScriptCategory::PowerShell,
                    Language::English,
                );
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
        // Files: a single click selects only; a double click is the only open path.
        assert_eq!(row_action(false, false, true, false), RowAction::Select);
        assert_eq!(row_action(false, true, true, false), RowAction::Select);
        assert_eq!(row_action(false, false, false, true), RowAction::OpenDefault);
        assert_eq!(row_action(false, true, true, true), RowAction::OpenDefault);
        // Folders: one click toggles, and even a double click never opens them through the shell.
        assert_eq!(row_action(true, false, true, false), RowAction::ToggleFolder);
        assert_eq!(row_action(true, false, true, true), RowAction::ToggleFolder);
        assert_eq!(row_action(true, true, true, false), RowAction::None);
        // No click, no action.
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

    fn text_center_y(shapes: &[egui::epaint::ClippedShape], label: &str) -> f32 {
        shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos.y + barehand_ui::widgets::midline_center(&text.galley))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no text shape for {label:?}"))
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
                draw_tree(
                    ui,
                    &mut files,
                    &mut icons,
                    Palette::dark(),
                    ScriptCategory::PowerShell,
                    Language::English,
                );
            },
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
                action = draw_tree(
                    ui,
                    files,
                    icons,
                    Palette::dark(),
                    ScriptCategory::PowerShell,
                    Language::English,
                );
            },
        );
        output.textures_delta.clear();
        (output.shapes, action)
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
                draw_tree(
                    ui,
                    &mut files,
                    &mut icons,
                    palette,
                    ScriptCategory::PowerShell,
                    Language::English,
                );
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
                let _ = preview::draw(ui, &mut state, &mut icons, palette, Language::English, None, false);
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
        state.activate("session-a", Some(&engine), &cwd);
        let a = state.shared_shell_for("session-a").expect("session a shell");
        state.activate("session-b", Some(&engine), &cwd);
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
}
