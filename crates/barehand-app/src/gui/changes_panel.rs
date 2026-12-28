//! The Changes tab: per-turn file checkpoints, their diffs, and "Undo these".
//!
//! The turn thread records the checkpoints (`barehand_snapshot::Store::commit_workdir`/`finish_turn`);
//! this panel reads the manifest, diffs a selected turn, and can preview/restore it with the safe merge
//! or overwrite policy. The reads run on the workbench's background worker, so a large manifest or a
//! big patch never holds a frame; confirmed restores run on a separate worker. A 20,000-turn session
//! keeps one `Entry` per row here — a label, two hashes and a time — not a patch per row.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::TryRecvError;

use barehand_core::config::Language;
use barehand_snapshot::{Entry, Layout, Patch, Policy, Store, patch, preview, restore};
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::motion;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, ButtonKind, SegFit, SegMetrics, SegOption, fold_body, layout_text, paint_galley};
use egui::{Color32, Context, CursorIcon, FontId, Id, Pos2, Rect, Sense, Ui, Vec2};

use super::workbench_header;
use crate::gui::background;
use crate::gui::changes_diff::{self, FileDiff};
use crate::gui::i18n::t;

/// Every list row (and its hover/selection wash) keeps the same 18 px inset as Git rows.
const CHANGES_LIST_INSET: f32 = 18.0;
/// Inner label inset inside the 18 px row wash, matching the expanded diff block so labels never
/// touch the rounded wash edge and the wash still reads as the row boundary.
const CHANGES_ROW_INNER_INSET: f32 = 10.0;
/// Gap between the checkpoint rows and the footer actions.
const CHANGES_ACTIONS_GAP: f32 = 16.0;
/// Every file row and the table header above them share this height, so their labels sit on one
/// horizontal centre instead of the header's smaller box floating above the rows.
const CHANGES_ROW_HEIGHT: f32 = 28.0;
/// Maximum receipts kept for the current and for each stashed conversation/folder context.
const MAX_RECOVERIES: usize = 16;
/// Saved conversation/folder pairs, evicted oldest-saved first so leaving a conversation does
/// not lose its "Put it back" offer while the file still matches the reverted version.
const MAX_SAVED_RECEIPT_CONTEXTS: usize = 8;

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

/// What a background preview answers: the summary plus the turn and policy it was computed for, so an
/// answer that was superseded while it ran (the person changed the policy or picked another turn)
/// can never be shown as the current plan.
struct PreviewOutcome {
    turn: u32,
    policy: Policy,
    result: Result<String, String>,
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
    /// The table of the turn that was just left, kept only while its departure plays out: a stale
    /// ghost replays it for one exit instead of the whole table vanishing in the frame the
    /// selection changed. Released when the exit clock ends, or when another departure replaces it.
    leaving: Option<LeavingTurn>,
    /// Last measured bounds of the live checkpoint table, so a departing ghost starts at the exact
    /// place the table stood and its departure viewport never reaches the checkpoint list above it.
    table_rect: Option<Rect>,
    /// Viewport passed to `motion::remember_departure` on the last captured departure.
    last_departure_viewport: Option<Rect>,
    /// Last context that drew the panel, so `release_payloads` (which has no context argument) can
    /// still cancel pending departure cache entries.
    last_ctx: Option<Context>,
    /// Fingerprint of the released patch, so reopening the same checkpoint keeps expanded files
    /// without retaining the patch and parsed diffs while the drawer is closed.
    released_patch: Option<(Option<u32>, usize, u64)>,
    error: Option<String>,
    policy: Policy,
    confirm: Option<u32>,
    /// The confirmation only displays a summary; the worker revalidates the checkpoint on apply.
    plan: Option<String>,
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
    /// Receipts for other conversation/folder pairs: leaving a conversation stashes them here and
    /// returning restores them, so "Put it back" survives a switch while the file still matches.
    saved_recoveries: HashMap<(PathBuf, PathBuf), std::collections::VecDeque<FileAction>>,
    /// The same keys in the order they were last saved, so the cap drops the conversation left
    /// longest ago instead of whichever key the map happens to yield first.
    saved_recoveries_order: std::collections::VecDeque<(PathBuf, PathBuf)>,
    file_job: Option<PendingRestore>,
    /// Last undo presentation painted (loading or plan summary), kept for the duration of the
    /// confirmation fold so closing frames never measure an empty shell.
    undo_retained: Option<(Language, String)>,
    /// Eased crossfade between the loading line (0) and the plan summary (1).
    undo_plan_mix: f32,
    /// Last action result line, kept while its fold closes.
    result_retained: Option<String>,
    /// Last error line, kept while its fold closes.
    error_retained: Option<String>,
}

/// A checkpoint table that is leaving after another turn was selected or the open turn was
/// collapsed: the turn it belonged to, its data, and the time it was parked on.
struct LeavingTurn {
    turn: Option<u32>,
    patch: Option<Patch>,
    diffs: Vec<FileDiff>,
    /// The measured bounds the live table occupied before it was parked.
    rect: Option<Rect>,
    /// The file bodies that were open on the table being left, so the ghost replays them open.
    expanded: HashSet<usize>,
    parked_at: f64,
}

