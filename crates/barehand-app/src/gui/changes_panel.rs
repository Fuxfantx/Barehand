//! The Changes tab: per-turn file checkpoints, their diffs, and "Undo these".
//!
//! The turn thread records the checkpoints (`barehand_snapshot::Store::commit_workdir`/`finish_turn`);
//! this panel reads the manifest, diffs a selected turn, and can preview/restore it with the safe merge
//! or overwrite policy. The reads run on the workbench's background worker, so a large manifest or a
//! big patch never holds a frame; confirmed restores run on a separate worker. A 20,000-turn session
//! keeps one `Entry` per row here — a label, two hashes and a time — not a patch per row.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::TryRecvError;

use barehand_core::config::Language;
use barehand_snapshot::{Entry, Layout, Patch, Policy, Restore, Store, patch, preview, restore};
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, ButtonKind, layout_text, paint_galley};
use egui::{Color32, Context, CursorIcon, FontId, Pos2, Rect, Sense, Ui, Vec2};

use crate::gui::background;
use crate::gui::changes_diff::{self, FileDiff};
use crate::gui::i18n::t;
use super::workbench_header;

/// Every list row (and its hover/selection wash) keeps the same 18 px inset as Git rows.
const CHANGES_LIST_INSET: f32 = 18.0;
/// The checkpoint row's labels keep their own 10 px inset inside the 18 px wash, so the title
/// and Turn label never touch the rounded hover/selection edge. Ten is the same inner inset the
/// expanded diff block uses, and less than the outer inset so the wash still reads as the row
/// boundary; the page heading and refresh control stay on the 18 px outer edge.
const CHANGES_ROW_INNER_INSET: f32 = 10.0;
/// The checkpoint rows and the footer actions need a little air between them.
const CHANGES_ACTIONS_GAP: f32 = 16.0;

/// "Turn 3" / "第 3 轮".
fn turn_text(language: Language, turn: u32) -> String {
    match language {
        Language::Chinese => format!("第 {turn} 轮"),
        Language::English => format!("Turn {turn}"),
    }
}

/// One Git, discovered once: opening a store reads its manifest, it never runs Git itself.
fn git() -> Result<barehand_snapshot::Git, String> {
    static GIT: OnceLock<Result<barehand_snapshot::Git, String>> = OnceLock::new();
    GIT.get_or_init(|| barehand_snapshot::Git::discover().map_err(|error| error.to_string()))
        .clone()
}

fn open_store(layout: Layout, workdir: &Path) -> Result<Store, String> {
    let mut store = Store::with_layout(layout, workdir, git()?);
    store.load().map_err(|error| error.to_string())?;
    Ok(store)
}

/// What the worker read: the checkpoint list, and the selected turn's patch when one is selected.
struct Readout {
    entries: Vec<Entry>,
    selected: Option<u32>,
    patch: Option<Patch>,
    /// The selected patch split into per-file sections, in the same order as `patch.files`.
    diffs: Vec<FileDiff>,
    error: Option<String>,
}

fn patch_fingerprint(patch: &str) -> (usize, u64) {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in patch.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (patch.len(), hash)
}

/// What a background preview answers: the plan plus the turn and policy it was computed for, so an
/// answer that was superseded while it ran (the person changed the policy or picked another turn)
/// can never be shown as the current plan.
struct PreviewOutcome {
    turn: u32,
    policy: Policy,
    result: Result<Restore, String>,
}

/// A preview running off the UI thread. Dropping it cancels its worker and ignores a late answer.
struct PendingPreview {
    turn: u32,
    policy: Policy,
    worker: background::Worker<PreviewOutcome>,
}

/// A receipt points back to the pre-write snapshot. It is only valid while the
/// selected path still matches the version just applied.
#[derive(Clone, Debug)]
struct FileAction {
    turn: Option<u32>,
    from: barehand_snapshot::SnapshotId,
    expected: barehand_snapshot::SnapshotId,
    path: String,
}

impl FileAction {
    fn apply(self, session: &Path, workdir: &Path) -> Result<Option<Self>, String> {
        let layout = Layout::for_session(session, workdir);
        let repo = layout.repo_dir.clone();
        barehand_snapshot::with_repo_io(&repo, || {
            let mut store = open_store(layout, workdir)?;
            if let Some(turn) = self.turn
                && !store
                    .manifest()
                    .entry(turn)
                    .is_some_and(|entry| entry.commit == self.from && entry.end.as_ref() == Some(&self.expected))
            {
                return Err("The checkpoint changed. Review the latest changes and try again.".into());
            }
            let (backup, changes) = barehand_snapshot::restore_paths(
                &mut store,
                &self.from,
                std::slice::from_ref(&self.path),
                Some(&self.expected),
            )
            .map_err(|error| error.to_string())?;
            Ok((self.turn.is_some() && !changes.is_empty()).then_some(Self {
                turn: None,
                from: backup,
                expected: self.from,
                path: self.path,
            }))
        })
    }
}

pub(crate) struct ChangesState {
    session: Option<PathBuf>,
    pub(crate) needs_refresh: bool,
    entries: Vec<Entry>,
    selected: Option<u32>,
    patch: Option<Patch>,
    diffs: Vec<FileDiff>,
    /// Fingerprint of the released patch, so reopening the same checkpoint keeps expanded files
    /// without retaining the patch and parsed diffs while the drawer is closed.
    released_patch: Option<(Option<u32>, usize, u64)>,
    error: Option<String>,
    policy: Policy,
    confirm: Option<u32>,
    plan: Option<Restore>,
    /// The preview currently being computed for `confirm`; `None` once its plan (or error) landed.
    preview: Option<PendingPreview>,
    result: Option<String>,
    /// Indices into `patch.files` whose per-file diff is expanded. Every file starts collapsed.
    expanded: HashSet<usize>,
    auto_confirm: bool,
    /// The working folder the last read was asked for.
    requested_for: Option<PathBuf>,
    /// Where a queued read stores its readout; empty while nothing is running.
    slot: background::Slot<Result<Readout, String>>,
    /// Pending single-file confirmation or recovery action, kept across redraws.
    file_action: Option<FileAction>,
    recoveries: std::collections::VecDeque<FileAction>,
    file_job: Option<PendingRestore>,
}

struct PendingRestore {
    session: PathBuf,
    workdir: PathBuf,
    path: Option<String>,
    worker: background::Worker<Result<Applied, String>>,
}

enum Applied {
    File(Option<FileAction>),
    Turn(String),
}

impl Default for ChangesState {
    fn default() -> Self {
        Self {
            session: None,
            needs_refresh: true,
            entries: Vec::new(),
            selected: None,
            patch: None,
            diffs: Vec::new(),
            released_patch: None,
            error: None,
            policy: Policy::Merge,
            confirm: None,
            plan: None,
            preview: None,
            result: None,
            expanded: HashSet::new(),
            auto_confirm: false,
            requested_for: None,
            slot: background::Slot::empty(),
            file_action: None,
            recoveries: Default::default(),
            file_job: None,
        }
    }
}

impl ChangesState {
    /// Mark the checkpoint list stale; the next frame reads it on the worker.
    pub(crate) fn request_refresh(&mut self) {
        self.needs_refresh = true;
    }

    /// Drop the selected patch and parsed file diffs while the drawer is closed. The checkpoint
    /// list, selection and expanded-file indices remain; the next open reloads the same checkpoint
    /// and knows not to collapse it.
    pub(crate) fn release_payloads(&mut self) {
        self.auto_confirm = false;
        let slot_had_result = self.slot.pending();
        let heavy = self.patch.is_some()
            || !self.diffs.is_empty()
            || self.plan.is_some()
            || self.confirm.is_some()
            || self.preview.is_some();
        if !slot_had_result && !heavy {
            return;
        }
        self.drop_queued_read();
        if let Some(patch) = self.patch.take() {
            let (len, hash) = patch_fingerprint(&patch.patch);
            self.released_patch = Some((self.selected, len, hash));
        }
        self.diffs.clear();
        self.plan = None;
        self.confirm = None;
        self.preview = None;
        self.result = None;
        self.file_action = None;
        self.needs_refresh = true;
    }

    /// Refresh and open the undo confirmation for the latest checkpoint.
    pub(crate) fn request_undo_latest(&mut self) {
        // Drop any older choice so the read the refresh queues resolves to the latest turn and the
        // confirmation that opens for it cannot be paired with a previously selected patch.
        self.drop_queued_read();
        self.clear();
        self.request_refresh();
        self.auto_confirm = true;
    }

