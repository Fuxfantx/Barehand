//! Journal history and the live turn state drawn on the conversation surface.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use barehand_agent::AgentEvent;
use barehand_core::config::{Density, FontChoice, Language};
use barehand_core::session::{JournalEvent, SleepEnd};
use barehand_core::time::now_unix;
use barehand_core::transcript;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::motion::{SLIDE_SECONDS, WORK_SECONDS};
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{Fold, layout_text, line, truncated_line};
use egui::{Color32, CursorIcon, FontId, Galley, Id, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};
use serde_json::Value;

use super::attachments::AttachmentImages;
use super::context_menu::{ContextAction, ContextMenu};
use super::find::{Query, ResolvedHit, ToolOutputTarget};
use super::i18n::t;
use super::markdown;
use super::pacing;
use super::selectable::{
    LayoutBands, WrappedLine, begin_chrome_frame, chrome_cursor, chrome_ranges, in_chrome_ranges, line_cell, line_top,
    mark_chrome, measure_lines,
};
use super::timeline;
use crate::sent_files::{SentFile, split_message_files};
use crate::tool_description;

/// Space between a tool node's header and its opened command/output card.
const TOOL_CARD_TOP_GAP: f32 = 8.0;
/// Space after an opened card before the next timeline node.
const TOOL_CARD_BOTTOM_GAP: f32 = 16.0;

/// Whether the transcript is scrolled to (or within a couple of pixels of) its end.
pub fn at_bottom(offset_y: f32, content_height: f32, viewport_height: f32) -> bool {
    let max_offset = (content_height - viewport_height).max(0.0);
    offset_y >= max_offset - 2.0
}

/// Scroll style for the Session Log: bars float over the log instead of reserving a column.
///
/// The log uses auto-hiding bars. A non-floating bar shrinks the content width while its fade in
/// or out animates, which rewraps and remeasures the whole history on every animation frame and
/// changes the content height under a stationary reader. Floating bars keep the column width
/// exactly equal to the viewport width whether a bar is visible or not.
pub fn install_log_scroll_style(ui: &mut Ui) {
    let scroll = &mut ui.spacing_mut().scroll;
    scroll.floating = true;
    scroll.floating_allocated_width = 0.0;
    // Near WinUI's 0.33 s decay at speed, with a finite low-speed stop. A
    // 1000 pt/s release carries ~255 pt in 0.84 s; a 100 pt/s nudge only ~12 pt.
    scroll.kinetic.decay_time = 0.320;
    scroll.kinetic.touch_braking = 240.0;
    scroll.kinetic.stop_distance = 0.5;
}

/// Maximum row width of the Session Log column.
pub(super) const LOG_COLUMN_MAX: f32 = 760.0;
/// Width over which the narrow/wide side padding ramps instead of switching at one point.
const LOG_PADDING_RAMP: f32 = 180.0;

/// The Session Log column's row width and left inset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LogColumn {
    /// The width rows wrap at.
    pub content_width: f32,
    /// The column's left inset inside the log's current (possibly mid-slide) viewport.
    pub left: f32,
}

/// Compute the log column for the page width it settles at and the width visible right now.
///
/// The row width depends only on `layout_width`, the width the page will have once a menubar
/// slide or Workbench opening settles. The current `viewport_width` is used only to center the
/// column while it is revealed. A mid-slide frame therefore clips or centers the already-wrapped
/// history instead of rewrapping every row on every frame.
pub fn log_column(layout_width: f32, viewport_width: f32) -> LogColumn {
    // Mirror the rail clearance on the other side. Ramp to the narrow tab inset
    // without a discontinuity at the composer's breakpoint.
    let t = ((LOG_COLUMN_MAX - layout_width) / LOG_PADDING_RAMP).clamp(0.0, 1.0);
    let pad = timeline::GUTTER + 14.0 * t * t * (3.0 - 2.0 * t);
    let content_width = (layout_width - 2.0 * pad).clamp(0.0, LOG_COLUMN_MAX);
    LogColumn {
        content_width,
        left: ((viewport_width - content_width) * 0.5).max(0.0),
    }
}

/// A reader's place at the top of the log, used to keep the same row under the same screen y
/// while a window resize or Workbench animation changes the column width.
#[derive(Clone, Copy, Debug)]
struct ReadingAnchor {
    item: usize,
    /// Screen y of the anchored point inside the item. For a tall item this is the fractional
    /// position the reader had under the viewport top, not just the item's first row.
    screen_point: f32,
    /// Fraction of the item's height between its top and the anchored point.
    within: f32,
    /// Column width the item positions belong to.
    width: f32,
}

/// One row of the persisted conversation. Journal entries are the display source; the model
/// transcript is the context source.
#[derive(Clone, Debug)]
pub enum ConvItem {
    User {
        text: String,
        images: Vec<String>,
        audio: Vec<String>,
        queued: bool,
        ts: f64,
        /// Zero-based index of this message among the session's user messages.
        user_index: u32,
    },
    Assistant {
        text: String,
        ts: f64,
        final_reply: bool,
        decode_tps: Option<DecodeRate>,
    },
    Reasoning {
        text: String,
        /// None for raw reasoning; otherwise the phase count, computed once on load.
        phases: Option<usize>,
        ts: f64,
    },
    Note {
        text: String,
        ts: f64,
    },
    Steer {
        text: String,
        images: Vec<String>,
        audio: Vec<String>,
        files: Vec<String>,
        ts: f64,
    },
    Tool {
        /// The journal's call id, interned by `JournalParser` into the session's counted symbols, so a
        /// 20,000-round transcript holds each id once instead of on every row that mentions it.
        id: Symbol,
        name: String,
        args: Value,
        result: Option<ToolResultInfo>,
        ts: f64,
    },
    TurnEnd {
        status: String,
        summary: String,
        ts: f64,
    },
}

/// Outcome of a live or journaled tool call.
#[derive(Clone, Debug, Default)]
pub struct ToolResultInfo {
    pub exit_code: Option<i32>,
    pub killed: bool,
    pub cancelled: bool,
    pub sleep_end: Option<SleepEnd>,
    pub duration_ms: u32,
    pub result: String,
}

/// An image the user clicked in the conversation. The app opens the viewer with the message's
/// image set and the clicked index so the viewer can step through that message's pictures.
#[derive(Clone, Debug)]
pub struct ImageOpen {
    pub images: Vec<String>,
    pub index: usize,
}

/// A request from a user message's Rewind action. The app opens the confirmation dialog.
#[derive(Clone, Debug)]
pub struct RewindRequest {
    pub user_index: u32,
    pub text: String,
    pub images: Vec<String>,
    pub audio: Vec<String>,
    pub ts: f64,
}

impl RewindRequest {
    pub(super) fn from_user(item: &ConvItem) -> Option<Self> {
        let ConvItem::User {
            user_index,
            text,
            images,
            audio,
            ts,
            ..
        } = item
        else {
            return None;
        };
        Some(Self {
            user_index: *user_index,
            text: text.clone(),
            images: images.clone(),
            audio: audio.clone(),
            ts: *ts,
        })
    }
}

/// Only the current failure can be retried. Consecutive failures still belong to
/// the same input; a completed or interrupted turn is a hard boundary.
fn retry_receipt(items: &[ConvItem]) -> Option<f64> {
    let (ConvItem::TurnEnd { status, ts, .. }, previous) = items.split_last()? else {
        return None;
    };
    let failed = |status: &str| matches!(status, "error" | "refused" | "context_full");
    if !failed(status) {
        return None;
    }
    for item in previous.iter().rev() {
        match item {
            ConvItem::User { queued: false, .. } => return Some(*ts),
            ConvItem::TurnEnd { status, .. } if !failed(status) => break,
            ConvItem::Assistant { final_reply: true, .. } => break,
            _ => {}
        }
    }
    None
}

/// A request from a final assistant reply's Branch action.
#[derive(Clone, Debug)]
pub struct BranchRequest {
    /// One-based ordinal among the conversation's non-empty assistant messages.
    pub assistant: usize,
    /// The reply text, used to verify that the transcript and journal still describe the same reply.
    pub text: String,
}

/// Keep the selected reply and any following meter notes, but not the
/// next user message. The journal is validated separately while copying.
pub fn branch_cut(items: &[Value], assistant: usize, expected_text: &str) -> Result<usize, String> {
    let mut remaining = items.iter();
    let selected = assistant
        .checked_sub(1)
        .and_then(|ordinal| {
            remaining
                .by_ref()
                .filter(|item| transcript::is_message(item, "assistant"))
                .nth(ordinal)
        })
        .ok_or("That reply is no longer in the transcript.")?;
    if transcript::message_text(selected) != expected_text {
        return Err("The transcript no longer matches the conversation.".into());
    }
    let after = items.len() - remaining.len();
    Ok(remaining
        .position(|item| transcript::is_message(item, "user"))
        .map_or(items.len(), |i| after + i))
}

/// A tool call that is still streaming.
#[derive(Clone, Debug)]
pub struct LiveTool {
    pub id: String,
    pub name: String,
    pub args: Value,
    pub output: String,
    pub result: Option<ToolResultInfo>,
}

/// A retry currently being awaited by the provider layer.
#[derive(Clone, Debug)]
pub struct RetryInfo {
    retry: u32,
    timer: Countdown,
    message: String,
}

impl RetryInfo {
    pub(super) fn new(retry: u32, started_at: Instant, delay_ms: u64, message: String) -> Self {
        Self {
            retry,
            timer: Countdown {
                started_at,
                delay: Duration::from_millis(delay_ms),
            },
            message,
        }
    }

    pub(super) fn label(&self, ctx: &egui::Context, language: Language) -> String {
        retry_label(language, self.timer.display_seconds(ctx, Instant::now()))
    }

    pub(super) fn note(&self, ctx: &egui::Context, language: Language) -> String {
        retry_note_text(self, language, &self.label(ctx, language))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Countdown {
    started_at: Instant,
    delay: Duration,
}

impl Countdown {
    // Round up until the actual deadline. A late frame skips missed ticks instead of drifting.
    fn countdown(&self, now: Instant) -> (u64, Option<Duration>) {
        let remaining = self
            .delay
            .saturating_sub(now.saturating_duration_since(self.started_at));
        if remaining.is_zero() {
            return (0, None);
        }
        let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
        (seconds, Some(remaining - Duration::from_secs(seconds - 1)))
    }

    fn display_seconds(&self, ctx: &egui::Context, now: Instant) -> u64 {
        let (seconds, next) = self.countdown(now);
        if let Some(next) = next {
            ctx.request_repaint_after(next);
        }
        seconds
    }
}

pub(super) fn retry_label(language: Language, seconds: u64) -> String {
    match (language, seconds) {
        (_, 0) => t(language, "Retrying now", "正在重试").to_owned(),
        (Language::Chinese, _) => format!("{seconds} 秒后重试"),
        (Language::English, _) => format!("Retrying in {seconds}s"),
    }
}

fn retry_note_text(retry: &RetryInfo, language: Language, label: &str) -> String {
    match (language, retry.retry) {
        (_, 0 | 1) => format!("{label} — {}", retry.message),
        (Language::Chinese, n) => format!("{label}（第 {n} 次）— {}", retry.message),
        (Language::English, n) => format!("{label} (attempt {n}) — {}", retry.message),
    }
}

enum SteerLink<'a> {
    Image(usize),
    Audio(usize, &'a str),
    File(&'a str),
}

impl SteerLink<'_> {
    fn label(&self, language: Language) -> Cow<'_, str> {
        match self {
            Self::Image(i) => format!("{} {}", t(language, "Image", "图片"), i + 1).into(),
            Self::Audio(i, _) => format!("{} {}", t(language, "Audio Clip", "音频"), i + 1).into(),
            Self::File(path) => crate::file_label(path).into(),
        }
    }
}

/// The journal has no severity field. The old recovery event also lacked a prefix.
fn timeline_note(text: String) -> String {
    if text.starts_with("the API rejected the edited transcript;") {
        format!("{} {text}", transcript::NOTE_PREFIX)
    } else {
        transcript::display_note(Cow::Owned(text)).into_owned()
    }
}

/// One colour drives the mark and label for both live and persisted process notes.
fn note_color(text: &str, palette: Palette) -> Color32 {
    const MODEL_SWITCH: &str = "new model \u{b7}";
    let bytes = text.as_bytes();
    let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle));
    // Inspect the diagnostic lead, not potentially long provider details or quoted content.
    let warning = text.strip_prefix(transcript::NOTE_PREFIX).is_some_and(|body| {
        let body = body.trim_start();
        [
            "the API rejected",
            "image not sent",
            "error:",
            "warning:",
            "failed to",
            "could not",
        ]
        .iter()
        .any(|lead| body.get(..lead.len()).is_some_and(|s| s.eq_ignore_ascii_case(lead)))
    });
    if warning
        || text.starts_with("Per-turn undo is unavailable:")
        || bytes
            .get(..MODEL_SWITCH.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(MODEL_SWITCH.as_bytes()))
        || contains(b"retry")
        || contains(b"connection problem")
        || text.contains("重试")
        || text.contains("连接")
    {
        palette.amber
    } else {
        palette.soft
    }
}

/// Work in the current model call, in display order.
#[derive(Clone, Debug, PartialEq)]
pub enum LiveNode {
    Reasoning,
    Summary,
    Note(String),
    Tool(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DecodeRate {
    Measured(f32),
    Estimated(f32),
}

/// Keep untimed output separate: a single-shot response must not inflate a measured rate.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DecodeTotals {
    timed_tokens: u64,
    seconds: f64,
    untimed_tokens: u64,
}

impl DecodeTotals {
    fn add(&mut self, tokens: u64, seconds: f64) {
        if tokens == 0 {
            return;
        }
        if seconds.is_finite() && seconds > 0.0 {
            self.timed_tokens = self.timed_tokens.saturating_add(tokens);
            self.seconds += seconds;
        } else {
            self.untimed_tokens = self.untimed_tokens.saturating_add(tokens);
        }
    }

    pub(super) fn tps(self, started: f64, ended: f64) -> Option<DecodeRate> {
        let rate = |tokens: u64, seconds: f64| {
            let value = (tokens as f64 / seconds) as f32;
            (value.is_finite() && value > 0.0).then_some(value)
        };
        if self.timed_tokens > 0 {
            rate(self.timed_tokens, self.seconds).map(DecodeRate::Measured)
        } else if self.untimed_tokens > 0 && started > 0.0 && ended > started {
            rate(self.untimed_tokens, ended - started).map(DecodeRate::Estimated)
        } else {
            None
        }
    }
}

/// The unfinalized part of one running turn. The journal keeps the completed model calls.
#[derive(Clone, Debug, Default)]
pub struct LiveTurn {
    pub assistant_text: String,
    pub reasoning_text: String,
    /// Provider-generated reasoning summary, when that is all the model exposes.
    pub reasoning_summary: String,
    pub summary_phases: usize,
    pub tools: Vec<LiveTool>,
    pub nodes: Vec<LiveNode>,
    pub retry: Option<RetryInfo>,
    pub(crate) sleeping: Option<Countdown>,
    pub model_call: u32,
    pub(super) journal_bytes: Option<u64>,
    pub(crate) output_tokens: u64,
    pub(super) decode: DecodeTotals,
    pub(crate) preparing_tool: Option<String>,
    /// Unix time when the running turn began, for the Working line's elapsed time.
    pub started: f64,
    /// The tool most recently addressed by an output/end event, so a streaming node does not
    /// scan every earlier node in a large Working block. Cleared whenever tools are cleared.
    pub(crate) last_tool: Option<usize>,
    /// The journal catches up asynchronously after TurnStarted clears the nodes.
    /// Keep just the last caption, not the previous tool's command or output.
    pub(crate) last_tool_caption: Option<String>,
}

const MAX_LIVE_TOOL_BYTES: usize = 256 * 1024;
const LIVE_OUTPUT_CLIPPED: &str = "\n[Live preview clipped; the complete output is saved in the tool output file.]\n";

fn append_live_output(output: &mut String, text: &str) {
    if output.len() > MAX_LIVE_TOOL_BYTES {
        return;
    }
    let remaining = MAX_LIVE_TOOL_BYTES - output.len();
    if text.len() <= remaining {
        output.push_str(text);
    } else {
        let end = text.floor_char_boundary(remaining);
        output.push_str(&text[..end]);
        output.push_str(LIVE_OUTPUT_CLIPPED);
    }
}

impl LiveTurn {
    fn identity(&self) -> (u64, u32) {
        (self.started.to_bits(), self.model_call)
    }

    fn tool_index(&mut self, id: &str) -> Option<usize> {
        if let Some(index) = self.last_tool
            && self.tools.get(index).is_some_and(|tool| tool.id == id)
        {
            return Some(index);
        }
        self.last_tool = self.tools.iter().position(|tool| tool.id == id);
        self.last_tool
    }

    pub(super) fn take_completed_call(&mut self) -> Self {
        let started = self.started;
        let last_tool_caption = self.tools.last().map(|tool| tool_description(&tool.name, &tool.args));
        std::mem::replace(
            self,
            Self {
                started,
                decode: self.decode,
                last_tool_caption,
                ..Default::default()
            },
        )
    }

    fn reset_call(&mut self) {
        self.assistant_text.clear();
        self.reasoning_text.clear();
        self.reasoning_summary.clear();
        self.summary_phases = 0;
        self.output_tokens = 0;
        self.preparing_tool = None;
        if let Some(tool) = self.tools.last() {
            self.last_tool_caption = Some(tool_description(&tool.name, &tool.args));
        }
        self.tools.clear();
        self.nodes.clear();
        self.retry = None;
        self.sleeping = None;
        self.last_tool = None;
    }

    fn add_tool(&mut self, tool: LiveTool) {
        let index = self.tools.len();
        self.tools.push(tool);
        self.nodes.push(LiveNode::Tool(index));
        self.last_tool = Some(index);
    }

    /// Consume the worker event so the live row can own its arguments and completed result
    /// without copying arbitrarily large strings on the window thread.
    pub fn apply(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TurnStarted {
                model_call,
                journal_bytes,
            } => {
                self.journal_bytes = journal_bytes;
                self.model_call = model_call;
                self.reset_call();
            }
            AgentEvent::Retrying {
                retry,
                started_at,
                delay_ms,
                message,
            } => {
                self.reset_call();
                self.retry = Some(RetryInfo::new(retry, started_at, delay_ms, message));
            }
            AgentEvent::TextDelta { text } => {
                self.retry = None;
                self.assistant_text.push_str(&text);
            }
            AgentEvent::ReasoningDelta { text } if !text.is_empty() => {
                self.retry = None;
                if self.reasoning_text.is_empty() {
                    if text.trim().is_empty() {
                        return;
                    }
                    self.nodes.push(LiveNode::Reasoning);
                }
                self.reasoning_text.push_str(&text);
            }
            AgentEvent::ReasoningSummaryDelta { text, phases } if !text.is_empty() => {
                self.retry = None;
                if self.reasoning_summary.is_empty() {
                    if text.trim().is_empty() {
                        return;
                    }
                    self.nodes.push(LiveNode::Summary);
                }
                self.reasoning_summary.push_str(&text);
                self.summary_phases = phases;
            }
            AgentEvent::Step { usage, .. } => self.decode.add(usage.output_tokens, usage.decode_time.as_secs_f64()),
            AgentEvent::OutputTokens { tokens } => {
                self.retry = None;
                self.output_tokens = tokens;
            }
            AgentEvent::ToolPreparing { name } => {
                self.retry = None;
                self.preparing_tool = Some(name);
            }
            AgentEvent::ToolCall {
                id,
                name,
                args,
                started_at,
                ..
            } => {
                self.sleeping = if barehand_agent::clock_tool_name(&name) == Some("sleep") {
                    barehand_agent::sleep_duration(&args).map(|delay| Countdown { started_at, delay })
                } else {
                    None
                };
                self.retry = None;
                self.preparing_tool = None;
                self.add_tool(LiveTool {
                    id,
                    name,
                    args,
                    output: String::new(),
                    result: None,
                });
            }
            AgentEvent::ToolOutput { id, text, replace_from } => {
                if let Some(index) = self.tool_index(&id) {
                    let output = &mut self.tools[index].output;
                    if let Some(offset) = replace_from {
                        // Never index inside the clipping notice; a full reset must still clear it.
                        let visible = output.strip_suffix(LIVE_OUTPUT_CLIPPED).unwrap_or(output);
                        if !visible.is_char_boundary(offset) {
                            return;
                        }
                        output.truncate(offset);
                    }
                    append_live_output(output, &text);
                }
            }
            AgentEvent::ToolEnd {
                id,
                name,
                exit_code,
                killed,
                cancelled,
                sleep_end,
                duration_s,
                result,
                ..
            } => {
                if self.sleeping.is_some() && self.tools.last().is_some_and(|tool| tool.id == id) {
                    self.sleeping = None;
                }
                let result = Some(ToolResultInfo {
                    sleep_end,
                    duration_ms: (duration_s * 1000.0).round() as u32,
                    exit_code,
                    killed,
                    cancelled,
                    result,
                });
                if let Some(index) = self.tool_index(&id) {
                    let tool = &mut self.tools[index];
                    tool.output = String::new();
                    tool.result = result;
                } else {
                    self.add_tool(LiveTool {
                        id,
                        name,
                        args: Value::Null,
                        output: String::new(),
                        result,
                    });
                }
            }
            AgentEvent::Notice { text } => self.nodes.push(LiveNode::Note(timeline_note(text))),
            _ => {}
        }
    }
}

/// Persistent UI-only state for the tool cards and folded work runs.
pub struct ConversationUiState {
    pub open_tools: HashSet<Symbol>,
    /// Completed tool runs the person opened; they are folded by default.
    open_work: HashSet<WorkKey>,
    /// Like saved work, live work opens only on a disclosure click or a find reveal.
    live_work_open: bool,
    /// Detect the first reply frame so a later disclosure click remains effective.
    live_replying: bool,
    /// Reasoning nodes the person opened, keyed by item or live identity.
    open_reasoning: HashSet<usize>,
    live_reasoning_open: bool,
    live_summary_open: bool,
    open_steers: HashSet<usize>,
    /// Content-relative tops stay valid when the viewport moves. Convert only
    /// the anchors that a caller actually needs into screen space.
    item_tops: Vec<Option<f32>>,
    origin: f32,
    /// Screen-space rectangle of the streaming reply in the last render. The app uses its top to
    /// keep a visible reply stable when the live turn is replaced by persisted history.
    pub live_reply_rect: Option<Rect>,
    /// Screen-space rectangle of the current find occurrence in the last render. The app scrolls
    /// to this exact text before falling back to the item's top.
    pub find_target_rect: Option<Rect>,
    /// Only a materialized output line may receive the current match highlight.
    find_output_painted: Option<FindOutputPainted>,
    /// How much of the live reply is currently revealed.
    pub pacing: pacing::Pacer,
    pacing_call: Option<(u64, u32)>,
    /// The just-completed assistant message that is fading in, with its egui start time.
    pub settled: Option<(usize, f64)>,
    /// The just-sent user message that is rising into place, with its egui start time.
    pub fresh: Option<(usize, f64)>,
    /// Item count seen on the previous render, so newly appended replies are noticed.
    pub last_item_len: usize,
    /// False until the first render has recorded a baseline count.
    pub primed: bool,
    /// Set when a session is opened. The latest row rises once the history is available; this is
    /// separate from "new item appended", so reopening a cached session replays the same motion.
    pub open_rise: bool,
    /// Revision handed to this frame by [`Self::note_items_revision`], consumed by `render`.
    /// `None` keeps the safe fallback that fingerprints every cacheable row on every frame.
    items_revision: Option<u64>,
    layout: HistoryLayout,
    structure: HistoryStructure,
    /// The row the reader is looking at, kept across column-width changes.
    reading_anchor: Option<ReadingAnchor>,
    /// The width and offset of a displayed layout must change together.
    last_reflow_width: Option<f32>,
    last_replay: Option<u64>,
    /// Scalar row geometry, retained until the card finishes collapsing.
    tool_cards: HashMap<Symbol, ToolCardLayout>,
    gutter_numbers: GutterNumbers,
}

/// Line numbers do not participate in wrapping. Share them across cards and
/// only shape numbers that enter the visible band, even for a huge cold fold.
#[derive(Default)]
struct GutterNumbers {
    scale: f32,
    slots: Vec<Option<(usize, Arc<Galley>)>>,
}

impl GutterNumbers {
    const CAPACITY: usize = 128;

    fn get(&mut self, ctx: &egui::Context, line: usize, scale: f32) -> Arc<Galley> {
        if self.scale != scale {
            self.slots.clear();
            self.scale = scale;
        }
        let index = line % Self::CAPACITY;
        if self.slots.len() <= index {
            self.slots.resize(index + 1, None);
        }
        if let Some((number, galley)) = &self.slots[index]
            && *number == line
        {
            return galley.clone();
        }
        let font = FontId::new(12.5, fonts::named(fonts::MONO));
        let galley = ctx.fonts_mut(|fonts| fonts.layout_no_wrap(line.to_string(), font, Color32::WHITE));
        self.slots[index] = Some((line, galley.clone()));
        galley
    }
}

#[derive(Clone, Copy)]
pub(super) struct ToolBody<'a> {
    pub command: Option<&'a str>,
    pub output: &'a str,
}

impl<'a> ToolBody<'a> {
    pub fn new(args: &'a Value, output: &'a str) -> Self {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .map(|text| text.trim_end_matches(['\r', '\n']))
            .filter(|text| !text.trim().is_empty());
        Self {
            command,
            output: output.trim_end_matches(['\r', '\n']),
        }
    }

    fn is_empty(self) -> bool {
        self.command.is_none() && self.output.is_empty()
    }
}

#[derive(Default)]
struct ToolCardLayout {
    key: Option<u64>,
    /// Only active previews are retained, bounded by MAX_LIVE_TOOL_BYTES.
    preview: String,
    command_height: f32,
    output: Vec<WrappedLine>,
    output_width: f32,
    row_height: f32,
    separator_space: f32,
    body_width: f32,
    gutter: f32,
}

/// Geometry for a forced output line, even when the clip suppresses its text shape.
struct FindOutputPainted {
    galley: Arc<Galley>,
    pos: Pos2,
}

impl FindOutputPainted {
    fn matches(&self, galley: &Arc<Galley>, pos: Pos2) -> bool {
        // Label layout may snap to a device pixel. The next logical line is at least
        // TOOL_LINE_HEIGHT away, so this tolerance cannot alias a neighbouring row.
        Arc::ptr_eq(&self.galley, galley) && (self.pos - pos).abs().max_elem() <= 1.0
    }
}

impl Default for ConversationUiState {
    fn default() -> Self {
        Self {
            open_tools: HashSet::new(),
            open_work: HashSet::new(),
            live_work_open: false,
            live_replying: false,
            open_reasoning: HashSet::new(),
            live_reasoning_open: false,
            live_summary_open: false,
            open_steers: HashSet::new(),
            item_tops: Vec::new(),
            origin: 0.0,
            live_reply_rect: None,
            find_target_rect: None,
            find_output_painted: None,
            pacing: pacing::Pacer::default(),
            pacing_call: None,
            settled: None,
            fresh: None,
            last_item_len: 0,
            primed: false,
            open_rise: false,
            items_revision: None,
            layout: HistoryLayout::default(),
            structure: HistoryStructure::default(),
            reading_anchor: None,
            last_reflow_width: None,
            last_replay: None,
            tool_cards: HashMap::new(),
            gutter_numbers: GutterNumbers::default(),
        }
    }
}

impl ConversationUiState {
    // The cursor ends at this call, so a later reuse of a wire ID cannot
    // steal the disclosure. A live slot number alone is not a card identity.
    pub(super) fn settle_call(&mut self, call: &LiveTurn, cursor: &JournalCursor, items: &[ConvItem]) {
        if self.pacing_call != Some(call.identity()) {
            return;
        }
        for (slot, tool) in call.tools.iter().enumerate() {
            let live = Symbol::Live(slot);
            if self.open_tools.remove(&live)
                && let Some(&index) = cursor.parser.tools.get(&tool.id)
                && let Some(ConvItem::Tool { id, .. }) = items.get(index)
            {
                self.open_tools.insert(*id);
                if let Some(layout) = self.tool_cards.remove(&live) {
                    self.tool_cards.insert(*id, layout);
                }
            }
        }
        if (self.live_reasoning_open || self.live_summary_open)
            && let Some(&first) = call.tools.first().and_then(|tool| cursor.parser.tools.get(&tool.id))
        {
            for (index, item) in items[..first].iter().enumerate().rev() {
                match item {
                    ConvItem::Reasoning { text, phases, .. } => {
                        let (open, body) = if phases.is_some() {
                            (self.live_summary_open, &call.reasoning_summary)
                        } else {
                            (self.live_reasoning_open, &call.reasoning_text)
                        };
                        if open && text == body {
                            self.open_reasoning.insert(index);
                        }
                    }
                    ConvItem::Assistant { final_reply: false, .. } | ConvItem::Note { .. } => {}
                    _ => break,
                }
            }
        }
    }

    pub(super) fn toggle_work(&mut self, key: WorkKey) {
        if !self.open_work.remove(&key) {
            self.open_work.insert(key);
        }
        self.layout.disclosures_changed = true;
    }

    pub fn item_top(&self, index: usize) -> Option<f32> {
        Some(self.origin + self.item_tops.get(index).copied().flatten()?)
    }

    /// The top of `index` relative to the content's first row: the same position as
    /// [`Self::item_top`] without the viewport's origin, so it stays valid while the log scrolls.
    pub fn item_content_top(&self, index: usize) -> Option<f32> {
        self.item_tops.get(index).copied().flatten()
    }

    /// [`Self::item_content_top`], or the top of the settled page that contains `index` when the
    /// row itself has not been laid out yet (a culled page of a long history). A jump aimed at the
    /// page brings the row into the laid-out range, and the next frame refines the aim.
    pub fn item_content_top_or_page(&self, index: usize) -> Option<f32> {
        if let Some(top) = self.item_content_top(index) {
            return Some(top);
        }
        let page = self
            .layout
            .pages
            .partition_point(|page| page.index <= index)
            .checked_sub(1)?;
        self.layout.pages.get(page).map(|page| page.y)
    }

    /// The screen y of the content's first row in the last render. Subtract it from a screen
    /// position to get a content-relative one.
    pub fn content_origin(&self) -> f32 {
        self.origin
    }

    /// The column width the last rendered frame laid its rows out at.
    #[cfg(test)]
    pub(crate) fn last_layout_width(&self) -> Option<f32> {
        self.last_reflow_width
    }

    /// Supply the revision of the `items` slice for the **next** [`render`] call.
    ///
    /// The value must change every time the displayed items change - including in-place edits of
    /// an existing `ConvItem`, a late tool result, a final-reply flag, a streaming/edit update or
    /// an append/truncate. A revision that is reused for changed items loses row-cache
    /// invalidation; not calling this at all is safe, it just costs a full-text fingerprint per
    /// cacheable row per frame. Call it before every render (the revision is consumed, so a missed
    /// frame falls back to hashing rather than trusting a stale one).
    pub fn note_items_revision(&mut self, revision: u64) {
        self.items_revision = Some(revision);
    }

    /// Keep a reader's row at the same screen position when the log column changes width.
    ///
    /// Call once after the log's `ScrollArea::show` with the width its rows were laid out at, the
    /// resulting offset, the viewport's screen top, whether the viewport is following the end and
    /// whether the user moved it this frame. Returns an offset to apply on the next frame (for
    /// example through the existing `conversation_scroll_override`) when the width changed while
    /// the reader was away from the bottom; apply that offset before the next paint so the row
    /// lands back on its old screen position instead of drifting by the height change of every
    /// row above it. Following the end, an unchanged width and user movement all simply re-base
    /// the anchor to the current layout.
    pub fn settle_viewport(
        &mut self,
        width: f32,
        offset: f32,
        viewport_top: f32,
        following: bool,
        user_moved: bool,
    ) -> Option<f32> {
        if following || user_moved {
            self.reading_anchor = None;
            return None;
        }
        let Some(anchor) = self.reading_anchor else {
            self.take_reading_anchor(width, viewport_top);
            return None;
        };
        if anchor.width == width {
            // The width is stable (or the correction from the previous frame is now in place), so
            // the current layout is the basis for the next change.
            self.take_reading_anchor(width, viewport_top);
            return None;
        }
        let Some(new_top) = self.item_top(anchor.item) else {
            // The anchored row was rewound away or is no longer laid out.
            self.take_reading_anchor(width, viewport_top);
            return None;
        };
        self.reading_anchor = Some(ReadingAnchor { width, ..anchor });
        let new_height = self
            .item_tops
            .iter()
            .skip(anchor.item + 1)
            .find_map(|top| *top)
            .map(|next| self.origin + next - new_top)
            .filter(|height| *height > 0.5);
        let new_point = new_height.map_or(new_top, |height| new_top + anchor.within * height);
        let target = offset + (new_point - anchor.screen_point);
        ((target - offset).abs() > 0.5).then_some(target)
    }

    /// During a resize, coalesce the next width after a corrected frame, not the correction.
    /// Reuse the complete layout for one frame instead of painting new rows at an old offset.
    pub fn wrap_width(&self, ctx: &egui::Context, requested: f32) -> f32 {
        // A height-only correction (e.g. the composer lost a line) may replay
        // the coalesced frame too. Keep its width until that replay finishes.
        let frame = ctx.cumulative_frame_nr();
        if let Some(previous) = self.last_reflow_width
            && previous != requested
            && self
                .last_replay
                .is_some_and(|replay| replay == frame || replay + 1 == frame)
        {
            ctx.request_repaint();
            return previous;
        }
        requested
    }

    /// The scroll area knows its viewport, not the wrap width adopted ahead of a workbench slide.
    /// It already stores the corrected end offset, but we still need to paint at that offset.
    pub fn settle_viewport_reflow(
        &mut self,
        ctx: &egui::Context,
        width: f32,
        offset: f32,
        viewport_top: f32,
        followed_offset: Option<f32>,
        user_moved: bool,
    ) -> Option<f32> {
        self.last_reflow_width = Some(width);
        let target = self.settle_viewport(width, offset, viewport_top, followed_offset.is_some(), user_moved);
        // The composer can change height even when wrap_width reuses the last
        // layout. Follow the actual end offset, not a change in row width.
        let moved_end = !user_moved && followed_offset.is_some_and(|end| (end - offset).abs() > 0.5);
        if target.is_some() || moved_end {
            self.last_replay = Some(ctx.cumulative_frame_nr());
            ctx.request_discard("conversation: paint rewrapped rows at the corrected scroll offset");
            ctx.request_repaint();
        }
        target
    }

    fn take_reading_anchor(&mut self, width: f32, viewport_top: f32) {
        // The item whose top is at or above the viewport's top edge is what the reader sees first;
        // rows folded into a run share their run's top, so the last such row still names it.
        // Only settled pages are sorted. A live timeline can render tools
        // and notes in a different order, and a closing fold can overlap.
        let prefix = self.layout.pages.last().map_or(0, |page| page.index);
        let (stable, live) = self.item_tops.split_at(prefix);
        let above = |top: &Option<f32>| top.is_some_and(|y| self.origin + y <= viewport_top + 0.5);
        let item = live
            .iter()
            .rposition(above)
            .map(|i| i + prefix)
            .or_else(|| stable.partition_point(above).checked_sub(1));
        self.reading_anchor = item.and_then(|item| {
            let top = &self.item_tops[item];
            let screen_top = self.origin + (*top)?;
            let height = self
                .item_tops
                .iter()
                .skip(item + 1)
                .find_map(|top| *top)
                .map(|next| self.origin + next - screen_top)
                .filter(|height| *height > 0.5);
            let within = height.map_or(0.0, |height| ((viewport_top - screen_top) / height).clamp(0.0, 1.0));
            let screen_point = screen_top + within * height.unwrap_or(0.0);
            Some(ReadingAnchor {
                item,
                screen_point,
                within,
                width,
            })
        });
    }
}

/// Only scalar measurements are retained, never galleys or another copy of the journal.
/// Cold layout measures every row once, keeping find-scroll positions exact. Subsequent frames
/// only lay out visible rows, including static nodes of expanded timelines.
#[derive(Default)]
struct HistoryLayout {
    style: Option<HistoryStyle>,
    pages: Vec<Page>,
    disclosures_changed: bool,
    rows: Vec<Option<RowSize>>,
    /// Static process nodes have different widths and spacing from top-level replies.
    /// Their measurements belong to one transcript revision and one HistoryStyle.
    process_heights: HashMap<usize, NodeSize>,
    open_card_heights: HashMap<Id, f32>,
    /// Only groups seen open can have a closing animation. Don't take egui's
    /// motion-cache lock for every closed header in a multi-year history.
    closing_candidates: HashSet<Id>,
    /// Per-row fingerprints belonging to `fingerprint_revision` for `fingerprint_len` items.
    /// `None` marks a row that cannot use the height cache, so the per-frame loop never has to
    /// rescan its text to rediscover that.
    fingerprints: Vec<Option<u64>>,
    fingerprint_revision: Option<u64>,
    fingerprint_len: usize,
    #[cfg(test)]
    measured: usize,
    #[cfg(test)]
    skipped: usize,
    #[cfg(test)]
    hashed: usize,
    #[cfg(test)]
    visited: usize,
}

/// A sparse seek table, not another copy of each row. Each checkpoint
/// represents the state immediately before a top-level widget's leading gap.
#[derive(Clone, Copy, Default)]
struct Page {
    index: usize,
    widgets: usize,
    assistants: usize,
    user_stamp: u64,
    y: f32,
    margin: f32,
}

const PAGE_ROWS: usize = 64;

#[derive(Clone, PartialEq)]
struct HistoryStyle {
    base_id: Id,
    width: f32,
    font: FontChoice,
    font_size: f32,
    density: Density,
    language: Language,
    palette: Palette,
    pixels_per_point: f32,
    item_spacing: Vec2,
}

#[derive(Clone, Copy)]
struct RowSize {
    fingerprint: u64,
    height: f32,
}

#[derive(Clone, Copy)]
struct NodeSize {
    advance: f32,
    extent: f32,
}

impl HistoryLayout {
    fn skip_group(&mut self, ui: &Ui, body: Id, open: bool, offscreen: bool) -> bool {
        if open {
            self.closing_candidates.insert(body);
            return false;
        }
        if self.closing_candidates.contains(&body) {
            if !barehand_ui::motion::fraction_at_rest(ui.ctx(), body.with("progress"), 0.0) {
                return false;
            }
            self.closing_candidates.remove(&body);
            self.disclosures_changed = true;
        }
        offscreen
    }

    fn prepare(&mut self, style: HistoryStyle, len: usize) {
        if self.style.as_ref() != Some(&style) {
            self.rows.clear();
            self.fingerprints.clear();
            self.fingerprint_revision = None;
            self.fingerprint_len = 0;
            self.style = Some(style);
        }
        self.rows.resize(len, None);
        self.fingerprints.resize(len, None);
        #[cfg(test)]
        {
            self.measured = 0;
            self.skipped = 0;
            self.hashed = 0;
            self.visited = 0;
        }
        // Release scalar metadata after a substantial rewind/session shrink too.
        if self.rows.capacity() > len.saturating_mul(2).max(1024) {
            self.rows.shrink_to_fit();
            self.fingerprints.shrink_to_fit();
        }
    }
}

/// Work/fold topology depends on small row metadata, not reply text or tool output. Compare
/// exactly: callers can edit a slice in place, including late results and final-reply changes.
/// Unchanged frames reuse all run/fold keys without hashing every historical tool ID.
#[derive(Default)]
struct HistoryStructure {
    revision: Option<(u64, usize)>,
    rows: Vec<StructureRow>,
    runs: Vec<WorkGroup>,
    folded: Vec<WorkGroup>,
    #[cfg(test)]
    rebuilds: usize,
}

struct StructureRow {
    kind: std::mem::Discriminant<ConvItem>,
    ts: u64,
    final_reply: bool,
    tool: Option<(Symbol, Option<ToolOutcome>)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ToolOutcome {
    exit_code: Option<i32>,
    killed: bool,
    cancelled: bool,
}

fn tool_outcome(result: &Option<ToolResultInfo>) -> Option<ToolOutcome> {
    result.as_ref().map(|info| ToolOutcome {
        exit_code: info.exit_code,
        killed: info.killed,
        cancelled: info.cancelled,
    })
}

impl StructureRow {
    fn matches(&self, item: &ConvItem) -> bool {
        self.kind == std::mem::discriminant(item)
            && self.ts == item_ts(item).to_bits()
            && self.final_reply == matches!(item, ConvItem::Assistant { final_reply: true, .. })
            && match (&self.tool, item) {
                (Some((old_id, old_outcome)), ConvItem::Tool { id, result, .. }) => {
                    old_id == id && *old_outcome == tool_outcome(result)
                }
                (None, _) => true, // discriminant already excludes tool rows
                _ => false,
            }
    }

    fn new(item: &ConvItem) -> Self {
        Self {
            kind: std::mem::discriminant(item),
            ts: item_ts(item).to_bits(),
            final_reply: matches!(item, ConvItem::Assistant { final_reply: true, .. }),
            tool: match item {
                ConvItem::Tool { id, result, .. } => Some((*id, tool_outcome(result))),
                _ => None,
            },
        }
    }
}

impl HistoryStructure {
    fn prepare_revision(&mut self, items: &[ConvItem], revision: Option<u64>) {
        let Some(revision) = revision else {
            self.prepare(items);
            return;
        };
        let stamp = (revision, items.len());
        if self.revision == Some(stamp) {
            return;
        }
        // The same mutation contract used for fingerprints covers topology. No
        // shadow copy of every row and no linear validation on every scroll tick.
        self.rows.clear();
        self.revision = Some(stamp);
        self.rebuild(items);
    }

    fn rebuild(&mut self, items: &[ConvItem]) {
        group_history(items, &mut self.runs, &mut self.folded);
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }
    }

    fn prepare(&mut self, items: &[ConvItem]) {
        if self.revision.take().is_some()
            || self.rows.len() != items.len()
            || !self.rows.iter().zip(items).all(|(old, item)| old.matches(item))
        {
            self.rebuild(items);
            self.rows.clear();
            self.rows.extend(items.iter().map(StructureRow::new));
            if self.rows.capacity() > items.len().saturating_mul(2).max(1024) {
                self.rows.shrink_to_fit();
            }
        }
    }
}

fn row_fingerprint(item: &ConvItem) -> u64 {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    std::mem::discriminant(item).hash(&mut hash);
    item_ts(item).to_bits().hash(&mut hash);
    match item {
        ConvItem::User {
            text,
            images,
            audio,
            queued,
            user_index,
            ..
        } => {
            text.hash(&mut hash);
            images.hash(&mut hash);
            audio.hash(&mut hash);
            queued.hash(&mut hash);
            user_index.hash(&mut hash);
        }
        ConvItem::Assistant { text, final_reply, .. } => {
            text.hash(&mut hash);
            final_reply.hash(&mut hash);
        }
        ConvItem::Note { text, .. } => text.hash(&mut hash),
        ConvItem::Steer {
            text,
            images,
            audio,
            files,
            ..
        } => {
            text.hash(&mut hash);
            images.hash(&mut hash);
            audio.hash(&mut hash);
            files.hash(&mut hash);
        }
        _ => {}
    }
    hash.finish()
}

/// Called after the leading gap so neither adjacent margin is cached. Only stable
/// heights are reusable; animating folds and async images measure normally.
fn process_node(
    ui: &mut Ui,
    layout: &mut HistoryLayout,
    index: usize,
    width: f32,
    can_skip: bool,
    draw: impl FnOnce(&mut Ui),
) {
    let start = ui.cursor().top();
    if can_skip
        && let Some(&size) = layout.process_heights.get(&index)
        && outside_viewport(ui, size.advance)
    {
        // add_space expands min_rect all the way to the new cursor, whereas
        // an ordinary widget excludes trailing item spacing. A fold measures
        // min_rect, so both values must survive when its last node is culled.
        ui.allocate_space(Vec2::new(width, (size.advance - ui.spacing().item_spacing.y).max(0.0)));
        ui.expand_to_include_y(start + size.extent);
        return;
    }
    ui.with_auto_id_scope(ui.unique_id().with(("process", index)), draw);
    let advance = ui.cursor().top() - start;
    if advance > 0.0 {
        layout.process_heights.insert(
            index,
            NodeSize {
                advance,
                extent: ui.min_rect().bottom() - start,
            },
        );
    }
}

/// Keep the row as the sole interaction target. Only the current galley's
/// visible span owns a tooltip, not its rail, disclosure or adjacent readouts.
fn title_tooltip<T: Into<egui::WidgetText>>(
    response: &egui::Response,
    slot: Rect,
    galley: &Galley,
    full_title: impl FnOnce() -> T,
) {
    if galley.elided
        && response
            .hover_pos()
            .is_some_and(|pos| slot.contains(pos) && pos.x < slot.left() + galley.size().x.min(slot.width()))
    {
        egui::Tooltip::for_enabled(response).show(|ui| {
            ui.set_max_width(ui.spacing().tooltip_width);
            ui.add(egui::Label::new(full_title()).wrap());
        });
    }
}

/// Only the preceding dot is needed to connect a timeline. Drawing in order also keeps
/// a live tool card from painting a second line over the shared connector.
#[derive(Default)]
struct Timeline(Option<f32>);

impl Timeline {
    const HEIGHT: f32 = 22.0;
    const RADIUS: f32 = 3.5;
    const STROKE: f32 = 1.5;
    // At full log width the composer and its shield start at the column edge.
    // Inset the whole stroked circle, including its antialiased fringe.
    const RAIL_X: f32 = 7.0;
    const TITLE_X: f32 = 18.0;
    const ARROW_WIDTH: f32 = 18.0;

    fn title_slot(rect: Rect, trailing: f32) -> Rect {
        let left = rect.left() + Self::TITLE_X;
        rect.with_min_x(left).with_max_x((rect.right() - trailing).max(left))
    }

    fn header(ui: &mut Ui, width: f32, disclosure: Option<Id>) -> (Rect, egui::Response) {
        let (rect, hover) = ui.allocate_exact_size(Vec2::new(width, Self::HEIGHT), Sense::hover());
        let response = match disclosure {
            Some(id) => ui
                .interact(rect, id, Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand),
            None => hover,
        };
        (rect, response)
    }

    fn center(origin: Pos2) -> Pos2 {
        origin + Vec2::new(Self::RAIL_X, Self::HEIGHT * 0.5)
    }

    fn guide(ui: &Ui, x: f32, start: f32, end: f32, color: Color32) {
        if end > start {
            ui.painter().vline(x, start..=end, Stroke::new(1.0, color));
        }
    }

    fn emphasis(response: &egui::Response) -> f32 {
        barehand_ui::motion::glow(
            &response.ctx,
            response.id.with("hover"),
            response.hovered() || response.has_focus(),
        )
    }

    // Keep transient ink out of the layout job (and therefore the galley cache key).
    fn paint_title(painter: &egui::Painter, x: f32, y: f32, title: Arc<Galley>, ink: Color32) {
        painter.galley(barehand_ui::widgets::label_body_top(&title, x, y), title, ink);
    }

    fn fold_header(
        ui: &Ui,
        rect: Rect,
        (title, ink): (Arc<Galley>, Color32),
        color: Color32,
        fold: &Fold,
        icons: &mut IconCache,
        faint: Color32,
    ) {
        let painter = &ui.painter().with_clip_rect(rect);
        let dot = Self::center(rect.min);
        painter.circle_stroke(dot, Self::RADIUS, Stroke::new(Self::STROKE, color));
        let x = rect.left() + Self::TITLE_X;
        let arrow = Pos2::new(x + title.size().x + Self::ARROW_WIDTH * 0.5, dot.y);
        let chrome = chrome_cursor(ui);
        Self::paint_title(painter, x, dot.y, title, ink);
        mark_chrome(ui, chrome);
        fold.arrow(icons, painter, arrow, faint);
    }

    fn connect(&mut self, ui: &Ui, color: Color32) {
        let point = Self::center(ui.cursor().min);
        let Some(previous) = self.0.replace(point.y) else {
            return;
        };
        let gap = Self::RADIUS + 2.0;
        let start = previous + gap;
        let end = point.y - gap;
        let clip = ui.clip_rect();
        if end >= clip.top() && start <= clip.bottom() {
            Self::guide(ui, point.x, start, end, color);
        }
    }
}

fn outside_viewport(ui: &Ui, height: f32) -> bool {
    let top = ui.cursor().top();
    !LayoutBands::new(ui).overlaps(top, height)
}

/// One egui allocation per *run* of culled widgets, not one per historical
/// message. Keep the real cursor (and hence rounding) near the visible rows.
#[derive(Default)]
struct CulledRows {
    count: usize,
    next: f32,
}

impl CulledRows {
    fn top(&self, ui: &Ui) -> f32 {
        if self.count == 0 { ui.cursor().top() } else { self.next }
    }

    fn push(&mut self, next: f32) {
        self.count += 1;
        self.next = next;
    }

    fn flush(&mut self, ui: &mut Ui, width: f32) {
        if self.count > 0 {
            let advance = self.next - ui.cursor().top();
            ui.allocate_space(Vec2::new(width, (advance - ui.spacing().item_spacing.y).max(0.0)));
            ui.skip_ahead_auto_ids(self.count - 1);
            self.count = 0;
        }
    }
}

/// Yield the cards' sorted row indices with the one forced logical line merged in at its sorted
/// position. The existing `skip_ahead_auto_ids` bookkeeping stays exactly sequential and every
/// other row stays virtualized.
fn merge_forced_line(lines: impl Iterator<Item = usize>, forced: Option<usize>) -> impl Iterator<Item = usize> {
    let mut lines = lines.peekable();
    let mut forced = forced;
    std::iter::from_fn(move || {
        // The forced line can trail every band-visible row (the virtualized output ends long
        // before it), so exhaustion of `lines` must still yield it rather than end the iterator.
        let Some(&line) = lines.peek() else {
            return forced.take();
        };
        if forced.is_some_and(|forced| forced < line) {
            return forced.take();
        }
        let line = lines.next()?;
        if forced == Some(line) {
            forced = None;
        }
        Some(line)
    })
}

const TOOL_LINE_HEIGHT: f32 = 20.0;

fn tool_line(ctx: &egui::Context, line: &str, width: f32, palette: Palette) -> Arc<Galley> {
    let font = FontId::new(12.5, fonts::named(fonts::MONO));
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = width;
    job.append(
        line,
        0.0,
        egui::TextFormat {
            baseline_from_center: Some(fonts::code_baseline(font.size)),
            font_id: font,
            color: palette.soft,
            line_height: Some(TOOL_LINE_HEIGHT),
            ..Default::default()
        },
    );
    ctx.fonts_mut(|f| f.layout_job(job))
}

impl ToolCardLayout {
    const BORDER: f32 = 1.0;
    const PAD: f32 = 12.0;
    const NUMBER_GAP: f32 = 8.0;

    fn command_width(&self) -> f32 {
        (self.body_width - 2.0 * (Self::BORDER + Self::PAD)).max(20.0)
    }

    fn update(&mut self, ctx: &egui::Context, width: f32, body: ToolBody<'_>, running: bool, palette: Palette) {
        let ToolBody { command, output } = body;
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        width.to_bits().hash(&mut hash);
        ctx.pixels_per_point().to_bits().hash(&mut hash);
        command.hash(&mut hash);
        (!running).then_some(output).hash(&mut hash);
        let key = Some(hash.finish());
        if self.key != key {
            self.key = key;
            self.body_width = (width - Timeline::TITLE_X).max(0.0);
            self.command_height = command.map_or(0.0, |text| {
                tool_line(ctx, text, self.command_width(), palette)
                    .size()
                    .y
                    .max(TOOL_LINE_HEIGHT)
            });
            self.output.clear();
            self.preview = String::new();
        } else if !running || output == self.preview {
            return;
        }
        // Live events can replace any suffix. Only a verified append at the
        // same wrap width can reuse rows; the old last line may still grow.
        let line_count = if let Some(suffix) = output.strip_prefix(&self.preview)
            && !self.preview.is_empty()
        {
            let count = self.output.len() + suffix.bytes().filter(|&b| b == b'\n').count();
            self.preview.push_str(suffix);
            count
        } else {
            if running {
                output.clone_into(&mut self.preview);
            }
            self.output.clear();
            output.lines().count()
        };
        let digits = (line_count.max(1).ilog10() + 1) as f32;
        self.gutter = 10.0 + digits * 7.5;
        let output_width = (self.command_width() - self.gutter - Self::NUMBER_GAP).max(20.0);
        if self.output_width != output_width {
            self.output.clear();
            self.output_width = output_width;
        } else if self.output.len() == line_count {
            self.output.pop();
        }
        measure_lines(&mut self.output, output, line_count, |_, line| {
            #[cfg(test)]
            TOOL_LINES_MEASURED.with(|count| count.set(count.get() + 1));
            tool_line(ctx, line, output_width, palette)
                .size()
                .y
                .max(TOOL_LINE_HEIGHT)
        });
        let output_height = self.output.last().map_or(0.0, |row| row.bottom);
        self.separator_space = if command.is_some() && !output.is_empty() {
            16.0 + Self::BORDER
        } else {
            0.0
        };
        self.row_height = 2.0 * Self::BORDER + 16.0 + self.command_height + self.separator_space + output_height;
        #[cfg(test)]
        TOOL_CARD_LAYOUTS.with(|count| count.set(count.get() + 1));
    }
}

#[cfg(test)]
thread_local! {
    static SKIPPED_TOOL_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TOOL_LINES_MEASURED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TOOL_CARD_LAYOUTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Opacity of a row that is arriving: it starts at `from` and eases to fully opaque.
fn arriving_opacity(elapsed_s: f32, seconds: f32, from: f32) -> f32 {
    from + (1.0 - from) * barehand_ui::motion::ease((elapsed_s / seconds).clamp(0.0, 1.0))
}

/// Paint a row that has just arrived: it rises into place and fades in from `from_opacity` over
/// `seconds`. Layout is untouched, and the UI identity is the same before, during and after, so a
/// conditional scope cannot replace labels under an in-progress selection.
fn paint_arriving_row(ui: &mut Ui, elapsed: Option<f32>, seconds: f32, from_opacity: f32, draw: impl FnOnce(&mut Ui)) {
    let Some(elapsed) =
        elapsed.filter(|elapsed| barehand_ui::motion::enabled(ui.ctx()) && (0.0..seconds).contains(elapsed))
    else {
        draw(ui);
        return;
    };
    // The one arrival curve: the same `motion::ease` every entrance in the app samples.
    let t = barehand_ui::motion::ease(elapsed / seconds);
    let layer = ui.layer_id();
    let mark = barehand_ui::motion::mark(ui.ctx(), layer);
    let opacity = ui.opacity();
    ui.multiply_opacity(arriving_opacity(elapsed, seconds, from_opacity));
    draw(ui);
    ui.set_opacity(opacity);
    barehand_ui::motion::transform_since(
        ui.ctx(),
        layer,
        mark,
        egui::emath::TSTransform::from_translation(Vec2::new(0.0, barehand_ui::motion::RISE_FROM * (1.0 - t))),
    );
    ui.ctx().request_repaint();
}

/// A reply that just settled starts at 55% opacity, so it never flashes, and rises the last points.
fn paint_settled_reply(ui: &mut Ui, elapsed: Option<f32>, draw: impl FnOnce(&mut Ui)) {
    paint_arriving_row(ui, elapsed, barehand_ui::motion::SETTLE_SECONDS, 0.55, draw);
}

/// How far a disclosure's body lifts while it closes, and from where it settles when it opens.
const FOLD_LIFT: f32 = 4.0;

/// A closed group can still be shrinking. Its own transition, not the saved open states
/// of hidden children, determines whether only the header remains.
fn closed_fold_offscreen(ui: &Ui, body_id: Id, open: bool) -> bool {
    !open
        && outside_viewport(ui, Timeline::HEIGHT)
        && barehand_ui::motion::fraction_at_rest(ui.ctx(), body_id.with("progress"), 0.0)
}

/// Whether a row's height can be cached by its content fingerprint. Images can finish decoding
/// asynchronously and Markdown with images can change height without a text edit.
fn cacheable_row(item: &ConvItem) -> bool {
    match item {
        ConvItem::User { images, .. } => images.is_empty(),
        ConvItem::Assistant { text, .. } => !text.contains("!["),
        ConvItem::Note { .. } => true,
        _ => false,
    }
}

const USER_BUBBLE_EXTRA: f32 = 22.0;
const REPLY_FOOTER_GAP: f32 = 8.0;
const REPLY_FOOTER_HEIGHT: f32 = 28.0;

fn user_galley(ctx: &egui::Context, style: LogStyle, text: &str, width: f32) -> Arc<egui::Galley> {
    layout_text(
        ctx,
        text,
        fonts::font_named(style.font_size, fonts::READING),
        style.palette.ink,
        (width - 28.0).max(10.0),
        Some(style.font_size * 1.55),
    )
}

/// Cold layout must know exact wrapped heights for jumps. Use the renderer’s
/// actual font job, but no child UI or interaction tree for out-of-band prose.
fn simple_row_height(ui: &Ui, item: &ConvItem, view: &LogView<'_>) -> Option<f32> {
    let style = view.style;
    match item {
        ConvItem::User {
            text, images, audio, ..
        } if !text.is_empty() && images.is_empty() && audio.is_empty() && !text.contains(['/', '\\']) => {
            Some(user_galley(ui.ctx(), style, text, view.width).size().y + USER_BUBBLE_EXTRA)
        }
        ConvItem::Assistant { text, final_reply, .. } => {
            let galley = markdown::plain_galley(
                ui.ctx(),
                text,
                view.width,
                style.font,
                style.font_size,
                style.palette.ink,
            )?;
            let footer = if *final_reply {
                ui.spacing().item_spacing.y + REPLY_FOOTER_GAP + REPLY_FOOTER_HEIGHT
            } else {
                0.0
            };
            Some(galley.size().y + footer)
        }
        _ => None,
    }
}

/// A live run can grow without losing its fold. A completed turn is identified by
/// both ends, including the final reply it belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WorkKey {
    Run(usize),
    Turn { start: usize, end: usize },
}

#[derive(Clone, Debug, PartialEq)]
struct WorkGroup {
    start: usize,
    end: usize,
    started: f64,
    ended: f64,
    failed: usize,
    stopped: usize,
    assistants: usize,
}

impl WorkGroup {
    fn run_key(&self) -> WorkKey {
        WorkKey::Run(self.start)
    }
    fn turn_key(&self) -> WorkKey {
        WorkKey::Turn {
            start: self.start,
            end: self.end,
        }
    }

    fn new(items: &[ConvItem], start: usize, end: usize, started: f64) -> Self {
        let mut group = Self {
            start,
            end,
            started,
            ended: items
                .get(end)
                .map_or_else(|| items[start..].iter().map(item_ts).fold(started, f64::max), item_ts),
            failed: 0,
            stopped: 0,
            assistants: 0,
        };
        for item in &items[start..end] {
            match item {
                ConvItem::Tool {
                    result: Some(result), ..
                } if result.cancelled || result.killed => group.stopped += 1,
                ConvItem::Tool {
                    result: Some(result), ..
                } if result.exit_code.is_some_and(|code| code != 0) => group.failed += 1,
                ConvItem::Assistant { .. } => group.assistants += 1,
                _ => {}
            }
        }
        group
    }
}

fn item_ts(item: &ConvItem) -> f64 {
    match item {
        ConvItem::User { ts, .. }
        | ConvItem::Steer { ts, .. }
        | ConvItem::Assistant { ts, .. }
        | ConvItem::Reasoning { ts, .. }
        | ConvItem::Note { ts, .. }
        | ConvItem::Tool { ts, .. }
        | ConvItem::TurnEnd { ts, .. } => *ts,
    }
}

fn is_process_item(item: &ConvItem) -> bool {
    matches!(
        item,
        ConvItem::Tool { .. } | ConvItem::Reasoning { .. } | ConvItem::Note { .. }
    )
}

/// A steering message is a visible user row, never part of a collapsed model turn.
/// Runs inside a completed fold are painted directly by that fold, so only store runs
/// before, between and after the folds. Keep the two sorted indexes for viewport seeks.
fn group_history(items: &[ConvItem], runs: &mut Vec<WorkGroup>, folded: &mut Vec<WorkGroup>) {
    runs.clear();
    folded.clear();
    let mut start = 0;
    let mut has_work = false;
    for (index, item) in items.iter().enumerate() {
        match item {
            ConvItem::User { .. } | ConvItem::Steer { .. } | ConvItem::TurnEnd { .. } => {
                append_runs(items, start..index, runs);
            }
            ConvItem::Assistant { final_reply: true, .. } => {
                if has_work {
                    folded.push(WorkGroup::new(items, start, index, item_ts(&items[start])));
                }
            }
            _ => {
                has_work |= is_process_item(item);
                continue;
            }
        }
        start = index + 1;
        has_work = false;
    }
    append_runs(items, start..items.len(), runs);
    for groups in [runs, folded] {
        if groups.capacity() > groups.len().saturating_mul(2).max(1024) {
            groups.shrink_to_fit();
        }
    }
}

fn append_runs(items: &[ConvItem], range: Range<usize>, runs: &mut Vec<WorkGroup>) {
    let mut index = range.start;
    while index < range.end {
        if !is_process_item(&items[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < range.end && is_process_item(&items[index]) {
            index += 1;
        }
        let started = item_ts(&items[start.saturating_sub(1)]);
        runs.push(WorkGroup::new(items, start, index, started));
    }
}

fn worked_label(run: &WorkGroup, language: Language) -> String {
    let elapsed = run.ended - run.started;
    if elapsed < 1.0 {
        t(language, "Worked", "已工作").to_owned()
    } else {
        format!("{} {}", t(language, "Worked for", "用了"), crate::Elapsed(elapsed))
    }
}

fn run_counts(run: &WorkGroup, language: Language) -> String {
    use std::fmt::Write;
    let mut counts = String::new();
    for (count, label) in [
        (run.failed, t(language, "failed", "个失败")),
        (run.stopped, t(language, "stopped", "个已停止")),
    ] {
        if count > 0 {
            write!(counts, " · {count} {label}").unwrap();
        }
    }
    counts
}

/// How long until the Working line's elapsed label next changes. `Elapsed` rounds to the
/// nearest second and the label only appears once a second has elapsed, so its visible boundaries
/// are the first second and then every half-second after it. Scheduling to those boundaries
/// replaces an unconditional 500 ms wake-up for the whole turn; once the label reaches minutes it
/// changes only when the rounded seconds cross the next minute.
fn working_repaint_delay(elapsed: f64) -> Option<std::time::Duration> {
    if !elapsed.is_finite() || elapsed < 0.0 {
        return None;
    }
    let next = if elapsed < 1.0 {
        1.0
    } else {
        let rounded = elapsed.round();
        if rounded < 3600.0 {
            rounded + 0.5
        } else {
            ((rounded / 60.0).floor() + 1.0) * 60.0 - 0.5
        }
    };
    // A hair late guarantees the repainted frame is past the boundary, not one frame before it.
    Some(std::time::Duration::from_secs_f64((next - elapsed).max(0.0) + 0.005))
}

/// Indexed changes to already-persisted rows. A result may complete a call from an older batch.
#[derive(Debug)]
enum RowEdit {
    ToolResult(ToolResultInfo),
    FinalReply(Option<DecodeRate>),
}

impl RowEdit {
    fn apply(self, item: &mut ConvItem) {
        match (self, item) {
            (Self::ToolResult(info), ConvItem::Tool { result, .. }) => *result = Some(info),
            (
                Self::FinalReply(rate),
                ConvItem::Assistant {
                    final_reply,
                    decode_tps,
                    ..
                },
            ) => {
                *final_reply = true;
                *decode_tps = rate;
            }
            _ => {}
        }
    }
}

/// Owned append batch; no historical row payload is cloned or retained by the loader.
#[derive(Default, Debug)]
pub(super) struct JournalDelta {
    pub reset: bool,
    pub more: bool,
    pub base_len: usize,
    pub users: u32,
    pub appended: Vec<ConvItem>,
    edits: Vec<(usize, RowEdit)>,
}

impl JournalDelta {
    fn edit(&mut self, index: usize, edit: RowEdit) {
        if index >= self.base_len {
            if let Some(item) = self.appended.get_mut(index - self.base_len) {
                edit.apply(item);
            }
        } else {
            self.edits.push((index, edit));
        }
    }

    /// Rows before this boundary survive both the journal edits and replacement
    /// of any optimistic suffix. Edits can arrive out of row order.
    pub fn unchanged_prefix(&self) -> usize {
        if self.reset {
            0
        } else {
            self.edits
                .iter()
                .map(|(index, _)| *index)
                .min()
                .unwrap_or(self.base_len)
        }
    }

    pub fn changed(&self) -> bool {
        self.reset || !self.appended.is_empty() || !self.edits.is_empty()
    }

    /// The caller removes any optimistic suffix before applying a persisted batch.
    pub fn apply(self, items: &mut Vec<ConvItem>) {
        if self.reset {
            // Take ownership of the loaded rows, including their allocation.
            debug_assert!(self.edits.is_empty() && self.base_len == 0);
            *items = self.appended;
            return;
        }
        debug_assert_eq!(items.len(), self.base_len);
        for (index, edit) in self.edits {
            if let Some(item) = items.get_mut(index) {
                edit.apply(item);
            }
        }
        items.extend(self.appended);
    }
}

/// Stable card identity, independent of batch boundaries and repeated wire call IDs.
/// Only the parser's result-pairing map needs to retain the original spelling.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) enum Symbol {
    History(usize),
    Live(usize),
}

#[cfg(test)]
pub(super) fn test_symbol(id: &str) -> Symbol {
    Symbol::History(block_digest(id.as_bytes()) as usize)
}

/// One tool row. `parser` owns the row counter and the call pairing, so the row goes through the
/// same push every other row does. A result-less call is a row waiting for its result, not a
/// drawable card yet.
fn push_tool_call(
    parser: &mut JournalParser,
    delta: &mut JournalDelta,
    id: String,
    name: String,
    args: Value,
    ts: f64,
    result: Option<ToolResultInfo>,
) {
    let index = parser.rows;
    parser.push(
        delta,
        ConvItem::Tool {
            id: Symbol::History(index),
            name,
            args,
            result,
            ts,
        },
    );
    parser.tools.insert(id, index);
}

#[derive(Default, Clone)]
struct JournalParser {
    tools: HashMap<String, usize>,
    last_assistant: Option<usize>,
    decode: DecodeTotals,
    started: f64,
    user_index: u32,
    rows: usize,
}

impl JournalParser {
    fn push(&mut self, delta: &mut JournalDelta, item: ConvItem) {
        delta.appended.push(item);
        self.rows += 1;
    }

    fn event(&mut self, event: JournalEvent, delta: &mut JournalDelta) {
        match event {
            JournalEvent::User {
                text,
                images,
                audio,
                queued,
                ts,
            } => {
                if !queued || self.started <= 0.0 {
                    self.last_assistant = None;
                    self.started = ts;
                    self.decode = DecodeTotals::default();
                }
                self.push(
                    delta,
                    ConvItem::User {
                        text,
                        images,
                        audio,
                        queued,
                        ts,
                        user_index: self.user_index,
                    },
                );
                self.user_index = self.user_index.saturating_add(1);
            }
            JournalEvent::Assistant { text, ts } => {
                if !text.trim().is_empty() {
                    self.last_assistant = Some(self.rows);
                    self.push(
                        delta,
                        ConvItem::Assistant {
                            text,
                            ts,
                            final_reply: false,
                            decode_tps: None,
                        },
                    );
                }
            }
            JournalEvent::Reasoning {
                text,
                summary,
                phases,
                ts,
            } => {
                if !text.trim().is_empty() {
                    // Legacy journals joined provider parts with blank lines. This fallback
                    // runs once on the history reader, not on every frame or streamed token.
                    let phases = summary.then(|| {
                        phases
                            .filter(|n| *n > 0)
                            .unwrap_or_else(|| text.split("\n\n").filter(|part| !part.trim().is_empty()).count().max(1))
                    });
                    self.push(delta, ConvItem::Reasoning { text, phases, ts });
                }
            }
            JournalEvent::Note { text, ts } => {
                if !text.trim().is_empty() {
                    self.push(
                        delta,
                        ConvItem::Note {
                            text: timeline_note(text),
                            ts,
                        },
                    );
                }
            }
            JournalEvent::Steer {
                text,
                images,
                audio,
                files,
                ts,
            } => {
                if !text.trim().is_empty() || !images.is_empty() || !audio.is_empty() || !files.is_empty() {
                    self.last_assistant = None;
                    self.push(
                        delta,
                        ConvItem::Steer {
                            text,
                            images,
                            audio,
                            files,
                            ts,
                        },
                    );
                }
            }
            JournalEvent::ToolCall { id, tool, args, ts } => {
                push_tool_call(self, delta, id, tool, args, ts, None);
            }
            JournalEvent::ToolResult {
                id,
                tool,
                exit_code,
                killed,
                sleep_end,
                duration_s,
                result,
                ts,
                ..
            } => {
                let info = ToolResultInfo {
                    sleep_end,
                    duration_ms: (duration_s * 1000.0).round() as u32,
                    exit_code,
                    killed,
                    cancelled: false,
                    result,
                };
                if let Some(index) = self.tools.get(&id).copied() {
                    delta.edit(index, RowEdit::ToolResult(info));
                } else {
                    push_tool_call(self, delta, id, tool, Value::Null, ts, Some(info));
                }
            }
            JournalEvent::Step {
                output_tokens: Some(tokens),
                decode_s,
                ..
            } => self.decode.add(tokens, decode_s),
            JournalEvent::TurnEnd { status, summary, ts } => {
                if status == "replied" {
                    let decode = std::mem::take(&mut self.decode);
                    let started = std::mem::take(&mut self.started);
                    if let Some(index) = self.last_assistant {
                        delta.edit(index, RowEdit::FinalReply(decode.tps(started, ts)));
                    }
                } else {
                    self.push(delta, ConvItem::TurnEnd { status, summary, ts });
                }
                self.last_assistant = None;
            }
            _ => {}
        }
        delta.users = self.user_index;
    }
}

/// Bytes per verification block. A block is digested once and then stands for itself.
const VERIFY_BLOCK: usize = 64 * 1024;

/// Recheck the head and these last blocks, including the one still being written.
const RECHECK_BLOCKS: usize = 2;

/// The journal is append-only in normal use. Keep only fingerprints and the unfinished
/// JSONL record, not a second copy of all the strings already owned by `ConvItem`.
#[derive(Default, Clone)]
pub(super) struct JournalCursor {
    bytes: usize,
    pending: Vec<u8>,
    blocks: Vec<u64>,
    file_id: Option<(u64, u64)>,
    parser: JournalParser,
    created: Option<std::time::SystemTime>,
    modified: Option<std::time::SystemTime>,
    #[cfg(test)]
    verified: usize,
    #[cfg(test)]
    last_read: usize,
}

fn block_digest(bytes: &[u8]) -> u64 {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hash);
    hash.finish()
}

fn journal_read_cancelled() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, "journal read cancelled")
}

impl JournalCursor {
    pub fn source_len(&self) -> u64 {
        self.bytes as u64
    }

    /// Leave the file at the append point and its final partial block in `buffer`.
    /// A changed timestamp *without* growth warrants checking the middle as well.
    fn verify(
        &mut self,
        file: &mut std::fs::File,
        buffer: &mut [u8],
        full: bool,
        cancel: &barehand_core::cancel::CancelToken,
    ) -> std::io::Result<bool> {
        use std::io::{Read, Seek, SeekFrom};
        let first = if full {
            0
        } else {
            self.blocks.len().saturating_sub(RECHECK_BLOCKS)
        };
        for index in (0..first.min(1)).chain(first..self.blocks.len()) {
            if cancel.is_cancelled() {
                return Err(journal_read_cancelled());
            }
            let offset = index * VERIFY_BLOCK;
            if index == first && index > 1 {
                file.seek(SeekFrom::Start(offset as u64))?;
            }
            let block = &mut buffer[..(self.bytes - offset).min(VERIFY_BLOCK)];
            file.read_exact(block)?;
            #[cfg(test)]
            {
                self.verified += block.len();
            }
            if block_digest(block) != self.blocks[index] {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn parse(&mut self, bytes: &[u8], delta: &mut JournalDelta) {
        // Parse complete lines directly from the read buffer. Only a record
        // straddling a block (or a writer's partial UTF-8 write) needs copying.
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            if !part.ends_with(b"\n") {
                self.pending.extend_from_slice(part);
                break;
            }
            let line = if self.pending.is_empty() {
                part
            } else {
                self.pending.extend_from_slice(part);
                self.pending.as_slice()
            };
            barehand_core::journal::visit_line(line, &mut |event| {
                self.parser.event(event, delta);
                true
            });
            self.pending.clear();
        }
    }

    #[cfg(test)]
    pub fn refresh(&mut self, path: &Path) -> std::io::Result<JournalDelta> {
        self.refresh_cancellable(path, &barehand_core::cancel::CancelToken::new(), None)
    }

    /// Read and parse one journal snapshot on the caller's worker, stopping between 64 KiB
    /// blocks when `cancel` fires. A cancelled read returns `ErrorKind::Interrupted` and commits
    /// nothing: `self` keeps its last fully committed snapshot (or stays default if none yet).
    /// Parse/verify runs on a staged clone of the cursor so no partial blocks or rows land on
    /// `self` before the whole snapshot is committed.
    pub fn refresh_cancellable(
        &mut self,
        path: &Path,
        cancel: &barehand_core::cancel::CancelToken,
        through: Option<u64>,
    ) -> std::io::Result<JournalDelta> {
        // No partially parsed batch can become the base of a subsequent append.
        // The UI retains its last committed rows until a complete replacement arrives.
        let mut working = self.clone();
        match working.read_snapshot(path, cancel, through) {
            Ok(delta) => {
                *self = working;
                Ok(delta)
            }
            Err(error) => {
                if error.kind() != std::io::ErrorKind::Interrupted {
                    *self = Self::default();
                }
                Err(if error.kind() == std::io::ErrorKind::UnexpectedEof {
                    std::io::ErrorKind::WouldBlock.into()
                } else {
                    error
                })
            }
        }
    }

    fn read_snapshot(
        &mut self,
        path: &Path,
        cancel: &barehand_core::cancel::CancelToken,
        through: Option<u64>,
    ) -> std::io::Result<JournalDelta> {
        use std::io::{Read, Seek};
        if cancel.is_cancelled() {
            return Err(journal_read_cancelled());
        }
        let mut file = match barehand_core::paths::open_reader(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                *self = Self::default();
                return Ok(JournalDelta {
                    reset: true,
                    ..Default::default()
                });
            }
            Err(error) => return Err(error),
        };
        let before = file.metadata()?;
        let file_id = barehand_agent::file_identity(&file)?;
        let created = before.created().ok();
        let modified = before.modified().ok();
        // A busy reader may start after the next call has already written its
        // reasoning and tools. Those rows still belong to the live renderer.
        let len = before.len().min(through.unwrap_or(u64::MAX)) as usize;
        let mut buffer = vec![0; VERIFY_BLOCK.min(len)];
        #[cfg(test)]
        {
            self.verified = 0;
        }
        let reset = self.file_id != Some(file_id)
            || created != self.created
            || len < self.bytes
            || !self.verify(
                &mut file,
                &mut buffer,
                len == self.bytes && modified != self.modified,
                cancel,
            )?;
        if reset {
            file.rewind()?;
            *self = Self::default();
        }
        let mut delta = JournalDelta {
            reset,
            base_len: self.parser.rows,
            users: self.parser.user_index,
            ..Default::default()
        };
        #[cfg(test)]
        {
            self.last_read = self.verified + len - self.bytes;
        }
        while self.bytes < len {
            if cancel.is_cancelled() {
                return Err(journal_read_cancelled());
            }
            let start = self.bytes % VERIFY_BLOCK;
            let end = start + (len - self.bytes).min(VERIFY_BLOCK - start);
            file.read_exact(&mut buffer[start..end])?;
            self.blocks.truncate(self.bytes / VERIFY_BLOCK);
            self.blocks.push(block_digest(&buffer[..end]));
            self.parse(&buffer[start..end], &mut delta);
            self.bytes += end - start;
        }
        if self.pending.is_empty() && self.pending.capacity() > VERIFY_BLOCK {
            self.pending = Vec::new();
        }
        let after = file.metadata()?;
        let current_file = barehand_core::paths::open_reader(path)?;
        let current = current_file.metadata()?;
        // A long first parse can overlap the next append. Publish that complete
        // prefix now instead of restarting from byte zero until the writer stops.
        let grew = current.len() > before.len();
        delta.more = grew && through.is_none();
        let stable = |meta: &std::fs::Metadata| {
            meta.created().ok() == created
                && (meta.len() > before.len() || (meta.len() == before.len() && meta.modified().ok() == modified))
        };
        let mut current_file = current_file;
        if !stable(&after)
            || !stable(&current)
            || barehand_agent::file_identity(&current_file)? != file_id
            || (grew && !self.verify(&mut current_file, &mut buffer, false, cancel)?)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "journal changed while reading",
            ));
        }
        self.created = created;
        self.modified = modified;
        self.file_id = Some(file_id);
        Ok(delta)
    }
}

/// Opening a session raises its latest row once. A cached session has no delta to notice, so the
/// open itself is the event; a cold session keeps the flag until its history lands.
fn schedule_open_rise(state: &mut ConversationUiState, items: &[ConvItem], now: f64) {
    if !state.open_rise {
        return;
    }
    let Some(last) = items.last() else {
        return;
    };
    state.open_rise = false;
    state.primed = true;
    state.last_item_len = items.len();
    state.fresh = None;
    state.settled = None;
    match last {
        ConvItem::User { .. } => state.fresh = Some((items.len() - 1, now)),
        ConvItem::Assistant { .. } => state.settled = Some((items.len() - 1, now)),
        _ => {}
    }
}

/// Immutable settings shared by each row in a log pass.
#[derive(Clone, Copy)]
pub(super) struct LogStyle {
    pub palette: Palette,
    pub language: Language,
    pub font: FontChoice,
    pub font_size: f32,
    pub density: Density,
}

pub(super) struct LogView<'a> {
    pub items: &'a [ConvItem],
    pub live: Option<&'a LiveTurn>,
    pub base_id: Id,
    pub width: f32,
    pub menu_anchor: Option<Pos2>,
    pub style: LogStyle,
    pub images_dir: &'a Path,
    pub link_base: Option<&'a Path>,
    pub find: Option<(&'a Query, ResolvedHit)>,
}

#[derive(Default)]
pub(super) struct LogActions {
    pub open_image: Option<ImageOpen>,
    pub rewind: Option<RewindRequest>,
    pub branch: Option<BranchRequest>,
    pub retry: Option<f64>,
    pub open_file: Option<PathBuf>,
    pub open_reply_image: Option<super::reply_images::ReplyImage>,
    pub menu: Option<ContextMenu>,
}

pub(super) fn secondary_click(input: &egui::InputState) -> Option<Pos2> {
    if !input.pointer.secondary_clicked() {
        return None;
    }
    input
        .pointer_button_event(egui::PointerButton::Secondary, false)
        .map(|(pos, _)| pos)
}

pub(super) fn render(
    ui: &mut Ui,
    view: LogView<'_>,
    state: &mut ConversationUiState,
    icons: &mut IconCache,
    images_cache: &mut AttachmentImages,
) -> LogActions {
    let LogView {
        items,
        live,
        width,
        menu_anchor,
        style,
        base_id,
        find,
        ..
    } = view;
    let LogStyle {
        palette,
        language,
        font,
        font_size,
        density,
    } = style;
    let mut actions = LogActions::default();
    // Record where this conversation's shapes begin, so the find highlight can inspect only the
    // text painted by this call after the layout has assigned every item its final rows.
    let highlight_layer = ui.layer_id();
    let highlight_start = find.map_or(0, |_| {
        ui.ctx()
            .graphics_mut(|graphics| graphics.get(highlight_layer).map_or(0, |list| list.next_idx().0))
    });
    // Chrome text (line numbers, timestamps, fold headers) is excluded from the find overlay's
    // occurrence order. Record it only while find is open so idle frames pay nothing.
    begin_chrome_frame(ui.ctx(), find.is_some());
    state.live_reply_rect = None;
    state.find_target_rect = None;
    state.find_output_painted = None;
    let pacing_call = live.map(LiveTurn::identity);
    if pacing_call != state.pacing_call || live.is_some_and(|turn| turn.assistant_text.is_empty()) {
        // A turn this panel has not been pacing is text the reader never watched arrive: coming
        // back to a conversation shows what is already there at once.
        let arriving = state.pacing_call.map(|call| call.0) != pacing_call.map(|call| call.0);
        if pacing_call != state.pacing_call {
            // Live tool indices are local to a model call. Reusing slot zero must not open
            // another command, even when the person keeps the Working group open.
            state.open_tools.retain(|id| matches!(id, Symbol::History(_)));
            state.tool_cards.retain(|id, _| matches!(id, Symbol::History(_)));
            state.live_reasoning_open = false;
            state.live_summary_open = false;
            if arriving && state.pacing_call.is_some() {
                state.live_work_open = false;
            }
            state.live_replying = false;
        }
        state.pacing.reset();
        state.pacing_call = pacing_call;
        if arriving && let Some(turn) = live {
            state.pacing.catch_up(&turn.assistant_text);
        }
    }
    let row_menu = |ui: &Ui, start: Pos2| {
        menu_anchor.filter(|&pos| {
            let height = (ui.cursor().top() - start.y).max(1.0);
            Rect::from_min_size(start, Vec2::new(width, height))
                .intersect(ui.clip_rect())
                .contains(pos)
        })
    };
    let gap = |ui: &mut Ui, top: f32, pending: &mut f32| {
        let gap = top.max(*pending);
        if gap > 0.0 {
            ui.add_space(gap);
        }
        *pending = 0.0;
    };

    // Move the metadata cache out while controls borrow the rest of the state mutably.
    let mut structure = std::mem::take(&mut state.structure);
    structure.prepare_revision(items, state.items_revision);
    let runs = &structure.runs;
    let folded = &structure.folded;
    let settle_now = ui.input(|input| input.time);
    schedule_open_rise(state, items, settle_now);
    if !state.primed {
        state.primed = true;
        state.last_item_len = items.len();
    } else if items.len() < state.last_item_len {
        state.last_item_len = items.len();
        state.settled = None;
        state.fresh = None;
    } else if items.len() > state.last_item_len {
        match items.last() {
            Some(ConvItem::Assistant { .. }) => state.settled = Some((items.len() - 1, settle_now)),
            Some(ConvItem::User { .. }) => state.fresh = Some((items.len() - 1, settle_now)),
            _ => {}
        }
        state.last_item_len = items.len();
    }
    if !barehand_ui::motion::enabled(ui.ctx())
        || state.fresh.is_some_and(|(_, started)| {
            settle_now < started || settle_now - started >= f64::from(barehand_ui::motion::CALM_SECONDS)
        })
    {
        state.fresh = None;
    }
    if !barehand_ui::motion::enabled(ui.ctx())
        || state.settled.is_some_and(|(_, started)| {
            settle_now < started || settle_now - started >= f64::from(barehand_ui::motion::SETTLE_SECONDS)
        })
    {
        state.settled = None;
    }
    state.layout.prepare(
        HistoryStyle {
            base_id,
            width,
            font,
            font_size,
            density,
            language,
            palette,
            pixels_per_point: ui.ctx().pixels_per_point(),
            item_spacing: ui.spacing().item_spacing,
        },
        items.len(),
    );
    // Fingerprints are the only part of the row cache that reads row text. Compute them once per
    // caller-supplied revision, not once per frame: idle frames (caret blink, hover, pointer
    // movement, scrolling) then skip their offscreen rows without hashing a single character.
    // Without a revision, fall back to hashing every cacheable row this frame, which keeps the
    // public `render` entry point correct for callers that cannot describe item mutations.
    let items_revision = state.items_revision.take();
    let reuse_fingerprints = items_revision.is_some()
        && state.layout.fingerprint_revision == items_revision
        && state.layout.fingerprint_len == items.len();
    if !reuse_fingerprints {
        state.layout.process_heights.clear();
        state.layout.open_card_heights.clear();
        state.layout.pages.clear();
        state.layout.fingerprint_revision = items_revision;
        state.layout.fingerprint_len = items.len();
        for (slot, item) in state.layout.fingerprints.iter_mut().zip(items) {
            *slot = if cacheable_row(item) {
                #[cfg(test)]
                {
                    state.layout.hashed += 1;
                }
                Some(row_fingerprint(item))
            } else {
                None
            };
        }
    }
    let origin = ui.cursor().top();
    // The previous selection is in screen coordinates. Project only that
    // band into this frame, not the entire document on every button press.
    let previous_selection = ui.selection_rect();
    let selected = ui
        .ctx()
        .plugin::<egui::text_selection::LabelSelectionState>()
        .lock()
        .layout_span(ui);
    if selected.is_positive() {
        ui.set_selection_rect(selected.translate(Vec2::new(0.0, origin - state.origin)));
    }
    let bands = LayoutBands::new(ui);
    let can_skip = !ui.is_sizing_pass();
    let header_advance = 22.0 + ui.spacing().item_spacing.y;
    state.origin = origin;
    state.item_tops.resize(items.len(), None);
    // Paint a live suffix normally. The last persisted run belongs to it
    // during streaming and to history after completion.
    let trailing = runs.last().filter(|run| live.is_some() && run.end == items.len());
    let history_len = trailing.map_or(items.len(), |run| run.start);
    let indexed = items_revision.is_some() && history_len >= PAGE_ROWS * 2;
    let pages = &mut state.layout.pages;
    if std::mem::take(&mut state.layout.disclosures_changed)
        || !indexed
        || pages.last().is_some_and(|last| last.index > history_len)
    {
        pages.clear();
    }
    let mut recording = indexed && pages.is_empty();
    let mut start = Page::default();
    let mut skips = [None; 2];
    if can_skip && let Some(&last) = pages.last() {
        let before = |band: Rect| {
            pages[pages
                .partition_point(|page| origin + page.y < band.top())
                .saturating_sub(1)]
        };
        start = before(bands.0);
        // Seek over the gap between a selected page and the viewport, then
        // over the settled suffix. The dynamic tail is always laid out.
        for (slot, band, next) in [(0, bands.0, before(bands.1)), (1, bands.1, last)] {
            if !band.is_positive() {
                continue;
            }
            let after = pages.partition_point(|page| origin + page.y <= band.bottom());
            if let Some(page) = pages.get(after)
                && page.index < next.index
            {
                skips[slot] = Some((page.index, next));
            }
        }
    }
    let mut skips = skips.into_iter().flatten().peekable();
    let mut index = start.index;
    let mut widgets = start.widgets;
    let mut assistant_number = start.assistants;
    let mut user_stamp = start.user_stamp;
    let mut pending_margin = start.margin;
    let mut culled = CulledRows {
        count: widgets,
        next: origin + start.y,
    };
    let mut runs_at = runs[runs.partition_point(|run| run.start < index)..].iter().peekable();
    let mut folded_at = folded[folded.partition_point(|turn| turn.start < index)..]
        .iter()
        .peekable();
    #[cfg(test)]
    {
        state.layout.skipped += start.index;
    }
    while index < history_len {
        if let Some(&(_, last)) = skips.peek().filter(|(from, _)| index == *from) {
            skips.next();
            // Skip whole settled pages below the viewport, then resume at
            // the first dynamic page (media, disclosures, or live content).
            #[cfg(test)]
            {
                state.layout.skipped += last.index - index;
            }
            culled.count += last.widgets - widgets;
            culled.next = origin + last.y;
            pending_margin = last.margin;
            assistant_number = last.assistants;
            user_stamp = last.user_stamp;
            widgets = last.widgets;
            index = last.index;
            runs_at = runs[runs.partition_point(|run| run.start < index)..].iter().peekable();
            folded_at = folded[folded.partition_point(|turn| turn.start < index)..]
                .iter()
                .peekable();
            continue;
        }
        if recording && widgets.is_multiple_of(PAGE_ROWS) {
            state.layout.pages.push(Page {
                index,
                widgets,
                assistants: assistant_number,
                user_stamp,
                y: culled.top(ui) - origin,
                margin: pending_margin,
            });
        }
        widgets += 1;
        #[cfg(test)]
        {
            state.layout.visited += 1;
        }
        while folded_at.peek().is_some_and(|turn| turn.start < index) {
            folded_at.next();
        }
        if let Some(turn) = folded_at.peek().copied().filter(|turn| turn.start == index) {
            folded_at.next();
            let turn_top = culled.top(ui) + pending_margin.max(12.0);
            state.item_tops[turn.start..turn.end].fill(Some(turn_top - origin));
            let key = turn.turn_key();
            let open = state.open_work.contains(&key);
            // Count assistants over the complete turn; the body reuses these counts without
            // advancing the outer counter.
            let first_assistant = assistant_number;
            assistant_number += turn.assistants;
            let body_id = Id::unique((base_id, "turn-body", key));
            let outside = !bands.overlaps(turn_top, 22.0);
            if state.layout.skip_group(ui, body_id, open, can_skip && outside) {
                culled.push(turn_top + header_advance);
                pending_margin = 4.0;
                index = turn.end;
                continue;
            }
            // Keep the settled prefix seekable even while the latest Working
            // group animates, streams tool output, or changes its own folds.
            recording &= !state.layout.closing_candidates.contains(&body_id);
            culled.flush(ui, width);
            gap(ui, 12.0, &mut pending_margin);
            let fold = Fold::timeline(ui.ctx(), body_id, open, WORK_SECONDS);
            let header_clicked = draw_work_header(
                ui,
                (&worked_label(turn, language), &run_counts(turn, language)),
                &fold,
                width,
                palette,
                Id::unique((base_id, "turn-header", key)),
                icons,
            );
            if header_clicked {
                state.toggle_work(key);
            }
            let body_width = width.max(40.0);
            let body_spacing = ui.spacing().item_spacing.y;
            let mut number_in_body = first_assistant;
            fold.show(ui, body_width, 0.0, false, |ui| {
                // Once a turn is done its node timeline expands in full: no inner scroll area and
                // no height cap, so every process node is present in one pass.
                ui.set_width(body_width);
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut body_margin = 0.0_f32;
                let mut timeline = Timeline::default();
                for item_index in turn.start..turn.end {
                    let item = &items[item_index];
                    let top: f32 = match item {
                        ConvItem::Assistant { .. } => 12.0,
                        _ => 2.0,
                    };
                    gap(ui, top, &mut body_margin);
                    let node_top_y = ui.cursor().top();
                    if is_process_item(item) {
                        timeline.connect(ui, palette.edge);
                    }
                    state.item_tops[item_index] = Some(node_top_y - origin);
                    match item {
                        ConvItem::Assistant {
                            text,
                            ts,
                            final_reply,
                            decode_tps,
                        } => {
                            number_in_body += 1;
                            let inner_width = (body_width - Timeline::TITLE_X).max(1.0);
                            let cacheable = state.layout.fingerprints[item_index].is_some();
                            process_node(
                                ui,
                                &mut state.layout,
                                item_index,
                                body_width,
                                can_skip && cacheable,
                                |ui| {
                                    ui.horizontal_top(|ui| {
                                        ui.spacing_mut().item_spacing.x = 0.0;
                                        ui.add_space(Timeline::TITLE_X);
                                        ui.vertical(|ui| {
                                            ui.set_width(inner_width);
                                            draw_assistant(
                                                ui,
                                                &view,
                                                Reply {
                                                    text,
                                                    width: inner_width,
                                                    id: Id::unique((base_id, "item", item_index)),
                                                    number: number_in_body,
                                                    user_stamp,
                                                    footer: final_reply.then_some((*ts, *decode_tps)),
                                                },
                                                icons,
                                                images_cache,
                                                &mut actions,
                                            );
                                        });
                                    });
                                },
                            );
                        }
                        _ => {
                            let open = history_node(
                                ui,
                                state,
                                LogMedia {
                                    view: &view,
                                    cache: images_cache,
                                    actions: &mut actions,
                                    number: number_in_body + 1,
                                    user_stamp,
                                },
                                item_index,
                                body_width,
                                icons,
                                can_skip,
                            );
                            body_margin = if open { TOOL_CARD_BOTTOM_GAP } else { top };
                            continue;
                        }
                    }
                    body_margin = top;
                }
                // Keep trailing item spacing and the turn's closing rule inside the measured
                // region. The enclosing allocation supplies the rule's own spacing, so the open
                // layout is exactly the closed layout plus this body.
                ui.add_space(body_spacing);
                ui.add_space(10.0);
                let (line, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
                ui.painter().rect_filled(line, 0.0, palette.hair);
                ui.add_space(4.0);
            });
            pending_margin = pending_margin.max(4.0);
            index = turn.end;
            continue;
        }
        while runs_at.peek().is_some_and(|run| run.start < index) {
            runs_at.next();
        }
        if let Some(run) = runs_at.peek().copied().filter(|run| run.start == index) {
            runs_at.next();
            let run_top = culled.top(ui) + pending_margin.max(4.0);
            state.item_tops[run.start..run.end].fill(Some(run_top - origin));
            let open = state.open_work.contains(&run.run_key());
            let body_id = Id::unique((base_id, "work-body", run.run_key()));
            let outside = !bands.overlaps(run_top, 22.0);
            if state.layout.skip_group(ui, body_id, open, can_skip && outside) {
                culled.push(run_top + header_advance);
                pending_margin = 4.0;
                index = run.end;
                continue;
            }
            recording &= !state.layout.closing_candidates.contains(&body_id);
            culled.flush(ui, width);
            gap(ui, 4.0, &mut pending_margin);
            let header_start = ui.cursor().min;
            let fold = Fold::timeline(ui.ctx(), body_id, open, WORK_SECONDS);
            let header_clicked = draw_work_header(
                ui,
                (&worked_label(run, language), &run_counts(run, language)),
                &fold,
                width,
                palette,
                Id::unique((base_id, "work-header", run.run_key())),
                icons,
            );
            if actions.menu.is_none()
                && let Some(anchor) = row_menu(ui, header_start)
            {
                actions.menu = Some(work_context_menu(run, items, open, anchor, language));
            }
            if header_clicked {
                state.toggle_work(run.run_key());
            }
            let body_spacing = ui.spacing().item_spacing.y;
            fold.show(ui, width.max(1.0), 0.0, false, |ui| {
                let mut timeline = Timeline::default();
                let mut body_margin = 0.0_f32;
                for tool_index in run.start..run.end {
                    let item = &items[tool_index];
                    gap(ui, 2.0, &mut body_margin);
                    let tool_start = ui.cursor().min;
                    state.item_tops[tool_index] = Some(tool_start.y - origin);
                    timeline.connect(ui, palette.edge);
                    let open = history_node(
                        ui,
                        state,
                        LogMedia {
                            view: &view,
                            cache: images_cache,
                            actions: &mut actions,
                            number: assistant_number + 1,
                            user_stamp,
                        },
                        tool_index,
                        width,
                        icons,
                        can_skip,
                    );
                    body_margin = if open { TOOL_CARD_BOTTOM_GAP } else { 2.0 };
                    if actions.menu.is_none()
                        && let Some(anchor) = row_menu(ui, tool_start)
                    {
                        actions.menu = Some(item_context_menu(item, anchor, language, None, None));
                    }
                }
                // The helper advances the parent by one item spacing; the last row already
                // added its own below, so remove that duplicate from the measured body.
                ui.add_space(-body_spacing);
            });
            pending_margin = pending_margin.max(4.0);
            index = run.end;
            continue;
        }
        let item = &items[index];
        let (top, bottom) = match item {
            ConvItem::User { ts, .. } => {
                user_stamp = ts.to_bits();
                (if density == Density::Compact { 14.0 } else { 28.0 }, 30.0)
            }
            ConvItem::Assistant { .. } => (12.0, 12.0),
            ConvItem::Reasoning { .. } => (4.0, 4.0),
            ConvItem::Note { .. } => (4.0, 4.0),
            ConvItem::Steer { .. } => (10.0, 10.0),
            ConvItem::Tool { .. } => (4.0, 4.0),
            ConvItem::TurnEnd { .. } => (8.0, 8.0),
        };
        let y = culled.top(ui) + pending_margin.max(top);
        state.item_tops[index] = Some(y - origin);
        // Fingerprints were synchronized above for this revision; the row only reads its slot,
        // so even the `![` image test is not repeated for every row on every frame.
        let cached_fingerprint = state.layout.fingerprints[index];
        let cacheable = cached_fingerprint.is_some();
        // Never index through a height that can change independently of
        // the transcript revision. Closed groups above have a fixed header.
        recording &= cacheable || matches!(item, ConvItem::TurnEnd { status, .. } if status != "error");
        let fingerprint = cached_fingerprint.unwrap_or(0);
        if matches!(item, ConvItem::Assistant { .. }) {
            assistant_number += 1;
        }
        let cached = state.layout.rows[index].filter(|row| row.fingerprint == fingerprint);
        if cacheable
            && can_skip
            && let Some(row) = cached
            && !bands.overlaps(y, row.height)
        {
            #[cfg(test)]
            {
                state.layout.skipped += 1;
            }
            culled.push(y + row.height);
            pending_margin = bottom;
            index += 1;
            continue;
        }
        culled.flush(ui, width);
        gap(ui, top, &mut pending_margin);
        let row_top = ui.cursor().top();
        state.item_tops[index] = Some(row_top - origin);
        if can_skip
            && cacheable
            && cached.is_none()
            && !bands.overlaps(row_top, 0.0)
            && let Some(height) = simple_row_height(ui, item, &view)
            && !bands.overlaps(row_top, height)
        {
            ui.allocate_space(Vec2::new(width, height));
            state.layout.rows[index] = Some(RowSize {
                fingerprint,
                height: ui.cursor().top() - row_top,
            });
            #[cfg(test)]
            {
                state.layout.measured += 1;
            }
            pending_margin = bottom;
            index += 1;
            continue;
        }
        ui.scope_builder(egui::UiBuilder::new().scope_id(Id::unique((base_id, index))), |ui| {
            let item_start = ui.cursor().min;
            match item {
                ConvItem::User { .. } => {
                    let rising = state
                        .fresh
                        .filter(|(fresh_index, _)| *fresh_index == index)
                        .map(|(_, started)| (settle_now - started) as f32);
                    paint_arriving_row(ui, rising, barehand_ui::motion::CALM_SECONDS, 0.0, |ui| {
                        draw_user(ui, &view, index, icons, images_cache, &mut actions)
                    });
                }
                ConvItem::Assistant {
                    text,
                    ts,
                    final_reply,
                    decode_tps,
                } => {
                    let settling = state
                        .settled
                        .filter(|(settled_index, _)| *settled_index == index)
                        .map(|(_, started)| (settle_now - started) as f32);
                    paint_settled_reply(ui, settling, |ui| {
                        draw_assistant(
                            ui,
                            &view,
                            Reply {
                                text,
                                width,
                                id: Id::unique((base_id, "item", index)),
                                number: assistant_number,
                                user_stamp,
                                footer: final_reply.then_some((*ts, *decode_tps)),
                            },
                            icons,
                            images_cache,
                            &mut actions,
                        );
                    });
                }
                ConvItem::Tool { .. } | ConvItem::Reasoning { .. } | ConvItem::Note { .. } => {
                    history_node(
                        ui,
                        state,
                        LogMedia {
                            view: &view,
                            cache: images_cache,
                            actions: &mut actions,
                            number: assistant_number + 1,
                            user_stamp,
                        },
                        index,
                        width,
                        icons,
                        can_skip,
                    );
                }
                ConvItem::Steer { .. } => {
                    let open = state.open_steers.contains(&index);
                    if draw_steer(ui, &view, index, open, &mut actions, icons) {
                        state.layout.disclosures_changed = true;
                        if open {
                            state.open_steers.remove(&index);
                        } else {
                            state.open_steers.insert(index);
                        }
                    }
                }
                ConvItem::TurnEnd { .. } => {
                    let retry = (index + 1 == items.len() && live.is_none())
                        .then(|| retry_receipt(items))
                        .flatten();
                    if draw_turn_end(
                        ui,
                        item,
                        retry.is_some(),
                        width,
                        &style,
                        icons,
                        Id::unique((base_id, "turn-end", index)),
                    ) {
                        actions.retry = retry;
                    }
                }
            }
            if actions.menu.is_none()
                && let Some(anchor) = row_menu(ui, item_start)
            {
                actions.menu = Some(item_context_menu(
                    item,
                    anchor,
                    language,
                    if matches!(item, ConvItem::Assistant { .. }) {
                        Some(assistant_number)
                    } else {
                        None
                    },
                    if index + 1 == items.len() && live.is_none() {
                        retry_receipt(items)
                    } else {
                        None
                    },
                ));
            }
        });
        if cacheable {
            #[cfg(test)]
            {
                state.layout.measured += 1;
            }
            state.layout.rows[index] = Some(RowSize {
                fingerprint,
                height: ui.cursor().top() - row_top,
            });
        }
        pending_margin = bottom;
        index += 1;
    }

    if recording {
        state.layout.pages.push(Page {
            index: history_len,
            widgets,
            assistants: assistant_number,
            user_stamp,
            y: culled.top(ui) - origin,
            margin: pending_margin,
        });
    }
    culled.flush(ui, width);
    // The highest edge of the persisted history. The live turn below can add text of its own,
    // which is not part of an index-based find hit.
    let mut history_bottom = ui.cursor().top();

    if let Some(live) = live {
        // Keep the Working line's elapsed time moving while a turn is in progress, but wake at
        // the next whole displayed-second boundary instead of twice a second forever.
        let elapsed = (live.started > 0.0).then(|| (now_unix() - live.started).max(0.0));
        if let Some(delay) = elapsed.and_then(working_repaint_delay) {
            ui.ctx().request_repaint_after(delay);
        }
        let replying = !live.assistant_text.is_empty();
        if replying && !state.live_replying {
            state.live_work_open = false;
        }
        state.live_replying = replying;
        // The header owns the clock even when the timeline is folded. The card uses the
        // same sample, so the two cannot straddle a second boundary.
        let sleep_remaining = live
            .sleeping
            .map(|timer| timer.display_seconds(ui.ctx(), Instant::now()));
        let label = match (&live.retry, sleep_remaining) {
            (Some(retry), _) => retry.label(ui.ctx(), language),
            (_, Some(seconds)) => sleeping_label(language, seconds),
            _ => live_description(items, live, trailing, language),
        };
        let mut took = String::new();
        if live.output_tokens > 0 {
            took = format!(" · {} {}", live.output_tokens, t(language, "tokens", "Token"));
        }
        if let Some(elapsed) = elapsed
            && elapsed >= 1.0
        {
            took.push_str(&format!(" · {}", crate::Elapsed(elapsed)));
        }
        gap(ui, 14.0, &mut pending_margin);
        if let Some(run) = trailing {
            if find.is_some_and(|(_, hit)| (run.start..run.end).contains(&hit.item)) {
                state.live_work_open = true;
            }
            state.item_tops[run.start..run.end].fill(Some(ui.cursor().top() - origin));
        }
        let fold = Fold::timeline(
            ui.ctx(),
            Id::unique((base_id, "live-work-fold")),
            state.live_work_open,
            WORK_SECONDS,
        );
        if draw_work_header(
            ui,
            (&label, &took),
            &fold,
            width,
            palette,
            Id::unique((base_id, "live-work-header")),
            icons,
        ) {
            state.live_work_open = !state.live_work_open;
        }
        fold.show(ui, width, FOLD_LIFT, true, |ui| {
            let mut timeline = Timeline::default();
            if let Some(run) = trailing {
                for index in run.start..run.end {
                    gap(ui, 2.0, &mut pending_margin);
                    state.item_tops[index] = Some(ui.cursor().top() - origin);
                    timeline.connect(ui, palette.edge);
                    let open = history_node(
                        ui,
                        state,
                        LogMedia {
                            view: &view,
                            cache: images_cache,
                            actions: &mut actions,
                            number: assistant_number + 1,
                            user_stamp,
                        },
                        index,
                        width,
                        icons,
                        can_skip,
                    );
                    pending_margin = if open { TOOL_CARD_BOTTOM_GAP } else { 2.0 };
                }
                history_bottom = ui.cursor().top();
            }
            if let Some(retry) = &live.retry {
                gap(ui, 2.0, &mut pending_margin);
                timeline.connect(ui, palette.edge);
                let id = Id::unique((base_id, "live-retry", retry.timer.started_at));
                ui.scope(|ui| {
                    ui.multiply_opacity(barehand_ui::motion::appear(ui.ctx(), id));
                    super::status_card::draw(
                        ui,
                        icons,
                        super::status_card::Status::Retrying,
                        &retry_note_text(retry, language, &label),
                        width,
                        palette,
                    );
                });
                pending_margin = 8.0;
            }
            for (node_index, node) in live.nodes.iter().enumerate() {
                gap(ui, 2.0, &mut pending_margin);
                timeline.connect(ui, palette.edge);
                // A live work fold stays open while the stream grows. Give only the
                // appended node an entrance identity; reusing the fold's entrance would
                // flash every existing node whenever the event list gained one item.
                let node_opacity = barehand_ui::motion::appear(
                    ui.ctx(),
                    Id::unique((base_id, "live-node", live.model_call, node_index)),
                );
                ui.scope(|ui| {
                    ui.multiply_opacity(node_opacity);
                    match node {
                        LiveNode::Reasoning | LiveNode::Summary => {
                            let (text, phases, open) = if matches!(node, LiveNode::Summary) {
                                (
                                    live.reasoning_summary.trim(),
                                    Some(live.summary_phases.max(1)),
                                    &mut state.live_summary_open,
                                )
                            } else {
                                (live.reasoning_text.trim(), None, &mut state.live_reasoning_open)
                            };
                            if !text.is_empty() {
                                let node = ReasoningNode {
                                    text,
                                    phases,
                                    open: *open,
                                    width,
                                    id: Id::unique((base_id, "live-reasoning", phases.is_some())),
                                };
                                if draw_reasoning_node(
                                    ui,
                                    &node,
                                    palette,
                                    language,
                                    icons,
                                    Some(&mut LogMedia {
                                        view: &view,
                                        cache: images_cache,
                                        actions: &mut actions,
                                        number: assistant_number + 1,
                                        user_stamp,
                                    }),
                                ) {
                                    *open = !*open;
                                }
                                pending_margin = 2.0;
                            }
                        }
                        LiveNode::Note(note) => {
                            draw_note(ui, note, width, note_color(note, palette));
                            pending_margin = 2.0;
                        }
                        LiveNode::Tool(index) => {
                            let tool = &live.tools[*index];
                            let card = Symbol::Live(*index);
                            let output = tool.result.is_none().then_some(tool.output.as_str());
                            let header = Id::unique((base_id, "tool", "live", index, "header"));
                            let row = ToolRow {
                                find_target: None,
                                header,
                                id: card,
                                name: &tool.name,
                                args: &tool.args,
                                result: tool.result.as_ref(),
                                live_output: output,
                                sleep_remaining: sleep_remaining.filter(|_| *index + 1 == live.tools.len()),
                            };
                            draw_tool(ui, row, width, palette, language, icons, state);
                            pending_margin = if state.open_tools.contains(&row.id) {
                                TOOL_CARD_BOTTOM_GAP
                            } else {
                                2.0
                            };
                        }
                    }
                });
            }
        });
        if !live.assistant_text.is_empty() {
            let (dt, absence) = ui.input(|input| (input.stable_dt, input.unstable_dt));
            let shown = if barehand_ui::motion::enabled(ui.ctx()) {
                if absence > pacing::ABSENCE_SECONDS {
                    // The window was not painting (hidden, minimised, another conversation): what
                    // the model wrote meanwhile is there to read, not to watch arrive.
                    state.pacing.catch_up(&live.assistant_text)
                } else {
                    state.pacing.advance(&live.assistant_text, dt)
                }
            } else {
                live.assistant_text.len()
            };
            if shown < live.assistant_text.len() {
                ui.ctx().request_repaint_after(pacing::TICK);
            }
            gap(ui, 12.0, &mut pending_margin);
            let reply_top = ui.cursor().top();
            draw_assistant(
                ui,
                &view,
                Reply {
                    text: &live.assistant_text[..shown],
                    width,
                    id: Id::unique((base_id, "live-md")),
                    number: assistant_number + 1,
                    user_stamp,
                    footer: None,
                },
                icons,
                images_cache,
                &mut actions,
            );
            state.live_reply_rect = Some(Rect::from_min_max(
                Pos2::new(ui.cursor().min.x, reply_top),
                Pos2::new(ui.cursor().max.x, ui.cursor().top().max(reply_top + 1.0)),
            ));
            pending_margin = 12.0;
        }
        pending_margin = pending_margin.max(2.0);
    }

    if pending_margin > 0.0 {
        ui.add_space(pending_margin);
    }
    if let Some(hit) = find {
        state.find_target_rect = paint_find_highlights(ui, hit, highlight_start, state, history_bottom, &palette);
    }
    ui.set_selection_rect(previous_selection);
    state.structure = structure;
    actions
}

/// Paint the current find match over the exact glyph runs of its target item. The target item's
/// rows have already been laid out, so the shape list carries the real wrapped rows, inline chips
/// and syntax galleys instead of the raw Markdown source.
fn paint_find_highlights(
    ui: &Ui,
    (query, hit): (&Query, ResolvedHit),
    start: usize,
    state: &ConversationUiState,
    history_bottom: f32,
    palette: &Palette,
) -> Option<Rect> {
    let color = palette.find_highlight();
    let current_color = Color32::from_rgba_unmultiplied(
        palette.amber.r(),
        palette.amber.g(),
        palette.amber.b(),
        palette.select.a(),
    );
    let layer = ui.layer_id();
    let explicit = state.find_output_painted.as_ref();
    let target = hit.item;
    let top = state.item_top(target)?;
    let mut later = state.item_tops[target + 1..]
        .iter()
        .flatten()
        .map(|y| state.origin + y)
        .filter(|candidate| *candidate > top + 0.5);
    let next = if state.layout.pages.last().is_some_and(|page| target < page.index) {
        later.next()
    } else {
        later.min_by(f32::total_cmp)
    };
    let bottom = next.unwrap_or_else(|| history_bottom.max(top + 1.0));
    if bottom <= top + 0.5 {
        return None;
    }
    let chrome = chrome_ranges(ui.ctx(), layer);
    let mut seen = HashSet::new();
    let mut texts: Vec<(Arc<Galley>, Pos2, egui::emath::TSTransform)> = ui.ctx().graphics_mut(|graphics| {
        graphics
            .get(layer)
            .map(|list| {
                list.all_entries()
                    .enumerate()
                    .skip(start)
                    .filter_map(|(index, clipped)| {
                        if in_chrome_ranges(&chrome, index) {
                            return None;
                        }
                        let egui::Shape::Text(text) = &clipped.shape else {
                            return None;
                        };
                        if text.opacity_factor <= 0.01 || text.pos.y < top - 0.5 || text.pos.y >= bottom - 0.5 {
                            return None;
                        }
                        // A selected label is painted once per reveal clip at the same position.
                        // Count its glyphs once, not once per copy.
                        if !seen.insert((text.pos.x.to_bits(), text.pos.y.to_bits())) {
                            return None;
                        }
                        Some((text.galley.clone(), text.pos, clipped.transform_after_tessellation))
                    })
                    .collect()
            })
            .unwrap_or_default()
    });
    // A forced output line far below the viewport is laid out and remembered by the card, but its
    // Label emits no text shape (egui skips painting widgets outside the clip rect). Add it to the
    // overlay's texts from the remembered galley and position so its highlight and exact target
    // rect exist before the reading jump has brought the line on screen. Sorting by y keeps the
    // item-local order deterministic (the overlay only uses identity to find the explicit row).
    if let Some(painted) = explicit
        && !texts.iter().any(|(galley, pos, _)| painted.matches(galley, *pos))
    {
        texts.push((painted.galley.clone(), painted.pos, egui::emath::TSTransform::IDENTITY));
        texts.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
    }
    if texts.is_empty() {
        return None;
    }
    let painter = ui.painter().clone();
    let mut visual_ordinal = 0usize;
    let mut target_rect = None;
    let clip = ui.clip_rect();
    let ctx = ui.ctx();
    for (galley, pos, transform) in texts {
        let output = hit
            .output
            .filter(|_| explicit.is_some_and(|painted| painted.matches(&galley, pos)));
        // Anchor the animation to the item-relative position so repeated galleys stay distinct
        // and scrolling does not restart it, without hashing galley text every frame.
        let line_id = Id::unique(("find-highlight", target, (pos.y - top).to_bits(), pos.x.to_bits()));
        let mut cursor = (0, 0);
        let mut draw_match = |range: Range<usize>, current: bool| {
            let id = line_id.with((range.start, range.end));
            let mut tint = None;
            galley_char_rects(&galley, range, &mut cursor, |rect| {
                let rect = transform.mul_rect(rect.translate(pos.to_vec2()));
                if current {
                    target_rect.get_or_insert(rect);
                }
                if !clip.intersects(rect) {
                    return;
                }
                let (fade, current_t) = *tint.get_or_insert_with(|| {
                    (
                        barehand_ui::motion::appear(ctx, id),
                        barehand_ui::motion::toggle(ctx, id.with("current"), current),
                    )
                });
                if fade > 0.01 {
                    painter.rect_filled(rect, 3.0, color.gamma_multiply(fade));
                    if current_t > 0.01 {
                        painter.rect_filled(rect, 3.0, current_color.gamma_multiply(fade * current_t));
                    }
                }
            });
        };
        if let Some((start, end)) = output.and_then(|painted| painted.range) {
            draw_match(start..end, true);
            continue;
        }
        let mut galley_ordinal = 0usize;
        query.for_each_range(galley.text(), |range| {
            let current = if hit.output.is_some() {
                output.is_some_and(|row| row.occurrence == galley_ordinal)
            } else {
                visual_ordinal == hit.ordinal
            };
            draw_match(range, current);
            visual_ordinal += 1;
            galley_ordinal += 1;
        });
    }
    target_rect
}

/// Matches arrive in order: retain the row and its starting character instead
/// of walking all preceding wrapped lines again for every match.
fn galley_char_rects(galley: &Galley, range: Range<usize>, cursor: &mut (usize, usize), mut emit: impl FnMut(Rect)) {
    while let Some(placed) = galley.rows.get(cursor.0) {
        let start = cursor.1;
        let glyphs = &placed.row.glyphs;
        let row_end = start + glyphs.len();
        let advanced = start + placed.char_count_including_newline().0;
        if range.start < row_end && range.end > start {
            let from = range.start.max(start) - start;
            let to = range.end.min(row_end) - start;
            if from < to
                && let (Some(first), Some(last)) = (glyphs.get(from), glyphs.get(to - 1))
            {
                emit(Rect::from_min_max(
                    Pos2::new(placed.pos.x + first.pos.x - 2.0, placed.pos.y),
                    Pos2::new(placed.pos.x + last.max_x() + 2.0, placed.pos.y + placed.row.size.y),
                ));
            }
        }
        if advanced >= range.end {
            break;
        }
        *cursor = (cursor.0 + 1, advanced);
    }
}

/// Open the folds that hide a find hit so the scroll target and the exact-text highlight both
/// land on the actual row. This does not change selection or force a card closed again.
pub(crate) fn reveal_find_target(items: &[ConvItem], index: usize, state: &mut ConversationUiState) {
    if index >= items.len() {
        return;
    }
    state.structure.prepare_revision(items, state.items_revision);
    let turns = &state.structure.folded;
    let turn = turns
        .get(turns.partition_point(|t| t.end <= index))
        .filter(|t| t.start <= index);
    if let Some(turn) = turn {
        state.layout.disclosures_changed |= state.open_work.insert(turn.turn_key());
    }
    let runs = &state.structure.runs;
    if let Some(run) = runs
        .get(runs.partition_point(|r| r.end <= index))
        .filter(|r| r.start <= index)
    {
        state.layout.disclosures_changed |= state.open_work.insert(run.run_key());
    }
    match &items[index] {
        ConvItem::Tool { id, args, result, .. } => {
            let body = ToolBody::new(args, result.as_ref().map_or("", |result| result.result.as_str()));
            if !body.is_empty() {
                state.layout.disclosures_changed |= state.open_tools.insert(*id);
            }
        }
        ConvItem::Reasoning { .. } => {
            state.layout.disclosures_changed |= state.open_reasoning.insert(index);
        }
        ConvItem::Steer { .. } => {
            state.layout.disclosures_changed |= state.open_steers.insert(index);
        }
        _ => {}
    }
}

fn item_context_menu(
    item: &ConvItem,
    anchor: Pos2,
    language: Language,
    assistant: Option<usize>,
    retry: Option<f64>,
) -> ContextMenu {
    let mut menu = ContextMenu::new(anchor);
    match item {
        ConvItem::User {
            text,
            queued,
            user_index,
            ..
        } => {
            menu.heading = Some(t(language, "Message", "消息").to_owned());
            if text.is_empty() {
                menu.disabled(
                    t(language, "Copy the message", "复制此消息"),
                    Some("copy"),
                    Some("Ctrl+C".to_owned()),
                );
            } else {
                menu.item(
                    t(language, "Copy the message", "复制此消息"),
                    Some("copy"),
                    Some("Ctrl+C".to_owned()),
                    ContextAction::CopySelectedOr(text.clone()),
                );
            }
            if !*queued {
                menu.item(
                    t(language, "Rewind to this message", "回退到这条消息"),
                    Some("rewind"),
                    None,
                    ContextAction::RewindTo {
                        user_index: *user_index,
                    },
                );
            }
        }
        ConvItem::Assistant { text, final_reply, .. } => {
            menu.heading = Some(t(language, "Reply", "回复").to_owned());
            if text.is_empty() {
                menu.disabled(
                    t(language, "Copy the reply", "复制回复"),
                    Some("copy"),
                    Some("Ctrl+C".to_owned()),
                );
            } else {
                menu.item(
                    t(language, "Copy the reply", "复制回复"),
                    Some("copy"),
                    Some("Ctrl+C".to_owned()),
                    ContextAction::CopySelectedOr(text.clone()),
                );
            }
            if *final_reply && let Some(assistant) = assistant {
                menu.item(
                    t(language, "Branch in a new chat", "在新对话中分支"),
                    Some("branch"),
                    None,
                    ContextAction::Branch(BranchRequest {
                        assistant,
                        text: text.clone(),
                    }),
                );
            }
        }
        ConvItem::Reasoning { text, phases, .. } => {
            menu.heading = Some(
                t(
                    language,
                    if phases.is_some() {
                        "Reasoning summary"
                    } else {
                        "Reasoning"
                    },
                    if phases.is_some() { "推理摘要" } else { "推理" },
                )
                .to_owned(),
            );
            menu.item(
                t(language, "Copy the reasoning", "复制推理"),
                Some("copy"),
                None,
                ContextAction::Copy(text.clone()),
            );
        }
        ConvItem::Note { text, .. } => {
            menu.heading = Some(t(language, "Process note", "过程记录").to_owned());
            menu.item(
                t(language, "Copy the note", "复制记录"),
                Some("copy"),
                None,
                ContextAction::Copy(text.clone()),
            );
        }
        ConvItem::Steer { text, .. } => {
            menu.heading = Some(t(language, "Steer message", "插话消息").to_owned());
            menu.item(
                t(language, "Copy the message", "复制此消息"),
                Some("copy"),
                None,
                ContextAction::Copy(text.clone()),
            );
        }
        ConvItem::Tool { name, args, result, .. } => {
            menu.heading = Some(name.clone());
            let call = serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
            menu.item(
                t(language, "Copy the call", "复制调用"),
                Some("copy"),
                None,
                ContextAction::Copy(call),
            );
            if let Some(result) = result
                && !result.result.is_empty()
            {
                menu.item(
                    t(language, "Copy the output", "复制输出"),
                    Some("copy"),
                    None,
                    ContextAction::Copy(result.result.clone()),
                );
            }
        }
        ConvItem::TurnEnd { summary, .. } => {
            menu.heading = Some(t(language, "This turn", "本轮").to_owned());
            if summary.is_empty() {
                menu.disabled(t(language, "Copy the summary", "复制摘要"), Some("copy"), None);
            } else {
                menu.item(
                    t(language, "Copy the summary", "复制摘要"),
                    Some("copy"),
                    None,
                    ContextAction::CopySelectedOr(summary.clone()),
                );
            }
            if let Some(retry) = retry {
                menu.item(
                    t(language, "Try again", "重试"),
                    Some("refresh"),
                    None,
                    ContextAction::Retry(retry),
                );
            }
        }
    }
    menu
}

fn work_context_menu(run: &WorkGroup, items: &[ConvItem], open: bool, anchor: Pos2, language: Language) -> ContextMenu {
    let mut calls = String::new();
    let mut output = String::new();
    for item in &items[run.start..run.end] {
        let ConvItem::Tool { name, args, result, .. } = item else {
            continue;
        };
        let call = serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
        calls.push_str(name);
        calls.push('\n');
        calls.push_str(&call);
        calls.push_str("\n\n");
        if let Some(result) = result
            && !result.result.is_empty()
        {
            output.push_str(&result.result);
            output.push('\n');
        }
    }
    let mut menu = ContextMenu::new(anchor);
    menu.heading = Some(t(language, "Work", "工作").to_owned());
    calls.truncate(calls.trim_end().len());
    if calls.is_empty() {
        menu.disabled(t(language, "Copy the calls", "复制调用"), Some("copy"), None);
    } else {
        menu.item(
            t(language, "Copy the calls", "复制调用"),
            Some("copy"),
            None,
            ContextAction::Copy(calls),
        );
    }
    if !output.trim().is_empty() {
        menu.item(
            t(language, "Copy the output", "复制输出"),
            Some("copy"),
            None,
            ContextAction::Copy(output),
        );
    }
    menu.item(
        if open {
            t(language, "Collapse this work", "收起这段工作")
        } else {
            t(language, "Expand this work", "展开这段工作")
        },
        Some(if open { "up" } else { "down" }),
        None,
        ContextAction::ToggleWork(run.run_key()),
    );
    menu
}

/// Borrow a user message's bubble text without `split_message_files`'s full-text allocation
/// unless the text can actually contain a file path (`/` or `\`).
fn user_display_text(text: &str) -> (Cow<'_, str>, Vec<SentFile>) {
    if !text.contains(['/', '\\']) {
        return (Cow::Borrowed(text), Vec::new());
    }
    let (body, files) = split_message_files(text);
    if files.is_empty() {
        (Cow::Borrowed(text), files)
    } else {
        (Cow::Owned(body), files)
    }
}

fn session_audio(images_dir: &Path, name: &str) -> PathBuf {
    images_dir.parent().unwrap_or(images_dir).join("audio").join(name)
}

fn draw_user(
    ui: &mut Ui,
    view: &LogView<'_>,
    item_index: usize,
    icons: &mut IconCache,
    images_cache: &mut AttachmentImages,
    actions: &mut LogActions,
) {
    let item = &view.items[item_index];
    let ConvItem::User {
        text,
        images,
        audio,
        queued,
        ts,
        ..
    } = item
    else {
        return;
    };
    let LogStyle { palette, language, .. } = view.style;
    let (width, base_id) = (view.width, view.base_id);
    let (display_text, files) = user_display_text(text);
    if let Some(path) = draw_sent_file_pills(ui, &files, width, palette, icons, base_id, item_index) {
        actions.open_file = Some(path);
    }
    let text_width = (width - 28.0).max(10.0);
    let galley = (!display_text.is_empty()).then(|| user_galley(ui.ctx(), view.style, &display_text, width));
    let text_height = galley.as_ref().map(|g| g.size().y).unwrap_or(0.0);
    let thumb_height = 84.0;
    let thumb_gap = 8.0;
    let mut placed = Vec::with_capacity(images.len());
    let mut picture_height = 0.0;
    if !images.is_empty() {
        let mut x = 0.0;
        let mut y = 0.0;
        let top = ui.cursor().top() + 10.0 + text_height + thumb_gap;
        for name in images {
            // The current thumbnail can wrap at most once. Looking up a measured size
            // must not admit an off-screen file to the decoder queue or renew its LRU.
            let visible = !ui.is_sizing_pass()
                && ui.is_rect_visible(Rect::from_min_size(
                    Pos2::new(ui.cursor().left(), top + y),
                    Vec2::new(width, 2.0 * thumb_height + thumb_gap),
                ));
            let entry = images_cache.attachment(ui.ctx(), &view.images_dir.join(name), visible);
            let aspect = entry
                .map(|(_, size)| if size.y > 0.0 { size.x / size.y } else { 1.0 })
                .unwrap_or(1.0);
            let width = (aspect * thumb_height).clamp(48.0, 240.0).min(text_width);
            if x > 0.0 && x + width > text_width {
                x = 0.0;
                y += thumb_height + thumb_gap;
            }
            placed.push((
                Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, thumb_height)),
                entry,
            ));
            x += width + thumb_gap;
        }
        picture_height = y + thumb_height;
    }
    let mut bubble_rect = Rect::from_min_size(ui.cursor().min, Vec2::ZERO);
    let mut bubble_hovered = false;
    let audio_height = if audio.is_empty() {
        0.0
    } else {
        audio.len() as f32 * 24.0 + audio.len().saturating_sub(1) as f32 * 4.0
    };
    let audio_gap = if audio.is_empty() || (galley.is_none() && images.is_empty()) {
        0.0
    } else {
        8.0
    };
    if galley.is_some() || !images.is_empty() || !audio.is_empty() {
        let picture_gap = if images.is_empty() { 0.0 } else { 8.0 };
        let height = USER_BUBBLE_EXTRA + text_height + picture_gap + picture_height + audio_gap + audio_height;
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
        if !ui.is_rect_visible(rect.expand(26.0)) && !ui.selection_rect().intersects(rect) {
            return;
        }
        bubble_rect = rect;
        bubble_hovered = ui.rect_contains_pointer(rect);
        let painter = ui.painter().clone();
        painter.rect_filled(rect, 12.0, palette.side);
        let border = if *queued { palette.muted } else { palette.hair };
        painter.rect_stroke(rect, 12.0, Stroke::new(1.0, border), StrokeKind::Inside);
        let mut y = rect.top() + 10.0;
        if let Some(galley) = galley {
            let _ = super::selectable::galley(
                ui,
                Rect::from_min_size(Pos2::new(rect.left() + 14.0, y), Vec2::new(text_width, text_height)),
                galley,
            );
            y += text_height;
        }
        if !images.is_empty() {
            let origin = Pos2::new(rect.left() + 14.0, y + picture_gap);
            for (image_index, (local, entry)) in placed.into_iter().enumerate() {
                let target = local.translate(origin.to_vec2());
                let response = ui.interact(
                    target,
                    Id::unique((base_id, "image", item_index, image_index)),
                    Sense::click(),
                );
                if let Some((texture, size)) = entry {
                    let uv = barehand_ui::widgets::cover_uv(size, target.size());
                    let shape = egui::epaint::RectShape::filled(target, 8.0, Color32::WHITE).with_texture(texture, uv);
                    painter.add(shape);
                    painter.rect_stroke(target, 8.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
                    // The hover accent eases on the control clock over the resting hairline instead
                    // of appearing in one frame.
                    let accent = barehand_ui::motion::hover(
                        ui.ctx(),
                        Id::unique((base_id, "image-hover", item_index, image_index)),
                        response.hovered(),
                    );
                    if accent > 0.01 {
                        painter.rect_stroke(
                            target,
                            8.0,
                            Stroke::new(1.5, palette.accent.gamma_multiply(accent)),
                            StrokeKind::Inside,
                        );
                    }
                    if let Some(anchor) = view
                        .menu_anchor
                        .filter(|&pos| target.intersect(ui.clip_rect()).contains(pos))
                    {
                        actions.menu = Some(ContextMenu::image(
                            anchor,
                            language,
                            super::attachments::ImageSource::Path(view.images_dir.join(&images[image_index])),
                        ));
                    }
                    if response.clicked() {
                        actions.open_image = Some(ImageOpen {
                            images: images.to_vec(),
                            index: image_index,
                        });
                    }
                    response.on_hover_cursor(CursorIcon::PointingHand);
                } else {
                    painter.rect_filled(target, 8.0, palette.fill);
                    painter.rect_stroke(target, 8.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
                    let chrome = chrome_cursor(ui);
                    painter.text(
                        target.center(),
                        egui::Align2::CENTER_CENTER,
                        t(language, "Image unavailable", "图片不可用"),
                        FontId::new(11.5, fonts::regular()),
                        palette.muted,
                    );
                    mark_chrome(ui, chrome);
                }
            }
        }
        let audio_top = rect.top() + 10.0 + text_height + picture_gap + picture_height + audio_gap;
        for (index, name) in audio.iter().enumerate() {
            let chip = Rect::from_min_size(
                Pos2::new(rect.left() + 14.0, audio_top + index as f32 * 28.0),
                Vec2::new(text_width.min(240.0), 24.0),
            );
            let open = ui
                .interact(
                    chip,
                    Id::unique((base_id, "sent-audio", item_index, index)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            if open.clicked() {
                actions.open_file = Some(session_audio(view.images_dir, name));
            }
            let hover = barehand_ui::motion::hover(ui.ctx(), open.id.with("edge"), open.hovered());
            painter.rect_filled(chip, 8.0, palette.fill.lerp_to_gamma(palette.hover, hover));
            painter.rect_stroke(
                chip,
                8.0,
                Stroke::new(1.0, palette.hair.lerp_to_gamma(palette.edge, hover)),
                StrokeKind::Inside,
            );
            icons.paint_optical(
                ui.ctx(),
                &painter,
                "file",
                Rect::from_center_size(Pos2::new(chip.left() + 16.0, chip.center().y), Vec2::splat(14.0)),
                palette.muted,
            );
            let galley = truncated_line(
                ui.ctx(),
                name,
                FontId::new(12.0, fonts::regular()),
                palette.soft,
                (chip.width() - 34.0).max(0.0),
            );
            if galley.elided {
                open.clone().on_hover_text(name);
            }
            let chrome = chrome_cursor(ui);
            barehand_ui::widgets::paint_galley_ink_centered(&painter, chip.left() + 30.0, chip.center().y, galley);
            mark_chrome(ui, chrome);
        }
    }

    let action_rect = Rect::from_min_size(
        Pos2::new(bubble_rect.left(), bubble_rect.bottom() + 2.0),
        Vec2::new(width, 24.0),
    );
    let actions_hovered = bubble_hovered
        || ui
            .ctx()
            .pointer_hover_pos()
            .is_some_and(|position| action_rect.contains(position));
    let reveal = barehand_ui::motion::hover(
        ui.ctx(),
        Id::unique((base_id, "question-actions", item_index)),
        actions_hovered,
    );
    if reveal > 0.01 {
        let controls_left = action_rect.right() - 52.0;
        if !queued && *ts > 0.0 {
            paint_message_time(
                ui,
                MessageTime::Sent(*ts),
                action_rect.with_max_x(controls_left - 6.0),
                egui::Align::Max,
                palette.faint.gamma_multiply(reveal),
            );
        }
        if !text.trim().is_empty() {
            let copy_rect = Rect::from_min_size(Pos2::new(controls_left, action_rect.top()), Vec2::splat(24.0));
            let copy_id = Id::unique((base_id, "copy-question", item_index));
            let copy = ui
                .interact(copy_rect, copy_id, Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let copy_color = paint_action_button(ui, copy_rect, &copy, palette, reveal);
            let clicked = copy.clicked();
            let feedback = markdown::copy_feedback(ui.ctx(), copy_id, clicked);
            markdown::paint_copy_glyph(
                ui.ctx(),
                &ui.painter().clone(),
                icons,
                copy_rect.center(),
                15.0,
                copy_color,
                feedback,
            );
            if clicked {
                ui.ctx().copy_text(text.to_owned());
            }
            copy.on_hover_text(t(language, "Copy the message", "复制此消息"));
        }
        let rewind_rect = Rect::from_min_size(
            Pos2::new(action_rect.right() - 26.0, action_rect.top()),
            Vec2::splat(24.0),
        );
        let rewind = ui
            .interact(rewind_rect, Id::unique((base_id, "rewind", item_index)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let rewind_color = paint_action_button(ui, rewind_rect, &rewind, palette, reveal);
        icons.paint(
            ui.ctx(),
            &ui.painter().clone(),
            "rewind",
            Rect::from_center_size(rewind_rect.center(), Vec2::splat(15.0)),
            rewind_color,
        );
        if rewind.clicked() {
            actions.rewind = RewindRequest::from_user(item);
        }
        rewind.on_hover_text(t(language, "Rewind to this message", "回退到这条消息"));
    }
}

/// A quiet action button painted at `opacity`: the shared `paint_button` plate, press scale and
/// focus ring, faded as one piece so a row that is still easing in does not show its hover wash
/// ahead of its glyph. The response is untouched, so hit targets and hover behave as usual.
fn paint_action_button(ui: &mut Ui, rect: Rect, response: &egui::Response, palette: Palette, opacity: f32) -> Color32 {
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity >= 1.0 {
        return barehand_ui::widgets::paint_button(
            ui,
            rect,
            response,
            barehand_ui::widgets::ButtonKind::Quiet,
            palette,
        );
    }
    // A child UI shares the parent's layer and clip but owns its own painter, which carries the
    // reveal opacity; nothing is allocated in the parent.
    let mut faded = ui.new_child(egui::UiBuilder::new().max_rect(ui.max_rect()));
    faded.multiply_opacity(opacity);
    barehand_ui::widgets::paint_button(&faded, rect, response, barehand_ui::widgets::ButtonKind::Quiet, palette)
        .gamma_multiply(opacity)
}

fn draw_sent_file_pills(
    ui: &mut Ui,
    files: &[SentFile],
    width: f32,
    palette: Palette,
    icons: &mut IconCache,
    base_id: Id,
    item_index: usize,
) -> Option<PathBuf> {
    if files.is_empty() {
        return None;
    }
    const PILL_HEIGHT: f32 = 28.0;
    const PILL_GAP: f32 = 6.0;
    const PILL_PAD: f32 = 12.0;
    const ICON: f32 = 14.0;
    const NAME_GAP: f32 = 6.0;
    let ctx = ui.ctx().clone();
    let font = FontId::new(12.5, fonts::regular());
    let chrome = PILL_PAD * 2.0 + ICON + NAME_GAP;
    let max_pill = width.max(chrome + 14.0);
    let max_name = (max_pill - chrome).max(14.0);
    let mut pills = Vec::new();
    for file in files {
        let name = truncated_line(&ctx, &file.name, font.clone(), Color32::PLACEHOLDER, max_name);
        let name_width = name.size().x;
        let pill_width = (chrome + name_width).min(max_pill);
        pills.push((pill_width, name));
    }
    let mut rows: Vec<Vec<(usize, f32)>> = Vec::new();
    let mut row = Vec::new();
    let mut row_width = 0.0;
    for (index, (pill_width, _)) in pills.iter().enumerate() {
        if !row.is_empty() && row_width + pill_width > width {
            rows.push(row);
            row = Vec::new();
            row_width = 0.0;
        }
        row.push((index, *pill_width));
        row_width += pill_width + PILL_GAP;
    }
    if !row.is_empty() {
        rows.push(row);
    }
    let total_height = rows.len() as f32 * PILL_HEIGHT + rows.len().saturating_sub(1) as f32 * PILL_GAP;
    let (area, _) = ui.allocate_exact_size(Vec2::new(width, total_height), Sense::hover());
    let painter = ui.painter().clone();
    let mut clicked = None;
    let mut top = area.top();
    for row in rows {
        let content_width =
            row.iter().map(|(_, pill_width)| *pill_width).sum::<f32>() + row.len().saturating_sub(1) as f32 * PILL_GAP;
        let mut left = area.right() - content_width;
        for (index, pill_width) in row {
            let rect = Rect::from_min_size(Pos2::new(left, top), Vec2::new(pill_width, PILL_HEIGHT));
            let response = ui
                .interact(
                    rect,
                    Id::unique((base_id, "sent-file", item_index, index)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let hovered = response.hovered();
            let hover = barehand_ui::motion::hover(&ctx, response.id.with("pill-hover"), hovered);
            painter.rect_filled(
                rect,
                PILL_HEIGHT * 0.5,
                palette.side.lerp_to_gamma(palette.hover, hover),
            );
            painter.rect_stroke(
                rect,
                PILL_HEIGHT * 0.5,
                Stroke::new(1.0, palette.hair.lerp_to_gamma(palette.faint, hover)),
                StrokeKind::Inside,
            );
            icons.paint_optical(
                &ctx,
                &painter,
                "file",
                Rect::from_center_size(
                    Pos2::new(rect.left() + PILL_PAD + ICON * 0.5, rect.center().y),
                    Vec2::splat(ICON),
                ),
                palette.muted.lerp_to_gamma(palette.ink, hover),
            );
            let name = pills[index].1.clone();
            if name.elided {
                response.clone().on_hover_text(&files[index].name);
            }
            painter.galley(
                barehand_ui::widgets::ink_centered_top(
                    &name,
                    rect.left() + PILL_PAD + ICON + NAME_GAP,
                    rect.center().y,
                ),
                name,
                palette.soft.lerp_to_gamma(palette.ink, hover),
            );
            if response.clicked() {
                clicked = Some(files[index].path.clone());
            }
            left += pill_width + PILL_GAP;
        }
        top += PILL_HEIGHT + PILL_GAP;
    }
    ui.add_space(6.0);
    clicked
}

/// A reasoning disclosure belongs to the next assistant ordinal, including while streaming.
struct LogMedia<'a, 'log> {
    view: &'a LogView<'log>,
    cache: &'a mut AttachmentImages,
    actions: &'a mut LogActions,
    number: usize,
    user_stamp: u64,
}

impl LogMedia<'_, '_> {
    fn draw(&mut self, ui: &mut Ui, text: &str, width: f32, id: Id, icons: &mut IconCache, reasoning: bool) {
        let view = self.view;
        let LogStyle {
            palette,
            language,
            font,
            font_size,
            ..
        } = view.style;
        let renderer = markdown::Renderer::new(palette, font, font_size, id, icons).in_log(view.menu_anchor, reasoning);
        let images = view.images_dir.parent().map(|session| markdown::ReplyImages {
            session,
            number: self.number,
            // A chart may be revised between reasoning and the reply at the same ordinal.
            user_stamp: if reasoning { !self.user_stamp } else { self.user_stamp },
            cache: self.cache,
        });
        match renderer.reply(ui, text, width, view.link_base, images) {
            Some(markdown::ImageEvent::Open(image)) => self.actions.open_reply_image = Some(image),
            Some(markdown::ImageEvent::Menu(image, anchor)) => {
                self.actions.menu = Some(ContextMenu::image(
                    anchor,
                    language,
                    super::attachments::ImageSource::Reply(image),
                ));
            }
            None => {}
        }
    }
}

struct Reply<'a> {
    text: &'a str,
    width: f32,
    id: Id,
    /// One-based journal reply ordinal, also used by branching. Not the visual row index.
    number: usize,
    /// Rewinding or interrupting a stream can reuse a reply ordinal, not its user timestamp.
    user_stamp: u64,
    footer: Option<(f64, Option<DecodeRate>)>,
}

fn draw_assistant(
    ui: &mut Ui,
    view: &LogView<'_>,
    reply: Reply<'_>,
    icons: &mut IconCache,
    images_cache: &mut AttachmentImages,
    actions: &mut LogActions,
) {
    let Reply {
        text,
        width,
        id: base_id,
        number: assistant,
        user_stamp,
        footer,
    } = reply;
    let LogStyle { palette, language, .. } = view.style;
    LogMedia {
        view,
        cache: images_cache,
        actions,
        number: assistant,
        user_stamp,
    }
    .draw(ui, text, width, base_id, icons, false);
    let Some((ts, decode_tps)) = footer else { return };
    ui.add_space(REPLY_FOOTER_GAP);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, REPLY_FOOTER_HEIGHT), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter().clone();
    let branch_rect = Rect::from_min_size(Pos2::new(rect.left() + 24.0, rect.top()), Vec2::new(28.0, 28.0));
    let branch = ui
        .interact(branch_rect, Id::unique((base_id, "branch-answer")), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let branch_color = barehand_ui::widgets::paint_button(
        ui,
        branch_rect,
        &branch,
        barehand_ui::widgets::ButtonKind::Quiet,
        palette,
    );
    icons.paint(
        ui.ctx(),
        &painter,
        "branch",
        Rect::from_center_size(branch_rect.center(), Vec2::splat(15.0)),
        branch_color,
    );
    if branch.clicked() {
        actions.branch = Some(BranchRequest {
            assistant,
            text: text.to_owned(),
        });
    }
    branch.on_hover_text(t(language, "Branch in new chat", "在新对话中分支"));

    let copy_rect = Rect::from_min_size(Pos2::new(rect.left() - 6.0, rect.top()), Vec2::new(28.0, 28.0));
    let copy_id = Id::unique((base_id, "copy-answer"));
    let copy = ui
        .interact(copy_rect, copy_id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let copy_color =
        barehand_ui::widgets::paint_button(ui, copy_rect, &copy, barehand_ui::widgets::ButtonKind::Quiet, palette);
    let clicked = copy.clicked();
    let feedback = markdown::copy_feedback(ui.ctx(), copy_id, clicked);
    markdown::paint_copy_glyph(
        ui.ctx(),
        &painter,
        icons,
        copy_rect.center(),
        15.0,
        copy_color,
        feedback,
    );
    if clicked {
        ui.ctx().copy_text(text.to_owned());
    }
    copy.on_hover_text(t(language, "Copy reply", "复制回复"));

    paint_message_time(
        ui,
        MessageTime::Reply(ts, decode_tps),
        rect.with_min_x(branch_rect.right() + 6.0),
        egui::Align::Min,
        palette.faint,
    );
}

enum MessageTime {
    Sent(f64),
    Reply(f64, Option<DecodeRate>),
}

fn paint_message_time(ui: &Ui, stamp: MessageTime, slot: Rect, align: egui::Align, color: Color32) {
    use std::fmt::Write;
    let (MessageTime::Sent(ts) | MessageTime::Reply(ts, _)) = stamp;
    let mut time = barehand_platform::system::local_hhmm(ts);
    if time.is_empty() {
        return;
    }
    let clock_len = time.len();
    if let MessageTime::Reply(_, rate) = stamp {
        match rate {
            Some(DecodeRate::Measured(rate)) => write!(time, " · {rate:.1} tok/s").unwrap(),
            Some(DecodeRate::Estimated(rate)) => write!(time, " · ~{rate:.1} tok/s").unwrap(),
            None => time.push_str(" · Decode TPS not available"),
        }
    }
    let layout = |label: &str| {
        line(
            ui.ctx(),
            label,
            FontId::new(12.0, fonts::regular()),
            Color32::PLACEHOLDER,
        )
    };
    let mut galley = layout(&time);
    if galley.size().x > slot.width() && clock_len < time.len() {
        galley = layout(&time[..clock_len]);
    }
    if galley.size().x <= slot.width() {
        let x = align.align_size_within_range(galley.size().x, slot.x_range()).min;
        let chrome = chrome_cursor(ui);
        ui.painter().galley(
            barehand_ui::widgets::text_band_centered_top(&galley, x, slot.center().y),
            galley,
            color,
        );
        mark_chrome(ui, chrome);
    }
}

fn live_description(items: &[ConvItem], live: &LiveTurn, trailing: Option<&WorkGroup>, language: Language) -> String {
    if let Some(name) = &live.preparing_tool {
        return format!("{} {name}", t(language, "Preparing", "正在准备"));
    }
    let current = live
        .tools
        .iter()
        .rev()
        .find(|tool| tool.result.is_none())
        .or_else(|| live.tools.last());
    if let Some(tool) = current {
        return tool_description(&tool.name, &tool.args);
    }
    if !live.reasoning_text.is_empty() || !live.reasoning_summary.is_empty() {
        return t(language, "Thinking", "思考中").to_owned();
    }
    if let Some(caption) = &live.last_tool_caption {
        return caption.clone();
    }
    if let Some(run) = trailing
        && let Some(ConvItem::Tool { name, args, .. }) = items.get(run.end.saturating_sub(1))
    {
        return tool_description(name, args);
    }
    t(language, "Working", "正在工作").to_owned()
}

/// One reasoning note: its text, whether it is a summary, whether the disclosure is open, and the
/// width and id it paints under.
struct ReasoningNode<'a> {
    text: &'a str,
    phases: Option<usize>,
    open: bool,
    width: f32,
    id: Id,
}

/// The same persisted nodes can sit in a completed fold, a standalone run, or at the
/// head of the live timeline. Keep their identity, hit testing and content identical.
fn history_node(
    ui: &mut Ui,
    state: &mut ConversationUiState,
    mut media: LogMedia<'_, '_>,
    index: usize,
    width: f32,
    icons: &mut IconCache,
    can_skip: bool,
) -> bool {
    let view = media.view;
    let LogStyle { palette, language, .. } = view.style;
    let (text, phases) = match &view.items[index] {
        ConvItem::Tool {
            id, name, args, result, ..
        } => {
            let header = Id::unique((view.base_id, "tool", index, "header"));
            let row = ToolRow {
                find_target: view
                    .find
                    .filter(|(_, hit)| hit.item == index)
                    .and_then(|(_, hit)| hit.output),
                header,
                id: *id,
                name,
                args,
                result: result.as_ref(),
                live_output: None,
                sleep_remaining: None,
            };
            history_tool(ui, state, row, icons, width, &view.style, can_skip);
            return state.open_tools.contains(&row.id);
        }
        ConvItem::Note { text, .. } => {
            process_node(ui, &mut state.layout, index, width, can_skip, |ui| {
                draw_note(ui, text, width, note_color(text, palette));
            });
            return false;
        }
        ConvItem::Reasoning { text, phases, .. } => (text, *phases),
        _ => return false,
    };
    let id = Id::unique((view.base_id, "reasoning", index));
    let open = state.open_reasoning.contains(&index);
    let node = ReasoningNode {
        text,
        phases,
        open,
        width,
        id,
    };
    // Only settled, expanded summaries have a reusable Markdown height. Never skip a
    // closing body or cache an intermediate frame as the fully open height.
    let clicked = if phases.is_some()
        && open
        && !text.contains("![")
        && barehand_ui::motion::fraction_at_rest(ui.ctx(), id.with("unfold").with("progress"), 1.0)
    {
        let mut clicked = false;
        process_node(ui, &mut state.layout, index, width, can_skip, |ui| {
            clicked = draw_reasoning_node(ui, &node, palette, language, icons, Some(&mut media));
        });
        clicked
    } else {
        draw_reasoning_node(ui, &node, palette, language, icons, Some(&mut media))
    };
    if clicked {
        state.layout.process_heights.remove(&index);
        if !state.open_reasoning.remove(&index) {
            state.open_reasoning.insert(index);
        }
        state.layout.disclosures_changed = true;
    }
    false
}

fn reasoning_title(text: &str, phases: Option<usize>, open: bool, language: Language) -> Cow<'static, str> {
    if open {
        Cow::Borrowed(if phases.is_some() {
            t(language, "Reasoning summary", "推理摘要")
        } else {
            t(language, "Reasoning", "推理")
        })
    } else if let Some(count @ 2..) = phases {
        Cow::Owned(match language {
            Language::English => format!("Reasoning · {count} Phases"),
            Language::Chinese => format!("推理 · {count} 个阶段"),
        })
    } else {
        let first = text.trim_start().lines().next().unwrap_or_default();
        let summary = first.replace("**", "");
        let summary = summary
            .strip_prefix("__")
            .map_or(summary.as_str(), |line| line.trim_end_matches("__"));
        let prefix = t(language, "Reasoning", "推理");
        match summary.trim() {
            "" => Cow::Borrowed(prefix),
            line => Cow::Owned(format!("{prefix} · {line}")),
        }
    }
}

/// Both kinds share one disclosure; a closed summary never needs Markdown layout.
fn draw_reasoning_node(
    ui: &mut Ui,
    node: &ReasoningNode,
    palette: Palette,
    language: Language,
    icons: &mut IconCache,
    media: Option<&mut LogMedia<'_, '_>>,
) -> bool {
    let ReasoningNode {
        text,
        phases,
        open,
        width,
        id,
    } = *node;
    if closed_fold_offscreen(ui, id.with("unfold"), open) {
        ui.allocate_space(Vec2::new(width, Timeline::HEIGHT));
        return false;
    }
    let (rect, response) = Timeline::header(ui, width, Some(id));
    let slot = Timeline::title_slot(rect, Timeline::ARROW_WIDTH + 4.0);
    let ink = palette.soft.lerp_to_gamma(palette.ink, Timeline::emphasis(&response));
    let family = if phases.is_some() && open {
        fonts::named(fonts::SEMIBOLD)
    } else {
        fonts::regular()
    };
    let layout = |title: &str| {
        truncated_line(
            ui.ctx(),
            title,
            FontId::new(12.5, family.clone()),
            Color32::PLACEHOLDER,
            slot.width(),
        )
    };
    // Keep normal frames bounded even for a streaming first line without a newline.
    let preview = if open || matches!(phases, Some(2..)) {
        text
    } else {
        &text[..text.floor_char_boundary(512)]
    };
    let full_title = || reasoning_title(text, phases, open, language);
    let mut title = reasoning_title(preview, phases, open, language);
    let mut galley = layout(&title);
    // Stripping markup or whitespace can make even the whole preview fit.
    if !galley.elided && preview.len() < text.len() && !preview.trim_start().contains('\n') {
        title = full_title();
        galley = layout(&title);
    }
    title_tooltip(&response, slot, &galley, || full_title().into_owned());
    let fold = Fold::timeline(ui.ctx(), id.with("unfold"), open, SLIDE_SECONDS);
    fold.describe(&response, &title);
    Timeline::fold_header(ui, rect, (galley, ink), palette.violet, &fold, icons, palette.faint);
    fold.show(ui, width, FOLD_LIFT, true, |ui| {
        ui.add_space(3.0);
        let top = ui.cursor().min.y;
        let kind = if phases.is_some() {
            NoteKind::Summary
        } else {
            NoteKind::Reasoning
        };
        if let Some(media) = media.filter(|_| text.contains("![")) {
            let inner = (width - Timeline::TITLE_X).max(1.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(Timeline::TITLE_X);
                ui.vertical(|ui| {
                    ui.set_width(inner);
                    media.draw(ui, text, inner, id, icons, true);
                });
            });
        } else {
            draw_note_body(ui, text, width, palette.muted, kind);
        }
        let bottom = ui.cursor().min.y;
        Timeline::guide(ui, Timeline::center(rect.min).x, top, bottom - 2.0, palette.hair);
        ui.add_space(5.0);
    });
    response.clicked()
}

fn draw_work_header(
    ui: &mut Ui,
    (label, counts): (&str, &str),
    fold: &Fold,
    width: f32,
    palette: Palette,
    id: Id,
    icons: &mut IconCache,
) -> bool {
    let (rect, response) = Timeline::header(ui, width, Some(id));
    let painter = ui.painter().clone();
    let font = FontId::new(13.0, fonts::regular());
    let text_x = rect.left();
    let available = rect.width().max(0.0);
    fold.describe(&response, label);
    // Readouts are samples of the same running clock, not successive status labels.
    // Compositing two translucent copies dims even the unchanged glyphs on every tick.
    let counts_limit = available * 0.45;
    let counts = header_line(ui.ctx(), counts, font.clone(), counts_limit);
    let counts_width = counts.as_ref().map_or(0.0, |galley| galley.size().x);
    // The slot the counts occupy eases like the label's own width, so the chevron, and the room
    // the label leaves for it, glide when the counts first appear or change width instead of
    // jumping one frame.
    let counts_slot = barehand_ui::motion::scalar(ui.ctx(), id.with("counts-slot"), counts_width).min(counts_limit);
    // Only an existing counts block owns an entrance, so the elapsed time fading in for the first
    // time starts its clock then rather than at the header's own appearance.
    let counts_appear = if counts_width > 0.0 {
        barehand_ui::motion::appear(ui.ctx(), id.with("counts-enter"))
    } else {
        1.0
    };
    let now = ui.ctx().input(|input| input.time);
    let label_ink = palette.muted.lerp_to_gamma(palette.ink, Timeline::emphasis(&response));
    let label_max_w = (available - counts_slot - 21.0).max(0.0);
    let label_item = dissolving_label(
        ui.ctx(),
        id.with("label"),
        label,
        font,
        label_max_w,
        barehand_ui::motion::ENTER_SECONDS,
    );
    // The two slots share a moving boundary. A wider outgoing label must
    // not overprint the counts or arrow, even on a mid-transition resize.
    let label_width =
        barehand_ui::motion::scalar(ui.ctx(), id.with("label-width"), label_item.width()).min(label_max_w);
    let painter = painter.with_clip_rect(rect);
    let chrome = chrome_cursor(ui);
    let counts_x = text_x + label_width;
    label_item.paint(
        &painter.with_clip_rect(rect.with_max_x(counts_x)),
        now,
        label_ink,
        |galley| barehand_ui::widgets::text_band_centered_top(galley, text_x, rect.center().y),
    );
    if let Some(counts) = counts {
        let pos = barehand_ui::widgets::text_band_centered_top(&counts, counts_x, rect.center().y);
        painter.with_clip_rect(rect.with_max_x(counts_x + counts_slot)).galley(
            pos,
            counts,
            palette.faint.gamma_multiply(counts_appear),
        );
    }
    if label_item.dissolving(now) {
        ui.ctx().request_repaint();
    }
    mark_chrome(ui, chrome);
    fold.arrow(
        icons,
        &painter,
        Pos2::new(text_x + label_width + counts_slot + 14.0, rect.center().y),
        palette.faint,
    );
    if let Some(galley) = &label_item.galley {
        title_tooltip(&response, rect.with_max_x(counts_x), galley, || label);
    }
    response.clicked()
}

/// A one-line header label whose value dissolves from the string it replaced instead of cutting.
#[derive(Clone, Default)]
struct DissolvingLabel {
    galley: Option<Arc<Galley>>,
    /// The value this one replaced; painted over the current value while it dissolves.
    previous: Option<Arc<Galley>>,
    /// Frame time the value last changed.
    changed: f64,
    seconds: f32,
}

impl DissolvingLabel {
    fn width(&self) -> f32 {
        self.galley.as_ref().map_or(0.0, |galley| galley.size().x)
    }

    /// Whether the replaced value is still fading out and the next frame is needed.
    fn dissolving(&self, now: f64) -> bool {
        self.previous.is_some() && now - self.changed < f64::from(self.seconds)
    }

    /// Incoming and outgoing ink share one opacity budget and alignment rule.
    fn paint(&self, painter: &egui::Painter, now: f64, ink: Color32, top: impl Fn(&Galley) -> Pos2) {
        let t = if self.previous.is_some() {
            barehand_ui::motion::ease(((now - self.changed) / f64::from(self.seconds)) as f32)
        } else {
            1.0
        };
        for (galley, alpha) in [(&self.galley, t), (&self.previous, 1.0 - t)] {
            if let Some(galley) = galley {
                painter.galley(top(galley), galley.clone(), ink.gamma_multiply(alpha));
            }
        }
    }
}

/// Stored crossfade state in egui's temp data; the per-frame view above needs no text copy.
#[derive(Clone, Default)]
struct LabelDissolve {
    text: String,
    galley: Option<Arc<Galley>>,
    previous: Option<Arc<Galley>>,
    changed: f64,
}

fn header_line(ctx: &egui::Context, text: &str, font: FontId, max_width: f32) -> Option<Arc<Galley>> {
    (!text.is_empty() && max_width > 0.0).then(|| truncated_line(ctx, text, font, Color32::PLACEHOLDER, max_width))
}

/// Lay out `text` and remember the galley it replaces so successive values dissolve on `seconds`.
fn dissolving_label(
    ctx: &egui::Context,
    id: Id,
    text: &str,
    font: FontId,
    max_width: f32,
    seconds: f32,
) -> DissolvingLabel {
    let galley = header_line(ctx, text, font, max_width);
    let now = ctx.input(|input| input.time);
    let motion_on = barehand_ui::motion::enabled(ctx);
    let (previous, changed) = ctx.data_mut(|data| {
        let entry = data.get_temp_mut_or_default::<LabelDissolve>(id.with("label-value"));
        if entry.text != text {
            entry.previous = entry.galley.take();
            entry.text = text.to_owned();
            entry.changed = now;
        }
        entry.galley.clone_from(&galley);
        // Drop the dissolved value once its clock has run out (or at once with motion disabled).
        if entry.previous.is_some() && (!motion_on || now - entry.changed >= f64::from(seconds)) {
            entry.previous = None;
        }
        (entry.previous.clone(), entry.changed)
    });
    DissolvingLabel {
        galley,
        previous,
        changed,
        seconds,
    }
}

/// Fast path for persisted Working nodes only. Streaming tools always recheck the current
/// output. Cached advances include the exact spacing of this parent and expire on edits/reflow.
fn history_tool(
    ui: &mut Ui,
    state: &mut ConversationUiState,
    row: ToolRow<'_>,
    icons: &mut IconCache,
    width: f32,
    style: &LogStyle,
    can_skip: bool,
) {
    let header = row.header;
    let id = &row.id;
    let fold = Id::unique((header, "tool-unfold", *id));
    let top = ui.cursor().top();
    let open = state.open_tools.contains(id);
    if can_skip
        && open
        && let Some(&height) = state.layout.open_card_heights.get(&header)
        && outside_viewport(ui, height)
        && row.find_target.is_none()
        && barehand_ui::motion::fraction_at_rest(ui.ctx(), fold.with("progress"), 1.0)
    {
        ui.allocate_space(Vec2::new(width, height - ui.spacing().item_spacing.y));
        return;
    }
    ui.with_auto_id_scope(header.with("tool"), |ui| {
        draw_tool(ui, row, width, style.palette, style.language, icons, state);
    });
    if open
        && state.open_tools.contains(id)
        && barehand_ui::motion::fraction_at_rest(ui.ctx(), fold.with("progress"), 1.0)
    {
        state.layout.open_card_heights.insert(header, ui.cursor().top() - top);
    } else {
        state.layout.open_card_heights.remove(&header);
    }
}

#[derive(Clone, Copy)]
struct ToolRow<'a> {
    header: Id,
    id: Symbol,
    name: &'a str,
    args: &'a Value,
    result: Option<&'a ToolResultInfo>,
    live_output: Option<&'a str>,
    sleep_remaining: Option<u64>,
    find_target: Option<ToolOutputTarget>,
}

fn draw_tool(
    ui: &mut Ui,
    row: ToolRow<'_>,
    width: f32,
    palette: Palette,
    language: Language,
    icons: &mut IconCache,
    state: &mut ConversationUiState,
) {
    let ToolRow {
        header: base_id,
        id,
        name,
        args,
        result,
        live_output,
        sleep_remaining,
        find_target,
    } = row;
    let running = live_output.is_some();
    let open = state.open_tools.contains(&id);
    let fold_id = Id::unique((base_id, "tool-unfold", id));
    let fold_id = match id {
        Symbol::Live(_) => fold_id.with(state.pacing_call),
        Symbol::History(_) => fold_id,
    };
    let progress_id = fold_id.with("progress");
    // The find target lives in this card's output: paint the card even outside the viewport
    // bands so its virtualized line can be materialized and measured.
    if !open
        && outside_viewport(ui, Timeline::HEIGHT)
        && find_target.is_none()
        && (!state.tool_cards.contains_key(&id) || barehand_ui::motion::fraction_at_rest(ui.ctx(), progress_id, 0.0))
    {
        ui.allocate_space(Vec2::new(width, Timeline::HEIGHT));
        state.tool_cards.remove(&id);
        #[cfg(test)]
        SKIPPED_TOOL_NODES.with(|n| n.set(n.get() + 1));
        return;
    }
    let body = ToolBody::new(
        args,
        result
            .map(|result| result.result.as_str())
            .or(live_output)
            .unwrap_or_default(),
    );
    let ToolBody { command, output } = body;
    let description = tool_header_description(name, args);
    let status = if let Some(seconds) = sleep_remaining {
        sleeping_label(language, seconds).into()
    } else {
        tool_status(result, running, language)
    };
    let disclosure = (!body.is_empty()).then(|| Id::unique((base_id, "tool-header", id)));
    let (rect, header) = Timeline::header(ui, width, disclosure);
    let painter = ui.painter().clone();
    let step_failed = result.is_some_and(|result| result.exit_code.unwrap_or(0) != 0 || result.killed);
    let running_t = barehand_ui::motion::toggle(ui.ctx(), base_id.with("state-running"), running);
    let failed_t = barehand_ui::motion::toggle(ui.ctx(), base_id.with("state-failed"), !running && step_failed);
    let shelved_t = barehand_ui::motion::toggle(
        ui.ctx(),
        base_id.with("state-shelved"),
        !running && !step_failed && command.is_some(),
    );
    let dot = Timeline::center(rect.min);
    painter.circle_filled(dot, Timeline::RADIUS, palette.bg);
    painter.circle_stroke(dot, Timeline::RADIUS, Stroke::new(Timeline::STROKE, palette.faint));
    // A command node keeps its background disc and darkens its ring; a live or failed node fills
    // the disc as well. Both fade over the resting disc rather than replacing it.
    if shelved_t > 0.01 {
        painter.circle_stroke(
            dot,
            Timeline::RADIUS,
            Stroke::new(Timeline::STROKE, palette.ink.gamma_multiply(shelved_t)),
        );
    }
    for (color, t) in [(palette.red, failed_t), (palette.pink, running_t)] {
        if t > 0.01 {
            painter.circle_filled(dot, Timeline::RADIUS, color.gamma_multiply(t));
            painter.circle_stroke(
                dot,
                Timeline::RADIUS,
                Stroke::new(Timeline::STROKE, color.gamma_multiply(t)),
            );
        }
    }
    let status_ink = palette.faint.lerp_to_gamma(palette.red, failed_t);
    let status_limit = (width * 0.35).max(0.0);
    let status_label = dissolving_label(
        ui.ctx(),
        base_id.with("status"),
        &status,
        FontId::new(12.0, fonts::regular()),
        status_limit,
        barehand_ui::motion::CONTROL_SECONDS,
    );
    let eased_text_width =
        barehand_ui::motion::scalar(ui.ctx(), base_id.with("status-width"), status_label.width()).min(status_limit);
    let eased_pad = barehand_ui::motion::scalar(
        ui.ctx(),
        base_id.with("status-pad"),
        if status.is_empty() { 8.0 } else { 12.0 },
    );
    let status_width = eased_text_width + eased_pad;
    let show_arrow = description.is_some() && disclosure.is_some();
    let trailing = if show_arrow { Timeline::ARROW_WIDTH } else { 8.0 };
    let slot = Timeline::title_slot(rect, status_width + trailing);
    let text_x = slot.left();
    let (header_text, header_font) = match description.as_deref() {
        Some(description) => (description, FontId::new(13.0, fonts::regular())),
        None => (command.unwrap_or(name), FontId::new(12.5, fonts::named(fonts::MONO))),
    };
    let ink = palette.soft.lerp_to_gamma(palette.ink, Timeline::emphasis(&header));
    let summary_galley = truncated_line(ui.ctx(), header_text, header_font, Color32::PLACEHOLDER, slot.width());
    title_tooltip(&header, slot, &summary_galley, || header_text);
    let summary_width_rendered = summary_galley.size().x.min(slot.width());
    let header_painter = painter.with_clip_rect(rect);
    if description.is_none() {
        let height = summary_galley.size().y + 2.0;
        header_painter.rect_filled(
            Rect::from_center_size(
                Pos2::new(text_x + summary_width_rendered * 0.5, dot.y),
                Vec2::new(summary_width_rendered + 8.0, height),
            ),
            barehand_ui::widgets::inline_code_metrics(12.5).1,
            palette.fill_strong,
        );
    }
    // Only the duplicated command is chrome. A tool with neither field shows its name here
    // and nowhere else; find counts that name as searchable content.
    let summary_chrome = if description.is_none() && command.is_some() {
        chrome_cursor(ui)
    } else {
        None
    };
    Timeline::paint_title(&header_painter.with_clip_rect(slot), text_x, dot.y, summary_galley, ink);
    mark_chrome(ui, summary_chrome);
    let status_chrome = chrome_cursor(ui);
    let status_now = ui.ctx().input(|input| input.time);
    let status_right = rect.right() - 8.0;
    status_label.paint(
        &header_painter.with_clip_rect(rect.with_min_x(status_right - eased_text_width)),
        status_now,
        status_ink,
        |galley| barehand_ui::widgets::label_body_top(galley, status_right - galley.size().x, dot.y),
    );
    if status_label.dissolving(status_now) {
        ui.ctx().request_repaint();
    }
    mark_chrome(ui, status_chrome);
    if disclosure.is_none() {
        if open {
            state.open_tools.remove(&id);
        }
        state.tool_cards.remove(&id);
        return;
    }
    if header.clicked() {
        if open {
            state.open_tools.remove(&id);
        } else {
            state.open_tools.insert(id);
        }
    }
    let open_now = state.open_tools.contains(&id);

    let fold = Fold::timeline(ui.ctx(), fold_id, open_now, SLIDE_SECONDS);
    fold.describe(&header, header_text);
    if show_arrow {
        fold.arrow(
            icons,
            &header_painter,
            Pos2::new(text_x + summary_width_rendered + Timeline::ARROW_WIDTH * 0.5, dot.y),
            palette.faint,
        );
    }
    let collapsing = !open_now && !barehand_ui::motion::fraction_at_rest(ui.ctx(), progress_id, 0.0);
    // A settled historical measurement is scoped to this revision, width and
    // scale. Don't rehash a multi-megabyte output on every scroll tick.
    if (open_now || collapsing) && !state.layout.open_card_heights.contains_key(&base_id) {
        state
            .tool_cards
            .entry(id)
            .or_default()
            .update(ui.ctx(), width, body, running, palette);
    }
    fold.show(ui, width, FOLD_LIFT, true, |ui| {
        let Some(layout) = state.tool_cards.get(&id) else {
            return ui.cursor().min.y;
        };
        let border = ToolCardLayout::BORDER;
        let pad = ToolCardLayout::PAD;
        // Keep the card's rounded top clear of the node header above it.
        ui.add_space(TOOL_CARD_TOP_GAP);
        let (row, _) = ui.allocate_exact_size(Vec2::new(width, layout.row_height), Sense::hover());
        let box_rect = Rect::from_min_size(
            Pos2::new(row.left() + Timeline::TITLE_X, row.top()),
            Vec2::new(layout.body_width, layout.row_height),
        );
        // Allocate the entire card exactly once above. Labels below are positioned within it;
        // only their drawing and hit registration are virtualized, never the fold's height.
        let bands = LayoutBands::new(ui);
        // Force just the target row even if the entire card is outside the viewport.
        let forced_line = find_target
            .map(|found| found.line)
            .filter(|&line| line < layout.output.len() && !output.is_empty());
        if !bands.overlaps(box_rect.top(), box_rect.height()) && forced_line.is_none() {
            return ui.cursor().min.y;
        }
        let painter = ui.painter().clone();
        painter.rect_filled(box_rect, 8.0, palette.codebg);
        painter.rect_stroke(box_rect, 8.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
        let mut y = box_rect.top() + border + 8.0;
        if let Some(text) = command {
            if bands.overlaps(y, layout.command_height) {
                let width = layout.command_width();
                let galley = tool_line(ui.ctx(), text, width, palette);
                let cell = if output.is_empty() {
                    box_rect
                } else {
                    box_rect.with_max_y(y + layout.command_height + 8.0)
                };
                super::selectable::galley_in_cell(ui, cell, Pos2::new(box_rect.left() + border + pad, y), galley);
            } else {
                ui.skip_ahead_auto_ids(1);
            }
            y += layout.command_height;
        }
        if layout.separator_space > 0.0 {
            let separator_y = y + 8.0;
            painter.line_segment(
                [
                    Pos2::new(box_rect.left() + border + pad, separator_y),
                    Pos2::new(box_rect.right() - border - pad, separator_y),
                ],
                Stroke::new(border, palette.hair),
            );
            y += layout.separator_space;
        }
        let output_text_x = box_rect.left() + border + pad + layout.gutter + ToolCardLayout::NUMBER_GAP;
        // Keep the row identity independent of the viewport and selected span.
        let mut next = 0;
        let scale = ui.ctx().pixels_per_point();
        for index in merge_forced_line(bands.lines(&layout.output, y), forced_line) {
            ui.skip_ahead_auto_ids(index - next);
            next = index + 1;
            let line = output[layout.output[index].start..].lines().next().unwrap_or_default();
            let galley = tool_line(ui.ctx(), line, layout.output_width, palette);
            let top = y + line_top(&layout.output, index);
            if forced_line == Some(index) {
                state.find_output_painted = Some(FindOutputPainted {
                    galley: galley.clone(),
                    pos: Pos2::new(output_text_x, top),
                });
            }
            let number = state.gutter_numbers.get(ui.ctx(), index + 1, scale);
            let number_top = barehand_ui::widgets::gutter_number_top(Some(&galley), &number, top, TOOL_LINE_HEIGHT);
            let chrome = chrome_cursor(ui);
            painter.galley_with_override_text_color(
                Pos2::new(output_text_x - ToolCardLayout::NUMBER_GAP - number.size().x, number_top),
                number,
                palette.faint,
            );
            mark_chrome(ui, chrome);
            let cell = line_cell(box_rect.with_min_y(y - 8.0), &layout.output, y, index);
            super::selectable::galley_in_cell(ui, cell, Pos2::new(output_text_x, top), galley);
        }
        ui.skip_ahead_auto_ids(layout.output.len() - next);
        ui.cursor().min.y
    });
    if !open_now && barehand_ui::motion::fraction_at_rest(ui.ctx(), progress_id, 0.0) {
        state.tool_cards.remove(&id);
    }
}

fn draw_turn_end(
    ui: &mut Ui,
    item: &ConvItem,
    retry: bool,
    width: f32,
    style: &LogStyle,
    icons: &mut IconCache,
    id: Id,
) -> bool {
    let ConvItem::TurnEnd { status, summary, .. } = item else {
        unreachable!()
    };
    let LogStyle { language, palette, .. } = *style;
    // The one line the receipt actually paints is shared with find's corpus (`item_occurrences`).
    let text = turn_end_display_text(status, summary, language);
    match status.as_str() {
        "error" | "context_full" | "refused" => {
            let status = super::status_card::Status::Failed(retry.then_some((id, language)));
            super::status_card::draw(ui, icons, status, &text, width, palette)
        }
        _ => {
            draw_note(ui, &text, width, palette.muted);
            false
        }
    }
}

/// The exact line `draw_turn_end` paints for a turn end, in the active language: the failed-turn
/// receipt body for error/context_full/refused (summary only where the receipt shows it), the
/// localized "Stopped" note for interrupted, and the localized ended line otherwise. Shared with
/// `find` so search never counts raw status strings or summaries that are not displayed.
pub(super) fn turn_end_display_text(status: &str, summary: &str, language: Language) -> String {
    match status {
        "context_full" => t(
            language,
            "The conversation no longer fits the model's context window.",
            "对话已超出模型的上下文窗口。",
        )
        .to_owned(),
        "refused" if summary.trim().is_empty() => t(
            language,
            "The provider's safety classifier stopped this response; nothing from it was kept.",
            "服务商的安全分类器拦截了此回复；没有保留其中任何内容。",
        )
        .to_owned(),
        "error" | "refused" if summary.trim().is_empty() => t(language, "The turn failed.", "本轮失败。").to_owned(),
        "error" | "refused" => summary.to_owned(),
        "interrupted" => t(language, "Stopped", "已停止").to_owned(),
        other => match language {
            Language::Chinese => format!("本轮已结束（{other}）。"),
            Language::English => format!("The turn ended ({other})."),
        },
    }
}

/// A steering message mid-turn: amber node mark and header like a model switch, reasoning-style
/// collapsible body. Only the expanded body shows full text and attachment links.
fn draw_steer(
    ui: &mut Ui,
    view: &LogView<'_>,
    index: usize,
    open: bool,
    actions: &mut LogActions,
    icons: &mut IconCache,
) -> bool {
    let ConvItem::Steer {
        text,
        images,
        audio,
        files,
        ..
    } = &view.items[index]
    else {
        return false;
    };
    let id = Id::unique((view.base_id, "steer", index));
    let LogStyle { palette, language, .. } = view.style;
    let (width, images_dir, link_base) = (view.width, view.images_dir, view.link_base);
    if closed_fold_offscreen(ui, id.with("unfold"), open) {
        ui.allocate_space(Vec2::new(width, Timeline::HEIGHT));
        return false;
    }
    let title = t(language, "Steer", "插话");
    let (rect, response) = Timeline::header(ui, width, Some(id));
    let slot = Timeline::title_slot(rect, Timeline::ARROW_WIDTH + 4.0);
    let ink = palette
        .amber
        .lerp_to_gamma(palette.ink, Timeline::emphasis(&response) * 0.25);
    let galley = truncated_line(
        ui.ctx(),
        title,
        fonts::font_named(12.5, fonts::READING),
        Color32::PLACEHOLDER,
        slot.width(),
    );
    title_tooltip(&response, slot, &galley, || title);
    let fold = Fold::timeline(ui.ctx(), id.with("unfold"), open, SLIDE_SECONDS);
    fold.describe(&response, title);
    Timeline::fold_header(ui, rect, (galley, ink), palette.amber, &fold, icons, palette.faint);

    let mut action = None;
    fold.show(ui, width, FOLD_LIFT, true, |ui| {
        ui.add_space(3.0);
        let top = ui.cursor().min.y;
        if !text.trim().is_empty() {
            draw_note_body(ui, text, width, palette.soft, NoteKind::Steer);
        }
        if !(images.is_empty() && audio.is_empty() && files.is_empty()) {
            let links = (0..images.len())
                .map(SteerLink::Image)
                .chain(audio.iter().enumerate().map(|(i, name)| SteerLink::Audio(i, name)))
                .chain(files.iter().map(|name| SteerLink::File(name)));
            ui.add_space(4.0);
            for (link_index, link) in links.enumerate() {
                let inner_width = (width - Timeline::TITLE_X).max(20.0);
                let font = fonts::font_named(13.0, fonts::READING);
                let row = Rect::from_min_size(
                    Pos2::new(ui.cursor().min.x + Timeline::TITLE_X, ui.cursor().top()),
                    Vec2::new(inner_width, 21.0),
                );
                ui.allocate_rect(
                    Rect::from_min_size(ui.cursor().min, Vec2::new(width, 21.0)),
                    Sense::hover(),
                );
                let link_response = ui.interact(row, id.with(("attachment", link_index)), Sense::click());
                let link_hover = barehand_ui::motion::hover(
                    ui.ctx(),
                    id.with(("attachment-hover", link_index)),
                    link_response.hovered() || link_response.has_focus(),
                );
                let galley = truncated_line(
                    ui.ctx(),
                    &link.label(language),
                    font,
                    palette.link.lerp_to_gamma(palette.ink, link_hover * 0.35),
                    inner_width,
                );
                let label_response = super::selectable::galley(ui, row, galley);
                let response_clicked = link_response.clicked();
                link_response.on_hover_cursor(CursorIcon::PointingHand);
                if response_clicked || label_response.clicked() {
                    action = Some(match link {
                        SteerLink::Image(index) => SteerAction::OpenImage(ImageOpen {
                            images: images.to_vec(),
                            index,
                        }),
                        SteerLink::Audio(_, clip) => SteerAction::File(session_audio(images_dir, clip)),
                        // Recorded relative paths refer to this session, not Barehand's own
                        // working directory. Opening the workbench will resolve the file off-thread.
                        SteerLink::File(name) => {
                            SteerAction::File(link_base.map_or_else(|| PathBuf::from(name), |base| base.join(name)))
                        }
                    });
                }
            }
        }
        let bottom = ui.cursor().min.y;
        Timeline::guide(
            ui,
            Timeline::center(rect.min).x,
            top,
            bottom - 2.0,
            palette.amber.gamma_multiply(0.35),
        );
        ui.add_space(5.0);
    });
    match action {
        Some(SteerAction::OpenImage(open_request)) => {
            actions.open_image = Some(open_request);
        }
        Some(SteerAction::File(path)) => actions.open_file = Some(path),
        None => {}
    }
    response.clicked()
}

enum SteerAction {
    OpenImage(ImageOpen),
    File(PathBuf),
}

fn draw_note(ui: &mut Ui, text: &str, width: f32, color: Color32) {
    let (rect, response) = Timeline::header(ui, width, None);
    let slot = Timeline::title_slot(rect, 12.0);
    let font = fonts::font_named(12.5, fonts::READING);
    let galley = truncated_line(ui.ctx(), text, font, color, slot.width());
    title_tooltip(&response, slot, &galley, || text);
    let dot = Timeline::center(rect.min);
    let painter = ui.painter().with_clip_rect(rect);
    painter.circle_stroke(dot, Timeline::RADIUS, Stroke::new(Timeline::STROKE, color));
    barehand_ui::widgets::paint_label(&painter, slot.left(), dot.y, galley);
}

/// Retain one selectable/searchable source string. Only user-entered breaks between
/// non-empty paragraphs get extra leading, never soft wraps or explicit blank lines.
fn space_steer_paragraphs(galley: &mut Arc<egui::Galley>) {
    if !galley.job.text.contains('\n') {
        return;
    }
    let galley = Arc::make_mut(galley);
    let gap = (6.0 * galley.pixels_per_point).round() / galley.pixels_per_point;
    let mut offset = 0.0;
    let mut after_break = false;
    for row in &mut galley.rows {
        let has_text = row.glyphs.iter().any(|glyph| !glyph.chr.is_whitespace());
        if after_break && has_text {
            offset += gap;
        }
        row.pos.y += offset;
        after_break = row.ends_with_newline && has_text;
    }
    galley.rect.max.y += offset;
    galley.mesh_bounds.max.y += offset;
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum NoteKind {
    Reasoning,
    Summary,
    Steer,
}

fn draw_note_body(ui: &mut Ui, text: &str, width: f32, color: Color32, kind: NoteKind) {
    let text_width = (width - Timeline::TITLE_X).max(20.0);
    let mut galley = markdown::reasoning_galley(ui.ctx(), text, kind == NoteKind::Summary, text_width, color);
    if kind == NoteKind::Steer {
        space_steer_paragraphs(&mut galley);
    }
    let height = galley.size().y.max(13.5 * 1.55);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    super::selectable::galley(
        ui,
        Rect::from_min_size(
            Pos2::new(rect.left() + Timeline::TITLE_X, rect.top()),
            Vec2::new(text_width, height),
        ),
        galley,
    );
}

fn sleeping_label(language: Language, seconds: u64) -> String {
    if seconds == 0 {
        t(language, "Waking up", "正在唤醒").to_owned()
    } else {
        format!(
            "{} · {}",
            t(language, "Sleeping", "休眠中"),
            crate::Elapsed(seconds as f64)
        )
    }
}

struct SleepTime(u32);

impl std::fmt::Display for SleepTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            ms @ 0..1000 => write!(f, "{ms}ms"),
            ms @ 1000..10000 if ms % 1000 >= 50 && ms % 1000 < 950 => write!(f, "{:.1}s", ms as f64 / 1000.0),
            ms => write!(f, "{}", crate::Elapsed(ms as f64 / 1000.0)),
        }
    }
}

pub(super) fn tool_header_description<'a>(name: &str, args: &'a Value) -> Option<Cow<'a, str>> {
    if barehand_agent::clock_tool_name(name) == Some("sleep")
        && let Some(duration) = barehand_agent::sleep_duration(args)
    {
        return Some(format!("{name} · {}", SleepTime(duration.as_millis() as u32)).into());
    }
    args.get("description")
        .and_then(Value::as_str)
        .map(crate::single_line)
        .filter(|text| !text.is_empty())
}

fn tool_status(result: Option<&ToolResultInfo>, running: bool, language: Language) -> Cow<'static, str> {
    let Some(result) = result else {
        return if running {
            t(language, "Running", "运行中").into()
        } else {
            "".into()
        };
    };
    if let Some(reason) = result.sleep_end {
        let reason = match reason {
            SleepEnd::Elapsed => t(language, "Awake", "已唤醒"),
            SleepEnd::NewInput => t(language, "New input", "新输入唤醒"),
            SleepEnd::Cancelled => t(language, "Cancelled", "已取消"),
        };
        return format!("{reason} · {}", SleepTime(result.duration_ms)).into();
    }
    if result.cancelled || result.killed {
        return t(language, "Stopped", "已停止").into();
    }
    match result.exit_code {
        Some(0) => t(language, "Exit 0", "退出码0").into(),
        Some(code) => format!("{}{code}", t(language, "Exit ", "退出码")).into(),
        None => t(language, "Done", "完成").into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_log_style() -> LogStyle {
        LogStyle {
            palette: Palette::light(),
            language: Language::English,
            font: FontChoice::System,
            font_size: 14.0,
            density: Density::Comfortable,
        }
    }

    #[test]
    fn sent_message_layout_tracks_the_reading_size() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut frame = ctx.run_ui(Default::default(), |_| {
            let size = |font_size| {
                let style = LogStyle {
                    font_size,
                    ..test_log_style()
                };
                user_galley(&ctx, style, "Hello, Barehand", 500.0).size()
            };
            let (small, large) = (size(12.0), size(22.0));
            assert!(large.x > small.x && large.y > small.y);
        });
        frame.textures_delta.clear();
    }

    fn work_runs(items: &[ConvItem]) -> Vec<WorkGroup> {
        let mut runs = Vec::new();
        append_runs(items, 0..items.len(), &mut runs);
        runs
    }

    fn folded_turns(items: &[ConvItem]) -> Vec<WorkGroup> {
        let mut turns = Vec::new();
        group_history(items, &mut Vec::new(), &mut turns);
        turns
    }

    fn render_frame(
        ctx: &egui::Context,
        items: &[ConvItem],
        state: &mut ConversationUiState,
        width: f32,
        origin_y: f32,
        live: Option<&LiveTurn>,
    ) -> f32 {
        render_input_frame(ctx, items, state, width, origin_y, live, Vec::new())
    }

    fn render_input_frame(
        ctx: &egui::Context,
        items: &[ConvItem],
        state: &mut ConversationUiState,
        width: f32,
        origin_y: f32,
        live: Option<&LiveTurn>,
        events: Vec<egui::Event>,
    ) -> f32 {
        render_with_menu(ctx, items, state, width, origin_y, live, events).0
    }

    fn render_with_menu(
        ctx: &egui::Context,
        items: &[ConvItem],
        state: &mut ConversationUiState,
        width: f32,
        origin_y: f32,
        live: Option<&LiveTurn>,
        events: Vec<egui::Event>,
    ) -> (f32, Option<ContextMenu>) {
        let (bottom, menu, _) = render_find_frame(
            ctx,
            items,
            state,
            FindFrame::new(width, origin_y, 0.0),
            live,
            events,
            None,
        );
        (bottom, menu)
    }

    #[derive(Clone, Copy)]
    struct FindFrame {
        width: f32,
        origin_y: f32,
        origin_x: f32,
        time: Option<f64>,
    }

    impl FindFrame {
        fn new(width: f32, origin_y: f32, origin_x: f32) -> Self {
            Self {
                width,
                origin_y,
                origin_x,
                time: None,
            }
        }

        fn at_time(mut self, time: f64) -> Self {
            self.time = Some(time);
            self
        }
    }

    fn render_find_frame(
        ctx: &egui::Context,
        items: &[ConvItem],
        state: &mut ConversationUiState,
        frame: FindFrame,
        live: Option<&LiveTurn>,
        events: Vec<egui::Event>,
        find: Option<(&str, usize, usize)>,
    ) -> (f32, Option<ContextMenu>, Vec<egui::epaint::ClippedShape>) {
        let FindFrame {
            width,
            origin_y,
            origin_x,
            time,
        } = frame;
        let mut menu = None;
        let mut bottom = 0.0;
        let find = find.map(|(query, target, ordinal)| (super::super::find::Query::new(query), target, ordinal));
        let input = egui::RawInput {
            time,
            events,
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0))),
            ..Default::default()
        };
        let mut output = ctx.run_pass(input, |ctx| {
            let mut ui = Ui::new(
                ctx.clone(),
                Id::unique(10000),
                egui::UiBuilder::new().max_rect(Rect::from_min_size(
                    Pos2::new(origin_x, origin_y),
                    Vec2::new(width, 600.0),
                )),
            );
            ui.set_clip_rect(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new((origin_x + width + 40.0).max(900.0), 600.0),
            ));
            let mut icons = IconCache::default();
            let mut images = AttachmentImages::default();
            menu = render(
                &mut ui,
                LogView {
                    items,
                    live,
                    width,
                    menu_anchor: ctx.input(secondary_click),
                    style: test_log_style(),
                    base_id: Id::unique(10001),
                    images_dir: Path::new(""),
                    link_base: None,
                    find: find
                        .as_ref()
                        .map(|(query, target, ordinal)| (query, ResolvedHit::new(query, items, *target, *ordinal))),
                },
                state,
                &mut icons,
                &mut images,
            )
            .menu;
            bottom = ui.cursor().top() - origin_y;
        });
        output.textures_delta.clear();
        (bottom, menu, output.shapes)
    }

    fn text_user(text: &str, index: u32) -> ConvItem {
        let mut item = user(text, index, false);
        if let ConvItem::User { images, .. } = &mut item {
            images.clear();
        }
        item
    }

    fn work_history(turns: u32) -> Vec<ConvItem> {
        let mut items = Vec::new();
        for turn in 0..turns {
            items.push(text_user(&turn.to_string(), turn));
            items.push(ConvItem::Assistant {
                text: turn.to_string(),
                ts: 2.0,
                final_reply: false,
                decode_tps: None,
            });
            items.push(tool(&turn.to_string(), 3.0, None));
            items.push(ConvItem::Assistant {
                text: turn.to_string(),
                ts: 4.0,
                final_reply: true,
                decode_tps: None,
            });
        }
        items
    }

    #[test]
    fn closed_off_screen_tool_nodes_are_skipped_without_changing_the_layout() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let count = 200usize;
        let tools = (0..count)
            .map(|i| LiveTool {
                id: format!("skip-tool-{i}"),
                name: "shell".to_owned(),
                args: serde_json::json!({
                    "command": format!("echo step {i}"),
                    "description": format!("Run step {i}")
                }),
                output: String::new(),
                result: Some(ToolResultInfo {
                    sleep_end: None,
                    duration_ms: 0,
                    exit_code: Some(0),
                    killed: false,
                    cancelled: false,
                    result: "ok".to_owned(),
                }),
            })
            .collect();
        let nodes = (0..count).map(LiveNode::Tool).collect();
        let live = LiveTurn {
            tools,
            nodes,
            started: 1.0,
            ..Default::default()
        };
        let mut state = ConversationUiState {
            live_work_open: true,
            ..Default::default()
        };
        let origin_y = -1200.0;
        let mut input = |events| render_input_frame(&ctx, &[], &mut state, 760.0, origin_y, Some(&live), events);
        let first = input(Vec::new());
        SKIPPED_TOOL_NODES.with(|count| count.set(0));
        let skipped_bottom = input(Vec::new());
        let skipped = SKIPPED_TOOL_NODES.with(std::cell::Cell::get);

        let press = Pos2::new(890.0, 590.0);
        SKIPPED_TOOL_NODES.with(|count| count.set(0));
        let full_bottom = input(vec![
            egui::Event::PointerMoved(press),
            egui::Event::PointerButton {
                pos: press,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let skipped_while_down = SKIPPED_TOOL_NODES.with(std::cell::Cell::get);
        let released_bottom = input(vec![egui::Event::PointerButton {
            pos: press,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(first > 0.0 && skipped_bottom > 0.0 && full_bottom > 0.0);
        assert!(
            skipped > 100,
            "most of the 200 closed nodes must be off screen yet skipped: {skipped}"
        );
        assert_eq!(
            skipped_while_down, skipped,
            "a press outside text must not reflow closed tools"
        );
        assert!(
            (skipped_bottom - full_bottom).abs() < 0.01 && (released_bottom - full_bottom).abs() < 0.01,
            "skipping must keep the same total height: skipped={skipped_bottom} full={full_bottom} released={released_bottom}"
        );
    }

    #[test]
    fn expanded_tool_card_never_vanishes_when_only_its_header_leaves_the_viewport() {
        // Reproduce screenshot 2: an expanded tool card ~1500 px tall whose header has scrolled
        // past the top edge MUST still draw its visible body lines and card box on screen.
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut items = vec![text_user("run a long build", 0)];
        let long_output = (0..80)
            .map(|i| format!("output line {i} with visible sentinel text"))
            .collect::<Vec<_>>()
            .join("\n");
        let tool_id = test_symbol("long-tool");
        items.push(ConvItem::Tool {
            id: tool_id,
            name: "run_command".into(),
            args: serde_json::json!({"command": "cargo build --all"}),
            result: Some(ToolResultInfo {
                sleep_end: None,
                duration_ms: 0,
                exit_code: Some(0),
                killed: false,
                cancelled: false,
                result: long_output,
            }),
            ts: 1.0,
        });
        items.push(ConvItem::Reasoning {
            text: "Reasoning summary below the tool".into(),
            phases: Some(1),
            ts: 2.0,
        });
        let mut state = ConversationUiState::default();
        state.open_tools.insert(tool_id);
        // The card lives inside a "Worked" run body, so the run itself must be expanded too
        // (this is the real screenshot scenario: Working block expanded + its tool card expanded).
        for run in work_runs(&items) {
            state.open_work.insert(run.run_key());
        }
        // Render a few times to warm measurements, then drive scroll offsets that place the tool
        // card header above the viewport while its body still spans the screen.
        let mut t = 0.0;
        let mut heights = Vec::new();
        for off in [0.0_f32, 120.0, 260.0, 420.0, 600.0, 900.0, 1300.0, 1800.0, 420.0, 0.0] {
            let mut icons = IconCache::default();
            let mut images = AttachmentImages::default();
            let mut content_h = 0.0;
            let mut out_h = 0.0;
            for pass in 0..3 {
                t += 1.0 / 60.0;
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        time: Some(t),
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0))),
                        ..Default::default()
                    },
                    |root| {
                        egui::CentralPanel::default().show(root, |ui| {
                            install_log_scroll_style(ui);
                            let area = egui::ScrollArea::vertical()
                                .id_salt("interval-card-test")
                                .auto_shrink([false, false])
                                .stick_to_bottom(false)
                                .vertical_scroll_offset(off);
                            let out = area.show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.set_width(700.0);
                                    state.note_items_revision(1);
                                    render(
                                        ui,
                                        LogView {
                                            items: &items,
                                            live: None,
                                            width: 700.0,
                                            menu_anchor: None,
                                            style: test_log_style(),
                                            base_id: Id::unique(90001),
                                            images_dir: Path::new(""),
                                            link_base: None,
                                            find: None,
                                        },
                                        &mut state,
                                        &mut icons,
                                        &mut images,
                                    );
                                });
                            });
                            content_h = out.content_size.y;
                            out_h = out.inner_rect.height();
                        });
                    },
                );
                output.textures_delta.clear();
                if pass == 2 || off > 0.0 {
                    // Count painted text shapes that belong to our output lines and are on screen (0..600):
                    let mut visible_lines = 0usize;
                    let mut box_rects = 0usize;
                    let mut submitted = 0;
                    for cl in &output.shapes {
                        if cl.clip_rect.top() < cl.clip_rect.bottom() {
                            if let egui::Shape::Text(ts) = &cl.shape {
                                let txt = ts.galley.text();
                                submitted += usize::from(txt.contains("output line"));
                                if txt.contains("output line")
                                    && ts.pos.y < out_h
                                    && cl.clip_rect.intersects(Rect::from_min_size(ts.pos, ts.galley.size()))
                                {
                                    visible_lines += 1;
                                }
                            } else if let egui::Shape::Rect(r) = &cl.shape
                                && (r.rect.width() - 682.0).abs() < 40.0
                                && r.rect.height() > 500.0
                            {
                                box_rects += 1;
                            }
                        }
                    }
                    assert!(submitted <= 45, "submitted {submitted} out of 80 output lines");
                    if (120.0..=1300.0).contains(&off) {
                        assert!(
                            visible_lines > 10,
                            "at offset {off} the expanded card body should have many visible lines on screen, got {visible_lines}"
                        );
                    }
                    if off == 600.0 {
                        assert!(
                            box_rects >= 1,
                            "card box rectangle must still paint at offset 600 (header off top)"
                        );
                    }
                }
            }
            heights.push(content_h);
        }
        // Content height must stay constant regardless of which subset of lines were culled for painting.
        for h in &heights {
            assert!(
                (h - heights[0]).abs() < 0.05,
                "painting culling changed total content height: {heights:?}"
            );
        }
    }

    #[test]
    fn summary_nodes_fold_by_phase_and_share_one_selectable_body() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut icons = IconCache::new();
        for width in [180.0, 360.0, 760.0] {
            let id = Id::unique("summary-qa");
            let mut open = false;
            for (phases, click, label) in [
                (1, false, "Reasoning · Checking layout"),
                (2, true, "Reasoning · 2 Phases"),
                (2, true, "Reasoning summary"),
                (2, false, "Reasoning · 2 Phases"),
            ] {
                let was_open = open;
                let pos = Pos2::new(24.0, 11.0);
                let events = if click {
                    let button = |pressed| egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    };
                    vec![egui::Event::PointerMoved(pos), button(true), button(false)]
                } else {
                    vec![]
                };
                let output = ctx.run_ui(
                    egui::RawInput {
                        events,
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 600.0))),
                        ..Default::default()
                    },
                    |ui| {
                        let node = ReasoningNode {
                            text: "**Checking layout**\n\nAlign `code` with surrounding 中文 text.",
                            phases: Some(phases),
                            open,
                            width,
                            id,
                        };
                        if draw_reasoning_node(ui, &node, Palette::light(), Language::English, &mut icons, None) {
                            open = !open;
                        }
                        assert!(ui.min_rect().right() <= width + 0.01);
                    },
                );
                let shown = |s: &str| {
                    output
                        .shapes
                        .iter()
                        .any(|shape| matches!(&shape.shape, egui::Shape::Text(t) if t.galley.text() == s))
                };
                assert!(shown(label), "{label}");
                assert_eq!(
                    shown("Checking layout\n\nAlign `code` with surrounding 中文 text."),
                    was_open
                );
                assert_eq!(open, was_open ^ click);
                output.drop_without_applying_deltas();
            }
        }
    }

    #[test]
    fn live_and_saved_phase_counts_agree_and_legacy_summaries_still_open_for_find() {
        let mut live = LiveTurn::default();
        for (text, phases) in [("**One**", 1), ("\n\nDetails", 1), ("\n\n**Two**", 2)] {
            live.apply(AgentEvent::ReasoningSummaryDelta {
                text: text.into(),
                phases,
            });
            assert_eq!(live.summary_phases, phases);
        }
        assert_eq!(live.nodes, [LiveNode::Summary]);
        let mut parser = JournalParser::default();
        let mut delta = JournalDelta::default();
        parser.event(
            JournalEvent::Reasoning {
                text: live.reasoning_summary.clone(),
                summary: true,
                phases: Some(2),
                ts: 1.0,
            },
            &mut delta,
        );
        parser.event(
            serde_json::from_value(
                serde_json::json!({"kind":"reasoning", "text":"First\n\nSecond", "summary":true,"ts":2.0}),
            )
            .unwrap(),
            &mut delta,
        );
        assert!(
            delta
                .appended
                .iter()
                .all(|item| matches!(item, ConvItem::Reasoning { phases: Some(2), .. }))
        );
        let mut state = ConversationUiState::default();
        reveal_find_target(&delta.appended, 1, &mut state);
        assert!(state.open_reasoning.contains(&1) && !state.open_reasoning.contains(&0));
        live.apply(AgentEvent::TurnStarted {
            model_call: 2,
            journal_bytes: None,
        });
        assert_eq!(live.summary_phases, 0);
    }

    #[test]
    fn opening_a_streaming_summary_leaves_raw_reasoning_folded_as_new_phases_arrive() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut state = ConversationUiState {
            live_work_open: true,
            ..Default::default()
        };
        let mut live = LiveTurn::default();
        live.apply(AgentEvent::ReasoningDelta { text: "raw".into() });
        live.apply(AgentEvent::ReasoningSummaryDelta {
            text: "**First stage**".into(),
            phases: 1,
        });
        let draw = |state: &mut ConversationUiState, live: &LiveTurn, events| {
            render_find_frame(
                &ctx,
                &[],
                state,
                FindFrame::new(520.0, 0.0, 40.0),
                Some(live),
                events,
                None,
            )
            .2
        };
        let shapes = draw(&mut state, &live, vec![]);
        let pos = text_shape_rect(&shapes, "Reasoning · First stage").center();
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            &mut state,
            &live,
            vec![egui::Event::PointerMoved(pos), press(true), press(false)],
        );
        assert!(state.live_summary_open && !state.live_reasoning_open);
        live.apply(AgentEvent::ReasoningSummaryDelta {
            text: "\n\nSecond stage".into(),
            phases: 2,
        });
        let shapes = draw(&mut state, &live, vec![]);
        let note = shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(s) if s.galley.text() == "First stage\n\nSecond stage" => Some(&s.galley),
                _ => None,
            })
            .expect("one contiguous, selectable summary");
        assert_eq!(note.rows.len(), 3);
        assert_eq!(note.rows[1].size.y, 6.0);
        assert!(note.rows[2].pos.y > note.rows[0].rect().bottom());
        assert!(text_shape_rect(&shapes, "Reasoning · raw").is_positive());
    }

    #[test]
    fn bh_recovery_notes_paint_the_same_amber_dot_and_text_live_and_from_history() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut parser = JournalParser::default();
        let mut delta = JournalDelta::default();
        parser.event(event_user("request"), &mut delta);
        parser.event(
            JournalEvent::Note {
                text: "the API rejected the edited transcript; restored".into(),
                ts: 2.0,
            },
            &mut delta,
        );
        let mut live = LiveTurn::default();
        live.apply(AgentEvent::Notice {
            text: "[harness] Error: fixture".into(),
        });
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &delta.appended,
            &mut ConversationUiState {
                live_work_open: true,
                ..Default::default()
            },
            FindFrame::new(650.0, 0.0, 50.0),
            Some(&live),
            vec![],
            None,
        );
        let palette = test_log_style().palette;
        let amber = palette.amber;
        let notes = shapes
            .iter()
            .filter(|s| {
                matches!(&s.shape, egui::Shape::Text(t) if t.galley.text().starts_with("[BH]")
                && t.galley.job.sections[0].format.color == amber)
            })
            .count();
        let dots = shapes
            .iter()
            .filter(|s| matches!(&s.shape, egui::Shape::Circle(c) if c.stroke.color == amber))
            .count();
        assert_eq!((notes, dots), (2, 2));
        assert_eq!(note_color("[BH] Turn 2", palette), palette.soft);
    }

    #[test]
    fn rich_markdown_rows_keep_subpixel_positions_after_skipping_and_scrolling() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let snippets = [
            "## Heading\n\nSome **bold** and `inline code` 中文 and `更多代码` with a [link](https://example.com).",
            "- list one\n- list two\n\n> quoted text",
            "```rust\nlet value = 123;\nprintln!(value);\n```",
            "| Name | Value |\n|---|---|\n| one | two |\n| three | four |",
        ];
        let items: Vec<_> = (0..2001)
            .map(|index| ConvItem::Assistant {
                text: snippets[index % snippets.len()].repeat(2),
                ts: index as f64,
                final_reply: true,
                decode_tps: None,
            })
            .collect();
        let mut state = ConversationUiState::default();
        let cold = render_frame(&ctx, &items, &mut state, 377.25, 0.0, None);
        let positions = state.item_tops.clone();
        let warm = render_frame(&ctx, &items, &mut state, 377.25, 0.0, None);
        assert!((cold - warm).abs() < 1.0);
        assert_eq!(positions, state.item_tops);
        let target = 1800;
        let offset = -positions[target].unwrap();
        render_frame(&ctx, &items, &mut state, 377.25, offset, None);
        assert!(state.item_top(target).unwrap().abs() < 1.0);
        assert!(state.layout.measured < 10);
    }

    #[test]
    fn live_text_and_retry_reset_preserve_persisted_layout_and_find_targets() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut items = work_history(100);
        items.push(tool("trailing", 5.0, None));
        let mut state = ConversationUiState::default();
        let mut live = LiveTurn::default();
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, Some(&live));
        assert!(!state.live_work_open);
        state.live_work_open = true;
        state.open_tools.insert(Symbol::Live(0));
        live.apply(AgentEvent::TurnStarted {
            model_call: 2,
            journal_bytes: None,
        });
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, Some(&live));
        assert!(state.live_work_open, "manual expansion lasts across calls");
        assert!(!state.open_tools.contains(&Symbol::Live(0)));
        let positions = state.item_tops.clone();
        assert!(positions.last().unwrap().is_some());
        live.apply(AgentEvent::TextDelta {
            text: "A live **reply**".repeat(20),
        });
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, Some(&live));
        assert_eq!(positions[..items.len() - 1], state.item_tops[..items.len() - 1]);
        assert!(state.item_tops.last().unwrap().is_some());
        assert!(!state.live_work_open);
        live.apply(AgentEvent::Retrying {
            started_at: Instant::now(),
            retry: 2,
            delay_ms: 1000,
            message: "retry".into(),
        });
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, Some(&live));
        assert_eq!(positions[..items.len() - 1], state.item_tops[..items.len() - 1]);
        assert!(state.item_tops.last().unwrap().is_some());
        assert!(!state.live_work_open, "a retry cannot reopen Working");
        assert!(live.assistant_text.is_empty());
    }

    #[test]
    fn a_pre_cancelled_journal_read_stops_before_blocks_and_commits_nothing() {
        use barehand_core::cancel::CancelToken;
        let path = cursor_path("cancelled-read");
        let mut source = Vec::new();
        for turn in 0..4_000 {
            source.extend(journal_line(&event_user(&format!(
                "prompt {turn} with some extra text bytes"
            ))));
            source.extend(journal_line(&event_assistant(
                "a reply long enough to cross many 64 KiB blocks",
            )));
        }
        std::fs::write(&path, &source).unwrap();

        // 1. A pre-cancelled fresh read returns Interrupted and commits nothing at all.
        let token = CancelToken::new();
        token.cancel();
        let mut fresh = JournalCursor::default();
        let error = fresh
            .refresh_cancellable(&path, &token, None)
            .expect_err("pre-cancelled read is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(fresh.source_len(), 0);
        assert_eq!(fresh.last_read, 0);

        // 2. A cursor that already committed a snapshot keeps it untouched on a cancelled append read.
        let mut cursor = JournalCursor::default();
        let first = cursor.refresh(&path).unwrap();
        assert!(!first.appended.is_empty());
        let committed_bytes = cursor.source_len();
        let committed_rows = cursor.parser.rows;
        append_bytes(
            &path,
            &journal_line(&event_assistant("tail appended after the committed snapshot")),
        );
        let error = cursor
            .refresh_cancellable(&path, &token, None)
            .expect_err("cancelled append read is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(cursor.source_len(), committed_bytes, "partial tail must not commit");
        assert_eq!(cursor.parser.rows, committed_rows);

        // 3. An uncancelled token still reads normally, and `refresh` delegates cleanly.
        cursor.refresh(&path).unwrap();
        assert!(cursor.source_len() > committed_bytes);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_turn_on_a_full_history_reads_a_tail_and_schemes_without_rescanning() {
        let path = cursor_path("measure");
        let mut source = Vec::new();
        for turn in 0..20_001 {
            for event in [
                event_user(&turn.to_string()),
                call(&turn.to_string()),
                result_event(&turn.to_string(), "output"),
                event_assistant("answer"),
                event_end(),
            ] {
                source.extend(journal_line(&event));
            }
        }
        std::fs::write(&path, &source).unwrap();
        let mut cursor = JournalCursor::default();
        let first = cursor.refresh(&path).unwrap();
        let mut items = Vec::new();
        first.apply(&mut items);
        // One more full turn: three events, two new rows, one late result.
        let mut bytes = Vec::new();
        for event in [result_event("pending", "late"), event_user("next"), call("pending")] {
            bytes.extend(journal_line(&event));
        }
        append_bytes(&path, &bytes);
        let delta = cursor.refresh(&path).unwrap();
        let read = cursor.last_read;
        assert!(cursor.pending.capacity() <= VERIFY_BLOCK);
        delta.apply(&mut items);
        assert!(read < 5 * VERIFY_BLOCK + bytes.len(), "an append reads a tail");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn append_verification_reads_a_tail_not_the_whole_journal() {
        let path = cursor_path("verify");
        let mut source = Vec::new();
        for turn in 0..4_000 {
            source.extend(journal_line(&event_user(&turn.to_string())));
        }
        std::fs::write(&path, &source).unwrap();
        let mut cursor = JournalCursor::default();
        cursor.refresh(&path).unwrap();
        // A cold load reads the whole file anyway; what matters is that appends stop doing so.
        assert_eq!(cursor.verified, 0);
        for turn in 4_000..4_010 {
            append_bytes(&path, &journal_line(&event_user(&turn.to_string())));
            let delta = cursor.refresh(&path).unwrap();
            assert!(!delta.reset);
            assert_eq!(delta.appended.len(), 1);
            assert!(
                cursor.verified <= 3 * VERIFY_BLOCK,
                "an append re-reads {} of {} bytes",
                cursor.verified,
                cursor.source_len()
            );
        }
        // A block outside the re-checked tail is still covered by its digest on a full reload:
        // rewriting bytes there changes the file and must still be noticed once it is re-read.
        std::fs::write(&path, &source).unwrap();
        assert!(cursor.refresh(&path).unwrap().reset, "a shorter journal resets");
        std::fs::remove_file(&path).unwrap();
    }

    fn journal_line(event: &JournalEvent) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(event).unwrap();
        bytes.push(b'\n');
        bytes
    }

    fn cursor_path(name: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("barehand-cursor-{name}-{}-{nonce}.jsonl", std::process::id()))
    }

    fn append_bytes(path: &Path, bytes: &[u8]) {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn call(id: &str) -> JournalEvent {
        JournalEvent::ToolCall {
            id: id.into(),
            tool: "shell".into(),
            args: Value::Null,
            ts: 1.0,
        }
    }

    fn result_event(id: &str, text: &str) -> JournalEvent {
        JournalEvent::ToolResult {
            sleep_end: None,
            id: id.into(),
            tool: "shell".into(),
            exit_code: Some(0),
            killed: false,
            duration_s: 1.0,
            chars: text.len(),
            output_path: None,
            result: text.into(),
            ts: 2.0,
        }
    }

    #[test]
    fn incremental_twenty_thousand_turns_append_patches_without_old_payload_copies() {
        let path = cursor_path("20k");
        let mut source = Vec::new();
        for turn in 0..20_001 {
            for event in [
                event_user(&turn.to_string()),
                call(&turn.to_string()),
                result_event(&turn.to_string(), "old output"),
                event_assistant("answer"),
                event_end(),
            ] {
                source.extend(journal_line(&event));
            }
        }
        // A call whose result arrives in a later batch (and another duplicate call id).
        source.extend(journal_line(&call("pending")));
        std::fs::write(&path, &source).unwrap();
        let mut cursor = JournalCursor::default();
        let first = cursor.refresh(&path).unwrap();
        assert!(first.reset);
        assert_eq!(first.appended.len(), 60_004);
        let mut items = Vec::new();
        first.apply(&mut items);
        let old_text = match &items[0] {
            ConvItem::User { text, .. } => text.as_ptr(),
            _ => unreachable!(),
        };
        for batch in 0..64 {
            let before = items.len();
            let mut bytes = Vec::new();
            let mut user = event_user("queued");
            if let JournalEvent::User { queued, .. } = &mut user {
                *queued = true;
            }
            for event in [
                result_event("pending", &batch.to_string()),
                user,
                call("pending"),
                event_assistant("new answer"),
                event_end(),
            ] {
                bytes.extend(journal_line(&event));
            }
            append_bytes(&path, &bytes);
            let delta = cursor.refresh(&path).unwrap();
            assert!(!delta.reset);
            assert_eq!(delta.base_len, before);
            assert_eq!(delta.appended.len(), 3, "only appended events produce rows");
            assert_eq!(delta.edits.len(), 1, "old tool is patched, not rebuilt");
            assert_eq!(delta.users, 20_002 + batch);
            delta.apply(&mut items);
            assert!(
                matches!(&items[if batch == 0 { before - 1 } else { before - 2 }], ConvItem::Tool { result: Some(info), .. }
                if info.result == batch.to_string())
            );
            assert!(matches!(&items[before], ConvItem::User { queued: true, user_index, .. }
                if *user_index == 20_001 + batch));
            assert!(matches!(
                &items[before + 2],
                ConvItem::Assistant { final_reply: true, .. }
            ));
            assert!(matches!(&items[1], ConvItem::Tool { result: Some(info), .. } if info.result == "old output"));
        }
        assert_eq!(
            old_text,
            match &items[0] {
                ConvItem::User { text, .. } => text.as_ptr(),
                _ => unreachable!(),
            }
        );
        let unchanged = cursor.refresh(&path).unwrap();
        assert!(!unchanged.changed());
        assert!(unchanged.appended.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn incremental_batches_share_the_journal_decoder_and_keep_card_ids_distinct() {
        let path = cursor_path("batches");
        let mut cursor = JournalCursor::default();
        let mut items = Vec::new();
        for name in ["one", "two", "one"] {
            let mut writer = barehand_core::journal::Journal::open(&path).unwrap();
            writer.append_batch(&[call(name), result_event(name, "ok")]).unwrap();
            drop(writer);
            cursor.refresh(&path).unwrap().apply(&mut items);
        }
        assert_eq!(items.len(), 3);
        for (index, item) in items.iter().enumerate() {
            assert!(matches!(item, ConvItem::Tool { id, result: Some(info), .. }
                if *id == Symbol::History(index) && info.result == "ok"));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn short_rewrites_and_partial_last_blocks_are_verified_even_on_growth() {
        let path = cursor_path("rewrite-tail");
        for pad in [0, VERIFY_BLOCK * 6] {
            let mut cursor = JournalCursor::default();
            let mut bytes = vec![b'\n'; pad];
            bytes.extend(journal_line(&event_user("old")));
            std::fs::write(&path, &bytes).unwrap();
            cursor.refresh(&path).unwrap();
            bytes.truncate(pad);
            bytes.extend(journal_line(&event_user("new")));
            bytes.extend(journal_line(&event_assistant("answer")));
            std::fs::write(&path, bytes).unwrap();
            let delta = cursor.refresh(&path).unwrap();
            assert!(delta.reset);
            assert!(matches!(&delta.appended[0], ConvItem::User { text, .. } if text == "new"));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn decode_is_weighted_across_calls_until_a_final_reply_even_across_batches() {
        let path = cursor_path("decode");
        let step = |tokens, decode_s| {
            journal_line(&JournalEvent::Step {
                model: None,
                input_tokens: None,
                cached_tokens: None,
                output_tokens: Some(tokens),
                decode_s,
            })
        };
        let mut cursor = JournalCursor::default();
        let mut items = Vec::new();
        std::fs::write(&path, step(10, 1.0)).unwrap();
        append_bytes(&path, &journal_line(&event_assistant("working")));
        append_bytes(
            &path,
            &journal_line(&JournalEvent::TurnEnd {
                status: "interrupted".into(),
                summary: String::new(),
                ts: 4.0,
            }),
        );
        cursor.refresh(&path).unwrap().apply(&mut items);
        append_bytes(&path, &step(1000, 0.0));
        append_bytes(&path, &step(90, 3.0));
        append_bytes(&path, &journal_line(&event_assistant("first")));
        cursor.refresh(&path).unwrap().apply(&mut items);
        append_bytes(&path, &journal_line(&event_end()));
        append_bytes(&path, &step(12, 0.5));
        append_bytes(&path, &journal_line(&event_assistant("second")));
        append_bytes(&path, &journal_line(&event_end()));
        cursor.refresh(&path).unwrap().apply(&mut items);
        for read in [items, JournalCursor::default().refresh(&path).unwrap().appended] {
            let rates: Vec<_> = read
                .iter()
                .filter_map(|row| match row {
                    ConvItem::Assistant {
                        final_reply: true,
                        decode_tps,
                        ..
                    } => *decode_tps,
                    _ => None,
                })
                .collect();
            assert_eq!(rates, [DecodeRate::Measured(25.0), DecodeRate::Measured(24.0)]);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn legacy_decode_uses_the_whole_turn_even_when_the_final_edit_arrives_later() {
        let path = cursor_path("legacy-decode");
        std::fs::write(
            &path,
            br#"{"kind":"user","text":"failed","ts":1}
{"kind":"step","output_tokens":100,"decode_s":1}
{"kind":"turn_end","status":"error","ts":4}
{"kind":"user","text":"ask","ts":10}
{"kind":"step","output_tokens":30,"decode_s":0.00001437}
{"kind":"assistant","text":"working","ts":12}
{"kind":"user","text":"more","queued":true,"ts":15}
{"kind":"note","text":"tool finished","ts":18}
{"kind":"step","output_tokens":50}
{"kind":"assistant","text":"done","ts":19}
"#,
        )
        .unwrap();
        let mut cursor = JournalCursor::default();
        let mut items = Vec::new();
        cursor.refresh(&path).unwrap().apply(&mut items);
        append_bytes(
            &path,
            br#"{"kind":"turn_end","status":"replied","summary":"","ts":20}
{"kind":"user","text":"again","ts":30}
{"kind":"assistant","text":"no usage","ts":31}
{"kind":"turn_end","status":"replied","summary":"","ts":32}
"#,
        );
        cursor.refresh(&path).unwrap().apply(&mut items);
        for read in [items, JournalCursor::default().refresh(&path).unwrap().appended] {
            let rates: Vec<_> = read
                .iter()
                .filter_map(|row| match row {
                    ConvItem::Assistant { decode_tps, .. } => Some(*decode_tps),
                    _ => None,
                })
                .collect();
            assert_eq!(rates, [None, Some(DecodeRate::Estimated(8.0)), None]);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn decode_rejects_missing_or_backwards_wall_clocks_and_prefers_measured_pairs() {
        let mut totals = DecodeTotals::default();
        totals.add(0, 2.0);
        totals.add(40, 0.0);
        for start in [0.0, 20.0, 30.0, f64::NAN] {
            assert_eq!(totals.tps(start, 20.0), None);
        }
        assert_eq!(totals.tps(10.0, 20.0), Some(DecodeRate::Estimated(4.0)));
        totals.add(80, 2.0);
        assert_eq!(totals.tps(10.0, 20.0), Some(DecodeRate::Measured(40.0)));
    }

    #[test]
    fn incremental_torn_utf8_lines_and_late_final_reply_are_committed_once() {
        let path = cursor_path("torn");
        let bytes = journal_line(&event_user("你好"));
        let split = bytes.iter().position(|byte| *byte >= 128).unwrap() + 1;
        std::fs::write(&path, &bytes[..split]).unwrap();
        let mut cursor = JournalCursor::default();
        let mut items = Vec::new();
        cursor.refresh(&path).unwrap().apply(&mut items);
        assert!(items.is_empty());
        append_bytes(&path, &bytes[split..]);
        cursor.refresh(&path).unwrap().apply(&mut items);
        assert_eq!(items.len(), 1);
        append_bytes(&path, b"broken\n\xff\n{\"kind\":");
        assert!(!cursor.refresh(&path).unwrap().changed());
        let mut tail = b"\n".to_vec();
        tail.extend(journal_line(&event_assistant("final")));
        append_bytes(&path, &tail);
        cursor.refresh(&path).unwrap().apply(&mut items);
        assert!(matches!(&items[1], ConvItem::Assistant { final_reply: false, .. }));
        append_bytes(&path, &journal_line(&event_end()));
        let delta = cursor.refresh(&path).unwrap();
        assert_eq!(delta.edits.len(), 1);
        assert!(delta.appended.is_empty());
        delta.apply(&mut items);
        assert!(matches!(&items[1], ConvItem::Assistant { final_reply: true, .. }));
        assert!(!cursor.refresh(&path).unwrap().changed());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn incremental_rewrites_truncation_replacement_and_missing_reset_all_parser_state() {
        let path = cursor_path("rewrite");
        let mut original = journal_line(&event_user("old"));
        original.extend(journal_line(&call("duplicate")));
        original.extend(journal_line(&call("duplicate")));
        original.extend(journal_line(&event_assistant("old answer")));
        std::fs::write(&path, &original).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let mut cursor = JournalCursor::default();
        let mut items = Vec::new();
        cursor.refresh(&path).unwrap().apply(&mut items);
        let identical = cursor_path("identical");
        let old_id = cursor.file_id;
        std::fs::write(&identical, &original).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&identical, &path).unwrap();
        let identical_delta = cursor.refresh(&path).unwrap();
        assert!(identical_delta.reset);
        assert_ne!(old_id, cursor.file_id);
        identical_delta.apply(&mut items);
        append_bytes(&path, &journal_line(&result_event("duplicate", "latest only")));
        cursor.refresh(&path).unwrap().apply(&mut items);
        assert!(matches!(&items[1], ConvItem::Tool { result: None, .. }));
        assert!(matches!(&items[2], ConvItem::Tool { result: Some(info), .. } if info.result == "latest only"));
        // An equal-length rewrite must be caught by content, not by metadata. The bytes rewritten
        // here sit several blocks before the tail that is re-read every refresh, so this is exactly
        // the case block digests exist for: the block is only re-read when the file grows past it.
        let mut original = journal_line(&event_user(&"pad ".repeat(40_000)));
        original.extend(journal_line(&event_assistant("old answer")));
        original.extend(journal_line(&result_event("duplicate", "settled")));
        std::fs::write(&path, &original).unwrap();
        cursor.refresh(&path).unwrap().apply(&mut items);
        // Rewrite the first user byte: that block is far outside the tail re-read every refresh.
        let mut rewritten = original.clone();
        let offset = rewritten.windows(4).position(|bytes| bytes == b"pad ").unwrap();
        rewritten[offset..offset + 3].copy_from_slice(b"new");
        // Equal length AND equal modified time: no metadata-only fast path is allowed.
        std::fs::write(&path, &original).unwrap();
        cursor.refresh(&path).unwrap().apply(&mut items);
        std::fs::write(&path, &rewritten).unwrap();
        assert_eq!(rewritten.len(), original.len());
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let delta = cursor.refresh(&path).unwrap();
        assert!(delta.reset);
        delta.apply(&mut items);
        assert!(matches!(&items[0], ConvItem::User { text, user_index: 0, .. } if text.starts_with("new")));
        // A longer rewrite is not an append either.
        rewritten[0] = b' ';
        rewritten.extend(journal_line(&result_event("orphan", "orphan result")));
        std::fs::write(&path, &rewritten).unwrap();
        assert!(cursor.refresh(&path).unwrap().reset);
        std::fs::write(&path, journal_line(&event_user("rewound"))).unwrap();
        let delta = cursor.refresh(&path).unwrap();
        assert!(delta.reset);
        delta.apply(&mut items);
        assert_eq!(items.len(), 1);
        assert!(cursor.pending.capacity() < 4096);
        let replacement = cursor_path("replacement");
        std::fs::write(
            &replacement,
            journal_line(&result_event("duplicate", "not an old call")),
        )
        .unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let delta = cursor.refresh(&path).unwrap();
        assert!(delta.reset);
        delta.apply(&mut items);
        assert_eq!(items.len(), 1);
        assert!(
            matches!(&items[0], ConvItem::Tool { args: Value::Null, result: Some(info), .. }
            if info.result == "not an old call")
        );
        std::fs::remove_file(&path).unwrap();
        cursor.refresh(&path).unwrap().apply(&mut items);
        assert!(items.is_empty());
    }

    #[test]
    fn expanded_reasoning_and_summaries_share_the_log_image_menu_and_preview() {
        let fixture = crate::test_support::TempSession::new();
        let folder = &fixture.files.dir;
        let images_dir = fixture.files.images();
        image::RgbaImage::from_pixel(97, 23, image::Rgba([55, 44, 33, 255]))
            .save(folder.join("fig #.png"))
            .unwrap();
        let text = "**Plot**\n\n![図](fig%20%23.png?rev=1)";
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        for streaming in [false, true] {
            let mut state = ConversationUiState {
                live_work_open: true,
                live_summary_open: true,
                live_reasoning_open: true,
                ..Default::default()
            };
            let mut items = Vec::new();
            let mut live = LiveTurn::default();
            if streaming {
                // Expanding a disclosure happens after the call has reached the log.
                state.pacing_call = Some(live.identity());
                live.apply(AgentEvent::ReasoningDelta { text: text.into() });
                live.apply(AgentEvent::ReasoningSummaryDelta {
                    text: text.into(),
                    phases: 1,
                });
            } else {
                for phases in [None, Some(1)] {
                    items.push(ConvItem::Reasoning {
                        text: text.into(),
                        phases,
                        ts: 2.0,
                    });
                }
                for i in 0..items.len() {
                    reveal_find_target(&items, i, &mut state);
                }
            }
            let mut images = AttachmentImages::default();
            let mut icons = IconCache::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut anchor = None;
            loop {
                let mut menu = None;
                let mut frame = ctx.run_ui(egui::RawInput::default(), |ui| {
                    menu = render(
                        ui,
                        LogView {
                            items: &items,
                            live: streaming.then_some(&live),
                            width: 500.0,
                            menu_anchor: anchor,
                            style: test_log_style(),
                            base_id: Id::unique("reasoning-media"),
                            images_dir: &images_dir,
                            link_base: Some(folder),
                            find: None,
                        },
                        &mut state,
                        &mut icons,
                        &mut images,
                    )
                    .menu;
                });
                frame.textures_delta.clear();
                if anchor.is_some() {
                    assert_eq!(menu.unwrap().heading.as_deref(), Some("Image"));
                    break;
                }
                let mut pictures = frame.shapes.iter().filter_map(|shape| match &shape.shape {
                    egui::Shape::Mesh(m) if m.calc_bounds().size() == Vec2::new(97.0, 23.0) => {
                        Some(m.calc_bounds().center())
                    }
                    _ => None,
                });
                // The worker can finish between the two lookups in one frame.
                // Hit-test only once both the reasoning and summary show their image.
                if let (Some(pos), Some(_)) = (pictures.next(), pictures.next()) {
                    anchor = Some(pos);
                }
                assert!(std::time::Instant::now() < deadline, "streaming={streaming}");
                std::thread::yield_now();
            }
        }
    }

    #[test]
    fn streamed_and_replayed_images_use_the_same_reply_not_the_same_source_path() {
        let root = crate::test_support::temp_dir("inline-reply");
        let session = root.join("sessions").join("test");
        let images_dir = session.join("images");
        std::fs::create_dir_all(&images_dir).unwrap();
        let source = root.join("chart.png");
        let write_image = |width| {
            image::RgbaImage::from_pixel(width, 24, image::Rgba([1, 10, 80, 255]))
                .save(&source)
                .unwrap()
        };
        write_image(100);
        let text = "![Chart](chart.png)\n\n`![example](example.png)`\n\n![remote](https://example.invalid/a.png)";
        std::fs::copy(&source, root.join("example.png")).unwrap();
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut icons = IconCache::default();
        let mut images = AttachmentImages::default();
        let mut state = ConversationUiState::default();
        let mut render_widths = |items: &[ConvItem], live: Option<&LiveTurn>, cold: bool, expected: &[u32]| {
            if cold {
                images.clear();
                state = ConversationUiState::default();
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let mut frame = ctx.run_ui(egui::RawInput::default(), |ui| {
                    render(
                        ui,
                        LogView {
                            items,
                            live,
                            width: 500.0,
                            menu_anchor: None,
                            style: test_log_style(),
                            base_id: Id::unique("inline-reply"),
                            images_dir: &images_dir,
                            link_base: Some(&root),
                            find: None,
                        },
                        &mut state,
                        &mut icons,
                        &mut images,
                    );
                });
                frame.textures_delta.clear();
                let widths = frame
                    .shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::Shape::Mesh(m) if m.calc_bounds().height() == 24.0 => {
                            Some(m.calc_bounds().width() as u32)
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                if widths == expected {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "expected {expected:?}, got {widths:?}"
                );
                std::thread::yield_now();
            }
        };
        let mut history = vec![text_user("chart", 0)];
        let live = LiveTurn {
            assistant_text: text.into(),
            model_call: 3,
            ..Default::default()
        };
        render_widths(&history, Some(&live), false, &[100]);
        std::fs::remove_file(&source).unwrap();
        history.push(ConvItem::Assistant {
            text: text.into(),
            ts: 2.0,
            final_reply: true,
            decode_tps: None,
        });
        render_widths(&history, None, true, &[100]);
        write_image(60);
        history.push(text_user("again", 1));
        history.push(ConvItem::Assistant {
            text: text.into(),
            ts: 4.0,
            final_reply: true,
            decode_tps: None,
        });
        render_widths(&history, None, false, &[100, 60]);
        std::fs::remove_file(&source).unwrap();
        render_widths(&history, None, true, &[100, 60]);
        assert_eq!(std::fs::read_dir(session.join("reply-thumbnails")).unwrap().count(), 2);
        assert_eq!(std::fs::read_dir(images_dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn streaming_journal_loading_keeps_tool_pairing_final_flags_and_user_indices() {
        use std::io::{BufWriter, Write};
        let fixture = crate::test_support::TempSession::new();
        let journal = fixture.files.journal();
        let mut file = BufWriter::new(std::fs::File::create(&journal).unwrap());
        for turn in 0..20_001 {
            let id = turn.to_string();
            let events = [
                event_user(&id),
                JournalEvent::ToolCall {
                    id: id.clone(),
                    tool: id.clone(),
                    args: Value::Null,
                    ts: 1.0,
                },
                JournalEvent::ToolResult {
                    sleep_end: None,
                    id: id.clone(),
                    tool: id.clone(),
                    exit_code: Some(0),
                    killed: false,
                    duration_s: 1.0,
                    chars: 1,
                    output_path: None,
                    result: id.clone(),
                    ts: 2.0,
                },
                event_assistant(&id),
                event_end(),
            ];
            for event in events {
                serde_json::to_writer(&mut file, &event).unwrap();
                file.write_all(b"\n").unwrap();
            }
        }
        file.write_all(b"broken line\n\xff\n").unwrap();
        serde_json::to_writer(&mut file, &event_user("last")).unwrap();
        file.write_all(b"\n{\"kind\":").unwrap();
        file.flush().unwrap();
        drop(file);
        let mut items = Vec::new();
        JournalCursor::default().refresh(&journal).unwrap().apply(&mut items);
        assert_eq!(items.len(), 20_001 * 3 + 1);
        assert!(matches!(&items[1], ConvItem::Tool { result: Some(result), .. } if result.exit_code == Some(0)));
        assert!(matches!(&items[2], ConvItem::Assistant { final_reply: true, .. }));
        assert!(matches!(items.last(), Some(ConvItem::User { user_index: 20_001, .. })));
    }

    #[test]
    fn branch_menu_counts_folded_and_skipped_replies() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let items = work_history(50);
        let mut state = ConversationUiState::default();
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        let target = 49 * 4 + 3;
        let offset = -state.item_tops[target].unwrap();
        render_frame(&ctx, &items, &mut state, 500.0, offset, None);
        let point = Pos2::new(200.0, state.item_top(target).unwrap() + 10.0);
        let event = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: Default::default(),
        };
        render_input_frame(
            &ctx,
            &items,
            &mut state,
            500.0,
            offset,
            None,
            vec![egui::Event::PointerMoved(point), event(true)],
        );
        let (_, menu) = render_with_menu(&ctx, &items, &mut state, 500.0, offset, None, vec![event(false)]);
        let menu = menu.unwrap();
        let branch = menu
            .rows
            .iter()
            .find_map(|row| match row {
                super::super::context_menu::ContextRow::Item(item) => match &item.action {
                    Some(ContextAction::Branch(request)) => Some(request),
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        assert_eq!(branch.assistant, 100);
    }

    #[test]
    fn pointer_selection_keeps_unrelated_history_virtualized() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let items: Vec<_> = (0..100)
            .map(|index| text_user(&8.to_string().repeat(30), index))
            .collect();
        let mut state = ConversationUiState::default();
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        let point = Pos2::new(25.0, state.item_tops[0].unwrap() + 22.0);
        let press = egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        };
        render_input_frame(
            &ctx,
            &items,
            &mut state,
            500.0,
            0.0,
            None,
            vec![egui::Event::PointerMoved(point), press],
        );
        assert!(state.layout.skipped > 80 && state.layout.measured < 20);
        let end = point + Vec2::new(120.0, 0.0);
        render_input_frame(
            &ctx,
            &items,
            &mut state,
            500.0,
            0.0,
            None,
            vec![egui::Event::PointerMoved(end)],
        );
        let release = egui::Event::PointerButton {
            pos: end,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        };
        render_input_frame(&ctx, &items, &mut state, 500.0, 0.0, None, vec![release]);
        assert!(
            ctx.plugin::<egui::text_selection::LabelSelectionState>()
                .lock()
                .has_selection()
        );
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        assert!(state.layout.skipped > 80 && state.layout.measured < 20);
    }

    #[test]
    fn folded_work_find_positions_survive_viewport_skipping() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let items = work_history(20_001);
        let mut state = ConversationUiState::default();
        let cold = render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        let positions = state.item_tops.clone();
        let warm = render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        assert_eq!(positions, state.item_tops);
        assert!((cold - warm).abs() < 1.0);
        assert!(state.layout.measured < 30);
        assert_eq!(state.item_tops[1], state.item_tops[2]);
        let turn = &folded_turns(&items)[15_000];
        let offset = -positions[turn.start].unwrap();
        state.open_work.insert(turn.turn_key());
        render_frame(&ctx, &items, &mut state, 500.0, offset, None);
        assert!(state.item_tops[turn.start].unwrap() > 0.0);
        assert!(state.item_tops[turn.start + 1] > state.item_tops[turn.start]);
        state.open_work.clear();
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        // Closing offscreen must not cut the animation short. Once settled, the original
        // anchor positions must be restored exactly.
        assert!(state.item_tops[turn.end] > positions[turn.end]);
        barehand_ui::motion::set_enabled(&ctx, false);
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        assert_eq!(positions, state.item_tops);
    }

    #[test]
    fn viewport_measurements_refresh_for_edits_width_changes_and_rewind() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut items: Vec<_> = (0..100).map(|index| text_user(&index.to_string(), index)).collect();
        let mut state = ConversationUiState::default();
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        let old_top = state.item_tops[99].unwrap();
        let old_fingerprint = state.layout.rows[98].unwrap().fingerprint;
        if let ConvItem::User { text, .. } = &mut items[98] {
            *text = 8.to_string().repeat(500);
        }
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        assert_ne!(state.layout.rows[98].unwrap().fingerprint, old_fingerprint);
        assert!(state.item_tops[99].unwrap() > old_top);
        let edited_top = state.item_tops[99].unwrap();
        render_frame(&ctx, &items, &mut state, 250.0, 0.0, None);
        assert_eq!(state.layout.measured, items.len());
        assert!(state.item_tops[99].unwrap() > edited_top);
        items.truncate(10);
        render_frame(&ctx, &items, &mut state, 250.0, 0.0, None);
        assert_eq!(state.layout.rows.len(), 10);
        assert_eq!(state.item_tops.len(), 10);
        items.push(text_user(&9.to_string().repeat(500), 10));
        render_frame(&ctx, &items, &mut state, 250.0, 0.0, None);
        assert_eq!(state.layout.rows.len(), 11);
        assert!(state.layout.rows[10].is_some());
    }

    #[test]
    fn page_seeks_match_full_layout_across_folds_reflows_and_a_dynamic_tail() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut items = work_history(135);
        let mut state = ConversationUiState::default();
        for (rev, width) in [(1, 500.0), (2, 319.0), (3, 500.0)] {
            match rev {
                2 => items.push(ConvItem::Reasoning {
                    text: "new tail".into(),
                    phases: None,
                    ts: 5.0,
                }),
                3 => items.truncate(110 * 4),
                _ => (),
            }
            let mut reference = ConversationUiState::default();
            let height = render_frame(&ctx, &items, &mut reference, width, 0.0, None);
            state.note_items_revision(rev);
            render_frame(&ctx, &items, &mut state, width, 0.0, None);
            assert!(state.layout.pages.len() > 3);
            for target in [0, 83, 84, 85, 169, items.len() - 1] {
                let origin = 12.0 - reference.item_tops[target].unwrap();
                state.note_items_revision(rev);
                let got = render_frame(&ctx, &items, &mut state, width, origin, None);
                assert!((got - height).abs() < 1.0, "{rev} {target}: {got} vs {height}");
                assert!(state.layout.visited < 3 * PAGE_ROWS, "{}", state.layout.visited);
                for (a, b) in state.item_tops.iter().zip(&reference.item_tops) {
                    assert!((a.unwrap() - b.unwrap()).abs() < 1.0, "{rev} {target}: {a:?} vs {b:?}");
                }
            }
            let key = folded_turns(&items).pop().unwrap().turn_key();
            state.toggle_work(key);
            state.note_items_revision(rev);
            let expanded = render_frame(&ctx, &items, &mut state, width, 0.0, None);
            assert!(expanded > height);
            state.note_items_revision(rev);
            let warm = render_frame(&ctx, &items, &mut state, width, -expanded + 500.0, None);
            assert!((warm - expanded).abs() < 1.0);
            assert!(state.layout.visited < PAGE_ROWS * 2, "{}", state.layout.visited);
            state.toggle_work(key);
            for _ in 0..3 {
                state.note_items_revision(rev);
                render_frame(&ctx, &items, &mut state, width, 0.0, None);
            }
            assert!(!state.layout.pages.is_empty());
        }
    }

    #[test]
    fn cold_prose_layout_matches_the_full_widget_tree_at_fractional_scales() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut items = Vec::new();
        for i in 0..60 {
            let text = match i % 3 {
                0 => "A short reply".to_owned(),
                1 => "这是一段需要换行的中文内容。".repeat(4),
                _ => "measured prose ".repeat(8).trim_end().to_owned(),
            };
            items.push(text_user(&text, i));
            items.push(ConvItem::Assistant {
                text,
                ts: f64::from(i),
                final_reply: true,
                decode_tps: None,
            });
        }
        for (width, scale, font) in [
            (180.0, 1.25, FontChoice::System),
            (401.0, 1.5, FontChoice::Serif),
            (580.0, 1.75, FontChoice::Mono),
        ] {
            ctx.set_pixels_per_point(scale);
            let measure = |clip_height| {
                let mut state = ConversationUiState::default();
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    ui.set_clip_rect(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, clip_height)));
                    ui.set_width(width);
                    render(
                        ui,
                        LogView {
                            items: &items,
                            live: None,
                            base_id: Id::unique("row-height"),
                            width,
                            menu_anchor: None,
                            style: LogStyle {
                                font_size: 15.5,
                                font,
                                ..test_log_style()
                            },
                            images_dir: Path::new(""),
                            link_base: None,
                            find: None,
                        },
                        &mut state,
                        &mut IconCache::default(),
                        &mut AttachmentImages::default(),
                    );
                });
                output.textures_delta.clear();
                state.item_tops
            };
            let culled = measure(400.0);
            let visible = measure(100_000.0);
            assert_eq!(culled.len(), items.len());
            for (i, (a, b)) in culled.into_iter().zip(visible).enumerate() {
                assert!(
                    (a.unwrap() - b.unwrap()).abs() < 0.1,
                    "width={width} scale={scale} row={i} clipped={a:?} visible={b:?}"
                );
            }
        }
    }

    #[test]
    fn twenty_thousand_turns_only_remeasure_viewport_and_keep_exact_find_positions() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut items = Vec::new();
        for turn in 0..20_001 {
            let question = text_user(&turn.to_string(), turn);
            items.push(question);
            items.push(ConvItem::Assistant {
                text: turn.to_string(),
                ts: turn as f64 + 0.5,
                final_reply: true,
                decode_tps: None,
            });
        }
        let mut state = ConversationUiState::default();
        let started = std::time::Instant::now();
        let cold = render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        assert_eq!(state.layout.measured, items.len());
        let cold_time = started.elapsed();
        let positions = state.item_tops.clone();
        let started = std::time::Instant::now();
        let warm = render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        eprintln!(
            "40,002 rows: cold {cold_time:?}; warm {:?}; measured {}; skipped {}",
            started.elapsed(),
            state.layout.measured,
            state.layout.skipped
        );
        assert!((cold - warm).abs() < 1.0);
        assert_eq!(positions, state.item_tops);
        assert_eq!(state.structure.rebuilds, 1, "warm renders reuse topology");
        assert!(state.layout.measured < 30);
        assert!(state.layout.skipped > 39_900);
        let target = 30_000;
        let offset = -positions[target].unwrap();
        render_frame(&ctx, &items, &mut state, 500.0, offset, None);
        assert!(state.item_top(target).unwrap().abs() < 1.0);
        assert!(state.layout.measured < 30);
        assert!(state.item_tops.iter().all(Option::is_some));
        // Versioned renders skip fingerprinting when the revision is unchanged.
        let mut samples = [std::time::Duration::ZERO; 16];
        for i in 0..=16 {
            state.note_items_revision(42);
            let started = std::time::Instant::now();
            let target = 20_000 + i * 1000;
            let height = render_frame(&ctx, &items, &mut state, 500.0, -positions[target].unwrap(), None);
            if i > 0 {
                samples[i - 1] = started.elapsed();
                assert_eq!(state.layout.hashed, 0);
            }
            assert!((height - cold).abs() < 1.0, "{height} vs {cold}");
            assert!(state.item_top(target).unwrap().abs() < 1.0);
            assert!(state.layout.measured < 30);
            if i > 0 {
                assert!(
                    state.layout.visited <= PAGE_ROWS * 2,
                    "{} widgets",
                    state.layout.visited
                );
            }
        }
        samples.sort_unstable();
        eprintln!(
            "40,002 rows, versioned viewport sweep: median {:?}, max {:?}",
            samples[8], samples[15]
        );
    }

    #[test]
    fn bottom_detection_allows_a_two_pixel_slack() {
        // Content shorter than the viewport is always at the bottom.
        assert!(at_bottom(0.0, 100.0, 200.0));
        // Scrolled up by more than the slack.
        assert!(!at_bottom(0.0, 500.0, 200.0));
        assert!(at_bottom(298.0, 500.0, 200.0));
        assert!(at_bottom(300.0, 500.0, 200.0));
    }

    fn event_user(text: &str) -> JournalEvent {
        JournalEvent::User {
            text: text.to_owned(),
            images: Vec::new(),
            audio: Vec::new(),
            queued: false,
            ts: 0.0,
        }
    }

    fn event_assistant(text: &str) -> JournalEvent {
        JournalEvent::Assistant {
            text: text.to_owned(),
            ts: 0.0,
        }
    }

    fn event_end() -> JournalEvent {
        JournalEvent::TurnEnd {
            status: "replied".to_owned(),
            summary: String::new(),
            ts: 0.0,
        }
    }

    #[test]
    fn user_display_text_borrows_prose_and_matches_file_splitting() {
        for text in [
            "0",
            "explain channels in Rust",
            "C:\\work\\report.pdf",
            "look\n\n\"C:\\\\Program Files\\\\notes.txt\"",
            "C:\\work\\report.pdf and notes",
            "/tmp/a.txt",
            "\\\\server\\share\\file.zip",
            "```text\nC:\\work\\code.rs\n```",
            "CRLF\r\n\r\nC:\\a\\b.png\r\n",
        ] {
            let (body, files) = split_message_files(text);
            let (fast, fast_files) = user_display_text(text);
            assert_eq!(fast, body, "{text:?}");
            assert_eq!(fast_files, files, "{text:?}");
            if !text.contains(['/', '\\']) {
                assert!(matches!(fast, Cow::Borrowed(_)), "prose borrows without allocating");
            }
        }
        // Parity for allocation-free note colour matching.
        for note in [
            "New Model · gpt",
            "RETRY scheduled",
            "Connection Problem: timeout",
            "plain reasoning note",
            "重试一次",
            "已连接",
        ] {
            let lower = note.to_lowercase();
            let expected = lower.starts_with("new model \u{b7}")
                || lower.contains("retry")
                || lower.contains("connection problem")
                || note.contains("重试")
                || note.contains("连接");
            assert_eq!(
                note_color(note, Palette::light()) == Palette::light().amber,
                expected,
                "{note}"
            );
        }
    }

    #[test]
    fn tool_headers_use_the_description_and_never_fall_back_to_the_command() {
        assert_eq!(
            tool_description(
                "shell",
                &serde_json::json!({"description": "  Inspect\n the files  ", "command": "ls"})
            ),
            "Inspect the files"
        );
        assert_eq!(
            tool_description("shell", &serde_json::json!({"command": "ls"})),
            "shell"
        );
    }

    #[test]
    fn branching_keeps_the_selected_turn_and_drops_the_next_user_message() {
        let items = vec![
            transcript::system_message("system"),
            transcript::user_message("first", &[]),
            transcript::assistant_message("one"),
            transcript::developer_note("meter"),
            transcript::user_message("second", &[]),
            transcript::assistant_message("two"),
            transcript::developer_note("meter"),
            transcript::user_message("third", &[]),
            transcript::assistant_message("three"),
        ];
        let cut = branch_cut(&items, 2, "two").unwrap();
        assert_eq!(cut, 7);
        assert_eq!(transcript::text_of(&items[cut - 2]), "two");
        assert!(transcript::is_message(&items[cut], "user"));
    }

    #[test]
    fn branching_rejects_a_reply_that_no_longer_matches() {
        let items = vec![
            transcript::system_message("system"),
            transcript::user_message("first", &[]),
            transcript::assistant_message("one"),
        ];
        assert!(branch_cut(&items, 0, "one").is_err());
        assert!(branch_cut(&items, 1, "other").is_err());
        assert!(branch_cut(&items, 2, "one").is_err());
    }

    fn user(text: &str, index: u32, queued: bool) -> ConvItem {
        ConvItem::User {
            text: text.to_owned(),
            images: vec!["0001.png".to_owned()],
            audio: Vec::new(),
            queued,
            ts: 1.0,
            user_index: index,
        }
    }

    fn turn_end(status: &str) -> ConvItem {
        ConvItem::TurnEnd {
            status: status.to_owned(),
            summary: "the request failed".to_owned(),
            ts: 2.0,
        }
    }

    fn tool(id: &str, ts: f64, result: Option<ToolResultInfo>) -> ConvItem {
        ConvItem::Tool {
            id: test_symbol(id),
            name: "shell".to_owned(),
            args: serde_json::json!({"description": "Run the tests"}),
            result,
            ts,
        }
    }

    #[test]
    fn exit_code_labels_cover_zero_and_negative_codes() {
        let zero = ToolResultInfo {
            exit_code: Some(0),
            ..Default::default()
        };
        assert_eq!(tool_status(Some(&zero), false, Language::English), "Exit 0");
        assert_eq!(tool_status(Some(&zero), false, Language::Chinese), "退出码0");
        let negative = ToolResultInfo {
            exit_code: Some(-1),
            ..Default::default()
        };
        assert_eq!(tool_status(Some(&negative), false, Language::English), "Exit -1");
        assert_eq!(tool_status(Some(&negative), false, Language::Chinese), "退出码-1");
    }

    #[test]
    fn tool_runs_fold_between_messages_and_count_failures() {
        let items = vec![
            user("first", 0, false),
            tool(
                "a",
                2.0,
                Some(ToolResultInfo {
                    exit_code: Some(1),
                    ..ToolResultInfo::default()
                }),
            ),
            tool(
                "b",
                3.0,
                Some(ToolResultInfo {
                    cancelled: true,
                    ..ToolResultInfo::default()
                }),
            ),
            ConvItem::Assistant {
                text: "done".to_owned(),
                ts: 5.0,
                final_reply: true,
                decode_tps: None,
            },
        ];
        let runs = work_runs(&items);
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!((run.start, run.end), (1, 3));
        assert_eq!(run.run_key(), WorkKey::Run(1));
        assert_eq!(run.started, 1.0);
        assert_eq!(run.ended, 5.0);
        assert_eq!(run.failed, 1);
        assert_eq!(run.stopped, 1);
        assert_eq!(worked_label(run, Language::English), "Worked for 4s");
        assert_eq!(run_counts(run, Language::English), " · 1 failed · 1 stopped");
        assert_eq!(worked_label(run, Language::Chinese), "用了 4s");
        assert_eq!(run_counts(run, Language::Chinese), " · 1 个失败 · 1 个已停止");
    }

    #[test]
    fn reasoning_notes_and_tools_share_one_process_run() {
        let items = vec![
            user("question", 0, false),
            ConvItem::Reasoning {
                text: "inspect".to_owned(),
                phases: None,
                ts: 2.0,
            },
            ConvItem::Note {
                text: "provider retry".to_owned(),
                ts: 3.0,
            },
            tool("a", 4.0, None),
            ConvItem::Assistant {
                text: "done".to_owned(),
                ts: 5.0,
                final_reply: true,
                decode_tps: None,
            },
        ];
        let runs = work_runs(&items);
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].start, runs[0].end), (1, 4));
    }

    #[test]
    fn a_completed_turn_folds_intermediate_speech_and_tools_before_the_answer() {
        let items = vec![
            user("question", 0, false),
            ConvItem::Assistant {
                text: "I will inspect the project.".to_owned(),
                ts: 2.0,
                final_reply: false,
                decode_tps: None,
            },
            tool("a", 3.0, None),
            tool(
                "b",
                5.0,
                Some(ToolResultInfo {
                    exit_code: Some(1),
                    ..Default::default()
                }),
            ),
            ConvItem::Assistant {
                text: "done".to_owned(),
                ts: 8.0,
                final_reply: true,
                decode_tps: None,
            },
            turn_end("replied"),
        ];
        let turns = folded_turns(&items);
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!((turn.start, turn.end), (1, 4));
        assert_eq!(worked_label(turn, Language::English), "Worked for 6s");
        assert_eq!(run_counts(turn, Language::English), " · 1 failed");
        assert_eq!(run_counts(turn, Language::Chinese), " · 1 个失败");
    }

    #[test]
    fn text_boundaries_split_runs_and_a_trailing_run_is_live_work() {
        let mut items = vec![user("question", 0, false), tool("a", 2.0, None), tool("b", 3.0, None)];
        let runs = work_runs(&items);
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].start, runs[0].end), (1, 3));
        assert_eq!(runs[0].ended, 3.0);
        items.push(ConvItem::Assistant {
            text: "checking".to_owned(),
            ts: 4.0,
            final_reply: false,
            decode_tps: None,
        });
        items.push(tool("c", 5.0, None));
        let runs = work_runs(&items);
        assert_eq!(runs.len(), 2);
        assert_eq!((runs[1].start, runs[1].end), (4, 5));
        assert_eq!(runs[1].started, 4.0);
        assert_eq!(runs[1].ended, 5.0);
    }

    #[test]
    fn sleeping_live_and_replayed_nodes_use_the_worker_clock_and_structured_end_reason() {
        let started_at = Instant::now();
        let args = serde_json::json!({"duration_ms":3100});
        assert_eq!(tool_header_description("sleep", &args).as_deref(), Some("sleep · 3.1s"));
        for (reason, en, zh) in [
            (SleepEnd::Elapsed, "Awake", "已唤醒"),
            (SleepEnd::Cancelled, "Cancelled", "已取消"),
            (SleepEnd::NewInput, "New input", "新输入唤醒"),
        ] {
            let mut live = LiveTurn::default();
            live.apply(AgentEvent::ToolCall {
                id: "s".into(),
                started_at,
                name: "sleep".into(),
                args: args.clone(),
                arguments: args.to_string(),
            });
            let clock = live.sleeping.as_ref().unwrap();
            assert_eq!(clock.countdown(started_at), (4, Some(Duration::from_millis(100))));
            assert_eq!(clock.countdown(started_at + Duration::from_millis(3100)), (0, None));
            let cancelled = reason == SleepEnd::Cancelled;
            live.apply(AgentEvent::ToolEnd {
                id: "s".into(),
                name: "sleep".into(),
                duration_s: 0.0234,
                exit_code: None,
                cancelled,
                killed: cancelled,
                sleep_end: Some(reason),
                result: "ignored".into(),
                chars: 7,
                output_path: None,
            });
            assert!(live.sleeping.is_none());
            let fixture = crate::test_support::TempSession::new();
            let journal = fixture.files.journal();
            let payload = [
                JournalEvent::ToolCall {
                    id: "s".into(),
                    tool: "sleep".into(),
                    args: args.clone(),
                    ts: 1.0,
                },
                JournalEvent::ToolResult {
                    id: "s".into(),
                    tool: "sleep".into(),
                    exit_code: None,
                    killed: cancelled,
                    sleep_end: Some(reason),
                    duration_s: 0.0234,
                    chars: 7,
                    output_path: None,
                    result: "ignored".into(),
                    ts: 1.0234,
                },
            ]
            .map(|entry| serde_json::to_string(&entry).unwrap())
            .join("\n")
                + "\n";
            std::fs::write(&journal, payload).unwrap();
            let mut history = Vec::new();
            JournalCursor::default().refresh(&journal).unwrap().apply(&mut history);
            let [ConvItem::Tool { result, .. }] = history.as_slice() else {
                panic!("sleep must be one node")
            };
            for node in [result.as_ref(), live.tools[0].result.as_ref()] {
                assert_eq!(tool_status(node, false, Language::English), format!("{en} · 23ms"));
                assert_eq!(tool_status(node, false, Language::Chinese), format!("{zh} · 23ms"));
            }
        }
    }

    #[test]
    fn retry_countdown_follows_the_worker_clock_and_wakes_only_at_boundaries() {
        let mut live = LiveTurn::default();
        let started_at = Instant::now();
        live.apply(AgentEvent::Retrying {
            retry: 2,
            started_at,
            delay_ms: 3500,
            message: "网络 timeout".into(),
        });
        let retry = live.retry.as_ref().unwrap();
        for (elapsed, seconds, next) in [
            (0, 4, Some(500)),
            (500, 3, Some(1000)),
            (2430, 2, Some(70)),
            (3499, 1, Some(1)),
            (3500, 0, None),
            (9000, 0, None),
        ] {
            assert_eq!(
                retry.timer.countdown(started_at + Duration::from_millis(elapsed)),
                (seconds, next.map(Duration::from_millis))
            );
        }
        let ctx = egui::Context::default();
        for (elapsed, expected) in [(0, "Retrying in 4s"), (500, "Retrying in 3s"), (3500, "Retrying now")] {
            let seconds = retry
                .timer
                .display_seconds(&ctx, started_at + Duration::from_millis(elapsed));
            let label = retry_label(Language::English, seconds);
            assert_eq!(label, expected);
            assert_eq!(
                retry_note_text(retry, Language::English, &label),
                format!("{expected} (attempt 2) — 网络 timeout")
            );
        }
        assert_eq!(retry_label(Language::Chinese, 1), "1 秒后重试");
    }

    #[test]
    fn a_retry_ends_on_resumed_reasoning_and_the_timeline_has_no_empty_retry_row() {
        let mut live = LiveTurn::default();
        live.apply(AgentEvent::Retrying {
            started_at: Instant::now(),
            retry: 1,
            delay_ms: 50,
            message: "wait".into(),
        });
        live.apply(AgentEvent::Notice {
            text: "model changed".into(),
        });
        live.apply(AgentEvent::ReasoningDelta { text: "step".into() });
        live.apply(AgentEvent::ReasoningDelta { text: " two".into() });
        assert!(live.retry.is_none());
        assert_eq!(
            live.nodes,
            [LiveNode::Note("model changed".into()), LiveNode::Reasoning]
        );
        assert_eq!(live.reasoning_text, "step two");
    }

    #[test]
    fn persisted_notes_and_reasoning_remain_searchable_during_the_next_live_call() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = [
            text_user("request", 0),
            ConvItem::Reasoning {
                text: "past reasoning".into(),
                phases: None,
                ts: 1.0,
            },
            ConvItem::Note {
                text: "persisted message".into(),
                ts: 2.0,
            },
        ];
        let mut state = ConversationUiState::default();
        let mut live = LiveTurn::default();
        live.apply(AgentEvent::Notice {
            text: "live notice".into(),
        });
        live.apply(AgentEvent::TextDelta {
            text: "new answer".into(),
        });
        reveal_find_target(&items, 1, &mut state);
        reveal_find_target(&items, 2, &mut state);
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, 0.0, 72.0),
            Some(&live),
            vec![],
            Some(("persisted", 2, 0)),
        );
        let note = text_shape_rect(&shapes, "persisted message");
        assert!(text_shape_rect(&shapes, "past reasoning").top() < note.top());
        assert!(text_shape_rect(&shapes, "live notice").top() > note.top());
        assert!(state.find_target_rect.is_some_and(|rect| rect.intersects(note)));
    }

    #[test]
    fn live_nodes_are_ordered_by_events_not_by_kind() {
        let mut live = LiveTurn::default();
        live.apply(AgentEvent::ReasoningDelta {
            text: "first".to_owned(),
        });
        live.apply(AgentEvent::Notice {
            text: "network retry".to_owned(),
        });
        live.apply(AgentEvent::ToolCall {
            started_at: std::time::Instant::now(),
            id: "t1".to_owned(),
            name: "shell".to_owned(),
            arguments: "{}".to_owned(),
            args: serde_json::json!({}),
        });
        live.apply(AgentEvent::Notice {
            text: "after tool".to_owned(),
        });
        assert_eq!(
            live.nodes,
            vec![
                LiveNode::Reasoning,
                LiveNode::Note("network retry".into()),
                LiveNode::Tool(0),
                LiveNode::Note("after tool".into())
            ]
        );
    }

    #[test]
    fn durations_and_live_descriptions_match_the_working_line() {
        assert_eq!(crate::Elapsed(0.6).to_string(), "1s");
        assert_eq!(crate::Elapsed(59.0).to_string(), "59s");
        assert_eq!(crate::Elapsed(61.0).to_string(), "1m 1s");
        assert_eq!(crate::Elapsed(3605.0).to_string(), "1h 0m");
        let items = vec![user("question", 0, false), tool("a", 2.0, None)];
        let trailing = work_runs(&items);
        let live = LiveTurn {
            tools: vec![LiveTool {
                id: "b".to_owned(),
                name: "shell".to_owned(),
                args: serde_json::json!({"description": "Run the tests"}),
                output: String::new(),
                result: None,
            }],
            ..LiveTurn::default()
        };
        assert_eq!(
            live_description(&items, &live, trailing.first(), Language::English),
            "Run the tests"
        );
        let mut switching = live;
        switching.apply(AgentEvent::TurnStarted {
            model_call: 2,
            journal_bytes: None,
        });
        assert_eq!(
            live_description(&[], &switching, None, Language::English),
            "Run the tests"
        );
        switching.apply(AgentEvent::ReasoningDelta { text: "next".into() });
        assert_eq!(live_description(&[], &switching, None, Language::English), "Thinking");
        switching.apply(AgentEvent::ToolPreparing { name: "shell".into() });
        assert_eq!(
            live_description(&[], &switching, None, Language::English),
            "Preparing shell"
        );
        assert!(switching.tools.is_empty());
        let idle = LiveTurn::default();
        assert_eq!(
            live_description(&items, &idle, trailing.first(), Language::English),
            "Run the tests"
        );
        assert_eq!(live_description(&[], &idle, None, Language::English), "Working");
        let reasoning = LiveTurn {
            reasoning_text: "first word then more".to_owned(),
            ..LiveTurn::default()
        };
        assert_eq!(live_description(&[], &reasoning, None, Language::English), "Thinking");
        assert_eq!(live_description(&[], &idle, None, Language::Chinese), "正在工作");
    }

    #[test]
    fn only_the_latest_failed_receipt_offers_retry() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = [
            text_user("first", 0),
            turn_end("error"),
            text_user("second", 1),
            turn_end("error"),
        ];
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut ConversationUiState::default(),
            FindFrame::new(500.0, 0.0, 72.0),
            None,
            vec![],
            None,
        );
        assert_eq!(
            shapes
                .iter()
                .filter(|shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Try again"))
                .count(),
            1
        );
    }

    #[test]
    fn repeated_failures_offer_only_the_latest_receipt_without_crossing_a_completed_turn() {
        let mut items = vec![
            user("first", 0, false),
            user("steer", 1, true),
            turn_end("error"),
            ConvItem::TurnEnd {
                status: "refused".into(),
                summary: String::new(),
                ts: 7.25,
            },
        ];
        assert_eq!(retry_receipt(&items), Some(7.25));
        items.push(user("third", 2, false));
        assert_eq!(retry_receipt(&items), None);
        assert_eq!(retry_receipt(&[user("queued", 0, true), turn_end("error")]), None);
        for boundary in [
            turn_end("interrupted"),
            ConvItem::Assistant {
                text: "done".into(),
                ts: 2.0,
                final_reply: true,
                decode_tps: None,
            },
        ] {
            assert_eq!(
                retry_receipt(&[user("first", 0, false), boundary, turn_end("error")]),
                None
            );
        }
    }

    #[test]
    fn loaded_success_is_a_retry_boundary() {
        let mut parser = JournalParser::default();
        let mut delta = JournalDelta::default();
        for turn in 0..20_001 {
            parser.event(event_user(&format!("successful {turn}")), &mut delta);
            parser.event(event_assistant("answer"), &mut delta);
            parser.event(event_end(), &mut delta);
        }
        let mut items = delta.appended;
        assert!(
            retry_receipt(&items).is_none(),
            "a completed turn is not a retry target"
        );
        let base_len = items.len();
        let mut delta = JournalDelta {
            base_len,
            ..Default::default()
        };
        for event in [
            event_user("retry this"),
            event_assistant("working"),
            event_user("steer"),
            JournalEvent::TurnEnd {
                status: "error".into(),
                summary: String::new(),
                ts: 4.0,
            },
        ] {
            parser.event(event, &mut delta);
        }
        delta.apply(&mut items);
        assert_eq!(retry_receipt(&items), Some(4.0));
    }

    #[test]
    fn structural_cache_reuses_twenty_thousand_work_turns_and_tracks_in_place_edits() {
        let mut items = work_history(20_001);
        let mut structure = HistoryStructure::default();
        let started = std::time::Instant::now();
        structure.prepare(&items);
        let cold = started.elapsed();
        assert_eq!(structure.folded.len(), 20_001);
        let run_allocation = structure.runs.as_ptr();
        let fold_allocation = structure.folded.as_ptr();
        let started = std::time::Instant::now();
        structure.prepare(&items);
        let unchanged = started.elapsed();
        let mut uncached_runs = Vec::new();
        let mut uncached_folded = Vec::new();
        let started = std::time::Instant::now();
        group_history(&items, &mut uncached_runs, &mut uncached_folded);
        eprintln!(
            "20,001 work turns: cold topology {cold:?}; unchanged validation {unchanged:?}; uncached traversal {:?}",
            started.elapsed()
        );
        assert_eq!(uncached_runs, structure.runs);
        assert!(structure.runs.is_empty(), "folded turns need no second run index");
        assert_eq!(uncached_folded.len(), structure.folded.len());
        assert_eq!(structure.rebuilds, 1);
        assert_eq!(structure.runs.as_ptr(), run_allocation);
        assert_eq!(structure.folded.as_ptr(), fold_allocation);
        assert!(structure.folded.iter().all(|turn| turn.assistants == 1));
        // Text/output payload edits cannot change topology and must not copy/rebuild its keys.
        if let ConvItem::Assistant { text, .. } = &mut items[1] {
            text.push_str("edited");
        }
        structure.prepare(&items);
        assert_eq!(structure.rebuilds, 1);
        let tool_index = items
            .iter()
            .position(|item| matches!(item, ConvItem::Tool { .. }))
            .unwrap();
        let before_id = if let ConvItem::Tool { id, result, .. } = &mut items[tool_index] {
            *result = Some(ToolResultInfo {
                exit_code: Some(7),
                ..Default::default()
            });
            *id
        } else {
            unreachable!()
        };
        structure.prepare(&items);
        assert_eq!(structure.rebuilds, 2);
        assert_eq!(structure.folded[0].failed, 1);
        // Row identity is a `Symbol` the transcript assigns once; a row cannot be respelled, so
        // an outcome change is what a rewind or a late result can still produce.
        if let ConvItem::Tool { id, result, .. } = &mut items[tool_index] {
            assert_eq!(*id, before_id);
            *result = Some(ToolResultInfo {
                exit_code: Some(7),
                killed: true,
                ..Default::default()
            });
        }
        structure.prepare(&items);
        assert_eq!(structure.rebuilds, 3);
        assert_eq!(structure.folded[0].stopped, 1);
        let answer = structure.folded[0].end;
        if let ConvItem::Assistant { final_reply, .. } = &mut items[answer] {
            *final_reply = false;
        }
        structure.prepare(&items);
        assert_eq!(structure.rebuilds, 4);
        assert_eq!(structure.folded.len(), 20_000);
        items.truncate(tool_index);
        structure.prepare(&items);
        assert!(structure.folded.is_empty());
    }

    #[test]
    fn completed_reply_fade_is_paint_only_composes_opacity_and_sleeps_when_done() {
        let ctx = egui::Context::default();
        barehand_ui::motion::set_enabled(&ctx, true);
        let frame = |time: f64, elapsed: Option<f32>| {
            let mut hit = Rect::NOTHING;
            let mut hit_id = Id::NULL;
            let mut alpha = 0.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    ui.set_opacity(0.8);
                    paint_settled_reply(ui, elapsed, |ui| {
                        alpha = ui.opacity();
                        let (rect, response) = ui.allocate_exact_size(Vec2::new(280.0, 22.0), Sense::click());
                        hit = rect;
                        hit_id = response.id;
                        ui.painter().rect_filled(hit, 4.0, Color32::WHITE);
                    });
                },
            );
            let painted_alpha = output
                .shapes
                .iter()
                .find_map(|shape| {
                    if let egui::Shape::Rect(rect) = &shape.shape {
                        Some(rect.fill.a())
                    } else {
                        None
                    }
                })
                .unwrap();
            output.textures_delta.clear();
            (
                hit,
                alpha,
                painted_alpha,
                output.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
                hit_id,
            )
        };
        frame(0.0, None);
        frame(0.02, None);
        let start = frame(0.04, Some(0.0));
        let middle = frame(0.15, Some(0.11));
        assert_eq!(start.0, middle.0, "fade must not move the row hit target");
        assert!((start.1 - 0.8 * 0.55).abs() < 0.001);
        // The arrival curve is the app's one entrance `motion::ease` at half the settle clock.
        let half = 0.55 + 0.45 * barehand_ui::motion::ease(0.5);
        assert!((middle.1 - 0.8 * half).abs() < 0.001);
        assert!(start.2 < middle.2);
        assert_eq!(
            start.3,
            std::time::Duration::ZERO,
            "animate the next frame, not just the endpoint"
        );
        frame(0.28, Some(barehand_ui::motion::SETTLE_SECONDS));
        let done = frame(0.30, Some(barehand_ui::motion::SETTLE_SECONDS));
        assert_eq!(start.0, done.0);
        assert_eq!(start.4, done.4, "settling must not replace text selection identities");
        assert_eq!(done.1, 0.8);
        assert!(done.3 > std::time::Duration::from_secs(1));
        barehand_ui::motion::set_enabled(&ctx, false);
        frame(0.32, Some(0.0));
        let reduced = frame(0.34, Some(0.0));
        assert_eq!(start.4, reduced.4);
        assert_eq!(reduced.1, 0.8);
        assert!(reduced.3 > std::time::Duration::from_secs(1));
    }

    #[test]
    fn completed_reply_fade_uses_egui_time_and_clears_at_the_motion_policy_boundary() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let mut state = ConversationUiState::default();
        let mut items = vec![text_user("question", 0)];
        render_frame(&ctx, &items, &mut state, 280.0, 0.0, None);
        items.push(ConvItem::Assistant {
            text: "reply".into(),
            ts: 1.0,
            final_reply: true,
            decode_tps: None,
        });
        render_frame(&ctx, &items, &mut state, 280.0, 0.0, None);
        assert_eq!(state.settled, Some((1, ctx.input(|input| input.time))));
        barehand_ui::motion::set_enabled(&ctx, false);
        render_frame(&ctx, &items, &mut state, 280.0, 0.0, None);
        assert_eq!(state.settled, None);
        barehand_ui::motion::set_enabled(&ctx, true);
        render_frame(&ctx, &items, &mut state, 280.0, 0.0, None);
        assert_eq!(state.settled, None, "enabling motion must not resurrect an old fade");
        items.push(ConvItem::Assistant {
            text: "another reply".into(),
            ts: 2.0,
            final_reply: true,
            decode_tps: None,
        });
        render_frame(&ctx, &items, &mut state, 280.0, 0.0, None);
        assert!(state.settled.is_some());
        for _ in 0..20 {
            render_frame(&ctx, &items, &mut state, 280.0, 0.0, None);
        }
        assert_eq!(state.settled, None, "finished transitions release their state");
        state.settled = Some((2, ctx.input(|input| input.time) + 1.0));
        render_frame(&ctx, &items, &mut state, 280.0, 0.0, None);
        assert_eq!(
            state.settled, None,
            "clock rollback must not retain a future transition"
        );
    }

    #[test]
    fn a_settled_reply_fades_from_its_starting_opacity() {
        let at = |elapsed| arriving_opacity(elapsed, barehand_ui::motion::SETTLE_SECONDS, 0.55);
        assert!((at(0.0) - 0.55).abs() < 0.001);
        assert!(
            at(barehand_ui::motion::SETTLE_SECONDS * 0.5) > 0.55 && at(barehand_ui::motion::SETTLE_SECONDS * 0.5) < 1.0
        );
        // Arriving rows ride the app's one entrance curve, sampled at the same clock.
        let half = 0.55 + 0.45 * barehand_ui::motion::ease(0.5);
        assert!((at(barehand_ui::motion::SETTLE_SECONDS * 0.5) - half).abs() < 0.001);
        assert!((at(barehand_ui::motion::SETTLE_SECONDS) - 1.0).abs() < 0.001);
        assert!((at(5.0) - 1.0).abs() < 0.001);
        assert!(at(-1.0) >= 0.54);
    }

    #[test]
    fn opening_a_cached_session_replays_the_latest_row_rise() {
        let mut state = ConversationUiState {
            primed: true,
            open_rise: true,
            ..ConversationUiState::default()
        };
        let items = vec![
            text_user("question", 0),
            ConvItem::Assistant {
                text: "reply".into(),
                ts: 1.0,
                final_reply: true,
                decode_tps: None,
            },
        ];
        state.last_item_len = items.len();
        schedule_open_rise(&mut state, &items, 42.0);
        assert_eq!(state.settled, Some((1, 42.0)));
        assert_eq!(state.fresh, None);
        assert!(!state.open_rise);
        assert_eq!(state.last_item_len, 2);

        let user_items = vec![text_user("question", 0)];
        let mut user_state = ConversationUiState {
            open_rise: true,
            ..ConversationUiState::default()
        };
        schedule_open_rise(&mut user_state, &user_items, 7.0);
        assert_eq!(user_state.fresh, Some((0, 7.0)));
        assert_eq!(user_state.settled, None);

        // A cold session with no history keeps the flag for the first loaded frame.
        let mut cold = ConversationUiState {
            open_rise: true,
            ..ConversationUiState::default()
        };
        schedule_open_rise(&mut cold, &[], 1.0);
        assert!(cold.open_rise);
        assert_eq!(cold.settled, None);
        assert_eq!(cold.fresh, None);
    }
    #[test]
    fn terminal_clear_removes_the_live_tail_including_a_clipping_notice() {
        let mut live = LiveTurn::default();
        live.add_tool(LiveTool {
            id: "shell".into(),
            name: "shell".into(),
            args: Value::Null,
            output: String::new(),
            result: None,
        });
        let edit = |offset, text| AgentEvent::ToolOutput {
            id: "shell".into(),
            replace_from: Some(offset),
            text,
        };
        live.apply(edit(0, "字".repeat(MAX_LIVE_TOOL_BYTES)));
        live.apply(edit(MAX_LIVE_TOOL_BYTES + 2, String::new()));
        assert!(live.tools[0].output.ends_with(LIVE_OUTPUT_CLIPPED));
        live.apply(edit(0, "new\nupdate".into()));
        live.apply(edit(4, String::new()));
        assert_eq!(live.tools[0].output, "new\n");
    }

    #[test]
    fn live_tool_preview_is_bounded_across_twenty_thousand_chunks() {
        let mut output = String::new();
        let chunk = "世界 ".repeat(64);
        for _ in 0..20_000 {
            append_live_output(&mut output, &chunk);
        }
        assert!(output.len() <= MAX_LIVE_TOOL_BYTES + LIVE_OUTPUT_CLIPPED.len());
        assert!(output.ends_with(LIVE_OUTPUT_CLIPPED));
        assert_eq!(output.matches(LIVE_OUTPUT_CLIPPED).count(), 1);
    }

    #[test]
    fn appending_a_live_node_does_not_reanimate_the_open_work_body() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        barehand_ui::motion::set_enabled(&ctx, true);
        let mut live = LiveTurn::default();
        live.apply(AgentEvent::Notice {
            text: "first live node".into(),
        });
        let mut state = ConversationUiState {
            live_work_open: true,
            ..Default::default()
        };
        let frame = |time: f64, live: &LiveTurn, state: &mut ConversationUiState| {
            render_find_frame(
                &ctx,
                &[],
                state,
                FindFrame::new(520.0, 0.0, 40.0).at_time(time),
                Some(live),
                Vec::new(),
                None,
            )
            .2
        };
        let _ = frame(0.0, &live, &mut state);
        let settled = frame(0.25, &live, &mut state);
        let alpha = |shapes: &[egui::epaint::ClippedShape], text: &str| {
            shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(galley) if galley.galley.text() == text => Some(galley.opacity_factor),
                _ => None,
            })
        };
        let settled_alpha = alpha(&settled, "first live node").expect("settled live node");
        assert!((settled_alpha - 1.0).abs() < 0.01);
        live.apply(AgentEvent::Notice {
            text: "second live node".into(),
        });
        let appended = frame(0.26, &live, &mut state);
        assert_eq!(alpha(&appended, "first live node"), Some(settled_alpha));
        let appended = frame(0.30, &live, &mut state);
        assert_eq!(alpha(&appended, "first live node"), Some(settled_alpha));
        assert!(alpha(&appended, "second live node").is_none_or(|value| value <= settled_alpha));
        let visible = frame(0.45, &live, &mut state);
        assert_eq!(alpha(&visible, "first live node"), Some(settled_alpha));
        assert!(alpha(&visible, "second live node").is_some());
        barehand_ui::motion::set_enabled(&ctx, false);
    }

    #[test]
    fn working_header_counts_fade_in_once_then_replace_without_dimming() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let palette = Palette::light();
        let id = Id::unique("header-counts-test");
        let counts = |time: f64, value: &str| -> Vec<(String, Color32)> {
            let input = egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 300.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let fold = Fold::timeline(ui.ctx(), id, true, WORK_SECONDS);
                draw_work_header(
                    ui,
                    ("Working", value),
                    &fold,
                    400.0,
                    palette,
                    id,
                    &mut IconCache::default(),
                );
            });
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() != "Working" => {
                        Some((text.galley.text().to_owned(), text.fallback_color))
                    }
                    _ => None,
                })
                .collect()
        };
        assert!(counts(0.0, "").is_empty(), "no elapsed time to show yet");
        // The elapsed value appears mid-fade rather than at full strength.
        let enter = f64::from(barehand_ui::motion::ENTER_SECONDS);
        let start = counts(0.1, " · 1s");
        let mid = counts(0.1 + enter * 0.5, " · 1s");
        assert!(
            mid.iter()
                .any(|(text, ink)| text == " · 1s" && ink.a() > start[0].1.a() && ink.a() < 255),
            "the first elapsed value fades in: start={start:?} mid={mid:?}"
        );
        let settled = counts(0.1 + enter, " · 1s");
        assert!(
            settled
                .iter()
                .any(|(text, ink)| text == " · 1s" && *ink == palette.faint),
            "the value settles on the faint ink: {settled:?}"
        );
        for (i, next) in [
            " · 2s",
            " · 3s",
            " · 10s",
            " · 123 tokens · 1m 00s",
            " · 125 tokens · 1m 01s",
        ]
        .into_iter()
        .enumerate()
        {
            let change = 0.1 + enter + 0.2 * (i + 1) as f64;
            for offset in [0.0, 0.02, 0.08, 0.15] {
                assert_eq!(counts(change + offset, next), [(next.to_owned(), palette.faint)]);
            }
        }
        barehand_ui::motion::set_enabled(&ctx, false);
    }

    #[test]
    fn a_fading_bubble_action_button_fades_its_plate_with_its_glyph() {
        let ctx = egui::Context::default();
        // Hover snaps off so the only opacity difference is the row's own reveal.
        barehand_ui::motion::set_enabled(&ctx, false);
        let palette = Palette::light();
        let rect = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::splat(24.0));
        let point = rect.center();
        let plates = |opacity: f32| -> Vec<u8> {
            let input = egui::RawInput {
                events: vec![egui::Event::PointerMoved(point)],
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let response = ui.interact(rect, Id::unique("action-row-button"), Sense::click());
                paint_action_button(ui, rect, &response, palette, opacity);
            });
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Rect(plate) if plate.rect.width() <= rect.width() + 0.01 => Some(plate.fill.a()),
                    _ => None,
                })
                .collect()
        };
        // The first frame registers the widget; the second resolves the hover against it.
        plates(1.0);
        let full = plates(1.0);
        assert!(
            full.contains(&palette.hover.a()),
            "a hovered quiet action button paints its plate whole: {full:?}"
        );
        let faded = plates(0.5);
        assert!(
            faded.contains(&palette.hover.gamma_multiply(0.5).a()) && !faded.contains(&palette.hover.a()),
            "the plate fades with the row's reveal instead of popping ahead of the glyph: {faded:?}"
        );
        barehand_ui::motion::set_enabled(&ctx, true);
    }

    #[test]
    fn a_tool_node_status_crossfades_between_running_failed_and_done() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let palette = Palette::light();
        let base_id = Id::unique("tool-state-test");
        let symbol = test_symbol("t-state");
        let args = serde_json::json!({"description": "Run the tests"});
        let failed = ToolResultInfo {
            exit_code: Some(1),
            result: "boom".into(),
            ..Default::default()
        };
        let mut state = ConversationUiState::default();
        type Dots = Vec<(Color32, Color32)>;
        type Labels = Vec<(String, Color32)>;
        let frame = |time: f64, running: bool, state: &mut ConversationUiState| -> (Dots, Labels) {
            let input = egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 400.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                draw_tool(
                    ui,
                    ToolRow {
                        find_target: None,
                        header: base_id,
                        id: symbol,
                        name: "run_command",
                        args: &args,
                        result: if running { None } else { Some(&failed) },
                        live_output: running.then_some(""),
                        sleep_remaining: None,
                    },
                    400.0,
                    palette,
                    Language::English,
                    &mut IconCache::default(),
                    state,
                );
            });
            output.textures_delta.clear();
            let circles = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Circle(circle) if circle.radius <= 4.0 => Some((circle.fill, circle.stroke.color)),
                    _ => None,
                })
                .collect();
            let texts = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some((text.galley.text().to_owned(), text.fallback_color)),
                    _ => None,
                })
                .collect();
            (circles, texts)
        };
        // Running: the disc and ring are the live pink, and the status reads "Running".
        let (running, running_text) = frame(0.0, true, &mut state);
        assert!(
            running.iter().any(|(fill, _)| *fill == palette.pink)
                && running.iter().any(|(_, stroke)| *stroke == palette.pink),
            "a running node shows its pink disc: {running:?}"
        );
        assert!(running_text.iter().any(|(text, _)| text == "Running"));
        // The step fails: retarget on the switch frame, then sample a mid-crossfade frame where
        // red is partial, pink has not gone, and both status galleys carry partial alpha.
        let _ = frame(0.02, false, &mut state);
        let (switching, switching_text) = frame(0.04, false, &mut state);
        let partial = |color: Color32| color.a() > 0 && color.a() < 255;
        assert!(
            switching
                .iter()
                .any(|(fill, _)| partial(*fill) && fill.b() == fill.g() && fill.r() > fill.g()),
            "the failed disc eases in: {switching:?}"
        );
        assert!(
            switching.iter().any(|(fill, _)| partial(*fill) && fill.b() > fill.g()),
            "the running disc eases out: {switching:?}"
        );
        assert!(
            switching_text
                .iter()
                .any(|(text, ink)| text == "Running" && partial(*ink)),
            "outgoing 'Running' status galley is still painted while fading: {switching_text:?}"
        );
        assert!(
            switching_text
                .iter()
                .any(|(text, ink)| text == "Exit 1" && partial(*ink)),
            "incoming 'Exit 1' status galley crossfades in rather than snapping: {switching_text:?}"
        );
        let mut settled = switching;
        let mut settled_text = switching_text;
        for step in 1..=12 {
            let next = frame(0.04 + step as f64 * 0.02, false, &mut state);
            settled = next.0;
            settled_text = next.1;
        }
        assert!(
            settled.iter().any(|(fill, _)| *fill == palette.red)
                && settled.iter().any(|(_, stroke)| *stroke == palette.red),
            "the failed node settles on red: {settled:?}"
        );
        assert!(
            !settled.iter().any(|(fill, _)| fill.a() > 0 && fill.b() > fill.g()),
            "the running pink is gone once the step failed: {settled:?}"
        );
        assert!(
            settled_text.iter().all(|(text, _)| text != "Running")
                && settled_text
                    .iter()
                    .any(|(text, ink)| text == "Exit 1" && ink.a() == 255),
            "only the settled status text remains at full strength after the crossfade: {settled_text:?}"
        );
        barehand_ui::motion::set_enabled(&ctx, false);
    }

    #[test]
    fn live_work_fold_eases_its_body_height_on_open_and_close() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let mut live = LiveTurn::default();
        for index in 0..4 {
            live.apply(AgentEvent::Notice {
                text: format!("Working notice line {index} with measurable height"),
            });
        }
        let items: Vec<ConvItem> = Vec::new();
        let mut state = ConversationUiState {
            live_work_open: true,
            ..Default::default()
        };
        let frame = |time: f64, state: &mut ConversationUiState| {
            render_find_frame(
                &ctx,
                &items,
                state,
                FindFrame::new(500.0, 0.0, 0.0).at_time(time),
                Some(&live),
                Vec::new(),
                None,
            )
            .0
        };
        let open_bottom = frame(0.0, &mut state);
        // Simulate the auto-fold/manual flip closing the live work group.
        state.live_work_open = false;
        let _ = frame(0.03, &mut state); // transition start frame (`progress == 1.0`)
        let first_step = frame(0.06, &mut state);
        let second_step = frame(0.09, &mut state);
        let third_step = frame(0.12, &mut state);
        let closed_bottom = frame(0.45, &mut state);
        assert!(
            open_bottom > closed_bottom + 40.0,
            "open body has real height above the collapsed header: open={open_bottom} closed={closed_bottom}"
        );
        assert!(
            first_step < open_bottom - 1.0
                && first_step > closed_bottom + 1.0
                && second_step < first_step - 1.0
                && second_step > closed_bottom + 1.0
                && third_step < second_step - 1.0
                && third_step >= closed_bottom,
            "fold height eases smoothly rather than cutting: open={open_bottom} t1={first_step} t2={second_step} t3={third_step} closed={closed_bottom}"
        );

        // Same header and fold id, but no body yet on the next call. Opening
        // Working must not borrow even one frame of the old body's height.
        live.apply(AgentEvent::TurnStarted {
            model_call: 2,
            journal_bytes: None,
        });
        live.apply(AgentEvent::ReasoningDelta { text: " \n".into() });
        state.live_work_open = true;
        for time in [0.5, 0.53, 0.56, 0.59, 0.8] {
            let bottom = render_find_frame(
                &ctx,
                &items,
                &mut state,
                FindFrame::new(500.0, 0.0, 0.0).at_time(time),
                Some(&live),
                Vec::new(),
                None,
            )
            .0;
            assert_eq!(bottom, closed_bottom, "empty Working at {time}");
        }
        barehand_ui::motion::set_enabled(&ctx, false);
    }

    fn check_title_tooltip(title: &str, has_rail: bool, mut draw: impl FnMut(&mut Ui, f32, &mut IconCache)) {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        barehand_ui::motion::set_enabled(&ctx, false);
        ctx.all_styles_mut(|s| s.interaction.tooltip_delay = 0.0);
        let mut icons = IconCache::default();
        for (width, x, expected) in [
            (500.0, 30.0, false),
            (124.0, 30.0, true),
            (124.0, Timeline::RAIL_X, !has_rail),
            (124.0, 119.0, false),
            (124.0, 30.0, true),
            (500.0, 30.0, false),
        ] {
            let mut tips = Vec::new();
            for _ in 0..5 {
                let output = ctx.run_ui(
                    egui::RawInput {
                        events: vec![egui::Event::PointerMoved(Pos2::new(x, 12.0))],
                        ..Default::default()
                    },
                    |ui| draw(ui, width, &mut icons),
                );
                tips.clear();
                if width == 500.0 {
                    assert!(output.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(text)
                        if !text.galley.elided && text.galley.text() == title && text.pos.y < Timeline::HEIGHT)));
                }
                for shape in &output.shapes {
                    if let egui::Shape::Text(text) = &shape.shape
                        && text.pos.y > Timeline::HEIGHT
                    {
                        assert!(!text.galley.elided);
                        tips.push(text.galley.text().to_owned());
                    }
                }
                output.drop_without_applying_deltas();
            }
            let want = expected.then_some(title);
            assert_eq!(tips, want.as_slice(), "title={title}, width={width}, x={x}");
        }
    }

    #[test]
    fn working_and_timeline_tooltips_only_show_the_elided_title() {
        let id = Id::unique("title-tooltip");
        let label = "Checking mixed 中文 output";
        let palette = Palette::light();
        check_title_tooltip(label, false, |ui, width, icons| {
            let fold = Fold::timeline(ui.ctx(), id, true, WORK_SECONDS);
            draw_work_header(ui, (label, " · 12s"), &fold, width, palette, id, icons);
        });
        check_title_tooltip(label, true, |ui, width, _| draw_note(ui, label, width, palette.muted));
        for args in [
            serde_json::json!({"description":label, "command":"ls"}),
            serde_json::json!({"command":label}),
            Value::Null,
        ] {
            let row = ToolRow {
                find_target: None,
                header: id,
                id: Symbol::Live(0),
                name: label,
                args: &args,
                result: None,
                live_output: Some(""),
                sleep_remaining: None,
            };
            let mut state = ConversationUiState::default();
            check_title_tooltip(label, true, |ui, width, icons| {
                draw_tool(ui, row, width, palette, Language::English, icons, &mut state);
            });
            assert!(state.open_tools.is_empty());
        }
        // Elision happens before the preview limit, but the title continues
        // beyond it. Neither the markup nor the second line is part of the title.
        let text = format!("Checking mixed{} 中文 output\nHidden body", "**".repeat(260));
        check_title_tooltip(&format!("Reasoning · {label}"), true, |ui, width, icons| {
            let node = ReasoningNode {
                text: &text,
                phases: Some(1),
                open: false,
                width,
                id,
            };
            assert!(!draw_reasoning_node(ui, &node, palette, Language::English, icons, None));
        });
    }

    #[test]
    fn clicking_an_elided_tool_title_only_opens_a_real_body() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        barehand_ui::motion::set_enabled(&ctx, false);
        ctx.all_styles_mut(|s| s.interaction.tooltip_delay = 0.0);
        let mut state = ConversationUiState::default();
        let pos = Pos2::new(34.0, 12.0);
        let id = Symbol::Live(0);
        let args = serde_json::json!({"description": "A long tool description with a status", "command": "\r\n"});
        for (output, open) in [("", false), ("first result", true), ("first result", false)] {
            for click in [false, false, false, true] {
                let mut events = vec![egui::Event::PointerMoved(pos)];
                if click {
                    events.extend([true, false].map(|pressed| egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }));
                }
                ctx.run_ui(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        let row = ToolRow {
                            header: Id::unique("click-tool"),
                            id,
                            name: "shell",
                            args: &args,
                            result: None,
                            live_output: Some(output),
                            sleep_remaining: None,
                            find_target: None,
                        };
                        draw_tool(
                            ui,
                            row,
                            140.0,
                            Palette::light(),
                            Language::English,
                            &mut IconCache::default(),
                            &mut state,
                        );
                    },
                )
                .drop_without_applying_deltas();
            }
            assert_eq!(state.open_tools.contains(&id), open);
            assert_eq!(state.tool_cards.contains_key(&id), open);
        }
    }

    #[test]
    fn working_header_label_dissolves_and_never_squeezes_counts_or_clock() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let palette = Palette::light();
        let id = Id::unique("header-label-dissolve-test");
        let header = |time: f64, width: f32, label: &str| -> Vec<(String, egui::Vec2, Color32)> {
            let input = egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(700.0, 300.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let fold = Fold::timeline(ui.ctx(), id, true, WORK_SECONDS);
                draw_work_header(
                    ui,
                    (label, " · 12 failed · 3s"),
                    &fold,
                    width,
                    palette,
                    id,
                    &mut IconCache::default(),
                );
            });
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => {
                        Some((text.galley.text().to_owned(), text.galley.size(), text.fallback_color))
                    }
                    _ => None,
                })
                .collect()
        };
        let counts_w = |rows: &[(String, egui::Vec2, Color32)]| {
            rows.iter()
                .find(|(text, _, _)| text == " · 12 failed · 3s")
                .map_or(0.0, |(_, size, _)| size.x)
        };
        let long_label = "Inspecting every module in the repository and reading every single test file carefully";
        let wide = header(0.0, 600.0, long_label);
        let narrow = header(0.02, 240.0, long_label);
        let label_w = |rows: &[(String, egui::Vec2, Color32)]| {
            rows.iter()
                .find(|(text, _, _)| text == long_label)
                .map_or(0.0, |(_, size, _)| size.x)
        };
        assert!(
            label_w(&narrow) < label_w(&wide) - 50.0,
            "long label truncates to fit the narrow row"
        );
        assert!(
            label_w(&narrow) <= 240.0 - counts_w(&narrow),
            "label leaves room for the chevron and counts"
        );
        assert!(
            (counts_w(&narrow) - counts_w(&wide)).abs() < 0.01 && counts_w(&narrow) > 0.0,
            "counts and clock never shrink when the label gets long"
        );

        let old_label = "Running unit tests";
        let new_label = "Editing source files";
        let _ = header(0.1, 500.0, old_label);
        let _ = header(0.12, 500.0, new_label);
        let mid = header(0.13, 500.0, new_label);
        let t_enter = f64::from(barehand_ui::motion::ENTER_SECONDS);
        let rest = header(0.13 + t_enter, 500.0, new_label);
        assert!(
            mid.iter()
                .any(|(text, _, ink)| text == old_label && ink.a() > 0 && ink.a() < 255)
                && mid
                    .iter()
                    .any(|(text, _, ink)| text == new_label && ink.a() > 0 && ink.a() < 255),
            "header label crossfades between stage sentences: {mid:?}"
        );
        assert!(
            rest.iter().all(|(text, _, _)| text != old_label),
            "old header label is gone after the dissolve clock settles: {rest:?}"
        );
        barehand_ui::motion::set_enabled(&ctx, false);
    }

    #[test]
    fn a_failed_turn_receipt_paints_a_red_tinted_rounded_ground_behind_plain_ink() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let palette = Palette::light();
        let tint = palette.bg.lerp_to_gamma(palette.red, 0.09);
        let mut icons = IconCache::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(500.0);
            draw_turn_end(
                ui,
                &ConvItem::TurnEnd {
                    status: "error".into(),
                    summary: "Model request failed with a timeout".into(),
                    ts: 0.0,
                },
                false,
                500.0,
                &LogStyle {
                    palette,
                    ..test_log_style()
                },
                &mut icons,
                Id::unique("failed-ground-test"),
            );
        });
        output.textures_delta.clear();
        let ground_index = output.shapes.iter().position(|shape| {
            matches!(
                &shape.shape,
                egui::Shape::Rect(rect)
                    if rect.fill == tint
                        && rect.corner_radius.nw == barehand_ui::theme::ROW_RADIUS as u8
                        && rect.rect.width() > 490.0
            )
        });
        let text_index = output.shapes.iter().position(|shape| {
            matches!(
                &shape.shape,
                egui::Shape::Text(text) if text.galley.text().contains("Model request failed with a timeout")
            )
        });
        assert!(ground_index.is_some(), "the receipt has a low-alpha red rounded ground");
        let (Some(ground), Some(text)) = (ground_index, text_index) else {
            panic!("expected both ground and receipt text");
        };
        assert!(ground < text, "ground is painted behind the words");
        assert!(
            !matches!(&output.shapes[text].shape, egui::Shape::Text(text) if text.fallback_color == palette.red),
            "the words stay normal ink, not red"
        );
        barehand_ui::motion::set_enabled(&ctx, false);
    }

    #[test]
    fn timeline_headers_share_one_optical_axis_in_both_palettes() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        for (palette, language) in [
            (Palette::light(), Language::English),
            (Palette::dark(), Language::Chinese),
        ] {
            for scale in [1.0, 1.25, 1.5, 2.0] {
                ctx.set_pixels_per_point(scale);
                for width in [180.0, 360.0, 760.0] {
                    let mut icons = IconCache::new();
                    let mut state = ConversationUiState::default();
                    let mut left = 0.0;
                    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        left = ui.cursor().left();
                        let mut timeline = Timeline::default();
                        timeline.connect(ui, palette.hair);
                        draw_reasoning_node(
                            ui,
                            &ReasoningNode {
                                text: if width == 180.0 { "" } else { "**排查 Glyphs**" },
                                phases: None,
                                open: false,
                                width,
                                id: Id::unique("axis-reasoning"),
                            },
                            palette,
                            language,
                            &mut icons,
                            None,
                        );
                        timeline.connect(ui, palette.hair);
                        for (key, args) in [
                            (
                                "t1",
                                serde_json::json!({"description":"检查 alignment · gyp", "command":"pwd"}),
                            ),
                            ("t2", serde_json::json!({"command":"git log -p 路径"})),
                        ] {
                            draw_tool(
                                ui,
                                ToolRow {
                                    find_target: None,
                                    header: Id::unique(("axis-tool", key)),
                                    id: test_symbol(key),
                                    name: "shell",
                                    args: &args,
                                    result: Some(&ToolResultInfo {
                                        sleep_end: None,
                                        duration_ms: 0,
                                        result: "ok".into(),
                                        exit_code: Some(0),
                                        killed: false,
                                        cancelled: false,
                                    }),
                                    live_output: None,
                                    sleep_remaining: None,
                                },
                                width,
                                palette,
                                language,
                                &mut IconCache::default(),
                                &mut state,
                            );
                            timeline.connect(ui, palette.hair);
                        }
                        draw_note(ui, "Waiting for network", width, palette.amber);
                    });
                    output.textures_delta.clear();
                    let mut dots = Vec::new();
                    let mut links = Vec::new();
                    let atlas = ctx.fonts(|fonts| fonts.image());
                    let mut labels = 0;
                    for shape in &output.shapes {
                        match &shape.shape {
                            egui::Shape::Circle(dot) if dot.stroke.width > 0.0 => {
                                if dots.last() != Some(&dot.center) {
                                    dots.push(dot.center);
                                }
                            }
                            egui::Shape::LineSegment { points, .. } => links.push(*points),
                            egui::Shape::Text(text) => {
                                // Measure the displayed glyphs, not the font's logical line box.
                                let center = crate::test_support::text_body(text, &atlas, scale).center().y;
                                let dot = dots.last().unwrap();
                                assert!(
                                    (dot.y * scale - center).abs() <= 0.51,
                                    "{scale}x {:?}: ink at {center}, dot at {dot:?}",
                                    text.galley.text()
                                );
                                labels += 1;
                            }
                            _ => {}
                        }
                    }
                    assert_eq!(dots.len(), 4);
                    assert_eq!(labels, 6, "four titles and both tool statuses");
                    assert_eq!(links.len(), 3);
                    for (link, pair) in links.iter().zip(dots.windows(2)) {
                        assert_eq!((link[0].x, link[1].x), (pair[0].x, pair[1].x));
                        assert!(pair[0].y < link[0].y && link[0].y < link[1].y && link[1].y < pair[1].y);
                    }
                    for shape in &output.shapes {
                        if let egui::Shape::Circle(dot) = &shape.shape {
                            // At maximum log width the composer and its bottom shield start at `left`.
                            assert!(dot.center.x - dot.radius - dot.stroke.width * 0.5 >= left + 1.0 / scale);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn find_hit_is_a_weak_wash_on_the_matched_text() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = vec![
            text_user("first row", 0),
            ConvItem::Assistant {
                text: "second row".into(),
                ts: 1.0,
                final_reply: true,
                decode_tps: None,
            },
        ];
        let mut state = ConversationUiState::default();
        let expected = Palette::light().find_highlight();
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, 0.0, 72.0),
            None,
            Vec::new(),
            Some(("second", 1, 0)),
        );
        let washed: Vec<_> = shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == expected => Some(rect.rect),
                _ => None,
            })
            .collect();
        assert!(!washed.is_empty(), "the matched text was not highlighted: {washed:?}");
        assert!(
            washed.iter().all(|rect| rect.width() < 499.0),
            "the highlight covered a whole block instead of the matched text: {washed:?}"
        );
        assert!(
            state.find_target_rect.is_some_and(|rect| rect.width() < 499.0),
            "the current match has a text-level scroll target"
        );

        let (_, _, plain) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, 0.0, 72.0),
            None,
            Vec::new(),
            None,
        );
        assert!(
            !plain
                .iter()
                .any(|shape| { matches!(&shape.shape, egui::Shape::Rect(rect) if rect.fill == expected) })
        );
    }

    #[test]
    fn find_highlights_fade_in_and_the_current_match_eases_its_tint() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let items = vec![
            text_user("first row", 0),
            ConvItem::Assistant {
                text: "second row second".into(),
                ts: 1.0,
                final_reply: true,
                decode_tps: None,
            },
        ];
        let palette = Palette::light();
        let base = palette.find_highlight();
        let current = Color32::from_rgba_unmultiplied(
            palette.amber.r(),
            palette.amber.g(),
            palette.amber.b(),
            palette.select.a(),
        );
        let fills = |shapes: &[egui::epaint::ClippedShape]| -> Vec<Color32> {
            shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Rect(rect) => Some(rect.fill),
                    _ => None,
                })
                .collect()
        };
        let mut state = ConversationUiState::default();
        let render = |time: f64, state: &mut ConversationUiState, ordinal: usize| {
            render_find_frame(
                &ctx,
                &items,
                state,
                FindFrame::new(500.0, 0.0, 72.0).at_time(time),
                None,
                Vec::new(),
                Some(("second", 1, ordinal)),
            )
            .2
        };
        let enter = f64::from(barehand_ui::motion::ENTER_SECONDS);
        // The frame a match first appears paints nothing: the highlight fades in on the entrance
        // clock instead of flashing on whole.
        let first = fills(&render(0.0, &mut state, 0));
        assert!(!first.contains(&base) && !first.contains(&current), "{first:?}");
        let half = barehand_ui::motion::ease(0.5);
        let mid = fills(&render(enter * 0.5, &mut state, 0));
        assert!(mid.contains(&base.gamma_multiply(half)), "{mid:?}");
        assert!(mid.contains(&current.gamma_multiply(half)), "{mid:?}");
        let settled = fills(&render(enter, &mut state, 0));
        assert!(settled.contains(&base), "{settled:?}");
        assert!(settled.contains(&current), "{settled:?}");

        // Stepping to the other match moves the stronger tint on the control clock: a partial tint
        // on the first frame, the full stronger amber once it settles.
        let step = fills(&render(enter + 0.02, &mut state, 1));
        assert!(
            step.contains(&base),
            "the newly current match keeps its base wash: {step:?}"
        );
        assert!(
            !step.contains(&current),
            "the stronger tint must ease in rather than snap: {step:?}"
        );
        let mut tinted = false;
        for frame in 1..=12 {
            let shapes = fills(&render(enter + 0.02 + frame as f64 * 0.02, &mut state, 1));
            tinted |= shapes.contains(&current);
        }
        assert!(tinted, "the stronger tint settles on the current match");
        barehand_ui::motion::set_enabled(&ctx, false);
    }

    fn find_highlight_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<Rect> {
        let expected = Palette::light().find_highlight();
        shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == expected => Some(rect.rect),
                _ => None,
            })
            .collect()
    }

    fn text_shape_rect(shapes: &[egui::epaint::ClippedShape], text: &str) -> Rect {
        shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(Rect::from_min_size(shape.pos, shape.galley.size()))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing text shape {text:?}"))
    }

    #[test]
    fn reply_time_includes_decode_rate_and_stays_out_of_find() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let time = barehand_platform::system::local_hhmm(1.0);
        for (rate, label) in [
            (Some(DecodeRate::Measured(23.75)), "23.8 tok/s"),
            (Some(DecodeRate::Estimated(12.25)), "~12.2 tok/s"),
            (None, "Decode TPS not available"),
        ] {
            let items = [ConvItem::Assistant {
                text: "reply".into(),
                ts: 1.0,
                final_reply: true,
                decode_tps: rate,
            }];
            let (_, _, shapes) = render_find_frame(
                &ctx,
                &items,
                &mut ConversationUiState::default(),
                FindFrame::new(360.0, 0.0, 0.0),
                None,
                Vec::new(),
                Some((label, 0, 0)),
            );
            assert!(text_shape_rect(&shapes, &format!("{time} · {label}")).right() <= 360.0);
            assert!(find_highlight_rects(&shapes).is_empty());
        }
    }

    #[test]
    fn narrow_reply_keeps_the_clock_when_decode_status_does_not_fit() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let items = [ConvItem::Assistant {
            text: "reply".into(),
            ts: 1.0,
            final_reply: true,
            decode_tps: None,
        }];
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut ConversationUiState::default(),
            FindFrame::new(180.0, 0.0, 0.0),
            None,
            Vec::new(),
            None,
        );
        assert!(text_shape_rect(&shapes, &barehand_platform::system::local_hhmm(1.0)).right() <= 180.0);
    }

    #[test]
    fn user_send_time_shares_the_hover_row_but_is_not_searchable() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut state = ConversationUiState::default();
        let time = barehand_platform::system::local_hhmm(1.0);
        let items = [text_user("sent", 0)];
        let mut frame = |events| {
            render_find_frame(
                &ctx,
                &items,
                &mut state,
                FindFrame::new(400.0, 0.0, 0.0),
                None,
                events,
                Some((&time, 0, 0)),
            )
        };
        let (before, _, quiet) = frame(vec![]);
        let target = text_shape_rect(&quiet, "sent").center();
        assert!(
            !quiet
                .iter()
                .any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == time))
        );
        let (after, _, hovered) = frame(vec![egui::Event::PointerMoved(target)]);
        assert_eq!(before, after);
        assert!(text_shape_rect(&hovered, &time).right() < 348.0);
        assert!(find_highlight_rects(&hovered).is_empty());
    }

    #[test]
    fn find_highlight_skips_markdown_code_line_numbers() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = vec![ConvItem::Assistant {
            text: "Before:\n\n```rust\n1\n2\n3\n```\n".into(),
            ts: 1.0,
            final_reply: true,
            decode_tps: None,
        }];
        let mut state = ConversationUiState::default();
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, 0.0, 72.0),
            None,
            Vec::new(),
            Some(("1", 0, 0)),
        );
        let highlights = find_highlight_rects(&shapes);
        assert!(!highlights.is_empty(), "the code line is highlighted");
        let ones: Vec<Rect> = shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(shape) if shape.galley.text() == "1" => {
                    Some(Rect::from_min_size(shape.pos, shape.galley.size()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(ones.len(), 2, "one gutter number and one code line: {ones:?}");
        let number = ones.iter().min_by(|a, b| a.min.x.total_cmp(&b.min.x)).copied().unwrap();
        let code = ones.iter().max_by(|a, b| a.min.x.total_cmp(&b.min.x)).copied().unwrap();
        assert!(highlights.iter().any(|rect| rect.intersects(code)), "{highlights:?}");
        assert!(
            highlights.iter().all(|rect| !rect.intersects(number)),
            "the gutter number is not the matched code: {highlights:?}"
        );
        assert!(
            state
                .find_target_rect
                .is_some_and(|rect| rect.intersects(code) && !rect.intersects(number)),
            "{:?}",
            state.find_target_rect
        );
    }

    #[test]
    fn find_highlight_skips_the_folded_turn_header_duration() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = vec![
            text_user("question", 0),
            ConvItem::Reasoning {
                text: "reasoning".into(),
                phases: Some(1),
                ts: 0.0,
            },
            ConvItem::Assistant {
                text: "step 3".into(),
                ts: 1.0,
                final_reply: false,
                decode_tps: None,
            },
            ConvItem::Assistant {
                text: "done".into(),
                ts: 3.0,
                final_reply: true,
                decode_tps: None,
            },
        ];
        let mut state = ConversationUiState::default();
        let turn = folded_turns(&items).remove(0);
        assert_eq!(worked_label(&turn, Language::English), "Worked for 3s");
        state.open_work.insert(turn.turn_key());
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, 0.0, 72.0),
            None,
            Vec::new(),
            Some(("3", 2, 0)),
        );
        let highlights = find_highlight_rects(&shapes);
        let header = text_shape_rect(&shapes, "Worked for 3s");
        let content = text_shape_rect(&shapes, "step 3");
        assert!(highlights.iter().any(|rect| rect.intersects(content)), "{highlights:?}");
        assert!(
            highlights.iter().all(|rect| !rect.intersects(header)),
            "the Worked duration is chrome, not a reply match: {highlights:?}"
        );
    }

    #[test]
    fn steer_spacing_preserves_soft_wraps_blank_lines_and_source_text() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        ctx.run_ui(Default::default(), |_| {
            let text = "A line long enough to wrap\n第二段\n\nAlready spaced";
            let original = layout_text(
                &ctx,
                text,
                fonts::font_named(13.5, fonts::READING),
                Color32::WHITE,
                80.0,
                Some(21.0),
            );
            let mut spaced = original.clone();
            space_steer_paragraphs(&mut spaced);
            assert_eq!(spaced.text(), text);
            assert_eq!(spaced.size().y, original.size().y + 6.0);
            let end = original.rows.iter().position(|r| r.ends_with_newline).unwrap();
            assert!(end > 0);
            for (i, (a, b)) in original.rows.iter().zip(&spaced.rows).enumerate() {
                assert_eq!(b.pos.y - a.pos.y, if i > end { 6.0 } else { 0.0 });
            }
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn steering_between_work_and_a_final_reply_remains_visible_and_searchable() {
        let items = vec![
            user("question", 0, false),
            tool("before", 2.0, None),
            ConvItem::Steer {
                text: "keep this instruction".into(),
                images: Vec::new(),
                audio: Vec::new(),
                files: Vec::new(),
                ts: 3.0,
            },
            tool("after", 4.0, None),
            ConvItem::Assistant {
                text: "done".into(),
                ts: 5.0,
                final_reply: true,
                decode_tps: None,
            },
            turn_end("replied"),
        ];
        let mut state = ConversationUiState::default();
        reveal_find_target(&items, 2, &mut state);
        assert!(state.open_steers.contains(&2));
        assert!(state.open_work.is_empty());
        assert_eq!(state.structure.runs[0].end, 2);
        assert_eq!(state.structure.folded[0].start, 3);
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, 0.0, 72.0),
            None,
            Vec::new(),
            Some(("instruction", 2, 0)),
        );
        let instruction = text_shape_rect(&shapes, "keep this instruction");
        assert!(
            find_highlight_rects(&shapes)
                .iter()
                .any(|rect| rect.intersects(instruction))
        );
    }

    #[test]
    fn find_reveal_opens_the_folded_turn_and_the_tool_card() {
        let items = vec![
            user("question", 0, false),
            ConvItem::Assistant {
                text: "checking".into(),
                ts: 2.0,
                final_reply: false,
                decode_tps: None,
            },
            find_tool_item("t1", "result"),
            ConvItem::Assistant {
                text: "answer".into(),
                ts: 4.0,
                final_reply: true,
                decode_tps: None,
            },
            turn_end("replied"),
        ];
        let mut state = ConversationUiState::default();
        reveal_find_target(&items, 1, &mut state);
        assert!(
            state.open_work.contains(&WorkKey::Turn { start: 1, end: 3 }),
            "{:?}",
            state.open_work
        );
        reveal_find_target(&items, 2, &mut state);
        assert!(state.open_work.contains(&WorkKey::Turn { start: 1, end: 3 }));
        assert!(state.open_tools.contains(&test_symbol("t1")));
    }

    #[test]
    fn revealing_a_collapsed_tool_or_reasoning_requests_a_layout_remeasure() {
        let items = vec![
            text_user("question", 0),
            ConvItem::Reasoning {
                text: "needle in thought".into(),
                phases: None,
                ts: 1.0,
            },
            tool(
                "t-tool",
                2.0,
                Some(ToolResultInfo {
                    result: "needle in output".into(),
                    ..Default::default()
                }),
            ),
            ConvItem::Assistant {
                text: "final".into(),
                ts: 3.0,
                final_reply: true,
                decode_tps: None,
            },
        ];
        let mut state = ConversationUiState::default();
        reveal_find_target(&items, 1, &mut state);
        assert!(
            state.layout.disclosures_changed,
            "expanding reasoning must trigger relayout"
        );
        state.layout.disclosures_changed = false;
        reveal_find_target(&items, 2, &mut state);
        assert!(
            state.layout.disclosures_changed,
            "expanding a tool card must trigger relayout"
        );
    }

    /// A shell-shaped tool item whose header shows a description and whose command is painted in
    /// the opened body, with the given raw output.
    fn find_tool_item(id: &str, result: &str) -> ConvItem {
        ConvItem::Tool {
            id: test_symbol(id),
            name: "shell".to_owned(),
            args: serde_json::json!({"description": "Run the release script", "command": "cargo run --release"}),
            result: Some(ToolResultInfo {
                result: result.to_owned(),
                exit_code: Some(0),
                ..Default::default()
            }),
            ts: 2.0,
        }
    }

    /// `[question, tool, "next question"]`: the tool sits alone between two plain user messages,
    /// its own mid-history tool run, with no folded turn and no trailing live group. Index 1.
    fn find_tool_items(id: &str, result: &str) -> Vec<ConvItem> {
        vec![
            text_user("question", 0),
            find_tool_item(id, result),
            text_user("next question", 1),
        ]
    }

    /// Open the tool run the fixture places at index 1 (what `reveal_find_target` does for a hit
    /// in work), so the card body is painted by the normal render path.
    fn open_find_tool_run(state: &mut ConversationUiState, items: &[ConvItem]) {
        for run in work_runs(items) {
            state.open_work.insert(run.run_key());
        }
    }

    fn current_find_color() -> Color32 {
        let palette = Palette::light();
        Color32::from_rgba_unmultiplied(
            palette.amber.r(),
            palette.amber.g(),
            palette.amber.b(),
            palette.select.a(),
        )
    }

    /// The `find` tuple for the one occurrence of `query` in `items`.
    fn unique_find_hit(items: &[ConvItem], query: &str) -> (usize, usize) {
        let mut find = super::super::find::State {
            open: true,
            query: query.to_owned(),
            include_work: true,
            ..Default::default()
        };
        while find.refresh_budgeted(items, usize::MAX) {}
        assert_eq!(find.counter(), "1/1", "the query must have exactly one occurrence");
        find.hit().expect("a unique hit resolves")
    }

    #[test]
    fn merge_forced_line_keeps_sorted_order_and_skips_duplicates() {
        let rows = [2usize, 5, 9];
        assert_eq!(
            merge_forced_line(rows.into_iter(), Some(0)).collect::<Vec<_>>(),
            vec![0, 2, 5, 9]
        );
        assert_eq!(
            merge_forced_line(rows.into_iter(), Some(5)).collect::<Vec<_>>(),
            vec![2, 5, 9]
        );
        assert_eq!(
            merge_forced_line(rows.into_iter(), Some(7)).collect::<Vec<_>>(),
            vec![2, 5, 7, 9]
        );
        assert_eq!(
            merge_forced_line(rows.into_iter(), Some(20)).collect::<Vec<_>>(),
            vec![2, 5, 9, 20]
        );
        assert_eq!(
            merge_forced_line(rows.into_iter(), None).collect::<Vec<_>>(),
            vec![2, 5, 9]
        );
        assert_eq!(merge_forced_line([].into_iter(), Some(3)).collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn find_materializes_a_distant_virtualized_tool_output_line_without_painting_the_whole_output() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut output = String::new();
        for line in 0..4_000 {
            if line == 3_850 {
                output.push_str("distant token targetlineunique here\n");
            } else {
                output.push_str(&format!("output line {line} with ordinary text\n"));
            }
        }
        let items = find_tool_items("late-find", &output);
        let (find_target, ordinal) = unique_find_hit(&items, "targetlineunique");
        assert_eq!(find_target, 1);
        let mut state = ConversationUiState::default();
        state.open_tools.insert(test_symbol("late-find"));
        open_find_tool_run(&mut state, &items);
        // Lay the card out once to learn where its run header lands, then put that header near the
        // top of the 600-point viewport for the find frame: the target output line is thousands
        // of points below it, outside the bands the card normally paints. (The warm-up render
        // itself is at the bottom of the big card, where the line is inside the bands.)
        let _ = render_with_menu(&ctx, &items, &mut state, 500.0, 0.0, None, Vec::new());
        let tool_top = state.item_content_top(find_target).expect("item top laid out");
        let origin_y = 20.0 - tool_top + 12.0;
        // A find frame with no target at this origin must not paint the distant line: the line is
        // outside the virtualized bands, so only the forced target can bring it in.
        let (_, _, no_find_shapes) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, origin_y, 72.0),
            None,
            Vec::new(),
            None,
        );
        assert!(
            !no_find_shapes
                .iter()
                .any(|shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text().contains("targetlineunique"))),
            "the distant line must be outside the virtualized bands without find"
        );
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, origin_y, 72.0),
            None,
            Vec::new(),
            Some(("targetlineunique", find_target, ordinal)),
        );
        let current = current_find_color();
        let strong: Vec<Rect> = shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == current => Some(rect.rect),
                _ => None,
            })
            .collect();
        // Only highlights that fall inside the viewport are painted; the target rect is the
        // record the overlay computes even when the match is offscreen.
        let exact = state
            .find_target_rect
            .expect("the distant match resolves an exact text rectangle");
        assert!(
            exact.width() > 0.0 && exact.width() < 400.0,
            "target rect {exact:?} must cover the token glyphs, not a whole block"
        );
        // The target line is the token line, thousands of points below the card header: the
        // header's description box is near the top of the viewport, while the target is far below.
        let header = text_shape_rect(&shapes, "Run the release script");
        assert!(
            exact.top() > header.bottom() + 1000.0,
            "target {exact:?} must be the distant output line, not the header {header:?}"
        );
        assert!(
            strong.iter().all(|rect| rect.top() >= header.bottom()),
            "no strong highlight on the header: {strong:?}"
        );
        // Virtualization stays: only the band rows plus the one forced line are painted, not the
        // thousands of logical lines in the card.
        let painted_lines = shapes
            .iter()
            .filter(|shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text().starts_with("output line ")))
            .count();
        assert!(
            painted_lines < 50,
            "the card must not paint the whole output, painted {painted_lines} lines"
        );
        // The header and command are painted and searchable too, but the target is the distant
        // output line, thousands of points below them.
        let header = text_shape_rect(&shapes, "Run the release script");
        assert!(
            header.bottom() < exact.top(),
            "the target is below the item header: {exact:?} vs {header:?}"
        );
    }

    #[test]
    fn find_maps_a_bare_tool_name_hit_once_so_ordinal_one_is_the_first_output_hit() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut output = String::new();
        for line in 0..5_100 {
            if line == 5_000 {
                output.push_str("needle on the five-thousandth line\n");
            } else {
                output.push_str(&format!("ordinary output row {line}\n"));
            }
        }
        // Neither description nor command: the header is the bare tool name "needle".
        let items = vec![
            text_user("look", 0),
            ConvItem::Tool {
                id: test_symbol("bare-needle-find"),
                name: "needle".to_owned(),
                args: serde_json::json!({}),
                result: Some(ToolResultInfo {
                    result: output,
                    exit_code: Some(0),
                    ..Default::default()
                }),
                ts: 1.0,
            },
        ];
        let mut find = super::super::find::State {
            open: true,
            query: "needle".into(),
            include_work: true,
            ..Default::default()
        };
        while find.refresh_budgeted(&items, usize::MAX) {}
        assert_eq!(find.counter(), "1/2", "bare name header plus one output match");
        find.next();
        let (item_index, ordinal) = find.hit().expect("second hit resolves");
        assert_eq!((item_index, ordinal), (1, 1));

        // Direct mapping through the helper `render` uses: name counted once, not twice.
        let mapped = find
            .resolved_hit(&items)
            .unwrap()
            .output
            .expect("ordinal 1 maps to the first output hit, not swallowed by a second name slot");
        assert_eq!((mapped.line, mapped.occurrence), (5_000, 0));

        let mut state = ConversationUiState::default();
        reveal_find_target(&items, item_index, &mut state);
        let _ = render_with_menu(&ctx, &items, &mut state, 500.0, 0.0, None, Vec::new());
        let item_top = state.item_content_top(item_index).expect("item top laid out");
        let origin_y = 20.0 - item_top;
        let (_, _, _) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, origin_y, 72.0),
            None,
            Vec::new(),
            Some(("needle", item_index, ordinal)),
        );
        let exact = state
            .find_target_rect
            .expect("distant bare-tool output hit resolves exact rect");
        let screen_top = state.item_top(item_index).expect("item screen top");
        assert!(
            exact.width() > 0.0 && exact.width() < 200.0,
            "target rect covers glyphs: {exact:?}"
        );
        assert!(
            exact.top() > screen_top + 80_000.0,
            "target {exact:?} is line 5000 of output, far below the header at {screen_top}"
        );
    }

    #[test]
    fn find_forces_a_multiline_query_near_the_end_of_virtualized_output() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut output = String::new();
        for line in 0..5_000 {
            if line == 4_988 {
                output.push_str("prefix alpha\n");
            } else if line == 4_989 {
                output.push_str("beta suffix\n");
            } else {
                output.push_str(&format!("ordinary output row {line}\n"));
            }
        }
        let items = find_tool_items("multiline-late-find", &output);
        let mut find = super::super::find::State {
            open: true,
            query: "alpha\nbeta".into(),
            include_work: true,
            ..Default::default()
        };
        while find.refresh_budgeted(&items, usize::MAX) {}
        assert_eq!(find.counter(), "1/1", "cross-line match inside output counts once");
        let (item_index, ordinal) = find.hit().expect("multiline hit resolves");
        assert_eq!((item_index, ordinal), (1, 0));

        let mapped = find
            .resolved_hit(&items)
            .unwrap()
            .output
            .expect("multiline query maps to its starting output line");
        assert_eq!((mapped.line, mapped.range), (4_988, Some((7, 12))));

        let mut state = ConversationUiState::default();
        state.open_tools.insert(test_symbol("multiline-late-find"));
        open_find_tool_run(&mut state, &items);
        let _ = render_with_menu(&ctx, &items, &mut state, 500.0, 0.0, None, Vec::new());
        let item_top = state.item_content_top(item_index).expect("item top laid out");
        let origin_y = 20.0 - item_top;
        let (_, _, _) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, origin_y, 72.0),
            None,
            Vec::new(),
            Some(("alpha\nbeta", item_index, ordinal)),
        );
        let exact = state
            .find_target_rect
            .expect("multiline match produces an exact target rectangle on its starting line");
        assert!(
            exact.width() > 10.0 && exact.width() < 120.0,
            "target rect covers the 'alpha' portion glyphs: {exact:?}"
        );
        assert!(
            exact.top() > state.item_top(item_index).unwrap_or_default() + 80_000.0,
            "target {exact:?} is the distant starting line, not the card header near {item_top}"
        );
    }

    #[test]
    fn find_current_match_ignores_earlier_visible_matches_in_incomplete_virtualized_output() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        // Two early lines match near the top of the card, and one line far below carries a long
        // phrase that crosses a wrap boundary inside the narrow output column. The card paints
        // only the viewport band plus the forced target, so the global ordinal among the painted
        // shapes (0 = first early line) differs from the search ordinal (2 = the distant line).
        let output = concat!(
            "match early one\n",
            "match early two\n",
            "filler line\nfiller line\nfiller line\nfiller line\nfiller line\n",
            "prefix words then wrapped phrase that is deliberately long enough that it cannot ",
            "fit on a single visual row inside the narrow output column of this card x"
        );
        let query = "wrapped phrase that is deliberately long enough";
        let items = find_tool_items("wrapped-find", output);
        let mut find = super::super::find::State {
            open: true,
            query: query.into(),
            include_work: true,
            ..Default::default()
        };
        while find.refresh_budgeted(&items, usize::MAX) {}
        assert_eq!(
            find.counter(),
            "1/1",
            "only the distant line carries the wrapped phrase"
        );
        let (find_target, ordinal) = find.hit().expect("the wrapped occurrence resolves");
        assert_eq!((find_target, ordinal), (1, 0));

        let mut state = ConversationUiState::default();
        state.open_tools.insert(test_symbol("wrapped-find"));
        open_find_tool_run(&mut state, &items);
        let _ = render_with_menu(&ctx, &items, &mut state, 320.0, 0.0, None, Vec::new());
        let top = state.item_content_top(find_target).expect("item top laid out");
        let origin_y = 20.0 - top + 12.0;
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(320.0, origin_y, 72.0),
            None,
            Vec::new(),
            Some((query, find_target, ordinal)),
        );
        let current = current_find_color();
        let strong: Vec<Rect> = shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == current => Some(rect.rect),
                _ => None,
            })
            .collect();
        assert!(
            !strong.is_empty(),
            "the distant occurrence is highlighted strongly: {strong:?}"
        );
        let early = text_shape_rect(&shapes, "match early one");
        assert!(
            strong.iter().all(|rect| rect.top() >= early.bottom()),
            "the strong highlight must not fall on the early visible lines: {strong:?} vs {early:?}"
        );
        // The wrapped phrase spans more than one visual row; its highlight covers every row and
        // the recorded target rect is the union the app centers.
        let exact = state
            .find_target_rect
            .expect("the wrapped match resolves an exact text rectangle");
        assert!(
            exact.top() >= early.bottom(),
            "the target rect is on the distant wrapped line"
        );
        assert!(
            strong.iter().all(|rect| rect.width() < 320.0),
            "the highlight covers the glyphs, not a whole block: {strong:?}"
        );
        // The wrapped phrase spans rows: the highlight is split across one visual row per
        // wrapped segment, at distinct tops, all beyond the early visible lines. The recorded
        // target rect is the first segment's rect (the app centers the match from its top).
        let rows: std::collections::HashSet<i32> = strong
            .iter()
            .filter(|rect| rect.top() >= exact.top() - 0.5)
            .map(|rect| (rect.top() * 2.0) as i32)
            .collect();
        assert!(
            rows.len() >= 2,
            "the wrapped phrase highlights its visual rows: strong {strong:?}, target {exact:?}"
        );
    }

    #[test]
    fn repeated_tool_lines_have_distinct_highlights_even_when_the_galley_is_shared() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = find_tool_items("same-line", &"中文 repeat\n".repeat(1_000));
        let mut state = ConversationUiState::default();
        reveal_find_target(&items, 1, &mut state);
        for ordinal in [0, 2, 950] {
            let (_, _, shapes) = render_find_frame(
                &ctx,
                &items,
                &mut state,
                FindFrame::new(500.0, 0.0, 72.0),
                None,
                vec![],
                Some(("repeat", 1, ordinal)),
            );
            let row = state.find_output_painted.as_ref().expect("target row");
            let target = state
                .find_target_rect
                .expect("a repeated match still gets its own target");
            assert!(
                (target.top() - row.pos.y).abs() < 2.0,
                "{ordinal}: {target:?} vs {:?}",
                row.pos
            );
            let strong = shapes
                .iter()
                .filter(|shape| matches!(&shape.shape, egui::Shape::Rect(rect) if rect.fill == current_find_color()))
                .count();
            assert_eq!(
                strong,
                usize::from(ordinal != 950),
                "each visible target should be painted once"
            );
        }
    }

    #[test]
    fn find_unpainted_output_target_does_not_pick_a_visible_occurrence_as_current() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let current_fill = current_find_color();
        let output = "match early one\nmatch early two";
        let items = find_tool_items("closed-find", output);
        let mut find = super::super::find::State {
            open: true,
            query: "match".into(),
            include_work: true,
            ..Default::default()
        };
        while find.refresh_budgeted(&items, usize::MAX) {}
        assert_eq!(find.counter(), "1/2", "two matches in the output only");
        let (find_target, ordinal) = find.hit().expect("first occurrence resolves");
        let mut state = ConversationUiState::default();
        // The card stays closed: the target line is not painted, so nothing may become current.
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, 0.0, 72.0),
            None,
            Vec::new(),
            Some(("match", find_target, ordinal)),
        );
        let current = current_find_color();
        assert!(
            !shapes
                .iter()
                .any(|shape| matches!(&shape.shape, egui::Shape::Rect(rect) if rect.fill == current)),
            "a closed card paints no strong highlight"
        );
        // A header/command hit is not a virtualized output target: once the card is open, the
        // command match resolves against the body, without forcing an output row.
        let command_query = "run --release";
        let mut command_find = super::super::find::State {
            open: true,
            query: command_query.into(),
            include_work: true,
            ..Default::default()
        };
        while command_find.refresh_budgeted(&items, usize::MAX) {}
        let (command_target, command_ordinal) = command_find.hit().expect("the command occurrence resolves");
        assert_eq!((command_target, command_ordinal), (1, 0));
        state.open_tools.insert(test_symbol("closed-find"));
        open_find_tool_run(&mut state, &items);
        let (_, _, shapes) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, 0.0, 72.0),
            None,
            Vec::new(),
            Some((command_query, command_target, command_ordinal)),
        );
        let command = text_shape_rect(&shapes, "cargo run --release");
        let exact = state.find_target_rect.expect("the command match resolves");
        assert!(
            exact.intersects(command),
            "a command hit is painted normally: {exact:?} vs {command:?}"
        );
        let strong: Vec<Rect> = shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == current_fill => Some(rect.rect),
                _ => None,
            })
            .collect();
        assert!(
            strong.iter().all(|rect| rect.intersects(command) || rect.top() < 0.0),
            "the strong highlight follows the command occurrence, not the visible output: {strong:?}"
        );
    }

    #[test]
    fn find_materializes_an_offscreen_card_even_if_the_log_origin_is_visible() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut items = find_tool_items("below", "first\nneedle");
        items[0] = text_user(&"a long prompt\n".repeat(100), 0);
        let mut state = ConversationUiState::default();
        reveal_find_target(&items, 1, &mut state);
        state.note_items_revision(1);
        let frame = FindFrame::new(500.0, 0.0, 72.0);
        render_find_frame(&ctx, &items, &mut state, frame, None, vec![], None);
        assert!(state.item_top(1).unwrap() > 600.0);
        state.note_items_revision(1);
        render_find_frame(&ctx, &items, &mut state, frame, None, vec![], Some(("needle", 1, 0)));
        let painted = state
            .find_output_painted
            .as_ref()
            .expect("materialized one offscreen line");
        assert_eq!(painted.galley.text(), "needle");
        assert!(state.find_target_rect.unwrap().top() > state.item_top(1).unwrap());
    }

    #[test]
    fn find_target_in_a_hidden_group_resolves_at_a_stable_position() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut output = String::new();
        for line in 0..2_000 {
            if line == 1_950 {
                output.push_str("hidden group lineunique\n");
            } else {
                output.push_str(&format!("ordinary output {line}\n"));
            }
        }
        // `[question, assistant(work), tool, assistant(work), final, next question]`: items 1..5
        // form a folded turn [1, 5) whose tool index is 2 inside the turn body.
        let items = vec![
            text_user("question", 0),
            ConvItem::Assistant {
                text: "working".into(),
                ts: 1.5,
                final_reply: false,
                decode_tps: None,
            },
            find_tool_item("hidden-find", &output),
            ConvItem::Assistant {
                text: "reasoning step".into(),
                ts: 2.5,
                final_reply: false,
                decode_tps: None,
            },
            ConvItem::Assistant {
                text: "answer".into(),
                ts: 4.0,
                final_reply: true,
                decode_tps: None,
            },
            text_user("next question", 1),
        ];
        let (find_target, _) = unique_find_hit(&items, "lineunique");
        assert_eq!(find_target, 2);
        let mut state = ConversationUiState::default();
        // What the app does for a find hit in work: open the folded turn and the tool card.
        reveal_find_target(&items, find_target, &mut state);
        assert!(state.open_tools.contains(&test_symbol("hidden-find")));
        let _ = render_with_menu(&ctx, &items, &mut state, 500.0, 0.0, None, Vec::new());
        let origin_y = -3_000.0;
        let (_, _, plain) = render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, origin_y, 72.0),
            None,
            Vec::new(),
            None,
        );
        assert!(
            !plain.iter().any(|shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "hidden group lineunique")),
            "the offscreen card was skipped without find"
        );
        render_find_frame(
            &ctx,
            &items,
            &mut state,
            FindFrame::new(500.0, origin_y, 72.0),
            None,
            Vec::new(),
            Some(("lineunique", find_target, 0)),
        );
        let hidden_exact = state
            .find_target_rect
            .expect("a target in an offscreen card still resolves its line");
        // The forced line is laid out far below the clip (no text shape emitted), but its target
        // rect is recorded and is not the item header: it lies hundreds of points down from it.
        let item_top = state.item_top(find_target).expect("item top");
        assert!(
            hidden_exact.top() > item_top + 1_000.0,
            "target {hidden_exact:?} must be the distant line, not the header near {item_top}"
        );
        let control_items = find_tool_items("auto-id", &output);
        let mut find_state = ConversationUiState::default();
        find_state.open_tools.insert(test_symbol("auto-id"));
        open_find_tool_run(&mut find_state, &control_items);
        render_find_frame(
            &ctx,
            &control_items,
            &mut find_state,
            FindFrame::new(500.0, 0.0, 72.0),
            None,
            Vec::new(),
            Some(("lineunique", 1, 0)),
        );
        assert!(
            find_state.find_output_painted.is_some(),
            "the control render forced its line"
        );
        let first_exact = find_state
            .find_target_rect
            .expect("the forced line resolves an exact rect");
        let item_top = find_state.item_top(1).expect("item top");
        assert!(
            first_exact.top() > item_top + 1_000.0,
            "target {first_exact:?} is the distant line, not the header near {item_top}"
        );
        let (_, _, _) = render_find_frame(
            &ctx,
            &control_items,
            &mut find_state,
            FindFrame::new(500.0, 0.0, 72.0),
            None,
            Vec::new(),
            Some(("lineunique", 1, 0)),
        );
        let again_exact = find_state
            .find_target_rect
            .expect("the forced line stays resolved on the next frame");
        assert_eq!(
            again_exact.top().to_bits(),
            first_exact.top().to_bits(),
            "the forced row keeps its measured position across frames"
        );
    }

    #[test]
    fn widening_scope_to_a_folded_tool_unfolds_it_and_reveals_exact_match_after_motion() {
        use super::super::find::State as FindState;
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let items = vec![
            text_user("please check the release", 0),
            ConvItem::Reasoning {
                text: "let me inspect".into(),
                phases: None,
                ts: 1.0,
            },
            tool(
                "t-tool",
                2.0,
                Some(ToolResultInfo {
                    result: "the output has needleunique inside".into(),
                    ..Default::default()
                }),
            ),
            turn_end("released"),
            ConvItem::Assistant {
                text: "All set for release.".into(),
                ts: 4.0,
                final_reply: true,
                decode_tps: None,
            },
        ];
        let mut find = FindState {
            open: true,
            query: "needleunique".into(),
            focus: true,
            ..Default::default()
        };
        find.refresh_budgeted(&items, usize::MAX);
        assert_eq!(find.hit(), None, "work-only match is hidden in default scope");
        assert!(find.scope_matches_work());
        find.set_include_work(true);
        assert!(find.scanning && find.scroll_to.is_none());
        while find.refresh_budgeted(&items, 1) {}
        let (target, ordinal) = find.hit().expect("work scope finds the tool output");
        assert_eq!(target, 2, "the needle lives on the tool item");
        assert_eq!(find.scroll_to, Some(target), "scope change asks for a fresh jump");
        find.scroll_to = None;

        let mut state = ConversationUiState::default();
        let mut early_exact = None;
        let mut final_exact = None;
        let mut last_shapes = Vec::new();
        for frame in 0..36 {
            let time = 0.02 + frame as f64 * 0.016;
            if find.last_revealed != Some((target, ordinal)) {
                reveal_find_target(&items, target, &mut state);
                find.last_revealed = Some((target, ordinal));
            }
            let (_, _, shapes) = render_find_frame(
                &ctx,
                &items,
                &mut state,
                FindFrame::new(500.0, 0.0, 72.0).at_time(time),
                None,
                Vec::new(),
                Some(("needleunique", target, ordinal)),
            );
            if frame == 1 {
                early_exact = state.find_target_rect;
            }
            final_exact = state.find_target_rect;
            last_shapes = shapes;
        }
        assert!(state.open_tools.contains(&test_symbol("t-tool")));
        let exact = final_exact.expect("settled match resolves an exact text rectangle");
        let needle_pos = text_shape_rect(&last_shapes, "the output has needleunique inside");
        assert!(
            exact.intersects(needle_pos),
            "target rectangle {exact:?} must land on the tool output text {needle_pos:?}"
        );
        if let Some(early) = early_exact {
            assert!(
                (early.center().y - exact.center().y).abs() < 24.0,
                "early target {early:?} should not jump wildly to {exact:?}"
            );
        }
        barehand_ui::motion::set_enabled(&ctx, false);
    }

    #[test]
    fn new_model_notes_use_the_amber_informational_ink() {
        let palette = Palette::light();
        assert_eq!(note_color("New Model · Claude Sonnet 4.5", palette), palette.amber);
        assert_eq!(note_color("New Model · 通义千问", palette), palette.amber);
        // Non-prefixed model-switch notes use the ordinary note ink rather than error red.
        assert_eq!(
            note_color("Model switch during work: old → new. The next step uses new.", palette),
            palette.soft
        );
        assert_eq!(
            note_color("工作中切换模型：旧 → 新；下一步起使用新。", palette),
            palette.soft
        );
        // Retry and connection notes keep their amber warning colour.
        assert_eq!(note_color("Retrying the request", palette), palette.amber);
        assert_eq!(note_color("Ordinary process note", palette), palette.soft);
    }

    #[test]
    fn reasoning_and_tool_folds_move_the_next_row_before_settling() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let reasoning_text = "first reasoning line\nsecond reasoning line\nthird reasoning line";
        let reasoning_id = Id::unique("test-reasoning-fold");
        let reasoning_frame = |time: f64, open: bool| -> f32 {
            let mut icons = IconCache::default();
            let mut height = 0.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    let top = ui.cursor().top();
                    draw_reasoning_node(
                        ui,
                        &ReasoningNode {
                            text: reasoning_text,
                            phases: None,
                            open,
                            width: 300.0,
                            id: reasoning_id,
                        },
                        Palette::light(),
                        Language::English,
                        &mut icons,
                        None,
                    );
                    height = ui.cursor().top() - top;
                },
            );
            output.textures_delta.clear();
            height
        };
        let closed = reasoning_frame(0.0, false);
        assert_eq!(
            reasoning_frame(0.01, true),
            closed,
            "reasoning opening starts at the collapsed height"
        );
        let opening = reasoning_frame(0.10, true);
        let open = reasoning_frame(0.20, true);
        assert!(
            opening > closed && opening < open,
            "reasoning pauses midway: {opening} of {open}"
        );
        assert_eq!(reasoning_frame(0.21, false), open, "closing starts at the open height");
        let closing = reasoning_frame(0.30, false);
        assert!(
            closing > closed && closing < open,
            "reasoning collapse holds its body: {closing}"
        );
        assert_eq!(
            reasoning_frame(0.40, false),
            closed,
            "the collapsed reasoning row regains its exact height"
        );

        let tool_id = test_symbol("fold-tool");
        let tool_args = serde_json::json!({"description": "Run the tests", "command": "cargo test --lib"});
        let tool_result = ToolResultInfo {
            result: "line one\nline two\nline three".to_owned(),
            exit_code: Some(0),
            ..Default::default()
        };
        let tool_base = Id::unique("test-tool-fold-header");
        let tool_frame = |time: f64, open: bool| -> f32 {
            let mut state = ConversationUiState::default();
            if open {
                state.open_tools.insert(tool_id);
            }
            let mut height = 0.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    let top = ui.cursor().top();
                    draw_tool(
                        ui,
                        ToolRow {
                            find_target: None,
                            header: tool_base,
                            id: tool_id,
                            name: "shell",
                            args: &tool_args,
                            result: Some(&tool_result),
                            live_output: None,
                            sleep_remaining: None,
                        },
                        300.0,
                        Palette::light(),
                        Language::English,
                        &mut IconCache::default(),
                        &mut state,
                    );
                    height = ui.cursor().top() - top;
                },
            );
            output.textures_delta.clear();
            height
        };
        let closed = tool_frame(0.50, false);
        assert_eq!(
            tool_frame(0.51, true),
            closed,
            "tool opening starts at the collapsed height"
        );
        let opening = tool_frame(0.60, true);
        let open = tool_frame(0.70, true);
        assert!(
            opening > closed && opening < open,
            "tool card pauses midway: {opening} of {open}"
        );
        assert_eq!(tool_frame(0.71, false), open, "closing starts at the open height");
        let closing = tool_frame(0.80, false);
        assert!(
            closing > closed && closing < open,
            "tool collapse holds its card: {closing}"
        );
        assert_eq!(
            tool_frame(0.90, false),
            closed,
            "the collapsed tool row regains its exact height"
        );
    }

    #[test]
    fn streamed_card_remeasures_only_the_unsettled_tail_and_matches_cold_layout() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        ctx.run_ui(Default::default(), |ui| {
            let args = serde_json::json!({"command": "run"});
            let mut cached = ToolCardLayout::default();
            let mut output = "短行\r\n".repeat(98) + "last";
            let mut check = |output: &str, width, running, expected: Range<usize>| {
                let body = ToolBody::new(&args, output);
                TOOL_LINES_MEASURED.with(|count| count.set(0));
                cached.update(ui.ctx(), width, body, running, Palette::light());
                let measured = TOOL_LINES_MEASURED.with(|count| count.get());
                assert!(
                    expected.contains(&measured),
                    "measured {measured}, expected {expected:?}"
                );
                let mut cold = ToolCardLayout::default();
                cold.update(ui.ctx(), width, body, false, Palette::light());
                assert_eq!(cached.row_height, cold.row_height);
                assert_eq!(cached.output_width, cold.output_width);
                assert_eq!(cached.output.len(), cold.output.len());
                for (a, b) in cached.output.iter().zip(&cold.output) {
                    assert_eq!((a.start, a.bottom), (b.start, b.bottom));
                }
            };
            check(&output, 240.0, true, 99..100);
            check(&output, 240.0, true, 0..1);
            output.push_str(&" 续写".repeat(30));
            check(&output, 240.0, true, 1..3);
            output.push_str("\r\n100"); // wider number gutter changes every wrap width
            check(&output, 240.0, true, 100..101);
            output.push_str("\n101\r\n");
            check(&output, 240.0, true, 2..3);
            check(&output, 360.0, true, 101..102);
            check("rewritten\n终", 360.0, true, 2..3);
            check("changed\n终", 360.0, true, 2..3);
            check("final", 360.0, false, 1..2);
            assert!(cached.preview.is_empty());
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn a_tool_card_layout_loads_before_opening_and_drops_after_collapsing() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let card = test_symbol("cached-tool");
        let args = serde_json::json!({"description": "Run the tests", "command": "cargo test --lib"});
        let result = ToolResultInfo {
            result: "line one\nline two\nline three".to_owned(),
            exit_code: Some(0),
            ..Default::default()
        };
        let base = Id::unique("cached-tool-header");
        let mut state = ConversationUiState::default();
        TOOL_CARD_LAYOUTS.with(|count| count.set(0));
        let frame = |state: &mut ConversationUiState, time: f64, result: &ToolResultInfo| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    draw_tool(
                        ui,
                        ToolRow {
                            find_target: None,
                            header: base,
                            id: card,
                            name: "shell",
                            args: &args,
                            result: Some(result),
                            live_output: None,
                            sleep_remaining: None,
                        },
                        300.0,
                        Palette::light(),
                        Language::English,
                        &mut IconCache::default(),
                        state,
                    );
                },
            );
            output.textures_delta.clear();
        };
        frame(&mut state, 0.0, &result);
        assert!(state.tool_cards.is_empty(), "closed cards hold no laid-out body");

        state.open_tools.insert(card);
        frame(&mut state, 0.01, &result);
        assert_eq!(state.tool_cards.len(), 1, "the body loads before the fold starts");
        assert_eq!(TOOL_CARD_LAYOUTS.with(std::cell::Cell::get), 1);
        let open_ptr = state.tool_cards.get(&card).unwrap().output.as_ptr();
        frame(&mut state, 0.08, &result);
        frame(&mut state, 0.30, &result);
        assert_eq!(
            TOOL_CARD_LAYOUTS.with(std::cell::Cell::get),
            1,
            "an unchanged open card reuses its row geometry"
        );
        assert_eq!(state.tool_cards.get(&card).unwrap().output.as_ptr(), open_ptr);

        let mut changed = result;
        changed.result.push_str("\nline four");
        frame(&mut state, 0.32, &changed);
        assert_eq!(
            TOOL_CARD_LAYOUTS.with(std::cell::Cell::get),
            2,
            "new output relayouts the open card"
        );

        state.open_tools.remove(&card);
        frame(&mut state, 0.33, &changed);
        assert_eq!(state.tool_cards.len(), 1, "the closing animation keeps its body");
        frame(&mut state, 0.45, &changed);
        assert_eq!(state.tool_cards.len(), 1, "the body lasts until the collapse finishes");
        frame(&mut state, 0.60, &changed);
        assert!(
            state.tool_cards.is_empty(),
            "the collapse finished and dropped the layout"
        );
        frame(&mut state, 0.61, &changed);
        assert!(state.tool_cards.is_empty());
    }

    #[test]
    fn row_fingerprints_are_cached_per_revision_and_invalidate_in_place_edits() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut items = Vec::new();
        for turn in 0..50u32 {
            items.push(text_user(&format!("question {turn}"), turn));
            items.push(ConvItem::Assistant {
                text: format!("answer {turn}"),
                ts: 2.0,
                final_reply: turn % 2 == 0,
                decode_tps: None,
            });
        }
        let mut state = ConversationUiState::default();
        state.note_items_revision(1);
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        assert_eq!(state.layout.hashed, items.len());
        let cold_tops = state.item_tops.clone();
        let fingerprints = state.layout.fingerprints.clone();
        for _ in 0..4 {
            state.note_items_revision(1);
            render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
            assert_eq!(state.layout.hashed, 0, "idle frames must not rehash row text");
            assert_eq!(state.structure.rebuilds, 1);
            assert_eq!(state.structure.rows.capacity(), 0, "no duplicate history metadata");
            assert_eq!(state.layout.fingerprints, fingerprints);
            assert!(state.layout.skipped > 0, "offscreen rows are still skipped");
        }
        // Without a supplied revision, renders fall back to full-text hashing.
        let mut unversioned = ConversationUiState::default();
        render_frame(&ctx, &items, &mut unversioned, 500.0, 0.0, None);
        assert_eq!(unversioned.layout.hashed, items.len());
        render_frame(&ctx, &items, &mut unversioned, 500.0, 0.0, None);
        assert_eq!(
            unversioned.layout.hashed,
            items.len(),
            "an un-revised render cannot skip the full-text fingerprint"
        );
        // An in-place edit (same Vec, same length) bumps the revision and invalidates that row.
        let old_fingerprint = state.layout.rows[1].unwrap().fingerprint;
        if let ConvItem::Assistant { text, .. } = &mut items[1] {
            *text = "edited ".repeat(200);
        }
        state.note_items_revision(2);
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        assert_eq!(
            state.layout.hashed,
            items.len(),
            "a new revision re-fingerprints the rows"
        );
        assert_ne!(state.layout.rows[1].unwrap().fingerprint, old_fingerprint);
        assert!(state.item_tops[99].unwrap() > cold_tops[99].unwrap());
        // A final-reply flag change is part of the row's fingerprint even when its text is unchanged.
        let assistant = 3;
        let old_fingerprint = state.layout.rows[assistant].unwrap().fingerprint;
        if let ConvItem::Assistant { final_reply, .. } = &mut items[assistant] {
            *final_reply = !*final_reply;
        }
        state.note_items_revision(3);
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        assert_ne!(state.layout.rows[assistant].unwrap().fingerprint, old_fingerprint);
    }

    #[test]
    fn working_repaint_sleeps_until_the_next_displayed_second() {
        let delay = |elapsed: f64| working_repaint_delay(elapsed).unwrap().as_secs_f64();
        assert!((delay(0.0) - 1.005).abs() < 1e-9);
        assert!((delay(0.4) - 0.605).abs() < 1e-9);
        assert!((delay(0.8) - 0.205).abs() < 1e-9);
        // `Elapsed` rounds, so the label changes on half-second boundaries too.
        assert!((delay(1.0) - 0.505).abs() < 1e-9);
        assert!((delay(1.2) - 0.305).abs() < 1e-9);
        assert!((delay(1.5) - 1.005).abs() < 1e-9);
        assert!((delay(59.9) - 0.605).abs() < 1e-9);
        // Once the label shows hours it only changes when the rounded minute changes.
        assert!((delay(3600.0) - 59.505).abs() < 1e-9);
        assert!((delay(3659.4) - 0.105).abs() < 1e-9);
        assert!(working_repaint_delay(f64::NAN).is_none());
        assert!(working_repaint_delay(-1.0).is_none());
    }

    // Session Log viewport policy: real ScrollArea + real row rendering, driven headlessly.

    #[derive(Clone, Debug, Default)]
    struct LogProbe {
        offset: f32,
        raw_offset: f32,
        velocity: f32,
        max: f32,
        content_height: f32,
        viewport_height: f32,
        inner_top: f32,
        following: bool,
        user_scrolled: bool,
        repaint_requested: bool,
        anchor_tops: Vec<Option<f32>>,
        passes: usize,
        measured_last: usize,
        measured_total: usize,
        output_rows: usize,
        painted_answers: Vec<usize>,
        selection_line: Option<(Pos2, Pos2)>,
        copied: Option<String>,
        settled: Option<String>,
    }

    #[derive(Clone, Copy)]
    struct LogFrameSpec {
        width: f32,
        offset: Option<f32>,
    }

    fn log_frame(
        ctx: &egui::Context,
        state: &mut ConversationUiState,
        items: &[ConvItem],
        live: Option<&LiveTurn>,
        time: f64,
        spec: LogFrameSpec,
        events: Vec<egui::Event>,
    ) -> LogProbe {
        let LogFrameSpec {
            width,
            offset: override_offset,
        } = spec;
        let mut probe = LogProbe::default();
        let mut icons = IconCache::default();
        let mut images = AttachmentImages::default();
        let mut measured_total = 0usize;
        let input = egui::RawInput {
            time: Some(time),
            events,
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            // The log viewport follows the column width, as it does in the window: a narrower
            // column means a narrower scroll viewport, and the rows reflow inside it.
            let log_rect = Rect::from_min_max(Pos2::ZERO, Pos2::new(width + 70.0, 600.0));
            ui.scope_builder(
                egui::UiBuilder::new()
                    .scope_id(Id::unique(10001).with("viewport"))
                    .max_rect(log_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
                    ui.set_clip_rect(log_rect);
                    install_log_scroll_style(ui);
                    let mut area = egui::ScrollArea::vertical()
                        .id_salt("log-viewport-test")
                        .auto_shrink([false, false])
                        .stick_to_bottom(true);
                    if let Some(offset) = override_offset {
                        area = area.vertical_scroll_offset(offset);
                    }
                    let out = area.show(ui, |ui| {
                        ui.add_space(20.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.set_width(width);
                                render(
                                    ui,
                                    LogView {
                                        items,
                                        live,
                                        width,
                                        menu_anchor: None,
                                        style: test_log_style(),
                                        base_id: Id::unique(10001),
                                        images_dir: Path::new(""),
                                        link_base: None,
                                        find: None,
                                    },
                                    state,
                                    &mut icons,
                                    &mut images,
                                );
                            });
                        });
                        // The log's bottom spacer keeps settled content above the dock.
                        ui.add_space(36.0);
                    });
                    probe.offset = out.state.clamped_offset().y;
                    probe.raw_offset = out.state.unclamped_offset().y;
                    probe.velocity = out.state.velocity().y;
                    probe.max = (out.content_size.y - out.inner_rect.height()).max(0.0);
                    probe.content_height = out.content_size.y;
                    probe.viewport_height = out.inner_rect.height();
                    probe.inner_top = out.inner_rect.top();
                    probe.following = out.state.is_stuck_to_end().y;
                    probe.user_scrolled = out.state.user_scrolled();
                    probe.anchor_tops = (0..items.len()).map(|i| state.item_top(i)).collect();
                    probe.measured_last = state.layout.measured;
                    measured_total += state.layout.measured;
                },
            );
        });
        output.textures_delta.clear();
        probe.copied = output
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            });
        probe.settled = output
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::TextSelectionSettled(text) => Some(text.clone()),
                _ => None,
            });
        probe.selection_line = output.shapes.iter().find_map(|cl| {
            let egui::Shape::Text(text) = &cl.shape else {
                return None;
            };
            let start = text.galley.text().find("queryword")?;
            let point = |byte| {
                text.pos
                    + text
                        .galley
                        .pos_from_cursor(egui::text::CCursor::new(text.galley.text()[..byte].chars().count()))
                        .center()
                        .to_vec2()
            };
            let from = point(start);
            cl.clip_rect
                .contains(from)
                .then(|| (from, point(start + "queryword".len())))
        });
        probe.output_rows = output
            .shapes
            .iter()
            .filter(|cl| matches!(&cl.shape, egui::Shape::Text(t) if t.galley.text().starts_with("line ")))
            .count();
        probe.painted_answers = output
            .shapes
            .iter()
            .filter_map(|cl| {
                let egui::Shape::Text(text) = &cl.shape else {
                    return None;
                };
                let pos = text.pos + cl.transform_after_tessellation.translation;
                if !cl.clip_rect.intersects(Rect::from_min_size(pos, text.galley.size())) {
                    return None;
                }
                text.galley
                    .text()
                    .strip_prefix("Answer ")?
                    .split_once(':')?
                    .0
                    .parse()
                    .ok()
            })
            .collect();
        probe.measured_total = measured_total;
        probe.passes = output.platform_output.num_completed_passes;
        probe.repaint_requested = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|viewport| viewport.repaint_delay.is_zero());
        probe
    }

    #[test]
    fn user_message_drag_keeps_short_lines_and_blank_margins_clear_until_release() {
        use egui::{Event, PointerButton, Shape};
        let text = "从这里开始选择一段较长的 User Message 并跨过下方的空行。\n\n短行\n\
                    This paragraph wraps around the edge of the bubble. Continue dragging through \
                    a second line without releasing the left mouse button.\n\n最后一行：结束选择。";
        let items = [text_user(text, 0)];
        for reverse in [false, true] {
            let ctx = egui::Context::default();
            barehand_ui::install(&ctx, false);
            ctx.set_pixels_per_point(1.5);
            barehand_ui::motion::set_enabled(&ctx, true);
            let mut state = ConversationUiState::default();
            let mut frame = |time, events| {
                let spec = FindFrame::new(410.0, 0.0, 0.0).at_time(time);
                render_find_frame(&ctx, &items, &mut state, spec, None, events, None)
                    .2
                    .into_iter()
                    .find_map(|s| match s.shape {
                        Shape::Text(t) if t.galley.text() == text => Some(t),
                        _ => None,
                    })
                    .expect("user bubble")
            };
            frame(0.0, vec![]);
            let initial = frame(1.0, vec![]);
            let point = |index| {
                initial.pos
                    + initial
                        .galley
                        .pos_from_cursor(egui::text::CCursor::new(index))
                        .center()
                        .to_vec2()
            };
            let (a, b) = (point(1), point(text.chars().count() - 1));
            let (from, to) = if reverse { (b, a) } else { (a, b) };
            let press = |pos, pressed| Event::PointerButton {
                pos,
                pressed,
                button: PointerButton::Primary,
                modifiers: Default::default(),
            };
            frame(1.1, vec![Event::PointerMoved(from), press(from, true)]);
            frame(1.2, vec![Event::PointerMoved(to)]);
            let wash = ctx.global_style().visuals.selection.bg_fill;
            let inspect = |shape: &egui::epaint::TextShape| {
                let rows = &shape.galley.rows;
                let last = rows.last().unwrap();
                let mesh = &last.visuals.mesh;
                let mut area = 0.0;
                let mut emphasis = false;
                for tri in mesh.triangles() {
                    let vertices = tri.map(|i| mesh.vertices[i as usize]);
                    if vertices[0].uv != egui::epaint::WHITE_UV {
                        continue;
                    }
                    emphasis |= vertices[0].color != wash;
                    let [a, b, c] = vertices.map(|v| v.pos + last.pos.to_vec2());
                    let p = a + ((b - a) + (c - a)) / 3.0;
                    let row = rows
                        .iter()
                        .find(|r| p.y >= r.pos.y && p.y < r.pos.y + r.size.y)
                        .unwrap();
                    let newline = if row.ends_with_newline { row.size.y * 0.5 } else { 0.0 };
                    assert!(p.x <= row.pos.x + row.size.x + newline + 8.01, "leaked triangle: {p:?}");
                    area += (b - a).rot90().dot(c - a).abs() * 0.5;
                }
                (area, emphasis)
            };
            for tick in 1..=10 {
                inspect(&frame(1.2 + f64::from(tick) / 60.0, vec![]));
            }
            let (drag, active) = inspect(&frame(1.6, vec![]));
            let (rest, still_active) = inspect(&frame(1.7, vec![press(to, false)]));
            assert!(active && !still_active);
            assert!(drag > 0.0 && (drag - rest).abs() < 0.5, "{drag} vs {rest}");
        }
    }

    #[test]
    fn session_log_first_mouse_gesture_selects_the_same_word_in_either_direction() {
        use egui::{Event, PointerButton, TouchPhase};
        let button = |pos, pressed| Event::PointerButton {
            pos,
            pressed,
            button: PointerButton::Primary,
            modifiers: Default::default(),
        };
        let mut failures = Vec::new();
        for layout in ["short", "scrolled", "markdown", "fence", "touch-then-mouse"] {
            let mut items = if layout == "scrolled" {
                work_history(110)
            } else {
                Vec::new()
            };
            let prefix = match layout {
                "markdown" => "Paragraph **before**.\n\n".repeat(52),
                "fence" => format!("{}\n```rust\n{}", "prose\n\n".repeat(16), "let n = 42;\n".repeat(60)),
                _ => String::new(),
            };
            let suffix = if layout == "fence" { "\n```" } else { "" };
            items.push(ConvItem::Assistant {
                text: format!("{prefix}before queryword after{suffix}"),
                ts: 0.0,
                final_reply: true,
                decode_tps: None,
            });
            for mode in [
                "forward",
                "reverse",
                "double",
                "batch-move",
                "batch-all",
                "batch-clicks",
                "reverse-batch",
                "up-then-hover",
                "click-elsewhere-then-double",
                "down-up-only",
            ] {
                let ctx = egui::Context::default();
                fonts::install(&ctx);
                let mut state = ConversationUiState::default();
                let mut t = 0.0;
                let mut run = |events| {
                    t += 0.016;
                    state.note_items_revision(1);
                    log_frame(
                        &ctx,
                        &mut state,
                        &items,
                        None,
                        t,
                        LogFrameSpec {
                            width: 520.0,
                            offset: None,
                        },
                        events,
                    )
                };
                if layout == "touch-then-mouse" {
                    for phase in [TouchPhase::Start, TouchPhase::End] {
                        run(vec![Event::Touch {
                            device_id: egui::TouchDeviceId(1),
                            id: egui::TouchId(1),
                            phase,
                            pos: Pos2::new(4.0, 4.0),
                            force: None,
                        }]);
                    }
                }
                run(vec![]);
                run(vec![]);
                let (a, b) = run(vec![]).selection_line.expect("visible selectable line");
                let (from, to) = if mode.starts_with("reverse") { (b, a) } else { (a, b) };
                let mid = from.lerp(to, 0.5);
                let events = match mode {
                    "double" => vec![
                        vec![button(mid, true)],
                        vec![button(mid, false)],
                        vec![button(mid, true)],
                        vec![button(mid, false)],
                    ],
                    "batch-clicks" => vec![vec![
                        button(mid, true),
                        button(mid, false),
                        button(mid, true),
                        button(mid, false),
                    ]],
                    "batch-move" => vec![
                        vec![button(from, true), Event::PointerMoved(mid)],
                        vec![Event::PointerMoved(to)],
                        vec![button(to, false)],
                    ],
                    "batch-all" | "reverse-batch" => {
                        vec![vec![button(from, true), Event::PointerMoved(to), button(to, false)]]
                    }
                    "down-up-only" => vec![vec![button(from, true), button(to, false)]],
                    "up-then-hover" => vec![
                        vec![button(from, true)],
                        vec![
                            Event::PointerMoved(mid),
                            button(to, false),
                            Event::PointerMoved(Pos2::ZERO),
                        ],
                    ],
                    "click-elsewhere-then-double" => vec![
                        vec![button(Pos2::ZERO, true), button(Pos2::ZERO, false)],
                        vec![button(mid, true), button(mid, false)],
                        vec![button(mid, true), button(mid, false)],
                    ],
                    _ => vec![
                        vec![button(from, true)],
                        vec![Event::PointerMoved(to)],
                        vec![button(to, false)],
                    ],
                };
                let old_id = ctx.widget_hits_at(from).click.map(|w| w.id);
                let mut ids = Vec::new();
                let mut settled = None;
                for batch in events {
                    settled = run(batch).settled;
                    ids.push(ctx.widget_hits_at(from).click.map(|w| w.id));
                }
                run(vec![]);
                let copied = run(vec![Event::Copy]).copied;
                if copied.as_deref() != Some("queryword") || settled != copied || ids.iter().any(|id| *id != old_id) {
                    failures.push(format!(
                        "{layout}/{mode}: copied {copied:?}, settled={settled:?}, before={old_id:?}, ids={ids:?}"
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{} failures:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    #[test]
    fn session_log_first_touch_pans_then_the_first_mouse_drag_selects() {
        use egui::{Event, PointerButton, TouchPhase};
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let items = vec![ConvItem::Assistant {
            text: "before queryword after\n\n".repeat(70),
            ts: 0.0,
            final_reply: true,
            decode_tps: None,
        }];
        let mut state = ConversationUiState::default();
        let mut t = 0.0;
        let mut tick = |events| {
            log_tick(
                &ctx,
                &mut state,
                &items,
                None,
                &mut t,
                LogFrameSpec {
                    width: 520.0,
                    offset: None,
                },
                events,
            )
        };
        tick(vec![]);
        tick(vec![]);
        let initial = tick(vec![]);
        let p = initial.selection_line.unwrap().0;
        let touch = |pos, phase| Event::Touch {
            device_id: egui::TouchDeviceId(1),
            id: egui::TouchId(1),
            phase,
            pos,
            force: None,
        };
        let button = |pos, pressed| Event::PointerButton {
            pos,
            pressed,
            button: PointerButton::Primary,
            modifiers: Default::default(),
        };
        tick(vec![
            touch(p, TouchPhase::Start),
            Event::PointerMoved(p),
            button(p, true),
        ]);
        let mut q = p;
        for _ in 0..3 {
            q.y += 20.0;
            tick(vec![touch(q, TouchPhase::Move), Event::PointerMoved(q)]);
        }
        let released = tick(vec![touch(q, TouchPhase::End), button(q, false), Event::PointerGone]);
        assert!(
            released.offset < initial.offset - 25.0,
            "{} vs {}",
            released.offset,
            initial.offset
        );
        assert!(released.settled.is_none());
        let (a, b) = released.selection_line.unwrap();
        tick(vec![button(b, true)]);
        tick(vec![Event::PointerMoved(a)]);
        let selected = tick(vec![button(a, false)]);
        assert_eq!(selected.settled.as_deref(), Some("queryword"));
        assert_eq!(tick(vec![Event::Copy]).copied, selected.settled);
    }

    #[test]
    fn session_log_selected_word_survives_a_distant_page_jump_without_laying_out_the_gap() {
        use egui::{Event, PointerButton};
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut items = work_history(1000);
        items.push(ConvItem::Assistant {
            text: "before queryword after".into(),
            ts: 0.0,
            final_reply: true,
            decode_tps: None,
        });
        let mut state = ConversationUiState::default();
        let mut t = 0.0;
        let mut tick = |events, offset| {
            state.note_items_revision(1);
            let probe = log_tick(
                &ctx,
                &mut state,
                &items,
                None,
                &mut t,
                LogFrameSpec { width: 520.0, offset },
                events,
            );
            (probe, state.layout.visited)
        };
        tick(vec![], None);
        tick(vec![], None);
        let (a, b) = tick(vec![], None).0.selection_line.unwrap();
        let button = |pos, pressed| Event::PointerButton {
            pos,
            pressed,
            button: PointerButton::Primary,
            modifiers: Default::default(),
        };
        let (selected, visited) = tick(vec![button(b, true), button(a, false)], None);
        assert_eq!(selected.settled.as_deref(), Some("queryword"));
        assert!(visited <= PAGE_ROWS * 3, "press visited {visited}");
        for offset in [0.0, selected.max / 2.0, selected.max] {
            let (probe, visited) = tick(vec![Event::Copy], Some(offset));
            assert!((probe.offset - offset).abs() < 1.0);
            assert_eq!(probe.copied.as_deref(), Some("queryword"), "offset={offset}");
            assert!(visited <= PAGE_ROWS * 4, "copy visited {visited}");
            assert!(probe.measured_last < 50);
        }
    }

    fn log_pointer() -> egui::Event {
        egui::Event::PointerMoved(Pos2::new(100.0, 100.0))
    }

    fn log_wheel(delta_y: f32) -> egui::Event {
        egui::Event::MouseWheel {
            time: None,
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, delta_y),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::default(),
        }
    }

    fn log_tick(
        ctx: &egui::Context,
        state: &mut ConversationUiState,
        items: &[ConvItem],
        live: Option<&LiveTurn>,
        time: &mut f64,
        spec: LogFrameSpec,
        events: Vec<egui::Event>,
    ) -> LogProbe {
        *time += 0.016;
        log_frame(ctx, state, items, live, *time, spec, events)
    }

    fn long_history(turns: u32) -> Vec<ConvItem> {
        let mut items = Vec::new();
        for turn in 0..turns {
            items.push(text_user(
                &format!(
                    "Question {turn}: {}",
                    "please explain this paragraph in detail. ".repeat(6)
                ),
                turn,
            ));
            items.push(ConvItem::Assistant {
                text: format!(
                    "Answer {turn}: {}",
                    "the explanation wraps across several lines. ".repeat(8)
                ),
                ts: 2.0,
                final_reply: true,
                decode_tps: None,
            });
            items.push(turn_end("replied"));
        }
        items
    }

    #[test]
    fn slow_log_scroll_moves_all_rows_on_one_pixel_grid_without_losing_input() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(scale);
            fonts::install(&ctx);
            barehand_ui::motion::set_enabled(&ctx, false);
            let items = long_history(48);
            let mut state = ConversationUiState::default();
            let mut time = 0.0;
            let mut frame = |offset| {
                log_tick(
                    &ctx,
                    &mut state,
                    &items,
                    None,
                    &mut time,
                    LogFrameSpec {
                        width: 500.0,
                        offset: Some(offset),
                    },
                    vec![],
                )
            };
            frame(0.0);
            let start = frame(4096.0);
            assert!(
                start
                    .anchor_tops
                    .iter()
                    .flatten()
                    .filter(|&&y| (0.0..600.0).contains(&y))
                    .count()
                    >= 2
            );
            for step in 1..=32 {
                let offset = 4096.0 + step as f32 * 0.125 / scale;
                let next = frame(offset);
                assert!((next.offset - offset).abs() < 0.001);
                let pixels = (step as f32 * 0.125).round();
                for (top, now) in start.anchor_tops.iter().zip(&next.anchor_tops) {
                    if let Some(top) = top.filter(|y| (0.0..600.0).contains(y)) {
                        let shift = (top - now.unwrap()) * scale;
                        assert!(
                            (shift - pixels).abs() < 0.1,
                            "{scale}x, step {step}: moved {shift} not {pixels}"
                        );
                    }
                }
            }
        }
    }

    /// Releasing quick trackpad pulls at the top must not feed gesture momentum back into the
    /// edge spring, shiver, or drift outward.
    #[test]
    fn rapid_repeated_top_pulls_in_the_log_return_instead_of_drifting() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = long_history(24);
        let mut state = ConversationUiState::default();
        let mut time = 0.0;
        macro_rules! frame {
            ($events:expr) => {
                log_tick(
                    &ctx,
                    &mut state,
                    &items,
                    None,
                    &mut time,
                    LogFrameSpec {
                        width: 500.0,
                        offset: None,
                    },
                    $events,
                )
            };
        }
        let trackpad = |phase: egui::TouchPhase, delta: f32| egui::Event::MouseWheel {
            time: None,
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, delta),
            phase,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::default(),
        };

        // First, park the viewport at the *top* of the history. Wheel-up is the only way to
        // disarm follow, so this is what a reader does before pulling at the very top.
        let _ = frame!(vec![log_pointer()]);
        let mut start = frame!(vec![log_pointer(), log_wheel(9000.0)]);
        for _ in 0..2000 {
            if start.offset.abs() < 0.01 && !start.following {
                break;
            }
            let next = frame!(vec![log_pointer()]);
            if (next.offset - start.offset).abs() < 0.01 && next.following == start.following {
                start = next;
                break;
            }
            start = next;
        }
        assert!(start.offset.abs() < 0.01, "could not park at the top: {}", start.offset);
        // The content must never move: nothing here changes it, so any movement would be a layout
        // reflow mid-gesture, which on its own would make the bounce jitter.
        let content = start.content_height;
        let mut deepest = 0.0_f32;
        for cycle in 0..5 {
            let pulled = frame!(vec![
                log_pointer(),
                trackpad(egui::TouchPhase::Start, 0.0),
                trackpad(egui::TouchPhase::Move, 300.0),
            ]);
            assert!(
                pulled.raw_offset < -1.0,
                "cycle {cycle}: the top edge did not rubber-band: {}",
                pulled.raw_offset
            );
            deepest = deepest.min(pulled.raw_offset);
            assert_eq!(
                pulled.content_height, content,
                "cycle {cycle}: the content reflowed mid-gesture"
            );

            // Release, then a couple of spring frames: the viewport may only move back toward the
            // edge from here, never further out.
            let mut prev = frame!(vec![log_pointer(), trackpad(egui::TouchPhase::End, 0.0),]).raw_offset;
            for step in 0..2 {
                let next = frame!(vec![log_pointer()]);
                assert!(
                    next.raw_offset >= prev - 0.01,
                    "cycle {cycle} spring{step}: the viewport drifted from {prev} further out to {}",
                    next.raw_offset
                );
                prev = next.raw_offset;
            }
        }

        // The stretch stays inside the trackpad ceiling instead of compounding across pulls.
        let ceiling = start.viewport_height / 6.0;
        assert!(
            -deepest <= ceiling + 0.5,
            "the burst stretched {} past the {ceiling} ceiling",
            -deepest
        );

        // And it ends back at the top, not parked slightly off it.
        let mut settled = frame!(vec![log_pointer()]);
        for _ in 0..600 {
            if settled.raw_offset.abs() < 0.01 {
                break;
            }
            settled = frame!(vec![log_pointer()]);
        }
        assert!(
            settled.raw_offset.abs() < 0.01,
            "the burst left the viewport stretched: {}",
            settled.raw_offset
        );
    }

    #[test]
    fn native_edge_unwind_keeps_the_same_answer_on_screen_through_idle() {
        use egui::MouseWheelSource::{Momentum, NativeTrackpad};
        use egui::TouchPhase::{End, Move, Start};
        let packet = |source, phase, dy| egui::Event::MouseWheel {
            time: None,
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, dy),
            phase,
            source,
            modifiers: egui::Modifiers::NONE,
        };
        for sign in [-1.0, 1.0] {
            let ctx = egui::Context::default();
            fonts::install(&ctx);
            let items = long_history(4);
            let mut state = ConversationUiState::default();
            let mut frame = |time, events, offset| {
                state.note_items_revision(1);
                log_frame(
                    &ctx,
                    &mut state,
                    &items,
                    None,
                    time,
                    LogFrameSpec { width: 500.0, offset },
                    events,
                )
            };
            let max = frame(0.0, vec![log_pointer()], None).max;
            let (edge, expected, forbidden) = if sign > 0.0 { (0.0, 0, 3) } else { (max, 3, 0) };
            frame(0.1, vec![], Some(edge));
            let pulled = frame(
                0.2,
                vec![
                    packet(NativeTrackpad, Start, 0.0),
                    packet(NativeTrackpad, Move, sign * 100.0),
                ],
                None,
            );
            let back = pulled.raw_offset - edge + -sign * 0.125;
            let released = frame(
                0.216,
                vec![packet(NativeTrackpad, Move, back), packet(NativeTrackpad, End, 0.0)],
                None,
            );
            assert!(!released.following, "{released:?}");
            for i in 1..=80 {
                let events = if i < 20 {
                    vec![packet(Momentum, Move, -sign * 48.0)]
                } else {
                    vec![]
                };
                let probe = frame(0.216 + i as f64 * 0.016, events, None);
                assert!(
                    probe.painted_answers.contains(&expected) && !probe.painted_answers.contains(&forbidden),
                    "{probe:?}"
                );
                assert!((probe.raw_offset - edge).abs() < 0.25 && !probe.following, "{probe:?}");
            }
        }
    }

    #[test]
    fn both_poles_paint_the_correct_answer_when_a_late_tail_shares_release() {
        use egui::MouseWheelSource::{Momentum, Trackpad};
        use egui::TouchPhase::{End, Move, Start};
        let packet = |source, phase, dy, time| egui::Event::MouseWheel {
            time: Some(time),
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, dy),
            phase,
            source,
            modifiers: egui::Modifiers::NONE,
        };
        for sign in [-1.0, 1.0] {
            let ctx = egui::Context::default();
            fonts::install(&ctx);
            let items = long_history(4);
            let mut state = ConversationUiState::default();
            let mut frame = |time, events, offset| {
                state.note_items_revision(1);
                log_frame(
                    &ctx,
                    &mut state,
                    &items,
                    None,
                    time,
                    LogFrameSpec { width: 500.0, offset },
                    events,
                )
            };
            let max = frame(0.0, vec![log_pointer()], None).max;
            let (edge, expected, forbidden) = if sign > 0.0 { (0.0, 0, 3) } else { (max, 3, 0) };
            frame(0.1, vec![], Some(edge));
            let mut t = 0.1;
            let mut last = edge;
            for i in 0..12 {
                t += 0.025;
                let events = vec![
                    packet(Trackpad, Start, 0.0, t - 0.012),
                    packet(Trackpad, Move, sign * 48.0, t - 0.009),
                    packet(Trackpad, End, 0.0, t - 0.003),
                    packet(Momentum, Move, -sign * (max + 96.0), t),
                ];
                let pull = frame(t, events, None);
                t += if i % 3 == 0 { 0.05 } else { 0.008 };
                let spring = frame(t, vec![], None);
                for probe in [&pull, &spring] {
                    assert!(probe.painted_answers.contains(&expected), "cycle {i}: {probe:?}");
                    assert!(!probe.painted_answers.contains(&forbidden), "cycle {i}: {probe:?}");
                    assert!((0.0..=100.01).contains(&((edge - probe.raw_offset) * sign)));
                }
                last = spring.raw_offset;
            }
            let next = frame(
                t + 0.008,
                vec![
                    packet(Trackpad, Start, 0.0, t + 0.001),
                    packet(Trackpad, Move, -sign * 130.0, t + 0.008),
                ],
                None,
            );
            assert!((next.raw_offset - last - sign * 130.0).abs() < 0.1, "{next:?}");
        }
    }

    #[test]
    fn rapid_bounce_reversal_cannot_launch_the_log_to_the_other_pole() {
        use egui::TouchPhase::{End, Move, Start};
        for direction in [-1.0, 1.0] {
            let ctx = egui::Context::default();
            fonts::install(&ctx);
            let items = long_history(12);
            let mut state = ConversationUiState::default();
            let mut frame = |time, delta: Option<f32>, offset| {
                let mut events = vec![log_pointer()];
                if let Some(amount) = delta {
                    for (phase, dy) in [(Start, 0.0), (Move, amount), (End, 0.0)] {
                        events.push(egui::Event::MouseWheel {
                            time: None,
                            unit: egui::MouseWheelUnit::Point,
                            delta: Vec2::new(0.0, dy),
                            phase,
                            source: egui::MouseWheelSource::Trackpad,
                            modifiers: egui::Modifiers::NONE,
                        });
                    }
                }
                log_frame(
                    &ctx,
                    &mut state,
                    &items,
                    None,
                    time,
                    LogFrameSpec { width: 500.0, offset },
                    events,
                )
            };
            let max = frame(0.0, None, None).max;
            let edge = if direction > 0.0 { 0.0 } else { max };
            frame(0.1, None, Some(edge));
            for i in 1..=8 {
                let pull = frame(0.1 + i as f64 * 0.016, Some(direction * 40.0), None);
                assert!((edge - pull.raw_offset) * direction > 0.0, "{pull:?}");
            }
            // A redraw immediately after a spring frame is not a new sampling period.
            let direct = frame(0.2281, Some(-direction * 96.0), None);
            let tail = frame(0.2441, None, None);
            let travel = (tail.raw_offset - direct.raw_offset) * direction;
            assert!((0.0..=96.0).contains(&travel), "{direct:?} -> {tail:?}");
            assert!(!tail.following);
        }
    }

    #[test]
    fn batched_end_and_start_in_one_frame_do_not_ratchet_or_stall_next_scroll() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = long_history(24);
        let mut state = ConversationUiState::default();
        let mut time = 0.0;
        let trackpad = |phase: egui::TouchPhase, delta: f32| egui::Event::MouseWheel {
            time: None,
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, delta),
            phase,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::default(),
        };
        let mut frame = |events: Vec<egui::Event>| {
            log_tick(
                &ctx,
                &mut state,
                &items,
                None,
                &mut time,
                LogFrameSpec {
                    width: 500.0,
                    offset: None,
                },
                events,
            )
        };

        let _ = frame(vec![log_pointer()]);
        // Park at top with follow disarmed.
        let mut top = frame(vec![log_pointer(), log_wheel(9000.0)]);
        for _ in 0..2000 {
            if top.offset.abs() < 0.01 && !top.following {
                break;
            }
            top = frame(vec![log_pointer()]);
        }
        assert!(top.offset.abs() < 0.01, "failed to park at top: {}", top.offset);

        // Fast pulls where the OS delivers the previous lift's End and the next pull's Start +
        // wheel delta in ONE displayed frame (no separate release frame between pulls).
        let mut deepest = 0.0_f32;
        for cycle in 0..12 {
            let mut events = vec![log_pointer()];
            if cycle > 0 {
                events.push(trackpad(egui::TouchPhase::End, 0.0));
            } else {
                events.push(trackpad(egui::TouchPhase::Start, 0.0));
            }
            if cycle > 0 {
                events.push(trackpad(egui::TouchPhase::Start, 0.0));
            }
            events.push(trackpad(egui::TouchPhase::Move, 180.0));
            let out = frame(events);
            assert_eq!(out.passes, 1, "a bounce frame should not need multi-pass replay");
            deepest = deepest.min(out.raw_offset);
            assert!(out.raw_offset < -0.5, "cycle {cycle}: did not overscroll: {out:?}");
            assert!(
                out.following || out.offset.abs() < 0.01,
                "cycle {cycle}: stuck to end at top pull"
            );
            // Two quiet spring frames after last pull before releasing for good.
        }
        let ceiling = top.viewport_height / 6.0;
        assert!(
            -deepest <= ceiling + 0.5,
            "batched pulls ratcheted past ceiling: deepest {deepest} vs ceiling {ceiling}"
        );

        // Release once and step without input events (only repaint ticks).
        let _ = frame(vec![log_pointer(), trackpad(egui::TouchPhase::End, 0.0)]);
        let mut returned = true;
        for _ in 0..400 {
            let out = frame(vec![log_pointer()]);
            if out.raw_offset.abs() < 0.01 {
                returned = true;
                break;
            }
            returned = false;
        }
        assert!(returned, "the bounce did not return to the top after batched pulls");

        // Subsequent downward scroll must respond promptly on the very first frame.
        let down = frame(vec![
            log_pointer(),
            trackpad(egui::TouchPhase::Start, 0.0),
            trackpad(egui::TouchPhase::Move, -150.0),
        ]);
        assert!(
            down.offset > 20.0,
            "downward trackpad scroll right after a bounce burst stalled at offset {}",
            down.offset
        );
    }

    #[test]
    fn a_width_change_during_a_bounce_does_not_fight_the_spring() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = long_history(24);
        let mut state = ConversationUiState::default();
        let mut time = 0.0;
        let trackpad = |phase: egui::TouchPhase, delta: f32| egui::Event::MouseWheel {
            time: None,
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, delta),
            phase,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::default(),
        };
        let mut frame = |width: f32, events: Vec<egui::Event>| {
            log_tick(
                &ctx,
                &mut state,
                &items,
                None,
                &mut time,
                LogFrameSpec { width, offset: None },
                events,
            )
        };
        let _ = frame(500.0, vec![log_pointer(), log_wheel(9000.0)]);
        for _ in 0..200 {
            let out = frame(500.0, vec![log_pointer()]);
            if out.offset.abs() < 0.01 {
                break;
            }
        }
        let pulled = frame(
            500.0,
            vec![
                log_pointer(),
                trackpad(egui::TouchPhase::Start, 0.0),
                trackpad(egui::TouchPhase::Move, 220.0),
            ],
        );
        assert!(pulled.raw_offset < -1.0);
        // While the fingers are still down (no End yet), narrowing the column must hold the
        // stretch rather than snapping it to an edge or reflowing the anchor.
        let resized = frame(460.0, vec![log_pointer()]);
        assert!(
            (resized.raw_offset - pulled.raw_offset).abs() < 0.5,
            "resize while fingers are down moved the held stretch: {pulled:?} -> {resized:?}"
        );
        // Lift: the spring must now pull monotonically back to the edge.
        let mut prev = frame(460.0, vec![log_pointer(), trackpad(egui::TouchPhase::End, 0.0)]).raw_offset;
        for step in 0..60 {
            let next = frame(460.0, vec![log_pointer()]).raw_offset;
            assert!(
                next >= prev - 0.01,
                "after release the spring moved outward at step {step}: {prev} -> {next}"
            );
            prev = next;
            if prev.abs() < 0.01 {
                break;
            }
        }
        let mut settled = frame(460.0, vec![log_pointer()]);
        for _ in 0..600 {
            if settled.raw_offset.abs() < 0.01 {
                break;
            }
            settled = frame(460.0, vec![log_pointer()]);
        }
        assert!(
            settled.raw_offset.abs() < 0.01,
            "bounce failed to settle after resize: {settled:?}"
        );
    }

    #[test]
    fn log_wheel_up_during_streaming_is_authoritative_and_bottom_rearms_follow() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = long_history(24);
        let mut state = ConversationUiState::default();
        let mut live = LiveTurn {
            assistant_text: "first line\n".to_owned(),
            ..Default::default()
        };
        let mut time = 0.0;
        macro_rules! frame {
            ($events:expr, $live:expr) => {
                log_tick(
                    &ctx,
                    &mut state,
                    &items,
                    Some($live),
                    &mut time,
                    LogFrameSpec {
                        width: 500.0,
                        offset: None,
                    },
                    $events,
                )
            };
        }

        let initial = frame!(vec![log_pointer()], &live);
        assert!(initial.following, "a fresh log follows the end");
        assert_eq!(initial.offset, initial.max);

        // Streaming growth while following keeps the end at the bottom.
        live.assistant_text.push_str(&"streamed line of text\n".repeat(40));
        let grown = frame!(vec![log_pointer()], &live);
        assert!(grown.following);
        assert_eq!(grown.offset, grown.max);
        assert!(grown.content_height > initial.content_height);

        // A wheel-up over the log takes over the viewport.
        let up = frame!(vec![log_pointer(), log_wheel(120.0)], &live);
        assert!(!up.following, "a wheel up must disarm follow");
        assert!(up.user_scrolled);
        assert!(up.offset < up.max - 10.0);

        // Let the wheel's own smoothing finish; it may carry the reader further up, never down.
        let mut parked = up.offset;
        for _ in 0..200 {
            let next = frame!(vec![log_pointer()], &live);
            assert!(!next.following, "the wheel tail re-armed follow");
            if (next.offset - parked).abs() < 0.001 {
                parked = next.offset;
                break;
            }
            parked = next.offset;
        }
        assert!(parked < up.max - 10.0);

        // More streaming text must not pull the reader back.
        live.assistant_text.push_str(&"another streamed chunk\n".repeat(80));
        let after = frame!(vec![log_pointer()], &live);
        assert!(!after.following);
        assert_eq!(after.offset, parked);
        assert!(after.max > up.max, "the live row grew");

        // Scrolling back to the end re-arms follow.
        let _ = frame!(vec![log_pointer(), log_wheel(-6000.0)], &live);
        let mut down = frame!(vec![log_pointer()], &live);
        for _ in 0..200 {
            if down.offset == down.max {
                break;
            }
            down = frame!(vec![log_pointer()], &live);
        }
        assert_eq!(down.offset, down.max);
        assert!(down.following, "reaching the end by wheel re-arms follow");

        live.assistant_text.push_str(&"more live content\n".repeat(40));
        let followed = frame!(vec![log_pointer()], &live);
        assert!(followed.following);
        assert_eq!(followed.offset, followed.max);
    }

    #[test]
    fn log_width_reflow_while_following_has_one_new_layout_and_stays_at_the_end() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = long_history(30);
        let mut state = ConversationUiState::default();
        let mut time = 0.0;
        macro_rules! frame {
            ($width:expr) => {
                log_tick(
                    &ctx,
                    &mut state,
                    &items,
                    None,
                    &mut time,
                    LogFrameSpec {
                        width: $width,
                        offset: None,
                    },
                    vec![log_pointer()],
                )
            };
        }

        let wide = frame!(520.0);
        assert!(wide.following);
        assert_eq!(wide.offset, wide.max);

        // The narrower column wraps the rows taller. Measure every row once for the new width,
        // then never again on an unchanged-width frame.
        let cacheable = items.iter().filter(|item| cacheable_row(item)).count();
        let narrow = frame!(320.0);
        assert!(narrow.following);
        assert_eq!(narrow.offset, narrow.max, "following ends at the new bottom");
        assert!(
            narrow.content_height > wide.content_height,
            "the narrower column is taller"
        );
        assert!(
            narrow.passes >= 2,
            "the reflow frame is re-run at the corrected bottom so the displayed pass is stable"
        );
        assert_eq!(
            narrow.measured_total,
            cacheable + narrow.measured_last,
            "a width change re-measures the history exactly once"
        );
        assert!(
            narrow.measured_last < cacheable,
            "the displayed pass reuses the new layout"
        );
        let tops = state.item_tops.clone();
        let settled = frame!(320.0);
        assert_eq!(settled.passes, 1, "a stable frame needs only one pass");
        assert!(
            settled.measured_last < cacheable,
            "the second frame reuses the new measurements"
        );
        assert_eq!(
            state.item_tops, tops,
            "row positions did not move again in content space"
        );
        assert_eq!(settled.content_height, narrow.content_height);
        assert_eq!(settled.offset, settled.max);
        assert!(settled.following);

        // Further displayed frames neither measure the history again nor alternate the offset.
        for _ in 0..8 {
            let frame = frame!(320.0);
            assert_eq!(frame.offset, frame.max);
            assert_eq!(frame.content_height, narrow.content_height);
            assert!(frame.following);
        }
    }

    #[test]
    fn log_width_reflow_while_reading_keeps_the_anchor_row_and_does_not_snap() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = long_history(30);
        let mut state = ConversationUiState::default();
        let mut time = 0.0;
        macro_rules! frame {
            ($width:expr, $events:expr, $override_offset:expr) => {
                log_tick(
                    &ctx,
                    &mut state,
                    &items,
                    None,
                    &mut time,
                    LogFrameSpec {
                        width: $width,
                        offset: $override_offset,
                    },
                    $events,
                )
            };
        }

        let wide = frame!(520.0, vec![log_pointer()], None);
        assert!(wide.following);
        let read_offset = wide.max - 600.0;
        assert!(read_offset > 0.0);
        // The app's existing reading pin: an explicit offset away from the end disarms follow.
        let reading = frame!(520.0, vec![log_pointer()], Some(read_offset));
        assert!(!reading.following);
        assert!((reading.offset - read_offset).abs() < 0.5);
        assert!(
            state
                .settle_viewport(
                    520.0,
                    reading.offset,
                    reading.inner_top,
                    reading.following,
                    reading.user_scrolled
                )
                .is_none()
        );
        let anchor = state.reading_anchor.expect("a reading anchor is recorded");
        let anchor_index = anchor.item;
        let anchor_screen_point = anchor.screen_point;
        let anchor_within = anchor.within;
        let parked = reading.offset;

        // Narrowing the column changes every row height above the anchor. The first frame at the
        // new width keeps the old offset; settle_viewport reports the offset that puts the anchor
        // row back under the same screen y, and the app applies it before the next paint.
        let narrow = frame!(320.0, vec![log_pointer()], None);
        assert!(!narrow.following);
        let target = state
            .settle_viewport(
                320.0,
                narrow.offset,
                narrow.inner_top,
                narrow.following,
                narrow.user_scrolled,
            )
            .expect("a width change yields an anchor correction");
        let fixed = frame!(320.0, vec![log_pointer()], Some(target));
        let fixed_next_top = fixed.anchor_tops.get(anchor_index + 1).copied().flatten();
        let fixed_point = fixed.anchor_tops[anchor_index]
            .map(|top| fixed_next_top.map_or(top, |next| top + anchor_within * (next - top)))
            .unwrap();
        assert!(
            (fixed_point - anchor_screen_point).abs() < 1.0,
            "the anchored point returned to its old screen position: {fixed_point} vs {anchor_screen_point}"
        );
        assert!(fixed.offset < fixed.max - 10.0, "reading is not snapped to the bottom");
        assert!(
            state
                .settle_viewport(
                    320.0,
                    fixed.offset,
                    fixed.inner_top,
                    fixed.following,
                    fixed.user_scrolled
                )
                .is_none(),
            "the correction does not ask for another offset"
        );

        // Further frames at the settled width are stable: same offset, same anchor y, no
        // oscillation back and forth.
        for _ in 0..8 {
            let frame = frame!(320.0, vec![log_pointer()], None);
            assert_eq!(frame.offset, fixed.offset);
            let next_top = frame.anchor_tops.get(anchor_index + 1).copied().flatten();
            let point = frame.anchor_tops[anchor_index]
                .map(|top| next_top.map_or(top, |next| top + anchor_within * (next - top)))
                .unwrap();
            assert!((point - fixed_point).abs() < 1.0, "the anchor drifted on a later frame");
            assert!(!frame.following);
            assert!(
                state
                    .settle_viewport(
                        320.0,
                        frame.offset,
                        frame.inner_top,
                        frame.following,
                        frame.user_scrolled
                    )
                    .is_none()
            );
        }
        assert!(parked < wide.max - 10.0);
    }

    #[test]
    fn a_manual_scroll_during_a_width_change_keeps_the_users_position() {
        // settle_viewport must never pull a reader back against a wheel that landed in the same
        // frame as a reflow.
        let mut state = ConversationUiState {
            item_tops: vec![Some(-100.0), Some(40.0), Some(200.0)],
            ..Default::default()
        };
        assert!(state.settle_viewport(500.0, 100.0, 0.0, false, false).is_none());
        let anchor = state.reading_anchor.expect("anchor");
        assert_eq!(anchor.item, 0);
        // Wheel this frame: no correction even though the width also changed.
        assert!(state.settle_viewport(300.0, 40.0, 0.0, false, true).is_none());
        assert!(
            state.reading_anchor.is_none(),
            "the anchor re-bases to the user's position"
        );
        // Following clears the anchor outright.
        state.item_tops = vec![Some(0.0)];
        assert!(state.settle_viewport(500.0, 10.0, 0.0, false, false).is_none());
        assert!(state.settle_viewport(500.0, 10.0, 0.0, true, false).is_none());
        assert!(state.reading_anchor.is_none());
    }

    #[test]
    fn reading_anchor_reflow_is_replayed_in_the_same_displayed_frame() {
        // Without the replay the corrected offset only lands on the following frame; that is the
        // two-step twitch this policy removes. The frame loop must therefore see a discard request
        // on the reflow pass and a clean second pass at the anchored offset.
        let ctx = egui::Context::default();
        let mut state = ConversationUiState {
            item_tops: vec![Some(-120.0), Some(0.0), Some(60.0)],
            ..Default::default()
        };
        assert!(state.settle_viewport(500.0, 100.0, 0.0, false, false).is_none());
        assert_eq!(state.reading_anchor.unwrap().item, 1);
        // The narrower layout moves the anchor row down by 20 px; the offset must grow by 20.
        state.item_tops = vec![Some(-100.0), Some(20.0), Some(70.0)];
        let mut pass = 0usize;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            pass += 1;
            let target = state.settle_viewport_reflow(ui.ctx(), 300.0, 100.0, 0.0, None, false);
            if pass == 1 {
                assert_eq!(target, Some(120.0));
                assert!(ui.ctx().will_discard(), "the reflow pass must be replayed");
            } else {
                assert_eq!(target, None, "the replayed pass must not ask for another pass");
            }
        });
        output.textures_delta.clear();
        assert_eq!(pass, 2);
        assert_eq!(output.platform_output.num_completed_passes, 2);
    }

    #[test]
    fn a_width_change_after_a_stable_frame_still_replays_the_reading_anchor() {
        let ctx = egui::Context::default();
        let mut state = ConversationUiState {
            item_tops: vec![Some(-120.0), Some(0.0), Some(60.0)],
            ..Default::default()
        };
        assert!(state.settle_viewport(500.0, 100.0, 0.0, false, false).is_none());
        // A settled frame at the old width must not be mistaken for a resize already in flight.
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(
                state
                    .settle_viewport_reflow(ui.ctx(), 500.0, 100.0, 0.0, None, false)
                    .is_none()
            );
        });
        output.drop_without_applying_deltas();

        state.item_tops = vec![Some(-100.0), Some(20.0), Some(70.0)];
        let mut pass = 0usize;
        let mut first_target = None;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            pass += 1;
            let target = state.settle_viewport_reflow(ui.ctx(), 300.0, 100.0, 0.0, None, false);
            if pass == 1 {
                first_target = target;
            }
        });
        output.drop_without_applying_deltas();
        assert_eq!(first_target, Some(120.0));
        assert_eq!(
            pass, 2,
            "the first width change after a stable frame needs its same-frame replay"
        );
    }

    #[test]
    fn a_continuous_width_change_does_not_replay_every_frame() {
        // A second change coalesces with the next width, never with the previous offset.
        let ctx = egui::Context::default();
        let mut state = ConversationUiState {
            item_tops: vec![Some(-120.0), Some(0.0), Some(60.0)],
            ..Default::default()
        };
        assert!(state.settle_viewport(500.0, 100.0, 0.0, false, false).is_none());
        // Record a settled displayed frame at the baseline width, as the app does every frame.
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(
                state
                    .settle_viewport_reflow(ui.ctx(), 500.0, 100.0, 0.0, None, false)
                    .is_none()
            );
        });
        output.drop_without_applying_deltas();
        state.item_tops = vec![Some(-100.0), Some(20.0), Some(70.0)];
        let mut first = None;
        let mut pass = 0;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            pass += 1;
            let target = state.settle_viewport_reflow(ui.ctx(), 300.0, 100.0, 0.0, None, false);
            if pass == 1 {
                first = target;
            } else {
                assert_eq!(target, None, "the replay must settle");
            }
        });
        output.textures_delta.clear();
        assert_eq!(first, Some(120.0));
        assert_eq!(output.platform_output.num_completed_passes, 2);

        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let width = state.wrap_width(ui.ctx(), 280.0);
            assert_eq!(width, 300.0);
            assert_eq!(
                state.settle_viewport_reflow(ui.ctx(), width, 120.0, 0.0, None, false),
                None
            );
            assert!(!ui.ctx().will_discard());
        });
        output.textures_delta.clear();
        assert_eq!(output.platform_output.num_completed_passes, 1);
        state.item_tops = vec![Some(-80.0), Some(30.0), Some(80.0)];
        let mut next = None;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let width = state.wrap_width(ui.ctx(), 280.0);
            assert_eq!(width, 280.0);
            next = next.or(state.settle_viewport_reflow(ui.ctx(), width, 120.0, 0.0, None, false));
        });
        assert_eq!(output.platform_output.num_completed_passes, 2);
        output.drop_without_applying_deltas();
        assert!(
            next.is_some_and(|next| (next - 131.666_66).abs() < 0.01),
            "the continuous reflow keeps the new fractional anchor: {next:?}"
        );
    }

    #[test]
    fn a_tall_item_keeps_its_fractional_reader_point_across_a_width_change() {
        let mut state = ConversationUiState {
            item_tops: vec![Some(100.0), Some(300.0), Some(400.0)],
            ..Default::default()
        };
        // The viewport top is a quarter of the way into the first item.
        assert!(state.settle_viewport(500.0, 200.0, 150.0, false, false).is_none());
        let anchor = state.reading_anchor.expect("tall-item anchor");
        assert_eq!(anchor.item, 0);
        assert!((anchor.within - 0.25).abs() < 0.001);
        assert!((anchor.screen_point - 150.0).abs() < 0.001);

        // The item becomes shorter; the same fractional point must stay at screen y 150.
        state.item_tops = vec![Some(70.0), Some(300.0), Some(400.0)];
        let target = state.settle_viewport(400.0, 200.0, 150.0, false, false);
        assert_eq!(target, Some(177.5));
    }

    #[test]
    fn log_scroll_bars_float_over_the_column_instead_of_rewrapping_it() {
        // The log's bars auto-hide and egui's current default floats them. The log pins that
        // policy itself so a globally solid style cannot reintroduce a layout dependency on bar
        // visibility: a non-floating bar reserves width while its fade animates, changing every
        // row's wrap width during a scroll. The content column must stay exactly as wide as the
        // viewport on every frame, visible bar or not.
        let column_width = |log_style: bool, visibility: egui::scroll_area::ScrollBarVisibility| -> f32 {
            let ctx = egui::Context::default();
            let mut width = 0.0;
            let mut time = 0.0;
            for _ in 0..16 {
                time += 0.016;
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        time: Some(time),
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
                        events: vec![egui::Event::PointerMoved(Pos2::new(100.0, 100.0))],
                        ..Default::default()
                    },
                    |ui| {
                        ui.scope_builder(
                            egui::UiBuilder::new().max_rect(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 300.0))),
                            |ui| {
                                ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
                                if log_style {
                                    install_log_scroll_style(ui);
                                }
                                let _ = egui::ScrollArea::vertical()
                                    .id_salt("bar-width-test")
                                    .auto_shrink([false, false])
                                    .scroll_bar_visibility(visibility)
                                    .show(ui, |ui| {
                                        width = ui.available_width();
                                        ui.add_space(3000.0);
                                    });
                            },
                        );
                    },
                );
                output.textures_delta.clear();
            }
            width
        };

        let visible = egui::scroll_area::ScrollBarVisibility::AlwaysVisible;
        assert_eq!(
            column_width(true, visible),
            500.0,
            "the floating log bar must not reserve any of the column"
        );
        assert!(
            column_width(false, visible) < 499.0,
            "a non-floating bar is what shrinks the column and triggers the reflow"
        );

        // The auto-hiding log style stays just as wide when the bar appears and fades while the
        // user scrolls: the visible bar is an overlay, not a layout change.
        let ctx = egui::Context::default();
        let mut widths = Vec::new();
        let mut time = 0.0;
        for step in 0..16 {
            time += 0.016;
            let mut events = vec![egui::Event::PointerMoved(Pos2::new(100.0, 100.0))];
            if step > 0 {
                events.push(log_wheel(40.0));
            }
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
                    ..Default::default()
                },
                |ui| {
                    ui.scope_builder(
                        egui::UiBuilder::new().max_rect(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 300.0))),
                        |ui| {
                            ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
                            install_log_scroll_style(ui);
                            let _ = egui::ScrollArea::vertical()
                                .id_salt("bar-width-animated-test")
                                .auto_shrink([false, false])
                                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::WhenScrolling)
                                .show(ui, |ui| {
                                    widths.push(ui.available_width());
                                    ui.add_space(3000.0);
                                });
                        },
                    );
                },
            );
            output.textures_delta.clear();
        }
        assert_eq!(widths.len(), 16);
        assert!(
            widths.iter().all(|width| (*width - widths[0]).abs() < 0.001),
            "the floating log column changed width while its auto-hiding bar animated: {widths:?}"
        );
    }

    #[test]
    fn content_growth_while_following_requests_the_frame_that_shows_the_correction() {
        // The stick correction is computed after the rows were laid out at the previous offset.
        // It must request the next frame itself, or the corrected offset waits for an unrelated
        // event and the viewport stays visibly short of the end.
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut items = long_history(20);
        let mut state = ConversationUiState::default();
        let mut time = 0.0;
        macro_rules! frame {
            ($items:expr) => {
                log_tick(
                    &ctx,
                    &mut state,
                    $items,
                    None,
                    &mut time,
                    LogFrameSpec {
                        width: 500.0,
                        offset: None,
                    },
                    vec![log_pointer()],
                )
            };
        }
        let start = frame!(&items);
        assert!(start.following);
        assert_eq!(start.offset, start.max);
        // A new row arrives while following; the rows are laid out at the old offset, the stick
        // correction moves the saved offset to the new end in this frame.
        items.push(text_user("a newly appended row that is not laid out yet", 900));
        let appended = frame!(&items);
        assert!(appended.following);
        assert_eq!(appended.offset, appended.max);
        assert!(
            appended.repaint_requested,
            "the stick correction must request the next frame"
        );
        // The next frame paints the same end, with no leftover shift.
        let shown = frame!(&items);
        assert_eq!(shown.offset, shown.max);
        assert_eq!(shown.content_height, appended.content_height);
    }

    #[test]
    fn log_column_width_is_stable_while_the_page_width_slides() {
        // The menubar / Workbench slide changes the visible width. The rows must keep wrapping at
        // the width the page settles at, so no frame along the slide rewraps the history.
        let settled = 860.0;
        let reference = log_column(settled, settled);
        assert_eq!(reference.content_width, 760.0, "the settled column reaches its cap");
        for visible in [596.0, 650.0, 700.0, 760.0, 860.0] {
            let column = log_column(settled, visible);
            assert!(
                (column.content_width - reference.content_width).abs() < 0.001,
                "the column rewrapped mid-slide at visible width {visible}: {column:?}"
            );
            assert!(column.left >= 0.0, "the column slid off the left edge: {column:?}");
            assert!(column.left <= reference.left + 0.001);
        }

        // A settled width below the cap stays equally stable; only the visible-width centering
        // moves while the slide reveals the column.
        let fluid = 650.0;
        let fluid_reference = log_column(fluid, fluid);
        for visible in [386.0, 500.0, 650.0] {
            assert!((log_column(fluid, visible).content_width - fluid_reference.content_width).abs() < 0.001);
        }
    }

    #[test]
    fn log_column_padding_ramps_across_the_old_narrow_switch() {
        // Side padding and wrap width must stay continuous across the 760 px boundary.
        let above = log_column(760.01, 760.01);
        let below = log_column(759.99, 759.99);
        // Only the window's own 0.02 px width difference may change the column here.
        assert!((above.content_width - below.content_width).abs() < 0.05);
        assert!((above.left - below.left).abs() < 0.02);

        for width in [360.0, 610.0, 705.0, 760.0, 810.0, 855.0, 1440.0] {
            let column = log_column(width, width);
            assert!((column.left * 2.0 + column.content_width - width).abs() < 0.01);
        }
        // The narrow end still uses the tighter inset and the wide end the cap.
        let narrow = log_column(600.0, 600.0);
        let wide = log_column(1000.0, 1000.0);
        assert!(
            narrow.left >= 50.0,
            "narrow column lost its tab-strip inset: {narrow:?}"
        );
        assert_eq!(wide.content_width, 760.0);
        assert!(wide.left > 50.0, "wide column should center inside its page: {wide:?}");
    }

    #[test]
    fn screen_rows_and_offset_stay_in_one_coordinate_system_through_bounce_and_late_coast() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = long_history(40);
        let mut state = ConversationUiState::default();

        fn frame_once(
            ctx: &egui::Context,
            items: &[ConvItem],
            state: &mut ConversationUiState,
            t: f64,
            events: Vec<egui::Event>,
            override_offset: Option<f32>,
        ) -> (f32, f32, usize, f32) {
            let mut out_off = 0.0;
            let mut max_off = 0.0;
            let mut icons = IconCache::default();
            let mut images = AttachmentImages::default();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(570.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |root| {
                    egui::CentralPanel::default().show(root, |ui| {
                        install_log_scroll_style(ui);
                        let log_rect = Rect::from_min_max(Pos2::ZERO, Pos2::new(570.0, 600.0));
                        ui.scope_builder(
                            egui::UiBuilder::new()
                                .max_rect(log_rect)
                                .layout(egui::Layout::top_down(egui::Align::Min)),
                            |ui| {
                                ui.set_clip_rect(log_rect);
                                install_log_scroll_style(ui);
                                let mut area = egui::ScrollArea::vertical()
                                    .id_salt("coord-sync-regression")
                                    .auto_shrink([false, false])
                                    .stick_to_bottom(true);
                                if let Some(o) = override_offset {
                                    area = area.vertical_scroll_offset(o);
                                }
                                let out = area.show(ui, |ui| {
                                    ui.add_space(20.0);
                                    ui.vertical(|ui| {
                                        ui.set_width(500.0);
                                        render(
                                            ui,
                                            LogView {
                                                items,
                                                live: None,
                                                width: 500.0,
                                                menu_anchor: None,
                                                style: test_log_style(),
                                                base_id: Id::unique(30001),
                                                images_dir: Path::new(""),
                                                link_base: None,
                                                find: None,
                                            },
                                            state,
                                            &mut icons,
                                            &mut images,
                                        );
                                    });
                                    ui.add_space(36.0);
                                });
                                out_off = out.state.unclamped_offset().y;
                                max_off = (out.content_size.y - out.inner_rect.height()).max(0.0);
                            },
                        );
                    });
                },
            );
            // Expectation: every drawn answer row's screen y must satisfy (y - screen_viewport_top) ≈
            // content_top - offset. With `outside_viewport` overscan of 128 px, the FIRST visible
            // answer row cannot sit far below the top (<= inner height + overscan) nor above -(row+overscan).
            let mut best: Option<(usize, f32)> = None;
            for cl in &output.shapes {
                if let egui::Shape::Text(ts) = &cl.shape
                    && let Some(rest) = ts.galley.text().strip_prefix("Answer ")
                    && let Some(colon) = rest.find(':')
                    && let Ok(num) = rest[..colon].parse::<usize>()
                {
                    let y = ts.pos.y + cl.transform_after_tessellation.translation.y;
                    if best.is_none_or(|(bn, _)| num < bn) {
                        best = Some((num, y));
                    }
                }
            }
            output.textures_delta.clear();
            let (bn, by) = best.unwrap_or((usize::MAX, -9999.0));
            (out_off, max_off, bn, by)
        }

        let tp = |phase: egui::TouchPhase, dy: f32| egui::Event::MouseWheel {
            time: None,
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, dy),
            phase,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::default(),
        };
        let mom = |dy: f32| egui::Event::MouseWheel {
            time: None,
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, dy),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Momentum,
            modifiers: egui::Modifiers::default(),
        };
        // Track the top-most visible row's (item index, screen y): across frames with unchanged
        // content, its screen position must move by exactly -(offset_now - offset_prev).
        let mut t = 0.0;
        // Park at bottom then scroll up into content and at top edge bounce:
        let _ = frame_once(&ctx, &items, &mut state, t, vec![log_pointer()], Some(0.0));
        let mut prev = frame_once(&ctx, &items, &mut state, t, vec![log_pointer()], None);
        for i in 0..45 {
            t += 1.0 / 60.0;
            let evs = match i {
                0 => vec![
                    log_pointer(),
                    tp(egui::TouchPhase::Start, 0.0),
                    tp(egui::TouchPhase::Move, 170.0),
                ],
                1 => vec![log_pointer(), tp(egui::TouchPhase::Move, 140.0)],
                2 => vec![log_pointer(), tp(egui::TouchPhase::End, 0.0)],
                // Finger still on pad when a late OS coast lump arrives: must be ignored by finger stream!
                5 => vec![log_pointer(), mom(-420.0)],
                6 => vec![
                    log_pointer(),
                    tp(egui::TouchPhase::Move, -30.0),
                    tp(egui::TouchPhase::End, 0.0),
                ],
                15 => vec![
                    log_pointer(),
                    tp(egui::TouchPhase::Start, 0.0),
                    tp(egui::TouchPhase::Move, 160.0),
                ],
                16 => vec![log_pointer(), tp(egui::TouchPhase::End, 0.0)],
                21 => vec![log_pointer(), mom(380.0)],
                _ => vec![log_pointer()],
            };
            let now = frame_once(&ctx, &items, &mut state, t, evs, None);
            if now.2 == prev.2 && now.2 != usize::MAX {
                let content_moved = prev.3 - now.3; // how far up the row moved on screen
                let expected = now.0 - prev.0;
                assert!(
                    (content_moved - expected).abs() < 1.5,
                    "frame {i}: painted row moved {content_moved:.2}px on screen but state.offset moved {expected:.2}px — layout/paint split flash"
                );
            }
            prev = now;
        }
    }

    #[test]
    fn a_twenty_thousand_line_card_holds_geometry_and_paints_only_visible_text() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let id = Symbol::History(1);
        let items = vec![
            text_user("Inspect output", 0),
            ConvItem::Tool {
                id,
                name: "shell".into(),
                ts: 1.0,
                args: serde_json::json!({"command":"example"}),
                result: Some(ToolResultInfo {
                    result: (0..20_001).map(|i| format!("line {i} 中文\r\n")).collect(),
                    ..Default::default()
                }),
            },
            ConvItem::Assistant {
                text: "done".into(),
                final_reply: true,
                decode_tps: None,
                ts: 2.0,
            },
        ];
        let mut state = ConversationUiState::default();
        state.open_work.insert(folded_turns(&items).remove(0).turn_key());
        state.open_tools.insert(id);
        let mut height = None;
        for (i, offset) in [0.0, 198_765.0, 397_000.0, 30_000.0, 0.0].into_iter().enumerate() {
            state.note_items_revision(1);
            let frame = log_frame(
                &ctx,
                &mut state,
                &items,
                None,
                i as f64 * 0.02,
                LogFrameSpec {
                    width: 500.0,
                    offset: Some(offset),
                },
                vec![],
            );
            assert!((10..=46).contains(&frame.output_rows), "{frame:?}");
            assert!(frame.content_height > 400_000.0);
            assert_eq!(frame.content_height, *height.get_or_insert(frame.content_height));
            assert_eq!(state.tool_cards.values().next().unwrap().output.len(), 20_001);
            assert!(ctx.fonts(|fonts| fonts.num_galleys_in_cache()) <= 4096);
        }
    }

    #[test]
    fn expanded_long_working_block_scrolls_with_bounded_visible_nodes_and_exact_height() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut items = vec![text_user("A long debugging request", 0)];
        for k in 0..40 {
            items.push(ConvItem::Tool {
                id: Symbol::History(items.len()),
                name: "run_command".into(),
                args: serde_json::json!({"command": format!("cargo test -p crate-{k}")}),
                result: Some(ToolResultInfo {
                    exit_code: Some(0),
                    killed: false,
                    cancelled: false,
                    duration_ms: 700,
                    sleep_end: None,
                    result: (0..30)
                        .map(|i| format!("line {i} of tool {k} output text"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                }),
                ts: 1.0 + k as f64,
            });
        }
        items.push(ConvItem::Assistant {
            text: "final answer".into(),
            ts: 3.0,
            final_reply: true,
            decode_tps: None,
        });
        items.push(turn_end("replied"));
        let mut state = ConversationUiState::default();
        for t in folded_turns(&items) {
            state.open_work.insert(t.turn_key());
        }
        // Also open every individual tool card to stress expanded cards spanning the viewport:
        for item in &items {
            if let ConvItem::Tool { id, .. } = item {
                state.open_tools.insert(*id);
            }
        }
        let mut t = 0.0;
        for _ in 0..6 {
            t += 1.0 / 60.0;
            state.note_items_revision(1);
            log_frame(
                &ctx,
                &mut state,
                &items,
                None,
                t,
                LogFrameSpec {
                    width: 500.0,
                    offset: Some(0.0),
                },
                vec![log_pointer()],
            );
        }
        let mut baseline_height = None;
        assert_eq!(state.open_tools.len(), 40);
        assert_eq!(state.tool_cards.len(), 40);
        TOOL_CARD_LAYOUTS.with(|n| n.set(0));
        for step in 0..40 {
            t += 1.0 / 60.0;
            let off = 500.0 + step as f32 * 180.0;
            state.note_items_revision(1);
            let p = log_frame(
                &ctx,
                &mut state,
                &items,
                None,
                t,
                LogFrameSpec {
                    width: 500.0,
                    offset: Some(off),
                },
                vec![log_pointer()],
            );
            assert!(
                (10..=50).contains(&p.output_rows),
                "{} submitted rows at {off}",
                p.output_rows
            );
            baseline_height.get_or_insert(p.content_height);
            assert!(
                (p.content_height - baseline_height.unwrap()).abs() < 0.05,
                "content height drifted with culling at offset {off}: {} vs {}",
                p.content_height,
                baseline_height.unwrap()
            );
        }
        assert_eq!(
            TOOL_CARD_LAYOUTS.with(std::cell::Cell::get),
            0,
            "scrolling must reuse layouts"
        );
        assert_eq!(
            state.gutter_numbers.slots.iter().flatten().count(),
            30,
            "all 40 cards share the gutter"
        );
    }

    #[test]
    fn rapid_repeated_bounces_with_os_coast_and_reversals_never_jump_poles() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = long_history(40);
        let mut state = ConversationUiState::default();
        let mut time = 0.0_f64;
        let tp = |phase: egui::TouchPhase, dy: f32| egui::Event::MouseWheel {
            time: None,
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, dy),
            phase,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::default(),
        };
        let momentum = |dy: f32| egui::Event::MouseWheel {
            time: None,
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, dy),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Momentum,
            modifiers: egui::Modifiers::default(),
        };
        // Park at the top.
        log_frame(
            &ctx,
            &mut state,
            &items,
            None,
            time,
            LogFrameSpec {
                width: 500.0,
                offset: Some(0.0),
            },
            vec![log_pointer()],
        );
        time += 1.0 / 60.0;
        log_frame(
            &ctx,
            &mut state,
            &items,
            None,
            time,
            LogFrameSpec {
                width: 500.0,
                offset: None,
            },
            vec![log_pointer(), log_wheel(200.0)],
        );

        let mut previous = 0.0_f32;
        for cycle in 0..10 {
            for step in 0..10 {
                time += 1.0 / 60.0;
                let evs = match step {
                    0 => vec![
                        log_pointer(),
                        tp(egui::TouchPhase::Start, 0.0),
                        tp(egui::TouchPhase::Move, 160.0),
                    ],
                    1 => vec![log_pointer(), tp(egui::TouchPhase::Move, 120.0)],
                    2 => vec![log_pointer(), tp(egui::TouchPhase::End, 0.0)],
                    3..=5 => vec![log_pointer(), momentum(70.0 * (0.5_f32).powi(step - 3))],
                    6 => vec![
                        log_pointer(),
                        tp(egui::TouchPhase::Start, 0.0),
                        tp(egui::TouchPhase::Move, -45.0),
                    ],
                    7 => vec![
                        log_pointer(),
                        tp(egui::TouchPhase::Move, -35.0),
                        tp(egui::TouchPhase::End, 0.0),
                    ],
                    _ => vec![log_pointer()],
                };
                let probe = log_frame(
                    &ctx,
                    &mut state,
                    &items,
                    None,
                    time,
                    LogFrameSpec {
                        width: 500.0,
                        offset: None,
                    },
                    evs,
                );
                let step_change = (probe.raw_offset - previous).abs();
                assert!(
                    step_change < 250.0,
                    "cycle {cycle} step {step}: single-frame jump of {step_change:.1}px ({previous:.1} -> {:.1}) — pole flash or teleport",
                    probe.raw_offset
                );
                assert!(
                    probe.raw_offset >= -probe.viewport_height / 6.0 - 1.0
                        && probe.raw_offset <= probe.max + probe.viewport_height / 6.0 + 1.0,
                    "cycle {cycle} step {step}: offset {:.1} escaped edge limits (max {})",
                    probe.raw_offset,
                    probe.max
                );
                previous = probe.raw_offset;
            }
        }
    }
}