/// How long a leaving checkpoint table is retained: the exit slide plus the entrance that
/// follows it (`motion::DEPARTURE_EXIT_SECONDS` + `motion::DEPARTURE_ENTER_SECONDS`).
const TURN_DEPARTURE_SECONDS: f32 = motion::DEPARTURE_EXIT_SECONDS + motion::DEPARTURE_ENTER_SECONDS;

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
            leaving: None,
            table_rect: None,
            last_departure_viewport: None,
            last_ctx: None,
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
            saved_recoveries: Default::default(),
            saved_recoveries_order: Default::default(),
            file_job: None,
            undo_retained: None,
            undo_plan_mix: 0.0,
            result_retained: None,
            error_retained: None,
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
            || self.leaving.is_some()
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
        // A departure ghost belongs to the closed frame; the drawer has left.
        self.cancel_departure();
        self.table_rect = None;
        self.last_departure_viewport = None;
        self.plan = None;
        self.confirm = None;
        self.preview = None;
        self.result = None;
        self.undo_retained = None;
        self.undo_plan_mix = 0.0;
        self.result_retained = None;
        self.file_action = None;
        self.needs_refresh = true;
    }

    /// At most one table can be leaving. Retire its shapes with its data, even if a long frame
    /// skips the last sample of the departure clock.
    fn cancel_departure(&mut self) {
        if let Some(leaving) = self.leaving.take()
            && let Some(ctx) = &self.last_ctx
        {
            motion::cancel_departure(ctx, turn_departure_key(leaving.turn));
        }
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
        self.cancel_departure();
        let mut saved = std::mem::take(&mut self.saved_recoveries);
        let mut order = std::mem::take(&mut self.saved_recoveries_order);
        if let (Some(old_session), Some(old_workdir)) = (&self.session, &self.requested_for)
            && !self.recoveries.is_empty()
        {
            Self::remember_recoveries(
                &mut saved,
                &mut order,
                (old_session.clone(), old_workdir.clone()),
                std::mem::take(&mut self.recoveries),
            );
        }
        let recoveries = match (session, workdir) {
            (Some(session), Some(workdir)) => {
                let key = (session.to_path_buf(), workdir.to_path_buf());
                order.retain(|known| known != &key);
                saved.remove(&key)
            }
            _ => None,
        };
        *self = Self {
            session: session.map(Path::to_owned),
            requested_for: workdir.map(Path::to_owned),
            policy: self.policy,
            file_job: self.file_job.take(),
            recoveries: recoveries.unwrap_or_default(),
            saved_recoveries: saved,
            saved_recoveries_order: order,
            ..Default::default()
        };
    }

    /// Stash `receipts` under the conversation/folder pair the person has left, then drop the
    /// least recently saved pair when the cap is reached.
    fn remember_recoveries(
        saved: &mut HashMap<(PathBuf, PathBuf), std::collections::VecDeque<FileAction>>,
        order: &mut std::collections::VecDeque<(PathBuf, PathBuf)>,
        key: (PathBuf, PathBuf),
        receipts: std::collections::VecDeque<FileAction>,
    ) {
        order.retain(|known| known != &key);
        order.push_back(key.clone());
        saved.insert(key, receipts);
        while saved.len() > MAX_SAVED_RECEIPT_CONTEXTS {
            let Some(oldest) = order.pop_front() else {
                break;
            };
            saved.remove(&oldest);
        }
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
            Ok::<_, String>((entries, turn, patch, error))
        });
        match outcome {
            Ok((entries, selected, patch, error)) => Readout {
                entries,
                selected,
                // Inline character comparisons are worker work, but need no repository lock.
                diffs: patch
                    .as_ref()
                    .map(|p| changes_diff::parse(&p.patch))
                    .unwrap_or_default(),
                patch,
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
                if !same_patch {
                    // A new file can occupy the old index after a refresh. Do not reveal a different
                    // file or leave a pending destructive action attached to the wrong disclosure.
                    self.expanded.retain(|&index| {
                        let old = self.patch.as_ref().and_then(|p| p.files.get(index));
                        let new = readout.patch.as_ref().and_then(|p| p.files.get(index));
                        old.zip(new).is_some_and(|(a, b)| a.path == b.path)
                    });
                    self.file_action = None;
                }
                if !same_patch || self.patch.is_none() {
                    // Equal refreshes retain the parsed payload and its measured wrap heights.
                    self.diffs = readout.diffs;
                }
                self.entries = readout.entries;
                self.selected = readout.selected;
                self.patch = readout.patch;
                self.released_patch = None;
                self.error = readout.error;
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
        self.cancel_departure();
        self.table_rect = None;
        self.released_patch = None;
        self.expanded.clear();
        self.confirm = None;
        self.plan = None;
        self.preview = None;
        self.undo_retained = None;
        self.undo_plan_mix = 0.0;
        self.result_retained = None;
        self.file_action = None;
    }

    /// Forget whatever a queued read stored, so an answer for a superseded folder or turn is
    /// never published. The next frame's `collect` cannot take it and `request` reads again.
    fn drop_queued_read(&mut self) {
        self.slot = background::Slot::empty();
    }

    /// Park the table currently on screen as the departure ghost before it is replaced. Called
    /// just before the selection changes, with the frame time, so the old turn's heading, file
    /// rows and expanded diffs replay for one exit instead of vanishing in a frame.
    fn park_leaving(&mut self, now: f64) {
        self.cancel_departure();
        if self.patch.is_none() && self.diffs.is_empty() {
            return;
        }
        self.leaving = Some(LeavingTurn {
            turn: self.selected,
            patch: self.patch.take(),
            diffs: std::mem::take(&mut self.diffs),
            rect: self.table_rect.take(),
            expanded: std::mem::take(&mut self.expanded),
            parked_at: now,
        });
    }

    /// Drop the parked table once its exit clock has run out, so a stale ghost is not retained
    /// past the transition (nor kept showing if the panel draws nothing for a while).
    fn expire_leaving(&mut self, now: f64) {
        if let Some(leaving) = &self.leaving
            && now - leaving.parked_at >= f64::from(TURN_DEPARTURE_SECONDS)
        {
            self.cancel_departure();
        }
    }

    /// Show one turn's patch; the worker diffs it.
    fn select(&mut self, turn: u32, now: f64) {
        // A readout for the turn being left may already have landed; `collect` runs before the
        // next `request`, so leaving it in the slot would publish the old turn again.
        self.drop_queued_read();
        self.auto_confirm = false;
        self.park_leaving(now);
        self.selected = Some(turn);
        self.confirm = None;
        self.plan = None;
        self.preview = None;
        self.result = None;
        self.file_action = None;
        // The patch on screen belongs to the turn being left; the heading is painted from the
        // new selection, so keeping it would label the old turn's files with the new turn.
        self.patch = None;
        self.released_patch = None;
        // The new turn's file indices have nothing to do with the old turn's open files.
        self.expanded.clear();
        self.needs_refresh = true;
    }

    /// The open turn was clicked again: close it, keeping its table as the departure ghost so it
    /// fades and sinks instead of disappearing in the click frame.
    fn collapse(&mut self, now: f64) {
        self.drop_queued_read();
        self.park_leaving(now);
        self.selected = None;
        self.confirm = None;
        self.plan = None;
        self.preview = None;
        self.result = None;
        self.expanded.clear();
        self.file_action = None;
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
            let _ = sender.send(PreviewOutcome {
                turn,
                policy,
                result: result.map(|plan| plan.summary()),
            });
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
    /// current is dropped; a failure closes the confirmation and reports the error.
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
                self.undo_retained = None;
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
                if let Some(receipt) = receipt {
                    if same {
                        self.recoveries.push_front(receipt);
                        self.recoveries.truncate(MAX_RECOVERIES);
                    } else {
                        // The restore finished after the person left that conversation: keep the
                        // receipt under its own folder so returning still offers "Put it back".
                        let key = (job.session.clone(), job.workdir.clone());
                        let mut entry = self.saved_recoveries.remove(&key).unwrap_or_default();
                        entry.push_front(receipt);
                        entry.truncate(MAX_RECOVERIES);
                        Self::remember_recoveries(
                            &mut self.saved_recoveries,
                            &mut self.saved_recoveries_order,
                            key,
                            entry,
                        );
                    }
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

/// One 18 px status/notice line at the list's 18 px inset. `ui.weak` and a painted galley at the
/// cursor top both inherit a 34 px horizontal row, which would leave 16 px of blank below a
/// one-line message.
fn status_line(ui: &mut Ui, width: f32, text: &str, color: Color32) {
    let galley = layout_text(
        ui.ctx(),
        text,
        FontId::new(12.0, fonts::regular()),
        color,
        width,
        Some(18.0),
    );
    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), galley.size().y), Sense::hover());
    paint_galley(
        &ui.painter().clone(),
        Pos2::new(row.left() + CHANGES_LIST_INSET, row.top()),
        galley,
    );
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
                if let Some(choice) = policy_segment(ui, policy, palette, language) {
                    next = choice;
                }
            });
        });
    });
    (undo, next)
}

/// The undo policy as the shared segmented pill: its inner plate slides between "Keep my later
/// edits" and "Overwrite" on the row clock instead of one button changing its kind in a frame.
/// A pill narrower than the row hugs its right edge (the Settings grammar); on a narrow row it
/// wraps under "Undo these" and stretches across the row, so both labels stay readable.
fn policy_segment(ui: &mut Ui, policy: Policy, palette: Palette, language: Language) -> Option<Policy> {
    let metrics = SegMetrics {
        padding_x: 10.0,
        ..SegMetrics::compact()
    };
    let labels = [
        t(language, "Keep my later edits", "保留我后来的修改"),
        t(language, "Overwrite", "覆盖"),
    ];
    let options = labels.map(|label| SegOption { label, glyph: None });
    let natural = widgets::seg_width(ui, &options, metrics);
    // The pill spans the content width when it does not fit beside the Undo button, and otherwise
    // keeps its measured width, right-aligned to the row edge.
    let available = ui.available_width().max(0.0);
    let pill_width = natural.min(available);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(pill_width.max(1.0), 28.0), Sense::hover());
    let selected = usize::from(policy == Policy::Force);
    let clicked = widgets::paint_segmented(
        ui,
        rect,
        widgets::SegControl {
            options: &options,
            selected,
            metrics,
            id: "changes-undo-policy",
        },
        palette,
        None,
        SegFit::Natural,
    )?;
    Some(if clicked == 0 { Policy::Merge } else { Policy::Force })
}

fn checkpoint_labels(ui: &Ui, rect: Rect, title: &str, turn: &str, palette: Palette) {
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    // Inset the text inside the already-inset row wash without moving the wash itself.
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
    // Preserve the wide layout. On narrow drawers release the 14px breathing room first,
    // then share the remainder without ever painting counts under the disclosure chevron.
    let available = (width - 18.0).max(0.0);
    let status = (available * 0.2).min(26.0);
    let counts = ((available - status) * 0.55).min(86.0);
    let free = available - status - counts;
    let path = free - (free - 40.0).clamp(0.0, 14.0);
    [status, path, counts]
}

fn changes_header_label(ui: &mut Ui, x: f32, column: f32, y: f32, text: &str, palette: Palette, right_aligned: bool) {
    let galley = widgets::truncated_line(
        ui.ctx(),
        text,
        FontId::new(11.0, fonts::regular()),
        palette.faint,
        (column - 6.0).max(0.0),
    );
    // The counts below are right-aligned in their column; the "Change" heading follows them.
    let text_x = if right_aligned {
        x + column - 6.0 - galley.size().x
    } else {
        x
    };
    widgets::paint_galley_text_band_centered(
        &ui.painter().with_clip_rect(Rect::from_min_size(
            Pos2::new(x, y),
            Vec2::new(column, CHANGES_ROW_HEIGHT),
        )),
        text_x,
        y + CHANGES_ROW_HEIGHT * 0.5,
        galley,
    );
}

/// Keep the horizontal row's vertical centring without creating a child Ui for every file.
fn table_row_rect(ui: &mut Ui, width: f32) -> Rect {
    let height = ui.spacing().interact_size.y.max(CHANGES_ROW_HEIGHT);
    let (_, slot) = ui.allocate_space(Vec2::new(ui.available_width(), height));
    Rect::from_min_size(
        Pos2::new(
            slot.left() + CHANGES_LIST_INSET,
            slot.center().y - CHANGES_ROW_HEIGHT * 0.5,
        ),
        Vec2::new(width, CHANGES_ROW_HEIGHT),
    )
}

