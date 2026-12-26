//! The window's immediate-mode application: FreeHand's page layout drawn with the measured theme,
//! backed by the same turn engine the delegate CLI uses.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use barehand_agent::{
    AgentEvent, ModelUpdate, Start, SteerMessage, TurnConfig, TurnOutcome, TurnStatus, UserAudio, UserImage,
    prompt_cache_key, run_turn, run_turn_with_steer, shell_tool,
};
use barehand_core::CancelToken;
use barehand_core::config::{Config, Density, FontChoice, Language, LeaveMode, Project, ThemeMode};
use barehand_core::models::{ConnectionConfig, ModelEntry, ModelRef, ServiceAuth};
use barehand_core::paths::Paths;
use barehand_core::script::ShellInstance;
use barehand_core::session::{SessionMeta, SessionStore, store_audio, store_image, title_from_message};
use barehand_core::time::now_unix;
use barehand_core::transcript;
use barehand_http::{HttpTimeouts, RetryPolicy, Transport, WinHttpTransport};
use barehand_platform::instance_cap::{self, ActiveDelegate};
use barehand_platform::power::PowerGuard;
use barehand_provider::{CompletionRequest, FinishReason, StreamSink, complete};
use barehand_ui::brand::{BrandCache, LOCKUP_ASPECT, TAGLINE_ASPECT};
use barehand_ui::fonts;
use barehand_ui::icons::{GlyphStyle, IconCache};
use barehand_ui::motion;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, card, layout_text, line, paint_galley, wash};
use egui::{Color32, Context, CursorIcon, FontId, Id, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2};
use winit::event_loop::EventLoopProxy;

use super::char_to_byte;
use super::context_menu::{ContextAction, ContextMenu};
use super::find;
use super::search::{ContentHit, HistorySearch};
use super::sidebar_history::{self, FocusToken, PageKind, State as SidebarHistory};
use crate::connections::{
    ModelChoice, ModelResolveError, ResolvedConnection, capture_connection, connection_default_effort, default_model,
    extra_body_for, resolve_connections, resolve_model, turn_wire,
};
use crate::gui::UserEvent;
use crate::gui::attachments;
use crate::gui::conversation::{self, BranchRequest, ConvItem, ConversationUiState, LiveTurn, RetryRequest};
use crate::gui::i18n::t;
use crate::gui::timeline;
use crate::model_discovery;
use crate::shells;

#[path = "branch_chip.rs"]
mod branch_chip;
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
#[path = "rewind_dialog.rs"]
mod rewind_dialog;
#[path = "settings.rs"]
mod settings;
#[path = "shortcuts.rs"]
mod shortcuts;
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

const HEADER_HEIGHT: f32 = 64.0;
const CAPTION_WIDTH: f32 = 12.0 + 3.0 * 34.0;
const PANEL_TOGGLE_SPACE: f32 = 30.0 + 8.0;
/// Depth of the soft transition from the header into the conversation.
const HEADER_FADE: f32 = 14.0;
const HEADER_CRUMB_SIZE: f32 = 11.0;
const HEADER_TITLE_SIZE: f32 = 14.0;
const HEADER_TITLE_LINE: f32 = 21.0;
const BODY_LINE: f32 = 1.55;
const COMPOSER_SCROLL_GUTTER: f32 = 10.0;
/// A sign-in provider's live model list is refreshed at startup and when the picker opens
/// after this interval. Earlier failed attempts retry no faster than `AUTH_MODELS_RETRY`.
const AUTH_MODELS_FRESH: Duration = Duration::from_secs(600);
const AUTH_MODELS_RETRY: Duration = Duration::from_secs(60);
const CLOSE_ARM_WINDOW: Duration = Duration::from_secs(5);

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
    let safe_bottom = (header_height - HEADER_FADE - 2.0).max(0.0);
    let block_top = (safe_bottom - (crumb_height + HEADER_TITLE_LINE)).max(0.0);
    (
        Pos2::new(title_x, block_top),
        Pos2::new(title_x, block_top + crumb_height),
    )
}

/// Whether a close request must be held back for a second confirmation. All Windows close routes
/// reach `App::confirm_close` through the native `WM_CLOSE`/`CloseRequested` gate, so this policy
/// is shared rather than repeated in each title-bar button.
fn close_should_wait(running: bool, armed_until: Option<Instant>, now: Instant) -> bool {
    running && !armed_until.is_some_and(|until| until > now)
}

/// The native caption regions of the title strip: everything except the controls the app has
/// placed there. This is a guillotine subtraction, so the returned rectangles never overlap and
/// any point in the strip is either in exactly one region or in an exclusion.
fn titlebar_regions(strip: Rect, exclusions: &[Rect]) -> Vec<Rect> {
    let mut regions = vec![strip];
    for exclusion in exclusions {
        let exclude = exclusion.intersect(strip);
        if !exclude.is_positive() {
            continue;
        }
        let mut next = Vec::with_capacity(regions.len() + 3);
        for region in regions {
            if !region.intersects(exclude) {
                next.push(region);
                continue;
            }
            if exclude.top() > region.top() {
                next.push(Rect::from_min_max(region.min, Pos2::new(region.right(), exclude.top())));
            }
            if exclude.bottom() < region.bottom() {
                next.push(Rect::from_min_max(
                    Pos2::new(region.left(), exclude.bottom()),
                    region.max,
                ));
            }
            let middle_top = exclude.top().max(region.top());
            let middle_bottom = exclude.bottom().min(region.bottom());
            if middle_bottom > middle_top {
                if exclude.left() > region.left() {
                    next.push(Rect::from_min_max(
                        Pos2::new(region.left(), middle_top),
                        Pos2::new(exclude.left(), middle_bottom),
                    ));
                }
                if exclude.right() < region.right() {
                    next.push(Rect::from_min_max(
                        Pos2::new(exclude.right(), middle_top),
                        Pos2::new(region.right(), middle_bottom),
                    ));
                }
            }
        }
        regions = next;
    }
    regions
        .into_iter()
        .filter(|region| region.width() > 0.5 && region.height() > 0.5)
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LabelDrag {
    Idle,
    Armed,
    Dragging,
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

    fn after_layout(&mut self, ctx: &Context) {
        if *self == Self::Armed
            && ctx.input(|i| i.pointer.moved_beyond_click())
            && !egui::DragAndDrop::has_any_payload(ctx)
            && let Some(text) = ctx
                .plugin::<egui::text_selection::LabelSelectionState>()
                .lock()
                .selected_text()
        {
            egui::DragAndDrop::set_payload(
                ctx,
                egui::text_selection::DraggedText {
                    text,
                    source: None,
                    source_range: None,
                },
            );
            *self = Self::Dragging;
            ctx.request_repaint();
        }
    }
}

/// Rows the find bar examines per frame while a query scans a long history.
const FIND_ROWS_PER_FRAME: usize = 512;
const SIDEBAR_PAD: f32 = 12.0;
/// Navigation rows include vertical padding around their label; add only this much before the
/// Conversations heading so its visible top matches the logo-to-action gap.
const SIDEBAR_NAV_GAP: f32 = 13.0;
/// Session rows end at their rounded wash, so a section heading needs the full optical gap plus
/// the six points its own row reserves above the label.
const SIDEBAR_SECTION_GAP: f32 = 22.0;
/// The fixed history header: a 32 px back row, a 30 px search field and the gaps around them.
const SIDEBAR_HISTORY_BACK_HEIGHT: f32 = 32.0;
const SIDEBAR_HISTORY_SEARCH_HEIGHT: f32 = 30.0;
const SIDEBAR_HISTORY_BACK_GAP: f32 = 6.0;
const SIDEBAR_HISTORY_SEARCH_GAP: f32 = 8.0;
const SIDEBAR_HISTORY_HEADER_HEIGHT: f32 =
    SIDEBAR_HISTORY_BACK_HEIGHT + SIDEBAR_HISTORY_BACK_GAP + SIDEBAR_HISTORY_SEARCH_HEIGHT + SIDEBAR_HISTORY_SEARCH_GAP;
/// A View all row and a period heading use the same fixed rhythm as a project row.
const SIDEBAR_VIEW_ALL_HEIGHT: f32 = 30.0;
const SIDEBAR_HISTORY_PERIOD_HEIGHT: f32 = 30.0;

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
    rows: usize,
    bytes: u64,
    optimistic: Vec<ConvItem>,
}

impl HistoryLoading {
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
    Branch(Box<SessionMeta>),
    Export(PathBuf),
}

struct Rewound {
    session: String,
    index: u32,
    draft: ComposerDraft,
    retry: bool,
    warning: Option<String>,
}

enum WorkerMessage {
    History(Box<HistoryLoaded>),
    Delegates(Vec<ActiveDelegate>),
    Event {
        session_id: String,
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
        title: String,
    },
    AuthModels {
        connection_id: String,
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
fn start_delegate_monitor(paths: Paths, tx: WorkerSender, stop: Arc<AtomicBool>) {
    let _ = thread::Builder::new()
        .name("barehand-activity-monitor".into())
        .spawn(move || {
            let mut previous = Vec::new();
            while !stop.load(Ordering::Acquire) {
                if let Ok(mut delegates) = instance_cap::active_delegates(&paths) {
                    delegates.sort_by(|a, b| a.id.cmp(&b.id));
                    if delegates != previous {
                        previous.clone_from(&delegates);
                        if !tx.send(WorkerMessage::Delegates(delegates)) {
                            break;
                        }
                    }
                }
                thread::sleep(Duration::from_secs(1));
            }
        });
}

/// Background helpers only need the final text.
struct IgnoreStreamText;

impl StreamSink for IgnoreStreamText {
    fn on_text(&mut self, _delta: &str) {}
}

/// One small, tool-less auxiliary call (automatic title) on `model` at `effort`. Its tokens are
/// intentionally not recorded in the run's token totals.
///
/// The one call an automatic conversation title makes: the default provider's default model, at
/// that model's lowest reasoning effort. The title is a naming task, so it must cost the cheapest
/// request the default model accepts, and it must not follow the conversation's own model - that
/// model may be a reasoning heavyweight, may have changed, or may be gone by the time the first
/// reply lands.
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
        model: choice.reference.model.clone(),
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

struct Toast {
    text: String,
    started: Instant,
    until: Instant,
    mark: Option<&'static str>,
    session: Option<String>,
}

/// Where a toast is drawn relative to its resting place: the reference's arrival is 10 points
/// low at 96% with a slight overshoot, and its exit 4 points low at 98%.
fn toast_arrival(toast: &Toast, now: Instant, animate: bool) -> egui::emath::TSTransform {
    if !animate {
        return egui::emath::TSTransform::IDENTITY;
    }
    let remaining = toast.until.saturating_duration_since(now).as_secs_f32();
    let leave = barehand_ui::motion::ENTER_SECONDS;
    if remaining < leave {
        let out = 1.0 - remaining / leave;
        return egui::emath::TSTransform {
            scaling: 1.0 - 0.02 * out,
            translation: Vec2::new(0.0, 4.0 * out),
        };
    }
    let arrive = barehand_ui::motion::toast_ease(
        (now.saturating_duration_since(toast.started).as_secs_f32() / barehand_ui::motion::TOAST_SECONDS).min(1.0),
    );
    egui::emath::TSTransform {
        scaling: 0.96 + 0.04 * arrive,
        translation: Vec2::new(0.0, 10.0 * (1.0 - arrive)),
    }
}

/// Fade paint only: toast hit boxes remain fixed and the long readable plateau sleeps.
fn toast_frame(toast: &Toast, now: Instant, animate: bool) -> (f32, Duration) {
    let remaining = toast.until.saturating_duration_since(now);
    if !animate {
        return (1.0, remaining);
    }
    let enter = Duration::from_secs_f32(barehand_ui::motion::ENTER_SECONDS);
    let elapsed = now.saturating_duration_since(toast.started);
    if elapsed < enter || remaining < enter {
        let alpha = barehand_ui::motion::ease_out(elapsed.as_secs_f32() / enter.as_secs_f32())
            * barehand_ui::motion::smoothstep(remaining.as_secs_f32() / enter.as_secs_f32());
        (alpha, Duration::ZERO)
    } else {
        (1.0, remaining - enter)
    }
}

fn dock_sidebar(width: f32, preferred: bool, drawer_open: bool) -> bool {
    preferred && width > 760.0 && !(drawer_open && width <= 1320.0)
}

/// Slide-ghost group for content inside the sidebar. When the sidebar withdraws as a whole, the
/// group is cancelled instead of replaying the compact sections or history page as an exit.
fn sidebar_slide_group() -> Id {
    Id::unique("sidebar-slide-group")
}

/// True when the pointer is over the main page, not a foreground sheet, menu or dialog.
///
/// Settings and the other overlays sit in a higher layer and own their pointer input. The log is
/// drawn underneath them every frame, so it must not treat a click or wheel over an overlay as
/// taking over the reading position (that could disarm follow or drop a reading anchor).
fn pointer_owns_main_layer(ctx: &Context, position: Pos2) -> bool {
    ctx.layer_id_at(position)
        .is_some_and(|layer| layer.order == egui::Order::Background)
}

/// The width an open Workbench drawer settles at for this window and sidebar.
///
/// The drawer is sized from the sidebar's settled width, not its animated width, so the drawer
/// itself does not move while the sidebar slides.
fn drawer_settled_width(window_width: f32, sidebar_settled: f32, drawer_preferred: f32) -> f32 {
    if window_width <= 760.0 {
        window_width.min(640.0)
    } else {
        let max = (window_width - sidebar_settled - 350.0)
            .max(340.0)
            .min((window_width * 0.42).max(340.0));
        drawer_preferred.clamp(340.0, 900.0).min(max)
    }
}

/// The main-page width the layout settles at for a drawer of `drawer_width` (`0` when the drawer
/// is fully closed).
fn main_drawer_widths(window_width: f32, drawer_width: f32, sidebar_settled: f32) -> (f32, f32) {
    let narrow = window_width <= 760.0;
    let main_right = if drawer_width > 0.0 && !narrow {
        window_width - drawer_width
    } else {
        window_width
    };
    (drawer_width, (main_right - sidebar_settled).max(0.0))
}

/// Reversible slide geometry for the Workbench drawer and the page beside it.
///
/// Returns `(main_right, drawer_translate_x)`. The drawer itself is painted at its settled rect
/// `[window_right - target_width, window_right]` and shifted by `drawer_translate_x`, so its painted
/// left edge always equals `main_right` on desktop: the Session Log / Composer right edge and the
/// drawer's left edge travel as one seam with no gap, overlap or mid-frame jump.
fn workbench_slide_geometry(window_right: f32, target_width: f32, progress: f32, narrow: bool) -> (f32, f32) {
    let p = progress.clamp(0.0, 1.0);
    if narrow {
        (window_right, target_width * (1.0 - p))
    } else {
        (window_right - target_width * p, target_width * (1.0 - p))
    }
}

/// Composer `(x, width)` on a frame whose page rect is `main_rect` while its settled width is
/// `measure_dock_w`. Width only changes if the settled column itself is narrower than the visible
/// page (narrow screens); otherwise the box keeps its width and glides with the page centre.
///
/// While a slide is in flight the box keeps the width it wrapped at even when the page is already
/// narrower: the departing drawer covers its right end, which is a slide, while clamping it to the
/// moving page would rewrap the composer on every frame of the animation.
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
    label: String,
    efforts: Vec<String>,
    effort: Option<String>,
    initial: String,
}

struct WorkerHandle {
    cancel: CancelToken,
    steer: Sender<SteerMessage>,
    model_updates: Arc<Mutex<Option<ModelUpdate>>>,
    unconfirmed: Option<Submitted>,
}

enum Submitted {
    Draft(ComposerDraft),
    Queued(outbox::WaitingMessage),
}

/// The running session owns a single live row across model calls. TurnStarted resets
/// its per-call contents, not its lifetime or elapsed-time origin.
fn apply_live_event(live: &mut HashMap<String, LiveTurn>, id: &str, event: &AgentEvent) {
    if let Some(turn) = live.get_mut(id) {
        turn.apply(event);
    }
}

/// How long a timeline jump keeps re-aiming its target before it trusts the layout.
const TIMELINE_JUMP_MIN_SECONDS: f32 = 0.35;
const TIMELINE_JUMP_MAX_SECONDS: f32 = 4.0;
/// How long a finished reply may wait for its persisted row before the old anchor is dropped.
const FINISH_ANCHOR_MAX_SECONDS: f32 = 4.0;

/// A timeline click that is still aiming at its destination. Images arriving above the target
/// change its content position, so each frame re-checks where the item actually is.
struct TimelineJump {
    session: String,
    index: usize,
    started: Instant,
    settled_frames: u8,
}

/// The reading position of a streaming reply that just finished. The old top is stored in content
/// coordinates so a finished-history reload can be corrected without relying on the moving live
/// "Working" line.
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

/// A find result that has scrolled to its item but is waiting a few frames for the target text to
/// be laid out so it can centre the exact occurrence instead.
struct FindScroll {
    session: String,
    target: usize,
    ordinal: usize,
    frames_left: u8,
    last_y: Option<f32>,
    stable_frames: u8,
}

struct TrayFileItem {
    id: u64,
    rect: Rect,
    name: String,
    small: String,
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

/// One outstanding durable write per window. Rapid view changes only dirty the latest
/// state; they never queue entire stale copies of all drafts or race two atomic renames.
#[derive(Default)]
struct ProfileWrites {
    ui: bool,
    drafts: bool,
    pending: Option<super::background::Worker<std::io::Result<()>>>,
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

/// `#thumbs .file` uses `align-self: flex-end`, while file cards and image thumbs stay at the
/// row's top. The row height is already included in the tray, so this only moves the chips
/// inside their row.
fn align_tray_file_chips(files: &mut [TrayFileItem], images: &[TrayImageItem]) {
    let mut first = 0;
    let mut image = 0;
    while first < files.len() {
        let top = files[first].rect.top();
        let mut end = first + 1;
        while end < files.len() && (files[end].rect.top() - top).abs() < 0.01 {
            end += 1;
        }
        while image < images.len() && images[image].rect.top() < top - 0.01 {
            image += 1;
        }
        let mut bottom = files[first..end]
            .iter()
            .map(|item| item.rect.bottom())
            .fold(top, f32::max);
        while image < images.len() && (images[image].rect.top() - top).abs() < 0.01 {
            bottom = bottom.max(images[image].rect.bottom());
            image += 1;
        }
        for file in &mut files[first..end] {
            if !file.card {
                file.rect = file.rect.translate(Vec2::new(0.0, bottom - file.rect.bottom()));
            }
        }
        first = end;
    }
}

#[derive(Clone)]
struct SidebarSession {
    id: String,
    title: String,
    updated: f64,
    busy: bool,
    unread: bool,
    failed: bool,
    draft: bool,
    pinned: bool,
}

/// The live badges one conversation row carries.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct RowStatus {
    busy: bool,
    unread: bool,
    failed: bool,
    draft: bool,
}

/// Grouping/title copies are rebuilt only with the session index or project configuration.
/// Badges are refreshed only when the set of live conversations changes, so a quiet frame costs
/// nothing per row however many conversations the sidebar holds; sorting follows a ranking change.
#[derive(Default)]
struct SidebarRows {
    valid: bool,
    /// Bumped whenever the rows or their badges change. History pages use it to recompute their
    /// matches without mistaking a background refresh for a search result replacement.
    generation: u64,
    projects: Vec<Project>,
    pinned: Vec<SidebarSession>,
    loose: Vec<SidebarSession>,
    project_rows: Vec<Vec<SidebarSession>>,
    /// The badge set the rows were last refreshed from.
    status_key: Vec<(String, RowStatus)>,
}

/// The sidebar list's painting surface: its ui, context, clipped painter and content column.
///
/// `now` is read once per painted frame rather than once per row: every session row shows a
/// relative age, and the clock cannot change its answer meaningfully between two rows of the same
/// frame.
struct SidebarCanvas<'a> {
    ui: &'a mut Ui,
    ctx: &'a Context,
    painter: &'a egui::Painter,
    x: f32,
    width: f32,
    now: f64,
}

/// One resolved history row. Session rows and project rows keep the same widgets as the compact
/// sidebar, so pin/archive/menu/new actions behave identically on a history page.
enum HistoryListRow<'a> {
    Session {
        row: &'a SidebarSession,
        current: bool,
    },
    Project {
        project: &'a Project,
        here: bool,
        count: usize,
    },
}

/// Actions discovered while painting a history list. They are applied after the surface's marks so
/// a navigation request can choose the direction of the outgoing ghost.
#[derive(Default)]
struct HistoryRowActions {
    open: Option<String>,
    session_menu: Option<(String, Pos2)>,
    project_menu: Option<(Project, Pos2)>,
    new_in_project: Option<String>,
    browse: Option<(PageKind, Option<String>, FocusToken)>,
}

impl SidebarRows {
    fn prepare(&mut self, sessions: &[SessionMeta], projects: &[Project], active: &HashMap<&str, RowStatus>) {
        let mut rebuilt = false;
        if !self.valid || self.projects != projects {
            rebuilt = true;
            self.projects = projects.to_vec();
            self.pinned.clear();
            self.loose.clear();
            self.project_rows = vec![Vec::new(); projects.len()];
            let mut by_name = HashMap::with_capacity(projects.len());
            let mut by_path = HashMap::with_capacity(projects.len());
            for (i, project) in projects.iter().enumerate() {
                by_name.entry(project.name.as_str()).or_insert(i);
                by_path.entry(project.path.as_str()).or_insert(i);
            }
            for session in sessions {
                let row = SidebarSession {
                    id: session.id.clone(),
                    title: if session.title.trim().is_empty() {
                        "(no title)".to_owned()
                    } else {
                        session.title.clone()
                    },
                    updated: session.updated,
                    busy: false,
                    unread: false,
                    failed: false,
                    draft: false,
                    pinned: session.pinned,
                };
                if session.pinned {
                    self.pinned.push(row);
                    continue;
                }
                let group = session
                    .project
                    .as_deref()
                    .and_then(|name| by_name.get(name))
                    .or_else(|| by_path.get(session.cwd.as_str()));
                if let Some(&index) = group {
                    self.project_rows[index].push(row);
                } else {
                    self.loose.push(row);
                }
            }
            self.valid = false; // the rebuilt groups still need their initial sort
        }
        let mut key: Vec<(String, RowStatus)> = active.iter().map(|(id, status)| ((*id).to_owned(), *status)).collect();
        key.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let refresh = rebuilt || key != self.status_key;
        self.status_key = key;
        let mut changed = rebuilt;
        if refresh || !self.valid {
            changed = true;
            for rows in std::iter::once(&mut self.pinned)
                .chain(std::iter::once(&mut self.loose))
                .chain(&mut self.project_rows)
            {
                let mut resort = !self.valid;
                for row in rows.iter_mut() {
                    let status = active.get(row.id.as_str()).copied().unwrap_or_default();
                    resort |= (row.busy, row.unread, row.draft) != (status.busy, status.unread, status.draft);
                    row.busy = status.busy;
                    row.unread = status.unread;
                    row.failed = status.failed;
                    row.draft = status.draft;
                }
                if resort {
                    sort_sidebar_sessions(rows);
                }
            }
        }
        if changed {
            self.generation = self.generation.wrapping_add(1);
        }
        self.valid = true;
    }
}

struct SidebarFilterSession {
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

/// A timeline is an overview, not another widget for every historical row. Keep the source indices
/// once per snapshot and at most one clickable tick per twelve points of rail height. Weak ownership
/// lets an optimistic user append modify a uniquely-owned snapshot without cloning its history.
#[derive(Default)]
struct TimelineCache {
    source: Weak<Vec<ConvItem>>,
    all: Vec<timeline::Tick>,
    visible: Vec<timeline::Tick>,
    slots: usize,
}

impl TimelineCache {
    fn prepare(&mut self, items: &Arc<Vec<ConvItem>>, height: f32) -> &[timeline::Tick] {
        let source = Arc::downgrade(items);
        let changed = !self.source.ptr_eq(&source);
        if changed {
            self.source = source;
            self.all.clear();
            let mut final_outputs = 0u32;
            for (index, item) in items.iter().enumerate() {
                match item {
                    ConvItem::User { user_index, .. } => self.all.push(timeline::Tick {
                        index,
                        user: true,
                        ordinal: user_index.saturating_add(1),
                    }),
                    ConvItem::Assistant { final_reply: true, .. } => {
                        final_outputs = final_outputs.saturating_add(1);
                        self.all.push(timeline::Tick {
                            index,
                            user: false,
                            ordinal: final_outputs,
                        });
                    }
                    _ => {}
                }
            }
        }
        let slots = ((((height - 20.0).max(0.0) / 12.0).floor() as usize).saturating_add(1)).clamp(2, 2048);
        if changed || self.slots != slots {
            self.slots = slots;
            self.visible.clear();
            let count = self.all.len().min(slots);
            for ordinal in 0..count {
                let index = if count > 1 {
                    ordinal * (self.all.len() - 1) / (count - 1)
                } else {
                    0
                };
                let tick = &self.all[index];
                self.visible.push(timeline::Tick {
                    index: tick.index,
                    user: tick.user,
                    ordinal: tick.ordinal,
                });
            }
        }
        &self.visible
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
    Browse,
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
    /// Sign-in providers whose live catalogue request is in flight.
    auth_model_refreshing: HashSet<String>,
    /// Last catalogue attempt per connection, including failed attempts.
    auth_model_attempted_at: HashMap<String, Instant>,
    /// Last successful catalogue refresh per connection.
    auth_model_refreshed_at: HashMap<String, Instant>,
    engine: Option<ShellInstance>,
    sessions: Vec<SessionMeta>,
    delegates: Vec<ActiveDelegate>,
    delegate_monitor_stop: Arc<AtomicBool>,
    activity_details: HashMap<String, String>,
    sidebar_rows: SidebarRows,
    project_availability: super::background::Snapshot<HashSet<String>>,
    project_availability_key: Vec<Project>,
    store: SessionStore,
    focused: bool,
    file_drag_active: bool,
    composer: String,
    mention: mentions::State,
    slash: slash::State,
    /// Personal Markdown commands, independent of the current project.
    user_commands: super::background::Snapshot<Vec<user_commands::Command>>,
    /// Side Chat output per composer key: `""` for the new conversation, otherwise the session id.
    side_chats: HashMap<String, side_chat::Chat>,
    /// The single active Side Chat worker of each composer key.
    side_running: HashMap<String, u64>,
    /// Unique id and fresh temporary folder for each Side Chat message.
    next_side_worker: u64,
    /// Conversations that already used their one automatic title request in this run.
    title_attempted: HashSet<String>,
    /// Conversations whose `on_session_start` hooks have already run in this app run.
    hooks_started: HashSet<String>,
    history_nav: Option<HistoryNav>,
    sent_history: Vec<String>,
    drafts: HashMap<String, ComposerDraft>,
    profile_writes: ProfileWrites,
    ui_state: crate::ui_state::UiState,
    view_new: bool,
    view_session: Option<String>,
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
    /// Whether the pending scroll to the latest row glides; opening a session jumps instead.
    conversation_scroll_smooth: bool,
    /// Whether the log was at its latest row on the previous frame, for the back-to-latest button
    /// and the reply-finish anchor. Live follow itself is armed by the scroll area's own intent
    /// state, so a 2 px slack here cannot re-arm a reader's manual scroll.
    conversation_at_bottom: bool,
    /// Last rendered log scroll offset, used to pin the viewport while a node expands.
    conversation_scroll_offset: f32,
    /// A one-frame offset applied before the next log render (reply-finish anchoring).
    conversation_scroll_override: Option<f32>,
    /// Screen rectangle of the log viewport in the previous frame.
    conversation_viewport: Option<Rect>,
    timeline_jump: Option<TimelineJump>,
    finish_anchor: Option<FinishAnchor>,
    pending_final: Option<PendingFinalReply>,
    find: find::State,
    find_source: Weak<Vec<ConvItem>>,
    find_scroll: Option<FindScroll>,
    workers: HashMap<String, WorkerHandle>,
    live: HashMap<String, LiveTurn>,
    waiting: HashMap<String, Vec<outbox::WaitingMessage>>,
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
    sidebar_filter: String,
    sidebar_filter_open: bool,
    sidebar_filter_focus: bool,
    sidebar_filter_last_query: String,
    sidebar_filter_rows: Vec<SidebarFilterSession>,
    sidebar_filter_projects: Vec<Project>,
    sidebar_filter_project_source: Vec<Project>,
    sidebar_filter_search: HistorySearch,
    sidebar_history: SidebarHistory,
    palette_search: HistorySearch,
    model_picker_open: bool,
    picker_catalogue: Option<Vec<model_picker::PickerModel>>,
    /// The last maximized state reported by the host; icon and click both use it.
    window_maximized: bool,
    /// Interactive controls inside the top strip; every other square is native title bar.
    titlebar_exclusions: Vec<Rect>,
    /// Windows "Always show scroll bars" accessibility preference, mirrored into the UI policy.
    scrollbars_always_visible: bool,
    scrollbars_checked: Option<Instant>,
    /// How far the overlay sidebar has travelled in the current frame (0 when it is not present).
    sidebar_overlay_progress: f32,
    /// The width the Workbench drawer last settled at while open. The exit slide keeps it, because
    /// the closed layout has no drawer width to recompute from.
    drawer_settled_width: f32,
    /// The page width the Session Log and Composer wrapped at on the last frame no slide was in
    /// flight. Slides pin it, so a toggle never rewraps the transcript on its first frame.
    layout_main_width: f32,
    /// Whether a sidebar or Workbench slide is still travelling this frame.
    slide_in_flight: bool,
    /// Set after a Close click while a task is running; a second click before it expires exits.
    close_armed_until: Option<Instant>,
    model_search: String,
    model_search_focus: bool,
    next_model: Option<ModelRef>,
    next_effort: Option<String>,
    /// A model and effort chosen in the open picker, applied only when the picker closes.
    pending_picker_model: Option<PendingPickerModel>,
    toasts: Vec<Toast>,
    toast_clear_above: Option<f32>,
    toast_dock_rect: Option<Rect>,
    power_guard: Option<PowerGuard>,
    power_guard_mode: LeaveMode,
    composer_card_top: Option<f32>,
    toast_back_latest_top: Option<f32>,
    settings: Option<settings::SettingsState>,
    storage: super::storage::Storage,
    shortcut_recording: Option<shortcuts::ShortcutAction>,
    request_attention: bool,
    attention_active: bool,
    attention_reset: bool,
    focus_composer: bool,
    nav_open: bool,
    /// Startup recovery for an unreadable settings file, when that happened.
    config_recovery: Option<crate::config_health::Recovery>,
    config_error: Option<String>,
    /// A setup tile or settings row asking the window to open a service.
    pending_service: Option<&'static str>,
    composer_attachments: Vec<attachments::PendingAttachment>,
    imports: attachments::Imports,
    attachment_images: attachments::AttachmentImages,
    file_thumbnails: attachments::FileThumbnails,
    image_viewer: Option<image_viewer::ImageViewer>,
    next_attachment_id: u64,
    pick_files_requested: bool,
    pick_project_folder_requested: bool,
    start_picked_project: bool,
    pending_project: Option<String>,
    welcome_picker: Option<welcome_picker::State>,
    command_palette: Option<overlays::PaletteState>,
    activity_open: bool,
    workspace_open: bool,
    archived_open: bool,
    archived_project: Option<(String, String)>,
    archive_rows: super::background::Snapshot<Vec<overlays::ArchiveRow>>,
    menu: Option<overlays::MenuState>,
    context_menu: Option<ContextMenu>,
    context_focus_before: Option<egui::Id>,
    label_drag: LabelDrag,
    pending_text_drop: Option<(String, Pos2)>,
    rename_dialog: Option<overlays::RenameState>,
    delete_dialog: Option<overlays::DeleteState>,
    git_quick: Option<overlays::GitQuickState>,
    rewind_dialog: Option<rewind_dialog::RewindState>,
    overlay_suppress: bool,
    splash: Option<splash::Splash>,
    splash_considered: bool,
    sidebar_brand_rect: Option<Rect>,
    sidebar_scroll: f32,
    sidebar_scroll_max: f32,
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
        let mut sessions = store.list();
        sessions.retain(|session| !session.archived);
        let connections = resolve_connections(&cfg);
        let engine = shells::default_engine();
        let (tx, worker_rx) = mpsc::sync_channel(WORKER_QUEUE_LIMIT);
        let worker_tx = WorkerSender {
            tx,
            wake: Arc::default(),
            proxy,
        };
        let delegate_monitor_stop = Arc::new(AtomicBool::new(false));
        start_delegate_monitor(paths.clone(), worker_tx.clone(), Arc::clone(&delegate_monitor_stop));
        let terminal_proxy = worker_tx.proxy.clone();
        let terminal_wake = Arc::clone(&worker_tx.wake);
        let workbench = workbench::Workbench::with_waker(Arc::new(move || {
            if terminal_wake.claim() {
                let _ = terminal_proxy.send_event(UserEvent::Agent);
            }
        }));
        let mut app = Self {
            cfg,
            paths,
            dark,
            palette: Palette::from_dark(dark),
            icons: IconCache::new(),
            brand: BrandCache::new(),
            connections,
            auth_model_refreshing: HashSet::new(),
            auth_model_attempted_at: HashMap::new(),
            auth_model_refreshed_at: HashMap::new(),
            engine,
            sessions,
            delegates: Vec::new(),
            delegate_monitor_stop,
            activity_details: HashMap::new(),
            sidebar_rows: SidebarRows::default(),
            project_availability: super::background::Snapshot::default(),
            project_availability_key: Vec::new(),
            store,
            focused: true,
            file_drag_active: false,
            composer: String::new(),
            mention: mentions::State::default(),
            slash: slash::State::default(),
            user_commands: super::background::Snapshot::default(),
            side_chats: HashMap::new(),
            side_running: HashMap::new(),
            next_side_worker: 1,
            title_attempted: HashSet::new(),
            hooks_started: HashSet::new(),
            history_nav: None,
            sent_history: Vec::new(),
            drafts: HashMap::new(),
            profile_writes: ProfileWrites::default(),
            ui_state: crate::ui_state::UiState::default(),
            view_new: true,
            view_session: None,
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
            conversation_scroll_smooth: true,
            conversation_at_bottom: true,
            conversation_scroll_offset: 0.0,
            conversation_scroll_override: None,
            conversation_viewport: None,
            timeline_jump: None,
            finish_anchor: None,
            pending_final: None,
            find: find::State::default(),
            find_source: Weak::new(),
            find_scroll: None,
            workers: HashMap::new(),
            live: HashMap::new(),
            waiting: HashMap::new(),
            waiting_expanded: HashSet::new(),
            next_waiting_id: 0,
            worker_tx,
            worker_rx,
            unread: HashSet::new(),
            manual_unread: HashSet::new(),
            failed_sessions: HashSet::new(),
            folded_conversations: false,
            folded_projects: HashSet::new(),
            sidebar_filter: String::new(),
            sidebar_filter_open: false,
            sidebar_filter_focus: false,
            sidebar_filter_last_query: String::new(),
            sidebar_filter_rows: Vec::new(),
            sidebar_filter_projects: Vec::new(),
            sidebar_filter_project_source: Vec::new(),
            sidebar_filter_search: HistorySearch::default(),
            sidebar_history: SidebarHistory::default(),
            palette_search: HistorySearch::default(),
            model_picker_open: false,
            picker_catalogue: None,
            window_maximized: false,
            titlebar_exclusions: Vec::new(),
            scrollbars_always_visible: false,
            scrollbars_checked: None,
            sidebar_overlay_progress: 0.0,
            drawer_settled_width: 0.0,
            layout_main_width: 0.0,
            slide_in_flight: false,
            close_armed_until: None,
            model_search: String::new(),
            model_search_focus: false,
            next_model: None,
            next_effort: None,
            pending_picker_model: None,
            toasts: Vec::new(),
            toast_clear_above: None,
            toast_dock_rect: None,
            power_guard: None,
            power_guard_mode: LeaveMode::Off,
            composer_card_top: None,
            toast_back_latest_top: None,
            settings: None,
            storage: super::storage::Storage::default(),
            shortcut_recording: None,
            request_attention: false,
            attention_active: false,
            attention_reset: false,
            focus_composer: true,
            nav_open: false,
            config_recovery,
            config_error: None,
            pending_service: None,
            composer_attachments: Vec::new(),
            imports: attachments::Imports::default(),
            attachment_images: attachments::AttachmentImages::default(),
            file_thumbnails: attachments::FileThumbnails::default(),
            image_viewer: None,
            next_attachment_id: 0,
            pick_files_requested: false,
            pick_project_folder_requested: false,
            start_picked_project: false,
            pending_project: None,
            welcome_picker: None,
            command_palette: None,
            activity_open: false,
            workspace_open: false,
            archived_open: false,
            archived_project: None,
            archive_rows: Default::default(),
            menu: None,
            context_menu: None,
            context_focus_before: None,
            label_drag: LabelDrag::Idle,
            pending_text_drop: None,
            rename_dialog: None,
            delete_dialog: None,
            git_quick: None,
            rewind_dialog: None,
            overlay_suppress: false,
            splash: None,
            splash_considered: false,
            sidebar_brand_rect: None,
            sidebar_scroll: 0.0,
            sidebar_scroll_max: 0.0,
            preview_surface: None,
            preview_host_error: None,
            workbench,
            branch_chip: branch_chip::BranchChip::default(),
        };
        app.load_drafts(ctx);
        app.restore_draft();
        app.load_ui_state();
        app.restore_last_view();
        // Side chats are temporary by design; nothing from an earlier run is resumed.
        let _ = std::fs::remove_dir_all(app.paths.root().join("side-chat"));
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
        app.refresh_auth_models(false);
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
        self.save_config();
    }

    fn save_config(&mut self) {
        match crate::config_health::save(&self.cfg, &self.paths) {
            Ok(()) => self.config_error = None,
            Err(error) => self.config_error = Some(error.to_string()),
        }
    }

    fn handle_shortcuts(&mut self, ctx: &Context, width: f32) {
        let bindings = shortcuts::KeyBindings::from_config(&self.cfg.shortcuts);
        let pressed = ctx.input_mut(|input| shortcuts::take_pressed(input, &bindings));
        let ctrl_slash = ctx.input_mut(|input| {
            input.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::Slash))
        });
        let f2 = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::F2));
        if ctrl_slash || f2 {
            self.model_picker_open = false;
            self.model_search_focus = false;
        }
        match pressed {
            Some(action) => self.run_shortcut_action(action, width),
            None => {
                if ctrl_slash {
                    self.pending_service = Some("shortcuts");
                } else if f2 && let Some(id) = self.view_session.clone() {
                    self.open_rename_dialog(&id);
                }
            }
        }
    }

    fn run_shortcut_action(&mut self, action: shortcuts::ShortcutAction, width: f32) {
        self.model_picker_open = false;
        self.model_search_focus = false;
        match action {
            shortcuts::ShortcutAction::New => self.new_conversation(),
            shortcuts::ShortcutAction::Switcher => self.open_command_palette(),
            shortcuts::ShortcutAction::Settings => {
                self.pending_service = Some("settings");
            }
            shortcuts::ShortcutAction::Find => {
                if self.view_session.is_some() {
                    self.find.open();
                }
            }
            shortcuts::ShortcutAction::Sidebar => {
                if width <= 760.0 {
                    self.nav_open = !self.nav_open;
                } else {
                    self.cfg.window.sidebar_visible = !self.cfg.window.sidebar_visible;
                    self.save_config();
                }
            }
            shortcuts::ShortcutAction::Files => self.workbench.show_files(),
            shortcuts::ShortcutAction::Git => self.workbench.show_git(),
            shortcuts::ShortcutAction::Terminal => self.workbench.show_terminal(),
            shortcuts::ShortcutAction::Tasks => self.open_activity(),
            shortcuts::ShortcutAction::Health => {
                self.pending_service = Some("about");
            }
            shortcuts::ShortcutAction::Panel => self.workbench.toggle(),
        }
    }

    /// The in-conversation find bar: query field, match counter and previous/next/close. It
    /// floats over the log's top-right corner, as the reference's does, so opening it never
    /// moves the conversation.
    fn draw_find_bar(&mut self, ctx: &Context, top_left: Pos2, width: f32, palette: Palette) {
        let dark = self.dark;
        let arrival = barehand_ui::motion::Entrance::swift(Id::unique("find-bar"));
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
            arrival.settle_layer(ctx, layer, Vec2::new(0.0, barehand_ui::motion::RISE_FROM));
        }
        if close || ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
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
        let scope_progress = motion::fraction_with(
            &ctx,
            Id::unique("find-scope-progress"),
            if find.include_work { 1.0 } else { 0.0 },
            0.26,
        );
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
            } else if find.scope_matches_work(&self.view_items) {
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
        let response = ui.put(
            field,
            egui::TextEdit::singleline(&mut find.query)
                .id(Id::unique("conversation-find-query"))
                .hint_text(t(language, "Find in conversation", "在对话中查找"))
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(6, 4)))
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
        widgets::paint_galley_text_band_centered(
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
                .paint(&ctx, ui.painter(), icon, centered_square(rect, 14.0), color);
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
        self.connections = resolve_connections(&self.cfg);
        self.engine = shells::default_engine();
    }

    /// Keep sign-in providers' catalogues live. The picker calls this when it opens, the app
    /// calls it once at startup and after an Auth connection changes; a returned list is merged
    /// into the saved models and saved, so a later run already has the account's models.
    fn refresh_auth_models(&mut self, force: bool) {
        let now = Instant::now();
        let candidates: Vec<ResolvedConnection> = self
            .connections
            .iter()
            .filter(|connection| {
                connection.connected
                    && matches!(connection.service.auth, ServiceAuth::OAuth)
                    && model_discovery::supports(connection.service)
            })
            .cloned()
            .collect();
        for connection in candidates {
            let id = connection.id.clone();
            if self.auth_model_refreshing.contains(&id) {
                continue;
            }
            if !force
                && self
                    .auth_model_attempted_at
                    .get(&id)
                    .is_some_and(|at| now.duration_since(*at) < AUTH_MODELS_RETRY)
            {
                continue;
            }
            let has_models = !connection.models.is_empty();
            let fresh = self
                .auth_model_refreshed_at
                .get(&id)
                .is_some_and(|at| now.duration_since(*at) < AUTH_MODELS_FRESH);
            if !force && has_models && fresh {
                continue;
            }
            self.auth_model_refreshing.insert(id.clone());
            self.auth_model_attempted_at.insert(id.clone(), now);
            let tx = self.worker_tx.clone();
            let thread_id = id.clone();
            let spawn = thread::Builder::new()
                .name("barehand-auth-models".into())
                .spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let cancel = CancelToken::new();
                        model_discovery::fetch_for_connection(&connection, &cancel)
                    }))
                    .unwrap_or_else(|_| Err("the model list refresh stopped unexpectedly".to_owned()));
                    let _ = tx.send(WorkerMessage::AuthModels {
                        connection_id: thread_id,
                        result,
                    });
                });
            if spawn.is_err() {
                self.auth_model_refreshing.remove(&id);
            }
        }
    }

    fn apply_auth_models(&mut self, connection_id: String, result: Result<Vec<ModelEntry>, String>) {
        self.auth_model_refreshing.remove(&connection_id);
        let Ok(discovered) = result else {
            return;
        };
        let Some(connection) = self
            .connections
            .iter()
            .find(|connection| connection.id == connection_id)
        else {
            return;
        };
        let service = connection.service;
        if service.auth != ServiceAuth::OAuth || !connection.connected {
            return;
        }
        let is_base = connection_id == service.id;
        let mut changed = false;
        {
            let saved = self.cfg.connections.entry(connection_id.clone()).or_insert_with(|| {
                let mut config = ConnectionConfig::enabled();
                config.service = (!is_base).then(|| service.id.to_owned());
                config
            });
            changed |= model_discovery::merge_models(&mut saved.models, &discovered) > 0;
            if saved
                .default_model
                .as_deref()
                .is_none_or(|model| model.trim().is_empty())
                && let Some(first) = saved.models.first()
            {
                saved.default_model = Some(first.id.clone());
                changed = true;
            }
        }
        self.auth_model_refreshed_at.insert(connection_id, Instant::now());
        if changed {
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
            // A pending request belongs to the time before this focus event. The window is
            // already in front, so do not start a flash after returning; if one is still
            // running (Informational flashes the tray until foreground), stop it.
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
        self.storage.invalidate();
        self.project_availability.invalidate();
        self.delegate_monitor_stop.store(true, Ordering::Release);
        self.sidebar_filter_search.invalidate();
        self.palette_search.invalidate();
        for worker in self.workers.values() {
            worker.cancel.cancel();
        }
        self.workers.clear();
        let (_, empty_rx) = mpsc::channel();
        self.worker_rx = empty_rx; // disconnect blocked sends; do not wait for a UI that is exiting
        for chat in self.side_chats.values() {
            chat.cancel();
        }
        self.side_chats.clear();
        self.side_running.clear();
        // An older rename cannot be allowed to overwrite the final profile on exit.
        if let Some(writer) = self.profile_writes.pending.take() {
            writer.finish_writer();
        }
        self.remember_view();
        let _ = crate::ui_state::save(&self.ui_state_path(), &self.ui_state);
        let _ = crate::drafts::save(&self.drafts_path(), &self.stored_drafts());
        let _ = std::fs::remove_dir_all(self.paths.root().join("side-chat"));
    }

    /// Remove one composer's Side Chat state. An already-running worker keeps its `side_running`
    /// entry until its completion message arrives, so that composer cannot start a second worker.
    fn clear_side_lane(&mut self, key: &str) {
        if let Some(chat) = self.side_chats.remove(key) {
            chat.cancel();
            if let Some(dir) = &chat.temp_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// Finished Side Chat answers are temporary offscreen UI state. Keep the lane for the composer
    /// on screen; release the text of other inactive lanes. A running lane is left alone.
    fn release_inactive_side_chats(&mut self) {
        let current = self.draft_key();
        for (key, chat) in &mut self.side_chats {
            if key != &current {
                chat.release_finished();
            }
        }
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
                WorkerMessage::Delegates(delegates) => self.delegates = delegates,
                WorkerMessage::Event { session_id, event } => {
                    apply_live_event(&mut self.live, &session_id, &event);
                    match event {
                        AgentEvent::InputAccepted => {
                            if let Some(worker) = self.workers.get_mut(&session_id) {
                                worker.unconfirmed = None;
                            }
                        }
                        AgentEvent::TurnStarted { .. } => {
                            self.failed_sessions.remove(&session_id);
                            if self.view_session.as_deref() == Some(session_id.as_str()) {
                                let fresh_items = self.conversation_items(&session_id);
                                self.replace_view_items(fresh_items);
                            }
                        }
                        AgentEvent::Notice { text } => {
                            self.notice(&text);
                        }
                        AgentEvent::UserSteer { id, .. } => {
                            if let Some(waiting) = self.waiting.get_mut(&session_id) {
                                waiting.retain(|message| message.id != id);
                                if waiting.is_empty() {
                                    self.waiting.remove(&session_id);
                                }
                            }
                            self.waiting_expanded.remove(&id);
                            if self.view_session.as_deref() == Some(session_id.as_str()) {
                                let fresh_items = self.conversation_items(&session_id);
                                self.replace_view_items(fresh_items);
                            }
                        }
                        _ => {}
                    }
                }
                WorkerMessage::Done { session_id, outcome } => self.finish_turn(ctx, session_id, outcome),
                WorkerMessage::SideEvent { side_id, event } => {
                    let key = self
                        .side_running
                        .iter()
                        .find(|(_, id)| **id == side_id)
                        .map(|(key, _)| key.clone());
                    if let Some(key) = key
                        && let Some(chat) = self.side_chats.get_mut(&key)
                        && chat.is_running()
                    {
                        chat.apply_event(event);
                    }
                }
                WorkerMessage::SideDone { side_id, outcome } => {
                    let key = self
                        .side_running
                        .iter()
                        .find(|(_, id)| **id == side_id)
                        .map(|(key, _)| key.clone());
                    if let Some(key) = key {
                        self.side_running.remove(&key);
                        let current = self.draft_key();
                        if let Some(chat) = self.side_chats.get_mut(&key) {
                            chat.finish(outcome);
                            if let Some(dir) = chat.take_temp_dir() {
                                let _ = std::fs::remove_dir_all(dir);
                            }
                            if key != current {
                                chat.release_finished();
                            }
                        }
                    }
                }
                WorkerMessage::TitleDone {
                    session_id,
                    expected_title,
                    title,
                } => self.apply_auto_title(&session_id, &expected_title, title),
                WorkerMessage::AuthModels { connection_id, result } => {
                    self.apply_auth_models(connection_id, result);
                }
            }
        }
    }

    /// Draw one frame.
    pub fn ui(&mut self, ui: &mut Ui) {
        let palette = self.palette;
        let rect = ui.max_rect();
        let ctx = ui.ctx().clone();
        if let Some((text, pos)) = self.pending_text_drop.take()
            && !text.is_empty()
        {
            // Publish the drop for the TextEdit under the pointer. Any settings input, the
            // composer, or a terminal consumes it at the exact drop position.
            ctx.data_mut(|data| {
                data.insert_temp(
                    egui::text_selection::external_text_drop_id(),
                    egui::text_selection::ExternalTextDrop { text, pos },
                );
            });
            ctx.request_repaint();
        }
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
            && let Some((position, _)) = ctx.input(|i| i.pointer_button_event(egui::PointerButton::Secondary, true))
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
                } else if position.y >= self.header_height() {
                    // The labels materialize the text while drawing below.
                    guard.request_copy();
                    selection_click = Some(position);
                }
            }
        }
        self.sync_leave_mode_power();
        // The Preview tab sets this again while drawing; absent it, the Shell hides WebView2.
        self.preview_surface = None;
        let splash_gate = splash::begin_frame(self, &ctx, ui);
        let composer_input = Id::unique("composer-input");
        let pasted_image = ctx.input(|input| {
            input.events.iter().find_map(|event| {
                if let egui::Event::PasteImage(image) = event {
                    Some(image.clone())
                } else {
                    None
                }
            })
        });
        if let Some(image) = pasted_image
            && !self.any_modal()
            && !splash_gate.blocks_input
            && !self.model_picker_open
            && (self.focus_composer || ctx.memory(|memory| memory.has_focus(composer_input)))
        {
            ctx.input_mut(|input| {
                input
                    .events
                    .retain(|event| !matches!(event, egui::Event::PasteImage(_)));
            });
            self.attach_pasted_image(&ctx, image);
        }
        ui.painter().rect_filled(rect, 0.0, palette.bg);
        if !self.any_modal() && !splash_gate.blocks_input && !self.workbench.terminal_focused() {
            self.handle_shortcuts(&ctx, rect.width());
        }
        self.refresh_scrollbar_policy(ui.ctx());
        self.draw(ui, rect);
        if let Some(request) = crate::gui::markdown::take_link_menu_request(&ctx) {
            self.open_link_menu(&ctx, request);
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
                        if open_after_pick {
                            self.open_project_path(path);
                        } else {
                            self.add_project_path(path);
                        }
                        ctx.request_repaint();
                    }
                    Ok(None) => {}
                    Err(error) => self.notice(&error),
                }
            }
        }
        if !self.overlay_open()
            && let Some(service) = self.pending_service.take()
        {
            self.model_picker_open = false;
            self.model_search_focus = false;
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
                menu.item(
                    t(self.cfg.language, "Copy", "复制"),
                    Some("copy"),
                    Some("Ctrl+C".to_owned()),
                    ContextAction::Copy(text),
                );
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
        // A drop only inserts where a TextEdit owned the pointer (the composer, a settings
        // input or a terminal). A drop on the transcript must not silently append to the
        // composer, so clear any unclaimed payload rather than fall back window-wide.
        ctx.data_mut(|data| {
            data.remove_temp::<egui::text_selection::ExternalTextDrop>(egui::text_selection::external_text_drop_id());
        });
        overlays::draw(self, &ctx, rect);
        rewind_dialog::draw(self, &ctx, rect);
        let close_image_viewer = self
            .image_viewer
            .as_mut()
            .is_some_and(|viewer| viewer.draw(&ctx, rect, self.palette));
        if close_image_viewer {
            self.image_viewer = None;
        }
        // Closed popovers and sheets keep their last painted frame for a short, eased exit. This
        // runs after every foreground surface has painted, so a surface that closes in this frame
        // is mirrored without a one-frame flash of the page underneath.
        barehand_ui::motion::sweep_foreground(&ctx, rect);
        self.draw_drag_ghost(&ctx, rect);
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
        self.toast_clear_above = if self.any_modal() {
            None
        } else if !self.conversation_at_bottom {
            self.toast_back_latest_top
        } else {
            self.composer_card_top
        };
        self.draw_toasts(&ctx, rect);
        splash::draw(self, &ctx, rect);
        if self.splash.is_some() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        self.brand.maintain(&ctx);
        self.flush_profile(&ctx);
    }

    fn draw(&mut self, ui: &mut Ui, rect: Rect) {
        self.poll_storage(ui.ctx());
        self.poll_session_transfer();
        self.poll_rewind(ui.ctx());
        self.poll_git_write();
        match self.workbench.poll_restore() {
            Some(Err(error)) => self.notice(&error),
            Some(Ok(Some(summary))) => self.notify(summary, 5.0, Some("check")),
            _ => {}
        }
        self.poll_imports(ui.ctx());
        self.refresh_user_commands(ui.ctx());
        self.titlebar_exclusions.clear();
        // Every text field uses one caret: a 2 px FreeHand-violet bar with rounded ends.
        let caret_color = self.palette.violet;
        if ui.style().visuals.text_cursor.stroke != Stroke::new(2.0, caret_color) {
            ui.ctx().all_styles_mut(|style| {
                style.visuals.text_cursor.stroke = Stroke::new(2.0, caret_color);
            });
        }
        let width = rect.width();
        let ctx = ui.ctx().clone();
        let narrow = width <= 760.0;
        let drawer_open = self.workbench.open;
        let sidebar_visible = dock_sidebar(width, self.cfg.window.sidebar_visible, drawer_open);
        // The sidebar's edge and the page's animated left gutter use the same fraction. The log
        // column wraps at the width the page settles at, so its rows shift/clip during the slide
        // instead of reflowing; the title bar, timeline, composer, dock and hint travel with it.
        // Hiding runs on a slower clock than showing so the page can follow the departing edge
        // without snapping.
        let sidebar_seconds = if sidebar_visible {
            barehand_ui::motion::CALM_SECONDS
        } else {
            barehand_ui::motion::SIDEBAR_EXIT_SECONDS
        };
        let sidebar_target = if sidebar_visible { 1.0 } else { 0.0 };
        let sidebar_progress =
            barehand_ui::motion::fraction_with(&ctx, Id::unique("sidebar-dock-open"), sidebar_target, sidebar_seconds);
        // Sampled after `fraction_with`, which registers this frame's target: a toggle is already
        // "in flight" on the frame it starts, when the eased value still sits at the old end.
        let sidebar_at_rest =
            barehand_ui::motion::fraction_at_rest(&ctx, Id::unique("sidebar-dock-open"), sidebar_target);
        let sidebar_target_width = self.cfg.window.sidebar_width;
        let sidebar_layout_width = sidebar_target_width * sidebar_progress;
        // The width the sidebar will settle at. The Workbench drawer is sized from this target
        // rather than the animated fraction, so its own width does not move while the sidebar
        // slides; the page below also uses this settled width for its wrapping.
        let sidebar_settled_width = if sidebar_visible { sidebar_target_width } else { 0.0 };
        let overlay_target = self.nav_open && !sidebar_visible;
        let overlay_progress = barehand_ui::motion::fraction_with(
            &ctx,
            Id::unique("sidebar-overlay-open"),
            if overlay_target { 1.0 } else { 0.0 },
            barehand_ui::motion::CALM_SECONDS,
        );
        self.sidebar_overlay_progress = overlay_progress;
        // Workbench open/close is one reversible eased clock on Barehand's CALM_SECONDS curve.
        // Both the main page edge and the drawer travel on this progress; layout widths for text
        // wrapping stay at the settled width so the Session Log and Composer never rewrap mid-slide.
        let drawer_target = if drawer_open { 1.0 } else { 0.0 };
        let workbench_progress = barehand_ui::motion::fraction_with(
            &ctx,
            Id::unique("workbench-dock-open"),
            drawer_target,
            barehand_ui::motion::CALM_SECONDS,
        );
        let workbench_at_rest =
            barehand_ui::motion::fraction_at_rest(&ctx, Id::unique("workbench-dock-open"), drawer_target);
        // An exit slide has no open layout to size the drawer from, so it keeps the width the
        // drawer settled at. Recomputing it from the closed layout would collapse the drawer to
        // zero on the click frame and the page would jump back with no animation at all.
        let drawer_target_width = if drawer_open {
            let drawer_width = drawer_settled_width(width, sidebar_settled_width, self.cfg.window.drawer_width);
            self.drawer_settled_width = drawer_width;
            drawer_width
        } else if workbench_at_rest {
            0.0
        } else {
            self.drawer_settled_width
        };
        let (_, settled_main_width) = main_drawer_widths(width, drawer_target_width, sidebar_settled_width);
        // The Session Log and Composer wrap at the width the page settles at, but adopting that
        // width on the first frame of a slide rewraps and recentres the whole transcript before
        // the slide has moved a pixel. Pin the width the page last rested at while any slide is in
        // flight and adopt the settled one when they all come to rest.
        let layout_main_width = if sidebar_at_rest && workbench_at_rest {
            self.layout_main_width = settled_main_width;
            settled_main_width
        } else if self.layout_main_width > 0.0 {
            self.layout_main_width
        } else {
            settled_main_width
        };
        self.slide_in_flight = !(sidebar_at_rest && workbench_at_rest);
        let (main_right, drawer_translate_x) =
            workbench_slide_geometry(rect.right(), drawer_target_width, workbench_progress, narrow);
        let main_rect = Rect::from_min_max(
            Pos2::new(sidebar_layout_width, 0.0),
            Pos2::new(main_right, rect.bottom()),
        );
        let drawer_left = (!narrow && workbench_progress > 0.001).then_some(main_right);
        let menu_weight = (1.0 - sidebar_progress).clamp(0.0, 1.0);
        self.draw_header(ui, main_rect, rect.right(), drawer_left, menu_weight);

        if narrow && drawer_open && drawer_target_width >= width {
            // The drawer covers every pixel below the title bar. Do not register invisible
            // composer and log controls or spend frames laying them out underneath it.
            self.composer_card_top = None;
        } else if self.view_new {
            if self.has_usable_model() {
                self.draw_ready_welcome(ui, main_rect, layout_main_width);
            } else {
                self.draw_setup_welcome(ui, main_rect, layout_main_width);
            }
        } else {
            self.draw_session(ui, main_rect, layout_main_width);
        }
        if sidebar_visible {
            // The strip follows title-bar semantics; only its hide control is a client button.
            self.titlebar_exclusions.push(Rect::from_min_size(
                Pos2::new(sidebar_target_width - SIDEBAR_PAD - 30.0, (HEADER_HEIGHT - 30.0) * 0.5),
                Vec2::new(30.0, 30.0),
            ));
        }
        if sidebar_progress > 0.01 {
            // Translate the whole sidebar rather than revealing it through a shrinking clip. The
            // page has already taken its target width; fading/moving the sidebar's own controls is
            // the calm clock, and no log row re-wraps per frame. The overlay sidebar above uses the
            // same mark/transform treatment.
            let layer = ui.layer_id();
            let mark = barehand_ui::motion::mark(ui.ctx(), layer);
            self.draw_sidebar(ui, rect, sidebar_target_width);
            if sidebar_progress < 1.0 {
                barehand_ui::motion::transform_since(
                    ui.ctx(),
                    layer,
                    mark,
                    egui::emath::TSTransform::from_translation(egui::Vec2::new(
                        -sidebar_target_width * (1.0 - sidebar_progress),
                        0.0,
                    )),
                );
            }
        } else if !sidebar_visible {
            self.sidebar_brand_rect = None;
        }
        if narrow && workbench_progress > 0.001 && drawer_target_width < width {
            // The narrow drawer is a fixed overlay: dim and dismiss it by clicking the page.
            // The title bar stays out of the scrim: its window buttons must keep their native
            // hover/click behavior and its color must match the drawer's tab bar.
            let scrim_rect = Rect::from_min_max(
                Pos2::new(rect.left(), self.header_height()),
                Pos2::new(rect.right() - drawer_target_width * workbench_progress, rect.bottom()),
            );
            ui.painter().rect_filled(
                scrim_rect,
                0.0,
                Color32::from_black_alpha((96.0 * workbench_progress).round() as u8),
            );
            if drawer_open {
                let scrim = ui.interact(scrim_rect, Id::unique("drawer-scrim"), Sense::click());
                if scrim.clicked() {
                    self.workbench.open = false;
                }
            }
        }
        if drawer_open || workbench_progress > 0.001 {
            // The drawer lives on its own layer at its settled rect and translates with one layer
            // transform on the same clock as `main_rect.right()`. Its text never greys out during
            // exit and `AreaState.interactable` makes the whole layer click-through while closing.
            let drawer_layer = egui::LayerId::new(egui::Order::Background, Id::unique("workbench-drawer-layer"));
            let drawer_rect = Rect::from_min_max(Pos2::new(rect.right() - drawer_target_width, 0.0), rect.max);
            let tabs_right = rect.right() - CAPTION_WIDTH - if narrow { PANEL_TOGGLE_SPACE + 4.0 } else { 0.0 };
            ui.scope_builder(egui::UiBuilder::new().layer_id(drawer_layer), |ui| {
                ui.set_clip_rect(drawer_rect);
                workbench::draw(self, ui, drawer_rect, tabs_right);
            });
            if drawer_translate_x.abs() > 0.001 {
                ctx.transform_layer_shapes_after_rounding(
                    drawer_layer,
                    egui::emath::TSTransform::from_translation(Vec2::new(drawer_translate_x, 0.0)),
                );
            }
            if let Some(selector) = self.workbench.selector_rect {
                self.titlebar_exclusions
                    .push(selector.translate(Vec2::new(drawer_translate_x, 0.0)));
            }
            let drawn_rect = drawer_rect.translate(Vec2::new(drawer_translate_x, 0.0));
            // Read clock time outside `memory_mut`: `memory_mut` and `input` both lock ContextImpl.
            let now_time = ctx.input(|i| i.time);
            ctx.memory_mut(|memory| {
                memory.areas_mut().set_state(
                    drawer_layer,
                    egui::AreaState {
                        pivot_pos: Some(drawn_rect.min),
                        pivot: egui::Align2::LEFT_TOP,
                        size: Some(drawn_rect.size()),
                        interactable: drawer_open,
                        last_became_visible_at: Some(now_time),
                    },
                );
            });
            if !drawer_open {
                self.workbench.pump_terminals();
            }
        } else {
            self.workbench.pump_terminals();
            self.workbench.release_closed_payloads();
        }
        if overlay_progress > 0.001 {
            self.draw_sidebar_overlay(ui, rect, overlay_progress);
        }
        self.finish_titlebar(&ctx, rect);
        if !sidebar_visible && !self.nav_open {
            // The sidebar (or its narrow overlay) is leaving as one surface. Its own slide
            // transforms already move the content with it; do not let the compact/history content
            // start a free-standing exit ghost behind that departure.
            barehand_ui::motion::cancel_slides(&ctx, sidebar_slide_group());
        }
    }

    fn has_usable_model(&self) -> bool {
        self.connections
            .iter()
            .any(|connection| connection.connected && !connection.models.is_empty())
            || default_model(&self.connections, &self.cfg).is_some()
    }

    // ---------------------------------------------------------------------------------------------
    // Conversations

    fn current_meta(&self) -> Option<&SessionMeta> {
        let id = self.view_session.as_deref()?;
        // The header, the sidebar and the log ask several times a frame; remember where the open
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
        if let Some(meta) = self.current_meta()
            && let Some(reference) = meta.model_ref()
            && let Ok(choice) = resolve_model(&self.connections, &reference)
        {
            return Some(choice);
        }
        default_model(&self.connections, &self.cfg)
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
            setup: connection.setup(),
            service_id: connection.service.id.to_owned(),
            style,
            base_url,
            api_key: connection.api_key.clone(),
            model: choice.reference.model.clone(),
            context_window,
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

    /// Hand the session's selected model to the running turn. False means no worker was running
    /// (the saved session metadata is enough for the next message). A selection that cannot run
    /// right now is not written into the turn: the running turn keeps its current model, and the
    /// next queued message returns unsent when its turn is prepared.
    fn update_running_model(&self, session_id: &str, notice: Option<String>) -> Result<bool, String> {
        let Some(worker) = self.workers.get(session_id) else {
            return Ok(false);
        };
        let Some(meta) = self.sessions.iter().find(|session| session.id == session_id) else {
            return Ok(false);
        };
        let choice = session_choice(&self.connections, &self.cfg, meta).map_err(|error| error.to_string())?;
        self.validate_turnable(&choice)?;
        let Some(connection) = self.connections.get(choice.connection_index) else {
            return Err("The selected model is no longer available.".to_owned());
        };
        let effort = fitted_session_effort(meta, connection, &choice, &self.cfg);
        let update = self.model_update_for(meta, &choice, effort, notice)?;
        let mut slot = worker
            .model_updates
            .lock()
            .map_err(|_| "The running turn could not accept the model switch.".to_owned())?;
        *slot = Some(update);
        Ok(true)
    }

    /// After the session metadata changed, hand the session's selection to a running turn. A
    /// real model switch records a yellow note at the next step; an effort-only change is applied
    /// silently. The visible toast still answers the picker immediately.
    fn deliver_running_model_change(&mut self, session_id: &str, previous_ref: Option<ModelRef>) {
        let new_choice = self
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|meta| session_choice(&self.connections, &self.cfg, meta).ok());
        let new_ref = new_choice.as_ref().map(|choice| choice.reference.clone());
        let new_label = new_choice
            .as_ref()
            .map(Self::model_choice_label)
            .unwrap_or_else(|| "unknown".to_owned());
        let changed = previous_ref != new_ref;
        let notice = changed.then(|| format!("New Model \u{00b7} {new_label}"));
        match self.update_running_model(session_id, notice) {
            Ok(true) if changed => {
                let toast = match self.cfg.language {
                    Language::Chinese => format!("模型：{new_label}（下一步起生效）"),
                    Language::English => format!("Model: {new_label} from the next step"),
                };
                self.notice(&toast);
            }
            Ok(_) => {}
            Err(error) => self.notice_with(
                "The new model is not ready; the running turn keeps its current model",
                "新模型尚未就绪，当前回合继续使用原模型",
                error,
            ),
        }
    }

    /// Pin the connection settings a conversation is about to use. A conversation that already
    /// runs on this connection keeps its snapshot; one that has none, or switched connections,
    /// gets a fresh one so later profile edits only affect conversations started afterwards.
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
        self.effort_for_choice(self.current_model().as_ref())
    }

    fn effort_for_choice(&self, choice: Option<&ModelChoice>) -> Option<String> {
        if self.view_new
            && let Some(effort) = self.next_effort.clone()
        {
            return normalized_effort(effort);
        }
        self.current_meta()
            .and_then(|meta| meta.effort.clone())
            .or_else(|| {
                let choice = choice?;
                let connection = self.connections.get(choice.connection_index)?;
                connection_default_effort(connection, &choice.reference.model)
            })
            .or_else(|| self.cfg.default_effort.clone())
            .and_then(normalized_effort)
    }

    fn connection_efforts_for(&self, provider: &str, model: &ModelEntry) -> Vec<String> {
        self.connections
            .iter()
            .find(|connection| connection.id == provider)
            .map(|connection| barehand_core::models::efforts_for_model(connection.style, &model.efforts))
            .unwrap_or_else(|| model.efforts.clone())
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
        recent.retain(|id| id != model_id);
        recent.insert(0, model_id.to_owned());
        recent.truncate(8);
        self.save_ui_state();
    }

    fn apply_picker_choice(&mut self, choice: model_picker::PickerChoice, models: &[model_picker::PickerModel]) {
        if let model_picker::PickerChoice::ToggleFavorite(index) = &choice {
            if let Some(model) = models.get(*index) {
                self.toggle_picker_favorite(&model.provider, &model.model_id);
            }
            self.model_search_focus = true;
            return;
        }
        let staged = picker_choice_is_staged(&choice);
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
                let fitted = fit_effort(effort, &picked.efforts);
                self.pending_picker_model = Some(PendingPickerModel {
                    provider: picked.provider.clone(),
                    model: picked.model_id.clone(),
                    effort: fitted,
                });
            }
            model_picker::PickerChoice::Custom(model_id) => {
                let model_id = model_id.trim().to_owned();
                if model_id.is_empty() {
                    return;
                }
                let provider = self
                    .pending_picker_model
                    .as_ref()
                    .map(|pending| pending.provider.clone())
                    .or_else(|| self.current_model().map(|choice| choice.reference.provider));
                let Some(provider) = provider else {
                    return;
                };
                let effort = self
                    .pending_picker_model
                    .as_ref()
                    .and_then(|pending| pending.effort.clone())
                    .or_else(|| self.current_effort());
                let fitted = fit_effort(effort, &[]);
                self.pending_picker_model = Some(PendingPickerModel {
                    provider,
                    model: model_id,
                    effort: fitted,
                });
            }
            model_picker::PickerChoice::Effort(effort) => {
                let model = self
                    .pending_picker_model
                    .as_ref()
                    .map(|pending| (pending.provider.clone(), pending.model.clone()))
                    .or_else(|| {
                        self.current_model()
                            .map(|choice| (choice.reference.provider, choice.reference.model))
                    });
                let Some((provider, model)) = model else {
                    return;
                };
                self.pending_picker_model = Some(PendingPickerModel {
                    provider,
                    model,
                    effort: Some(effort),
                });
            }
            model_picker::PickerChoice::ToggleFavorite(_) => {}
        }
        if staged {
            self.model_search_focus = true;
        }
    }

    /// Apply the picker's staged model/effort now that the person has dismissed its menu.
    fn commit_pending_picker_model(&mut self) {
        let Some(pending) = self.pending_picker_model.take() else {
            return;
        };
        if let Some(session_id) = self.view_session.clone() {
            let previous_ref = self.current_model().map(|choice| choice.reference);
            let Some(mut meta) = self.sessions.iter().find(|session| session.id == session_id).cloned() else {
                return;
            };
            let model_changed = previous_ref
                .as_ref()
                .is_none_or(|previous| previous.provider != pending.provider || previous.model != pending.model);
            let effort_changed = meta.effort != pending.effort;
            if !model_changed && !effort_changed {
                self.remember_picker_model(&pending.provider, &pending.model);
                return;
            }
            if model_changed {
                meta.provider = Some(pending.provider.clone());
                meta.model = Some(pending.model.clone());
                // Picking a model again takes a fresh snapshot of the connection's settings.
                meta.connection = None;
            }
            meta.effort = pending.effort.clone();
            let busy = self.workers.contains_key(&session_id);
            if let Err(error) = self.store.save_meta(&meta) {
                self.notice_with("The model could not be saved", "无法保存模型", error);
                return;
            }
            if let Some(slot) = self.sessions.iter_mut().find(|session| session.id == session_id) {
                *slot = meta;
            }
            if busy {
                self.deliver_running_model_change(&session_id, previous_ref);
            }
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

    fn replace_view_items(&mut self, items: Arc<Vec<ConvItem>>) {
        self.view_items = items;
        self.bump_view_items_revision();
    }

    fn bump_view_items_revision(&mut self) {
        self.view_items_revision = self.view_items_revision.wrapping_add(1);
    }

    fn reload_sessions(&mut self) {
        self.sessions = self.store.list();
        self.sessions.retain(|session| !session.archived);
        self.invalidate_session_index();
    }

    fn invalidate_session_index(&mut self) {
        self.archive_rows.invalidate();
        self.sidebar_rows.valid = false;
        self.sidebar_filter_last_query.clear();
        self.sidebar_filter_search.invalidate();
        self.palette_search.invalidate();
    }

    /// Publish the snapshot just saved, without opening and parsing it again.
    fn index_session(&mut self, meta: SessionMeta) {
        update_session_index(&mut self.sessions, meta);
        self.invalidate_session_index();
    }

    fn notify(&mut self, text: impl Into<String>, seconds: f32, mark: Option<&'static str>) {
        self.push_toast(text.into(), seconds, mark, None);
    }

    fn notify_open(&mut self, text: impl Into<String>, seconds: f32, mark: Option<&'static str>, session: &str) {
        let mut text: String = text.into();
        text.push_str(t(self.cfg.language, " · Open", " · 打开"));
        self.push_toast(text, seconds, mark, Some(session.to_owned()));
    }

    fn push_toast(&mut self, text: String, seconds: f32, mark: Option<&'static str>, session: Option<String>) {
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

    fn notice(&mut self, text: &str) {
        self.notify(text, 4.0, None);
    }

    /// A notice whose wording follows the interface language.
    fn notice_l(&mut self, english: &'static str, chinese: &'static str) {
        let text = match self.cfg.language {
            Language::Chinese => chinese,
            Language::English => english,
        };
        self.notice(text);
    }

    /// A notice whose prefix follows the interface language, followed by a system detail.
    fn notice_with(&mut self, english: &'static str, chinese: &'static str, detail: impl std::fmt::Display) {
        let text = detail_text(self.cfg.language, english, chinese, &detail);
        self.notice(&text);
    }

    /// A toast whose wording follows the interface language.
    fn notify_l(&mut self, english: &'static str, chinese: &'static str, seconds: f32, mark: Option<&'static str>) {
        let text = match self.cfg.language {
            Language::Chinese => chinese,
            Language::English => english,
        };
        self.notify(text, seconds, mark);
    }

    fn remember_sent(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.sent_history.retain(|entry| entry != text);
        self.sent_history.push(text.to_owned());
        if self.sent_history.len() > 100 {
            let overflow = self.sent_history.len() - 100;
            self.sent_history.drain(..overflow);
        }
    }

    fn draft_id(&self) -> &str {
        if self.view_new {
            ""
        } else {
            self.view_session.as_deref().unwrap_or_default()
        }
    }

    fn draft_key(&self) -> String {
        self.draft_id().to_owned()
    }

    fn drafts_path(&self) -> PathBuf {
        self.paths.root().join("drafts.json")
    }

    fn has_draft(&self, id: &str) -> bool {
        if self.view_session.as_deref() == Some(id)
            && (!self.composer.trim().is_empty() || !self.composer_attachments.is_empty())
        {
            return true;
        }
        self.drafts
            .get(id)
            .is_some_and(|draft| !draft.text.trim().is_empty() || !draft.attachments.is_empty())
    }

    /// Move the active composer into the draft store, leaving it empty.
    fn stash_draft(&mut self) {
        let key = self.draft_key();
        let text = std::mem::take(&mut self.composer);
        let attachments = std::mem::take(&mut self.composer_attachments);
        if text.is_empty() && attachments.is_empty() {
            self.drafts.remove(&key);
        } else {
            self.drafts.insert(key, ComposerDraft { text, attachments });
        }
        self.history_nav = None;
    }

    /// Put the target conversation's draft back in the composer.
    fn restore_draft(&mut self) {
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

    fn load_drafts(&mut self, ctx: &Context) {
        for (key, stored) in crate::drafts::load(&self.drafts_path()) {
            let images = self.store.files(&key).ok().map(|files| files.images());
            if let Some(draft) = restore_stored_draft(
                stored,
                &mut self.next_attachment_id,
                images.as_deref().map(|dir| (ctx, dir)),
            ) {
                self.drafts.insert(key, draft);
            }
        }
    }

    fn persist_drafts(&mut self) {
        self.profile_writes.drafts = true;
    }

    /// Snapshot the store plus the active composer without copying image bytes.
    fn stored_drafts(&self) -> HashMap<String, crate::drafts::StoredDraft> {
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
        if let Some(snapshot) = store_draft(&self.composer, &self.composer_attachments) {
            stored.insert(active.to_owned(), snapshot);
        }
        stored
    }

    fn ui_state_path(&self) -> PathBuf {
        self.paths.root().join("ui.json")
    }

    fn load_ui_state(&mut self) {
        self.ui_state = crate::ui_state::load(&self.ui_state_path());
        self.folded_conversations = self.ui_state.folded_conversations;
        let known: HashSet<_> = self.sessions.iter().map(|s| s.id.as_str()).collect();
        self.manual_unread = self
            .ui_state
            .manual_unread
            .iter()
            .filter(|id| known.contains(id.as_str()))
            .cloned()
            .collect();
        self.unread = self
            .ui_state
            .unread
            .iter()
            .filter(|id| known.contains(id.as_str()))
            .cloned()
            .collect();
        self.unread.extend(self.manual_unread.iter().cloned());
    }

    fn save_ui_state(&mut self) {
        self.profile_writes.ui = true;
    }

    fn flush_profile(&mut self, ctx: &Context) {
        if let Some(job) = &self.profile_writes.pending {
            match job.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.notice_l("The profile writer stopped.", "用户数据保存线程已停止。")
                }
                Ok(Err(error)) => {
                    self.notice_with("Could not save window state or drafts", "无法保存窗口状态或草稿", error)
                }
                Ok(Ok(())) => {}
            }
            self.profile_writes.pending = None;
        }
        if !self.profile_writes.ui && !self.profile_writes.drafts {
            return;
        }
        let ui = std::mem::take(&mut self.profile_writes.ui).then(|| (self.ui_state_path(), self.ui_state.clone()));
        let drafts =
            std::mem::take(&mut self.profile_writes.drafts).then(|| (self.drafts_path(), self.stored_drafts()));
        let writer = super::background::Worker::spawn(ctx, "barehand-profile", move |_, sender| {
            // Try both files independently; a failure writing one must not discard the other.
            let ui = ui.map_or(Ok(()), |(path, state)| crate::ui_state::save(&path, &state));
            let drafts = drafts.map_or(Ok(()), |(path, stored)| crate::drafts::save(&path, &stored));
            let _ = sender.send(ui.and(drafts));
        });
        match writer {
            Ok(job) => self.profile_writes.pending = Some(job),
            Err(error) => self.notice_with("Could not start the profile writer", "无法启动用户数据保存线程", error),
        }
    }

    fn persist_unread(&mut self) {
        let mut unread: Vec<String> = self.unread.iter().cloned().collect();
        unread.sort();
        self.ui_state.unread = unread;
        let mut manual: Vec<String> = self.manual_unread.iter().cloned().collect();
        manual.sort();
        self.ui_state.manual_unread = manual;
        self.save_ui_state();
    }

    /// Explicit "Mark as unread": the row stays unread until the conversation is opened again or
    /// the person sends into it, unlike an automatic completion reminder that focus can clear.
    fn mark_session_unread(&mut self, id: &str) {
        self.unread.insert(id.to_owned());
        self.manual_unread.insert(id.to_owned());
        self.persist_unread();
    }

    /// Opening, sending, archiving or deleting a conversation reviews its reminder.
    fn clear_session_unread(&mut self, id: &str) -> bool {
        self.unread.remove(id) | self.manual_unread.remove(id)
    }

    /// Remember which conversation (or which new-conversation folder) the person is looking at.
    fn remember_view(&mut self) {
        self.ui_state.last_session = if self.view_new { None } else { self.view_session.clone() };
        self.ui_state.last_folder = self.current_working_directory();
        self.persist_unread();
    }

    fn restore_last_view(&mut self) {
        if let Some(id) = self.ui_state.last_session.clone()
            && self.sessions.iter().any(|session| session.id == id)
        {
            self.open_session(&id);
            return;
        }
        if let Some(folder) = self.ui_state.last_folder.clone()
            && let Some(name) = project_name_for_folder(&self.cfg.projects, &folder)
        {
            self.pending_project = Some(name);
        }
        self.ui_state.last_session = None;
    }

    fn new_conversation(&mut self) {
        self.discard_pending_final();
        self.clear_reading_state();
        self.stash_draft();
        self.attachment_images.clear();
        self.view_new = true;
        self.view_session = None;
        self.release_inactive_side_chats();
        self.history.session = None;
        self.history.generation = self.history.generation.wrapping_add(1);
        self.history.dirty = false;
        self.history.cursor = None;
        self.history.optimistic.clear();
        self.history.rows = 0;
        self.replace_view_items(Arc::default());
        self.restore_draft();
        self.mention.clear();
        self.slash.clear();
        self.welcome_picker = None;
        self.close_sidebar_filter();
        self.focus_composer = true;
        self.nav_open = false;
        self.model_picker_open = false;
        self.pick_files_requested = false;
        self.pending_project = None;
        self.remember_view();
        self.persist_drafts();
        self.reload_user_commands();
    }

    /// Bring the conversation to its latest row. Opening a session jumps; everything else glides.
    fn scroll_conversation_to_latest(&mut self, smooth: bool) {
        self.conversation_scroll_override = None;
        self.timeline_jump = None;
        self.finish_anchor = None;
        self.find_scroll = None;
        self.conversation_scroll_to_bottom = true;
        self.conversation_scroll_smooth = smooth;
    }

    /// One in-flight journal job per window; requests coalesce into at most one follow-up.
    fn start_history(&mut self) {
        let Some(id) = self.history.session.as_deref() else {
            return;
        };
        let Ok(files) = self.store.files(id) else {
            return;
        };
        let path = files.journal();
        let Some((generation, mut cursor)) = self.history.begin() else {
            return;
        };
        let tx = self.worker_tx.clone();
        let spawn = thread::Builder::new().name("barehand-history".into()).spawn(move || {
            let result = cursor.refresh(&path);
            if result
                .as_ref()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
            {
                // Continuous writes must not turn completion/retry into a native/UI wake spin.
                thread::sleep(Duration::from_millis(100));
            }
            let _ = tx.send(WorkerMessage::History(Box::new(HistoryLoaded {
                generation,
                cursor,
                result,
            })));
        });
        if spawn.is_err() {
            self.history.busy = false;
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
                        // make_mut also disassociates Weak find/timeline identities on every edit.
                        if let Some(id) = self.history.session.as_deref() {
                            self.conv_cache.remove(id);
                        }
                        apply_history_delta(
                            &mut self.view_items,
                            &mut self.history.rows,
                            &mut self.history.optimistic,
                            delta,
                        );
                        self.bump_view_items_revision();
                        if cold && self.view_session == self.history.session {
                            self.scroll_conversation_to_latest(false);
                        }
                    }
                    self.acknowledge_optimistic_final();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    self.history.dirty = true;
                }
                Err(error) => self.notice_with("The conversation history could not be read", "无法读取对话历史", error),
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
        self.timeline_jump = None;
        self.finish_anchor = None;
        self.find_scroll = None;
        self.conversation_scroll_override = None;
    }

    /// A wheel over the log, a click inside it, Escape, a find jump or a session change all mean
    /// the person took over the reading position. Stop re-aiming at the old destination.
    fn cancel_reading_anchors_for_input(&mut self, ctx: &Context, log_rect: Rect, dock: Rect, session_id: &str) {
        // Only input that actually reaches the main page counts. A wheel over the Settings sheet
        // (or any other foreground overlay) belongs to that overlay, not to the log underneath it.
        let over = ctx.input(|input| input.pointer.latest_pos()).is_some_and(|position| {
            log_rect.contains(position) && !dock.contains(position) && pointer_owns_main_layer(ctx, position)
        });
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
            .timeline_jump
            .as_ref()
            .is_some_and(|jump| jump.session != session_id)
            || self
                .finish_anchor
                .as_ref()
                .is_some_and(|anchor| anchor.session != session_id);
        let stale = stale_session || self.view_session.as_deref() != Some(session_id) || self.find.scroll_to.is_some();
        if wheel || press || escape || stale {
            self.timeline_jump = None;
            self.finish_anchor = None;
            self.find_scroll = None;
            self.conversation_scroll_override = None;
        }
        if direct {
            self.find.scroll_to = None;
            self.find.jump_on_finish = false;
            self.conversation_scroll_to_bottom = false;
        }
    }

    /// Scroll to the current find occurrence. The first pass uses the item top because a skipped
    /// row may not have text shapes yet or its fold is still unfolding; keep following the exact
    /// matched text until its position settles, not merely on the first frame it is painted.
    fn drive_find_scroll(&mut self, ui: &mut Ui, session_id: &str, content_width: f32) {
        let open = self.find.open && !self.find.scanning;
        let hit = self.find.hit();
        if !open {
            self.find_scroll = None;
            return;
        }
        if let Some(target) = self.find.scroll_to.take()
            && hit.is_some_and(|(item, _)| item == target)
        {
            self.find_scroll = hit.map(|(_, ordinal)| FindScroll {
                session: session_id.to_owned(),
                target,
                ordinal,
                frames_left: 30,
                last_y: None,
                stable_frames: 0,
            });
        }
        let Some(mut scroll) = self.find_scroll.take() else {
            return;
        };
        if scroll.session != session_id || hit != Some((scroll.target, scroll.ordinal)) {
            return;
        }
        let exact = self.conversation_ui.find_target_rect;
        let rect = exact.or_else(|| {
            self.conversation_ui
                .item_top(scroll.target)
                .map(|top| Rect::from_min_size(Pos2::new(0.0, top), Vec2::new(content_width, 1.0)))
        });
        scroll.frames_left = scroll.frames_left.saturating_sub(1);
        if let Some(rect) = rect {
            ui.scroll_to_rect(rect, Some(egui::Align::Center));
            let center = rect.center().y;
            scroll.stable_frames = if scroll.last_y.is_some_and(|last| (last - center).abs() < 0.5) {
                scroll.stable_frames.saturating_add(1)
            } else {
                0
            };
            scroll.last_y = Some(center);
        } else {
            scroll.stable_frames = 0;
            scroll.last_y = None;
        }
        if scroll.frames_left > 0 && !(exact.is_some() && scroll.stable_frames >= 2) {
            ui.ctx().request_repaint_after(Duration::from_millis(16));
            self.timeline_jump = None;
            self.find_scroll = Some(scroll);
        }
    }

    /// Keep a timeline jump aimed at its item while images and the final history layout settle.
    fn drive_timeline_jump(&mut self, ui: &mut Ui, content_width: f32) {
        let Some((index, started, mut settled)) = self
            .timeline_jump
            .as_ref()
            .map(|jump| (jump.index, jump.started, jump.settled_frames))
        else {
            return;
        };
        let Some(top) = self.conversation_ui.item_top(index) else {
            self.timeline_jump = None;
            return;
        };
        let center = ui.clip_rect().center().y;
        let error = (top - center).abs();
        let elapsed = started.elapsed().as_secs_f32();
        let pending_images = self.attachment_images.has_pending();
        let mut clear = elapsed > TIMELINE_JUMP_MAX_SECONDS;
        if error > 2.0 {
            ui.scroll_to_rect(
                Rect::from_min_size(Pos2::new(0.0, top), Vec2::new(content_width, 1.0)),
                Some(egui::Align::Center),
            );
            settled = 0;
        } else if elapsed < TIMELINE_JUMP_MIN_SECONDS || pending_images {
            settled = 0;
        } else {
            settled = settled.saturating_add(1);
            if settled >= 3 {
                clear = true;
            }
        }
        if clear {
            self.timeline_jump = None;
        } else {
            if let Some(jump) = self.timeline_jump.as_mut() {
                jump.settled_frames = settled;
            }
            ui.ctx().request_repaint_after(Duration::from_millis(16));
        }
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
    fn conversation_items(&mut self, id: &str) -> Arc<Vec<ConvItem>> {
        let switched = self.history.session.as_deref() != Some(id);
        if switched {
            if let Some(previous) = self.history.session.take()
                && self.history.rows == self.view_items.len()
            {
                self.conv_cache
                    .insert(&previous, self.history.bytes, Arc::clone(&self.view_items));
            }
            self.history.session = Some(id.to_owned());
            self.history.generation = self.history.generation.wrapping_add(1);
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
            self.history.dirty = true;
            self.start_history();
            items
        } else {
            self.history.dirty = true;
            self.start_history();
            std::mem::take(&mut self.view_items)
        }
    }

    fn rewind_view_history(&mut self, user_index: u32) {
        self.history.generation = self.history.generation.wrapping_add(1);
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

    fn append_view_item(&mut self, item: ConvItem) {
        if let Some(id) = self.view_session.as_deref() {
            self.conv_cache.remove(id);
        }
        self.history.optimistic.push(item.clone());
        Arc::make_mut(&mut self.view_items).push(item);
        self.bump_view_items_revision();
    }

    fn open_session(&mut self, id: &str) {
        if !self.sessions.iter().any(|session| session.id == id) {
            self.reload_sessions();
        }
        if !self.sessions.iter().any(|session| session.id == id) {
            self.notice_l("That conversation is no longer available.", "该对话已不存在。");
            return;
        }
        if self.view_session.as_deref() != Some(id) {
            self.discard_pending_final();
            self.clear_reading_state();
        }
        self.stash_draft();
        self.attachment_images.clear();
        self.view_new = false;
        self.view_session = Some(id.to_owned());
        self.release_inactive_side_chats();
        let fresh_items = self.conversation_items(id);
        self.replace_view_items(fresh_items);
        // A session opens as a fresh surface: folds, pending arrivals and layout measurements
        // belong to the conversation that was open, not to this one. The open itself schedules the
        // latest row's rise (cached and cold opens alike).
        self.conversation_ui = ConversationUiState::default();
        self.conversation_ui.open_rise = true;
        self.mention.clear();
        self.slash.clear();
        self.welcome_picker = None;
        self.close_sidebar_filter();
        self.scroll_conversation_to_latest(false);
        self.clear_session_unread(id);
        self.restore_draft();
        self.focus_composer = true;
        self.nav_open = false;
        self.model_picker_open = false;
        self.pick_files_requested = false;
        self.pending_project = None;
        self.remember_view();
        self.reload_user_commands();
        if let Some(cwd) = self
            .sessions
            .iter()
            .find(|session| session.id == id)
            .map(|session| PathBuf::from(&session.cwd))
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
    ) {
        match super::background::Worker::spawn(ctx, "barehand-session-files", move |_, tx| {
            let _ = tx.send(work());
        }) {
            Ok(job) => {
                self.transfer = Some(SessionTransfer { source, job });
                self.notify_l("Copying conversation…", "正在复制对话…", 2.0, None);
            }
            Err(error) => self.notice_with("The copy could not start", "无法开始复制", error),
        }
    }

    fn poll_session_transfer(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let Some(transfer) = &self.transfer else { return };
        let result = match transfer.job.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err(t(self.cfg.language, "The copy stopped unexpectedly.", "复制意外中止。").to_owned())
            }
        };
        let still_here = self.view_session.as_deref() == Some(transfer.source.as_str());
        self.transfer = None;
        match result {
            Ok(TransferResult::Branch(meta)) => {
                let id = meta.id.clone();
                self.index_session(*meta);
                self.storage.workspaces.invalidate();
                if still_here && !self.any_modal() {
                    self.open_session(&id);
                    self.workbench.refresh_changes();
                    self.notice_l("Branched in a new chat.", "已在新对话中创建分支。");
                } else {
                    self.notify_open(
                        t(self.cfg.language, "Open new branch", "打开新分支"),
                        5.0,
                        Some("check"),
                        &id,
                    );
                }
            }
            Ok(TransferResult::Export(path)) => {
                let text = match self.cfg.language {
                    Language::Chinese => format!("已导出到 {}", path.display()),
                    Language::English => format!("Exported to {}", path.display()),
                };
                self.notify(text, 4.0, Some("check"));
            }
            Err(error) => self.notice(&error),
        }
    }

    /// Fork the selected final reply into a new conversation sharing the same working folder.
    fn branch_in_new_chat(&mut self, ctx: &Context, request: BranchRequest) {
        let Some(source_id) = self.view_session.clone() else {
            return;
        };
        if self.transfer.is_some() || self.storage.busy() {
            self.notice_l(
                "Wait for the current file operation to finish.",
                "请等待当前文件操作完成。",
            );
            return;
        }
        if self.workers.contains_key(&source_id) {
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
        self.start_session_transfer(ctx, source_id, move || {
            branch_session(&store, &meta, &request)
                .map(|meta| TransferResult::Branch(Box::new(meta)))
                .map_err(|error| detail_text(language, "The branch could not be created", "无法创建分支", &error))
        });
    }

    /// Rewind the latest failed turn to before its user message and send that message again.
    fn retry_turn(&mut self, request: RetryRequest, ctx: &egui::Context) {
        let Some(session_id) = self.view_session.clone() else {
            return;
        };
        let Some(choice) = self.current_model() else {
            self.notice_l("Connect a model before trying again.", "请先连接模型再重试。");
            return;
        };
        if let Err(error) = self.validate_turnable(&choice) {
            self.notice(&error);
            return;
        }
        self.start_rewind(ctx, session_id, request, None);
    }

    fn overlay_open(&self) -> bool {
        self.command_palette.is_some()
            || self.activity_open
            || self.workspace_open
            || self.archived_open
            || self.menu.is_some()
            || self.rename_dialog.is_some()
            || self.delete_dialog.is_some()
            || self.branch_chip.new_branch_open
            || self.git_quick.is_some()
            || self.image_viewer.is_some()
            || self.rewinding.is_some()
            || self.rewind_dialog.is_some()
    }

    /// True while every click in the top strip must stay client-side. Menus, sheets and the
    /// sliding overlay sidebar dismiss on a click there; a native caption would move the window.
    fn caption_suspended(&self) -> bool {
        self.context_menu.is_some()
            || self.menu.is_some()
            || self.overlay_open()
            || self.any_modal()
            || self.nav_open
            || self.sidebar_overlay_progress > 0.001
    }

    /// Turn the recorded interactive rectangles into native caption hit-test regions. The title
    /// bar is the whole 64-px top strip, not a set of hand-picked gaps beside the main header.
    fn finish_titlebar(&self, ctx: &Context, rect: Rect) {
        if self.caption_suspended() {
            barehand_platform::window::set_caption_rects(Vec::new());
            return;
        }
        let strip = Rect::from_min_size(Pos2::new(rect.left(), 0.0), Vec2::new(rect.width(), HEADER_HEIGHT));
        let regions = titlebar_regions(strip, &self.titlebar_exclusions);
        let scale = ctx.pixels_per_point();
        let rects: Vec<(i32, i32, i32, i32)> = regions
            .into_iter()
            .filter(|region| region.width() > 0.5 && region.height() > 0.5)
            .map(|region| {
                (
                    (region.left() * scale).round() as i32,
                    (region.top() * scale).round() as i32,
                    (region.right() * scale).round() as i32,
                    (region.bottom() * scale).round() as i32,
                )
            })
            .collect();
        barehand_platform::window::set_caption_rects(rects);
    }

    fn any_modal(&self) -> bool {
        self.settings.is_some() || self.overlay_open()
    }

    /// Where the isolated WebView2 profile lives for temporary browsing and local files.
    pub(super) fn preview_data_dir(&self) -> PathBuf {
        self.paths.root().join("webview2")
    }

    /// True while an in-window surface must cover the WebView2 child.
    pub(super) fn preview_blocked(&self) -> bool {
        self.any_modal()
            || self.workbench.preview_covered()
            || self.model_picker_open
            || self.splash.is_some()
            || self.nav_open
    }

    /// The Preview rectangle the Workbench assigned this frame, unless something covers it.
    pub(super) fn preview_surface(&self) -> Option<super::PreviewSurface> {
        if self.preview_blocked() {
            return None;
        }
        self.preview_surface.clone().map(|mut surface| {
            surface.retained = self.workbench.preview_retained();
            surface
        })
    }

    pub(super) fn preview_context(&mut self) {
        self.workbench.preview_context(self.view_session.as_deref());
    }

    pub(super) fn preview_retained(&self) -> Vec<u64> {
        self.workbench.preview_retained()
    }

    /// The Shell reports a WebView2 startup/content failure here for the Preview tab to show.
    pub(super) fn update_preview_state(&mut self, ctx: &Context, state: barehand_platform::webview::PreviewSnapshot) {
        self.workbench.update_preview_state(ctx, state, self.cfg.language);
    }

    pub(super) fn set_preview_host_error(&mut self, error: Option<String>) {
        self.preview_host_error = error;
    }

    fn open_sidebar_filter(&mut self) {
        // The global session filter replaces the sidebar, so an in-place history page cannot
        // survive behind it and later reappear as if nothing happened.
        self.sidebar_history.clear();
        self.sidebar_filter_open = true;
        self.sidebar_filter_focus = true;
        self.sidebar_filter.clear();
        self.sidebar_filter_rows.clear();
        self.sidebar_filter_projects.clear();
        self.sidebar_filter_last_query.clear();
        self.sidebar_filter_search.invalidate();
        self.focus_composer = false;
        self.model_picker_open = false;
        self.welcome_picker = None;
    }

    fn close_sidebar_filter(&mut self) {
        self.sidebar_filter_open = false;
        self.sidebar_filter_focus = false;
        self.sidebar_filter.clear();
        self.sidebar_filter_rows.clear();
        self.sidebar_filter_projects.clear();
        self.sidebar_filter_last_query.clear();
        self.sidebar_filter_search.invalidate();
    }

    fn open_command_palette(&mut self) {
        self.overlay_suppress = true;
        self.model_picker_open = false;
        self.model_search_focus = false;
        self.command_palette = Some(overlays::PaletteState::new());
    }

    fn open_activity(&mut self) {
        self.overlay_suppress = true;
        self.model_picker_open = false;
        self.activity_open = true;
    }

    fn open_workspace(&mut self) {
        self.overlay_suppress = true;
        self.model_picker_open = false;
        self.workbench.invalidate_quick_git();
        self.workspace_open = true;
    }

    /// The workspace overview's Git button: the read is handed to the workbench worker, so the
    /// overview still opens on the next frame even in a large repository.
    pub(super) fn workspace_git_quick(&mut self) -> crate::gui::git_panel::QuickAction {
        let cwd = self.current_working_directory().map(PathBuf::from);
        self.workbench.quick_git(cwd.as_deref())
    }

    fn open_archived(&mut self) {
        self.overlay_suppress = true;
        self.model_picker_open = false;
        self.archive_rows.clear();
        self.archived_project = None;
        self.archived_open = true;
    }

    fn open_archived_project(&mut self, name: &str, path: &str) {
        self.overlay_suppress = true;
        self.model_picker_open = false;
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
        self.model_picker_open = false;
        self.menu = Some(overlays::MenuState::session(&meta, busy, unread, anchor));
    }

    fn open_project_menu(&mut self, project: &Project, anchor: Pos2) {
        self.archive_rows.clear();
        self.context_menu = None;
        self.overlay_suppress = true;
        self.model_picker_open = false;
        self.menu = Some(overlays::MenuState::project(project, anchor));
    }

    /// Release any text field before a context menu takes the keyboard. Otherwise Enter meant
    /// for the menu would first submit the composer underneath.
    fn release_text_focus(&self, ctx: &Context) {
        if let Some(focused) = ctx.memory(|memory| memory.focused()) {
            ctx.memory_mut(|memory| memory.surrender_focus(focused));
        }
    }

    fn show_context_menu(&mut self, ctx: &Context, menu: ContextMenu) {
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
        if !menu.selection {
            // A selection menu must leave the TextEdit focused; otherwise its highlight
            // disappears as soon as the menu opens.
            self.release_text_focus(ctx);
        }
        self.menu = None;
        self.model_picker_open = false;
        self.overlay_suppress = true;
        barehand_platform::window::set_caption_rects(Vec::new());
        self.context_menu = Some(menu);
    }

    /// Close menus that belong to the title bar when the window loses activation or the
    /// pointer presses outside them. Their backdrop cannot see a click that lands on a
    /// native caption, so activation loss is the reliable outside-window signal.
    pub fn dismiss_transient_menus(&mut self, ctx: &Context) {
        let had_menu = self.context_menu.take().is_some();
        self.menu = None;
        if had_menu {
            self.restore_context_focus(ctx);
        }
    }

    /// The pointer left the window during a text drag. Native OLE owns the gesture from here on;
    /// egui will not deliver the matching release, so release the held label selection explicitly
    /// or the next click would treat its old range as still being dragged.
    pub fn begin_text_drag(&mut self, ctx: &Context) {
        self.label_drag = LabelDrag::Native;
        ctx.plugin::<egui::text_selection::LabelSelectionState>()
            .lock()
            .hold_selection(true);
    }

    pub(super) fn drag_preview(&self, ctx: &Context, text: &str) -> String {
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

    /// A small floating preview follows a text drag. It is deliberately quiet: the same
    /// raised card, hairline and rounded corners as the menus, with the selection's violet
    /// grip as the only accent, so it belongs to the text it is carrying.
    fn draw_drag_ghost(&mut self, ctx: &Context, screen: Rect) {
        if self.any_modal() || !ctx.input(|input| input.pointer.primary_down()) {
            return;
        }
        let Some(payload) = egui::DragAndDrop::payload::<egui::text_selection::DraggedText>(ctx) else {
            return;
        };
        let Some(pointer) = ctx.input(|input| input.pointer.latest_pos()) else {
            return;
        };
        let flat = barehand_platform::drag_out::preview_text(&payload.text);
        if flat.is_empty() {
            return;
        }
        let font = FontId::new(12.5, fonts::regular());
        let preview = ellipsize_font(ctx, &flat, font.clone(), 220.0);
        let galley = layout_text(ctx, &preview, font, self.palette.ink, 220.0, Some(18.0));
        let size = Vec2::new((galley.size().x + 44.0).clamp(72.0, 280.0), 32.0);
        let mut pos = pointer + Vec2::new(14.0, 18.0);
        if pos.x + size.x > screen.right() - 8.0 {
            pos.x = (pointer.x - 14.0 - size.x).max(screen.left() + 8.0);
        }
        if pos.y + size.y > screen.bottom() - 8.0 {
            pos.y = (pointer.y - 18.0 - size.y).max(screen.top() + 8.0);
        }
        let palette = self.palette;
        let shadow = egui::epaint::Shadow {
            offset: [0, 4],
            blur: 14,
            spread: 0,
            color: if self.dark {
                Color32::from_black_alpha(140)
            } else {
                Color32::from_black_alpha(55)
            },
        };
        egui::Area::new(Id::unique("text-drag-ghost"))
            .order(egui::Order::Tooltip)
            .fixed_pos(pos)
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(palette.raised)
                    .stroke(Stroke::new(1.0, palette.hair))
                    .corner_radius(8.0)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .shadow(shadow)
                    .show(ui, |ui| {
                        ui.set_max_width(240.0);
                        ui.horizontal(|ui| {
                            let (grip, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                            ui.painter().rect_filled(
                                Rect::from_center_size(grip.center(), Vec2::new(2.0, 8.0)),
                                1.0,
                                palette.violet,
                            );
                            ui.add_space(5.0);
                            ui.label(
                                egui::RichText::new(preview)
                                    .font(FontId::new(12.5, fonts::regular()))
                                    .color(palette.ink),
                            );
                        });
                    });
            });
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
        if self.settings.is_some() || self.overlay_open() {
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

    /// The link menu shared by every Markdown surface. A left click on a link only records a
    /// destination; this is the one place that turns it into a small, keyboard-accessible menu.
    fn open_link_menu(&mut self, ctx: &Context, request: crate::gui::markdown::LinkMenuRequest) {
        use crate::gui::markdown::LinkTarget;
        let (url, local) = match request.target {
            LinkTarget::Web(url) => (url, false),
            LinkTarget::Local(path) => (path.display().to_string(), true),
        };
        let mut menu = ContextMenu::new(request.anchor);
        menu.heading = Some("Link".to_owned());
        menu.item(
            t(self.cfg.language, "Open in Preview", "在Preview打开"),
            Some("panel"),
            None,
            ContextAction::OpenLinkPreview {
                url: url.clone(),
                local,
            },
        );
        let external = if local {
            t(self.cfg.language, "Open in default app", "在默认应用中打开")
        } else {
            t(self.cfg.language, "Open in browser", "在浏览器中打开")
        };
        menu.item(
            external,
            Some("external"),
            None,
            ContextAction::OpenLinkExternal { url, local },
        );
        self.show_context_menu(ctx, menu);
    }

    fn open_composer_context(&mut self, ctx: &Context, anchor: Pos2) {
        if self.settings.is_some() || self.overlay_open() {
            return;
        }
        let language = self.cfg.language;
        let id = Id::unique("composer-input");
        let has_selection = egui::text_edit::TextEditState::load(ctx, id)
            .and_then(|state| state.cursor.char_range())
            .is_some_and(|range| !range.is_empty());
        let has_text = !self.composer.is_empty();
        let mut menu = if has_selection {
            ContextMenu::selection(language, anchor)
        } else {
            ContextMenu::new(anchor)
        };
        if has_selection {
            menu.item(
                t(language, "Cut", "剪切"),
                Some("cut"),
                Some("Ctrl+X".to_owned()),
                ContextAction::ComposerCut,
            );
            menu.item(
                t(language, "Copy", "复制"),
                Some("copy"),
                Some("Ctrl+C".to_owned()),
                ContextAction::ComposerCopy,
            );
        } else {
            menu.disabled(t(language, "Cut", "剪切"), Some("cut"), Some("Ctrl+X".to_owned()));
            menu.disabled(t(language, "Copy", "复制"), Some("copy"), Some("Ctrl+C".to_owned()));
        }
        menu.item(
            t(language, "Paste", "粘贴"),
            Some("paste"),
            Some("Ctrl+V".to_owned()),
            ContextAction::ComposerPaste,
        );
        if has_text {
            menu.item(
                t(language, "Select all", "全选"),
                None,
                Some("Ctrl+A".to_owned()),
                ContextAction::ComposerSelectAll,
            );
        } else {
            menu.disabled(t(language, "Select all", "全选"), None, Some("Ctrl+A".to_owned()));
        }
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
            ContextAction::ComposerCut => self.composer_cut(ctx),
            ContextAction::ComposerCopy => self.composer_copy(ctx),
            ContextAction::ComposerPaste => self.composer_paste(ctx),
            ContextAction::ComposerSelectAll => self.composer_select_all(ctx),
            ContextAction::ToggleWork(key) => self.conversation_ui.toggle_work(&key),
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
            ContextAction::ClearTextSelection => {
                ctx.plugin::<egui::text_selection::LabelSelectionState>()
                    .lock()
                    .clear_selection();
                ctx.request_repaint();
            }
            ContextAction::OpenLinkPreview { url, local } => {
                if local {
                    self.workbench.show_file(PathBuf::from(url));
                    ctx.request_repaint();
                } else if !self.workbench.open_preview_url(url) {
                    self.notice_l("All eight browser tabs are in use.", "已打开 8 个浏览器标签页。");
                }
            }
            ContextAction::OpenLinkExternal { url, local } => {
                let result = if local {
                    barehand_platform::system::open_path(Path::new(&url))
                } else {
                    barehand_platform::system::open_url(&url)
                };
                if let Err(error) = result {
                    self.notice(&error);
                }
            }
            ContextAction::Branch(request) => self.branch_in_new_chat(ctx, request),
            ContextAction::Retry(request) => self.retry_turn(request, ctx),
            ContextAction::RewindTo { user_index } => {
                if let Some(ConvItem::User {
                    text,
                    images,
                    audio,
                    ts,
                    ..
                }) = self
                    .view_items
                    .iter()
                    .find(|item| matches!(item, ConvItem::User { user_index: index, .. } if *index == user_index))
                {
                    self.open_rewind(
                        conversation::RewindRequest {
                            user_index,
                            text: text.clone(),
                            images: images.clone(),
                            audio: audio.clone(),
                            ts: *ts,
                        },
                        ctx,
                    );
                }
            }
        }
    }

    fn composer_range(&self, ctx: &Context) -> Option<(egui::text::CCursorRange, String)> {
        let id = Id::unique("composer-input");
        let state = egui::text_edit::TextEditState::load(ctx, id)?;
        let range = state.cursor.char_range().filter(|range| !range.is_empty())?;
        Some((range, range.slice_str(&self.composer).to_owned()))
    }

    fn composer_copy(&mut self, ctx: &Context) {
        if let Some((_, selected)) = self.composer_range(ctx) {
            ctx.copy_text(selected);
            self.notice_l("Copied", "已复制");
        }
    }

    fn composer_cut(&mut self, ctx: &Context) {
        let Some((range, selected)) = self.composer_range(ctx) else {
            return;
        };
        let id = Id::unique("composer-input");
        let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
        let [min, max] = range.sorted_cursors();
        let start = min.index.0;
        let end = max.index.0;
        if let (Some(start_byte), Some(end_byte)) =
            (char_offset(&self.composer, start), char_offset(&self.composer, end))
        {
            ctx.copy_text(selected);
            self.composer.replace_range(start_byte..end_byte, "");
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(start))));
            state.store(ctx, id);
            ctx.memory_mut(|memory| memory.request_focus(id));
            self.focus_composer = true;
        }
    }

    fn composer_paste(&mut self, ctx: &Context) {
        self.composer_paste_from_host(ctx, false);
    }

    pub(super) fn composer_wants_clipboard_paste(&self, ctx: &Context) -> bool {
        !self.any_modal()
            && self.splash.is_none()
            && !self.model_picker_open
            && !self.workbench.terminal_focused()
            && (self.focus_composer || ctx.memory(|memory| memory.has_focus(Id::unique("composer-input"))))
    }

    pub(super) fn composer_paste_from_host(&mut self, ctx: &Context, prefer_text: bool) {
        use barehand_platform::clipboard::{Paste, read_paste};
        match read_paste(prefer_text) {
            Ok(Paste::Text(text)) if !text.is_empty() => {
                if text.contains("\r\n") {
                    self.composer_insert_text(ctx, &text.replace("\r\n", "\n"));
                } else {
                    self.composer_insert_text(ctx, &text);
                }
            }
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

    fn composer_insert_text(&mut self, ctx: &Context, text: &str) {
        let id = Id::unique("composer-input");
        let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
        let (start, end) = state
            .cursor
            .char_range()
            .map(|range| {
                let [min, max] = range.sorted_cursors();
                (min.index.0, max.index.0)
            })
            .unwrap_or_else(|| {
                let end = self.composer.chars().count();
                (end, end)
            });
        if let (Some(start_byte), Some(end_byte)) =
            (char_offset(&self.composer, start), char_offset(&self.composer, end))
        {
            self.composer.replace_range(start_byte..end_byte, text);
            let caret = start + text.chars().count();
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(caret))));
            state.store(ctx, id);
            ctx.memory_mut(|memory| memory.request_focus(id));
            self.focus_composer = true;
        }
    }

    fn composer_select_all(&mut self, ctx: &Context) {
        let id = Id::unique("composer-input");
        let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::select_all_str(&self.composer)));
        state.store(ctx, id);
        ctx.memory_mut(|memory| memory.request_focus(id));
        self.focus_composer = true;
    }

    fn open_rename_dialog(&mut self, id: &str) {
        self.overlay_suppress = true;
        let Some(meta) = self.sessions.iter().find(|session| session.id == id) else {
            return;
        };
        self.model_picker_open = false;
        self.rename_dialog = Some(overlays::RenameState::new(id, &meta.title));
    }

    fn open_delete_dialog(&mut self, id: &str) {
        self.overlay_suppress = true;
        let Some(meta) = self.sessions.iter().find(|session| session.id == id) else {
            return;
        };
        self.model_picker_open = false;
        self.delete_dialog = Some(overlays::DeleteState::new(id, &meta.title));
    }

    fn open_rewind(&mut self, request: conversation::RewindRequest, ctx: &Context) {
        let Some(session_id) = self.view_session.clone() else {
            return;
        };
        if self.workers.contains_key(&session_id) || self.transfer_reads(&session_id) {
            self.notice_l(
                "Wait for the conversation to finish working before rewinding.",
                "请等对话处理完成后再回退。",
            );
            return;
        }
        let Some(meta) = self.sessions.iter().find(|session| session.id == session_id).cloned() else {
            self.notice_l("That conversation is no longer available.", "该对话已不存在。");
            return;
        };
        let session_files = match self.store.files(&session_id) {
            Ok(files) => files,
            Err(error) => {
                self.notice_with("The conversation files are unavailable", "对话文件不可用", error);
                return;
            }
        };
        let work_dir = std::path::Path::new(&meta.cwd).to_path_buf();
        let user_index = request.user_index;
        let text = request.text;
        let images = request.images;
        let audio = request.audio;
        let ts = request.ts;
        self.overlay_suppress = true;
        self.model_picker_open = false;
        self.pending_picker_model = None;
        self.rewind_dialog = Some(rewind_dialog::RewindState::loading(
            session_id,
            user_index,
            text,
            images,
            audio,
            ctx,
            &session_files.dir,
            &work_dir,
            ts,
        ));
    }

    fn perform_rewind(&mut self, ctx: &Context, state: rewind_dialog::RewindState) {
        let message = RetryRequest {
            user_index: state.user_index,
            text: state.text,
            images: state.images,
            audio: state.audio,
            ts: state.ts,
        };
        let plan = crate::rewind::FilePlan {
            turn: state.turn,
            boundary: state.boundary,
            restore: state.restore_files,
            force: state.conflicts > 0,
        };
        self.start_rewind(ctx, state.session_id, message, Some(plan));
    }

    fn start_rewind(
        &mut self,
        ctx: &Context,
        session_id: String,
        message: RetryRequest,
        plan: Option<crate::rewind::FilePlan>,
    ) {
        if self.file_operation_busy()
            || self.view_session.as_deref() != Some(&session_id)
            || self.workers.contains_key(&session_id)
            || self.transfer_reads(&session_id)
            || self.imports.pending(&session_id)
        {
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
                    retry: plan.is_none(),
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

    fn poll_rewind(&mut self, ctx: &Context) {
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
            self.drafts.insert(done.session, done.draft);
            return;
        }
        self.rewind_view_history(done.index);
        if let Some(error) = done.warning {
            self.notice_with("The checkpoint list could not be updated", "无法更新检查点列表", error);
        }
        let previous = std::mem::replace(&mut self.composer, done.draft.text);
        let attachments = std::mem::replace(&mut self.composer_attachments, done.draft.attachments);
        self.focus_composer = true;
        let fresh_items = self.conversation_items(&done.session);
        self.replace_view_items(fresh_items);
        self.conversation_ui = ConversationUiState::default();
        self.scroll_conversation_to_latest(false);
        self.workbench.refresh_changes();
        self.workbench.refresh_files();
        self.invalidate_session_index();
        if done.retry {
            // Retry is already expanded user text, not a new slash command.
            self.send_message(ctx, false);
            if self.workers.contains_key(&done.session) {
                self.composer = previous;
                self.composer_attachments = attachments;
                return;
            }
        } else {
            self.notice_l(
                "Rewound. The message is back in the composer for editing.",
                "已回退。消息已回到输入框，可继续编辑。",
            );
        }
        if !previous.is_empty() {
            if !self.composer.is_empty() {
                self.composer.push_str("\n\n");
            }
            self.composer.push_str(&previous);
        }
        self.composer_attachments.extend(attachments);
    }

    fn new_conversation_in_project(&mut self, name: &str) {
        let Some(project) = self.cfg.projects.iter().find(|project| project.name == name).cloned() else {
            self.notice_l("That project is no longer in the sidebar.", "该项目已不在侧栏中。");
            return;
        };
        if !std::path::Path::new(&project.path).is_dir() {
            self.notice_l("That project folder is missing.", "该项目的文件夹不存在。");
            return;
        }
        self.new_conversation();
        self.pending_project = Some(project.name);
        self.remember_view();
    }

    /// Add or select a project folder (a Git worktree from the Git panel) and start a new
    /// conversation there.
    fn open_project_path(&mut self, path: PathBuf) {
        if !path.is_dir() {
            self.notice_l(
                "That project folder is no longer available.",
                "该项目的文件夹已不可用。",
            );
            return;
        }
        let name = match self
            .cfg
            .projects
            .iter()
            .find(|project| crate::same_file_path(std::path::Path::new(&project.path), &path))
        {
            Some(project) => project.name.clone(),
            None => {
                self.add_project_path(path.clone());
                match self
                    .cfg
                    .projects
                    .iter()
                    .find(|project| crate::same_file_path(std::path::Path::new(&project.path), &path))
                {
                    Some(project) => project.name.clone(),
                    None => return,
                }
            }
        };
        self.new_conversation_in_project(&name);
    }

    fn add_project(&mut self) {
        self.pick_project_folder_requested = true;
        self.start_picked_project = false;
    }

    fn add_project_path(&mut self, path: PathBuf) {
        if let Some(name) = self.register_project_path(path) {
            let text = match self.cfg.language {
                Language::Chinese => format!("{name} 已添加到侧栏"),
                Language::English => format!("{name} added to the sidebar"),
            };
            self.notify(text, 4.0, Some("check"));
        }
    }

    /// Add a folder to the sidebar, returning the unique project name, or explain why it was
    /// refused. Callers that have already added it to a new location can use this directly.
    fn register_project_path(&mut self, path: PathBuf) -> Option<String> {
        if !path.is_dir() {
            self.notice_l("That folder is no longer available.", "该文件夹已不可用。");
            return None;
        }
        let path_text = path.to_string_lossy().into_owned();
        if self
            .cfg
            .projects
            .iter()
            .any(|project| crate::same_file_path(std::path::Path::new(&project.path), &path))
        {
            self.notice_l("That folder is already a project.", "该文件夹已经是项目了。");
            return None;
        }
        let base = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("Project")
            .to_owned();
        let mut name = base.clone();
        let mut suffix = 2u32;
        while self.cfg.projects.iter().any(|project| project.name == name) {
            name = format!("{base} {suffix}");
            suffix += 1;
        }
        self.cfg.projects.push(Project {
            path: path_text,
            name: name.clone(),
        });
        self.save_config();
        Some(name)
    }

    fn remove_project(&mut self, path: &str) {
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
        let mut changed = false;
        let mut save_error = None;
        for index in 0..self.sessions.len() {
            let belongs = self.sessions[index]
                .project
                .as_ref()
                .is_some_and(|name| removed.iter().any(|removed| removed == name));
            if !belongs {
                continue;
            }
            let old_project = self.sessions[index].project.take();
            match self.store.save_meta(&self.sessions[index]) {
                Ok(()) => changed = true,
                Err(error) => {
                    self.sessions[index].project = old_project;
                    save_error = Some(error);
                }
            }
        }
        if let Some(error) = save_error {
            self.notice_with("The conversation could not be saved", "无法保存对话", error);
        }
        if changed {
            self.invalidate_session_index();
        }
        if self
            .pending_project
            .as_ref()
            .is_some_and(|name| !self.cfg.projects.iter().any(|project| &project.name == name))
        {
            self.pending_project = None;
        }
        self.save_config();
        self.notice_l("Project removed from the sidebar.", "项目已从侧栏移除。");
    }

    fn pin_session(&mut self, id: &str, pinned: bool) {
        let Some(mut meta) = self.sessions.iter().find(|session| session.id == id).cloned() else {
            return;
        };
        meta.pinned = pinned;
        if let Err(error) = self.store.save_meta(&meta) {
            self.notice_with("The conversation could not be saved", "无法保存对话", error);
            return;
        }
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
        let Some(mut meta) = self.sessions.iter().find(|session| session.id == id).cloned() else {
            return;
        };
        meta.archived = true;
        if let Err(error) = self.store.save_meta(&meta) {
            self.notice_with("The conversation could not be saved", "无法保存对话", error);
            return;
        }
        if self.view_session.as_deref() == Some(id) {
            self.new_conversation();
        }
        if self.clear_session_unread(id) {
            self.persist_unread();
        }
        self.index_session(meta);
        self.notify_l("archived", "已归档", 4.0, None);
    }

    fn export_session(&mut self, ctx: &Context, id: &str, format: crate::export::Format) {
        if self.transfer.is_some() {
            self.notice_l("Wait for the current copy to finish.", "请等待当前复制操作完成。");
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
        self.start_session_transfer(ctx, id.to_owned(), move || {
            let meta = store.load(&source).map_err(|e| e.to_string())?;
            let files = store.files(&source).map_err(|e| e.to_string())?;
            let content = crate::export::render_session(&meta, &files, format)
                .map_err(|e| detail_text(language, "The conversation could not be exported", "无法导出对话", &e))?;
            barehand_core::paths::atomic_write(&destination, content.as_bytes())
                .map_err(|e| detail_text(language, "The export could not be written", "无法写入导出文件", &e))?;
            Ok(TransferResult::Export(destination))
        });
    }

    fn show_context_view(&mut self, id: &str) {
        if self.view_session.as_deref() != Some(id) {
            self.open_session(id);
        }
        if self.view_session.as_deref() == Some(id) {
            self.workbench.show_context();
        }
    }

    fn stop_terminals_for_workspace(&mut self, cwd: &Path) {
        self.workbench.stop_terminals_for_workspace(cwd);
    }

    /// Every foreground action that can change a working tree shares the same exclusion gate.
    /// Workers continue when their originating tab closes, so visibility is not a busy flag.
    fn file_operation_busy(&self) -> bool {
        self.rewinding.is_some()
            || self.workbench.restoring()
            || self.workbench.git_busy()
            || self.branch_chip.busy()
            || self.storage.busy()
    }

    fn workspace_busy(&self, workspace: &Path) -> bool {
        self.file_operation_busy()
            || self.sessions.iter().any(|meta| {
                (self.workers.contains_key(&meta.id)
                    || self.side_running.contains_key(&meta.id)
                    || self.transfer_reads(&meta.id))
                    && crate::same_file_path(Path::new(&meta.cwd), workspace)
            })
    }

    fn refresh_workbench_files(&mut self) {
        self.workbench.refresh_files();
    }

    fn poll_git_write(&mut self) {
        use super::git_panel::WriteResult;
        if !self.workbench.git_busy() {
            return;
        }
        let cwd = self.current_folder().map(PathBuf::from);
        if let Some(result) = self.workbench.poll_git(cwd.as_deref()) {
            self.workbench.refresh_files();
            match result {
                WriteResult::Done => {}
                WriteResult::Notice(text) => self.notify(text, 4.0, Some("check")),
                WriteResult::Failed(error) => self.notice(&error),
                WriteResult::OpenProject(path) => self.open_project_path(path),
            }
        }
    }

    fn unarchive_session(&mut self, id: &str) -> bool {
        let Ok(mut meta) = self.store.load(id) else {
            return false;
        };
        if meta.id != id || !meta.archived {
            return false;
        }
        meta.archived = false;
        if let Err(error) = self.store.save_meta(&meta) {
            self.notice_with("The conversation could not be saved", "无法保存对话", error);
            return false;
        }
        self.index_session(meta);
        true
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
        meta.title = title.to_owned();
        meta.title_auto = false;
        meta.updated = now_unix();
        if let Err(error) = self.store.save_meta(&meta) {
            self.notice_with("The conversation could not be saved", "无法保存对话", error);
            return;
        }
        self.index_session(meta);
    }

    fn delete_session(&mut self, id: &str) -> bool {
        if self.transfer_reads(id) {
            self.notice_l("Wait for the current copy to finish.", "请等待当前复制操作完成。");
            return false;
        }
        if self.workers.contains_key(id) {
            self.notice_l(
                "Stop the running turn before deleting this conversation.",
                "请先停止正在运行的本轮，再删除此对话。",
            );
            return false;
        }
        if let Err(error) = self.store.trash(id) {
            self.notice_with(
                "The conversation could not be moved to the trash",
                "无法将对话移入回收站",
                error,
            );
            return false;
        }
        self.clear_side_lane(id);
        self.workbench.stop_terminals_for_session(id);
        self.title_attempted.remove(id);
        self.hooks_started.remove(id);
        self.drafts.remove(id);
        if self.view_session.as_deref() == Some(id) {
            self.composer.clear();
            self.composer_attachments.clear();
            self.history_nav = None;
            self.new_conversation();
        }
        if self.clear_session_unread(id) {
            self.persist_unread();
        }
        self.waiting.remove(id);
        self.sessions.retain(|session| session.id != id);
        self.sidebar_rows.valid = false;
        self.sidebar_filter_last_query.clear();
        self.sidebar_filter_search.invalidate();
        self.palette_search.invalidate();
        self.conv_cache.remove(id);
        self.activity_details.remove(id);
        self.persist_drafts();
        self.notify(t(self.cfg.language, "moved to the trash", "已移入回收站"), 4.0, None);
        true
    }

    fn current_working_directory(&self) -> Option<String> {
        self.current_folder().map(str::to_owned)
    }

    fn current_folder(&self) -> Option<&str> {
        if let Some(meta) = self.current_meta() {
            return (!meta.cwd.trim().is_empty()).then_some(meta.cwd.as_str());
        }
        if self.view_new
            && let Some(name) = &self.pending_project
        {
            return self
                .cfg
                .projects
                .iter()
                .find(|project| &project.name == name)
                .map(|project| project.path.as_str())
                .filter(|path| !path.trim().is_empty());
        }
        None
    }

    fn first_message_context(&self, cwd: &Path, journal: Option<&Path>) -> barehand_agent::FirstMessageContext {
        let projects: Vec<_> = self
            .cfg
            .projects
            .iter()
            .map(|project| PathBuf::from(&project.path))
            .collect();
        let context_cwd = cwd.to_path_buf();
        let context_journal = journal.map(Path::to_path_buf);
        Arc::new(move || -> String {
            let host = barehand_agent::context::Host::default();
            let mut env = barehand_agent::context::EnvInfo::collect(&context_cwd, &host);
            env.date = barehand_platform::system::local_today();
            env.journal = context_journal.clone();
            let project_instructions = projects
                .iter()
                .find(|root| crate::folder_is_inside_or_equal(root, &context_cwd))
                .and_then(|root| barehand_agent::context::load_project_instructions(root));
            barehand_agent::context::render_context(&env, project_instructions.as_ref())
        }) as barehand_agent::FirstMessageContext
    }

    fn validate_turnable(&self, choice: &ModelChoice) -> Result<(), String> {
        validate_turnable_choice(&self.connections, choice, self.engine.is_some())
    }

    /// Store the queued pictures in the session and turn them into model content parts.
    /// A text-only model gets the stored file's path instead, like an ordinary file attachment.
    #[allow(clippy::type_complexity)]
    fn prepare_images(
        &self,
        session_id: &str,
        supported: bool,
    ) -> Result<(Vec<UserImage>, Vec<String>, Vec<String>), String> {
        let images: Vec<&attachments::PendingImage> = self
            .composer_attachments
            .iter()
            .filter_map(|attachment| match &attachment.kind {
                attachments::PendingKind::Image(image) => Some(image),
                attachments::PendingKind::Audio(_) | attachments::PendingKind::File(_) => None,
            })
            .collect();
        if images.is_empty() {
            return Ok((Vec::new(), Vec::new(), Vec::new()));
        }
        let files = self.store.files(session_id).map_err(|error| error.to_string())?;
        let mut user_images = Vec::with_capacity(images.len());
        let mut names = Vec::with_capacity(images.len());
        let mut fallback = Vec::new();
        for image in images {
            let name = store_image(&files, &image.bytes, &image.extension).map_err(|error| error.to_string())?;
            if supported {
                let data_uri = attachments::data_uri(&image.mime, &image.bytes);
                user_images.push(UserImage {
                    file_name: name.clone(),
                    data_uri,
                    detail: "auto".into(),
                });
            } else {
                fallback.push(attachments::quote_path(&files.images().join(&name)));
            }
            names.push(name);
        }
        Ok((user_images, names, fallback))
    }

    /// Turn native audio attachments into transcript parts. A non-full model keeps the original
    /// file as an ordinary path attachment instead.
    #[allow(clippy::type_complexity)]
    fn prepare_audio(
        &self,
        session_id: &str,
        supported: bool,
    ) -> Result<(Vec<UserAudio>, Vec<String>, Vec<String>), String> {
        let audios: Vec<&attachments::PendingAudio> = self
            .composer_attachments
            .iter()
            .filter_map(|attachment| match &attachment.kind {
                attachments::PendingKind::Audio(audio) => Some(audio),
                attachments::PendingKind::Image(_) | attachments::PendingKind::File(_) => None,
            })
            .collect();
        if audios.is_empty() {
            return Ok((Vec::new(), Vec::new(), Vec::new()));
        }
        if !supported {
            return Ok((
                Vec::new(),
                Vec::new(),
                audios
                    .iter()
                    .map(|audio| attachments::quote_path(&audio.path))
                    .collect(),
            ));
        }
        let files = self.store.files(session_id).map_err(|error| error.to_string())?;
        let mut user_audio = Vec::with_capacity(audios.len());
        let mut names = Vec::with_capacity(audios.len());
        for audio in audios {
            let bytes = attachments::read_bounded(&audio.path, attachments::MAX_AUDIO_BYTES)?;
            let name = store_audio(&files, &bytes, &audio.extension).map_err(|error| error.to_string())?;
            let data_uri = attachments::data_uri(&audio.mime, &bytes);
            user_audio.push(UserAudio {
                file_name: name.clone(),
                name: audio.name.clone(),
                data_uri,
                format: audio.format.clone(),
                path: Some(audio.path.to_string_lossy().into_owned()),
            });
            names.push(name);
        }
        Ok((user_audio, names, Vec::new()))
    }

    /// Move the composer's attachments into a queued message. Images are stored in the session's
    /// images folder right away so the outbox can show their thumbnails while they wait.
    fn queued_attachments(&self, session_id: &str) -> Result<Vec<outbox::WaitingAttachment>, String> {
        let has_images = self
            .composer_attachments
            .iter()
            .any(|attachment| matches!(&attachment.kind, attachments::PendingKind::Image(_)));
        let files = if has_images {
            Some(self.store.files(session_id).map_err(|error| error.to_string())?)
        } else {
            None
        };
        let mut queued = Vec::new();
        for attachment in &self.composer_attachments {
            match &attachment.kind {
                attachments::PendingKind::Image(image) => {
                    let files = files.as_ref().expect("images were checked above");
                    let stored =
                        store_image(files, &image.bytes, &image.extension).map_err(|error| error.to_string())?;
                    queued.push(outbox::WaitingAttachment::Image {
                        name: image.name.clone(),
                        stored,
                    });
                }
                attachments::PendingKind::Audio(audio) => {
                    queued.push(outbox::WaitingAttachment::File(Arc::new(outbox::QueuedFile {
                        name: audio.name.clone(),
                        size: audio.size,
                        content: outbox::QueuedFileContent::Path(audio.path.clone()),
                    })));
                }
                attachments::PendingKind::File(file) => {
                    let content = match &file.content {
                        attachments::PendingFileContent::Text(text) => outbox::QueuedFileContent::Text(text.clone()),
                        attachments::PendingFileContent::Path(path) => outbox::QueuedFileContent::Path(path.clone()),
                    };
                    queued.push(outbox::WaitingAttachment::File(Arc::new(outbox::QueuedFile {
                        name: file.name.clone(),
                        size: file.size,
                        content,
                    })));
                }
            }
        }
        Ok(queued)
    }

    /// Turn a queued message's attachments into model parts and ordinary-file fallbacks.
    #[allow(clippy::type_complexity)]
    fn queued_media(
        &self,
        session_id: &str,
        attachments: &[outbox::WaitingAttachment],
        supports_image: bool,
        supports_audio: bool,
    ) -> Result<(Vec<UserImage>, Vec<String>, Vec<UserAudio>, Vec<String>, Vec<String>), String> {
        let images: Vec<&str> = attachments
            .iter()
            .filter_map(|attachment| match attachment {
                outbox::WaitingAttachment::Image { stored, .. } => Some(stored.as_str()),
                outbox::WaitingAttachment::File(_) => None,
            })
            .collect();
        let audio_files: Vec<&outbox::QueuedFile> = attachments
            .iter()
            .filter_map(|attachment| match attachment {
                outbox::WaitingAttachment::File(file)
                    if supports_audio
                        && matches!(&file.content, outbox::QueuedFileContent::Path(path) if attachments::is_audio_path(path)) =>
                {
                    Some(file.as_ref())
                }
                _ => None,
            })
            .collect();
        if images.is_empty() && audio_files.is_empty() {
            return Ok((Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new()));
        }
        let files = self.store.files(session_id).map_err(|error| error.to_string())?;
        let mut user_images = Vec::with_capacity(images.len());
        let mut image_names = Vec::with_capacity(images.len());
        let mut image_fallback = Vec::new();
        for stored in images {
            let path = files.images().join(stored);
            if supports_image {
                let bytes = attachments::read_bounded(&path, attachments::MAX_IMAGE_BYTES)
                    .map_err(|error| format!("Could not read the queued image {stored}: {error}"))?;
                let extension = Path::new(stored)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .unwrap_or("png")
                    .to_ascii_lowercase();
                let mime = attachments::image_mime(&extension);
                let data_uri = attachments::data_uri(&mime, &bytes);
                user_images.push(UserImage {
                    file_name: stored.to_owned(),
                    data_uri,
                    detail: "auto".into(),
                });
            } else {
                image_fallback.push(attachments::quote_path(&path));
            }
            image_names.push(stored.to_owned());
        }
        let mut user_audio = Vec::with_capacity(audio_files.len());
        let mut audio_names = Vec::with_capacity(audio_files.len());
        for file in audio_files {
            let outbox::QueuedFileContent::Path(path) = &file.content else {
                continue;
            };
            let extension = path
                .extension()
                .and_then(|extension| extension.to_str())
                .unwrap_or("wav")
                .to_ascii_lowercase();
            let bytes = attachments::read_bounded(path, attachments::MAX_AUDIO_BYTES)?;
            let stored = store_audio(&files, &bytes, &extension).map_err(|error| error.to_string())?;
            let data_uri = attachments::data_uri(attachments::audio_mime(&extension), &bytes);
            user_audio.push(UserAudio {
                file_name: stored.clone(),
                name: file.name.clone(),
                data_uri,
                format: if extension == "mp3" { "mp3".into() } else { extension },
                path: Some(path.to_string_lossy().into_owned()),
            });
            audio_names.push(stored);
        }
        Ok((user_images, image_names, user_audio, audio_names, image_fallback))
    }

    /// The text that goes to the model: typed words first, then file contents or local paths.
    fn compose_attachment_text(&self, typed: &str) -> String {
        let mut parts = Vec::new();
        if !typed.is_empty() {
            parts.push(typed.to_owned());
        }
        for attachment in &self.composer_attachments {
            if let attachments::PendingKind::File(file) = &attachment.kind {
                match &file.content {
                    attachments::PendingFileContent::Text(text) => {
                        parts.push(attachments::file_block(&file.name, text));
                    }
                    attachments::PendingFileContent::Path(path) => {
                        parts.push(attachments::quote_path(path));
                    }
                }
            }
        }
        parts.join("\n\n")
    }

    fn append_fallback_paths(text: &mut String, fallback: Vec<String>) {
        for path in fallback {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&path);
        }
    }

    fn attachment_title_source(&self, typed: &str) -> String {
        if !typed.is_empty() {
            return typed.to_owned();
        }
        self.composer_attachments
            .first()
            .map(|attachment| attachment.display_name().to_owned())
            .unwrap_or_default()
    }

    fn attach_paths(&mut self, ctx: &Context, paths: Vec<PathBuf>) {
        for path in paths {
            self.queue_attachment(ctx, attachments::Import::Path(path));
        }
    }

    fn attach_pasted_image(&mut self, ctx: &Context, image: Arc<egui::ColorImage>) {
        self.queue_attachment(ctx, attachments::Import::Pixels(image));
    }

    fn queue_attachment(&mut self, ctx: &Context, source: attachments::Import) {
        let key = self.view_session.as_deref().unwrap_or_default();
        if !self.imports.push(key, self.next_attachment_id, source) {
            self.notice_l(
                "Too many attachments waiting. Try a smaller batch.",
                "等待处理的附件过多，请分批添加。",
            );
            return;
        }
        self.next_attachment_id = self.next_attachment_id.wrapping_add(1);
        self.focus_composer = true;
        ctx.request_repaint();
    }

    fn poll_imports(&mut self, ctx: &Context) {
        if let Some((key, batch)) = self.imports.poll() {
            let errors = if key == self.draft_id() {
                batch.append_to(&mut self.composer_attachments)
            } else if key.is_empty() || self.sessions.iter().any(|meta| meta.id == key) {
                batch.append_to(&mut self.drafts.entry(key).or_default().attachments)
            } else {
                Vec::new() // deleted while loading
            };
            if !errors.is_empty() {
                self.notice(&errors.join("\n"));
            }
        }
        if let Some(key) = self.imports.next_draft() {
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
        if self.settings.is_some() {
            return;
        }
        self.attach_paths(ctx, paths);
        ctx.request_repaint();
    }

    pub fn dropped_text(&mut self, ctx: &Context, text: String, pos: Option<Pos2>) {
        if self.settings.is_some() {
            // Settings inputs consume the pending text as a normal text event on the next pass.
        }
        let pos = pos
            .or_else(|| ctx.input(|input| input.pointer.latest_pos()))
            .unwrap_or_else(|| ctx.input(|input| input.viewport_rect().center()));
        self.pending_text_drop = Some((text, pos));
        ctx.request_repaint();
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_session_turn(
        &mut self,
        meta: &SessionMeta,
        choice: &ModelChoice,
        effort: Option<String>,
        text: String,
        images: Vec<UserImage>,
        audios: Vec<UserAudio>,
    ) -> Result<(), String> {
        self.validate_turnable(choice)?;
        if self.storage.transferring(Path::new(&meta.cwd)) {
            return Err(t(
                self.cfg.language,
                "Wait for the workspace transfer to finish.",
                "请等待工作区传输完成。",
            )
            .to_owned());
        }
        let files = self.store.files(&meta.id).map_err(|error| error.to_string())?;
        let transcript = files.transcript();
        let cwd = PathBuf::from(&meta.cwd);
        let connection = self
            .connections
            .get(choice.connection_index)
            .ok_or_else(|| "The selected model is no longer available.".to_owned())?;
        let (cache_keepalive_s, cache_keepalive_max) = connection.cache_keepalive(&self.cfg);
        // A conversation keeps the connection settings it started with; only conversations
        // started after an edit see the new address, wire API or extra request fields.
        let (style, base_url, extra_body) = turn_wire(meta.connection.as_ref(), connection);
        let service_id = connection.service.id.to_owned();
        let api_key = connection.api_key.clone();
        let engine = self
            .engine
            .clone()
            .ok_or_else(|| "PowerShell 7 or Windows PowerShell 5.1 was not found.".to_owned())?;
        let journal = files.journal();
        // The runtime already has the authoritative transcript and invokes this
        // only when needed. Never read the entire history twice to decide here.
        let first_message_context = Some(self.first_message_context(&cwd, Some(&journal)));
        let transport: Arc<dyn Transport> = Arc::new(WinHttpTransport::default());
        let mut turn = TurnConfig::base(
            transcript,
            cwd.clone(),
            meta.id.clone(),
            style,
            base_url,
            choice.reference.model.clone(),
            transport,
        );
        turn.service_id = service_id;
        turn.first_message_context = first_message_context;
        turn.context_window = choice.model.context_window;
        turn.input_type = choice.model.input_type();
        turn.new_user_audio = audios;
        turn.api_key = api_key;
        turn.effort = effort;
        turn.extra_body = extra_body;
        turn.prompt_cache_key = Some(prompt_cache_key(&meta.id));
        turn.setup = connection.setup();
        turn.tools = vec![shell_tool(&cwd)];
        // The workbench keys its terminal with the same Option<PathBuf> / Option<String> Debug form
        // the drawer uses, so the turn's shell and the visible Shell tab are one ConPTY.
        let context = format!("{:?}|{:?}", Some(cwd.clone()), Some(meta.id.clone()));
        if self.cfg.shell_environment_policy.is_none() {
            turn.shared_shell = self.workbench.ensure_shared_shell(&context, Some(&engine), &cwd);
        }
        turn.engine = Some(engine);
        turn.retry = RetryPolicy::default();
        turn.set_network_limits(
            self.cfg.request_max_retries,
            self.cfg.stream_max_retries,
            self.cfg.stream_idle_timeout_ms,
            self.cfg.retry_budget_s,
            self.cfg.unbounded_connection_retries,
        );
        turn.cache_keepalive_s = cache_keepalive_s;
        turn.cache_keepalive_max = cache_keepalive_max;
        turn.shell_env_policy = self.cfg.shell_environment_policy.clone();
        let hook_runner = turn.attach_hooks(self.cfg.hooks.clone());
        let post_turn_hook = (!self.cfg.hooks.post_turn.is_empty()).then(|| Arc::clone(&hook_runner));
        let model_updates = Arc::new(Mutex::new(None::<ModelUpdate>));
        turn.model_updates = Some(Arc::clone(&model_updates));

        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>();
        let event_tx = self.worker_tx.clone();
        let done_tx = self.worker_tx.clone();
        let event_session = meta.id.clone();
        let done_session = meta.id.clone();
        let start_text = text;
        let start_images = images;
        let spawn = thread::Builder::new().name("barehand-turn".into()).spawn(move || {
            let mut emit = |event: AgentEvent| {
                let _ = event_tx.send(WorkerMessage::Event {
                    session_id: event_session.clone(),
                    event,
                });
            };
            let started = Instant::now();
            let outcome = run_turn_with_steer(
                &turn,
                Start::NewUser {
                    text: start_text,
                    images: start_images,
                },
                &worker_cancel,
                &steer_rx,
                &mut emit,
            );
            if let Some(runner) = post_turn_hook {
                let status = outcome.status.as_str();
                let elapsed = started.elapsed().as_secs_f64();
                let _ = thread::Builder::new()
                    .name("barehand-hooks".into())
                    .spawn(move || runner.post_turn(status, elapsed));
            }
            let _ = done_tx.send(WorkerMessage::Done {
                session_id: done_session,
                outcome,
            });
        });
        if let Err(error) = spawn {
            return Err(format!("The turn worker could not start: {error}"));
        }
        self.workers.insert(
            meta.id.clone(),
            WorkerHandle {
                cancel,
                steer: steer_tx,
                model_updates,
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
        if self.view_new || self.view_session.as_deref() == Some(meta.id.as_str()) {
            self.conversation_ui.live_work_open = true;
        }
        Ok(())
    }

    fn accept_mention(&mut self, ctx: &Context, index: Option<usize>) -> bool {
        let caret = match index {
            Some(index) => self.mention.accept(&mut self.composer, index),
            None => self.mention.accept_selected(&mut self.composer),
        };
        let Some(caret) = caret else {
            return false;
        };
        let input_id = Id::unique("composer-input");
        let mut state = egui::text_edit::TextEditState::load(ctx, input_id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(caret))));
        state.store(ctx, input_id);
        self.history_nav = None;
        ctx.request_repaint();
        true
    }

    fn accept_slash(&mut self, ctx: &Context, index: Option<usize>) -> bool {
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
        let input_id = Id::unique("composer-input");
        let mut state = egui::text_edit::TextEditState::load(ctx, input_id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(caret))));
        state.store(ctx, input_id);
        self.mention.clear();
        self.history_nav = None;
        self.focus_composer = true;
        if let Some(command) = command {
            self.execute_slash(ctx, command, "");
        }
        ctx.request_repaint();
        true
    }

    fn edit_completion_folders(&mut self, add: bool, argument: &str) {
        let Some(cwd) = self.current_working_directory() else {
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
            Path::new(&cwd).join(argument.trim_matches('"'))
        };
        let Ok(folder) = std::path::absolute(folder) else {
            return self.notice_l("Invalid folder path.", "文件夹路径无效。");
        };
        if add && !folder.is_dir() {
            return self.notice_l("Folder not found.", "未找到该文件夹。");
        }
        let key = mentions::folder_key(&cwd);
        let path = folder.to_string_lossy().into_owned();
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
            Command::AddDir | Command::RemoveDir => self.edit_completion_folders(command == Command::AddDir, argument),
            Command::New => self.new_conversation_like_current(),
            Command::Model => self.open_model_chooser(ctx, true),
            Command::Effort => self.open_model_chooser(ctx, false),
            Command::Diff => {
                if self.view_session.is_some() {
                    self.workbench.show_changes();
                } else {
                    self.notice_l("There is no session yet.", "还没有会话。");
                }
            }
            Command::Undo => {
                let Some(id) = self.view_session.clone() else {
                    self.notice_l("There is no session yet.", "还没有会话。");
                    return;
                };
                if self.workers.contains_key(&id) {
                    self.notice_l("This waits until the model is done.", "这会等到模型完成后再发送。");
                    return;
                }
                self.workbench.show_changes_undo();
            }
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
        let project = self
            .current_meta()
            .and_then(|meta| meta.project.clone())
            .filter(|name| self.cfg.projects.iter().any(|project| &project.name == name))
            .or_else(|| {
                self.current_working_directory()
                    .and_then(|folder| project_name_for_folder(&self.cfg.projects, &folder))
            })
            .or_else(|| {
                self.pending_project
                    .clone()
                    .filter(|name| self.cfg.projects.iter().any(|project| &project.name == name))
            });
        if let Some(name) = project {
            self.new_conversation_in_project(&name);
        } else {
            self.new_conversation();
        }
    }

    fn open_model_chooser(&mut self, ctx: &Context, focus_search: bool) {
        self.refresh_auth_models(false);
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
                choice.reference.model.clone()
            } else {
                choice.model.label.clone()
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
        let request = self.view_items.iter().rev().find_map(|item| match item {
            ConvItem::User {
                text,
                images,
                audio,
                queued: false,
                ts,
                user_index,
            } => Some(conversation::RewindRequest {
                user_index: *user_index,
                text: text.clone(),
                images: images.clone(),
                audio: audio.clone(),
                ts: *ts,
            }),
            _ => None,
        });
        let Some(request) = request else {
            self.notice_l("There is nothing to go back to yet.", "还没有可回退的内容。");
            return;
        };
        self.open_rewind(request, ctx);
    }

    fn copy_last_reply(&mut self, ctx: &Context) {
        let text = self.view_items.iter().rev().find_map(|item| match item {
            ConvItem::Assistant { text, .. } if !text.trim().is_empty() => Some(text.clone()),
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

    fn send_current(&mut self, ctx: &Context) {
        self.send_message(ctx, true);
    }

    fn send_message(&mut self, ctx: &Context, parse_commands: bool) {
        if self.imports.pending(self.draft_id()) {
            self.notice_l("Wait for attachments to finish loading.", "请等待附件加载完成。");
            return;
        }
        if self.view_session.as_deref().is_some_and(|id| self.transfer_reads(id)) {
            self.notice_l("Wait for the current copy to finish.", "请等待当前复制操作完成。");
            return;
        }
        let mut typed = self.composer.trim().to_owned();
        let was_new = self.view_new;
        if typed.is_empty() && self.composer_attachments.is_empty() {
            return;
        }
        if parse_commands && self.composer.starts_with('/') {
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
                    if self.user_commands.pending() {
                        self.notice_l(
                            "Still reading commands. Try again shortly.",
                            "正在读取命令，请稍后重试。",
                        );
                        return;
                    }
                    if let Some(commands) = self.user_commands.value.as_deref()
                        && let Some(expanded) = user_commands::expand(commands, &typed)
                    {
                        typed = expanded;
                    } else {
                        self.notice(&slash::unknown_message(&name, near));
                        return;
                    }
                }
                slash::Parsed::Message => {}
            }
        }
        if typed.trim().is_empty() && self.composer_attachments.is_empty() {
            self.notice_l("That command has no text.", "该命令没有可发送的文本。");
            return;
        }
        if let Some(id) = self.view_session.clone()
            && self.workers.contains_key(&id)
        {
            let attachments = match self.queued_attachments(&id) {
                Ok(attachments) => attachments,
                Err(error) => {
                    self.notice_with("The attachments could not be queued", "无法将附件加入队列", error);
                    return;
                }
            };
            self.wait_current(&id, &typed, outbox::WaitingMode::Queue, attachments);
            return;
        }
        let Some(choice) = self.current_model() else {
            self.notice_l(
                "Connect a model to send this. Your message stays here until you do.",
                "请先连接模型再发送；在此之前消息会保留在这里。",
            );
            return;
        };
        if let Err(message) = self.validate_turnable(&choice) {
            self.notice(&message);
            return;
        }
        let effort = self.current_effort();
        let timestamp = now_unix();
        let supports_image = choice.model.supports_image();
        let supports_audio = choice.model.supports_audio();
        let mut outgoing_text = self.compose_attachment_text(&typed);
        let title_source = self.attachment_title_source(&typed);

        if self.view_new {
            let pending_project = self.pending_project.clone();
            let project = match pending_project.as_deref() {
                Some(name) => match self.cfg.projects.iter().find(|project| project.name == name).cloned() {
                    Some(project) if std::path::Path::new(&project.path).is_dir() => Some(project),
                    Some(_) => {
                        self.notice_l("That project folder is missing.", "该项目的文件夹不存在。");
                        return;
                    }
                    None => {
                        self.notice_l("That project is no longer in the sidebar.", "该项目已不在侧栏中。");
                        return;
                    }
                },
                None => None,
            };
            let mut meta = match self.store.create("") {
                Ok(meta) => meta,
                Err(error) => {
                    self.notice_with("The conversation could not be created", "无法创建对话", error);
                    return;
                }
            };
            if let Some(project) = &project {
                meta.cwd = project.path.clone();
                meta.project = Some(project.name.clone());
            } else {
                let workspace = self.paths.root().join("conversations").join(&meta.id);
                if let Err(error) = std::fs::create_dir_all(&workspace) {
                    let _ = self.store.trash(&meta.id);
                    self.notice_with(
                        "The conversation folder could not be created",
                        "无法创建对话文件夹",
                        error,
                    );
                    return;
                }
                meta.cwd = workspace.to_string_lossy().into_owned();
            }
            meta.title = title_from_message(&title_source);
            meta.title_auto = true;
            meta.updated = timestamp;
            meta.interactive = true;
            meta.provider = Some(choice.reference.provider.clone());
            meta.model = Some(choice.reference.model.clone());
            meta.effort = effort.clone();
            self.capture_connection(&mut meta, &choice);
            if let Err(error) = self.store.save_meta(&meta) {
                let _ = self.store.trash(&meta.id);
                self.notice_with("The conversation could not be saved", "无法保存对话", error);
                return;
            }
            let (user_images, image_names, image_fallback) = match self.prepare_images(&meta.id, supports_image) {
                Ok(images) => images,
                Err(error) => {
                    let _ = self.store.trash(&meta.id);
                    self.notice_with("The images could not be stored", "无法保存图片", error);
                    return;
                }
            };
            let (user_audio, audio_names, audio_fallback) = match self.prepare_audio(&meta.id, supports_audio) {
                Ok(audio) => audio,
                Err(error) => {
                    let _ = self.store.trash(&meta.id);
                    self.notice_with("The audio could not be stored", "无法保存音频", error);
                    return;
                }
            };
            Self::append_fallback_paths(&mut outgoing_text, image_fallback);
            Self::append_fallback_paths(&mut outgoing_text, audio_fallback);
            if let Err(error) =
                self.spawn_session_turn(&meta, &choice, effort, outgoing_text.clone(), user_images, user_audio)
            {
                let _ = self.store.trash(&meta.id);
                self.notice(&error);
                return;
            }
            self.view_new = false;
            self.view_session = Some(meta.id.clone());
            let fresh_items = self.conversation_items(&meta.id);
            self.replace_view_items(fresh_items);
            self.append_view_item(ConvItem::User {
                text: outgoing_text,
                images: image_names,
                audio: audio_names,
                queued: false,
                ts: timestamp,
                user_index: 0,
            });
            self.conversation_ui = ConversationUiState::default();
            self.clear_session_unread(&meta.id);
            self.start_session_hooks(&meta.id, Path::new(&meta.cwd));
            self.adopt_side_lane("", &meta.id);
            self.index_session(meta);
            self.next_model = None;
            self.next_effort = None;
            self.pending_project = None;
        } else if let Some(id) = self.view_session.clone() {
            let Some(mut meta) = self.sessions.iter().find(|session| session.id == id).cloned() else {
                self.notice_l("That conversation is no longer available.", "该对话已不存在。");
                return;
            };
            let workspace = PathBuf::from(&meta.cwd);
            if let Err(error) = std::fs::create_dir_all(&workspace) {
                self.notice_with("The working folder could not be prepared", "无法准备工作文件夹", error);
                return;
            }
            meta.updated = timestamp;
            meta.interactive = true;
            meta.provider = Some(choice.reference.provider.clone());
            meta.model = Some(choice.reference.model.clone());
            meta.effort = effort.clone();
            self.capture_connection(&mut meta, &choice);
            if let Err(error) = self.store.save_meta(&meta) {
                self.notice_with("The conversation could not be saved", "无法保存对话", error);
                return;
            }
            let (user_images, image_names, image_fallback) = match self.prepare_images(&id, supports_image) {
                Ok(images) => images,
                Err(error) => {
                    self.notice_with("The images could not be stored", "无法保存图片", error);
                    return;
                }
            };
            let (user_audio, audio_names, audio_fallback) = match self.prepare_audio(&id, supports_audio) {
                Ok(audio) => audio,
                Err(error) => {
                    self.notice_with("The audio could not be stored", "无法保存音频", error);
                    return;
                }
            };
            Self::append_fallback_paths(&mut outgoing_text, image_fallback);
            Self::append_fallback_paths(&mut outgoing_text, audio_fallback);
            if let Err(error) =
                self.spawn_session_turn(&meta, &choice, effort, outgoing_text.clone(), user_images, user_audio)
            {
                self.notice(&error);
                return;
            }
            let user_index = self
                .view_items
                .iter()
                .rev()
                .find_map(|item| match item {
                    ConvItem::User { user_index, .. } => Some(user_index.saturating_add(1)),
                    _ => None,
                })
                .unwrap_or(0);
            self.append_view_item(ConvItem::User {
                text: outgoing_text,
                images: image_names,
                audio: audio_names,
                queued: false,
                ts: timestamp,
                user_index,
            });
            self.clear_session_unread(&id);
            self.index_session(meta);
        }

        self.remember_sent(&typed);
        self.history_nav = None;
        if let Some(id) = self.view_session.as_deref()
            && let Some(worker) = self.workers.get_mut(id)
        {
            worker.unconfirmed = Some(Submitted::Draft(ComposerDraft {
                text: std::mem::take(&mut self.composer),
                attachments: std::mem::take(&mut self.composer_attachments),
            }));
        }
        self.mention.clear();
        self.slash.clear();
        self.focus_composer = true;
        self.nav_open = false;
        self.model_picker_open = false;
        self.scroll_conversation_to_latest(false);
        if was_new {
            self.drafts.remove("");
        }
        self.remember_view();
        self.persist_drafts();
    }

    /// Ctrl+Enter: ask a temporary Side Chat question without interrupting the main turn.
    fn send_side_current(&mut self, ctx: &Context) {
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
        if !self.composer_attachments.is_empty() || self.imports.pending(self.draft_id()) {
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
        let Some(choice) = self.current_model() else {
            self.notice_l(
                "Connect a model to send this. Your message stays here until you do.",
                "请先连接模型再发送；在此之前消息会保留在这里。",
            );
            return;
        };
        if let Err(error) = self.validate_turnable(&choice) {
            self.notice(&error);
            return;
        }
        let worker_id = self.next_side_worker;
        self.next_side_worker = self.next_side_worker.wrapping_add(1).max(1);
        // Every Side Chat message gets its own folder; no earlier Side transcript or log is reused.
        let temp_dir = self
            .paths
            .root()
            .join("side-chat")
            .join(format!("{}-{}", std::process::id(), worker_id));
        if let Err(error) = std::fs::create_dir_all(&temp_dir) {
            self.notice_with("The side chat folder could not be created", "无法创建过问文件夹", error);
            return;
        }
        let transcript = temp_dir.join("transcript.json");
        let workspace = temp_dir.join("workspace");
        let meta = if key.is_empty() {
            None
        } else {
            let Some(meta) = self.sessions.iter().find(|session| session.id == key).cloned() else {
                let _ = std::fs::remove_dir_all(&temp_dir);
                self.notice_l("That conversation is no longer available.", "该对话已不存在。");
                return;
            };
            Some(meta)
        };
        let source = if key.is_empty() {
            None
        } else {
            self.store.files(&key).ok().map(|files| files.transcript())
        };
        let source_journal = if key.is_empty() {
            None
        } else {
            self.store.files(&key).ok().map(|files| files.journal())
        };
        let cwd = meta
            .as_ref()
            .map(|meta| PathBuf::from(&meta.cwd))
            .or_else(|| {
                if key.is_empty() {
                    self.current_working_directory().map(PathBuf::from)
                } else {
                    None
                }
            })
            .filter(|cwd| cwd.is_dir())
            .or_else(|| std::fs::create_dir_all(&workspace).ok().map(|()| workspace.clone()));
        let Some(cwd) = cwd else {
            let _ = std::fs::remove_dir_all(&temp_dir);
            self.notice_l(
                "The side chat workspace could not be created.",
                "无法创建过问的工作区。",
            );
            return;
        };
        if let Some(source) = &source
            && let Err(error) = side_chat::seed_context(source, &transcript)
        {
            let _ = std::fs::remove_dir_all(&temp_dir);
            self.notice_with(
                "The side chat could not read this conversation",
                "过问无法读取此对话",
                error,
            );
            return;
        }
        let session_id = format!("side-chat-{}-{}", std::process::id(), worker_id);
        let tagged = side_chat::wrap_user_input(&typed);
        let cancel = match self.spawn_side_worker(
            &choice,
            self.current_effort(),
            cwd,
            transcript,
            session_id,
            source_journal,
            worker_id,
            tagged,
        ) {
            Ok(cancel) => cancel,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&temp_dir);
                self.notice(&error);
                return;
            }
        };
        let chat = self.side_chats.entry(key.clone()).or_insert_with(side_chat::Chat::new);
        chat.begin_turn(temp_dir);
        chat.cancel = Some(cancel);
        self.side_running.insert(key, worker_id);
        self.composer.clear();
        self.mention.clear();
        self.slash.clear();
        self.history_nav = None;
        self.focus_composer = true;
        self.persist_drafts();
        ctx.request_repaint();
    }

    fn current_side_chat(&self) -> Option<&side_chat::Chat> {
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

    fn stop_side_current(&mut self) {
        if let Some(chat) = self.current_side_chat()
            && chat.is_running()
        {
            chat.cancel();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_side_worker(
        &self,
        choice: &ModelChoice,
        effort: Option<String>,
        cwd: PathBuf,
        transcript: PathBuf,
        session_id: String,
        journal: Option<PathBuf>,
        worker_id: u64,
        text: String,
    ) -> Result<CancelToken, String> {
        let connection = self
            .connections
            .get(choice.connection_index)
            .ok_or_else(|| "The selected model is no longer available.".to_owned())?;
        let (cache_keepalive_s, cache_keepalive_max) = connection.cache_keepalive(&self.cfg);
        let engine = self
            .engine
            .clone()
            .ok_or_else(|| "PowerShell 7 or Windows PowerShell 5.1 was not found.".to_owned())?;
        let transport: Arc<dyn Transport> = Arc::new(WinHttpTransport::default());
        let mut turn = TurnConfig::base(
            transcript,
            cwd.clone(),
            session_id.clone(),
            connection.style,
            connection.base_url.clone(),
            choice.reference.model.clone(),
            transport,
        );
        turn.service_id = connection.service.id.to_owned();
        turn.first_message_context = Some(self.first_message_context(&cwd, journal.as_deref()));
        turn.context_window = choice.model.context_window;
        turn.input_type = choice.model.input_type();
        turn.api_key = connection.api_key.clone();
        turn.effort = effort;
        turn.extra_body = extra_body_for(connection);
        turn.prompt_cache_key = Some(prompt_cache_key(&session_id));
        turn.setup = connection.setup();
        turn.tools = vec![shell_tool(&cwd)];
        turn.engine = Some(engine);
        turn.retry = RetryPolicy::default();
        turn.set_network_limits(
            self.cfg.request_max_retries,
            self.cfg.stream_max_retries,
            self.cfg.stream_idle_timeout_ms,
            self.cfg.retry_budget_s,
            self.cfg.unbounded_connection_retries,
        );
        turn.cache_keepalive_s = cache_keepalive_s;
        turn.cache_keepalive_max = cache_keepalive_max;
        turn.shell_env_policy = self.cfg.shell_environment_policy.clone();

        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let event_tx = self.worker_tx.clone();
        let done_tx = self.worker_tx.clone();
        let spawn = thread::Builder::new().name("barehand-side-chat".into()).spawn(move || {
            let mut emit = |event: AgentEvent| {
                let _ = event_tx.send(WorkerMessage::SideEvent {
                    side_id: worker_id,
                    event,
                });
            };
            let outcome = run_turn(
                &turn,
                Start::NewUser {
                    text,
                    images: Vec::new(),
                },
                &worker_cancel,
                &mut emit,
            );
            let _ = done_tx.send(WorkerMessage::SideDone {
                side_id: worker_id,
                outcome,
            });
        });
        if let Err(error) = spawn {
            return Err(format!("The side chat worker could not start: {error}"));
        }
        Ok(cancel)
    }

    fn steer_message(
        &self,
        session_id: &str,
        id: u64,
        text: &str,
        attachments: &[outbox::WaitingAttachment],
    ) -> Result<SteerMessage, String> {
        let model = self.current_model();
        let supports_image = model.as_ref().is_some_and(|choice| choice.model.supports_image());
        let supports_audio = model.as_ref().is_some_and(|choice| choice.model.supports_audio());
        let (images, image_names, audio, _audio_names, image_fallback) =
            self.queued_media(session_id, attachments, supports_image, supports_audio)?;
        let mut attachments_text = queued_outgoing_text(
            &outbox::WaitingMessage {
                id,
                text: String::new(),
                mode: outbox::WaitingMode::Steer,
                attachments: attachments.to_vec(),
            },
            supports_audio,
        );
        Self::append_fallback_paths(&mut attachments_text, image_fallback);
        let mut files = Vec::new();
        for attachment in attachments {
            if let outbox::WaitingAttachment::File(file) = attachment
                && !(supports_audio
                    && matches!(&file.content, outbox::QueuedFileContent::Path(path) if attachments::is_audio_path(path)))
            {
                files.push(file.name.clone());
            }
        }
        for stored in image_names {
            if !images.iter().any(|image| image.file_name == stored) && !files.iter().any(|name| name == &stored) {
                files.push(stored);
            }
        }
        Ok(SteerMessage {
            id,
            text: text.to_owned(),
            attachments_text,
            images,
            audio,
            files,
        })
    }

    fn wait_current(
        &mut self,
        session_id: &str,
        text: &str,
        mode: outbox::WaitingMode,
        attachments: Vec<outbox::WaitingAttachment>,
    ) {
        let id = self.next_waiting_id;
        self.next_waiting_id = self.next_waiting_id.wrapping_add(1);
        if mode == outbox::WaitingMode::Steer {
            let Ok(message) = self.steer_message(session_id, id, text, &attachments) else {
                self.notice_l("The steer attachments could not be prepared.", "无法准备插话附件。");
                return;
            };
            let sent = self
                .workers
                .get(session_id)
                .is_some_and(|worker| worker.steer.send(message).is_ok());
            if !sent {
                self.notice_l(
                    "That conversation is no longer working. Send the message again.",
                    "该对话已不再运行，请重新发送消息。",
                );
                return;
            }
        }
        self.waiting
            .entry(session_id.to_owned())
            .or_default()
            .push(outbox::WaitingMessage {
                id,
                text: text.to_owned(),
                mode,
                attachments,
            });
        self.remember_sent(text);
        self.history_nav = None;
        self.composer.clear();
        self.composer_attachments.clear();
        self.mention.clear();
        self.slash.clear();
        self.focus_composer = true;
        self.nav_open = false;
        self.persist_drafts();
    }

    fn take_back_waiting(&mut self, session_id: &str, id: u64, ctx: &Context) {
        let Some(waiting) = self.waiting.get_mut(session_id) else {
            return;
        };
        let Some(index) = waiting.iter().position(|message| message.id == id) else {
            return;
        };
        let message = waiting.remove(index);
        if waiting.is_empty() {
            self.waiting.remove(session_id);
        }
        self.restore_unsent(ctx, session_id, vec![message]);
        self.focus_composer = true;
    }

    fn restore_unsent(&mut self, ctx: &Context, session_id: &str, messages: Vec<outbox::WaitingMessage>) {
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
        let images_dir = self.store.files(session_id).ok().map(|files| files.images());
        for message in messages {
            self.waiting_expanded.remove(&message.id);
            let errors = draft.append_waiting(ctx, message, images_dir.as_deref(), &mut self.next_attachment_id);
            for error in errors {
                self.notice_with("The queued image could not be restored", "无法恢复排队中的图片", error);
            }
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
    fn append_draft(&mut self, other: Self) {
        if !other.text.is_empty() {
            if !self.text.is_empty() && !self.text.ends_with('\n') {
                self.text.push('\n');
            }
            self.text.push_str(&other.text);
        }
        self.attachments.extend(other.attachments);
    }

    fn append_waiting(
        &mut self,
        ctx: &Context,
        message: outbox::WaitingMessage,
        images_dir: Option<&Path>,
        next_id: &mut u64,
    ) -> Vec<String> {
        if !message.text.is_empty() {
            if !self.text.is_empty() && !self.text.ends_with('\n') {
                self.text.push('\n');
            }
            self.text.push_str(&message.text);
        }
        let mut errors = Vec::new();
        for attachment in message.attachments {
            match attachment {
                outbox::WaitingAttachment::File(file) => {
                    let content = match &file.content {
                        outbox::QueuedFileContent::Text(text) => attachments::PendingFileContent::Text(text.clone()),
                        outbox::QueuedFileContent::Path(path) => attachments::PendingFileContent::Path(path.clone()),
                    };
                    let attachment_id = *next_id;
                    *next_id = next_id.wrapping_add(1);
                    self.attachments.push(attachments::PendingAttachment {
                        id: attachment_id,
                        kind: attachments::PendingKind::File(attachments::PendingFile {
                            name: file.name.clone(),
                            size: file.size,
                            content,
                        }),
                    });
                }
                outbox::WaitingAttachment::Image { name, stored } => {
                    let Some(images_dir) = images_dir else {
                        errors.push(name);
                        continue;
                    };
                    match returned_image(ctx, *next_id, images_dir, name, stored) {
                        Ok(attachment) => {
                            *next_id = next_id.wrapping_add(1);
                            self.attachments.push(attachment);
                        }
                        Err(error) => {
                            errors.push(error);
                        }
                    }
                }
            }
        }
        errors
    }
}

impl App {
    fn send_waiting_now(&mut self, session_id: &str, id: u64, ctx: &Context) {
        let Some(waiting) = self.waiting.get(session_id) else {
            return;
        };
        let Some(index) = waiting.iter().position(|message| message.id == id) else {
            return;
        };
        let message = &waiting[index];
        if message.mode != outbox::WaitingMode::Queue {
            return;
        }
        let steer = match self.steer_message(session_id, message.id, &message.text, &message.attachments) {
            Ok(steer) => steer,
            Err(error) => {
                self.notice(&error);
                return;
            }
        };
        let sent = self
            .workers
            .get(session_id)
            .is_some_and(|worker| worker.steer.send(steer).is_ok());
        if !sent {
            self.notice_l(
                "That conversation is no longer working. The message is still queued.",
                "该对话已不再运行，消息仍在队列中。",
            );
            return;
        }
        if let Some(waiting) = self.waiting.get_mut(session_id) {
            waiting[index].mode = outbox::WaitingMode::Steer;
        }
        ctx.request_repaint();
    }

    fn stop_current(&mut self) {
        if let Some(id) = self.view_session.as_deref()
            && let Some(worker) = self.workers.get(id)
        {
            worker.cancel.cancel();
        }
    }

    fn finish_turn(&mut self, ctx: &Context, session_id: String, outcome: TurnOutcome) {
        let detail = match outcome.status {
            TurnStatus::Replied => "Finished since you looked",
            TurnStatus::Interrupted => "Stopped",
            TurnStatus::ContextFull => "Ran out of context",
            TurnStatus::Refused => "Refused",
            TurnStatus::Error => "Failed",
        };
        self.activity_details.insert(session_id.clone(), detail.to_owned());
        let current = self.view_session.as_deref() == Some(session_id.as_str());
        let away = !self.focused;
        let title = self
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| session.title.clone())
            .unwrap_or_else(|| "a conversation".to_owned());
        if current {
            self.mention.invalidate_files();
            self.workbench.refresh_files();
            self.workbench.refresh_changes();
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

        if let Some(input) = self.workers.remove(&session_id).and_then(|handle| handle.unconfirmed) {
            // Local preflight failed before the user message entered either history. Recover
            // the actual composer contents (including unexpanded slash commands and media).
            match input {
                Submitted::Draft(mut original) => {
                    if current {
                        original.append_draft(ComposerDraft {
                            text: std::mem::take(&mut self.composer),
                            attachments: std::mem::take(&mut self.composer_attachments),
                        });
                        self.composer = original.text;
                        self.composer_attachments = original.attachments;
                        self.history
                            .optimistic
                            .retain(|item| !matches!(item, ConvItem::User { .. }));
                        let items = Arc::make_mut(&mut self.view_items);
                        items.truncate(self.history.rows);
                        items.extend_from_slice(&self.history.optimistic);
                        self.bump_view_items_revision();
                    } else {
                        if let Some(later) = self.drafts.remove(&session_id) {
                            original.append_draft(later);
                        }
                        self.drafts.insert(session_id.clone(), original);
                    }
                    self.persist_drafts();
                }
                Submitted::Queued(message) => self.waiting.entry(session_id.clone()).or_default().insert(0, message),
            }
            self.notice_with(
                "Message not sent; restored to drafts",
                "消息未发送，已放回草稿",
                &outcome.summary,
            );
        }
        self.live.remove(&session_id);
        if matches!(
            outcome.status,
            TurnStatus::Error | TurnStatus::ContextFull | TurnStatus::Refused
        ) {
            self.failed_sessions.insert(session_id.clone());
            // UserSteer acknowledgements are delivered before Done on the same
            // FIFO. Only unconsumed messages remain; never auto-send on failure.
            if let Some(messages) = self.waiting.remove(&session_id) {
                self.restore_unsent(ctx, &session_id, messages);
            }
        } else {
            self.failed_sessions.remove(&session_id);
        }

        if let Some(mut meta) = self.sessions.iter().find(|session| session.id == session_id).cloned() {
            meta.updated = now_unix();
            if let Err(error) = self.store.save_meta(&meta) {
                self.notice_with("The conversation could not be saved", "无法保存对话", error);
            } else {
                self.index_session(meta);
            }
        }
        if current {
            let fresh_items = self.conversation_items(&session_id);
            self.replace_view_items(fresh_items);
            if let Some(text) = final_text
                && final_reply_after_last_user(&self.view_items, text).is_none()
                && self.pending_final.is_none()
            {
                let before = persisted_final_replies(&self.view_items, self.history.rows, text);
                self.append_view_item(ConvItem::Assistant {
                    text: text.to_owned(),
                    ts: now_unix(),
                    final_reply: true,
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
                self.timeline_jump = None;
                self.conversation_scroll_override = None;
            }
            self.finish_anchor = finish_anchor;
        }
        if outcome.status == TurnStatus::Replied {
            self.maybe_request_title(&session_id);
        }
        // A queued follow-up is not a finished conversation: keep the busy indicator and wait
        // for the last turn in the chain before drawing attention to it.
        if !self.start_next_waiting(ctx, &session_id) {
            // A preflight failure (missing connection, unreadable attachment,
            // worker startup) leaves the entire batch unsent too.
            if let Some(messages) = self.waiting.remove(&session_id) {
                self.restore_unsent(ctx, &session_id, messages);
            }
            if !(self.focused && current) {
                self.unread.insert(session_id.clone());
                self.persist_unread();
                if self.cfg.notifications.sound {
                    barehand_platform::system::notice_sound();
                }
                if self.cfg.notifications.toast {
                    self.notify_open(turn_done_text(&title, &outcome), 5.0, Some("check"), &session_id);
                }
            }
            if away && self.cfg.notifications.taskbar_flash {
                self.request_attention = true;
            }
        }
    }

    /// Name a new conversation once after its first successful reply. Manual renames and
    /// branched copies are never overwritten.
    fn maybe_request_title(&mut self, session_id: &str) {
        if !self.cfg.auto_titles || self.title_attempted.contains(session_id) {
            return;
        }
        let Some(meta) = self.sessions.iter().find(|session| session.id == session_id).cloned() else {
            return;
        };
        if !meta.title_auto {
            return;
        }
        let Some(target) = auto_title_target(&self.connections, &self.cfg) else {
            return;
        };
        let Some(connection) = self.connections.get(target.connection_index) else {
            return;
        };
        let mut request = auxiliary_request(connection, &target.model, target.effort.as_deref(), Vec::new());
        let history_paths = self.paths.clone();
        self.title_attempted.insert(session_id.to_owned());
        let thread_session = session_id.to_owned();
        let expected_title = meta.title;
        let tx = self.worker_tx.clone();
        let _ = thread::Builder::new().name("barehand-title".into()).spawn(move || {
            let store = SessionStore::new(history_paths);
            let items = conversation::load_items(&store, &thread_session);
            let Some((asked, said)) = titles::first_exchange(&items) else {
                return;
            };
            request.items = vec![
                transcript::system_message(titles::PROMPT),
                transcript::user_message(&titles::request_text(&asked, &said), &[]),
            ];
            let cancel = CancelToken::with_timeout(Duration::from_secs(15));
            let mut sink = IgnoreStreamText;
            let Ok(completion) = complete(&WinHttpTransport::default(), &request, &cancel, &mut sink) else {
                return;
            };
            if completion.finish != FinishReason::Stop || !completion.tool_calls.is_empty() {
                return;
            }
            let title = titles::clean(&completion.text);
            if title.is_empty() {
                return;
            }
            let _ = tx.send(WorkerMessage::TitleDone {
                session_id: thread_session,
                expected_title,
                title,
            });
        });
    }

    /// Apply a generated title only if the conversation still carries its derived, unnamed title.
    fn apply_auto_title(&mut self, session_id: &str, expected_title: &str, title: String) {
        if !self.cfg.auto_titles {
            return;
        }
        let Some(mut meta) = self.sessions.iter().find(|session| session.id == session_id).cloned() else {
            return;
        };
        if !titles::apply(&mut meta, expected_title, &title) {
            return;
        }
        if self.store.save_meta(&meta).is_ok() {
            self.index_session(meta);
        }
    }

    /// Return every queued message of `session_id` to the composer, unsent.
    fn abandon_waiting(&mut self, ctx: &Context, session_id: &str) {
        if let Some(messages) = self.waiting.remove(session_id) {
            self.restore_unsent(ctx, session_id, messages);
        }
    }

    /// Turn a queued message into the next turn. Steering that was never injected becomes a
    /// queued follow-up here, so a message typed near the end of a turn is not lost.
    ///
    /// The target model, connection and effort are resolved and validated before the message is
    /// taken from the queue. A switch that cannot be applied returns the queued messages to the
    /// composer unsent instead of sending them to the previous connection.
    fn start_next_waiting(&mut self, ctx: &Context, session_id: &str) -> bool {
        let Some(waiting) = self.waiting.get_mut(session_id) else {
            return false;
        };
        for message in waiting.iter_mut() {
            if message.mode == outbox::WaitingMode::Steer {
                message.mode = outbox::WaitingMode::Queue;
            }
        }
        if waiting.is_empty() {
            self.waiting.remove(session_id);
            return false;
        }
        let Some(meta) = self.sessions.iter().find(|session| session.id == session_id).cloned() else {
            self.abandon_waiting(ctx, session_id);
            self.notice_l(
                "The queued message belongs to a conversation that is no longer available.",
                "排队消息所属的对话已不存在。",
            );
            return false;
        };
        let prepared = match prepare_next_waiting(meta, &self.connections, &self.cfg, self.engine.is_some()) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.abandon_waiting(ctx, session_id);
                self.notice_with(
                    "The queued message was not sent; it is back in the composer",
                    "排队消息未发送，已放回输入框",
                    error,
                );
                return false;
            }
        };
        let PreparedNextTurn { meta, choice, effort } = prepared;
        let Some(waiting) = self.waiting.get_mut(session_id) else {
            return false;
        };
        let next = waiting.remove(0);
        if waiting.is_empty() {
            self.waiting.remove(session_id);
        }
        self.waiting_expanded.remove(&next.id);

        if let Err(error) = self.store.save_meta(&meta) {
            self.waiting.entry(session_id.to_owned()).or_default().insert(0, next);
            self.notice_with("The queued message could not be prepared", "无法准备排队消息", error);
            return false;
        }
        let supports_image = choice.model.supports_image();
        let supports_audio = choice.model.supports_audio();
        let mut outgoing = queued_outgoing_text(&next, supports_audio);
        let (user_images, _image_names, user_audio, _audio_names, image_fallback) =
            match self.queued_media(session_id, &next.attachments, supports_image, supports_audio) {
                Ok(media) => media,
                Err(error) => {
                    self.waiting.entry(session_id.to_owned()).or_default().insert(0, next);
                    self.notice_with(
                        "The queued attachments could not be prepared",
                        "无法准备排队附件",
                        error,
                    );
                    return false;
                }
            };
        Self::append_fallback_paths(&mut outgoing, image_fallback);
        if let Err(error) = self.spawn_session_turn(&meta, &choice, effort, outgoing, user_images, user_audio) {
            self.waiting.entry(session_id.to_owned()).or_default().insert(0, next);
            self.notice(&error);
            return false;
        }
        if let Some(worker) = self.workers.get_mut(session_id) {
            worker.unconfirmed = Some(Submitted::Queued(next));
        }
        self.index_session(meta);
        true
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
        let dock = self.toast_dock_rect;
        let clear_above = self.toast_clear_above;
        let mut bottom = if !self.any_modal() && self.splash.is_none() && self.view_session.is_some() {
            if let Some(top) = clear_above {
                (top - 12.0).max(rect.top() + 80.0)
            } else if let Some(dock) = dock {
                (dock.top() - 12.0).max(rect.top() + 80.0)
            } else {
                rect.bottom() - 24.0
            }
        } else {
            rect.bottom() - 24.0
        };
        let center_x = if !self.any_modal() && self.splash.is_none() && self.view_session.is_some() {
            dock.map_or(rect.center().x, |dock| dock.center().x)
        } else {
            rect.center().x
        };
        let mut clicked_session = None;
        for toast in self.toasts.iter().rev() {
            let line_height = 13.0 * 1.45;
            let room = bottom - rect.top() - 16.0;
            if room < line_height + 18.0 {
                break;
            }
            let (opacity, next) = toast_frame(toast, now, barehand_ui::motion::enabled(ctx));
            ctx.request_repaint_after(next);
            let layer = egui::LayerId::new(egui::Order::Foreground, Id::unique("toast-layer"));
            let mark = barehand_ui::motion::mark(ctx, layer);
            let mut painter = ctx.layer_painter(layer);
            painter.set_opacity(opacity);
            let gutter = if toast.mark.is_some() { 37.0 } else { 15.0 };
            let mut job = egui::text::LayoutJob::default();
            job.wrap.max_width = (max_width - gutter - 15.0).max(1.0);
            job.wrap.max_rows = (((room - 18.0) / line_height).floor() as usize).clamp(1, 8);
            job.wrap.overflow_character = Some('…');
            job.append(
                &toast.text,
                0.0,
                egui::TextFormat {
                    font_id: font.clone(),
                    color: text_color,
                    line_height: Some(line_height),
                    ..Default::default()
                },
            );
            let galley = ctx.fonts_mut(|fonts| fonts.layout_job(job));
            let height = galley.size().y + 18.0;
            let width = (gutter + galley.size().x + 15.0).min(max_width);
            let inset = (16.0 + width * 0.5).min(rect.width() * 0.5);
            let center = center_x.clamp(rect.left() + inset, rect.right() - inset);
            let toast_rect = Rect::from_center_size(Pos2::new(center, bottom - height * 0.5), Vec2::new(width, height));
            let background = if self.dark {
                Color32::from_rgba_unmultiplied(46, 46, 52, 235)
            } else {
                Color32::from_rgba_unmultiplied(24, 24, 27, 235)
            };
            painter.add(barehand_ui::theme::popup_shadow(self.dark).as_shape(toast_rect, 12.0));
            painter.rect_filled(toast_rect, 12.0, background);
            painter.rect_stroke(
                toast_rect,
                12.0,
                Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(255, 255, 255, if self.dark { 23 } else { 16 }),
                ),
                StrokeKind::Inside,
            );
            if let Some(mark) = toast.mark {
                let center = Pos2::new(toast_rect.left() + 20.0, toast_rect.center().y);
                painter.circle_filled(center, 9.0, Color32::from_rgb(0x30, 0xa4, 0x6c));
                self.icons.paint(
                    ctx,
                    &painter,
                    mark,
                    Rect::from_center_size(center, Vec2::splat(11.0)),
                    Color32::WHITE,
                );
            }
            barehand_ui::widgets::paint_galley_text_band_centered(
                &painter,
                toast_rect.left() + gutter,
                toast_rect.center().y,
                galley,
            );
            barehand_ui::motion::transform_since(
                ctx,
                layer,
                mark,
                toast_arrival(toast, now, barehand_ui::motion::enabled(ctx)),
            );
            if let Some(session) = &toast.session
                && !self.any_modal()
            {
                let clicked = egui::Area::new(Id::unique(("toast-open", toast.started)))
                    .order(egui::Order::Foreground)
                    .fixed_pos(toast_rect.min)
                    .interactable(true)
                    .show(ctx, |ui| {
                        let (_, response) = ui.allocate_exact_size(toast_rect.size(), Sense::click());
                        response.on_hover_cursor(CursorIcon::PointingHand).clicked()
                    })
                    .inner;
                if clicked {
                    clicked_session = Some(session.clone());
                }
            }
            bottom = toast_rect.top() - 8.0;
        }
        if let Some(session) = clicked_session {
            self.toasts
                .retain(|toast| toast.session.as_deref() != Some(session.as_str()));
            self.open_session(&session);
            ctx.request_repaint();
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Sidebar

    fn project_available(&self, path: &str) -> bool {
        self.project_availability
            .value
            .as_deref()
            .is_none_or(|missing| !missing.contains(path))
    }

    fn refresh_project_availability(&mut self, ctx: &Context) {
        if self.project_availability_key != self.cfg.projects {
            self.project_availability.invalidate();
            self.project_availability_key.clone_from(&self.cfg.projects);
        }
        if self.cfg.projects.is_empty() || !self.project_availability.needs_load() {
            return;
        }
        let paths: Vec<_> = self.cfg.projects.iter().map(|project| project.path.clone()).collect();
        self.project_availability.update(ctx, move |_, cancel| {
            Ok(paths
                .into_iter()
                .take_while(|_| !cancel.is_cancelled())
                .filter(|path| !Path::new(path).is_dir())
                .collect())
        });
    }

    fn draw_sidebar(&mut self, ui: &mut Ui, rect: Rect, sidebar_width: f32) {
        self.refresh_project_availability(ui.ctx());
        let bindings = shortcuts::KeyBindings::from_config(&self.cfg.shortcuts);
        let new_shortcut = bindings.chord(shortcuts::ShortcutAction::New).label();
        let search_shortcut = bindings.chord(shortcuts::ShortcutAction::Switcher).label();
        let palette = self.palette;
        let language = self.cfg.language;
        let ctx = ui.ctx().clone();
        let applied = self.sidebar_history.apply_pending().is_some();
        let pruned = self
            .sidebar_history
            .retain_projects(|path| self.cfg.projects.iter().any(|project| project.path == path));
        if applied || pruned {
            ctx.request_repaint();
        }
        if let Some(scroll) = self.sidebar_history.take_compact_scroll_restore() {
            self.sidebar_scroll = scroll;
        }
        let painter = ui.painter().clone();
        let height = rect.height();
        painter.rect_filled(
            Rect::from_min_size(rect.min, Vec2::new(sidebar_width, height)),
            0.0,
            palette.side,
        );
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(sidebar_width - 1.0, 0.0), Pos2::new(sidebar_width, height)),
            0.0,
            palette.hair,
        );

        // Brand: the lockup at 27 px, plus the sidebar-toggle button.
        let brand_x = SIDEBAR_PAD + 8.0;
        // Keep the lockup's top-left anchored where the 24 px card placed it; the larger lockup
        // grows to the right and down until its lowercase top meets the toggle's centre axis.
        let logo_height = 27.0;
        let brand_y = HEADER_HEIGHT * 0.5 - 12.0;
        let logo_width = logo_height * LOCKUP_ASPECT;
        let logo_rect = Rect::from_min_size(Pos2::new(brand_x, brand_y), Vec2::new(logo_width, logo_height));
        self.sidebar_brand_rect = Some(logo_rect);
        if self.splash.is_none()
            && let Some(texture) = self.brand.lockup(&ctx, self.dark, logo_width)
        {
            painter.add(egui::Shape::image(
                texture.id(),
                logo_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            ));
        }
        let hide_rect = Rect::from_min_size(
            Pos2::new(sidebar_width - SIDEBAR_PAD - 30.0, (HEADER_HEIGHT - 30.0) * 0.5),
            Vec2::new(30.0, 30.0),
        );
        let hide = ui.interact(hide_rect, Id::unique("sidebar-hide"), Sense::click());
        let toggle_color = widgets::paint_button(ui, hide_rect, &hide, widgets::ButtonKind::Quiet, palette);
        let clicked = hide.clicked();
        hide.on_hover_cursor(CursorIcon::PointingHand);
        self.icons
            .paint(&ctx, &painter, "side", centered_square(hide_rect, 20.0), toggle_color);
        if clicked {
            if !self.nav_open {
                self.cfg.window.sidebar_visible = false;
                self.save_config();
            }
            self.nav_open = false;
        }

        // Main navigation.
        let nav_x = SIDEBAR_PAD;
        let nav_width = sidebar_width - SIDEBAR_PAD * 2.0;
        let row_height = 13.0 * BODY_LINE + 18.0;
        let gap = 3.0;
        // #side's 8px flex gap between the brand row and the primary navigation.
        let mut top = HEADER_HEIGHT + 8.0;
        let new_active = self.view_new;
        if self.nav_row(
            ui,
            Rect::from_min_size(Pos2::new(nav_x, top), Vec2::new(nav_width, row_height)),
            "sidebar-new",
            Some("plus"),
            t(language, "New Conversation", "新对话"),
            Some(new_shortcut.as_str()),
            true,
            new_active,
        ) {
            self.new_conversation();
        }
        top += row_height + gap;
        if self.nav_row(
            ui,
            Rect::from_min_size(Pos2::new(nav_x, top), Vec2::new(nav_width, row_height)),
            "sidebar-search",
            Some("search"),
            t(language, "Search", "搜索"),
            Some(search_shortcut.as_str()),
            false,
            false,
        ) {
            self.open_command_palette();
        }
        top += row_height + gap;
        let activity_rect = Rect::from_min_size(Pos2::new(nav_x, top), Vec2::new(nav_width, row_height));
        if self.nav_row(
            ui,
            activity_rect,
            "sidebar-activity",
            Some("activity"),
            t(language, "Activity", "活动"),
            None,
            false,
            self.activity_open,
        ) {
            self.open_activity();
        }
        let (running, review) = overlays::activity_counts(self);
        let mut right = activity_rect.right() - 14.0;
        for (count, color) in [(review, palette.ok), (running, palette.violet)] {
            if count == 0 {
                continue;
            }
            let count_text = if count > 99 {
                "99+".to_owned()
            } else {
                count.to_string()
            };
            let galley = line(&ctx, &count_text, FontId::new(11.0, fonts::regular()), palette.muted);
            let text_left = right - galley.size().x;
            let dot_x = text_left - 10.0;
            painter.circle_filled(Pos2::new(dot_x, activity_rect.center().y), 3.0, color);
            paint_galley(
                &painter,
                barehand_ui::widgets::text_band_centered_top(&galley, text_left, activity_rect.center().y),
                galley,
            );
            right = dot_x - 14.0;
        }
        let nav_bottom = top + row_height;
        let mut filter_visible = self.sidebar_filter_open && !self.any_modal();
        let filter_id = Id::unique("sidebar-session-filter");
        if filter_visible
            && ctx.memory(|memory| memory.has_focus(filter_id))
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.close_sidebar_filter();
            self.focus_composer = true;
            filter_visible = false;
        }
        let history_visible = self.sidebar_history.is_open() && !filter_visible;
        if !filter_visible && !self.any_modal() {
            let focus = self.sidebar_history.take_focus();
            self.request_sidebar_focus(&ctx, focus);
        }
        let sessions_top = if filter_visible {
            nav_bottom + 6.0 + 30.0 + 10.0
        } else {
            nav_bottom + SIDEBAR_NAV_GAP
        };

        // The sessions list.
        let footer_height = 12.0 + 13.0 * BODY_LINE + 14.0;
        let footer_top = height - SIDEBAR_PAD - footer_height;
        let sessions_bottom = footer_top - 8.0 - 12.0;
        // The session/project list sits four points wider on each side than the navigation,
        // as FreeHand's #sessions negative margin does.
        let content_x = SIDEBAR_PAD - 4.0;
        let content_w = sidebar_width - 2.0 * (SIDEBAR_PAD - 4.0);
        let list_rect = Rect::from_min_max(Pos2::new(0.0, sessions_top), Pos2::new(sidebar_width, sessions_bottom));
        let wheel = if ui.rect_contains_pointer(list_rect) {
            ctx.input(|input| input.smooth_scroll_delta.y)
        } else {
            0.0
        };
        if wheel.abs() > 0.0 {
            if history_visible {
                if let Some(page) = self.sidebar_history.current_mut() {
                    page.scroll = (page.scroll - wheel).clamp(0.0, page.scroll_max);
                }
            } else {
                self.sidebar_scroll = (self.sidebar_scroll - wheel).clamp(0.0, self.sidebar_scroll_max);
            }
            ctx.request_repaint();
        }
        let scroll = self.sidebar_scroll.min(self.sidebar_scroll_max);
        let mut y = if filter_visible {
            sessions_top
        } else {
            sessions_top - scroll
        };
        let mut filter_submit = false;
        if filter_visible {
            self.draw_sidebar_filter(ui, &ctx, &painter, content_x, nav_bottom + 6.0, content_w);
            filter_visible = self.sidebar_filter_open && !self.any_modal();
            if filter_visible {
                self.refresh_sidebar_filter(&ctx);
                filter_submit = !self.sidebar_filter.trim().is_empty()
                    && ctx.memory(|memory| memory.has_focus(filter_id))
                    && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            }
        }
        if filter_visible && !self.sidebar_filter.trim().is_empty() {
            let old_clip = ui.clip_rect();
            ui.set_clip_rect(list_rect);
            self.draw_sidebar_filter_results(
                &mut SidebarCanvas {
                    ui: &mut *ui,
                    ctx: &ctx,
                    painter: &painter,
                    x: content_x,
                    width: content_w,
                    now: now_unix(),
                },
                &mut y,
                sessions_bottom,
                filter_submit,
            );
            ui.set_clip_rect(old_clip);
        } else if history_visible {
            self.draw_sidebar_history(
                ui,
                &ctx,
                sidebar_width,
                content_x,
                content_w,
                sessions_top,
                sessions_bottom,
            );
        } else {
            // The compact content is the surface that leaves when a View-all page arrives and
            // returns from the top when the stack empties. Remember it before applying the
            // incoming entrance transform so the exit ghost carries the untransformed shapes.
            let compact_layer = ui.layer_id();
            let compact_start = motion::mark(&ctx, compact_layer);
            let compact_entrance = motion::Entrance::swift(Id::unique("sidebar-compact-enter"));
            let compact_opacity = compact_entrance.opacity(&ctx);
            let compact_sign = self.sidebar_history.compact_enter_sign().unwrap_or(0.0);
            let list_clip = list_rect.intersect(ui.clip_rect());
            ui.scope_builder(UiBuilder::new().max_rect(list_clip), |ui| {
                ui.multiply_opacity(compact_opacity);
                let old_clip = ui.clip_rect();
                ui.set_clip_rect(list_clip.intersect(old_clip));
                let list_painter = ui.painter().clone();
                self.draw_sidebar_sections(
                    &mut SidebarCanvas {
                        ui: &mut *ui,
                        ctx: &ctx,
                        painter: &list_painter,
                        x: content_x,
                        width: content_w,
                        now: now_unix(),
                    },
                    &mut y,
                );
                ui.set_clip_rect(old_clip);
            });
            let compact_end = motion::mark(&ctx, compact_layer);
            let content_bottom = y + scroll;
            self.sidebar_scroll_max = (content_bottom - sessions_top - (sessions_bottom - sessions_top)).max(0.0);
            if self.sidebar_scroll_max <= 0.0 {
                self.sidebar_scroll = 0.0;
            } else {
                self.sidebar_scroll = self.sidebar_scroll.min(self.sidebar_scroll_max);
            }
            let exit_offset = self.sidebar_history.exit_offset();
            // Overwrite any snapshot from before a history page. Skipping this on the entrance
            // frame would let the old compact snapshot start an exit ghost over the returning list.
            motion::remember_slide_in(
                &ctx,
                sidebar_slide_group(),
                Id::unique("sidebar-compact-slide"),
                compact_layer,
                compact_start..compact_end,
                exit_offset,
                motion::SLIDE_SECONDS,
            );
            compact_entrance.settle(
                &ctx,
                compact_layer,
                compact_start,
                Vec2::new(0.0, compact_sign * motion::RISE_FROM),
            );
        }
        if filter_visible {
            self.sidebar_scroll = 0.0;
            self.sidebar_scroll_max = 0.0;
        }
        let (active_scroll, active_scroll_max, scrollbar_top) = if history_visible {
            self.sidebar_history
                .current()
                .map(|page| {
                    (
                        page.scroll,
                        page.scroll_max,
                        sessions_top + SIDEBAR_HISTORY_HEADER_HEIGHT,
                    )
                })
                .unwrap_or((0.0, 0.0, sessions_top))
        } else {
            (self.sidebar_scroll, self.sidebar_scroll_max, sessions_top)
        };
        let sidebar_scrollbar = if barehand_ui::widgets::scrollbars_always_visible(&ctx) {
            1.0
        } else {
            motion::toggle(&ctx, Id::unique("sidebar-scrollbar-visible"), wheel.abs() > 0.0)
        };
        if active_scroll_max > 0.0 && sidebar_scrollbar > 0.01 {
            let track = Rect::from_min_max(
                Pos2::new(sidebar_width - 6.0, scrollbar_top + 4.0),
                Pos2::new(sidebar_width - 4.0, sessions_bottom - 4.0),
            );
            let view = (sessions_bottom - scrollbar_top - 8.0).max(1.0);
            let total = view + active_scroll_max;
            let thumb = (view / total).clamp(0.08, 1.0);
            let thumb_h = track.height() * thumb;
            let travel = track.height() - thumb_h;
            let progress = if active_scroll_max > 0.0 {
                active_scroll / active_scroll_max
            } else {
                0.0
            };
            painter.rect_filled(
                Rect::from_min_size(
                    Pos2::new(track.left(), track.top() + travel * progress),
                    Vec2::new(2.0, thumb_h),
                ),
                1.0,
                with_alpha(palette.faint, sidebar_scrollbar),
            );
        }

        // Footer.
        let settings_rect = Rect::from_min_size(
            Pos2::new(SIDEBAR_PAD, height - SIDEBAR_PAD - (13.0 * BODY_LINE + 14.0)),
            Vec2::new(96.0, 13.0 * BODY_LINE + 14.0),
        );
        let settings = ui.interact(settings_rect, Id::unique("sidebar-settings"), Sense::click());
        let settings_color = widgets::paint_button(ui, settings_rect, &settings, widgets::ButtonKind::Quiet, palette);
        self.icons.paint(
            &ctx,
            &painter,
            "gear",
            Rect::from_min_size(
                Pos2::new(settings_rect.left() + 10.0, settings_rect.center().y - 8.0),
                Vec2::new(16.0, 16.0),
            ),
            palette.muted,
        );
        widgets::paint_galley_midline_centered(
            &painter,
            settings_rect.left() + 36.0,
            settings_rect.center().y,
            line(
                &ctx,
                t(language, "Settings", "设置"),
                FontId::new(13.0, fonts::regular()),
                settings_color,
            ),
        );
        let settings_clicked = settings.clicked();
        settings.on_hover_cursor(CursorIcon::PointingHand);
        if settings_clicked {
            self.pending_service = Some("settings");
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn nav_row(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        id: &'static str,
        icon: Option<&'static str>,
        label: &'static str,
        shortcut: Option<&str>,
        emphasised: bool,
        active: bool,
    ) -> bool {
        let palette = self.palette;
        let ctx = ui.ctx().clone();
        let painter = ui.painter().clone();
        let response = ui.interact(rect, Id::unique(id), Sense::click());
        let color = widgets::paint_row(ui, rect, &response, active || emphasised, palette);
        let center_y = rect.center().y;
        if let Some(icon) = icon {
            self.icons.paint_optical(
                &ctx,
                &painter,
                icon,
                Rect::from_min_size(Pos2::new(rect.left() + 10.0, center_y - 8.0), Vec2::new(16.0, 16.0)),
                palette.muted,
            );
        }
        let family = if emphasised {
            fonts::named(fonts::SEMIBOLD)
        } else {
            fonts::regular()
        };
        let label_galley = line(&ctx, label, FontId::new(13.0, family), Color32::WHITE);
        painter.galley_with_override_text_color(
            widgets::midline_centered_top(&label_galley, rect.left() + 36.0, center_y),
            label_galley,
            color,
        );
        if let Some(shortcut) = shortcut {
            let shortcut_galley = line(
                &ctx,
                shortcut,
                FontId::new(11.0, fonts::named(fonts::MONO)),
                palette.faint,
            );
            let x = rect.right() - 10.0 - shortcut_galley.size().x;
            let y = barehand_ui::widgets::midline_centered_top(&shortcut_galley, x, center_y);
            paint_galley(&painter, y, shortcut_galley);
        }
        let clicked = response.clicked();
        response.on_hover_cursor(CursorIcon::PointingHand);
        clicked
    }

    fn sidebar_active_status(&self) -> HashMap<&str, RowStatus> {
        let mut active: HashMap<&str, RowStatus> = HashMap::new();
        for id in self.workers.keys() {
            active.entry(id.as_str()).or_default().busy = true;
        }
        for id in &self.unread {
            active.entry(id.as_str()).or_default().unread = true;
        }
        for id in &self.failed_sessions {
            active.entry(id.as_str()).or_default().failed = true;
        }
        for (id, draft) in &self.drafts {
            if !draft.text.trim().is_empty() || !draft.attachments.is_empty() {
                active.entry(id.as_str()).or_default().draft = true;
            }
        }
        if let Some(id) = self.view_session.as_deref()
            && (!self.composer.trim().is_empty() || !self.composer_attachments.is_empty())
        {
            active.entry(id).or_default().draft = true;
        }
        active
    }

    fn sidebar_rows_snapshot(&mut self) -> SidebarRows {
        let mut rows = std::mem::take(&mut self.sidebar_rows);
        let projects = self.cfg.projects.clone();
        let active = self.sidebar_active_status();
        rows.prepare(&self.sessions, &projects, &active);
        rows
    }

    /// Keep a history page current without resetting it. A settled query replaces only its list
    /// (and only when the result set changed); live session metadata refreshes rows in place.
    fn refresh_sidebar_history(&mut self, rows: &SidebarRows, ctx: &Context) {
        let Some(current) = self.sidebar_history.current() else {
            return;
        };
        let kind = current.kind;
        let project = current.project.clone();
        let now = ctx.input(|input| input.time);
        self.sidebar_history.apply_due_search(now, |query| {
            sidebar_history_matches(rows, kind, project.as_deref(), query)
                .map(|(matches, _)| matches)
                .unwrap_or_default()
        });
        let Some(current) = self.sidebar_history.current() else {
            return;
        };
        let query = current.applied_query.clone();
        if let Some((matches, total)) = sidebar_history_matches(rows, kind, project.as_deref(), &query) {
            let generation = rows.generation;
            if let Some(page) = self.sidebar_history.current_mut() {
                page.refresh_matches(generation, matches, total);
            }
        }
        if let Some(wait) = self.sidebar_history.current().and_then(|page| page.search_wait(now)) {
            ctx.request_repaint_after(wait);
        }
    }

    /// Paint one in-sidebar history page: a fixed header (back row and search) over a clipped,
    /// independently scrolling list. The two paint surfaces and the appended load-more batch get
    /// their own entrances so typing never restarts the header and an append never redraws the
    /// rows above it.
    #[allow(clippy::too_many_arguments)]
    fn draw_sidebar_history(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        sidebar_width: f32,
        content_x: f32,
        content_w: f32,
        sessions_top: f32,
        sessions_bottom: f32,
    ) {
        let palette = self.palette;
        let language = self.cfg.language;
        let layer = ui.layer_id();
        let now = ctx.input(|input| input.time);
        let list_top = sessions_top + SIDEBAR_HISTORY_HEADER_HEIGHT;
        let list_rect = Rect::from_min_max(Pos2::new(0.0, list_top), Pos2::new(sidebar_width, sessions_bottom));

        let current = self.view_session.clone();
        let current_project_path = self.current_meta().and_then(|meta| {
            self.cfg
                .projects
                .iter()
                .find(|project| Some(project.name.as_str()) == meta.project.as_deref() || project.path == meta.cwd)
                .map(|project| project.path.clone())
        });
        let rows = self.sidebar_rows_snapshot();
        self.refresh_sidebar_history(&rows, ctx);
        let Some(page) = self.sidebar_history.current() else {
            self.sidebar_rows = rows;
            return;
        };
        let serial = page.serial;
        let kind = page.kind;
        let project = page.project.clone();
        let query = page.query.clone();
        let applied_query = page.applied_query.clone();
        let total = page.total;
        let revision = page.list_revision;
        let header_sign = page.header_sign;
        let list_sign = page.list_sign;
        let more_previous = page.more_previous;
        let scroll = page.scroll;
        let visible_count = page.visible_rows();
        let visible_ids: Vec<String> = page.matches.iter().take(visible_count).cloned().collect();

        let title = match kind {
            PageKind::Conversations => t(language, "Conversations", "对话").to_owned(),
            PageKind::Projects => t(language, "All projects", "全部项目").to_owned(),
            PageKind::Sessions => project
                .as_deref()
                .and_then(|path| rows.projects.iter().find(|project| project.path == path))
                .map(|project| project.name.clone())
                .or_else(|| project.clone())
                .unwrap_or_default(),
        };
        let count_text = match kind {
            PageKind::Sessions => match language {
                Language::English => format!("{total} {}", if total == 1 { "session" } else { "sessions" }),
                Language::Chinese => format!("{total} 个对话"),
            },
            PageKind::Conversations | PageKind::Projects => total.to_string(),
        };
        let placeholder = match kind {
            PageKind::Conversations => t(language, "Search conversations", "搜索对话"),
            PageKind::Sessions => t(language, "Search sessions", "搜索对话"),
            PageKind::Projects => t(language, "Search projects", "搜索项目"),
        };
        let empty_text = sidebar_history_empty_label(language, kind, !applied_query.is_empty());
        let back_tip = t(language, "Back to previous list", "返回上一级");
        let back_id = sidebar_history::history_back_id(serial);
        let search_id = sidebar_history::history_search_id(serial);

        let ime = sidebar_ime_preedit(ctx).unwrap_or(self.sidebar_history.ime_composing);
        self.sidebar_history.ime_composing = ime;
        if !ime && self.menu.is_none() && !self.any_modal() {
            let focus_inside = ctx.memory(|memory| {
                let Some(focused) = memory.focused() else {
                    return true;
                };
                focused == back_id
                    || focused == search_id
                    || visible_ids.iter().any(|id| {
                        focused
                            == if kind == PageKind::Projects {
                                sidebar_project_head_id(id)
                            } else {
                                sidebar_session_row_id(id)
                            }
                    })
            });
            if focus_inside
                && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                && self.sidebar_history.request_pop()
            {
                ctx.request_repaint();
            }
        }

        let header_rect = Rect::from_min_size(
            Pos2::new(0.0, sessions_top),
            Vec2::new(sidebar_width, SIDEBAR_HISTORY_HEADER_HEIGHT),
        );
        let header_start = motion::mark(ctx, layer);
        let header_entrance = motion::Entrance::swift(sidebar_history::history_header_entrance_id(serial));
        let header_opacity = header_entrance.opacity(ctx);
        let mut query = query;
        let mut back_clicked = false;
        let mut search_changed = false;
        let mut open_first_search = false;
        ui.scope_builder(UiBuilder::new().max_rect(header_rect), |ui| {
            ui.multiply_opacity(header_opacity);
            let painter = ui.painter();
            painter.rect_filled(header_rect, 0.0, palette.side);

            let back = Rect::from_min_size(
                Pos2::new(content_x, sessions_top),
                Vec2::new(content_w, SIDEBAR_HISTORY_BACK_HEIGHT),
            );
            let response = ui.interact(back, back_id, Sense::click());
            let _ = widgets::paint_row(ui, back, &response, false, palette);
            let nudge = motion::hover(ctx, response.id.with("chevron"), response.hovered());
            self.icons.paint(
                ctx,
                painter,
                "back",
                Rect::from_center_size(
                    Pos2::new(back.left() + 12.0 - 2.0 * nudge, back.center().y),
                    Vec2::splat(17.0),
                ),
                palette.soft,
            );
            let count = line(ctx, &count_text, FontId::new(12.0, fonts::regular()), palette.muted);
            let count_width = count.size().x;
            let title_x = back.left() + 30.0;
            let title_width = (back.right() - 8.0 - count_width - 10.0 - title_x).max(20.0);
            let title = widgets::truncated_line(
                ctx,
                &title,
                FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
                palette.ink,
                title_width,
            );
            widgets::paint_galley_midline_centered(painter, title_x, back.center().y, title);
            widgets::paint_galley_midline_centered(painter, back.right() - 8.0 - count_width, back.center().y, count);
            back_clicked = response.clicked();
            response
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(back_tip);

            let field = Rect::from_min_size(
                Pos2::new(
                    content_x + 3.0,
                    sessions_top + SIDEBAR_HISTORY_BACK_HEIGHT + SIDEBAR_HISTORY_BACK_GAP,
                ),
                Vec2::new(content_w - 6.0, SIDEBAR_HISTORY_SEARCH_HEIGHT),
            );
            let focused = ctx.memory(|memory| memory.has_focus(search_id));
            painter.rect_filled(field, 8.0, palette.bg);
            painter.rect_stroke(
                field,
                8.0,
                Stroke::new(1.0, if focused { palette.edge } else { palette.hair }),
                StrokeKind::Inside,
            );
            self.icons.paint(
                ctx,
                painter,
                "search",
                Rect::from_center_size(Pos2::new(field.left() + 15.0, field.center().y), Vec2::splat(14.0)),
                palette.faint,
            );
            let edit_rect = Rect::from_min_max(
                Pos2::new(field.left() + 27.0, field.top() + 3.0),
                Pos2::new(field.right() - 6.0, field.bottom() - 3.0),
            );
            let field_response = ui.put(
                edit_rect,
                egui::TextEdit::singleline(&mut query)
                    .id(search_id)
                    .frame(egui::Frame::NONE)
                    .margin(egui::Margin::ZERO)
                    .hint_text(placeholder)
                    .font(FontId::new(12.5, fonts::regular()))
                    .text_color(palette.ink)
                    .desired_width(f32::INFINITY),
            );
            search_changed = field_response.changed();
            if field_response.has_focus()
                && !ime
                && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
            {
                open_first_search = true;
            }
        });
        let header_end = motion::mark(ctx, layer);
        if search_changed && let Some(page) = self.sidebar_history.current_mut() {
            page.query = query;
            page.note_search_edit(now);
            if page.pending_search_at.is_some() {
                ctx.request_repaint_after(Duration::from_secs_f32(sidebar_history::HISTORY_SEARCH_TYPING));
            }
        }
        if back_clicked && self.sidebar_history.request_pop() {
            ctx.request_repaint();
        }

        let mut items: Vec<HistoryListRow<'_>> = Vec::with_capacity(visible_ids.len());
        match kind {
            PageKind::Conversations => {
                let by_id: HashMap<&str, &SidebarSession> =
                    rows.loose.iter().map(|row| (row.id.as_str(), row)).collect();
                for id in &visible_ids {
                    if let Some(row) = by_id.get(id.as_str()) {
                        items.push(HistoryListRow::Session {
                            row,
                            current: current.as_deref() == Some(row.id.as_str()),
                        });
                    }
                }
            }
            PageKind::Sessions => {
                let wanted = project.as_deref();
                if let Some(index) = rows
                    .projects
                    .iter()
                    .position(|project| Some(project.path.as_str()) == wanted)
                {
                    let by_id: HashMap<&str, &SidebarSession> = rows.project_rows[index]
                        .iter()
                        .map(|row| (row.id.as_str(), row))
                        .collect();
                    for id in &visible_ids {
                        if let Some(row) = by_id.get(id.as_str()) {
                            items.push(HistoryListRow::Session {
                                row,
                                current: current.as_deref() == Some(row.id.as_str()),
                            });
                        }
                    }
                }
            }
            PageKind::Projects => {
                let by_path: HashMap<&str, usize> = rows
                    .projects
                    .iter()
                    .enumerate()
                    .map(|(index, project)| (project.path.as_str(), index))
                    .collect();
                for id in &visible_ids {
                    if let Some(&index) = by_path.get(id.as_str()) {
                        let project = &rows.projects[index];
                        items.push(HistoryListRow::Project {
                            project,
                            here: current_project_path.as_deref() == Some(project.path.as_str()),
                            count: rows.project_rows[index].len(),
                        });
                    }
                }
            }
        }

        let mut actions = HistoryRowActions::default();
        if open_first_search
            && !self.sidebar_history.has_pending()
            && let Some(first) = items.first()
        {
            match first {
                HistoryListRow::Session { row, .. } => actions.open = Some(row.id.clone()),
                HistoryListRow::Project { project, .. } => {
                    actions.browse = Some((
                        PageKind::Sessions,
                        Some(project.path.clone()),
                        FocusToken::Project(project.path.clone()),
                    ));
                }
            }
        }

        let list_start = motion::mark(ctx, layer);
        let list_entrance = motion::Entrance::swift(sidebar_history::history_list_entrance_id(serial, revision));
        let list_opacity = list_entrance.opacity(ctx);
        let batch = more_previous
            .filter(|previous| *previous < items.len())
            .map(|previous| {
                (
                    motion::Entrance::swift(sidebar_history::history_more_entrance_id(serial, revision, previous)),
                    previous,
                )
            });
        let batch_previous = batch.map(|(_, previous)| previous);
        let mut batch_complete = batch.is_none();
        let mut batch_start = None;
        let mut visible_row_ids: Vec<Id> = Vec::new();
        let mut y = list_top - scroll;
        let mut last_period = None;
        ui.scope_builder(UiBuilder::new().max_rect(list_rect), |list_ui| {
            list_ui.multiply_opacity(list_opacity);
            let old_clip = list_ui.clip_rect();
            list_ui.set_clip_rect(list_rect.intersect(old_clip));
            let list_painter = list_ui.painter().clone();
            let stable_end = batch_previous.unwrap_or(items.len());
            self.draw_history_rows(
                list_ui,
                ctx,
                &list_painter,
                content_x,
                content_w,
                &items,
                0..stable_end,
                &mut y,
                &mut last_period,
                &mut visible_row_ids,
                &mut actions,
            );
            if let Some(previous) = batch_previous {
                let (entrance, _) = batch.expect("a batch start has an entrance");
                let opacity = entrance.opacity(ctx);
                batch_start = Some(motion::mark(ctx, layer));
                list_ui.scope_builder(UiBuilder::new().max_rect(list_rect), |batch_ui| {
                    batch_ui.multiply_opacity(opacity);
                    let old_clip = batch_ui.clip_rect();
                    batch_ui.set_clip_rect(list_rect.intersect(old_clip));
                    let batch_painter = batch_ui.painter().clone();
                    self.draw_history_rows(
                        batch_ui,
                        ctx,
                        &batch_painter,
                        content_x,
                        content_w,
                        &items,
                        previous..items.len(),
                        &mut y,
                        &mut last_period,
                        &mut visible_row_ids,
                        &mut actions,
                    );
                });
                batch_complete = opacity >= 1.0;
            }
            if items.is_empty() {
                let empty = layout_text(
                    ctx,
                    empty_text,
                    FontId::new(12.0, fonts::regular()),
                    palette.faint,
                    f32::INFINITY,
                    Some(12.0 * BODY_LINE),
                );
                paint_galley(
                    &list_painter,
                    Pos2::new(content_x + 24.0, (list_top - scroll) + 8.0),
                    empty,
                );
                y = list_top + 38.0;
            }
        });
        let list_end = motion::mark(ctx, layer);

        let view_height = (sessions_bottom - list_top).max(1.0);
        let scroll_max = (y - list_top - view_height).max(0.0);
        let mut load_more = false;
        let navigation_pending = self.sidebar_history.has_pending();
        if let Some(page) = self.sidebar_history.current_mut() {
            page.scroll_max = scroll_max;
            page.clamp_scroll();
            if batch_complete && page.more_previous.is_some() && page.more_previous == batch_previous {
                page.more_previous = None;
            }
            if page.pending_search_at.is_none()
                && !navigation_pending
                && page.more_previous.is_none()
                && page.has_more()
                && scroll_max - page.scroll < sidebar_history::HISTORY_LOAD_MORE_PX
                && actions.browse.is_none()
                && page.load_more().is_some()
            {
                load_more = true;
            }
        }
        if load_more {
            ctx.request_repaint();
        }

        if !ime && !self.sidebar_history.has_pending() {
            let focused = ctx.memory(|memory| memory.focused());
            let mut order = Vec::with_capacity(visible_row_ids.len() + 1);
            order.push(search_id);
            order.extend(visible_row_ids.iter().copied());
            if let Some(index) = order.iter().position(|id| Some(*id) == focused) {
                let (down, up) = ctx.input_mut(|input| {
                    (
                        input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                        input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                    )
                });
                let next = if down {
                    order.get(index + 1).copied()
                } else if up {
                    index.checked_sub(1).and_then(|previous| order.get(previous).copied())
                } else {
                    None
                };
                if let Some(next) = next {
                    ctx.memory_mut(|memory| memory.request_focus(next));
                    ctx.request_repaint();
                }
            }
        }

        if let Some((kind, project, focus)) = actions.browse {
            if self.sidebar_history.request_push(kind, project, focus, 0.0) {
                ctx.request_repaint();
            }
        } else {
            if let Some(id) = actions.open {
                self.open_session(&id);
            }
            if let Some((id, anchor)) = actions.session_menu {
                self.open_session_menu(&id, anchor);
            }
            if let Some((project, anchor)) = actions.project_menu {
                self.open_project_menu(&project, anchor);
            }
            if let Some(name) = actions.new_in_project {
                self.new_conversation_in_project(&name);
            }
        }

        let exit_offset = self.sidebar_history.exit_offset();
        motion::remember_slide_in(
            ctx,
            sidebar_slide_group(),
            sidebar_history::history_header_slide_id(serial),
            layer,
            header_start..header_end,
            exit_offset,
            motion::SLIDE_SECONDS,
        );
        // Keyed by revision, so a replaced list's old snapshot is untouched and replays as the
        // exit ghost; the incoming list starts a fresh key. Growing pages keep the same key.
        motion::remember_slide_in(
            ctx,
            sidebar_slide_group(),
            sidebar_history::history_list_slide_id(serial, revision),
            layer,
            list_start..list_end,
            exit_offset,
            motion::SLIDE_SECONDS,
        );
        header_entrance.settle(
            ctx,
            layer,
            header_start,
            Vec2::new(0.0, header_sign * motion::RISE_FROM),
        );
        list_entrance.settle(ctx, layer, list_start, Vec2::new(0.0, list_sign * motion::RISE_FROM));
        if let (Some((entrance, _)), Some(start)) = (batch, batch_start) {
            entrance.settle(ctx, layer, start, Vec2::new(0.0, motion::RISE_FROM));
        }

        self.sidebar_rows = rows;
    }

    /// Paint a contiguous range of a history list. Period headings are content, not a fixed
    /// overlay; the caller can split this at an appended batch without resetting the period.
    #[allow(clippy::too_many_arguments)]
    fn draw_history_rows(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        painter: &egui::Painter,
        x: f32,
        width: f32,
        items: &[HistoryListRow<'_>],
        range: Range<usize>,
        y: &mut f32,
        last_period: &mut Option<sidebar_history::HistoryPeriod>,
        visible_row_ids: &mut Vec<Id>,
        actions: &mut HistoryRowActions,
    ) {
        let palette = self.palette;
        let language = self.cfg.language;
        let row_height = sidebar_session_height(self.cfg.density);
        let now = ctx.input(|input| input.time);
        for index in range {
            let Some(item) = items.get(index) else {
                continue;
            };
            match item {
                HistoryListRow::Session { row, current } => {
                    let period = sidebar_history::history_period(row.updated, now);
                    if *last_period != Some(period) {
                        paint_history_period(
                            ui,
                            ctx,
                            painter,
                            x,
                            width,
                            y,
                            sidebar_history_period_label(language, period),
                            palette,
                        );
                        *last_period = Some(period);
                    }
                    let row_rect =
                        Rect::from_min_size(Pos2::new(x + 4.0, *y), Vec2::new((width - 8.0).max(20.0), row_height));
                    if ui.is_rect_visible(row_rect) {
                        visible_row_ids.push(sidebar_session_row_id(&row.id));
                    }
                    match self.side_session_row(
                        &mut SidebarCanvas {
                            ui: &mut *ui,
                            ctx,
                            painter,
                            x,
                            width,
                            now: now_unix(),
                        },
                        *y,
                        row,
                        *current,
                    ) {
                        SessionRowAction::Open => actions.open = Some(row.id.clone()),
                        SessionRowAction::Menu(anchor) => actions.session_menu = Some((row.id.clone(), anchor)),
                        SessionRowAction::None => {}
                    }
                    *y += row_height;
                }
                HistoryListRow::Project { project, here, count } => {
                    if last_period.is_none() {
                        paint_history_period(
                            ui,
                            ctx,
                            painter,
                            x,
                            width,
                            y,
                            t(language, "Recently active", "最近活跃"),
                            palette,
                        );
                        // Projects have one heading, so any marker after it is enough.
                        *last_period = Some(sidebar_history::HistoryPeriod::Today);
                    }
                    let row_rect = Rect::from_min_size(Pos2::new(x, *y), Vec2::new(width, 30.0));
                    if ui.is_rect_visible(row_rect) {
                        visible_row_ids.push(sidebar_project_head_id(&project.path));
                    }
                    match self.project_head(ui, ctx, painter, x, *y, width, project, *here, *here, true, *count) {
                        ProjectHeadAction::Browse => {
                            actions.browse = Some((
                                PageKind::Sessions,
                                Some(project.path.clone()),
                                FocusToken::Project(project.path.clone()),
                            ));
                        }
                        ProjectHeadAction::NewConversation => actions.new_in_project = Some(project.name.clone()),
                        ProjectHeadAction::Menu(anchor) => actions.project_menu = Some(((*project).clone(), anchor)),
                        ProjectHeadAction::Toggle | ProjectHeadAction::None => {}
                    }
                    *y += 30.0;
                }
            }
        }
    }

    /// Consume a restoration token by focusing the same addressable row. The compact and history
    /// surfaces share these widget ids, so no extra focus plumbing is needed.
    fn request_sidebar_focus(&self, ctx: &Context, focus: Option<FocusToken>) {
        let Some(focus) = focus else {
            return;
        };
        let id = match focus {
            FocusToken::Back(serial) => sidebar_history::history_back_id(serial),
            FocusToken::ViewAll { kind, project } => sidebar_view_all_id(kind, project.as_deref()),
            FocusToken::Project(path) => sidebar_project_head_id(&path),
        };
        ctx.memory_mut(|memory| memory.request_focus(id));
    }

    fn refresh_sidebar_filter(&mut self, ctx: &Context) {
        let query = self.sidebar_filter.trim().to_lowercase();
        if query != self.sidebar_filter_last_query || self.sidebar_filter_project_source != self.cfg.projects {
            self.sidebar_filter_last_query.clone_from(&query);
            self.sidebar_filter_project_source.clone_from(&self.cfg.projects);
            self.sidebar_filter_search.invalidate();
            // Metadata already in memory gives immediate feedback; archived/content matches
            // and project availability arrive from the disk worker, never from paint().
            self.sidebar_filter_rows = filter_sidebar_sessions(&self.sessions, &self.cfg.projects, &[], &query);
            self.sidebar_filter_projects.clear();
        }
        if query.is_empty() {
            return;
        }
        if self
            .sidebar_filter_search
            .update(ctx, &self.store, &query, &self.cfg.projects)
            && let Some(result) = &self.sidebar_filter_search.result
        {
            self.sidebar_filter_rows =
                filter_sidebar_sessions(&result.sessions, &self.cfg.projects, &result.hits, &query);
            self.sidebar_filter_projects = filtered_sidebar_projects(&result.projects, &query);
        }
    }

    fn draw_sidebar_filter(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        painter: &egui::Painter,
        x: f32,
        top: f32,
        width: f32,
    ) {
        let palette = self.palette;
        let language = self.cfg.language;
        let rect = Rect::from_min_size(Pos2::new(x, top), Vec2::new(width, 30.0));
        let id = Id::unique("sidebar-session-filter");
        if self.sidebar_filter_focus {
            ctx.memory_mut(|memory| memory.request_focus(id));
            self.sidebar_filter_focus = false;
        }
        let focused = ctx.memory(|memory| memory.has_focus(id));
        painter.rect_filled(rect, 8.0, palette.bg);
        painter.rect_stroke(
            rect,
            8.0,
            Stroke::new(1.0, if focused { palette.edge } else { palette.hair }),
            StrokeKind::Inside,
        );
        self.icons.paint(
            ctx,
            painter,
            "search",
            Rect::from_center_size(Pos2::new(rect.left() + 16.0, rect.center().y), Vec2::splat(13.0)),
            palette.muted,
        );
        let close_rect = Rect::from_center_size(Pos2::new(rect.right() - 14.0, rect.center().y), Vec2::splat(22.0));
        let close = ui
            .interact(close_rect, Id::unique("sidebar-session-filter-close"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        if close.hovered() {
            wash(painter, close_rect, 6.0, palette.hover);
        }
        self.icons.paint(
            ctx,
            painter,
            "close",
            centered_square(close_rect, 12.0),
            if close.hovered() { palette.ink } else { palette.muted },
        );
        let edit_rect = Rect::from_min_max(
            Pos2::new(rect.left() + 28.0, rect.top() + 3.0),
            Pos2::new(close_rect.left() - 4.0, rect.bottom() - 3.0),
        );
        let _ = ui.put(
            edit_rect,
            egui::TextEdit::singleline(&mut self.sidebar_filter)
                .id(id)
                .frame(egui::Frame::NONE)
                .margin(egui::Margin::ZERO)
                .hint_text(t(language, "Filter sessions", "筛选对话"))
                .font(FontId::new(12.5, fonts::regular()))
                .text_color(palette.ink)
                .desired_width(f32::INFINITY),
        );
        if close.clicked() {
            self.close_sidebar_filter();
            self.focus_composer = true;
        }
    }

    fn draw_sidebar_filter_results(&mut self, canvas: &mut SidebarCanvas, y: &mut f32, bottom: f32, submit: bool) {
        let (ui, ctx, painter) = (&mut *canvas.ui, canvas.ctx, canvas.painter);
        let (x, width) = (canvas.x, canvas.width);
        let palette = self.palette;
        let language = self.cfg.language;
        let query = self.sidebar_filter.trim().to_lowercase();
        if query.is_empty() {
            return;
        }
        let projects = &self.sidebar_filter_projects;
        let rows = &self.sidebar_filter_rows;
        let mut opened: Option<(String, bool)> = None;
        let mut new_in_project: Option<String> = None;
        if submit {
            if let Some(project) = projects.first() {
                new_in_project = Some(project.name.clone());
            } else if let Some(session) = rows.first() {
                opened = Some((session.id.clone(), session.archived));
            }
        }

        for project in projects {
            if *y + 30.0 > bottom {
                break;
            }
            let row = Rect::from_min_size(Pos2::new(x, *y), Vec2::new(width, 30.0));
            let response = ui.interact(
                row,
                Id::unique(("sidebar-filter-project", project.path.as_str())),
                Sense::click(),
            );
            if response.hovered() {
                wash(painter, row, 8.0, palette.hover);
            }
            self.icons.paint(
                ctx,
                painter,
                "folder",
                Rect::from_center_size(Pos2::new(row.left() + 14.0, row.center().y), Vec2::splat(15.0)),
                palette.muted,
            );
            let name = ellipsize_font(
                ctx,
                &project.name,
                FontId::new(13.0, fonts::named(fonts::SEMIBOLD)),
                (width - 34.0).max(20.0),
            );
            paint_galley(
                painter,
                Pos2::new(row.left() + 27.0, row.center().y - 13.0 * BODY_LINE * 0.5),
                layout_text(
                    ctx,
                    &name,
                    FontId::new(13.0, fonts::named(fonts::SEMIBOLD)),
                    palette.ink,
                    f32::INFINITY,
                    Some(13.0 * BODY_LINE),
                ),
            );
            if response.clicked() {
                new_in_project = Some(project.name.clone());
            }
            response.on_hover_cursor(CursorIcon::PointingHand);
            *y += 30.0;
        }
        if !projects.is_empty() {
            *y += 6.0;
        }

        for session in rows {
            const ROW_HEIGHT: f32 = 46.0;
            if *y + ROW_HEIGHT > bottom {
                break;
            }
            let row = Rect::from_min_size(Pos2::new(x, *y), Vec2::new(width, ROW_HEIGHT));
            let response = ui.interact(
                row,
                Id::unique(("sidebar-filter-session", session.id.as_str())),
                Sense::click(),
            );
            let current = self.view_session.as_deref() == Some(session.id.as_str());
            if current {
                wash(painter, row, 8.0, palette.press);
            } else if response.hovered() {
                wash(painter, row, 8.0, palette.hover);
            }
            let busy = self.workers.contains_key(&session.id);
            let unread = self.unread.contains(&session.id);
            let draft = self.has_draft(&session.id);
            if busy {
                painter.circle_filled(Pos2::new(row.left() + 12.5, row.top() + 16.0), 4.5, palette.violet);
            } else if unread {
                painter.circle_filled(Pos2::new(row.left() + 12.5, row.top() + 16.0), 4.5, palette.ok);
            } else if draft {
                self.icons.paint(
                    ctx,
                    painter,
                    "pencil",
                    Rect::from_center_size(Pos2::new(row.left() + 12.5, row.top() + 16.0), Vec2::splat(12.0)),
                    palette.muted,
                );
            }
            let family = if current || unread {
                fonts::named(fonts::SEMIBOLD)
            } else {
                fonts::regular()
            };
            let title = ellipsize_font(
                ctx,
                &session.title,
                FontId::new(13.5, family.clone()),
                (width - 34.0).max(20.0),
            );
            paint_galley(
                painter,
                Pos2::new(row.left() + 24.0, row.top() + 5.0),
                layout_text(
                    ctx,
                    &title,
                    FontId::new(13.5, family),
                    if current { palette.ink } else { palette.soft },
                    f32::INFINITY,
                    Some(13.5 * BODY_LINE),
                ),
            );
            let detail = ellipsize_font(
                ctx,
                &session.detail,
                FontId::new(11.5, fonts::regular()),
                (width - 32.0).max(20.0),
            );
            paint_galley(
                painter,
                Pos2::new(row.left() + 24.0, row.top() + 25.0),
                layout_text(
                    ctx,
                    &detail,
                    FontId::new(11.5, fonts::regular()),
                    palette.muted,
                    f32::INFINITY,
                    Some(11.5 * BODY_LINE),
                ),
            );
            if response.clicked() {
                opened = Some((session.id.clone(), session.archived));
            }
            response.on_hover_cursor(CursorIcon::PointingHand);
            *y += ROW_HEIGHT;
        }
        if projects.is_empty() && rows.is_empty() {
            let empty = line(
                ctx,
                if self.sidebar_filter_search.error.is_some() {
                    t(language, "Search could not start.", "无法启动搜索。")
                } else if self.sidebar_filter_search.pending() {
                    t(language, "Searching conversation history…", "正在搜索对话历史…")
                } else {
                    t(language, "No session matches.", "没有匹配的对话。")
                },
                FontId::new(12.0, fonts::regular()),
                palette.muted,
            );
            painter.galley(Pos2::new(x + 10.0, *y + 6.0), empty, Color32::PLACEHOLDER);
            *y += 28.0;
        }

        if let Some((id, archived)) = opened {
            if archived {
                self.unarchive_session(&id);
            }
            self.open_session(&id);
        }
        if let Some(name) = new_in_project {
            self.new_conversation_in_project(&name);
        }
    }

    fn draw_sidebar_sections(&mut self, canvas: &mut SidebarCanvas, y: &mut f32) {
        let (ui, ctx, painter) = (&mut *canvas.ui, canvas.ctx, canvas.painter);
        let (content_x, content_w) = (canvas.x, canvas.width);
        let palette = self.palette;
        let language = self.cfg.language;
        let projects = self.cfg.projects.clone();
        let current = self.view_session.clone();
        let current_project_path = self.current_meta().and_then(|meta| {
            projects
                .iter()
                .find(|project| Some(project.name.as_str()) == meta.project.as_deref() || project.path == meta.cwd)
                .map(|project| project.path.clone())
        });

        let mut rows = std::mem::take(&mut self.sidebar_rows);
        let active = self.sidebar_active_status();
        rows.prepare(&self.sessions, &projects, &active);
        let pinned = &rows.pinned;
        let loose = &rows.loose;
        let project_rows = &rows.project_rows;
        let (conversations_busy, conversations_unread) = conversations_activity(loose);

        let mut open: Option<String> = None;
        let mut new_conversation = false;
        let mut add_project = false;
        let mut toggle_fold: Option<String> = None;
        let mut session_menu: Option<(String, Pos2)> = None;
        let mut project_menu: Option<(Project, Pos2)> = None;
        let mut new_in_project: Option<String> = None;
        let mut browse: Option<(PageKind, Option<String>, FocusToken)> = None;
        let loose_visible = sidebar_history::recent_indices(loose, sidebar_history::RECENT_CONVERSATIONS, |row| {
            current.as_deref() == Some(row.id.as_str())
        });
        let projects_visible =
            sidebar_history::recent_indices(&projects, sidebar_history::RECENT_PROJECTS, |project| {
                Some(project.path.as_str()) == current_project_path.as_deref()
            });

        if !pinned.is_empty() {
            self.side_head(
                ui,
                ctx,
                painter,
                content_x,
                content_w,
                *y,
                t(language, "Pinned", "置顶"),
                "pinned",
                false,
            );
            *y += 30.0;
            for row in pinned {
                match self.side_session_row(
                    &mut SidebarCanvas {
                        ui: &mut *ui,
                        ctx,
                        painter,
                        x: content_x,
                        width: content_w,
                        now: now_unix(),
                    },
                    *y,
                    row,
                    current.as_deref() == Some(row.id.as_str()),
                ) {
                    SessionRowAction::Open => open = Some(row.id.clone()),
                    SessionRowAction::Menu(anchor) => session_menu = Some((row.id.clone(), anchor)),
                    SessionRowAction::None => {}
                }
                *y += sidebar_session_height(self.cfg.density);
            }
            *y += SIDEBAR_SECTION_GAP;
        }

        let head = Rect::from_min_size(Pos2::new(content_x, *y), Vec2::new(content_w, 30.0));
        let title = layout_text(
            ctx,
            t(language, "Conversations", "对话"),
            FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
            palette.faint,
            f32::INFINITY,
            Some(11.5 * BODY_LINE),
        );
        let title_width = title.size().x;
        let heading = Rect::from_min_size(head.min, Vec2::new((head.width() - 32.0).max(20.0), head.height()));
        let heading_response = ui
            .interact(heading, Id::unique(("side-head", "conversations")), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        if heading_response.hovered() {
            wash(painter, heading, 7.0, palette.hover);
        }
        paint_galley(
            painter,
            barehand_ui::widgets::text_band_centered_top(&title, head.left() + 8.0, head.center().y),
            title,
        );
        if self.folded_conversations && (conversations_busy > 0 || conversations_unread > 0) {
            let dot = Pos2::new(head.left() + 8.0 + title_width + 9.0, head.center().y);
            painter.circle_filled(
                dot,
                4.5,
                if conversations_busy > 0 {
                    palette.violet
                } else {
                    palette.ok
                },
            );
            let dot_response = ui.interact(
                Rect::from_center_size(dot, Vec2::splat(14.0)),
                Id::unique(("conversations-activity", "dot")),
                Sense::hover(),
            );
            let tip = if conversations_busy > 0 {
                match language {
                    Language::Chinese => {
                        format!("{conversations_busy} 个会话正在运行")
                    }
                    Language::English => {
                        format!(
                            "{conversations_busy} conversation{} working",
                            if conversations_busy == 1 { "" } else { "s" }
                        )
                    }
                }
            } else {
                match language {
                    Language::Chinese => {
                        format!("{conversations_unread} 个会话已完成，尚未查看")
                    }
                    Language::English => {
                        format!(
                            "{conversations_unread} conversation{} finished since you last looked",
                            if conversations_unread == 1 { "" } else { "s" }
                        )
                    }
                }
            };
            dot_response.on_hover_text(tip);
        }
        self.icons.paint(
            ctx,
            painter,
            if self.folded_conversations { "forward" } else { "down" },
            Rect::from_center_size(Pos2::new(head.right() - 42.0, head.center().y), Vec2::splat(14.0)),
            if heading_response.hovered() {
                palette.ink
            } else {
                palette.muted
            },
        );
        let plus = Rect::from_min_size(
            Pos2::new(head.right() - 24.0, head.center().y - 12.0),
            Vec2::new(24.0, 24.0),
        );
        let plus_response = ui.interact(plus, Id::unique(("side-head-plus", "conversations")), Sense::click());
        if plus_response.hovered() {
            wash(painter, plus, 7.0, palette.hover);
        }
        self.icons.paint(
            ctx,
            painter,
            "plus",
            centered_square(plus, 16.0),
            if plus_response.hovered() {
                palette.ink
            } else {
                palette.muted
            },
        );
        if plus_response.clicked() {
            new_conversation = true;
        }
        plus_response.on_hover_cursor(CursorIcon::PointingHand);
        if heading_response.clicked() {
            self.folded_conversations = !self.folded_conversations;
            self.ui_state.folded_conversations = self.folded_conversations;
            self.save_ui_state();
        }
        *y += 30.0;
        let conversations_start = *y;
        let line_h = 12.0 * BODY_LINE;
        let row_height = sidebar_session_height(self.cfg.density);
        let loose_more = loose.len() > loose_visible.len();
        let conversations_height = if loose.is_empty() {
            3.0 + line_h + 4.0
        } else {
            loose_visible.len() as f32 * row_height + if loose_more { SIDEBAR_VIEW_ALL_HEIGHT } else { 0.0 }
        };
        let conversations_progress = motion::fraction(
            ctx,
            Id::unique("sidebar-conversations-open"),
            if self.folded_conversations { 0.0 } else { 1.0 },
        );
        let conversations_visible = conversations_height * conversations_progress;
        if conversations_visible > 0.0 {
            let old_clip = ui.clip_rect();
            let body_clip = Rect::from_min_max(
                Pos2::new(content_x, conversations_start),
                Pos2::new(content_x + content_w, conversations_start + conversations_visible),
            )
            .intersect(old_clip);
            ui.set_clip_rect(body_clip);
            let body_painter = painter.with_clip_rect(body_clip);
            if loose.is_empty() {
                paint_galley(
                    &body_painter,
                    Pos2::new(content_x + 24.0, conversations_start + 3.0),
                    layout_text(
                        ctx,
                        t(language, "No conversations yet", "还没有对话"),
                        FontId::new(12.0, fonts::regular()),
                        palette.faint,
                        f32::INFINITY,
                        Some(line_h),
                    ),
                );
            } else {
                let mut row_y = conversations_start;
                for &index in &loose_visible {
                    let row = &loose[index];
                    match self.side_session_row(
                        &mut SidebarCanvas {
                            ui: &mut *ui,
                            ctx,
                            painter: &body_painter,
                            x: content_x,
                            width: content_w,
                            now: now_unix(),
                        },
                        row_y,
                        row,
                        current.as_deref() == Some(row.id.as_str()),
                    ) {
                        SessionRowAction::Open => open = Some(row.id.clone()),
                        SessionRowAction::Menu(anchor) => session_menu = Some((row.id.clone(), anchor)),
                        SessionRowAction::None => {}
                    }
                    row_y += row_height;
                }
                if loose_more
                    && self.side_view_all_row(
                        ui,
                        ctx,
                        &body_painter,
                        content_x,
                        row_y,
                        content_w,
                        PageKind::Conversations,
                        None,
                        sidebar_view_all_label(language, PageKind::Conversations),
                        24.0,
                    )
                {
                    browse = Some((
                        PageKind::Conversations,
                        None,
                        FocusToken::ViewAll {
                            kind: PageKind::Conversations,
                            project: None,
                        },
                    ));
                }
            }
            ui.set_clip_rect(old_clip);
        }
        *y = conversations_start + conversations_visible + SIDEBAR_SECTION_GAP;

        if self.side_head(
            ui,
            ctx,
            painter,
            content_x,
            content_w,
            *y,
            t(language, "Projects", "项目"),
            "projects",
            true,
        ) {
            add_project = true;
        }
        *y += 30.0;
        if projects.is_empty() {
            let line_h = 12.0 * BODY_LINE;
            paint_galley(
                painter,
                Pos2::new(content_x + 24.0, *y + 3.0),
                layout_text(
                    ctx,
                    t(language, "No projects yet", "还没有项目"),
                    FontId::new(12.0, fonts::regular()),
                    palette.faint,
                    f32::INFINITY,
                    Some(line_h),
                ),
            );
            *y += 3.0 + line_h + 4.0;
        }
        for &index in &projects_visible {
            let project = &projects[index];
            let group = &project_rows[index];
            let open_project = !self.folded_projects.contains(&project.path);
            let here = current_project_path.as_deref() == Some(project.path.as_str());
            let visible_sessions = sidebar_history::recent_indices(group, sidebar_history::RECENT_SESSIONS, |row| {
                current.as_deref() == Some(row.id.as_str())
            });
            let sessions_more = group.len() > visible_sessions.len();
            match self.project_head(
                ui,
                ctx,
                painter,
                content_x,
                *y,
                content_w,
                project,
                open_project,
                here,
                false,
                group.len(),
            ) {
                ProjectHeadAction::Toggle => toggle_fold = Some(project.path.clone()),
                ProjectHeadAction::NewConversation => new_in_project = Some(project.name.clone()),
                ProjectHeadAction::Menu(anchor) => project_menu = Some((project.clone(), anchor)),
                ProjectHeadAction::Browse => {}
                ProjectHeadAction::None => {}
            }
            *y += 30.0;
            let content_start = *y;
            let content_height = if group.is_empty() {
                3.0 + line_h + 4.0
            } else {
                visible_sessions.len() as f32 * row_height + if sessions_more { SIDEBAR_VIEW_ALL_HEIGHT } else { 0.0 }
            };
            let progress = motion::fraction(
                ctx,
                Id::unique(("sidebar-project-open", project.path.as_str())),
                if open_project { 1.0 } else { 0.0 },
            );
            let visible = content_height * progress;
            if visible > 0.0 {
                let old_clip = ui.clip_rect();
                let body_clip = Rect::from_min_max(
                    Pos2::new(content_x, content_start),
                    Pos2::new(content_x + content_w, content_start + visible),
                )
                .intersect(old_clip);
                ui.set_clip_rect(body_clip);
                let body_painter = painter.with_clip_rect(body_clip);
                if group.is_empty() {
                    paint_galley(
                        &body_painter,
                        Pos2::new(content_x + 24.0, content_start + 3.0),
                        layout_text(
                            ctx,
                            t(language, "No sessions yet", "还没有对话"),
                            FontId::new(12.0, fonts::regular()),
                            palette.faint,
                            f32::INFINITY,
                            Some(line_h),
                        ),
                    );
                } else {
                    let mut row_y = content_start;
                    for &row_index in &visible_sessions {
                        let row = &group[row_index];
                        match self.side_session_row(
                            &mut SidebarCanvas {
                                ui: &mut *ui,
                                ctx,
                                painter: &body_painter,
                                x: content_x,
                                width: content_w,
                                now: now_unix(),
                            },
                            row_y,
                            row,
                            current.as_deref() == Some(row.id.as_str()),
                        ) {
                            SessionRowAction::Open => open = Some(row.id.clone()),
                            SessionRowAction::Menu(anchor) => session_menu = Some((row.id.clone(), anchor)),
                            SessionRowAction::None => {}
                        }
                        row_y += row_height;
                    }
                    if sessions_more
                        && self.side_view_all_row(
                            ui,
                            ctx,
                            &body_painter,
                            content_x,
                            row_y,
                            content_w,
                            PageKind::Sessions,
                            Some(project.path.as_str()),
                            sidebar_view_all_label(language, PageKind::Sessions),
                            24.0,
                        )
                    {
                        browse = Some((
                            PageKind::Sessions,
                            Some(project.path.clone()),
                            FocusToken::ViewAll {
                                kind: PageKind::Sessions,
                                project: Some(project.path.clone()),
                            },
                        ));
                    }
                }
                ui.set_clip_rect(old_clip);
            }
            *y = content_start + visible + 6.0;
        }
        if projects.len() > projects_visible.len() {
            if self.side_view_all_row(
                ui,
                ctx,
                painter,
                content_x,
                *y,
                content_w,
                PageKind::Projects,
                None,
                sidebar_view_all_label(language, PageKind::Projects),
                2.0,
            ) {
                browse = Some((
                    PageKind::Projects,
                    None,
                    FocusToken::ViewAll {
                        kind: PageKind::Projects,
                        project: None,
                    },
                ));
            }
            *y += SIDEBAR_VIEW_ALL_HEIGHT;
        }

        self.sidebar_rows = rows;
        if let Some(id) = open {
            self.open_session(&id);
        }
        if new_conversation {
            self.new_conversation();
        }
        if add_project {
            self.add_project();
        }
        if let Some(path) = toggle_fold
            && !self.folded_projects.remove(&path)
        {
            self.folded_projects.insert(path);
        }
        if let Some((id, anchor)) = session_menu {
            self.open_session_menu(&id, anchor);
        }
        if let Some((project, anchor)) = project_menu {
            self.open_project_menu(&project, anchor);
        }
        if let Some(name) = new_in_project {
            self.new_conversation_in_project(&name);
        }
        if let Some((kind, project, focus)) = browse {
            let compact_scroll = self.sidebar_scroll;
            if self.sidebar_history.request_push(kind, project, focus, compact_scroll) {
                ctx.request_repaint();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn side_head(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        painter: &egui::Painter,
        content_x: f32,
        content_w: f32,
        top: f32,
        title: &str,
        key: &'static str,
        plus: bool,
    ) -> bool {
        let palette = self.palette;
        let rect = Rect::from_min_size(Pos2::new(content_x, top), Vec2::new(content_w, 30.0));
        let line_h = 11.5 * BODY_LINE;
        paint_galley(
            painter,
            Pos2::new(rect.left() + 8.0, rect.center().y - line_h * 0.5),
            layout_text(
                ctx,
                title,
                FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
                palette.faint,
                f32::INFINITY,
                Some(line_h),
            ),
        );
        if !plus {
            return false;
        }
        let button = Rect::from_min_size(
            Pos2::new(rect.right() - 24.0, rect.center().y - 12.0),
            Vec2::new(24.0, 24.0),
        );
        let response = ui.interact(button, Id::unique(("side-head-plus", key)), Sense::click());
        let ink = widgets::paint_button(ui, button, &response, widgets::ButtonKind::Quiet, palette);
        self.icons
            .paint(ctx, painter, "plus", centered_square(button, 16.0), ink);
        let clicked = response.clicked();
        response.on_hover_cursor(CursorIcon::PointingHand);
        clicked
    }

    /// A "View all" row is a normal row: it shares the hover/press plate and focus ring with the
    /// list around it, and its chevron alone eases two points while the hit rectangle stays fixed.
    #[allow(clippy::too_many_arguments)]
    fn side_view_all_row(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        painter: &egui::Painter,
        x: f32,
        top: f32,
        width: f32,
        kind: PageKind,
        project: Option<&str>,
        label: &str,
        indent: f32,
    ) -> bool {
        let palette = self.palette;
        let row = Rect::from_min_size(
            Pos2::new(x + 4.0, top),
            Vec2::new((width - 8.0).max(20.0), SIDEBAR_VIEW_ALL_HEIGHT),
        );
        if !ui.is_rect_visible(row) {
            return false;
        }
        let response = ui.interact(row, sidebar_view_all_id(kind, project), Sense::click());
        let color = widgets::paint_row(ui, row, &response, false, palette);
        let label = line(ctx, label, FontId::new(12.5, fonts::regular()), color);
        let label_width = label.size().x;
        let label_x = row.left() + indent;
        widgets::paint_galley_midline_centered(painter, label_x, row.center().y, label);
        let nudge = motion::hover(ctx, response.id.with("chevron"), response.hovered());
        self.icons.paint(
            ctx,
            painter,
            "chev",
            Rect::from_center_size(
                Pos2::new(label_x + label_width + 4.0 + 6.5 + 2.0 * nudge, row.center().y),
                Vec2::splat(13.0),
            ),
            color,
        );
        let clicked = response.clicked();
        response.on_hover_cursor(CursorIcon::PointingHand);
        clicked
    }

    fn side_session_row(
        &mut self,
        canvas: &mut SidebarCanvas,
        top: f32,
        session: &SidebarSession,
        current: bool,
    ) -> SessionRowAction {
        let ui = &mut *canvas.ui;
        let (ctx, painter) = (canvas.ctx, canvas.painter);
        let (x, width) = (canvas.x, canvas.width);
        let palette = self.palette;
        let row = Rect::from_min_size(
            Pos2::new(x + 4.0, top),
            Vec2::new((width - 8.0).max(20.0), sidebar_session_height(self.cfg.density)),
        );
        if !ui.is_rect_visible(row) {
            return SessionRowAction::None;
        }
        let response = ui.interact(row, sidebar_session_row_id(&session.id), Sense::click());
        let menu_open = self.menu.as_ref().is_some_and(|menu| menu.is_session(&session.id));
        let more_rect = Rect::from_center_size(Pos2::new(row.right() - 15.0, row.center().y), Vec2::splat(24.0));
        let more = ui.interact(more_rect, response.id.with("more"), Sense::click());
        let show_more = response.hovered() || response.has_focus() || more.hovered() || more.has_focus() || menu_open;
        let reveal = motion::hover(ctx, response.id.with("more-reveal"), show_more);
        let name_color = widgets::paint_row(ui, row, &response, current, palette);
        let strip = if session.busy {
            Some(palette.violet)
        } else if session.failed {
            Some(palette.red)
        } else if session.unread {
            Some(palette.amber)
        } else if session.draft {
            Some(palette.muted)
        } else {
            None
        };
        if let Some(color) = strip {
            painter.rect_filled(
                Rect::from_center_size(Pos2::new(row.left() + 12.0, row.center().y), Vec2::new(3.0, 16.0)),
                1.5,
                color,
            );
        }
        let meta = relative_when(canvas.now - session.updated);
        let meta_galley = line(ctx, &meta, FontId::new(11.5, fonts::regular()), palette.faint);
        let meta_w = meta_galley.size().x;
        let name_w = (row.width() - 24.0 - 8.0 - meta_w.max(24.0) - 10.0).max(0.0);
        let family = if current || session.unread {
            fonts::named(fonts::SEMIBOLD)
        } else {
            fonts::regular()
        };
        let name_galley =
            widgets::truncated_line(ctx, &session.title, FontId::new(13.5, family), Color32::WHITE, name_w);
        painter.galley_with_override_text_color(
            widgets::midline_centered_top(&name_galley, row.left() + 24.0, row.center().y),
            name_galley,
            name_color,
        );
        let meta_pos = widgets::midline_centered_top(&meta_galley, row.right() - 8.0 - meta_w, row.center().y);
        painter.galley_with_override_text_color(meta_pos, meta_galley, palette.faint.gamma_multiply(1.0 - reveal));
        let more_color = widgets::paint_button(ui, more_rect, &more, widgets::ButtonKind::Quiet, palette);
        self.icons.paint(
            ctx,
            painter,
            "more",
            centered_square(more_rect, 16.0),
            more_color.gamma_multiply(reveal),
        );
        let more_clicked = more.clicked();
        more.on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(t(self.cfg.language, "Session menu", "对话菜单"));
        let secondary = response.secondary_clicked();
        let clicked = response.clicked();
        response.on_hover_cursor(CursorIcon::PointingHand);
        let menu_anchor = Pos2::new(more_rect.right(), more_rect.bottom() + 2.0);
        if more_clicked || secondary {
            SessionRowAction::Menu(menu_anchor)
        } else if clicked {
            SessionRowAction::Open
        } else {
            SessionRowAction::None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn project_head(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        painter: &egui::Painter,
        x: f32,
        top: f32,
        width: f32,
        project: &Project,
        open: bool,
        here: bool,
        browse: bool,
        count: usize,
    ) -> ProjectHeadAction {
        let palette = self.palette;
        let language = self.cfg.language;
        let row = Rect::from_min_size(Pos2::new(x, top), Vec2::new(width, 30.0));
        if !ui.is_rect_visible(row) {
            return ProjectHeadAction::None;
        }
        let exists = self.project_available(&project.path);
        let more_x = if exists {
            row.right() - 5.0 - 48.0
        } else {
            row.right() - 5.0 - 24.0
        };
        let more_rect = Rect::from_min_size(Pos2::new(more_x, row.center().y - 12.0), Vec2::splat(24.0));
        let plus_rect = Rect::from_min_size(
            Pos2::new(row.right() - 5.0 - 24.0, row.center().y - 12.0),
            Vec2::splat(24.0),
        );
        let response = ui.interact(row, sidebar_project_head_id(&project.path), Sense::click());
        let hovered = response.hovered();
        let menu_open = self.menu.as_ref().is_some_and(|menu| menu.is_project(&project.path));
        let show_tools = hovered || menu_open;
        let pointer = ctx.input(|input| input.pointer.latest_pos());
        let primary_clicked = ctx.input(|input| input.pointer.primary_clicked());
        let on_more = primary_clicked && pointer.is_some_and(|position| more_rect.contains(position));
        let on_plus = exists && primary_clicked && pointer.is_some_and(|position| plus_rect.contains(position));
        let color = if browse {
            let color = widgets::paint_row(ui, row, &response, here, palette);
            if exists { color } else { palette.faint }
        } else {
            let hover = barehand_ui::motion::row_hover(ctx, response.id.with("hover"), hovered);
            wash(
                painter,
                row,
                barehand_ui::theme::control_radius(row.height()),
                palette.hover.gamma_multiply(hover),
            );
            if !exists {
                palette.faint
            } else if here {
                palette.ink
            } else {
                palette.muted
            }
        };
        self.icons.paint(
            ctx,
            painter,
            if open { "folderOpen" } else { "folder" },
            Rect::from_min_size(Pos2::new(row.left() + 5.0, row.center().y - 7.5), Vec2::new(15.0, 15.0)),
            if !exists {
                palette.faint
            } else if hovered || here {
                palette.soft
            } else {
                palette.muted
            },
        );
        let count_galley = browse.then(|| {
            let count_text = match language {
                Language::English => {
                    format!("{count} {}", if count == 1 { "session" } else { "sessions" })
                }
                Language::Chinese => format!("{count} 个对话"),
            };
            line(ctx, &count_text, FontId::new(11.0, fonts::regular()), palette.muted)
        });
        let tools_full: f32 = if exists { 50.0 } else { 26.0 };
        let count_width = count_galley.as_ref().map_or(0.0, |galley| galley.size().x + 8.0);
        let tools_width = if show_tools { tools_full } else { 0.0 };
        let reserved = if browse {
            tools_full.max(count_width)
        } else {
            tools_width
        };
        let name = barehand_ui::widgets::truncated_line(
            ctx,
            &project.name,
            FontId::new(13.0, fonts::named(fonts::SEMIBOLD)),
            color,
            (width - 34.0 - reserved).max(0.0),
        );
        barehand_ui::widgets::paint_galley_midline_centered(painter, row.left() + 25.0, row.center().y, name);
        if !show_tools && let Some(galley) = count_galley {
            let x = row.right() - 8.0 - galley.size().x;
            barehand_ui::widgets::paint_galley_midline_centered(painter, x, row.center().y, galley);
        }
        let mut more_clicked = false;
        let mut plus_clicked = false;
        let mut anchor = Pos2::new(row.right() - 5.0, row.center().y + 12.0 + 2.0);
        if show_tools {
            let more = ui.interact(
                more_rect,
                Id::unique(("project-more", project.path.as_str())),
                Sense::click(),
            );
            if more.hovered() {
                wash(painter, more_rect, 7.0, palette.hover);
            }
            self.icons.paint(
                ctx,
                painter,
                "more",
                centered_square(more_rect, 16.0),
                if more.hovered() || menu_open {
                    palette.ink
                } else {
                    palette.muted
                },
            );
            more_clicked = more.clicked();
            more.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(t(
                self.cfg.language,
                "Project menu",
                "项目菜单",
            ));
            anchor = Pos2::new(more_rect.right(), more_rect.bottom() + 2.0);
            if exists {
                let plus = ui.interact(
                    plus_rect,
                    Id::unique(("project-plus", project.path.as_str())),
                    Sense::click(),
                );
                if plus.hovered() {
                    wash(painter, plus_rect, 7.0, palette.hover);
                }
                self.icons.paint(
                    ctx,
                    painter,
                    "plus",
                    centered_square(plus_rect, 16.0),
                    if plus.hovered() { palette.ink } else { palette.muted },
                );
                plus_clicked = plus.clicked();
                plus.on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(match self.cfg.language {
                        Language::Chinese => format!("在 {} 中新建对话", project.name),
                        Language::English => format!("New Conversation in {}", project.name),
                    });
            }
        }
        let secondary = response.secondary_clicked();
        let clicked = response.clicked();
        response.on_hover_cursor(CursorIcon::PointingHand);
        if more_clicked || secondary {
            ProjectHeadAction::Menu(anchor)
        } else if plus_clicked {
            ProjectHeadAction::NewConversation
        } else if on_more {
            ProjectHeadAction::Menu(anchor)
        } else if on_plus {
            ProjectHeadAction::NewConversation
        } else if clicked && browse {
            ProjectHeadAction::Browse
        } else if clicked {
            ProjectHeadAction::Toggle
        } else {
            ProjectHeadAction::None
        }
    }

    fn draw_sidebar_overlay(&mut self, ui: &mut Ui, rect: Rect, progress: f32) {
        let painter = ui.painter().clone();
        let width = (rect.width() * 0.86).clamp(210.0, 300.0).min(rect.width());
        let progress = progress.clamp(0.0, 1.0);
        let scrim = (102.0 * progress).round() as u8;
        painter.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(10, 10, 14, scrim));
        let scrim = ui.interact(rect, Id::unique("sidebar-overlay-scrim"), Sense::click());
        let layer = ui.layer_id();
        let mark = barehand_ui::motion::mark(ui.ctx(), layer);
        self.draw_sidebar(ui, rect, width);
        if progress < 1.0 {
            barehand_ui::motion::transform_since(
                ui.ctx(),
                layer,
                mark,
                egui::emath::TSTransform::from_translation(egui::Vec2::new(-width * (1.0 - progress), 0.0)),
            );
        }
        if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.nav_open = false;
        }
        if scrim.clicked()
            && ui
                .ctx()
                .pointer_interact_pos()
                .is_some_and(|position| position.x >= rect.left() + width)
        {
            self.nav_open = false;
        }
    }

    fn header_height(&self) -> f32 {
        HEADER_HEIGHT
    }

    /// The host reports the real window state every frame; a click also flips it immediately.
    pub(super) fn set_window_maximized(&mut self, maximized: bool) {
        self.window_maximized = maximized;
    }

    /// True when the window may close now. A running task turns the first Close click into an
    /// armed confirmation and a toast; a second click inside the arm window exits.
    pub(super) fn confirm_close(&mut self) -> bool {
        if self.storage.busy()
            || self.branch_chip.busy()
            || self.transfer.is_some()
            || self.workbench.restoring()
            || self.rewinding.is_some()
        {
            self.notice_l(
                "Wait for the file operation to finish before closing.",
                "请在文件操作完成后再关闭窗口。",
            );
            return false;
        }
        let running = !self.workers.is_empty() || !self.side_running.is_empty() || self.workbench.git_busy();
        let now = Instant::now();
        if !close_should_wait(running, self.close_armed_until, now) {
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

    // ---------------------------------------------------------------------------------------------
    // Header

    fn draw_header(
        &mut self,
        ui: &mut Ui,
        main_rect: Rect,
        window_right: f32,
        drawer_left: Option<f32>,
        menu_weight: f32,
    ) {
        let palette = self.palette;
        let ctx = ui.ctx().clone();
        let painter = ui.painter().clone();
        let header_height = self.header_height();
        let header = Rect::from_min_size(main_rect.min, Vec2::new(window_right - main_rect.left(), header_height));
        painter.rect_filled(header, 0.0, palette.bg);
        let maximized = self.window_maximized;
        let control_width = 30.0;
        let control_step = 34.0;
        let controls_left = window_right - CAPTION_WIDTH;
        let controls_top = (header_height - control_width) * 0.5;
        let header_context_rect =
            Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(controls_left - 4.0, header.bottom()));
        // The menu replaces the sidebar's own hide button. Ease the title's extra inset with the
        // same sidebar fraction, and reveal the button only once the inset has made room for it,
        // so the two titles never jump sideways when the button changes place.
        let menu_weight = menu_weight.clamp(0.0, 1.0);
        // A floating drawer owns the title strip. It still needs a close affordance when
        // there isn't a single pixel of scrim left to click outside it.
        let hide_head_tools = drawer_left.is_some() && window_right <= 760.0;
        let show_menu = menu_weight > 0.75 && !hide_head_tools;
        let title_x = main_rect.left() + 24.0 + 36.0 * menu_weight;
        if show_menu {
            let menu_rect = Rect::from_min_size(
                Pos2::new(main_rect.left() + 16.0, (header_height - 28.0) * 0.5),
                Vec2::new(28.0, 28.0),
            );
            let menu = ui.interact(menu_rect, Id::unique("header-menu"), Sense::click());
            self.titlebar_exclusions.push(menu_rect);
            let color = widgets::paint_button(ui, menu_rect, &menu, widgets::ButtonKind::Quiet, palette);
            self.icons
                .paint(&ctx, &painter, "menu", centered_square(menu_rect, 16.0), color);
            if menu.clicked() {
                if window_right <= 760.0 {
                    self.nav_open = !self.nav_open;
                } else {
                    self.cfg.window.sidebar_visible = true;
                    self.save_config();
                    self.nav_open = false;
                }
                if window_right <= 1320.0 {
                    self.workbench.open = false;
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
        let branch_visible = self.branch_chip.visible() && !hide_head_tools;
        // Reserve a readable title and the three tool targets before fitting the branch chip.
        let tools_right = drawer_left.map_or(controls_left - 8.0, |left| left - 8.0);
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
        let tools_total = branch_width + branch_gap + if hide_head_tools { 0.0 } else { 98.0 };
        let tools_left = tools_right - tools_total;
        let available_title = (tools_left - title_x - 18.0).max(20.0);
        let mut title_hit: Option<Rect> = None;
        if hide_head_tools {
            // The selector occupies the former title and menu hit regions.
        } else if self.view_new {
            // The new-conversation composer belongs to the Conversations group until a project is
            // selected; keep its crumb visible there rather than showing only the draft title.
            let project = self
                .pending_project
                .as_deref()
                .unwrap_or_else(|| t(self.cfg.language, "Barehand Conversation", "Barehand 对话"));
            let crumb = header_crumb_galley(&ctx, project, palette, available_title);
            let title = header_title_galley(
                &ctx,
                t(self.cfg.language, "New Conversation", "新对话"),
                palette.ink,
                available_title,
            );
            let (crumb_pos, title_pos) = header_title_positions(title_x, header_height, crumb.size().y);
            paint_galley(&painter, crumb_pos, crumb);
            paint_galley(&painter, title_pos, title);
        } else {
            let (crumb, title) = match self.current_meta() {
                Some(meta) => {
                    let crumb = meta
                        .project
                        .as_deref()
                        .or_else(|| {
                            self.cfg
                                .projects
                                .iter()
                                .find(|project| project.path == meta.cwd)
                                .map(|project| project.name.as_str())
                        })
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
            paint_galley(&painter, crumb_pos, crumb_galley);
            let title_rect =
                Rect::from_min_size(title_pos, Vec2::new(title_galley.size().x.max(24.0), HEADER_TITLE_LINE));
            let title_response = ui.interact(
                title_rect.expand2(Vec2::new(4.0, 2.0)),
                Id::unique("header-title"),
                Sense::click(),
            );
            title_hit = Some(title_rect.expand2(Vec2::new(4.0, 2.0)));
            let title_galley = if title_response.hovered() {
                header_title_galley(&ctx, title, palette.violet, available_title)
            } else {
                title_galley
            };
            paint_galley(&painter, title_pos, title_galley);
            let rename = title_response.clicked();
            title_response
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(t(self.cfg.language, "Rename (F2)", "重命名（F2）"));
            if rename && let Some(id) = self.view_session.clone() {
                self.open_rename_dialog(&id);
            }
        }

        // Head tools: session menu, workspace overview, right panel. 30 x 30 buttons, 20 px glyphs.
        let panel_icon = if self.workbench.open { "panelCollapse" } else { "panel" };
        let tools: [(&str, &str, bool); 3] = [
            ("header-more", "moreVertical", !self.view_new),
            ("header-workspace", "overview", true),
            ("header-panel", panel_icon, true),
        ];
        let branch_x = tools_left;
        if branch_visible {
            let chip_rect = Rect::from_min_size(
                Pos2::new(branch_x, (header_height - 28.0) * 0.5),
                Vec2::new(branch_width, 28.0),
            );
            let response = self.branch_chip.chip(ui, chip_rect, &ctx, &mut self.icons, palette);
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
        let mut x = if hide_head_tools {
            controls_left - PANEL_TOGGLE_SPACE
        } else {
            tools_left + branch_width + branch_gap
        };
        for (id, icon, enabled) in tools {
            if hide_head_tools && id != "header-panel" {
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
            self.icons
                .paint(&ctx, &painter, icon, centered_square(rect, 20.0), color);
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
                    "header-panel" => {
                        self.workbench.toggle();
                    }
                    _ => {}
                }
            }
            let hint = match id {
                "header-more" => t(self.cfg.language, "Session menu", "对话菜单"),
                "header-workspace" => t(self.cfg.language, "Workspace overview", "工作区概览"),
                "header-panel" => {
                    if self.workbench.open {
                        t(self.cfg.language, "Collapse right panel", "收起右侧面板")
                    } else {
                        t(self.cfg.language, "Expand right panel", "展开右侧面板")
                    }
                }
                _ => t(self.cfg.language, "Right panel", "右侧面板"),
            };
            response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(hint);
            x += 34.0;
        }

        // The window's entire top strip is one title bar. The app records the controls it placed
        // in that strip (menu, title, branch chip, page tools, Workbench selector and the window
        // buttons); `finish_titlebar` subtracts them from the strip. Every remaining square, on
        // either side of the window, is native caption: drag to move, double-click to maximize.
        if let Some(title) = title_hit {
            self.titlebar_exclusions.push(title);
        }
        let caption_scale = ctx.pixels_per_point();
        // While a menu is open, the title bar must behave as client area: its clicks have to
        // reach the menu backdrop so any click on the bar dismisses the menu. The native
        // caption hit-test would otherwise swallow that click and move the window instead.
        let caption_suspended = self.caption_suspended();

        // Window controls use the same 30 x 30 icon button as the panel tools.
        let maximize_icon = if maximized { "restore" } else { "maximize" };
        let controls = [
            ("window-minimize", "minimize"),
            ("window-maximize", maximize_icon),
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
            self.icons
                .paint(&ctx, &painter, icon, centered_square(rect, 20.0), color);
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
            ((maximize_rect.bottom() + 6.0) * caption_scale).round() as i32,
        )));
        // Only the upper half answers `HTMAXBUTTON`; the lower half stays a normal client
        // button so it remains clickable. When the window is already maximized the whole
        // restore button is client area, because Windows does not offer snap layouts there.
        barehand_platform::window::set_maximize_snap_rect((!caption_suspended && !maximized).then_some((
            (maximize_rect.left() * caption_scale).round() as i32,
            (maximize_rect.top() * caption_scale).round() as i32,
            (maximize_rect.right() * caption_scale).round() as i32,
            ((maximize_rect.top() + control_width * 0.5) * caption_scale).round() as i32,
        )));

        // Right-clicking the title area opens the header's own menu. Window controls keep
        // their native left-click behaviour and are deliberately outside this rectangle.
        if ctx.input(|input| input.pointer.secondary_pressed())
            && let Some(position) = ctx.input(|input| input.pointer.latest_pos())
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

    // ---------------------------------------------------------------------------------------------
    // Welcome

    fn welcome_log_geometry(&self, main_rect: Rect) -> (f32, f32) {
        let (left, width, _) = self.welcome_dock_geometry(main_rect);
        (left, width)
    }

    fn welcome_dock_geometry(&self, main_rect: Rect) -> (f32, f32, f32) {
        // #dock pads 32 on both sides, or 14 on narrow windows; its children are max 760.
        let narrow = main_rect.width() <= 760.0;
        let pad = if narrow { 14.0 } else { 32.0 };
        let available = (main_rect.width() - pad * 2.0).max(0.0);
        let width = available.min(760.0);
        let x = main_rect.left() + pad + (available - width) * 0.5;
        (x, width, pad)
    }

    /// The dock width the main page settles at. The sidebar's slide changes the page's visible
    /// width frame by frame; measuring the composer against that animated width makes its
    /// wrapping and height oscillate (a placeholder line briefly wraps and then unwraps).
    fn settled_dock_width(&self, settled_main_width: f32, height: f32) -> f32 {
        self.welcome_dock_geometry(Rect::from_min_size(Pos2::ZERO, Vec2::new(settled_main_width, height)))
            .1
    }

    fn composer_line_height(&self) -> f32 {
        self.cfg.font_size * BODY_LINE
    }

    fn composer_inner_text_width(&self, composer_width: f32) -> f32 {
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
            self.composer_inner_text_width(composer_width),
            self.composer_line_height(),
        )
    }

    fn composer_text_height(&self, ctx: &Context, composer_width: f32, max_height: f32) -> f32 {
        let line_h = self.composer_line_height();
        let max_height = max_height.max(line_h);
        if self.composer.is_empty() {
            if let Some(galley) = self.side_placeholder_galley(ctx, composer_width) {
                return galley.size().y.clamp(line_h, max_height);
            }
            return self
                .composer_placeholder(ctx, composer_width)
                .size()
                .y
                .clamp(line_h, max_height);
        }
        let text_width = self.composer_inner_text_width(composer_width);
        let galley = layout_text(
            ctx,
            &self.composer,
            FontId::new(self.cfg.font_size, reading_family(self.cfg.font)),
            self.palette.ink,
            text_width,
            Some(line_h),
        );
        galley.size().y.clamp(line_h, max_height)
    }

    fn side_placeholder_galley(&self, ctx: &Context, composer_width: f32) -> Option<Arc<egui::Galley>> {
        let (text, tone) = self.current_side_chat()?.display()?;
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
            self.composer_inner_text_width(composer_width),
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
        let running = self.current_side_chat().is_some_and(|chat| chat.is_running());
        let side_key = self.draft_key();
        if max_scroll > 0.0 && !running {
            if ctx
                .input(|input| input.pointer.hover_pos())
                .is_some_and(|pointer| rect.contains(pointer))
            {
                let delta = ctx.input(|input| input.smooth_scroll_delta.y);
                if delta != 0.0 {
                    if let Some(chat) = self.side_chats.get_mut(&side_key) {
                        chat.scroll = (chat.scroll - delta).clamp(0.0, max_scroll);
                    }
                    ctx.input_mut(|input| input.smooth_scroll_delta = Vec2::ZERO);
                }
            }
            if let Some(chat) = self.side_chats.get_mut(&side_key) {
                chat.scroll = chat.scroll.clamp(0.0, max_scroll);
            }
        }
        let offset = if running {
            // Show the latest upstream reasoning or stage summary when it does not fit.
            max_scroll
        } else {
            self.current_side_chat()
                .map(|chat| chat.scroll)
                .unwrap_or(0.0)
                .clamp(0.0, max_scroll)
        };
        painter.with_clip_rect(rect).galley(
            Pos2::new(rect.left(), rect.top() - offset),
            galley,
            Color32::PLACEHOLDER,
        );
        if max_scroll > 0.0 && !running {
            let track = Rect::from_min_size(Pos2::new(rect.right() + 5.0, rect.top()), Vec2::new(3.0, view_height));
            let thumb_height = (view_height / content_height * view_height).clamp(18.0, view_height);
            let thumb_top = track.top() + offset / max_scroll * (track.height() - thumb_height).max(0.0);
            painter.rect_filled(
                Rect::from_min_size(
                    Pos2::new(track.left(), thumb_top),
                    Vec2::new(track.width(), thumb_height),
                ),
                1.5,
                palette.faint,
            );
        }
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
            self.header_height() + if self.view_new { 60.0 } else { 0.0 },
            outbox,
            tray.height,
            self.composer_line_height(),
            expanded,
        );
        ComposerLayout {
            tray,
            tray_height,
            text_height: self.composer_text_height(ctx, width, text_limit),
        }
    }

    /// The composer's box and tray space ease between their measured sizes, so typing a new line
    /// or attaching a file raises the card instead of snapping it. The text itself is rendered at
    /// its final geometry and clipped to the moving viewport; its scroll area therefore never
    /// re-lays out or auto-scrolls because the animation is in progress.
    fn animated_composer(&self, ctx: &Context, layout: &ComposerLayout) -> (f32, f32) {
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

    /// Wrap the pending file chips and image tiles inside the composer's width.
    fn file_chip_small(&self, file: &attachments::PendingFile) -> String {
        match &file.content {
            attachments::PendingFileContent::Text(_) => {
                format!("Contents \u{b7} {}", attachments::file_size_text(file.size))
            }
            attachments::PendingFileContent::Path(_) => {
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
                    Some(extension) => format!(
                        "Local file \u{b7} {} \u{b7} {}",
                        extension.to_ascii_uppercase(),
                        attachments::file_size_text(file.size)
                    ),
                    None => format!("Local file \u{b7} {}", attachments::file_size_text(file.size)),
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
        let inner_width = (width - 28.0 - COMPOSER_SCROLL_GUTTER).max(1.0);
        let name_font = FontId::new(12.5, fonts::regular());
        let small_font = FontId::new(11.0, fonts::regular());
        let gap = 8.0;
        let mut x = 0.0_f32;
        let mut y = 0.0_f32;
        let mut row_height = 0.0_f32;
        for attachment in &self.composer_attachments {
            let (item_width, item_height) = match &attachment.kind {
                attachments::PendingKind::File(file) => {
                    let path = match &file.content {
                        attachments::PendingFileContent::Path(path) => Some(path),
                        attachments::PendingFileContent::Text(_) => None,
                    };
                    let preview = path.and_then(|path| self.file_thumbnails.preview(ctx, path));
                    let small = self.file_chip_small(file);
                    if path.is_some() {
                        let width = TRAY_FILE_CARD_WIDTH.min(inner_width);
                        let height =
                            TRAY_FILE_CARD_CAPTION + if preview.is_some() { TRAY_FILE_CARD_PREVIEW } else { 0.0 };
                        layout.files.push(TrayFileItem {
                            id: attachment.id,
                            rect: Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, height)),
                            name: file.name.clone(),
                            small,
                            card: true,
                            preview,
                        });
                        (width, height)
                    } else {
                        let small_width = line(ctx, &small, small_font.clone(), Color32::BLACK).size().x;
                        let fixed = 10.0 + 16.0 + 6.0 + 6.0 + 6.0 + 20.0 + 4.0;
                        let max_name = (260.0 - fixed - small_width).max(40.0);
                        let name = ellipsize_font(ctx, &file.name, name_font.clone(), max_name);
                        let name_width = line(ctx, &name, name_font.clone(), Color32::BLACK).size().x;
                        let width = (fixed + name_width + small_width).clamp(110.0, 260.0).min(inner_width);
                        layout.files.push(TrayFileItem {
                            id: attachment.id,
                            rect: Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, 32.0)),
                            name,
                            small,
                            card: false,
                            preview: None,
                        });
                        (width, 32.0)
                    }
                }
                attachments::PendingKind::Image(image) => {
                    layout.images.push(TrayImageItem {
                        id: attachment.id,
                        rect: Rect::from_min_size(Pos2::new(x, y), Vec2::new(76.0, 76.0)),
                        texture: image.texture.id(),
                        texture_size: image.texture.size_vec2(),
                    });
                    (76.0, 76.0)
                }
                attachments::PendingKind::Audio(audio) => {
                    let small = format!(
                        "Audio \u{b7} {} \u{b7} {}",
                        audio.extension.to_ascii_uppercase(),
                        attachments::file_size_text(audio.size)
                    );
                    let small_width = line(ctx, &small, small_font.clone(), Color32::BLACK).size().x;
                    let fixed = 10.0 + 16.0 + 6.0 + 6.0 + 6.0 + 20.0 + 4.0;
                    let max_name = (260.0 - fixed - small_width).max(40.0);
                    let name = ellipsize_font(ctx, &audio.name, name_font.clone(), max_name);
                    let name_width = line(ctx, &name, name_font.clone(), Color32::BLACK).size().x;
                    let width = (fixed + name_width + small_width).clamp(110.0, 260.0).min(inner_width);
                    layout.files.push(TrayFileItem {
                        id: attachment.id,
                        rect: Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, 32.0)),
                        name,
                        small,
                        card: false,
                        preview: None,
                    });
                    (width, 32.0)
                }
            };
            if x > 0.0 && x + item_width > inner_width {
                x = 0.0;
                y += row_height + gap;
                row_height = 0.0;
                match &attachment.kind {
                    attachments::PendingKind::Image(_) => {
                        if let Some(item) = layout.images.last_mut() {
                            item.rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(item_width, item_height));
                        }
                    }
                    attachments::PendingKind::Audio(_) | attachments::PendingKind::File(_) => {
                        if let Some(item) = layout.files.last_mut() {
                            item.rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(item_width, item_height));
                        }
                    }
                }
            }
            x += item_width + gap;
            row_height = row_height.max(item_height);
        }
        y += row_height;
        layout.height = y;
        align_tray_file_chips(&mut layout.files, &layout.images);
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
        let (content_x, content_w) = self.welcome_log_geometry(main_rect);
        let center_x = content_x + content_w * 0.5;
        let (dock_x, dock_w, _dock_pad) = self.welcome_dock_geometry(main_rect);

        // Size to the usable pane when the sidebar/workbench consumes the rest of the window.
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
        let measure_dock_w = self.settled_dock_width(settled_width, main_rect.height());
        let composer = self.composer_layout(&ctx, main_rect, measure_dock_w, 0.0);
        let (composer_h, composer_tray) = self.animated_composer(&ctx, &composer);
        let hint_h = 24.0;
        let dock_h = composer_h + hint_h + 18.0;
        let layout = setup_layout(
            main_rect.height() - self.header_height() - dock_h,
            content_w,
            title_line + lede.size().y + note.size().y + tile_gap * (tile_rows - 1.0),
            tile_rows,
        );
        let tile_h = layout.tile_height;
        let tiles_h = tile_h * tile_rows + tile_gap * (tile_rows - 1.0);
        let log_h = layout.height;
        let (body_rect, composer_top) = welcome_regions(main_rect, self.header_height(), log_h, dock_h);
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
                let setup_x = content_x + (content_w - setup_w) * 0.5;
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
        self.draw_composer(ui, dock_x, dock_w, composer_top, composer, composer_h, composer_tray);
        entrance.settle(&ctx, layer, mark, Vec2::new(0.0, motion::RISE_FROM));
        ui.set_opacity(previous_opacity);
    }

    fn draw_welcome_project_chip(&mut self, ui: &mut Ui, chip_top: f32, center_x: f32, content_w: f32) {
        let ctx = ui.ctx().clone();
        let painter = ui.painter().clone();
        let palette = self.palette;
        let language = self.cfg.language;
        let chip_height = 34.5;
        let current = self.pending_project.clone();
        let prefix = if current.is_some() {
            Some(t(language, "Work in", "在以下位置工作"))
        } else {
            None
        };
        let small_font = FontId::new(14.5, fonts::regular());
        let bold_font = FontId::new(14.5, fonts::named(fonts::SEMIBOLD));
        let max_label = (content_w * 0.55).clamp(80.0, 220.0);
        let name = ellipsize_font(
            &ctx,
            current.as_deref().unwrap_or(t(language, "Conversation", "对话")),
            bold_font.clone(),
            max_label,
        );
        let prefix_galley = prefix.map(|prefix| line(&ctx, prefix, small_font, palette.muted));
        let name_galley = line(&ctx, &name, bold_font, palette.ink);
        let pad = 14.0;
        let folder_width = 16.0;
        let gap = 8.0;
        let chevron_width = 13.0;
        let prefix_width = prefix_galley
            .as_ref()
            .map(|galley| galley.size().x + 5.0)
            .unwrap_or(0.0);
        let content_width = pad + folder_width + gap + prefix_width + name_galley.size().x + 8.0 + chevron_width + pad;
        let chip_width = content_width.max(96.0);
        let chip_rect = Rect::from_min_size(
            Pos2::new(center_x - chip_width * 0.5, chip_top),
            Vec2::new(chip_width, chip_height),
        );
        let chip = ui.interact(chip_rect, Id::unique("welcome-project-chip"), Sense::click());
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
            painter.galley(
                barehand_ui::widgets::text_band_centered_top(&galley, x, chip_rect.center().y),
                galley.clone(),
                Color32::PLACEHOLDER,
            );
            x += galley.size().x + 5.0;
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
        let chip_clicked = chip.clicked();
        chip.on_hover_cursor(CursorIcon::PointingHand);
        if chip_clicked {
            if self.welcome_picker.is_some() {
                self.welcome_picker = None;
                self.focus_composer = true;
            } else {
                let mut state = welcome_picker::State::default();
                state.focus = true;
                state.just_opened = true;
                self.welcome_picker = Some(state);
                self.focus_composer = false;
                self.model_picker_open = false;
            }
        }
        let outcome = if self.welcome_picker.is_some() && !self.any_modal() {
            self.refresh_project_availability(&ctx);
            if let Some(state) = self.welcome_picker.as_mut() {
                state.update_catalogue(&self.cfg.projects, self.project_availability.value.as_deref(), language);
                welcome_picker::show(
                    &ctx,
                    chip_rect,
                    &self.cfg.projects,
                    current.as_deref(),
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
                    welcome_picker::Choice::Project(name) => {
                        self.new_conversation_in_project(&name);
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
        let (content_x, content_w) = self.welcome_log_geometry(main_rect);
        let center_x = content_x + content_w * 0.5;
        let (dock_x, dock_w, _) = self.welcome_dock_geometry(main_rect);
        let brand_w = (content_w * 0.7).min(300.0);
        let brand_img_h = brand_w / LOCKUP_ASPECT;
        let brand_box_h = brand_img_h + 5.05;
        let tagline_w = (content_w * 0.9).min(390.0);
        let tagline_img_h = tagline_w / TAGLINE_ASPECT;
        let welcome_h = 24.0 + brand_box_h + 22.0 + tagline_img_h + 22.0 + 34.5;
        let log_h = 20.0 + welcome_h + 24.0;
        let measure_dock_w = self.settled_dock_width(settled_width, main_rect.height());
        let composer = self.composer_layout(&ctx, main_rect, measure_dock_w, 0.0);
        let (composer_h, composer_tray) = self.animated_composer(&ctx, &composer);
        let dock_h = composer_h + 24.0 + 18.0;
        let (body_rect, composer_top) = welcome_regions(main_rect, self.header_height(), log_h, dock_h);
        let painter = ui.painter().with_clip_rect(body_rect.intersect(ui.clip_rect()));
        let (brand, tagline, chip_top) = welcome_art_regions(body_rect, brand_w, tagline_w);
        // Scale the decorative lockups continuously into the space above the project picker. The
        // branch thresholds only decide when a rect exists; these washes fade it in and out over a
        // band before that threshold, so raising the composer never pops the artwork off.
        let art_chip_top = (body_rect.bottom() - 24.0 - 34.5).max(body_rect.top());
        let art_bottom = (art_chip_top - 22.0).max(body_rect.top());
        let art_available = (art_bottom - body_rect.top() - 12.0).max(0.0);
        let full_art_height = brand_w / LOCKUP_ASPECT + 5.05 + 22.0 + tagline_w / TAGLINE_ASPECT;
        let brand_alpha = brand.map_or(0.0, |_| {
            barehand_ui::motion::smoothstep(
                (art_available - full_art_height * 0.72) / (full_art_height * 0.12).max(1.0),
            )
        });
        let tagline_alpha = tagline.map_or(0.0, |_| barehand_ui::motion::smoothstep((art_available - 24.0) / 24.0));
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
        self.draw_composer(ui, dock_x, dock_w, composer_top, composer, composer_h, composer_tray);
        entrance.settle(&ctx, layer, mark, Vec2::new(0.0, motion::RISE_FROM));
        ui.set_opacity(previous_opacity);
    }

    #[allow(clippy::too_many_arguments)]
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

    // ---------------------------------------------------------------------------------------------
    // Composer

    fn draw_session(&mut self, ui: &mut Ui, main_rect: Rect, settled_width: f32) {
        let palette = self.palette;
        let ctx = ui.ctx().clone();
        let height = main_rect.height();
        // The Composer and the log column keep the width they will settle at (so wrapping, caret
        // and scroll position never churn mid-transition) and glide horizontally with main_rect's
        // eased edge. Composer hints and Side Chat notes live inside draw_composer and move with it.
        let measure_dock_w = self.settled_dock_width(settled_width, main_rect.height());
        let (dock_x, dock_w) = session_slide_dock(main_rect, measure_dock_w, self.slide_in_flight);
        let waiting = self
            .view_session
            .as_deref()
            .and_then(|id| self.waiting.get(id))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let outbox_h = if waiting.is_empty() {
            0.0
        } else {
            outbox::height(&ctx, measure_dock_w, waiting, &self.waiting_expanded, self.cfg.language).min(height * 0.30)
        };
        let outbox_gap = if outbox_h > 0.0 { 8.0 } else { 0.0 };
        let composer = self.composer_layout(&ctx, main_rect, measure_dock_w, outbox_h + outbox_gap);
        let (composer_height, composer_tray) = self.animated_composer(&ctx, &composer);
        let dock_h = outbox_h + outbox_gap + composer_height + 24.0 + 18.0;
        let dock_top = main_rect.bottom() - dock_h;
        let dock_rect = Rect::from_min_size(Pos2::new(dock_x, dock_top), Vec2::new(dock_w, dock_h));
        let mut show_back_to_latest = false;
        // The log continues behind the dock; only the composer card and its soft shadow cover
        // it. The extra bottom spacer below keeps the settled view ending above the composer.
        let log_bottom = main_rect.bottom();
        let log_rect = Rect::from_min_max(
            Pos2::new(main_rect.left(), (self.header_height() - HEADER_FADE).max(0.0)),
            Pos2::new(main_rect.right(), log_bottom),
        );
        let mut log_marks = None;
        let mut back_to_latest_remaining = 0.0_f32;
        let mut back_to_latest_viewport = 0.0_f32;
        let flight_id = self
            .view_session
            .as_ref()
            .map(|session_id| Id::unique(("back-to-latest-flight", session_id.as_str())));
        if let Some(session_id) = self.view_session.clone() {
            // Continue independently of TextEdit::changed: a long scan spans
            // many paints after the last keystroke. Never aim at stale rows.
            if self.find.open && refresh_find_snapshot(&mut self.find, &mut self.find_source, &self.view_items) {
                ctx.request_repaint();
            }
            self.cancel_reading_anchors_for_input(&ctx, log_rect, dock_rect, &session_id);
            let reading_active = self.timeline_jump.is_some()
                || self.finish_anchor.is_some()
                || self.find_scroll.is_some()
                || self.find.scroll_to.is_some();
            let images_dir = self
                .store
                .files(&session_id)
                .map(|files| files.images())
                .unwrap_or_default();
            let link_base = self.current_meta().map(|meta| PathBuf::from(&meta.cwd));
            let base_id = Id::unique(("conversation", session_id.as_str()));
            let scroll_to_bottom = self.conversation_scroll_to_bottom;
            let scroll_smooth = self.conversation_scroll_smooth;
            let scroll_override = self.conversation_scroll_override.take();
            let log_layer = ui.layer_id();
            let flight_stage = flight_id.and_then(|id| barehand_ui::motion::departure_progress(&ctx, id));
            let log_mark = barehand_ui::motion::mark(&ctx, log_layer);
            ui.scope_builder(
                egui::UiBuilder::new()
                    // A sidebar or header changing its widget count must not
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
                    let mut content_w_used = 0.0;
                    // A click inside the log may expand a node. Keeping stick-to-bottom on during
                    // that click would consume the new height by scrolling older content up; turn
                    // it off for the click frame so the expanded node pushes what follows down.
                    let pointer_on_log = ctx
                        .input(|input| input.pointer.primary_down() || input.pointer.primary_released())
                        && ctx.input(|input| input.pointer.latest_pos()).is_some_and(|position| {
                            log_rect.contains(position)
                                && !dock_rect.contains(position)
                                && pointer_owns_main_layer(&ctx, position)
                        });
                    // A click inside the log pins its offset for the click frame, so a node that
                    // expands under the pointer cannot be consumed by stick-to-bottom. A drag
                    // (the scrollbar thumb, text selection) must keep its own offset; pinning it
                    // every frame is what made dragging the scrollbar stutter.
                    let pin_offset = pointer_on_log && !ctx.input(|input| input.pointer.is_decidedly_dragging());
                    let mut scroll_area = egui::ScrollArea::vertical()
                        .id_salt(("conversation-log", session_id.as_str()))
                        .scroll_source(conversation_scroll_source(
                            dock_rect,
                            ctx.input(|input| input.pointer.hover_pos()),
                        ))
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                        .stick_to_bottom(!pointer_on_log && !reading_active);
                    if scroll_to_bottom {
                        // An explicit go-to-latest re-arms follow; live rows then stick on their own.
                        scroll_area = scroll_area.rearm_stick_to_end();
                    }
                    if let Some(offset) =
                        scroll_override.or_else(|| pin_offset.then_some(self.conversation_scroll_offset))
                    {
                        scroll_area = scroll_area.vertical_scroll_offset(offset);
                    }
                    let scroll_output = scroll_area.show(ui, |ui| {
                        let viewport = ui.available_width();
                        let column = conversation::log_column(settled_width, viewport);
                        let content_w = column.content_width;
                        content_w_used = content_w;
                        let left = column.left;
                        // 20px log padding plus the 14px the log extends under the header
                        // fade, so unscrolled content keeps its position.
                        ui.add_space(20.0 + HEADER_FADE);
                        ui.horizontal(|ui| {
                            ui.add_space(left);
                            ui.vertical(|ui| {
                                ui.set_width(content_w);
                                let mut open_image = None;
                                let mut rewind_request = None;
                                let mut branch_request = None;
                                let mut retry_request = None;
                                let mut open_file_request = None;
                                let mut open_image_path_request = None;
                                let mut context_request = None;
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
                                let live = self.view_session.as_deref().and_then(|id| self.live.get(id));
                                // A session opens with a breath.
                                ui.multiply_opacity(
                                    barehand_ui::motion::Entrance::swift(base_id.with("arrive")).opacity(&ctx),
                                );
                                conversation::render(
                                    ui,
                                    &self.view_items,
                                    live,
                                    content_w,
                                    main_rect.top() + HEADER_HEIGHT,
                                    palette,
                                    self.cfg.language,
                                    self.cfg.font,
                                    self.cfg.font_size,
                                    self.cfg.density,
                                    &mut self.icons,
                                    base_id,
                                    &mut self.conversation_ui,
                                    &mut self.attachment_images,
                                    &images_dir,
                                    &mut open_image,
                                    &mut rewind_request,
                                    &mut branch_request,
                                    &mut retry_request,
                                    &mut open_file_request,
                                    &mut open_image_path_request,
                                    link_base.as_deref(),
                                    &mut context_request,
                                    find,
                                );
                                if let Some(menu) = context_request {
                                    let ctx = ui.ctx().clone();
                                    self.show_context_menu(&ctx, menu);
                                }
                                self.drive_find_scroll(ui, &session_id, content_w);
                                self.drive_timeline_jump(ui, content_w);
                                if let Some(open) = open_image {
                                    self.image_viewer = Some(image_viewer::ImageViewer::open_session(
                                        &images_dir,
                                        open.images,
                                        open.index,
                                    ));
                                }
                                if let Some(request) = rewind_request {
                                    self.open_rewind(request, &ctx);
                                }
                                if let Some(request) = branch_request {
                                    self.branch_in_new_chat(&ctx, request);
                                }
                                if let Some(request) = retry_request {
                                    let ctx = ui.ctx().clone();
                                    self.retry_turn(request, &ctx);
                                }
                                if let Some(path) = open_image_path_request {
                                    self.image_viewer = Some(image_viewer::ImageViewer::open_path(&path));
                                }
                                if let Some(path) = open_file_request {
                                    self.workbench.open_file(path);
                                    ui.ctx().request_repaint();
                                }
                            });
                        });
                        ui.add_space(dock_h + 32.0);
                        if scroll_to_bottom {
                            if scroll_smooth {
                                ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                            } else {
                                ui.scroll_to_cursor_animation(
                                    Some(egui::Align::BOTTOM),
                                    egui::style::ScrollAnimation::none(),
                                );
                            }
                        }
                    });
                    let inner = scroll_output.inner_rect;
                    self.conversation_viewport = Some(inner);
                    let offset = scroll_output.state.clamped_offset().y;
                    // `item_tops` and `reply.top()` were recorded while laying out at
                    // `layout_offset`. Pair them with that exact offset, never with the
                    // post-wheel or clamped offset, and never move the anchor to a width-reflow
                    // target while the log is rubber-banding past an edge.
                    let layout_offset = scroll_output.layout_offset.y;
                    let overscrolled = scroll_output.state.overscroll().y.abs() > 0.01;
                    let latest_offset = (scroll_output.content_size.y - inner.height()).max(0.0);
                    back_to_latest_viewport = inner.height();
                    back_to_latest_remaining = (latest_offset - offset).max(0.0);
                    if let Some(target) = self.conversation_ui.settle_viewport_reflow(
                        &ctx,
                        content_w_used,
                        layout_offset,
                        inner.top(),
                        scroll_output.state.is_stuck_to_end().y || overscrolled,
                        scroll_output.state.user_scrolled(),
                    ) {
                        // The reflow pass is discarded and replayed at this offset, so the reader's
                        // row never moves on screen.
                        self.conversation_scroll_override = Some(target);
                    }
                    if !overscrolled {
                        self.resolve_finish_anchor(&ctx, layout_offset);
                    }
                    let rail_bottom = (main_rect.top() + dock_top - 10.0).min(inner.bottom());
                    if self.view_items.len() >= 2 && rail_bottom > inner.top() + 24.0 {
                        let gutter = Rect::from_min_max(
                            Pos2::new(log_rect.left(), inner.top()),
                            Pos2::new(log_rect.left() + timeline::GUTTER, rail_bottom),
                        );
                        let ticks = self.timeline_cache.prepare(&self.view_items, gutter.height());
                        if let Some(index) = timeline::draw(ui, gutter, ticks, palette, self.cfg.language, base_id) {
                            self.finish_anchor = None;
                            self.conversation_scroll_override = None;
                            self.find_scroll = None;
                            self.timeline_jump = Some(TimelineJump {
                                session: session_id.clone(),
                                index,
                                started: Instant::now(),
                                settled_frames: 0,
                            });
                            ui.ctx().request_repaint();
                        }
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
            self.conversation_scroll_smooth = true;
            let log_end = barehand_ui::motion::mark(&ctx, log_layer);
            log_marks = Some((log_layer, log_mark..log_end));
            if let Some(stage) = flight_stage
                && stage.leaving >= 1.0
            {
                barehand_ui::motion::transform_since(
                    &ctx,
                    log_layer,
                    log_mark,
                    egui::emath::TSTransform::from_translation(Vec2::new(
                        0.0,
                        barehand_ui::motion::RISE_FROM * (1.0 - stage.arriving),
                    )),
                );
            }
            if let Some(id) = flight_id {
                barehand_ui::motion::paint_departure(&ctx, id, log_layer);
            }
            if self.find.open {
                let width = (log_rect.width() - 32.0).clamp(0.0, 388.0);
                let top_left = Pos2::new(log_rect.right() - 16.0 - width, main_rect.top() + HEADER_HEIGHT + 6.0);
                self.draw_find_bar(&ctx, top_left, width, palette);
            }
            if outbox_h > 0.0 {
                let rect = Rect::from_min_size(Pos2::new(dock_x, dock_top), Vec2::new(dock_w, outbox_h));
                let waiting = self.waiting.get(&session_id).map(Vec::as_slice).unwrap_or(&[]);
                let action = outbox::draw(
                    ui,
                    &ctx,
                    rect,
                    &session_id,
                    waiting,
                    &self.waiting_expanded,
                    &mut self.icons,
                    palette,
                    self.cfg.language,
                    &images_dir,
                    &mut self.attachment_images,
                );
                match action {
                    outbox::OutboxAction::Toggle(id) => {
                        if !self.waiting_expanded.remove(&id) {
                            self.waiting_expanded.insert(id);
                        }
                    }
                    outbox::OutboxAction::TakeBack(id) => {
                        self.take_back_waiting(&session_id, id, &ctx);
                    }
                    outbox::OutboxAction::SendNow(id) => {
                        self.send_waiting_now(&session_id, id, &ctx);
                    }
                    outbox::OutboxAction::None => {}
                }
            }
        }
        // The conversation can scroll into the last few pixels of the header. A short page
        // gradient there hides it gradually instead of ending the log at a hard line.
        let header_bottom = self.header_height();
        for step in 0..HEADER_FADE as usize {
            let fraction = 1.0 - step as f32 / (HEADER_FADE - 1.0).max(1.0);
            let alpha = (fraction * 255.0).round() as u8;
            ui.painter().rect_filled(
                Rect::from_min_size(
                    Pos2::new(main_rect.left(), header_bottom - HEADER_FADE + step as f32),
                    Vec2::new(main_rect.width(), 1.0),
                ),
                0.0,
                Color32::from_rgba_unmultiplied(palette.bg.r(), palette.bg.g(), palette.bg.b(), alpha),
            );
        }
        self.draw_composer(
            ui,
            dock_x,
            dock_w,
            dock_top + outbox_h + outbox_gap,
            composer,
            composer_height,
            composer_tray,
        );
        self.toast_back_latest_top =
            show_back_to_latest.then(|| (dock_top - 10.0 - 31.0).max(self.header_height() + 4.0));
        if show_back_to_latest {
            let label = t(self.cfg.language, "Back to latest ↓", "回到最新 ↓");
            let galley = layout_text(
                &ctx,
                label,
                FontId::new(12.5, fonts::regular()),
                Color32::PLACEHOLDER,
                f32::INFINITY,
                Some(18.5),
            );
            let chip = Vec2::new((galley.size().x + 24.0).max(96.0), 31.0);
            let rect = Rect::from_min_size(
                Pos2::new(
                    dock_x + dock_w * 0.5 - chip.x * 0.5,
                    (dock_top - 10.0 - chip.y).max(self.header_height() + 4.0),
                ),
                chip,
            );
            let response = ui
                .interact(rect, Id::unique("back-to-latest-chip"), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let arrival = barehand_ui::motion::Entrance::swift(Id::unique("back-to-latest"));
            let layer = ui.layer_id();
            let mark = barehand_ui::motion::mark(&ctx, layer);
            let mut painter = ui.painter().clone();
            painter.multiply_opacity(arrival.opacity(&ctx));
            // `motion::hover` applies the shared smoothstep curve, so the tint, text and
            // lift ease in and out instead of snapping. The hit rectangle stays fixed while
            // the painted pill moves by at most a point.
            let hover = barehand_ui::motion::hover(&ctx, response.id.with("hover"), response.hovered());
            let press =
                barehand_ui::motion::hover(&ctx, response.id.with("press"), response.is_pointer_button_down_on());
            let emphasis = hover.max(press);
            let lift = press - hover;
            let painted = rect.translate(Vec2::new(0.0, lift));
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
                    7.0 + spread,
                    Color32::from_black_alpha(alpha),
                );
            }
            let fill = palette.raised_state(hover, press);
            painter.rect_filled(painted, 7.0, fill);
            painter.rect_stroke(painted, 7.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            painter.galley(
                Pos2::new(
                    painted.center().x - galley.size().x * 0.5,
                    barehand_ui::widgets::text_band_centered_top(&galley, 0.0, painted.center().y).y,
                ),
                galley,
                palette.soft.lerp_to_gamma(palette.ink, emphasis),
            );
            arrival.settle(&ctx, layer, mark, Vec2::new(0.0, barehand_ui::motion::RISE_FROM));
            let end = barehand_ui::motion::mark(&ctx, layer);
            barehand_ui::motion::remember_slide(
                &ctx,
                Id::unique("back-to-latest-presence"),
                layer,
                mark..end,
                Vec2::new(0.0, barehand_ui::motion::RISE_FROM),
                barehand_ui::motion::ENTER_SECONDS,
            );
            if response.clicked() {
                let animate = barehand_ui::motion::enabled(&ctx);
                let far = back_to_latest_is_a_flight(back_to_latest_remaining, back_to_latest_viewport);
                let flight = animate
                    && far
                    && log_marks.as_ref().is_some_and(|(layer, range)| {
                        flight_id.is_some_and(|key| {
                            barehand_ui::motion::remember_departure(
                                &ctx,
                                key,
                                *layer,
                                range.clone(),
                                log_rect,
                                palette.bg,
                                Vec2::new(0.0, barehand_ui::motion::SINK_TO),
                            )
                        })
                    });
                self.scroll_conversation_to_latest(!flight && animate);
                ctx.request_repaint();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_composer(
        &mut self,
        ui: &mut Ui,
        x: f32,
        width: f32,
        top: f32,
        layout: ComposerLayout,
        card_height: f32,
        tray_space: f32,
    ) {
        let palette = self.palette;
        let language = self.cfg.language;
        let ctx = ui.ctx().clone();
        let painter = ui.painter().clone();
        let text_width = self.composer_inner_text_width(width);
        let running = self.current_running();
        let modal_open = self.any_modal();
        let drop_highlight = composer_drop_highlight(self.file_drag_active, modal_open);
        if modal_open {
            self.model_picker_open = false;
        }
        if !self.model_picker_open {
            self.pending_picker_model = None;
        }
        let composer_focused = !modal_open
            && !self.model_picker_open
            && ctx.memory(|memory| memory.has_focus(Id::unique("composer-input")));
        let slash_active = self.slash.is_active() && composer_focused;
        let mention_active = !slash_active && self.mention.is_active() && composer_focused;
        if slash_active {
            let tab = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Tab));
            let enter = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            let up = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
            let down = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
            let escape = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if escape {
                self.slash.dismiss();
            } else if up {
                self.slash.move_selection(-1);
            } else if down {
                self.slash.move_selection(1);
            } else if tab || enter {
                self.accept_slash(&ctx, None);
            }
        } else if mention_active {
            let tab = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Tab));
            let enter = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            let up = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
            let down = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
            let escape = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if escape {
                self.mention.dismiss();
            } else if up {
                self.mention.move_selection(-1);
            } else if down {
                self.mention.move_selection(1);
            } else if tab || enter {
                self.accept_mention(&ctx, None);
            }
        }
        let text_height = layout.text_height;
        let card_rect = Rect::from_min_size(Pos2::new(x, top), Vec2::new(width, card_height));
        self.composer_card_top = Some(card_rect.top());
        self.toast_dock_rect = Some(Rect::from_min_max(
            Pos2::new(x, card_rect.top()),
            Pos2::new(x + width, card_rect.bottom() + 40.0),
        ));
        // The control bar rides the card's bottom edge while the text viewport grows upward. During
        // the height animation the session viewport is clipped at this line, so its own scroll area
        // never sees a temporarily shorter viewport and never scrolls the caret.
        let bar_top = card_rect.bottom() - 39.0;
        // Only the strip below the card (the hint line) sits on a solid backdrop. Its top edge
        // is raised by the card radius: the rounded bottom corners leave small transparent
        // wedges that would otherwise leak log glyphs.
        let blocker_raise = 18.0;
        painter.rect_filled(
            Rect::from_min_size(
                Pos2::new(x, card_rect.bottom() - blocker_raise),
                Vec2::new(width, blocker_raise + 42.0),
            ),
            0.0,
            palette.bg,
        );
        let focus = motion::toggle(&ctx, Id::unique("composer-focus"), composer_focused);
        painter.add(composer_shadow(card_rect, focus));
        let mut submit = false;
        let mut stop = false;
        if running && !modal_open && !self.model_picker_open && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            stop = true;
        }

        painter.rect_filled(
            card_rect,
            16.0,
            if drop_highlight {
                mix(palette.raised, palette.violet, 0.10)
            } else {
                palette.raised
            },
        );
        if drop_highlight {
            painter.rect_stroke(
                card_rect.expand(2.0),
                18.0,
                Stroke::new(3.0, with_alpha(palette.violet, 0.20)),
                StrokeKind::Outside,
            );
        }

        let input_id = Id::unique("composer-input");
        if self.focus_composer && !self.any_modal() {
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
            let (removed, open_image) = egui::ScrollArea::vertical()
                .id_salt(("composer-attachments", self.draft_key()))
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
                })
                .inner;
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
            let side = self.side_placeholder_galley(&ctx, width);
            if let Some(galley) = side {
                self.paint_side_placeholder(&ctx, &painter, galley, text_rect, palette);
            } else {
                let placeholder = self.composer_placeholder(&ctx, width);
                let clip = Rect::from_min_size(text_rect.min, Vec2::new(text_width, text_height));
                paint_galley(
                    &painter.with_clip_rect(clip.intersect(ui.clip_rect())),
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
        if !modal_open && ctx.memory(|memory| memory.has_focus(input_id)) {
            ctx.input(|input| {
                if input.key_pressed(egui::Key::Enter) {
                    if input.modifiers.shift {
                        // New line.
                    } else if input.modifiers.command && !input.modifiers.alt {
                        if side_running_here && side_input_empty {
                            side_stop = true;
                        } else {
                            side_send = true;
                        }
                    } else if !input.modifiers.alt {
                        enter_send = true;
                    }
                }
            });
            if enter_send || side_send || side_stop {
                ctx.input_mut(|input| {
                    input.events.retain(|event| {
                        !matches!(
                            event,
                            egui::Event::Key {
                                key: egui::Key::Enter,
                                pressed: true,
                                ..
                            }
                        )
                    });
                });
            }
        }

        // Sent history: Up at the start of a draft, or on the first line of a recalled message,
        // walks older; Down on the last line walks newer and finally restores the draft.
        if self.history_nav.as_ref().is_some_and(|nav| self.composer != nav.shown) {
            self.history_nav = None;
        }
        if !modal_open && ctx.memory(|memory| memory.has_focus(input_id)) {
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
                            let chars = self.composer.chars().count();
                            let mut state = egui::text_edit::TextEditState::load(&ctx, input_id).unwrap_or_default();
                            state
                                .cursor
                                .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(chars))));
                            state.store(&ctx, input_id);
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

        let response = composer_editor(
            ui,
            text_rect,
            input_id,
            &self.draft_key(),
            &mut self.composer,
            FontId::new(self.cfg.font_size, reading_family(self.cfg.font)),
            palette.ink,
            line_h,
            bar_top,
        )
        .inner
        .response
        .response;
        if response.changed() {
            ctx.request_repaint();
        }
        if !modal_open
            && ctx.input(|input| input.pointer.secondary_pressed())
            && let Some(position) = ctx.input(|input| input.pointer.latest_pos())
            && text_rect.contains(position)
        {
            self.open_composer_context(&ctx, position);
        }
        let has_focus = response.has_focus();
        let caret = if has_focus {
            egui::text_edit::TextEditState::load(&ctx, input_id)
                .and_then(|state| state.cursor.char_range())
                .filter(|range| range.primary.index == range.secondary.index)
                .map(|range| range.primary.index.0)
        } else {
            None
        };
        let popup_focus = has_focus && !modal_open && !self.model_picker_open;
        let cwd = (popup_focus && self.composer.contains('@'))
            .then(|| self.current_working_directory())
            .flatten();
        let commands = self.user_commands.value.as_deref().map_or(&[][..], Vec::as_slice);
        self.slash.refresh(&self.composer, caret, popup_focus, commands);
        self.mention.refresh(
            &ctx,
            &self.composer,
            caret,
            popup_focus,
            cwd.as_deref(),
            &self.cfg.completion_folders,
        );
        if self.slash.is_active() {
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

        // Card border, focused on the faint color as the stylesheet specifies.
        painter.rect_stroke(
            card_rect,
            16.0,
            Stroke::new(
                if drop_highlight { 1.5 } else { 1.0 },
                if drop_highlight {
                    palette.violet
                } else {
                    palette.hair.lerp_to_gamma(palette.edge, focus)
                },
            ),
            StrokeKind::Inside,
        );

        // Bottom bar: attach, spacing, send.
        let bar_height = 30.0;
        let attach_rect = Rect::from_min_size(
            Pos2::new(card_rect.left() + 1.0 + 16.0 - 8.0, bar_top + 1.0),
            Vec2::new(28.0, 28.0),
        );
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

        let mut chip_present = false;
        let chip_budget = (send_rect.left() - attach_rect.right() - 12.0).max(0.0);
        if chip_budget >= 32.0 {
            let chip = self.current_model().map(|choice| {
                let effort = self.effort_for_choice(Some(&choice));
                let efforts = self.connection_efforts_for(&choice.reference.provider, &choice.model);
                let initial = self
                    .connections
                    .get(choice.connection_index)
                    .and_then(|connection| connection.service.name.chars().next())
                    .or_else(|| choice.reference.provider.chars().next())
                    .map(|letter| letter.to_uppercase().collect::<String>())
                    .unwrap_or_default();
                ChipInfo {
                    provider: choice.reference.provider,
                    model: choice.reference.model,
                    label: if choice.model.label.trim().is_empty() {
                        choice.model.id
                    } else {
                        choice.model.label
                    },
                    efforts,
                    effort,
                    initial,
                }
            });
            if let Some(chip) = chip {
                chip_present = true;
                let model_font = FontId::new(12.5, fonts::regular());
                let compact = chip_budget < 100.0;
                let picker_open = self.model_picker_open;
                let hide_text = t(language, "Hide", "隐藏");
                let effort_text = chip
                    .effort
                    .as_ref()
                    .filter(|_| !chip.efforts.is_empty() && chip_budget > 220.0)
                    .map(|effort| effort_label(effort, &chip.efforts));
                let effort_galley = effort_text
                    .as_ref()
                    .map(|effort| line(&ctx, effort, model_font.clone(), Color32::PLACEHOLDER));
                let hide_galley = (!compact).then(|| line(&ctx, hide_text, model_font.clone(), Color32::PLACEHOLDER));
                // The tail reserves one stable slot for both labels, so the effort can become
                // `Hide` in place without moving the name, the mark or the chevron.
                let tail_width = effort_galley
                    .as_ref()
                    .map(|galley| galley.size().x)
                    .unwrap_or(0.0)
                    .max(hide_galley.as_ref().map(|galley| galley.size().x).unwrap_or(0.0));
                let tail = if compact { 0.0 } else { tail_width + 5.0 + 19.0 };
                let fixed = 18.0 + 14.0 + 6.0 + tail;
                let available_name = (chip_budget.min(width * 0.78) - fixed).max(0.0);
                let name_galley = (!compact).then(|| {
                    widgets::truncated_line(
                        &ctx,
                        &chip.label,
                        model_font.clone(),
                        Color32::PLACEHOLDER,
                        available_name,
                    )
                });
                let name_width = name_galley.as_ref().map_or(0.0, |galley| galley.size().x);
                let total = if compact {
                    32.0
                } else {
                    (fixed + name_width).min(chip_budget)
                };
                let chip_rect = Rect::from_min_size(
                    Pos2::new(send_rect.left() - 6.0 - total, bar_top + 1.0),
                    Vec2::new(total, 28.0),
                );
                // While the picker is open the mark and name fall away, so the chip's interactive
                // area shrinks to the still-present tail. The vacated rectangle is inert; the
                // popup's outside-click handling below still closes from anywhere beyond the
                // full chip.
                let text_x = chip_rect.left() + 29.0;
                let tail_x = text_x + name_width + 5.0;
                let active_rect = model_chip_hit_rect(chip_rect, tail_x, compact, picker_open);
                let chip_response = ui
                    .interact(active_rect, Id::unique("composer-model-chip"), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(if picker_open {
                        hide_text.to_owned()
                    } else {
                        match chip.effort.as_deref() {
                            Some(effort) => format!("{} · {}", chip.label, effort),
                            None => chip.label.clone(),
                        }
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
                // Hover is a tinted highlight rather than a rounded hover plate.
                if chip_response.has_focus() {
                    let radius = barehand_ui::theme::control_radius(active_rect.height());
                    painter.rect_stroke(
                        active_rect.expand(2.0),
                        radius + 2.0,
                        Stroke::new(1.5, palette.accent),
                        StrokeKind::Inside,
                    );
                }
                if chip_response.clicked() && !modal_open {
                    if self.model_picker_open {
                        self.commit_pending_picker_model();
                        self.model_picker_open = false;
                        self.focus_composer = true;
                    } else {
                        self.pending_picker_model = None;
                        self.model_picker_open = true;
                        self.model_search.clear();
                        self.model_search_focus = true;
                        self.refresh_auth_models(false);
                    }
                }
                let chip_open = motion::fraction_with(
                    &ctx,
                    Id::unique("composer-model-chip-open"),
                    if self.model_picker_open { 1.0 } else { 0.0 },
                    MODEL_CHIP_ANIM_SECONDS,
                );
                let fall = (card_rect.bottom() - chip_rect.top() + 30.0).max(36.0);
                let (icon_drop, name_drop, name_swing) = if compact {
                    (0.0, 0.0, 0.0)
                } else {
                    (
                        fall * model_chip_drop(chip_open, MODEL_CHIP_ICON_START, 2.0),
                        fall * model_chip_drop(chip_open, MODEL_CHIP_NAME_START, 2.3),
                        model_chip_swing(chip_open, MODEL_CHIP_NAME_START, -4.0),
                    )
                };
                // The content falls inside the composer and is clipped by its bottom edge; the
                // button stays as the anchor for the open picker and the chevron remains visible.
                let content_clip = Rect::from_min_max(
                    Pos2::new(chip_rect.left(), chip_rect.top()),
                    Pos2::new(chip_rect.right(), card_rect.bottom()),
                )
                .intersect(ui.clip_rect());
                let falling_painter = painter.with_clip_rect(content_clip);
                let mark_rect = Rect::from_center_size(
                    Pos2::new(chip_rect.left() + 9.0 + 7.0, chip_rect.center().y + icon_drop),
                    Vec2::splat(14.0),
                );
                let mark = model_picker::model_mark(&chip.model, &chip.label)
                    .map(|mark| (mark, name_color))
                    .or_else(|| service_mark(&chip.provider, &palette).map(|(mark, _)| (mark, name_color)));
                if let Some((mark, color)) = mark {
                    self.icons.paint_mark(&ctx, &falling_painter, mark, mark_rect, color);
                } else {
                    falling_painter.circle_filled(mark_rect.center(), 7.0, palette.fill_strong);
                    let letter = line(
                        &ctx,
                        &chip.initial,
                        FontId::new(9.0, fonts::named(fonts::SEMIBOLD)),
                        name_color,
                    );
                    falling_painter.galley(
                        Pos2::new(
                            mark_rect.center().x - letter.size().x * 0.5,
                            mark_rect.center().y - letter.size().y * 0.5,
                        ),
                        letter,
                        Color32::PLACEHOLDER,
                    );
                }
                if !compact {
                    let words_right = chip_rect.right() - 28.0;
                    let clip = Rect::from_min_max(
                        Pos2::new(text_x, chip_rect.top()),
                        Pos2::new(words_right, card_rect.bottom()),
                    );
                    let text_painter = painter.with_clip_rect(clip.intersect(ui.clip_rect()));
                    if let Some(galley) = name_galley.as_ref() {
                        text_painter.galley_with_override_text_color(
                            widgets::midline_centered_top(
                                galley,
                                text_x + name_swing,
                                chip_rect.center().y + name_drop,
                            ),
                            galley.clone(),
                            name_color,
                        );
                    }
                    let tail_label = model_chip_tail_label(picker_open, effort_text.as_deref(), hide_text);
                    let tail_galley = if tail_label.is_empty() {
                        None
                    } else if picker_open {
                        hide_galley.as_ref()
                    } else {
                        effort_galley.as_ref()
                    };
                    if let Some(galley) = tail_galley {
                        text_painter.galley_with_override_text_color(
                            widgets::midline_centered_top(galley, tail_x, chip_rect.center().y),
                            galley.clone(),
                            tail_color,
                        );
                    }
                    self.icons.paint_rotated(
                        &ctx,
                        &painter,
                        "up",
                        Rect::from_center_size(
                            Pos2::new(chip_rect.right() - 16.0, chip_rect.center().y),
                            Vec2::splat(14.0),
                        ),
                        chevron_color,
                        model_chip_chevron(chip_open),
                    );
                }
                if self.model_picker_open && !modal_open {
                    let mut picker_open = self.model_picker_open;
                    let mut search = std::mem::take(&mut self.model_search);
                    let mut focus_search = std::mem::take(&mut self.model_search_focus);
                    let models = self.picker_catalogue.take().unwrap_or_else(|| self.picker_models());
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
                            (
                                chip.provider.as_str(),
                                chip.model.as_str(),
                                chip.efforts.as_slice(),
                                chip.effort.as_deref(),
                            )
                        };
                    let favorites = &self.ui_state.favorite_models;
                    let recent = &self.ui_state.recent_models;
                    let list_max = ((chip_rect.top() - 16.0) - 130.0).clamp(120.0, 340.0);
                    let mut choice = None;
                    let frame = egui::Frame::popup(ui.style())
                        .fill(palette.raised)
                        .stroke(Stroke::new(1.0, palette.hair))
                        .corner_radius(10.0)
                        .inner_margin(egui::Margin::same(6));
                    let popup = egui::Popup::new(chip_response.id.with("popup"), ctx.clone(), chip_rect, ui.layer_id())
                        .anchor_widget(chip_response.id)
                        .align(egui::RectAlign::TOP_END)
                        .gap(6.0)
                        // The chip owns outside-click because the icon/name area is inert while
                        // open; the popup itself should not treat a click there as dismissal.
                        .close_behavior(egui::PopupCloseBehavior::IgnoreClicks)
                        .open_bool(&mut picker_open)
                        .width((ctx.content_rect().width() - 28.0).clamp(0.0, 340.0))
                        .frame(frame)
                        .layout(egui::Layout::top_down(egui::Align::Min))
                        .show(|ui| {
                            choice = model_picker::show(
                                ui,
                                palette,
                                &mut self.icons,
                                &models,
                                favorites,
                                recent,
                                true,
                                Some((current_provider, current_model)),
                                offered_efforts,
                                current_effort,
                                &mut search,
                                &mut focus_search,
                                list_max,
                            );
                        });
                    let popup_rect = popup.map(|shown| shown.response.rect);
                    self.model_search = search;
                    self.model_search_focus = focus_search;
                    let made_choice = choice.is_some();
                    if let Some(choice) = choice {
                        self.apply_picker_choice(choice, &models);
                    }
                    if made_choice {
                        // A picker selection stages a value; it never doubles as the close gesture.
                        picker_open = true;
                    }
                    if picker_open
                        && !chip_response.clicked()
                        && ctx.input(|input| input.pointer.any_click())
                        && let Some(position) = ctx.input(|input| input.pointer.interact_pos())
                        && !popup_rect.is_some_and(|rect| rect.contains(position))
                        && !chip_rect.contains(position)
                    {
                        picker_open = false;
                    }
                    self.model_picker_open = picker_open;
                    if picker_open {
                        self.picker_catalogue = Some(models);
                    } else {
                        self.commit_pending_picker_model();
                        self.focus_composer = true;
                    }
                }
            }
        }
        if !chip_present {
            self.model_picker_open = false;
            self.pending_picker_model = None;
        }
        if !self.model_picker_open {
            self.picker_catalogue = None;
        }

        let empty = self.composer.trim().is_empty() && self.composer_attachments.is_empty();
        let importing = self.imports.pending(self.draft_id());
        let can_send = running || (!empty && !importing);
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
        if can_send && send.has_focus() {
            painter.rect_stroke(
                send_rect.expand(2.0),
                radius + 2.0,
                Stroke::new(1.5, palette.accent),
                StrokeKind::Inside,
            );
        }
        let send_icon = centered_square(send_rect, 16.0);
        if running {
            // FreeHand's `.round.stop svg.i`: a solid stop, not an outlined box, at the heavier
            // stop weight. The kind of glyph changes with the state, so its paint does too.
            self.icons.paint_styled(
                &ctx,
                &painter,
                "stop",
                send_icon,
                ink,
                GlyphStyle {
                    weight: Some(2.2),
                    fill: true,
                },
            );
        } else if importing {
            egui::Spinner::new().color(palette.ink).paint_at(ui, send_icon);
            send.clone()
                .on_hover_text(t(language, "Preparing attachments…", "正在准备附件…"));
        } else {
            self.icons.paint(&ctx, &painter, "send", send_icon, ink);
        }
        if can_send {
            if send.clicked() {
                if running {
                    stop = true;
                } else {
                    submit = true;
                }
            }
            send.on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(if running {
                    t(language, "Stop the turn (Esc)", "停止本轮（Esc）")
                } else {
                    t(language, "Send (Enter)", "发送（Enter）")
                });
        }

        if enter_send {
            submit = true;
        }

        if !modal_open
            && !self.model_picker_open
            && ctx.input(|input| input.pointer.secondary_pressed())
            && let Some(position) = ctx.input(|input| input.pointer.latest_pos())
            && card_rect.contains(position)
            && !text_rect.contains(position)
        {
            self.open_composer_context(&ctx, position);
        }

        // Hint below the card.
        let hint_top = card_rect.bottom() + 6.0;
        let hint_side_running = self.current_side_chat().is_some_and(|chat| chat.is_running());
        let hint_side_empty = self.composer.trim().is_empty();
        let full = composer_hint_parts(language, running, hint_side_running, hint_side_empty, false);
        let full_width = hint_parts_width(&ctx, &full, palette);
        let parts = if full_width > card_rect.width() - 12.0 {
            composer_hint_parts(language, running, hint_side_running, hint_side_empty, true)
        } else {
            full
        };
        paint_hint_parts(
            &ctx,
            &painter.with_clip_rect(
                Rect::from_min_max(
                    Pos2::new(card_rect.left(), hint_top),
                    Pos2::new(card_rect.right(), hint_top + 24.0),
                )
                .intersect(ui.clip_rect()),
            ),
            Pos2::new(card_rect.left() + 6.0, hint_top),
            &parts,
            palette,
        );

        if modal_open {
            // The settings sheet owns the keyboard and pointer while it is open.
        } else if stop {
            self.stop_current();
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
    let name_font = FontId::new(12.5, fonts::regular());
    let small_font = FontId::new(11.0, fonts::regular());
    for item in &tray.files {
        let rect = item.rect.translate(origin.to_vec2());
        if !ui.is_rect_visible(rect) {
            continue;
        }
        let remove_rect;
        if item.card {
            painter.rect_filled(rect, 12.0, palette.raised);
            let mut caption_top = rect.top();
            if let Some((texture, texture_size)) = item.preview {
                let preview_height = (rect.height() - TRAY_FILE_CARD_CAPTION).max(0.0);
                if preview_height > 0.0 {
                    let preview_rect = Rect::from_min_size(rect.min, Vec2::new(rect.width(), preview_height));
                    let corners = egui::CornerRadius {
                        nw: 12,
                        ne: 12,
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
            let info_width = (remove_rect.left() - 9.0 - name_x).max(20.0);
            let name = ellipsize_font(ctx, &item.name, name_font.clone(), info_width);
            let name = line(ctx, &name, name_font.clone(), palette.ink);
            let name_height = name.size().y;
            let meta = ellipsize_font(ctx, &item.small, small_font.clone(), info_width);
            let meta = line(ctx, &meta, small_font.clone(), palette.muted);
            let total = name_height + 3.0 + meta.size().y;
            let top = caption.center().y - total * 0.5;
            painter.galley(Pos2::new(name_x, top), name, Color32::PLACEHOLDER);
            painter.galley(Pos2::new(name_x, top + name_height + 3.0), meta, Color32::PLACEHOLDER);
            painter.rect_stroke(rect, 12.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
        } else {
            painter.rect_filled(rect, 8.0, palette.side);
            painter.rect_stroke(rect, 8.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let icon_rect =
                Rect::from_center_size(Pos2::new(rect.left() + 10.0 + 8.0, rect.center().y), Vec2::splat(16.0));
            icons.paint(ctx, painter, "file", icon_rect, palette.muted);
            let name_x = rect.left() + 10.0 + 16.0 + 6.0;
            let name = line(ctx, &item.name, name_font.clone(), palette.soft);
            painter.galley(
                barehand_ui::widgets::text_band_centered_top(&name, name_x, rect.center().y),
                name.clone(),
                Color32::PLACEHOLDER,
            );
            let small = line(ctx, &item.small, small_font.clone(), palette.muted);
            painter.galley(
                barehand_ui::widgets::text_band_centered_top(&small, name_x + name.size().x + 6.0, rect.center().y),
                small,
                Color32::PLACEHOLDER,
            );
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
        if remove.hovered() {
            painter.rect_filled(remove_rect, if item.card { 6.0 } else { 5.0 }, palette.hover);
        }
        icons.paint(
            ctx,
            painter,
            "close",
            centered_square(remove_rect, if item.card { 13.0 } else { 12.0 }),
            if remove.hovered() { palette.ink } else { palette.muted },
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
        painter.rect_filled(rect, 10.0, palette.side);
        painter.rect_stroke(rect, 10.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
        if item.texture_size.x > 0.0 && item.texture_size.y > 0.0 {
            let inner = rect.shrink(5.0);
            let scale = (inner.width() / item.texture_size.x).min(inner.height() / item.texture_size.y);
            let fit = Rect::from_center_size(inner.center(), item.texture_size * scale);
            let shape = egui::epaint::RectShape::filled(fit, 6.0, Color32::WHITE)
                .with_texture(item.texture, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)));
            painter.add(shape);
        }
        let remove_rect = Rect::from_min_size(
            Pos2::new(rect.right() - 3.0 - 20.0, rect.top() + 3.0),
            Vec2::splat(20.0),
        );
        let remove = ui
            .interact(
                remove_rect,
                Id::unique(("attachment-image-remove", item.id)),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);
        painter.rect_filled(remove_rect, 6.0, palette.raised);
        painter.rect_stroke(
            remove_rect,
            6.0,
            Stroke::new(1.0, if remove.hovered() { palette.faint } else { palette.hair }),
            StrokeKind::Inside,
        );
        icons.paint(
            ctx,
            painter,
            "close",
            centered_square(remove_rect, 12.0),
            if remove.hovered() { palette.ink } else { palette.muted },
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

/// Air between a key chip and the words around it, so a chip never reads as part of a word.
const HINT_CHIP_GAP: f32 = 5.0;

struct HintPart {
    text: String,
    code: bool,
}

fn hint_text(text: impl Into<String>) -> HintPart {
    HintPart {
        text: text.into(),
        code: false,
    }
}

fn hint_key(text: impl Into<String>) -> HintPart {
    HintPart {
        text: text.into(),
        code: true,
    }
}

fn composer_hint_parts(
    language: Language,
    running: bool,
    side_running: bool,
    side_empty: bool,
    short: bool,
) -> Vec<HintPart> {
    let separator = || hint_text("·");
    if short {
        return if running {
            vec![
                hint_key("Enter"),
                hint_text(t(language, "Queue", "排队")),
                separator(),
                hint_key("Esc"),
                hint_text(t(language, "Stop", "停止")),
            ]
        } else {
            vec![
                hint_key("Enter"),
                hint_text(t(language, "Send", "发送")),
                separator(),
                hint_key("Shift+Enter"),
                hint_text(t(language, "New Line", "换行")),
            ]
        };
    }
    let mut parts = if running {
        vec![hint_key("Enter"), hint_text(t(language, "Queue", "排队")), separator()]
    } else {
        vec![hint_key("Enter"), hint_text(t(language, "Send", "发送")), separator()]
    };
    if side_running {
        if side_empty {
            parts.push(hint_key("Ctrl+Enter"));
            parts.push(hint_text(t(language, "Stop Side Chat", "停止过问")));
        } else {
            parts.push(hint_text(t(language, "Side Chat running", "过问运行中")));
        }
    } else {
        parts.push(hint_key("Ctrl+Enter"));
        parts.push(hint_text(t(language, "Side Send", "过问")));
    }
    parts.push(separator());
    if running {
        parts.push(hint_key("Esc"));
        parts.push(hint_text(t(language, "Stop", "停止")));
    } else {
        parts.push(hint_key("Shift+Enter"));
        parts.push(hint_text(t(language, "New Line", "换行")));
    }
    parts
}

fn hint_parts_width(ctx: &Context, parts: &[HintPart], palette: Palette) -> f32 {
    let body = FontId::new(11.5, fonts::regular());
    let code = FontId::new(10.5, fonts::named(fonts::INLINE_MONO));
    let mut width = 0.0;
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            width += HINT_CHIP_GAP;
        }
        if part.code {
            width += barehand_ui::widgets::inline_code_width(
                line(ctx, &part.text, code.clone(), palette.faint).size().x,
                code.size,
            );
        } else {
            width += line(ctx, &part.text, body.clone(), palette.faint).size().x;
        }
    }
    width
}

fn paint_hint_parts(ctx: &Context, painter: &egui::Painter, pos: Pos2, parts: &[HintPart], palette: Palette) {
    let body = FontId::new(11.5, fonts::regular());
    let code = FontId::new(10.5, fonts::named(fonts::INLINE_MONO));
    let body_probe = line(ctx, "Ag", body.clone(), palette.faint);
    let line_center = pos.y + barehand_ui::widgets::midline_center(&body_probe);
    let mut x = pos.x;
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            x += HINT_CHIP_GAP;
        }
        if part.code {
            let width = barehand_ui::widgets::paint_inline_code(
                painter,
                x,
                line_center,
                &part.text,
                code.clone(),
                palette.soft,
                palette.fill_strong,
            );
            x += width;
        } else {
            let galley = line(ctx, &part.text, body.clone(), palette.faint);
            barehand_ui::widgets::paint_galley_midline_centered(painter, x, line_center, galley.clone());
            x += galley.size().x;
        }
    }
}

fn sidebar_session_height(density: Density) -> f32 {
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
        if let ConvItem::User { text, images, ts, .. } = persisted
            && let Some(index) = optimistic.iter().position(|item| {
                matches!(item,
                ConvItem::User { text: pending, images: pending_images, ts: sent, .. }
                    if pending == text && pending_images == images && ts >= sent)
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

fn update_session_index(sessions: &mut Vec<SessionMeta>, meta: SessionMeta) {
    sessions.retain(|session| session.id != meta.id);
    if !meta.archived {
        sessions.push(meta);
    }
    sessions.sort_by(|a, b| b.pinned.cmp(&a.pinned).then_with(|| b.updated.total_cmp(&a.updated)));
}

fn sort_sidebar_sessions(rows: &mut [SidebarSession]) {
    rows.sort_by(|a, b| {
        let rank = |row: &SidebarSession| {
            if row.busy {
                0
            } else if row.unread {
                1
            } else if row.draft {
                2
            } else {
                3
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| b.pinned.cmp(&a.pinned))
            .then_with(|| b.updated.total_cmp(&a.updated))
    });
}

fn sidebar_page_key(kind: PageKind) -> &'static str {
    match kind {
        PageKind::Conversations => "conversations",
        PageKind::Sessions => "sessions",
        PageKind::Projects => "projects",
    }
}

fn sidebar_view_all_id(kind: PageKind, project: Option<&str>) -> Id {
    Id::unique(("sidebar-view-all", sidebar_page_key(kind), project.unwrap_or("")))
}

fn sidebar_project_head_id(path: &str) -> Id {
    Id::unique(("project-head", path))
}

fn sidebar_session_row_id(id: &str) -> Id {
    Id::unique(("session-row", id))
}

/// Resolve the full group behind a history page. Search runs before the 60-row render slice, so a
/// title on a page that has not been appended yet still matches. Projects and conversations use
/// the same non-pinned groups the compact sidebar draws.
fn sidebar_history_matches(
    rows: &SidebarRows,
    kind: PageKind,
    project: Option<&str>,
    query: &str,
) -> Option<(Vec<String>, usize)> {
    match kind {
        PageKind::Conversations => Some((
            sidebar_history::filter_history_ids_iter(
                rows.loose.iter().map(|row| (row.id.as_str(), row.title.as_str())),
                query,
            ),
            rows.loose.len(),
        )),
        PageKind::Sessions => {
            let index = rows
                .projects
                .iter()
                .position(|candidate| Some(candidate.path.as_str()) == project)?;
            let group = &rows.project_rows[index];
            Some((
                sidebar_history::filter_history_ids_iter(
                    group.iter().map(|row| (row.id.as_str(), row.title.as_str())),
                    query,
                ),
                group.len(),
            ))
        }
        PageKind::Projects => Some((
            sidebar_history::filter_history_ids_iter(
                rows.projects
                    .iter()
                    .map(|project| (project.path.as_str(), project.name.as_str())),
                query,
            ),
            rows.projects.len(),
        )),
    }
}

fn sidebar_view_all_label(language: Language, kind: PageKind) -> &'static str {
    match kind {
        PageKind::Conversations => t(language, "View all conversations", "查看全部对话"),
        PageKind::Sessions => t(language, "View all sessions", "查看全部对话"),
        PageKind::Projects => t(language, "View all projects", "查看全部项目"),
    }
}

fn sidebar_history_empty_label(language: Language, kind: PageKind, searching: bool) -> &'static str {
    if searching {
        return t(language, "No matches", "没有匹配项");
    }
    match kind {
        PageKind::Conversations => t(language, "No conversations yet", "还没有对话"),
        PageKind::Sessions => t(language, "No sessions yet", "还没有对话"),
        PageKind::Projects => t(language, "No projects yet", "还没有项目"),
    }
}

fn sidebar_history_period_label(language: Language, period: sidebar_history::HistoryPeriod) -> &'static str {
    match period {
        sidebar_history::HistoryPeriod::Today => t(language, "Today", "今天"),
        sidebar_history::HistoryPeriod::Yesterday => t(language, "Yesterday", "昨天"),
        sidebar_history::HistoryPeriod::Previous7Days => t(language, "Previous 7 days", "此前 7 天"),
        sidebar_history::HistoryPeriod::Earlier => t(language, "Earlier", "更早"),
    }
}

/// The latest IME preedit event decides whether Escape belongs to the IME or to the history page.
fn sidebar_ime_preedit(ctx: &Context) -> Option<bool> {
    ctx.input(|input| {
        input.events.iter().rev().find_map(|event| match event {
            egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => Some(!text.is_empty()),
            egui::Event::Ime(egui::ImeEvent::Commit(_) | egui::ImeEvent::DeleteSurrounding { .. }) => Some(false),
            _ => None,
        })
    })
}

#[allow(clippy::too_many_arguments)]
fn paint_history_period(
    ui: &Ui,
    ctx: &Context,
    painter: &egui::Painter,
    x: f32,
    width: f32,
    y: &mut f32,
    text: &str,
    palette: Palette,
) {
    let line_h = 11.5 * BODY_LINE;
    let head = Rect::from_min_size(Pos2::new(x, *y), Vec2::new(width, SIDEBAR_HISTORY_PERIOD_HEIGHT));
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
            Pos2::new(x + 8.0, *y + (SIDEBAR_HISTORY_PERIOD_HEIGHT - line_h) * 0.5),
            galley,
        );
    }
    *y += SIDEBAR_HISTORY_PERIOD_HEIGHT;
}

/// Working conversations take priority over finished ones that have not been looked at.
fn conversations_activity(rows: &[SidebarSession]) -> (usize, usize) {
    let working = rows.iter().filter(|row| row.busy).count();
    let fresh = rows.iter().filter(|row| row.unread && !row.busy).count();
    (working, fresh)
}

fn relative_when(age: f64) -> String {
    if age < 60.0 {
        "now".into()
    } else if age < 3600.0 {
        format!("{}m", (age / 60.0).floor() as u64)
    } else if age < 86_400.0 {
        format!("{}h", (age / 3600.0).floor() as u64)
    } else if age < 604_800.0 {
        format!("{}d", (age / 86_400.0).floor() as u64)
    } else {
        format!("{}w", (age / 604_800.0).floor() as u64)
    }
}

pub(super) fn ellipsize_font(ctx: &Context, text: &str, font: FontId, width: f32) -> String {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, Color32::BLACK);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
    let galley = ctx.fonts_mut(|fonts| fonts.layout_job(job));
    if !galley.elided {
        return text.to_owned();
    }
    galley
        .rows
        .iter()
        .flat_map(|row| row.glyphs.iter().map(|glyph| glyph.chr))
        .collect()
}

fn normalized_effort(value: String) -> Option<String> {
    let value = value.trim().to_owned();
    if value.is_empty() { None } else { Some(value) }
}

/// The byte offset of character `index`, clamped to the end of the string.
fn char_offset(text: &str, index: usize) -> Option<usize> {
    text.char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(text.len()))
        .nth(index)
}

/// Pick the closest effort a new model still takes, preferring a higher level on a tie.
fn fit_effort(current: Option<String>, offered: &[String]) -> Option<String> {
    barehand_core::models::fit_effort_choice(current.as_deref(), offered)
}

const MODEL_CHIP_ANIM_SECONDS: f32 = 0.44;
const MODEL_CHIP_FALL_SPAN: f32 = 0.62;
const MODEL_CHIP_ICON_START: f32 = 0.0;
const MODEL_CHIP_NAME_START: f32 = 0.14;

/// One element's normalized progress in the chip's open/close choreography. The staggered starts
/// make the icon and name leave the pill in sequence instead of as one block. The effort label
/// stays put and becomes `Hide` in place.
fn model_chip_stage(progress: f32, start: f32) -> f32 {
    ((progress.clamp(0.0, 1.0) - start) / MODEL_CHIP_FALL_SPAN).clamp(0.0, 1.0)
}

fn model_chip_drop(progress: f32, start: f32, power: f32) -> f32 {
    model_chip_stage(progress, start).powf(power)
}

/// A small sideways bow while an element falls, returning to its column when it reaches the edge.
fn model_chip_swing(progress: f32, start: f32, amount: f32) -> f32 {
    amount * (std::f32::consts::PI * model_chip_stage(progress, start)).sin()
}

/// Closed is `up`; opening turns the icon half a rotation counter-clockwise until it is `down`.
fn model_chip_chevron(progress: f32) -> f32 {
    -std::f32::consts::PI * progress.clamp(0.0, 1.0)
}

/// The tail label: the reasoning effort while closed, `Hide` while the picker is open. The name
/// and mark may fall, but this label never leaves its slot.
fn model_chip_tail_label<'a>(picker_open: bool, effort: Option<&'a str>, hide: &'a str) -> &'a str {
    if picker_open { hide } else { effort.unwrap_or("") }
}

/// A text/icon highlight for hover and press, replacing the old rounded hover plate.
fn model_chip_color(base: Color32, accent: Color32, emphasis: f32) -> Color32 {
    base.lerp_to_gamma(accent, emphasis.clamp(0.0, 1.0))
}

/// The clickable part of the composer chip. Once the picker is open the mark and name have
/// fallen away, so only the still-present tail (`Hide` and the chevron) is part of the chip.
/// The full rectangle is restored as soon as the picker closes.
fn model_chip_hit_rect(chip_rect: Rect, tail_x: f32, compact: bool, picker_open: bool) -> Rect {
    if picker_open && !compact {
        let left = tail_x.clamp(chip_rect.left(), chip_rect.right());
        Rect::from_min_max(Pos2::new(left, chip_rect.top()), chip_rect.max)
    } else {
        chip_rect
    }
}

/// Model, custom-id and effort picks are staged until the menu is dismissed.
fn picker_choice_is_staged(choice: &model_picker::PickerChoice) -> bool {
    matches!(
        choice,
        model_picker::PickerChoice::Model(_)
            | model_picker::PickerChoice::Custom(_)
            | model_picker::PickerChoice::Effort(_)
    )
}

fn reading_family(choice: FontChoice) -> egui::FontFamily {
    match choice {
        FontChoice::System => fonts::regular(),
        FontChoice::Serif => fonts::named(fonts::SERIF),
        FontChoice::Mono => fonts::named(fonts::MONO),
    }
}

/// A service's brand mark and the ink it should be drawn in, where a single-colour asset exists.
fn service_mark(service_id: &str, palette: &Palette) -> Option<(&'static str, Color32)> {
    let mark = match service_id {
        "chatgpt" | "openai" => ("openai", palette.ink),
        "copilot" => ("githubcopilot", palette.ink),
        "anthropic" => ("claude", palette.ink),
        "openrouter" => ("openrouter", palette.ink),
        "gemini" => ("gemini", palette.ink),
        "deepseek" => ("deepseek", palette.ink),
        "moonshot" | "moonshot-cn" | "kimi" | "kimi-cn" => ("moonshot", palette.ink),
        "qwen" | "qwen-cn" => ("qwen", palette.ink),
        "zai" => ("zai", palette.ink),
        "zhipu" => ("zhipu", palette.ink),
        "minimax" | "minimax-cn" => ("minimax", palette.ink),
        "xai" => ("xai", palette.ink),
        "groq" => ("groq", palette.ink),
        "mistral" => ("mistral", palette.ink),
        "bedrock" | "bedrock-openai" => ("bedrock", palette.ink),
        "azure-openai" => ("azure", palette.ink),
        "azure-claude" | "vertex-claude" => ("claude", palette.ink),
        "vertex" => ("vertexai", palette.ink),
        "ollama" => ("ollama", palette.ink),
        _ => return None,
    };
    Some(mark)
}

fn effort_label(effort: &str, offered: &[String]) -> String {
    if effort == "none" {
        "Off".into()
    } else if effort == "high" && offered.len() == 2 && offered.first().is_some_and(|effort| effort == "none") {
        "On".into()
    } else if effort == "persistent" {
        "\u{221e}".into()
    } else if effort == "xhigh" {
        "Xhigh".into()
    } else {
        let mut chars = effort.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        }
    }
}

fn composer_drop_highlight(active: bool, modal_open: bool) -> bool {
    active && !modal_open
}

/// The log paints behind the dock, but input belongs to the foreground editor/queue/tray.
fn conversation_scroll_source(dock: Rect, pointer: Option<Pos2>) -> egui::scroll_area::ScrollSource {
    if pointer.is_some_and(|pos| dock.contains(pos)) {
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

/// The `(chat, list)` glyph weights for an animated scope amount.
///
/// `progress` is the eased amount toward "search every journal event", so the weights follow the
/// animation alone and never the direction the toggle is heading: `chat` (the person's messages
/// and the final replies) owns the bar at `0` and `list` owns it at `1`, and a settled bar paints
/// exactly one glyph. Deriving them from the *target* instead made both settled states paint
/// `list`, so the bar read "search all" by default and never showed the narrow scope.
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
#[allow(clippy::too_many_arguments)]
fn composer_editor(
    ui: &mut Ui,
    rect: Rect,
    input_id: Id,
    draft: &str,
    text: &mut String,
    font: FontId,
    color: Color32,
    line_height: f32,
    clip_bottom: f32,
) -> egui::scroll_area::ScrollAreaOutput<egui::text_edit::TextEditOutput> {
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
                    ui.scroll_to_rect(caret, None);
                }
            }
            edit
        })
}

fn composer_shadow(rect: Rect, focus: f32) -> egui::epaint::RectShape {
    egui::epaint::RectShape::filled(
        rect.translate(Vec2::new(0.0, 3.0)),
        16.0,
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

fn filtered_sidebar_projects(projects: &[Project], query: &str) -> Vec<Project> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    projects
        .iter()
        .filter(|project| project.name.to_lowercase().contains(&query) || project.path.to_lowercase().contains(&query))
        .cloned()
        .collect()
}

fn filter_sidebar_sessions(
    sessions: &[SessionMeta],
    projects: &[Project],
    hits: &[ContentHit],
    query: &str,
) -> Vec<SidebarFilterSession> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let hit_lines: HashMap<&str, &str> = hits
        .iter()
        .map(|hit| (hit.session_id.as_str(), hit.line.as_str()))
        .collect();
    let mut sessions: Vec<&SessionMeta> = sessions.iter().collect();
    sessions.sort_by(|a, b| b.updated.total_cmp(&a.updated));
    let mut rows = Vec::new();
    for session in sessions {
        let project = session
            .project
            .clone()
            .or_else(|| project_name_for_folder(projects, &session.cwd));
        let title_matches = !session.title.trim().is_empty() && session.title.to_lowercase().contains(&query);
        let project_matches = project
            .as_deref()
            .is_some_and(|name| name.to_lowercase().contains(&query));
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
            let project = project.unwrap_or_else(|| "No project".to_owned());
            if session.archived {
                format!("{project} \u{b7} archived")
            } else {
                project
            }
        };
        rows.push(SidebarFilterSession {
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

fn queued_outgoing_text(message: &outbox::WaitingMessage, supports_audio: bool) -> String {
    let mut parts = Vec::new();
    if !message.text.is_empty() {
        parts.push(message.text.clone());
    }
    for attachment in &message.attachments {
        if let outbox::WaitingAttachment::File(file) = attachment {
            match &file.content {
                outbox::QueuedFileContent::Text(text) => {
                    parts.push(attachments::file_block(&file.name, text));
                }
                outbox::QueuedFileContent::Path(path) => {
                    if supports_audio && attachments::is_audio_path(path) {
                        continue;
                    }
                    parts.push(attachments::quote_path(path));
                }
            }
        }
    }
    parts.join("\n\n")
}

/// The model and effort a turn on `choice` runs with: the conversation's own effort, else the
/// connection's default, else the application default, fitted to what the model offers on this
/// connection's wire API (`persistent` survives only where the connection offers it).
fn fitted_session_effort(
    meta: &SessionMeta,
    connection: &ResolvedConnection,
    choice: &ModelChoice,
    config: &Config,
) -> Option<String> {
    let offered = barehand_core::models::efforts_for_model(connection.style, &choice.model.efforts);
    let effort = meta
        .effort
        .clone()
        .or_else(|| connection_default_effort(connection, &choice.reference.model))
        .or_else(|| config.default_effort.clone())
        .and_then(normalized_effort);
    fit_effort(effort, &offered)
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
    let Some(connection) = connections.get(choice.connection_index) else {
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
    effort: Option<String>,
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

/// Resolve and validate the target of a queued follow-up before it is taken from the queue: the
/// conversation's chosen model and connection must still be usable, and its effort is fitted to
/// what that model offers. On error nothing is sent and the caller returns the message unsent.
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
    meta.effort = effort.clone();
    capture_connection(&mut meta, connection);
    meta.updated = now_unix();
    meta.interactive = true;
    Ok(PreparedNextTurn { meta, choice, effort })
}

fn session_belongs_to_project(session: &SessionMeta, name: &str, path: &str) -> bool {
    session.project.as_deref() == Some(name)
        || (!session.cwd.is_empty() && crate::same_file_path(Path::new(&session.cwd), Path::new(path)))
}

fn project_name_for_folder(projects: &[Project], folder: &str) -> Option<String> {
    let path = PathBuf::from(folder);
    projects
        .iter()
        .find(|project| Path::new(&project.path).is_dir() && crate::same_file_path(Path::new(&project.path), &path))
        .map(|project| project.name.clone())
}

/// The durable part of a composer: text plus file attachments (images stay in memory).
fn store_draft(text: &str, attachments: &[attachments::PendingAttachment]) -> Option<crate::drafts::StoredDraft> {
    let files: Vec<crate::drafts::StoredFile> = attachments
        .iter()
        .filter_map(|attachment| {
            if let attachments::PendingKind::Image(image) = &attachment.kind {
                return Some(crate::drafts::StoredFile::ReturnedImage {
                    name: image.name.clone(),
                    stored: image.returned_file.clone()?,
                });
            }
            let attachments::PendingKind::File(file) = &attachment.kind else {
                return None;
            };
            Some(match &file.content {
                attachments::PendingFileContent::Text(content) => crate::drafts::StoredFile::Text {
                    name: file.name.clone(),
                    size: file.size,
                    content: content.clone(),
                },
                attachments::PendingFileContent::Path(path) => crate::drafts::StoredFile::Path {
                    name: file.name.clone(),
                    size: file.size,
                    path: path.to_string_lossy().into_owned(),
                },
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

fn returned_image(
    ctx: &Context,
    id: u64,
    dir: &Path,
    name: String,
    stored: String,
) -> Result<attachments::PendingAttachment, String> {
    let path = dir.join(&stored);
    if stored.contains([':', '/', '\\'])
        || Path::new(&stored).file_name().is_none()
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
    let mut attachments = Vec::new();
    for file in stored.files {
        let (name, size, content) = match file {
            crate::drafts::StoredFile::ReturnedImage { name, stored } => {
                if let Some((ctx, dir)) = images
                    && let Ok(attachment) = returned_image(ctx, *next_id, dir, name, stored)
                {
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

fn turn_done_text(title: &str, outcome: &TurnOutcome) -> String {
    let Some(label) = (match outcome.status {
        TurnStatus::Replied => None,
        TurnStatus::Error => Some("failed"),
        TurnStatus::Interrupted => Some("was stopped"),
        TurnStatus::ContextFull => Some("ran out of context"),
        TurnStatus::Refused => Some("was refused"),
    }) else {
        return format!("“{title}” is done");
    };
    let summary = outcome.summary.split_whitespace().collect::<Vec<_>>().join(" ");
    if summary.is_empty() {
        return format!("“{title}” {label}");
    }
    let mut chars = summary.chars();
    let short: String = chars.by_ref().take(160).collect();
    let suffix = if chars.next().is_some() { "…" } else { "" };
    format!("“{title}” {label}: {short}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::paths::Paths;
    use barehand_core::session::{append_journal, read_journal};

    #[test]
    fn label_drag_distinguishes_cross_paragraph_selection_from_dragging_existing_text() {
        use egui::{Event, Modifiers, PointerButton};
        let ctx = Context::default();
        fonts::install(&ctx);
        let mut drag = LabelDrag::Idle;
        let mut time = 0.0;
        let mut frame = |events, retry| {
            time += 0.016;
            let mut points = Vec::new();
            let input = egui::RawInput {
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                drag.before_layout(&ctx, false);
                points.clear();
                for line in ["before alpha", "middle", "omega after"] {
                    let galley = ui
                        .painter()
                        .layout_no_wrap(line.into(), FontId::proportional(16.0), Color32::WHITE);
                    let (rect, _) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
                    for index in 0..=line.len() {
                        points.push(
                            rect.min
                                + galley
                                    .pos_from_cursor(egui::text::CCursor::new(index))
                                    .center()
                                    .to_vec2(),
                        );
                    }
                    crate::gui::selectable::galley(ui, rect, galley);
                }
                drag.after_layout(&ctx);
                if retry && ctx.current_pass_index() == 0 {
                    ctx.request_discard("test layout replay");
                }
            });
            output.textures_delta.clear();
            let copied = output.platform_output.commands.iter().find_map(|c| match c {
                egui::OutputCommand::CopyText(s) => Some(s.clone()),
                _ => None,
            });
            (points, copied)
        };
        let button = |pos, pressed| Event::PointerButton {
            pos,
            pressed,
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        };
        let (points, _) = frame(vec![], false);
        let (a, b) = (points[7], points[25]);
        for (from, to) in [(b, a), (a, b)] {
            frame(
                vec![button(from, true), Event::PointerMoved(to), button(to, false)],
                true,
            );
            let (_, text) = frame(vec![Event::Copy], false);
            assert_eq!(
                text.unwrap().split_whitespace().collect::<Vec<_>>(),
                ["alpha", "middle", "omega"]
            );
            assert!(!egui::DragAndDrop::has_any_payload(&ctx));
            ctx.plugin::<egui::text_selection::LabelSelectionState>()
                .lock()
                .clear_selection();
        }
        // A new drag can end over its own freshly painted highlight in pass 2.
        frame(vec![button(a, true), Event::PointerMoved(b)], true);
        assert!(!egui::DragAndDrop::has_any_payload(&ctx));
        frame(vec![button(b, false)], false);
        frame(vec![button(points[9], true), Event::PointerMoved(points[0])], false);
        let payload = egui::DragAndDrop::payload::<egui::text_selection::DraggedText>(&ctx).unwrap();
        assert_eq!(
            payload.text.split_whitespace().collect::<Vec<_>>(),
            ["alpha", "middle", "omega"]
        );
    }

    fn history_note(text: &str) -> ConvItem {
        ConvItem::Note {
            text: text.to_owned(),
            ts: 0.0,
        }
    }

    #[test]
    fn back_to_latest_only_animates_a_jump_when_the_destination_is_visible() {
        assert!(back_to_latest_is_a_flight(801.0, 800.0));
        assert!(back_to_latest_is_a_flight(1_000_000.0, 800.0));
        assert!(!back_to_latest_is_a_flight(800.0, 800.0));
        assert!(!back_to_latest_is_a_flight(20.0, 800.0));
        assert!(!back_to_latest_is_a_flight(100.0, 0.0));
    }

    fn optimistic_user(text: &str, ts: f64, user_index: u32) -> ConvItem {
        ConvItem::User {
            text: text.into(),
            images: Vec::new(),
            audio: Vec::new(),
            queued: false,
            ts,
            user_index,
        }
    }

    #[test]
    fn titlebar_regions_cover_every_pixel_that_is_not_a_control() {
        let strip = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 64.0));
        let controls = [
            Rect::from_min_size(Pos2::new(27.0, 17.0), Vec2::new(28.0, 28.0)),
            Rect::from_min_size(Pos2::new(210.0, 17.0), Vec2::new(30.0, 30.0)),
            Rect::from_min_size(Pos2::new(1230.0, 20.0), Vec2::new(30.0, 30.0)),
        ];
        let regions = titlebar_regions(strip, &controls);
        for pair in regions.windows(2) {
            assert!(
                pair[0].intersect(pair[1]).area() < 0.01,
                "regions may touch but must not overlap: {:?}",
                pair
            );
        }
        for point in [
            Pos2::new(10.0, 10.0),
            Pos2::new(100.0, 62.0),
            Pos2::new(195.0, 30.0),
            Pos2::new(600.0, 12.0),
            Pos2::new(1237.0, 62.0),
        ] {
            let index = regions.iter().find(|region| region.contains(point));
            assert!(index.is_some(), "{point:?} should be caption");
            assert!(
                controls.iter().all(|control| !control.contains(point)),
                "{point:?} is not a control"
            );
            assert_eq!(
                regions.iter().filter(|region| region.contains(point)).count(),
                1,
                "{point:?} must belong to one region"
            );
        }
        for point in [Pos2::new(40.0, 30.0), Pos2::new(225.0, 32.0), Pos2::new(1245.0, 35.0)] {
            assert!(
                regions.iter().all(|region| !region.contains(point)),
                "{point:?} is a control, not caption"
            );
        }
    }

    #[test]
    fn both_header_title_blocks_are_bottom_anchored_on_one_type_scale() {
        let (crumb, title) = header_title_positions(24.0, HEADER_HEIGHT, 16.0);
        assert_eq!(crumb.x, 24.0);
        assert_eq!(title.x, 24.0);
        assert_eq!(title.y - crumb.y, 16.0);
        let safe_bottom = HEADER_HEIGHT - HEADER_FADE - 2.0;
        assert!((title.y + HEADER_TITLE_LINE - safe_bottom).abs() < 0.001);
        assert_eq!(HEADER_CRUMB_SIZE, 11.0);
        assert_eq!(HEADER_TITLE_SIZE, 14.0);
    }

    #[test]
    fn close_waits_for_a_second_request_only_while_work_is_running() {
        let now = Instant::now();
        let armed = now + CLOSE_ARM_WINDOW;
        assert!(!close_should_wait(false, None, now));
        assert!(close_should_wait(true, None, now));
        assert!(!close_should_wait(true, Some(armed), armed - Duration::from_millis(1)));
        assert!(close_should_wait(true, Some(armed), armed));
        assert!(!close_should_wait(false, Some(armed), armed - Duration::from_millis(1)));
    }

    fn history_batch(reset: bool, base_len: usize, users: u32, appended: Vec<ConvItem>) -> conversation::JournalDelta {
        let mut delta = conversation::JournalDelta::default();
        delta.reset = reset;
        delta.base_len = base_len;
        delta.users = users;
        delta.appended = appended;
        delta
    }

    #[test]
    fn foreground_composer_receives_wheel_before_the_log_behind_it() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 640.0));
        let dock = Rect::from_min_size(Pos2::new(20.0, 360.0), Vec2::new(380.0, 240.0));
        let editor = Rect::from_min_size(dock.min + Vec2::splat(16.0), Vec2::new(338.0, 150.0));
        let mut text = "long editable line\n".repeat(80);
        let mut frame = |time, pointer: Pos2, wheel: f32| {
            let mut offsets = (0.0, 0.0);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events: vec![egui::Event::PointerMoved(pointer)],
                    ..Default::default()
                },
                |ui| {
                    ui.input_mut(|input| input.smooth_scroll_delta = Vec2::new(0.0, wheel));
                    let mut log = ui.new_child(egui::UiBuilder::new().max_rect(screen));
                    let history = egui::ScrollArea::vertical()
                        .id_salt("wheel-log")
                        .scroll_source(conversation_scroll_source(dock, Some(pointer)))
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                        .show(&mut log, |ui| {
                            ui.allocate_space(Vec2::new(300.0, 5000.0));
                        });
                    let edit = composer_editor(
                        ui,
                        editor,
                        Id::unique("wheel-editor"),
                        "a",
                        &mut text,
                        FontId::new(14.0, fonts::regular()),
                        Color32::WHITE,
                        21.7,
                        editor.bottom(),
                    );
                    offsets = (history.state.clamped_offset().y, edit.state.clamped_offset().y);
                },
            );
            output.textures_delta.clear();
            offsets
        };
        frame(0.0, editor.center(), 0.0);
        frame(0.02, editor.center(), 0.0);
        let (log, composer) = frame(0.04, editor.center(), -80.0);
        assert_eq!(log, 0.0, "a painted-behind log cannot consume the dock's wheel input");
        assert!(composer > 0.0, "the foreground editor must scroll");
        let (log, unchanged) = frame(0.06, Pos2::new(160.0, 150.0), -80.0);
        assert!(log > 0.0);
        assert_eq!(unchanged, composer);
    }

    #[test]
    fn compact_welcome_keeps_complete_artwork_above_the_project_picker() {
        for height in [60.0, 110.0, 140.0, 200.0, 300.0] {
            let body = Rect::from_min_size(Pos2::new(30.0, 64.0), Vec2::new(400.0, height));
            let (brand, tagline, chip) = welcome_art_regions(body, 280.0, 360.0);
            for art in [brand, tagline].into_iter().flatten() {
                assert!(body.contains_rect(art));
                assert!(art.bottom() <= chip - 20.0);
            }
            assert!(chip >= body.top());
            assert!(chip + 34.5 <= body.bottom());
        }
    }

    #[test]
    fn composer_budget_keeps_queue_attachments_editor_and_controls_on_screen() {
        for height in [320.0, 480.0, 640.0, 900.0] {
            for line in [21.7, 31.0] {
                for queued in [false, true] {
                    let outbox = if queued { height * 0.30 + 8.0 } else { 0.0 };
                    for tray in [0.0, 76.0, 4000.0] {
                        for expanded in [false, true] {
                            let (tray_view, text) = composer_budget(height, 64.0, outbox, tray, line, expanded);
                            let attachments = if tray_view > 0.0 { tray_view + 10.0 } else { 0.0 };
                            assert!(tray_view <= tray);
                            assert!(text >= line);
                            assert!(64.0 + outbox + 114.0 + attachments + text <= height + 0.01);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn effort_slider_keeps_fixed_level_labels_and_uses_infinity_for_persistent() {
        let offered = ["low", "medium", "high", "xhigh", "max", "persistent"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(effort_label("low", &offered), "Low");
        assert_eq!(effort_label("medium", &offered), "Medium");
        assert_eq!(effort_label("high", &offered), "High");
        assert_eq!(effort_label("xhigh", &offered), "Xhigh");
        assert_eq!(effort_label("max", &offered), "Max");
        assert_eq!(effort_label("persistent", &offered), "\u{221e}");
    }

    #[test]
    fn find_bar_columns_fit_narrow_panes_on_one_axis() {
        for width in [220.0, 280.0, 380.0, 720.0] {
            let row = Rect::from_min_size(Pos2::new(24.0, 70.0), Vec2::new(width, 32.0));
            let (field, count, buttons, scope) = find_bar_regions(row, 40.0);
            let columns = [scope, field, count, buttons[0], buttons[1], buttons[2]];
            for column in columns {
                assert!(row.contains_rect(column));
                assert_eq!(column.center().y, row.center().y);
            }
            assert!(columns.windows(2).all(|pair| pair[0].right() < pair[1].left()));
        }
    }

    #[test]
    fn history_recall_only_visits_the_requested_prefix() {
        let global = (0..20_001).map(|n| format!("message {n}")).collect::<Vec<_>>();
        let mut visited = 0;
        let mut nav = None;
        let mut composer = "draft".to_owned();
        assert!(history_step(
            sent_history_entries(&[], &global).inspect(|_| visited += 1),
            &mut nav,
            &mut composer,
            true
        ));
        assert_eq!(visited, 1);
        assert_eq!(composer, "message 20000");
        assert!(history_step(
            sent_history_entries(&[], &global).inspect(|_| visited += 1),
            &mut nav,
            &mut composer,
            false
        ));
        assert_eq!(visited, 1);
        assert_eq!(composer, "draft");
    }

    #[test]
    fn service_choices_fit_before_artwork_on_a_minimum_size_window() {
        for rows in [1.0, 2.0] {
            let measured = 30.0 + 26.0 * BODY_LINE + (rows - 1.0) * 10.0;
            for available in 258..600 {
                let layout = setup_layout(available as f32, 392.0, measured, rows);
                assert!(layout.height <= available as f32 + 0.01);
                assert!(layout.tile_height >= 26.0 * BODY_LINE + 18.0);
                assert!(layout.brand_height == 0.0 || layout.brand_height >= 28.0);
            }
            let full = setup_layout(800.0, 720.0, measured, rows);
            assert!((full.brand_height * LOCKUP_ASPECT - 300.0).abs() < 0.01);
            assert_eq!(full.tile_height, 72.3);
        }
    }

    #[test]
    fn welcome_dock_stays_on_screen_while_short_body_scrolls() {
        for origin in [Pos2::ZERO, Pos2::new(60.0, 90.0)] {
            for height in [320.0, 480.0, 640.0, 1080.0] {
                let main = Rect::from_min_size(origin, Vec2::new(420.0, height));
                let dock = height * 0.4 + 114.0;
                let (body, composer) = welcome_regions(main, 64.0, 300.0, dock);
                assert!(main.contains_rect(body));
                assert_eq!(composer, body.bottom());
                assert!(composer + dock <= main.bottom() + 0.01);
                assert!(body.top() >= main.top() + 64.0);
                if height >= 1080.0 {
                    assert_eq!(body.height(), 300.0);
                    assert!(((body.top() - main.top() - 64.0) - (main.bottom() - composer - dock)).abs() < 0.01);
                }
            }
        }
    }

    #[test]
    fn composer_viewport_clips_long_drafts_and_follows_keyboard_caret() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let id = Id::unique("bounded-composer-test");
        let rect = Rect::from_min_size(Pos2::new(40.0, 80.0), Vec2::new(280.0, 110.0));
        let font = FontId::new(14.0, fonts::regular());
        let mut text = (0..80)
            .map(|n| format!("{n:02} a wrapped line for the editing viewport\n"))
            .collect::<String>();
        let original = text.clone();
        let mut frame = |time: f64, draft: &str, events: Vec<egui::Event>| {
            let mut observed = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let edit = composer_editor(
                        ui,
                        rect,
                        id,
                        draft,
                        &mut text,
                        font.clone(),
                        Color32::WHITE,
                        21.7,
                        rect.bottom(),
                    );
                    assert!((edit.inner.galley.job.wrap.max_width - rect.width()).abs() < 0.01);
                    assert!(edit.inner_rect.bottom() <= rect.bottom() + 0.01);
                    assert!(edit.content_size.y > rect.height() * 5.0);
                    let cursor = edit.inner.cursor_range.map(|cursor| {
                        edit.inner
                            .galley
                            .pos_from_cursor(cursor.primary)
                            .translate(edit.inner.galley_pos.to_vec2())
                    });
                    observed = Some((edit.state.clamped_offset().y, cursor));
                },
            );
            for shape in &output.shapes {
                if let egui::Shape::Text(_) = &shape.shape {
                    assert!(shape.clip_rect.top() >= rect.top());
                    assert!(
                        shape.clip_rect.bottom() <= rect.bottom(),
                        "text clip {:?} exceeds composer rect {:?}",
                        shape.clip_rect,
                        rect
                    );
                }
            }
            output.textures_delta.clear();
            observed.unwrap()
        };
        frame(0.0, "a", vec![]);
        ctx.memory_mut(|memory| memory.request_focus(id));
        let mut state = egui::text_edit::TextEditState::load(&ctx, id).unwrap();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(0))));
        state.store(&ctx, id);
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        };
        frame(0.1, "a", vec![key(egui::Key::End)]);
        let (offset, caret) = frame(0.2, "a", vec![]);
        assert!(offset > 500.0, "keyboard End must scroll inside the composer: {offset}");
        assert!(caret.unwrap().center().y <= rect.bottom() + 1.0);
        let mut state = egui::text_edit::TextEditState::load(&ctx, id).unwrap();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(0))));
        state.store(&ctx, id);
        frame(0.3, "a", vec![]);
        assert_eq!(frame(0.4, "a", vec![]).0, 0.0);
        frame(0.5, "a", vec![key(egui::Key::End)]);
        frame(0.6, "a", vec![]);
        ctx.memory_mut(|memory| memory.surrender_focus(id));
        assert_eq!(
            frame(0.7, "b", vec![]).0,
            0.0,
            "another draft must not inherit this scroll"
        );
        assert_eq!(text, original);
    }

    #[test]
    fn composer_editor_rubber_bands_past_its_bottom_edge_with_trackpad_input() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let id = Id::unique("bounce-composer-test");
        let rect = Rect::from_min_size(Pos2::new(40.0, 80.0), Vec2::new(280.0, 110.0));
        let font = FontId::new(14.0, fonts::regular());
        let draft = "long draft";
        let mut text = (0..80)
            .map(|n| format!("{n:02} a wrapped line for the editing viewport\n"))
            .collect::<String>();
        let frame = |time: f64, events: Vec<egui::Event>, text: &mut String| {
            let mut observed = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let edit = composer_editor(
                        ui,
                        rect,
                        id,
                        draft,
                        text,
                        font.clone(),
                        Color32::WHITE,
                        21.7,
                        rect.bottom(),
                    );
                    observed = Some((
                        edit.state.unclamped_offset().y,
                        edit.state.clamped_offset().y,
                        (edit.content_size.y - edit.inner_rect.height()).max(0.0),
                    ));
                },
            );
            output.textures_delta.clear();
            observed.unwrap()
        };

        let _ = frame(0.0, Vec::new(), &mut text);
        let _ = frame(0.1, vec![egui::Event::PointerMoved(rect.center())], &mut text);
        let wheel = egui::Event::MouseWheel {
            time: None,
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, -4000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::NONE,
        };
        let (raw, clamped, max) = frame(0.2, vec![wheel], &mut text);
        assert!(
            raw > clamped + 0.1,
            "a trackpad push past the composer's bottom must overscroll: raw={raw} clamped={clamped} max={max}"
        );
    }

    #[test]
    fn composer_history_borrows_twenty_thousand_payloads() {
        let global = (0..20_001)
            .map(|n| format!("message {n}: {}", "payload ".repeat(64)))
            .collect::<Vec<_>>();
        let history = sent_history_entries(&[], &global).collect::<Vec<_>>();
        assert_eq!(history.len(), global.len());
        for (entry, source) in history.iter().zip(global.iter().rev()) {
            assert_eq!(entry.as_ptr(), source.as_ptr());
        }
    }

    #[test]
    fn composer_placeholder_measures_every_wrapped_row_before_the_button_bar() {
        let ctx = Context::default();
        fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |_| {
            for language in [Language::English, Language::Chinese] {
                let text = t(
                    language,
                    "Send a message or create a task, / for commands, @ for files or conversations",
                    "发消息或创建任务，/ 调用指令，@ 文件或对话",
                );
                for size in [14.0, 18.0] {
                    let line_h = size * BODY_LINE;
                    let narrow = side_chat::placeholder_galley(
                        &ctx,
                        text,
                        Color32::WHITE,
                        FontChoice::System,
                        size,
                        200.0,
                        line_h,
                    );
                    let wide = side_chat::placeholder_galley(
                        &ctx,
                        text,
                        Color32::WHITE,
                        FontChoice::System,
                        size,
                        720.0,
                        line_h,
                    );
                    assert!(narrow.rows.len() > 1);
                    assert!(narrow.size().y > line_h);
                    assert!(narrow.size().y >= wide.size().y);
                    for row in &narrow.rows {
                        assert!(row.pos.y + row.size.y <= narrow.size().y + 0.01);
                    }
                }
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn composer_uses_one_continuous_blurred_shadow() {
        let rect = Rect::from_min_size(Pos2::new(30.0, 40.0), Vec2::new(400.0, 120.0));
        let quiet = composer_shadow(rect, 0.0);
        let mid = composer_shadow(rect, 0.5);
        let focused = composer_shadow(rect, 1.0);
        assert_eq!(quiet.rect, focused.rect);
        assert_eq!(quiet.rect, rect.translate(Vec2::new(0.0, 3.0)));
        assert!(quiet.blur_width < mid.blur_width && mid.blur_width < focused.blur_width);
        assert!(quiet.fill.a() < mid.fill.a() && mid.fill.a() < focused.fill.a());
    }

    #[test]
    fn character_offsets_cover_utf8_and_exact_end_without_extra_scans() {
        let text = "A\u{4e2d}\u{1f642}";
        assert_eq!(
            (0..=4).map(|i| char_offset(text, i)).collect::<Vec<_>>(),
            vec![Some(0), Some(1), Some(4), Some(8), None]
        );
        assert_eq!(char_offset("", 0), Some(0));
        assert_eq!(char_offset("", 1), None);
    }

    #[test]
    fn incremental_cold_load_preserves_optimistic_user_then_acknowledges_exactly_once() {
        let mut items = Arc::new(vec![optimistic_user("repeat", 100.0, 0)]);
        let mut optimistic = items.as_ref().clone();
        let mut rows = 0;
        // An identical historical user is not acknowledgement of a newly sent user.
        apply_history_delta(
            &mut items,
            &mut rows,
            &mut optimistic,
            history_batch(
                true,
                0,
                1,
                vec![optimistic_user("repeat", 1.0, 0), history_note("old answer")],
            ),
        );
        assert_eq!(items.len(), 3);
        assert_eq!(optimistic.len(), 1);
        assert!(matches!(&items[2], ConvItem::User { user_index: 1, .. }));
        apply_history_delta(
            &mut items,
            &mut rows,
            &mut optimistic,
            history_batch(false, 2, 2, vec![optimistic_user("repeat", 100.5, 1)]),
        );
        assert!(optimistic.is_empty());
        assert_eq!(rows, 3);
        assert_eq!(
            items.len(),
            3,
            "journal replaces, rather than duplicates, optimistic row"
        );
        // Sending while a cached snapshot is revalidated works the same way with reset batches.
        optimistic.push(optimistic_user("second", 200.0, 2));
        Arc::make_mut(&mut items).push(optimistic[0].clone());
        apply_history_delta(
            &mut items,
            &mut rows,
            &mut optimistic,
            history_batch(
                true,
                0,
                3,
                vec![
                    optimistic_user("repeat", 1.0, 0),
                    optimistic_user("repeat", 100.5, 1),
                    optimistic_user("second", 200.5, 2),
                ],
            ),
        );
        assert_eq!(items.len(), 3);
        assert!(optimistic.is_empty());
    }

    #[test]
    fn incremental_loader_coalesces_refreshes_and_discards_switch_and_rewind_completions() {
        let mut state = HistoryLoading {
            session: Some("a".into()),
            dirty: true,
            ..Default::default()
        };
        let (generation_a, cursor_a) = state.begin().unwrap();
        for _ in 0..1000 {
            state.dirty = true;
            assert!(state.begin().is_none(), "only one in-flight job even under tool bursts");
        }
        state.session = Some("b".into());
        state.generation += 1;
        assert!(
            state
                .complete(HistoryLoaded {
                    generation: generation_a,
                    cursor: cursor_a,
                    result: Ok(history_batch(true, 0, 0, vec![history_note("stale a")]))
                })
                .is_none()
        );
        assert!(state.cursor.is_none(), "stale a cursor must not become b cursor");
        let (generation_b, cursor_b) = state.begin().unwrap();
        assert!(!state.dirty);
        // Rewinding and immediately retrying also invalidates an in-flight result.
        state.generation += 1;
        state.dirty = true;
        assert!(
            state
                .complete(HistoryLoaded {
                    generation: generation_b,
                    cursor: cursor_b,
                    result: Ok(history_batch(true, 0, 0, vec![history_note("before rewind")]))
                })
                .is_none()
        );
        let (generation, cursor) = state.begin().unwrap();
        assert!(
            state
                .complete(HistoryLoaded {
                    generation,
                    cursor,
                    result: Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "locked"))
                })
                .unwrap()
                .is_err(),
            "I/O failure is returned without publishing any rows"
        );
        assert!(!state.busy);
        assert!(state.begin().is_none(), "no retry spin after permanent error");
        state.dirty = true;
        let (generation, cursor) = state.begin().unwrap();
        state.dirty = true;
        assert!(
            state
                .complete(HistoryLoaded {
                    generation,
                    cursor,
                    result: Ok(history_batch(true, 0, 0, vec![history_note("current")]))
                })
                .is_some()
        );
        assert!(
            state.begin().is_some(),
            "exactly one coalesced follow-up after completion"
        );
    }

    #[test]
    fn incremental_spawn_failure_keeps_optimistic_rows_and_next_job_resets() {
        let mut state = HistoryLoading {
            session: Some("a".into()),
            dirty: true,
            ..Default::default()
        };
        let (_, cursor) = state.begin().unwrap();
        drop(cursor); // failed spawn drops closure/cursor without publishing a batch
        state.busy = false;
        state.dirty = true;
        let (_, fresh) = state.begin().unwrap();
        assert_eq!(fresh.source_len(), 0);
        let mut items = Arc::new(vec![history_note("cached"), optimistic_user("pending", 100.0, 1)]);
        let mut rows = 1;
        let mut pending = vec![items[1].clone()];
        apply_history_delta(
            &mut items,
            &mut rows,
            &mut pending,
            history_batch(true, 0, 1, vec![optimistic_user("persisted", 1.0, 0)]),
        );
        assert_eq!(items.len(), 2);
        assert_eq!(pending.len(), 1);
        assert!(matches!(&items[1], ConvItem::User { user_index: 1, .. }));
    }

    #[test]
    fn incremental_apply_invalidates_find_and_timeline_without_cloning_20k_payloads() {
        let mut items = Arc::new(
            (0..20_001)
                .map(|_| history_note("retained payload"))
                .collect::<Vec<_>>(),
        );
        let address = match &items[0] {
            ConvItem::Note { text, .. } => text.as_ptr(),
            _ => unreachable!(),
        };
        let mut source = Arc::downgrade(&items);
        let mut timeline = TimelineCache::default();
        timeline.prepare(&items, 500.0);
        let mut find = find::State {
            query: "needle".into(),
            include_work: true,
            ..find::State::default()
        };
        let mut rows = items.len();
        apply_history_delta(
            &mut items,
            &mut rows,
            &mut Vec::new(),
            history_batch(false, 20_001, 0, vec![history_note("needle")]),
        );
        assert!(source.upgrade().is_none());
        assert!(timeline.source.upgrade().is_none());
        let mut frames = 1;
        while refresh_find_snapshot(&mut find, &mut source, &items) {
            assert_eq!(find.hit(), None);
            frames += 1;
        }
        assert_eq!(frames, items.len().div_ceil(FIND_ROWS_PER_FRAME));
        assert_eq!(find.hit(), Some((20_001, 0)));
        assert_eq!(
            address,
            match &items[0] {
                ConvItem::Note { text, .. } => text.as_ptr(),
                _ => unreachable!(),
            }
        );
    }

    #[test]
    fn history_cache_transfers_shared_rows_once_for_background_validation() {
        let mut cache = ConversationCache::default();
        let items = Arc::new(vec![history_note("retained")]);
        cache.insert("session", 100, Arc::clone(&items));
        let hit = cache.remove("session").unwrap();
        assert!(Arc::ptr_eq(&items, &hit.items), "switches must not deep-copy history");
        assert_eq!(hit.bytes, 100);
        assert!(
            cache.remove("session").is_none(),
            "active history is not retained twice"
        );
    }

    #[test]
    fn history_cache_keeps_recent_switches_within_count_and_source_byte_budgets() {
        let mut cache = ConversationCache::default();
        for index in 0..CONVERSATION_CACHE_ENTRIES {
            cache.insert(&index.to_string(), 1, Arc::default());
        }
        let hit = cache.remove("0").unwrap();
        cache.insert("0", hit.bytes, hit.items);
        cache.insert("new", 1, Arc::default());
        assert!(cache.entries.iter().any(|entry| entry.id == "0"));
        assert!(!cache.entries.iter().any(|entry| entry.id == "1"));
        assert_eq!(cache.entries.len(), CONVERSATION_CACHE_ENTRIES);
        let large = CONVERSATION_CACHE_BYTES / 2 + 1;
        cache.insert("large-a", large, Arc::default());
        cache.insert("large-b", large, Arc::default());
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.entries[0].id, "large-b");
        cache.insert("large-b", CONVERSATION_CACHE_BYTES + 1, Arc::default());
        assert!(
            cache.entries.is_empty(),
            "oversized journals may be viewed, not retained"
        );
    }

    #[test]
    fn optimistic_append_moves_the_vec_without_cloning_its_history() {
        let mut cache = ConversationCache::default();
        let mut items = Arc::new(vec![history_note("large payload")]);
        let text_address = match &items[0] {
            ConvItem::Note { text, .. } => text.as_ptr(),
            _ => unreachable!(),
        };
        cache.insert("session", 100, Arc::clone(&items));
        let mut timeline = TimelineCache::default();
        timeline.prepare(&items, 500.0);
        cache.remove("session");
        Arc::make_mut(&mut items).push(history_note("new"));
        let after = match &items[0] {
            ConvItem::Note { text, .. } => text.as_ptr(),
            _ => unreachable!(),
        };
        assert_eq!(
            after, text_address,
            "only the Vec owner may move; payloads must not clone"
        );
        assert!(
            timeline.source.upgrade().is_none(),
            "make_mut disassociates the old weak identity"
        );
        timeline.prepare(&items, 500.0);
        assert!(timeline.source.upgrade().is_some());
    }

    #[test]
    fn twenty_thousand_turn_timeline_is_cached_and_pixel_bounded() {
        let mut source = Vec::new();
        for user_index in 0..20_000 {
            source.push(ConvItem::User {
                text: String::new(),
                images: Vec::new(),
                audio: Vec::new(),
                queued: false,
                ts: 0.0,
                user_index,
            });
            source.push(ConvItem::Assistant {
                text: String::new(),
                ts: 0.0,
                final_reply: true,
            });
        }
        let mut items = Arc::new(source);
        let mut cache = TimelineCache::default();
        let ticks = cache.prepare(&items, 620.0);
        assert_eq!(ticks.len(), 51);
        assert_eq!(ticks.first().unwrap().index, 0);
        assert_eq!(ticks.first().unwrap().ordinal, 1);
        assert_eq!(ticks.last().unwrap().index, 39_999);
        assert_eq!(ticks.last().unwrap().ordinal, 20_000, "the last final output is #20000");
        assert!(ticks.windows(2).all(|pair| pair[0].index < pair[1].index));
        let tick_allocation = ticks.as_ptr();
        assert_eq!(cache.prepare(&items, 620.0).as_ptr(), tick_allocation);
        assert_eq!(cache.all.len(), 40_000);
        Arc::make_mut(&mut items).push(ConvItem::User {
            text: String::new(),
            images: Vec::new(),
            audio: Vec::new(),
            queued: false,
            ts: 0.0,
            user_index: 20_000,
        });
        let last = cache.prepare(&items, 620.0).last().unwrap();
        assert_eq!(last.index, 40_000);
        assert_eq!(last.ordinal, 20_001, "user messages have their own one-based ordinal");
        assert!(cache.prepare(&items, f32::INFINITY).len() <= 2048);
        let empty = Arc::default();
        assert!(cache.prepare(&empty, 620.0).is_empty());
    }

    #[test]
    fn sidebar_cache_reuses_titles_but_refreshes_status_order_and_project_grouping() {
        let projects = vec![Project {
            name: "Project".into(),
            path: "C:/work".into(),
        }];
        let mut sessions = vec![
            SessionMeta {
                id: "older".into(),
                title: "Older".into(),
                updated: 1.0,
                ..SessionMeta::default()
            },
            SessionMeta {
                id: "newer".into(),
                title: "Newer".into(),
                updated: 2.0,
                ..SessionMeta::default()
            },
            SessionMeta {
                id: "project".into(),
                cwd: "C:/work".into(),
                ..SessionMeta::default()
            },
            SessionMeta {
                id: "pinned".into(),
                pinned: true,
                ..SessionMeta::default()
            },
        ];
        let mut rows = SidebarRows::default();
        let idle: HashMap<&str, RowStatus> = HashMap::new();
        rows.prepare(&sessions, &projects, &idle);
        assert_eq!(rows.loose[0].id, "newer");
        assert_eq!(rows.project_rows[0][0].id, "project");
        assert_eq!(rows.pinned[0].id, "pinned");
        let title = rows.loose[1].title.as_ptr();
        let busy = HashMap::from([(
            "older",
            RowStatus {
                busy: true,
                failed: true,
                ..RowStatus::default()
            },
        )]);
        rows.prepare(&sessions, &projects, &busy);
        assert_eq!(rows.loose[0].id, "older");
        assert_eq!(
            rows.loose[0].title.as_ptr(),
            title,
            "badges must not rebuild title copies"
        );
        assert!(rows.loose[0].failed && rows.loose[0].busy && !rows.loose[1].busy);
        sessions[0].title = "Renamed".into();
        rows.valid = false;
        rows.prepare(&sessions, &projects, &idle);
        assert_eq!(rows.loose[1].title, "Renamed");
        assert!(!rows.loose[1].busy, "a quiet frame clears the badge");
        rows.prepare(&sessions, &[], &idle);
        assert!(rows.project_rows.is_empty());
        assert_eq!(rows.loose.len(), 3);
    }

    #[test]
    fn history_pages_search_the_whole_group_before_the_sixty_row_slice() {
        let projects = vec![
            Project {
                name: "Work".into(),
                path: "C:/work".into(),
            },
            Project {
                name: "Elsewhere".into(),
                path: "C:/elsewhere".into(),
            },
        ];
        let mut sessions = Vec::new();
        for index in 0..70 {
            sessions.push(SessionMeta {
                id: format!("loose-{index}"),
                title: format!("Loose {index}"),
                updated: index as f64,
                ..SessionMeta::default()
            });
        }
        for index in 0..65 {
            sessions.push(SessionMeta {
                id: format!("project-{index}"),
                title: format!("Project {index}"),
                cwd: "C:/work".into(),
                updated: index as f64,
                ..SessionMeta::default()
            });
        }
        sessions.push(SessionMeta {
            id: "pinned".into(),
            title: "Pinned result".into(),
            pinned: true,
            ..SessionMeta::default()
        });
        let mut rows = SidebarRows::default();
        rows.prepare(&sessions, &projects, &HashMap::new());

        let (matches, total) = sidebar_history_matches(&rows, PageKind::Conversations, None, "loose 63").unwrap();
        assert_eq!(matches, vec!["loose-63"]);
        assert_eq!(total, 70, "pinned rows stay out of the conversations page");
        assert_eq!(sidebar_history::HISTORY_PAGE_ROWS, 60);

        let (matches, total) =
            sidebar_history_matches(&rows, PageKind::Sessions, Some("C:/work"), "PROJECT 64").unwrap();
        assert_eq!(matches, vec!["project-64"], "page two is searchable before it renders");
        assert_eq!(total, 65);

        let (matches, total) = sidebar_history_matches(&rows, PageKind::Projects, None, "  work ").unwrap();
        assert_eq!(matches, vec!["C:/work"]);
        assert_eq!(total, 2);
    }

    #[test]
    fn single_session_index_refresh_orders_replaces_and_removes_archived_rows() {
        let mut sessions = vec![
            SessionMeta {
                id: "old".into(),
                updated: 1.0,
                ..SessionMeta::default()
            },
            SessionMeta {
                id: "pin".into(),
                updated: 0.0,
                pinned: true,
                ..SessionMeta::default()
            },
        ];
        update_session_index(
            &mut sessions,
            SessionMeta {
                id: "new".into(),
                updated: 2.0,
                ..SessionMeta::default()
            },
        );
        assert_eq!(
            sessions.iter().map(|meta| meta.id.as_str()).collect::<Vec<_>>(),
            ["pin", "new", "old"]
        );
        update_session_index(
            &mut sessions,
            SessionMeta {
                id: "old".into(),
                title: "Changed".into(),
                updated: 3.0,
                ..SessionMeta::default()
            },
        );
        assert_eq!(sessions.len(), 3);
        assert_eq!(sessions[1].title, "Changed");
        update_session_index(
            &mut sessions,
            SessionMeta {
                id: "old".into(),
                archived: true,
                ..SessionMeta::default()
            },
        );
        assert_eq!(sessions.len(), 2);
        assert!(!sessions.iter().any(|meta| meta.id == "old"));
    }

    #[test]
    fn model_call_start_preserves_the_live_lane_for_subsequent_deltas() {
        let mut live = HashMap::from([(
            "one".to_owned(),
            LiveTurn {
                started: 2.0,
                ..Default::default()
            },
        )]);
        for model_call in 1..=2 {
            apply_live_event(&mut live, "one", &AgentEvent::TurnStarted { model_call });
            apply_live_event(&mut live, "one", &AgentEvent::ReasoningDelta { text: "step".into() });
            apply_live_event(&mut live, "one", &AgentEvent::TextDelta { text: "stream".into() });
            assert_eq!(live["one"].assistant_text, "stream");
            assert_eq!(live["one"].reasoning_text, "step");
            assert_eq!(live["one"].model_call, model_call);
            assert_eq!(live["one"].started, 2.0);
        }
        apply_live_event(&mut live, "retired", &AgentEvent::TextDelta { text: "stale".into() });
        assert_eq!(live.len(), 1);
    }

    #[test]
    fn worker_wake_is_coalesced_across_threads_and_rearmed_before_drain() {
        let wake = Arc::new(WorkerWake::default());
        let workers: Vec<_> = (0..32)
            .map(|_| {
                let wake = Arc::clone(&wake);
                thread::spawn(move || usize::from(wake.claim()))
            })
            .collect();
        assert_eq!(
            workers.into_iter().map(|worker| worker.join().unwrap()).sum::<usize>(),
            1
        );
        wake.begin_drain();
        assert!(
            wake.claim(),
            "a producer after begin_drain must leave a wake, even at the final receive"
        );
        assert!(!wake.claim());
    }

    #[test]
    fn bounded_worker_delivery_preserves_fifo_and_disconnect_unblocks_senders() {
        let (tx, rx) = mpsc::sync_channel(WORKER_QUEUE_LIMIT);
        let worker = thread::spawn(move || {
            for index in 0..WORKER_QUEUE_LIMIT * 2 {
                if tx.send(index).is_err() {
                    return;
                }
            }
        });
        for index in 0..WORKER_QUEUE_LIMIT + 1 {
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), index);
        }
        drop(rx);
        worker.join().unwrap();
    }

    #[test]
    fn ellipsis_is_single_line_utf8_safe_and_fits_the_available_width() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, true);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font = FontId::new(13.0, fonts::regular());
            let text = "Unicode \u{4e16}\u{754c} and a very long session title";
            let result = ellipsize_font(ui.ctx(), text, font.clone(), 90.0);
            assert!(result.ends_with('\u{2026}'));
            assert!(line(ui.ctx(), &result, font.clone(), Color32::BLACK).size().x <= 91.0);
            assert!(text.starts_with(result.trim_end_matches('\u{2026}')));
            assert_eq!(ellipsize_font(ui.ctx(), "short", font.clone(), 500.0), "short");
            assert_eq!(ellipsize_font(ui.ctx(), "", font, 0.0), "");
        });
        output.textures_delta.clear();
    }

    #[test]
    fn find_snapshot_cache_invalidates_equal_length_replacements_and_append() {
        let mut find = find::State {
            query: "needle".into(),
            include_work: true,
            ..find::State::default()
        };
        let mut source = Weak::new();
        let mut items = Arc::new(vec![history_note("needle")]);
        refresh_find_snapshot(&mut find, &mut source, &items);
        assert_eq!(find.hit(), Some((0, 0)));
        let allocation = find.matches.as_ptr();
        refresh_find_snapshot(&mut find, &mut source, &items);
        assert_eq!(find.matches.as_ptr(), allocation);
        items = Arc::new(vec![history_note("different")]);
        refresh_find_snapshot(&mut find, &mut source, &items);
        assert!(find.matches.is_empty());
        Arc::make_mut(&mut items).push(history_note("needle"));
        refresh_find_snapshot(&mut find, &mut source, &items);
        assert_eq!(find.hit(), Some((1, 0)));
        find.query = "different".into();
        find.refresh_budgeted(&items, usize::MAX);
        assert_eq!(find.hit(), Some((0, 0)));
    }

    #[test]
    fn notice_details_join_with_the_languages_punctuation() {
        assert_eq!(
            detail_text(
                Language::English,
                "The model could not be saved",
                "无法保存模型",
                &"boom"
            ),
            "The model could not be saved: boom"
        );
        assert_eq!(
            detail_text(
                Language::Chinese,
                "The model could not be saved",
                "无法保存模型",
                &"boom"
            ),
            "无法保存模型：boom"
        );
    }

    #[test]
    fn tray_file_chips_bottom_align_inside_their_row() {
        let mut files = vec![
            TrayFileItem {
                id: 1,
                rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 32.0)),
                name: "notes.md".to_owned(),
                small: String::new(),
                card: false,
                preview: None,
            },
            TrayFileItem {
                id: 2,
                rect: Rect::from_min_size(Pos2::new(108.0, 0.0), Vec2::new(232.0, 158.0)),
                name: "preview.png".to_owned(),
                small: String::new(),
                card: true,
                preview: None,
            },
            TrayFileItem {
                id: 3,
                rect: Rect::from_min_size(Pos2::new(0.0, 166.0), Vec2::new(100.0, 32.0)),
                name: "data.csv".to_owned(),
                small: String::new(),
                card: false,
                preview: None,
            },
        ];
        align_tray_file_chips(&mut files, &[]);
        assert_eq!(files[0].rect.top(), 126.0);
        assert_eq!(files[0].rect.bottom(), 158.0);
        assert_eq!(files[1].rect.top(), 0.0);
        assert_eq!(files[2].rect.top(), 166.0);
    }

    fn event_user(text: &str) -> barehand_core::session::JournalEvent {
        barehand_core::session::JournalEvent::User {
            text: text.to_owned(),
            images: Vec::new(),
            audio: Vec::new(),
            queued: false,
            ts: 0.0,
        }
    }

    fn event_assistant(text: &str) -> barehand_core::session::JournalEvent {
        barehand_core::session::JournalEvent::Assistant {
            text: text.to_owned(),
            ts: 0.0,
        }
    }

    fn event_end() -> barehand_core::session::JournalEvent {
        barehand_core::session::JournalEvent::TurnEnd {
            status: "replied".to_owned(),
            summary: String::new(),
            ts: 0.0,
        }
    }

    #[test]
    fn branching_copies_the_prefix_meta_files_and_snapshot_history() {
        let root = std::env::temp_dir().join(format!("barehand-branch-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = SessionStore::new(Paths::rooted(&root));
        let mut meta = store.create("C:\\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        let doc = transcript::TranscriptDocument::new(vec![
            transcript::system_message("system"),
            transcript::user_message("first", &[]),
            transcript::assistant_message("one"),
            transcript::developer_note("meter"),
            transcript::user_message("second", &[]),
            transcript::assistant_message("two"),
            transcript::developer_note("meter"),
            transcript::user_message("third", &[]),
            transcript::assistant_message("three"),
        ]);
        transcript::save(&files.transcript(), &doc).unwrap();
        for event in [
            event_user("first"),
            event_assistant("one"),
            event_end(),
            event_user("second"),
            event_assistant("two"),
            event_end(),
            event_user("third"),
            event_assistant("three"),
            event_end(),
        ] {
            append_journal(&files, &event).unwrap();
        }
        std::fs::write(files.images().join("0001.png"), b"image").unwrap();
        std::fs::create_dir_all(files.audio()).unwrap();
        std::fs::write(files.audio().join("0001.wav"), b"audio").unwrap();
        std::fs::write(files.outputs().join("out.txt"), b"output").unwrap();
        std::fs::write(files.dir.join("snapshots.json"), b"{\"version\":1,\"entries\":[]}\n").unwrap();
        std::fs::write(files.state_meta(), b"{\"turns\":3}\n").unwrap();
        meta.title = "Original".into();
        meta.project = Some("QA".into());
        meta.provider = Some("provider".into());
        meta.model = Some("model".into());
        meta.effort = Some("high".into());
        meta.connection = Some(barehand_core::session::SessionConnection {
            id: "provider".into(),
            base_url: "https://frozen.invalid/v1".into(),
            ..Default::default()
        });
        meta.pinned = true;
        store.save_meta(&meta).unwrap();
        let request = BranchRequest {
            assistant: 2,
            text: "two".into(),
        };
        let id = branch_session(&store, &meta, &request).unwrap().id;
        assert_ne!(id, meta.id);
        let new_meta = store.load(&id).unwrap();
        assert_eq!(new_meta.title, "Original (branch)");
        assert!(!new_meta.title_auto);
        assert_eq!(new_meta.project.as_deref(), Some("QA"));
        assert_eq!(new_meta.provider.as_deref(), Some("provider"));
        assert_eq!(new_meta.model.as_deref(), Some("model"));
        assert_eq!(new_meta.effort.as_deref(), Some("high"));
        assert_eq!(new_meta.connection, meta.connection);
        assert!(!new_meta.pinned);
        let new_files = store.files(&id).unwrap();
        let new_doc = transcript::load(&new_files.transcript()).unwrap();
        assert_eq!(new_doc.items.len(), 7);
        assert_eq!(transcript::text_of(&new_doc.items[5]), "two");
        let events = read_journal(&new_files);
        assert_eq!(events.len(), 6);
        assert!(matches!(
            events[5],
            barehand_core::session::JournalEvent::TurnEnd { .. }
        ));
        assert_eq!(read_journal(&files).len(), 9);
        assert_eq!(std::fs::read(new_files.images().join("0001.png")).unwrap(), b"image");
        assert_eq!(std::fs::read(new_files.audio().join("0001.wav")).unwrap(), b"audio");
        assert_eq!(std::fs::read(new_files.outputs().join("out.txt")).unwrap(), b"output");
        assert_eq!(
            std::fs::read(new_files.dir.join("snapshots.json")).unwrap(),
            b"{\"version\":1,\"entries\":[]}\n"
        );
        assert_eq!(std::fs::read(new_files.state_meta()).unwrap(), b"{\"turns\":3}\n");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_stale_reply_does_not_create_a_branch() {
        let root = std::env::temp_dir().join(format!("barehand-branch-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = SessionStore::new(Paths::rooted(&root));
        let meta = store.create("C:\\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        transcript::save(
            &files.transcript(),
            &transcript::TranscriptDocument::new(vec![
                transcript::user_message("first", &[]),
                transcript::assistant_message("one"),
            ]),
        )
        .unwrap();
        append_journal(&files, &event_user("first")).unwrap();
        append_journal(&files, &event_assistant("one")).unwrap();
        append_journal(&files, &event_end()).unwrap();
        let request = BranchRequest {
            assistant: 1,
            text: "other".into(),
        };
        assert!(branch_session(&store, &meta, &request).is_err());
        assert_eq!(store.list().len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn export_file_names_strip_reserved_characters() {
        assert_eq!(export_file_name("A/B: C?", "s_1", "md"), "barehand-A-B-C.md");
        assert_eq!(export_file_name("  .  ", "s_1", "html"), "barehand-s_1.html");
    }

    #[test]
    fn sent_history_walks_and_restores_the_draft() {
        let history = ["newest", "older"];
        let mut nav: Option<HistoryNav> = None;
        let mut composer = "half typed".to_owned();
        assert!(history_step(history.iter().copied(), &mut nav, &mut composer, true));
        assert_eq!(composer, "newest");
        assert_eq!(nav.as_ref().map(|nav| nav.index), Some(0));
        assert!(history_step(history.iter().copied(), &mut nav, &mut composer, true));
        assert_eq!(composer, "older");
        assert!(!history_step(history.iter().copied(), &mut nav, &mut composer, true));
        assert!(history_step(history.iter().copied(), &mut nav, &mut composer, false));
        assert_eq!(composer, "newest");
        assert!(history_step(history.iter().copied(), &mut nav, &mut composer, false));
        assert_eq!(composer, "half typed");
        assert!(nav.is_none());
        assert!(!history_step(history.iter().copied(), &mut nav, &mut composer, false));
        assert!(!history_step(std::iter::empty(), &mut nav, &mut composer, true));
    }

    #[test]
    fn sent_history_puts_this_conversation_before_other_sent_texts() {
        let user = |text: &str, queued: bool| ConvItem::User {
            text: text.to_owned(),
            images: Vec::new(),
            audio: Vec::new(),
            queued,
            ts: 0.0,
            user_index: 0,
        };
        let items = vec![
            user("first", false),
            user("second", false),
            user("queued", true),
            user("first", false),
        ];
        let global = vec!["second".to_owned(), "third".to_owned()];
        assert_eq!(
            sent_history_entries(&items, &global).collect::<Vec<_>>(),
            vec!["first", "second", "third"]
        );
    }

    #[test]
    fn returned_image_survives_reload_without_embedding_pixels_or_following_paths() {
        let ctx = Context::default();
        let session = crate::test_support::TempSession::new();
        let dir = session.files.images();
        image::RgbaImage::new(2, 2).save(dir.join("1.png")).unwrap();
        let mut draft = ComposerDraft::default();
        let mut next = 10;
        let message = outbox::WaitingMessage {
            id: 1,
            text: String::new(),
            mode: outbox::WaitingMode::Queue,
            attachments: vec![outbox::WaitingAttachment::Image {
                name: "screen.png".into(),
                stored: "1.png".into(),
            }],
        };
        assert!(draft.append_waiting(&ctx, message, Some(&dir), &mut next).is_empty());
        let mut saved = store_draft(&draft.text, &draft.attachments).unwrap();
        saved.files.push(crate::drafts::StoredFile::ReturnedImage {
            name: "outside".into(),
            stored: "../images/1.png".into(),
        });
        let restored = restore_stored_draft(saved, &mut next, Some((&ctx, &dir))).unwrap();
        assert_eq!(restored.attachments.len(), 1);
        assert_eq!(restored.attachments[0].display_name(), "screen.png");
        assert_eq!(next, 12);
    }

    #[test]
    fn unsent_followups_preserve_existing_text_order_and_files() {
        let ctx = Context::default();
        let mut draft = ComposerDraft {
            text: "still typing".into(),
            ..Default::default()
        };
        let mut next = 42;
        for (id, mode) in [outbox::WaitingMode::Steer, outbox::WaitingMode::Queue]
            .into_iter()
            .enumerate()
        {
            let message = outbox::WaitingMessage {
                id: id as u64,
                text: format!("follow-up {id}"),
                mode,
                attachments: vec![outbox::WaitingAttachment::File(Arc::new(outbox::QueuedFile {
                    name: format!("{id}.txt"),
                    size: 1,
                    content: outbox::QueuedFileContent::Text(id.to_string()),
                }))],
            };
            assert!(draft.append_waiting(&ctx, message, None, &mut next).is_empty());
        }
        assert_eq!(draft.text, "still typing\nfollow-up 0\nfollow-up 1");
        assert_eq!(next, 44);
        let saved = store_draft(&draft.text, &draft.attachments).unwrap();
        let restored = restore_stored_draft(saved, &mut next, None).unwrap();
        assert_eq!(restored.attachments[0].display_name(), "0.txt");
        assert_eq!(restored.attachments[1].display_name(), "1.txt");
    }

    #[test]
    fn draft_snapshots_keep_text_and_files_only() {
        let file = attachments::PendingAttachment {
            id: 1,
            kind: attachments::PendingKind::File(attachments::PendingFile {
                name: "notes.md".to_owned(),
                size: 4,
                content: attachments::PendingFileContent::Text("text".to_owned()),
            }),
        };
        let snapshot = store_draft("hello", &[file]).unwrap();
        assert_eq!(snapshot.text, "hello");
        assert_eq!(snapshot.files.len(), 1);
        let mut next_id = 7;
        let draft = restore_stored_draft(snapshot, &mut next_id, None).unwrap();
        assert_eq!(draft.text, "hello");
        assert_eq!(draft.attachments.len(), 1);
        assert_eq!(next_id, 8);
        let attachments::PendingKind::File(restored) = &draft.attachments[0].kind else {
            panic!("expected a file");
        };
        assert_eq!(restored.name, "notes.md");
        assert!(matches!(
            restored.content,
            attachments::PendingFileContent::Text(ref text) if text == "text"
        ));
        assert!(store_draft("", &[]).is_none());
        let missing = crate::drafts::StoredDraft {
            text: "kept".to_owned(),
            files: vec![crate::drafts::StoredFile::Path {
                name: "gone.csv".to_owned(),
                size: 1,
                path: "C:\\barehand\\a-file-that-does-not-exist.csv".to_owned(),
            }],
        };
        let restored = restore_stored_draft(missing, &mut next_id, None).unwrap();
        assert_eq!(restored.text, "kept");
        assert!(restored.attachments.is_empty());
    }

    #[test]
    fn sidebar_ranks_drafts_between_unread_and_the_rest() {
        let row = |id: &str, busy, unread, draft, updated| SidebarSession {
            id: id.to_owned(),
            title: id.to_owned(),
            updated,
            busy,
            unread,
            failed: false,
            draft,
            pinned: false,
        };
        let mut rows = vec![
            row("rest", false, false, false, 100.0),
            row("draft", false, false, true, 1.0),
            row("unread", false, true, false, 1.0),
            row("busy", true, false, false, 1.0),
        ];
        sort_sidebar_sessions(&mut rows);
        let order: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(order, ["busy", "unread", "draft", "rest"]);
    }

    #[test]
    fn folded_conversations_prioritize_working_over_unread() {
        let row = |id: &str, busy, unread| SidebarSession {
            id: id.to_owned(),
            title: id.to_owned(),
            updated: 1.0,
            busy,
            unread,
            failed: false,
            draft: false,
            pinned: false,
        };
        let rows = vec![
            row("working", true, false),
            row("finished", false, true),
            row("rest", false, false),
        ];
        assert_eq!(conversations_activity(&rows), (1, 1));
        let rows = vec![row("finished", false, true), row("also", false, true)];
        assert_eq!(conversations_activity(&rows), (0, 2));
    }

    #[test]
    fn last_folder_matches_only_an_existing_configured_project() {
        let root = std::env::temp_dir().join(format!("barehand-last-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let projects = vec![Project {
            name: "work".to_owned(),
            path: root.to_string_lossy().into_owned(),
        }];
        assert_eq!(
            project_name_for_folder(&projects, &root.to_string_lossy()),
            Some("work".to_owned())
        );
        assert_eq!(project_name_for_folder(&projects, "C:\\barehand\\missing-folder"), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn archived_session_belongs_by_project_name_or_folder() {
        let by_name = SessionMeta {
            id: "named".to_owned(),
            cwd: "C:\\somewhere\\else".to_owned(),
            project: Some("Work".to_owned()),
            ..SessionMeta::default()
        };
        assert!(session_belongs_to_project(&by_name, "Work", "C:\\work\\project"));
        let by_folder = SessionMeta {
            id: "folder".to_owned(),
            cwd: "C:\\work\\project".to_owned(),
            project: None,
            ..SessionMeta::default()
        };
        assert!(session_belongs_to_project(&by_folder, "Renamed", "C:\\work\\project"));
        assert!(!session_belongs_to_project(&by_folder, "Work", "C:\\work\\other"));
    }

    #[test]
    fn composer_highlights_only_for_drags_over_its_own_surface() {
        assert!(composer_drop_highlight(true, false));
        assert!(!composer_drop_highlight(false, false));
        assert!(!composer_drop_highlight(true, true));
    }

    #[test]
    fn queued_file_attachments_become_part_of_the_next_prompt() {
        let message = outbox::WaitingMessage {
            id: 7,
            text: "look".to_owned(),
            mode: outbox::WaitingMode::Queue,
            attachments: vec![
                outbox::WaitingAttachment::Image {
                    name: "photo.png".to_owned(),
                    stored: "0001.png".to_owned(),
                },
                outbox::WaitingAttachment::File(Arc::new(outbox::QueuedFile {
                    name: "notes.md".to_owned(),
                    size: 2,
                    content: outbox::QueuedFileContent::Text("hi".to_owned()),
                })),
                outbox::WaitingAttachment::File(Arc::new(outbox::QueuedFile {
                    name: "report.pdf".to_owned(),
                    size: 0,
                    content: outbox::QueuedFileContent::Path(PathBuf::from(r"C:\work\report.pdf")),
                })),
            ],
        };
        let expected = format!(
            "look\n\n{}\n\n{}",
            attachments::file_block("notes.md", "hi"),
            attachments::quote_path(Path::new(r"C:\work\report.pdf"))
        );
        assert_eq!(queued_outgoing_text(&message, false), expected);
        let image_only = outbox::WaitingMessage {
            id: 8,
            text: String::new(),
            mode: outbox::WaitingMode::Queue,
            attachments: vec![outbox::WaitingAttachment::Image {
                name: "photo.png".to_owned(),
                stored: "0001.png".to_owned(),
            }],
        };
        assert_eq!(queued_outgoing_text(&image_only, false), "");
    }

    #[test]
    fn sidebar_filter_matches_titles_projects_and_archived_content() {
        let root = std::env::temp_dir().join(format!(
            "barehand-sidebar-filter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let work = root.join("Work");
        std::fs::create_dir_all(&work).unwrap();
        let projects = vec![Project {
            name: "Work".to_owned(),
            path: work.to_string_lossy().into_owned(),
        }];
        let sessions = vec![
            SessionMeta {
                id: "1".to_owned(),
                title: "Fix login".to_owned(),
                project: Some("Work".to_owned()),
                updated: 3.0,
                ..SessionMeta::default()
            },
            SessionMeta {
                id: "2".to_owned(),
                title: "Other".to_owned(),
                project: Some("Site".to_owned()),
                archived: true,
                updated: 2.0,
                ..SessionMeta::default()
            },
            SessionMeta {
                id: "3".to_owned(),
                title: "Notes".to_owned(),
                archived: true,
                updated: 1.0,
                ..SessionMeta::default()
            },
        ];
        let hits = vec![ContentHit {
            session_id: "3".to_owned(),
            line: "the needle appears".to_owned(),
        }];
        let titles = |query: &str| -> Vec<String> {
            filter_sidebar_sessions(&sessions, &projects, if query == "needle" { &hits } else { &[] }, query)
                .into_iter()
                .map(|row| row.id)
                .collect()
        };
        assert_eq!(titles("login"), vec!["1"]);
        assert_eq!(titles("work"), vec!["1"]);
        assert_eq!(titles("site"), vec!["2"]);
        assert_eq!(titles("needle"), vec!["3"]);
        assert!(titles("missing").is_empty());
        let archived = filter_sidebar_sessions(&sessions, &projects, &hits, "needle");
        assert!(archived[0].detail.contains("archived"));
        assert!(archived[0].detail.contains("the needle appears"));
        let clipped = [ContentHit {
            session_id: "3".into(),
            line: "a clipped preview…".into(),
        }];
        assert_eq!(
            filter_sidebar_sessions(&sessions, &projects, &clipped, "a very long search query")[0].id,
            "3"
        );
        assert_eq!(
            filtered_sidebar_projects(&projects, "work")
                .iter()
                .map(|project| project.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Work"]
        );
        assert!(filtered_sidebar_projects(&projects, "gone").is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn narrow_navigation_never_consumes_the_reading_column() {
        for width in [420.0, 720.0, 760.0] {
            for preferred in [false, true] {
                for drawer in [false, true] {
                    assert!(!dock_sidebar(width, preferred, drawer));
                }
            }
        }
        assert!(dock_sidebar(1120.0, true, false));
        assert!(!dock_sidebar(1120.0, true, true));
        assert!(dock_sidebar(1600.0, true, true));
        assert!(!dock_sidebar(1600.0, false, false));
    }

    #[test]
    fn workbench_opening_does_not_rewrap_the_log_while_the_sidebar_slides() {
        use crate::gui::conversation::log_column;

        let sidebar = 264.0;
        let drawer_preferred = 420.0;
        for width in [1280.0, 1320.0, 1600.0] {
            // Closed Workbench: the sidebar is docked (for these widths).
            let sidebar_before = if dock_sidebar(width, true, false) { sidebar } else { 0.0 };
            let (_, main_before) = main_drawer_widths(width, 0.0, sidebar_before);
            let before = log_column(main_before, main_before);
            assert_eq!(
                before.content_width, 760.0,
                "the test widths start with a capped log column ({width})"
            );

            // Open Workbench at or below 1320: the sidebar leaves as an overlay. Above it, the
            // sidebar stays docked. Either way the settled column is still at its 760 px cap.
            let sidebar_after = if dock_sidebar(width, true, true) { sidebar } else { 0.0 };
            let (_, main_after) = main_drawer_widths(
                width,
                drawer_settled_width(width, sidebar_after, drawer_preferred),
                sidebar_after,
            );
            let after = log_column(main_after, main_after);
            assert_eq!(
                after.content_width, 760.0,
                "opening the Workbench must not move a capped column below its cap ({width})"
            );

            // Walk the sidebar animation, including the frame where the drawer has already
            // taken its width but the departing sidebar still narrows the page. The wrap width
            // must stay at the settled value on every frame.
            let sidebar_stays = dock_sidebar(width, true, true);
            for progress in [1.0, 0.75, 0.5, 0.25, 0.0] {
                let sidebar_layout = if sidebar_stays {
                    sidebar_after
                } else {
                    sidebar_before * progress
                };
                let visible = (main_after + sidebar_after - sidebar_layout).max(0.0);
                let column = log_column(main_after, visible);
                assert_eq!(
                    column.content_width, after.content_width,
                    "the log rewrapped mid-slide at window width {width}, sidebar progress {progress}"
                );
            }
        }

        // A narrower window settles below the cap. That is one reflow when the drawer opens, but
        // the in-between frames keep the settled wrap width instead of following the sidebar.
        let settled = main_drawer_widths(1120.0, drawer_settled_width(1120.0, 0.0, drawer_preferred), 0.0).1;
        let column = log_column(settled, settled);
        assert!(column.content_width < 760.0);
        for visible in [settled - 264.0, settled - 132.0, settled] {
            assert_eq!(
                log_column(settled, visible).content_width,
                column.content_width,
                "a below-cap column rewrapped mid-slide"
            );
        }
    }

    #[test]
    fn workbench_slide_moves_log_and_composer_without_a_jump_or_rewrap() {
        let window_right = 1440.0;
        let target_width = 420.0;
        let sidebar = 264.0;
        let measure_dock_w = 700.0;
        for progress in [0.0, 0.05, 0.2, 0.4, 0.6, 0.8, 0.95, 1.0] {
            let (main_right, translate_x) = workbench_slide_geometry(window_right, target_width, progress, false);
            let drawer_left_on_screen = window_right - target_width + translate_x;
            assert!(
                (main_right - drawer_left_on_screen).abs() < 1e-4,
                "page right edge and drawer left edge must meet at progress {progress}"
            );
            let main_rect = Rect::from_min_max(Pos2::new(sidebar, 0.0), Pos2::new(main_right, 800.0));
            let (dock_x, dock_w) = session_slide_dock(main_rect, measure_dock_w, true);
            assert_eq!(dock_w, measure_dock_w, "Composer never rewraps mid-slide");
            assert!(
                dock_x >= main_rect.left(),
                "the Composer never slides under the sidebar"
            );
            // At rest the box is clamped to the page instead of being covered by the drawer.
            let (_, rest_w) = session_slide_dock(main_rect, measure_dock_w, false);
            assert!(rest_w <= main_rect.width().max(1.0));
        }
        // Endpoints coincide exactly with the settled layout on both sides.
        let (closed_right, closed_dx) = workbench_slide_geometry(window_right, target_width, 0.0, false);
        assert_eq!(closed_right, window_right);
        assert_eq!(closed_dx, target_width);
        let (open_right, open_dx) = workbench_slide_geometry(window_right, target_width, 1.0, false);
        assert_eq!(open_right, window_right - target_width);
        assert_eq!(open_dx, 0.0);

        // Narrow screens keep the page in place and overlay-slide the drawer instead.
        for progress in [0.0, 0.5, 1.0] {
            let (main_right, dx) = workbench_slide_geometry(420.0, 420.0, progress, true);
            assert_eq!(main_right, 420.0);
            assert!((420.0 - 420.0 + dx - (420.0 - 420.0 * progress)).abs() < 1e-4);
        }

        // The exit slide keeps the width the drawer settled at. Sizing it from the closed layout
        // (which has no drawer) collapses it to zero on the click frame, and the page jumps back
        // with no animation at all.
        let settled = drawer_settled_width(window_right, sidebar, target_width);
        assert!(settled > 0.0);
        let (_, open_main) = main_drawer_widths(window_right, settled, sidebar);
        let (_, closed_main) = main_drawer_widths(window_right, 0.0, sidebar);
        assert!(closed_main > open_main, "closing the drawer widens the page");
        for progress in [1.0, 0.75, 0.5, 0.25, 0.0] {
            let (main_right, translate_x) = workbench_slide_geometry(window_right, settled, progress, false);
            let expected = window_right - settled * progress;
            assert!(
                (main_right - expected).abs() < 1e-3,
                "exit keeps the settled width at {progress}"
            );
            assert!((translate_x - settled * (1.0 - progress)).abs() < 1e-3);
        }
    }

    #[test]
    fn workbench_slide_clock_is_nonlinear_and_reversible() {
        let ctx = Context::default();
        barehand_ui::motion::set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let tick = |t: f64, target: f32| {
            let mut value = 0.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(t),
                    predicted_dt: 1.0 / 60.0,
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    value = barehand_ui::motion::fraction_with(
                        ui.ctx(),
                        Id::unique("wb-clock-test"),
                        target,
                        barehand_ui::motion::CALM_SECONDS,
                    );
                },
            );
            output.textures_delta.clear();
            value
        };
        // First use primes at the initial target (closed = 0).
        assert_eq!(tick(1.0, 0.0), 0.0);
        // Opening samples at equal 20 ms steps on CALM_SECONDS (0.26 s).
        let samples: Vec<f32> = (1..=8).map(|i| tick(1.0 + f64::from(i) * 0.02, 1.0)).collect();
        assert!(
            samples[1] > 0.3,
            "expected non-linear deceleration, got {:?}",
            samples[1]
        );
        assert!(samples[0] < samples[1] && samples[1] < samples[7]);
        assert!(samples[1] - samples[0] > samples[6] - samples[5]);
        // Reversing mid-flight starts from the current value and moves downwards from the next step.
        let mid = tick(1.2, 0.0);
        let next = tick(1.22, 0.0);
        assert!(
            next < mid && mid < 1.0,
            "reversal heads down from current value: next {next}, mid {mid}"
        );
        assert_eq!(tick(2.5, 0.0), 0.0);
    }

    #[test]
    fn foreground_overlays_own_pointer_input_over_the_main_page() {
        let ctx = Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0));
        for _ in 0..2 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![egui::Event::PointerMoved(Pos2::new(50.0, 50.0))],
                    ..Default::default()
                },
                |ui| {
                    ui.allocate_rect(screen, Sense::hover());
                    egui::Area::new(Id::unique("overlay-input-test"))
                        .order(egui::Order::Foreground)
                        .fixed_pos(Pos2::ZERO)
                        .show(&ctx, |ui| {
                            let _ = ui.allocate_exact_size(Vec2::new(100.0, 100.0), Sense::click());
                        });
                },
            );
            output.textures_delta.clear();
        }

        // The overlay was registered on the previous pass, exactly as Settings is when the log
        // draws underneath it. A wheel there must not cancel the log's reading anchor or pin its
        // offset; a wheel on the page outside the overlay still belongs to the page.
        assert!(!pointer_owns_main_layer(&ctx, Pos2::new(50.0, 50.0)));
        assert!(pointer_owns_main_layer(&ctx, Pos2::new(200.0, 200.0)));
    }

    #[test]
    fn toast_motion_sleeps_on_the_readable_plateau_and_respects_reduced_motion() {
        let started = Instant::now();
        let toast = Toast {
            text: "saved".into(),
            started,
            until: started + Duration::from_secs(4),
            mark: None,
            session: None,
        };
        assert_eq!(toast_frame(&toast, started, true), (0.0, Duration::ZERO));
        let (alpha, delay) = toast_frame(&toast, started + Duration::from_millis(80), true);
        assert!(alpha > 0.0 && alpha < 1.0);
        assert_eq!(delay, Duration::ZERO);
        let (alpha, delay) = toast_frame(&toast, started + Duration::from_secs(1), true);
        assert_eq!(alpha, 1.0);
        assert!(delay > Duration::from_secs(2));
        let (alpha, delay) = toast_frame(&toast, toast.until - Duration::from_millis(80), true);
        assert!(alpha > 0.0 && alpha < 1.0);
        assert_eq!(delay, Duration::ZERO);
        assert_eq!(toast_frame(&toast, started, false), (1.0, Duration::from_secs(4)));
        assert_eq!(toast_frame(&toast, toast.until, true).0, 0.0);
    }

    #[test]
    fn finished_turn_text_names_success_and_outcome_detail() {
        let outcome = |status: TurnStatus, summary: &str| TurnOutcome {
            status,
            summary: summary.to_owned(),
            final_text: String::new(),
            model_calls: 0,
        };
        assert_eq!(
            turn_done_text("Plan", &outcome(TurnStatus::Replied, "")),
            "“Plan” is done"
        );
        assert_eq!(
            turn_done_text("Plan", &outcome(TurnStatus::Error, "rate limited\nretry later")),
            "“Plan” failed: rate limited retry later"
        );
        assert_eq!(
            turn_done_text("Plan", &outcome(TurnStatus::Interrupted, "")),
            "“Plan” was stopped"
        );
        let long = turn_done_text("Plan", &outcome(TurnStatus::Error, &"word ".repeat(60)));
        assert!(long.ends_with('…'));
    }

    #[test]
    fn composer_hints_capitalize_actions_and_mark_keys_as_code() {
        let parts = composer_hint_parts(Language::English, false, false, true, false);
        let text: String = parts.iter().map(|part| part.text.as_str()).collect();
        assert_eq!(text, "EnterSend·Ctrl+EnterSide Send·Shift+EnterNew Line");
        assert!(
            parts
                .iter()
                .filter(|part| part.code)
                .map(|part| part.text.as_str())
                .eq(["Enter", "Ctrl+Enter", "Shift+Enter"])
        );
        let running = composer_hint_parts(Language::English, true, false, true, true);
        let text: String = running.iter().map(|part| part.text.as_str()).collect();
        assert_eq!(text, "EnterQueue·EscStop");
        let chinese_stop = composer_hint_parts(Language::Chinese, false, true, true, false);
        assert!(chinese_stop.iter().any(|part| part.text == "停止过问"));
        let chinese_running = composer_hint_parts(Language::Chinese, false, true, false, false);
        assert!(chinese_running.iter().any(|part| part.text == "过问运行中"));
        let side_send = composer_hint_parts(Language::Chinese, false, false, true, false);
        assert!(side_send.iter().any(|part| part.text == "过问"));
    }

    #[test]
    fn every_picker_selection_is_staged_until_the_menu_closes() {
        assert!(picker_choice_is_staged(&model_picker::PickerChoice::Effort(
            "high".into()
        )));
        assert!(picker_choice_is_staged(&model_picker::PickerChoice::Model(0)));
        assert!(picker_choice_is_staged(&model_picker::PickerChoice::Custom(
            "model".into()
        )));
        assert!(!picker_choice_is_staged(&model_picker::PickerChoice::ToggleFavorite(0)));
    }

    #[test]
    fn model_chip_falls_only_the_icon_and_name_before_it_returns() {
        assert_eq!(model_chip_chevron(0.0), 0.0);
        assert!((model_chip_chevron(1.0) + std::f32::consts::PI).abs() < 1e-5);
        assert!(model_chip_chevron(0.5) < model_chip_chevron(0.25));

        let early = 0.25;
        let icon = model_chip_drop(early, MODEL_CHIP_ICON_START, 2.0);
        let name = model_chip_drop(early, MODEL_CHIP_NAME_START, 2.3);
        assert!(icon > name);
        assert!(model_chip_swing(0.25, MODEL_CHIP_NAME_START, -4.0) < 0.0);

        let later = 0.5;
        let icon = model_chip_drop(later, MODEL_CHIP_ICON_START, 2.0);
        let name = model_chip_drop(later, MODEL_CHIP_NAME_START, 2.3);
        assert!(icon > name && name > 0.0);
        assert_eq!(model_chip_drop(1.0, MODEL_CHIP_ICON_START, 2.0), 1.0);
        assert_eq!(model_chip_drop(1.0, MODEL_CHIP_NAME_START, 2.3), 1.0);
        assert!(model_chip_swing(1.0, MODEL_CHIP_NAME_START, -4.0).abs() < 1e-4);
    }

    #[test]
    fn model_chip_effort_becomes_hide_and_hover_is_a_highlight() {
        assert_eq!(model_chip_tail_label(false, Some("High"), "Hide"), "High");
        assert_eq!(model_chip_tail_label(true, Some("High"), "Hide"), "Hide");
        assert_eq!(model_chip_tail_label(true, None, "Hide"), "Hide");
        assert_eq!(model_chip_tail_label(false, None, "Hide"), "");

        let ink = Color32::from_rgb(0x18, 0x18, 0x1b);
        let accent = Color32::from_rgb(0x2f, 0x6f, 0xed);
        assert_eq!(model_chip_color(ink, accent, 0.0), ink);
        assert_eq!(model_chip_color(ink, accent, 1.0), accent);
        assert_ne!(model_chip_color(ink, accent, 0.5), ink);
    }

    #[test]
    fn model_chip_hit_area_shrinks_to_the_tail_while_the_picker_is_open() {
        let chip = Rect::from_min_size(Pos2::new(100.0, 200.0), Vec2::new(200.0, 28.0));
        let tail_x = 245.0;
        let open = model_chip_hit_rect(chip, tail_x, false, true);
        assert_eq!(open.left(), tail_x);
        assert_eq!(open.max, chip.max);
        assert!(!open.contains(Pos2::new(110.0, 214.0)), "the mark has fallen");
        assert!(!open.contains(Pos2::new(220.0, 214.0)), "the name has fallen");
        assert!(open.contains(Pos2::new(260.0, 214.0)));
        assert_eq!(model_chip_hit_rect(chip, tail_x, false, false), chip);
        assert_eq!(model_chip_hit_rect(chip, tail_x, true, true), chip);
    }

    fn assistant_reply(text: &str, final_reply: bool, ts: f64) -> ConvItem {
        ConvItem::Assistant {
            text: text.to_owned(),
            ts,
            final_reply,
        }
    }

    #[test]
    fn the_finished_reply_anchor_uses_the_reply_after_the_latest_user() {
        let mut items = vec![
            optimistic_user("first", 0.0, 0),
            assistant_reply("done", true, 1.0),
            optimistic_user("second", 2.0, 1),
        ];
        assert_eq!(
            final_reply_after_last_user(&items, "done"),
            None,
            "an older reply with the same text is before the newest user message"
        );
        assert_eq!(last_final_reply_index(&items, "done"), Some(1));
        items.push(assistant_reply("done", true, 3.0));
        assert_eq!(final_reply_after_last_user(&items, "done"), Some(3));
        assert_eq!(persisted_final_replies(&items, 3, "done"), 1);
        assert_eq!(persisted_final_replies(&items, 2, "done"), 1);
        assert_eq!(persisted_final_replies(&items, 1, "done"), 0);
    }

    #[test]
    fn an_optimistic_final_is_removed_from_the_tail_when_history_acknowledges_it() {
        let persisted = [history_note("persisted")];
        let mut optimistic = vec![assistant_reply("done", true, 2.0), optimistic_user("next", 3.0, 1)];
        let mut items = Arc::new(
            persisted
                .iter()
                .cloned()
                .chain(optimistic.iter().cloned())
                .collect::<Vec<_>>(),
        );
        assert!(remove_optimistic_final(&mut items, 1, &mut optimistic, "done"));
        assert_eq!(optimistic.len(), 1);
        assert!(matches!(&optimistic[0], ConvItem::User { text, .. } if text == "next"));
        assert_eq!(items.len(), 2);
        assert!(matches!(&items[1], ConvItem::User { text, .. } if text == "next"));
        assert!(!remove_optimistic_final(&mut items, 1, &mut optimistic, "done"));
    }

    fn test_connection(id: &str, service_id: &str, connected: bool, models: Vec<ModelEntry>) -> ResolvedConnection {
        let service = barehand_core::models::SERVICES
            .iter()
            .find(|service| service.id == service_id)
            .expect("a built-in service");
        ResolvedConnection {
            id: id.to_owned(),
            label: id.to_owned(),
            service,
            config: None,
            base_url: format!("https://{id}.invalid/v1"),
            style: service.api_style,
            api_key: connected.then(|| "sk-test".to_owned()),
            key_error: None,
            key_env: None,
            connected,
            models,
            default_model: None,
        }
    }

    fn test_model(id: &str, context_window: Option<u32>, efforts: &[&str]) -> ModelEntry {
        ModelEntry {
            id: id.to_owned(),
            label: id.to_owned(),
            context_window,
            efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
            reasoning: !efforts.is_empty(),
            ..ModelEntry::default()
        }
    }

    fn test_meta(provider: &str, model: &str, effort: Option<&str>) -> SessionMeta {
        SessionMeta {
            id: "session-1".into(),
            provider: Some(provider.into()),
            model: Some(model.into()),
            effort: effort.map(str::to_owned),
            ..SessionMeta::default()
        }
    }

    /// The two connections a mid-turn switch moves between: `first` (old) and `second` (new).
    fn switch_connections(second_connected: bool) -> Vec<ResolvedConnection> {
        vec![
            test_connection(
                "first",
                "deepseek",
                true,
                vec![test_model("old-model", Some(1_000_000), &["low", "high"])],
            ),
            test_connection(
                "second",
                "deepseek",
                second_connected,
                vec![test_model("new-model", Some(1_000_000), &["low", "medium", "high"])],
            ),
        ]
    }

    #[test]
    fn a_queued_turn_uses_the_model_and_effort_chosen_mid_turn() {
        let connections = switch_connections(true);
        let config = Config::default();
        // The turn ended on `first`, then the person switched to `second/new-model` with `high`
        // while it ran; the saved metadata carries the new choice.
        let mut meta = test_meta("second", "new-model", Some("high"));
        meta.connection = Some(barehand_core::session::SessionConnection {
            id: "first".into(),
            service: "deepseek".into(),
            base_url: "https://first.invalid/v1".into(),
            style: barehand_core::models::ApiStyle::Chat,
            ..Default::default()
        });
        let prepared = prepare_next_waiting(meta, &connections, &config, true).expect("the queued turn prepares");
        assert_eq!(prepared.meta.provider.as_deref(), Some("second"));
        assert_eq!(prepared.meta.model.as_deref(), Some("new-model"));
        assert_eq!(prepared.meta.effort.as_deref(), Some("high"));
        assert_eq!(prepared.effort.as_deref(), Some("high"));
        assert_eq!(prepared.choice.reference.provider, "second");
        assert_eq!(prepared.choice.reference.model, "new-model");
        // The stale snapshot of the old connection is replaced by the new one.
        let snapshot = prepared.meta.connection.as_ref().expect("a connection snapshot");
        assert_eq!(snapshot.id, "second");
        assert_eq!(snapshot.base_url, "https://second.invalid/v1");
    }

    #[test]
    fn a_queued_turn_routes_to_the_new_connection_not_the_old_one() {
        let connections = switch_connections(true);
        let config = Config::default();
        let meta = test_meta("second", "new-model", None);
        let prepared = prepare_next_waiting(meta, &connections, &config, true).expect("the queued turn prepares");
        let connection = connections
            .get(prepared.choice.connection_index)
            .expect("the new connection");
        let (style, base_url, _) = turn_wire(prepared.meta.connection.as_ref(), connection);
        assert_eq!(style, barehand_core::models::ApiStyle::Chat);
        assert_eq!(base_url, "https://second.invalid/v1");
    }

    #[test]
    fn a_failed_model_connection_switch_is_reported_instead_of_falling_back_to_the_old_connection() {
        let config = Config::default();
        // The person picked `second/new-model` while the first turn ran on `first`; `second` is no
        // longer connected. The queued message must not fall back to `first/old-model`.
        let meta = test_meta("second", "new-model", None);
        let error = prepare_next_waiting(meta.clone(), &switch_connections(false), &config, true)
            .expect_err("the unconnected switch must fail");
        assert!(
            matches!(
                error,
                PrepareNextError::Unresolved(ModelResolveError::NotConnected { .. })
            ),
            "{error:?}"
        );
        // The same switch prepares normally once `second` is connected again.
        let prepared = prepare_next_waiting(meta.clone(), &switch_connections(true), &config, true)
            .expect("the connected switch prepares");
        assert_eq!(prepared.choice.reference.provider, "second");
        // A connection that no longer exists at all is an error too, not a fallback.
        let removed = test_meta("gone", "new-model", None);
        let error = prepare_next_waiting(removed, &switch_connections(true), &config, true)
            .expect_err("the missing connection must fail");
        assert!(
            matches!(
                error,
                PrepareNextError::Unresolved(ModelResolveError::UnknownConnection(_))
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_connected_connection_without_a_key_or_context_window_fails_with_a_typed_error() {
        let config = Config::default();
        let mut connections = switch_connections(true);
        connections[1].connected = true;
        connections[1].api_key = None;
        // resolve_model refuses an unconnected connection; a connected one missing its key is
        // caught by the turnable check.
        let error = prepare_next_waiting(test_meta("second", "new-model", None), &connections, &config, true)
            .expect_err("a missing API key must fail");
        assert!(matches!(error, PrepareNextError::Unusable(_)), "{error:?}");
        assert!(error.to_string().contains("API key"), "{error}");

        let connections = vec![
            test_connection(
                "first",
                "deepseek",
                true,
                vec![test_model("old-model", Some(1_000_000), &[])],
            ),
            test_connection("second", "deepseek", true, vec![test_model("no-window", None, &[])]),
        ];
        let error = prepare_next_waiting(test_meta("second", "no-window", None), &connections, &config, true)
            .expect_err("a missing context window must fail");
        assert!(matches!(error, PrepareNextError::Unusable(_)), "{error:?}");
        assert!(error.to_string().contains("context window"), "{error}");
    }

    #[test]
    fn a_queued_turn_without_a_saved_model_uses_the_default_and_without_any_is_typed() {
        let connections = switch_connections(true);
        let mut config = Config::default();
        let unsaved = || SessionMeta {
            id: "session-1".into(),
            ..SessionMeta::default()
        };
        // No saved model and no usable connection: nothing can be sent.
        let error = prepare_next_waiting(unsaved(), &[], &config, true).expect_err("no model means no turn");
        assert_eq!(error, PrepareNextError::NoModel);
        // A saved model is never replaced by the default when its own connection is gone.
        config.default_model = Some("first/old-model".into());
        let error = prepare_next_waiting(test_meta("gone", "new-model", None), &connections, &config, true)
            .expect_err("the saved model must not fall back to the default");
        assert!(matches!(error, PrepareNextError::Unresolved(_)), "{error:?}");
        // With no saved model at all the default is used.
        let defaulted =
            prepare_next_waiting(unsaved(), &connections, &config, true).expect("the default model prepares");
        assert_eq!(defaulted.choice.reference.provider, "first");
        assert_eq!(defaulted.choice.reference.model, "old-model");
    }

    #[test]
    fn a_queued_turn_fits_a_stale_effort_to_the_new_model_and_keeps_persistent_only_on_responses() {
        let config = Config::default();
        // `second` has a Responses connection; it is built with the Responses service style.
        let chat_connections = vec![test_connection(
            "second",
            "deepseek",
            true,
            vec![test_model("new-model", Some(1_000_000), &["low", "medium", "high"])],
        )];
        let mut meta = test_meta("second", "new-model", Some("xhigh"));
        let prepared = prepare_next_waiting(meta.clone(), &chat_connections, &config, true).expect("prepared");
        assert_eq!(
            prepared.effort.as_deref(),
            Some("high"),
            "xhigh is fitted to the closest offered level"
        );
        assert_eq!(prepared.meta.effort.as_deref(), Some("high"));

        // A model with no effort list keeps the chosen level; the turnable check passes too.
        meta.effort = Some("high".into());
        let mut connections = vec![test_connection(
            "second",
            "deepseek",
            true,
            vec![test_model("new-model", Some(1_000_000), &[])],
        )];
        let prepared = prepare_next_waiting(meta.clone(), &connections, &config, true).expect("prepared");
        assert_eq!(prepared.effort.as_deref(), Some("high"));

        // `persistent` is offered only on a Responses connection listing it, and falls back
        // otherwise.
        let persistent_model = test_model("resp-model", Some(1_000_000), &["low", "high", "persistent"]);
        let mut responses = test_connection("second", "deepseek", true, vec![persistent_model.clone()]);
        responses.style = barehand_core::models::ApiStyle::Responses;
        let prepared = prepare_next_waiting(
            test_meta("second", "resp-model", Some("persistent")),
            &[responses.clone()],
            &config,
            true,
        )
        .expect("prepared");
        assert_eq!(prepared.effort.as_deref(), Some("persistent"));
        responses.style = barehand_core::models::ApiStyle::Chat;
        let prepared = prepare_next_waiting(
            test_meta("second", "resp-model", Some("persistent")),
            &[responses],
            &config,
            true,
        )
        .expect("prepared");
        assert_eq!(
            prepared.effort.as_deref(),
            Some("high"),
            "Chat keeps persistent out of its levels"
        );

        // A conversation effort that the model still offers is kept as chosen.
        connections[0].models[0].efforts = vec!["low".into(), "high".into()];
        meta.effort = Some("high".into());
        let prepared = prepare_next_waiting(meta, &connections, &config, true).expect("prepared");
        assert_eq!(prepared.effort.as_deref(), Some("high"));
    }

    #[test]
    fn a_queued_turn_needs_the_powershell_engine() {
        let connections = switch_connections(true);
        let error = prepare_next_waiting(
            test_meta("second", "new-model", None),
            &connections,
            &Config::default(),
            false,
        )
        .expect_err("no engine means no turn");
        assert!(matches!(error, PrepareNextError::Unusable(_)), "{error:?}");
        assert!(error.to_string().contains("PowerShell"), "{error}");
    }

    #[cfg(windows)]
    fn shared_test_event_proxy() -> winit::event_loop::EventLoopProxy<crate::gui::UserEvent> {
        static PROXY: std::sync::OnceLock<winit::event_loop::EventLoopProxy<crate::gui::UserEvent>> =
            std::sync::OnceLock::new();
        PROXY
            .get_or_init(|| {
                use winit::platform::windows::EventLoopBuilderExtWindows;
                let (tx, rx) = mpsc::channel();
                thread::Builder::new()
                    .name("barehand-test-event-loop".into())
                    .spawn(move || {
                        let event_loop = winit::event_loop::EventLoop::<crate::gui::UserEvent>::with_user_event()
                            .with_any_thread(true)
                            .build()
                            .expect("one test event loop for the process");
                        tx.send(event_loop.create_proxy())
                            .expect("receiver waiting for the proxy");
                        // Keep the EventLoop alive (and never dropped) while tests hold proxies
                        // to it. Tests never pump this loop or create windows on it.
                        loop {
                            thread::park();
                        }
                    })
                    .expect("spawn event loop thread");
                rx.recv().expect("event loop proxy delivered")
            })
            .clone()
    }

    #[cfg(windows)]
    #[test]
    fn ctrl_f_scope_toggle_end_to_end_finds_unfolds_and_scrolls_to_work_matches() {
        let root = std::env::temp_dir().join(format!(
            "barehand-find-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let paths = Paths::rooted(&root);
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut app = App::new(&ctx, paths, Config::default(), false, shared_test_event_proxy(), None);
        app.splash = None;
        app.splash_considered = true;

        let tool_symbol = super::conversation::test_symbol("find-tool");
        let items = vec![
            ConvItem::User {
                text: "release plan".into(),
                images: Vec::new(),
                audio: Vec::new(),
                queued: false,
                user_index: 0,
                ts: 0.0,
            },
            ConvItem::Assistant {
                text: "Working on it.".into(),
                ts: 1.0,
                final_reply: false,
            },
            ConvItem::Tool {
                id: tool_symbol,
                name: "run_command".into(),
                args: serde_json::json!({"command": "echo toolneedleunique"}),
                result: Some(conversation::ToolResultInfo {
                    exit_code: Some(0),
                    killed: false,
                    cancelled: false,
                    result: "output has toolneedleunique".into(),
                }),
                ts: 2.0,
            },
            ConvItem::Assistant {
                text: "Release is ready.".into(),
                ts: 4.0,
                final_reply: true,
            },
            ConvItem::TurnEnd {
                status: "completed".into(),
                summary: "done".into(),
                ts: 4.1,
            },
        ];
        app.view_session = Some("find-e2e-session".to_owned());
        app.view_new = false;
        app.replace_view_items(Arc::new(items));
        app.conversation_scroll_to_bottom = false;
        app.find.close();

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1120.0, 760.0));
        let mut now = 10.0_f64;
        let mut step = |app: &mut App, events: Vec<egui::Event>| {
            now += 0.05;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    predicted_dt: 0.05,
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| app.ui(ui),
            );
            output.textures_delta.clear();
        };
        let click = |pos: Pos2| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        for _ in 0..5 {
            step(&mut app, Vec::new());
        }
        let key_ctrl = |key, pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        };
        step(
            &mut app,
            vec![key_ctrl(egui::Key::F, true), key_ctrl(egui::Key::F, false)],
        );
        assert!(app.find.open, "Ctrl+F opens the find bar");
        step(&mut app, Vec::new());
        assert!(
            ctx.memory(|m| m.has_focus(Id::unique("conversation-find-query"))),
            "the query field receives keyboard focus"
        );
        step(&mut app, vec![egui::Event::Text("toolneedleunique".into())]);
        assert_eq!(app.find.query, "toolneedleunique");
        for _ in 0..3 {
            step(&mut app, Vec::new());
        }
        assert_eq!(app.find.counter(), "0/0", "default scope hides tool output");
        assert!(app.find.scope_matches_work(&app.view_items));
        assert!(!app.conversation_ui.open_tools.contains(&tool_symbol));

        let scope_rect = ctx
            .read_response(Id::unique("find-scope-toggle"))
            .expect("scope toggle painted")
            .rect;
        let scope_center = scope_rect.center();
        step(&mut app, click(scope_center));
        for _ in 0..30 {
            step(&mut app, Vec::new());
        }
        assert!(app.find.include_work, "clicking scope icon enables work history");
        assert_ne!(app.find.counter(), "0/0", "work match becomes visible");
        assert_eq!(
            app.find.hit().map(|(item, _)| item),
            Some(2),
            "the first match is on the tool item"
        );
        assert!(
            app.conversation_ui.open_tools.contains(&tool_symbol),
            "reveal_find_target opened the tool card"
        );
        let exact = app
            .conversation_ui
            .find_target_rect
            .expect("the matched text rectangle is computed after unfolding");
        let viewport = app.conversation_viewport.expect("log viewport exists");
        assert!(
            (exact.center().y - viewport.center().y).abs() < 30.0,
            "the match is scrolled near the viewport centre: target {exact:?}, viewport {viewport:?}"
        );

        // Turning scope back off returns to conversation-only matches (none for this query).
        step(&mut app, click(scope_center));
        for _ in 0..10 {
            step(&mut app, Vec::new());
        }
        assert!(!app.find.include_work);
        assert_eq!(app.find.counter(), "0/0");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn find_scope_weights_follow_the_animation_and_show_one_glyph_at_rest() {
        assert_eq!(
            find_scope_weights(0.0),
            (1.0, 0.0),
            "default scope is messages and final replies"
        );
        assert_eq!(
            find_scope_weights(1.0),
            (0.0, 1.0),
            "widened scope is every journal event"
        );
        let (chat, list) = find_scope_weights(0.4);
        assert!((chat - 0.6).abs() < 1e-6 && (list - 0.4).abs() < 1e-6);
        assert!((chat + list - 1.0).abs() < 1e-6, "the two glyphs cross-fade, they never both vanish");
        // Out-of-range input cannot hide both glyphs.
        assert_eq!(find_scope_weights(-3.0), (1.0, 0.0));
        assert_eq!(find_scope_weights(7.0), (0.0, 1.0));
    }

    #[test]
    fn find_scope_glyph_paints_chat_by_default_and_list_only_when_widened() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 120.0));
        let center = Pos2::new(60.0, 60.0);
        let color = Color32::from_rgb(20, 20, 20);
        let size = 15.0;

        // Learn which atlas uv belongs to which glyph by painting each one on its own.
        let mut icons = IconCache::new();
        let mut reference: Vec<(Pos2, &'static str)> = Vec::new();
        for name in ["chat", "list"] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let painter = ui.painter().clone();
                    icons.paint(
                        &ctx,
                        &painter,
                        name,
                        Rect::from_center_size(center, Vec2::splat(size)),
                        color,
                    );
                },
            );
            output.textures_delta.clear();
            let uv = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Mesh(mesh) => mesh.vertices.first().map(|vertex| vertex.uv),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("the {name} glyph painted no mesh"));
            reference.push((uv, name));
        }
        assert_eq!(reference.len(), 2, "chat and list occupy different atlas regions");
        assert!(
            reference[0].0 != reference[1].0,
            "chat and list must not share an atlas region"
        );

        let painted = |icons: &mut IconCache, progress: f32| -> Vec<(String, u8)> {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let painter = ui.painter().clone();
                    paint_find_scope_glyph(&ctx, &painter, icons, center, size, color, progress);
                },
            );
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Mesh(mesh) => {
                        let uv = mesh.vertices.first()?.uv;
                        let name = reference
                            .iter()
                            .find(|(candidate, _)| *candidate == uv)
                            .map_or("unknown", |(_, name)| *name);
                        Some((name.to_owned(), mesh.vertices.first()?.color.a()))
                    }
                    _ => None,
                })
                .collect()
        };

        assert_eq!(
            painted(&mut icons, 0.0),
            vec![("chat".to_owned(), 255)],
            "the default scope shows the conversation glyph at full strength"
        );
        assert_eq!(
            painted(&mut icons, 1.0),
            vec![("list".to_owned(), 255)],
            "the widened scope shows the all-events glyph at full strength"
        );
        let mid = painted(&mut icons, 0.5);
        assert_eq!(mid.len(), 2, "mid-slide both glyphs are on screen: {mid:?}");
        assert!(mid.iter().all(|(_, alpha)| *alpha > 0 && *alpha < 255), "{mid:?}");
    }

    #[cfg(windows)]
    #[test]
    fn workbench_slide_animates_both_ways_and_never_rewraps_while_it_travels() {
        // 1600 keeps the sidebar docked, so only the drawer moves. 1120 is the reported case: the
        // page is narrow enough that opening the drawer would rewrap the transcript.
        for window_width in [1600.0_f32, 1120.0_f32] {
            let root = std::env::temp_dir().join(format!(
                "barehand-slide-{window_width}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            let ctx = Context::default();
            barehand_ui::install(&ctx, false);
            fonts::install(&ctx);
            barehand_ui::motion::set_enabled(&ctx, true);
            let mut app = App::new(
                &ctx,
                Paths::rooted(&root),
                Config::default(),
                false,
                shared_test_event_proxy(),
                None,
            );
            app.splash = None;
            app.splash_considered = true;
            app.cfg.window.sidebar_visible = true;
            app.cfg.window.drawer_width = 500.0;
            app.view_session = Some("slide-session".to_owned());
            app.view_new = false;
            app.replace_view_items(Arc::new(vec![
                ConvItem::User {
                    text: "a question long enough to wrap across more than one line of the log column".into(),
                    images: Vec::new(),
                    audio: Vec::new(),
                    queued: false,
                    user_index: 0,
                    ts: 0.0,
                },
                ConvItem::Assistant {
                    text: "an answer long enough to wrap across more than one line of the log column".into(),
                    ts: 1.0,
                    final_reply: true,
                },
                ConvItem::TurnEnd {
                    status: "completed".into(),
                    summary: String::new(),
                    ts: 1.1,
                },
            ]));
            app.conversation_scroll_to_bottom = false;

            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(window_width, 900.0));
            let mut now = 100.0_f64;
            let mut step = |app: &mut App| {
                now += 1.0 / 60.0;
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        time: Some(now),
                        predicted_dt: 1.0 / 60.0,
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ui| app.ui(ui),
                );
                output.textures_delta.clear();
            };
            let sample = |app: &App| {
                (
                    app.conversation_viewport.expect("log viewport").right(),
                    app.conversation_ui.last_layout_width().expect("log layout width"),
                )
            };

            for _ in 0..8 {
                step(&mut app);
            }
            let (closed_right, closed_layout) = sample(&app);
            assert!(!app.workbench.open);

            let drawer_width = drawer_settled_width(
                window_width,
                if dock_sidebar(window_width, true, true) {
                    264.0
                } else {
                    0.0
                },
                500.0,
            );
            assert!(drawer_width > 0.0);

            // --- open ---
            app.workbench.open = true;
            let mut opening = Vec::new();
            for _ in 0..45 {
                step(&mut app);
                opening.push(sample(&app));
            }
            let (open_right, open_layout) = *opening.last().expect("frames");
            assert!(
                (opening[0].0 - closed_right).abs() < 2.0,
                "the page jumped on the first frame of the opening slide: {} -> {}",
                closed_right,
                opening[0].0
            );
            let settled_at = opening
                .iter()
                .position(|(right, _)| (right - open_right).abs() < 0.5)
                .expect("the slide settles");
            assert!(
                settled_at > 3,
                "the opening slide must travel over several frames, not snap"
            );
            for (index, (right, layout)) in opening.iter().enumerate() {
                if index > 0 {
                    assert!(
                        *right <= opening[index - 1].0 + 1.0,
                        "the page moved back while opening at frame {index}: {:?}",
                        &opening[index - 3..=index]
                    );
                }
                if index < settled_at {
                    assert!(
                        (*layout - closed_layout).abs() < 0.01,
                        "the transcript rewrapped while the drawer was still sliding (frame {index}): {layout} != {closed_layout}"
                    );
                }
            }
            assert!(
                ((closed_right - open_right) - drawer_width).abs() < 40.0,
                "the page gave up {} px for a {drawer_width} px drawer",
                closed_right - open_right
            );
            assert!(
                (open_layout - closed_layout).abs() < 0.01 || open_layout < closed_layout,
                "an opened drawer may only narrow the settled column"
            );

            // --- close ---
            app.workbench.open = false;
            let mut closing = Vec::new();
            for _ in 0..45 {
                step(&mut app);
                closing.push(sample(&app));
            }
            let (reclosed_right, reclosed_layout) = *closing.last().expect("frames");
            assert!(
                (closing[0].0 - open_right).abs() < 2.0,
                "the page jumped on the first frame of the closing slide: {} -> {}",
                open_right,
                closing[0].0
            );
            let closed_at = closing
                .iter()
                .position(|(right, _)| (right - reclosed_right).abs() < 0.5)
                .expect("the slide settles");
            assert!(
                closed_at > 3,
                "the closing slide must travel over several frames, not snap"
            );
            for (index, (right, layout)) in closing.iter().enumerate() {
                if index > 0 {
                    assert!(
                        *right >= closing[index - 1].0 - 1.0,
                        "the page moved forward while closing at frame {index}: {:?}",
                        &closing[index - 3..=index]
                    );
                }
                if index < closed_at {
                    assert!(
                        (*layout - open_layout).abs() < 0.01,
                        "the transcript rewrapped while the drawer was sliding away (frame {index}): {layout} != {open_layout}"
                    );
                }
            }
            assert!(
                (reclosed_right - closed_right).abs() < 2.0,
                "closing must restore the page edge: {reclosed_right} vs {closed_right}"
            );
            assert!(
                (reclosed_layout - closed_layout).abs() < 0.01,
                "closing must restore the settled column: {reclosed_layout} vs {closed_layout}"
            );
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn automatic_titles_use_the_default_model_at_its_lowest_effort() {
        let connections = vec![
            test_connection(
                "first",
                "deepseek",
                true,
                vec![test_model("old-model", Some(1_000_000), &["low", "high"])],
            ),
            test_connection(
                "second",
                "deepseek",
                true,
                vec![test_model("new-model", Some(1_000_000), &["medium", "high", "xhigh"])],
            ),
        ];
        let config = Config {
            default_model: Some("second/new-model".into()),
            ..Config::default()
        };
        let target = auto_title_target(&connections, &config).expect("a default model");
        assert_eq!(target.connection_index, 1, "the default provider's connection");
        assert_eq!(target.model, "new-model");
        assert_eq!(target.effort.as_deref(), Some("medium"), "the lowest level it offers");

        // A model that can switch reasoning off is named with it off, not with a level above it.
        let switchable = vec![test_connection(
            "switchable",
            "deepseek",
            true,
            vec![test_model("switch-model", Some(1_000_000), &["high", "none", "low"])],
        )];
        let config = Config {
            default_model: Some("switchable/switch-model".into()),
            ..Config::default()
        };
        assert_eq!(
            auto_title_target(&switchable, &config).and_then(|target| target.effort),
            Some("none".to_owned())
        );

        // A model that lists no levels leaves the effort to the provider.
        let plain = vec![test_connection(
            "plain",
            "deepseek",
            true,
            vec![test_model("plain-model", Some(1_000_000), &[])],
        )];
        let config = Config {
            default_model: Some("plain/plain-model".into()),
            ..Config::default()
        };
        assert_eq!(
            auto_title_target(&plain, &config).expect("a default model").effort,
            None
        );

        // No configured default falls back to the first connected connection's default model.
        let fallback = auto_title_target(&connections, &Config::default()).expect("a fallback model");
        assert_eq!(fallback.model, "old-model");
        assert_eq!(fallback.effort.as_deref(), Some("low"));

        // Nothing usable means no title request at all, never a guessed model or effort.
        assert!(auto_title_target(&[], &Config::default()).is_none());
        let unconnected = vec![test_connection(
            "first",
            "deepseek",
            false,
            vec![test_model("old-model", None, &["low"])],
        )];
        assert!(auto_title_target(&unconnected, &Config::default()).is_none());
    }
}