    /// Point the tab at this conversation. Only a real change resets it.
    pub(crate) fn set_context(&mut self, session: Option<&Path>, workdir: Option<&Path>) {
        if session == self.session.as_deref() && workdir == self.requested_for.as_deref() {
            return;
        }
        // Bind the two paths as one key, before collecting results. Changing sessions in the
        // same working folder also changes snapshots.json and every pending confirmation.
        *self = Self {
            session: session.map(Path::to_owned),
            requested_for: workdir.map(Path::to_owned),
            policy: self.policy,
            file_job: self.file_job.take(),
            ..Default::default()
        };
    }

    /// Read the manifest and the patch of `selected` (the latest checkpoint when `None`).
    fn read(session: PathBuf, workdir: PathBuf, selected: Option<u32>) -> Readout {
        let layout = Layout::for_session(&session, &workdir);
        let repo = layout.repo_dir.clone();
        let outcome = barehand_snapshot::with_repo_io(&repo, || {
            let mut store = open_store(layout, &workdir)?;
            let entries = &store.manifest().entries;
            let turn = selected
                .filter(|turn| entries.iter().any(|entry| entry.turn == *turn))
                .or_else(|| entries.last().map(|entry| entry.turn));
            let (patch, error) = match turn {
                Some(turn) => load_patch(&store, entries, turn),
                None => (None, None),
            };
            let entries = std::mem::take(&mut store.manifest_mut().entries);
            // Parsing the (already bounded) patch here keeps the UI thread out of the work.
            let diffs = patch
                .as_ref()
                .map(|patch| changes_diff::parse(&patch.patch))
                .unwrap_or_default();
            Ok::<_, String>((entries, turn, patch, diffs, error))
        });
        match outcome {
            Ok((entries, selected, patch, diffs, error)) => Readout {
                entries,
                selected,
                patch,
                diffs,
                error,
            },
            Err(error) => Readout {
                entries: Vec::new(),
                selected: None,
                patch: None,
                diffs: Vec::new(),
                error: Some(error),
            },
        }
    }

    /// Read the checkpoints on the workbench worker, when this tab has a conversation folder.
    pub(crate) fn request(&mut self, queue: &mut background::Queue) {
        let selected = self.selected;
        let Some(session) = self.session.clone() else {
            self.clear();
            return;
        };
        let Some(workdir) = self.requested_for.clone() else {
            self.clear();
            return;
        };
        let land = self.slot.fill();
        queue.push(Box::new(move || {
            land(
                std::panic::catch_unwind(|| Self::read(session, workdir, selected))
                    .map_err(|_| "The checkpoint reader stopped unexpectedly.".to_owned()),
            );
        }));
    }

    /// Publish the readout the worker stored, if one arrived. Called once per frame first.
    pub(crate) fn collect(&mut self) {
        self.poll_preview();
        match self.slot.take() {
            Some(Ok(readout)) => {
                if self.confirm.is_some()
                    && self.patch.as_ref().map(|p| (&p.from, &p.to)) != readout.patch.as_ref().map(|p| (&p.from, &p.to))
                {
                    self.cancel_confirm();
                }
                let same_patch = self.selected == readout.selected
                    && match (&self.patch, &readout.patch) {
                        (Some(current), Some(incoming)) => current.patch == incoming.patch,
                        (None, Some(incoming)) => self.released_patch.is_some_and(|(turn, len, hash)| {
                            turn == readout.selected && patch_fingerprint(&incoming.patch) == (len, hash)
                        }),
                        (None, None) => true,
                        (Some(_), None) => false,
                    };
                self.entries = readout.entries;
                self.selected = readout.selected;
                self.patch = readout.patch;
                self.diffs = readout.diffs;
                self.released_patch = None;
                self.error = readout.error;
                if !same_patch {
                    self.expanded.clear();
                }
            }
            Some(Err(error)) => {
                self.clear();
                self.error = Some(error);
            }
            None => {}
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.selected = None;
        self.patch = None;
        self.diffs.clear();
        self.released_patch = None;
        self.expanded.clear();
        self.confirm = None;
        self.plan = None;
        self.preview = None;
        self.file_action = None;
    }

    /// Forget whatever a queued read stored, so an answer for a superseded folder or turn is
    /// never published. The next frame's `collect` cannot take it and `request` reads again.
    fn drop_queued_read(&mut self) {
        self.slot = background::Slot::empty();
    }

    /// Show one turn's patch; the worker diffs it.
    fn select(&mut self, turn: u32) {
        // A readout for the turn being left may already have landed; `collect` runs before the
        // next `request`, so leaving it in the slot would publish the old turn again.
        self.drop_queued_read();
        self.auto_confirm = false;
        self.selected = Some(turn);
        self.confirm = None;
        self.plan = None;
        self.preview = None;
        self.result = None;
        self.file_action = None;
        // The patch on screen belongs to the turn being left; the heading is painted from the
        // new selection, so keeping it would label the old turn's files with the new turn.
        self.patch = None;
        self.diffs.clear();
        self.released_patch = None;
        self.expanded.clear();
        self.needs_refresh = true;
    }

    /// Open the confirmation for `turn` immediately and compute its plan on a background worker.
    /// The panel paints a loading state until [`Self::poll_preview`] takes the answer, so opening
    /// the confirmation never waits on the snapshot store or a three-way merge.
    fn open_confirm(&mut self, turn: u32, session: &Path, workdir: &Path, ctx: &Context) {
        // A previous preview (an older policy, or a reopened confirmation) is superseded: dropping
        // its worker cancels it, and any answer already in flight is discarded.
        self.preview = None;
        self.confirm = Some(turn);
        self.plan = None;
        self.error = None;
        let policy = self.policy;
        let session = session.to_path_buf();
        let workdir = workdir.to_path_buf();
        let started = background::Worker::spawn(ctx, "barehand-changes-preview", move |_cancel, sender| {
            let layout = Layout::for_session(&session, &workdir);
            let repo = layout.repo_dir.clone();
            let result = barehand_snapshot::with_repo_io(&repo, || {
                let mut store = open_store(layout, &workdir)?;
                preview(&mut store, turn, policy).map_err(|error| error.to_string())
            });
            // The receiver may already be gone (the panel was closed); the outcome is then moot.
            let _ = sender.send(PreviewOutcome { turn, policy, result });
        });
        match started {
            Ok(worker) => {
                self.preview = Some(PendingPreview { turn, policy, worker });
            }
            Err(error) => {
                self.confirm = None;
                self.plan = None;
                self.error = Some(format!("The undo preview could not start: {error}"));
            }
        }
    }

    /// Take the preview's answer if it landed. A result for a turn or policy that is no longer
    /// current is dropped; a failure closes the confirmation exactly as the synchronous preview did.
    fn poll_preview(&mut self) {
        let Some(pending) = self.preview.as_mut() else {
            return;
        };
        let outcome = match pending.worker.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => PreviewOutcome {
                turn: pending.turn,
                policy: pending.policy,
                result: Err("The undo preview stopped unexpectedly.".to_owned()),
            },
        };
        self.preview = None;
        if self.confirm != Some(outcome.turn) || self.policy != outcome.policy {
            return;
        }
        match outcome.result {
            Ok(plan) => {
                self.plan = Some(plan);
                self.error = None;
            }
            Err(error) => {
                self.confirm = None;
                self.plan = None;
                self.error = Some(error);
            }
        }
    }

    /// Close the confirmation and cancel any preview still running for it.
    fn cancel_confirm(&mut self) {
        self.preview = None;
        self.confirm = None;
        self.plan = None;
    }

    fn undo(&mut self, ctx: &Context, session: &Path, workdir: &Path) {
        let (Some(turn), Some(patch)) = (self.confirm, self.patch.as_ref()) else {
            return;
        };
        if self.file_job.is_some() || self.plan.is_none() {
            return;
        }
        let (from, to) = (patch.from.clone(), patch.to.clone());
        let policy = self.policy;
        self.cancel_confirm();
        self.start_restore(ctx, session, workdir, None, move |session, workdir| {
            let layout = Layout::for_session(session, workdir);
            let repo = layout.repo_dir.clone();
            barehand_snapshot::with_repo_io(&repo, || {
                let mut store = open_store(layout, workdir)?;
                if !store
                    .manifest()
                    .entry(turn)
                    .is_some_and(|entry| entry.commit == from && entry.end.as_ref() == Some(&to))
                {
                    return Err("The checkpoint changed. Review the latest changes and try again.".into());
                }
                let result = restore(&mut store, turn, policy).map_err(|error| error.to_string())?;
                if !result.applied() {
                    return Err(result.summary());
                }
                Ok(Applied::Turn(result.summary()))
            })
        });
    }