fn changes_table_header(ui: &mut Ui, width: f32, palette: Palette, language: Language) {
    let rect = table_row_rect(ui, width);
    let columns = changes_columns(width);
    // The status glyph is a one-character column and cannot show a readable heading. Leaving
    // that header cell empty is better than a permanent `St…` ellipsis.
    let mut x = rect.left() + columns[0];
    for (label, column, right_aligned) in [
        (t(language, "File", "文件"), columns[1], false),
        (t(language, "Change", "改动"), columns[2], true),
    ] {
        changes_header_label(ui, x, column, rect.top(), label, palette, right_aligned);
        x += column;
    }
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
    let rect = table_row_rect(ui, width);
    if !ui.is_rect_visible(rect) {
        return false;
    }
    let columns = changes_columns(width);
    let status_color = match file.status {
        'A' => palette.ok,
        'D' => palette.red,
        'M' => palette.amber,
        _ => palette.muted,
    };
    let row_id = ui.make_persistent_id(("changes-file-row", index));
    let response = ui.is_enabled().then(|| ui.interact(rect, row_id, Sense::click()));
    if let Some(response) = &response {
        widgets::paint_row(ui, rect, response, false, palette);
    }
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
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
        (columns[1] - 6.0).max(0.0),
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
        (columns[2] - 6.0).max(0.0),
    );
    widgets::paint_galley_midline_centered(
        &painter,
        rect.left() + columns[0] + columns[1] + columns[2] - 6.0 - counts.size().x,
        rect.center().y,
        counts,
    );
    widgets::disclosure(
        ui,
        ui.painter(),
        row_id.with("changes-file-disclosure"),
        Pos2::new(rect.right() - 11.0, rect.center().y),
        open,
        palette.faint,
    );
    response.is_some_and(|response| {
        response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(t(language, "Show or hide this file's diff", "展开或收起此文件的差异"))
            .clicked()
    })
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
    state.last_ctx = Some(ui.ctx().clone());
    let now = ui.input(|input| input.time);
    state.expire_leaving(now);
    // A preview may have landed since `collect` ran (or the caller drew without collecting): take
    // it before deciding what the confirmation shows this frame.
    state.poll_preview();
    if state.auto_confirm && !state.needs_refresh && !state.slot.pending() && !state.busy() {
        state.auto_confirm = false;
        if let (Some(session), Some(workdir)) = (session, workdir)
            && let Some(turn) = state.selected
            && state.entries.last().is_some_and(|entry| entry.turn == turn)
            && state.patch.is_some()
        {
            // request_undo_latest cleared the old selection before reading. The incoming patch
            // is the live confirmation target, not a departing table.
            state.open_confirm(turn, session, workdir, ui.ctx());
        }
    }
    let full_width = ui.available_width();
    let width = (full_width - 36.0).max(1.0);
    let (Some(session), Some(workdir)) = (session, workdir) else {
        let available = ui.available_size();
        changes_diff::empty_panel(
            ui,
            icons,
            palette,
            "rewind",
            t(language, "No conversation", "没有对话"),
            t(
                language,
                "Start a conversation to record per-turn checkpoints here.",
                "开始一个对话后，这里会记录每轮的检查点。",
            ),
            available,
        );
        return;
    };
    let title_text = if state.entries.is_empty() {
        t(language, "Changes", "改动")
    } else {
        t(language, "Changes · checkpoints", "改动 · 检查点")
    };
    let head = workbench_header::Header {
        site: "changes",
        title: title_text,
        leading_icon: None,
        subtitle: None,
        text_action: None,
        icon: "refresh",
        tooltip: t(language, "Refresh checkpoints", "刷新检查点"),
    }
    .draw(ui, icons, palette);
    if head.icon.clicked() {
        state.request_refresh();
    }
    // The restoring line eases in and out of the layout on the slide clock instead of pushing the
    // list down in one frame. The closed target is registered every frame so a restore opens from
    // zero rather than jumping open.
    fold_body(
        ui,
        Id::unique("changes-restoring"),
        state.busy(),
        full_width,
        0.0,
        true,
        |ui| {
            status_line(
                ui,
                width,
                t(language, "Restoring files…", "正在恢复文件…"),
                palette.muted,
            );
        },
    );
    // The header error line eases open and shut on the slide clock, keeping its last text while
    // its fold closes (for example when a failed undo preview cancels its confirmation).
    if state.error.is_some() && state.error != state.error_retained {
        state.error_retained.clone_from(&state.error);
    }
    fold_body(
        ui,
        Id::unique("changes-error"),
        state.error.is_some(),
        full_width,
        0.0,
        true,
        |ui| {
            if let Some(error) = &state.error_retained {
                ui.add_space(6.0);
                status_line(ui, width, error, palette.red);
                ui.add_space(6.0);
            }
        },
    );
    // "Reading checkpoints…" stands in for the list while the first read is on its way and folds
    // away on the same eased height the list arrives on, so the swap is a height change rather
    // than a frame jump.
    let reading = state.entries.is_empty() && (state.slot.pending() || state.needs_refresh);
    fold_body(
        ui,
        Id::unique("changes-reading"),
        reading,
        full_width,
        0.0,
        true,
        |ui| {
            status_line(
                ui,
                width,
                t(language, "Reading checkpoints…", "正在读取检查点…"),
                palette.muted,
            );
        },
    );
    // The list (or the empty state) eases in on the same clock the placeholder folds away on, so
    // the swap between "Reading checkpoints…" and the checkpoints is a height change.
    let entries_open = !reading;
    let available = ui.available_size();
    fold_body(
        ui,
        Id::unique("changes-entries"),
        entries_open,
        full_width,
        0.0,
        true,
        |ui| {
            if state.entries.is_empty() {
                // Keep painting the last empty state while `changes-entries` folds out so an already
                // displayed empty state eases away with the reading placeholder instead of vanishing.
                changes_diff::empty_panel(
                    ui,
                    icons,
                    palette,
                    "rewind",
                    t(language, "No checkpoints yet", "还没有检查点"),
                    t(
                        language,
                        "Start a turn in this conversation to record a checkpoint.",
                        "在此对话中运行一轮后就会记录检查点。",
                    ),
                    available,
                );
                return;
            }
            let mut choose_undo: Option<u32> = None;
            let mut choose_select: Option<u32> = None;
            let mut collapse = false;
            for (index, outer) in changes_diff::visible_rows(ui, state.entries.len(), 34.0) {
                let entry = &state.entries[state.entries.len() - index - 1];
                let selected = state.selected == Some(entry.turn);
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
                state.select(turn, now);
            }
            if collapse {
                state.collapse(now);
            }
            // The table of the turn being left replays as a ghost (it sinks while it fades) and the next
            // turn's table arrives on the entrance clock keyed by its turn once the ghost is gone. The
            // ghost is keyed by the turn that departed, so it does not depend on the next read landing.
            let departure_key = state.leaving.as_ref().map(|leaving| turn_departure_key(leaving.turn));
            let stage = departure_key.and_then(|key| motion::departure_progress(ui.ctx(), key));
            let Some(selected) = state.selected else {
                // Nothing selected: the ghost (if any) is the only thing left to paint.
                paint_changes_departure(ui, state, departure_key, stage, palette, language, width);
                return;
            };
            ui.add_space(10.0);
            if let Some(patch) = &state.patch {
                // Only sample the entrance clock once a patch is here to paint, and only once the ghost
                // has finished leaving. Keyed by turn and patch identity, so a slow (>0.18 s) diff read
                // starts its fade on the first frame it actually paints.
                let ghost_leaving = stage.is_some_and(|stage| stage.leaving < 1.0);
                let opacity = if ghost_leaving {
                    0.0
                } else {
                    motion::appear(
                        ui.ctx(),
                        Id::unique(("changes-table-enter", selected, patch.from.as_str(), patch.to.as_str())),
                    )
                };
                let table_scope = ui.scope(|ui| {
                    // Borrow only during the table pass; actions below may mutate the rest of the state.
                    let Some(patch) = &state.patch else { return };
                    ui.multiply_opacity(opacity);
                    if opacity <= 0.0 || ghost_leaving {
                        // An invisible incoming table under the ghost never answers a pointer.
                        ui.disable();
                    }
                    table_heading(ui, patch, selected, width, palette, language);
                    let truncated_global = patch.cut || patch.over_capture_limit;
                    let mut toggle_file: Option<usize> = None;
                    let mut execute = None;
                    for (index, file) in patch.files.iter().enumerate() {
                        let open = state.expanded.contains(&index);
                        if changes_file_row(ui, file, index, open, width, palette, language) {
                            toggle_file = Some(index);
                        }
                        // The diff, its file actions and the files below move on the disclosure's eased
                        // height instead of appearing in one frame. The body is rendered while it closes
                        // too, so collapsing is the same clip and fade in reverse.
                        let fold_id = Id::unique(("changes-file", selected, index));
                        // Register the closed endpoint on the click frame. Otherwise
                        // the first open starts at 1 and jumps straight to full height.
                        if open
                            || toggle_file == Some(index)
                            || !motion::fraction_at_rest(ui.ctx(), fold_id.with("progress"), 0.0)
                        {
                            fold_body(ui, fold_id, open, full_width, 0.0, true, |ui| {
                                if !open {
                                    ui.disable();
                                }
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
                                                if let Some(receipt) = state
                                                    .recoveries
                                                    .iter()
                                                    .find(|r| r.path == file.path && r.expected == patch.from)
                                                {
                                                    ui.weak(t(language, "File reverted", "已还原文件"));
                                                    if small_button(
                                                        ui,
                                                        t(language, "Put it back", "找回改动"),
                                                        false,
                                                        false,
                                                        palette,
                                                    ) {
                                                        execute = Some(receipt.clone());
                                                    }
                                                    return;
                                                }
                                                if let Some(action) = file_confirmation(
                                                    ui,
                                                    patch,
                                                    selected,
                                                    index,
                                                    &mut state.file_action,
                                                    palette,
                                                    language,
                                                ) {
                                                    execute = Some(action);
                                                }
                                            });
                                        });
                                    });
                                }
                                file_diff(ui, &state.diffs, index, truncated_global, width, palette, language);
                            });
                        }
                    }
                    if let Some(index) = toggle_file
                        && !state.expanded.remove(&index)
                    {
                        state.expanded.insert(index);
                    }
                    if truncated_global {
                        ui.add_space(4.0);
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
                        let (row, _) =
                            ui.allocate_exact_size(Vec2::new(ui.available_width(), galley.size().y), Sense::hover());
                        paint_galley(
                            &ui.painter().clone(),
                            Pos2::new(row.left() + CHANGES_LIST_INSET, row.top()),
                            galley,
                        );
                    }
                    // The layout's own item spacing already adds 4 px after the last row.
                    ui.add_space((CHANGES_ACTIONS_GAP - ui.spacing().item_spacing.y).max(0.0));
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
                    let has_plan = state.confirm == Some(selected) && state.plan.is_some();
                    // The confirmation block is one region that eases open when "Undo these" starts the
                    // preview and closes when the plan is accepted, the policy changes or Cancel is
                    // pressed. Its two states — the loading line and the plan summary with its Undo
                    // button — crossfade on one shared `motion::fraction` clock (the slide clock), and
                    // the last rendered body is retained for the fold's closing frames so Cancel never
                    // overwrites `fold_body`'s stored height with an empty shell's residual height.
                    let confirm_open = preview_running || has_plan;
                    if confirm_open {
                        if preview_running {
                            state.undo_retained = None;
                        } else if let Some(summary) = &state.plan
                            && state.undo_retained.as_ref().is_none_or(|(lang, _)| *lang != language)
                        {
                            let prefix = t(language, "Plan: ", "计划：");
                            state.undo_retained = Some((language, format!("{prefix}{summary}")));
                        }
                        state.undo_plan_mix =
                            motion::fraction(ui.ctx(), Id::unique("changes-undo-plan-mix"), f32::from(has_plan));
                    }
                    let plan_mix = state.undo_plan_mix;
                    let mut cancel_plan = false;
                    fold_body(
                        ui,
                        Id::unique("changes-undo-confirm"),
                        confirm_open,
                        full_width,
                        0.0,
                        true,
                        |ui| {
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                ui.add_space(18.0);
                                ui.vertical(|ui| {
                                    ui.set_max_width(width);
                                    if let Some((_, summary)) = &state.undo_retained {
                                        let loading_alpha = (1.0 - plan_mix).max(0.0);
                                        if loading_alpha > 0.0 {
                                            // Outgoing loading body overlaps the incoming plan at the
                                            // exact cursor origin. It is paint-only while it fades.
                                            let origin = ui.cursor().min;
                                            let mut overlay = ui.new_child(
                                                egui::UiBuilder::new()
                                                    .id_salt("changes-undo-loading-overlay")
                                                    .max_rect(Rect::from_min_size(origin, Vec2::new(width, 120.0)))
                                                    .layout(egui::Layout::top_down(egui::Align::Min)),
                                            );
                                            overlay.set_clip_rect(ui.clip_rect());
                                            overlay.multiply_opacity(loading_alpha);
                                            overlay.disable();
                                            let _ = draw_undo_body(&mut overlay, width, None, palette, language);
                                        }
                                        let scope = ui.scope(|ui| {
                                            ui.multiply_opacity(plan_mix);
                                            if !confirm_open || plan_mix <= 0.0 {
                                                ui.disable();
                                            }
                                            draw_undo_body(ui, width, Some(summary), palette, language)
                                        });
                                        if confirm_open {
                                            cancel_plan |= scope.inner.cancel;
                                            if scope.inner.undo {
                                                choose_undo = Some(selected);
                                            }
                                        }
                                    } else {
                                        // Loading presentation (also retained while Cancel closes it).
                                        let scope = ui.scope(|ui| {
                                            if !confirm_open {
                                                ui.disable();
                                            }
                                            draw_undo_body(ui, width, None, palette, language)
                                        });
                                        if confirm_open {
                                            cancel_plan |= scope.inner.cancel;
                                        }
                                    }
                                });
                            });
                        },
                    );
                    if cancel_plan {
                        state.cancel_confirm();
                    }
                });
                // Opacity-only entrance: hit rectangles and painted positions stay identical.
                state.table_rect = Some(table_scope.response.rect);
            }
            // The action's result line eases in and out on the slide clock, keeping its last text while
            // closing so starting another action does not cut it off in one frame.
            if state.result.is_some() && state.result != state.result_retained {
                state.result_retained.clone_from(&state.result);
            }
            fold_body(
                ui,
                Id::unique("changes-result"),
                state.result.is_some(),
                full_width,
                0.0,
                true,
                |ui| {
                    if let Some(result) = &state.result_retained {
                        ui.add_space(10.0);
                        status_line(ui, width, result, palette.muted);
                    }
                },
            );
            paint_changes_departure(ui, state, departure_key, stage, palette, language, width);
            if let Some(turn) = choose_undo {
                state.confirm = Some(turn);
                state.undo(ui.ctx(), session, workdir);
            }
        },
    );
}

