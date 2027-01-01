//! The Changes tab: per-turn file checkpoints, their diffs, and "Undo these".
//!
//! The turn thread records the checkpoints (`barehand_snapshot::Store::commit_workdir`/`finish_turn`);
//! this panel reads the manifest, diffs a selected turn, and can preview/restore it with the safe merge
//! or overwrite policy. The reads run on the workbench's background worker, so a large manifest or a
//! big patch never holds a frame; confirmed restores run on a separate worker. A 20,000-turn session
//! keeps one `Entry` per row here — a label, two hashes and a time — not a patch per row.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::TryRecvError;

use barehand_core::config::Language;
use barehand_snapshot::restore::Counts;
use barehand_snapshot::{Entry, Layout, Patch, Policy, SnapshotId, Store, patch, preview, restore};
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::motion;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, ButtonKind, fold_body, small_button};
use egui::{Align, Color32, Context, CursorIcon, FontId, Id, Pos2, Rect, Sense, Ui, Vec2};

use super::{review, workbench_header};
use crate::gui::background;
use crate::gui::changes_diff::{self, FileDiff};
use crate::gui::i18n::t;

use super::workbench_header::LEFT_INSET as CHANGES_LIST_INSET;
const CHECKPOINT_HEIGHT: f32 = 34.0;
const CHANGES_ACTIONS_GAP: f32 = 16.0;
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

enum Readout {
    ListOnly(Vec<Entry>),
    Full {
        entries: Vec<Entry>,
        selected: Option<u32>,
        patch: Option<Patch>,
        details: PatchDetails,
        error: Option<String>,
    },
}

/// Compute both the summary and the expandable rows on the reader, outside the repo lock.
#[derive(Clone, Default)]
struct PatchDetails {
    totals: (u64, u64),
    largest: (u64, u64),
    diffs: Vec<FileDiff>,
}

impl PatchDetails {
    fn new(patch: &Patch) -> Self {
        let mut totals = (0u64, 0u64);
        let mut largest = (0, 0);
        for file in &patch.files {
            totals.0 = totals.0.saturating_add(file.added);
            totals.1 = totals.1.saturating_add(file.deleted);
            largest.0 = largest.0.max(file.added);
            largest.1 = largest.1.max(file.deleted);
        }
        Self {
            totals,
            largest,
            diffs: changes_diff::parse(&patch.patch),
        }
    }
}

/// Owned by the selected patch. Changing that patch or dismissing the dialog
/// drops the receiver, so a late result cannot arm a different confirmation.
enum Undo {
    Preparing(background::Worker<Result<usize, String>>),
    Ready { conflicts: usize },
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
    watch: background::FileWatch,
    needs_refresh: bool,
    entries: Vec<Entry>,
    selected: Option<u32>,
    patch: Option<Patch>,
    details: PatchDetails,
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
    /// Snapshot endpoints are immutable. Retain their identity, not a hash of a truncated diff.
    released_patch: Option<(SnapshotId, SnapshotId)>,
    error: Option<String>,
    undo: Option<Undo>,
    result: Option<Counts>,
    /// Indices into `patch.files` whose per-file diff is expanded. Every file starts collapsed.
    expanded: BTreeSet<usize>,
    closing: BTreeSet<usize>,
    auto_confirm: bool,
    all_turns: bool,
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
    /// Last action result line, kept while its fold closes.
    result_retained: Option<(Counts, Language, String)>,
    /// Last error line, kept while its fold closes.
    error_retained: Option<String>,
}

/// A checkpoint table that is leaving after another turn was selected or the open turn was
/// collapsed: the turn it belonged to, its data, and the time it was parked on.
struct LeavingTurn {
    turn: Option<u32>,
    patch: Option<Patch>,
    details: PatchDetails,
    /// The measured bounds the live table occupied before it was parked.
    rect: Option<Rect>,
    /// The file bodies that were open on the table being left, so the ghost replays them open.
    expanded: BTreeSet<usize>,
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
    Turn { turn: u32, counts: Counts },
}

pub(super) struct RestoreReceipt {
    pub session: PathBuf,
    pub result: Result<Option<Counts>, String>,
}

fn restore_details(counts: Counts, language: Language) -> String {
    let Counts {
        restored,
        merged,
        removed,
        conflicts,
        untouched,
    } = counts;
    match language {
        Language::English => format!(
            "Restored: {restored} · Merged: {merged} · Removed: {removed} · Conflicts: {conflicts} · Unchanged: {untouched}"
        ),
        Language::Chinese => {
            format!("已还原 {restored} · 已合并 {merged} · 已移除 {removed} · 冲突 {conflicts} · 未更改 {untouched}")
        }
    }
}

impl Default for ChangesState {
    fn default() -> Self {
        Self {
            session: None,
            watch: background::FileWatch::default(),
            needs_refresh: false,
            entries: Vec::new(),
            selected: None,
            patch: None,
            details: PatchDetails::default(),
            leaving: None,
            table_rect: None,
            last_departure_viewport: None,
            last_ctx: None,
            released_patch: None,
            error: None,
            undo: None,
            result: None,
            expanded: BTreeSet::new(),
            closing: BTreeSet::new(),
            auto_confirm: false,
            all_turns: false,
            requested_for: None,
            slot: background::Slot::empty(),
            file_action: None,
            recoveries: Default::default(),
            saved_recoveries: Default::default(),
            saved_recoveries_order: Default::default(),
            file_job: None,
            result_retained: None,
            error_retained: None,
        }
    }
}

impl ChangesState {
    pub(super) fn showing_empty_patch(&self) -> bool {
        self.patch.as_ref().is_some_and(|patch| patch.files.is_empty())
    }

    /// Mark the checkpoint list stale; the next frame reads it on the worker.
    fn request_refresh(&mut self) {
        self.needs_refresh = true;
    }