    fn start_file_action(&mut self, ctx: &Context, action: FileAction, session: &Path, workdir: &Path) {
        self.start_restore(
            ctx,
            session,
            workdir,
            Some(action.path.clone()),
            move |session, workdir| action.apply(session, workdir).map(Applied::File),
        );
    }

    fn start_restore(
        &mut self,
        ctx: &Context,
        session: &Path,
        workdir: &Path,
        path: Option<String>,
        restore: impl FnOnce(&Path, &Path) -> Result<Applied, String> + Send + 'static,
    ) {
        if self.busy() {
            return;
        }
        let source = session.to_owned();
        let target = workdir.to_owned();
        self.error = None;
        self.result = None;
        self.file_action = None;
        match background::Worker::spawn(ctx, "barehand-restore", move |_, sender| {
            let _ = sender.send(restore(&source, &target));
        }) {
            Ok(worker) => {
                self.file_job = Some(PendingRestore {
                    session: session.to_owned(),
                    workdir: workdir.to_owned(),
                    path,
                    worker,
                })
            }
            Err(error) => self.error = Some(error.to_string()),
        }
        ctx.request_repaint();
    }

    pub(crate) fn busy(&self) -> bool {
        self.file_job.is_some()
    }

    pub(crate) fn poll_restore(&mut self) -> Option<Result<Option<String>, String>> {
        let job = self.file_job.as_ref()?;
        let outcome = match job.worker.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("File restore stopped unexpectedly.".into()),
            Ok(result) => result,
        };
        let job = self.file_job.take()?;
        let same = self.session.as_ref() == Some(&job.session) && self.requested_for.as_ref() == Some(&job.workdir);
        if same {
            self.drop_queued_read();
            self.request_refresh();
        }
        Some(match outcome {
            Err(error) => Err(error),
            Ok(Applied::Turn(summary)) => {
                if same {
                    self.result = Some(summary.clone());
                }
                Ok(Some(summary))
            }
            Ok(Applied::File(receipt)) => {
                if same {
                    self.recoveries.retain(|item| Some(&item.path) != job.path.as_ref());
                }
                if same && let Some(receipt) = receipt {
                    self.recoveries.push_front(receipt);
                    self.recoveries.truncate(16);
                }
                Ok(None)
            }
        })
    }
}

fn load_patch(store: &Store, entries: &[Entry], turn: u32) -> (Option<Patch>, Option<String>) {
    let Some(entry) = entries.iter().find(|entry| entry.turn == turn) else {
        return (None, Some(format!("Turn {turn} has no checkpoint.")));
    };
    let Some(end) = &entry.end else {
        return (None, Some("This turn has no end checkpoint yet.".to_owned()));
    };
    match patch::diff(store, &entry.commit, end) {
        Ok(patch) => (Some(patch), None),
        Err(error) => (None, Some(error.to_string())),
    }
}
fn label_width(ui: &Ui, text: &str, size: f32) -> f32 {
    ui.painter()
        .layout_no_wrap(text.to_owned(), FontId::new(size, fonts::regular()), Color32::WHITE)
        .size()
        .x
}

fn small_button(ui: &mut Ui, label: &str, primary: bool, danger: bool, palette: Palette) -> bool {
    let width = (label_width(ui, label, 12.0) + 20.0).min(ui.max_rect().width());
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::click());
    let kind = match (primary, danger) {
        (true, true) => ButtonKind::DangerPrimary,
        (true, false) => ButtonKind::Primary,
        (false, true) => ButtonKind::Danger,
        (false, false) => ButtonKind::Secondary,
    };
    widgets::paint_button_label(
        ui,
        rect,
        &response,
        label,
        FontId::new(12.0, fonts::regular()),
        kind,
        palette,
    );
    let clicked = response.clicked();
    response.on_hover_cursor(CursorIcon::PointingHand);
    clicked
}

fn policy_controls(ui: &mut Ui, width: f32, policy: Policy, palette: Palette, language: Language) -> (bool, Policy) {
    let mut undo = false;
    let mut next = policy;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(18.0);
        ui.scope(|ui| {
            ui.set_width(width);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                if small_button(ui, t(language, "Undo these", "撤销这些"), true, false, palette) {
                    undo = true;
                }
                let merge = policy == Policy::Merge;
                let force = policy == Policy::Force;
                if small_button(
                    ui,
                    t(language, "Keep my later edits", "保留我后来的修改"),
                    merge,
                    false,
                    palette,
                ) {
                    next = Policy::Merge;
                }
                if small_button(ui, t(language, "Overwrite", "覆盖"), force, false, palette) {
                    next = Policy::Force;
                }
            });
        });
    });
    (undo, next)
}

fn empty(ui: &mut Ui, icons: &mut IconCache, palette: Palette, title: &str, body: &str) {
    let ctx = ui.ctx().clone();
    let available = ui.available_size();
    ui.add_space(((available.y - 130.0) * 0.5).max(24.0));
    let width = (available.x - 36.0).max(120.0);
    let left = ui.cursor().min.x + 18.0;
    let top = ui.cursor().min;
    let painter = ui.painter().clone();
    icons.paint(
        &ctx,
        &painter,
        "rewind",
        Rect::from_center_size(Pos2::new(left + width * 0.5, top.y + 20.0), Vec2::splat(28.0)),
        palette.muted,
    );
    let title_galley = layout_text(
        &ctx,
        title,
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(20.0),
    );
    paint_galley(
        &painter,
        Pos2::new(left + (width - title_galley.size().x).max(0.0) * 0.5, top.y + 46.0),
        title_galley,
    );
    let body_galley = layout_text(
        &ctx,
        body,
        FontId::new(12.5, fonts::regular()),
        palette.muted,
        (width - 30.0).max(100.0),
        Some(18.0),
    );
    paint_galley(
        &painter,
        Pos2::new(left + (width - body_galley.size().x).max(0.0) * 0.5, top.y + 72.0),
        body_galley,
    );
    ui.allocate_space(Vec2::new(available.x, 130.0));
}

fn checkpoint_labels(ui: &Ui, rect: Rect, title: &str, turn: &str, palette: Palette) {
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    // The caller has already inset the row (and its wash) by 18 px; this second, inner inset
    // keeps the text off the wash edge without moving the wash itself.
    let inset = CHANGES_ROW_INNER_INSET.min(rect.width() * 0.5);
    let inner = Rect::from_min_max(
        Pos2::new(rect.left() + inset, rect.top()),
        Pos2::new(rect.right() - inset, rect.bottom()),
    );
    let meta = widgets::truncated_line(
        ui.ctx(),
        turn,
        FontId::new(11.0, fonts::regular()),
        palette.faint,
        inner.width().min(70.0),
    );
    let title_width = (inner.width() - meta.size().x - 12.0).max(0.0);
    let title = widgets::truncated_line(
        ui.ctx(),
        title,
        FontId::new(12.5, fonts::regular()),
        palette.ink,
        title_width,
    );
    widgets::paint_galley_text_band_centered(&painter, inner.left(), rect.center().y, title);
    widgets::paint_galley_text_band_centered(&painter, inner.right() - meta.size().x, rect.center().y, meta);
}

/// The clickable/washable checkpoint row inside its full-width layout slot. Both the file rows
/// and this row end at the same 18 px inset, so the list edges line up with the page head.
fn checkpoint_row_rect(outer: Rect) -> Rect {
    let inset = CHANGES_LIST_INSET.min(outer.width() * 0.5);
    Rect::from_min_max(
        Pos2::new(outer.left() + inset, outer.top()),
        Pos2::new(outer.right() - inset, outer.bottom()),
    )
}

fn changes_columns(width: f32) -> [f32; 3] {
    let status = 26.0;
    let counts = 86.0;
    // The right-hand disclosure gutter belongs to every file row, so reserve it in the path column
    // rather than letting the chevron sit on top of the change counts.
    let disclosure = 18.0;
    let path = (width - status - counts - disclosure - 14.0).max(40.0);
    [status, path, counts]
}

