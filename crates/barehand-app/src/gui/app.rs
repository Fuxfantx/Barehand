//! Window state, input routing and the main conversation surface.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use crate::gui::markdown::{LinkMenuRequest, LinkTarget};
use barehand_agent::{
    AgentEvent, ModelUpdate, Start, SteerMessage, SteerQueue, TurnConfig, TurnOutcome, TurnStatus, prompt_cache_key,
    run_turn, run_turn_with_steer, shell_tool,
};
use barehand_core::CancelToken;
use barehand_core::config::{
    AutoTitles, Config, Density, FontChoice, Language, LeaveMode, Project, ThemeMode, WindowState,
};
use barehand_core::models::{ConnectionConfig, ModelEntry, ModelRef, ServiceAuth};
use barehand_core::paths::Paths;
use barehand_core::script::ShellInstance;
use barehand_core::session::{SessionMeta, SessionStore, TitleSource, title_from_message};
use barehand_core::time::now_unix;
use barehand_core::transcript;
use barehand_http::{HttpTimeouts, WinHttpTransport};
use barehand_platform::instance_cap::{self, ActiveDelegate};
use barehand_platform::power::PowerGuard;
use barehand_provider::{CompletionRequest, FinishReason, StreamSink, complete};
use barehand_ui::brand::{BrandCache, LOCKUP_ASPECT, TAGLINE_ASPECT};
use barehand_ui::fonts;
use barehand_ui::icons::{GlyphStyle, IconCache};
use barehand_ui::motion;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, card, layout_text, line, paint_galley};
use egui::{Color32, Context, CursorIcon, FontId, Id, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2};
use winit::event_loop::EventLoopProxy;

use super::char_to_byte;
use super::context_menu::{ContextAction, ContextMenu};
use super::find;
use super::menubar_history::{self, NavSource, PageKind, State as MenubarHistory};
use super::search::{ContentHit, HistorySearch, SearchCorpus};
use crate::connections::{
    ModelChoice, ModelResolveError, ResolvedConnection, capture_connection, connection_default_effort, default_model,
    extra_body_for, resolve_connections, resolve_model, turn_wire,
};
use crate::gui::UserEvent;
use crate::gui::attachments;
use crate::gui::conversation::{self, BranchRequest, ConvItem, ConversationUiState, LiveTurn, RewindRequest};
use crate::gui::i18n::t;
use crate::gui::timeline;
use crate::model_discovery;
use crate::shells;

#[path = "branch_chip.rs"]
mod branch_chip;
#[path = "confirmation.rs"]
mod confirmation;
#[path = "dispatch.rs"]
mod dispatch;
#[path = "image_viewer.rs"]
mod image_viewer;
#[path = "mentions.rs"]
mod mentions;
#[path = "model_picker.rs"]
pub(super) mod model_picker;
#[path = "outbox.rs"]
mod outbox;
#[path = "overlays.rs"]
mod overlays;
#[path = "profile.rs"]
mod profile;
#[path = "projects.rs"]
mod projects;
use projects::{ProjectAction, ProjectCheck};
#[path = "rewind_dialog.rs"]
mod rewind_dialog;
#[path = "send_media.rs"]
mod send_media;
use send_media::{MediaBatch, MediaMode, SendImage, SendPrepared};
#[path = "session_index.rs"]
mod session_index;
use session_index::{InitialIndex, update_session_index};
#[path = "menubar.rs"]
mod menubar;
#[path = "menubar_order.rs"]
mod menubar_order;
#[path = "settings.rs"]
mod settings;
use super::shortcuts;
#[path = "side_chat.rs"]
mod side_chat;
#[path = "slash.rs"]
mod slash;
#[path = "splash.rs"]
mod splash;
#[path = "titles.rs"]
mod titles;
#[path = "user_commands.rs"]
mod user_commands;
#[path = "welcome_picker.rs"]
mod welcome_picker;
#[path = "workbench.rs"]
mod workbench;
#[cfg(test)]
pub(super) use workbench::git_transition_frame;

const HEADER_HEIGHT: f32 = 64.0;
/// The air between the queued-message list and the composer card when the list is open.
const OUTBOX_GAP: f32 = 8.0;
const CAPTION_WIDTH: f32 = 12.0 + 3.0 * 34.0;
const WORKBENCH_TOGGLE_SPACE: f32 = 30.0 + 8.0;
const SPLITTER_HALF_WIDTH: f32 = 5.0;

fn splitter_id() -> Id {
    Id::unique("workbench-splitter")
}

const HEADER_CRUMB_SIZE: f32 = 11.0;
const HEADER_TITLE_SIZE: f32 = 14.0;
const HEADER_TITLE_LINE: f32 = 21.0;
const BODY_LINE: f32 = 1.55;
const COMPOSER_SCROLL_GUTTER: f32 = 10.0;
const COMPOSER_RADIUS: f32 = barehand_ui::theme::PANEL_RADIUS as f32;
/// A sign-in provider's live model list is refreshed at startup and when the picker opens
/// after this interval. Earlier failed attempts retry no faster than `AUTH_MODELS_RETRY`.
const AUTH_MODELS_FRESH: Duration = Duration::from_secs(600);
const AUTH_MODELS_RETRY: Duration = Duration::from_secs(60);
const CLOSE_ARM_WINDOW: Duration = Duration::from_secs(5);

/// A result can already be in the window's FIFO when Settings changes a profile. Its
/// cancellation token travels with the result, independent of any later reuse of the id.
enum AuthRefresh {
    Loading(CancelToken),
    RetryAt(Instant),
}

impl Drop for AuthRefresh {
    fn drop(&mut self) {
        if let Self::Loading(cancel) = self {
            cancel.cancel();
        }
    }
}

#[derive(Default)]
struct AuthCatalogues(HashMap<String, AuthRefresh>);

impl AuthCatalogues {
    fn pause_for_edit(&mut self, id: &str) {
        // Cancel on the form keeps the automatic catalogue and its existing timer. If a
        // request was interrupted, the next picker open can retry it without a cooldown.
        if let Some(state @ AuthRefresh::Loading(_)) = self.0.get_mut(id) {
            *state = AuthRefresh::RetryAt(Instant::now());
        }
    }

    fn invalidate(&mut self, id: &str) {
        self.0.remove(id);
    }

    fn begin(&mut self, id: &str, saved: Option<&ConnectionConfig>, now: Instant) -> Option<CancelToken> {
        match self.0.get(id) {
            // A nonempty list loaded from Settings is authoritative. Only a catalogue that
            // this window started from an empty list may keep refreshing on the picker timer.
            None if saved.is_some_and(|config| !config.models.is_empty()) => return None,
            Some(AuthRefresh::Loading(_)) => return None,
            Some(AuthRefresh::RetryAt(at)) if now < *at => return None,
            _ => {}
        }
        let cancel = CancelToken::new();
        self.0.insert(id.to_owned(), AuthRefresh::Loading(cancel.clone()));
        Some(cancel)
    }

    fn finish(&mut self, id: &str, cancel: &CancelToken, success: bool, now: Instant) -> bool {
        if cancel.is_cancelled() {
            return false;
        }
        let Some(state @ AuthRefresh::Loading(_)) = self.0.get_mut(id) else {
            return false;
        };
        *state = AuthRefresh::RetryAt(now + if success { AUTH_MODELS_FRESH } else { AUTH_MODELS_RETRY });
        true
    }

    fn apply(
        &mut self,
        cfg: &mut Config,
        id: String,
        service: &str,
        cancel: &CancelToken,
        result: Result<Vec<ModelEntry>, String>,
    ) -> bool {
        let discovered = result.unwrap_or_default();
        if !self.finish(&id, cancel, !discovered.is_empty(), Instant::now()) || discovered.is_empty() {
            return false;
        }
        let is_base = id == service;
        let saved = cfg.connections.entry(id).or_insert_with(|| ConnectionConfig {
            service: (!is_base).then(|| service.to_owned()),
            ..Default::default()
        });
        let mut changed = if saved.models.is_empty() {
            saved.models = discovered;
            true
        } else {
            let changes = model_discovery::merge_models(&mut saved.models, &discovered);
            changes.added > 0 || changes.updated > 0
        };
        if saved
            .default_model
            .as_deref()
            .is_none_or(|model| model.trim().is_empty())
            && let Some(first) = saved.models.first()
        {
            saved.default_model = Some(first.id.clone());
            changed = true;
        }
        changed
    }
}

fn header_crumb_galley(ctx: &Context, text: &str, palette: Palette, width: f32) -> Arc<egui::Galley> {
    let font = FontId::new(HEADER_CRUMB_SIZE, fonts::regular());
    widgets::truncated_line(ctx, text, font, palette.muted, width)
}

fn header_title_galley(ctx: &Context, text: &str, color: Color32, width: f32) -> Arc<egui::Galley> {
    let font = FontId::new(HEADER_TITLE_SIZE, fonts::named(fonts::SEMIBOLD));
    widgets::truncated_line(ctx, text, font, color, width)
}

/// Both the New Conversation page and a regular session title use this one bottom-anchored block:
/// the same type scale, line box and vertical position.
fn header_title_positions(title_x: f32, header_height: f32, crumb_height: f32) -> (Pos2, Pos2) {
    let safe_bottom = (header_height - widgets::EDGE_FADE - 2.0).max(0.0);
    let block_top = (safe_bottom - (crumb_height + HEADER_TITLE_LINE)).max(0.0);
    (
        Pos2::new(title_x, block_top),
        Pos2::new(title_x, block_top + crumb_height),
    )
}

/// All native close routes share the same confirmation window.
fn close_should_wait(running: bool, armed_until: Option<Instant>, now: Instant) -> bool {
    running && !armed_until.is_some_and(|until| until > now)
}

/// Subtract controls from the caption strip, keeping the drag regions disjoint.
fn titlebar_regions(strip: Rect, exclusions: &[Rect], regions: &mut Vec<Rect>) {
    regions.clear();
    regions.push(strip);
    for exclusion in exclusions {
        let exclude = exclusion.intersect(strip);
        if !exclude.is_positive() {
            continue;
        }
        // Descending indices visit the previous pieces exactly once. Any piece moved
        // into a removed slot has already been cut against this control.
        for i in (0..regions.len()).rev() {
            if !regions[i].intersect(exclude).is_positive() {
                continue;
            }
            let region = regions.swap_remove(i);
            if exclude.top() > region.top() {
                regions.push(Rect::from_min_max(region.min, Pos2::new(region.right(), exclude.top())));
            }
            if exclude.bottom() < region.bottom() {
                regions.push(Rect::from_min_max(
                    Pos2::new(region.left(), exclude.bottom()),
                    region.max,
                ));
            }
            let middle_top = exclude.top().max(region.top());
            let middle_bottom = exclude.bottom().min(region.bottom());
            if middle_bottom > middle_top {
                if exclude.left() > region.left() {
                    regions.push(Rect::from_min_max(
                        Pos2::new(region.left(), middle_top),
                        Pos2::new(exclude.left(), middle_bottom),
                    ));
                }
                if exclude.right() < region.right() {
                    regions.push(Rect::from_min_max(
                        Pos2::new(exclude.right(), middle_top),
                        Pos2::new(region.right(), middle_bottom),
                    ));
                }
            }
        }
    }
    regions.retain(|region| region.width() > 0.5 && region.height() > 0.5);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LabelDrag {
    Idle,
    Armed,
    Native,
}

impl LabelDrag {
    // Only a single unmodified press *on an existing highlight* can drag text
    // out. A re-layout in the same frame must not reclassify the new selection.
    fn before_layout(&mut self, ctx: &Context, menu_open: bool) {
        if *self == Self::Native {
            return;
        }
        let plugin = ctx.plugin::<egui::text_selection::LabelSelectionState>();
        let mut labels = plugin.lock();
        if ctx.current_pass_index() == 0
            && let Some((pos, modifiers)) = ctx.input(|i| i.pointer_button_event(egui::PointerButton::Primary, true))
        {
            *self = if !menu_open
                && modifiers == egui::Modifiers::NONE
                && ctx.input(|i| !i.primary_press_is_touch() && i.pointer.press_click_count() == 1)
                && labels.selection_hit(ctx, egui::PointerButton::Primary, pos)
            {
                Self::Armed
            } else {
                Self::Idle
            };
        }
        if !ctx.input(|i| i.pointer.primary_down()) {
            if *self == Self::Armed && ctx.input(|i| i.pointer.primary_released()) {
                labels.clear_selection();
            }
            *self = Self::Idle;
        }
        labels.hold_selection(*self != Self::Idle);
        if *self == Self::Armed && ctx.input(|i| i.pointer.moved_beyond_click()) {
            labels.request_copy();
        }
    }

    fn after_layout(&self, ctx: &Context) {
        if *self == Self::Armed
            && ctx.input(|i| i.pointer.moved_beyond_click())
            && !egui::DragAndDrop::has_any_payload(ctx)
            && let Some(text) = ctx
                .plugin::<egui::text_selection::LabelSelectionState>()
                .lock()
                .selected_text()
        {
            egui::DragAndDrop::set_payload(ctx, egui::text_selection::DraggedText { text, source: None });
        }
    }
}

/// Rows the find bar examines per frame while a query scans a long history.
const FIND_ROWS_PER_FRAME: usize = 512;
const MENUBAR_PAD: f32 = 12.0;
/// Navigation rows include vertical padding around their label; add only this much before the
/// Conversations heading so its visible top matches the logo-to-action gap.
const MENUBAR_NAV_GAP: f32 = 13.0;
/// Session rows end at their rounded wash, so a section heading needs the full optical gap plus
/// the six points its own row reserves above the label.
const MENUBAR_SECTION_GAP: f32 = 22.0;
const MENUBAR_HISTORY_BACK_HEIGHT: f32 = 32.0;
const MENUBAR_HISTORY_BACK_GAP: f32 = 6.0;
const MENUBAR_HISTORY_SEARCH_GAP: f32 = 8.0;
const MENUBAR_HISTORY_HEADER_HEIGHT: f32 =
    MENUBAR_HISTORY_BACK_HEIGHT + MENUBAR_HISTORY_BACK_GAP + widgets::SEARCH_HEIGHT + MENUBAR_HISTORY_SEARCH_GAP;
/// A View all row and a period heading use the same fixed rhythm as a project row.
const MENUBAR_VIEW_ALL_HEIGHT: f32 = 30.0;
const FILTER_BAND: f32 = widgets::SEARCH_HEIGHT + 16.0;

/// A localized notice prefix followed by a system detail, joined with the language's punctuation.
fn detail_text(language: Language, english: &str, chinese: &str, detail: &dyn std::fmt::Display) -> String {
    match language {
        Language::Chinese => format!("{chinese}：{detail}"),
        Language::English => format!("{english}: {detail}"),
    }
}

#[derive(Default)]
struct HistoryLoading {
    session: Option<String>,
    generation: u64,
    busy: bool,
    dirty: bool,
    cursor: Option<conversation::JournalCursor>,
    handoff: Option<Box<CallHandoff>>,
    rows: usize,
    bytes: u64,
    optimistic: Vec<ConvItem>,
    /// The read in flight, if any. Moving to another session retires it: nobody will read its
    /// answer, and the loader has a single slot that a superseded read would keep busy.
    cancel: CancelToken,
}

/// The composer's stand-in text, kept across frames so a change dissolves instead of popping.
#[derive(Clone, Default)]
struct PlaceholderSwap {
    galley: Option<Arc<egui::Galley>>,
    previous: Option<Arc<egui::Galley>>,
    changed: f64,
}

/// An Activity counter's number, kept across frames so a value change crossfades in place.
#[derive(Clone, Default)]
struct CountSwap {
    count: Option<usize>,
    previous: Option<usize>,
    changed: f64,
}

#[derive(Default)]
struct ViewPaths {
    id: String,
    images: PathBuf,
    cwd: Option<PathBuf>,
    terminal: String,
    worktrees: PathBuf,
}

// Hold at most the call actually on screen. Later events continue into the
// new LiveTurn; neither a slow read nor a burst of calls clones tool output.
struct CallHandoff {
    through: u64,
    displayed: LiveTurn,
}

impl HistoryLoading {
    fn apply_live_event(&mut self, live: &mut HashMap<String, LiveTurn>, id: &str, event: AgentEvent) {
        let Some(turn) = live.get_mut(id) else { return };
        if let AgentEvent::TurnStarted {
            journal_bytes: Some(through),
            ..
        } = event
            && self.session.as_deref() == Some(id)
            && self.handoff.is_none()
            && !turn.tools.is_empty()
            && through > self.bytes
        {
            self.handoff = Some(Box::new(CallHandoff {
                through,
                displayed: turn.take_completed_call(),
            }));
        }
        turn.apply(event);
    }

    fn displayed<'a>(&'a self, live: &'a LiveTurn) -> &'a LiveTurn {
        self.handoff.as_ref().map_or(live, |h| &h.displayed)
    }

    /// Retire whatever is in flight: a new generation for the next read, and a cancellation for
    /// the one running.
    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.handoff = None;
        self.cancel.cancel();
        self.cancel = CancelToken::new();
    }

    fn begin(&mut self) -> Option<(u64, conversation::JournalCursor)> {
        if self.busy || !self.dirty || self.session.is_none() {
            return None;
        }
        self.busy = true;
        self.dirty = false;
        Some((self.generation, self.cursor.take().unwrap_or_default()))
    }

    fn complete(&mut self, loaded: HistoryLoaded) -> Option<std::io::Result<conversation::JournalDelta>> {
        self.busy = false;
        if loaded.generation != self.generation {
            return None;
        }
        self.bytes = loaded.cursor.source_len();
        self.cursor = Some(loaded.cursor);
        Some(loaded.result)
    }
}

struct HistoryLoaded {
    generation: u64,
    cursor: conversation::JournalCursor,
    result: std::io::Result<conversation::JournalDelta>,
}

/// Branches and exports read the journal and potentially large attachment trees. Retain
/// their original session through completion, even if another conversation is now open.
struct SessionTransfer {
    source: String,
    job: super::background::Worker<Result<TransferResult, String>>,
}

enum TransferResult {
    Trashed(String),
    Branch(Box<SessionMeta>),
    Export(PathBuf),
}

struct Rewound {
    session: String,
    index: u32,
    draft: ComposerDraft,
    restored_files: bool,
    warning: Option<String>,
}

enum WorkerMessage {
    History(Box<HistoryLoaded>),
    Delegates(Vec<ActiveDelegate>),
    Event {
        session_id: Arc<str>,
        event: AgentEvent,
    },
    Done {
        session_id: String,
        outcome: TurnOutcome,
    },
    SideEvent {
        side_id: u64,
        event: AgentEvent,
    },
    SideDone {
        side_id: u64,
        outcome: TurnOutcome,
    },
    TitleDone {
        session_id: String,
        expected_title: String,
        cancel: CancelToken,
        title: Option<String>,
    },
    AuthModels {
        connection_id: String,
        cancel: CancelToken,
        result: Result<Vec<ModelEntry>, String>,
    },
}

/// One wake per drain cycle, not one native event per streamed token. Clear *before* draining:
/// a producer racing the last try_recv then either gets consumed or leaves a wake for the host.
#[derive(Default)]
struct WorkerWake(AtomicBool);

impl WorkerWake {
    fn claim(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }
    fn begin_drain(&self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Lossless bounded delivery applies backpressure to worker threads when the UI cannot keep up.
/// All sends happen on workers, never on the UI thread. Completion shares the same FIFO as deltas.
#[derive(Clone)]
struct WorkerSender {
    tx: SyncSender<WorkerMessage>,
    wake: Arc<WorkerWake>,
    proxy: EventLoopProxy<UserEvent>,
}

impl WorkerSender {
    /// Queue one message; false once the receiver is gone (the window has closed).
    fn send(&self, message: WorkerMessage) -> bool {
        if self.tx.send(message).is_err() {
            return false;
        }
        if self.wake.claim() {
            let _ = self.proxy.send_event(UserEvent::Agent);
        }
        true
    }
}

/// A background registry reader only wakes the window when delegate metadata changed.
fn start_delegate_monitor(paths: Paths, tx: WorkerSender) -> Sender<()> {
    let (stop, stopped) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("barehand-activity-monitor".into())
        .spawn(move || {
            side_chat::clean_abandoned(&paths.root().join("side-chat"));
            let mut previous = Vec::new();
            loop {
                if let Ok(mut delegates) = instance_cap::active_delegates(&paths) {
                    delegates.sort_by(|a, b| a.id.cmp(&b.id));
                    if delegates != previous {
                        previous.clone_from(&delegates);
                        if !tx.send(WorkerMessage::Delegates(delegates)) {
                            break;
                        }
                    }
                }
                if !matches!(
                    stopped.recv_timeout(Duration::from_secs(1)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
        });
    stop
}

/// Background helpers only need the final text.
struct IgnoreStreamText;

impl StreamSink for IgnoreStreamText {
    fn on_text(&mut self, _delta: &str) {}
}

/// Auto-titles use the default model's lowest effort, independent of the conversation.
/// The auxiliary call contributes no tokens to the conversation's counters.
struct AutoTitleTarget {
    connection_index: usize,
    model: String,
    effort: Option<String>,
}

fn auto_title_target(connections: &[ResolvedConnection], config: &Config) -> Option<AutoTitleTarget> {
    let choice = default_model(connections, config)?;
    let connection = connections.get(choice.connection_index)?;
    if !connection.connected {
        return None;
    }
    let offered = barehand_core::models::efforts_for_model(connection.style, &choice.model.efforts);
    Some(AutoTitleTarget {
        connection_index: choice.connection_index,
        model: choice.reference.model,
        effort: barehand_core::models::lowest_effort(&offered),
    })
}

fn auxiliary_request(
    connection: &ResolvedConnection,
    model: &str,
    effort: Option<&str>,
    items: Vec<serde_json::Value>,
) -> CompletionRequest {
    let mut request = CompletionRequest::new(connection.style, connection.base_url.clone(), model.to_owned(), items);
    request.service_id = connection.service.id.to_owned();
    request.api_key = connection.api_key.clone();
    request.effort = effort.map(str::to_owned);
    request.extra_body = extra_body_for(connection);
    request.max_output_tokens = Some(512);
    request.include_usage = false;
    request.parallel_tool_calls = false;
    request.timeouts = HttpTimeouts {
        resolve_ms: 5_000,
        connect_ms: 5_000,
        send_ms: 5_000,
        idle_ms: 15_000,
        ..HttpTimeouts::default()
    };
    request
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToastMark {
    Success,
    Warning,
    Failure,
}

impl ToastMark {
    fn appearance(self, palette: Palette) -> (&'static str, Color32) {
        match self {
            Self::Success => ("check", palette.ok),
            Self::Warning => ("alert", palette.amber),
            Self::Failure => ("close", palette.red),
        }
    }
}

struct Toast {
    text: String,
    started: Instant,
    until: Instant,
    mark: Option<ToastMark>,
    session: Option<String>,
}

/// Sleep through the plateau. Scale locally so the flight path is independent of the window size.
fn toast_pose(toast: &Toast, now: Instant, center: Pos2, animate: bool) -> (f32, egui::emath::TSTransform, Duration) {
    let remaining = toast.until.saturating_duration_since(now);
    let still = egui::emath::TSTransform::IDENTITY;
    if !animate {
        return (1.0, still, remaining);
    }
    let leave = Duration::from_secs_f32(motion::ENTER_SECONDS);
    let (alpha, scale, offset) = if remaining < leave {
        let out = motion::ease(1.0 - remaining.as_secs_f32() / leave.as_secs_f32());
        (1.0 - out, 0.98, 6.0)
    } else {
        let enter = now.saturating_duration_since(toast.started).as_secs_f32() / motion::TOAST_SECONDS;
        if enter >= 1.0 {
            return (1.0, still, remaining - leave);
        }
        (motion::toast_ease(enter), 0.96, -10.0)
    };
    let mut pose = motion::scale_around(alpha, center, scale);
    pose.translation += Vec2::splat(offset * (1.0 - alpha));
    (alpha.clamp(0.0, 1.0), pose, Duration::ZERO)
}

fn dock_menubar(width: f32, preferred: bool, workbench_open: bool) -> bool {
    preferred && width > 760.0 && !(workbench_open && width <= 1320.0)
}

/// Slide-ghost group for content inside the menu. When the menu withdraws as a whole, the
/// group is cancelled instead of replaying the compact sections or history page as an exit.
fn menubar_slide_group() -> Id {
    Id::unique("menubar-slide-group")
}

/// The narrow overlay menubar's layer. Its whole surface travels on the persistent layer
/// transform, so hit testing and painting agree for the length of the slide.
fn menubar_overlay_layer() -> egui::LayerId {
    egui::LayerId::new(egui::Order::Background, Id::unique("menubar-overlay-layer"))
}

/// The docked menubar's layer: the same persistent layer-transform treatment as the overlay, so
/// its rows answer the pointer where they are painted while the dock slides in or out.
fn menubar_docked_layer() -> egui::LayerId {
    egui::LayerId::new(egui::Order::Background, Id::unique("menubar-docked-layer"))
}

/// AreaState otherwise keeps the hidden menubar interactive for one more pass.
fn hide_menubar_layer(ctx: &Context, layer: egui::LayerId, rect: Rect) {
    ctx.set_transform_layer(layer, egui::emath::TSTransform::IDENTITY);
    let now_time = ctx.input(|input| input.time);
    ctx.memory_mut(|memory| {
        memory.areas_mut().set_state(
            layer,
            egui::AreaState {
                pivot_pos: Some(rect.min),
                pivot: egui::Align2::LEFT_TOP,
                size: Some(Vec2::ZERO),
                interactable: false,
                last_became_visible_at: Some(now_time),
            },
        );
    });
}

/// What keyboard focus lands on when the narrow overlay menubar opens: its first navigation row.
fn overlay_nav_focus_id() -> Id {
    Id::unique("menubar-new")
}

/// Resolve focus on the translated layer, not at the widget's settled position.
fn focus_on_layer(ctx: &Context, id: Id, layer: egui::LayerId) -> bool {
    let Some(response) = ctx.read_response(id) else {
        return false;
    };
    ctx.widget_hits_at(response.rect.center())
        .close
        .iter()
        .any(|widget| widget.id == id && widget.layer_id == layer)
        || ctx.memory(|memory| {
            memory
                .area_rect(layer.id)
                .is_some_and(|rect| rect.contains(response.rect.center()))
        })
}

fn secondary_press(ctx: &Context) -> Option<Pos2> {
    ctx.input(|input| {
        input
            .pointer_button_event(egui::PointerButton::Secondary, true)
            .map(|(pos, _)| pos)
    })
}

fn pointer_owns_main_layer(ctx: &Context, position: Pos2) -> bool {
    ctx.layer_id_at(position)
        .is_some_and(|layer| layer.order == egui::Order::Background)
}

/// Size from the settled menubar, never an intermediate frame of its slide.
fn workbench_width_limit(window: f32, menubar: f32) -> f32 {
    (window - menubar - 350.0)
        .min(window * 0.42)
        .clamp(WindowState::MIN_WORKBENCH_WIDTH, WindowState::MAX_WORKBENCH_WIDTH)
}

fn workbench_settled_width(window: f32, menubar: f32, preferred: f32) -> f32 {
    if window <= 760.0 {
        window.min(640.0)
    } else {
        preferred.clamp(WindowState::MIN_WORKBENCH_WIDTH, workbench_width_limit(window, menubar))
    }
}

fn main_settled_width(window: f32, workbench: f32, menubar: f32) -> f32 {
    let docked = if window <= 760.0 { 0.0 } else { workbench };
    (window - docked - menubar).max(0.0)
}

/// Return the main page's right edge and the workbench's translation. They move
/// as a single seam while the workbench paints at its settled size.
fn workbench_slide_geometry(window_right: f32, target_width: f32, progress: f32, narrow: bool) -> (f32, f32) {
    let p = progress.clamp(0.0, 1.0);
    if narrow {
        (window_right, target_width * (1.0 - p))
    } else {
        (window_right - target_width * p, target_width * (1.0 - p))
    }
}

/// Keep the composer's wrap width fixed throughout a slide. A closing workbench
/// may briefly cover its right edge; clamping here would reflow it every frame.
fn session_slide_dock(main_rect: Rect, measure_dock_w: f32, sliding: bool) -> (f32, f32) {
    let dock_w = if sliding {
        measure_dock_w
    } else {
        measure_dock_w.min(main_rect.width().max(1.0))
    };
    let dock_x = (main_rect.center().x - dock_w * 0.5).max(main_rect.left());
    (dock_x, dock_w)
}

struct ChipInfo {
    provider: String,
    model: String,
    mark: Option<&'static str>,
    context_window: Option<u32>,
    label: String,
    efforts: Vec<String>,
    effort: Option<String>,
    initial: String,
    /// False when the conversation's saved model reference no longer resolves: the chip shows
    /// the saved model as unavailable instead of presenting the default it also cannot use.
    available: bool,
}

struct WorkerHandle {
    cancel: CancelToken,
    steer: Weak<SteerQueue>,
    model_updates: Arc<Mutex<Option<ModelUpdate>>>,
    trim_requests: barehand_agent::TrimRequests,
    unconfirmed: Option<Submitted>,
}

enum Submitted {
    // When the composer changed during preparation the recoverable draft no longer
    // contains the submitted text. Retain just the title excerpt in that case.
    Draft(ComposerDraft, Option<Box<str>>),
    Queued(outbox::WaitingMessage),
}

/// A direct send borrows the editor. A queued send owns its removed head;
/// a steer leaves its entry in the outbox until acknowledged.
enum SendPrepKind {
    Direct(Box<DirectSend>),
    Queued(Box<QueuedSend>),
    Steer(SteerSend),
}

impl SendPrepKind {
    fn key(&self) -> &str {
        match self {
            Self::Direct(send) => send.draft(),
            Self::Queued(send) => &send.meta.id,
            Self::Steer(send) => &send.session_id,
        }
    }
}

struct DirectSend {
    typed: String,
    was_new: bool,
    meta: SessionMeta,
    choice: ModelChoice,
    audio: Vec<attachments::PendingAudio>,
    text: String,
    input: DirectInput,
}

impl DirectSend {
    fn draft(&self) -> &str {
        if self.was_new {
            self.meta.project.as_ref().map_or("", |_| self.meta.cwd.as_str())
        } else {
            &self.meta.id
        }
    }
}

enum DirectInput {
    Composer,
    /// The typed text already lives in DirectSend. Keep another copy only for commands or trimmed spaces.
    Pending {
        verbatim: Option<String>,
        ids: Vec<u64>,
    },
}

struct QueuedSend {
    message: outbox::WaitingMessage,
    meta: SessionMeta,
    choice: ModelChoice,
}

/// The outbox owns a FIFO slot immediately. The window keeps the original attachments
/// until their names can be published together or the entire message returned unsent.
struct QueueWrite {
    session: String,
    id: u64,
    attachments: Vec<attachments::PendingAttachment>,
    job: super::background::Worker<Result<SendPrepared, String>>,
}

struct SteerSend {
    session_id: String,
    message_id: u64,
    supports_audio: bool,
}

/// Each job owns its receiver. Removing the job retires all of its results,
/// even if the same draft starts another send before the worker returns.
struct SendPrep {
    kind: SendPrepKind,
    job: super::background::Worker<Result<SendPrepared, String>>,
}

fn same_target(current: &SessionMeta, sent: &SessionMeta) -> bool {
    current.id == sent.id
        && current.interactive == sent.interactive
        && current.cwd == sent.cwd
        && current.provider == sent.provider
        && current.model == sent.model
        && current.effort == sent.effort
        && current.connection == sent.connection
}

/// How long a reading jump keeps re-aiming its target before it trusts the layout.
const READING_JUMP_MIN_SECONDS: f32 = 0.35;
const READING_JUMP_MAX_SECONDS: f32 = 4.0;
/// Frames a jump must spend at rest on an unchanged aim before it ends.
const READING_JUMP_SETTLE_FRAMES: u8 = 3;
/// Frames a jump waits for a row that has not been laid out yet (a culled page, a fold that is
/// still opening) before it gives up.
const READING_JUMP_WAIT_FRAMES: u8 = 30;
/// How long a finished reply may wait for its persisted row before the old anchor is dropped.
const FINISH_ANCHOR_MAX_SECONDS: f32 = 4.0;

/// What a reading jump was asked for.
#[derive(Clone, Copy)]
enum ReadingJumpKind {
    Latest {
        origin: f32,
    },
    /// A timeline tick: bring the item to the middle of the viewport.
    Timeline {
        index: usize,
    },
    /// A find occurrence: centre the matched text, following it while a fold finishes opening.
    Find {
        target: usize,
        ordinal: usize,
    },
}

/// Follow the target as image sizes and folds settle during a reading jump.
struct ReadingJump {
    session: String,
    kind: ReadingJumpKind,
    /// This jump's own motion id: a new jump must start from the reader's offset, never from the
    /// resting place of the previous one.
    id: Id,
    /// The clock, fixed by the distance of the first aim so a refining aim cannot restart it.
    seconds: f32,
    /// The frame clock at the click, so a jump settles in frames and not in wall-clock time.
    started: f64,
    /// The offset the previous frame aimed at.
    aim: Option<f32>,
    settled_frames: u8,
    /// Frames left to wait for the target row to be laid out.
    frames_left: u8,
    /// Whether the exact find text has been laid out at least once.
    exact_seen: bool,
}

/// The live reply's last content-space position, independent of the Working row.
struct FinishAnchor {
    session: String,
    final_text: String,
    old_content_top: f32,
    started: Instant,
}

/// A final assistant row added optimistically when a reply finishes, so the answer stays on screen
/// until the history loader delivers its persisted copy.
struct PendingFinalReply {
    text: String,
    persisted_finals_before: usize,
}

struct TrayFileItem {
    id: u64,
    rect: Rect,
    name: Arc<egui::Galley>,
    small: Option<Arc<egui::Galley>>,
    card: bool,
    preview: Option<(egui::TextureId, Vec2)>,
}

const TRAY_FILE_CARD_WIDTH: f32 = 232.0;
const TRAY_FILE_CARD_PREVIEW: f32 = 112.0;
// caption: 11px above + a 24px type icon + 11px below.
const TRAY_FILE_CARD_CAPTION: f32 = 46.0;

/// Where Up/Down history walking is in one composer draft.
struct HistoryNav {
    /// What was being typed when the walk started.
    draft: String,
    /// Index into the newest-first sent history.
    index: usize,
    /// The recalled text, to notice when the person edits it by hand.
    shown: String,
}

/// One conversation's unsent composer contents.
#[derive(Default)]
struct ComposerDraft {
    text: String,
    attachments: Vec<attachments::PendingAttachment>,
}

/// Unopened drafts keep their serialized file descriptions, not decoded images or GPU
/// textures. The original descriptions survive a save or a shutdown during a read.
#[derive(Default)]
struct DraftFiles {
    pending: HashMap<String, Vec<crate::drafts::StoredFile>>,
    active: Option<(String, super::background::Worker<DraftRead>)>,
    failed: Option<String>,
}

enum DraftRead {
    Saved(Vec<attachments::PendingAttachment>),
    Returned(HashMap<u64, Option<attachments::PendingKind>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttachmentBlock {
    Loading,
    Missing,
    Retry,
}

impl AttachmentBlock {
    fn message(self, language: Language) -> &'static str {
        match self {
            Self::Loading => t(
                language,
                "Wait for attachments to finish loading.",
                "请等待附件加载完成。",
            ),
            Self::Missing => t(
                language,
                "Remove the unavailable image before sending.",
                "请先移除不可用的图片再发送。",
            ),
            Self::Retry => t(language, "Click to retry loading attachments.", "点击重新加载附件。"),
        }
    }
}

/// One outstanding durable write per window. Rapid view changes only dirty the latest
/// state; they never queue entire stale copies of all drafts or race two atomic renames.
#[derive(Default)]
struct ProfileWrites {
    ui: bool,
    drafts: bool,
    drafts_on_disk: bool,
    retry_ui_on_exit: bool,
    edits: session_index::MetaEdits,
    // Also overlays disk reads while the worker is writing, or after a failed batch.
    unconfirmed: session_index::MetaEdits,
    config: bool,
    open: bool,
    writing_config: bool,
    pending: Option<super::background::Worker<ProfileResult>>,
}

struct ProfileResult {
    version: Option<crate::config_health::Version>,
    config: Option<barehand_core::Result<()>>,
    state: std::io::Result<()>,
    failed_edits: Option<session_index::MetaEdits>,
    editor: Option<std::io::Result<PathBuf>>,
}

struct TrayImageItem {
    id: u64,
    rect: Rect,
    texture: egui::TextureId,
    texture_size: Vec2,
}

struct TrayLayout {
    height: f32,
    files: Vec<TrayFileItem>,
    images: Vec<TrayImageItem>,
}

struct ComposerLayout {
    tray: TrayLayout,
    tray_height: f32,
    text_height: f32,
    placeholder: Option<(bool, Arc<egui::Galley>)>,
}

impl ComposerLayout {
    fn attachment_space(&self) -> f32 {
        if self.tray_height > 0.0 {
            self.tray_height + 10.0
        } else {
            0.0
        }
    }

    fn height(&self) -> f32 {
        72.0 + self.attachment_space() + self.text_height
    }
}

const THUMB_INSET: f32 = 3.0;
const REMOVE_OVERHANG: f32 = 5.0;

fn thumbnail_size(size: Vec2, width: f32) -> Vec2 {
    let max = Vec2::new(width.min(226.0), 76.0);
    let inner = (max - Vec2::splat(2.0 * THUMB_INSET)).max(Vec2::ZERO);
    let scale = (inner.x / size.x.max(1.0)).min(inner.y / size.y.max(1.0)).min(1.0);
    (size * scale + Vec2::splat(2.0 * THUMB_INSET))
        .max(Vec2::splat(36.0))
        .min(max)
}

/// Each list is in placement order. Center previews and bottom-align compact file chips
/// against the tallest item of the same row, including rows containing only images.
fn align_tray_rows(mut files: &mut [TrayFileItem], mut images: &mut [TrayImageItem]) {
    while !files.is_empty() || !images.is_empty() {
        let top = files
            .first()
            .map_or(f32::INFINITY, |f| f.rect.top())
            .min(images.first().map_or(f32::INFINITY, |i| i.rect.top()));
        let (row_files, rest) = files.split_at_mut(files.partition_point(|f| f.rect.top() == top));
        files = rest;
        let (row_images, rest) = images.split_at_mut(images.partition_point(|i| i.rect.top() == top));
        images = rest;
        let bottom = row_files
            .iter()
            .map(|f| f.rect.bottom())
            .chain(row_images.iter().map(|i| i.rect.bottom()))
            .fold(top, f32::max);
        for file in row_files {
            if !file.card {
                file.rect = file.rect.translate(Vec2::new(0.0, bottom - file.rect.bottom()));
            }
        }
        for image in row_images {
            image.rect = image
                .rect
                .translate(Vec2::new(0.0, (bottom - image.rect.bottom()) * 0.5));
        }
    }
}

#[derive(Clone, Default)]
#[cfg_attr(test, derive(Debug, PartialEq))]
struct MenubarSession {
    id: String,
    title: String,
    updated: f64,
    busy: bool,
    unread: bool,
    failed: bool,
    draft: bool,
    pinned: bool,
}

impl MenubarSession {
    fn update(&mut self, meta: &SessionMeta, status: RowStatus) {
        self.id.clone_from(&meta.id);
        if meta.title.trim().is_empty() {
            "(no title)".clone_into(&mut self.title);
        } else {
            self.title.clone_from(&meta.title);
        }
        self.updated = meta.asked_at();
        self.pinned = meta.pinned;
        self.set_status(status);
    }

    fn set_status(&mut self, status: RowStatus) {
        self.busy = status.busy;
        self.unread = status.unread;
        self.failed = status.failed;
        self.draft = status.draft;
    }

    fn order(&self, other: &Self) -> std::cmp::Ordering {
        other
            .pinned
            .cmp(&self.pinned)
            .then_with(|| other.updated.total_cmp(&self.updated))
            .then_with(|| self.id.cmp(&other.id))
    }
}

/// The live badges one conversation row carries.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct RowStatus {
    busy: bool,
    unread: bool,
    failed: bool,
    draft: bool,
}

/// Rebuild groups on index or project changes. Badge changes refresh status in place.
#[derive(Default)]
struct MenubarRows {
    valid: bool,
    /// Bumped whenever the rows or their badges change. History pages use it to recompute their
    /// matches without mistaking a background refresh for a search result replacement.
    generation: u64,
    compact: menubar_order::Compact,
    projects: Vec<Project>,
    pinned: Vec<MenubarSession>,
    loose: Vec<MenubarSession>,
    project_rows: Vec<Vec<MenubarSession>>,
    loose_activity: (usize, usize),
    selected: Option<String>,
    selected_project: Option<usize>,
    selected_row: Option<usize>,
    /// Only rows with a live badge. Stable frames compare these entries without rebuilding a map.
    status: HashMap<String, RowStatus>,
}

/// One clip, column and wall-clock sample per menubar pass.
struct MenubarCanvas<'a> {
    ui: &'a mut Ui,
    ctx: &'a Context,
    painter: &'a egui::Painter,
    x: f32,
    width: f32,
    now: f64,
}

/// One resolved history row. Session rows and project rows keep the same widgets as the compact
/// menubar, so pin/archive/menu/new actions behave identically on a history page.
enum HistoryListRow<'a> {
    Session {
        row: &'a MenubarSession,
        current: bool,
        period: menubar_history::HistoryPeriod,
    },
    Project {
        project: &'a Project,
        here: bool,
        count: usize,
    },
}

/// Only the all-projects view selects a folder. In the compact view the open session owns the plate.
enum ProjectHead {
    Compact { open: bool },
    Browse(usize),
}

enum Navigation {
    New,
    Search,
    Activity,
}

/// Actions discovered while painting a menubar list. They are applied after the surface's marks so
/// a navigation request can choose the direction of the outgoing ghost.
#[derive(Default)]
struct MenubarActions {
    reordered: bool,
    open: Option<String>,
    session_menu: Option<(String, Pos2)>,
    project_menu: Option<(Project, Pos2)>,
    new_in_project: Option<String>,
    browse: Option<(PageKind, Option<String>, NavSource)>,
}

impl MenubarRows {
    fn history_sessions(&self, kind: PageKind, project: Option<&str>) -> Option<&[MenubarSession]> {
        match kind {
            PageKind::Conversations => Some(&self.loose),
            PageKind::Projects => None,
            PageKind::Sessions => {
                let path = project?;
                let index = self.projects.iter().position(|candidate| candidate.path == path)?;
                Some(&self.project_rows[index])
            }
        }
    }

    fn group(&mut self, meta: &SessionMeta) -> &mut Vec<MenubarSession> {
        if meta.pinned {
            &mut self.pinned
        } else if let Some(index) = display_project_index(meta, &self.projects) {
            &mut self.project_rows[index]
        } else {
            &mut self.loose
        }
    }

    fn changed(&mut self) {
        self.compact.invalidate();
        self.selected = None;
        self.selected_project = None;
        self.selected_row = None;
        self.loose_activity = conversations_activity(&self.loose);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Reuse every unrelated title and group, including when a pin moves the updated row.
    fn update_one(&mut self, meta: &SessionMeta) {
        if !self.valid {
            return;
        }
        let previous = std::iter::once(&mut self.pinned)
            .chain(std::iter::once(&mut self.loose))
            .chain(&mut self.project_rows)
            .find_map(|group| group.iter().position(|row| row.id == meta.id).map(|i| group.remove(i)));
        if !meta.archived {
            let mut row = previous.unwrap_or_default();
            row.update(meta, self.status.get(&meta.id).copied().unwrap_or_default());
            let group = self.group(meta);
            let index = group.partition_point(|item| item.order(&row).is_lt());
            group.insert(index, row);
        }
        self.changed();
    }

    fn prepare(&mut self, sessions: &[SessionMeta], projects: &[Project], badges_changed: bool) {
        let rebuild = !self.valid || self.projects != projects;
        if rebuild {
            projects.clone_into(&mut self.projects);
            self.pinned.clear();
            self.loose.clear();
            self.project_rows.resize_with(projects.len(), Vec::new);
            for group in &mut self.project_rows {
                group.clear();
            }
            for session in sessions {
                let mut row = MenubarSession::default();
                row.update(session, self.status.get(&session.id).copied().unwrap_or_default());
                self.group(session).push(row);
            }
        } else if !badges_changed {
            return;
        }
        for rows in std::iter::once(&mut self.pinned)
            .chain(std::iter::once(&mut self.loose))
            .chain(&mut self.project_rows)
        {
            if rebuild {
                rows.sort_unstable_by(MenubarSession::order);
            } else {
                for row in rows {
                    row.set_status(self.status.get(&row.id).copied().unwrap_or_default());
                }
            }
        }
        self.changed();
        self.valid = true;
    }

    fn select(&mut self, current: Option<&SessionMeta>) {
        if self.selected.as_deref() == current.map(|meta| meta.id.as_str()) {
            return;
        }
        self.compact.invalidate();
        self.selected = current.map(|meta| meta.id.clone());
        self.selected_project = current.and_then(|meta| display_project_index(meta, &self.projects));
        self.selected_row = current.filter(|meta| !meta.pinned).and_then(|meta| {
            let group = self
                .selected_project
                .map_or(&self.loose, |index| &self.project_rows[index]);
            group.iter().position(|row| row.id == meta.id)
        });
    }
}

struct MenubarFilterSession {
    id: String,
    title: String,
    detail: String,
    archived: bool,
}

/// Cache retention is bounded by both entry count and source journal bytes. This is a disk-weight
/// budget, not an exact heap measurement (JSON and row allocations have their own overhead).
const CONVERSATION_CACHE_BYTES: u64 = 32 * 1024 * 1024;
const CONVERSATION_CACHE_ENTRIES: usize = 6;
const WORKER_QUEUE_LIMIT: usize = 1024;
const WORKER_BATCH_LIMIT: usize = 512;
const WORKER_BATCH_TIME: Duration = Duration::from_millis(4);

struct ConversationCacheEntry {
    id: String,
    bytes: u64,
    items: Arc<Vec<ConvItem>>,
}

/// Provisional snapshots, oldest switch first. Taking one transfers ownership to the active
/// view; the history worker verifies the journal bytes before applying any refresh.
#[derive(Default)]
struct ConversationCache {
    entries: VecDeque<ConversationCacheEntry>,
}

impl ConversationCache {
    fn remove(&mut self, id: &str) -> Option<ConversationCacheEntry> {
        let index = self.entries.iter().position(|entry| entry.id == id)?;
        self.entries.remove(index)
    }

    fn insert(&mut self, id: &str, bytes: u64, items: Arc<Vec<ConvItem>>) {
        self.remove(id);
        if bytes > CONVERSATION_CACHE_BYTES {
            return;
        }
        self.entries.push_back(ConversationCacheEntry {
            id: id.to_owned(),
            bytes,
            items,
        });
        while self.entries.len() > CONVERSATION_CACHE_ENTRIES
            || self.entries.iter().map(|entry| entry.bytes).sum::<u64>() > CONVERSATION_CACHE_BYTES
        {
            self.entries.pop_front();
        }
    }
}

/// Index each snapshot once. A weak source lets optimistic appends move the history.
#[derive(Default)]
struct TimelineCache {
    source: Weak<Vec<ConvItem>>,
    all: Vec<timeline::Tick>,
    indexed: usize,
    final_outputs: u32,
}

impl TimelineCache {
    fn prepare(&mut self, items: &Arc<Vec<ConvItem>>) -> &[timeline::Tick] {
        let source = Arc::downgrade(items);
        if !self.source.ptr_eq(&source) {
            self.source = source;
            self.all.clear();
            self.indexed = 0;
            self.final_outputs = 0;
        }
        for (index, item) in items.iter().enumerate().skip(self.indexed) {
            match item {
                ConvItem::User { user_index, .. } => self.all.push(timeline::Tick {
                    index,
                    user: true,
                    ordinal: user_index.saturating_add(1),
                }),
                ConvItem::Assistant { final_reply: true, .. } => {
                    self.final_outputs = self.final_outputs.saturating_add(1);
                    self.all.push(timeline::Tick {
                        index,
                        user: false,
                        ordinal: self.final_outputs,
                    });
                }
                _ => {}
            }
        }
        self.indexed = items.len();
        &self.all
    }
}

enum SessionRowAction {
    None,
    Open,
    Menu(Pos2),
}

enum ProjectHeadAction {
    None,
    Toggle,
    Browse(NavSource),
    NewConversation,
    Menu(Pos2),
}

/// The open window's state.
pub struct App {
    cfg: Config,
    paths: Paths,
    dark: bool,
    palette: Palette,
    icons: IconCache,
    brand: BrandCache,
    connections: Vec<ResolvedConnection>,
    auth_catalogues: AuthCatalogues,
    engine: Option<ShellInstance>,
    sessions: Vec<SessionMeta>,
    session_revision: u64,
    initial_index: Option<InitialIndex>,
    delegates: Vec<ActiveDelegate>,
    delegate_monitor_stop: Sender<()>,
    activity_details: HashMap<String, TurnStatus>,
    activity_badges: Option<overlays::ActivityIndex>,
    navigation_keys: Option<[String; 2]>,
    menubar_rows: MenubarRows,
    menubar_drag: Option<menubar_order::Drag>,
    project_availability: super::background::Snapshot<HashSet<String>>,
    project_availability_key: Vec<Project>,
    project_check: Option<ProjectCheck>,
    store: SessionStore,
    focused: bool,
    file_drag_active: bool,
    composer: String,
    mention: mentions::State,
    completion_folder: Option<super::background::Worker<Option<(String, String)>>>,
    slash: slash::State,
    /// Personal Markdown commands, independent of the current project.
    user_commands: super::background::Snapshot<Vec<user_commands::Command>>,
    /// Side Chat follows the composer (session id, absolute project path, or blank draft).
    side_chats: HashMap<String, side_chat::Chat>,
    /// The single active Side Chat worker of each composer key.
    side_running: HashMap<String, u64>,
    /// Unique id and fresh temporary folder for each Side Chat message.
    next_side_worker: u64,
    /// Conversations that already used their one automatic title request in this run.
    title_attempted: HashSet<String>,
    title_workers: HashMap<String, CancelToken>,
    /// Conversations whose `on_session_start` hooks have already run in this app run.
    hooks_started: HashSet<String>,
    history_nav: Option<HistoryNav>,
    sent_history: Vec<String>,
    drafts: HashMap<String, ComposerDraft>,
    draft_files: DraftFiles,
    /// Selection and undo belong to the draft, not to the shared editor widget.
    draft_edit_states: HashMap<String, egui::text_edit::TextEditState>,
    /// None means the last owner was discarded; the empty key is the new draft.
    composer_state_owner: Option<String>,
    profile_writes: ProfileWrites,
    ui_state: crate::ui_state::UiState,
    view_new: bool,
    view_session: Option<String>,
    view_paths: ViewPaths,
    view_items: Arc<Vec<ConvItem>>,
    /// Bumped whenever the visible transcript content changes, so row layout fingerprints are
    /// computed for that revision rather than re-hashed on every idle frame.
    view_items_revision: u64,
    /// Where `view_session` sits in `sessions`, re-validated by id on every use.
    current_index: std::cell::Cell<Option<usize>>,
    conv_cache: ConversationCache,
    history: HistoryLoading,
    transfer: Option<SessionTransfer>,
    rewinding: Option<super::background::Worker<Result<Rewound, String>>>,
    timeline_cache: TimelineCache,
    conversation_ui: ConversationUiState,
    conversation_scroll_to_bottom: bool,
    /// The two-pixel bottom tolerance drives the return button, not follow intent.
    conversation_at_bottom: bool,
    /// Last rendered log scroll offset, used to pin the viewport while a node expands.
    conversation_scroll_offset: f32,
    /// A one-frame offset applied before the next log render (reply-finish anchoring).
    conversation_scroll_override: Option<f32>,
    /// Screen rectangle of the log viewport in the previous frame.
    conversation_viewport: Option<Rect>,
    /// The same hit test as scroll routing, sampled at native pan start.
    pub(super) pointer_over_log: bool,
    /// Content height of the log in the previous frame, for clamping a jump to what it can scroll.
    conversation_content_height: f32,
    reading_jump: Option<ReadingJump>,
    finish_anchor: Option<FinishAnchor>,
    pending_final: Option<PendingFinalReply>,
    find: find::State,
    find_source: Weak<Vec<ConvItem>>,
    workers: HashMap<String, WorkerHandle>,
    send_preps: Vec<SendPrep>,
    live: HashMap<String, LiveTurn>,
    waiting: HashMap<String, Vec<outbox::WaitingMessage>>,
    queue_writes: Vec<QueueWrite>,
    waiting_expanded: HashSet<u64>,
    next_waiting_id: u64,
    worker_tx: WorkerSender,
    worker_rx: Receiver<WorkerMessage>,
    unread: HashSet<String>,
    /// Manual reminders; also present in `unread`, but they survive a focus change until opened.
    manual_unread: HashSet<String>,
    /// Conversations whose latest turn failed; cleared when the next turn starts.
    failed_sessions: HashSet<String>,
    folded_conversations: bool,
    folded_projects: HashSet<String>,
    menubar_filter: String,
    menubar_filter_open: bool,
    menubar_filter_focus: bool,
    menubar_filter_last_query: String,
    menubar_filter_rows: Vec<MenubarFilterSession>,
    menubar_filter_projects: Vec<Project>,
    /// The filter result list's own scroll offset and extent, and the query it belongs to.
    /// A different query restarts the list at the top.
    menubar_filter_scroll: f32,
    menubar_filter_scroll_max: f32,
    menubar_filter_project_source: Vec<Project>,
    menubar_filter_search: HistorySearch,
    menubar_history: MenubarHistory,
    palette_search: HistorySearch,
    model_picker_open: bool,
    picker_catalogue: Option<(Vec<model_picker::PickerModel>, model_picker::Filter)>,
    model_chip: Option<(u64, ChipInfo)>,
    /// The last maximized state reported by the host; icon and click both use it.
    window_maximized: bool,
    /// Interactive controls inside the top strip; every other square is native title bar.
    titlebar_exclusions: Vec<Rect>,
    titlebar_regions: Vec<Rect>,
    /// Windows "Always show scroll bars" accessibility preference, mirrored into the UI policy.
    scrollbars_always_visible: bool,
    scrollbars_checked: Option<Instant>,
    /// How far the overlay menubar has travelled in the current frame (0 when it is not present).
    menubar_overlay_progress: f32,
    /// Last painted width, retained through the exit slide.
    workbench_settled_width: f32,
    workbench_grab_offset: Option<f32>,
    /// Interpolate the log inset from the previous layout to the settled column.
    /// Recentering in the moving viewport would overshoot the final position.
    log_column_now: (f32, f32),
    log_column_from: (f32, f32),
    log_was_sliding: bool,
    slide_in_flight: bool,
    /// Set after a Close click while a task is running; a second click before it expires exits.
    close_armed_until: Option<Instant>,
    /// Exit was confirmed, but a channel delivery has not yet been acknowledged on disk.
    pub(super) closing: bool,
    model_search: String,
    model_search_focus: bool,
    next_model: Option<ModelRef>,
    next_effort: Option<String>,
    /// A model and effort chosen in the open picker, applied only when the picker closes.
    pending_picker_model: Option<PendingPickerModel>,
    toasts: Vec<Toast>,
    toast_obstacle: Rect,
    power_guard: Option<PowerGuard>,
    power_guard_mode: LeaveMode,
    settings: Option<settings::SettingsState>,
    storage: super::storage::Storage,
    shortcut_recording: Option<shortcuts::ShortcutAction>,
    request_attention: bool,
    attention_active: bool,
    attention_reset: bool,
    focus_composer: bool,
    nav_open: bool,
    /// Focus that belonged to the page before the narrow overlay took it, restored on close.
    nav_focus_before: Option<egui::Id>,
    /// Startup recovery for an unreadable settings file, when that happened.
    config_recovery: Option<crate::config_health::Recovery>,
    pub(super) config_version: crate::config_health::Version,
    config_error: Option<String>,
    /// A setup tile or settings row asking the window to open a service.
    pending_service: Option<&'static str>,
    composer_attachments: Vec<attachments::PendingAttachment>,
    imports: attachments::Imports,
    attachment_images: attachments::AttachmentImages,
    file_thumbnails: attachments::FileThumbnails,
    image_viewer: Option<image_viewer::ImageViewer>,
    image_copy: Option<image_viewer::CopyJob>,
    image_save: Option<image_viewer::SaveJob>,
    next_attachment_id: u64,
    pick_files_requested: bool,
    pick_project_folder_requested: bool,
    start_picked_project: bool,
    pending_folder: Option<String>,
    welcome_picker: Option<welcome_picker::State>,
    command_palette: Option<overlays::PaletteState>,
    activity_open: bool,
    workspace_open: bool,
    archived_open: bool,
    archived_project: Option<(String, String)>,
    archive_rows: super::background::Snapshot<Vec<overlays::ArchiveRow>>,
    /// Workers detaching a removed project's label from conversation metadata on disk. The scan
    /// and the writes are theirs; the window only takes their results.
    project_detach: Vec<super::background::Worker<(bool, Option<String>)>>,
    reply_link: super::background::Slot<(LinkMenuRequest, Option<String>)>,
    shell_actions: Vec<super::background::Worker<Result<Option<String>, String>>>,
    menu: Option<overlays::MenuState>,
    context_menu: Option<ContextMenu>,
    context_focus_before: Option<egui::Id>,
    label_drag: LabelDrag,
    rename_dialog: Option<overlays::RenameState>,
    delete_dialog: Option<overlays::DeleteState>,
    git_quick: Option<overlays::GitQuickState>,
    rewind_dialog: Option<rewind_dialog::RewindState>,
    overlay_suppress: bool,
    splash: Option<splash::Splash>,
    splash_considered: bool,
    menubar_brand_rect: Option<Rect>,
    menubar_scroll: f32,
    menubar_scroll_max: f32,
    /// Set by the Preview tab during a frame; the Shell consumes it after the UI draw.
    preview_surface: Option<super::PreviewSurface>,
    /// A WebView2 startup/content failure shown in the Preview tab.
    preview_host_error: Option<String>,
    workbench: workbench::Workbench,
    branch_chip: branch_chip::BranchChip,
}

#[derive(Clone)]
struct PendingPickerModel {
    provider: String,
    model: String,
    effort: Option<String>,
}

impl App {
    /// Build the application state from the profile on disk.
    pub fn new(
        ctx: &Context,
        paths: Paths,
        cfg: Config,
        dark: bool,
        proxy: EventLoopProxy<UserEvent>,
        config_recovery: Option<crate::config_health::Recovery>,
    ) -> Self {
        let store = SessionStore::new(paths.clone());

        let connections = resolve_connections(&cfg);
        let engine = shells::default_engine();
        let (tx, worker_rx) = mpsc::sync_channel(WORKER_QUEUE_LIMIT);
        let worker_tx = WorkerSender {
            tx,
            wake: Arc::default(),
            proxy,
        };
        let delegate_monitor_stop = start_delegate_monitor(paths.clone(), worker_tx.clone());
        let terminal_proxy = worker_tx.proxy.clone();
        let terminal_wake = Arc::clone(&worker_tx.wake);
        let workbench = workbench::Workbench::with_waker(Arc::new(move || {
            if terminal_wake.claim() {
                let _ = terminal_proxy.send_event(UserEvent::Agent);
            }
        }));
        // The menubar filter and the command palette search the same conversations: one corpus
        // means a journal is read once for both, and once for every later query.
        let search_corpus = Arc::new(SearchCorpus::default());
        let mut app = Self {
            cfg,
            paths,
            dark,
            palette: Palette::from_dark(dark),
            icons: IconCache::new(),
            brand: BrandCache::new(),
            connections,
            auth_catalogues: AuthCatalogues::default(),
            engine,
            sessions: Vec::new(),
            session_revision: 0,
            initial_index: None,
            delegates: Vec::new(),
            delegate_monitor_stop,
            activity_details: HashMap::new(),
            activity_badges: None,
            navigation_keys: None,
            menubar_rows: MenubarRows::default(),
            menubar_drag: None,
            project_availability: super::background::Snapshot::default(),
            project_availability_key: Vec::new(),
            project_check: None,
            store,
            focused: true,
            file_drag_active: false,
            composer: String::new(),
            mention: mentions::State::default(),
            completion_folder: None,
            slash: slash::State::default(),
            user_commands: super::background::Snapshot::default(),
            side_chats: HashMap::new(),
            side_running: HashMap::new(),
            // Avoid reusing a crashed worker's directory if Windows has recycled this PID.
            next_side_worker: (now_unix() * 1_000_000.0) as u64,
            title_attempted: HashSet::new(),
            title_workers: HashMap::new(),
            hooks_started: HashSet::new(),
            history_nav: None,
            sent_history: Vec::new(),
            drafts: HashMap::new(),
            draft_files: DraftFiles::default(),
            draft_edit_states: HashMap::new(),
            composer_state_owner: Some(String::new()),
            profile_writes: ProfileWrites::default(),
            ui_state: crate::ui_state::UiState::default(),
            view_new: true,
            view_session: None,
            view_paths: ViewPaths::default(),
            view_items: Arc::default(),
            view_items_revision: 0,
            current_index: std::cell::Cell::new(None),
            conv_cache: ConversationCache::default(),
            history: HistoryLoading::default(),
            transfer: None,
            rewinding: None,
            timeline_cache: TimelineCache::default(),
            conversation_ui: ConversationUiState::default(),
            conversation_scroll_to_bottom: false,
            conversation_at_bottom: true,
            conversation_scroll_offset: 0.0,
            conversation_scroll_override: None,
            conversation_viewport: None,
            pointer_over_log: false,
            conversation_content_height: 0.0,
            reading_jump: None,
            finish_anchor: None,
            pending_final: None,
            find: find::State::default(),
            find_source: Weak::new(),
            workers: HashMap::new(),
            send_preps: Vec::new(),
            live: HashMap::new(),
            waiting: HashMap::new(),
            queue_writes: Vec::new(),
            waiting_expanded: HashSet::new(),
            next_waiting_id: 0,
            worker_tx,
            worker_rx,
            unread: HashSet::new(),
            manual_unread: HashSet::new(),
            failed_sessions: HashSet::new(),
            folded_conversations: false,
            folded_projects: HashSet::new(),
            menubar_filter: String::new(),
            menubar_filter_open: false,
            menubar_filter_focus: false,
            menubar_filter_last_query: String::new(),
            menubar_filter_rows: Vec::new(),
            menubar_filter_projects: Vec::new(),
            menubar_filter_scroll: 0.0,
            menubar_filter_scroll_max: 0.0,
            menubar_filter_project_source: Vec::new(),
            menubar_filter_search: HistorySearch::with_corpus(Arc::clone(&search_corpus)),
            menubar_history: MenubarHistory::default(),
            palette_search: HistorySearch::with_corpus(search_corpus),
            model_picker_open: false,
            picker_catalogue: None,
            model_chip: None,
            window_maximized: false,
            titlebar_exclusions: Vec::new(),
            titlebar_regions: Vec::new(),
            scrollbars_always_visible: false,
            scrollbars_checked: None,
            menubar_overlay_progress: 0.0,
            workbench_settled_width: 0.0,
            workbench_grab_offset: None,
            log_column_now: (0.0, 0.0),
            log_column_from: (0.0, 0.0),
            log_was_sliding: false,
            slide_in_flight: false,
            close_armed_until: None,
            closing: false,
            model_search: String::new(),
            model_search_focus: false,
            next_model: None,
            next_effort: None,
            pending_picker_model: None,
            toasts: Vec::new(),
            toast_obstacle: Rect::NOTHING,
            power_guard: None,
            power_guard_mode: LeaveMode::Off,
            settings: None,
            storage: super::storage::Storage::default(),
            shortcut_recording: None,
            request_attention: false,
            attention_active: false,
            attention_reset: false,
            focus_composer: true,
            nav_open: false,
            nav_focus_before: None,
            config_recovery,
            config_version: Default::default(),
            config_error: None,
            pending_service: None,
            composer_attachments: Vec::new(),
            imports: attachments::Imports::default(),
            attachment_images: attachments::AttachmentImages::default(),
            file_thumbnails: attachments::FileThumbnails::default(),
            image_viewer: None,
            image_copy: None,
            image_save: None,
            next_attachment_id: 0,
            pick_files_requested: false,
            pick_project_folder_requested: false,
            start_picked_project: false,
            pending_folder: None,
            welcome_picker: None,
            command_palette: None,
            activity_open: false,
            workspace_open: false,
            archived_open: false,
            archived_project: None,
            archive_rows: Default::default(),
            project_detach: Vec::new(),
            reply_link: Default::default(),
            shell_actions: Vec::new(),
            menu: None,
            context_menu: None,
            context_focus_before: None,
            label_drag: LabelDrag::Idle,
            rename_dialog: None,
            delete_dialog: None,
            git_quick: None,
            rewind_dialog: None,
            overlay_suppress: false,
            splash: None,
            splash_considered: false,
            menubar_brand_rect: None,
            menubar_scroll: 0.0,
            menubar_scroll_max: 0.0,
            preview_surface: None,
            preview_host_error: None,
            workbench,
            branch_chip: branch_chip::BranchChip::default(),
        };
        match InitialIndex::start(ctx, &app.store) {
            Ok(index) => app.initial_index = Some(index),
            Err(error) => app.notice_with("The conversation index could not be loaded", "无法加载对话索引", error),
        }

        app.load_drafts();
        app.load_ui_state();
        app.restore_last_view();
        app.poll_draft_files(ctx);
        if let Some(recovery) = app.config_recovery.as_ref() {
            let message = if recovery.restore_error.is_some() {
                "Settings recovered from the backup, but could not be written back. See Settings → About."
            } else {
                match (recovery.used_backup, recovery.quarantine.is_some()) {
                    (true, true) => {
                        "Settings recovered from the last backup; the unreadable file was kept. See Settings → About."
                    }
                    (true, false) => "Settings recovered from the last backup. See Settings → About.",
                    (false, true) => {
                        "Settings could not be read; defaults are in use and the unreadable file was kept. See Settings → About."
                    }
                    (false, false) => "Settings could not be read. Defaults are in use; see Settings → About.",
                }
            };
            app.notify(message, 8.0, None);
        }
        // Sign-in providers do not ship built-in models. Start their catalogue requests while
        // the window is still starting, so the first model picker already has the account's list.
        app.refresh_auth_models(None);
        app
    }

    /// Read-only access for the host.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Whether the active palette is dark.
    pub fn dark(&self) -> bool {
        self.dark
    }

    /// The active palette.
    pub fn palette(&self) -> &Palette {
        &self.palette
    }

    /// Remember the final window geometry and write the profile once.
    pub fn persist_window(&mut self, logical_size: Option<(f32, f32)>, position: Option<(i32, i32)>, maximized: bool) {
        let previous = self.cfg.window.clone();
        if let Some((width, height)) = logical_size {
            self.cfg.window.width = width.round().max(1.0) as u32;
            self.cfg.window.height = height.round().max(1.0) as u32;
        }
        if let Some((x, y)) = position {
            self.cfg.window.x = Some(x);
            self.cfg.window.y = Some(y);
        }
        self.cfg.window.maximized = maximized;
        self.cfg.window.clamp();
        if self.cfg.window != previous {
            self.save_config();
        }
    }

    fn save_config(&mut self) {
        self.model_chip = None;
        self.navigation_keys = None;
        if let Some(palette) = &mut self.command_palette {
            palette.invalidate();
        }
        self.profile_writes.config = true;
    }

    fn handle_shortcuts(&mut self, ctx: &Context, width: f32) {
        let Some((pressed, ctrl_slash, f2)) = ctx.input_mut(|input| {
            if !input
                .events
                .iter()
                .any(|event| matches!(event, egui::Event::Key { pressed: true, .. }))
            {
                return None;
            }
            let bindings = shortcuts::KeyBindings::from_config(&self.cfg.shortcuts);
            Some((
                shortcuts::take_pressed(input, &bindings),
                input.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::Slash)),
                input.consume_key(egui::Modifiers::NONE, egui::Key::F2),
            ))
        }) else {
            return;
        };
        if ctrl_slash || f2 {
            // Closing the picker by shortcut commits the staged choice, exactly like clicking
            // away; only an explicit cancel discards it.
            self.dismiss_model_picker();
        }
        match pressed {
            Some(action) => self.run_shortcut_action(action, width),
            None => {
                if ctrl_slash {
                    self.pending_service = Some("shortcuts");
                } else if f2 {
                    let focused = ctx.memory(|m| m.focused());
                    if let Some(project) = self
                        .cfg
                        .projects
                        .iter()
                        .find(|p| focused == Some(menubar_project_head_id(&p.path)))
                    {
                        if self.project_available(&project.path) {
                            self.open_project_rename(&project.path.clone());
                        }
                    } else if let Some(id) = self.view_session.clone() {
                        self.open_rename_dialog(&id);
                    }
                }
            }
        }
    }

    /// Whether the docked menubar is on screen at `width`. The preference alone is not the answer
    /// while the workbench forces the menu into an overlay.
    pub(super) fn menubar_docked(&self, width: f32) -> bool {
        dock_menubar(width, self.cfg.window.menubar_visible, self.workbench.open)
    }

    /// At intermediate widths, showing a menubar requires closing the workbench first.
    pub(super) fn show_menubar(&mut self, width: f32) {
        if self.menubar_docked(width) {
            return;
        }
        if self.workbench.open && width <= 1320.0 {
            self.workbench.close();
        }
        self.cfg.window.menubar_visible = true;
        self.save_config();
    }

    /// "Toggle the menu", by what is on screen rather than by the preference.
    pub(super) fn toggle_menubar(&mut self, width: f32) {
        if self.menubar_docked(width) {
            self.cfg.window.menubar_visible = false;
            self.save_config();
        } else {
            self.show_menubar(width);
        }
    }

    fn run_shortcut_action(&mut self, action: shortcuts::ShortcutAction, width: f32) {
        self.dismiss_model_picker();
        match action {
            shortcuts::ShortcutAction::New => self.new_conversation_like_current(),
            shortcuts::ShortcutAction::Switcher => self.open_command_palette(),
            shortcuts::ShortcutAction::Settings => {
                self.pending_service = Some("settings");
            }
            shortcuts::ShortcutAction::Find => {
                if self.view_session.is_some() {
                    self.find.open();
                }
            }
            shortcuts::ShortcutAction::Menubar => {
                if width <= 760.0 {
                    self.nav_open = !self.nav_open;
                    if self.nav_open {
                        // The overlay takes focus off the composer so Enter cannot submit behind it.
                        self.focus_composer = false;
                    }
                } else {
                    self.toggle_menubar(width);
                }
            }
            shortcuts::ShortcutAction::Files => self.workbench.show(workbench::Tab::Files),
            shortcuts::ShortcutAction::Git => self.workbench.show(workbench::Tab::Git),
            shortcuts::ShortcutAction::Terminal => self.workbench.show(workbench::Tab::Shell),
            shortcuts::ShortcutAction::Tasks => self.open_activity(),
            shortcuts::ShortcutAction::Health => {
                self.pending_service = Some("about");
            }
            shortcuts::ShortcutAction::Workbench => self.workbench.toggle(),
        }
    }

    /// The floating find bar never changes the log's layout.
    fn draw_find_bar(&mut self, ctx: &Context, top_left: Pos2, width: f32, palette: Palette) {
        let dark = self.dark;
        let arrival = motion::Entrance::swift(Id::unique("find-bar"));
        let mut layer = None;
        let mut close = false;
        egui::Area::new(Id::unique("find-bar-area"))
            .order(egui::Order::Foreground)
            .fade_in(false)
            .fixed_pos(top_left)
            .show(ctx, |ui| {
                layer = Some(ui.layer_id());
                ui.multiply_opacity(arrival.opacity(ctx));
                let (panel, _) = ui.allocate_exact_size(Vec2::new(width, 44.0), Sense::hover());
                widgets::elevated_panel(ui.painter(), panel, 10.0, dark, palette.raised);
                ui.painter()
                    .rect_stroke(panel, 10.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
                self.draw_find_bar_contents(ui, panel, palette, &mut close);
            });
        if let Some(layer) = layer {
            arrival.settle_layer(ctx, layer, Vec2::new(0.0, motion::RISE_FROM));
        }
        // A modal (Settings, the command palette, a dialog) owns Escape; the find bar sitting
        // under it must not close behind it.
        if close
            || (!self.any_modal()
                && self.context_menu.is_none()
                && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
        {
            self.find.close();
        }
    }

    fn draw_find_bar_contents(&mut self, ui: &mut Ui, panel: Rect, palette: Palette, close: &mut bool) {
        let language = self.cfg.language;
        let ctx = ui.ctx().clone();
        let find = &mut self.find;
        let counter = find.counter();
        let count = line(&ctx, &counter, FontId::new(12.0, fonts::regular()), palette.muted);
        let (field, counter_rect, actions, scope_rect) =
            find_bar_regions(panel.shrink2(Vec2::new(8.0, 6.0)), count.size().x);
        let scope_response = ui.interact(scope_rect, Id::unique("find-scope-toggle"), Sense::click());
        let scope_hover = motion::hover(
            &ctx,
            Id::unique("find-scope-hover"),
            scope_response.hovered() || scope_response.has_focus(),
        );
        let scope_progress = motion::toggle(&ctx, Id::unique("find-scope-progress"), find.include_work);
        let scope_color = palette.muted.lerp_to_gamma(palette.ink, scope_hover);
        paint_find_scope_glyph(
            &ctx,
            ui.painter(),
            &mut self.icons,
            scope_rect.center(),
            15.0,
            scope_color,
            scope_progress,
        );
        if scope_response.clicked() {
            let next = !find.include_work;
            find.set_include_work(next);
            // Clicking the scope button must not leave keyboard focus stranded on the icon.
            find.focus = true;
            ctx.request_repaint();
        }
        scope_response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(if find.include_work {
                t(
                    language,
                    "Searching all journal events — click to search messages and final replies only",
                    "正在搜索全部日志内容 — 点击仅搜索用户消息与最终回复",
                )
            } else if find.scanning {
                t(
                    language,
                    "Searching messages and final replies… Click to include work history.",
                    "正在搜索消息与最终回复…点击可包含工作记录。",
                )
            } else if find.scope_matches_work() {
                t(
                    language,
                    "Searching messages and final replies (more matches in work history — click to include)",
                    "仅搜索用户消息与最终回复（工作记录中还有匹配 — 点击包含）",
                )
            } else {
                t(
                    language,
                    "Searching messages and final replies — click to search all journal events",
                    "仅搜索用户消息与最终回复 — 点击搜索全部日志内容",
                )
            });
        let mut editor = ui.new_child(egui::UiBuilder::new().max_rect(field));
        editor.spacing_mut().interact_size.y = field.height();
        let response = editor.add(
            egui::TextEdit::singleline(&mut find.query)
                .id(Id::unique("conversation-find-query"))
                .hint_text(t(language, "Find in conversation", "在对话中查找"))
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(6, 0)))
                .align(egui::Align2::LEFT_CENTER)
                .text_center_y(widgets::ink_center_y)
                .min_size(field.size())
                .desired_width(field.width())
                .font(FontId::new(13.0, fonts::regular())),
        );
        if find.focus {
            response.request_focus();
            find.focus = false;
        }
        if response.changed() {
            find.invalidate();
            ctx.request_repaint();
        }
        if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
            if ui.input(|input| input.modifiers.shift) {
                find.previous();
            } else {
                find.next();
            }
            find.focus = true;
        }
        let painter = ui.painter().with_clip_rect(counter_rect.intersect(ui.clip_rect()));
        widgets::paint_galley_ink_centered(
            &painter,
            counter_rect.center().x - count.size().x * 0.5,
            counter_rect.center().y,
            count,
        );
        for (index, (icon, tip)) in [
            ("up", t(language, "Previous match", "上一个匹配")),
            ("down", t(language, "Next match", "下一个匹配")),
            ("close", t(language, "Close find", "关闭查找")),
        ]
        .into_iter()
        .enumerate()
        {
            let rect = actions[index];
            let response = ui.interact(rect, Id::unique(("find-action", index)), Sense::click());
            let color = widgets::paint_button(ui, rect, &response, widgets::ButtonKind::Quiet, palette);
            self.icons
                .paint_optical(&ctx, ui.painter(), icon, centered_square(rect, 14.0), color);
            if response.clicked() {
                match index {
                    0 => find.previous(),
                    1 => find.next(),
                    _ => *close = true,
                }
            }
            response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(tip);
        }
    }

    fn refresh_runtime(&mut self) {
        self.picker_catalogue = None;
        self.model_chip = None;
        let previous = std::mem::replace(&mut self.connections, resolve_connections(&self.cfg));
        self.engine = shells::default_engine();
        // The editor and model discovery both replace the catalogue. Rebind live turns
        // by their saved reference, never by an index or the new default model.
        if self.workers.is_empty() {
            return;
        }
        let mut cancel_preps = Vec::new();
        let mut failures = Vec::new();
        for meta in self.sessions.iter().filter(|m| self.workers.contains_key(&m.id)) {
            let Some(reference) = meta.model_ref() else { continue };
            let Ok(next) = resolve_model(&self.connections, &reference) else {
                continue;
            };
            let old = resolve_model(&previous, &reference).ok();
            let inputs_changed = old
                .as_ref()
                .is_none_or(|old| old.model.input_type() != next.model.input_type());
            if inputs_changed
                || old.is_none_or(|old| {
                    old.model.context_window != next.model.context_window
                        || old.model.max_output != next.model.max_output
                        || fitted_session_effort(meta, &previous[old.connection_index], &old, &self.cfg)
                            != fitted_session_effort(meta, &self.connections[next.connection_index], &next, &self.cfg)
                })
            {
                match self.update_running_model(meta, &next, None) {
                    Ok(()) if inputs_changed => cancel_preps.push(meta.id.clone()),
                    Ok(()) => {}
                    Err(error) => failures.push(error),
                }
            }
        }
        for id in cancel_preps {
            self.cancel_steer_preps(&id);
        }
        for error in failures {
            self.model_change_error(error);
        }
    }

    /// The picker reads the in-memory configuration, not the asynchronously written file.
    /// Retire only the changed profile's request; another account can still finish normally.
    fn refresh_connection(&mut self, id: &str) {
        self.auth_catalogues.invalidate(id);
        self.refresh_runtime();
    }

    fn refresh_auth_models(&mut self, only: Option<&str>) {
        let now = Instant::now();
        for connection in self.connections.iter().filter(|connection| {
            only.is_none_or(|id| id == connection.id)
                && connection.connected
                && matches!(connection.service.auth, ServiceAuth::OAuth)
                && model_discovery::supports(connection.service)
        }) {
            let id = &connection.id;
            let Some(cancel) = self.auth_catalogues.begin(id, self.cfg.connections.get(id), now) else {
                continue;
            };
            let tx = self.worker_tx.clone();
            let thread_id = id.clone();
            let service = connection.service.id;
            let stored = connection.api_key.clone();
            let spawn = thread::Builder::new()
                .name("barehand-auth-models".into())
                .spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        model_discovery::fetch_for_connection(service, &thread_id, stored.as_deref(), &cancel)
                    }))
                    .unwrap_or_else(|_| Err("the model list refresh stopped unexpectedly".to_owned()));
                    let _ = tx.send(WorkerMessage::AuthModels {
                        connection_id: thread_id,
                        cancel,
                        result,
                    });
                });
            if spawn.is_err() {
                self.auth_catalogues
                    .0
                    .insert(id.clone(), AuthRefresh::RetryAt(now + AUTH_MODELS_RETRY));
            }
        }
    }

    fn apply_auth_models(
        &mut self,
        connection_id: String,
        cancel: &CancelToken,
        result: Result<Vec<ModelEntry>, String>,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        let Some(connection) = self.connections.iter().find(|connection| {
            connection.id == connection_id && connection.service.auth == ServiceAuth::OAuth && connection.connected
        }) else {
            self.auth_catalogues.invalidate(&connection_id);
            return;
        };
        if self
            .auth_catalogues
            .apply(&mut self.cfg, connection_id, connection.service.id, cancel, result)
        {
            self.save_config();
            self.refresh_runtime();
        }
    }

    pub(super) fn apply_theme(&mut self, ctx: &Context) {
        let dark = match self.cfg.theme {
            ThemeMode::System => barehand_platform::system::prefers_dark(),
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
        };
        if dark != self.dark {
            self.dark = dark;
            self.palette = Palette::from_dark(dark);
            barehand_ui::theme::apply(ctx, dark);
        }
    }

    /// Keep every scroll area on the Windows "Always show scroll bars" policy. The registry is
    /// checked at most twice a second and again whenever the window regains focus.
    fn refresh_scrollbar_policy(&mut self, ctx: &Context) {
        let now = Instant::now();
        if self
            .scrollbars_checked
            .is_none_or(|checked| now.saturating_duration_since(checked) >= Duration::from_secs(2))
        {
            self.scrollbars_always_visible = barehand_platform::system::always_show_scrollbars();
            self.scrollbars_checked = Some(now);
        }
        barehand_ui::widgets::set_always_show_scrollbars(ctx, self.scrollbars_always_visible);
    }

    /// Track whether this window is foreground.
    pub fn set_focused(&mut self, focused: bool) {
        if focused && !self.focused {
            self.project_availability.invalidate();
            self.archive_rows.invalidate();
            self.mention.invalidate_files();
        }
        self.focused = focused;
        if !focused {
            self.file_drag_active = false;
            // A focus reset that has not been sent yet is obsolete once the window is away
            // again; the next completed turn may request a fresh tray flash.
            self.attention_reset = false;
        }
        if focused {
            self.scrollbars_checked = None;
            // Discard stale taskbar attention requests when focus returns.
            self.request_attention = false;
            self.nav_open = false;
            if let Some(palette) = self.command_palette.as_mut() {
                palette.refocus();
            }
            if let Some(dialog) = self.rename_dialog.as_mut() {
                dialog.refocus();
            }
            if let Some(dialog) = self.git_quick.as_mut() {
                dialog.refocus();
            }
            if self.attention_active {
                self.attention_reset = true;
            }
            if let Some(id) = self.view_session.as_deref()
                && !self.manual_unread.contains(id)
                && self.unread.remove(id)
            {
                self.activity_details.remove(id);
                self.persist_unread();
            }
            // egui drops text focus when the native window is deactivated. The new-conversation
            // page is a text field first, so a returning person can type immediately.
            if self.view_new {
                self.focus_composer = true;
            }
        }
    }

    /// The host reports whether a file drag is currently over the window.
    pub fn set_file_drag(&mut self, active: bool) {
        self.file_drag_active = active;
    }

    /// Stop any work when the window is going away.
    pub fn shutdown(&mut self) {
        self.cancel_titles();
        self.storage.invalidate();
        self.project_availability.invalidate();
        let _ = self.delegate_monitor_stop.send(());
        self.initial_index = None;
        self.menubar_filter_search.invalidate();
        self.palette_search.invalidate();
        // A forced shutdown may bypass the normal file-operation close gate. Commit the
        // reserved queue slots before snapshotting drafts, without dispatching any turns.
        for write in std::mem::take(&mut self.queue_writes) {
            let result = write
                .job
                .finish_writer()
                .unwrap_or_else(|| Err("The image writer stopped.".into()));
            self.finish_queue_write(&write.session, write.id, write.attachments, result);
        }
        // Return removed queue heads before snapshotting; direct sends still own their drafts.
        for prep in std::mem::take(&mut self.send_preps) {
            prep.job.cancel();
            if let SendPrepKind::Queued(send) = prep.kind {
                self.waiting.entry(send.meta.id).or_default().insert(0, send.message);
            }
        }
        // Persist queue entries by their stored names, without decoding media on exit.
        let mut stored = self.stored_drafts();
        for (session_id, messages) in std::mem::take(&mut self.waiting) {
            let draft = stored.entry(session_id).or_default();
            for message in messages {
                // A steering message already handed to the running turn is on its way to the
                // model; putting it in the draft as well would send it twice.
                if message.mode != outbox::WaitingMode::Steer {
                    append_waiting_stored(draft, message);
                }
            }
        }
        stored.retain(|_, draft| !draft.text.is_empty() || !draft.files.is_empty());
        self.cancel_turns();
        self.workers.clear();
        let (_, empty_rx) = mpsc::channel();
        self.worker_rx = empty_rx; // disconnect blocked sends; do not wait for a UI that is exiting
        self.side_chats.clear();
        self.side_running.clear();
        // An older rename cannot be allowed to overwrite the final profile on exit.
        if let Some(writer) = self.profile_writes.pending.take() {
            if let Some(result) = writer.finish_writer() {
                if let Some(failed) = result.failed_edits {
                    self.profile_writes.unconfirmed = failed;
                }
                self.profile_writes.retry_ui_on_exit |= result.state.is_err();
                if let Some(version) = result.version {
                    self.config_version = version;
                }
                if let Some(config) = result.config {
                    self.config_error = config.err().map(|e| e.to_string());
                }
            } else {
                self.profile_writes.config |= self.profile_writes.writing_config;
                self.profile_writes.retry_ui_on_exit = true;
            }
        }
        if self.profile_writes.config || self.config_error.is_some() {
            let _ = self.config_version.save(&self.cfg, &self.paths);
        }
        let writes = &mut self.profile_writes;
        session_index::merge_older(&mut writes.edits, std::mem::take(&mut writes.unconfirmed));
        let _ = session_index::save_edits(&self.store, &mut writes.edits);
        self.remember_view();
        if self.profile_writes.ui || self.profile_writes.retry_ui_on_exit {
            let _ = crate::ui_state::save(&self.ui_state_path(), &self.ui_state);
        }
        if self.profile_writes.drafts_on_disk || self.profile_writes.retry_ui_on_exit || !stored.is_empty() {
            let _ = crate::drafts::save(&self.drafts_path(), &stored);
        }
    }

    /// Remove one composer's Side Chat state. An already-running worker keeps its `side_running`
    /// entry until its completion message arrives, so that composer cannot start a second worker.
    fn clear_side_lane(&mut self, key: &str) {
        if let Some(chat) = self.side_chats.remove(key) {
            chat.cancel();
        }
    }

    /// Finished Side Chat answers are temporary offscreen UI state. Keep the lane for the composer
    /// on screen; release the text of other inactive lanes. A running lane is left alone.
    fn release_inactive_side_chats(&mut self) {
        let current = self.draft_key();
        self.side_chats.retain(|key, chat| *key == current || chat.is_running());
    }

    /// The new-conversation composer became a real session: its Side Chat lane moves with it.
    fn adopt_side_lane(&mut self, from_key: &str, to_key: &str) {
        if from_key == to_key {
            return;
        }
        if let Some(chat) = self.side_chats.remove(from_key) {
            let worker = self.side_running.remove(from_key);
            self.side_chats.insert(to_key.to_owned(), chat);
            if let Some(worker) = worker {
                self.side_running.insert(to_key.to_owned(), worker);
            }
        } else {
            self.side_running.remove(from_key);
        }
    }

    /// Drain a bounded slice before a frame. Bursty network delivery must not starve input/paint.
    /// The host schedules another frame when the batch is exhausted, even if no new wake arrives.
    pub fn drain_worker(&mut self, ctx: &Context) -> bool {
        self.worker_tx.wake.begin_drain();
        let started = Instant::now();
        let mut processed = 0;
        loop {
            if processed >= WORKER_BATCH_LIMIT || started.elapsed() >= WORKER_BATCH_TIME {
                return true;
            }
            let message = match self.worker_rx.try_recv() {
                Ok(message) => message,
                Err(std::sync::mpsc::TryRecvError::Empty) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return false;
                }
            };
            processed += 1;
            match message {
                WorkerMessage::History(loaded) => self.finish_history(*loaded),
                WorkerMessage::Delegates(delegates) => {
                    self.activity_badges = None;
                    self.delegates = delegates;
                }
                WorkerMessage::Event { session_id, event } => {
                    let session_id = session_id.as_ref();
                    let refresh = matches!(event, AgentEvent::TurnStarted { .. } | AgentEvent::UserSteer { .. });
                    match &event {
                        AgentEvent::InputAccepted => {
                            self.record_input(session_id);
                            if let Some(input) = self.workers.get_mut(session_id).and_then(|w| w.unconfirmed.take()) {
                                let text = match &input {
                                    Submitted::Draft(draft, typed) => typed.as_deref().unwrap_or(&draft.text),
                                    Submitted::Queued(message) => message.prompt(),
                                };
                                self.title_for_input(session_id, text);
                                if matches!(input, Submitted::Draft(..)) {
                                    self.persist_drafts();
                                }
                            }
                        }
                        AgentEvent::ContextTrimmed(result) => self.report_trim(session_id, result),
                        AgentEvent::TurnStarted { .. } => {
                            self.failed_sessions.remove(session_id);
                        }
                        AgentEvent::Notice { text } => {
                            self.notice(text);
                        }
                        AgentEvent::UserSteer { id, text } => {
                            self.record_input(session_id);
                            self.title_for_input(session_id, text);
                            if let Some(waiting) = self.waiting.get_mut(session_id) {
                                waiting.retain(|message| message.id != *id);
                                if waiting.is_empty() {
                                    self.waiting.remove(session_id);
                                }
                            }
                            self.waiting_expanded.remove(id);
                        }
                        _ => {}
                    }
                    self.history.apply_live_event(&mut self.live, session_id, event);
                    if refresh && self.view_session.as_deref() == Some(session_id) {
                        self.refresh_history(session_id);
                    }
                }
                WorkerMessage::Done { session_id, outcome } => self.finish_turn(ctx, session_id, outcome),
                WorkerMessage::SideEvent { side_id, event } => {
                    if let Some((key, _)) = self.side_running.iter().find(|(_, id)| **id == side_id)
                        && let Some(chat) = self.side_chats.get_mut(key)
                    {
                        chat.apply_event(event);
                    }
                }
                WorkerMessage::SideDone { side_id, outcome } => self.finish_side_turn(side_id, outcome),
                WorkerMessage::TitleDone {
                    session_id,
                    expected_title,
                    cancel,
                    title,
                } => self.finish_title(&session_id, expected_title, &cancel, title),
                WorkerMessage::AuthModels {
                    connection_id,
                    cancel,
                    result,
                } => {
                    self.apply_auth_models(connection_id, &cancel, result);
                }
            }
        }
    }

    /// Draw one frame.
    pub fn ui(&mut self, ui: &mut Ui) {
        self.pointer_over_log = false;
        self.toast_obstacle = Rect::NOTHING;
        let palette = self.palette;
        let rect = ui.max_rect();
        let ctx = ui.ctx().clone();
        self.label_drag.before_layout(&ctx, self.context_menu.is_some());
        if self.context_menu.as_ref().is_some_and(|menu| menu.selection) {
            // The menu already owns the copied string. Preserve its highlight
            // without materializing a second copy every frame.
            ctx.plugin::<egui::text_selection::LabelSelectionState>()
                .lock()
                .hold_selection(true);
        }
        let mut selection_click: Option<Pos2> = None;
        if self.label_drag != LabelDrag::Native
            && let Some(position) = secondary_press(&ctx)
        {
            // Give the selection menu priority over the reply's own menu.
            let inside_existing = self
                .context_menu
                .as_ref()
                .is_some_and(|menu| menu.selection && menu.panel.contains(position));
            if !inside_existing && self.context_menu.as_ref().is_some_and(|menu| menu.selection) {
                self.context_menu = None;
            }
            if !inside_existing && self.settings.is_none() && self.splash.is_none() {
                let plugin = ctx.plugin::<egui::text_selection::LabelSelectionState>();
                let mut guard = plugin.lock();
                if !guard.selection_hit(&ctx, egui::PointerButton::Secondary, position) {
                    guard.clear_selection();
                } else if position.y >= HEADER_HEIGHT {
                    // The labels materialize the text while drawing below.
                    guard.request_copy();
                    selection_click = Some(position);
                }
            }
        }
        let menu_keys = self
            .context_menu
            .as_ref()
            .and_then(|menu| menu.editor)
            .map(|_| ctx.input_mut(take_editor_keys));
        self.sync_leave_mode_power();
        // The Preview tab sets this again while drawing; absent it, the Shell hides WebView2.
        self.preview_surface = None;
        let splash_gate = splash::begin_frame(self, &ctx, ui);
        if !splash_gate.blocks_input
            && ctx.input(|i| i.events.iter().any(|event| matches!(event, egui::Event::PasteImage(_))))
            && self.composer_wants_clipboard_paste(&ctx)
        {
            let images: Vec<_> = ctx.input_mut(|input| {
                input
                    .events
                    .extract_if(.., |event| matches!(event, egui::Event::PasteImage(_)))
                    .filter_map(|event| match event {
                        egui::Event::PasteImage(image) => Some(attachments::Import::Pixels(image)),
                        _ => None,
                    })
                    .collect()
            });
            self.queue_attachments(&ctx, images.into_iter());
        }
        ui.painter().rect_filled(rect, 0.0, palette.bg);
        // The overlay menubar owns keyboard focus while it is open; global shortcuts stay off
        // until it is dismissed.
        if !self.any_modal() && !self.nav_open && !splash_gate.blocks_input && !self.workbench.terminal_focused() {
            self.handle_shortcuts(&ctx, rect.width());
        }
        self.refresh_scrollbar_policy(ui.ctx());
        with_popup_focus(&ctx, menu_keys.is_some(), || self.draw(ui, rect));
        if let Some(request) = super::markdown::take_link_menu_request(&ctx) {
            self.request_link_menu(&ctx, request);
        } else if self.reply_link.pending() {
            if self.drop_blocked() || super::preview::menu_interrupted(&ctx) {
                self.reply_link = Default::default();
            } else if let Some((request, preview)) = self.reply_link.take() {
                self.open_link_menu(&ctx, request, preview);
            }
        }
        if self.pick_files_requested {
            self.pick_files_requested = false;
            if !self.any_modal() {
                let title = t(self.cfg.language, "Add images or files", "添加图片或文件");
                match barehand_platform::dialog::pick_files(title) {
                    Ok(paths) if !paths.is_empty() => {
                        self.attach_paths(&ctx, paths);
                        ctx.request_repaint();
                    }
                    Ok(_) => {}
                    Err(error) => self.notice(&error),
                }
            }
        }
        if self.pick_project_folder_requested {
            self.pick_project_folder_requested = false;
            let open_after_pick = std::mem::take(&mut self.start_picked_project);
            if !self.any_modal() {
                match barehand_platform::dialog::pick_folder("Add a project: a folder to work in") {
                    Ok(Some(path)) => {
                        let action = if open_after_pick {
                            ProjectAction::Open
                        } else {
                            ProjectAction::Add
                        };
                        self.check_project(&ctx, path, action);
                    }
                    Ok(None) => {}
                    Err(error) => self.notice(&error),
                }
            }
        }
        if !self.overlay_open()
            && let Some(service) = self.pending_service.take()
        {
            self.dismiss_model_picker();
            match service {
                "settings" => settings::open_default(self, &ctx),
                "shortcuts" => settings::open_shortcuts(self, &ctx),
                "general" => settings::open_general(self, &ctx),
                "about" => settings::open_about(self, &ctx),
                "more" => settings::open_models(self, &ctx, None, true),
                "models" => settings::open_models(self, &ctx, None, false),
                other => settings::open_models(self, &ctx, Some(other), false),
            }
        }
        if self.settings.is_some() {
            settings::draw(self, &ctx, rect);
        }
        if let Some(position) = selection_click {
            let selected = ctx
                .plugin::<egui::text_selection::LabelSelectionState>()
                .lock()
                .selected_text();
            if let Some(text) = selected
                && !text.trim().is_empty()
            {
                // Replace any item menu that was opened while the reply laid itself out.
                self.context_menu = None;
                let mut menu = ContextMenu::selection(self.cfg.language, position);
                let citation = (self.view_session.is_some()
                    && self.conversation_viewport.is_some_and(|rect| rect.contains(position)))
                .then(|| text.clone());
                menu.edit(
                    self.cfg.language,
                    super::context_menu::EditAction::Copy,
                    Some(ContextAction::Copy(text)),
                );
                if let Some(text) = citation {
                    menu.cite(self.cfg.language, text);
                }
                menu.separator();
                menu.item(
                    t(self.cfg.language, "Clear selection", "清除选区"),
                    Some("close"),
                    None,
                    ContextAction::ClearTextSelection,
                );
                self.show_context_menu(&ctx, menu);
            }
        }
        self.label_drag.after_layout(&ctx);
        if let Some(keys) = menu_keys {
            ctx.input_mut(|input| input.events.extend(keys));
        }
        overlays::draw(self, &ctx, rect);
        rewind_dialog::draw(self, &ctx, rect);
        workbench::confirm(self, &ctx);
        if let Some(job) = &self.image_copy
            && let Some(result) = job.poll()
        {
            if let Some(viewer) = self.image_viewer.as_mut().filter(|viewer| job.belongs_to(viewer)) {
                viewer.finished(result.map(|()| "Copied the image".into()));
            } else if let Err(error) = result {
                self.notice(&error);
            } else {
                self.notify_l("Copied the image", "图片已复制", 2.0, Some(ToastMark::Success));
            }
            self.image_copy = None;
        }
        if let Some(job) = &self.image_save
            && let Some(result) = job.poll()
        {
            if let Some(viewer) = self.image_viewer.as_mut().filter(|viewer| job.belongs_to(viewer)) {
                viewer.finished(result);
            } else {
                match result {
                    Ok(message) => self.notify(message, 4.0, Some(ToastMark::Success)),
                    Err(error) => self.notice(&error),
                }
            }
            self.image_save = None;
        }
        let close_image_viewer = self
            .image_viewer
            .as_mut()
            .is_some_and(|viewer| viewer.draw(&ctx, rect, &mut self.image_copy, &mut self.image_save));
        if close_image_viewer {
            self.image_viewer = None;
        }
        motion::sweep_foreground(&ctx, rect);
        if let Some(surface) = &mut self.preview_surface
            && !self.workbench.selector_open()
            && let Some(panel) = overlays::menu_panel(&ctx)
        {
            surface.menu = Some(panel);
        }
        // Informational maps to the Windows tray flash (FLASHW_TRAY | FLASHW_TIMERNOFG):
        // the taskbar button flashes until the window comes forward, then the reset below stops it.
        if self.request_attention {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Informational,
            ));
            self.request_attention = false;
            self.attention_active = true;
        }
        if self.attention_reset {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Reset,
            ));
            self.attention_reset = false;
            self.attention_active = false;
        }
        self.draw_toasts(&ctx, rect);
        splash::draw(self, &ctx, rect);
        // Stop is the last Escape handler. Give completions, menus, IME and text
        // fields the first chance to consume it, regardless of draw order.
        if (self.current_running() || self.current_preparing())
            && !self.any_modal()
            && !self.model_picker_open
            && !self.slash.is_active()
            && !self.mention.is_active()
            && ctx.input(|input| input.key_pressed(egui::Key::Escape))
        {
            self.stop_current();
        }
        self.brand.maintain(&ctx);
        self.flush_profile(&ctx);
    }

    fn draw(&mut self, ui: &mut Ui, rect: Rect) {
        self.poll_initial_index();
        self.poll_storage(ui.ctx());
        self.poll_session_transfer();
        self.poll_rewind();
        self.poll_project_check(ui.ctx());
        self.poll_git_write(ui.ctx());
        self.poll_project_detach();
        self.poll_shell_actions();
        self.poll_completion_folder();
        if let Some((session, result)) = self.workbench.poll_trim() {
            self.report_trim(&session, &result);
        }
        if let Some(receipt) = self.workbench.poll_restore() {
            self.report_restore(receipt);
        }
        if let Some(outcome) = self.workbench.poll_save_copy() {
            match outcome {
                workbench::CopyOutcome::Saved { destination } => {
                    let text = match self.cfg.language {
                        Language::Chinese => {
                            format!("已保存副本到 {}", destination.display())
                        }
                        Language::English => {
                            format!("Saved a copy to {}", destination.display())
                        }
                    };
                    self.notify(text, 4.0, Some(ToastMark::Success));
                }
                workbench::CopyOutcome::Failed {
                    source,
                    destination,
                    error,
                } => {
                    let text = match self.cfg.language {
                        Language::Chinese => {
                            format!("无法将 {} 保存到 {}：{error}", source.display(), destination.display())
                        }
                        Language::English => {
                            format!(
                                "Could not save {} to {}: {error}",
                                source.display(),
                                destination.display()
                            )
                        }
                    };
                    self.notify(text, 5.0, Some(ToastMark::Failure));
                }
            }
        }
        self.poll_imports(ui.ctx());
        self.poll_send_preps(ui.ctx());
        self.poll_queue_writes(ui.ctx());
        self.refresh_user_commands(ui.ctx());
        self.titlebar_exclusions.clear();
        let caret_color = self.palette.violet;
        if ui.style().visuals.text_cursor.stroke != Stroke::new(2.0, caret_color) {
            ui.ctx().all_styles_mut(|style| {
                style.visuals.text_cursor.stroke = Stroke::new(2.0, caret_color);
            });
        }
        let width = rect.width();
        let ctx = ui.ctx().clone();
        let narrow = width <= 760.0;
        let workbench_open = self.workbench.open;
        let menubar_visible = dock_menubar(width, self.cfg.window.menubar_visible, workbench_open);
        // Share one clock between the menu edge and the main page's left gutter.
        let menubar_seconds = if menubar_visible {
            motion::CALM_SECONDS
        } else {
            motion::MENUBAR_EXIT_SECONDS
        };
        let menubar_target = if menubar_visible { 1.0 } else { 0.0 };
        let menubar_progress =
            motion::fraction_with(&ctx, Id::unique("menubar-dock-open"), menubar_target, menubar_seconds);
        // Sampled after `fraction_with`, which registers this frame's target: a toggle is already
        // "in flight" on the frame it starts, when the eased value still sits at the old end.
        let menubar_at_rest = motion::fraction_at_rest(&ctx, Id::unique("menubar-dock-open"), menubar_target);
        let menubar_target_width = self.cfg.window.menubar_width;
        let menubar_layout_width = menubar_target_width * menubar_progress;
        // Wrap text at the settled width from the first frame of a slide.
        let menubar_settled_width = if menubar_visible { menubar_target_width } else { 0.0 };
        // A newly docked menubar must release overlay focus and caption suppression.
        if menubar_visible {
            self.nav_open = false;
        }
        let overlay_target = self.nav_open && !menubar_visible;
        let overlay_progress = motion::fraction_with(
            &ctx,
            Id::unique("menubar-overlay-open"),
            if overlay_target { 1.0 } else { 0.0 },
            motion::CALM_SECONDS,
        );
        self.menubar_overlay_progress = overlay_progress;
        let workbench_target = if workbench_open { 1.0 } else { 0.0 };
        let workbench_progress = motion::fraction_with(
            &ctx,
            Id::unique("workbench-dock-open"),
            workbench_target,
            motion::CALM_SECONDS,
        );
        let workbench_at_rest = motion::fraction_at_rest(&ctx, Id::unique("workbench-dock-open"), workbench_target);
        let resizable = workbench_open && workbench_at_rest && !narrow && self.preview_interactive();
        let preferred = if resizable {
            self.resize_workbench(&ctx, width, menubar_settled_width)
        } else {
            self.workbench_grab_offset = None;
            self.cfg.window.workbench_width
        };
        let target = workbench_settled_width(width, menubar_settled_width, preferred);
        let dragging = self.workbench_grab_offset.is_some();
        let workbench_target_width = if workbench_open {
            let displayed = if !narrow && workbench_at_rest {
                let duration = if dragging {
                    motion::CONTROL_SECONDS * 0.5
                } else {
                    motion::SETTLE_SECONDS
                };
                let width_now = motion::scalar_with(&ctx, splitter_id(), target, duration);
                if (width_now - target).abs() < 0.5 {
                    target
                } else {
                    workbench_settled_width(width, menubar_settled_width, width_now.round())
                }
            } else {
                target
            };
            self.workbench_settled_width = displayed;
            displayed
        } else if workbench_at_rest {
            0.0
        } else {
            self.workbench_settled_width
        };
        // Live dragging follows the seam; a released or reset layout wraps only once.
        let settled_workbench = if !workbench_open {
            0.0
        } else if dragging {
            workbench_target_width
        } else {
            target
        };
        let settled_main_width = main_settled_width(width, settled_workbench, menubar_settled_width);
        self.slide_in_flight = !menubar_at_rest || !workbench_at_rest || workbench_target_width != settled_workbench;
        let (main_right, workbench_translate_x) =
            workbench_slide_geometry(rect.right(), workbench_target_width, workbench_progress, narrow);
        let main_rect = Rect::from_min_max(
            Pos2::new(menubar_layout_width, 0.0),
            Pos2::new(main_right, rect.bottom()),
        );
        let workbench_left = rect.right() - workbench_target_width * workbench_progress;
        let menu_weight = (1.0 - menubar_progress).clamp(0.0, 1.0);
        self.draw_header(ui, main_rect, rect.right(), workbench_left, menu_weight);

        // A full-width workbench covers every control below the header.
        if !(narrow && workbench_open && workbench_target_width >= width) {
            if !self.view_new {
                self.draw_session(ui, main_rect, settled_main_width);
            } else if self.has_usable_model() {
                self.draw_ready_welcome(ui, main_rect, settled_main_width);
            } else {
                self.draw_setup_welcome(ui, main_rect, settled_main_width);
            }
        }
        self.menubar_brand_rect = None;
        if menubar_progress > 0.01 {
            self.draw_menubar_layer(
                ui,
                menubar_docked_layer(),
                Rect::from_min_size(rect.min, Vec2::new(menubar_target_width.max(1.0), rect.height())),
                menubar_progress,
                menubar_visible,
            );
        } else {
            hide_menubar_layer(&ctx, menubar_docked_layer(), rect);
        }
        if narrow && workbench_progress > 0.001 && workbench_target_width < width {
            // Keep native window controls outside the workbench's dismissal scrim.
            let scrim_rect = Rect::from_min_max(
                Pos2::new(rect.left(), HEADER_HEIGHT),
                Pos2::new(
                    rect.right() - workbench_target_width * workbench_progress,
                    rect.bottom(),
                ),
            );
            ui.painter().rect_filled(
                scrim_rect,
                0.0,
                Color32::from_black_alpha((96.0 * workbench_progress).round() as u8),
            );
            if workbench_open {
                let scrim = ui.interact(scrim_rect, Id::unique("workbench-scrim"), Sense::click());
                if scrim.clicked() {
                    self.workbench.close();
                }
            }
        }
        if workbench_open || workbench_progress > 0.001 {
            // Use separate tab and body scopes: a single hover target over the full workbench
            // would mask the window controls on the layer below.
            let workbench_layer = egui::LayerId::new(egui::Order::Background, Id::unique("workbench-layer"));
            let workbench_rect = Rect::from_min_max(Pos2::new(rect.right() - workbench_target_width, 0.0), rect.max);
            let tabs_right = rect.right() - CAPTION_WIDTH - if narrow { WORKBENCH_TOGGLE_SPACE + 4.0 } else { 0.0 };
            // This transform affects hit testing as well as paint.
            ctx.set_transform_layer(
                workbench_layer,
                egui::emath::TSTransform::from_translation(Vec2::new(workbench_translate_x, 0.0)),
            );
            workbench::draw(
                self,
                ui,
                workbench_rect,
                tabs_right,
                workbench_layer,
                workbench_translate_x,
            );
            if resizable {
                self.draw_splitter(ui, workbench_layer, workbench_rect);
            }
            if let Some(selector) = self.workbench.selector_rect {
                self.titlebar_exclusions
                    .push(selector.translate(Vec2::new(workbench_translate_x, 0.0)));
            }
            // Read clock time outside `memory_mut`: `memory_mut` and `input` both lock ContextImpl.
            let now_time = ctx.input(|i| i.time);
            ctx.memory_mut(|memory| {
                memory.areas_mut().set_state(
                    workbench_layer,
                    egui::AreaState {
                        // AreaState lives in the layer's own coordinates; the layer transform put
                        // it on screen.
                        pivot_pos: Some(workbench_rect.min),
                        pivot: egui::Align2::LEFT_TOP,
                        size: Some(workbench_rect.size()),
                        interactable: workbench_open,
                        last_became_visible_at: Some(now_time),
                    },
                );
            });
            if !workbench_open {
                self.workbench.pump_terminals();
            }
        } else {
            self.workbench.pump_terminals();
            self.workbench.release_closed_payloads();
        }
        if overlay_progress > 0.001 {
            self.draw_menubar_overlay(ui, rect, overlay_progress);
        } else {
            hide_menubar_layer(&ctx, menubar_overlay_layer(), rect);
        }
        self.finish_titlebar(&ctx, rect);
        if !menubar_visible && !self.nav_open {
            // The whole menubar is leaving; do not replay its children as separate ghosts.
            motion::cancel_slides(&ctx, menubar_slide_group());
        }
    }

    // Read the previous hit rect before layout. Anchor the drag to the press, not
    // the eased seam, so clamping or dropped frames never accumulate pointer drift.
    fn resize_workbench(&mut self, ctx: &Context, width: f32, menubar: f32) -> f32 {
        let saved = self.cfg.window.workbench_width;
        let previous = self.workbench_grab_offset.take();
        let Some(response) = ctx.read_response(splitter_id()) else {
            return saved;
        };
        let primary = egui::PointerButton::Primary;
        let target = if response.double_clicked() {
            WindowState::DEFAULT_WORKBENCH_WIDTH
        } else if (response.dragged_by(primary) || response.drag_stopped_by(primary))
            && let Some(pos) = response.interact_pointer_pos()
        {
            let offset = previous.unwrap_or_else(|| {
                ctx.input(|i| i.pointer.press_origin())
                    .map_or(0.0, |p| p.x - response.rect.center().x)
            });
            let target = workbench_settled_width(width, menubar, (width - pos.x + offset).round());
            if response.dragged() {
                self.workbench_grab_offset = Some(offset);
                return target;
            }
            target
        } else {
            return saved;
        };
        if saved != target {
            self.cfg.window.workbench_width = target;
            self.save_config();
        }
        target
    }

    fn draw_splitter(&mut self, ui: &mut Ui, layer: egui::LayerId, workbench: Rect) {
        let x = workbench.left();
        let hit = Rect::from_min_max(
            Pos2::new(x - SPLITTER_HALF_WIDTH, workbench.top()),
            Pos2::new(x + SPLITTER_HALF_WIDTH, workbench.bottom()),
        );
        self.titlebar_exclusions.push(hit);
        let ui = ui.new_child(UiBuilder::new().layer_id(layer).max_rect(hit));
        let id = splitter_id();
        let response = ui
            .interact(hit, id, Sense::CLICK | Sense::DRAG)
            .on_hover_and_drag_cursor(CursorIcon::ResizeHorizontal);
        let active = response.dragged() || response.is_pointer_button_down_on();
        let hover = motion::hover(ui.ctx(), id.with("hover"), active || response.hovered());
        let press = motion::toggle(ui.ctx(), id.with("press"), active);
        if hover > 0.0 {
            let color = self.palette.violet.gamma_multiply(0.45 * hover);
            ui.painter().vline(x, hit.y_range(), Stroke::new(1.0 + press, color));
        }
    }

    fn has_usable_model(&self) -> bool {
        self.connections
            .iter()
            .any(|connection| connection.connected && !connection.models.is_empty())
            || default_model(&self.connections, &self.cfg).is_some()
    }

    // Conversations

    fn current_meta(&self) -> Option<&SessionMeta> {
        let id = self.view_session.as_deref()?;
        // The header, the menu and the log ask several times a frame; remember where the open
        // conversation sits and re-check it by id, so a long index is scanned once, not per call.
        if let Some(index) = self.current_index.get()
            && let Some(session) = self.sessions.get(index)
            && session.id == id
        {
            return Some(session);
        }
        let index = self.sessions.iter().position(|session| session.id == id)?;
        self.current_index.set(Some(index));
        self.sessions.get(index)
    }

    fn current_model(&self) -> Option<ModelChoice> {
        if self.view_new
            && let Some(reference) = &self.next_model
            && let Ok(choice) = resolve_model(&self.connections, reference)
        {
            return Some(choice);
        }
        if self.view_new {
            // A new conversation has no saved reference: the default (or the person's staged
            // pick) is the right model for it.
            return default_model(&self.connections, &self.cfg);
        }
        // An existing conversation dispatches strictly: a saved reference that no longer
        // resolves is not silently replaced by another connection's default.
        match self
            .current_meta()
            .map(|meta| session_choice(&self.connections, &self.cfg, meta))
        {
            Some(Ok(choice)) => Some(choice),
            Some(Err(_)) | None => None,
        }
    }

    /// The conversation's saved model reference when it cannot resolve to a usable model. The
    /// composer chip shows it as unavailable rather than presenting a fallback as active.
    fn unavailable_model(&self) -> Option<ModelRef> {
        if self.view_new {
            return None;
        }
        let meta = self.current_meta()?;
        let reference = meta.model_ref()?;
        resolve_model(&self.connections, &reference)
            .is_err()
            .then_some(reference)
    }

    /// A localized notice for a conversation whose saved model cannot be resolved. The
    /// conversation keeps its own model; nothing is sent with a replacement until one is picked.
    fn notice_unavailable_model(&mut self, reference: &ModelRef, retry: bool) {
        let detail = match resolve_model(&self.connections, reference) {
            Err(error) => error.to_string(),
            Ok(_) => String::new(),
        };
        let reference_text = format!("{}/{}", reference.provider, reference.model);
        let choose = t(
            self.cfg.language,
            " Pick another model in the composer to continue.",
            "请在输入框中选择其他模型后继续。",
        );
        let message = match (self.cfg.language, retry) {
            (Language::English, false) => {
                format!("This conversation's model is no longer available ({reference_text}: {detail}).{choose}")
            }
            (Language::Chinese, false) => {
                format!("此对话的模型已不可用（{reference_text}：{detail}）。请在输入框中选择其他模型后继续。")
            }
            (Language::English, true) => format!(
                "This conversation's model is no longer available ({reference_text}: {detail}). Pick another model in the composer to retry."
            ),
            (Language::Chinese, true) => {
                format!("此对话的模型已不可用（{reference_text}：{detail}）。请在输入框中选择其他模型后重试。")
            }
        };
        self.notice(&message);
    }

    /// A short human label for a resolved model, used in model-switch notes and toasts.
    fn model_choice_label(choice: &ModelChoice) -> String {
        let label = choice.model.label.trim();
        if label.is_empty() {
            choice.reference.model.clone()
        } else {
            label.to_owned()
        }
    }

    /// Build the model-facing fields the worker needs to switch to `choice` at its next step.
    /// This mirrors the connection/auth half of `spawn_session_turn` without starting a new turn.
    fn model_update_for(
        &self,
        meta: &SessionMeta,
        choice: &ModelChoice,
        effort: Option<String>,
        notice: Option<String>,
    ) -> Result<ModelUpdate, String> {
        let connection = self
            .connections
            .get(choice.connection_index)
            .ok_or_else(|| "The selected model is no longer available.".to_owned())?;
        let Some(context_window) = choice.model.context_window.filter(|window| *window > 0) else {
            return Err(format!(
                "{} has no context window. Add one in Settings → Models.",
                connection.service.name
            ));
        };
        let (style, base_url, extra_body) = turn_wire(meta.connection.as_ref(), connection);
        let (cache_keepalive_s, cache_keepalive_max) = connection.cache_keepalive(&self.cfg);
        Ok(ModelUpdate {
            supports_websockets: connection.websockets(style, &base_url),
            setup: connection.setup(),
            service_id: connection.service.id.to_owned(),
            style,
            base_url,
            api_key: connection.api_key.clone(),
            model: choice.reference.model.clone(),
            context_window,
            max_output_tokens: choice.model.max_output,
            input_type: choice.model.input_type(),
            effort,
            extra_body,
            extra_headers: Vec::new(),
            url: None,
            cache_keepalive_s,
            cache_keepalive_max,
            notice,
        })
    }

    /// Forward a usable selection to the running turn. An invalid target must not
    /// replace its working model or silently redirect the next queued message.
    fn update_running_model(
        &self,
        meta: &SessionMeta,
        choice: &ModelChoice,
        notice: Option<String>,
    ) -> Result<(), String> {
        let Some(worker) = self.workers.get(&meta.id) else {
            return Ok(());
        };
        self.validate_turnable(choice)?;
        let connection = &self.connections[choice.connection_index];
        let effort = fitted_session_effort(meta, connection, choice, &self.cfg);
        let mut update = self.model_update_for(meta, choice, effort, notice)?;
        let mut slot = worker
            .model_updates
            .lock()
            .map_err(|_| "The running turn could not accept the model switch.".to_owned())?;
        // A settings or effort edit can overtake a picker switch before the next call.
        if update.notice.is_none()
            && let Some(pending) = slot.as_mut()
        {
            update.notice = pending.notice.take();
        }
        *slot = Some(update);
        Ok(())
    }

    /// Model changes get a journal note; effort-only changes are silent.
    fn deliver_running_model_change(&mut self, meta: &SessionMeta, previous_ref: Option<ModelRef>) {
        let choice = match session_choice(&self.connections, &self.cfg, meta) {
            Ok(choice) => choice,
            Err(error) => return self.model_change_error(error.to_string()),
        };
        let changed = previous_ref.as_ref() != Some(&choice.reference);
        let new_label = Self::model_choice_label(&choice);
        let notice = changed.then(|| format!("New Model · {new_label}"));
        match self.update_running_model(meta, &choice, notice) {
            Ok(()) if changed => {
                let toast = match self.cfg.language {
                    Language::Chinese => format!("模型：{new_label}（下一步起生效）"),
                    Language::English => format!("Model: {new_label} from the next step"),
                };
                self.notice(&toast);
            }
            Ok(_) => {}
            Err(error) => self.model_change_error(error),
        }
    }

    fn model_change_error(&mut self, error: String) {
        self.notice_with(
            "The new model is not ready; the running turn keeps its current model",
            "新模型尚未就绪，当前回合继续使用原模型",
            error,
        );
    }

    /// Keep a conversation's connection snapshot until it switches connections.
    fn capture_connection(&self, meta: &mut SessionMeta, choice: &ModelChoice) {
        let Some(connection) = self.connections.get(choice.connection_index) else {
            return;
        };
        capture_connection(meta, connection);
    }

    /// Read the personal message-command folder (`~/.barehand/commands`); project folders are
    /// deliberately never scanned.
    fn refresh_user_commands(&mut self, ctx: &Context) {
        if !self.user_commands.needs_load() {
            return;
        }
        let dir = self.paths.root().join("commands");
        self.user_commands.update(ctx, move |_, cancel| {
            let taken: Vec<_> = slash::COMMANDS
                .iter()
                .map(|info| info.name.trim_start_matches('/'))
                .collect();
            Ok(user_commands::load(&dir, &taken, cancel))
        });
    }

    /// Picking a conversation or opening Settings reads the commands folder again.
    fn reload_user_commands(&mut self) {
        self.user_commands.invalidate();
    }

    fn current_effort(&self) -> Option<String> {
        self.effort_options(&self.current_model()?).1
    }

    fn effort_options(&self, choice: &ModelChoice) -> (Vec<String>, Option<String>) {
        let saved = if self.view_new {
            self.next_effort.as_deref()
        } else {
            self.current_meta().and_then(|meta| meta.effort.as_deref())
        };
        fitted_effort(saved, &self.connections[choice.connection_index], choice, &self.cfg)
    }

    /// The chip is painted on every streaming frame. Keep only the displayed model;
    /// the full picker catalogue is still released as soon as the popup closes.
    fn take_model_chip(&mut self) -> Option<(u64, ChipInfo)> {
        let key = egui::util::hash((
            self.draft_id(),
            self.session_revision,
            &self.next_model,
            &self.next_effort,
        ));
        if let Some(cached) = self.model_chip.take().filter(|(saved, _)| *saved == key) {
            return Some(cached);
        }
        let (reference, label, service, efforts, effort, context_window, available) =
            if let Some(choice) = self.current_model() {
                let (efforts, effort) = self.effort_options(&choice);
                let service = self.connections.get(choice.connection_index).map(|c| c.service);
                let label = if choice.model.label.trim().is_empty() {
                    choice.model.id
                } else {
                    choice.model.label
                };
                (
                    choice.reference,
                    label,
                    service,
                    efforts,
                    effort,
                    choice.model.context_window,
                    true,
                )
            } else {
                (
                    self.unavailable_model()?,
                    t(self.cfg.language, "Unavailable", "不可用").into(),
                    None,
                    Vec::new(),
                    None,
                    None,
                    false,
                )
            };
        let mark = model_picker::model_mark(&reference.model, &label)
            .or_else(|| service_mark(service.map_or(reference.provider.as_str(), |s| s.id)));
        let initial = if mark.is_none() {
            service
                .and_then(|s| s.name.chars().next())
                .or_else(|| reference.provider.chars().next())
                .map(|letter| letter.to_uppercase().collect())
                .unwrap_or_default()
        } else {
            String::new()
        };
        Some((
            key,
            ChipInfo {
                provider: reference.provider,
                model: reference.model,
                mark,
                context_window,
                label,
                initial,
                efforts,
                effort,
                available,
            },
        ))
    }

    fn picker_models(&self) -> Vec<model_picker::PickerModel> {
        let mut models = Vec::new();
        for connection in &self.connections {
            if !connection.connected || !connection.service.supported || connection.models.is_empty() {
                continue;
            }
            for model in &connection.models {
                models.push(model_picker::PickerModel {
                    provider: connection.id.clone(),
                    model_id: model.id.clone(),
                    label: model.label.clone(),
                    service_name: connection.label.clone(),
                    service_id: connection.service.id,
                    efforts: barehand_core::models::efforts_for_model(connection.style, &model.efforts),
                });
            }
        }
        models
    }

    fn toggle_picker_favorite(&mut self, provider: &str, model_id: &str) {
        let favorites = self.ui_state.favorite_models.entry(provider.to_owned()).or_default();
        if let Some(position) = favorites.iter().position(|id| id == model_id) {
            favorites.remove(position);
        } else {
            favorites.push(model_id.to_owned());
        }
        self.save_ui_state();
    }

    fn remember_picker_model(&mut self, provider: &str, model_id: &str) {
        let recent = self.ui_state.recent_models.entry(provider.to_owned()).or_default();
        if recent.first().is_some_and(|first| first == model_id) {
            return;
        }
        recent.retain(|id| id != model_id);
        recent.insert(0, model_id.to_owned());
        recent.truncate(8);
        self.save_ui_state();
    }

    fn apply_picker_choice(&mut self, choice: model_picker::PickerChoice, models: &[model_picker::PickerModel]) {
        match choice {
            model_picker::PickerChoice::Model(index) => {
                let Some(picked) = models.get(index) else {
                    return;
                };
                let effort = self
                    .pending_picker_model
                    .as_ref()
                    .and_then(|pending| pending.effort.clone())
                    .or_else(|| self.current_effort());
                let fitted = barehand_core::models::fit_effort_choice(effort.as_deref(), &picked.efforts);
                self.pending_picker_model = Some(PendingPickerModel {
                    provider: picked.provider.clone(),
                    model: picked.model_id.clone(),
                    effort: fitted,
                });
            }
            model_picker::PickerChoice::Effort(effort) => {
                if let Some(pending) = &mut self.pending_picker_model {
                    pending.effort = Some(effort);
                } else {
                    let Some(reference) = self
                        .current_model()
                        .map(|choice| choice.reference)
                        .or_else(|| self.unavailable_model())
                    else {
                        return;
                    };
                    self.pending_picker_model = Some(PendingPickerModel {
                        provider: reference.provider,
                        model: reference.model,
                        effort: Some(effort),
                    });
                }
            }
            model_picker::PickerChoice::ToggleFavorite(index) => {
                if let Some(model) = models.get(index) {
                    self.toggle_picker_favorite(&model.provider, &model.model_id);
                }
                // Reordering the list must not refocus and scroll the search field.
                return;
            }
        }
        self.model_search_focus = true;
    }

    /// Apply the picker's staged model/effort now that the person has dismissed its menu.
    fn commit_pending_picker_model(&mut self) {
        let Some(pending) = self.pending_picker_model.take() else {
            return;
        };
        // A pending first message has no indexed session whose selection can be updated.
        // Do not deliver it via a model different from the one now shown on the composer.
        if self.view_new && self.current_preparing() {
            self.cancel_direct_prep();
            self.notice_l(
                "Model selection changed. Send the draft again.",
                "模型选择已更改，请重新发送草稿。",
            );
        }
        if let Some(session_id) = self.view_session.clone() {
            let Some(current) = self.current_meta() else {
                return;
            };
            let previous_ref = current
                .model_ref()
                .or_else(|| self.current_model().map(|choice| choice.reference));
            let model_changed = previous_ref
                .as_ref()
                .is_none_or(|previous| previous.provider != pending.provider || previous.model != pending.model);
            let effort_changed = current.effort != pending.effort;
            if !model_changed && !effort_changed {
                self.remember_picker_model(&pending.provider, &pending.model);
                return;
            }
            let meta = match self.store.edit_meta(&session_id, |saved| {
                if !model_changed {
                    return saved.set_effort(&pending.effort);
                }
                saved.provider = Some(pending.provider.clone());
                saved.model = Some(pending.model.clone());
                saved.connection = None;
                saved.effort.clone_from(&pending.effort);
                true
            }) {
                Ok(meta) => meta,
                Err(error) => {
                    self.notice_with("The model could not be saved", "无法保存模型", error);
                    return;
                }
            };
            if self.workers.contains_key(&session_id) {
                // A prepared insertion still belongs to the old model. Keep its
                // outbox entry intact for an explicit retry on the new target.
                if model_changed {
                    self.cancel_steer_preps(&session_id);
                }
                self.deliver_running_model_change(&meta, previous_ref);
            }
            self.index_session(meta);
            self.remember_picker_model(&pending.provider, &pending.model);
        } else {
            self.next_model = Some(ModelRef {
                provider: pending.provider.clone(),
                model: pending.model.clone(),
            });
            self.next_effort = pending.effort;
            self.remember_picker_model(&pending.provider, &pending.model);
        }
    }

    fn current_running(&self) -> bool {
        self.view_session
            .as_deref()
            .is_some_and(|id| self.workers.contains_key(id))
    }

    /// Whether the composer's current draft has a direct send waiting on the media worker.
    fn current_preparing(&self) -> bool {
        self.direct_prep_for(self.draft_id())
    }

    fn replace_view_items(&mut self, items: Arc<Vec<ConvItem>>) {
        self.view_items = items;
        self.bump_view_items_revision();
    }

    fn bump_view_items_revision(&mut self) {
        self.view_items_revision = self.view_items_revision.wrapping_add(1);
    }

    fn reload_session(&mut self, id: &str) {
        if let Ok(meta) = self.store.load(id) {
            self.index_session(meta);
        }
    }

    fn poll_initial_index(&mut self) {
        let Some(index) = &self.initial_index else { return };
        match index.job.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.notice_l("The conversation index could not be loaded.", "无法加载对话索引。");
            }
            Ok(Err(error)) => self.notice_with("The conversation index could not be loaded", "无法加载对话索引", error),
            Ok(Ok(scanned)) => {
                index.merge(&mut self.sessions, scanned);
                self.prune_unread();
                self.invalidate_session_index();
            }
        }
        self.initial_index = None;
    }

    fn invalidate_session_index(&mut self) {
        self.menubar_rows.valid = false;
        self.invalidate_session_queries();
    }

    fn invalidate_session_queries(&mut self) {
        self.session_revision = self.session_revision.wrapping_add(1);
        self.activity_badges = None;
        self.archive_rows.invalidate();
        self.menubar_filter_last_query.clear();
        self.menubar_filter_search.invalidate();
        self.palette_search.invalidate();
    }

    // Acceptance is shared by direct and queued sends. A steer only counts once
    // injected, never while it can still be taken back or fail media preparation.
    fn record_input(&mut self, id: &str) {
        let Some(mut meta) = self.sessions.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        let now = now_unix();
        meta.asked = Some(now);
        meta.updated = now;
        let pending = self.profile_writes.edits.entry(id.to_owned()).or_default();
        pending.asked = Some(now);
        pending.updated = Some(now);
        self.index_session(meta);
    }

    fn index_session(&mut self, mut meta: SessionMeta) {
        for batch in [&self.profile_writes.unconfirmed, &self.profile_writes.edits] {
            if let Some(edit) = batch.get(&meta.id) {
                edit.apply(&mut meta);
            }
        }
        if meta.archived
            && let Some(index) = &mut self.initial_index
        {
            index.removed.insert(meta.id.clone());
        }
        self.menubar_rows.update_one(&meta);
        update_session_index(&mut self.sessions, meta);
        self.invalidate_session_queries();
    }

    fn notify(&mut self, text: impl Into<String>, seconds: f32, mark: Option<ToastMark>) {
        self.push_toast(text.into(), seconds, mark, None);
    }

    fn notify_open(&mut self, text: impl Into<String>, seconds: f32, mark: Option<ToastMark>, session: &str) {
        let mut text: String = text.into();
        text.push_str(t(self.cfg.language, " · Open", " · 打开"));
        self.push_toast(text, seconds, mark, Some(session.to_owned()));
    }

    fn push_toast(&mut self, text: String, seconds: f32, mark: Option<ToastMark>, session: Option<String>) {
        if text.trim().is_empty() {
            return;
        }
        let started = Instant::now();
        self.toasts.push(Toast {
            text,
            started,
            until: started + Duration::from_secs_f32(seconds.clamp(0.5, 30.0)),
            mark,
            session,
        });
    }

    fn report_restore(&mut self, receipt: super::changes_panel::RestoreReceipt) {
        let language = self.cfg.language;
        let (text, mark) = match receipt.result {
            Ok(None) => return,
            Ok(Some(counts)) if counts.conflicts > 0 => {
                let n = counts.conflicts;
                let text = match language {
                    Language::English if n == 1 => "Undo: review 1 file with conflicts".to_owned(),
                    Language::English => format!("Undo: review {n} files with conflicts"),
                    Language::Chinese => format!("撤销后有 {n} 个文件存在冲突，请检查"),
                };
                (text, ToastMark::Warning)
            }
            Ok(Some(counts)) => {
                let changed = counts.restored + counts.removed + counts.merged;
                let text = match language {
                    Language::English if changed == 0 => "No files changed".to_owned(),
                    Language::English if changed == 1 => "Undid changes to 1 file".to_owned(),
                    Language::English => format!("Undid changes to {changed} files"),
                    Language::Chinese if changed == 0 => "文件未更改".to_owned(),
                    Language::Chinese => format!("已撤销 {changed} 个文件的更改"),
                };
                (text, ToastMark::Success)
            }
            Err(error) => (error, ToastMark::Failure),
        };
        let session = receipt.session.file_name().and_then(|name| name.to_str());
        self.notify_session(session, text, 5.0, Some(mark));
    }

    fn notify_session(
        &mut self,
        session: Option<&str>,
        text: impl Into<String>,
        seconds: f32,
        mark: Option<ToastMark>,
    ) {
        if let Some(id) = session
            && self.view_session.as_deref() != session
        {
            self.notify_open(text, 5.0, mark, id);
        } else {
            self.notify(text, seconds, mark);
        }
    }

    fn report_trim(&mut self, session: &str, result: &Result<bool, String>) {
        let language = self.cfg.language;
        let (text, mark) = match result {
            Ok(true) => (t(language, "Context trimmed", "已精简上下文"), Some(ToastMark::Success)),
            Ok(false) => (t(language, "Nothing to trim.", "没有需要精简的内容。"), None),
            Err(error) => (error.as_str(), Some(ToastMark::Failure)),
        };
        self.notify_session(
            Some(session),
            text,
            if matches!(result, Ok(true)) { 2.0 } else { 4.0 },
            mark,
        );
    }

    fn notice(&mut self, text: &str) {
        self.notify(text, 4.0, None);
    }

    /// A notice whose wording follows the interface language.
    fn notice_l(&mut self, english: &'static str, chinese: &'static str) {
        self.notice(t(self.cfg.language, english, chinese));
    }

    /// A notice whose prefix follows the interface language, followed by a system detail.
    fn notice_with(&mut self, english: &'static str, chinese: &'static str, detail: impl std::fmt::Display) {
        self.notify(
            detail_text(self.cfg.language, english, chinese, &detail),
            4.0,
            Some(ToastMark::Failure),
        );
    }

    /// A toast whose wording follows the interface language.
    fn notify_l(&mut self, english: &'static str, chinese: &'static str, seconds: f32, mark: Option<ToastMark>) {
        self.notify(t(self.cfg.language, english, chinese), seconds, mark);
    }

    fn remember_sent(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        self.sent_history.retain(|entry| entry != &text);
        self.sent_history.push(text);
        if self.sent_history.len() > 100 {
            let overflow = self.sent_history.len() - 100;
            self.sent_history.drain(..overflow);
        }
    }

    fn new_conversation(&mut self) {
        self.new_conversation_with_project(None);
    }

    fn new_conversation_with_project(&mut self, folder: Option<String>) {
        self.keep_project_in_menubar();
        self.dismiss_model_picker();
        self.discard_pending_final();
        self.clear_reading_state();
        // A direct send from the draft being left is no longer the current draft.
        self.cancel_direct_prep();
        self.stash_draft();
        self.attachment_images.clear();
        self.view_new = true;
        self.view_session = None;
        self.pending_folder = folder;
        self.release_inactive_side_chats();
        self.history.session = None;
        self.history.invalidate();
        self.history.dirty = false;
        self.history.cursor = None;
        self.history.optimistic.clear();
        self.history.rows = 0;
        self.replace_view_items(Arc::default());
        self.restore_draft();
        self.mention.clear();
        self.slash.clear();
        self.welcome_picker = None;
        self.context_menu = None;
        self.context_focus_before = None;
        self.close_menubar_filter();
        self.focus_composer = true;
        self.nav_open = false;
        self.pick_files_requested = false;
        self.remember_view();
        self.persist_drafts();
        self.reload_user_commands();
    }

    /// Bring the conversation to its latest row. The log itself owns any eased travel (the
    /// reading jump and the back-to-latest departure); the scroll area always jumps.
    fn scroll_conversation_to_latest(&mut self) {
        self.conversation_scroll_override = None;
        self.reading_jump = None;
        self.finish_anchor = None;
        self.conversation_scroll_to_bottom = true;
    }

    /// One in-flight journal job per window; requests coalesce into at most one follow-up.
    fn start_history(&mut self) {
        if self.history.busy || !self.history.dirty {
            return;
        }
        let Some(id) = self.history.session.as_deref() else {
            return;
        };
        let Ok(files) = self.store.files(id) else {
            return;
        };
        let path = files.journal();
        let through = self
            .history
            .handoff
            .as_ref()
            .map(|h| h.through)
            .or_else(|| self.live.get(id).and_then(|turn| turn.journal_bytes));
        let Some((generation, mut cursor)) = self.history.begin() else {
            return;
        };
        let cancel = self.history.cancel.clone();
        let tx = self.worker_tx.clone();
        let spawn = thread::Builder::new().name("barehand-history".into()).spawn(move || {
            let result = cursor.refresh_cancellable(&path, &cancel, through);
            if result
                .as_ref()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
            {
                // Continuous writes must not turn completion/retry into a native/UI wake spin.
                cancel.wait_timeout(Duration::from_millis(100));
            }
            let _ = tx.send(WorkerMessage::History(Box::new(HistoryLoaded {
                generation,
                cursor,
                result,
            })));
        });
        if spawn.is_err() {
            self.history.busy = false;
            self.history.handoff = None;
            self.notice_l(
                "Could not start the conversation history loader.",
                "无法启动对话历史加载器。",
            );
        }
    }

    fn finish_history(&mut self, loaded: HistoryLoaded) {
        if let Some(result) = self.history.complete(loaded) {
            match result {
                Ok(delta) => {
                    self.history.dirty |= delta.more;
                    if delta.changed() {
                        // A cold load is the session opening: the first frame asked for the latest
                        // row before any existed, so ask again now that the history is here.
                        let cold = self.history.rows == 0;
                        // Remove the cache owner before make_mut: old row payloads never clone.
                        if let Some(id) = self.history.session.as_deref() {
                            self.conv_cache.remove(id);
                        }
                        let append = delta.append_only() && self.history.optimistic.is_empty();
                        let previous = append.then(|| Arc::downgrade(&self.view_items));
                        apply_history_delta(
                            &mut self.view_items,
                            &mut self.history.rows,
                            &mut self.history.optimistic,
                            delta,
                        );
                        if let Some(previous) = previous {
                            self.extend_history_indexes(&previous);
                        }
                        self.bump_view_items_revision();
                        if cold && self.view_session == self.history.session {
                            self.scroll_conversation_to_latest();
                        }
                    }
                    if let Some(handoff) = &self.history.handoff
                        && (self.history.bytes >= handoff.through || !self.history.dirty)
                    {
                        if self.history.bytes == handoff.through
                            && let Some(cursor) = &self.history.cursor
                        {
                            self.conversation_ui
                                .settle_call(&handoff.displayed, cursor, &self.view_items);
                        }
                        self.history.handoff = None;
                        self.history.dirty |= self
                            .history
                            .session
                            .as_ref()
                            .and_then(|id| self.live.get(id))
                            .and_then(|turn| turn.journal_bytes)
                            .is_some_and(|end| end > self.history.bytes);
                    }
                    self.acknowledge_optimistic_final();
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    self.history.dirty = true;
                }
                Err(error) => {
                    self.history.handoff = None;
                    self.notice_with("The conversation history could not be read", "无法读取对话历史", error);
                }
            }
        }
        self.start_history();
    }

    /// Drop the optimistic final assistant once its persisted row is in the loaded prefix.
    fn acknowledge_optimistic_final(&mut self) {
        let Some(pending) = self.pending_final.as_ref() else {
            return;
        };
        let now = persisted_final_replies(&self.view_items, self.history.rows, &pending.text);
        if now <= pending.persisted_finals_before {
            return;
        }
        remove_optimistic_final(
            &mut self.view_items,
            self.history.rows,
            &mut self.history.optimistic,
            &pending.text,
        );
        self.bump_view_items_revision();
        self.pending_final = None;
    }

    /// Leaving the conversation drops the provisional final row; the history loader will deliver
    /// the persisted one when this session is reopened.
    fn discard_pending_final(&mut self) {
        let Some(pending) = self.pending_final.take() else {
            return;
        };
        remove_optimistic_final(
            &mut self.view_items,
            self.history.rows,
            &mut self.history.optimistic,
            &pending.text,
        );
        self.bump_view_items_revision();
    }

    fn clear_reading_state(&mut self) {
        self.reply_link = Default::default();
        self.reading_jump = None;
        self.finish_anchor = None;
        self.conversation_scroll_override = None;
    }

    /// A wheel over the log, a click inside it, Escape, a find jump or a session change all mean
    /// the person took over the reading position. Stop re-aiming at the old destination.
    fn cancel_reading_anchors_for_input(&mut self, ctx: &Context, over: bool, session_id: &str) {
        let (wheel, direct, press, escape) = ctx.input(|input| {
            let wheel = over && input.has_vertical_wheel_motion();
            (
                wheel,
                wheel && input.scroll_source() != Some(egui::MouseWheelSource::Momentum),
                over && input.pointer.any_pressed(),
                input.key_pressed(egui::Key::Escape),
            )
        });
        let stale_session = self
            .reading_jump
            .as_ref()
            .is_some_and(|jump| jump.session != session_id)
            || self
                .finish_anchor
                .as_ref()
                .is_some_and(|anchor| anchor.session != session_id);
        let stale = stale_session || self.view_session.as_deref() != Some(session_id) || self.find.scroll_to.is_some();
        if wheel || press || escape || stale {
            self.reading_jump = None;
            self.finish_anchor = None;
            self.conversation_scroll_override = None;
        }
        if direct {
            self.find.scroll_to = None;
            self.find.jump_on_finish = false;
            self.conversation_scroll_to_bottom = false;
        }
    }

    /// Start a reading jump from wherever the log is now.
    fn start_reading_jump(&mut self, ctx: &Context, session_id: &str, kind: ReadingJumpKind) {
        self.reading_jump = Some(ReadingJump {
            session: session_id.to_owned(),
            kind,
            // One id per jump: a new one must start from the reader's offset, never from the
            // resting place of the last one.
            id: Id::unique(("reading-jump", session_id, ctx.cumulative_frame_nr())),
            seconds: if matches!(kind, ReadingJumpKind::Latest { .. }) {
                motion::JUMP_SECONDS_MAX
            } else {
                0.0
            },
            started: ctx.input(|input| input.time),
            aim: None,
            settled_frames: 0,
            frames_left: READING_JUMP_WAIT_FRAMES,
            exact_seen: false,
        });
    }

    /// Clamp the jump target before easing. Otherwise the scroll area's edge
    /// correction fights the animation, especially near the first and last rows.
    fn reading_jump_offset(&mut self, ctx: &Context, session_id: &str, viewport: Rect, max_offset: f32) -> Option<f32> {
        let hit = self.find.hit();
        if self.find.open
            && !self.find.scanning
            && let Some(target) = self.find.scroll_to.take()
            && let Some((item, ordinal)) = hit
            && item == target
        {
            self.start_reading_jump(ctx, session_id, ReadingJumpKind::Find { target, ordinal });
        }
        let mut jump = self.reading_jump.take()?;
        if jump.session != session_id {
            return None;
        }
        let elapsed = (ctx.input(|input| input.time) - jump.started).max(0.0) as f32;
        let band = match jump.kind {
            ReadingJumpKind::Latest { origin } => {
                // The end can move on every streamed token. Follow it without restarting the clock.
                if elapsed >= jump.seconds || origin >= max_offset || !motion::enabled(ctx) {
                    self.scroll_conversation_to_latest();
                    return None;
                }
                let t = motion::glide(elapsed / jump.seconds);
                self.reading_jump = Some(jump);
                ctx.request_repaint();
                return Some(egui::lerp(origin..=max_offset, t));
            }
            ReadingJumpKind::Timeline { index } => self
                .conversation_ui
                .item_content_top_or_page(index)
                .map(|top| (top, top + 1.0)),
            ReadingJumpKind::Find { target, ordinal } => {
                if hit != Some((target, ordinal)) {
                    return None;
                }
                // Aim at the row until the exact match is laid out, then follow it as folds settle.
                let origin = self.conversation_ui.content_origin();
                let exact = self
                    .conversation_ui
                    .find_target_rect
                    .map(|rect| (rect.top() - origin, rect.bottom() - origin));
                jump.exact_seen |= exact.is_some();
                exact.or_else(|| {
                    self.conversation_ui
                        .item_content_top_or_page(target)
                        .map(|top| (top, top + 1.0))
                })
            }
        };
        let Some((top, bottom)) = band else {
            // The target row is not laid out yet. Wait for it; an image or a fold arriving later
            // wakes the window, and the jump re-aims then.
            jump.frames_left = jump.frames_left.saturating_sub(1);
            if jump.frames_left == 0 {
                return None;
            }
            self.reading_jump = Some(jump);
            return None;
        };
        // The content's first row sits this far below the viewport's top edge at offset zero: the
        // log's own top padding, measured from the last layout rather than assumed.
        let top_pad = self.conversation_ui.content_origin() + self.conversation_scroll_offset - viewport.top();
        let aim = ((top + bottom) * 0.5 + top_pad - viewport.height() * 0.5).clamp(0.0, max_offset.max(0.0));
        if jump.seconds <= 0.0 {
            // The distance of the first aim fixes the clock; a refining aim must not restart it.
            jump.seconds = ((aim - self.conversation_scroll_offset).abs() / motion::JUMP_POINTS_PER_SECOND)
                .clamp(motion::JUMP_SECONDS_MIN, motion::JUMP_SECONDS_MAX);
        }
        let offset = motion::travel(ctx, jump.id, self.conversation_scroll_offset, aim, jump.seconds);
        let at_rest = (offset - aim).abs() < 0.5;
        let aim_held = jump.aim.is_some_and(|last| (last - aim).abs() < 0.5);
        jump.aim = Some(aim);
        jump.settled_frames = if at_rest && aim_held {
            jump.settled_frames.saturating_add(1)
        } else {
            0
        };
        let (min_seconds, waiting) = if matches!(jump.kind, ReadingJumpKind::Timeline { .. }) {
            (READING_JUMP_MIN_SECONDS, self.attachment_images.has_pending())
        } else {
            (0.0, !jump.exact_seen)
        };
        if elapsed > READING_JUMP_MAX_SECONDS
            || (jump.settled_frames >= READING_JUMP_SETTLE_FRAMES && elapsed >= min_seconds && !waiting)
        {
            return None;
        }
        if !waiting && jump.settled_frames < READING_JUMP_SETTLE_FRAMES {
            // Let the settle counter advance once the travel has arrived.
            ctx.request_repaint();
        }
        self.reading_jump = Some(jump);
        Some(offset)
    }

    /// Correct the scroll offset once the finished reply's new layout is measured. The stored old
    /// top is in content coordinates, so it remains comparable even if another scroll moved first.
    fn resolve_finish_anchor(&mut self, ctx: &Context, current_offset: f32) {
        let Some(anchor) = self.finish_anchor.as_ref() else {
            return;
        };
        let elapsed = anchor.started.elapsed().as_secs_f32();
        if elapsed > FINISH_ANCHOR_MAX_SECONDS || self.view_session.as_deref() != Some(anchor.session.as_str()) {
            self.finish_anchor = None;
            return;
        }
        let Some(index) = last_final_reply_index(&self.view_items, &anchor.final_text) else {
            return;
        };
        let Some(top) = self.conversation_ui.item_top(index) else {
            return;
        };
        let delta = top + current_offset - anchor.old_content_top;
        let persisted = index < self.history.rows;
        if delta.abs() > 0.5 {
            self.conversation_scroll_override = Some(current_offset + delta);
            ctx.request_repaint();
        }
        if persisted {
            self.finish_anchor = None;
        }
    }

    /// Cached switches are provisional: verify the entire source prefix in the background on
    /// every refresh, even for equal-length/timestamp edits. Never stat/read/parse on the UI thread.
    fn refresh_history(&mut self, id: &str) {
        if self.history.session.as_deref() != Some(id) {
            if let Some(previous) = self.history.session.take()
                && self.history.rows == self.view_items.len()
            {
                self.conv_cache
                    .insert(&previous, self.history.bytes, Arc::clone(&self.view_items));
            }
            self.history.session = Some(id.to_owned());
            self.history.invalidate();
            self.history.cursor = None;
            self.history.optimistic.clear();
            self.history.bytes = 0;
            let items = self
                .conv_cache
                .remove(id)
                .map(|entry| {
                    self.history.bytes = entry.bytes;
                    entry.items
                })
                .unwrap_or_default();
            self.history.rows = items.len();
            self.replace_view_items(items);
        }
        self.history.dirty = true;
        self.start_history();
    }

    fn rewind_view_history(&mut self, user_index: u32) {
        self.attachment_images.clear();
        self.history.invalidate();
        self.history.cursor = None;
        self.history.optimistic.clear();
        let cut = self
            .view_items
            .iter()
            .position(|item| {
                matches!(item,
            ConvItem::User { user_index: index, .. } if *index >= user_index)
            })
            .unwrap_or(self.view_items.len());
        Arc::make_mut(&mut self.view_items).truncate(cut);
        self.bump_view_items_revision();
        self.history.rows = cut;
        self.history.dirty = true;
    }

    // Arc::make_mut retires the weak snapshot identities. Only a proven append
    // may carry their indexed prefixes forward, including an unfinished search.
    fn extend_history_indexes(&mut self, previous: &Weak<Vec<ConvItem>>) {
        if self.timeline_cache.source.ptr_eq(previous) {
            self.timeline_cache.source = Arc::downgrade(&self.view_items);
        }
        if self.find.open && self.find_source.ptr_eq(previous) {
            self.find_source = Arc::downgrade(&self.view_items);
            self.find.scanning = true;
        }
    }

    fn append_view_item(&mut self, item: ConvItem) {
        if let Some(id) = self.view_session.as_deref() {
            self.conv_cache.remove(id);
        }
        self.history.optimistic.push(item.clone());
        let previous = Arc::downgrade(&self.view_items);
        Arc::make_mut(&mut self.view_items).push(item);
        self.extend_history_indexes(&previous);
        self.bump_view_items_revision();
    }

    fn open_session(&mut self, id: &str) {
        self.keep_project_in_menubar();
        let already_open = self.view_session.as_deref() == Some(id);
        if !already_open && !self.sessions.iter().any(|session| session.id == id) {
            self.reload_session(id);
            if !self.sessions.iter().any(|session| session.id == id) {
                self.notice_l("That conversation is no longer available.", "该对话已不存在。");
                return;
            }
        }
        self.dismiss_model_picker();
        self.context_menu = None;
        self.context_focus_before = None;
        self.close_menubar_filter();
        self.clear_session_unread(id);
        self.focus_composer = true;
        self.nav_open = false;
        if already_open {
            return;
        }
        self.discard_pending_final();
        self.clear_reading_state();
        self.cancel_direct_prep();
        self.stash_draft();
        self.attachment_images.clear();
        self.view_new = false;
        self.view_session = Some(id.to_owned());
        self.release_inactive_side_chats();
        self.refresh_history(id);
        // Reset per-view disclosure state even when the history came from cache.
        self.conversation_ui = ConversationUiState::default();
        self.conversation_ui.open_rise = true;
        self.mention.clear();
        self.slash.clear();
        self.welcome_picker = None;
        self.scroll_conversation_to_latest();
        self.restore_draft();
        self.pick_files_requested = false;
        self.pending_folder = None;
        self.remember_view();
        self.reload_user_commands();
        if !self.cfg.hooks.on_session_start.is_empty()
            && let Some(cwd) = self.current_meta().map(|session| PathBuf::from(&session.cwd))
        {
            self.start_session_hooks(id, &cwd);
        }
        self.persist_drafts();
    }

    /// Fire `on_session_start` for a conversation once per app run. The hooks run off the UI
    /// thread, because they are observational and may wait on an external command.
    fn start_session_hooks(&mut self, id: &str, cwd: &Path) {
        if self.cfg.hooks.on_session_start.is_empty() {
            return;
        }
        if !self.hooks_started.insert(id.to_owned()) {
            return;
        }
        let runner = barehand_agent::hooks::HookRunner::new(self.cfg.hooks.clone(), id, cwd);
        if let Err(error) = thread::Builder::new()
            .name("barehand-hooks".into())
            .spawn(move || runner.on_session_start())
        {
            self.notice_with("A session-start hook could not start", "会话启动钩子无法启动", error);
        }
    }

    fn transfer_reads(&self, id: &str) -> bool {
        self.transfer.as_ref().is_some_and(|transfer| transfer.source == id)
    }

    fn start_session_transfer(
        &mut self,
        ctx: &Context,
        source: String,
        work: impl FnOnce() -> Result<TransferResult, String> + Send + 'static,
    ) -> bool {
        match super::background::Worker::spawn(ctx, "barehand-session-files", move |_, tx| {
            let _ = tx.send(work());
        }) {
            Ok(job) => {
                self.transfer = Some(SessionTransfer { source, job });
                true
            }
            Err(error) => {
                self.notice_with("The file operation could not start", "无法开始文件操作", error);
                false
            }
        }
    }

    fn poll_session_transfer(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let Some(transfer) = &self.transfer else { return };
        let result = match transfer.job.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(t(
                self.cfg.language,
                "The file operation stopped unexpectedly.",
                "文件操作意外中止。",
            )
            .to_owned()),
        };
        let still_here = self.view_session.as_deref() == Some(transfer.source.as_str());
        self.transfer = None;
        match result {
            Ok(TransferResult::Trashed(id)) => self.finish_trash(&id),
            Ok(TransferResult::Branch(meta)) => {
                let id = meta.id.clone();
                self.index_session(*meta);
                self.storage.workspaces.invalidate();
                if still_here && !self.any_modal() {
                    self.open_session(&id);
                    self.notice_l("Branched in a new chat.", "已在新对话中创建分支。");
                } else {
                    self.notify_open(
                        t(self.cfg.language, "Open new branch", "打开新分支"),
                        5.0,
                        Some(ToastMark::Success),
                        &id,
                    );
                }
            }
            Ok(TransferResult::Export(path)) => {
                let text = match self.cfg.language {
                    Language::Chinese => format!("已导出到 {}", path.display()),
                    Language::English => format!("Exported to {}", path.display()),
                };
                self.notify(text, 4.0, Some(ToastMark::Success));
            }
            Err(error) => self.notice(&error),
        }
    }

    /// Fork the selected final reply into a new conversation sharing the same working folder.
    fn branch_in_new_chat(&mut self, ctx: &Context, request: BranchRequest) {
        let Some(source_id) = self.view_session.clone() else {
            return;
        };
        if self.transfer.is_some() || self.file_operation_busy() {
            self.notice_l(
                "Wait for the current file operation to finish.",
                "请等待当前文件操作完成。",
            );
            return;
        }
        if self.workers.contains_key(&source_id)
            || self.send_prep_for(&source_id)
            || self.waiting.contains_key(&source_id)
        {
            self.notice_l(
                "Wait until this turn finishes before branching.",
                "请等本轮结束后再分支。",
            );
            return;
        }
        let Some(meta) = self.current_meta().cloned() else {
            self.notice_l("The conversation is no longer available.", "该对话已不存在。");
            return;
        };
        let store = self.store.clone();
        let language = self.cfg.language;
        if self.start_session_transfer(ctx, source_id, move || {
            branch_session(&store, &meta, &request)
                .map(|meta| TransferResult::Branch(Box::new(meta)))
                .map_err(|error| detail_text(language, "The branch could not be created", "无法创建分支", &error))
        }) {
            self.notify_l("Copying conversation…", "正在复制对话…", 2.0, None);
        }
    }

    fn overlay_open(&self) -> bool {
        self.menu.is_some() || self.sheet_open()
    }

    fn sheet_open(&self) -> bool {
        self.command_palette.is_some()
            || self.activity_open
            || self.workspace_open
            || self.archived_open
            || self.rename_dialog.is_some()
            || self.delete_dialog.is_some()
            || self.branch_chip.new_branch_open
            || self.git_quick.is_some()
            || self.image_viewer.is_some()
            || self.rewinding.is_some()
            || self.rewind_dialog.is_some()
            || self.workbench.confirming()
    }

    /// True while every click in the top strip must stay client-side. Menus, sheets and the
    /// sliding overlay menubar dismiss on a click there; a native caption would move the window.
    fn caption_suspended(&self) -> bool {
        self.context_menu.is_some() || self.any_modal() || self.nav_open || self.menubar_overlay_progress > 0.001
    }

    /// Turn the recorded interactive rectangles into native caption hit-test regions. The title
    /// bar is the whole 64-px top strip, not a set of hand-picked gaps beside the main header.
    fn finish_titlebar(&mut self, ctx: &Context, rect: Rect) {
        if self.caption_suspended() {
            barehand_platform::window::set_caption_rects(Vec::new());
            return;
        }
        let strip = Rect::from_min_size(Pos2::new(rect.left(), 0.0), Vec2::new(rect.width(), HEADER_HEIGHT));
        titlebar_regions(strip, &self.titlebar_exclusions, &mut self.titlebar_regions);
        let scale = ctx.pixels_per_point();
        let rects = self.titlebar_regions.iter().map(|region| {
            (
                (region.left() * scale).round() as i32,
                (region.top() * scale).round() as i32,
                (region.right() * scale).round() as i32,
                (region.bottom() * scale).round() as i32,
            )
        });
        barehand_platform::window::set_caption_rects(rects);
    }

    fn any_modal(&self) -> bool {
        self.settings.is_some() || self.overlay_open()
    }

    /// File-drop hit testing and the composer's highlight share this gate.
    fn drop_blocked(&self) -> bool {
        self.any_modal() || self.context_menu.is_some() || self.model_picker_open || self.nav_open
    }

    /// Where the isolated WebView2 profile lives for temporary browsing and local files.
    pub(super) fn preview_data_dir(&self) -> PathBuf {
        self.paths.root().join("webview2")
    }

    // A popup captures input, but only a sheet or a covering layer hides the HWND.
    fn preview_interactive(&self) -> bool {
        !self.preview_occluded() && !self.preview_menu_open()
    }

    pub(super) fn preview_menu_open(&self) -> bool {
        self.context_menu.is_some() || self.menu.is_some() || self.workbench.selector_open()
    }

    pub(super) fn preview_occluded(&self) -> bool {
        self.settings.is_some() || self.sheet_open() || self.model_picker_open || self.nav_open || self.splash.is_some()
    }

    pub(super) fn preview_surface(&self) -> Option<super::PreviewSurface> {
        self.preview_surface.filter(|_| !self.preview_occluded())
    }

    pub(super) fn preview_context(&mut self) {
        self.workbench.preview_context(self.view_session.as_deref());
    }

    pub(super) fn preview_tabs(&self) -> &super::preview::PreviewState {
        self.workbench.preview_tabs()
    }

    pub(super) fn update_preview_state(
        &mut self,
        ctx: &Context,
        mut state: barehand_platform::webview::PreviewSnapshot,
    ) {
        let request = state.menu.take();
        self.workbench.update_preview_state(ctx, state, self.cfg.language);
        self.preview_notices();
        if let Some(request) = request
            && self.workbench.open
            && self.preview_interactive()
            && let Some(surface) = self.preview_surface
            && (request.id, request.generation) == (surface.id, surface.generation)
            && let Some(url) = self.preview_tabs().url_for(surface)
        {
            let scale = ctx.pixels_per_point();
            let offset = Vec2::new(request.point[0] as f32, request.point[1] as f32);
            let anchor = surface.rect.min + offset / scale;
            let menu = super::preview::page_menu(request, anchor, url, self.cfg.language, self.view_session.is_some());
            self.focus_composer = false;
            Self::release_text_focus(ctx);
            self.show_context_menu(ctx, menu);
        }
    }

    pub(super) fn preview_notices(&mut self) {
        while let Some(error) = self.workbench.take_preview_notice() {
            self.notify(error, 4.0, Some(ToastMark::Failure));
        }
    }

    pub(super) fn set_preview_host_error(&mut self, error: Option<String>) {
        if error != self.preview_host_error {
            if let Some(message) = &error {
                self.notice_with("Browser unavailable", "浏览器不可用", message);
            }
            self.preview_host_error = error;
        }
    }

    pub(super) fn open_in_workbench(&mut self, url: String) {
        if !self.workbench.open_preview_url(url) {
            self.notice_l("All eight browser tabs are in use.", "已打开 8 个浏览器标签页。");
        }
    }

    fn open_menubar_filter(&mut self) {
        self.close_menubar_filter();
        self.menubar_history.clear();
        self.menubar_filter_open = true;
        self.menubar_filter_focus = true;
        self.focus_composer = false;
        self.dismiss_model_picker();
        self.welcome_picker = None;
    }

    fn close_menubar_filter(&mut self) {
        self.menubar_filter_open = false;
        self.menubar_filter_focus = false;
        self.menubar_filter_scroll = 0.0;
        self.menubar_filter_scroll_max = 0.0;
        self.menubar_filter.clear();
        self.menubar_filter_rows.clear();
        self.menubar_filter_projects.clear();
        self.menubar_filter_last_query.clear();
        self.menubar_filter_search.invalidate();
    }

    /// A context menu belongs to the surface it was opened on; another surface taking over
    /// dismisses it, with the focus token it saved.
    fn dismiss_context_menu(&mut self) {
        self.context_menu = None;
        self.context_focus_before = None;
    }

    /// Dismissal commits the staged choice to the conversation that opened the picker.
    fn dismiss_model_picker(&mut self) {
        self.commit_pending_picker_model();
        self.model_picker_open = false;
        self.model_search_focus = false;
    }

    fn open_command_palette(&mut self) {
        self.dismiss_context_menu();
        self.overlay_suppress = true;
        self.dismiss_model_picker();
        self.command_palette = Some(overlays::PaletteState::new());
    }

    fn open_activity(&mut self) {
        self.dismiss_context_menu();
        self.overlay_suppress = true;
        self.dismiss_model_picker();
        self.activity_open = true;
    }

    fn open_workspace(&mut self) {
        self.overlay_suppress = true;
        self.dismiss_model_picker();
        self.workbench.invalidate_quick_git();
        self.workspace_open = true;
    }

    pub(super) fn workspace_git_quick(&mut self, ctx: &Context) -> crate::gui::git_panel::QuickAction {
        let cwd = self.current_folder().map(PathBuf::from);
        self.workbench.quick_git(ctx, cwd.as_deref())
    }

    fn open_archived(&mut self) {
        self.overlay_suppress = true;
        self.dismiss_model_picker();
        self.archive_rows.clear();
        self.archived_project = None;
        self.archived_open = true;
    }

    fn open_archived_project(&mut self, name: &str, path: &str) {
        self.overlay_suppress = true;
        self.dismiss_model_picker();
        self.archived_project = Some((name.to_owned(), path.to_owned()));
        self.archived_open = true;
    }

    fn open_session_menu(&mut self, id: &str, anchor: Pos2) {
        self.context_menu = None;
        self.overlay_suppress = true;
        let busy = self.workers.contains_key(id);
        let unread = self.unread.contains(id);
        let Some(meta) = self.sessions.iter().find(|session| session.id == id).cloned() else {
            return;
        };
        self.dismiss_model_picker();
        self.menu = Some(overlays::MenuState::session(&meta, busy, unread, anchor));
    }

    fn open_project_menu(&mut self, project: &Project, anchor: Pos2) {
        self.archive_rows.clear();
        self.context_menu = None;
        self.overlay_suppress = true;
        self.dismiss_model_picker();
        self.menu = Some(overlays::MenuState::project(project, anchor));
    }

    fn release_text_focus(ctx: &Context) {
        ctx.memory_mut(|memory| {
            if let Some(focused) = memory.focused() {
                memory.surrender_focus(focused);
            }
        });
    }

    pub(super) fn show_context_menu(&mut self, ctx: &Context, menu: ContextMenu) {
        if self.context_menu.as_ref().is_some_and(|current| current.selection) {
            return;
        }
        if self
            .context_menu
            .as_ref()
            .is_some_and(|current| current.panel.contains(menu.anchor))
        {
            return;
        }
        if self.context_menu.is_none() {
            self.context_focus_before = ctx.memory(|memory| memory.focused());
        }
        // A collapsed TextEdit selection still owns a visible caret.
        if !menu.selection && !menu.editor.is_some_and(|id| ctx.memory(|m| m.has_focus(id))) {
            Self::release_text_focus(ctx);
        }
        self.menu = None;
        self.dismiss_model_picker();
        self.overlay_suppress = true;
        barehand_platform::window::set_caption_rects(Vec::new());
        self.context_menu = Some(menu);
    }

    /// Native caption clicks bypass the menu backdrop; also dismiss on deactivation.
    pub fn dismiss_transient_menus(&mut self, ctx: &Context) {
        let had_menu = self.context_menu.take().is_some();
        self.menu = None;
        if had_menu {
            self.restore_context_focus(ctx);
        }
    }

    /// OLE takes over the drag, so egui will not receive a matching release.
    pub fn begin_text_drag(&mut self, ctx: &Context) {
        self.label_drag = LabelDrag::Native;
        ctx.plugin::<egui::text_selection::LabelSelectionState>()
            .lock()
            .hold_selection(true);
    }

    pub(super) fn drag_preview(ctx: &Context, text: &str) -> String {
        let flat = barehand_platform::drag_out::preview_text(text);
        ellipsize_font(ctx, &flat, FontId::new(12.5, fonts::regular()), 220.0)
    }

    pub fn finish_text_drag(&mut self, ctx: &Context) {
        self.label_drag = LabelDrag::Idle;
        ctx.plugin::<egui::text_selection::LabelSelectionState>()
            .lock()
            .clear_selection();
    }

    pub(super) fn drag_style(&self) -> barehand_platform::drag_out::DragStyle {
        let rgb = |color: Color32| ((u32::from(color.r())) << 16) | (u32::from(color.g()) << 8) | u32::from(color.b());
        barehand_platform::drag_out::DragStyle {
            raised: rgb(self.palette.raised),
            ink: rgb(self.palette.ink),
            hair: rgb(self.palette.hair),
            violet: rgb(self.palette.violet),
        }
    }

    fn restore_context_focus(&mut self, ctx: &Context) {
        let Some(focused) = self.context_focus_before.take() else {
            return;
        };
        if self.any_modal() || self.context_menu.is_some() {
            return;
        }
        ctx.memory_mut(|memory| {
            if memory.focused().is_none() {
                memory.request_focus(focused);
            }
        });
    }

    fn open_header_context(&mut self, ctx: &Context, anchor: Pos2, rename: bool) {
        if self.any_modal() {
            return;
        }
        let language = self.cfg.language;
        // A title bar menu is about the window, not the conversation shown in it.
        let mut menu = ContextMenu::new(anchor);
        if rename && self.view_session.is_some() {
            menu.item(
                t(language, "Rename this conversation", "重命名此对话"),
                Some("pencil"),
                Some("F2".to_owned()),
                ContextAction::RenameCurrent,
            );
            menu.separator();
        }
        menu.item(
            t(language, "Minimize", "最小化"),
            Some("minimize"),
            None,
            ContextAction::MinimizeWindow,
        );
        menu.item(
            if self.window_maximized {
                t(language, "Restore", "还原")
            } else {
                t(language, "Maximize", "最大化")
            },
            Some(if self.window_maximized { "restore" } else { "maximize" }),
            None,
            ContextAction::ToggleMaximizeWindow,
        );
        menu.danger(
            t(language, "Close", "关闭"),
            Some("close"),
            None,
            ContextAction::CloseWindow,
        );
        self.show_context_menu(ctx, menu);
    }

    // Resolve once per click, never on hover or during text layout. All menu items
    // (including Copy path and the Files tree) then agree on the same location.
    fn request_link_menu(&mut self, ctx: &Context, request: LinkMenuRequest) {
        self.reply_link = Default::default();
        let LinkTarget::Local { path, explicit } = &request.target else {
            return self.open_link_menu(ctx, request, None);
        };
        let roots = self.local_link_roots();
        let fallback = self
            .current_folder()
            .filter(|_| !explicit)
            .and_then(|cwd| path.strip_prefix(cwd).ok())
            .and_then(|relative| {
                let session = self.paths.session_dir(self.view_session.as_deref()?).ok()?;
                Some((relative.to_owned(), session))
            });
        if fallback.is_none() && super::file_links::link_outside_roots(path, &roots) {
            return self.open_link_menu(ctx, request, None);
        }
        let Some(queue) = self.workbench.queue_mut() else {
            return self.open_link_menu(ctx, request, None);
        };
        self.reply_link.request(queue, move |cancel| {
            let mut request = request;
            let url = if let LinkTarget::Local { path, .. } = &mut request.target {
                let fallback = fallback
                    .as_ref()
                    .map(|(relative, session)| (relative.as_path(), session.as_path()));
                super::file_links::resolve_reply_file(path, &roots, fallback)
                    .ok()
                    .filter(|_| !cancel.load(Ordering::Relaxed))
                    .as_deref()
                    .and_then(barehand_platform::webview::preview_file_url)
            } else {
                None
            };
            (request, url)
        });
    }

    fn open_link_menu(&mut self, ctx: &Context, request: LinkMenuRequest, preview: Option<String>) {
        let language = self.cfg.language;
        let mut menu = ContextMenu::new(request.anchor);
        menu.heading = Some(t(language, "Link", "链接").to_owned());
        match request.target {
            LinkTarget::Web(url) => {
                menu.item(
                    t(language, "Copy link", "复制链接"),
                    Some("copy"),
                    None,
                    ContextAction::Copy(url.clone()),
                );
                menu.open_in_workbench(language, url.clone());
                menu.open_in_browser(language, url);
            }
            LinkTarget::Local { ref path, ref explicit } => {
                let outside = super::file_links::link_outside_roots(path, &self.local_link_roots());
                if outside {
                    if let Some(name) = path.file_name() {
                        menu.heading = Some(name.to_string_lossy().into_owned());
                    }
                } else {
                    menu.item(
                        t(language, "Show in Files", "在文件中显示"),
                        Some("file"),
                        None,
                        ContextAction::ShowInFiles(path.clone()),
                    );
                    if let Some(url) = preview {
                        menu.open_in_workbench(language, url);
                    }
                    menu.item(
                        t(language, "Open in default app", "在默认应用中打开"),
                        Some("external"),
                        None,
                        ContextAction::OpenLinkExternal(request.target.clone()),
                    );
                }
                if !outside || *explicit {
                    menu.item(
                        t(language, "Show in Explorer", "在资源管理器中显示"),
                        Some("folder"),
                        None,
                        ContextAction::RevealFileLocation {
                            path: path.clone(),
                            explicit: *explicit,
                        },
                    );
                }
                if !outside {
                    menu.separator();
                }
                menu.item(
                    t(language, "Copy path", "复制路径"),
                    Some("copy"),
                    None,
                    ContextAction::Copy(path.display().to_string()),
                );
            }
        }
        self.show_context_menu(ctx, menu);
    }

    fn open_composer_context(&mut self, ctx: &Context, anchor: Pos2) {
        if self.any_modal() {
            return;
        }
        let language = self.cfg.language;
        let id = self.composer_input(ctx);
        let mut menu = editor_menu(ctx, anchor, language, id, &self.composer, false);
        menu.separator();
        menu.item(
            t(language, "Attach images or files", "添加图片或文件"),
            Some("plus"),
            None,
            ContextAction::AttachFiles,
        );
        menu.item(
            t(language, "Choose a model", "选择模型"),
            Some("star"),
            None,
            ContextAction::PickModel,
        );
        self.show_context_menu(ctx, menu);
    }

    fn handle_context_action(&mut self, ctx: &Context, action: ContextAction) {
        match action {
            ContextAction::CopySelectedOr(fallback) => {
                let selected = ctx
                    .plugin::<egui::text_selection::LabelSelectionState>()
                    .lock()
                    .selected_text();
                let text = selected.unwrap_or(fallback);
                if !text.is_empty() {
                    ctx.copy_text(text);
                    self.notice_l("Copied", "已复制");
                }
            }
            ContextAction::Copy(text) => {
                ctx.copy_text(text);
                self.notice_l("Copied", "已复制");
            }
            ContextAction::RenameCurrent => {
                if let Some(id) = self.view_session.clone() {
                    self.open_rename_dialog(&id);
                }
            }
            ContextAction::Address(id, action) => {
                self.context_focus_before = None;
                self.focus_composer = false;
                if let Err(message) = self.workbench.edit_address(ctx, id, action, self.cfg.language) {
                    self.notify(message, 4.0, Some(ToastMark::Failure));
                }
                self.preview_notices();
            }
            ContextAction::Page(command) => command.select(),
            ContextAction::ComposerCut => self.composer_cut(ctx),
            ContextAction::ComposerCopy => self.composer_copy(ctx),
            ContextAction::ComposerPaste => self.composer_paste(ctx, false, None),
            ContextAction::ComposerSelectAll => self.composer_select_all(ctx),
            ContextAction::ComposerUndo => self.composer_history_step(ctx, false),
            ContextAction::ComposerRedo => self.composer_history_step(ctx, true),
            ContextAction::ToggleWork(key) => self.conversation_ui.toggle_work(key),
            ContextAction::AttachFiles => {
                self.pick_files_requested = true;
            }
            ContextAction::PickModel => self.open_model_chooser(ctx, true),
            ContextAction::MinimizeWindow => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            ContextAction::ToggleMaximizeWindow => {
                self.window_maximized = !self.window_maximized;
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.window_maximized));
            }
            ContextAction::CloseWindow => {
                // The host turns this into the same native WM_CLOSE that every Windows close
                // surface sends, so the single CloseRequested gate handles the session check.
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            ContextAction::CiteInComposer(text) => {
                let mut quote = String::with_capacity(text.len() + 8);
                if !self.composer.is_empty() && !self.composer.ends_with('\n') {
                    quote.push('\n');
                }
                for line in text.lines() {
                    quote.push_str("> ");
                    quote.push_str(line);
                    quote.push('\n');
                }
                quote.push('\n');
                self.context_focus_before = None;
                let input_id = self.composer_input(ctx);
                editor_insert(ctx, input_id, &mut self.composer, &quote, Insertion::Append);
                self.focus_composer = true;
                if !ctx.input(|i| i.focused) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                self.persist_drafts();
                self.finish_text_drag(ctx);
                ctx.request_repaint();
            }
            ContextAction::ClearTextSelection => {
                ctx.plugin::<egui::text_selection::LabelSelectionState>()
                    .lock()
                    .clear_selection();
                ctx.request_repaint();
            }
            ContextAction::ShowInFiles(path) => {
                self.workbench.show_file(path);
                ctx.request_repaint();
            }
            ContextAction::OpenInWorkbench(url) => self.open_in_workbench(url),
            ContextAction::OpenLinkExternal(LinkTarget::Local { path, .. }) => {
                self.start_link_action(ctx, path, false, barehand_platform::system::open_path);
            }
            ContextAction::OpenLinkExternal(LinkTarget::Web(url)) => self.open_browser(ctx, url),
            ContextAction::RevealFileLocation { path, explicit } => {
                self.start_link_action(ctx, path, explicit, |path| {
                    if path.is_dir() {
                        barehand_platform::system::open_folder(path)
                    } else {
                        barehand_platform::system::reveal_path(path)
                    }
                });
            }
            ContextAction::Branch(request) => self.branch_in_new_chat(ctx, request),
            ContextAction::Retry(failed_at) => self.retry_turn(failed_at),
            ContextAction::RewindTo { user_index } => {
                if let Some(request) = self
                    .view_items
                    .iter()
                    .find(|item| matches!(item, ConvItem::User { user_index: index, .. } if *index == user_index))
                    .and_then(RewindRequest::from_user)
                {
                    self.open_rewind(request, ctx);
                }
            }
        }
    }

    // Native paste can arrive after navigation but before the incoming editor's first frame.
    fn composer_input(&mut self, ctx: &Context) -> Id {
        let id = Id::unique("composer-input");
        if self.composer_state_owner.as_deref() != Some(self.draft_id()) {
            self.adopt_draft_edit_state(ctx, id, self.draft_key());
        }
        id
    }

    fn composer_selection(&mut self, ctx: &Context) -> Option<&str> {
        let id = self.composer_input(ctx);
        editor_selection(ctx, id, &self.composer)
    }

    /// Give the composer editor the draft `owner`'s state, parking the outgoing draft's selection
    /// and undo history.
    fn adopt_draft_edit_state(&mut self, ctx: &Context, input_id: Id, owner: String) {
        if self.composer_state_owner.as_deref() == Some(&owner) {
            return;
        }
        let incoming = self.draft_edit_states.remove(&owner).unwrap_or_default();
        if let Some(outgoing) = self.composer_state_owner.replace(owner)
            && let Some(state) = egui::text_edit::TextEditState::load(ctx, input_id)
        {
            self.draft_edit_states.insert(outgoing, state);
        }
        // A fresh draft needs a new undoer: clearing a shared Arc would also erase
        // the outgoing draft's parked history.
        incoming.store(ctx, input_id);
    }

    fn forget_draft_edit_state(&mut self, id: &str) {
        self.draft_edit_states.remove(id);
        if self.composer_state_owner.as_deref() == Some(id) {
            self.composer_state_owner = None;
        }
    }

    fn adopt_new_draft_owner(&mut self, from: &str, session: &str) {
        // A first send gives this editor a permanent owner. Its undo stack (including edits
        // during preparation) must not come back in the next blank conversation.
        if let Some(owner) = self
            .composer_state_owner
            .as_mut()
            .filter(|owner| owner.as_str() == from)
        {
            session.clone_into(owner);
        } else if let Some(state) = self.draft_edit_states.remove(from) {
            self.draft_edit_states.insert(session.to_owned(), state);
        }
    }

    /// Take one step through the composer's own history, the same one Ctrl+Z and Ctrl+Y take.
    fn composer_history_step(&mut self, ctx: &Context, redo: bool) {
        let id = self.composer_input(ctx);
        if !editor_history_step(ctx, id, &mut self.composer, redo) {
            return;
        }
        ctx.memory_mut(|memory| memory.request_focus(id));
        self.focus_composer = true;
        self.persist_drafts();
        ctx.request_repaint();
    }

    fn composer_copy(&mut self, ctx: &Context) {
        if let Some(selected) = self.composer_selection(ctx) {
            ctx.copy_text(selected.to_owned());
        }
    }

    fn composer_cut(&mut self, ctx: &Context) {
        if let Some(selected) = self.composer_selection(ctx) {
            ctx.copy_text(selected.to_owned());
            self.composer_insert_text(ctx, "");
        }
    }

    pub(super) fn terminal_wants_keys(&self) -> bool {
        self.workbench.terminal_focused() && !self.any_modal() && self.splash.is_none() && !self.model_picker_open
    }

    pub(super) fn composer_wants_clipboard_paste(&self, ctx: &Context) -> bool {
        !self.drop_blocked()
            && self.splash.is_none()
            && !self.workbench.terminal_focused()
            && (self.focus_composer || ctx.memory(|memory| memory.has_focus(Id::unique("composer-input"))))
    }

    pub(super) fn composer_paste(&mut self, ctx: &Context, prefer_text: bool, events: Option<&mut Vec<egui::Event>>) {
        use barehand_platform::clipboard::{Paste, read_paste};
        match read_paste(prefer_text, self.imports.remaining_items(self.draft_id())) {
            Ok(Paste::Text(text)) if !text.is_empty() => self.paste_text(ctx, text, events),
            Ok(Paste::Files(paths)) => self.attach_paths(ctx, paths),
            Ok(Paste::Image(image)) => self.queue_attachment(ctx, attachments::Import::Image(image)),
            Ok(Paste::Wave(bytes)) => self.queue_attachment(
                ctx,
                attachments::Import::Wave {
                    dir: self.paths.root().join("clipboard"),
                    bytes,
                },
            ),
            Ok(Paste::Text(_)) => self.notice_l("The clipboard has nothing to paste.", "剪贴板中没有可粘贴的内容。"),
            Err(error) => self.notice(&error),
        }
        ctx.request_repaint();
    }

    fn paste_text(&mut self, ctx: &Context, text: String, events: Option<&mut Vec<egui::Event>>) {
        let text = if text.contains("\r\n") {
            text.replace("\r\n", "\n")
        } else {
            text
        };
        if let Some(events) = events {
            // Keep keyboard paste behind pending selection and caret changes. The menu
            // runs after the editor and must instead edit its preserved selection directly.
            events.push(egui::Event::Paste(text));
        } else {
            self.composer_insert_text(ctx, &text);
        }
    }

    fn composer_insert_text(&mut self, ctx: &Context, text: &str) {
        let input_id = self.composer_input(ctx);
        editor_insert(ctx, input_id, &mut self.composer, text, Insertion::Selection);
        self.history_nav = None;
        self.focus_composer = true;
    }

    fn composer_select_all(&mut self, ctx: &Context) {
        let id = self.composer_input(ctx);
        egui::text_edit::TextEditState::select_all(ctx, id, &self.composer);
        self.focus_composer = true;
    }

    fn open_rename_dialog(&mut self, id: &str) {
        self.overlay_suppress = true;
        self.dismiss_model_picker();
        let Some(meta) = self.sessions.iter().find(|session| session.id == id) else {
            return;
        };
        self.rename_dialog = Some(overlays::RenameState::new(id, &meta.title));
    }

    fn open_delete_dialog(&mut self, id: &str) {
        self.overlay_suppress = true;
        self.dismiss_model_picker();
        let Some(meta) = self.sessions.iter().find(|session| session.id == id) else {
            return;
        };
        self.delete_dialog = Some(overlays::DeleteState::new(id, &meta.title));
    }

    fn open_rewind(&mut self, request: RewindRequest, ctx: &Context) {
        let Some(session_id) = self.view_session.clone() else {
            return;
        };
        if self.workers.contains_key(&session_id) || self.send_prep_for(&session_id) || self.transfer_reads(&session_id)
        {
            self.notice_l(
                "Wait for the conversation to finish working before rewinding.",
                "请等对话处理完成后再回退。",
            );
            return;
        }
        self.overlay_suppress = true;
        self.dismiss_model_picker();
        self.rewind_dialog = Some(rewind_dialog::RewindState::new(session_id, request));
        ctx.request_repaint();
    }

    fn conversation_busy(&self, id: &str) -> bool {
        self.file_operation_busy()
            || self.view_session.as_deref() != Some(id)
            || self.workers.contains_key(id)
            || self.send_prep_for(id)
            || self.waiting.contains_key(id)
            || self.transfer_reads(id)
            || self.attachments_pending(id)
    }

    fn start_rewind(
        &mut self,
        ctx: &Context,
        session_id: String,
        message: RewindRequest,
        plan: Option<crate::rewind::FilePlan>,
    ) {
        if self.conversation_busy(&session_id) {
            self.notice_l(
                "Wait for the conversation to finish working before rewinding.",
                "请等对话处理完成后再回退。",
            );
            return;
        }
        let Some(meta) = self.current_meta() else {
            self.notice_l("That conversation is no longer available.", "该对话已不存在。");
            return;
        };
        let work_dir = PathBuf::from(&meta.cwd);
        let files = match self.store.files(&session_id) {
            Ok(files) => files,
            Err(error) => {
                self.notice_with("The conversation files are unavailable", "对话文件不可用", error);
                return;
            }
        };
        let first_id = self.next_attachment_id;
        self.next_attachment_id = first_id.wrapping_add((message.images.len() + message.audio.len()) as u64);
        let textures = ctx.clone();
        let job = super::background::Worker::spawn(ctx, "barehand-rewind", move |_, tx| {
            let result = (|| {
                let mut attachments = Vec::with_capacity(message.images.len() + message.audio.len());
                for name in message.images {
                    let id = first_id.wrapping_add(attachments.len() as u64);
                    attachments.push(returned_image(&textures, id, &files.images(), name.clone(), name)?);
                }
                for name in message.audio {
                    let path = files.audio().join(&name);
                    if !barehand_core::paths::is_safe_component(&name)
                        || !path.symlink_metadata().is_ok_and(|meta| meta.is_file())
                    {
                        return Err(format!("Audio file unavailable: {name}"));
                    }
                    attachments.push(attachments::PendingAttachment {
                        id: first_id.wrapping_add(attachments.len() as u64),
                        kind: attachments::PendingKind::Audio(attachments::read_audio_attachment(&path)?),
                    });
                }
                let warning = crate::rewind::apply(
                    &files,
                    &work_dir,
                    message.user_index,
                    &message.text,
                    message.ts,
                    plan.as_ref(),
                )?;
                Ok(Rewound {
                    session: session_id,
                    index: message.user_index,
                    draft: ComposerDraft {
                        text: message.text,
                        attachments,
                    },
                    restored_files: plan.is_some(),
                    warning,
                })
            })();
            let _ = tx.send(result);
        });
        match job {
            Ok(job) => self.rewinding = Some(job),
            Err(error) => self.notice_with("Rewind could not start", "无法开始回退", error),
        }
        ctx.request_repaint();
    }

    fn poll_rewind(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let Some(job) = &self.rewinding else { return };
        let result = match job.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("The rewind worker stopped.".into()),
            Ok(result) => result,
        };
        self.rewinding = None;
        let done = match result {
            Ok(result) => result,
            Err(error) => {
                self.notice_with("The conversation could not be rewound", "无法回退对话", error);
                return;
            }
        };
        if self.view_session.as_deref() != Some(&done.session) {
            self.conv_cache.remove(&done.session);
            self.notify_open(
                t(self.cfg.language, "Rewound conversation", "对话已回退"),
                5.0,
                None,
                &done.session,
            );
            self.restore_submitted_draft(&done.session, done.draft);
            return;
        }
        self.rewind_view_history(done.index);
        if let Some(error) = done.warning {
            self.notice_with(
                "Rewound, but could not update recovery data",
                "已回退，但无法更新恢复数据",
                error,
            );
        }
        self.focus_composer = true;
        self.refresh_history(&done.session);
        self.conversation_ui = ConversationUiState::default();
        self.scroll_conversation_to_latest();
        if done.restored_files {
            self.workbench.refresh_files();
            self.workbench.refresh_git();
        }
        self.invalidate_session_index();
        self.restore_submitted_draft(&done.session, done.draft);
        self.notice_l(
            "Rewound. The message is back in the composer for editing.",
            "已回退。消息已放回输入框，可继续编辑。",
        );
    }

    fn new_conversation_in_project(&mut self, folder: &str) {
        let Some(project) = projects::by_path(&self.cfg.projects, folder) else {
            self.notice_l("That project is no longer in the menu.", "该项目已不在菜单中。");
            return;
        };
        // The send worker checks the actual directory again before publication.
        if !self.project_available(&project.path) {
            self.project_availability.invalidate();
            self.notice_l("That project folder is missing.", "该项目的文件夹不存在。");
            return;
        }
        self.new_conversation_with_project(Some(project.path.clone()));
    }

    fn add_project(&mut self) {
        self.pick_project_folder_requested = true;
        self.start_picked_project = false;
    }

    fn remove_project(&mut self, ctx: &Context, path: &str) {
        let removed: Vec<String> = self
            .cfg
            .projects
            .iter()
            .filter(|project| project.path.eq_ignore_ascii_case(path))
            .map(|project| project.name.clone())
            .collect();
        let before = self.cfg.projects.len();
        self.cfg
            .projects
            .retain(|project| !project.path.eq_ignore_ascii_case(path));
        if self.cfg.projects.len() == before {
            return;
        }
        if let Some(index) = &mut self.initial_index {
            index.detached.extend(removed.iter().cloned());
        }
        for session in &mut self.sessions {
            if session.project.as_ref().is_some_and(|name| removed.contains(name)) {
                session.project = None;
            }
        }
        let store = self.store.clone();
        match super::background::Worker::spawn(ctx, "barehand-detach-project", move |_, sender| {
            let mut changed = false;
            let mut save_error = None;
            // Include archived and not-yet-indexed sessions, but never write a
            // pre-scan snapshot over a newer title, pin, model or archive state.
            if let Err(error) = store.visit_metadata(None, |meta| {
                if !meta.project.as_ref().is_some_and(|name| removed.contains(name)) {
                    return;
                }
                match store.update_meta(&meta.id, |latest| {
                    if latest.project != meta.project {
                        return false;
                    }
                    latest.project = None;
                    true
                }) {
                    Ok(updated) => changed |= updated,
                    Err(error) => save_error = Some(error.to_string()),
                }
            }) {
                save_error = Some(error.to_string());
            }
            let _ = sender.send((changed, save_error));
        }) {
            Ok(job) => self.project_detach.push(job),
            Err(error) => self.notice_with("The conversation could not be saved", "无法保存对话", error),
        }
        self.invalidate_session_index();
        if self
            .pending_folder
            .as_ref()
            .is_some_and(|folder| folder.eq_ignore_ascii_case(path))
        {
            self.new_conversation();
        }
        self.save_config();
        self.notice_l("Project removed from the menu.", "项目已从菜单移除。");
    }

    fn poll_project_detach(&mut self) {
        let mut i = 0;
        while i < self.project_detach.len() {
            let (changed, error) = match self.project_detach[i].try_recv() {
                Ok(outcome) => outcome,
                Err(mpsc::TryRecvError::Empty) => {
                    i += 1;
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => (true, Some("The project worker stopped.".into())),
            };
            self.project_detach.swap_remove(i);
            if let Some(error) = error {
                self.notice_with("The conversation could not be saved", "无法保存对话", error);
            }
            if changed {
                self.invalidate_session_index();
            }
        }
    }

    fn local_link_roots(&self) -> Vec<PathBuf> {
        let session = self
            .view_session
            .as_deref()
            .and_then(|id| self.paths.session_dir(id).ok());
        super::file_links::roots(
            self.current_folder().map(Path::new),
            session.as_deref(),
            self.paths.root(),
        )
    }

    fn start_link_action(
        &mut self,
        ctx: &Context,
        path: PathBuf,
        allow_external: bool,
        action: fn(&Path) -> Result<(), String>,
    ) {
        let roots = self.local_link_roots();
        let language = self.cfg.language;
        self.start_shell_action(ctx, move |cancel| {
            let path = super::file_links::resolve(&path, &roots, allow_external).map_err(|reason| {
                let (en, zh) = reason.message();
                t(language, en, zh).to_owned()
            })?;
            if !cancel.is_cancelled() {
                action(&path).map_err(|error| match language {
                    Language::Chinese => format!("无法打开 {}：{error}", path.display()),
                    Language::English => format!("Could not open {}: {error}", path.display()),
                })?;
            }
            Ok(None)
        });
    }

    fn open_browser(&mut self, ctx: &Context, url: String) {
        self.start_shell_action(ctx, move |_| barehand_platform::system::open_url(&url).map(|()| None));
    }

    fn open_in_editor(&mut self, ctx: &Context, path: PathBuf) {
        let program = self.cfg.editor.clone();
        let language = self.cfg.language;
        self.start_shell_action(ctx, move |_| {
            barehand_platform::system::open_with(&program, &path)?;
            let name = overlays::editor_label(&program);
            Ok(Some(match language {
                Language::Chinese => format!("正在用 {name} 打开 {}", path.display()),
                Language::English => format!("Opening {} in {name}", path.display()),
            }))
        });
    }

    fn open_external(&mut self, ctx: &Context, path: PathBuf, action: fn(&Path) -> Result<(), String>) {
        self.start_shell_action(ctx, move |_| action(&path).map(|()| None));
    }

    /// File associations, browser dispatch and Explorer lookups may block. Bound the work
    /// before spawning: dropping a receiver can't interrupt a Shell call already in progress.
    fn start_shell_action(
        &mut self,
        ctx: &Context,
        action: impl FnOnce(&CancelToken) -> Result<Option<String>, String> + Send + 'static,
    ) {
        if self.shell_actions.len() >= 8 {
            return self.notice_l(
                "Wait for Windows to finish opening items.",
                "请等待 Windows 完成打开操作。",
            );
        }
        match super::background::Worker::read(ctx, "barehand-shell-action", move |cancel| {
            if cancel.is_cancelled() {
                Ok(None)
            } else {
                action(cancel)
            }
        }) {
            Ok(job) => self.shell_actions.push(job),
            Err(error) => self.notice(&error.to_string()),
        }
    }

    fn poll_shell_actions(&mut self) {
        for i in (0..self.shell_actions.len()).rev() {
            match self.shell_actions[i].try_recv() {
                Err(mpsc::TryRecvError::Empty) => continue,
                Ok(Err(error)) => self.notice(&error),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.notice_l("Windows could not open the item.", "Windows 无法打开该项目。")
                }
                Ok(Ok(Some(message))) => self.notify(message, 4.0, None),
                Ok(Ok(None)) => {}
            }
            self.shell_actions.swap_remove(i);
        }
    }

    fn pin_session(&mut self, id: &str, pinned: bool) {
        let Some(meta) = self.sessions.iter().find(|session| session.id == id).cloned() else {
            return;
        };
        if meta.pinned == pinned {
            return;
        }
        self.profile_writes.edits.entry(id.to_owned()).or_default().pinned = Some(pinned);
        self.index_session(meta);
        self.notify(
            match (self.cfg.language, pinned) {
                (Language::Chinese, true) => "已置顶",
                (Language::Chinese, false) => "已取消置顶",
                (Language::English, true) => "pinned to the top",
                (Language::English, false) => "unpinned",
            },
            4.0,
            None,
        );
    }

    fn archive_session(&mut self, id: &str) {
        // Removing an active conversation from the index would strand its receipts or imports.
        if self.workers.contains_key(id)
            || self.imports.pending(id)
            || self.send_prep_for(id)
            || self.transfer_reads(id)
            || self.history_mutating()
            || self.waiting.contains_key(id)
        {
            self.notice_l(
                "Wait for the reply and attachments to finish before archiving.",
                "请等回复及附件加载完成后再归档。",
            );
            return;
        }
        if self.view_session.as_deref() == Some(id) {
            self.dismiss_model_picker();
        }
        if !self.sessions.iter().any(|session| session.id == id) || !self.set_archived(id, true) {
            return;
        }
        if self.view_session.as_deref() == Some(id) {
            self.new_conversation();
        }
        self.clear_session_unread(id);
        self.forget_draft_edit_state(id);
        self.notify_l("archived", "已归档", 4.0, None);
    }

    fn export_session(&mut self, ctx: &Context, id: &str, format: crate::export::Format) {
        if self.transfer.is_some() || self.history_mutating() || self.send_prep_for(id) {
            self.notice_l(
                "Wait for the current file operation to finish.",
                "请等待当前文件操作完成。",
            );
            return;
        }
        let Some(meta) = self.sessions.iter().find(|meta| meta.id == id) else {
            self.notice_l("That conversation is no longer available.", "该对话已不存在。");
            return;
        };
        // The native Save dialog is modal by design. Do no disk or rendering work on cancel.
        let label = format.label();
        let extension = format.extension();
        let default_name = export_file_name(&meta.title, &meta.id, extension);
        let filter = format!("{label} file");
        let pattern = format!("*.{extension}");
        let destination = match barehand_platform::dialog::save_file(
            &format!("Export as {label}"),
            &default_name,
            &filter,
            &pattern,
            extension,
        ) {
            Ok(Some(path)) => path,
            Ok(None) => return,
            Err(error) => {
                self.notice_with("The export could not be saved", "无法保存导出文件", error);
                return;
            }
        };
        let store = self.store.clone();
        let language = self.cfg.language;
        let source = id.to_owned();
        if self.start_session_transfer(ctx, id.to_owned(), move || {
            let meta = store.load(&source).map_err(|e| e.to_string())?;
            let files = store.files(&source).map_err(|e| e.to_string())?;
            let content = crate::export::render_session(&meta, &files, format)
                .map_err(|e| detail_text(language, "The conversation could not be exported", "无法导出对话", &e))?;
            barehand_core::paths::atomic_write(&destination, content.as_bytes())
                .map_err(|e| detail_text(language, "The export could not be written", "无法写入导出文件", &e))?;
            Ok(TransferResult::Export(destination))
        }) {
            self.notify_l("Copying conversation…", "正在复制对话…", 2.0, None);
        }
    }

    fn undo_latest(&mut self) {
        let Some(id) = &self.view_session else {
            self.notice_l("There is no session yet.", "还没有会话。");
            return;
        };
        if self.workers.contains_key(id) {
            self.notice_l("This waits until the model is done.", "这会等到模型完成后再发送。");
            return;
        }
        self.refresh_view_paths();
        self.workbench
            .show_changes_undo(self.view_paths.images.parent(), self.view_paths.cwd.as_deref());
    }

    fn show_context_view(&mut self, id: &str) {
        if self.view_session.as_deref() != Some(id) {
            self.open_session(id);
        }
        if self.view_session.as_deref() == Some(id) {
            self.workbench.show(workbench::Tab::Context);
        }
    }

    fn stop_terminals_for_workspace(&mut self, cwd: &Path) {
        self.workbench.stop_terminals_for_workspace(cwd);
    }

    fn history_mutating(&self) -> bool {
        self.rewinding.is_some() || self.workbench.trimming()
    }

    /// Workers continue when their originating tab closes, so visibility is not a busy flag.
    fn file_operation_busy(&self) -> bool {
        self.history_mutating()
            || self.workbench.restoring()
            || self.workbench.git_busy()
            || self.branch_chip.busy()
            || self.storage.busy()
    }

    fn workspace_busy(&self, workspace: &Path) -> bool {
        self.file_operation_busy()
            || self.project_check.is_some()
            || self.send_preps.iter().any(|prep| {
                matches!(&prep.kind, SendPrepKind::Direct(send) if send.was_new && crate::same_file_path(Path::new(&send.meta.cwd), workspace))
            })
            || self.sessions.iter().any(|meta| {
                (self.workers.contains_key(&meta.id)
                    || self.send_prep_for(&meta.id)
                    || self.side_running.contains_key(&meta.id)
                    || self.transfer_reads(&meta.id))
                    && crate::same_file_path(Path::new(&meta.cwd), workspace)
            })
    }

    fn refresh_workbench_files(&mut self) {
        self.workbench.refresh_files();
    }

    fn poll_git_write(&mut self, ctx: &Context) {
        use super::git_panel::WriteResult;
        if !self.workbench.git_busy() {
            return;
        }
        let cwd = self.current_folder().map(PathBuf::from);
        if let Some(result) = self.workbench.poll_git(cwd.as_deref()) {
            self.workbench.refresh_files();
            match result {
                WriteResult::Done => {}
                WriteResult::Notice(text) => self.notify(text, 4.0, Some(ToastMark::Success)),
                WriteResult::Failed(error) => self.notice(&error),
                WriteResult::OpenProject(path) => self.check_project(ctx, path, ProjectAction::Open),
            }
        }
    }

    fn unarchive_session(&mut self, id: &str) -> bool {
        self.set_archived(id, false)
    }

    fn set_archived(&mut self, id: &str, archived: bool) -> bool {
        match self
            .store
            .edit_meta(id, |meta| std::mem::replace(&mut meta.archived, archived) != archived)
        {
            Ok(meta) => {
                if archived {
                    self.cancel_title(id);
                }
                self.index_session(meta);
                true
            }
            Err(error) => {
                self.notice_with("The conversation could not be saved", "无法保存对话", error);
                false
            }
        }
    }

    fn rename_session(&mut self, id: &str, title: &str) {
        let title = title.trim();
        if title.is_empty() {
            self.notice_l("A title is required.", "标题不能为空。");
            return;
        }
        let Some(mut meta) = self.sessions.iter().find(|session| session.id == id).cloned() else {
            return;
        };
        self.cancel_title(id);
        if !meta.rename(title, now_unix()) {
            return;
        }
        let edit = self.profile_writes.edits.entry(id.to_owned()).or_default();
        edit.updated = Some(meta.updated);
        edit.title = Some(session_index::Title::Manual(title.to_owned()));
        self.index_session(meta);
    }

    fn delete_session(&mut self, ctx: &Context, id: &str) -> bool {
        if self.transfer.is_some() || self.file_operation_busy() {
            self.notice_l("Wait for the file operation to finish.", "请等待文件操作完成。");
            return false;
        }
        if self.workers.contains_key(id) || self.send_prep_for(id) || self.waiting.contains_key(id) {
            self.notice_l(
                "Stop the running turn before deleting this conversation.",
                "请先停止正在运行的本轮，再删除此对话。",
            );
            return false;
        }
        let store = self.store.clone();
        let language = self.cfg.language;
        let id = id.to_owned();
        self.start_session_transfer(ctx, id.clone(), move || {
            store.trash(&id).map_err(|error| {
                detail_text(
                    language,
                    "The conversation could not be moved to the trash",
                    "无法将对话移入回收站",
                    &error,
                )
            })?;
            Ok(TransferResult::Trashed(id))
        })
    }

    fn finish_trash(&mut self, id: &str) {
        self.clear_side_lane(id);
        self.workbench.stop_terminals_for_session(id);
        self.cancel_title(id);
        self.title_attempted.remove(id);
        self.profile_writes.edits.remove(id);
        self.profile_writes.unconfirmed.remove(id);
        self.failed_sessions.remove(id);
        self.hooks_started.remove(id);
        self.drafts.remove(id);
        self.forget_draft_edit_state(id);
        self.draft_files.pending.remove(id);
        if self.view_session.as_deref() == Some(id) {
            self.composer.clear();
            self.composer_attachments.clear();
            self.history_nav = None;
            self.new_conversation();
        }
        self.clear_session_unread(id);
        self.waiting.remove(id);
        if let Some(index) = &mut self.initial_index {
            index.removed.insert(id.to_owned());
        }
        self.sessions.retain(|session| session.id != id);
        self.invalidate_session_index();
        self.conv_cache.remove(id);
        self.activity_details.remove(id);
        self.persist_drafts();
        self.notify(t(self.cfg.language, "moved to the trash", "已移入回收站"), 4.0, None);
    }

    /// Keep the actual cwd spelling: the terminal key distinguishes, for example, a folder
    /// opened via a link. A new project draft has a cwd even though it has no session id yet.
    fn refresh_view_paths(&mut self) {
        let id = self.view_session.as_deref().unwrap_or_default();
        let cwd = self.current_folder();
        if self.view_paths.id == id && self.view_paths.cwd.as_deref().and_then(Path::to_str) == cwd {
            return;
        }
        self.view_paths.cwd = cwd.map(PathBuf::from);
        self.view_paths.terminal.clear();
        if self.view_paths.id != id {
            id.clone_into(&mut self.view_paths.id);
            self.view_paths.images = self
                .view_session
                .as_deref()
                .and_then(|id| self.store.files(id).ok())
                .map(|files| files.images())
                .unwrap_or_default();
        }
    }

    fn current_folder(&self) -> Option<&str> {
        if let Some(meta) = self.current_meta() {
            return (!meta.cwd.trim().is_empty()).then_some(meta.cwd.as_str());
        }
        self.pending_folder.as_deref().filter(|_| self.view_new)
    }

    fn turn_context(&self, journal: Option<PathBuf>) -> impl FnOnce(&mut TurnConfig) + use<> {
        let projects: Vec<_> = self
            .cfg
            .projects
            .iter()
            .map(|project| PathBuf::from(&project.path))
            .collect();
        move |turn| {
            turn.tools = vec![shell_tool(&turn.cwd)];
            let context_cwd = turn.cwd.clone();
            turn.first_message_context = Some(Arc::new(move || {
                let host = barehand_agent::context::Host::default();
                let mut env = barehand_agent::context::EnvInfo::collect(&context_cwd, &host);
                env.date = barehand_platform::system::local_today();
                env.journal = journal.clone();
                let project_instructions = projects
                    .iter()
                    .find(|root| crate::folder_is_inside_or_equal(root, &context_cwd))
                    .and_then(|root| barehand_agent::context::load_project_instructions(root));
                barehand_agent::context::render_context(&env, project_instructions.as_ref())
            }));
        }
    }

    fn validate_turnable(&self, choice: &ModelChoice) -> Result<(), String> {
        validate_turnable_choice(&self.connections, choice, self.engine.is_some())
    }

    fn attach_paths(&mut self, ctx: &Context, paths: Vec<PathBuf>) {
        self.queue_attachments(ctx, paths.into_iter().map(attachments::Import::Path));
    }

    fn queue_attachment(&mut self, ctx: &Context, source: attachments::Import) {
        self.queue_attachments(ctx, std::iter::once(source));
    }

    fn queue_attachments(&mut self, ctx: &Context, sources: impl ExactSizeIterator<Item = attachments::Import>) {
        let count = sources.len() as u64;
        if count == 0 {
            return;
        }
        let key = self
            .view_session
            .as_deref()
            .or(self.pending_folder.as_deref())
            .unwrap_or_default();
        if self.imports.push(key, self.next_attachment_id, sources) {
            self.next_attachment_id = self.next_attachment_id.wrapping_add(count);
            self.focus_composer = true;
        } else {
            self.notice_l(
                "Too many attachments waiting. Try a smaller batch.",
                "等待处理的附件过多，请分批添加。",
            );
        }
        ctx.request_repaint();
    }

    fn poll_imports(&mut self, ctx: &Context) {
        self.poll_draft_files(ctx);
        if let Some((key, batch)) = self.imports.poll() {
            let errors = if key == self.draft_id() {
                batch.append_to(&mut self.composer_attachments)
            } else if key.is_empty() || Path::new(&key).is_absolute() || self.sessions.iter().any(|meta| meta.id == key)
            {
                batch.append_to(&mut self.drafts.entry(key).or_default().attachments)
            } else {
                Vec::new() // deleted while loading
            };
            if !errors.is_empty() {
                self.notice(&errors.join("\n"));
            }
        }
        if let Some(key) = self.imports.next_draft() {
            if self.needs_draft_read(key) {
                return;
            }
            let existing = if key == self.draft_id() {
                self.composer_attachments.as_slice()
            } else {
                self.drafts
                    .get(key)
                    .map_or(&[][..], |draft| draft.attachments.as_slice())
            };
            if let Err(error) = self.imports.start(ctx, existing) {
                self.notice_with("Attachments could not be loaded", "无法加载附件", error);
                ctx.request_repaint();
            }
        }
    }

    fn remove_attachment(&mut self, id: u64) {
        self.composer_attachments.retain(|attachment| attachment.id != id);
        // Changing the pending attachments makes a running direct preparation stale.
        self.cancel_direct_prep();
        self.persist_drafts();
        self.focus_composer = true;
    }

    fn open_pending_image(&mut self, id: u64) {
        let mut images = Vec::new();
        let mut index = 0;
        for attachment in &self.composer_attachments {
            let attachments::PendingKind::Image(image) = &attachment.kind else {
                continue;
            };
            if attachment.id == id {
                index = images.len();
            }
            images.push((image.name.clone(), image.bytes.clone()));
        }
        if images.is_empty() {
            return;
        }
        self.image_viewer = Some(image_viewer::ImageViewer::open_bytes(images, index));
    }

    /// Files dropped anywhere on the window attach to the current message.
    pub fn dropped_files(&mut self, ctx: &Context, paths: Vec<PathBuf>) {
        if self.drop_blocked() {
            return;
        }
        self.attach_paths(ctx, paths);
        ctx.request_repaint();
    }

    fn gui_turn(
        &self,
        meta: Option<&SessionMeta>,
        choice: &ModelChoice,
        effort: Option<String>,
        transcript: PathBuf,
        cwd: PathBuf,
        session_id: String,
    ) -> Result<TurnConfig, String> {
        self.validate_turnable(choice)?;
        let connection = self
            .connections
            .get(choice.connection_index)
            .ok_or_else(|| "The selected model is no longer available.".to_owned())?;
        let (style, base_url, extra_body) = turn_wire(meta.and_then(|m| m.connection.as_ref()), connection);
        let mut turn = TurnConfig::base(
            transcript,
            cwd,
            session_id,
            style,
            base_url,
            choice.reference.model.clone(),
            Arc::new(WinHttpTransport::default()),
        );
        turn.service_id = connection.service.id.to_owned();
        turn.context_window = choice.model.context_window;
        turn.input_type = choice.model.input_type();
        turn.max_output_tokens = choice.model.max_output;
        turn.api_key = connection.api_key.clone();
        turn.effort = effort;
        turn.extra_body = extra_body;
        turn.supports_websockets = connection.websockets(style, &turn.base_url);
        turn.prompt_cache_key = Some(prompt_cache_key(&turn.session_id));
        turn.setup = connection.setup();
        turn.engine = self.engine.clone();
        turn.resettable_stream = true;
        turn.set_network_limits(
            self.cfg.request_max_retries,
            self.cfg.stream_max_retries,
            self.cfg.stream_idle_timeout_ms,
            self.cfg.retry_budget_s,
            self.cfg.unbounded_connection_retries,
        );
        (turn.cache_keepalive_s, turn.cache_keepalive_max) = connection.cache_keepalive(&self.cfg);
        turn.shell_env_policy = self.cfg.shell_environment_policy.clone();
        Ok(turn)
    }

    fn set_composer_caret(&mut self, ctx: &Context, caret: usize) {
        let id = self.composer_input(ctx);
        let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(caret))));
        state.store(ctx, id);
    }

    fn accept_mention(&mut self, ctx: &Context, index: Option<usize>) -> bool {
        let caret = match index {
            Some(index) => self.mention.accept(&mut self.composer, index),
            None => self.mention.accept_selected(&mut self.composer),
        };
        let Some(caret) = caret else {
            return false;
        };
        self.set_composer_caret(ctx, caret);
        self.history_nav = None;
        ctx.request_repaint();
        true
    }

    fn accept_slash(&mut self, ctx: &Context, index: Option<usize>) -> bool {
        if self.draft_in_flight() {
            return true;
        }
        let accepted = match index {
            Some(index) => self.slash.accept(&mut self.composer, index),
            None => self.slash.accept_selected(&mut self.composer),
        };
        let Some(accepted) = accepted else {
            return false;
        };
        let (caret, command) = match accepted {
            slash::Accepted::Builtin(command) => (0, Some(command)),
            slash::Accepted::Message { caret } => (caret, None),
        };
        self.set_composer_caret(ctx, caret);
        self.mention.clear();
        self.history_nav = None;
        self.focus_composer = true;
        if let Some(command) = command {
            self.execute_slash(ctx, command, "");
        }
        ctx.request_repaint();
        true
    }

    fn edit_completion_folders(&mut self, ctx: &Context, add: bool, argument: &str) {
        if self.completion_folder.is_some() {
            self.notice_l("Still checking the previous folder.", "仍在检查上一个文件夹。");
            return;
        }
        let Some(cwd) = self.current_folder() else {
            self.notice_l("Choose a project first.", "请先选择项目。");
            return;
        };
        let folder = if argument.is_empty() {
            let title = if add {
                "Add a folder to @ suggestions"
            } else {
                "Remove a folder from @ suggestions"
            };
            match barehand_platform::dialog::pick_folder(title) {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(error) => return self.notice(&error),
            }
        } else {
            Path::new(cwd).join(argument.trim_matches('"'))
        };
        let Ok(folder) = std::path::absolute(folder) else {
            return self.notice_l("Invalid folder path.", "文件夹路径无效。");
        };
        let key = mentions::folder_key(cwd);
        if !add {
            // A disconnected root must still be removable without probing it.
            self.apply_completion_folder(key, folder.to_string_lossy().into_owned(), false);
            return;
        }
        match super::background::Worker::read(ctx, "barehand-check-folder", move |_| {
            folder.is_dir().then(|| (key, folder.to_string_lossy().into_owned()))
        }) {
            Ok(worker) => self.completion_folder = Some(worker),
            Err(error) => self.notice(&error.to_string()),
        }
    }

    fn poll_completion_folder(&mut self) {
        let Some(worker) = &self.completion_folder else { return };
        match worker.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => self.notice_l("Folder check failed.", "无法检查文件夹。"),
            Ok(None) => self.notice_l("Folder not found.", "未找到该文件夹。"),
            Ok(Some((key, path))) => self.apply_completion_folder(key, path, true),
        }
        self.completion_folder = None;
    }

    fn apply_completion_folder(&mut self, key: String, path: String, add: bool) {
        let target = mentions::folder_key(&path);
        let folders = self.cfg.completion_folders.entry(key.clone()).or_default();
        let existing = folders.iter().position(|entry| mentions::folder_key(entry) == target);
        let changed = match (add, existing) {
            (true, None) if target != key => {
                folders.push(path);
                true
            }
            (false, Some(index)) => {
                folders.remove(index);
                true
            }
            _ => false,
        };
        if folders.is_empty() {
            self.cfg.completion_folders.remove(&key);
        }
        if changed {
            self.save_config();
            self.notice_l("Updated @ suggestions.", "已更新 @ 文件补全范围。");
        } else if add {
            self.notice_l("Folder already included.", "已包含该文件夹。");
        } else {
            self.notice_l("Not an additional folder.", "该路径不是附加文件夹。");
        }
    }

    fn execute_slash(&mut self, ctx: &Context, command: slash::Command, argument: &str) {
        use slash::Command;
        match command {
            Command::AddDir | Command::RemoveDir => {
                self.edit_completion_folders(ctx, command == Command::AddDir, argument)
            }
            Command::New => self.new_conversation_like_current(),
            Command::Model => self.open_model_chooser(ctx, true),
            Command::Effort => self.open_model_chooser(ctx, false),
            Command::Diff => {
                if self.view_session.is_some() {
                    self.workbench.show(workbench::Tab::Changes);
                } else {
                    self.notice_l("There is no session yet.", "还没有会话。");
                }
            }
            Command::Undo => self.undo_latest(),
            Command::Rewind => self.open_rewind_latest(ctx),
            Command::Context => {
                let Some(id) = self.view_session.clone() else {
                    self.notice_l("There is no session yet.", "还没有会话。");
                    return;
                };
                self.show_context_view(&id);
            }
            Command::Rename => {
                let Some(id) = self.view_session.clone() else {
                    self.notice_l("There is no session yet.", "还没有会话。");
                    return;
                };
                self.open_rename_dialog(&id);
            }
            Command::Export => {
                let Some(id) = self.view_session.clone() else {
                    self.notice_l("There is no session yet.", "还没有会话。");
                    return;
                };
                self.export_session(ctx, &id, crate::export::Format::Html);
            }
            Command::Copy => self.copy_last_reply(ctx),
            Command::Pin => {
                let Some(meta) = self.current_meta().cloned() else {
                    self.notice_l("There is no session yet.", "还没有会话。");
                    return;
                };
                self.pin_session(&meta.id, !meta.pinned);
            }
            Command::Archive => {
                let Some(meta) = self.current_meta().cloned() else {
                    self.notice_l("There is no session yet.", "还没有会话。");
                    return;
                };
                if meta.archived {
                    if !self.unarchive_session(&meta.id) {
                        self.notice_l("That conversation is no longer available.", "该对话已不存在。");
                    }
                } else {
                    self.archive_session(&meta.id);
                }
            }
            Command::Mcp => settings::open_tools(self, ctx),
            Command::Skills => {
                self.notice_l(
                    "Barehand has no Skills tab; project instructions come from AGENTS.md.",
                    "Barehand 没有 Skills 标签页；项目说明来自 AGENTS.md。",
                );
            }
            Command::Login => settings::open_models(self, ctx, None, false),
            Command::Settings => settings::open_general(self, ctx),
            Command::Help => settings::open_shortcuts(self, ctx),
        }
    }

    fn new_conversation_like_current(&mut self) {
        let folder = self
            .current_meta()
            .filter(|meta| !meta.cwd.trim().is_empty())
            .and_then(|meta| {
                let index = display_project_index(meta, &self.cfg.projects)?;
                let root = &self.cfg.projects[index].path;
                let cwd = Path::new(&meta.cwd);
                // A lexical descendant can cross a junction out of the displayed project.
                (Path::new(root) == cwd || crate::folder_is_inside_or_equal(Path::new(root), cwd)).then(|| root.clone())
            })
            .or_else(|| self.pending_folder.clone());
        if let Some(folder) = folder {
            self.new_conversation_in_project(&folder);
        } else {
            self.new_conversation();
        }
    }

    fn open_model_chooser(&mut self, ctx: &Context, focus_search: bool) {
        self.refresh_auth_models(None);
        let Some(choice) = self.current_model() else {
            if focus_search {
                settings::open_models(self, ctx, None, false);
            } else {
                self.notice_l(
                    "Connect a model before choosing a reasoning effort.",
                    "请先连接模型，再选择推理强度。",
                );
            }
            return;
        };
        if !focus_search && choice.model.efforts.is_empty() {
            let name = if choice.model.label.trim().is_empty() {
                choice.reference.model
            } else {
                choice.model.label
            };
            let text = match self.cfg.language {
                Language::Chinese => format!("{} 的推理强度由模型决定。", name),
                Language::English => {
                    format!("The reasoning effort of {name} is set by the model.")
                }
            };
            self.notice(&text);
            return;
        }
        self.model_picker_open = true;
        self.model_search.clear();
        self.model_search_focus = focus_search;
        self.focus_composer = false;
        ctx.request_repaint();
    }

    fn open_rewind_latest(&mut self, ctx: &Context) {
        let request = self
            .view_items
            .iter()
            .rev()
            .find(|item| matches!(item, ConvItem::User { queued: false, .. }))
            .and_then(RewindRequest::from_user);
        let Some(request) = request else {
            self.notice_l("There is nothing to go back to yet.", "还没有可回退的内容。");
            return;
        };
        self.open_rewind(request, ctx);
    }

    fn copy_last_reply(&mut self, ctx: &Context) {
        let text = self.view_items.iter().rev().find_map(|item| match item {
            // The finished answer, not intermediate work the model emitted before a tool call.
            ConvItem::Assistant {
                text,
                final_reply: true,
                ..
            } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        });
        if let Some(text) = text {
            ctx.copy_text(text);
            self.notify(t(self.cfg.language, "reply copied", "回复已复制"), 4.0, None);
        } else {
            self.notice(t(
                self.cfg.language,
                "There is nothing to copy yet.",
                "目前没有可复制的内容。",
            ));
        }
    }

    fn sync_leave_mode_power(&mut self) {
        // The delegate monitor already reads the cross-process registry and wakes us on
        // changes. Never acquire its file lock in a frame (not even when Leave mode is off).
        let idle = self.workers.is_empty() && self.side_running.is_empty() && self.delegates.is_empty();
        let mode = if idle { LeaveMode::Off } else { self.cfg.leave_mode };
        if self.power_guard_mode != mode {
            // Rust evaluates the RHS before dropping the old value. Releasing it *after*
            // setting the new mode would undo the new execution flags on this thread.
            self.power_guard = None;
            self.power_guard = PowerGuard::acquire(mode);
            self.power_guard_mode = mode;
        }
    }

    fn draw_toasts(&mut self, ctx: &Context, rect: Rect) {
        let now = Instant::now();
        self.toasts.retain(|toast| toast.until > now);
        if self.toasts.is_empty() {
            return;
        }
        let max_width = (rect.width() - 32.0).clamp(1.0, 520.0);
        let text_color = Color32::from_rgb(0xf4, 0xf4, 0xf5);
        let font = FontId::new(13.0, fonts::named(fonts::SEMIBOLD));
        let obstacle = self.toast_obstacle;
        let avoid = obstacle.is_positive() && !self.any_modal() && self.splash.is_none();
        let center_x = if avoid { obstacle.center().x } else { rect.center().x };
        let mut bottom = rect.bottom() - 24.0;
        let layer = egui::LayerId::new(egui::Order::Foreground, Id::unique("toast-layer"));
        let animate = motion::enabled(ctx);
        let mut clicked_session = None;
        for toast in self.toasts.iter().rev() {
            const LINE_HEIGHT: f32 = 13.0 * 1.45;
            const PAD_Y: f32 = 18.0;
            let rows = |bottom: f32| (((bottom - rect.top() - 16.0 - PAD_Y) / LINE_HEIGHT) as usize).min(8);
            let gutter = if toast.mark.is_some() { 37.0 } else { 15.0 };
            let layout = |max_rows| {
                let wrap = egui::text::TextWrapping {
                    max_width: (max_width - gutter - 15.0).max(1.0),
                    max_rows,
                    overflow_character: Some('…'),
                    ..Default::default()
                };
                let format = egui::TextFormat {
                    font_id: font.clone(),
                    color: text_color,
                    line_height: Some(LINE_HEIGHT),
                    ..Default::default()
                };
                ctx.fonts_mut(|fonts| fonts.layout_text(&toast.text, format, wrap, true))
            };
            let place = |size: Vec2, bottom: f32| {
                let width = (gutter + size.x + 15.0).min(max_width);
                let inset = (16.0 + width * 0.5).min(rect.width() * 0.5);
                let center = center_x.clamp(rect.left() + inset, rect.right() - inset);
                let height = size.y + PAD_Y;
                Rect::from_center_size(Pos2::new(center, bottom - height * 0.5), Vec2::new(width, height))
            };
            let available = rows(bottom);
            if available == 0 {
                break;
            }
            let mut galley = layout(available);
            let mut toast_rect = place(galley.size(), bottom);
            if avoid && toast_rect.intersect(obstacle).is_positive() {
                bottom = obstacle.top() - 12.0;
                let above = rows(bottom);
                if above == 0 {
                    break;
                }
                if galley.rows.len() > above {
                    galley = layout(above);
                }
                toast_rect = place(galley.size(), bottom);
            }
            let (opacity, pose, next) = toast_pose(toast, now, toast_rect.center(), animate);
            ctx.request_repaint_after(next);
            bottom = toast_rect.top() - 8.0;
            if opacity <= 0.0 {
                continue;
            }
            let mark = motion::mark(ctx, layer);
            let mut painter = ctx.layer_painter(layer);
            painter.set_opacity(opacity);
            let background = if self.dark {
                Color32::from_rgba_unmultiplied(46, 46, 52, 235)
            } else {
                Color32::from_rgba_unmultiplied(24, 24, 27, 235)
            };
            let radius = f32::from(barehand_ui::theme::PANEL_RADIUS);
            painter.add(barehand_ui::theme::popup_shadow(self.dark).as_shape(toast_rect, radius));
            painter.rect_filled(toast_rect, radius, background);
            painter.rect_stroke(
                toast_rect,
                radius,
                Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(255, 255, 255, if self.dark { 23 } else { 16 }),
                ),
                StrokeKind::Inside,
            );
            if let Some(mark) = toast.mark {
                let center = Pos2::new(toast_rect.left() + 20.0, toast_rect.center().y);
                let (icon, color) = mark.appearance(self.palette);
                painter.circle_filled(center, 9.0, color);
                self.icons.paint_styled(
                    ctx,
                    &painter,
                    icon,
                    Rect::from_center_size(center, Vec2::splat(11.0)),
                    Color32::WHITE,
                    barehand_ui::icons::GlyphStyle {
                        weight: Some(match mark {
                            ToastMark::Success | ToastMark::Failure => 3.4,
                            ToastMark::Warning => 2.8,
                        }),
                        fill: false,
                    },
                );
            }
            barehand_ui::widgets::paint_galley_text_band_centered(
                &painter,
                toast_rect.left() + gutter,
                toast_rect.center().y,
                galley,
            );
            motion::transform_since(ctx, layer, mark, pose);
            // A toast accepts clicks only at its settled, visible position.
            let settled = opacity >= 1.0 && pose == egui::emath::TSTransform::IDENTITY;
            if let Some(session) = &toast.session
                && !self.drop_blocked()
                && self.welcome_picker.is_none()
                && settled
            {
                let clicked = egui::Area::new(Id::unique(("toast-open", session, toast.started)))
                    .order(egui::Order::Foreground)
                    .fade_in(false)
                    .fixed_pos(toast_rect.min)
                    .interactable(true)
                    .show(ctx, |ui| {
                        let (hit, response) = ui.allocate_exact_size(toast_rect.size(), Sense::click());
                        response
                            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, toast.text.as_str()));
                        widgets::focus_ring(ui, response.id, hit, radius, response.has_focus(), self.palette);
                        response.on_hover_cursor(CursorIcon::PointingHand).clicked()
                    })
                    .inner;
                if clicked {
                    clicked_session = Some(session.clone());
                }
            }
        }
        if let Some(session) = clicked_session {
            self.toasts
                .retain(|toast| toast.session.as_deref() != Some(session.as_str()));
            self.open_session(&session);
            ctx.request_repaint();
        }
    }

    /// The host reports the real window state every frame; a click also flips it immediately.
    pub(super) fn set_window_maximized(&mut self, maximized: bool) {
        self.window_maximized = maximized;
    }

    fn cancel_turns(&self) {
        for worker in self.workers.values() {
            worker.cancel.cancel();
        }
        for chat in self.side_chats.values() {
            chat.cancel();
        }
    }

    pub(super) fn awaiting_input(&self) -> bool {
        self.workers.iter().any(|(session, worker)| {
            worker.unconfirmed.is_some()
                || self
                    .waiting
                    .get(session)
                    .is_some_and(|queue| queue.iter().any(|m| m.mode == outbox::WaitingMode::Steer))
        }) || self.side_chats.values().any(side_chat::Chat::awaiting_input)
    }

    /// True when the window may close now. A running task turns the first Close click into an
    /// armed confirmation and a toast; a second click inside the arm window exits.
    pub(super) fn confirm_close(&mut self) -> bool {
        if self.closing {
            return !self.awaiting_input();
        }
        if self.storage.busy()
            || self.branch_chip.busy()
            || !self.project_detach.is_empty()
            || self.transfer.is_some()
            || self.image_save.is_some()
            || !self.queue_writes.is_empty()
            || self.workbench.saving_copy()
            || self.workbench.restoring()
            || self.history_mutating()
        {
            self.notice_l(
                "Wait for the file operation to finish before closing.",
                "请在文件操作完成后再关闭窗口。",
            );
            return false;
        }
        let running = !self.workers.is_empty()
            || !self.side_running.is_empty()
            || self.workbench.git_busy()
            || self.project_check.is_some();
        let now = Instant::now();
        if !close_should_wait(running, self.close_armed_until, now) {
            if self.awaiting_input() {
                self.closing = true;
                self.cancel_turns();
                return false;
            }
            return true;
        }
        self.close_armed_until = Some(now + CLOSE_ARM_WINDOW);
        self.notify_l(
            "Click Close Again to Exit",
            "再次点击关闭按钮退出",
            CLOSE_ARM_WINDOW.as_secs_f32(),
            None,
        );
        false
    }

    // Header

    fn draw_header(&mut self, ui: &mut Ui, main_rect: Rect, window_right: f32, workbench_left: f32, menu_weight: f32) {
        // A docked workbench shortens the main column; only an overlay covers its header.
        let tools_reveal = header_tool_opacity(main_rect.right() - workbench_left);
        let palette = self.palette;
        let ctx = ui.ctx().clone();
        let painter = ui.painter().clone();
        let header_height = HEADER_HEIGHT;
        let header = Rect::from_min_size(main_rect.min, Vec2::new(window_right - main_rect.left(), header_height));
        painter.rect_filled(header, 0.0, palette.bg);
        let maximized = self.window_maximized;
        let control_width = 30.0;
        let control_step = 34.0;
        let controls_left = window_right - CAPTION_WIDTH;
        let controls_top = (header_height - control_width) * 0.5;
        // The workbench's tab strip owns the title strip to the right of the page; a right click
        // there belongs to the workbench, not to the header menu.
        let header_context_right = workbench_left.min(controls_left) - 4.0;
        let header_context_rect =
            Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(header_context_right, header.bottom()));
        // Share the menu fraction between the menu button and the title inset.
        let menu_weight = menu_weight.clamp(0.0, 1.0);
        // The same eased coverage that fades the tools takes the button away, so a workbench
        // arriving mid-fade finishes the fade instead of cutting it.
        let menu_reveal = menu_weight * tools_reveal;
        let show_menu = menu_reveal > 0.0;
        let title_x = main_rect.left() + 24.0 + 36.0 * menu_weight;
        if show_menu {
            let menu_rect = Rect::from_min_size(
                Pos2::new(main_rect.left() + 16.0, (header_height - 28.0) * 0.5),
                Vec2::new(28.0, 28.0),
            );
            // The whole button (plate, focus ring and glyph) fades with the reveal, and it only
            // takes clicks once it can be seen.
            let live = menu_reveal > 0.25;
            let menu = ui.interact(
                menu_rect,
                Id::unique("header-menu"),
                if live { Sense::click() } else { Sense::hover() },
            );
            if live {
                self.titlebar_exclusions.push(menu_rect);
            }
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(menu_rect));
            child.multiply_opacity(menu_reveal);
            let color = widgets::paint_button(&child, menu_rect, &menu, widgets::ButtonKind::Quiet, palette);
            self.icons.paint_icon_faded(
                &ctx,
                &painter,
                "menu",
                centered_square(menu_rect, 16.0),
                color,
                menu_reveal,
            );
            if live {
                menu.clone().on_hover_cursor(CursorIcon::PointingHand).on_hover_text(t(
                    self.cfg.language,
                    "Expand menu",
                    "展开菜单",
                ));
            }
            if menu.clicked() {
                if window_right <= 760.0 {
                    self.nav_open = !self.nav_open;
                    if self.nav_open {
                        // The overlay owns the keyboard: the composer underneath must not
                        // submit a covered draft while navigation is open.
                        self.focus_composer = false;
                    }
                } else {
                    self.cfg.window.menubar_visible = true;
                    self.save_config();
                    self.nav_open = false;
                }
                if window_right <= 1320.0 {
                    self.workbench.close();
                }
            }
        }

        let branch_cwd = self.current_folder().map(Path::new);
        if !self.branch_chip.tracks(branch_cwd) {
            self.branch_chip.set_folder(branch_cwd.map(Path::to_path_buf));
        }
        if let Some(result) = self.branch_chip.poll_action() {
            match result {
                Ok(()) => {
                    self.workbench.refresh_git();
                    self.workbench.refresh_files();
                }
                Err(error) => self.notify(error, 5.0, None),
            }
        }
        self.branch_chip.ensure(self.workbench.queue_mut());
        // Follow the moving seam without ever crossing the fixed window controls.
        let branch_visible = self.branch_chip.visible() && tools_reveal > 0.0;
        let tools_right = main_rect.right().min(controls_left) - 8.0;
        let branch_width = if branch_visible {
            if tools_right - title_x >= 80.0 + 18.0 + branch_chip::CHIP_WIDTH + 8.0 + 98.0 {
                branch_chip::CHIP_WIDTH
            } else {
                28.0
            }
        } else {
            0.0
        };
        let branch_gap = if branch_visible { 8.0 } else { 0.0 };
        let tools_total = branch_width + branch_gap + 98.0;
        let tools_left = tools_right - tools_total;
        let available_title = (tools_left - title_x - 18.0).max(20.0);
        let mut title_hit: Option<Rect> = None;
        if tools_reveal <= 0.0 {
            // The selector occupies the former title and menu hit regions.
        } else if self.view_new {
            // The new-conversation composer belongs to the Conversations group until a project is
            // selected; keep its crumb visible there rather than showing only the draft title.
            let project = self
                .pending_label()
                .unwrap_or_else(|| t(self.cfg.language, "Barehand Conversation", "Barehand 对话"));
            let crumb = header_crumb_galley(&ctx, project, palette, available_title);
            let title = header_title_galley(
                &ctx,
                t(self.cfg.language, "New Conversation", "新对话"),
                palette.ink,
                available_title,
            );
            let (crumb_pos, title_pos) = header_title_positions(title_x, header_height, crumb.size().y);
            let mut title_painter = painter.clone();
            title_painter.set_opacity(tools_reveal);
            paint_galley(&title_painter, crumb_pos, crumb);
            paint_galley(&title_painter, title_pos, title);
        } else {
            let (crumb, title) = match self.current_meta() {
                Some(meta) => {
                    // A reused project name must not redirect the crumb to a different folder.
                    let crumb = display_project_index(meta, &self.cfg.projects)
                        .map(|index| &self.cfg.projects[index])
                        .map(|project| self.ui_state.project_label(project))
                        .unwrap_or_else(|| t(self.cfg.language, "Barehand Conversation", "Barehand 对话"));
                    let title = if meta.title.trim().is_empty() {
                        t(self.cfg.language, "(no title)", "（无标题）")
                    } else {
                        meta.title.as_str()
                    };
                    (crumb, title)
                }
                None => (
                    t(self.cfg.language, "Barehand Conversation", "Barehand 对话"),
                    t(self.cfg.language, "Conversation", "对话"),
                ),
            };
            let crumb_galley = header_crumb_galley(&ctx, crumb, palette, available_title);
            let title_galley = header_title_galley(&ctx, title, palette.ink, available_title);
            let (crumb_pos, title_pos) = header_title_positions(title_x, header_height, crumb_galley.size().y);
            let mut title_painter = painter.clone();
            title_painter.set_opacity(tools_reveal);
            paint_galley(&title_painter, crumb_pos, crumb_galley);
            let title_rect =
                Rect::from_min_size(title_pos, Vec2::new(title_galley.size().x.max(24.0), HEADER_TITLE_LINE));
            // The rename target answers clicks only while the title is still showing; once the
            // eased workbench edge has covered it, the selector above owns that strip instead.
            let hit = title_rect.expand2(Vec2::new(4.0, 2.0));
            title_hit = Some(hit);
            let title_response = ui
                .interact(hit, Id::unique("header-title"), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let title_hover = motion::hover(&ctx, title_response.id.with("hover"), title_response.hovered());
            let rename = title_response.clicked();
            if title_response.hovered() {
                let action = t(self.cfg.language, "Rename (F2)", "重命名（F2）");
                if title_galley.elided {
                    title_response.on_hover_text(format!("{title}\n{action}"));
                } else {
                    title_response.on_hover_text(action);
                }
            }
            title_painter.galley_with_override_text_color(
                title_pos,
                title_galley,
                palette.ink.lerp_to_gamma(palette.violet, title_hover),
            );
            if rename && let Some(id) = self.view_session.clone() {
                self.open_rename_dialog(&id);
            }
        }

        let tools: [(&str, &str, bool); 3] = [
            ("header-more", "moreVertical", !self.view_new),
            ("header-workspace", "overview", true),
            ("header-workbench", "panel", true),
        ];
        let branch_x = tools_left;
        if branch_visible {
            let chip_rect = Rect::from_min_size(
                Pos2::new(branch_x, (header_height - 28.0) * 0.5),
                Vec2::new(branch_width, 28.0),
            );
            let response = {
                let mut child = ui.new_child(
                    UiBuilder::new()
                        .max_rect(chip_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                child.set_clip_rect(chip_rect.intersect(ui.clip_rect()));
                child.multiply_opacity(tools_reveal);
                self.branch_chip
                    .chip(&mut child, chip_rect, &ctx, &mut self.icons, palette)
            };
            self.titlebar_exclusions.push(chip_rect);
            if response.clicked() && !self.file_operation_busy() {
                self.branch_chip.toggle();
                ctx.request_repaint();
            }
            if !self.file_operation_busy()
                && let Err(error) =
                    self.branch_chip
                        .menu(ui, &response, &ctx, &mut self.icons, palette, self.cfg.language)
            {
                self.notify(error, 5.0, None);
            }
        }
        let mut x = tools_left + branch_width + branch_gap;
        for (id, icon, enabled) in tools {
            // The selector always reserves a slot for the collapse button, even mid-slide.
            let reveal = if id == "header-workbench" { 1.0 } else { tools_reveal };
            if reveal <= 0.0 {
                x += 34.0;
                continue;
            }
            let rect = Rect::from_min_size(Pos2::new(x, (header_height - 30.0) * 0.5), Vec2::new(30.0, 30.0));
            let response = ui.interact(
                rect,
                Id::unique(id),
                if enabled { Sense::click() } else { Sense::hover() },
            );
            if enabled {
                self.titlebar_exclusions.push(rect);
            }
            let color = if enabled {
                widgets::paint_button(ui, rect, &response, widgets::ButtonKind::Quiet, palette)
            } else {
                palette.faint
            };
            let glyph_rect = centered_square(rect, 20.0);
            if id == "header-workbench" {
                // The workbench glyph cross-fades between its expanded and collapsed marks on the
                // shared quick clock, like the project row's folder glyph.
                let open_t = motion::toggle(&ctx, response.id.with("workbench-open"), self.workbench.open);
                self.icons.paint_icon_faded(
                    &ctx,
                    &painter,
                    icon,
                    glyph_rect,
                    color.gamma_multiply(reveal),
                    1.0 - open_t,
                );
                self.icons.paint_icon_faded(
                    &ctx,
                    &painter,
                    "panelCollapse",
                    glyph_rect,
                    color.gamma_multiply(reveal),
                    open_t,
                );
            } else {
                self.icons
                    .paint_icon_faded(&ctx, &painter, icon, glyph_rect, color, reveal);
            }
            if response.clicked() && enabled {
                match id {
                    "header-more" => {
                        if let Some(session) = self.view_session.clone() {
                            self.open_session_menu(&session, Pos2::new(rect.right(), rect.bottom() + 6.0));
                        }
                    }
                    "header-workspace" => {
                        self.open_workspace();
                    }
                    "header-workbench" => {
                        self.workbench.toggle();
                    }
                    _ => {}
                }
            }
            let hint = match id {
                "header-more" => t(self.cfg.language, "Session menu", "对话菜单"),
                "header-workspace" => t(self.cfg.language, "Workspace overview", "工作区概览"),
                "header-workbench" if self.workbench.open => t(self.cfg.language, "Collapse workbench", "收起工作台"),
                _ => t(self.cfg.language, "Expand workbench", "展开工作台"),
            };
            response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(hint);
            x += 34.0;
        }

        // `finish_titlebar` subtracts every control from the native drag region.
        if let Some(title) = title_hit {
            self.titlebar_exclusions.push(title);
        }
        let caption_scale = ctx.pixels_per_point();
        // A menu backdrop needs client clicks even in the caption strip.
        let caption_suspended = self.caption_suspended();

        let controls = [
            ("window-minimize", "minimize"),
            ("window-maximize", "maximize"),
            ("window-close", "close"),
        ];
        let maximize_hovered = barehand_platform::window::maximize_button_hovered();
        for (index, (id, icon)) in controls.into_iter().enumerate() {
            let rect = Rect::from_min_size(
                Pos2::new(controls_left + index as f32 * control_step, controls_top),
                Vec2::new(control_width, control_width),
            );
            self.titlebar_exclusions.push(rect);
            let response = ui.interact(rect, Id::unique(id), Sense::click());
            let close = id == "window-close";
            let hovered = response.hovered() || (id == "window-maximize" && maximize_hovered);
            let hover = motion::hover(&ctx, response.id.with("window-hover"), hovered || response.has_focus());
            let fill = if close {
                Color32::from_rgb(0xC4, 0x2B, 0x1C)
            } else {
                palette.hover
            };
            painter.rect_filled(
                rect,
                barehand_ui::theme::control_radius(rect.height()),
                fill.gamma_multiply(hover),
            );
            if response.has_focus() {
                painter.rect_stroke(
                    rect,
                    barehand_ui::theme::control_radius(rect.height()),
                    Stroke::new(1.0, palette.accent),
                    StrokeKind::Inside,
                );
            }
            let color = palette
                .muted
                .lerp_to_gamma(if close { Color32::WHITE } else { palette.ink }, hover);
            let glyph_rect = centered_square(rect, 20.0);
            if id == "window-maximize" {
                let restore_t = motion::toggle(&ctx, response.id.with("restore"), maximized);
                self.icons
                    .paint_icon_faded(&ctx, &painter, "maximize", glyph_rect, color, 1.0 - restore_t);
                self.icons
                    .paint_icon_faded(&ctx, &painter, "restore", glyph_rect, color, restore_t);
            } else {
                self.icons.paint(&ctx, &painter, icon, glyph_rect, color);
            }
            if response.clicked() {
                if id == "window-maximize" {
                    self.window_maximized = !self.window_maximized;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.window_maximized));
                } else if id == "window-minimize" {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                } else {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            response
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(match id {
                    "window-minimize" => t(self.cfg.language, "Minimize", "最小化"),
                    "window-maximize" => {
                        if maximized {
                            t(self.cfg.language, "Restore", "还原")
                        } else {
                            t(self.cfg.language, "Maximize", "最大化")
                        }
                    }
                    _ => t(self.cfg.language, "Close", "关闭"),
                });
        }
        let maximize_rect = Rect::from_min_size(
            Pos2::new(controls_left + control_step, controls_top),
            Vec2::new(control_width, control_width),
        );
        barehand_platform::window::set_maximize_button_rect((!caption_suspended).then_some((
            (maximize_rect.left() * caption_scale).round() as i32,
            (maximize_rect.top() * caption_scale).round() as i32,
            (maximize_rect.right() * caption_scale).round() as i32,
            (maximize_rect.bottom() * caption_scale).round() as i32,
        )));
        // Reserve only the upper half for native snap layouts. The lower half and
        // the entire Restore button stay clickable in the client area.
        barehand_platform::window::set_maximize_snap_rect((!caption_suspended && !maximized).then_some((
            (maximize_rect.left() * caption_scale).round() as i32,
            (maximize_rect.top() * caption_scale).round() as i32,
            (maximize_rect.right() * caption_scale).round() as i32,
            ((maximize_rect.top() + control_width * 0.5) * caption_scale).round() as i32,
        )));

        // Right-clicking the title area opens the header's own menu. Window controls keep
        // their native left-click behaviour and are deliberately outside this rectangle.
        if let Some(position) = secondary_press(&ctx)
            && header_context_rect.contains(position)
        {
            let rename = title_hit.is_some_and(|rect| rect.contains(position));
            self.open_header_context(&ctx, position, rename);
        }
        for (x, y) in barehand_platform::window::take_titlebar_right_clicks() {
            let position = Pos2::new(x as f32 / caption_scale, y as f32 / caption_scale);
            if header_context_rect.contains(position) {
                let rename = title_hit.is_some_and(|rect| rect.contains(position));
                self.open_header_context(&ctx, position, rename);
            }
        }
    }

    // Welcome

    fn dock_width(width: f32) -> f32 {
        let pad = if width <= conversation::LOG_COLUMN_MAX {
            14.0
        } else {
            32.0
        };
        (width - pad * 2.0).clamp(0.0, conversation::LOG_COLUMN_MAX)
    }

    fn composer_line_height(&self) -> f32 {
        self.cfg.font_size * BODY_LINE
    }

    fn composer_inner_text_width(composer_width: f32) -> f32 {
        (composer_width - 2.0 - 16.0 - 10.0 - COMPOSER_SCROLL_GUTTER).max(1.0)
    }

    fn composer_placeholder(&self, ctx: &Context, composer_width: f32) -> Arc<egui::Galley> {
        side_chat::placeholder_galley(
            ctx,
            t(
                self.cfg.language,
                "Send a message or create a task, / for commands, @ for files or conversations",
                "发消息或创建任务，/ 调用指令，@ 文件或对话",
            ),
            self.palette.faint,
            self.cfg.font,
            self.cfg.font_size,
            Self::composer_inner_text_width(composer_width),
            self.composer_line_height(),
        )
    }

    fn placeholder(&self, ctx: &Context, width: f32) -> (bool, Arc<egui::Galley>) {
        match self.side_placeholder_galley(ctx, width) {
            Some(side) => (true, side),
            None => (false, self.composer_placeholder(ctx, width)),
        }
    }

    fn side_placeholder_galley(&self, ctx: &Context, composer_width: f32) -> Option<Arc<egui::Galley>> {
        let chat = self.current_side_chat()?;
        let (text, tone) = chat.display()?;
        let retry = chat.retry_note(ctx, self.cfg.language);
        let text = retry.as_deref().unwrap_or(text);
        let color = if tone == side_chat::Tone::Error {
            self.palette.red
        } else {
            self.palette.faint
        };
        Some(side_chat::placeholder_galley(
            ctx,
            text,
            color,
            self.cfg.font,
            self.cfg.font_size,
            Self::composer_inner_text_width(composer_width),
            self.composer_line_height(),
        ))
    }

    fn paint_side_placeholder(
        &mut self,
        ctx: &Context,
        painter: &egui::Painter,
        galley: Arc<egui::Galley>,
        rect: Rect,
        palette: Palette,
    ) {
        let content_height = galley.size().y;
        let view_height = rect.height().max(1.0);
        let max_scroll = (content_height - view_height).max(0.0);
        let key = self
            .view_session
            .as_deref()
            .or(self.pending_folder.as_deref())
            .unwrap_or_default();
        let Some(chat) = self.side_chats.get_mut(key) else {
            return;
        };
        let running = chat.is_running();
        chat.scroll = chat.scroll.min(max_scroll);
        if max_scroll > 0.0 && !running {
            ctx.input_mut(|input| {
                if input.pointer.hover_pos().is_some_and(|pointer| rect.contains(pointer)) {
                    input.scroll_vertical(&mut chat.scroll, max_scroll);
                }
            });
        }
        let offset = if running { max_scroll } else { chat.scroll };
        // The placeholder is paint-only; progress updates never move the caret.
        Self::paint_placeholder_swap(ctx, painter, rect, Pos2::new(rect.left(), rect.top() - offset), galley);
        // The thumb fades with the shared toggle rather than appearing or vanishing in one frame.
        let thumb_visible = motion::toggle(ctx, Id::unique("side-placeholder-thumb"), max_scroll > 0.0 && !running);
        if thumb_visible > 0.0 {
            let track = Rect::from_min_size(Pos2::new(rect.right() + 5.0, rect.top()), Vec2::new(3.0, view_height));
            let thumb_height =
                (view_height / content_height.max(1.0) * view_height).clamp(view_height.min(18.0), view_height);
            // While the thumb fades out the text may no longer overflow: with no scroll range it
            // rests at the top instead of dividing by zero.
            let position = if max_scroll > 0.0 {
                (offset / max_scroll).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let thumb_top = track.top() + position * (track.height() - thumb_height).max(0.0);
            painter.rect_filled(
                Rect::from_min_size(
                    Pos2::new(track.left(), thumb_top),
                    Vec2::new(track.width(), thumb_height),
                ),
                1.5,
                palette.faint.gamma_multiply(thumb_visible),
            );
        }
    }

    /// Use a single entrance clock so frequent progress edits can't restart the fade at zero.
    fn paint_placeholder_swap(
        ctx: &Context,
        painter: &egui::Painter,
        clip: Rect,
        origin: Pos2,
        galley: Arc<egui::Galley>,
    ) {
        let now = ctx.input(|input| input.time);
        let motion_on = motion::enabled(ctx);
        let (previous, changed) = ctx.data_mut(|data| {
            let swap = data.get_temp_mut_or_default::<PlaceholderSwap>(Id::unique("composer-placeholder"));
            if swap
                .galley
                .as_ref()
                .is_none_or(|old| !Arc::ptr_eq(old, &galley) && old.text() != galley.text())
            {
                swap.previous = swap.galley.take();
                swap.changed = now;
            }
            if swap.galley.as_ref().is_none_or(|old| !Arc::ptr_eq(old, &galley)) {
                swap.galley = Some(Arc::clone(&galley));
            }
            // Drop the dissolved value once its clock has run out (or at once with motion off).
            if swap.previous.is_some() && (!motion_on || now - swap.changed >= f64::from(motion::ENTER_SECONDS)) {
                swap.previous = None;
            }
            (swap.previous.clone(), swap.changed)
        });
        let t = if motion_on {
            motion::ease(((now - changed) / f64::from(motion::ENTER_SECONDS)).clamp(0.0, 1.0) as f32)
        } else {
            1.0
        };
        // A wording change is not a `motion` transition, so nothing else would wake egui while
        // the previous stand-in dissolves.
        if previous.is_some() && t < 1.0 {
            ctx.request_repaint();
        }
        let mut faded = painter.with_clip_rect(clip);
        if let Some(previous) = previous {
            faded.set_opacity(1.0 - t);
            faded.galley(origin, previous, Color32::PLACEHOLDER);
        }
        faded.set_opacity(t);
        faded.galley(origin, galley, Color32::PLACEHOLDER);
    }

    /// Whether a finished Side Chat is currently painted as the placeholder.
    fn expanded_side_final(&self) -> bool {
        self.composer.is_empty() && self.current_side_chat().is_some_and(side_chat::Chat::is_final)
    }

    fn composer_layout(&self, ctx: &Context, main: Rect, width: f32, outbox: f32) -> ComposerLayout {
        let tray = self.attachment_tray_layout(ctx, width);
        let expanded = self.expanded_side_final() && (!self.view_new || self.has_usable_model());
        let (tray_height, text_limit) = composer_budget(
            main.height(),
            HEADER_HEIGHT + if self.view_new { 60.0 } else { 0.0 },
            outbox,
            tray.height,
            self.composer_line_height(),
            expanded,
        );
        let line_h = self.composer_line_height();
        let placeholder = self.composer.is_empty().then(|| self.placeholder(ctx, width));
        let height = if let Some((_, galley)) = &placeholder {
            galley.size().y
        } else {
            layout_text(
                ctx,
                &self.composer,
                FontId::new(self.cfg.font_size, reading_family(self.cfg.font)),
                self.palette.ink,
                Self::composer_inner_text_width(width),
                Some(line_h),
            )
            .size()
            .y
        };
        ComposerLayout {
            tray,
            tray_height,
            text_height: height.clamp(line_h, text_limit.max(line_h)),
            placeholder,
        }
    }

    /// Animate the clip, not the scroll area's viewport or the text's wrap width.
    fn animated_composer(ctx: &Context, layout: &ComposerLayout) -> (f32, f32) {
        (
            motion::scalar_with(
                ctx,
                Id::unique("composer-height"),
                layout.height(),
                motion::CALM_SECONDS,
            ),
            motion::scalar_with(
                ctx,
                Id::unique("composer-tray-space"),
                layout.attachment_space(),
                motion::CALM_SECONDS,
            ),
        )
    }

    fn file_chip_small(file: &attachments::PendingFile, language: Language) -> String {
        let size = attachments::file_size_text(file.size);
        match &file.content {
            attachments::PendingFileContent::Text(_) => {
                format!("{} · {size}", t(language, "Contents", "文本内容"))
            }
            attachments::PendingFileContent::Path(_) => {
                let label = t(language, "Local file", "本地文件");
                let extension = file
                    .name
                    .rsplit_once('.')
                    .map(|(_, extension)| extension)
                    .filter(|extension| {
                        !extension.is_empty()
                            && extension.len() <= 10
                            && extension.chars().all(|ch| ch.is_ascii_alphanumeric())
                    });
                match extension {
                    Some(extension) => format!("{label} · {} · {size}", extension.to_ascii_uppercase()),
                    None => format!("{label} · {size}"),
                }
            }
        }
    }

    fn attachment_tray_layout(&self, ctx: &Context, width: f32) -> TrayLayout {
        let mut layout = TrayLayout {
            height: 0.0,
            files: Vec::new(),
            images: Vec::new(),
        };
        if self.composer_attachments.is_empty() {
            return layout;
        }
        // The composer's content box: border (1) + left padding (16) + right padding (10).
        let overhang = if self
            .composer_attachments
            .iter()
            .any(|item| matches!(item.kind, attachments::PendingKind::Image(_)))
        {
            REMOVE_OVERHANG
        } else {
            0.0
        };
        let inner_width = (width - 28.0 - COMPOSER_SCROLL_GUTTER - overhang).max(1.0);
        let name_font = FontId::new(12.5, fonts::regular());
        let small_font = FontId::new(11.0, fonts::regular());
        let mut x = 0.0;
        let mut y = overhang;
        let mut row_height = 0.0_f32;
        let mut place = |size: Vec2| {
            if x > 0.0 && x + size.x > inner_width {
                x = 0.0;
                y += row_height + 8.0;
                row_height = 0.0;
            }
            let rect = Rect::from_min_size(Pos2::new(x, y), size);
            x += size.x + 8.0;
            row_height = row_height.max(size.y);
            rect
        };
        for attachment in &self.composer_attachments {
            let id = attachment.id;
            let small = match &attachment.kind {
                attachments::PendingKind::Image(image) => {
                    layout.images.push(TrayImageItem {
                        id,
                        rect: place(thumbnail_size(image.texture.size_vec2(), inner_width)),
                        texture: image.texture.id(),
                        texture_size: image.texture.size_vec2(),
                    });
                    continue;
                }
                attachments::PendingKind::File(file) => {
                    let small = Self::file_chip_small(file, self.cfg.language);
                    if let attachments::PendingFileContent::Path(path) = &file.content {
                        let preview = self.file_thumbnails.preview(ctx, path);
                        let width = TRAY_FILE_CARD_WIDTH.min(inner_width);
                        let height =
                            TRAY_FILE_CARD_CAPTION + if preview.is_some() { TRAY_FILE_CARD_PREVIEW } else { 0.0 };
                        let room = (width - 86.0).max(0.0);
                        layout.files.push(TrayFileItem {
                            id,
                            rect: place(Vec2::new(width, height)),
                            name: widgets::truncated_line(ctx, &file.name, name_font.clone(), self.palette.ink, room),
                            small: Some(widgets::truncated_line(
                                ctx,
                                &small,
                                small_font.clone(),
                                self.palette.muted,
                                room,
                            )),
                            card: true,
                            preview,
                        });
                        continue;
                    }
                    small
                }
                attachments::PendingKind::Audio(audio) => format!(
                    "{} · {} · {}",
                    t(self.cfg.language, "Audio", "音频"),
                    audio.extension.to_ascii_uppercase(),
                    attachments::file_size_text(audio.size)
                ),
                attachments::PendingKind::ReturnedImage { missing, .. } => if *missing {
                    t(self.cfg.language, "Unavailable", "不可用")
                } else {
                    t(self.cfg.language, "Loading…", "加载中…")
                }
                .to_owned(),
            };
            // Reserve the same icon, gaps and remove target as draw_attachment_tray.
            // Drop secondary metadata first; neither line can cover the remove button.
            let limit = inner_width.min(260.0);
            let fixed = 10.0 + 16.0 + 6.0 + 6.0 + 20.0 + 4.0;
            let small = line(ctx, &small, small_font.clone(), self.palette.muted);
            let small = (fixed + small.size().x + 46.0 <= limit).then_some(small);
            let detail = small.as_ref().map_or(0.0, |g| g.size().x + 6.0);
            let available = limit - fixed - detail;
            let name = widgets::truncated_line(
                ctx,
                if available >= 16.0 {
                    attachment.display_name()
                } else {
                    ""
                },
                name_font.clone(),
                self.palette.soft,
                available,
            );
            let width = (fixed + name.size().x + detail).max(110.0).min(limit);
            layout.files.push(TrayFileItem {
                id,
                rect: place(Vec2::new(width, 32.0)),
                name,
                small,
                card: false,
                preview: None,
            });
        }
        layout.height = y + row_height;
        align_tray_rows(&mut layout.files, &mut layout.images);
        layout
    }

    /// Setup pages use the centered block described by the measured stylesheet.
    fn draw_setup_welcome(&mut self, ui: &mut Ui, main_rect: Rect, settled_width: f32) {
        self.welcome_picker = None;
        let palette = self.palette;
        let language = self.cfg.language;
        let ctx = ui.ctx().clone();
        let entrance = motion::Entrance::calm(Id::unique("welcome-enter"));
        let previous_opacity = ui.opacity();
        let layer = ui.layer_id();
        let mark = motion::mark(&ctx, layer);
        ui.multiply_opacity(entrance.opacity(&ctx));
        let center_x = main_rect.center().x;
        let content_w = Self::dock_width(main_rect.width());

        // Size to the usable pane when the menu/workbench consumes the rest of the window.
        let title_size = (main_rect.width() * 0.024).clamp(24.0, 32.0);
        let title_line = title_size * 1.25;
        let lede_line = 14.0 * BODY_LINE;
        let note_line = 12.0 * BODY_LINE;
        let setup_w = content_w.min(520.0);
        let tile_gap = 10.0;
        let tiles = [
            (
                "chatgpt",
                "ChatGPT",
                t(language, "Use Your ChatGPT Plan", "使用你的 ChatGPT 套餐"),
            ),
            (
                "more",
                t(language, "More Services", "更多服务"),
                t(language, "Copilot, Custom API, …", "Copilot、自定义 API 等"),
            ),
        ];
        // The same icon and chevron gutters used by setup_tile must leave enough room for
        // both lines. Use the actual language and fonts, not a window-width breakpoint.
        let min_tile_width = tiles
            .iter()
            .map(|&(_, title, detail)| {
                let title = widgets::line(
                    &ctx,
                    title,
                    FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
                    palette.ink,
                );
                let detail = widgets::line(&ctx, detail, FontId::new(12.0, fonts::regular()), palette.muted);
                title.size().x.max(detail.size().x) + SETUP_TILE_GUTTERS
            })
            .fold(0.0, f32::max);
        let single_column = setup_w < 2.0 * min_tile_width + tile_gap;
        let tile_w = if single_column {
            setup_w
        } else {
            (setup_w - tile_gap) * 0.5
        };
        let tile_rows = if single_column { 2.0 } else { 1.0 };
        let lede = layout_text(
            &ctx,
            t(
                language,
                "Pick the service you have an account with to start.",
                "选择你已有账号的服务开始使用。",
            ),
            FontId::new(14.0, fonts::regular()),
            palette.soft,
            setup_w,
            Some(lede_line),
        );
        let note = layout_text(
            &ctx,
            t(
                language,
                "Barehand talks to the service directly, with your own account or key.",
                "Barehand 直接连接服务，使用你自己的账号或密钥。",
            ),
            FontId::new(12.0, fonts::regular()),
            palette.faint,
            setup_w,
            Some(note_line),
        );
        let measure_dock_w = Self::dock_width(settled_width);
        let composer = self.composer_layout(&ctx, main_rect, measure_dock_w, 0.0);
        let (composer_h, composer_tray) = Self::animated_composer(&ctx, &composer);
        let hint_h = 24.0;
        let dock_h = composer_h + hint_h + 18.0;
        let layout = setup_layout(
            main_rect.height() - HEADER_HEIGHT - dock_h,
            content_w,
            title_line + lede.size().y + note.size().y + tile_gap * (tile_rows - 1.0),
            tile_rows,
        );
        let tile_h = layout.tile_height;
        let tiles_h = tile_h * tile_rows + tile_gap * (tile_rows - 1.0);
        let log_h = layout.height;
        let (body_rect, composer_top) = welcome_regions(main_rect, HEADER_HEIGHT, log_h, dock_h);
        let mut body = ui.new_child(egui::UiBuilder::new().max_rect(body_rect));
        body.set_clip_rect(body_rect.intersect(ui.clip_rect()));
        egui::ScrollArea::vertical()
            .id_salt("setup-welcome-body")
            .auto_shrink([false, false])
            .min_scrolled_height(0.0)
            .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
            .show(&mut body, |ui| {
                let top = ui.cursor().top();
                ui.allocate_space(Vec2::new(body_rect.width(), log_h));
                let painter = ui.painter().clone();
                let brand_top = top + layout.top;
                let brand_w = layout.brand_height * LOCKUP_ASPECT;
                let brand_rect = Rect::from_min_size(
                    Pos2::new(center_x - brand_w * 0.5, brand_top),
                    Vec2::new(brand_w, layout.brand_height),
                );
                if brand_w > 0.0
                    && let Some(texture) = self.brand.lockup(&ctx, self.dark, brand_w)
                {
                    painter.add(egui::Shape::image(
                        texture.id(),
                        brand_rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    ));
                }
                let title_top = brand_rect.bottom() + layout.brand_gap;
                let title_galley = layout_text_tracking(
                    &ctx,
                    t(language, "Welcome to Barehand", "欢迎使用 Barehand"),
                    FontId::new(title_size, fonts::named(fonts::SEMIBOLD)),
                    palette.ink,
                    f32::INFINITY,
                    Some(title_line),
                    -0.7,
                );
                paint_galley(
                    &painter,
                    Pos2::new(center_x - title_galley.size().x * 0.5, title_top),
                    title_galley,
                );

                let setup_top = title_top + title_line + layout.title_gap;
                let setup_x = center_x - setup_w * 0.5;
                let tiles_top = setup_top + lede.size().y + layout.tile_gap;
                paint_galley(&painter, Pos2::new(center_x - lede.size().x * 0.5, setup_top), lede);
                for (index, (id, name, detail)) in tiles.into_iter().enumerate() {
                    let (col, row) = if single_column {
                        (0, index)
                    } else {
                        (index % 2, index / 2)
                    };
                    let rect = Rect::from_min_size(
                        Pos2::new(
                            setup_x + col as f32 * (tile_w + tile_gap),
                            tiles_top + row as f32 * (tile_h + tile_gap),
                        ),
                        Vec2::new(tile_w, tile_h),
                    );
                    if self.setup_tile(ui, &ctx, rect, id, name, detail) {
                        self.pending_service = Some(id);
                    }
                }
                let note_top = tiles_top + tiles_h + layout.tile_gap;
                paint_galley(&painter, Pos2::new(center_x - note.size().x * 0.5, note_top), note);
            });
        self.draw_composer(
            ui,
            Rect::from_min_size(
                Pos2::new(center_x - content_w * 0.5, composer_top),
                Vec2::new(content_w, composer_h),
            ),
            composer,
            composer_tray,
        );
        entrance.settle(&ctx, layer, mark, Vec2::new(0.0, motion::RISE_FROM));
        ui.set_opacity(previous_opacity);
    }

    fn draw_welcome_project_chip(&mut self, ui: &mut Ui, chip_top: f32, center_x: f32, content_w: f32) {
        let ctx = ui.ctx().clone();
        let painter = ui.painter().clone();
        let palette = self.palette;
        let language = self.cfg.language;
        let chip_height = 34.5;
        let current = self.pending_label();
        let small_font = FontId::new(14.5, fonts::regular());
        let bold_font = FontId::new(14.5, fonts::named(fonts::SEMIBOLD));
        let pad = 14.0;
        let folder_width = 16.0;
        let gap = 8.0;
        let chevron_width = 13.0;
        let fixed = 2.0 * pad + folder_width + gap + 8.0 + chevron_width;
        let prefix_galley = current
            .map(|_| {
                line(
                    &ctx,
                    t(language, "Work in", "在以下位置工作"),
                    small_font,
                    palette.muted,
                )
            })
            .filter(|g| fixed + g.size().x + 5.0 + 64.0 <= content_w);
        let prefix_width = prefix_galley
            .as_ref()
            .map(|galley| galley.size().x + 5.0)
            .unwrap_or(0.0);
        let max_label = (content_w * 0.55)
            .clamp(80.0, 220.0)
            .min((content_w - fixed - prefix_width).max(0.0));
        let label = current.unwrap_or(t(language, "Conversation", "对话"));
        let name_galley = widgets::truncated_line(&ctx, label, bold_font, palette.ink, max_label);
        let content_width = fixed + prefix_width + name_galley.size().x;
        let chip_width = content_width.max(96.0);
        let chip_rect = Rect::from_min_size(
            Pos2::new(center_x - chip_width * 0.5, chip_top),
            Vec2::new(chip_width, chip_height),
        );
        let chip = ui.interact(chip_rect, Id::unique("welcome-project-chip"), Sense::click());
        widgets::disclosure_info(&chip, label, self.welcome_picker.is_some());
        self.toast_obstacle = chip_rect.intersect(ui.clip_rect());
        let hover = motion::hover(&ctx, chip.id.with("hover"), chip.hovered() || chip.has_focus());
        let press = motion::hover(&ctx, chip.id.with("press"), chip.is_pointer_button_down_on());
        let chip_radius = barehand_ui::theme::control_radius(chip_height);
        let pill = Rect::from_center_size(chip_rect.center(), chip_rect.size() * (1.0 - 0.02 * press));
        painter.rect_filled(pill, chip_radius, palette.raised_state(hover, press));
        painter.rect_stroke(pill, chip_radius, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
        self.icons.paint(
            &ctx,
            &painter,
            "folder",
            Rect::from_center_size(
                Pos2::new(chip_rect.left() + pad + folder_width * 0.5, chip_rect.center().y),
                Vec2::splat(folder_width),
            ),
            palette.soft,
        );
        let mut x = chip_rect.left() + pad + folder_width + gap;
        if let Some(galley) = prefix_galley {
            widgets::paint_galley_text_band_centered(&painter, x, chip_rect.center().y, galley);
            x += prefix_width;
        }
        painter.galley(
            barehand_ui::widgets::text_band_centered_top(&name_galley, x, chip_rect.center().y),
            name_galley,
            Color32::PLACEHOLDER,
        );
        self.icons.paint(
            &ctx,
            &painter,
            "down",
            Rect::from_center_size(
                Pos2::new(chip_rect.right() - pad - chevron_width * 0.5, chip_rect.center().y),
                Vec2::splat(chevron_width),
            ),
            palette.faint,
        );
        widgets::focus_ring(
            ui,
            chip.id,
            pill.expand(2.0),
            chip_radius + 2.0,
            chip.has_focus(),
            palette,
        );
        if chip.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            if self.welcome_picker.is_some() {
                self.welcome_picker = None;
                self.focus_composer = true;
            } else {
                let mut state = welcome_picker::State::default();
                state.focus = true;
                state.just_opened = true;
                self.welcome_picker = Some(state);
                self.focus_composer = false;
                self.dismiss_model_picker();
            }
        }
        let outcome = if self.welcome_picker.is_some() && !self.any_modal() {
            self.refresh_project_availability(&ctx);
            if let Some(state) = self.welcome_picker.as_mut() {
                state.update_catalogue(
                    &self.cfg.projects,
                    self.project_availability.value.as_deref(),
                    language,
                    &self.ui_state,
                );
                welcome_picker::show(
                    &ctx,
                    chip_rect,
                    self.pending_folder.as_deref(),
                    state,
                    &mut self.icons,
                    palette,
                )
            } else {
                welcome_picker::Outcome::None
            }
        } else {
            welcome_picker::Outcome::None
        };
        match outcome {
            welcome_picker::Outcome::None => {}
            welcome_picker::Outcome::Close => {
                self.welcome_picker = None;
                self.focus_composer = true;
            }
            welcome_picker::Outcome::Pick(choice) => {
                self.welcome_picker = None;
                match choice {
                    welcome_picker::Choice::Conversation => self.new_conversation(),
                    welcome_picker::Choice::Project(path) => {
                        self.new_conversation_in_project(&path);
                    }
                    welcome_picker::Choice::AddProject => {
                        self.start_picked_project = true;
                        self.pick_project_folder_requested = true;
                    }
                }
            }
        }
    }

    /// The state after at least one model is usable.
    fn draw_ready_welcome(&mut self, ui: &mut Ui, main_rect: Rect, settled_width: f32) {
        let ctx = ui.ctx().clone();
        let entrance = motion::Entrance::calm(Id::unique("welcome-enter"));
        let previous_opacity = ui.opacity();
        let layer = ui.layer_id();
        let mark = motion::mark(&ctx, layer);
        ui.multiply_opacity(entrance.opacity(&ctx));
        if self.any_modal() {
            self.welcome_picker = None;
        }
        let center_x = main_rect.center().x;
        let content_w = Self::dock_width(main_rect.width());
        let brand_w = (content_w * 0.7).min(300.0);
        let brand_img_h = brand_w / LOCKUP_ASPECT;
        let brand_box_h = brand_img_h + 5.05;
        let tagline_w = (content_w * 0.9).min(390.0);
        let tagline_img_h = tagline_w / TAGLINE_ASPECT;
        let welcome_h = 24.0 + brand_box_h + 22.0 + tagline_img_h + 22.0 + 34.5;
        let log_h = 20.0 + welcome_h + 24.0;
        let measure_dock_w = Self::dock_width(settled_width);
        let composer = self.composer_layout(&ctx, main_rect, measure_dock_w, 0.0);
        let (composer_h, composer_tray) = Self::animated_composer(&ctx, &composer);
        let dock_h = composer_h + 24.0 + 18.0;
        let (body_rect, composer_top) = welcome_regions(main_rect, HEADER_HEIGHT, log_h, dock_h);
        let painter = ui.painter().with_clip_rect(body_rect.intersect(ui.clip_rect()));
        let (brand, tagline, chip_top) = welcome_art_regions(body_rect, brand_w, tagline_w);
        // Fade the lockup before it loses its layout slot to the rising composer.
        let art_chip_top = (body_rect.bottom() - 24.0 - 34.5).max(body_rect.top());
        let art_bottom = (art_chip_top - 22.0).max(body_rect.top());
        let art_available = (art_bottom - body_rect.top() - 12.0).max(0.0);
        let full_art_height = brand_w / LOCKUP_ASPECT + 5.05 + 22.0 + tagline_w / TAGLINE_ASPECT;
        let brand_alpha = brand.map_or(0.0, |_| {
            motion::smoothstep((art_available - full_art_height * 0.72) / (full_art_height * 0.12).max(1.0))
        });
        let tagline_alpha = tagline.map_or(0.0, |_| motion::smoothstep((art_available - 24.0) / 24.0));
        if let Some(rect) = brand
            && let Some(texture) = self.brand.lockup(&ctx, self.dark, rect.width())
        {
            painter.add(egui::Shape::image(
                texture.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::from_white_alpha((brand_alpha * 255.0).round() as u8),
            ));
        }
        if let Some(rect) = tagline
            && let Some(texture) = self.brand.tagline(&ctx, rect.width())
        {
            painter.add(egui::Shape::image(
                texture.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::from_white_alpha((tagline_alpha * 255.0).round() as u8),
            ));
        }
        // The project selector remains usable when decorative artwork yields to a long draft.
        let mut body = ui.new_child(egui::UiBuilder::new().max_rect(body_rect));
        body.set_clip_rect(body_rect.intersect(ui.clip_rect()));
        self.draw_welcome_project_chip(&mut body, chip_top, center_x, content_w);
        self.draw_composer(
            ui,
            Rect::from_min_size(
                Pos2::new(center_x - content_w * 0.5, composer_top),
                Vec2::new(content_w, composer_h),
            ),
            composer,
            composer_tray,
        );
        entrance.settle(&ctx, layer, mark, Vec2::new(0.0, motion::RISE_FROM));
        ui.set_opacity(previous_opacity);
    }

    fn setup_tile(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        rect: Rect,
        id: &'static str,
        name: &'static str,
        detail: &'static str,
    ) -> bool {
        let palette = self.palette;
        let painter = ui.painter().clone();
        let response = ui.interact(rect, Id::unique(("setup-tile", id)), Sense::click());
        let hover = motion::hover(
            ctx,
            response.id.with("hover"),
            response.hovered() || response.has_focus(),
        );
        let fill = palette.raised;
        let border = palette.hair.lerp_to_gamma(mix(palette.ink, palette.bg, 0.22), hover);
        let visual = rect.translate(Vec2::new(0.0, -hover));
        painter.add(
            egui::epaint::RectShape::filled(
                visual.translate(Vec2::new(0.0, 4.0)),
                14.0,
                Color32::from_black_alpha((24.0 * hover).round() as u8),
            )
            .with_blur_width(20.0),
        );
        card(&painter, visual, 14.0, fill, border);
        let mark_rect = Rect::from_min_size(
            Pos2::new(visual.left() + 15.0, visual.center().y - 14.0),
            Vec2::new(28.0, 28.0),
        );
        if id == "more" {
            self.icons
                .paint(ctx, &painter, "plus", centered_square(mark_rect, 20.0), palette.muted);
        } else if id == "anthropic" {
            self.icons.paint_mark(
                ctx,
                &painter,
                "claude",
                centered_square(mark_rect, 24.0),
                Color32::from_rgb(0xd9, 0x77, 0x57),
            );
        } else {
            self.icons
                .paint_mark(ctx, &painter, "openai", centered_square(mark_rect, 24.0), palette.ink);
        }
        let words_x = visual.left() + SETUP_TILE_LEADING;
        let chevron_w = 15.0;
        let words_w = (visual.width() - SETUP_TILE_GUTTERS).max(1.0);
        let b_line = 14.0 * BODY_LINE;
        let span_line = 12.0 * BODY_LINE;
        let text_top = visual.center().y - (b_line + 2.0 + span_line) * 0.5;
        paint_galley(
            &painter,
            Pos2::new(words_x, text_top),
            layout_text(
                ctx,
                name,
                FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
                palette.ink,
                words_w,
                Some(b_line),
            ),
        );
        let detail = widgets::truncated_line(ctx, detail, FontId::new(12.0, fonts::regular()), palette.muted, words_w);
        widgets::paint_galley_text_band_centered(
            &painter.with_clip_rect(visual.intersect(ui.clip_rect())),
            words_x,
            text_top + b_line + 2.0 + span_line * 0.5,
            detail,
        );
        self.icons.paint(
            ctx,
            &painter,
            "chev",
            centered_square(
                Rect::from_min_size(
                    Pos2::new(
                        visual.right() - 1.0 - 14.0 - chevron_w,
                        visual.center().y - chevron_w * 0.5,
                    ),
                    Vec2::new(chevron_w, chevron_w),
                ),
                15.0,
            ),
            palette.faint,
        );
        let clicked = response.clicked();
        response.on_hover_cursor(CursorIcon::PointingHand);
        clicked
    }

    // Composer

    fn draw_session(&mut self, ui: &mut Ui, main_rect: Rect, settled_width: f32) {
        let palette = self.palette;
        let ctx = ui.ctx().clone();
        let height = main_rect.height();
        let measure_dock_w = Self::dock_width(settled_width);
        let (dock_x, dock_w) = session_slide_dock(main_rect, measure_dock_w, self.slide_in_flight);
        // Wrap once at the destination. Interpolate one shared inset rather than
        // centering the new wrap width in the still-moving viewport on frame one.
        let settled_column = conversation::log_column(settled_width, settled_width);
        let content_w = self
            .conversation_ui
            .wrap_width(&ctx, settled_column.content_width)
            .min(dock_w);
        if self.slide_in_flight && !self.log_was_sliding {
            self.log_column_from = self.log_column_now;
        }
        self.log_was_sliding = self.slide_in_flight;
        let (from_left, from_viewport) = self.log_column_from;
        let span = settled_width - from_viewport;
        let dock_x = if self.slide_in_flight && from_viewport > 0.0 && span.abs() > 0.5 {
            let travelled = ((main_rect.width() - from_viewport) / span).clamp(0.0, 1.0);
            let left = from_left + (settled_column.left - from_left) * travelled;
            main_rect.left() + left - (dock_w - content_w) * 0.5
        } else {
            dock_x
        };
        let waiting = self
            .view_session
            .as_deref()
            .and_then(|id| self.waiting.get(id))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let outbox_target = if waiting.is_empty() {
            0.0
        } else {
            outbox::height(&ctx, measure_dock_w, waiting, &self.waiting_expanded, self.cfg.language).min(height * 0.30)
        };
        // The queue and its gap share one clock so the first row is never hidden by a full gap.
        let outbox_h = motion::scalar_with(&ctx, Id::unique("outbox-height"), outbox_target, motion::CALM_SECONDS);
        let outbox_presence = motion::fraction_with(
            &ctx,
            Id::unique("outbox-presence"),
            if waiting.is_empty() { 0.0 } else { 1.0 },
            motion::CALM_SECONDS,
        );
        let outbox_gap = OUTBOX_GAP * outbox_presence;
        let composer = self.composer_layout(&ctx, main_rect, measure_dock_w, outbox_h + outbox_gap);
        let (composer_height, composer_tray) = Self::animated_composer(&ctx, &composer);
        let dock_h = outbox_h + outbox_gap + composer_height + 24.0 + 18.0;
        let dock_top = main_rect.bottom() - dock_h;
        let dock_rect = Rect::from_min_size(Pos2::new(dock_x, dock_top), Vec2::new(dock_w, dock_h));
        let mut show_back_to_latest = false;
        // The log continues behind the dock. Its bottom spacer keeps the settled
        // view above both the composer and the waiting list.
        let log_bottom = main_rect.bottom();
        let log_rect = Rect::from_min_max(
            Pos2::new(main_rect.left(), (HEADER_HEIGHT - widgets::EDGE_FADE).max(0.0)),
            Pos2::new(main_rect.right(), log_bottom),
        );
        let mut log_marks = None;
        let mut back_to_latest_remaining = 0.0_f32;
        let mut back_to_latest_viewport = 0.0_f32;
        let flight_id = self
            .view_session
            .as_ref()
            .map(|session_id| Id::unique(("back-to-latest-flight", session_id.as_str())));
        if self.view_session.is_some() {
            self.refresh_view_paths();
            let paths = std::mem::take(&mut self.view_paths);
            let session_id = paths.id.as_str();
            // Continue independently of TextEdit::changed: a long scan spans
            // many paints after the last keystroke. Never aim at stale rows.
            self.find.set_language(self.cfg.language);
            if self.find.open && refresh_find_snapshot(&mut self.find, &mut self.find_source, &self.view_items) {
                ctx.request_repaint();
            }
            // The log paints behind the dock and rail. Route input before the larger
            // ScrollArea consumes it, including momentum frames and end stops.
            let rail = timeline::viewport(log_rect, dock_top, self.timeline_cache.prepare(&self.view_items).len());
            let covered = |pos| dock_rect.contains(pos) || rail.contains(pos);
            let on_log = |pos| log_rect.contains(pos) && pointer_owns_main_layer(&ctx, pos);
            let (pointer, click) =
                ctx.input(|input| (input.pointer.latest_pos(), conversation::secondary_click(input)));
            let menu_anchor =
                click.filter(|&pos| pos.y >= main_rect.top() + HEADER_HEIGHT && !covered(pos) && on_log(pos));
            let covered = pointer.is_some_and(covered);
            let over_log = !covered && pointer.is_some_and(on_log);
            self.pointer_over_log = over_log;
            self.cancel_reading_anchors_for_input(&ctx, over_log, session_id);
            // A timeline or find jump owns the offset while it travels: one eased, clamped aim
            // recomputed from the last layout, applied before the scroll area is built.
            let jump_viewport = self.conversation_viewport.unwrap_or(log_rect);
            let jump_max_offset = (self.conversation_content_height - jump_viewport.height()).max(0.0);
            let jump_offset = self.reading_jump_offset(&ctx, session_id, jump_viewport, jump_max_offset);
            let reading_active = self.reading_jump.is_some() || self.finish_anchor.is_some();
            let base_id = Id::unique(("conversation", session_id));
            let scroll_to_bottom = self.conversation_scroll_to_bottom;
            let scroll_override = self.conversation_scroll_override.take();
            let log_layer = ui.layer_id();
            let flight_stage = flight_id.and_then(|id| motion::departure_progress(&ctx, id));
            let log_mark = motion::mark(&ctx, log_layer);
            ui.scope_builder(
                egui::UiBuilder::new()
                    // A menubar or header changing its widget count must not
                    // change the identity of this session's scroll container.
                    .scope_id(base_id.with("viewport"))
                    .max_rect(log_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
                    ui.set_clip_rect(log_rect.intersect(ui.clip_rect()));
                    if let Some(stage) = flight_stage {
                        // The replacement stays invisible while the old viewport is still
                        // sinking out; only the arrival stage brings it back.
                        ui.multiply_opacity(if stage.leaving < 1.0 { 0.0 } else { stage.arriving });
                    }
                    conversation::install_log_scroll_style(ui);
                    if self.workbench.open && main_rect.right() < ui.ctx().content_rect().right() {
                        let scroll = &mut ui.spacing_mut().scroll;
                        scroll.bar_outer_margin = scroll.bar_outer_margin.max(SPLITTER_HALF_WIDTH);
                    }
                    let pointer_on_log =
                        over_log && ctx.input(|input| input.pointer.primary_down() || input.pointer.primary_released());
                    // Pin the offset only on the click frame. A fold then pushes later content
                    // down without interfering with scrollbar or text-selection drags.
                    let pin_offset = pointer_on_log && !ctx.input(|input| input.pointer.is_decidedly_dragging());
                    let mut scroll_area = egui::ScrollArea::vertical()
                        .id_salt(("conversation-log", session_id))
                        .scroll_source(conversation_scroll_source(covered))
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                        .stick_to_bottom(!pointer_on_log && !reading_active);
                    if scroll_to_bottom {
                        // An explicit go-to-latest re-arms follow; live rows then stick on their own.
                        scroll_area = scroll_area.rearm_stick_to_end();
                    }
                    if let Some(offset) = jump_offset
                        .or(scroll_override)
                        .or_else(|| pin_offset.then_some(self.conversation_scroll_offset))
                    {
                        scroll_area = scroll_area.vertical_scroll_offset(offset);
                    }
                    let scroll_output = scroll_area.show(ui, |ui| {
                        let viewport = ui.available_width();
                        let left = dock_rect.center().x - ui.cursor().left() - content_w * 0.5;
                        self.log_column_now = (left, viewport);
                        // 20px log padding plus the 14px the log extends under the header
                        // fade, so unscrolled content keeps its position.
                        ui.add_space(20.0 + widgets::EDGE_FADE);
                        ui.horizontal(|ui| {
                            ui.add_space(left);
                            ui.vertical(|ui| {
                                ui.set_width(content_w);
                                self.conversation_ui.note_items_revision(self.view_items_revision);
                                let find = self.find.hit().filter(|_| self.find.open);
                                if let Some((current, ordinal)) = find
                                    && (self.find.last_revealed != Some((current, ordinal))
                                        || self.find.scroll_to.is_some())
                                {
                                    conversation::reveal_find_target(
                                        &self.view_items,
                                        current,
                                        &mut self.conversation_ui,
                                    );
                                    self.find.last_revealed = Some((current, ordinal));
                                }
                                let find = find.map(|(target, ordinal)| (&self.find.compiled, target, ordinal));
                                let live = self.live.get(session_id).map(|turn| self.history.displayed(turn));
                                // The optimistic user timestamp and the reply count can both change
                                // when the journal catches up. Never publish a preview under either.
                                self.attachment_images.defer_reply_reads = self.history.busy
                                    || self.history.dirty
                                    || !self.history.optimistic.is_empty()
                                    || self.rewinding.is_some();
                                ui.multiply_opacity(motion::Entrance::swift(base_id.with("arrive")).opacity(&ctx));
                                let actions = conversation::render(
                                    ui,
                                    conversation::LogView {
                                        items: &self.view_items,
                                        live,
                                        width: content_w,
                                        menu_anchor,
                                        style: conversation::LogStyle {
                                            palette,
                                            language: self.cfg.language,
                                            font: self.cfg.font,
                                            font_size: self.cfg.font_size,
                                            density: self.cfg.density,
                                        },
                                        base_id,
                                        images_dir: &paths.images,
                                        link_base: paths.cwd.as_deref(),
                                        find,
                                    },
                                    &mut self.conversation_ui,
                                    &mut self.icons,
                                    &mut self.attachment_images,
                                );
                                if let Some(menu) = actions.menu {
                                    let ctx = ui.ctx().clone();
                                    self.show_context_menu(&ctx, menu);
                                }
                                if let Some(open) = actions.open_image {
                                    self.image_viewer = Some(image_viewer::ImageViewer::open_session(
                                        &paths.images,
                                        open.images,
                                        open.index,
                                    ));
                                }
                                if let Some(request) = actions.rewind {
                                    self.open_rewind(request, &ctx);
                                }
                                if let Some(request) = actions.branch {
                                    self.branch_in_new_chat(&ctx, request);
                                }
                                if let Some(failed_at) = actions.retry {
                                    self.retry_turn(failed_at);
                                }
                                if let Some(image) = actions.open_reply_image {
                                    self.image_viewer = Some(image_viewer::ImageViewer::open_reply(image));
                                }
                                if let Some(path) = actions.open_audio {
                                    self.start_link_action(ui.ctx(), path, false, barehand_platform::system::open_path);
                                }
                                if let Some(path) = actions.open_file {
                                    self.workbench.open_file(path);
                                    ui.ctx().request_repaint();
                                }
                            });
                        });
                        ui.add_space(dock_h + 32.0);
                        if scroll_to_bottom {
                            // Only the log animates jumps. Do not run a second egui scroll animation.
                            ui.scroll_to_cursor_animation(
                                Some(egui::Align::BOTTOM),
                                egui::style::ScrollAnimation::none(),
                            );
                        }
                    });
                    let inner = scroll_output.inner_rect;
                    self.conversation_viewport = Some(inner);
                    self.conversation_content_height = scroll_output.content_size.y;
                    let offset = scroll_output.state.clamped_offset().y;
                    // Pair anchors with the offset used for layout, not the post-wheel offset.
                    // Ignore rubber-band overscroll when recording a reflow target.
                    let layout_offset = scroll_output.layout_offset.y;
                    let overscrolled = scroll_output.state.overscroll().y.abs() > 0.01;
                    let latest_offset = (scroll_output.content_size.y - inner.height()).max(0.0);
                    back_to_latest_viewport = inner.height();
                    back_to_latest_remaining = (latest_offset - offset).max(0.0);
                    if let Some(target) = self.conversation_ui.settle_viewport_reflow(
                        &ctx,
                        content_w,
                        layout_offset,
                        inner.top(),
                        scroll_output.state.is_stuck_to_end().y.then_some(offset),
                        scroll_output.state.user_scrolled() || overscrolled || reading_active,
                    ) {
                        // The reflow pass is discarded and replayed at this offset, so the reader's
                        // row never moves on screen.
                        self.conversation_scroll_override = Some(target);
                    }
                    if !overscrolled {
                        self.resolve_finish_anchor(&ctx, layout_offset);
                    }
                    if rail.is_positive()
                        && let Some(index) =
                            timeline::draw(ui, rail, &self.timeline_cache.all, palette, self.cfg.language, base_id)
                    {
                        self.finish_anchor = None;
                        self.conversation_scroll_override = None;
                        self.start_reading_jump(&ctx, session_id, ReadingJumpKind::Timeline { index });
                        ctx.request_repaint();
                    }
                    show_back_to_latest = !conversation::at_bottom(
                        scroll_output.state.clamped_offset().y,
                        scroll_output.content_size.y,
                        scroll_output.inner_rect.height(),
                    );
                    self.conversation_at_bottom = !show_back_to_latest;
                    self.conversation_scroll_offset = layout_offset;
                },
            );
            self.conversation_scroll_to_bottom = false;
            let log_end = motion::mark(&ctx, log_layer);
            log_marks = Some((log_layer, log_mark..log_end));
            if let Some(stage) = flight_stage
                && stage.leaving >= 1.0
            {
                motion::transform_since(
                    &ctx,
                    log_layer,
                    log_mark,
                    egui::emath::TSTransform::from_translation(Vec2::new(
                        0.0,
                        motion::RISE_FROM * (1.0 - stage.arriving),
                    )),
                );
            }
            if let Some(id) = flight_id {
                motion::paint_departure(&ctx, id, log_layer);
            }
            if self.find.open {
                let width = (log_rect.width() - 32.0).clamp(0.0, 388.0);
                let top_left = Pos2::new(log_rect.right() - 16.0 - width, main_rect.top() + HEADER_HEIGHT + 6.0);
                self.draw_find_bar(&ctx, top_left, width, palette);
            }
            if outbox_h > 0.0 {
                let rect = Rect::from_min_size(Pos2::new(dock_x, dock_top), Vec2::new(dock_w, outbox_h));
                let waiting = self.waiting.get(session_id).map(Vec::as_slice).unwrap_or(&[]);
                outbox::backdrop(ui, rect, outbox_gap, palette);
                let action = outbox::draw(
                    ui,
                    rect,
                    outbox::QueueView {
                        session_id,
                        messages: waiting,
                        can_steer: !waiting.is_empty()
                            && self.workers.contains_key(session_id)
                            && !self.send_prep_for(session_id),
                        expanded: &self.waiting_expanded,
                        images_dir: &paths.images,
                    },
                    &mut self.icons,
                    palette,
                    self.cfg.language,
                    &mut self.attachment_images,
                );
                match action {
                    outbox::OutboxAction::Toggle(id) => {
                        if !self.waiting_expanded.remove(&id) {
                            self.waiting_expanded.insert(id);
                        }
                    }
                    outbox::OutboxAction::TakeBack(id) => {
                        self.take_back_waiting(session_id, id, &ctx);
                    }
                    outbox::OutboxAction::SendNow(id) => {
                        self.send_waiting_now(session_id, id, &ctx);
                    }
                    outbox::OutboxAction::None => {}
                }
            }
            self.view_paths = paths;
        }
        widgets::paint_edge_fades(ui.painter(), log_rect, palette.bg, widgets::EDGE_FADE, 0.0);
        self.draw_composer(
            ui,
            Rect::from_min_size(
                Pos2::new(dock_x, dock_top + outbox_h + outbox_gap),
                Vec2::new(dock_w, composer_height),
            ),
            composer,
            composer_tray,
        );
        self.toast_obstacle.min.y = dock_top;
        if show_back_to_latest {
            let label = t(self.cfg.language, "Back to latest", "回到最新");
            let galley = layout_text(
                &ctx,
                label,
                FontId::new(12.5, fonts::regular()),
                Color32::PLACEHOLDER,
                f32::INFINITY,
                Some(18.5),
            );
            const ARROW: f32 = 16.0;
            let content_width = galley.size().x + 5.0 + ARROW;
            let chip = Vec2::new((content_width + 24.0).max(96.0), 31.0);
            let rect = Rect::from_min_size(
                Pos2::new(
                    dock_x + dock_w * 0.5 - chip.x * 0.5,
                    (dock_top - 10.0 - chip.y).max(HEADER_HEIGHT + 4.0),
                ),
                chip,
            );
            self.toast_obstacle = self.toast_obstacle.union(rect);
            let response = ui
                .interact(rect, Id::unique("back-to-latest-chip"), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
            let arrival = motion::Entrance::swift(Id::unique("back-to-latest"));
            let layer = ui.layer_id();
            let mark = motion::mark(&ctx, layer);
            let mut painter = ui.painter().clone();
            painter.multiply_opacity(arrival.opacity(&ctx));
            let hover = motion::hover(
                &ctx,
                response.id.with("hover"),
                response.hovered() || response.has_focus(),
            );
            let press = motion::hover(&ctx, response.id.with("press"), response.is_pointer_button_down_on());
            let emphasis = hover.max(press);
            let lift = press - hover;
            let painted = rect.translate(Vec2::new(0.0, lift));
            let pill_radius = barehand_ui::theme::control_radius(chip.y);
            // `--shadow`: a soft 24px ambient shadow, not a hard ring. Layered rings fade
            // outward so the edge blends into the page instead of reading as an outline.
            let shadow_steps = 12;
            let shadow_alpha = if self.dark { 26 } else { 12 };
            let shadow_scale = 1.0 + 0.16 * hover - 0.32 * press;
            for step in (1..=shadow_steps).rev() {
                let spread = step as f32;
                let fade = 1.0 - spread / (shadow_steps as f32 + 1.0);
                let alpha = (shadow_alpha as f32 * shadow_scale * fade.powf(1.6))
                    .round()
                    .clamp(0.0, 255.0) as u8;
                if alpha == 0 {
                    continue;
                }
                painter.rect_filled(
                    painted.translate(Vec2::new(0.0, 3.0)).expand(spread),
                    pill_radius + spread,
                    Color32::from_black_alpha(alpha),
                );
            }
            let fill = palette.raised_state(hover, press);
            painter.rect_filled(painted, pill_radius, fill);
            painter.rect_stroke(painted, pill_radius, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            barehand_ui::widgets::label_with_icon(
                &painter,
                &mut self.icons,
                Rect::from_center_size(painted.center(), Vec2::new(content_width, chip.y)),
                galley,
                "arrow-down",
                ARROW,
                palette.soft.lerp_to_gamma(palette.ink, emphasis),
            );
            widgets::focus_ring(
                ui,
                response.id,
                painted.expand(2.0),
                pill_radius + 2.0,
                response.has_focus(),
                palette,
            );
            arrival.settle(&ctx, layer, mark, Vec2::new(0.0, motion::RISE_FROM));
            let end = motion::mark(&ctx, layer);
            motion::remember_slide(
                &ctx,
                Id::unique("back-to-latest-presence"),
                layer,
                mark..end,
                Vec2::new(0.0, motion::RISE_FROM),
                motion::ENTER_SECONDS,
            );
            if response.clicked() {
                let animate = motion::enabled(&ctx);
                let far = back_to_latest_is_a_flight(back_to_latest_remaining, back_to_latest_viewport);
                if animate
                    && !far
                    && let Some(session) = self.view_session.clone()
                {
                    self.finish_anchor = None;
                    self.conversation_scroll_override = None;
                    self.start_reading_jump(
                        &ctx,
                        &session,
                        ReadingJumpKind::Latest {
                            origin: self.conversation_scroll_offset,
                        },
                    );
                } else {
                    if animate
                        && far
                        && let (Some(key), Some((layer, range))) = (flight_id, log_marks)
                    {
                        motion::remember_departure(
                            &ctx,
                            key,
                            layer,
                            range,
                            log_rect,
                            palette.bg,
                            Vec2::new(0.0, motion::SINK_TO),
                        );
                    }
                    self.scroll_conversation_to_latest();
                }
                ctx.request_repaint();
            }
        }
    }

    fn draw_composer(&mut self, ui: &mut Ui, card_rect: Rect, layout: ComposerLayout, tray_space: f32) {
        let (x, width) = (card_rect.left(), card_rect.width());
        let palette = self.palette;
        let language = self.cfg.language;
        let ctx = ui.ctx().clone();
        let painter = ui.painter().clone();
        let text_width = Self::composer_inner_text_width(width);
        let running = self.current_running();
        let modal_open = self.any_modal();
        let drop_highlight = composer_drop_highlight(self.file_drag_active, self.drop_blocked());
        if modal_open {
            // A covering surface dismisses the picker, applying whatever was staged in it.
            self.dismiss_model_picker();
        }
        let input_id = self.composer_input(&ctx);
        // Gaps between controls must not hit selected log text behind the card.
        ui.interact(card_rect, input_id.with("card"), Sense::CLICK);
        let editor_active = !modal_open && !self.model_picker_open;
        let owns_menu = self.context_menu.as_ref().and_then(|menu| menu.editor) == Some(input_id);
        let composer_focused = editor_active && !owns_menu && ctx.memory(|memory| memory.has_focus(input_id));
        let slash_active = self.slash.is_active() && composer_focused;
        let mention_active = !slash_active && self.mention.is_active() && composer_focused;
        if slash_active || mention_active {
            use egui::Key;
            let (step, key) = ctx.input_mut(completion_keys);
            if step != 0 {
                if slash_active {
                    self.slash.move_selection(step);
                } else {
                    self.mention.move_selection(step);
                }
            }
            match key {
                Some(Key::Escape) if slash_active => self.slash.dismiss(),
                Some(Key::Escape) => self.mention.dismiss(),
                Some(_) if slash_active => {
                    self.accept_slash(&ctx, None);
                }
                Some(_) => {
                    self.accept_mention(&ctx, None);
                }
                None => {}
            }
        }
        let text_height = layout.text_height;
        self.toast_obstacle = self.toast_obstacle.union(card_rect);
        // Keep the controls at the bottom while the editor grows upward.
        let bar_top = card_rect.bottom() - 39.0;
        // Extend the solid backdrop behind the rounded corners to prevent text bleed.
        let blocker_raise = 18.0;
        painter.rect_filled(
            Rect::from_min_size(
                Pos2::new(x, card_rect.bottom() - blocker_raise),
                Vec2::new(width, blocker_raise + 42.0),
            ),
            0.0,
            palette.bg,
        );
        // Resolve the shadow after TextEdit has handled this frame's focus and drop hit.
        let shadow = painter.add(egui::Shape::Noop);
        let mut submit = false;

        let drop_t = motion::toggle(&ctx, Id::unique("composer-drop"), drop_highlight);
        let card_fill = mix(palette.raised, palette.violet, 0.10 * drop_t);
        painter.rect_filled(card_rect, COMPOSER_RADIUS, card_fill);
        if drop_t > 0.01 {
            painter.rect_stroke(
                card_rect.expand(2.0),
                COMPOSER_RADIUS + 2.0,
                Stroke::new(3.0, with_alpha(palette.violet, 0.20 * drop_t)),
                StrokeKind::Outside,
            );
        }

        if self.focus_composer && !modal_open {
            ctx.memory_mut(|memory| memory.request_focus(input_id));
            self.focus_composer = false;
        }

        let visible_tray = (tray_space - 10.0).clamp(0.0, layout.tray_height);
        if layout.tray_height > 0.0 && visible_tray > 0.01 {
            let origin = Pos2::new(card_rect.left() + 17.0, card_rect.top() + 17.0);
            let tray_size = Vec2::new((width - 28.0).max(1.0), layout.tray_height);
            let tray_view = Rect::from_min_size(origin, Vec2::new(tray_size.x, visible_tray));
            // Lay the full tray out, then reveal it through the growing viewport. Laying it out
            // at the animated height would make its own ScrollArea scroll while the card rises.
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_size(origin, tray_size)));
            child.set_clip_rect(tray_view.intersect(ui.clip_rect()));
            let scroll = &mut child.spacing_mut().scroll;
            scroll.floating = true;
            scroll.floating_allocated_width = 0.0;
            scroll.content_margin = egui::Margin::ZERO;
            let tray = egui::ScrollArea::vertical()
                .id_salt(("composer-attachments", self.draft_id()))
                .auto_shrink([false, false])
                .min_scrolled_height(0.0)
                .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                .show(&mut child, |ui| {
                    let origin = ui.cursor().min;
                    ui.allocate_space(Vec2::new(tray_size.x, layout.tray.height));
                    draw_attachment_tray(
                        ui,
                        &ctx,
                        &ui.painter().clone(),
                        origin,
                        &layout.tray,
                        &mut self.icons,
                        palette,
                    )
                });
            widgets::paint_scroll_fades(child.painter(), &tray, card_fill);
            let (removed, open_image) = tray.inner;
            if let Some(id) = removed {
                self.remove_attachment(id);
            }
            if let Some(id) = open_image {
                self.open_pending_image(id);
            }
        }

        let text_x = card_rect.left() + 1.0 + 16.0;
        let text_top = card_rect.top() + 1.0 + 14.0 + 4.0 + tray_space;
        let line_h = self.composer_line_height();
        let text_rect = Rect::from_min_size(
            Pos2::new(text_x, text_top),
            // Keep the 14px breathing space under the text inside the editor's click target, so
            // a click anywhere above the control bar focuses the field instead of dismissing it.
            Vec2::new(text_width, (text_height + 14.0).max(line_h)),
        );

        // Placeholder underneath the editor. The caret (drawn by TextEdit) sits over it when the
        // field is focused and empty, as in the reference.
        if self.composer.is_empty() {
            let (side, placeholder) = layout.placeholder.unwrap_or_else(|| self.placeholder(&ctx, width));
            if side {
                self.paint_side_placeholder(&ctx, &painter, placeholder, text_rect, palette);
            } else {
                let clip = Rect::from_min_size(text_rect.min, Vec2::new(text_width, text_height));
                Self::paint_placeholder_swap(
                    &ctx,
                    &painter,
                    clip.intersect(ui.clip_rect()),
                    text_rect.min,
                    placeholder,
                );
            }
        }

        // Intercept Enter before TextEdit inserts a newline. Shift+Enter stays a newline.
        let mut enter_send = false;
        let mut side_send = false;
        let mut side_stop = false;
        let side_running_here = self.current_side_chat().is_some_and(|chat| chat.is_running());
        let side_input_empty = self.composer.trim().is_empty();
        if composer_focused && !self.nav_open {
            ctx.input_mut(|input| {
                input.events.retain(|event| {
                    let egui::Event::Key {
                        key: egui::Key::Enter,
                        pressed: true,
                        modifiers,
                        repeat,
                        ..
                    } = event
                    else {
                        return true;
                    };
                    if modifiers.shift || modifiers.alt {
                        return true;
                    }
                    if !repeat && !(enter_send || side_send || side_stop) {
                        if modifiers.command || modifiers.ctrl {
                            side_stop = side_running_here && side_input_empty;
                            side_send = !side_stop;
                        } else {
                            enter_send = true;
                        }
                    }
                    false
                });
            });
        }

        // Sent history: Up at the start of a draft, or on the first line of a recalled message,
        // walks older; Down on the last line walks newer and finally restores the draft.
        if self.history_nav.as_ref().is_some_and(|nav| self.composer != nav.shown) {
            self.history_nav = None;
        }
        if composer_focused {
            let (up, down) = ctx.input(|input| {
                let plain =
                    !input.modifiers.shift && !input.modifiers.alt && !input.modifiers.ctrl && !input.modifiers.command;
                (
                    plain && input.key_pressed(egui::Key::ArrowUp),
                    plain && input.key_pressed(egui::Key::ArrowDown),
                )
            });
            if up || down {
                let range =
                    egui::text_edit::TextEditState::load(&ctx, input_id).and_then(|state| state.cursor.char_range());
                if let Some(range) = range
                    && range.primary.index == range.secondary.index
                {
                    let caret = range.primary.index;
                    let (eligible, older) = {
                        let byte = char_to_byte(&self.composer, caret.0);
                        let before = &self.composer[..byte];
                        let after = &self.composer[byte..];
                        if up {
                            let eligible = if self.history_nav.is_some() {
                                !before.contains('\n')
                            } else {
                                before.is_empty()
                            };
                            (eligible, true)
                        } else {
                            (self.history_nav.is_some() && !after.contains('\n'), false)
                        }
                    };
                    if eligible {
                        let history = sent_history_entries(&self.view_items, &self.sent_history);
                        if history_step(history, &mut self.history_nav, &mut self.composer, older) {
                            self.set_composer_caret(&ctx, self.composer.chars().count());
                            ctx.input_mut(|input| {
                                input.events.retain(|event| {
                                    !matches!(
                                        event,
                                        egui::Event::Key {
                                            key: egui::Key::ArrowUp | egui::Key::ArrowDown,
                                            pressed: true,
                                            ..
                                        }
                                    )
                                });
                            });
                            ctx.request_repaint();
                        }
                    }
                }
            }
        }

        // The opening press can land in card padding, outside TextEdit itself.
        let context_press = secondary_press(&ctx).filter(|&position| {
            !modal_open && (text_rect.contains(position) || (editor_active && card_rect.contains(position)))
        });
        let popup_open = slash_active || mention_active || context_press.is_some();
        let editor = with_popup_focus(&ctx, popup_open, || {
            composer_editor(
                ui,
                text_rect,
                input_id,
                self.composer_state_owner.as_deref().unwrap_or_default(),
                &mut self.composer,
                egui::TextFormat::simple(
                    FontId::new(self.cfg.font_size, reading_family(self.cfg.font)),
                    palette.ink,
                ),
                bar_top,
            )
        });
        widgets::paint_scroll_fades(&painter.with_clip_rect(text_rect), &editor, card_fill);
        let response = editor.inner.response.response;
        if response.changed() {
            ctx.request_repaint();
        }
        let anchor = context_press.or_else(|| {
            (composer_focused && ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F10)))
                .then_some(text_rect.left_bottom())
        });
        if let Some(position) = anchor {
            self.open_composer_context(&ctx, position);
        }
        let focused = response.has_focus();
        let owns_menu = owns_menu || anchor.is_some();
        let highlighted = editor_active && (focused || owns_menu || editor.inner.drop_preview);
        let focus = motion::toggle(&ctx, Id::unique("composer-focus"), highlighted);
        painter.set(shadow, composer_shadow(card_rect, focus));

        let popup_focus = editor_active && !owns_menu && focused && ctx.input(|input| input.focused);
        let caret = if popup_focus {
            editor
                .inner
                .state
                .cursor
                .char_range()
                .filter(|range| range.primary.index == range.secondary.index)
                .map(|range| range.primary.index.0)
        } else {
            None
        };
        if popup_focus && self.composer.contains('@') {
            self.refresh_view_paths();
        }
        let commands = self.user_commands.value.as_deref().map_or(&[][..], Vec::as_slice);
        self.slash.refresh(&self.composer, caret, popup_focus, commands);
        self.mention.refresh(
            &ctx,
            &self.composer,
            caret,
            popup_focus,
            self.view_paths.cwd.as_deref().and_then(Path::to_str),
            &self.cfg.completion_folders,
        );
        // A list that opened on this very frame still owns an Escape pressed along with its
        // trigger: the handlers above only see a list that was already open.
        let opened_with_escape = (self.slash.is_active() || self.mention.is_active())
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if opened_with_escape {
            self.slash.dismiss();
            self.mention.dismiss();
        } else if self.slash.is_active() {
            if let Some(index) = slash::draw(&ctx, card_rect, &self.slash, palette) {
                self.accept_slash(&ctx, Some(index));
            }
        } else if let Some(index) = mentions::draw(
            &ctx,
            card_rect,
            &self.mention,
            palette,
            &mut self.icons,
            if self.cfg.language == Language::Chinese {
                "正在查找文件…"
            } else {
                "Finding files…"
            },
        ) {
            self.accept_mention(&ctx, Some(index));
        }

        painter.rect_stroke(
            card_rect,
            COMPOSER_RADIUS,
            Stroke::new(
                1.0 + 0.5 * drop_t,
                palette
                    .hair
                    .lerp_to_gamma(palette.edge, focus)
                    .lerp_to_gamma(palette.violet, drop_t),
            ),
            StrokeKind::Inside,
        );

        // Bottom bar: attach, spacing, send.
        let bar_height = 30.0;
        let attach_rect = Rect::from_min_size(Pos2::new(card_rect.left() + 11.0, bar_top), Vec2::new(30.0, 30.0));
        let attach = ui.interact(attach_rect, Id::unique("composer-attach"), Sense::click());
        let attach_color = widgets::paint_button(ui, attach_rect, &attach, widgets::ButtonKind::Quiet, palette);
        self.icons
            .paint(&ctx, &painter, "plus", centered_square(attach_rect, 16.0), attach_color);
        if attach.clicked() && !modal_open {
            self.pick_files_requested = true;
        }
        attach.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(t(
            language,
            "Add images or files (or paste, or drop them here)",
            "添加图片或文件（也可粘贴或拖放到这里）",
        ));

        let send_rect = Rect::from_min_size(
            Pos2::new(card_rect.right() - 1.0 - 10.0 - 30.0, bar_top),
            Vec2::new(30.0, bar_height),
        );

        const ICON: f32 = 14.0;
        const INSET: f32 = 9.0 + ICON * 0.5;
        const TEXT_START: f32 = INSET + ICON * 0.5 + 6.0;
        const TEXT_END: f32 = INSET + ICON * 0.5 + 5.0;
        const GAP: f32 = 5.0;
        let mut chip_present = false;
        let chip_budget = (send_rect.left() - attach_rect.right() - 12.0).max(0.0);
        if chip_budget >= 2.0 * INSET
            && let Some((key, chip)) = self.take_model_chip()
        {
            chip_present = true;
            let model_font = FontId::new(12.5, fonts::regular());
            let picker_open = self.model_picker_open;
            let hide_text = t(language, "Hide", "隐藏");
            let room = chip_budget - TEXT_START - TEXT_END;
            let min_name = 2.0 * model_font.size;
            let compact = room < min_name;
            let tail = |label: &str| line(&ctx, label, model_font.clone(), Color32::PLACEHOLDER);
            let effort = chip
                .effort
                .as_deref()
                .filter(|_| !chip.efforts.is_empty() && room > min_name + GAP)
                .map(|id| tail(effort_label(id, &chip.efforts)))
                .filter(|galley| galley.size().x + GAP + min_name <= room);
            // Only the closed label sets the falling content's origin. Hide has its own
            // trailing alignment and hit area, so toggling cannot shift the mark sideways.
            let reserved = effort.as_ref().map_or(0.0, |g| g.size().x + GAP);
            let name_galley = (!compact).then(|| {
                widgets::truncated_line(
                    &ctx,
                    &chip.label,
                    model_font.clone(),
                    Color32::PLACEHOLDER,
                    room - reserved,
                )
            });
            let total = name_galley.as_ref().map_or(2.0 * INSET, |name| {
                (TEXT_START + name.size().x + reserved + TEXT_END).min(chip_budget)
            });
            let chip_rect = Rect::from_min_size(
                Pos2::new(send_rect.left() - 6.0 - total, bar_top + 1.0),
                Vec2::new(total, 28.0),
            );
            let axis = chip_rect.center().y;
            let text_x = chip_rect.left() + TEXT_START;
            let words_right = chip_rect.right() - TEXT_END;
            let tail_galley = if picker_open && !compact {
                Some(tail(hide_text))
            } else {
                effort
            };
            let tail_x = words_right - tail_galley.as_ref().map_or(0.0, |g| g.size().x);
            let active_rect = model_chip_hit_rect(chip_rect, tail_x, compact, picker_open);
            let chip_response = ui
                .interact(active_rect, Id::unique("composer-model-chip"), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_ui(|ui| {
                    ui.label(if picker_open {
                        hide_text.to_owned()
                    } else if !chip.available {
                        format!(
                            "{}: {}/{} — {}",
                            t(language, "Unavailable", "不可用"),
                            chip.provider,
                            chip.model,
                            t(language, "choose another model", "请选择其他模型"),
                        )
                    } else {
                        match chip.effort.as_deref() {
                            Some(effort) => format!("{} · {}", chip.label, effort),
                            None => chip.label.clone(),
                        }
                    });
                });
            let hovered = chip_response.hovered() || chip_response.has_focus();
            let hover = motion::hover(&ctx, chip_response.id.with("hover"), hovered);
            let press = motion::hover(
                &ctx,
                chip_response.id.with("press"),
                chip_response.is_pointer_button_down_on(),
            );
            let emphasis = hover.max(press);
            let content_emphasis = if picker_open { 0.0 } else { emphasis };
            let name_color = model_chip_color(palette.ink, palette.accent, content_emphasis);
            let tail_base = if picker_open { palette.ink } else { palette.muted };
            let tail_color = model_chip_color(tail_base, palette.accent, emphasis);
            let chevron_color = model_chip_color(palette.faint, palette.accent, emphasis);
            let name_color = if chip.available { name_color } else { palette.violet };
            widgets::focus_ring(
                ui,
                chip_response.id,
                active_rect.expand(2.0),
                barehand_ui::theme::control_radius(active_rect.height()) + 2.0,
                chip_response.has_focus(),
                palette,
            );
            if chip_response.clicked() && !modal_open {
                if self.model_picker_open {
                    self.dismiss_model_picker();
                    self.focus_composer = true;
                } else {
                    self.pending_picker_model = None;
                    self.model_picker_open = true;
                    self.model_search.clear();
                    self.model_search_focus = true;
                    self.refresh_auth_models(None);
                }
            }
            widgets::disclosure_info(&chip_response, &chip.label, self.model_picker_open);
            let chip_open = motion::fraction_with(
                &ctx,
                Id::unique("composer-model-chip-open"),
                f32::from(self.model_picker_open),
                motion::MODEL_CHIP_SECONDS,
            );
            let fall = (card_rect.bottom() - chip_rect.top() + 30.0).max(36.0);
            let (icon_drop, name_drop, name_swing) = if compact {
                (0.0, 0.0, 0.0)
            } else {
                (
                    fall * motion::model_chip_drop(chip_open, motion::MODEL_CHIP_ICON_START, 2.0),
                    fall * motion::model_chip_drop(chip_open, motion::MODEL_CHIP_NAME_START, 2.3),
                    motion::model_chip_swing(chip_open, motion::MODEL_CHIP_NAME_START, -4.0),
                )
            };
            let mut content_clip = chip_rect;
            content_clip.max.y = card_rect.bottom();
            if !compact && tail_galley.is_some() {
                content_clip.max.x = tail_x - GAP * 0.5;
            }
            let falling_painter = painter.with_clip_rect(content_clip);
            let mark_rect =
                Rect::from_center_size(Pos2::new(chip_rect.left() + INSET, axis + icon_drop), Vec2::splat(ICON));
            if let Some(mark) = chip.mark {
                self.icons
                    .paint_mark(&ctx, &falling_painter, mark, mark_rect, name_color);
            } else {
                falling_painter.circle_filled(mark_rect.center(), ICON * 0.5, palette.fill_strong);
                let letter = line(
                    &ctx,
                    &chip.initial,
                    FontId::new(9.0, fonts::named(fonts::SEMIBOLD)),
                    name_color,
                );
                widgets::paint_label(
                    &falling_painter,
                    mark_rect.center().x - letter.size().x * 0.5,
                    mark_rect.center().y,
                    letter,
                );
            }
            if let Some(name) = name_galley {
                falling_painter.galley_with_override_text_color(
                    widgets::label_body_top(&name, text_x + name_swing, axis + name_drop),
                    name,
                    name_color,
                );
                if let Some(tail) = tail_galley {
                    painter.galley_with_override_text_color(
                        widgets::label_body_top(&tail, tail_x, axis),
                        tail,
                        tail_color,
                    );
                }
                self.icons.paint_rotated(
                    &ctx,
                    &painter,
                    "up",
                    Rect::from_center_size(Pos2::new(chip_rect.right() - INSET, axis), Vec2::splat(ICON)),
                    chevron_color,
                    motion::model_chip_chevron(chip_open),
                );
            }
            if (self.model_picker_open || self.picker_catalogue.is_some()) && !modal_open {
                let picker_open = self.model_picker_open;
                let mut search = std::mem::take(&mut self.model_search);
                let mut focus_search = std::mem::take(&mut self.model_search_focus);
                let (models, mut filter) = self
                    .picker_catalogue
                    .take()
                    .unwrap_or_else(|| (self.picker_models(), model_picker::Filter::default()));
                let (current_provider, current_model, offered_efforts, current_effort) =
                    if let Some(pending) = self.pending_picker_model.as_ref() {
                        let offered = models
                            .iter()
                            .find(|model| model.provider == pending.provider && model.model_id == pending.model)
                            .map(|model| model.efforts.as_slice())
                            .unwrap_or_default();
                        (
                            pending.provider.as_str(),
                            pending.model.as_str(),
                            offered,
                            pending.effort.as_deref(),
                        )
                    } else {
                        // When the saved model no longer resolves, the picker starts with no
                        // selection so the person picks a replacement explicitly.
                        if chip.available {
                            (
                                chip.provider.as_str(),
                                chip.model.as_str(),
                                chip.efforts.as_slice(),
                                chip.effort.as_deref(),
                            )
                        } else {
                            ("", "", [].as_slice(), None)
                        }
                    };
                let favorites = &self.ui_state.favorite_models;
                let recent = &self.ui_state.recent_models;
                let list_max = ((chip_rect.top() - 16.0) - 130.0).clamp(120.0, 340.0);
                let mut choice = None;
                let mut visible = false;
                // The shared dropdown measures once, then anchors both paint and input to
                // this frame's height. A bottom-pivoted Area would use last frame's size.
                let popup = super::dropdown::menu(
                    ui,
                    super::dropdown::MenuSpec::new(
                        chip_response.id.with("popup"),
                        chip_rect,
                        340.0,
                        egui::RectAlign::TOP_END,
                    )
                    .inset(6.0)
                    .max_height(list_max + 130.0),
                    picker_open,
                    palette,
                    |ui| {
                        visible = true;
                        choice = model_picker::show(
                            ui,
                            palette,
                            &mut self.icons,
                            model_picker::Menu {
                                language,
                                models: &models,
                                favorites,
                                recent,
                                filter: &mut filter,
                                current: Some((current_provider, current_model)),
                                offered_efforts,
                                current_effort,
                            },
                            &mut search,
                            &mut focus_search,
                            list_max,
                        );
                    },
                );
                self.model_search = search;
                self.model_search_focus = focus_search;
                if picker_open {
                    if let Some(choice) = choice {
                        let toggled = match choice {
                            model_picker::PickerChoice::ToggleFavorite(index) => Some(index),
                            _ => None,
                        };
                        self.apply_picker_choice(choice, &models);
                        if let Some(index) = toggled {
                            filter.favorite_changed(
                                &ctx,
                                index,
                                &models,
                                &self.ui_state.favorite_models,
                                &self.ui_state.recent_models,
                            );
                        }
                    } else if popup.close {
                        self.dismiss_model_picker();
                        self.focus_composer = true;
                    }
                }
                // Keep the same catalogue only through the dropdown's non-interactive exit.
                self.picker_catalogue = visible.then_some((models, filter));
            }
            self.model_chip = Some((key, chip));
        }
        if !chip_present {
            self.dismiss_model_picker();
        }
        if !chip_present || modal_open {
            self.picker_catalogue = None;
        }

        let empty = self.composer.trim().is_empty() && self.composer_attachments.is_empty();
        let blocked = self.attachment_block();
        let importing = blocked == Some(AttachmentBlock::Loading);
        let preparing = !running && self.current_preparing();
        let can_send = running || preparing || blocked == Some(AttachmentBlock::Retry) || (!empty && blocked.is_none());
        let send = ui.interact(
            send_rect,
            Id::unique("composer-send"),
            if can_send { Sense::click() } else { Sense::hover() },
        );
        let ready = motion::toggle(&ctx, send.id.with("ready"), can_send);
        let hover = motion::hover(
            &ctx,
            send.id.with("hover"),
            can_send && (send.hovered() || send.has_focus()),
        );
        let fill = mix(palette.raised, palette.ink, 0.28)
            .lerp_to_gamma(palette.ink, ready)
            .lerp_to_gamma(mix(palette.raised, palette.ink, 0.85), hover);
        let ink = mix(palette.raised, palette.bg, 0.28).lerp_to_gamma(palette.bg, ready);
        let radius = barehand_ui::theme::control_radius(send_rect.height());
        painter.rect_filled(send_rect, radius, fill);
        widgets::focus_ring(
            ui,
            send.id.with("focus"),
            send_rect.expand(2.0),
            radius + 2.0,
            can_send && send.has_focus(),
            palette,
        );
        let send_icon = centered_square(send_rect, 16.0);
        // Blend all three faces with weights summing to one.
        let stop_face = motion::toggle(&ctx, send.id.with("stop"), running);
        // Running turns keep Stop. During preparation the ring itself cancels the send.
        let import_face = motion::toggle(&ctx, send.id.with("importing"), (importing || preparing) && !running);
        let send_face = (1.0 - stop_face - import_face).clamp(0.0, 1.0);
        if send_face > 0.0 {
            self.icons
                .paint(&ctx, &painter, "send", send_icon, ink.gamma_multiply(send_face));
        }
        if stop_face > 0.0 {
            self.icons.paint_styled(
                &ctx,
                &painter,
                "stop",
                send_icon,
                ink.gamma_multiply(stop_face),
                GlyphStyle {
                    weight: Some(2.2),
                    fill: true,
                },
            );
        }
        if import_face > 0.0 {
            paint_working_ring(&ctx, &painter, send_icon, ink.gamma_multiply(import_face), import_face);
        }
        if can_send {
            if send.clicked() {
                if running {
                    self.stop_current();
                } else if preparing {
                    self.cancel_direct_prep();
                } else {
                    submit = true;
                }
            }
            send.on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(if running {
                    t(language, "Stop the turn (Esc)", "停止本轮（Esc）")
                } else if preparing {
                    t(language, "Preparing message… click to cancel", "正在准备消息…点击取消")
                } else if let Some(reason) = blocked {
                    reason.message(language)
                } else {
                    t(language, "Send (Enter)", "发送（Enter）")
                });
        } else if let Some(reason) = blocked
            && send.hovered()
        {
            send.on_hover_cursor(CursorIcon::Default)
                .on_hover_text(reason.message(language));
        }

        if enter_send && !preparing {
            submit = true;
        }

        let hint_top = card_rect.bottom() + 6.0;
        let hint_side_running = self.current_side_chat().is_some_and(|chat| chat.is_running());
        let hint_side_empty = self.composer.trim().is_empty();
        let full = composer_hint_parts(language, running, hint_side_running, hint_side_empty, false);
        let full_width = hint_parts_width(&ctx, full, palette);
        let compact = full_width > card_rect.width() - 12.0;
        let parts = if compact {
            composer_hint_parts(language, running, hint_side_running, hint_side_empty, true)
        } else {
            full
        };
        paint_composer_hint(
            &ctx,
            &painter.with_clip_rect(
                Rect::from_min_max(
                    Pos2::new(card_rect.left(), hint_top),
                    Pos2::new(card_rect.right(), hint_top + 24.0),
                )
                .intersect(ui.clip_rect()),
            ),
            Pos2::new(card_rect.left() + 6.0, hint_top),
            parts,
            palette,
            Id::unique(if compact {
                "composer-hint-compact"
            } else {
                "composer-hint-full"
            }),
        );

        if modal_open {
            // The settings sheet owns the keyboard and pointer while it is open.
        } else if submit {
            self.send_current(&ctx);
        } else if side_send {
            self.send_side_current(&ctx);
        } else if side_stop {
            self.stop_side_current();
        }
    }
}

fn draw_attachment_tray(
    ui: &mut Ui,
    ctx: &Context,
    painter: &egui::Painter,
    origin: Pos2,
    tray: &TrayLayout,
    icons: &mut IconCache,
    palette: Palette,
) -> (Option<u64>, Option<u64>) {
    let mut removed = None;
    let mut opened = None;
    for item in &tray.files {
        let rect = item.rect.translate(origin.to_vec2());
        if !ui.is_rect_visible(rect) {
            continue;
        }
        let remove_rect;
        if item.card {
            let card_radius = f32::from(barehand_ui::theme::INPUT_RADIUS);
            painter.rect_filled(rect, card_radius, palette.raised);
            let mut caption_top = rect.top();
            if let Some((texture, texture_size)) = item.preview {
                let preview_height = (rect.height() - TRAY_FILE_CARD_CAPTION).max(0.0);
                if preview_height > 0.0 {
                    let preview_rect = Rect::from_min_size(rect.min, Vec2::new(rect.width(), preview_height));
                    let corners = egui::CornerRadius {
                        nw: barehand_ui::theme::INPUT_RADIUS,
                        ne: barehand_ui::theme::INPUT_RADIUS,
                        sw: 0,
                        se: 0,
                    };
                    painter.rect_filled(preview_rect, corners, palette.side);
                    if texture_size.x > 0.0 && texture_size.y > 0.0 {
                        let target_aspect = preview_rect.width() / preview_rect.height();
                        let image_aspect = texture_size.x / texture_size.y;
                        let uv = if image_aspect > target_aspect {
                            let visible = target_aspect / image_aspect;
                            Rect::from_min_max(
                                Pos2::new((1.0 - visible) * 0.5, 0.0),
                                Pos2::new((1.0 + visible) * 0.5, 1.0),
                            )
                        } else {
                            let visible = image_aspect / target_aspect;
                            Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, visible))
                        };
                        let shape = egui::epaint::RectShape::filled(preview_rect, corners, Color32::WHITE)
                            .with_texture(texture, uv);
                        painter.add(shape);
                    }
                    painter.line_segment(
                        [
                            Pos2::new(preview_rect.left(), preview_rect.bottom()),
                            Pos2::new(preview_rect.right(), preview_rect.bottom()),
                        ],
                        Stroke::new(1.0, palette.hair),
                    );
                    caption_top = preview_rect.bottom();
                }
            }
            let caption = Rect::from_min_max(
                Pos2::new(rect.left(), caption_top),
                Pos2::new(rect.right(), caption_top + TRAY_FILE_CARD_CAPTION),
            );
            let icon_rect = Rect::from_center_size(
                Pos2::new(caption.left() + 12.0 + 12.0, caption.center().y),
                Vec2::splat(24.0),
            );
            icons.paint(ctx, painter, "file", icon_rect, palette.muted);
            remove_rect = Rect::from_min_size(
                Pos2::new(rect.right() - 8.0 - 24.0, caption.center().y - 12.0),
                Vec2::splat(24.0),
            );
            let name_x = caption.left() + 12.0 + 24.0 + 9.0;
            let name_height = item.name.size().y;
            let total = name_height + item.small.as_ref().map_or(0.0, |g| 3.0 + g.size().y);
            let top = caption.center().y - total * 0.5;
            paint_galley(painter, Pos2::new(name_x, top), Arc::clone(&item.name));
            if let Some(meta) = &item.small {
                paint_galley(painter, Pos2::new(name_x, top + name_height + 3.0), Arc::clone(meta));
            }
            painter.rect_stroke(rect, card_radius, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
        } else {
            painter.rect_filled(rect, barehand_ui::theme::ROW_RADIUS, palette.side);
            painter.rect_stroke(
                rect,
                barehand_ui::theme::ROW_RADIUS,
                Stroke::new(1.0, palette.hair),
                StrokeKind::Inside,
            );
            let icon_rect =
                Rect::from_center_size(Pos2::new(rect.left() + 10.0 + 8.0, rect.center().y), Vec2::splat(16.0));
            icons.paint(ctx, painter, "file", icon_rect, palette.muted);
            let name_x = rect.left() + 10.0 + 16.0 + 6.0;
            widgets::paint_galley_text_band_centered(painter, name_x, rect.center().y, Arc::clone(&item.name));
            if let Some(small) = &item.small {
                let small_x = name_x + item.name.size().x + 6.0;
                widgets::paint_galley_text_band_centered(painter, small_x, rect.center().y, Arc::clone(small));
            }
            remove_rect = Rect::from_min_size(
                Pos2::new(rect.right() - 4.0 - 20.0, rect.center().y - 10.0),
                Vec2::splat(20.0),
            );
        }
        let remove = ui
            .interact(
                remove_rect,
                Id::unique(("attachment-file-remove", item.id)),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);
        let remove_color = widgets::paint_button(ui, remove_rect, &remove, widgets::ButtonKind::Quiet, palette);
        icons.paint(
            ctx,
            painter,
            "close",
            centered_square(remove_rect, if item.card { 13.0 } else { 12.0 }),
            remove_color,
        );
        if remove.clicked() {
            removed = Some(item.id);
        }
    }
    for item in &tray.images {
        let rect = item.rect.translate(origin.to_vec2());
        if !ui.is_rect_visible(rect) {
            continue;
        }
        let open = ui
            .interact(rect, Id::unique(("attachment-image-open", item.id)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let image_radius = f32::from(barehand_ui::theme::INPUT_RADIUS);
        painter.rect_filled(rect, image_radius, palette.side);
        let hover = motion::hover(ctx, open.id.with("edge"), open.hovered());
        painter.rect_stroke(
            rect,
            image_radius,
            Stroke::new(1.0, palette.hair.lerp_to_gamma(palette.edge, hover)),
            StrokeKind::Inside,
        );
        if item.texture_size.x > 0.0 && item.texture_size.y > 0.0 {
            let inner = rect.shrink(THUMB_INSET);
            let scale = (inner.width() / item.texture_size.x)
                .min(inner.height() / item.texture_size.y)
                .min(1.0);
            let fit = Rect::from_center_size(inner.center(), item.texture_size * scale);
            let shape = egui::epaint::RectShape::filled(
                fit,
                barehand_ui::theme::nested_radius(image_radius, THUMB_INSET),
                Color32::WHITE,
            )
            .with_texture(item.texture, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)));
            painter.add(shape);
        }
        let remove_rect = Rect::from_min_size(
            Pos2::new(rect.right() + REMOVE_OVERHANG - 20.0, rect.top() - REMOVE_OVERHANG),
            Vec2::splat(20.0),
        );
        let remove = ui
            .interact(
                remove_rect,
                Id::unique(("attachment-image-remove", item.id)),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);
        let remove_radius = remove_rect.height() * 0.5;
        let hover_t = motion::hover(ctx, remove.id.with("hover"), remove.hovered());
        let press_t = motion::hover(ctx, remove.id.with("press"), remove.is_pointer_button_down_on());
        let emphasis = hover_t.max(press_t);
        // The badge is a small raised control over the thumbnail; it takes the same 0.96 press
        // scale and ink emphasis as the shared painted buttons rather than only hovering.
        let scale = 1.0 - 0.04 * press_t;
        let visual = Rect::from_center_size(remove_rect.center(), remove_rect.size() * scale);
        let radius = remove_radius * scale;
        painter.rect_filled(visual, radius, palette.raised.lerp_to_gamma(palette.hover, press_t));
        painter.rect_stroke(
            visual,
            radius,
            Stroke::new(1.0, palette.hair.lerp_to_gamma(palette.faint, emphasis)),
            StrokeKind::Inside,
        );
        icons.paint(
            ctx,
            painter,
            "close",
            centered_square(visual, 12.0),
            palette.muted.lerp_to_gamma(palette.ink, emphasis),
        );
        if remove.clicked() {
            removed = Some(item.id);
        }
        if open.clicked() && removed.is_none() {
            opened = Some(item.id);
        }
    }
    (removed, opened)
}

fn centered_square(rect: Rect, size: f32) -> Rect {
    Rect::from_center_size(rect.center(), Vec2::splat(size))
}

/// Fraction of the ring the working indicator paints: a short arc that travels once per turn.
const WORKING_RING_SWEEP: f32 = 0.7;

/// The busy ring schedules frames only while visible and motion is enabled.
fn paint_working_ring(ctx: &Context, painter: &egui::Painter, rect: Rect, color: Color32, opacity: f32) {
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return;
    }
    let radius = (rect.width().min(rect.height()) * 0.5 - 1.0).max(1.0);
    let center = rect.center();
    let stroke = egui::Stroke::new(1.6, color.gamma_multiply(opacity));
    let animating = motion::enabled(ctx);
    if !animating {
        painter.circle_stroke(center, radius, stroke);
        return;
    }
    let turns = ctx.input(|input| input.time) * f64::from(1.0 / motion::WORKING_RING_SECONDS);
    let turns = (turns - turns.floor()) as f32;
    let start = turns * std::f32::consts::TAU;
    let sweep = WORKING_RING_SWEEP * std::f32::consts::TAU;
    // Sample the arc into a short polyline; 20 segments is smooth at this glyph size and uses
    // no new dependency.
    let steps = 20usize;
    let mut points = Vec::with_capacity(steps + 1);
    for step in 0..=steps {
        let angle = start + sweep * step as f32 / steps as f32;
        points.push(Pos2::new(
            center.x + radius * angle.cos(),
            center.y + radius * angle.sin(),
        ));
    }
    painter.add(egui::Shape::line(points, stroke));
    ctx.request_repaint();
}

/// Air between a key chip and the words around it, so a chip never reads as part of a word.
const HINT_CHIP_GAP: f32 = 5.0;

#[derive(Clone, Copy)]
struct HintPart {
    text: &'static str,
    code: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SideHint {
    Hidden,
    Send,
    Running,
    Stop,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HintRow {
    language: Language,
    running: bool,
    side: SideHint,
}

fn composer_hint_parts(language: Language, running: bool, side_running: bool, empty: bool, short: bool) -> HintRow {
    let side = match (short, side_running, empty) {
        (true, _, _) => SideHint::Hidden,
        (_, false, _) => SideHint::Send,
        (_, _, true) => SideHint::Stop,
        _ => SideHint::Running,
    };
    HintRow {
        language,
        running,
        side,
    }
}

impl HintRow {
    fn iter(self) -> impl Iterator<Item = HintPart> {
        let text = |text| HintPart { text, code: false };
        let key = |text| HintPart { text, code: true };
        let lang = self.language;
        let (send, shortcut, verb) = if self.running {
            (t(lang, "Queue", "排队"), "Esc", t(lang, "Stop", "停止"))
        } else {
            (t(lang, "Send", "发送"), "Shift+Enter", t(lang, "New Line", "换行"))
        };
        let side = match self.side {
            SideHint::Hidden => None,
            SideHint::Send => Some(t(lang, "Side Send", "过问")),
            SideHint::Running => Some(t(lang, "Side Chat running", "过问运行中")),
            SideHint::Stop => Some(t(lang, "Stop Side Chat", "停止过问")),
        };
        [
            Some(key("Enter")),
            Some(text(send)),
            Some(text("·")),
            matches!(self.side, SideHint::Send | SideHint::Stop).then(|| key("Ctrl+Enter")),
            side.map(text),
            side.map(|_| text("·")),
            Some(key(shortcut)),
            Some(text(verb)),
        ]
        .into_iter()
        .flatten()
    }
}

fn hint_parts_width(ctx: &Context, parts: HintRow, palette: Palette) -> f32 {
    let body = FontId::new(11.5, fonts::regular());
    let code = FontId::new(10.5, fonts::named(fonts::INLINE_MONO));
    let mut width = 0.0;
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            width += HINT_CHIP_GAP;
        }
        if part.code {
            width += barehand_ui::widgets::inline_code_width(
                line(ctx, part.text, code.clone(), palette.faint).size().x,
                code.size,
            );
        } else {
            width += line(ctx, part.text, body.clone(), palette.faint).size().x;
        }
    }
    width
}

/// Treat the keycaps, labels and separators as one row for both placement and fading.
fn paint_hint_parts_faded(
    ctx: &Context,
    painter: &egui::Painter,
    pos: Pos2,
    parts: HintRow,
    palette: Palette,
    opacity: f32,
) {
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return;
    }
    let body = FontId::new(11.5, fonts::regular());
    let code = FontId::new(10.5, fonts::named(fonts::INLINE_MONO));
    use egui::emath::GuiRounding as _;
    let body_probe = line(ctx, "Ag", body.clone(), palette.faint);
    let scale = body_probe.pixels_per_point;
    let line_center = (pos.y + widgets::midline_center(&body_probe)).round_to_pixels(scale);
    let mut key_baseline = None;
    let mut words = painter.clone();
    words.multiply_opacity(opacity);
    let mut x = pos.x;
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            x += HINT_CHIP_GAP;
        }
        if part.code {
            // Every variant starts with Enter. Its cap height sets one baseline so that
            // adding Ctrl or Shift never moves the same letters to a different pixel row.
            let galley = line(ctx, part.text, code.clone(), palette.soft);
            let baseline = *key_baseline.get_or_insert_with(|| {
                line_center
                    + (widgets::galley_baseline(&galley) - widgets::label_body_center(&galley)).round_to_pixels(scale)
            });
            x += widgets::paint_inline_code(&words, x, line_center, baseline, galley, palette.fill_strong);
        } else {
            let galley = line(ctx, part.text, body.clone(), palette.faint);
            // On a half-pixel tie, keep Latin ascenders on the same side of the axis as
            // the key legends. Fallback faces and separators use their own visible body.
            let origin = if part.text.is_ascii() {
                Pos2::new(
                    x,
                    line_center - widgets::label_body_center(&galley).round_to_pixels(scale),
                )
            } else {
                widgets::label_body_top(&galley, x, line_center)
            };
            x += galley.size().x;
            paint_galley(&words, origin, galley);
        }
    }
}

/// The row being replaced by a later hint state or width variant, and when it started leaving.
#[derive(Clone)]
struct OutgoingHint {
    parts: HintRow,
    started: f64,
    /// The opacity the row was painted at when it started leaving. An entrance that is
    /// interrupted continues from there instead of flashing back to full strength.
    from: f32,
}

/// Remembers which hint row and state the composer last painted, plus the outgoing row while it
/// is fading out, so a variant (full/compact) or state (running, side-chat) change crossfades.
#[derive(Clone)]
struct HintState {
    row: Id,
    state: (bool, u8, bool),
    parts: HintRow,
    /// Every row still leaving, oldest first, so an interrupted crossfade keeps each of them.
    outgoing: Vec<OutgoingHint>,
}

/// Move outgoing rows through the transition. A second change during a fade
/// starts at the current opacity, not at full strength.
fn paint_composer_hint(ctx: &Context, painter: &egui::Painter, pos: Pos2, parts: HintRow, palette: Palette, row: Id) {
    let id = Id::unique("composer-hint-state");
    if !motion::enabled(ctx) {
        ctx.data_mut(|data| data.remove::<Option<HintState>>(id));
        paint_hint_parts_faded(ctx, painter, pos, parts, palette, 1.0);
        return;
    }
    let now = ctx.input(|input| input.time);
    let state = (parts.running, parts.side as u8, parts.language == Language::Chinese);
    let previous = ctx.data_mut(|data| data.get_temp_mut_or_default::<Option<HintState>>(id).take());
    let mut outgoing = Vec::new();
    if let Some(shown) = previous {
        outgoing = shown.outgoing;
        if shown.row != row || shown.parts != parts {
            let from = motion::Entrance::swift(shown.row.with(("hint-state", shown.state))).opacity(ctx);
            outgoing.push(OutgoingHint {
                parts: shown.parts,
                started: now,
                from,
            });
        }
    }
    let entering = motion::Entrance::swift(row.with(("hint-state", state))).opacity(ctx);
    let mut leaving = false;
    for row in &outgoing {
        let out = row.from
            * (1.0 - motion::ease(((now - row.started) / f64::from(motion::ENTER_SECONDS)).clamp(0.0, 1.0) as f32));
        if out > 0.0 {
            paint_hint_parts_faded(ctx, painter, pos, row.parts, palette, out);
            leaving = true;
        }
    }
    paint_hint_parts_faded(ctx, painter, pos, parts, palette, entering);
    if leaving || entering < 1.0 {
        ctx.request_repaint();
    }
    outgoing.retain(|row| now - row.started < f64::from(motion::ENTER_SECONDS));
    ctx.data_mut(|data| {
        *data.get_temp_mut_or_default::<Option<HintState>>(id) = Some(HintState {
            row,
            state,
            parts,
            outgoing,
        });
    });
}

fn menubar_session_height(density: Density) -> f32 {
    13.5 * BODY_LINE + if density == Density::Compact { 6.0 } else { 10.0 }
}

/// The visible final reply for a completed turn, if it has arrived in `items`.
fn final_reply_after_last_user(items: &[ConvItem], text: &str) -> Option<usize> {
    let after = items
        .iter()
        .rposition(|item| matches!(item, ConvItem::User { .. }))
        .map_or(0, |index| index + 1);
    items
        .iter()
        .enumerate()
        .skip(after)
        .rev()
        .find_map(|(index, item)| match item {
            ConvItem::Assistant {
                text: reply,
                final_reply: true,
                ..
            } if reply == text => Some(index),
            _ => None,
        })
}

/// The latest final reply with this text, including the optimistic row while history catches up.
fn last_final_reply_index(items: &[ConvItem], text: &str) -> Option<usize> {
    items.iter().enumerate().rev().find_map(|(index, item)| match item {
        ConvItem::Assistant {
            text: reply,
            final_reply: true,
            ..
        } if reply == text => Some(index),
        _ => None,
    })
}

fn persisted_final_replies(items: &[ConvItem], persisted_rows: usize, text: &str) -> usize {
    items
        .iter()
        .take(persisted_rows)
        .filter(|item| {
            matches!(
                item,
                ConvItem::Assistant {
                    text: reply,
                    final_reply: true,
                    ..
                } if reply == text
            )
        })
        .count()
}

/// Remove the latest optimistic final assistant row, leaving the persisted prefix untouched.
fn remove_optimistic_final(
    items: &mut Arc<Vec<ConvItem>>,
    persisted_rows: usize,
    optimistic: &mut Vec<ConvItem>,
    text: &str,
) -> bool {
    let Some(position) = optimistic.iter().rposition(|item| {
        matches!(
            item,
            ConvItem::Assistant {
                text: reply,
                final_reply: true,
                ..
            } if reply == text
        )
    }) else {
        return false;
    };
    optimistic.remove(position);
    let rows = Arc::make_mut(items);
    let index = persisted_rows + position;
    if index < rows.len() {
        rows.remove(index);
    }
    true
}

/// Match journal acknowledgements by payload + send time, not a provisional user ordinal:
/// a user can send while a cold history is still loading. Identical older messages do not ack it.
fn apply_history_delta(
    items: &mut Arc<Vec<ConvItem>>,
    persisted_rows: &mut usize,
    optimistic: &mut Vec<ConvItem>,
    delta: conversation::JournalDelta,
) {
    for persisted in &delta.appended {
        if let ConvItem::User {
            text,
            images,
            audio,
            ts,
            ..
        } = persisted
            && let Some(index) = optimistic.iter().position(|item| {
                matches!(item,
                ConvItem::User { text: pending, images: pending_images, audio: pending_audio, ts: sent, .. }
                    if pending == text && pending_images == images && pending_audio == audio && ts >= sent)
            })
        {
            optimistic.remove(index);
        }
    }
    let mut next_user = delta.users;
    for item in optimistic.iter_mut() {
        if let ConvItem::User { user_index, .. } = item {
            *user_index = next_user;
            next_user = next_user.saturating_add(1);
        }
    }
    let rows = Arc::make_mut(items);
    rows.truncate(*persisted_rows);
    delta.apply(rows);
    *persisted_rows = rows.len();
    rows.extend(optimistic.iter().cloned());
}

fn refresh_find_snapshot(find: &mut find::State, source: &mut Weak<Vec<ConvItem>>, items: &Arc<Vec<ConvItem>>) -> bool {
    let current = Arc::downgrade(items);
    if !source.ptr_eq(&current) {
        *source = current;
        find.invalidate();
    }
    find.refresh_budgeted(items, FIND_ROWS_PER_FRAME)
}

fn menubar_page_key(kind: PageKind) -> &'static str {
    match kind {
        PageKind::Conversations => "conversations",
        PageKind::Sessions => "sessions",
        PageKind::Projects => "projects",
    }
}

fn menubar_view_all_id(kind: PageKind, project: Option<&str>) -> Id {
    Id::unique(("menubar-view-all", menubar_page_key(kind), project.unwrap_or("")))
}

fn menubar_project_head_id(path: &str) -> Id {
    Id::unique(("project-head", path))
}

fn menubar_session_row_id(id: &str) -> Id {
    Id::unique(("session-row", id))
}

/// Search the full group before slicing a history page.
fn menubar_history_matches(
    rows: &MenubarRows,
    kind: PageKind,
    project: Option<&str>,
    query: &str,
    labels: &crate::ui_state::UiState,
) -> Option<(Vec<usize>, usize)> {
    if kind == PageKind::Projects {
        let needle = query.trim().to_lowercase();
        return Some((
            rows.projects
                .iter()
                .enumerate()
                .filter_map(|(i, p)| labels.matches_project(p, &needle).then_some(i))
                .collect(),
            rows.projects.len(),
        ));
    }
    let group = rows.history_sessions(kind, project)?;
    Some((
        menubar_history::filter_indices(group.iter().map(|row| row.title.as_str()), query),
        group.len(),
    ))
}

fn first_history_match(
    rows: &MenubarRows,
    kind: PageKind,
    project: Option<&str>,
    query: &str,
    labels: &crate::ui_state::UiState,
) -> MenubarActions {
    let query = query.trim().to_lowercase();
    let mut actions = MenubarActions::default();
    if kind == PageKind::Projects {
        if let Some(project) = rows.projects.iter().find(|p| labels.matches_project(p, &query)) {
            actions.browse = Some((
                PageKind::Sessions,
                Some(project.path.clone()),
                NavSource::keyboard(menubar_project_head_id(&project.path)),
            ));
        }
    } else if let Some(group) = rows.history_sessions(kind, project) {
        actions.open = group
            .iter()
            .find(|row| super::search::contains_lower(&row.title, &query))
            .map(|row| row.id.clone());
    }
    actions
}

fn menubar_view_all_label(language: Language, kind: PageKind) -> &'static str {
    match kind {
        PageKind::Conversations => t(language, "View all conversations", "查看全部对话"),
        PageKind::Sessions => t(language, "View all sessions", "查看全部对话"),
        PageKind::Projects => t(language, "View all projects", "查看全部项目"),
    }
}

fn menubar_history_empty_label(language: Language, kind: PageKind, searching: bool) -> &'static str {
    if searching {
        return t(language, "No matches", "没有匹配项");
    }
    match kind {
        PageKind::Conversations => t(language, "No conversations yet", "还没有对话"),
        PageKind::Sessions => t(language, "No sessions yet", "还没有对话"),
        PageKind::Projects => t(language, "No projects yet", "还没有项目"),
    }
}

fn menubar_history_period_label(language: Language, period: menubar_history::HistoryPeriod) -> &'static str {
    match period {
        menubar_history::HistoryPeriod::Today => t(language, "Today", "今天"),
        menubar_history::HistoryPeriod::Yesterday => t(language, "Yesterday", "昨天"),
        menubar_history::HistoryPeriod::Previous7Days => t(language, "Previous 7 days", "此前 7 天"),
        menubar_history::HistoryPeriod::Earlier => t(language, "Earlier", "更早"),
    }
}

fn paint_history_period(canvas: &MenubarCanvas<'_>, y: &mut f32, text: &str, palette: Palette) {
    let (ui, ctx, painter, x, width) = (&*canvas.ui, canvas.ctx, canvas.painter, canvas.x, canvas.width);
    let line_h = 11.5 * BODY_LINE;
    let head = Rect::from_min_size(Pos2::new(x, *y), Vec2::new(width, menubar_history::PERIOD_HEIGHT));
    if ui.is_rect_visible(head) {
        let galley = layout_text(
            ctx,
            text,
            FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
            palette.muted,
            f32::INFINITY,
            Some(line_h),
        );
        paint_galley(
            painter,
            Pos2::new(x + 8.0, *y + (menubar_history::PERIOD_HEIGHT - line_h) * 0.5),
            galley,
        );
    }
    *y += menubar_history::PERIOD_HEIGHT;
}

/// Working conversations take priority over finished ones that have not been looked at.
fn conversations_activity(rows: &[MenubarSession]) -> (usize, usize) {
    let working = rows.iter().filter(|row| row.busy).count();
    let fresh = rows.iter().filter(|row| row.unread && !row.busy).count();
    (working, fresh)
}

fn relative_when(age: f64, language: Language) -> std::borrow::Cow<'static, str> {
    if age < 60.0 || !age.is_finite() {
        return t(language, "now", "刚刚").into();
    }
    let (unit, suffix) = if age < 3600.0 {
        (60.0, t(language, "m", "分钟"))
    } else if age < 86_400.0 {
        (3600.0, t(language, "h", "小时"))
    } else if age < 604_800.0 {
        (86_400.0, t(language, "d", "天"))
    } else {
        (604_800.0, t(language, "w", "周"))
    };
    format!("{}{suffix}", (age / unit) as u64).into()
}

pub(super) fn ellipsize_font(ctx: &Context, text: &str, font: FontId, width: f32) -> String {
    let galley = widgets::truncated_line(ctx, text, font, Color32::BLACK, width);
    if !galley.elided {
        return text.to_owned();
    }
    galley
        .rows
        .iter()
        .flat_map(|row| row.glyphs.iter().map(|glyph| glyph.chr))
        .collect()
}

pub(super) enum Insertion {
    Selection,
    All,
    Append,
}

pub(super) fn editor_insert(ctx: &Context, id: Id, buffer: &mut String, text: &str, where_: Insertion) {
    use egui::TextBuffer;
    use egui::text::{CCursor, CCursorRange};

    let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    let point = editor_undo_point(&state, buffer);
    state.with_undoer(|undo| undo.add_undo(&point));
    let mut cursor = match where_ {
        Insertion::Selection => buffer.delete_selected(&point.0),
        Insertion::Append => CCursor::new(buffer.chars().count()),
        Insertion::All => {
            buffer.clear();
            CCursor::new(0)
        }
    };
    buffer.insert_text_at(&mut cursor, text, usize::MAX);
    state.cursor.set_char_range(Some(CCursorRange::one(cursor)));
    state.store(ctx, id);
    ctx.memory_mut(|memory| memory.request_focus(id));
}

/// The menu draws after the focused editor. Reserve its keys (especially Enter
/// and arrows) and discard editing events without disturbing pointer input.
fn take_editor_keys(input: &mut egui::InputState) -> Vec<egui::Event> {
    use egui::Event::{Copy, Cut, Ime, Key, Paste, PasteImage, Text};
    input
        .events
        .extract_if(.., |event| {
            matches!(
                event,
                Key { .. } | Text(_) | Ime(_) | Paste(_) | PasteImage(_) | Cut | Copy
            )
        })
        .filter(|event| matches!(event, Key { .. }))
        .collect()
}

/// Presses on a popup are outside its TextEdit. Keep the native caret/selection
/// live until the popup has handled release, without claiming an unfocused field.
fn with_popup_focus<R>(ctx: &Context, open: bool, draw: impl FnOnce() -> R) -> R {
    if !open {
        return draw();
    }
    let previous =
        ctx.options_mut(|o| std::mem::replace(&mut o.input_options.surrender_focus_on, egui::SurrenderFocusOn::Never));
    let result = draw();
    ctx.options_mut(|o| o.input_options.surrender_focus_on = previous);
    result
}

pub(super) fn editor_selection<'a>(ctx: &Context, id: Id, text: &'a str) -> Option<&'a str> {
    let state = egui::text_edit::TextEditState::load(ctx, id)?;
    let range = state.cursor.char_range().filter(|r| !r.is_empty())?;
    Some(range.slice_str(text))
}

pub(super) fn editor_menu(
    ctx: &Context,
    anchor: Pos2,
    language: Language,
    id: Id,
    text: &str,
    address: bool,
) -> ContextMenu {
    use super::context_menu::EditAction as Edit;
    let selected = editor_selection(ctx, id, text).is_some();
    let (undo, redo) = editor_history(ctx, id, text);
    let mut menu = if selected {
        ContextMenu::selection(language, anchor)
    } else {
        ContextMenu::new(anchor)
    };
    menu.editor = Some(id);
    for (edit, enabled, composer) in [
        (Edit::Undo, undo, ContextAction::ComposerUndo),
        (Edit::Redo, redo, ContextAction::ComposerRedo),
        (Edit::Cut, selected, ContextAction::ComposerCut),
        (Edit::Copy, selected, ContextAction::ComposerCopy),
        (Edit::Paste, true, ContextAction::ComposerPaste),
        (Edit::SelectAll, !text.is_empty(), ContextAction::ComposerSelectAll),
    ] {
        let action = if address {
            ContextAction::Address(id, edit)
        } else {
            composer
        };
        menu.edit(language, edit, enabled.then_some(action));
        if edit == Edit::Paste && address {
            menu.edit(language, Edit::PasteGo, Some(ContextAction::Address(id, Edit::PasteGo)));
        }
    }
    menu
}

/// The undo point egui's own undoer is fed for `text`: the selection and the text.
fn editor_undo_point(state: &egui::text_edit::TextEditState, text: &str) -> (egui::text::CCursorRange, String) {
    let range = state
        .cursor
        .char_range()
        .unwrap_or_else(|| egui::text::CCursorRange::one(egui::text::CCursor::new(text.chars().count())));
    (range, text.to_owned())
}

/// Whether the text edit `id` has an undo or a redo step to take.
fn editor_history(ctx: &Context, id: Id, text: &str) -> (bool, bool) {
    let Some(state) = egui::text_edit::TextEditState::load(ctx, id) else {
        return (false, false);
    };
    let point = editor_undo_point(&state, text);
    state.with_undoer(|undoer| (undoer.has_undo(&point), undoer.has_redo(&point)))
}

/// Take one step through the text edit's own history — the same one Ctrl+Z and Ctrl+Y take — and
/// answer whether the text changed.
pub(super) fn editor_history_step(ctx: &Context, id: Id, text: &mut String, redo: bool) -> bool {
    let Some(mut state) = egui::text_edit::TextEditState::load(ctx, id) else {
        return false;
    };
    let point = editor_undo_point(&state, text);
    let next = state.with_undoer(|undoer| if redo { undoer.redo(&point) } else { undoer.undo(&point) }.cloned());
    let Some((range, restored)) = next else {
        return false;
    };
    *text = restored;
    state.cursor.set_char_range(Some(range));
    state.store(ctx, id);
    true
}

fn model_chip_color(base: Color32, accent: Color32, emphasis: f32) -> Color32 {
    base.lerp_to_gamma(accent, emphasis.clamp(0.0, 1.0))
}

fn model_chip_hit_rect(chip_rect: Rect, tail_x: f32, compact: bool, picker_open: bool) -> Rect {
    if picker_open && !compact {
        let left = tail_x.clamp(chip_rect.left(), chip_rect.right());
        Rect::from_min_max(Pos2::new(left, chip_rect.top()), chip_rect.max)
    } else {
        chip_rect
    }
}

fn reading_family(choice: FontChoice) -> egui::FontFamily {
    match choice {
        FontChoice::System => fonts::regular(),
        FontChoice::Serif => fonts::named(fonts::SERIF),
        FontChoice::Mono => fonts::named(fonts::MONO),
    }
}

/// Resolve a service id, not a user-assigned connection name.
fn service_mark(service_id: &str) -> Option<&'static str> {
    Some(match service_id {
        "chatgpt" | "openai" => "openai",
        "copilot" => "githubcopilot",
        "anthropic" | "azure-claude" | "vertex-claude" => "claude",
        "openrouter" => "openrouter",
        "gemini" => "gemini",
        "deepseek" => "deepseek",
        "moonshot" | "moonshot-cn" | "kimi" | "kimi-cn" => "moonshot",
        "qwen" | "qwen-cn" => "qwen",
        "zai" => "zai",
        "zhipu" => "zhipu",
        "minimax" | "minimax-cn" => "minimax",
        "xai" => "xai",
        "groq" => "groq",
        "mistral" => "mistral",
        "bedrock" | "bedrock-openai" => "bedrock",
        "azure-openai" => "azure",
        "vertex" => "vertexai",
        "ollama" => "ollama",
        _ => return None,
    })
}

fn effort_label<'a>(effort: &'a str, offered: &[String]) -> &'a str {
    match effort {
        "none" => "Off",
        "high" if matches!(offered, [off, on] if off == "none" && on == "high") => "On",
        barehand_core::models::EFFORT_PERSISTENT => "∞",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Xhigh",
        "max" => "Max",
        "ultra" => "Ultra",
        custom => custom,
    }
}

fn composer_drop_highlight(active: bool, modal_open: bool) -> bool {
    active && !modal_open
}

fn conversation_scroll_source(covered: bool) -> egui::scroll_area::ScrollSource {
    if covered {
        egui::scroll_area::ScrollSource::NONE
    } else {
        egui::scroll_area::ScrollSource::default()
    }
}

/// The destination is already on screen while scrolling back; farther than that it is not a
/// scroll the eye can follow, so Back to latest uses a viewport transition instead.
fn back_to_latest_is_a_flight(remaining: f32, viewport_height: f32) -> bool {
    viewport_height > 0.0 && remaining > viewport_height
}

/// Only the portion of the workbench overlapping the main column fades its header.
fn header_tool_opacity(overlap: f32) -> f32 {
    1.0 - ((overlap - CAPTION_WIDTH) / 98.0).clamp(0.0, 1.0)
}

/// One vertical budget shared by welcome/session, attachment measurement and editor painting.
fn composer_budget(height: f32, header: f32, outbox: f32, tray: f32, line: f32, expanded: bool) -> (f32, f32) {
    let available = (height - header - outbox - 114.0).max(line);
    let tray_height = tray.min(height * 0.22).min((available - line - 10.0).max(0.0));
    let remaining = available - if tray_height > 0.0 { tray_height + 10.0 } else { 0.0 };
    (
        tray_height,
        if expanded {
            remaining
        } else {
            remaining.min(height * 0.4)
        }
        .max(line),
    )
}

/// Derive both glyph weights from eased progress, not the target direction.
fn find_scope_weights(progress: f32) -> (f32, f32) {
    let progress = progress.clamp(0.0, 1.0);
    (1.0 - progress, progress)
}

fn paint_find_scope_glyph(
    ctx: &Context,
    painter: &egui::Painter,
    icons: &mut IconCache,
    center: Pos2,
    size: f32,
    color: Color32,
    progress: f32,
) {
    let progress = progress.clamp(0.0, 1.0);
    if progress > 0.0 && progress < 1.0 {
        let fade = (1.0 - progress).powi(2);
        painter.circle_stroke(
            center,
            size * (0.30 + 0.48 * progress),
            Stroke::new(
                1.2,
                Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), (0.40 * fade * 255.0) as u8),
            ),
        );
        painter.circle_stroke(
            center,
            size * (0.18 + 0.22 * progress),
            Stroke::new(
                1.0,
                Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), (0.20 * fade * 255.0) as u8),
            ),
        );
    }
    let (chat, list) = find_scope_weights(progress);
    if chat > 0.005 {
        let rect = Rect::from_center_size(center, Vec2::splat(size * (0.55 + 0.45 * chat)));
        icons.paint_rotated(
            ctx,
            painter,
            "chat",
            rect,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), (chat.powf(1.5) * 255.0) as u8),
            0.6 * (1.0 - chat),
        );
    }
    if list > 0.005 {
        let bump = (std::f32::consts::PI * list).sin();
        let rect = Rect::from_center_size(center, Vec2::splat(size * (0.52 + 0.48 * list + 0.22 * bump)));
        icons.paint_rotated(
            ctx,
            painter,
            "list",
            rect,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), (list * 255.0) as u8),
            -0.55 * (1.0 - list),
        );
    }
}

fn find_bar_regions(row: Rect, count_width: f32) -> (Rect, Rect, [Rect; 3], Rect) {
    let side = row.height().min(28.0).min(row.width().max(0.0) / 5.0);
    let gap = 4.0_f32.min(row.width().max(0.0) / 20.0);
    let actions = std::array::from_fn(|index| {
        Rect::from_center_size(
            Pos2::new(
                row.right() - side * 0.5 - (2 - index) as f32 * (side + gap),
                row.center().y,
            ),
            Vec2::splat(side),
        )
    });
    let scope = Rect::from_center_size(Pos2::new(row.left() + side * 0.5, row.center().y), Vec2::splat(side));
    let count_right = actions[0].left() - gap;
    let field_left = scope.right() + gap;
    let max_count_width = (count_right - field_left - gap - (row.width() * 0.2).min(40.0)).max(0.0);
    let count_width = (count_width + 8.0)
        .min(max_count_width)
        .min(row.width().max(0.0) * 0.24)
        .max(0.0);
    let counter = Rect::from_min_max(
        Pos2::new((count_right - count_width).max(field_left), row.top()),
        Pos2::new(count_right, row.bottom()),
    );
    let field = Rect::from_min_max(
        Pos2::new(field_left, row.top()),
        Pos2::new((counter.left() - gap).max(field_left), row.bottom()),
    );
    (field, counter, actions, scope)
}

const SETUP_TILE_LEADING: f32 = 15.0 + 28.0 + 12.0;
const SETUP_TILE_GUTTERS: f32 = SETUP_TILE_LEADING + 12.0 + 15.0 + 14.0 + 1.0;

struct SetupLayout {
    top: f32,
    brand_height: f32,
    brand_gap: f32,
    title_gap: f32,
    tile_gap: f32,
    tile_height: f32,
    height: f32,
}

/// Fit functional content before decorative art. Elastic spacing shares one scale so the
/// card paddings, gaps and logo shrink together; scroll only after reaching the minimum.
fn setup_layout(available: f32, width: f32, measured: f32, rows: f32) -> SetupLayout {
    let brand = (width * 0.7).min(300.0) / LOCKUP_ASPECT;
    let min_tile = 26.0 * BODY_LINE + 2.0 + 16.0;
    let minimum = measured + rows * min_tile + 8.0 + 10.0 + 2.0 * 8.0 + 12.0;
    let natural = measured + rows * 72.3 + 44.0 + brand + 27.05 + 28.0 + 2.0 * 14.0 + 24.0;
    let scale = ((available - minimum) / (natural - minimum)).clamp(0.0, 1.0);
    let brand_height = if brand * scale >= 28.0 { brand * scale } else { 0.0 };
    let brand_gap = if brand_height > 0.0 { 27.05 * scale } else { 0.0 };
    let top = 8.0 + 36.0 * scale;
    let title_gap = 10.0 + 18.0 * scale;
    let tile_gap = 8.0 + 6.0 * scale;
    let tile_height = min_tile + (72.3 - min_tile) * scale;
    let bottom = 12.0 + 12.0 * scale;
    let height = measured + rows * tile_height + top + brand_height + brand_gap + title_gap + 2.0 * tile_gap + bottom;
    SetupLayout {
        top,
        brand_height,
        brand_gap,
        title_gap,
        tile_gap,
        tile_height,
        height,
    }
}

/// Keep the complete welcome block centered when it fits. On short windows, the decorative /
/// setup area scrolls above the dock instead of pushing the editor's controls below the window.
fn welcome_regions(main: Rect, header: f32, body_height: f32, dock_height: f32) -> (Rect, f32) {
    let top = (main.top() + header).min(main.bottom());
    let available = (main.bottom() - top).max(0.0);
    let body_view = body_height.min((available - dock_height).max(0.0));
    let start = top + ((available - body_view - dock_height) * 0.5).max(0.0);
    let body = Rect::from_min_size(Pos2::new(main.left(), start), Vec2::new(main.width(), body_view));
    (body, body.bottom())
}

fn welcome_art_regions(body: Rect, brand_width: f32, tagline_width: f32) -> (Option<Rect>, Option<Rect>, f32) {
    let chip_top = (body.bottom() - 24.0 - 34.5).max(body.top());
    let art_bottom = (chip_top - 22.0).max(body.top());
    let available = (art_bottom - body.top() - 12.0).max(0.0);
    let full_height = brand_width / LOCKUP_ASPECT + 5.05 + 22.0 + tagline_width / TAGLINE_ASPECT;
    let centered = |width: f32, top: f32, aspect: f32| {
        Rect::from_min_size(
            Pos2::new(body.center().x - width * 0.5, top),
            Vec2::new(width, width / aspect),
        )
    };
    if available >= full_height * 0.72 {
        let scale = (available / full_height).min(1.0);
        let top = art_bottom - full_height * scale;
        let brand = centered(brand_width * scale, top, LOCKUP_ASPECT);
        let tagline = centered(tagline_width * scale, brand.bottom() + 27.05 * scale, TAGLINE_ASPECT);
        (Some(brand), Some(tagline), chip_top)
    } else if available >= 24.0 {
        let width = tagline_width.min(available * TAGLINE_ASPECT);
        (
            None,
            Some(centered(width, art_bottom - width / TAGLINE_ASPECT, TAGLINE_ASPECT)),
            chip_top,
        )
    } else {
        (None, None, chip_top)
    }
}

/// The editor grows inside a real scroll viewport, never into the control bar. The gutter is
/// reserved even before overflow, so measurement and editing use the same wrap width.
fn composer_editor(
    ui: &mut Ui,
    rect: Rect,
    input_id: Id,
    draft: &str,
    text: &mut String,
    style: egui::TextFormat,
    clip_bottom: f32,
) -> egui::scroll_area::ScrollAreaOutput<egui::text_edit::TextEditOutput> {
    let font = style.font_id;
    let color = style.color;
    let line_height = font.size * BODY_LINE;
    let scroll_rect = Rect::from_min_max(rect.min, rect.max + Vec2::new(COMPOSER_SCROLL_GUTTER, 0.0));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("composer-editor-viewport")
            .max_rect(scroll_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    let clip = scroll_rect.intersect(ui.clip_rect());
    let clip = Rect::from_min_max(clip.min, Pos2::new(clip.max.x, clip.max.y.min(clip_bottom)));
    child.set_clip_rect(clip);
    let scroll = &mut child.spacing_mut().scroll;
    scroll.floating = true;
    scroll.floating_allocated_width = 0.0;
    scroll.content_margin = egui::Margin::ZERO;
    scroll.bar_width = 6.0;
    scroll.bar_outer_margin = 0.0;
    scroll.dormant_handle_opacity = 0.45;
    egui::ScrollArea::vertical()
        .id_salt(("composer-text", draft))
        .auto_shrink([false, false])
        .min_scrolled_height(0.0)
        .max_height(rect.height())
        .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
        // Editing follows the caret immediately; wheel/trackpad retain their native smoothing.
        .animated(false)
        .show(&mut child, |ui| {
            let mut layouter = |ui: &Ui, buffer: &dyn egui::TextBuffer, width: f32| {
                layout_text(ui.ctx(), buffer.as_str(), font.clone(), color, width, Some(line_height))
            };
            let edit = egui::TextEdit::multiline(text)
                .id(input_id)
                .event_filter(barehand_ui::widgets::escape_owning_filter())
                .frame(egui::Frame::NONE)
                .font(font.clone())
                .text_color(color)
                .desired_width(rect.width())
                .desired_rows(1)
                .min_size(Vec2::new(0.0, rect.height()))
                .layouter(&mut layouter)
                .show(ui);
            if let Some(cursor) = edit.cursor_range {
                // History recall and context-menu paste update TextEditState before
                // the editor runs. Its internal event diff cannot detect those cursor moves.
                let marker = (
                    Id::unique(("composer-draft", draft)),
                    cursor,
                    edit.galley.job.text.len(),
                );
                let moved = ui.ctx().data_mut(|data| {
                    let key = input_id.with("last-visible-cursor");
                    let moved = data.get_temp::<(Id, egui::text::CCursorRange, usize)>(key) != Some(marker);
                    data.insert_temp(key, marker);
                    moved
                });
                if moved && edit.response.has_focus() {
                    let caret = edit
                        .galley
                        .pos_from_cursor(cursor.primary)
                        .translate(edit.galley_pos.to_vec2());
                    // Keeping the caret in view is a reveal, not travel: no scroll clock.
                    ui.scroll_to_rect_animation(caret, None, egui::style::ScrollAnimation::none());
                }
            }
            edit
        })
}

/// Consume the entire batch. Down + Enter in one frame accepts the moved selection;
/// neither Enter nor a repeat may escape to the send handler underneath the menu.
fn completion_keys(input: &mut egui::InputState) -> (isize, Option<egui::Key>) {
    use egui::Key;
    let mut step = 0;
    let mut action = None;
    input.events.retain(|event| {
        let egui::Event::Key {
            key,
            modifiers,
            pressed: true,
            ..
        } = event
        else {
            return true;
        };
        if !modifiers.matches_exact(egui::Modifiers::NONE) {
            return true;
        }
        match key {
            Key::ArrowUp | Key::ArrowDown => {
                if action.is_none() {
                    step += if *key == Key::ArrowUp { -1 } else { 1 };
                }
            }
            Key::Escape | Key::Tab | Key::Enter => {
                action.get_or_insert(*key);
            }
            _ => return true,
        }
        false
    });
    (step, action)
}

/// Match modifiers exactly. egui's logical match would also consume Shift+Enter
/// or Alt+Enter when confirming a completion with plain Enter.
fn consume_key_exact(input: &mut egui::InputState, modifiers: egui::Modifiers, key: egui::Key) -> bool {
    let mut consumed = false;
    input.events.retain(|event| {
        let hit = matches!(
            event,
            egui::Event::Key {
                key: event_key,
                modifiers: event_modifiers,
                pressed: true,
                ..
            } if *event_key == key && event_modifiers.matches_exact(modifiers)
        );
        consumed |= hit;
        !hit
    });
    consumed
}

fn composer_shadow(rect: Rect, focus: f32) -> egui::epaint::RectShape {
    egui::epaint::RectShape::filled(
        rect.translate(Vec2::new(0.0, 3.0)),
        COMPOSER_RADIUS,
        Color32::from_black_alpha((9.0 + 6.0 * focus).round() as u8),
    )
    .with_blur_width(14.0 + 4.0 * focus)
}

fn with_alpha(color: Color32, factor: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (color.a() as f32 * factor).round().clamp(0.0, 255.0) as u8,
    )
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let blend = |x: u8, y: u8| -> u8 { (x as f32 * (1.0 - t) + y as f32 * t).round().clamp(0.0, 255.0) as u8 };
    Color32::from_rgba_unmultiplied(
        blend(a.r(), b.r()),
        blend(a.g(), b.g()),
        blend(a.b(), b.b()),
        blend(a.a(), b.a()),
    )
}

fn layout_text_tracking(
    ctx: &Context,
    text: &str,
    font_id: FontId,
    color: Color32,
    wrap_width: f32,
    line_height: Option<f32>,
    tracking: f32,
) -> Arc<egui::Galley> {
    let mut job = egui::epaint::text::LayoutJob::default();
    job.wrap.max_width = wrap_width;
    job.append(
        text,
        0.0,
        egui::epaint::text::TextFormat {
            font_id,
            color,
            line_height,
            extra_letter_spacing: tracking,
            ..Default::default()
        },
    );
    ctx.fonts_mut(|fonts| fonts.layout_job(job))
}

fn filtered_menubar_projects(projects: &[Project], query: &str, labels: &crate::ui_state::UiState) -> Vec<Project> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    projects
        .iter()
        .filter(|project| {
            labels.matches_project(project, &query) || super::search::contains_lower(&project.path, &query)
        })
        .cloned()
        .collect()
}

fn queued_outgoing_text(message: &outbox::WaitingMessage, supports_audio: bool) -> String {
    let mut text = message.prompt().to_owned();
    append_queued_attachments(&mut text, message, supports_audio);
    text
}

fn append_queued_attachments(text: &mut String, message: &outbox::WaitingMessage, supports_audio: bool) {
    for attachment in &message.attachments {
        if let outbox::WaitingAttachment::File(file) = attachment {
            file.append_to(text);
        }
    }
    if !supports_audio {
        for attachment in &message.attachments {
            if let outbox::WaitingAttachment::Audio(audio) = attachment {
                attachments::append_path(text, &audio.path);
            }
        }
    }
}

/// Fit session, connection and app defaults to the efforts offered by the wire API.
fn fitted_session_effort(
    meta: &SessionMeta,
    connection: &ResolvedConnection,
    choice: &ModelChoice,
    config: &Config,
) -> Option<String> {
    fitted_effort(meta.effort.as_deref(), connection, choice, config).1
}

/// The chip, direct sends and queued follow-ups use the same fitted value.
fn fitted_effort(
    saved: Option<&str>,
    connection: &ResolvedConnection,
    choice: &ModelChoice,
    config: &Config,
) -> (Vec<String>, Option<String>) {
    let offered = barehand_core::models::efforts_for_model(connection.style, &choice.model.efforts);
    let preferred = saved
        .is_none()
        .then(|| connection_default_effort(connection, &choice.reference.model))
        .flatten();
    let requested = saved
        .or(preferred.as_deref())
        .or(config.default_effort.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let effort = barehand_core::models::fit_effort_choice(requested, &offered);
    (offered, effort)
}

/// Resolve the model a conversation's next turn will use. A saved model that no longer resolves
/// is reported as an error instead of falling back to another (the previous) connection.
fn session_choice(
    connections: &[ResolvedConnection],
    config: &Config,
    meta: &SessionMeta,
) -> Result<ModelChoice, PrepareNextError> {
    match meta.model_ref() {
        Some(reference) => resolve_model(connections, &reference).map_err(PrepareNextError::Unresolved),
        None => default_model(connections, config).ok_or(PrepareNextError::NoModel),
    }
}

/// Why a model choice cannot run a turn on this machine, if it cannot.
fn validate_turnable_choice(
    connections: &[ResolvedConnection],
    choice: &ModelChoice,
    engine_available: bool,
) -> Result<(), String> {
    // A profile can be deleted or reordered while media is being prepared. Never dispatch
    // the saved choice through the unrelated connection that now occupies its old slot.
    let Some(connection) = connections
        .get(choice.connection_index)
        .filter(|connection| connection.id == choice.reference.provider)
    else {
        return Err("The selected model is no longer available.".into());
    };
    if !connection.connected {
        return Err(format!(
            "{} is not connected. Add its details in Settings.",
            connection.service.name
        ));
    }
    if connection.base_url.trim().is_empty() {
        return Err(format!(
            "{} has no API base URL. Set one in Settings.",
            connection.service.name
        ));
    }
    if choice.model.context_window.is_none_or(|window| window == 0) {
        return Err(format!(
            "{} has no context window. Add one in Settings → Models.",
            connection.service.name
        ));
    }
    if connection.service.auth == ServiceAuth::ApiKey && connection.api_key.is_none() {
        return Err(format!(
            "{} needs an API key. Add one in Settings.",
            connection.service.name
        ));
    }
    if !engine_available {
        return Err("PowerShell 7 or Windows PowerShell 5.1 was not found.".into());
    }
    Ok(())
}

/// The session metadata, model choice and effort a queued follow-up will run with.
#[derive(Debug, Clone)]
struct PreparedNextTurn {
    meta: SessionMeta,
    choice: ModelChoice,
}

/// Why a queued follow-up cannot become a turn now.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PrepareNextError {
    /// No model was ever saved for the conversation and none is configured.
    NoModel,
    /// The saved model's connection is unknown or not usable.
    Unresolved(ModelResolveError),
    /// The resolved model or connection is missing something a turn needs.
    Unusable(String),
}

impl std::fmt::Display for PrepareNextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoModel => f.write_str("Connect a model to send the queued message."),
            Self::Unresolved(error) => write!(f, "{error}"),
            Self::Unusable(reason) => f.write_str(reason),
        }
    }
}

/// Resolve the queued message's target before removing it from the outbox.
fn prepare_next_waiting(
    mut meta: SessionMeta,
    connections: &[ResolvedConnection],
    config: &Config,
    engine_available: bool,
) -> Result<PreparedNextTurn, PrepareNextError> {
    let choice = session_choice(connections, config, &meta)?;
    validate_turnable_choice(connections, &choice, engine_available).map_err(PrepareNextError::Unusable)?;
    let connection = connections
        .get(choice.connection_index)
        .ok_or_else(|| PrepareNextError::Unusable("The selected model is no longer available.".to_owned()))?;
    let effort = fitted_session_effort(&meta, connection, &choice, config);
    meta.provider = Some(choice.reference.provider.clone());
    meta.model = Some(choice.reference.model.clone());
    meta.effort = effort;
    capture_connection(&mut meta, connection);
    meta.touch(now_unix());
    meta.interactive = true;
    Ok(PreparedNextTurn { meta, choice })
}

/// Display grouping is lexical: never canonicalize a possibly offline share from paint.
/// Trust checks and workspace operations still resolve real filesystem paths on their own.
fn session_belongs_to_project(session: &SessionMeta, name: &str, path: &str) -> bool {
    let cwd = session.cwd.trim();
    if cwd.is_empty() {
        return session.project.as_deref() == Some(name);
    }
    let project = path.trim();
    let mut parts = Path::new(cwd).components();
    !project.is_empty()
        && Path::new(project).components().all(|expected| {
            parts
                .next()
                .is_some_and(|actual| expected.as_os_str().eq_ignore_ascii_case(actual.as_os_str()))
        })
        && !parts.any(|part| part == std::path::Component::ParentDir)
}

fn display_project_index(session: &SessionMeta, projects: &[Project]) -> Option<usize> {
    projects
        .iter()
        .enumerate()
        .filter(|(_, p)| session_belongs_to_project(session, &p.name, &p.path))
        .max_by_key(|(_, p)| p.path.trim_end_matches(['/', '\\']).len())
        .map(|(index, _)| index)
}

/// A lower-cased, separator-normalized spelling of a path for comparing metadata without touching
/// the disk. Trailing separators are dropped; a non-RootDir empty result means "no path".
fn normalized_path_key(path: &str) -> Option<String> {
    let mut key: String = path
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .map(|character| match character {
            '\\' => '/',
            other => other.to_ascii_lowercase(),
        })
        .collect();
    while key.len() > 3 && key.ends_with('/') {
        key.pop();
    }
    (!key.is_empty()).then_some(key)
}

fn filter_menubar_sessions(
    sessions: &[SessionMeta],
    projects: &[Project],
    hits: &[ContentHit],
    query: &str,
    labels: &crate::ui_state::UiState,
) -> Vec<MenubarFilterSession> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let projects = projects::SearchNames::new(projects, labels);
    let hit_lines: HashMap<&str, &str> = hits
        .iter()
        .map(|hit| (hit.session_id.as_str(), hit.line.as_str()))
        .collect();
    let mut rows = Vec::new();
    for session in super::search::newest_first(sessions) {
        let (project, project_matches) = projects.session(session, &query);
        let title_matches = super::search::contains_lower(&session.title, &query);
        let hit = hit_lines.get(session.id.as_str()).copied();
        if !title_matches && !project_matches && hit.is_none() {
            continue;
        }
        let title = if session.title.trim().is_empty() {
            "(no title)".to_owned()
        } else {
            session.title.clone()
        };
        let detail = if let Some(line) = hit {
            if session.archived {
                format!("archived \u{b7} {line}")
            } else {
                line.to_owned()
            }
        } else {
            let project = project.unwrap_or("No project");
            if session.archived {
                format!("{project} \u{b7} archived")
            } else {
                project.to_owned()
            }
        };
        rows.push(MenubarFilterSession {
            id: session.id.clone(),
            title,
            detail,
            archived: session.archived,
        });
        if rows.len() >= 60 {
            break;
        }
    }
    rows
}

/// Record an unexpected turn failure in the journal, unless the turn already wrote its end.
fn persist_unexpected_failure(files: &barehand_core::session::SessionFiles, summary: &str) {
    let mut ended = false;
    barehand_core::session::visit_journal(files, |event| {
        ended = matches!(event, barehand_core::session::JournalEvent::TurnEnd { .. });
    });
    if ended {
        return;
    }
    let _ = barehand_core::session::append_journal(
        files,
        &barehand_core::session::JournalEvent::TurnEnd {
            status: "error".to_owned(),
            summary: summary.to_owned(),
            ts: now_unix(),
        },
    );
}

/// Fresh image pastes stay in memory. Returned images already have a session-local name.
fn store_draft(text: &str, attachments: &[attachments::PendingAttachment]) -> Option<crate::drafts::StoredDraft> {
    let files: Vec<_> = attachments
        .iter()
        .filter_map(|attachment| {
            Some(match &attachment.kind {
                attachments::PendingKind::ReturnedImage { name, stored, .. } => {
                    crate::drafts::StoredFile::ReturnedImage {
                        stored: stored.clone(),
                        name: name.clone(),
                    }
                }
                attachments::PendingKind::Image(image) => crate::drafts::StoredFile::ReturnedImage {
                    stored: image.returned_file.clone()?,
                    name: image.name.clone(),
                },
                attachments::PendingKind::Audio(audio) => audio.stored(),
                attachments::PendingKind::File(file) => file.stored(),
            })
        })
        .collect();
    if text.is_empty() && files.is_empty() {
        None
    } else {
        Some(crate::drafts::StoredDraft {
            text: text.to_owned(),
            files,
        })
    }
}

/// Keep media in its stored form when merging unsent input on shutdown.
fn append_waiting_stored(draft: &mut crate::drafts::StoredDraft, message: outbox::WaitingMessage) {
    append_draft_text(&mut draft.text, message.text);
    draft
        .files
        .extend(message.attachments.into_iter().map(|attachment| match attachment {
            outbox::WaitingAttachment::File(file) => file.stored(),
            outbox::WaitingAttachment::Image { name, stored } => {
                crate::drafts::StoredFile::ReturnedImage { name, stored }
            }
            outbox::WaitingAttachment::Audio(audio) => audio.stored(),
        }));
}

fn append_draft_text(text: &mut String, more: String) {
    if text.is_empty() {
        *text = more;
    } else if !more.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&more);
    }
}

fn returned_image(
    ctx: &Context,
    id: u64,
    dir: &Path,
    name: String,
    stored: String,
) -> Result<attachments::PendingAttachment, String> {
    let path = dir.join(&stored);
    if !barehand_core::paths::is_safe_component(&stored)
        || !path.symlink_metadata().is_ok_and(|m| m.file_type().is_file())
    {
        return Err(name);
    }
    let mut attachment = attachments::read_image_attachment(ctx, id, &path)?;
    if let attachments::PendingKind::Image(image) = &mut attachment.kind {
        image.name = name;
        image.returned_file = Some(stored);
    }
    Ok(attachment)
}

fn restore_stored_draft(
    stored: crate::drafts::StoredDraft,
    next_id: &mut u64,
    images: Option<(&Context, &Path)>,
) -> Option<ComposerDraft> {
    let mut attachments = Vec::with_capacity(stored.files.len());
    for file in stored.files {
        let (name, size, content) =
            match file {
                crate::drafts::StoredFile::ReturnedImage { name, stored } => {
                    if let Some((ctx, dir)) = images
                        && barehand_core::paths::is_safe_component(&stored)
                    {
                        let attachment = returned_image(ctx, *next_id, dir, name.clone(), stored.clone())
                            .unwrap_or_else(|_| attachments::PendingAttachment {
                                id: *next_id,
                                kind: attachments::PendingKind::ReturnedImage {
                                    name,
                                    stored,
                                    missing: true,
                                },
                            });
                        attachments.push(attachment);
                        *next_id = next_id.wrapping_add(1);
                    }
                    continue;
                }
                crate::drafts::StoredFile::Text { name, size, content } => {
                    (name, size, attachments::PendingFileContent::Text(content))
                }
                crate::drafts::StoredFile::Path { name, size, path } => {
                    let path = PathBuf::from(path);
                    if !path.is_file() {
                        continue;
                    }
                    (name, size, attachments::PendingFileContent::Path(path))
                }
                crate::drafts::StoredFile::Audio {
                    name,
                    size,
                    extension,
                    format,
                    mime,
                    path,
                } => {
                    let path = PathBuf::from(path);
                    if !path.is_file() {
                        continue;
                    }
                    let id = *next_id;
                    *next_id = next_id.wrapping_add(1);
                    attachments.push(attachments::PendingAttachment {
                        id,
                        kind: attachments::PendingKind::Audio(attachments::PendingAudio {
                            name,
                            size,
                            extension,
                            format,
                            mime,
                            path,
                        }),
                    });
                    continue;
                }
            };
        let id = *next_id;
        *next_id = next_id.wrapping_add(1);
        attachments.push(attachments::PendingAttachment {
            id,
            kind: attachments::PendingKind::File(attachments::PendingFile { name, size, content }),
        });
    }
    if stored.text.is_empty() && attachments.is_empty() {
        None
    } else {
        Some(ComposerDraft {
            text: stored.text,
            attachments,
        })
    }
}

/// Older/newer walk through the sent history; Down past the newest restores the draft.
fn history_step<'a>(
    mut history: impl Iterator<Item = &'a str>,
    nav: &mut Option<HistoryNav>,
    composer: &mut String,
    older: bool,
) -> bool {
    let index = match nav.as_ref() {
        None if older => 0,
        None => return false,
        Some(state) if older => state.index + 1,
        Some(state) if state.index > 0 => state.index - 1,
        Some(_) => {
            *composer = nav.take().unwrap().draft;
            return true;
        }
    };
    let Some(entry) = history.nth(index) else { return false };
    let state = nav.get_or_insert_with(|| HistoryNav {
        draft: composer.clone(),
        index,
        shown: String::new(),
    });
    state.index = index;
    state.shown.clear();
    state.shown.push_str(entry);
    composer.clear();
    composer.push_str(entry);
    true
}

/// Borrow only the unique entries needed for this keypress, newest first. No whole-history copies.
fn sent_history_entries<'a>(items: &'a [ConvItem], global: &'a [String]) -> impl Iterator<Item = &'a str> {
    let mut seen = HashSet::new();
    items
        .iter()
        .rev()
        .filter_map(|item| match item {
            ConvItem::User {
                text, queued: false, ..
            } => Some(text.as_str()),
            _ => None,
        })
        .chain(global.iter().rev().map(String::as_str))
        .filter(move |text| !text.is_empty() && seen.insert(*text))
}

fn export_file_name(title: &str, id: &str, extension: &str) -> String {
    let mut cleaned = String::new();
    for ch in title.chars() {
        if ch.is_control() || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    let stem = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .trim_matches(['.', '-'])
        .to_owned();
    let stem = if stem.is_empty() {
        format!("barehand-{id}")
    } else {
        format!("barehand-{}", stem.chars().take(80).collect::<String>())
    };
    format!("{stem}.{extension}")
}

fn branch_session(store: &SessionStore, meta: &SessionMeta, request: &BranchRequest) -> Result<SessionMeta, String> {
    let source_files = store.files(&meta.id).map_err(|error| error.to_string())?;
    let mut doc = transcript::load(&source_files.transcript()).map_err(|error| error.to_string())?;
    let cut = conversation::branch_cut(&doc.items, request.assistant, &request.text)?;
    doc.items.truncate(cut);
    store
        .create_with(&meta.cwd, |new_files, branch| {
            barehand_core::journal::copy_reply_prefix(
                &source_files.journal(),
                &new_files.journal(),
                request.assistant,
                &request.text,
            )?;
            transcript::save(&new_files.transcript(), &doc)?;
            super::reply_images::copy_prefix(&source_files.dir, &new_files.dir, request.assistant);
            for (from, to) in [
                (source_files.images(), new_files.images()),
                (source_files.audio(), new_files.audio()),
                (source_files.outputs(), new_files.outputs()),
                (
                    source_files.dir.join("snapshots.json"),
                    new_files.dir.join("snapshots.json"),
                ),
                (source_files.state_meta(), new_files.state_meta()),
            ] {
                copy_session_files(&from, &to)?;
            }
            if !meta.title.trim().is_empty() {
                branch.title.clone_from(&meta.title);
            }
            if !branch.title.ends_with("(branch)") {
                branch.title.push_str(" (branch)");
            }
            branch.project.clone_from(&meta.project);
            branch.provider.clone_from(&meta.provider);
            branch.model.clone_from(&meta.model);
            branch.effort.clone_from(&meta.effort);
            branch.connection.clone_from(&meta.connection);
            Ok(())
        })
        .map_err(|error| error.to_string())
}

/// Copy only local regular files. Do not traverse junctions or links in a
/// restored conversation, or recurse on the thread stack for deep trees.
fn copy_session_files(from: &Path, to: &Path) -> barehand_core::Result<()> {
    use barehand_core::Error;
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let mut pending = vec![(from.to_owned(), to.to_owned())];
    while let Some((source, target)) = pending.pop() {
        let meta = match source.symlink_metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && source == from => continue,
            Err(error) => return Err(Error::io(source, error)),
        };
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            continue;
        }
        if meta.is_file() {
            std::fs::copy(&source, &target).map_err(|e| Error::io(&source, e))?;
        } else if meta.is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| Error::io(&target, e))?;
            for entry in std::fs::read_dir(&source).map_err(|e| Error::io(&source, e))? {
                let entry = entry.map_err(|e| Error::io(&source, e))?;
                pending.push((entry.path(), target.join(entry.file_name())));
            }
        }
    }
    Ok(())
}

fn turn_notification(language: Language, title: &str, outcome: &TurnOutcome) -> (String, Option<ToastMark>) {
    let (label, mark) = match outcome.status {
        TurnStatus::Replied => (t(language, " is done", "已完成"), Some(ToastMark::Success)),
        TurnStatus::Error => (t(language, " failed", "失败"), Some(ToastMark::Failure)),
        TurnStatus::Interrupted => (t(language, " was stopped", "已停止"), None),
        TurnStatus::ContextFull => (
            t(language, " ran out of context", "上下文已满"),
            Some(ToastMark::Failure),
        ),
        TurnStatus::Refused => (t(language, " was refused", "已被拒绝"), Some(ToastMark::Failure)),
    };
    let mut text = format!("“{title}”{label}");
    if outcome.status == TurnStatus::Replied {
        return (text, mark);
    }
    let mut chars = crate::compact_chars(&outcome.summary);
    if let Some(first) = chars.next() {
        text.push_str(t(language, ": ", "："));
        text.push(first);
        text.extend(chars.by_ref().take(159));
        if chars.next().is_some() {
            text.push('…');
        }
    }
    (text, mark)
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;