/// Only the currently confirmed path can consume the pending action. A closing confirmation
/// may still be painted after the user has already picked a different file.
fn file_confirmation(
    ui: &mut Ui,
    patch: &Patch,
    turn: u32,
    index: usize,
    pending: &mut Option<FileAction>,
    palette: Palette,
    language: Language,
) -> Option<FileAction> {
    let file = &patch.files[index];
    let (label, warning) = match file.status {
        'A' => (
            t(language, "Delete file", "删除文件"),
            t(
                language,
                "This deletes the whole file, including any manual edits.",
                "将删除整个文件，包括你手动做的修改。",
            ),
        ),
        'D' => (
            t(language, "Restore file", "恢复文件"),
            t(
                language,
                "Restore the file as it was before this turn?",
                "要将文件恢复到本轮开始之前吗？",
            ),
        ),
        _ => (
            t(language, "Revert entire file", "还原整个文件"),
            t(
                language,
                "Replace the entire file with its version before this turn? This discards later edits, including your own.",
                "要将整个文件还原到本轮开始之前吗？之后的改动（包括手动修改）将丢失。",
            ),
        ),
    };
    let confirming = pending.as_ref().is_some_and(|action| {
        action.turn == Some(turn)
            && action.path == file.path
            && action.from == patch.from
            && action.expected == patch.to
    });
    if !confirming && small_button(ui, label, false, true, palette) {
        *pending = Some(FileAction {
            turn: Some(turn),
            from: patch.from.clone(),
            expected: patch.to.clone(),
            path: file.path.clone(),
        });
    }
    let mut execute = None;
    let width = ui.available_width();
    fold_body(
        ui,
        Id::unique(("changes-file-action", turn, index)),
        confirming,
        width,
        0.0,
        true,
        |ui| {
            if !confirming {
                ui.disable();
            }
            ui.label(egui::RichText::new(&file.path).strong());
            ui.label(warning);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if small_button(ui, label, true, true, palette) && confirming {
                    execute = pending.take();
                }
                if small_button(ui, t(language, "Cancel", "取消"), false, false, palette) && confirming {
                    *pending = None;
                }
            });
        },
    );
    execute
}

/// The departure cache key of a checkpoint table, keyed by the turn that left.
fn turn_departure_key(turn: Option<u32>) -> Id {
    Id::unique(("changes-table-departure", turn.unwrap_or(u32::MAX)))
}

#[derive(Default)]
struct UndoClicks {
    cancel: bool,
    undo: bool,
}

/// One inner body of the undo confirmation: `summary: None` paints the loading line and its
/// Cancel row; `Some(text)` paints the plan summary with `Undo` and `Cancel`. Both share the same
/// line and button geometry so crossfading them at a shared origin never jitters the layout.
fn draw_undo_body(ui: &mut Ui, width: f32, summary: Option<&str>, palette: Palette, language: Language) -> UndoClicks {
    let mut clicks = UndoClicks::default();
    let text = summary.unwrap_or_else(|| {
        t(
            language,
            "Preparing undo — checking what would change…",
            "正在准备撤销 — 正在检查会改动哪些文件…",
        )
    });
    let color = if summary.is_some() { palette.soft } else { palette.muted };
    let galley = layout_text(
        ui.ctx(),
        text,
        FontId::new(12.0, fonts::regular()),
        color,
        width,
        Some(18.0),
    );
    let size = galley.size();
    paint_galley(&ui.painter().clone(), ui.cursor().min, galley);
    ui.allocate_space(size);
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        if summary.is_some() {
            if small_button(ui, t(language, "Undo", "撤销"), true, false, palette) {
                clicks.undo = true;
            }
            ui.add_space(8.0);
        }
        if small_button(ui, t(language, "Cancel", "取消"), false, false, palette) {
            clicks.cancel = true;
        }
    });
    clicks
}