fn changes_header_label(ui: &mut Ui, x: f32, column: f32, y: f32, text: &str, palette: Palette) {
    let galley = widgets::truncated_line(
        ui.ctx(),
        text,
        FontId::new(11.0, fonts::regular()),
        palette.faint,
        (column - 6.0).max(0.0),
    );
    widgets::paint_galley_text_band_centered(
        &ui.painter()
            .with_clip_rect(Rect::from_min_size(Pos2::new(x, y), Vec2::new(column, 22.0))),
        x,
        y + 11.0,
        galley,
    );
}

fn changes_table_header(ui: &mut Ui, width: f32, palette: Palette, language: Language) {
    let columns = changes_columns(width);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(18.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::hover());
        // The status glyph is a one-character column and cannot show a readable heading. Leaving
        // that header cell empty is better than a permanent `St…` ellipsis.
        let mut x = rect.left() + columns[0];
        for (label, column) in [
            (t(language, "File", "文件"), columns[1]),
            (t(language, "Change", "改动"), columns[2]),
        ] {
            changes_header_label(ui, x, column, rect.top(), label, palette);
            x += column;
        }
    });
}

fn changes_file_row(
    ui: &mut Ui,
    file: &barehand_snapshot::FileStatus,
    index: usize,
    open: bool,
    width: f32,
    palette: Palette,
    language: Language,
) -> bool {
    let columns = changes_columns(width);
    let status_color = match file.status {
        'A' => palette.ok,
        'D' => palette.red,
        'M' => palette.amber,
        _ => palette.muted,
    };
    let row_id = ui.make_persistent_id(("changes-file-row", index));
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(18.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::hover());
        let response = ui.interact(rect, row_id, Sense::click());
        widgets::paint_row(ui, rect, &response, false, palette);
        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        if ui.is_rect_visible(rect) {
            let status = layout_text(
                ui.ctx(),
                &file.status.to_string(),
                FontId::new(11.0, fonts::named(fonts::MONO)),
                status_color,
                columns[0],
                None,
            );
            // Status, path, binary/count label and the disclosure chevron all share the row's
            // optical midline; ink-centering the text would lift labels with descenders off it.
            widgets::paint_galley_midline_centered(&painter, rect.left(), rect.center().y, status);
            let name = widgets::truncated_line(
                ui.ctx(),
                &file.path,
                FontId::new(12.0, fonts::regular()),
                palette.ink,
                (columns[1] - 8.0).max(20.0),
            );
            widgets::paint_galley_midline_centered(&painter, rect.left() + columns[0], rect.center().y, name);
            let counts = if file.binary {
                t(language, "binary", "二进制").to_owned()
            } else {
                format!("+{} −{}", file.added, file.deleted)
            };
            let counts = widgets::truncated_line(
                ui.ctx(),
                &counts,
                FontId::new(11.0, fonts::regular()),
                palette.faint,
                (columns[2] - 4.0).max(20.0),
            );
            widgets::paint_galley_midline_centered(
                &painter,
                rect.left() + columns[0] + columns[1],
                rect.center().y,
                counts,
            );
            widgets::disclosure(
                ui,
                ui.painter(),
                response.id.with("changes-file-disclosure"),
                Pos2::new(rect.right() - 11.0, rect.center().y),
                open,
                palette.faint,
            );
        }
        clicked = response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(t(language, "Show or hide this file's diff", "展开或收起此文件的差异"))
            .clicked();
    });
    clicked
}