    /// Drop the selected patch and parsed file diffs while the workbench is closed. The checkpoint
    /// list, selection and expanded-file indices remain; the next open reloads the same checkpoint
    /// and knows not to collapse it.
    pub(crate) fn release_payloads(&mut self) {
        self.auto_confirm = false;
        let slot_had_result = self.slot.pending();
        let heavy =
            self.patch.is_some() || !self.details.diffs.is_empty() || self.leaving.is_some() || self.undo.is_some();
        if !slot_had_result && !heavy {
            return;
        }
        self.drop_queued_read();
        self.closing.clear();
        if let Some(patch) = self.patch.take() {
            self.released_patch = Some((patch.from, patch.to));
        }
        self.details = PatchDetails::default();
        // A departure ghost belongs to the closed frame; the workbench has left.
        self.cancel_departure();
        self.table_rect = None;
        self.last_departure_viewport = None;
        self.undo = None;
        self.result = None;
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
    pub(crate) fn request_undo_latest(&mut self, session: &Path, workdir: &Path) {
        // Bind now: the next workbench frame may already belong to another conversation.
        self.set_context(Some(session), Some(workdir));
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

    pub(super) fn update(&mut self, ctx: &Context, queue: Option<&mut background::Queue>) {
        let Some(queue) = queue else {
            self.watch.stop();
            if self.slot.pending() {
                self.drop_queued_read();
            }
            return;
        };
        let (Some(session), Some(workdir)) = (&self.session, &self.requested_for) else {
            return;
        };
        if self.slot.pending() || self.busy() {
            return;
        }
        match self.watch.changed(ctx, session, Layout::INDEX_NAME) {
            Ok(changed) => self.needs_refresh |= changed,
            Err(error) => self.error = Some(error.to_string()),
        }
        if !std::mem::take(&mut self.needs_refresh) {
            return;
        }
        let (session, workdir) = (session.clone(), workdir.clone());
        let selected = self.selected;
        let collapsed = selected.is_none() && !self.entries.is_empty();
        let cached = self.patch.as_ref().map(|p| (p.from.clone(), p.to.clone()));
        self.slot.request(queue, move |_| {
            std::panic::catch_unwind(|| Self::read(&session, &workdir, selected, collapsed, cached))
                .unwrap_or_else(|_| Err("The checkpoint reader stopped unexpectedly.".to_owned()))
        });
    }

    fn read(
        session: &Path,
        workdir: &Path,
        selected: Option<u32>,
        collapsed: bool,
        cached: Option<(SnapshotId, SnapshotId)>,
    ) -> Result<Readout, String> {
        let layout = Layout::for_session(session, workdir);
        let repo = layout.repo_dir.clone();
        let mut readout = barehand_snapshot::with_repo_io(&repo, || {
            let mut store = open_store(layout, workdir)?;
            let entries = std::mem::take(&mut store.manifest_mut().entries);
            if collapsed {
                return Ok::<_, String>(Readout::ListOnly(entries));
            }
            let entry = selected
                .and_then(|t| entries.iter().find(|e| e.turn == t))
                .or_else(|| entries.last());
            // Snapshot endpoints are immutable. Appending another turn must not run Git
            // or invalidate the measured diff and confirmation for the selected turn.
            if let Some(e) = entry
                && selected == Some(e.turn)
                && let Some((from, to)) = cached
                && e.commit == from
                && e.end.as_ref() == Some(&to)
            {
                return Ok(Readout::ListOnly(entries));
            }
            let selected = entry.map(|e| e.turn);
            let (patch, error) = match entry {
                Some(e) => load_patch(&store, e),
                None => (None, None),
            };
            Ok(Readout::Full {
                entries,
                selected,
                patch,
                details: PatchDetails::default(),
                error,
            })
        })?;
        if let Readout::Full {
            patch: Some(patch),
            details,
            ..
        } = &mut readout
        {
            *details = PatchDetails::new(patch);
        }
        Ok(readout)
    }

    pub(crate) fn collect(&mut self) {
        self.poll_preview();
        match self.slot.take() {
            Some(Ok(Readout::ListOnly(entries))) => self.entries = entries,
            Some(Ok(Readout::Full {
                entries,
                selected,
                patch,
                details,
                error,
            })) => {
                let same_patch = self.selected == selected
                    && match (&self.patch, &patch) {
                        (Some(current), Some(incoming)) => {
                            current.from == incoming.from
                                && current.to == incoming.to
                                && current.patch == incoming.patch
                        }
                        (None, Some(incoming)) => self
                            .released_patch
                            .as_ref()
                            .is_some_and(|(from, to)| *from == incoming.from && *to == incoming.to),
                        (None, None) => true,
                        (Some(_), None) => false,
                    };
                if !same_patch {
                    self.undo = None;
                    self.result = None;
                    self.result_retained = None;
                    // A new file can occupy the old index after a refresh. Do not reveal a different
                    // file or leave a pending destructive action attached to the wrong disclosure.
                    self.expanded.retain(|&index| {
                        let old = self.patch.as_ref().and_then(|p| p.files.get(index));
                        let new = patch.as_ref().and_then(|p| p.files.get(index));
                        old.zip(new).is_some_and(|(a, b)| a.path == b.path)
                    });
                    self.file_action = None;
                }
                if !same_patch || self.patch.is_none() {
                    // Equal refreshes retain the parsed payload and its measured wrap heights.
                    self.details = details;
                }
                self.entries = entries;
                self.selected = selected;
                self.closing.clear();
                self.patch = patch;
                self.released_patch = None;
                self.error = error;
            }
            Some(Err(error)) => {
                self.clear();
                self.error = Some(error);
            }
            None => {}
        }
    }

    fn clear(&mut self) {
        self.all_turns = false;
        self.entries.clear();
        self.selected = None;
        self.patch = None;
        self.details = PatchDetails::default();
        self.cancel_departure();
        self.table_rect = None;
        self.released_patch = None;
        self.expanded.clear();
        self.closing.clear();
        self.undo = None;
        self.result = None;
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
        if self.patch.is_none() && self.details.diffs.is_empty() {
            return;
        }
        self.leaving = Some(LeavingTurn {
            turn: self.selected,
            patch: self.patch.take(),
            details: std::mem::take(&mut self.details),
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
        self.undo = None;
        self.result = None;
        self.file_action = None;
        // The patch on screen belongs to the turn being left; the heading is painted from the
        // new selection, so keeping it would label the old turn's files with the new turn.
        self.patch = None;
        self.released_patch = None;
        // The new turn's file indices have nothing to do with the old turn's open files.
        self.expanded.clear();
        self.closing.clear();
        self.needs_refresh = true;
    }

    /// The open turn was clicked again: close it, keeping its table as the departure ghost so it
    /// fades and sinks instead of disappearing in the click frame.
    fn collapse(&mut self, now: f64) {
        // A discarded read may also carry a new checkpoint list.
        self.needs_refresh |= self.slot.pending();
        self.drop_queued_read();
        self.park_leaving(now);
        self.selected = None;
        self.undo = None;
        self.result = None;
        self.expanded.clear();
        self.closing.clear();
        self.file_action = None;
    }

    fn toggle_file(&mut self, index: usize) {
        if self.expanded.remove(&index) {
            self.closing.insert(index);
            if self.file_action.as_ref().is_some_and(|a| {
                self.patch
                    .as_ref()
                    .and_then(|p| p.files.get(index))
                    .is_some_and(|f| f.path == a.path)
            }) {
                self.file_action = None;
            }
        } else {
            self.closing.remove(&index);
            self.expanded.insert(index);
        }
    }

    fn open_confirm(&mut self, turn: u32, session: &Path, workdir: &Path, ctx: &Context) {
        self.error = None;
        self.file_action = None;
        let session = session.to_owned();
        let workdir = workdir.to_owned();
        match background::Worker::read(ctx, "barehand-changes-preview", move |cancel| {
            let layout = Layout::for_session(&session, &workdir);
            let repo = layout.repo_dir.clone();
            barehand_snapshot::with_repo_io(&repo, || {
                // A cancelled request may have waited for another operation on this repo.
                if cancel.is_cancelled() {
                    return Err("Undo preview cancelled".into());
                }
                let mut store = open_store(layout, &workdir)?;
                let plan = preview(&mut store, turn, Policy::Merge).map_err(|error| error.to_string())?;
                if matches!(plan, barehand_snapshot::Restore::Blocked { .. }) {
                    return Err(plan.summary());
                }
                Ok(plan.conflicts().len())
            })
        }) {
            Ok(worker) => self.undo = Some(Undo::Preparing(worker)),
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn poll_preview(&mut self) {
        let Some(Undo::Preparing(worker)) = &self.undo else {
            return;
        };
        match worker.try_recv() {
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.finish_preview(Err("Undo preview stopped unexpectedly.".into())),
            Ok(result) => self.finish_preview(result),
        }
    }

    fn finish_preview(&mut self, result: Result<usize, String>) {
        self.undo = match result {
            Ok(conflicts) => Some(Undo::Ready { conflicts }),
            Err(error) => {
                self.error = Some(error);
                None
            }
        };
    }

    pub(super) fn confirming(&self) -> bool {
        self.undo.is_some()
    }

    pub(super) fn undo_prompt(&self, language: Language) -> Option<(String, bool)> {
        let undo = self.undo.as_ref()?;
        let desc = t(
            language,
            "Keep changes: merge your later edits and mark conflicts. Overwrite: restore the affected files to their state before this turn, discarding later edits.",
            "“保留更改”会合并你后续的编辑并标记冲突。“覆盖”将受影响的文件恢复到本轮之前，丢弃后续编辑。",
        );
        let status = match undo {
            Undo::Preparing(_) => t(language, "Checking for conflicts…", "正在检查冲突…").to_owned(),
            Undo::Ready { conflicts } => match language {
                Language::English => format!("Conflicts found: {conflicts}"),
                Language::Chinese => format!("发现 {conflicts} 处冲突"),
            },
        };
        Some((format!("{desc}\n{status}"), matches!(undo, Undo::Ready { .. })))
    }

    pub(super) fn resolve_undo(&mut self, ctx: &Context, choice: Option<Policy>) {
        let (Some(policy), Some(Undo::Ready { .. })) = (choice, self.undo.take()) else {
            return;
        };
        let (Some(turn), Some(patch), Some(session), Some(workdir)) = (
            self.selected,
            self.patch.as_ref(),
            self.session.clone(),
            self.requested_for.clone(),
        ) else {
            return;
        };
        let (from, to) = (patch.from.clone(), patch.to.clone());
        self.start_restore(ctx, &session, &workdir, None, move |session, workdir| {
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
                let counts = result.counts().map_err(|reason| reason.message())?;
                Ok(Applied::Turn { turn, counts })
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

    pub(super) fn poll_restore(&mut self) -> Option<RestoreReceipt> {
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
        let result = match outcome {
            Err(error) => Err(error),
            Ok(Applied::Turn { turn, counts }) => {
                if same && self.selected == Some(turn) {
                    self.result = Some(counts);
                }
                Ok(Some(counts))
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
        };
        Some(RestoreReceipt {
            session: job.session,
            result,
        })
    }
}

fn load_patch(store: &Store, entry: &Entry) -> (Option<Patch>, Option<String>) {
    let Some(end) = &entry.end else {
        return (None, Some("This turn has no end checkpoint yet.".to_owned()));
    };
    match patch::diff(store, &entry.commit, end) {
        Ok(patch) => (Some(patch), None),
        Err(error) => (None, Some(error.to_string())),
    }
}

fn status_line(ui: &mut Ui, width: f32, text: &str, color: Color32) {
    review::text_row(ui, width, text, FontId::new(12.0, fonts::regular()), color, Some(18.0));
}

fn checkpoint_labels(ui: &Ui, rect: Rect, title: &str, turn: &str, palette: Palette) {
    let painter = ui.painter_at(rect);
    let (_, mut inner) = review::timeline_columns(rect);
    let meta = widgets::truncated_line(
        ui.ctx(),
        turn,
        FontId::new(11.0, fonts::regular()),
        palette.violet,
        (inner.width() * 0.5 - 2.0 * review::CHIP_PAD).max(0.0),
    );
    let badge = review::take_right(&mut inner, meta.size().x + 2.0 * review::CHIP_PAD, review::GAP);
    let title = widgets::truncated_line(
        ui.ctx(),
        title,
        FontId::new(12.5, fonts::regular()),
        palette.ink,
        inner.width(),
    );
    review::label(&painter, inner, Align::Min, title);
    review::badge_label(&painter, badge, meta, palette.violet);
}

#[derive(Clone, Copy)]
struct FileColumns {
    status: Rect,
    path: Rect,
    counts: Rect,
    disclosure: Rect,
}

impl FileColumns {
    fn new(row: Rect, count_width: f32) -> Self {
        let mut row = review::item(row);
        let disclosure = review::take_right(&mut row, review::NODE_SIZE, review::GAP);
        let status = review::take_left(&mut row, review::BADGE_HEIGHT, review::GAP);
        // Counts are atomic. Keep the file and disclosure usable rather than
        // ellipsizing one number or leaving a gap for an empty column.
        let counts = if row.width() >= count_width + review::GAP + review::NODE_SIZE {
            review::take_right(&mut row, count_width, review::GAP)
        } else {
            review::take_right(&mut row, 0.0, 0.0)
        };
        Self {
            status,
            path: row,
            counts,
            disclosure,
        }
    }
}

/// Measured once for the table. Totals can be much wider than any individual
/// file, and neither the widest number nor a binary file needs to be on screen.
#[derive(Clone, Copy)]
struct CountColumn {
    width: f32,
    removed: f32,
}

fn changes_table_header(ui: &mut Ui, largest: (u64, u64), palette: Palette, language: Language) -> CountColumn {
    let heading = t(language, "Change", "改动");
    let font = FontId::new(11.0, fonts::regular());
    let ctx = ui.ctx();
    let added = widgets::value_line(ctx, format_args!("+{}", largest.0), review::badge_font(), palette.ok);
    let removed = widgets::value_line(ctx, format_args!("−{}", largest.1), review::badge_font(), palette.red);
    let binary = widgets::line(
        ctx,
        t(language, "binary", "二进制"),
        review::badge_font(),
        palette.faint,
    );
    let counts = CountColumn {
        width: (added.size().x + review::GAP + removed.size().x)
            .max(widgets::line(ctx, heading, font.clone(), palette.faint).size().x)
            .max(binary.size().x)
            .ceil(),
        removed: removed.size().x,
    };
    let columns = FileColumns::new(review::row(ui, review::ROW_HEIGHT), counts.width);
    for (slot, text, align) in [
        (columns.path, t(language, "File", "文件"), Align::Min),
        (columns.counts, heading, Align::Max),
    ] {
        if slot.is_positive() {
            let galley = widgets::truncated_line(ui.ctx(), text, font.clone(), palette.faint, slot.width());
            review::label(ui.painter(), slot, align, galley);
        }
    }
    counts
}

/// Only open and still-closing disclosures have variable height. Reserve each run
/// between them as a single virtual list, including in the departure snapshot.
fn file_rows(
    ui: &mut Ui,
    count: usize,
    active: impl Iterator<Item = usize>,
    mut paint: impl FnMut(&mut Ui, usize, Rect, bool),
) {
    let mut first = 0;
    for end in active.take_while(|&i| i < count).chain(std::iter::once(count)) {
        for (i, outer) in changes_diff::visible_rows(ui, end - first, review::ROW_HEIGHT) {
            paint(ui, first + i, review::inset(outer), false);
        }
        if end < count {
            let rect = review::row(ui, review::ROW_HEIGHT);
            paint(ui, end, rect, true);
            first = end + 1;
        }
    }
}

fn changes_file_row(
    ui: &Ui,
    file: &barehand_snapshot::FileStatus,
    rect: Rect,
    open: bool,
    counts: CountColumn,
    palette: Palette,
    language: Language,
) -> bool {
    if !ui.is_rect_visible(rect) {
        return false;
    }
    let columns = FileColumns::new(rect, counts.width);
    let status_color = match file.status {
        'A' => palette.ok,
        'D' => palette.red,
        'M' => palette.amber,
        _ => palette.muted,
    };
    let row_id = ui.make_persistent_id(("changes-file-row", &file.path));
    let response = ui.is_enabled().then(|| ui.interact(rect, row_id, Sense::click()));
    if let Some(response) = &response {
        widgets::disclosure_info(response, &file.path, open);
        widgets::paint_row(ui, rect, response, open, palette);
    }
    let painter = ui.painter_at(rect);
    review::badge(
        &painter,
        columns.status,
        file.status.encode_utf8(&mut [0; 4]),
        status_color,
    );
    let elided = review::path(&painter, columns.path, &file.path, palette);
    let binary = t(language, "binary", "二进制");
    let mut added = columns.counts;
    if added.is_positive() {
        if file.binary {
            let text = widgets::line(ui.ctx(), binary, review::badge_font(), palette.faint);
            review::label(&painter, added, Align::Max, text);
        } else {
            let removed = review::take_right(&mut added, counts.removed, review::GAP);
            for (slot, sign, value, ink) in [
                (added, '+', file.added, palette.ok),
                (removed, '−', file.deleted, palette.red),
            ] {
                let text = widgets::value_line(ui.ctx(), format_args!("{sign}{value}"), review::badge_font(), ink);
                review::label(&painter, slot, Align::Max, text);
            }
        }
    }
    widgets::disclosure(
        ui,
        &ui.painter_at(columns.disclosure),
        row_id.with("changes-file-disclosure"),
        columns.disclosure.center(),
        open,
        palette.faint,
    );
    let Some(response) = response else { return false };
    let clicked = response.clicked();
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    if elided || !columns.counts.is_positive() {
        response.on_hover_ui(|ui| {
            ui.label(&file.path);
            if file.binary {
                ui.label(binary);
            } else {
                ui.label(format!("+{}  −{}", file.added, file.deleted));
            }
        });
    }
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
    state.last_ctx = Some(ui.ctx().clone());
    let now = ui.input(|input| input.time);
    state.expire_leaving(now);
    if state.auto_confirm && !state.needs_refresh && !state.slot.pending() && !state.busy() {
        state.auto_confirm = false;
        if let (Some(session), Some(workdir)) = (session, workdir)
            && let Some(turn) = state.selected
            && state.entries.last().is_some_and(|entry| entry.turn == turn)
            && state.patch.as_ref().is_some_and(|patch| !patch.files.is_empty())
        {
            // request_undo_latest cleared the old selection before reading. The incoming patch
            // is the live confirmation target, not a departing table.
            state.open_confirm(turn, session, workdir, ui.ctx());
        }
    }
    let full_width = ui.available_width();
    let width = review::width(full_width);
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
        action: Some(("refresh", t(language, "Refresh checkpoints", "刷新检查点"))),
    }
    .draw(ui, icons, palette);
    if head.clicked() {
        state.request_refresh();
    }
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
    // Crossfade at a fixed origin. A shrinking status row or a growing clip would
    // move the center used by empty_panel on every frame of the transition.
    let reading = state.entries.is_empty() && (state.slot.pending() || state.needs_refresh);
    let opacity = motion::fraction(ui.ctx(), Id::unique("changes-entries"), f32::from(!reading));
    if opacity < 1.0 {
        let mut status = ui.new_child(egui::UiBuilder::new().id_salt("changes-reading"));
        status.multiply_opacity(1.0 - opacity);
        status_line(
            &mut status,
            width,
            t(language, "Reading checkpoints…", "正在读取检查点…"),
            palette.muted,
        );
    }
    if opacity <= 0.0 {
        return;
    }
    ui.scope_builder(
        egui::UiBuilder::new()
            .id_salt("changes-entries")
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            ui.multiply_opacity(opacity);
            if state.entries.is_empty() {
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
                    ui.available_size(),
                );
                return;
            }
            // Match the checkpoint row pitch across the shorter heading.
            ui.add_space((CHECKPOINT_HEIGHT - workbench_header::ROW_HEIGHT) * 0.5);
            let mut choose_select: Option<u32> = None;
            let mut collapse = false;
            let total = state.entries.len();
            let count = if state.all_turns { total } else { total.min(4) };
            // Retain an older selection alongside the newest three checkpoints.
            let pinned = if total > count {
                state
                    .selected
                    .and_then(|turn| state.entries.binary_search_by_key(&turn, |e| e.turn).ok())
                    .filter(|i| *i < total - count)
            } else {
                None
            };
            for (index, outer) in changes_diff::visible_rows(ui, count, CHECKPOINT_HEIGHT) {
                let source = if index + 1 == count {
                    pinned.unwrap_or(total - index - 1)
                } else {
                    total - index - 1
                };
                let entry = &state.entries[source];
                let selected = state.selected == Some(entry.turn);
                let rect = review::inset(outer);
                let response = ui.interact(
                    rect,
                    ui.make_persistent_id(("changes-checkpoint", entry.turn)),
                    Sense::click(),
                );
                review::timeline(ui, &response, selected, index == 0, index + 1 == count, palette);
                let turn = turn_text(language, entry.turn);
                let title = if entry.label.is_empty() {
                    t(language, "Checkpoint", "检查点")
                } else {
                    &entry.label
                };
                response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::Role::Button,
                        response.enabled(),
                        selected,
                        format!("{turn} · {title}"),
                    )
                });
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
            if total > 4 {
                let slot = review::row(ui, 26.0);
                let label = if state.all_turns {
                    t(language, "Show recent", "只看最近").to_owned()
                } else {
                    format!("{}  ·  {total}", t(language, "All checkpoints", "全部检查点"))
                };
                if widgets::button_at(
                    ui,
                    slot,
                    &label,
                    ButtonKind::Quiet,
                    Id::unique("checkpoint-list"),
                    palette,
                ) {
                    if state.all_turns {
                        ui.scroll_to_rect(head.rect, Some(egui::Align::Min));
                    }
                    state.all_turns = !state.all_turns;
                }
            }
            if let Some(turn) = choose_select {
                if state.all_turns {
                    ui.scroll_to_rect(head.rect, Some(egui::Align::Min));
                }
                state.all_turns = false;
                state.select(turn, now);
            }
            if collapse {
                state.collapse(now);
            }
            let departure_key = state.leaving.as_ref().map(|leaving| turn_departure_key(leaving.turn));
            let stage = departure_key.and_then(|key| motion::departure_progress(ui.ctx(), key));
            let Some(selected) = state.selected else {
                // Nothing selected: the ghost (if any) is the only thing left to paint.
                paint_changes_departure(ui, state, departure_key, stage, icons, palette, language);
                return;
            };
            ui.add_space(10.0);
            if let Some(patch) = &state.patch {
                // Start the entrance only when the diff is ready and the old table has left.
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
                    if opacity <= 0.0 || state.busy() {
                        ui.disable();
                    }
                    let Some(counts) = begin_file_table(ui, patch, &state.details, selected, icons, palette, language)
                    else {
                        return;
                    };
                    let truncated_global = patch.cut || patch.over_capture_limit;
                    let mut toggle_file: Option<usize> = None;
                    let mut execute = None;
                    let file_id =
                        |index: usize| Id::unique(("changes-file", selected, patch.files[index].path.as_str()));
                    state.closing.retain(|&i| {
                        i < patch.files.len() && !motion::fraction_at_rest(ui.ctx(), file_id(i).with("progress"), 0.0)
                    });
                    file_rows(
                        ui,
                        patch.files.len(),
                        state.expanded.union(&state.closing).copied(),
                        |ui, index, rect, active| {
                            let file = &patch.files[index];
                            let open = state.expanded.contains(&index);
                            let clicked = changes_file_row(ui, file, rect, open, counts, palette, language);
                            if clicked {
                                toggle_file = Some(index);
                            }
                            // Seed the closed endpoint on the click frame, so first open also eases in.
                            if active || clicked {
                                let fold_id = file_id(index);
                                fold_body(ui, fold_id, open, full_width, 0.0, true, |ui| {
                                    if !open {
                                        ui.disable();
                                    }
                                    // Destructive actions live inside the expanded file, never on top of
                                    // its counts, disclosure or click target. Keep confirmation beside it.
                                    if matches!(file.status, 'A' | 'D' | 'M') {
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
                                                            ButtonKind::Secondary,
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
                                    file_diff(
                                        ui,
                                        &state.details.diffs,
                                        index,
                                        truncated_global,
                                        width,
                                        palette,
                                        language,
                                    );
                                });
                            }
                        },
                    );
                    if let Some(index) = toggle_file {
                        state.toggle_file(index);
                    }
                    if truncated_global {
                        ui.add_space(4.0);
                        review::text_row(
                            ui,
                            width,
                            t(
                                language,
                                "Diff truncated — the stored patch is capped at 400,000 characters.",
                                "差异已截断 — 存储的差异最多 400,000 字符。",
                            ),
                            FontId::new(11.0, fonts::regular()),
                            palette.faint,
                            Some(18.0),
                        );
                    }
                    ui.add_space((CHANGES_ACTIONS_GAP - ui.spacing().item_spacing.y).max(0.0));
                    let undo = ui
                        .horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            ui.add_space(CHANGES_LIST_INSET);
                            small_button(ui, t(language, "Undo these", "撤销这些"), ButtonKind::Primary, palette)
                        })
                        .inner;
                    if let Some(action) = execute {
                        state.start_file_action(ui.ctx(), action, session, workdir);
                    } else if undo && !state.busy() {
                        state.open_confirm(selected, session, workdir, ui.ctx());
                    }
                });
                state.table_rect = Some(table_scope.response.rect);
            }
            // The action's result line eases in and out on the slide clock, keeping its last text while
            // closing so starting another action does not cut it off in one frame.
            if let Some(counts) = state.result
                && state
                    .result_retained
                    .as_ref()
                    .is_none_or(|(old, lang, _)| (*old, *lang) != (counts, language))
            {
                state.result_retained = Some((counts, language, restore_details(counts, language)));
            }
            fold_body(
                ui,
                Id::unique("changes-result"),
                state.result.is_some(),
                full_width,
                0.0,
                true,
                |ui| {
                    if let Some((counts, _, text)) = &state.result_retained {
                        ui.add_space(10.0);
                        let color = if counts.conflicts == 0 {
                            palette.muted
                        } else {
                            palette.amber
                        };
                        status_line(ui, width, text, color);
                    }
                },
            );
            paint_changes_departure(ui, state, departure_key, stage, icons, palette, language);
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
    if !confirming && small_button(ui, label, ButtonKind::Danger, palette) {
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
                if small_button(ui, label, ButtonKind::DangerPrimary, palette) && confirming {
                    execute = pending.take();
                }
                if small_button(ui, t(language, "Cancel", "取消"), ButtonKind::Secondary, palette) && confirming {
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

/// Capture once at the old origin. Constrain the replay to the table, never the list above it.
fn paint_changes_departure(
    ui: &mut Ui,
    state: &mut ChangesState,
    key: Option<Id>,
    stage: Option<motion::DepartureStage>,
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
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
        if stage.leaving < 1.0 {
            motion::paint_departure(ui.ctx(), key, layer);
        }
        return;
    }
    let Some(leaving) = state.leaving.as_ref() else { return };
    let Some(patch) = &leaving.patch else { return };
    let offset = if patch.files.is_empty() {
        Vec2::ZERO
    } else {
        Vec2::new(0.0, motion::SINK_TO)
    };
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
    paint_changes_table(&mut ghost_ui, leaving, icons, palette, language);
    let viewport = leaving
        .rect
        .unwrap_or_else(|| ghost_ui.min_rect())
        .intersect(ui.clip_rect());
    let end = motion::mark(ui.ctx(), layer);
    if motion::remember_departure(ui.ctx(), key, layer, start..end, viewport, palette.bg, offset) {
        if let Some(leaving) = state.leaving.as_mut() {
            // Subsequent frames replay shapes, never the parsed patch or its wrap cache.
            leaving.patch = None;
            leaving.details = PatchDetails::default();
            leaving.expanded = BTreeSet::new();
        }
        state.last_departure_viewport = Some(viewport);
    }
}

/// Both the live selection and its departure show the same placeholder in place of the table.
fn begin_file_table(
    ui: &mut Ui,
    patch: &Patch,
    details: &PatchDetails,
    turn: u32,
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
) -> Option<CountColumn> {
    if patch.files.is_empty() {
        changes_diff::empty_panel(
            ui,
            icons,
            palette,
            "rewind",
            t(language, "No changes", "没有改动"),
            t(language, "This turn didn’t change any files.", "本轮没有更改任何文件。"),
            ui.available_size(),
        );
        return None;
    }
    let heading = match language {
        Language::Chinese => format!("{} 个文件 · 第 {turn} 轮", patch.files.len()),
        Language::English => format!(
            "{} file{} · Turn {turn}",
            patch.files.len(),
            if patch.files.len() == 1 { "" } else { "s" }
        ),
    };
    let (added, removed) = details.totals;
    let overview = review::overview(
        ui,
        &heading,
        [
            (added, format!("+{added}"), palette.ok),
            (removed, format!("−{removed}"), palette.red),
        ],
        palette,
    );
    ui.interact(
        overview,
        ui.make_persistent_id(("change-summary", turn)),
        Sense::hover(),
    )
    .on_hover_ui(|ui| {
        ui.label(format!("{heading}   +{added}  −{removed}"));
    });
    Some(changes_table_header(ui, details.largest, palette, language))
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
    review::patch_frame(ui, width, palette, |ui, inner| {
        changes_diff::draw(ui, diffs.get(index), truncated, inner, palette, language);
    });
    ui.add_space(2.0);
}

/// Paint one leaving table from its own data (a ghost: callers disable interaction).
fn paint_changes_table(
    ui: &mut Ui,
    leaving: &LeavingTurn,
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
) {
    let Some(patch) = &leaving.patch else {
        return;
    };
    let turn = leaving.turn.unwrap_or_default();
    let full_width = ui.available_width();
    let width = review::width(full_width);
    let Some(counts) = begin_file_table(ui, patch, &leaving.details, turn, icons, palette, language) else {
        return;
    };
    file_rows(
        ui,
        patch.files.len(),
        leaving.expanded.iter().copied(),
        |ui, index, rect, open| {
            let _ = changes_file_row(ui, &patch.files[index], rect, open, counts, palette, language);
            if !open {
                return;
            }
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
                        &leaving.details.diffs,
                        index,
                        patch.cut || patch.over_capture_limit,
                        width,
                        palette,
                        language,
                    );
                },
            );
        },
    );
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
            crate::gui::context_view::draw(
                ui,
                &mut icons,
                &mut context,
                None,
                crate::gui::context_view::TrimMode::Idle,
                palette,
                language,
            );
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
        let ink = crate::test_support::text_body(shape, &ctx.fonts(|f| f.image()), 1.0);
        assert!((ink.center().y - axis).abs() <= 0.51);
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
            let atlas = ctx.fonts(|fonts| fonts.image());
            for label in &text {
                assert_eq!(label.galley.rows.len(), 1);
                let band_center = crate::test_support::text_axis(label, &atlas, 1.0);
                assert!(
                    (band_center - rect.center().y).abs() <= 0.5,
                    "label band centre {band_center} vs {}",
                    rect.center().y
                );
            }
            output.textures_delta.clear();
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
        let entry = entry_for_turn(1, "Checkpoint");
        let mut state = ChangesState::default();
        state.set_context(Some(session), Some(workdir));
        state.needs_refresh = false;
        state.entries = vec![entry];
        state.selected = Some(1);
        state.details = PatchDetails::new(&patch);
        state.patch = Some(patch);
        state
    }

    #[test]
    fn an_empty_checkpoint_shows_a_placeholder_without_a_table_or_undo() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = checkpoint_state(session, workdir, empty_patch());
        state.auto_confirm = true;
        let mut icons = IconCache::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(320.0);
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
        output.drop_without_applying_deltas();
        assert!(texts.iter().any(|s| s == "No changes"));
        assert!(texts.iter().any(|s| s == "This turn didn’t change any files."));
        assert!(
            !texts
                .iter()
                .any(|s| matches!(s.as_str(), "File" | "Change" | "Undo these"))
        );
        assert!(!state.auto_confirm && !state.confirming());
        assert!(state.table_rect.is_some_and(|rect| rect.is_finite()));
    }

    #[test]
    fn no_changes_stays_fixed_during_read_and_departure() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, true);
        let (session, workdir) = (Path::new("session"), Path::new("work"));
        let mut state = ChangesState::default();
        state.set_context(Some(session), Some(workdir));
        let mut icons = IconCache::default();
        let mut frame = |state: &mut ChangesState, time| {
            let output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 600.0))),
                    ..Default::default()
                },
                |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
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
                },
            );
            let pos = find_text_pos(&output, "No changes");
            output.drop_without_applying_deltas();
            pos
        };
        assert_eq!(frame(&mut state, 0.0), None);
        state = checkpoint_state(session, workdir, empty_patch());
        let positions: Vec<_> = (1..=20).filter_map(|n| frame(&mut state, n as f64 * 0.02)).collect();
        assert!(positions.len() > 10);
        let settled = *positions.last().unwrap();
        assert!(positions.iter().all(|p| *p == settled), "{positions:?}");
        state.collapse(0.42);
        for time in [0.42, 0.44, 0.48, 0.50] {
            assert_eq!(frame(&mut state, time), Some(settled));
        }
        assert_eq!(frame(&mut state, 1.0), None);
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

        state.toggle_file(1);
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
    fn collapsed_files_are_virtualized_around_live_disclosures() {
        let ctx = egui::Context::default();
        let output = ctx.run_ui(Default::default(), |ui| {
            ui.set_width(400.0);
            ui.spacing_mut().item_spacing.y = 4.0;
            let start = ui.cursor().min;
            let pitch = review::ROW_HEIGHT + 4.0;
            let body = 100.0;
            ui.set_clip_rect(Rect::from_min_size(
                start + Vec2::new(0.0, pitch * 9000.0 + body),
                Vec2::new(400.0, pitch * 2.0),
            ));
            let mut visited = Vec::new();
            file_rows(ui, 20000, [20, 19000].into_iter(), |ui, i, _, active| {
                visited.push(i);
                if active {
                    ui.add_space(body);
                }
            });
            assert_eq!(visited, [20, 9000, 9001, 19000]);
            assert_eq!(ui.cursor().top() - start.y, 20000.0 * pitch + 2.0 * body);
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn narrow_changes_columns_reserve_the_disclosure_without_overflow() {
        for width in [24.0, 50.0, 90.0, 120.0, 150.0, 210.0, 380.0] {
            let row = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, review::ROW_HEIGHT));
            let c = FileColumns::new(row, 120.0);
            let slots = [c.status, c.path, c.counts, c.disclosure];
            assert!(
                slots
                    .iter()
                    .all(|slot| review::item(row).contains_rect(*slot) && slot.width() >= 0.0)
            );
            assert!(slots.windows(2).all(|pair| pair[0].right() <= pair[1].left()));
        }
    }

    #[test]
    fn replacing_a_file_at_the_same_index_retires_the_old_disclosure() {
        let mut state = checkpoint_state(Path::new("session"), Path::new("work"), patch_for_path("old.rs"));
        state.expanded.insert(0);
        let patch = patch_for_path("new.rs");
        let readout = Readout::Full {
            entries: state.entries.clone(),
            selected: state.selected,
            details: PatchDetails::new(&patch),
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
        let readout = Readout::Full {
            entries: state.entries.clone(),
            selected: state.selected,
            patch: state.patch.clone(),
            details: state.details.clone(),
            error: None,
        };
        state.needs_refresh = false;
        state.release_payloads();
        assert!(state.patch.is_none());
        assert!(state.details.diffs.is_empty());
        assert_eq!(state.selected, Some(1));
        assert_eq!(state.entries.len(), 1);
        assert!(state.expanded.contains(&0), "the expanded file survives the release");
        assert!(state.needs_refresh, "opening the workbench must read the patch again");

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
        let readout_of = |state: &ChangesState| Readout::Full {
            entries: state.entries.clone(),
            selected: state.selected,
            patch: state.patch.clone(),
            details: state.details.clone(),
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
        assert!(state.details.diffs.is_empty());
        assert!(state.needs_refresh, "the new selection is still owed a read");

        let mut state = checkpoint_state(Path::new("session"), Path::new("work"), one_file_patch());
        // An answer for another folder: publishing it would replace the list and the patch.
        let elsewhere = Readout::Full {
            entries: Vec::new(),
            selected: Some(7),
            patch: None,
            details: PatchDetails::default(),
            error: None,
        };
        let land = state.slot.fill();
        land(Ok(elsewhere));
        state.set_context(Some(Path::new("elsewhere")), Some(Path::new("work")));
        state.collect();
        assert_eq!(state.selected, None, "the folder that was left must not be published");
        assert!(state.entries.is_empty());
        assert!(state.patch.is_none());
        assert!(!state.slot.pending());
    }

    #[test]
    fn changes_follow_the_index_even_across_hidden_replacements() {
        let (root, work, session, _, _) = file_revert_fixture();
        let index = session.join(Layout::INDEX_NAME);
        let parked = root.join("parked.json");
        let ctx = egui::Context::default();
        let mut queue = background::Queue::start(std::sync::Arc::new(|| {})).unwrap();
        let mut state = ChangesState::default();
        state.set_context(Some(&session), Some(&work));
        let mut wait = |state: &mut ChangesState, ready: fn(&ChangesState) -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                state.collect();
                state.update(&ctx, Some(&mut queue));
                if !state.slot.pending() && ready(state) {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "Changes not updated: {:?}",
                    state.error
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        wait(&mut state, |s| s.patch.is_some());
        let patch = state.patch.as_ref().unwrap();
        let endpoints = Some((patch.from.clone(), patch.to.clone()));
        assert!(matches!(
            ChangesState::read(&session, &work, state.selected, false, endpoints),
            Ok(Readout::ListOnly(_))
        ));
        assert!(matches!(
            ChangesState::read(&session, &work, None, true, None),
            Ok(Readout::ListOnly(_))
        ));
        std::fs::rename(&index, &parked).unwrap();
        wait(&mut state, |s| s.entries.is_empty());
        state.update(&ctx, None);
        std::fs::rename(&parked, &index).unwrap();
        wait(&mut state, |s| s.patch.is_some());
        assert_eq!(state.selected, Some(0));
        state.update(&ctx, None);
        let _ = std::fs::remove_dir_all(root);
    }

    fn empty_patch() -> Patch {
        Patch {
            files: Vec::new(),
            patch: String::new(),
            ..one_file_patch()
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

    fn settle_preview(state: &mut ChangesState) {
        if let Some(Undo::Preparing(worker)) = &state.undo {
            let result = worker.recv_timeout(std::time::Duration::from_secs(5));
            state.finish_preview(result.expect("Undo preview did not finish in 5s"));
        }
    }

    #[test]
    fn pending_preview_cannot_apply_or_arm_a_new_selection() {
        let ctx = egui::Context::default();
        for action in 0..4 {
            let mut state = checkpoint_state(Path::new("session"), Path::new("work"), one_file_patch());
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let worker = background::Worker::spawn(&ctx, "test-preview", move |_, sender| {
                gate.recv().unwrap();
                let _ = sender.send(Ok(2));
            })
            .unwrap();
            state.undo = Some(Undo::Preparing(worker));
            assert!(!state.undo_prompt(Language::English).unwrap().1);
            match action {
                0 => state.resolve_undo(&ctx, None),
                1 => state.resolve_undo(&ctx, Some(Policy::Force)),
                2 => state.release_payloads(),
                _ => state.collapse(0.0),
            }
            release.send(()).unwrap();
            state.poll_preview();
            assert!(!state.confirming());
            assert!(!state.busy());
        }
    }

    #[test]
    fn preview_reports_conflicts_or_closes_with_error() {
        let ctx = egui::Context::default();
        let mut state = ChangesState::default();
        for result in [Ok(2), Err("no checkpoint".to_owned())] {
            let worker = background::Worker::spawn(&ctx, "test-preview", move |_, sender| {
                let _ = sender.send(result);
            })
            .unwrap();
            state.undo = Some(Undo::Preparing(worker));
            settle_preview(&mut state);
            if state.error.is_none() {
                let (prompt, ready) = state.undo_prompt(Language::English).unwrap();
                assert!(ready && prompt.contains("Conflicts found: 2"));
            }
        }
        assert!(!state.confirming());
        assert_eq!(state.error.as_deref(), Some("no checkpoint"));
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
            let row = review::inset(outer);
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
                    Shape::Text(text) if text.galley.job.text == "Checkpoint" => {
                        let heading_axis = workbench_header::TOP_INSET + workbench_header::ROW_HEIGHT * 0.5;
                        assert_eq!(shape.clip_rect.center().y - heading_axis, 38.0);
                        Some(text.pos)
                    }
                    _ => None,
                })
                .expect("checkpoint title was not painted");
            assert!(
                (title.x - (CHANGES_LIST_INSET + review::ITEM_PAD + review::NODE_SIZE + review::GAP)).abs() < 0.01,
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
                (turn_right - (width - CHANGES_LIST_INSET - review::ITEM_PAD - review::CHIP_PAD)).abs() < 0.01,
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
            let rect = review::row(ui, review::ROW_HEIGHT);
            let _ = changes_file_row(
                ui,
                &file,
                rect,
                false,
                CountColumn {
                    width: 80.0,
                    removed: 0.0,
                },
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
                    if (rect.rect.height() - 28.0).abs() < 0.01 && (rect.rect.width() - 384.0).abs() < 0.01 =>
                {
                    Some(rect.rect)
                }
                _ => None,
            })
            .expect("file row was not painted");
        let columns = FileColumns::new(row, 80.0);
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
        let atlas = ctx.fonts(|fonts| fonts.image());
        for label in labels {
            let axis = crate::test_support::text_axis(label, &atlas, 1.0);
            assert!(
                (axis - row.center().y).abs() <= 0.5,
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
        assert!((path.x - columns.path.left()).abs() < 0.01);
        let disclosure = disclosure.expect("disclosure chevron was not painted");
        let chest = Rect::from_points(&disclosure);
        assert!((chest.center().y - row.center().y).abs() < 0.01);
        assert!((chest.center().x - (row.right() - review::ITEM_PAD - review::NODE_SIZE * 0.5)).abs() < 0.01);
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
            let counts = changes_table_header(ui, (12, 3), palette, Language::English);
            ui.add_space(4.0);
            let rect = review::row(ui, review::ROW_HEIGHT);
            let _ = changes_file_row(ui, &file, rect, false, counts, palette, Language::English);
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
        let atlas = ctx.fonts(|fonts| fonts.image());
        let axis = |text: &egui::epaint::TextShape| crate::test_support::text_axis(text, &atlas, 1.0);
        let header = text("Change");
        let path = text("src/one.rs");
        let plus = text("+12");
        let counts = text("−3");
        assert!((counts.0.pos.x - (plus.0.pos.x + plus.0.galley.size().x) - review::GAP).abs() < 0.01);
        // Both the heading and the row label are centred in a box of this height; their own clip
        // rects are those boxes, so the off-box axis must match.
        let header_axis = axis(header.0) - header.1.top();
        let row_axis = axis(path.0) - path.1.top();
        assert!(
            (header_axis - row_axis).abs() <= 0.5,
            "Change heading axis {header_axis} below its box top vs file row axis {row_axis}"
        );
        let right = CHANGES_LIST_INSET + width - review::ITEM_PAD - review::NODE_SIZE - review::GAP;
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
    fn review_rows_align_actual_pixels_and_hide_counts_as_a_unit() {
        use crate::test_support::text_ink;
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, true);
        motion::set_enabled(&ctx, false);
        let palette = Palette::dark();
        let path = "开发_gyp/中文Mix_Qy.rs";
        let binary = "tools/资源_jg.bin";
        let make = |name: &str, added, deleted, binary| barehand_snapshot::FileStatus {
            path: name.into(),
            status: 'M',
            added,
            deleted,
            binary,
        };
        let files = [
            make(path, 1234, 7, false),
            make("abc_py.rs", 1, 567, false),
            make(binary, 0, 0, true),
        ];
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            ctx.set_pixels_per_point(scale);
            for language in [Language::Chinese, Language::English] {
                for width in [158.0, 440.0] {
                    let mut rows = [Rect::NOTHING; 4];
                    let output = ctx.run_ui(Default::default(), |ui| {
                        ui.set_width(width);
                        ui.add_space(3.25);
                        rows[0] = review::row(ui, CHECKPOINT_HEIGHT);
                        checkpoint_labels(ui, rows[0], "部署_Qg_y → Build", &turn_text(language, 19), palette);
                        let counts = changes_table_header(ui, (1234, 567), palette, language);
                        for (file, row) in files.iter().zip(&mut rows[1..]) {
                            *row = review::row(ui, review::ROW_HEIGHT);
                            changes_file_row(ui, file, *row, false, counts, palette, language);
                        }
                    });
                    let atlas = ctx.fonts(|f| f.image());
                    let mut right = [None; 2];
                    for (index, row) in rows.iter().enumerate() {
                        let mut axes = Vec::new();
                        let mut end = row.left();
                        for shape in &output.shapes {
                            let egui::Shape::Text(text) = &shape.shape else {
                                continue;
                            };
                            if !row.contains(shape.clip_rect.center()) {
                                continue;
                            }
                            assert!(row.contains_rect(shape.clip_rect));
                            assert!(shape.clip_rect.left() >= end, "overlapping cells on {index}");
                            end = shape.clip_rect.right();
                            let ink = text_ink(text, &atlas, scale);
                            let axis = ink.center().y;
                            assert!(
                                (axis - row.center().y * scale).abs() <= 0.501,
                                "{scale}: {} axis {axis} vs {row:?}",
                                text.galley.text()
                            );
                            axes.push(axis);
                            let label = text.galley.text();
                            if label.starts_with(['+', '−']) {
                                assert!(!text.galley.elided && width == 440.0);
                                let column = usize::from(label.starts_with('−'));
                                let x = text.pos.x + text.galley.size().x;
                                assert_eq!(*right[column].get_or_insert(x), x);
                            }
                        }
                        let expected = if width < 200.0 || index == 0 {
                            2
                        } else if index == 3 {
                            3
                        } else {
                            4
                        };
                        assert_eq!(axes.len(), expected, "{index} at {width}x{scale}");
                        axes.sort_by(f32::total_cmp);
                        assert!(axes.last().unwrap() - axes[0] <= 0.501, "{index} at {scale}: {axes:?}");
                    }
                    output.drop_without_applying_deltas();
                }
            }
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
    fn undo_latest_never_follows_a_switch_before_the_next_frame() {
        let mut state = ChangesState::default();
        let work = Path::new("work");
        let session = Path::new("first");
        state.request_undo_latest(session, work);
        state.set_context(Some(session), Some(work));
        assert!(state.auto_confirm);
        state.set_context(Some(Path::new("second")), Some(work));
        assert!(!state.auto_confirm);
        state.request_undo_latest(session, work);
        state.set_context(Some(session), Some(Path::new("other")));
        assert!(!state.auto_confirm);
    }

    #[test]
    fn undo_latest_previews_the_loaded_table_instead_of_parking_it_as_a_ghost() {
        let (root, work, session, _, _) = file_revert_fixture();
        let mut state = ChangesState::default();
        state.request_undo_latest(&session, &work);
        state.needs_refresh = false;
        let land = state.slot.fill();
        land(ChangesState::read(&session, &work, state.selected, false, None));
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
        assert!(matches!(state.undo, Some(Undo::Ready { .. })), "{:?}", state.error);
        assert!(state.patch.is_some() && state.table_rect.is_some());
        assert!(state.leaving.is_none());
        assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "agent\n");
        // Change an addition after preview but before confirmation. Merge must
        // preserve this new revision, undo the other paths, and leave history alone.
        let files = barehand_core::session::SessionFiles::new(&session);
        let journal = files.journal();
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::fs::write(&journal, b"{\"type\":\"fixture\"}\n").unwrap();
        let before = std::fs::read(&journal).unwrap();
        std::fs::write(work.join("added.txt"), b"local added\n").unwrap();
        state.resolve_undo(&ctx, Some(Policy::Merge));
        assert!(state.busy());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(result) = state.poll_restore() {
                assert_eq!(result.session, session);
                let counts = result.result.unwrap().unwrap();
                assert_eq!(
                    counts,
                    Counts {
                        restored: 2,
                        conflicts: 1,
                        untouched: 1,
                        ..Counts::default()
                    }
                );
                assert_eq!(state.result, Some(counts));
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(std::fs::read(work.join("added.txt")).unwrap(), b"local added\n");
        assert_eq!(std::fs::read(work.join("a.txt")).unwrap(), b"original\n");
        assert_eq!(std::fs::read(work.join("removed.txt")).unwrap(), b"removed\n");
        assert_eq!(std::fs::read(journal).unwrap(), before);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn file_confirmation_still_dispatches_an_independent_background_restore() {
        let (root, work, session, _, _) = file_revert_fixture();
        let mut state = ChangesState::default();
        state.set_context(Some(&session), Some(&work));
        let land = state.slot.fill();
        land(ChangesState::read(&session, &work, Some(0), false, None));
        state.collect();
        let patch = state.patch.as_ref().unwrap();
        let index = patch.files.iter().position(|file| file.path == "a.txt").unwrap();
        state.expanded.insert(index);
        state.file_action = Some(FileAction {
            turn: Some(0),
            from: patch.from.clone(),
            expected: patch.to.clone(),
            path: "a.txt".into(),
        });
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let mut icons = IconCache::default();
        let mut frame = |events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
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
                },
            );
            output.textures_delta.clear();
            output
        };
        frame(vec![]);
        let output = frame(vec![]);
        assert!(
            !painted_texts(&output)
                .iter()
                .any(|t| t == "Overwrite" || t == "Keep changes")
        );
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.text() == "Revert entire file" => Some(t.pos + 0.5 * t.galley.size()),
                _ => None,
            })
            .unwrap();
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(pos), button(true), button(false)]);
        assert!(state.busy() && !state.confirming());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(result) = state.poll_restore() {
                assert_eq!(result.session, session);
                assert_eq!(result.result.unwrap(), None);
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "original\n");
        assert!(work.join("added.txt").exists());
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
    fn the_reading_placeholder_fades_as_the_checkpoint_list_arrives() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let session = Path::new("session");
        let workdir = Path::new("work");
        let mut state = ChangesState::default();
        state.set_context(Some(session), Some(workdir));
        state.needs_refresh = true;
        let patch = one_file_patch();
        let entry = entry_for_turn(1, "Checkpoint");
        let readout = Readout::Full {
            entries: vec![entry],
            selected: Some(1),
            details: PatchDetails::new(&patch),
            patch: Some(patch),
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
            "the list must appear during the crossfade: before {before}, {heights:?}"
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
            leaving.patch.is_none() && leaving.details.diffs.is_empty(),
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
        state.details.diffs.clear();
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
        state.details = PatchDetails::new(&patch);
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
        state.details = PatchDetails::new(&incoming);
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
    fn the_changes_empty_state_crossfades_with_the_reading_status() {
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
        let progress_id = Id::unique("changes-entries");
        assert!(barehand_ui::motion::fraction_at_rest(&ctx, progress_id, 1.0));

        state.request_refresh();
        let texts = frame(&mut state);
        assert!(
            texts.iter().any(|text| text == "No checkpoints yet"),
            "the displayed empty state stays painted as the refresh starts: {texts:?}"
        );
        let texts = frame(&mut state);
        assert!(
            texts.iter().any(|text| text == "No checkpoints yet")
                && texts.iter().any(|text| text.contains("Reading checkpoints")),
            "both bodies paint during the crossfade: {texts:?}"
        );
        assert!(!barehand_ui::motion::fraction_at_rest(&ctx, progress_id, 0.0));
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
        let counts = Counts {
            restored: 2,
            ..Counts::default()
        };
        let details = restore_details(counts, Language::English);
        state.result = Some(counts);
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
            first_close.iter().any(|text| text == &details),
            "result line stays painted while its fold closes: {first_close:?}"
        );
        for _ in 0..20 {
            frame(&mut state);
        }
        let settled = frame(&mut state);
        assert!(!settled.iter().any(|text| text == "header boom"));
        assert!(!settled.iter().any(|text| text == &details));
    }
}