/// Replay the table of the turn that was left: the first frame paints it in place and captures it
/// (`remember_departure`), later frames replay the capture through `paint_departure` so it sinks
/// and fades over the next table. Paint-only: the ghost never answers a pointer. The ghost is drawn
/// at the exact origin of the live table it replaces, and the departure viewport is that ghost's
/// own finite bounds — never `fold_body`'s infinite `max_rect`, which would paint an opaque cover
/// over the checkpoint list above the table.
fn paint_changes_departure(
    ui: &mut Ui,
    state: &mut ChangesState,
    key: Option<Id>,
    stage: Option<motion::DepartureStage>,
    palette: Palette,
    language: Language,
    width: f32,
) {
    let Some(key) = key else {
        return;
    };
    if !motion::enabled(ui.ctx()) {
        // Reduced motion: the table leaves at once, no ghost and nothing to replay.
        state.cancel_departure();
        return;
    }
    let layer = ui.layer_id();
    if let Some(stage) = stage {
        // The replay: `paint_departure` paints the captured table fading and sinking over the new.
        if stage.leaving < 1.0 {
            motion::paint_departure(ui.ctx(), key, layer);
        }
        return;
    }
    // The frame the table left: paint the old table where it stood and capture it for the replay
    // that runs from the next frame on. Once captured, later frames only replay.
    let Some(leaving) = state.leaving.as_ref() else {
        return;
    };
    if leaving.patch.is_none() {
        return;
    }
    if leaving.rect.is_some_and(|rect| !rect.intersects(ui.clip_rect())) {
        state.cancel_departure();
        return;
    }
    let start = motion::mark(ui.ctx(), layer);
    // The ghost is an overlay at the table's exact old origin: `new_child` paints it without
    // allocating space in the flow, so the list below does not grow for a leaving table. The
    // fallback keeps the 10 px gap above a live table for the first paint.
    let fallback_origin = Pos2::new(ui.cursor().min.x, ui.cursor().min.y + 10.0);
    let origin = leaving.rect.map_or(fallback_origin, |rect| rect.min);
    let mut ghost_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("changes-ghost")
            .max_rect(Rect::from_min_size(
                origin,
                Vec2::new(ui.available_width(), f32::INFINITY),
            ))
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    ghost_ui.set_clip_rect(ui.clip_rect());
    ghost_ui.disable();
    ghost_ui.set_opacity(ui.opacity());
    paint_changes_table(&mut ghost_ui, leaving, width, palette, language);
    let viewport = leaving
        .rect
        .unwrap_or_else(|| ghost_ui.min_rect())
        .intersect(ui.clip_rect());
    let end = motion::mark(ui.ctx(), layer);
    if motion::remember_departure(
        ui.ctx(),
        key,
        layer,
        start..end,
        viewport,
        palette.bg,
        Vec2::new(0.0, motion::SINK_TO),
    ) {
        if let Some(leaving) = state.leaving.as_mut() {
            // Subsequent frames replay shapes, never the parsed patch or its wrap cache.
            leaving.patch = None;
            leaving.diffs = Vec::new();
            leaving.expanded = HashSet::new();
        }
        state.last_departure_viewport = Some(viewport);
    }
}

fn table_heading(ui: &mut Ui, patch: &Patch, turn: u32, width: f32, palette: Palette, language: Language) {
    let heading = match language {
        Language::Chinese => format!("{} 个文件 · 第 {turn} 轮", patch.files.len()),
        Language::English => format!(
            "{} file{} · Turn {turn}",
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
    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), galley.size().y), Sense::hover());
    paint_galley(
        &ui.painter().clone(),
        Pos2::new(row.left() + CHANGES_LIST_INSET, row.top()),
        galley,
    );
    ui.add_space(6.0);
    changes_table_header(ui, width, palette, language);
}

fn file_diff(
    ui: &mut Ui,
    diffs: &[FileDiff],
    index: usize,
    cut: bool,
    width: f32,
    palette: Palette,
    language: Language,
) {
    // A cut can lose entire file sections or stop part-way through the final section emitted.
    let truncated = cut && index + 1 >= diffs.len();
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(CHANGES_LIST_INSET);
        egui::Frame::new()
            .fill(palette.codebg)
            .corner_radius(barehand_ui::theme::ROW_RADIUS)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                let inner = (width - 20.0).max(1.0);
                ui.set_width(inner);
                changes_diff::draw(ui, diffs.get(index), truncated, inner, palette, language);
            });
    });
    ui.add_space(2.0);
}