pub(crate) fn draw(
    ui: &mut Ui,
    state: &mut ChangesState,
    session: Option<&Path>,
    workdir: Option<&Path>,
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
) {
    state.set_context(session, workdir);
    // A preview may have landed since `collect` ran (or the caller drew without collecting): take
    // it before deciding what the confirmation shows this frame.
    state.poll_preview();
    if state.auto_confirm && !state.needs_refresh && !state.slot.pending() && !state.busy() {
        state.auto_confirm = false;
        if let (Some(session), Some(workdir)) = (session, workdir)
            && let Some(turn) = state.entries.last().map(|entry| entry.turn)
        {
            state.selected = Some(turn);
            state.open_confirm(turn, session, workdir, ui.ctx());
        }
    }
    let width = (ui.available_width() - 36.0).max(120.0);
    let (Some(session), Some(workdir)) = (session, workdir) else {
        empty(
            ui,
            icons,
            palette,
            t(language, "No conversation", "没有对话"),
            t(
                language,
                "Start a conversation to record per-turn checkpoints here.",
                "开始一个对话后，这里会记录每轮的检查点。",
            ),
        );
        return;
    };
    let title_text = if state.entries.is_empty() {
        t(language, "Changes", "改动")
    } else {
        t(language, "Changes · checkpoints", "改动 · 检查点")
    };
    let head = workbench_header::Header {
        title: title_text,
        leading_icon: None,
        subtitle: None,
        text_action: None,
        icon: "refresh",
        tooltip: t(language, "Refresh checkpoints", "刷新检查点"),
    }.draw(ui, icons, palette);
    if head.icon.clicked() {
        state.request_refresh();
    }
    if state.busy() {
        ui.weak(t(language, "Restoring files…", "正在恢复文件…"));
    }
    if let Some(error) = &state.error {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(18.0);
            let galley = layout_text(
                ui.ctx(),
                error,
                FontId::new(12.0, fonts::regular()),
                palette.red,
                width,
                Some(18.0),
            );
            let size = galley.size();
            paint_galley(&ui.painter().clone(), ui.cursor().min, galley);
            ui.allocate_space(size);
        });
        ui.add_space(6.0);
    }
    if state.entries.is_empty() {
        if state.slot.pending() || state.needs_refresh {
            ui.weak(t(language, "Reading checkpoints…", "正在读取检查点…"));
            return;
        }
        empty(
            ui,
            icons,
            palette,
            t(language, "No checkpoints yet", "还没有检查点"),
            t(
                language,
                "Start a turn in this conversation to record a checkpoint.",
                "在此对话中运行一轮后就会记录检查点。",
            ),
        );
        return;
    }
    let mut choose_undo: Option<u32> = None;
    let mut choose_select: Option<u32> = None;
    let mut collapse = false;
    for entry in state.entries.iter().rev() {
        let selected = state.selected == Some(entry.turn);
        let (outer, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 34.0), Sense::hover());
        // Match the file rows and header: the wash and the clickable row are inset by 18 px, not
        // run to the panel edges.
        let rect = checkpoint_row_rect(outer);
        let response = ui.interact(
            rect,
            ui.make_persistent_id(("changes-checkpoint", entry.turn)),
            Sense::click(),
        );
        widgets::paint_row(ui, rect, &response, selected, palette);
        let turn = turn_text(language, entry.turn);
        let title = if entry.label.is_empty() { &turn } else { &entry.label };
        checkpoint_labels(ui, rect, title, &turn, palette);
        let clicked = response.clicked();
        response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(title);
        if clicked {
            if selected {
                collapse = true;
            } else {
                choose_select = Some(entry.turn);
            }
        }
    }
    if let Some(turn) = choose_select {
        state.select(turn);
    }
    if collapse {
        state.drop_queued_read();
        state.selected = None;
        state.patch = None;
        state.confirm = None;
        state.plan = None;
        state.preview = None;
        state.result = None;
        state.diffs.clear();
        state.expanded.clear();
        state.file_action = None;
    }
    let Some(selected) = state.selected else {
        return;
    };
    ui.add_space(10.0);
    if let Some(patch) = &state.patch {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(18.0);
            let heading = match language {
                Language::Chinese => {
                    format!("{} 个文件 · 第 {selected} 轮", patch.files.len())
                }
                Language::English => format!(
                    "{} file{} · Turn {selected}",
                    patch.files.len(),
                    if patch.files.len() == 1 { "" } else { "s" }
                ),
            };
            let galley = layout_text(
                ui.ctx(),
                &heading,
                FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
                palette.muted,
                width,
                Some(18.0),
            );
            let size = galley.size();
            paint_galley(&ui.painter().clone(), ui.cursor().min, galley);
            ui.allocate_space(size);
        });
        ui.add_space(6.0);
        changes_table_header(ui, width, palette, language);
        let truncated_global = patch.cut || patch.over_capture_limit;
        let mut toggle_file: Option<usize> = None;
        let mut execute = None;
        for (index, file) in patch.files.iter().enumerate() {
            let open = state.expanded.contains(&index);
            if changes_file_row(ui, file, index, open, width, palette, language) {
                toggle_file = Some(index);
            }
            if open {
                // Destructive actions live inside the expanded file, never on top of
                // its counts, disclosure or click target. Keep confirmation beside it.
                if state.confirm.is_none() && matches!(file.status, 'A' | 'D' | 'M') {
                    ui.push_id(("file-action", index), |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            ui.add_space(CHANGES_LIST_INSET);
                            ui.vertical(|ui| {
                                ui.set_width(width);
                                if let Some(job) = &state.file_job {
                                    if job.path.as_deref() == Some(file.path.as_str()) {
                                        ui.weak(t(language, "Updating file…", "正在更新文件…"));
                                    }
                                    return;
                                }
                                if let Some(receipt) = state.recoveries.iter().find(|r| r.path == file.path && r.expected == patch.from) {
                                    ui.weak(t(language, "File reverted", "已还原文件"));
                                    if small_button(ui, t(language, "Put it back", "找回改动"), false, false, palette) {
                                        execute = Some(receipt.clone());
                                    }
                                    return;
                                }
                                let (label, warning) = match file.status {
                                    'A' => (t(language, "Delete file", "删除文件"), t(language, "This deletes the whole file, including any manual edits.", "将删除整个文件，包括你手动做的修改。")),
                                    'D' => (t(language, "Restore file", "恢复文件"), t(language, "Restore the file as it was before this turn?", "要将文件恢复到本轮开始之前吗？")),
                                    _ => (t(language, "Revert entire file", "还原整个文件"), t(language, "Replace the entire file with its version before this turn? This discards later edits, including your own.", "要将整个文件还原到本轮开始之前吗？之后的改动（包括手动修改）将丢失。")),
                                };
                                if state.file_action.as_ref().is_some_and(|a| a.path == file.path && a.from == patch.from && a.expected == patch.to) {
                                    ui.label(egui::RichText::new(&file.path).strong());
                                    ui.label(warning);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        if small_button(ui, label, true, true, palette) {
                                            execute = state.file_action.take();
                                        }
                                        if small_button(ui, t(language, "Cancel", "取消"), false, false, palette) {
                                            state.file_action = None;
                                        }
                                    });
                                } else if small_button(ui, label, false, true, palette) {
                                    state.file_action = Some(FileAction {
                                        turn: Some(selected), from: patch.from.clone(), expected: patch.to.clone(), path: file.path.clone(),
                                    });
                                }
                            });
                        });
                    });
                }
                let section = state.diffs.get(index);
                // A cut patch can lose a whole tail of file sections, or stop part-way through the
                // final section it did emit. Both are reported in that file's expanded body.
                let section_truncated = truncated_global && (section.is_none() || index + 1 >= state.diffs.len());
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_space(18.0);
                    egui::Frame::new()
                        .fill(palette.codebg)
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            let inner = (width - 20.0).max(80.0);
                            ui.set_width(inner);
                            changes_diff::draw(ui, section, section_truncated, inner, palette, language);
                        });
                });
                ui.add_space(2.0);
            }
        }
        if let Some(index) = toggle_file
            && !state.expanded.remove(&index)
        {
            state.expanded.insert(index);
        }
        if truncated_global {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(18.0);
                let galley = layout_text(
                    ui.ctx(),
                    t(
                        language,
                        "Diff truncated — the stored patch is capped at 400,000 characters.",
                        "差异已截断 — 存储的差异最多 400,000 字符。",
                    ),
                    FontId::new(11.0, fonts::regular()),
                    palette.faint,
                    width,
                    Some(18.0),
                );
                let size = galley.size();
                paint_galley(&ui.painter().clone(), ui.cursor().min, galley);
                ui.allocate_space(size);
            });
        }
        ui.add_space(CHANGES_ACTIONS_GAP);
        let (undo, policy) = policy_controls(ui, width, state.policy, palette, language);
        if policy != state.policy {
            state.policy = policy;
            if state.confirm.is_some() {
                state.open_confirm(selected, session, workdir, ui.ctx());
            }
        }
        if let Some(action) = execute {
            state.start_file_action(ui.ctx(), action, session, workdir);
        } else if undo && state.file_job.is_none() {
            state.file_action = None;
            state.open_confirm(selected, session, workdir, ui.ctx());
        }
        let preview_running = state.confirm == Some(selected) && state.preview.is_some();
        let summary_text = if state.confirm == Some(selected) {
            state.plan.as_ref().map(|plan| match language {
                Language::Chinese => format!("计划：{}", plan.summary()),
                Language::English => format!("Plan: {}", plan.summary()),
            })
        } else {
            None
        };
        if preview_running {
            // The confirmation is already open, but nothing is written and Rewind stays hidden
            // until the worker's plan lands. Cancel closes it and cancels the worker.
            ui.add_space(10.0);
            let mut cancel_plan = false;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(18.0);
                ui.vertical(|ui| {
                    ui.set_max_width(width);
                    let loading = layout_text(
                        ui.ctx(),
                        t(
                            language,
                            "Preparing undo — checking what would change…",
                            "正在准备撤销 — 正在检查会改动哪些文件…",
                        ),
                        FontId::new(12.0, fonts::regular()),
                        palette.muted,
                        width,
                        Some(18.0),
                    );
                    let size = loading.size();
                    paint_galley(&ui.painter().clone(), ui.cursor().min, loading);
                    ui.allocate_space(size);
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        if small_button(ui, t(language, "Cancel", "取消"), false, false, palette) {
                            cancel_plan = true;
                        }
                    });
                });
            });
            if cancel_plan {
                state.cancel_confirm();
            }
        } else if let Some(summary_text) = summary_text {
            ui.add_space(10.0);
            let mut cancel_plan = false;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(18.0);
                ui.vertical(|ui| {
                    ui.set_max_width(width);
                    let summary = layout_text(
                        ui.ctx(),
                        &summary_text,
                        FontId::new(12.0, fonts::regular()),
                        palette.soft,
                        width,
                        Some(18.0),
                    );
                    let size = summary.size();
                    paint_galley(&ui.painter().clone(), ui.cursor().min, summary);
                    ui.allocate_space(size);
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        if small_button(ui, t(language, "Undo", "撤销"), true, false, palette) {
                            choose_undo = Some(selected);
                        }
                        ui.add_space(8.0);
                        if small_button(ui, t(language, "Cancel", "取消"), false, false, palette) {
                            cancel_plan = true;
                        }
                    });
                });
            });
            if cancel_plan {
                state.cancel_confirm();
            }
        }
        if let Some(result) = &state.result {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.add_space(18.0);
                let galley = layout_text(
                    ui.ctx(),
                    result,
                    FontId::new(12.0, fonts::regular()),
                    palette.muted,
                    width,
                    Some(18.0),
                );
                paint_galley(&ui.painter().clone(), ui.cursor().min, galley);
            });
        }
    }
    if let Some(turn) = choose_undo {
        state.confirm = Some(turn);
        state.undo(ui.ctx(), session, workdir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_changes_head_title_matches_the_context_head_metrics() {
        use egui::Shape;

        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let palette = Palette::dark();
        let language = Language::English;
        let mut icons = IconCache::default();
        let mut changes = ChangesState::default();
        let mut changes_output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw(
                ui,
                &mut changes,
                Some(Path::new("session")),
                Some(Path::new("work")),
                &mut icons,
                palette,
                language,
            );
        });
        let mut context = crate::gui::context_view::ContextState::default();
        let mut context_output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            crate::gui::context_view::draw(ui, &mut icons, &mut context, None, None, palette, language);
        });
        changes_output.textures_delta.clear();
        context_output.textures_delta.clear();
        let title = |output: &egui::FullOutput, text: &str| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    Shape::Text(shape) if shape.galley.job.text == text => {
                        Some((shape.pos, shape.galley.job.sections[0].format.font_id.clone()))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{text} title was not painted"))
        };
        let (changes_pos, changes_font) = title(&changes_output, "Changes");
        let (context_pos, context_font) = title(&context_output, "The model's context");
        assert_eq!(changes_font.size, 15.0);
        assert_eq!(changes_font, context_font);
        assert!(
            (changes_pos.x - context_pos.x).abs() < 0.01,
            "{changes_pos:?} {context_pos:?}"
        );
        // The head is the shared 24 px row after the shared top inset, with the same title face
        // and left inset on both pages.
        let shape = changes_output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Text(shape) if shape.galley.job.text == "Changes" => Some(shape),
                _ => None,
            })
            .expect("Changes title");
        let axis = workbench_header::TOP_INSET + workbench_header::ROW_HEIGHT * 0.5;
        assert!((shape.pos.y + widgets::midline_center(&shape.galley) - axis).abs() < 0.1);
        let ink = widgets::ink_bounds(&shape.galley).translate(shape.pos.to_vec2());
        assert!(ink.top() >= workbench_header::TOP_INSET, "title ink top {}", ink.top());
        assert!(
            ink.bottom() <= workbench_header::TOP_INSET + workbench_header::ROW_HEIGHT,
            "title ink bottom {}",
            ink.bottom()
        );
    }

    #[test]
    fn checkpoint_titles_stay_on_one_line_aligned_with_the_turn() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        for width in [120.0, 340.0, 500.0] {
            let rect = Rect::from_min_size(Pos2::new(20.0, 30.0), Vec2::new(width, 34.0));
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                checkpoint_labels(
                    ui,
                    rect,
                    &"A long checkpoint label ".repeat(20),
                    "Turn 123",
                    Palette::dark(),
                );
            });
            let text: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Text(text) = &shape.shape {
                        Some(text)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(text.len(), 2);
            for label in &text {
                assert_eq!(label.galley.rows.len(), 1);
                let band_center = label.pos.y + widgets::text_band(&label.galley).unwrap().center();
                assert!(
                    (band_center - rect.center().y).abs() < 0.01,
                    "label band centre {band_center} vs {}",
                    rect.center().y
                );
            }
            // Labels of different content share one optical axis on the same row.
            let axes: Vec<f32> = text
                .iter()
                .map(|l| l.pos.y + widgets::midline_center(&l.galley))
                .collect();
            assert!((axes[0] - axes[1]).abs() < 0.01);
            output.textures_delta.clear();
        }
    }

    #[test]
    fn policy_controls_wrap_without_changing_the_policy_on_repaint() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        for width in [120.0, 164.0, 280.0, 500.0] {
            for language in [Language::English, Language::Chinese] {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    ui.set_width(width + 36.0);
                    let left = ui.cursor().left();
                    let (undo, policy) = policy_controls(ui, width, Policy::Merge, Palette::dark(), language);
                    assert!(!undo);
                    assert_eq!(policy, Policy::Merge);
                    assert!(ui.min_rect().right() <= left + width + 36.0 + 0.01);
                    if width <= 164.0 {
                        assert!(ui.min_rect().height() >= 56.0);
                    }
                });
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn turn_labels_follow_the_language() {
        assert_eq!(turn_text(Language::English, 3), "Turn 3");
        assert_eq!(turn_text(Language::Chinese, 3), "第 3 轮");
    }

    fn painted_texts(output: &egui::FullOutput) -> Vec<String> {
        use egui::Shape;

        output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect()
    }

    fn checkpoint_state(session: &Path, workdir: &Path, patch: Patch) -> ChangesState {
        let commit = "a".repeat(40);
        let end = "b".repeat(40);
        let entry: Entry = serde_json::from_value(serde_json::json!({
            "turn": 1,
            "commit": commit,
            "end": end,
            "label": "Checkpoint",
            "time": 1.0
        }))
        .unwrap();
        let mut state = ChangesState::default();
        state.set_context(Some(session), Some(workdir));
        state.needs_refresh = false;
        state.entries = vec![entry];
        state.selected = Some(1);
        state.diffs = changes_diff::parse(&patch.patch);
        state.patch = Some(patch);
        state
    }

    #[test]
    fn a_selected_checkpoint_starts_collapsed_and_expands_one_file_at_a_time() {
        use barehand_snapshot::{FileStatus, Patch, SnapshotId};

        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let commit = "a".repeat(40);
        let end = "b".repeat(40);
        let patch = Patch {
            from: SnapshotId::parse(&commit).unwrap(),
            to: SnapshotId::parse(&end).unwrap(),
            files: vec![
                FileStatus {
                    path: "src/added.rs".to_owned(),
                    status: 'A',
                    added: 1,
                    deleted: 0,
                    binary: false,
                },
                FileStatus {
                    path: "src/changed.rs".to_owned(),
                    status: 'M',
                    added: 1,
                    deleted: 1,
                    binary: false,
                },
            ],
            patch: concat!(
                "diff --git a/src/added.rs b/src/added.rs\n",
                "new file mode 100644\n",
                "--- /dev/null\n",
                "+++ b/src/added.rs\n",
                "@@ -0,0 +1 @@\n",
                "+first line\n",
                "diff --git a/src/changed.rs b/src/changed.rs\n",
                "--- a/src/changed.rs\n",
                "+++ b/src/changed.rs\n",
                "@@ -1 +1 @@\n",
                "-old second line\n",
                "+second line\n",
            )
            .to_owned(),
            cut: false,
            over_capture_limit: false,
        };
        let mut state = checkpoint_state(session, workdir, patch);
        let mut icons = IconCache::default();
        let mut run = |state: &mut ChangesState| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(520.0);
                draw(
                    ui,
                    state,
                    Some(session),
                    Some(workdir),
                    &mut icons,
                    Palette::dark(),
                    Language::English,
                );
            });
            let texts = painted_texts(&output);
            output.textures_delta.clear();
            texts
        };

        let texts = run(&mut state);
        assert!(texts.iter().any(|text| text == "src/added.rs"), "{texts:?}");
        assert!(texts.iter().any(|text| text == "src/changed.rs"), "{texts:?}");
        assert!(!texts.iter().any(|text| text.contains("+first line")), "{texts:?}");
        assert!(!texts.iter().any(|text| text.contains("+second line")), "{texts:?}");
        assert!(
            !texts.iter().any(|text| text.contains('…')),
            "truncated header: {texts:?}"
        );

        state.expanded.insert(1);
        let texts = run(&mut state);
        assert!(
            texts.iter().any(|text| text.contains("+second line")),
            "the opened file's diff was not painted: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("-old second line")),
            "the paired removal was not painted: {texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("+first line")),
            "a collapsed file's diff was painted: {texts:?}"
        );
        assert!(texts.iter().any(|text| text == "src/added.rs"), "{texts:?}");

        state.expanded.clear();
        let texts = run(&mut state);
        assert!(!texts.iter().any(|text| text.contains("+second line")), "{texts:?}");
    }

    #[test]
    fn a_globally_truncated_patch_explains_the_missing_file_section() {
        use barehand_snapshot::{FileStatus, Patch, SnapshotId};

        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let commit = "a".repeat(40);
        let end = "b".repeat(40);
        let patch = Patch {
            from: SnapshotId::parse(&commit).unwrap(),
            to: SnapshotId::parse(&end).unwrap(),
            files: vec![
                FileStatus {
                    path: "src/one.rs".to_owned(),
                    status: 'M',
                    added: 1,
                    deleted: 1,
                    binary: false,
                },
                FileStatus {
                    path: "src/two.rs".to_owned(),
                    status: 'M',
                    added: 1,
                    deleted: 1,
                    binary: false,
                },
            ],
            // The second file's header exists, but the patch is cut before its first hunk.
            patch: concat!(
                "diff --git a/src/one.rs b/src/one.rs\n",
                "--- a/src/one.rs\n",
                "+++ b/src/one.rs\n",
                "@@ -1 +1 @@\n",
                "-one\n",
                "+uno\n",
                "diff --git a/src/two.rs b/src/two.rs\n",
                "--- a/src/two.rs\n",
                "+++ b/src/two.rs\n",
            )
            .to_owned(),
            cut: true,
            over_capture_limit: false,
        };
        let mut state = checkpoint_state(session, workdir, patch);
        state.expanded.insert(1);
        let mut icons = IconCache::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(520.0);
            draw(
                ui,
                &mut state,
                Some(session),
                Some(workdir),
                &mut icons,
                Palette::dark(),
                Language::English,
            );
        });
        let texts = painted_texts(&output);
        output.textures_delta.clear();
        assert!(
            texts
                .iter()
                .any(|text| text == "The stored diff was truncated before this file's first hunk."),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Diff truncated — the stored patch is capped at 400,000 characters.")),
            "{texts:?}"
        );
    }

    #[test]
    fn releasing_a_closed_change_panel_keeps_selection_and_expansion_for_the_same_reload() {
        use barehand_snapshot::{FileStatus, Patch, SnapshotId};

        let commit = "a".repeat(40);
        let end = "b".repeat(40);
        let patch = Patch {
            from: SnapshotId::parse(&commit).unwrap(),
            to: SnapshotId::parse(&end).unwrap(),
            files: vec![FileStatus {
                path: "src/one.rs".to_owned(),
                status: 'M',
                added: 1,
                deleted: 1,
                binary: false,
            }],
            patch: concat!(
                "diff --git a/src/one.rs b/src/one.rs\n",
                "--- a/src/one.rs\n",
                "+++ b/src/one.rs\n",
                "@@ -1 +1 @@\n",
                "-old\n",
                "+new\n",
            )
            .to_owned(),
            cut: false,
            over_capture_limit: false,
        };
        let mut state = checkpoint_state(Path::new("session"), Path::new("work"), patch);
        state.expanded.insert(0);
        let readout = Readout {
            entries: state.entries.clone(),
            selected: state.selected,
            patch: state.patch.clone(),
            diffs: state.diffs.clone(),
            error: None,
        };
        state.needs_refresh = false;
        state.release_payloads();
        assert!(state.patch.is_none());
        assert!(state.diffs.is_empty());
        assert_eq!(state.selected, Some(1));
        assert_eq!(state.entries.len(), 1);
        assert!(state.expanded.contains(&0), "the expanded file survives the release");
        assert!(state.needs_refresh, "opening the drawer must read the patch again");

        let land = state.slot.fill();
        land(Ok(readout));
        state.collect();
        assert!(state.patch.is_some());
        assert!(
            state.expanded.contains(&0),
            "the same checkpoint reload keeps its expanded file"
        );
    }

    /// `collect` runs before the frame's `request`, so an answer that landed for the turn or the
    /// folder the panel has already left would be published before the new read is even queued.
    #[test]
    fn a_readout_that_lands_after_the_selection_or_folder_changed_is_dropped() {
        let readout_of = |state: &ChangesState| Readout {
            entries: state.entries.clone(),
            selected: state.selected,
            patch: state.patch.clone(),
            diffs: state.diffs.clone(),
            error: None,
        };

        let mut state = checkpoint_state(Path::new("session"), Path::new("work"), one_file_patch());
        let land = state.slot.fill();
        land(Ok(readout_of(&state)));
        state.select(2);
        state.collect();
        assert_eq!(
            state.selected,
            Some(2),
            "the answer for the turn being left must not win"
        );
        assert!(
            state.patch.is_none(),
            "the turn being left keeps neither patch nor file rows"
        );
        assert!(state.diffs.is_empty());
        assert!(state.needs_refresh, "the new selection is still owed a read");

        let mut state = checkpoint_state(Path::new("session"), Path::new("work"), one_file_patch());
        // An answer for another folder: publishing it would replace the list and the patch.
        let elsewhere = Readout {
            entries: Vec::new(),
            selected: Some(7),
            patch: None,
            diffs: Vec::new(),
            error: None,
        };
        let land = state.slot.fill();
        land(Ok(elsewhere));
        state.set_context(Some(Path::new("elsewhere")), Some(Path::new("work")));
        state.collect();
        assert_eq!(state.selected, None, "the folder that was left must not be published");
        assert!(state.entries.is_empty());
        assert!(state.patch.is_none());
        assert!(state.needs_refresh);
    }

    fn empty_plan() -> Restore {
        Restore::Clean {
            changes: Vec::new(),
            backup: None,
            kept: Vec::new(),
        }
    }

    fn one_file_patch() -> Patch {
        use barehand_snapshot::{FileStatus, SnapshotId};

        let commit = "a".repeat(40);
        let end = "b".repeat(40);
        Patch {
            from: SnapshotId::parse(&commit).unwrap(),
            to: SnapshotId::parse(&end).unwrap(),
            files: vec![FileStatus {
                path: "src/one.rs".to_owned(),
                status: 'M',
                added: 1,
                deleted: 1,
                binary: false,
            }],
            patch: concat!(
                "diff --git a/src/one.rs b/src/one.rs\n",
                "--- a/src/one.rs\n",
                "+++ b/src/one.rs\n",
                "@@ -1 +1 @@\n",
                "-old\n",
                "+new\n",
            )
            .to_owned(),
            cut: false,
            over_capture_limit: false,
        }
    }

    /// Queue a stand-in preview whose result the test controls, the way `open_confirm` queues a
    /// real one. `turn` and `policy` are the request the answer belongs to.
    fn start_preview(
        state: &mut ChangesState,
        ctx: &Context,
        turn: u32,
        policy: Policy,
        result: impl FnOnce() -> Result<Restore, String> + Send + 'static,
    ) {
        let worker = background::Worker::spawn(ctx, "test-changes-preview", move |_cancel, sender| {
            let _ = sender.send(PreviewOutcome {
                turn,
                policy,
                result: result(),
            });
        })
        .unwrap();
        state.preview = Some(PendingPreview { turn, policy, worker });
        state.confirm = Some(turn);
        state.policy = policy;
        state.plan = None;
    }

    fn settle_preview(state: &mut ChangesState) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.preview.is_some() {
            assert!(std::time::Instant::now() < deadline, "the preview worker timed out");
            state.poll_preview();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn the_undo_confirmation_opens_with_a_loading_state_until_its_plan_is_ready() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = checkpoint_state(session, workdir, one_file_patch());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        start_preview(&mut state, &ctx, 1, Policy::Merge, move || {
            gate.recv().unwrap();
            Ok(empty_plan())
        });
        let mut icons = IconCache::default();
        let mut frame = |state: &mut ChangesState| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(520.0);
                draw(
                    ui,
                    state,
                    Some(session),
                    Some(workdir),
                    &mut icons,
                    Palette::dark(),
                    Language::English,
                );
            });
            let texts = painted_texts(&output);
            output.textures_delta.clear();
            texts
        };

        // While the worker is blocked the confirmation is already open, shows its loading line,
        // and offers Cancel but neither a plan nor the Rewind/Undo action.
        let texts = frame(&mut state);
        assert!(texts.iter().any(|text| text.contains("Preparing undo")), "{texts:?}");
        assert!(!texts.iter().any(|text| text == "Undo"), "{texts:?}");
        assert!(!texts.iter().any(|text| text.starts_with("Plan:")), "{texts:?}");
        assert_eq!(state.confirm, Some(1));
        assert!(state.plan.is_none());
        assert!(state.preview.is_some(), "the preview must still be running");

        release.send(()).unwrap();
        settle_preview(&mut state);
        let texts = frame(&mut state);
        assert!(texts.iter().any(|text| text.starts_with("Plan:")), "{texts:?}");
        assert!(texts.iter().any(|text| text == "Undo"), "{texts:?}");
        assert!(!texts.iter().any(|text| text.contains("Preparing undo")), "{texts:?}");
    }

    #[test]
    fn preview_answers_for_a_superseded_turn_or_policy_are_discarded() {
        let ctx = egui::Context::default();
        let mut state = ChangesState::default();

        // The person switches the policy while the old preview is still running.
        start_preview(&mut state, &ctx, 1, Policy::Merge, || Ok(empty_plan()));
        state.policy = Policy::Force;
        settle_preview(&mut state);
        assert!(state.plan.is_none(), "a stale policy's plan was shown");
        assert_eq!(state.confirm, Some(1));
        assert!(state.error.is_none());

        // The person moves to a different turn before the old answer lands.
        start_preview(&mut state, &ctx, 1, Policy::Merge, || Ok(empty_plan()));
        state.confirm = Some(2);
        settle_preview(&mut state);
        assert!(state.plan.is_none(), "a stale turn's plan was shown");
        assert_eq!(state.confirm, Some(2));

        // The current request's answer is applied and the preview is cleared.
        start_preview(&mut state, &ctx, 2, Policy::Merge, || Ok(empty_plan()));
        settle_preview(&mut state);
        assert!(state.plan.is_some());
        assert_eq!(state.confirm, Some(2));
        assert!(state.preview.is_none());
        assert!(state.error.is_none());
    }

    #[test]
    fn a_failed_preview_closes_the_confirmation_and_reports_the_error() {
        let ctx = egui::Context::default();
        let mut state = ChangesState::default();
        start_preview(&mut state, &ctx, 1, Policy::Merge, || {
            Err("the turn has no end checkpoint".to_owned())
        });
        settle_preview(&mut state);
        assert!(state.confirm.is_none());
        assert!(state.plan.is_none());
        assert!(state.preview.is_none());
        assert_eq!(state.error.as_deref(), Some("the turn has no end checkpoint"));
    }

    #[test]
    fn cancel_closes_the_confirmation_and_drops_the_running_preview() {
        let ctx = egui::Context::default();
        let mut state = ChangesState::default();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        start_preview(&mut state, &ctx, 1, Policy::Merge, move || {
            gate.recv().unwrap();
            Ok(empty_plan())
        });
        state.cancel_confirm();
        assert!(state.preview.is_none(), "Cancel must drop the worker");
        assert!(state.confirm.is_none());
        assert!(state.plan.is_none());
        // Let the orphaned worker finish; its answer has nowhere to go and must not panic.
        release.send(()).unwrap();
    }

    #[test]
    fn releasing_a_closed_panel_cancels_a_running_preview() {
        let ctx = egui::Context::default();
        let mut state = checkpoint_state(Path::new("session"), Path::new("work"), one_file_patch());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        start_preview(&mut state, &ctx, 1, Policy::Merge, move || {
            gate.recv().unwrap();
            Ok(empty_plan())
        });
        state.release_payloads();
        assert!(state.preview.is_none());
        assert!(state.confirm.is_none());
        assert!(state.plan.is_none());
        release.send(()).unwrap();
    }

    #[test]
    fn checkpoint_rows_keep_the_file_row_inset_at_wide_and_narrow_widths() {
        use egui::Shape;

        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let palette = Palette::dark();
        let language = Language::English;
        for width in [640.0_f32, 300.0] {
            let outer = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 34.0));
            let row = checkpoint_row_rect(outer);
            assert!((row.left() - CHANGES_LIST_INSET).abs() < 0.01);
            assert!((row.right() - (width - CHANGES_LIST_INSET)).abs() < 0.01);

            let mut icons = IconCache::default();
            let mut state = checkpoint_state(Path::new("session"), Path::new("work"), one_file_patch());
            state.selected = None;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(width);
                draw(
                    ui,
                    &mut state,
                    Some(Path::new("session")),
                    Some(Path::new("work")),
                    &mut icons,
                    palette,
                    language,
                );
            });
            output.textures_delta.clear();
            let title = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    Shape::Text(text) if text.galley.job.text == "Checkpoint" => Some(text.pos),
                    _ => None,
                })
                .expect("checkpoint title was not painted");
            assert!(
                (title.x - (CHANGES_LIST_INSET + CHANGES_ROW_INNER_INSET)).abs() < 0.01,
                "width {width}: checkpoint title starts at {}, expected wash + inner inset",
                title.x
            );
            let turn = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    Shape::Text(text) if text.galley.job.text == "Turn 1" => Some(text),
                    _ => None,
                })
                .expect("checkpoint turn label was not painted");
            let turn_right = turn.pos.x + turn.galley.size().x;
            assert!(
                (turn_right - (width - CHANGES_LIST_INSET - CHANGES_ROW_INNER_INSET)).abs() < 0.01,
                "width {width}: checkpoint turn label ends at {turn_right}, expected wash - inner inset"
            );
        }
    }

    #[test]
    fn file_row_labels_and_disclosure_sit_on_the_row_midline_with_their_columns() {
        use barehand_snapshot::FileStatus;
        use egui::Shape;

        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        let palette = Palette::dark();
        let file = FileStatus {
            path: "src/a.rs".to_owned(),
            status: 'M',
            added: 3,
            deleted: 1,
            binary: true,
        };
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            let _ = changes_file_row(ui, &file, 0, false, 380.0, palette, Language::English);
        });
        output.textures_delta.clear();
        let row = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Rect(rect)
                    if (rect.rect.height() - 28.0).abs() < 0.01 && (rect.rect.width() - 380.0).abs() < 0.01 =>
                {
                    Some(rect.rect)
                }
                _ => None,
            })
            .expect("file row was not painted");
        let columns = changes_columns(380.0);
        let mut labels = Vec::new();
        let mut disclosure = None;
        for shape in &output.shapes {
            match &shape.shape {
                Shape::Text(text) if matches!(text.galley.job.text.as_str(), "M" | "src/a.rs" | "binary") => {
                    labels.push(text);
                }
                Shape::Path(path) if path.points.len() == 3 => disclosure = Some(path.points.clone()),
                _ => {}
            }
        }
        assert_eq!(labels.len(), 3);
        for label in labels {
            let axis = label.pos.y + widgets::midline_center(&label.galley);
            assert!(
                (axis - row.center().y).abs() < 0.1,
                "{} axis {axis}, row centre {}",
                label.galley.job.text,
                row.center().y
            );
        }
        let path = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.job.text == "src/a.rs" => Some(text.pos),
                _ => None,
            })
            .unwrap();
        assert!((path.x - (row.left() + columns[0])).abs() < 0.01);
        let disclosure = disclosure.expect("disclosure chevron was not painted");
        let chest = Rect::from_points(&disclosure);
        assert!((chest.center().y - row.center().y).abs() < 0.01);
        assert!((chest.center().x - (row.right() - 11.0)).abs() < 0.01);
    }

    #[test]
    fn changes_action_row_clears_the_file_list() {
        use egui::Shape;

        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        let palette = Palette::dark();
        let mut icons = IconCache::default();
        let mut state = checkpoint_state(Path::new("session"), Path::new("work"), one_file_patch());
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(480.0);
            draw(
                ui,
                &mut state,
                Some(Path::new("session")),
                Some(Path::new("work")),
                &mut icons,
                palette,
                Language::English,
            );
        });
        output.textures_delta.clear();
        let row = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Rect(rect)
                    if (rect.rect.height() - 28.0).abs() < 0.01 && (rect.rect.width() - 444.0).abs() < 0.01 =>
                {
                    Some(rect.rect)
                }
                _ => None,
            })
            .expect("file row was not painted");
        let action_top = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Rect(rect) if rect.fill == palette.ink && (rect.rect.height() - 26.0).abs() < 0.01 => {
                    Some(rect.rect.top())
                }
                _ => None,
            })
            .fold(f32::INFINITY, f32::min);
        assert!(action_top.is_finite(), "the Undo action row was not painted");
        assert!(
            action_top - row.bottom() >= CHANGES_ACTIONS_GAP,
            "action row top {action_top}, file row bottom {}",
            row.bottom()
        );
    }

    fn file_revert_fixture() -> (
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
        String,
        String,
    ) {
        let root = std::env::temp_dir().join(format!(
            "barehand-changes-file-revert-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let work = root.join("work");
        let session = root.join("session");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("a.txt"), b"original\n").unwrap();
        std::fs::write(work.join("removed.txt"), b"removed\n").unwrap();
        let git = barehand_snapshot::Git::discover().expect("system git");
        let mut store = Store::with_layout(Layout::for_session(&session, &work), &work, git);
        store.prepare().unwrap();
        let before = store.commit_workdir(0, "edit files").unwrap().id;
        std::fs::write(work.join("a.txt"), b"agent\n").unwrap();
        std::fs::write(work.join("added.txt"), b"agent added\n").unwrap();
        std::fs::remove_file(work.join("removed.txt")).unwrap();
        store.finish_turn(0).unwrap();
        let end = store.manifest().entry(0).unwrap().end.clone().unwrap();
        (root, work, session, before.as_str().to_owned(), end.as_str().to_owned())
    }

    #[test]
    fn single_file_revert_and_recovery_use_distinct_snapshots() {
        let (root, work, session, before, end) = file_revert_fixture();
        for (name, old, new) in [
            ("a.txt", Some("original\n"), Some("agent\n")),
            ("added.txt", None, Some("agent added\n")),
            ("removed.txt", Some("removed\n"), None),
        ] {
            let action = FileAction {
                turn: Some(0),
                from: barehand_snapshot::SnapshotId::parse(&before).unwrap(),
                expected: barehand_snapshot::SnapshotId::parse(&end).unwrap(),
                path: name.to_owned(),
            };
            let receipt = action.apply(&session, &work).unwrap().unwrap();
            assert_eq!(std::fs::read_to_string(work.join(name)).ok().as_deref(), old);
            assert_eq!(receipt.expected.as_str(), before);
            assert_ne!(receipt.from, receipt.expected);
            assert!(receipt.apply(&session, &work).unwrap().is_none());
            assert_eq!(std::fs::read_to_string(work.join(name)).ok().as_deref(), new);
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