/// Paint one leaving table from its own data (a ghost: callers disable interaction).
fn paint_changes_table(ui: &mut Ui, leaving: &LeavingTurn, width: f32, palette: Palette, language: Language) {
    let Some(patch) = &leaving.patch else {
        return;
    };
    let turn = leaving.turn.unwrap_or_default();
    let full_width = ui.available_width();
    table_heading(ui, patch, turn, width, palette, language);
    for (index, file) in patch.files.iter().enumerate() {
        let open = leaving.expanded.contains(&index);
        let _ = changes_file_row(ui, file, index, open, width, palette, language);
        fold_body(
            ui,
            Id::unique(("changes-ghost-file", turn, index)),
            open,
            full_width,
            0.0,
            true,
            |ui| {
                file_diff(
                    ui,
                    &leaving.diffs,
                    index,
                    patch.cut || patch.over_capture_limit,
                    width,
                    palette,
                    language,
                );
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_snapshot::Restore;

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
        let ink = widgets::ink_bounds(&shape.galley).translate(shape.pos.to_vec2());
        assert!((ink.center().y - axis).abs() < 0.1);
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
    fn the_undo_policy_pill_selects_overwrite_on_a_click() {
        use egui::Shape;

        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut now = 0.0_f64;
        let mut frame = |events: Vec<egui::Event>, policy: Policy| {
            now += 0.02;
            let mut picked = policy;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(536.0);
                    let (_undo, next) = policy_controls(ui, 500.0, policy, Palette::dark(), Language::English);
                    if next != policy {
                        picked = next;
                    }
                },
            );
            output.textures_delta.clear();
            (output, picked)
        };
        let (first, _) = frame(Vec::new(), Policy::Merge);
        let overwrite = first
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.text() == "Overwrite" => Some(text.pos + text.galley.size() * 0.5),
                _ => None,
            })
            .expect("the Overwrite segment was painted");
        // Press and release on the Overwrite segment: the pill reports Policy::Force.
        let button = |pressed| egui::Event::PointerButton {
            pos: overwrite,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(overwrite)], Policy::Merge);
        let (_, still) = frame(vec![button(true)], Policy::Merge);
        assert_eq!(still, Policy::Merge, "pressing alone does not change the policy");
        let (_, picked) = frame(vec![button(false)], Policy::Merge);
        assert_eq!(picked, Policy::Force, "clicking Overwrite selects the overwrite policy");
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
        let mut now = 0.0_f64;
        let mut run = |state: &mut ChangesState| {
            now += 0.05;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            let texts = painted_texts(&output);
            output.textures_delta.clear();
            texts
        };

        // The selected turn's table enters on the entrance clock keyed by the turn, so give it a
        // few frames to arrive before checking the table's rows.
        let mut texts = run(&mut state);
        for _ in 0..8 {
            texts = run(&mut state);
        }
        assert!(texts.iter().any(|text| text == "src/added.rs"), "{texts:?}");
        assert!(texts.iter().any(|text| text == "src/changed.rs"), "{texts:?}");
        assert!(!texts.iter().any(|text| text.contains("+first line")), "{texts:?}");
        assert!(!texts.iter().any(|text| text.contains("+second line")), "{texts:?}");
        assert!(
            !texts.iter().any(|text| text.contains('…')),
            "truncated header: {texts:?}"
        );

        state.expanded.insert(1);
        for _ in 0..8 {
            texts = run(&mut state);
        }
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
        texts = run(&mut state);
        assert!(
            texts.iter().any(|text| text.contains("+second line")),
            "a closing file body must stay while its height eases out: {texts:?}"
        );
        for _ in 0..8 {
            texts = run(&mut state);
        }
        assert!(!texts.iter().any(|text| text.contains("+second line")), "{texts:?}");
    }

    #[test]
    fn a_globally_truncated_patch_explains_the_missing_file_section() {
        use barehand_snapshot::{FileStatus, Patch, SnapshotId};

        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        // A single frame at rest: the table entrance is covered by its own test.
        barehand_ui::motion::set_enabled(&ctx, false);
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
    fn narrow_changes_columns_reserve_the_disclosure_without_overflow() {
        for width in [24.0, 50.0, 90.0, 120.0, 150.0, 210.0, 380.0] {
            let columns = changes_columns(width);
            assert!(columns.iter().all(|w| *w >= 0.0));
            assert!(columns.iter().sum::<f32>() + 18.0 <= width + 0.01);
        }
        assert_eq!(changes_columns(380.0), [26.0, 236.0, 86.0]);
    }

    #[test]
    fn replacing_a_file_at_the_same_index_retires_the_old_disclosure() {
        let mut state = checkpoint_state(Path::new("session"), Path::new("work"), patch_for_path("old.rs"));
        state.expanded.insert(0);
        let patch = patch_for_path("new.rs");
        let readout = Readout {
            entries: state.entries.clone(),
            selected: state.selected,
            diffs: changes_diff::parse(&patch.patch),
            patch: Some(patch),
            error: None,
        };
        state.slot.fill()(Ok(readout));
        state.collect();
        assert!(state.expanded.is_empty());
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
        state.select(2, 0.0);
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
                result: result().map(|plan| plan.summary()),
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
        // Each phase is checked on one frame at rest; the crossfade itself is covered by its own test.
        barehand_ui::motion::set_enabled(&ctx, false);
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
    fn the_table_header_shares_the_file_row_axis_and_the_counts_right_edge() {
        use barehand_snapshot::FileStatus;
        use egui::Shape;

        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        let palette = Palette::dark();
        let width = 444.0;
        let file = FileStatus {
            path: "src/one.rs".to_owned(),
            status: 'M',
            added: 12,
            deleted: 3,
            binary: false,
        };
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(width + 36.0);
            changes_table_header(ui, width, palette, Language::English);
            ui.add_space(4.0);
            let _ = changes_file_row(ui, &file, 0, false, width, palette, Language::English);
        });
        output.textures_delta.clear();
        let text = |label: &str| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    Shape::Text(text) if text.galley.text() == label => Some((text, shape.clip_rect)),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{label:?} was not painted"))
        };
        let axis = |text: &egui::epaint::TextShape| {
            text.pos.y + widgets::text_band(&text.galley).expect("one-line band").center()
        };
        let header = text("Change");
        let path = text("src/one.rs");
        let counts = text("+12 −3");
        // Both the heading and the row label are centred in a box of this height; their own clip
        // rects are those boxes, so the off-box axis must match.
        let header_axis = axis(header.0) - header.1.top();
        let row_axis = axis(path.0) - path.1.top();
        assert!(
            (header_axis - row_axis).abs() < 0.01,
            "Change heading axis {header_axis} below its box top vs file row axis {row_axis}"
        );
        let columns = changes_columns(width);
        let right = CHANGES_LIST_INSET + columns[0] + columns[1] + columns[2] - 6.0;
        for label in [header, counts] {
            let edge = label.0.pos.x + label.0.galley.size().x;
            assert!(
                (edge - right).abs() < 0.01,
                "{:?} ends at {edge}, expected the column's right edge {right}",
                label.0.galley.text()
            );
        }
    }

    #[test]
    fn changes_action_row_clears_the_file_list() {
        use egui::Shape;

        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        // A single frame at rest: the table entrance is covered by its own test.
        barehand_ui::motion::set_enabled(&ctx, false);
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
        let root = crate::test_support::temp_dir("changes-file-revert");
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
    fn undo_latest_previews_the_loaded_table_instead_of_parking_it_as_a_ghost() {
        let (root, work, session, _, _) = file_revert_fixture();
        let mut state = ChangesState::default();
        state.set_context(Some(&session), Some(&work));
        state.request_undo_latest();
        state.needs_refresh = false;
        let land = state.slot.fill();
        land(Ok(ChangesState::read(session.clone(), work.clone(), state.selected)));
        state.collect();
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let mut icons = IconCache::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(520.0);
            draw(
                ui,
                &mut state,
                Some(&session),
                Some(&work),
                &mut icons,
                Palette::dark(),
                Language::English,
            );
        });
        output.drop_without_applying_deltas();
        settle_preview(&mut state);
        assert_eq!(state.confirm, Some(0), "{:?}", state.error);
        assert!(state.plan.is_some());
        assert!(state.patch.is_some() && state.table_rect.is_some());
        assert!(state.leaving.is_none());
        assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "agent\n");
        std::fs::remove_dir_all(root).unwrap();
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

    #[test]
    fn file_restore_receipts_survive_a_conversation_switch() {
        let commit = "a".repeat(40);
        let end = "b".repeat(40);
        let receipt = FileAction {
            turn: None,
            from: barehand_snapshot::SnapshotId::parse(&commit).unwrap(),
            expected: barehand_snapshot::SnapshotId::parse(&end).unwrap(),
            path: "src/one.rs".to_owned(),
        };
        let mut state = ChangesState::default();
        state.set_context(Some(Path::new("session-a")), Some(Path::new("work")));
        state.recoveries.push_front(receipt);
        state.set_context(Some(Path::new("session-b")), Some(Path::new("work")));
        assert!(
            state.recoveries.is_empty(),
            "another conversation in the same folder must not inherit the offer"
        );
        state.set_context(Some(Path::new("session-a")), Some(Path::new("work")));
        assert_eq!(state.recoveries.len(), 1, "returning restores the Put it back offer");
        assert_eq!(state.recoveries[0].path, "src/one.rs");
        assert_eq!(state.recoveries[0].expected.as_str(), end);
        // The saved map stays bounded: one entry per conversation/folder pair.
        assert!(state.saved_recoveries.len() <= MAX_SAVED_RECEIPT_CONTEXTS);
    }

    #[test]
    fn saved_receipts_evict_the_conversation_left_longest_ago() {
        let receipt = |name: &str| FileAction {
            turn: None,
            from: barehand_snapshot::SnapshotId::parse(&"a".repeat(40)).unwrap(),
            expected: barehand_snapshot::SnapshotId::parse(&"b".repeat(40)).unwrap(),
            path: name.to_owned(),
        };
        let mut state = ChangesState::default();
        let count = MAX_SAVED_RECEIPT_CONTEXTS + 2;
        for index in 0..count {
            let session = format!("session-{index}");
            state.set_context(Some(Path::new(&session)), Some(Path::new("work")));
            state.recoveries.push_front(receipt(&format!("file-{index}.rs")));
        }
        // Leaving the last one stashes it too, which pushes the cap over by one.
        state.set_context(Some(Path::new("session-elsewhere")), Some(Path::new("work")));
        let key = |name: &str| (PathBuf::from(name), PathBuf::from("work"));
        assert_eq!(state.saved_recoveries.len(), MAX_SAVED_RECEIPT_CONTEXTS);
        assert!(
            !state.saved_recoveries.contains_key(&key("session-0")),
            "the pair left longest ago is the one dropped"
        );
        assert!(!state.saved_recoveries.contains_key(&key("session-1")));
        assert!(state.saved_recoveries.contains_key(&key("session-2")));
        assert_eq!(state.saved_recoveries_order.len(), state.saved_recoveries.len());
    }

    /// The alpha a text label was painted at (after the painter's opacity), or `None` when the
    /// shape was dropped (fully transparent).
    fn text_alpha(output: &egui::FullOutput, label: &str) -> Option<u8> {
        use egui::Shape;
        output.shapes.iter().find_map(|shape| match &shape.shape {
            Shape::Text(text) if text.galley.job.text == label => text
                .galley
                .rows
                .first()
                .and_then(|row| row.row.visuals.mesh.vertices.first())
                .map(|vertex| vertex.color.a()),
            _ => None,
        })
    }

    #[test]
    fn an_open_turn_table_eases_in_on_the_entrance_clock() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = checkpoint_state(session, workdir, one_file_patch());
        let mut icons = IconCache::default();
        let mut now = 0.0_f64;
        let mut frame = |state: &mut ChangesState| {
            now += 0.02;
            let output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            let alpha = text_alpha(&output, "src/one.rs");
            let mut output = output;
            output.textures_delta.clear();
            alpha
        };
        // First frame: the table's entrance starts at nothing, so the file row is not yet visible.
        assert_eq!(frame(&mut state), None, "the turn's table eases in from transparent");
        let mut saw_partial = false;
        let mut last = None;
        for _ in 0..14 {
            last = frame(&mut state);
            if let Some(alpha) = last {
                assert!(alpha > 0, "an intermediate frame must be faintly visible");
                if alpha < 255 {
                    saw_partial = true;
                }
            }
        }
        assert!(
            saw_partial,
            "the entrance must pass through a translucent frame, not snap"
        );
        assert_eq!(last, Some(255), "the table settles opaque");
    }

    #[test]
    fn collapsing_a_turn_keeps_its_table_as_a_ghost_that_sinks_and_fades() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = checkpoint_state(session, workdir, one_file_patch());
        let mut icons = IconCache::default();
        let now = std::cell::Cell::new(0.0_f64);
        let mut frame = |state: &mut ChangesState| {
            now.set(now.get() + 0.02);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now.get()),
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            let alpha = text_alpha(&output, "src/one.rs");
            output.textures_delta.clear();
            alpha
        };
        for _ in 0..12 {
            frame(&mut state);
        }
        // Click the open turn: its table leaves and the ghost replays it.
        state.collapse(now.get() + 0.02);
        let mut alphas = Vec::new();
        for _ in 0..24 {
            alphas.push(frame(&mut state));
        }
        assert_eq!(
            alphas[0],
            Some(255),
            "the ghost's first frame shows the old table whole"
        );
        assert!(
            alphas.iter().flatten().any(|alpha| *alpha > 0 && *alpha < 255),
            "the ghost fades through translucent frames instead of vanishing: {alphas:?}"
        );
        assert!(state.selected.is_none(), "the turn is closed");
        assert!(
            state.leaving.is_none(),
            "the leaving table is released once its exit ends"
        );
        assert_eq!(alphas[23], None, "the ghost is gone once the exit clock ends");
    }

    #[test]
    fn the_undo_confirmation_crossfades_from_loading_to_plan_instead_of_swapping() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = checkpoint_state(session, workdir, one_file_patch());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        start_preview(&mut state, &ctx, 1, Policy::Merge, move || {
            gate.recv().unwrap();
            Ok(empty_plan())
        });
        let mut icons = IconCache::default();
        let mut now = 0.0_f64;
        let plan_text = format!("Plan: {}", empty_plan().summary());
        let mut frame = |state: &mut ChangesState| {
            now += 0.05;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            let texts = painted_texts(&output);
            let loading = text_alpha(&output, "Preparing undo — checking what would change…");
            let plan = text_alpha(&output, &plan_text);
            output.textures_delta.clear();
            (texts, loading, plan)
        };
        let mut saw_loading = false;
        for _ in 0..6 {
            let (texts, loading, _) = frame(&mut state);
            if texts.iter().any(|text| text.contains("Preparing undo")) && loading.is_some() {
                saw_loading = true;
            }
        }
        assert!(saw_loading, "the loading line must be visible while the preview runs");
        // The plan lands: the block crossfades from the loading line to the plan.
        release.send(()).unwrap();
        settle_preview(&mut state);
        let (_, _, plan) = frame(&mut state);
        assert!(
            plan.is_none_or(|alpha| alpha < 255),
            "the plan fades in instead of appearing at once"
        );
        let mut saw_partial = false;
        let mut settled = None;
        for _ in 0..10 {
            let (_, _, plan) = frame(&mut state);
            if let Some(alpha) = plan {
                if alpha > 0 && alpha < 255 {
                    saw_partial = true;
                }
                settled = Some(alpha);
            }
        }
        assert!(saw_partial, "the plan must pass through a translucent frame");
        assert_eq!(settled, Some(255), "the plan settles opaque");
    }

    #[test]
    fn the_reading_placeholder_folds_away_as_the_checkpoint_list_arrives() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = ChangesState::default();
        state.set_context(Some(session), Some(workdir));
        state.needs_refresh = true;
        let patch = one_file_patch();
        let commit = "a".repeat(40);
        let end = "b".repeat(40);
        let entry: Entry = serde_json::from_value(serde_json::json!({
            "turn": 1, "commit": commit, "end": end, "label": "Checkpoint", "time": 1.0
        }))
        .unwrap();
        let readout = Readout {
            entries: vec![entry],
            selected: Some(1),
            patch: Some(patch.clone()),
            diffs: changes_diff::parse(&patch.patch),
            error: None,
        };
        let mut icons = IconCache::default();
        let mut now = 0.0_f64;
        let mut frame = |state: &mut ChangesState| {
            now += 0.02;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            let texts = painted_texts(&output);
            let height = output.shapes.iter().fold(0.0_f32, |bottom, shape| {
                bottom.max(shape.shape.visual_bounding_rect().bottom())
            });
            output.textures_delta.clear();
            (texts, height)
        };
        let mut placeholders = 0;
        let mut before = 0.0;
        for _ in 0..6 {
            let (texts, height) = frame(&mut state);
            if texts.iter().any(|text| text.contains("Reading checkpoints")) {
                placeholders += 1;
            }
            before = height;
        }
        assert!(placeholders == 6, "the placeholder shows while the first read runs");
        // The read lands: the placeholder folds out while the list arrives.
        let land = state.slot.fill();
        land(Ok(readout));
        state.collect();
        let (mut texts, mut heights) = (Vec::new(), Vec::new());
        for _ in 0..4 {
            let (frame_texts, height) = frame(&mut state);
            texts = frame_texts;
            heights.push(height);
        }
        assert!(
            heights.iter().any(|height| *height > before + 0.5),
            "the list must ease in below the folding placeholder: before {before}, {heights:?}"
        );
        assert!(
            texts.iter().any(|text| text == "src/one.rs"),
            "the list is painted: {texts:?}"
        );
        for _ in 0..14 {
            frame(&mut state);
        }
        let (texts, _) = frame(&mut state);
        assert!(
            !texts.iter().any(|text| text.contains("Reading checkpoints")),
            "the placeholder is released: {texts:?}"
        );
        let (texts, _) = frame(&mut state);
        assert!(
            texts.iter().any(|text| text == "src/one.rs"),
            "the list settles: {texts:?}"
        );
    }

    fn entry_for_turn(turn: u32, label: &str) -> Entry {
        serde_json::from_value(serde_json::json!({
            "turn": turn,
            "commit": "a".repeat(40),
            "end": "b".repeat(40),
            "label": label,
            "time": f64::from(turn)
        }))
        .unwrap()
    }

    fn patch_for_path(path: &str) -> Patch {
        use barehand_snapshot::{FileStatus, SnapshotId};
        Patch {
            from: SnapshotId::parse(&"c".repeat(40)).unwrap(),
            to: SnapshotId::parse(&"d".repeat(40)).unwrap(),
            files: vec![FileStatus {
                path: path.to_owned(),
                status: 'M',
                added: 1,
                deleted: 1,
                binary: false,
            }],
            patch: format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+new\n"),
            cut: false,
            over_capture_limit: false,
        }
    }

    fn find_text_pos(output: &egui::FullOutput, label: &str) -> Option<Pos2> {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.job.text == label => Some(text.pos),
            _ => None,
        })
    }

    #[test]
    fn a_departure_ghost_never_covers_the_checkpoint_list_and_starts_at_the_old_origin() {
        use egui::Shape;

        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let palette = Palette::dark();
        let mut state = checkpoint_state(session, workdir, one_file_patch());
        state.entries = vec![entry_for_turn(1, "Checkpoint one"), entry_for_turn(2, "Checkpoint two")];
        let mut icons = IconCache::default();
        let now = std::cell::Cell::new(0.0_f64);
        let mut frame = |state: &mut ChangesState| {
            now.set(now.get() + 0.02);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now.get()),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(520.0);
                    draw(
                        ui,
                        state,
                        Some(session),
                        Some(workdir),
                        &mut icons,
                        palette,
                        Language::English,
                    );
                },
            );
            let pos = find_text_pos(&output, "src/one.rs");
            let checkpoint_bottom = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    Shape::Text(text)
                        if matches!(
                            text.galley.job.text.as_str(),
                            "Checkpoint one" | "Checkpoint two" | "Turn 1" | "Turn 2"
                        ) =>
                    {
                        Some(text.pos.y + text.galley.size().y)
                    }
                    _ => None,
                })
                .fold(0.0_f32, f32::max);
            let shapes = std::mem::take(&mut output.shapes);
            output.textures_delta.clear();
            (pos, checkpoint_bottom, shapes)
        };
        let mut live_pos = None;
        let mut checkpoint_bottom = 0.0_f32;
        for _ in 0..15 {
            let (pos, bottoms, _) = frame(&mut state);
            live_pos = pos;
            checkpoint_bottom = bottoms;
        }
        let live_pos = live_pos.expect("live file row painted before collapse");
        let table_rect = state.table_rect.expect("live table bounds measured");
        assert!(checkpoint_bottom < table_rect.top());

        state.collapse(now.get() + 0.02);
        let (first_pos, _, _) = frame(&mut state);
        let first_pos = first_pos.expect("ghost paints on the first collapse frame");
        assert!(
            (first_pos.x - live_pos.x).abs() < 0.05 && (first_pos.y - live_pos.y).abs() < 0.05,
            "ghost starts at exact old table origin: first {first_pos:?}, live {live_pos:?}"
        );
        let viewport = state.last_departure_viewport.expect("departure viewport recorded");
        let leaving = state.leaving.as_ref().expect("departure clock still active");
        assert!(
            leaving.patch.is_none() && leaving.diffs.is_empty(),
            "only shapes survive capture"
        );
        assert!(viewport.is_positive() && viewport.height().is_finite() && viewport.height() < 2000.0);
        assert!(
            viewport.top() >= table_rect.top() - 0.05,
            "departure viewport {viewport:?} starts at or below the table top {}",
            table_rect.top()
        );
        assert!(
            viewport.top() > checkpoint_bottom,
            "departure viewport {viewport:?} never reaches checkpoint labels ending at {checkpoint_bottom}"
        );
        assert!(
            viewport.width() <= table_rect.width() + 0.5 && viewport.height() <= table_rect.height() + 0.5,
            "departure viewport {viewport:?} is contained in the table rect {table_rect:?}"
        );

        // Second frame replays `paint_departure`, which fills its recorded viewport with an opaque
        // backdrop. Verify that backdrop is finite and stays below every checkpoint label.
        let (_, _, replay_shapes) = frame(&mut state);
        let replay_cover = replay_shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Rect(rect) if rect.fill == palette.bg => Some(rect.rect),
                _ => None,
            })
            .find(|rect| (rect.width() - viewport.width()).abs() < 2.0);
        let replay_cover = replay_cover.expect("opaque departure backdrop painted on replay frame");
        assert!(replay_cover.height().is_finite() && replay_cover.height() < 2000.0);
        assert!(
            replay_cover.top() > checkpoint_bottom,
            "departure backdrop top {} covers checkpoint list ending at {checkpoint_bottom}",
            replay_cover.top()
        );
    }

    #[test]
    fn a_delayed_checkpoint_patch_still_fades_in_on_arrival() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = checkpoint_state(session, workdir, one_file_patch());
        state.patch = None;
        state.diffs.clear();
        state.needs_refresh = false;
        let mut icons = IconCache::default();
        let mut now = 0.0_f64;
        let mut frame = |state: &mut ChangesState| {
            now += 0.05;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            let alpha = text_alpha(&output, "src/one.rs");
            output.textures_delta.clear();
            alpha
        };
        for _ in 0..12 {
            assert_eq!(frame(&mut state), None, "no patch has arrived, so nothing is painted");
        }
        let patch = one_file_patch();
        state.diffs = changes_diff::parse(&patch.patch);
        state.patch = Some(patch);
        assert!(
            frame(&mut state).is_none_or(|alpha| alpha < 255),
            "the patch fades in from transparent on the first frame it paints"
        );
        let mut saw_partial = false;
        let mut last = None;
        for _ in 0..10 {
            last = frame(&mut state);
            if let Some(alpha) = last
                && alpha > 0
                && alpha < 255
            {
                saw_partial = true;
            }
        }
        assert!(saw_partial, "delayed patch passes through translucent frames");
        assert_eq!(last, Some(255), "delayed patch settles opaque");
    }

    #[test]
    fn an_invisible_incoming_table_does_not_take_clicks_under_the_ghost() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = checkpoint_state(session, workdir, one_file_patch());
        state.entries = vec![entry_for_turn(1, "Checkpoint one"), entry_for_turn(2, "Checkpoint two")];
        let mut icons = IconCache::default();
        let now = std::cell::Cell::new(0.0_f64);
        let mut frame_with = |state: &mut ChangesState, events: Vec<egui::Event>| {
            now.set(now.get() + 0.01);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now.get()),
                    events,
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            output.textures_delta.clear();
            output
        };
        for _ in 0..20 {
            frame_with(&mut state, Vec::new());
        }
        let settled = frame_with(&mut state, Vec::new());
        let row_pos = settled
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.job.text == "src/one.rs" => Some(t.pos + t.galley.size() * 0.5),
                _ => None,
            })
            .expect("settled file row painted");

        // Switch to turn 2 and hand it a patch immediately (a cached/fast read) while turn 1's
        // ghost is still covering the slot. The incoming table is invisible and disabled.
        state.select(2, now.get());
        let incoming = patch_for_path("src/incoming.rs");
        state.diffs = changes_diff::parse(&incoming.patch);
        state.patch = Some(incoming);
        state.needs_refresh = false;

        let click = |pressed: bool| egui::Event::PointerButton {
            pos: row_pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let first = frame_with(&mut state, vec![egui::Event::PointerMoved(row_pos)]);
        assert!(
            text_alpha(&first, "src/incoming.rs").is_none_or(|alpha| alpha == 0),
            "incoming table stays invisible while the ghost is leaving"
        );
        let _ = frame_with(&mut state, vec![click(true)]);
        let _ = frame_with(&mut state, vec![click(false)]);
        assert!(
            !state.expanded.contains(&0),
            "clicking under the ghost must not toggle a file row in the invisible incoming table"
        );

        // Once the ghost is gone and the incoming table has faded in, a click expands its file row.
        for _ in 0..35 {
            frame_with(&mut state, Vec::new());
        }
        let settled = frame_with(&mut state, Vec::new());
        let target = settled
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.job.text == "src/incoming.rs" => Some(t.pos + t.galley.size() * 0.5),
                _ => None,
            })
            .expect("incoming file row painted after ghost exit");
        let click_at = |pos: Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame_with(&mut state, vec![egui::Event::PointerMoved(target)]);
        frame_with(&mut state, vec![click_at(target, true)]);
        frame_with(&mut state, vec![click_at(target, false)]);
        assert!(state.expanded.contains(&0), "the settled incoming table is interactive");
    }

    #[test]
    fn the_changes_empty_state_keeps_painting_while_the_entries_fold_closes() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = ChangesState {
            needs_refresh: false,
            ..ChangesState::default()
        };
        state.set_context(Some(session), Some(workdir));
        state.needs_refresh = false;
        let mut icons = IconCache::default();
        let mut now = 0.0_f64;
        let mut frame = |state: &mut ChangesState| {
            now += 0.02;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            let texts = painted_texts(&output);
            output.textures_delta.clear();
            texts
        };
        for _ in 0..16 {
            frame(&mut state);
        }
        assert!(frame(&mut state).iter().any(|text| text == "No checkpoints yet"));
        let progress_id = Id::unique("changes-entries").with("progress");
        assert!(barehand_ui::motion::fraction_at_rest(&ctx, progress_id, 1.0));

        state.request_refresh();
        let texts = frame(&mut state);
        assert!(
            texts.iter().any(|text| text == "No checkpoints yet"),
            "the displayed empty state stays painted as the refresh starts: {texts:?}"
        );
        // `fold_body` opens the placeholder from stored height 0, so its text paints from the next
        // eased frame onward; while it is arriving, the outgoing empty state is still folding out.
        let texts = frame(&mut state);
        assert!(
            texts.iter().any(|text| text == "No checkpoints yet")
                && texts.iter().any(|text| text.contains("Reading checkpoints")),
            "both bodies overlap mid-fold rather than cutting in one frame: {texts:?}"
        );
        assert!(!barehand_ui::motion::fraction_at_rest(&ctx, progress_id, 0.0));
    }

    #[test]
    fn undo_loading_and_plan_crossfade_and_cancel_keeps_the_retained_height() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = checkpoint_state(session, workdir, one_file_patch());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        start_preview(&mut state, &ctx, 1, Policy::Merge, move || {
            gate.recv().unwrap();
            Ok(empty_plan())
        });
        let mut icons = IconCache::default();
        let mut now = 0.0_f64;
        let plan_text = format!("Plan: {}", empty_plan().summary());
        let loading_text = "Preparing undo — checking what would change…";
        let mut frame = |state: &mut ChangesState| {
            now += 0.03;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            let loading = text_alpha(&output, loading_text);
            let plan = text_alpha(&output, &plan_text);
            output.textures_delta.clear();
            (loading, plan)
        };
        for _ in 0..8 {
            frame(&mut state);
        }
        release.send(()).unwrap();
        settle_preview(&mut state);
        let mut saw_both_partial = false;
        for _ in 0..10 {
            let (loading, plan) = frame(&mut state);
            if let (Some(loading), Some(plan)) = (loading, plan)
                && loading > 0
                && loading < 255
                && plan > 0
                && plan < 255
            {
                saw_both_partial = true;
            }
        }
        assert!(
            saw_both_partial,
            "loading and plan overlap at partial alphas during the crossfade"
        );

        for _ in 0..10 {
            frame(&mut state);
        }
        let fold_id = Id::unique("changes-undo-confirm");
        let height_id = fold_id.with("height");
        let progress_id = fold_id.with("progress");
        let full_height = ctx
            .data(|data| data.get_temp::<f32>(height_id))
            .expect("fold measured its open height");
        assert!(
            full_height > 40.0,
            "open confirmation has its full body height: {full_height}"
        );

        state.cancel_confirm();
        let (_, first_plan_alpha) = frame(&mut state);
        let stored_after_cancel = ctx
            .data(|data| data.get_temp::<f32>(height_id))
            .expect("stored height retained");
        assert!(
            (stored_after_cancel - full_height).abs() < 0.5,
            "Cancel must not overwrite stored height with a residual shell: {full_height} -> {stored_after_cancel}"
        );
        assert!(
            first_plan_alpha.is_some_and(|alpha| alpha > 0),
            "plan text still painted on first Cancel frame"
        );
        assert!(!barehand_ui::motion::fraction_at_rest(&ctx, progress_id, 0.0));
        for _ in 0..25 {
            frame(&mut state);
        }
        assert!(barehand_ui::motion::fraction_at_rest(&ctx, progress_id, 0.0));
        assert_eq!(frame(&mut state).1, None, "closed confirmation releases its body");
    }

    #[test]
    fn changes_error_and_result_lines_ease_out_with_their_last_text() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = checkpoint_state(session, workdir, one_file_patch());
        state.error = Some("header boom".to_owned());
        state.result = Some("Restored cleanly".to_owned());
        let mut icons = IconCache::default();
        let mut now = 0.0_f64;
        let mut frame = |state: &mut ChangesState| {
            now += 0.02;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            let texts = painted_texts(&output);
            output.textures_delta.clear();
            texts
        };
        for _ in 0..16 {
            frame(&mut state);
        }
        state.error = None;
        state.result = None;
        let first_close = frame(&mut state);
        assert!(
            first_close.iter().any(|text| text == "header boom"),
            "error line stays painted while its fold closes: {first_close:?}"
        );
        assert!(
            first_close.iter().any(|text| text == "Restored cleanly"),
            "result line stays painted while its fold closes: {first_close:?}"
        );
        for _ in 0..20 {
            frame(&mut state);
        }
        let settled = frame(&mut state);
        assert!(!settled.iter().any(|text| text == "header boom"));
        assert!(!settled.iter().any(|text| text == "Restored cleanly"));
    }
}
