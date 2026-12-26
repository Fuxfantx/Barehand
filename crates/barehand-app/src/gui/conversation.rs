//! Journal history and the live turn state drawn on the conversation surface.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use barehand_agent::AgentEvent;
use barehand_core::config::{Density, FontChoice, Language};
use barehand_core::session::{JournalEvent, SessionStore};
use barehand_core::time::now_unix;
use barehand_core::transcript;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{layout_text, line, wash};
use egui::{Color32, CursorIcon, FontId, Galley, Id, Pos2, Rect, Sense, Stroke, StrokeKind, TextureId, Ui, Vec2};
use serde_json::Value;

use super::attachments::AttachmentImages;
use super::context_menu::{ContextAction, ContextMenu};
use super::i18n::t;
use super::markdown;
use super::pacing;
use super::selectable::{
    LayoutBands, WrappedLine, begin_chrome_frame, chrome_cursor, chrome_shapes, line_top, mark_chrome, measure_lines,
};
use super::timeline;
use crate::sent_files::{SentFile, split_message_files};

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
#[allow(dead_code)] // Wired into `app.rs` by the conversation host; kept callable for that.
pub fn install_log_scroll_style(ui: &mut Ui) {
    let scroll = &mut ui.spacing_mut().scroll;
    scroll.floating = true;
    scroll.floating_allocated_width = 0.0;
}

/// Maximum row width of the Session Log column.
const LOG_COLUMN_MAX: f32 = 760.0;
/// Width over which the narrow/wide side padding ramps instead of switching at one point.
const LOG_PADDING_RAMP: f32 = 120.0;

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
/// The row width depends only on `layout_width`, the width the page will have once a sidebar
/// slide or Workbench opening settles. The current `viewport_width` is used only to center the
/// column while it is revealed. A mid-slide frame therefore clips or centers the already-wrapped
/// history instead of rewrapping every row on every frame (which is what happened while the
/// content width followed the animated sidebar).
pub fn log_column(layout_width: f32, viewport_width: f32) -> LogColumn {
    let (pad_left, pad_right) = log_side_padding(layout_width);
    let settled_available = (layout_width - pad_left - pad_right).max(0.0);
    let content_width = settled_available.min(LOG_COLUMN_MAX);
    let visible_available = (viewport_width - pad_left - pad_right).max(0.0);
    LogColumn {
        content_width,
        left: pad_left + (visible_available - content_width).max(0.0) * 0.5,
    }
}

/// Wide windows use the reference 38/32 left/right pads; narrow ones use the tab-strip inset
/// (52/14). The change ramps over 120 px so resizing the window across the old 760 px switch
/// moves the column smoothly instead of jumping it sideways and changing its wrap width.
fn log_side_padding(layout_width: f32) -> (f32, f32) {
    let t = ((LOG_COLUMN_MAX - layout_width) / LOG_PADDING_RAMP).clamp(0.0, 1.0);
    let eased = t * t * (3.0 - 2.0 * t);
    (timeline::GUTTER + 14.0 * eased, 32.0 - 18.0 * eased)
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
    },
    Reasoning {
        text: String,
        summary: bool,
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

/// Outcome metadata of one shell call.
#[derive(Clone, Debug, Default)]
pub struct ToolResultInfo {
    pub exit_code: Option<i32>,
    pub killed: bool,
    pub cancelled: bool,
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

/// A request from the latest failed turn's Try again action: rewind the conversation to before
/// this user message and send it again with the same images.
#[derive(Clone, Debug)]
pub struct RetryRequest {
    pub user_index: u32,
    pub text: String,
    pub images: Vec<String>,
    pub audio: Vec<String>,
    pub ts: f64,
}

/// The message a failed latest turn can try again with, if the failure is the last row.
pub fn retry_target(items: &[ConvItem]) -> Option<RetryRequest> {
    let ConvItem::TurnEnd {
        status,
        summary: _,
        ts: _,
    } = items.last()?
    else {
        return None;
    };
    if !matches!(status.as_str(), "error" | "refused" | "context_full") {
        return None;
    }
    let end = items.len().saturating_sub(1);
    let start = items[..end]
        .iter()
        .rposition(|item| {
            matches!(
                item,
                ConvItem::TurnEnd { .. } | ConvItem::Assistant { final_reply: true, .. }
            )
        })
        .map(|index| index + 1)
        .unwrap_or(0);
    items[start..end].iter().find_map(|item| match item {
        ConvItem::User {
            text,
            images,
            audio,
            user_index,
            queued: false,
            ts,
        } => Some(RetryRequest {
            user_index: *user_index,
            text: text.clone(),
            images: images.clone(),
            audio: audio.clone(),
            ts: *ts,
        }),
        _ => None,
    })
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
    if transcript::text_of(selected) != expected_text {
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
    pub retry: u32,
    pub delay_ms: u64,
    pub message: String,
}

fn retry_note_text(retry: &RetryInfo, language: Language) -> String {
    let seconds = (retry.delay_ms / 1000).max(1);
    match language {
        Language::Chinese => format!(
            "连接问题 — {seconds} 秒后重试{}. {}",
            if retry.retry > 1 {
                format!("（第 {} 次）", retry.retry)
            } else {
                String::new()
            },
            retry.message
        ),
        Language::English => format!(
            "Connection problem — retrying in {seconds}s{}. {}",
            if retry.retry > 1 {
                format!(" (attempt {})", retry.retry)
            } else {
                String::new()
            },
            retry.message
        ),
    }
}

/// Display labels and resolved on-disk names of one steer message's attachments.
struct SteerLink {
    label: String,
    kind: SteerLinkKind,
}

enum SteerLinkKind {
    Image(usize),
    Audio,
    File(String),
}

fn steer_links(images: &[String], audio: &[String], files: &[String]) -> Vec<SteerLink> {
    let mut links = Vec::with_capacity(images.len() + audio.len() + files.len());
    for (index, _) in images.iter().enumerate() {
        links.push(SteerLink {
            label: format!("Image {}", index + 1),
            kind: SteerLinkKind::Image(index),
        });
    }
    for (index, _) in audio.iter().enumerate() {
        links.push(SteerLink {
            label: format!("Audio Clip {}", index + 1),
            kind: SteerLinkKind::Audio,
        });
    }
    for name in files {
        let display = Path::new(name)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| name.clone());
        links.push(SteerLink {
            label: display,
            kind: SteerLinkKind::File(name.clone()),
        });
    }
    links
}

/// Process notes carry no kind in the journal. A model switched mid-turn is informational and a
/// retry/connection warning is the one note the person must be able to spot in a completed
/// timeline, so both keep the live status's amber ink and dot instead of fading into the ordinary
/// grey notes.
fn note_color(text: &str, palette: Palette) -> Color32 {
    let lower = text.to_lowercase();
    if lower.starts_with("new model \u{b7}")
        || lower.contains("retry")
        || lower.contains("retrying")
        || lower.contains("connection problem")
        || text.contains("重试")
        || text.contains("连接")
    {
        palette.amber
    } else {
        palette.soft
    }
}

/// The live process order. Reasoning, notes, retries and tool calls are one sequence, so the
/// Working block can draw them in the order they happened rather than in separate groups.
#[derive(Clone, Debug, PartialEq)]
pub enum LiveNode {
    Reasoning,
    Summary,
    Note(usize),
    Retry,
    Tool(usize),
}

/// The unfinalized part of one running turn. The journal keeps the completed model calls.
#[derive(Clone, Debug, Default)]
pub struct LiveTurn {
    pub assistant_text: String,
    pub reasoning_text: String,
    /// Provider-generated reasoning summary, when that is all the model exposes.
    pub reasoning_summary: String,
    pub tools: Vec<LiveTool>,
    pub nodes: Vec<LiveNode>,
    pub retry: Option<RetryInfo>,
    pub notices: Vec<String>,
    pub model_call: u32,
    /// Unix time when the running turn began, for the Working line's elapsed time.
    pub started: f64,
    /// The tool most recently addressed by an output/end event, so a streaming node does not
    /// scan every earlier node in a large Working block. Cleared whenever tools are cleared.
    pub(crate) last_tool: Option<usize>,
    pub(crate) has_reasoning_node: bool,
    pub(crate) has_summary_node: bool,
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
    fn tool_index(&mut self, id: &str) -> Option<usize> {
        if let Some(index) = self.last_tool
            && self.tools.get(index).is_some_and(|tool| tool.id == id)
        {
            return Some(index);
        }
        self.last_tool = self.tools.iter().position(|tool| tool.id == id);
        self.last_tool
    }

    /// Fold one agent event into the live state. Completed calls are journaled separately; this is
    /// only what the window needs between reloads.
    pub fn apply(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::TurnStarted { model_call } => {
                self.model_call = *model_call;
                self.assistant_text.clear();
                self.reasoning_text.clear();
                self.reasoning_summary.clear();
                self.tools.clear();
                self.notices.clear();
                self.nodes.clear();
                self.retry = None;
                self.last_tool = None;
                self.has_reasoning_node = false;
                self.has_summary_node = false;
            }
            AgentEvent::Retrying {
                retry,
                delay_ms,
                message,
            } => {
                // The host must discard partial text from the failed attempt.
                self.assistant_text.clear();
                self.reasoning_text.clear();
                self.reasoning_summary.clear();
                self.tools.clear();
                self.notices.clear();
                self.nodes.clear();
                self.last_tool = None;
                self.has_reasoning_node = false;
                self.has_summary_node = false;
                self.retry = Some(RetryInfo {
                    retry: *retry,
                    delay_ms: *delay_ms,
                    message: message.clone(),
                });
                self.nodes.push(LiveNode::Retry);
            }
            AgentEvent::TextDelta { text } => {
                self.retry = None;
                self.assistant_text.push_str(text);
            }
            AgentEvent::ReasoningDelta { text } => {
                self.reasoning_text.push_str(text);
                if !self.has_reasoning_node {
                    self.nodes.push(LiveNode::Reasoning);
                    self.has_reasoning_node = true;
                }
            }
            AgentEvent::ReasoningSummaryDelta { text } => {
                self.reasoning_summary.push_str(text);
                if !self.has_summary_node {
                    self.nodes.push(LiveNode::Summary);
                    self.has_summary_node = true;
                }
            }
            AgentEvent::ToolCall {
                id,
                name,
                arguments: _,
                args,
            } => {
                self.retry = None;
                self.tools.push(LiveTool {
                    id: id.clone(),
                    name: name.clone(),
                    args: args.clone(),
                    output: String::new(),
                    result: None,
                });
                self.nodes.push(LiveNode::Tool(self.tools.len() - 1));
                self.last_tool = Some(self.tools.len() - 1);
            }
            AgentEvent::ToolOutput { id, text } => {
                if let Some(index) = self.tool_index(id)
                    && let Some(tool) = self.tools.get_mut(index)
                {
                    append_live_output(&mut tool.output, text);
                }
            }
            AgentEvent::ToolEnd {
                id,
                name,
                exit_code,
                killed,
                cancelled,
                result,
                ..
            } => {
                if let Some(index) = self.tool_index(id)
                    && let Some(tool) = self.tools.get_mut(index)
                {
                    tool.output = String::new();
                    tool.result = Some(ToolResultInfo {
                        exit_code: *exit_code,
                        killed: *killed,
                        cancelled: *cancelled,
                        result: result.clone(),
                    });
                } else {
                    self.tools.push(LiveTool {
                        id: id.clone(),
                        name: name.clone(),
                        args: Value::Null,
                        output: String::new(),
                        result: Some(ToolResultInfo {
                            exit_code: *exit_code,
                            killed: *killed,
                            cancelled: *cancelled,
                            result: result.clone(),
                        }),
                    });
                    self.nodes.push(LiveNode::Tool(self.tools.len() - 1));
                    self.last_tool = Some(self.tools.len() - 1);
                }
            }
            AgentEvent::Notice { text } => {
                self.notices.push(text.clone());
                self.nodes.push(LiveNode::Note(self.notices.len() - 1));
            }
            _ => {}
        }
    }
}

/// Persistent UI-only state for the tool cards and folded work runs.
pub struct ConversationUiState {
    pub open_tools: HashSet<Symbol>,
    /// Completed tool runs the person opened; they are folded by default.
    open_work: HashSet<String>,
    /// The live turn's work section; open while the model works unless the person folds it.
    pub live_work_open: bool,
    /// Whether the live work section was closed automatically when output text began.
    pub live_text_auto_folded: bool,
    /// Reasoning nodes the person opened, keyed by item or live identity.
    pub open_reasoning: HashSet<String>,
    pub open_steers: HashSet<String>,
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
    /// The width of the previous rendered frame. During a continuous resize only the first
    /// frame of a width-change run requests a multi-pass replay; repeating that every frame
    /// doubles layout work and triggers egui's repeated-discard warning. The flags below are
    /// recorded once per displayed frame so the passes of a replayed frame agree.
    last_reflow_width: Option<f32>,
    last_reflow_width_changed: bool,
    reflow_frame: Option<u64>,
    reflow_frame_repeated: bool,
    /// Scalar row geometry, retained until the card finishes collapsing.
    tool_cards: HashMap<Id, ToolCardLayout>,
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

#[derive(Default)]
struct ToolCardLayout {
    key: u64,
    has_content: bool,
    command_height: f32,
    output: Vec<WrappedLine>,
    output_width: f32,
    row_height: f32,
    separator_space: f32,
    body_width: f32,
    gutter: f32,
}

impl Default for ConversationUiState {
    fn default() -> Self {
        Self {
            open_tools: HashSet::new(),
            open_work: HashSet::new(),
            live_work_open: true,
            live_text_auto_folded: false,
            open_reasoning: HashSet::new(),
            open_steers: HashSet::new(),
            item_tops: Vec::new(),
            origin: 0.0,
            live_reply_rect: None,
            find_target_rect: None,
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
            last_reflow_width_changed: false,
            reflow_frame: None,
            reflow_frame_repeated: false,
            tool_cards: HashMap::new(),
            gutter_numbers: GutterNumbers::default(),
        }
    }
}

impl ConversationUiState {
    pub(super) fn toggle_work(&mut self, key: &str) {
        if !self.open_work.remove(key) {
            self.open_work.insert(key.to_owned());
        }
        self.layout.disclosures_changed = true;
    }

    pub fn item_top(&self, index: usize) -> Option<f32> {
        Some(self.origin + self.item_tops.get(index).copied().flatten()?)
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
    #[allow(dead_code)] // Wired into `app.rs` by the conversation host; kept callable for that.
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

    /// [`Self::settle_viewport`] for a live frame: when it returns a correction, ask egui to run
    /// the frame again at that offset. The app's captured frame is then the one at the reader's
    /// old row and screen position; the half-reflowed pass is never displayed (nor is its input
    /// handled, if the app follows egui's multi-pass convention). Without this the offset would
    /// only land on the following frame, which is the visible two-step twitch on a width change.
    #[allow(clippy::too_many_arguments)]
    #[allow(dead_code)] // Wired into `app.rs` by the conversation host; kept callable for that.
    pub fn settle_viewport_reflow(
        &mut self,
        ctx: &egui::Context,
        width: f32,
        offset: f32,
        viewport_top: f32,
        following: bool,
        user_moved: bool,
    ) -> Option<f32> {
        let frame = ctx.cumulative_frame_nr();
        if self.reflow_frame != Some(frame) {
            let width_changed = self
                .last_reflow_width
                .is_some_and(|previous| (previous - width).abs() > 0.01);
            self.reflow_frame = Some(frame);
            self.reflow_frame_repeated = width_changed && self.last_reflow_width_changed;
            self.last_reflow_width = Some(width);
            self.last_reflow_width_changed = width_changed;
        }
        let target = self.settle_viewport(width, offset, viewport_top, following, user_moved);
        if target.is_some() {
            if !self.reflow_frame_repeated {
                ctx.request_discard("conversation: keep the reading anchor across a width reflow");
            }
            // If multi-pass is unavailable, or this is a continuous resize, the override lands
            // on the next frame. The first frame of a width-change run still gets the exact
            // same-frame replay, so the reader never sees a half-reflowed frame.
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
    runs: Vec<ToolRun>,
    folded: Vec<FoldedTurn>,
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
        self.rows = Vec::new();
        self.revision = Some(stamp);
        self.rebuild(items);
    }

    fn rebuild(&mut self, items: &[ConvItem]) {
        self.runs = work_runs(items);
        self.folded = folded_turns(items);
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

/// Called after the leading gap, so neither adjacent margin is cached. Only immutable,
/// non-interactive node heights are reusable; open folds and async images measure normally.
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

fn paint_timeline(ui: &Ui, x: f32, dots: &[f32], palette: Palette) {
    let clip = ui.clip_rect();
    for pair in dots.windows(2) {
        let start = pair[0] + 5.5;
        let end = pair[1] - 5.5;
        if end > start && end >= clip.top() && start <= clip.bottom() {
            ui.painter()
                .line_segment([Pos2::new(x, start), Pos2::new(x, end)], Stroke::new(1.0, palette.edge));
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

fn tool_card_layout_key(width: f32, scale: f32, command: Option<&str>, output: &str) -> u64 {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    width.to_bits().hash(&mut hash);
    scale.to_bits().hash(&mut hash);
    command.hash(&mut hash);
    output.hash(&mut hash);
    hash.finish()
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

fn build_tool_card_layout(
    ctx: &egui::Context,
    width: f32,
    key: u64,
    command: Option<&str>,
    output: &str,
    palette: Palette,
) -> ToolCardLayout {
    let has_output = !output.is_empty();
    if command.is_none() && !has_output {
        return ToolCardLayout {
            key,
            ..ToolCardLayout::default()
        };
    }
    let border = 1.0;
    let pad = 12.0;
    let body_width = width - 18.0;
    let full_text_width = (body_width - border * 2.0 - pad * 2.0).max(20.0);
    let command_height = command.map_or(0.0, |text| {
        tool_line(ctx, text, full_text_width, palette)
            .size()
            .y
            .max(TOOL_LINE_HEIGHT)
    });
    let line_count = output.lines().count();
    let digits = (line_count.max(1).ilog10() + 1) as f32;
    let gutter = 10.0 + digits * 7.5;
    let output_width = (full_text_width - gutter - 8.0).max(20.0);
    let mut rows = Vec::new();
    measure_lines(&mut rows, output, line_count, |_, line| {
        tool_line(ctx, line, output_width, palette)
            .size()
            .y
            .max(TOOL_LINE_HEIGHT)
    });
    let output_height = rows.last().map_or(0.0, |row| row.bottom);
    let separator_space = if command.is_some() && has_output {
        8.0 + border + 8.0
    } else {
        0.0
    };
    let row_height = border * 2.0 + 8.0 + command_height + separator_space + output_height + 8.0;
    ToolCardLayout {
        key,
        has_content: true,
        command_height,
        output: rows,
        output_width,
        row_height,
        separator_space,
        body_width,
        gutter,
    }
}

#[cfg(test)]
thread_local! {
    static SKIPPED_TOOL_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TOOL_CARD_LAYOUTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Opacity of a row that is arriving: it starts at `from` and eases to fully opaque.
fn arriving_opacity(elapsed_s: f32, seconds: f32, from: f32) -> f32 {
    from + (1.0 - from) * barehand_ui::motion::ease_out((elapsed_s / seconds).clamp(0.0, 1.0))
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
    let t = barehand_ui::motion::ease_out(elapsed / seconds);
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
        && outside_viewport(ui, 22.0)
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

/// Draw a node-timeline body in a real layout region whose height eases between closed and its
/// measured content height. Expansion and collapse are the same clip/fade of the same measured
/// body, so the nodes below move with it rather than jumping when the fold state flips. `lift`
/// raises the painted body while it closes (and lets it settle from that offset when it opens)
/// without leaving a second, independently positioned copy of the body around.
fn fold_body<R>(
    ui: &mut Ui,
    id: Id,
    open: bool,
    width: f32,
    lift: f32,
    trim_trailing: bool,
    draw: impl FnOnce(&mut Ui) -> R,
) -> Option<R> {
    let ctx = ui.ctx().clone();
    // Call every frame, open or closed: a closed disclosure must keep a zero target registered so
    // its first open starts at zero instead of jumping straight to the fully open layout.
    let progress = barehand_ui::motion::fraction_with(
        &ctx,
        id.with("progress"),
        if open { 1.0 } else { 0.0 },
        barehand_ui::motion::ENTER_SECONDS,
    );
    if !open && progress <= 0.0 {
        return None;
    }
    let height_id = id.with("height");
    let stored = ctx.data(|data| data.get_temp::<f32>(height_id)).unwrap_or(0.0);
    let start = ui.cursor().min;
    // While open, use the height measured in this frame. A body that grows (streaming reasoning,
    // a late tool result) must push the rows below immediately instead of being clipped for one
    // frame by last frame's measurement. During the eased transition the stored height is the
    // full extent that the clip interpolates.
    let fully_open = progress >= 1.0;
    // Fully open bodies can be taller than 100k points. Clip to the viewport, not a
    // synthetic maximum document height.
    let visible = if fully_open { f32::INFINITY } else { stored * progress };
    // Node dots sit at x=3.5 and reach a little past the body's left edge; a clip exactly at the
    // body edge cut their left arcs into a C at some DPIs. Keep the vertical clip (the unfold
    // height) but give the rail's discs their overhang on both sides.
    let clip = Rect::from_min_max(
        Pos2::new(start.x - 8.0, start.y),
        Pos2::new(start.x + width + 8.0, start.y + visible),
    )
    .intersect(ui.clip_rect());
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .scope_id(id.with("body"))
            .max_rect(Rect::from_min_size(start, Vec2::new(width, f32::INFINITY)))
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(clip);
    child.multiply_opacity(progress);
    let layer = child.layer_id();
    let mark = barehand_ui::motion::mark(&ctx, layer);
    let result = draw(&mut child);
    if lift != 0.0 && progress < 1.0 {
        barehand_ui::motion::transform_since(
            &ctx,
            layer,
            mark,
            egui::emath::TSTransform::from_translation(Vec2::new(0.0, -lift * (1.0 - progress))),
        );
    }
    let measured = child.min_rect().height().max(0.0);
    if measured > 0.0 {
        ctx.data_mut(|data| data.insert_temp(height_id, measured));
    }
    let allocated = if fully_open { measured } else { visible };
    if allocated > 0.0 {
        ui.allocate_space(Vec2::new(width, allocated));
        if trim_trailing {
            // An allocation advances the cursor by the item spacing after it. Bodies that include
            // their trailing spacing in `measured` trim that duplicate so the allocated height is
            // exactly `allocated` all the way down to zero, with no last-frame spacing snap.
            ui.add_space(-ui.spacing().item_spacing.y);
        }
    }
    Some(result)
}

/// One contiguous run of tool rows, folded into a single "Worked" line once it is complete.
#[derive(Clone, Debug, PartialEq)]
struct ToolRun {
    start: usize,
    end: usize,
    key: String,
    started: f64,
    ended: f64,
    failed: usize,
    stopped: usize,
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

/// Find every contiguous tool run. The boundary after a run supplies its end time; a run at the
/// very end of the list is the live turn's trailing work.
fn work_runs(items: &[ConvItem]) -> Vec<ToolRun> {
    let mut runs = Vec::new();
    let mut boundary_ts: Option<f64> = None;
    let mut index = 0usize;
    while index < items.len() {
        if is_process_item(&items[index]) {
            let start = index;
            let mut end = start + 1;
            while end < items.len() && is_process_item(&items[end]) {
                end += 1;
            }
            let started = boundary_ts.unwrap_or_else(|| item_ts(&items[start]));
            let ended = if end < items.len() {
                item_ts(&items[end])
            } else {
                items[start..end]
                    .iter()
                    .map(item_ts)
                    .fold(f64::NEG_INFINITY, f64::max)
                    .max(started)
            };
            let mut failed = 0usize;
            let mut stopped = 0usize;
            for item in &items[start..end] {
                if let ConvItem::Tool {
                    result: Some(result), ..
                } = item
                {
                    if result.cancelled || result.killed {
                        stopped += 1;
                    } else if result.exit_code.is_some_and(|code| code != 0) {
                        failed += 1;
                    }
                }
            }
            let key = format!("work-{start}");
            runs.push(ToolRun {
                start,
                end,
                key,
                started,
                ended,
                failed,
                stopped,
            });
            index = end;
        } else {
            boundary_ts = Some(item_ts(&items[index]));
            index += 1;
        }
    }
    runs
}

/// A completed turn folds every intermediate model message and tool call before its final answer
/// into one disclosure, exactly like FreeHand's `.turn`.
struct FoldedTurn {
    start: usize,
    end: usize,
    answer: usize,
    key: String,
    started: f64,
    ended: f64,
    failed: usize,
    stopped: usize,
    assistants: usize,
}

fn folded_turns(items: &[ConvItem]) -> Vec<FoldedTurn> {
    let mut turns = Vec::new();
    let mut start: Option<usize> = None;
    let mut has_work = false;
    for (index, item) in items.iter().enumerate() {
        match item {
            ConvItem::User { .. } | ConvItem::TurnEnd { .. } => {
                start = None;
                has_work = false;
            }
            ConvItem::Steer { .. } => {}
            ConvItem::Assistant { final_reply: true, .. } => {
                if let Some(begin) = start
                    && has_work
                    && begin < index
                {
                    let mut failed = 0usize;
                    let mut stopped = 0usize;
                    let mut assistants = 0usize;
                    for item in &items[begin..index] {
                        assistants += usize::from(matches!(item, ConvItem::Assistant { .. }));
                        if let ConvItem::Tool {
                            result: Some(result), ..
                        } = item
                        {
                            if result.cancelled || result.killed {
                                stopped += 1;
                            } else if result.exit_code.is_some_and(|code| code != 0) {
                                failed += 1;
                            }
                        }
                    }
                    turns.push(FoldedTurn {
                        start: begin,
                        end: index,
                        answer: index,
                        assistants,
                        key: format!("turn-{begin}-{index}"),
                        started: item_ts(&items[begin]),
                        ended: item_ts(item),
                        failed,
                        stopped,
                    });
                }
                start = None;
                has_work = false;
            }
            ConvItem::Assistant { final_reply: false, .. } => {
                start.get_or_insert(index);
            }
            ConvItem::Reasoning { .. } => {
                start.get_or_insert(index);
                has_work = true;
            }
            ConvItem::Note { .. } => {
                start.get_or_insert(index);
                has_work = true;
            }
            ConvItem::Tool { .. } => {
                start.get_or_insert(index);
                has_work = true;
            }
        }
    }
    turns
}

fn folded_label(turn: &FoldedTurn, language: Language) -> String {
    let elapsed = (turn.ended - turn.started).max(0.0);
    if elapsed >= 1.0 {
        match language {
            Language::Chinese => format!("用了 {}", format_duration(elapsed)),
            Language::English => format!("Worked for {}", format_duration(elapsed)),
        }
    } else {
        t(language, "Worked", "已工作").to_owned()
    }
}

fn folded_counts(turn: &FoldedTurn, language: Language) -> String {
    let mut parts = Vec::new();
    if turn.failed > 0 {
        parts.push(match language {
            Language::Chinese => format!("{} 个失败", turn.failed),
            Language::English => format!("{} failed", turn.failed),
        });
    }
    if turn.stopped > 0 {
        parts.push(match language {
            Language::Chinese => format!("{} 个已停止", turn.stopped),
            Language::English => format!("{} stopped", turn.stopped),
        });
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", parts.join(" · "))
    }
}

fn format_duration(seconds: f64) -> String {
    let seconds = seconds.round().max(0.0) as u64;
    if seconds >= 3600 {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

/// How long until the Working line's elapsed label next changes. `format_duration` rounds to the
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

fn worked_label(run: &ToolRun, language: Language) -> String {
    let elapsed = (run.ended - run.started).max(0.0);
    if elapsed >= 1.0 {
        match language {
            Language::Chinese => format!("用了 {}", format_duration(elapsed)),
            Language::English => format!("Worked for {}", format_duration(elapsed)),
        }
    } else {
        t(language, "Worked", "已工作").to_owned()
    }
}

fn run_counts(run: &ToolRun, language: Language) -> String {
    let mut parts = Vec::new();
    if run.failed > 0 {
        parts.push(match language {
            Language::Chinese => format!("{} 个失败", run.failed),
            Language::English => format!("{} failed", run.failed),
        });
    }
    if run.stopped > 0 {
        parts.push(match language {
            Language::Chinese => format!("{} 个已停止", run.stopped),
            Language::English => format!("{} stopped", run.stopped),
        });
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", parts.join(" · "))
    }
}

/// Indexed changes to already-persisted rows. A result may complete a call from an older batch.
#[derive(Debug)]
enum RowEdit {
    ToolResult(ToolResultInfo),
    FinalReply,
}

impl RowEdit {
    fn apply(self, item: &mut ConvItem) {
        match (self, item) {
            (Self::ToolResult(info), ConvItem::Tool { result, .. }) => *result = Some(info),
            (Self::FinalReply, ConvItem::Assistant { final_reply, .. }) => *final_reply = true,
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

#[derive(Default)]
struct JournalParser {
    tools: HashMap<String, usize>,
    last_assistant: Option<usize>,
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
                        },
                    );
                }
            }
            JournalEvent::Reasoning { text, summary, ts } => {
                if !text.trim().is_empty() {
                    self.push(delta, ConvItem::Reasoning { text, summary, ts });
                }
            }
            JournalEvent::Note { text, ts } => {
                if !text.trim().is_empty() {
                    self.push(delta, ConvItem::Note { text, ts });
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
                result,
                ts,
                ..
            } => {
                let info = ToolResultInfo {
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
            JournalEvent::TurnEnd { status, summary, ts } => {
                if status == "replied" {
                    if let Some(index) = self.last_assistant {
                        delta.edit(index, RowEdit::FinalReply);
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

/// File IDs distinguish atomic replacement even if creation/modified timestamps were preserved.
#[cfg(windows)]
#[allow(unsafe_code)] // Narrow native identity query; never maps or mutates journal memory.
fn journal_file_id(file: &std::fs::File) -> std::io::Result<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: File owns a live handle for the duration of the call; info is writable storage.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.map_err(std::io::Error::from)?;
    Ok((
        info.dwVolumeSerialNumber,
        ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
    ))
}

#[cfg(not(windows))]
fn journal_file_id(_file: &std::fs::File) -> std::io::Result<(u32, u64)> {
    Ok((0, 0))
}

/// Bytes per verification block. A block is digested once and then stands for itself.
const VERIFY_BLOCK: usize = 64 * 1024;

/// Recheck the head and these last blocks, including the one still being written.
const RECHECK_BLOCKS: usize = 2;

/// The journal is append-only in normal use. Keep only fingerprints and the unfinished
/// JSONL record, not a second copy of all the strings already owned by `ConvItem`.
#[derive(Default)]
pub(super) struct JournalCursor {
    bytes: usize,
    pending: Vec<u8>,
    blocks: Vec<u64>,
    file_id: Option<(u32, u64)>,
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

impl JournalCursor {
    pub fn source_len(&self) -> u64 {
        self.bytes as u64
    }

    /// Leave the file at the append point and its final partial block in `buffer`.
    /// A changed timestamp *without* growth warrants checking the middle as well.
    fn verify(&mut self, file: &mut std::fs::File, buffer: &mut [u8], full: bool) -> std::io::Result<bool> {
        use std::io::{Read, Seek, SeekFrom};
        let first = if full {
            0
        } else {
            self.blocks.len().saturating_sub(RECHECK_BLOCKS)
        };
        for index in (0..first.min(1)).chain(first..self.blocks.len()) {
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

    pub fn refresh(&mut self, path: &Path) -> std::io::Result<JournalDelta> {
        // No partially parsed batch can become the base of a subsequent append.
        // The UI retains its last committed rows until a complete replacement arrives.
        self.read_snapshot(path).map_err(|error| {
            *self = Self::default();
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                std::io::ErrorKind::WouldBlock.into()
            } else {
                error
            }
        })
    }

    fn read_snapshot(&mut self, path: &Path) -> std::io::Result<JournalDelta> {
        use std::io::{Read, Seek};
        let mut file = match std::fs::File::open(path) {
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
        let file_id = journal_file_id(&file)?;
        let created = before.created().ok();
        let modified = before.modified().ok();
        let len = before.len() as usize;
        let mut buffer = vec![0; VERIFY_BLOCK.min(len)];
        #[cfg(test)]
        {
            self.verified = 0;
        }
        let reset = self.file_id != Some(file_id)
            || created != self.created
            || len < self.bytes
            || !self.verify(&mut file, &mut buffer, len == self.bytes && modified != self.modified)?;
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
        let current_file = std::fs::File::open(path)?;
        let current = current_file.metadata()?;
        // A long first parse can overlap the next append. Publish that complete
        // prefix now instead of restarting from byte zero until the writer stops.
        delta.more = current.len() > before.len();
        let stable = |meta: &std::fs::Metadata| {
            meta.created().ok() == created
                && (meta.len() > before.len() || (meta.len() == before.len() && meta.modified().ok() == modified))
        };
        let mut current_file = current_file;
        if !stable(&after)
            || !stable(&current)
            || journal_file_id(&current_file)? != file_id
            || (delta.more && !self.verify(&mut current_file, &mut buffer, false)?)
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

/// Read the journal of one session into drawable rows (one-shot consumers).
pub fn load_items(store: &SessionStore, id: &str) -> Vec<ConvItem> {
    let Ok(files) = store.files(id) else {
        return Vec::new();
    };
    let mut parser = JournalParser::default();
    let mut delta = JournalDelta::default();
    barehand_core::session::visit_journal(&files, |event| parser.event(event, &mut delta));
    delta.appended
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

/// Paint the log rows. `width` is the conversation column width, not the viewport width.
#[allow(clippy::too_many_arguments)]
pub fn render(
    ui: &mut Ui,
    items: &[ConvItem],
    live: Option<&LiveTurn>,
    width: f32,
    content_top: f32,
    palette: Palette,
    language: Language,
    font: FontChoice,
    font_size: f32,
    density: Density,
    icons: &mut IconCache,
    base_id: Id,
    state: &mut ConversationUiState,
    images_cache: &mut AttachmentImages,
    images_dir: &Path,
    open_image: &mut Option<ImageOpen>,
    rewind_request: &mut Option<RewindRequest>,
    branch_request: &mut Option<BranchRequest>,
    retry_request: &mut Option<RetryRequest>,
    open_file_request: &mut Option<PathBuf>,
    open_image_path_request: &mut Option<PathBuf>,
    link_base: Option<&Path>,
    context_menu: &mut Option<ContextMenu>,
    find: Option<(&super::find::Query, usize, usize)>,
) {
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
    let pacing_call = live.map(|turn| (turn.started.to_bits(), turn.model_call));
    if pacing_call != state.pacing_call || live.is_some_and(|turn| turn.assistant_text.is_empty()) {
        state.pacing.reset();
        state.pacing_call = pacing_call;
    }
    // The header is painted over the top of the scrolling log. A secondary click there belongs
    // to the window chrome, never to the hidden row underneath it.
    let pointer_in_content = ui
        .ctx()
        .input(|input| input.pointer.latest_pos())
        .is_none_or(|position| position.y >= content_top);
    let retry = retry_target(items);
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
            let key = turn.key.as_str();
            let open = state.open_work.contains(key);
            // Count the assistants over the complete turn even while it is collapsed or animating.
            // The body uses the same numbers but no longer advances this outer counter.
            let first_assistant = assistant_number;
            assistant_number += turn.assistants;
            let body_id = Id::unique((base_id, "turn-body", key));
            let outside = !bands.overlaps(turn_top, 22.0);
            if state.layout.skip_group(ui, body_id, open, can_skip && outside) {
                culled.push(turn_top + header_advance);
                pending_margin = 4.0;
                index = turn.answer;
                continue;
            }
            // Keep the settled prefix seekable even while the latest Working
            // group animates, streams tool output, or changes its own folds.
            recording &= !state.layout.closing_candidates.contains(&body_id);
            culled.flush(ui, width);
            gap(ui, 12.0, &mut pending_margin);
            let header_clicked = draw_work_header(
                ui,
                &folded_label(turn, language),
                &folded_counts(turn, language),
                open,
                width,
                palette,
                Id::unique((base_id, "turn-header", key)),
            );
            if header_clicked {
                state.toggle_work(key);
            }
            let body_width = width.max(40.0);
            let body_spacing = ui.spacing().item_spacing.y;
            let mut number_in_body = first_assistant;
            let _ = fold_body(ui, body_id, open, body_width, 0.0, false, |ui| {
                // Once a turn is done its node timeline expands in full: no inner scroll area and
                // no height cap, so every process node is present in one pass.
                ui.set_width(body_width);
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut body_margin = 0.0_f32;
                let node_x = ui.cursor().min.x + 3.5;
                let mut node_dots = Vec::new();
                for item_index in turn.start..turn.end {
                    let item = &items[item_index];
                    let top: f32 = match item {
                        ConvItem::Assistant { .. } => 12.0,
                        _ => 2.0,
                    };
                    gap(ui, top, &mut body_margin);
                    let node_top_y = ui.cursor().top();
                    if is_process_item(item) {
                        node_dots.push(node_top_y + 11.0);
                    }
                    state.item_tops[item_index] = Some(node_top_y - origin);
                    match item {
                        ConvItem::Assistant { text, ts, final_reply } => {
                            number_in_body += 1;
                            let inner_width = (body_width - 18.0).max(1.0);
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
                                        ui.add_space(18.0);
                                        ui.vertical(|ui| {
                                            ui.set_width(inner_width);
                                            draw_assistant(
                                                ui,
                                                text,
                                                *final_reply,
                                                *ts,
                                                inner_width,
                                                palette,
                                                language,
                                                font,
                                                font_size,
                                                icons,
                                                Id::unique((base_id, "item", item_index)),
                                                number_in_body,
                                                branch_request,
                                                link_base,
                                                open_file_request,
                                                open_image_path_request,
                                                images_cache,
                                            );
                                        });
                                    });
                                },
                            );
                        }
                        ConvItem::Tool { .. } => {
                            let header_id = Id::unique((base_id, "tool", item_index, "header"));
                            history_tool(ui, state, item, header_id, body_width, palette, language, can_skip);
                        }
                        ConvItem::Reasoning { .. } => history_reasoning(
                            ui,
                            state,
                            item,
                            item_index,
                            base_id,
                            "fold-reasoning",
                            body_width,
                            palette,
                            language,
                            icons,
                            can_skip,
                        ),
                        ConvItem::Note { text, .. } => {
                            process_node(ui, &mut state.layout, item_index, body_width, can_skip, |ui| {
                                draw_note(ui, text, body_width, note_color(text, palette));
                            });
                        }
                        _ => {}
                    }
                    let open_card = matches!(
                        item,
                        ConvItem::Tool { id, args, result, .. }
                            if tool_card_is_open(state, *id, args, result.as_ref(), None)
                    );
                    body_margin = if open_card { TOOL_CARD_BOTTOM_GAP } else { top };
                }
                paint_timeline(ui, node_x, &node_dots, palette);
                // Preserve the old scope's trailing item spacing and the turn's closing rule
                // inside the measured region. The enclosing allocation supplies the rule's own
                // spacing, so the open layout is exactly the closed layout plus this body.
                ui.add_space(body_spacing);
                ui.add_space(10.0);
                let (line, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
                ui.painter().rect_filled(line, 0.0, palette.hair);
                ui.add_space(4.0);
            });
            pending_margin = pending_margin.max(4.0);
            index = turn.answer;
            continue;
        }
        while runs_at.peek().is_some_and(|run| run.start < index) {
            runs_at.next();
        }
        if let Some(run) = runs_at.peek().copied().filter(|run| run.start == index) {
            runs_at.next();
            let run_top = culled.top(ui) + pending_margin.max(4.0);
            state.item_tops[run.start..run.end].fill(Some(run_top - origin));
            let open = state.open_work.contains(&run.key);
            let body_id = Id::unique((base_id, "work-body", run.key.as_str()));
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
            let header_clicked = draw_work_header(
                ui,
                &worked_label(run, language),
                &run_counts(run, language),
                open,
                width,
                palette,
                Id::unique((base_id, "work-header", run.key.as_str())),
            );
            let header_end = ui.cursor().min;
            if pointer_in_content
                && ui.input(|input| input.pointer.secondary_clicked())
                && let Some(anchor) = ui.ctx().input(|input| input.pointer.latest_pos())
                && Rect::from_min_size(header_start, Vec2::new(width, (header_end.y - header_start.y).max(1.0)))
                    .contains(anchor)
            {
                *context_menu = Some(work_context_menu(run, items, open, anchor, language));
            }
            if header_clicked {
                state.toggle_work(&run.key);
            }
            let body_spacing = ui.spacing().item_spacing.y;
            let _ = fold_body(ui, body_id, open, width.max(1.0), 0.0, false, |ui| {
                let node_x = ui.cursor().min.x + 3.5;
                let mut node_dots = Vec::new();
                let mut body_margin = 0.0_f32;
                for tool_index in run.start..run.end {
                    let item = &items[tool_index];
                    gap(ui, 2.0, &mut body_margin);
                    let tool_start = ui.cursor().min;
                    state.item_tops[tool_index] = Some(tool_start.y - origin);
                    node_dots.push(tool_start.y + 11.0);
                    if let ConvItem::Tool { id, args, result, .. } = item {
                        let header_id = Id::unique((base_id, "tool", tool_index, "header"));
                        history_tool(ui, state, item, header_id, width, palette, language, can_skip);
                        let tool_end = ui.cursor().min;
                        if pointer_in_content
                            && ui.input(|input| input.pointer.secondary_clicked())
                            && let Some(anchor) = ui.ctx().input(|input| input.pointer.latest_pos())
                            && Rect::from_min_size(tool_start, Vec2::new(width, (tool_end.y - tool_start.y).max(1.0)))
                                .contains(anchor)
                        {
                            *context_menu = Some(item_context_menu(item, anchor, language, None, None));
                        }
                        body_margin = if tool_card_is_open(state, *id, args, result.as_ref(), None) {
                            TOOL_CARD_BOTTOM_GAP
                        } else {
                            2.0
                        };
                    } else if matches!(item, ConvItem::Reasoning { .. }) {
                        history_reasoning(
                            ui,
                            state,
                            item,
                            tool_index,
                            base_id,
                            "reasoning",
                            width,
                            palette,
                            language,
                            icons,
                            can_skip,
                        );
                        body_margin = 2.0;
                    } else if let ConvItem::Note { text, .. } = item {
                        process_node(ui, &mut state.layout, tool_index, width, can_skip, |ui| {
                            draw_note(ui, text, width, note_color(text, palette));
                        });
                        body_margin = 2.0;
                    }
                }
                paint_timeline(ui, node_x, &node_dots, palette);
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
            ConvItem::User { .. } => (if density == Density::Compact { 14.0 } else { 28.0 }, 30.0),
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
        ui.scope_builder(egui::UiBuilder::new().scope_id(Id::unique((base_id, index))), |ui| {
            let item_start = ui.cursor().min;
            match item {
                ConvItem::User {
                    text,
                    images,
                    audio,
                    queued,
                    ts,
                    user_index,
                } => {
                    let rising = state
                        .fresh
                        .filter(|(fresh_index, _)| *fresh_index == index)
                        .map(|(_, started)| (settle_now - started) as f32);
                    paint_arriving_row(ui, rising, barehand_ui::motion::CALM_SECONDS, 0.0, |ui| {
                        draw_user(
                            ui,
                            &mut UserBubble {
                                text,
                                images,
                                audio,
                                queued: *queued,
                                ts: *ts,
                                user_index: *user_index,
                                base_id,
                                item_index: index,
                                open_image: &mut *open_image,
                                rewind_request: &mut *rewind_request,
                                open_file_request: &mut *open_file_request,
                            },
                            &mut BubbleMedia {
                                image_cache: &mut *images_cache,
                                image_dir: images_dir,
                                icons: &mut *icons,
                            },
                            width,
                            palette,
                            language,
                            font_size,
                        )
                    });
                }
                ConvItem::Assistant { text, ts, final_reply } => {
                    let settling = state
                        .settled
                        .filter(|(settled_index, _)| *settled_index == index)
                        .map(|(_, started)| (settle_now - started) as f32);
                    paint_settled_reply(ui, settling, |ui| {
                        draw_assistant(
                            ui,
                            text,
                            *final_reply,
                            *ts,
                            width,
                            palette,
                            language,
                            font,
                            font_size,
                            icons,
                            Id::unique((base_id, "item", index)),
                            assistant_number,
                            branch_request,
                            link_base,
                            open_file_request,
                            open_image_path_request,
                            images_cache,
                        );
                    });
                }
                ConvItem::Tool {
                    id,
                    name,
                    args,
                    result,
                    ts: _,
                } => draw_tool(
                    ui,
                    *id,
                    name,
                    args,
                    result.as_ref(),
                    None,
                    false,
                    false,
                    width,
                    palette,
                    language,
                    Id::unique((base_id, "tool", index, "header")),
                    state,
                ),
                ConvItem::Reasoning { .. } => history_reasoning(
                    ui,
                    state,
                    item,
                    index,
                    base_id,
                    "reasoning",
                    width,
                    palette,
                    language,
                    icons,
                    can_skip,
                ),
                ConvItem::Note { text, ts: _ } => {
                    draw_note(ui, text, width, palette.muted);
                }
                ConvItem::Steer {
                    text,
                    images,
                    audio,
                    files,
                    ts: _,
                } => {
                    let key = format!("steer-{index}");
                    let open = state.open_steers.contains(&key);
                    if draw_steer(
                        ui,
                        text,
                        images,
                        audio,
                        files,
                        images_dir,
                        open_image,
                        open_file_request,
                        link_base,
                        Id::unique((base_id, "steer", index)),
                        open,
                        width,
                        palette,
                        language,
                    ) {
                        state.layout.disclosures_changed = true;
                        if open {
                            state.open_steers.remove(&key);
                        } else {
                            state.open_steers.insert(key);
                        }
                    }
                }
                ConvItem::TurnEnd { status, summary, ts: _ } => {
                    if draw_turn_end(
                        ui,
                        status,
                        summary,
                        retry.as_ref(),
                        width,
                        palette,
                        language,
                        icons,
                        Id::unique((base_id, "turn-end", index)),
                    ) && let Some(target) = retry.as_ref()
                    {
                        *retry_request = Some(target.clone());
                    }
                }
            }
            let item_end = ui.cursor().min;
            if pointer_in_content
                && ui.input(|input| input.pointer.secondary_clicked())
                && let Some(anchor) = ui.ctx().input(|input| input.pointer.latest_pos())
                && Rect::from_min_size(item_start, Vec2::new(width, (item_end.y - item_start.y).max(1.0)))
                    .contains(anchor)
            {
                *context_menu = Some(item_context_menu(
                    item,
                    anchor,
                    language,
                    if matches!(item, ConvItem::Assistant { .. }) {
                        Some(assistant_number)
                    } else {
                        None
                    },
                    retry.as_ref(),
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
            y: culled.top(ui) - origin,
            margin: pending_margin,
        });
    }
    culled.flush(ui, width);
    // The highest edge of the persisted history. The live turn below can add text of its own,
    // which is not part of an index-based find hit.
    let history_bottom = ui.cursor().top();

    if let Some(live) = live {
        // Keep the Working line's elapsed time moving while a turn is in progress, but wake at
        // the next whole displayed-second boundary instead of twice a second forever.
        let elapsed = (live.started > 0.0).then(|| (now_unix() - live.started).max(0.0));
        if let Some(delay) = elapsed.and_then(working_repaint_delay) {
            ui.ctx().request_repaint_after(delay);
        }
        if !live.assistant_text.is_empty() {
            if !state.live_text_auto_folded {
                state.live_text_auto_folded = true;
                state.live_work_open = false;
            }
        } else if state.live_text_auto_folded {
            state.live_text_auto_folded = false;
            state.live_work_open = true;
        }
        let label = live_description(items, live, trailing, language);
        let mut took = String::new();
        if let Some(elapsed) = elapsed
            && elapsed >= 1.0
        {
            took = format!(" · {}", format_duration(elapsed));
        }
        gap(ui, 14.0, &mut pending_margin);
        if let Some(run) = trailing {
            // A find hit in persisted trailing work targets the live disclosure when collapsed.
            state.item_tops[run.start..run.end].fill(Some(ui.cursor().top() - origin));
        }
        if draw_work_header(
            ui,
            &label,
            &took,
            state.live_work_open,
            width,
            palette,
            Id::unique((base_id, "live-work-header")),
        ) {
            state.live_work_open = !state.live_work_open;
        }
        if state.live_work_open {
            if !live.nodes.is_empty() {
                if let Some(run) = trailing {
                    for tool_index in run.start..run.end {
                        if let ConvItem::Tool {
                            id,
                            name,
                            args,
                            result,
                            ts: _,
                        } = &items[tool_index]
                        {
                            gap(ui, 2.0, &mut pending_margin);
                            state.item_tops[tool_index] = Some(ui.cursor().top() - origin);
                            draw_tool(
                                ui,
                                *id,
                                name,
                                args,
                                result.as_ref(),
                                None,
                                false,
                                tool_index + 1 < run.end || !live.nodes.is_empty(),
                                width,
                                palette,
                                language,
                                Id::unique((base_id, "tool", tool_index, "header")),
                                state,
                            );
                            pending_margin = if tool_card_is_open(state, *id, args, result.as_ref(), None) {
                                TOOL_CARD_BOTTOM_GAP
                            } else {
                                2.0
                            };
                        }
                    }
                }
                let node_x = ui.cursor().min.x + 3.5;
                let mut node_dots = Vec::new();
                for (node_index, node) in live.nodes.iter().enumerate() {
                    let has_next = node_index + 1 < live.nodes.len();
                    // Every process node uses the same 2 px lead as the tool header uses above
                    // its own card. The old Retry=4 special case made the gap after a failed tool
                    // twice the header/card gap in the same timeline.
                    gap(ui, 2.0, &mut pending_margin);
                    let node_top = ui.cursor().min;
                    node_dots.push(node_top.y + 11.0);
                    match node {
                        LiveNode::Reasoning => {
                            let reasoning = live.reasoning_text.trim();
                            if !reasoning.is_empty() {
                                let key = "live-reasoning".to_owned();
                                let open = state.open_reasoning.contains(&key);
                                if draw_reasoning_node(
                                    ui,
                                    &ReasoningNode {
                                        text: reasoning,
                                        summary: false,
                                        open,
                                        width,
                                        id: Id::unique((base_id, "live-reasoning")),
                                    },
                                    palette,
                                    language,
                                    icons,
                                ) {
                                    if open {
                                        state.open_reasoning.remove(&key);
                                    } else {
                                        state.open_reasoning.insert(key);
                                    }
                                }
                                pending_margin = 8.0;
                            }
                        }
                        LiveNode::Summary => {
                            let summary = live.reasoning_summary.trim();
                            if !summary.is_empty() {
                                draw_reasoning_node(
                                    ui,
                                    &ReasoningNode {
                                        text: summary,
                                        summary: true,
                                        open: true,
                                        width,
                                        id: Id::unique((base_id, "live-reasoning-summary")),
                                    },
                                    palette,
                                    language,
                                    icons,
                                );
                                pending_margin = 8.0;
                            }
                        }
                        LiveNode::Note(index) => {
                            if let Some(note) = live.notices.get(*index) {
                                draw_note(ui, note, width, note_color(note, palette));
                                pending_margin = 6.0;
                            }
                        }
                        LiveNode::Retry => {
                            if let Some(retry) = &live.retry {
                                let note = retry_note_text(retry, language);
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    ui.add_space(16.0);
                                    super::status_card::draw_retry_status(
                                        ui,
                                        icons,
                                        &note,
                                        (width - 16.0).max(1.0),
                                        palette,
                                    );
                                });
                                pending_margin = 8.0;
                            }
                        }
                        LiveNode::Tool(index) => {
                            if let Some(tool) = live.tools.get(*index) {
                                let card = Symbol::Live(*index);
                                let header_id = Id::unique((base_id, "tool", "live", index, "header"));
                                draw_tool(
                                    ui,
                                    card,
                                    &tool.name,
                                    &tool.args,
                                    tool.result.as_ref(),
                                    if tool.result.is_some() {
                                        None
                                    } else {
                                        Some(tool.output.as_str())
                                    },
                                    tool.result.is_none(),
                                    has_next,
                                    width,
                                    palette,
                                    language,
                                    header_id,
                                    state,
                                );

                                pending_margin = if tool_card_is_open(
                                    state,
                                    card,
                                    &tool.args,
                                    tool.result.as_ref(),
                                    if tool.result.is_some() {
                                        None
                                    } else {
                                        Some(tool.output.as_str())
                                    },
                                ) {
                                    TOOL_CARD_BOTTOM_GAP
                                } else {
                                    2.0
                                };
                            }
                        }
                    }
                }
                paint_timeline(ui, node_x, &node_dots, palette);
            } else {
                let reasoning = live.reasoning_text.trim();
                if !reasoning.is_empty() {
                    gap(ui, 6.0, &mut pending_margin);
                    let key = "live-reasoning".to_owned();
                    let open = state.open_reasoning.contains(&key);
                    if draw_reasoning_node(
                        ui,
                        &ReasoningNode {
                            text: reasoning,
                            summary: false,
                            open,
                            width,
                            id: Id::unique((base_id, "live-reasoning")),
                        },
                        palette,
                        language,
                        icons,
                    ) {
                        if open {
                            state.open_reasoning.remove(&key);
                        } else {
                            state.open_reasoning.insert(key);
                        }
                    }
                    pending_margin = 8.0;
                }
                let summary = live.reasoning_summary.trim();
                if !summary.is_empty() {
                    gap(ui, 6.0, &mut pending_margin);
                    draw_reasoning_node(
                        ui,
                        &ReasoningNode {
                            text: summary,
                            summary: true,
                            open: true,
                            width,
                            id: Id::unique((base_id, "live-reasoning-summary")),
                        },
                        palette,
                        language,
                        icons,
                    );
                    pending_margin = 8.0;
                }
                for notice in &live.notices {
                    gap(ui, 6.0, &mut pending_margin);
                    draw_note(ui, notice, width, palette.muted);
                    pending_margin = 6.0;
                }
                if let Some(retry) = &live.retry {
                    gap(ui, 8.0, &mut pending_margin);
                    let notice = retry_note_text(retry, language);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(16.0);
                        super::status_card::draw_retry_status(ui, icons, &notice, (width - 16.0).max(1.0), palette);
                    });
                    pending_margin = 8.0;
                }
                if let Some(run) = trailing {
                    for tool_index in run.start..run.end {
                        if let ConvItem::Tool {
                            id,
                            name,
                            args,
                            result,
                            ts: _,
                        } = &items[tool_index]
                        {
                            gap(ui, 2.0, &mut pending_margin);
                            state.item_tops[tool_index] = Some(ui.cursor().top() - origin);
                            let header_id = Id::unique((base_id, "tool", tool_index, "header"));
                            draw_tool(
                                ui,
                                *id,
                                name,
                                args,
                                result.as_ref(),
                                None,
                                false,
                                tool_index + 1 < run.end,
                                width,
                                palette,
                                language,
                                header_id,
                                state,
                            );

                            pending_margin = if tool_card_is_open(state, *id, args, result.as_ref(), None) {
                                TOOL_CARD_BOTTOM_GAP
                            } else {
                                2.0
                            };
                        }
                    }
                }
                for (live_index, tool) in live.tools.iter().enumerate() {
                    gap(ui, 2.0, &mut pending_margin);
                    let card = Symbol::Live(live_index);
                    let header_id = Id::unique((base_id, "tool", "live", live_index, "header"));
                    draw_tool(
                        ui,
                        card,
                        &tool.name,
                        &tool.args,
                        tool.result.as_ref(),
                        if tool.result.is_some() {
                            None
                        } else {
                            Some(tool.output.as_str())
                        },
                        tool.result.is_none(),
                        live_index + 1 < live.tools.len(),
                        width,
                        palette,
                        language,
                        header_id,
                        state,
                    );

                    pending_margin = if tool_card_is_open(
                        state,
                        card,
                        &tool.args,
                        tool.result.as_ref(),
                        if tool.result.is_some() {
                            None
                        } else {
                            Some(tool.output.as_str())
                        },
                    ) {
                        TOOL_CARD_BOTTOM_GAP
                    } else {
                        2.0
                    };
                }
            }
        }
        if !live.assistant_text.is_empty() {
            let dt = ui.input(|input| input.stable_dt);
            let shown = if barehand_ui::motion::enabled(ui.ctx()) {
                state.pacing.advance(&live.assistant_text, dt)
            } else {
                live.assistant_text.len()
            };
            if shown < live.assistant_text.len() {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
            }
            gap(ui, 12.0, &mut pending_margin);
            let reply_top = ui.cursor().top();
            draw_assistant(
                ui,
                &live.assistant_text[..shown],
                false,
                0.0,
                width,
                palette,
                language,
                font,
                font_size,
                icons,
                Id::unique((base_id, "live-md")),
                0,
                branch_request,
                link_base,
                open_file_request,
                open_image_path_request,
                images_cache,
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
    if let Some((query, target, current_ordinal)) = find {
        state.find_target_rect = paint_find_highlights(
            ui,
            query,
            highlight_layer,
            highlight_start,
            state,
            target,
            history_bottom,
            palette.find_highlight(),
            current_ordinal,
        );
    }
    ui.set_selection_rect(previous_selection);
    state.structure = structure;
}

/// Paint the current find match over the exact glyph runs of its target item. The target item's
/// rows have already been laid out, so the shape list carries the real wrapped rows, inline chips
/// and syntax galleys instead of the raw Markdown source.
#[allow(clippy::too_many_arguments)]
fn paint_find_highlights(
    ui: &Ui,
    query: &super::find::Query,
    layer: egui::LayerId,
    start: usize,
    state: &ConversationUiState,
    target: usize,
    history_bottom: f32,
    color: Color32,
    current_ordinal: usize,
) -> Option<Rect> {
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
    let chrome = chrome_shapes(ui.ctx());
    let mut seen = HashSet::new();
    let texts: Vec<(Arc<Galley>, Pos2, egui::emath::TSTransform)> = ui.ctx().graphics_mut(|graphics| {
        graphics
            .get(layer)
            .map(|list| {
                list.all_entries()
                    .enumerate()
                    .skip(start)
                    .filter_map(|(index, clipped)| {
                        if chrome.contains(&(layer, index)) {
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
    if texts.is_empty() {
        return None;
    }
    let painter = ui.painter().clone();
    let mut visual_ordinal = 0usize;
    let mut target_rect = None;
    let clip = ui.clip_rect();
    for (galley, pos, transform) in texts {
        let mut cursor = (0, 0);
        query.for_each_range(galley.text(), |range| {
            let current = visual_ordinal == current_ordinal;
            galley_char_rects(&galley, range, &mut cursor, |rect| {
                let rect = transform.mul_rect(rect.translate(pos.to_vec2()));
                if current && target_rect.is_none() {
                    target_rect = Some(rect);
                }
                if clip.intersects(rect) {
                    painter.rect_filled(rect, 3.0, color);
                    if current {
                        painter.rect_filled(rect, 3.0, color);
                    }
                }
            });
            visual_ordinal += 1;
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
        state.layout.disclosures_changed |= state.open_work.insert(turn.key.clone());
    }
    let runs = &state.structure.runs;
    if let Some(run) = runs
        .get(runs.partition_point(|r| r.end <= index))
        .filter(|r| r.start <= index)
    {
        state.layout.disclosures_changed |= state.open_work.insert(run.key.clone());
    }
    match &items[index] {
        ConvItem::Tool { id, .. } => {
            state.layout.disclosures_changed |= state.open_tools.insert(*id);
        }
        ConvItem::Reasoning { .. } => {
            let key = if turn.is_some() {
                format!("fold-reasoning-{index}")
            } else {
                format!("reasoning-{index}")
            };
            state.layout.disclosures_changed |= state.open_reasoning.insert(key);
        }
        ConvItem::Steer { .. } => {
            state.layout.disclosures_changed |= state.open_steers.insert(format!("steer-{index}"));
        }
        _ => {}
    }
}

fn item_context_menu(
    item: &ConvItem,
    anchor: Pos2,
    language: Language,
    assistant: Option<usize>,
    retry: Option<&RetryRequest>,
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
        ConvItem::Reasoning { text, summary, .. } => {
            menu.heading = Some(
                t(
                    language,
                    if *summary { "Reasoning summary" } else { "Reasoning" },
                    if *summary { "推理摘要" } else { "推理" },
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
        ConvItem::TurnEnd { status, summary, .. } => {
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
            if matches!(status.as_str(), "error" | "refused" | "context_full")
                && let Some(retry) = retry
            {
                menu.item(
                    t(language, "Try again", "重试"),
                    Some("refresh"),
                    None,
                    ContextAction::Retry(retry.clone()),
                );
            }
        }
    }
    menu
}

fn work_context_menu(run: &ToolRun, items: &[ConvItem], open: bool, anchor: Pos2, language: Language) -> ContextMenu {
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
    if calls.trim().is_empty() {
        menu.disabled(t(language, "Copy the calls", "复制调用"), Some("copy"), None);
    } else {
        menu.item(
            t(language, "Copy the calls", "复制调用"),
            Some("copy"),
            None,
            ContextAction::Copy(calls.trim_end().to_owned()),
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
        ContextAction::ToggleWork(run.key.clone()),
    );
    menu
}

/// The media a user bubble paints with: its image cache, the session's image folder and the glyph cache.
struct BubbleMedia<'a> {
    image_cache: &'a mut AttachmentImages,
    image_dir: &'a Path,
    icons: &'a mut IconCache,
}

/// One user bubble: its content, its identity in the layout and the requests its controls raise.
struct UserBubble<'a> {
    text: &'a str,
    images: &'a [String],
    audio: &'a [String],
    queued: bool,
    ts: f64,
    user_index: u32,
    base_id: Id,
    item_index: usize,
    open_image: &'a mut Option<ImageOpen>,
    rewind_request: &'a mut Option<RewindRequest>,
    open_file_request: &'a mut Option<PathBuf>,
}

fn draw_user(
    ui: &mut Ui,
    bubble: &mut UserBubble,
    media: &mut BubbleMedia,
    width: f32,
    palette: Palette,
    language: Language,
    font_size: f32,
) {
    let (text, images, audio, queued, ts, user_index, base_id, item_index) = (
        bubble.text,
        bubble.images,
        bubble.audio,
        bubble.queued,
        bubble.ts,
        bubble.user_index,
        bubble.base_id,
        bubble.item_index,
    );
    let open_image = &mut *bubble.open_image;
    let rewind_request = &mut *bubble.rewind_request;
    let open_file_request = &mut *bubble.open_file_request;
    let images_cache = &mut *media.image_cache;
    let images_dir = media.image_dir;
    let icons = &mut *media.icons;
    let (display_text, files) = split_message_files(text);
    if let Some(path) = draw_sent_file_pills(ui, &files, width, palette, icons, base_id, item_index) {
        *open_file_request = Some(path);
    }
    let line_height = font_size * 1.55;
    let text_width = (width - 28.0).max(10.0);
    let galley = if display_text.is_empty() {
        None
    } else {
        Some(layout_text(
            ui.ctx(),
            &display_text,
            FontId::new(font_size, fonts::regular()),
            palette.ink,
            text_width,
            Some(line_height),
        ))
    };
    let text_height = galley.as_ref().map(|g| g.size().y).unwrap_or(0.0);
    let thumb_height = 84.0;
    let thumb_gap = 8.0;
    let available_width = (width - 28.0).max(10.0);
    let loaded: Vec<Option<(TextureId, Vec2)>> = images
        .iter()
        .map(|name| images_cache.texture(ui.ctx(), &images_dir.join(name)))
        .collect();
    let mut placed: Vec<(Rect, Option<(TextureId, Vec2)>)> = Vec::new();
    let mut picture_height = 0.0;
    if !loaded.is_empty() {
        let mut x = 0.0;
        let mut y = 0.0;
        let mut row_height = 0.0;
        for entry in &loaded {
            let aspect = entry
                .map(|(_, size)| if size.y > 0.0 { size.x / size.y } else { 1.0 })
                .unwrap_or(1.0);
            let width = (aspect * thumb_height).clamp(48.0, 240.0).min(available_width);
            if x > 0.0 && x + width > available_width {
                x = 0.0;
                y += row_height + thumb_gap;
                row_height = 0.0;
            }
            placed.push((
                Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, thumb_height)),
                *entry,
            ));
            x += width + thumb_gap;
            row_height = row_height.max(thumb_height);
        }
        picture_height = y + row_height;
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
        let height = 20.0 + text_height + picture_gap + picture_height + audio_gap + audio_height + 2.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
        if !ui.is_rect_visible(rect.expand(26.0)) && !ui.selection_rect().intersects(rect) {
            return;
        }
        bubble_rect = rect;
        bubble_hovered = ui.rect_contains_pointer(rect);
        let painter = ui.painter().clone();
        painter.rect_filled(rect, 12.0, palette.side);
        let border = if queued { palette.muted } else { palette.hair };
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
                    let uv = cover_uv(size, target.size());
                    let shape = egui::epaint::RectShape::filled(target, 8.0, Color32::WHITE).with_texture(texture, uv);
                    painter.add(shape);
                    painter.rect_stroke(target, 8.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
                    if response.hovered() {
                        painter.rect_stroke(target, 8.0, Stroke::new(1.5, palette.accent), StrokeKind::Inside);
                    }
                    if response.clicked() {
                        *open_image = Some(ImageOpen {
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
                Vec2::new(available_width.min(240.0), 24.0),
            );
            painter.rect_filled(chip, 8.0, palette.fill);
            painter.rect_stroke(chip, 8.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            icons.paint(
                ui.ctx(),
                &painter,
                "file",
                Rect::from_center_size(Pos2::new(chip.left() + 16.0, chip.center().y), Vec2::splat(14.0)),
                palette.muted,
            );
            let label = format!("Audio \u{b7} {name}");
            let galley = barehand_ui::widgets::truncated_line(
                ui.ctx(),
                &label,
                FontId::new(12.0, fonts::regular()),
                palette.soft,
                (chip.width() - 34.0).max(0.0),
            );
            let chrome = chrome_cursor(ui);
            barehand_ui::widgets::paint_galley_text_band_centered(
                &painter,
                chip.left() + 30.0,
                chip.center().y,
                galley,
            );
            mark_chrome(ui, chrome);
        }
    }

    let action_rect = Rect::from_min_size(
        Pos2::new(bubble_rect.left(), bubble_rect.bottom() + 2.0),
        Vec2::new(width, 24.0),
    );
    let reveal = bubble_hovered
        || ui
            .ctx()
            .pointer_hover_pos()
            .is_some_and(|position| action_rect.contains(position));
    if reveal {
        if !text.trim().is_empty() {
            let copy_rect = Rect::from_min_size(
                Pos2::new(action_rect.right() - 52.0, action_rect.top()),
                Vec2::splat(24.0),
            );
            let copy_id = Id::unique((base_id, "copy-question", item_index));
            let copy = ui
                .interact(copy_rect, copy_id, Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            if copy.hovered() {
                wash(&ui.painter().clone(), copy_rect, 6.0, palette.hover);
            }
            let clicked = copy.clicked();
            let feedback = markdown::copy_feedback(ui.ctx(), copy_id, clicked);
            markdown::paint_copy_glyph(
                ui.ctx(),
                &ui.painter().clone(),
                icons,
                copy_rect.center(),
                15.0,
                if copy.hovered() { palette.ink } else { palette.faint },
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
        if rewind.hovered() {
            wash(&ui.painter().clone(), rewind_rect, 6.0, palette.hover);
        }
        icons.paint(
            ui.ctx(),
            &ui.painter().clone(),
            "rewind",
            Rect::from_center_size(rewind_rect.center(), Vec2::splat(15.0)),
            if rewind.hovered() { palette.ink } else { palette.faint },
        );
        rewind
            .clone()
            .on_hover_text(t(language, "Rewind to this message", "回退到这条消息"));
        if rewind.clicked() {
            *rewind_request = Some(RewindRequest {
                user_index,
                text: text.to_owned(),
                images: images.to_vec(),
                audio: audio.to_vec(),
                ts,
            });
        }
    }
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
        let name = barehand_ui::widgets::truncated_line(&ctx, &file.name, font.clone(), Color32::PLACEHOLDER, max_name);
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
            painter.rect_filled(
                rect,
                PILL_HEIGHT * 0.5,
                if hovered { palette.hover } else { palette.side },
            );
            painter.rect_stroke(
                rect,
                PILL_HEIGHT * 0.5,
                Stroke::new(1.0, if hovered { palette.faint } else { palette.hair }),
                StrokeKind::Inside,
            );
            icons.paint(
                &ctx,
                &painter,
                "file",
                Rect::from_center_size(
                    Pos2::new(rect.left() + PILL_PAD + ICON * 0.5, rect.center().y),
                    Vec2::splat(ICON),
                ),
                if hovered { palette.ink } else { palette.muted },
            );
            let name = pills[index].1.clone();
            painter.galley(
                barehand_ui::widgets::text_band_centered_top(
                    &name,
                    rect.left() + PILL_PAD + ICON + NAME_GAP,
                    rect.center().y,
                ),
                name,
                if hovered { palette.ink } else { palette.soft },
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

/// The UV rectangle that imitates CSS `object-fit: cover; object-position: top left`.
fn cover_uv(size: Vec2, target: Vec2) -> Rect {
    if size.x <= 0.0 || size.y <= 0.0 || target.x <= 0.0 || target.y <= 0.0 {
        return Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    }
    let image_aspect = size.x / size.y;
    let target_aspect = target.x / target.y;
    if image_aspect > target_aspect {
        let visible = target_aspect / image_aspect;
        Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(visible, 1.0))
    } else {
        let visible = image_aspect / target_aspect;
        Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, visible))
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_assistant(
    ui: &mut Ui,
    text: &str,
    final_reply: bool,
    ts: f64,
    width: f32,
    palette: Palette,
    language: Language,
    font: FontChoice,
    font_size: f32,
    icons: &mut IconCache,
    base_id: Id,
    assistant: usize,
    branch_request: &mut Option<BranchRequest>,
    link_base: Option<&Path>,
    _open_file_request: &mut Option<PathBuf>,
    open_image_path_request: &mut Option<PathBuf>,
    images_cache: &mut AttachmentImages,
) {
    if let Some(click) = markdown::render(
        ui,
        text,
        width,
        palette,
        font,
        font_size,
        base_id,
        icons,
        link_base,
        Some(images_cache),
    ) {
        match click {
            markdown::MarkdownOpen::Image(path) => *open_image_path_request = Some(path),
        }
    }
    if !final_reply {
        return;
    }
    ui.add_space(8.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter().clone();
    let branch_rect = Rect::from_min_size(Pos2::new(rect.left() + 24.0, rect.top()), Vec2::new(28.0, 28.0));
    let branch = ui.interact(branch_rect, Id::unique((base_id, "branch-answer")), Sense::click());
    if branch.hovered() {
        painter.rect_filled(branch_rect, 6.0, palette.hover);
    }
    icons.paint(
        ui.ctx(),
        &painter,
        "branch",
        Rect::from_center_size(branch_rect.center(), Vec2::splat(15.0)),
        if branch.hovered() { palette.ink } else { palette.faint },
    );
    if branch.clicked() {
        *branch_request = Some(BranchRequest {
            assistant,
            text: text.to_owned(),
        });
    }
    branch
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(t(language, "Branch in new chat", "在新对话中分支"));

    let copy_rect = Rect::from_min_size(Pos2::new(rect.left() - 6.0, rect.top()), Vec2::new(28.0, 28.0));
    let copy_id = Id::unique((base_id, "copy-answer"));
    let copy = ui.interact(copy_rect, copy_id, Sense::click());
    if copy.hovered() {
        painter.rect_filled(copy_rect, 6.0, palette.hover);
    }
    let clicked = copy.clicked();
    let feedback = markdown::copy_feedback(ui.ctx(), copy_id, clicked);
    markdown::paint_copy_glyph(
        ui.ctx(),
        &painter,
        icons,
        copy_rect.center(),
        15.0,
        if copy.hovered() { palette.ink } else { palette.faint },
        feedback,
    );
    if clicked {
        ui.ctx().copy_text(text.to_owned());
    }
    copy.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(t(language, "Copy reply", "复制回复"));

    let time = barehand_platform::system::local_hhmm(ts);
    if !time.is_empty() {
        let time_galley = line(ui.ctx(), &time, FontId::new(12.0, fonts::regular()), palette.faint);
        let time_x = branch_rect.right() + 6.0;
        let chrome = chrome_cursor(ui);
        painter.galley(
            barehand_ui::widgets::text_band_centered_top(&time_galley, time_x, branch_rect.center().y),
            time_galley,
            Color32::PLACEHOLDER,
        );
        mark_chrome(ui, chrome);
    }
}

fn live_description(items: &[ConvItem], live: &LiveTurn, trailing: Option<&ToolRun>, language: Language) -> String {
    let current = live
        .tools
        .iter()
        .rev()
        .find(|tool| tool.result.is_none())
        .or_else(|| live.tools.last());
    if let Some(tool) = current {
        return tool_description(&tool.name, &tool.args);
    }
    if let Some(run) = trailing
        && let Some(ConvItem::Tool { name, args, .. }) = items.get(run.end.saturating_sub(1))
    {
        return tool_description(name, args);
    }
    // The reasoning node below this header already carries the text. Repeating its first line in
    // the header is what made the opening words look duplicated in both node states.
    if !live.reasoning_text.trim().is_empty() {
        return t(language, "Thinking", "思考中").to_owned();
    }
    if !live.reasoning_summary.trim().is_empty() {
        return t(language, "Thinking", "思考中").to_owned();
    }
    t(language, "Working", "正在工作").to_owned()
}

/// One reasoning note: its text, whether it is a summary, whether the disclosure is open, and the
/// width and id it paints under.
struct ReasoningNode<'a> {
    text: &'a str,
    summary: bool,
    open: bool,
    width: f32,
    id: Id,
}

#[allow(clippy::too_many_arguments)]
fn history_reasoning(
    ui: &mut Ui,
    state: &mut ConversationUiState,
    item: &ConvItem,
    index: usize,
    base: Id,
    kind: &str,
    width: f32,
    palette: Palette,
    language: Language,
    icons: &mut IconCache,
    can_skip: bool,
) {
    let ConvItem::Reasoning { text, summary, .. } = item else {
        unreachable!()
    };
    let id = Id::unique((base, kind, index));
    if *summary {
        // Summary Markdown has no disclosure. It is as static as a note and
        // otherwise gets parsed and shaped on every frame of a long open turn.
        process_node(ui, &mut state.layout, index, width, can_skip, |ui| {
            let node = ReasoningNode {
                text,
                summary: true,
                open: true,
                width,
                id,
            };
            draw_reasoning_node(ui, &node, palette, language, icons);
        });
    } else {
        let key = format!("{kind}-{index}");
        let open = state.open_reasoning.contains(&key);
        let node = ReasoningNode {
            text,
            summary: false,
            open,
            width,
            id,
        };
        if draw_reasoning_node(ui, &node, palette, language, icons) && !state.open_reasoning.remove(&key) {
            state.open_reasoning.insert(key);
        }
    }
}

/// A quiet summary or a disclosure for raw reasoning. Summaries are deliberately always visible.
fn draw_reasoning_node(
    ui: &mut Ui,
    node: &ReasoningNode,
    palette: Palette,
    language: Language,
    icons: &mut IconCache,
) -> bool {
    let ReasoningNode {
        text,
        summary,
        open,
        width,
        id,
    } = *node;
    if !summary && closed_fold_offscreen(ui, id.with("unfold"), open) {
        ui.allocate_space(Vec2::new(width, 22.0));
        return false;
    }
    let title = if summary {
        t(language, "Reasoning summary", "推理摘要").to_owned()
    } else if open {
        t(language, "Reasoning", "推理").to_owned()
    } else {
        // Only the visible first line is needed for the collapsed row; do not scan/copy a
        // streaming multi-megabyte reasoning body just to make an ellipsis.
        let first = text.lines().find(|line| !line.trim().is_empty()).unwrap_or("");
        let first = &first[..first.floor_char_boundary(512)];
        format!("{} · {}", t(language, "Reasoning", "推理"), single_line(first))
    };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::hover());
    // Summaries are always visible: a pointer hand and click sense falsely promised a fold.
    let response = ui.interact(rect, id, if summary { Sense::hover() } else { Sense::click() });
    let hover = barehand_ui::motion::hover(
        ui.ctx(),
        id.with("hover"),
        !summary && (response.hovered() || response.has_focus()),
    );
    let ink = palette.soft.lerp_to_gamma(palette.ink, hover);
    let galley = barehand_ui::widgets::truncated_line(
        ui.ctx(),
        &title,
        FontId::new(
            12.5,
            if summary {
                fonts::named(fonts::SEMIBOLD)
            } else {
                fonts::regular()
            },
        ),
        ink,
        (width - 40.0).max(0.0),
    );
    let painter = ui.painter().clone();
    let dot = Pos2::new(rect.left() + 3.5, rect.center().y);
    painter.circle_stroke(dot, 3.5, Stroke::new(1.5, palette.violet));
    let chrome = chrome_cursor(ui);
    barehand_ui::widgets::paint_galley_text_band_centered(
        &painter,
        rect.left() + 18.0,
        rect.center().y,
        galley.clone(),
    );
    mark_chrome(ui, chrome);
    if !summary {
        let center = Pos2::new(rect.left() + 18.0 + galley.size().x + 9.0, rect.center().y);
        barehand_ui::widgets::disclosure(ui, &painter, id, center, open, palette.faint);
    }
    if summary {
        ui.add_space(3.0);
        let top = ui.cursor().min.y;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(18.0);
            ui.vertical(|ui| {
                ui.set_width((width - 18.0).max(0.0));
                markdown::render_summary(ui, text, (width - 18.0).max(0.0), palette, id.with("body"), icons);
            });
        });
        let bottom = ui.cursor().min.y;
        if bottom > top {
            painter.line_segment(
                [
                    Pos2::new(rect.left() + 3.5, top),
                    Pos2::new(rect.left() + 3.5, bottom - 2.0),
                ],
                Stroke::new(1.0, palette.hair),
            );
        }
        ui.add_space(5.0);
    }
    // A raw-reasoning body is a real fold: its measured height eases while the nodes below move
    // with it, and the same clip fades/lifts the content instead of leaving a detached ghost.
    // Summaries stay outside the fold because they are always visible.
    if !summary {
        let _ = fold_body(ui, id.with("unfold"), open, width, FOLD_LIFT, true, |ui| {
            ui.add_space(3.0);
            let top = ui.cursor().min.y;
            draw_note_body(ui, text, width, palette.muted);
            let bottom = ui.cursor().min.y;
            if bottom > top {
                ui.painter().line_segment(
                    [
                        Pos2::new(rect.left() + 3.5, top),
                        Pos2::new(rect.left() + 3.5, bottom - 2.0),
                    ],
                    Stroke::new(1.0, palette.hair),
                );
            }
            ui.add_space(5.0);
        });
    }
    let clicked = !summary && response.clicked();
    if !summary {
        response.on_hover_cursor(CursorIcon::PointingHand);
    }
    clicked
}

#[allow(clippy::too_many_arguments)]
fn draw_work_header(ui: &mut Ui, label: &str, counts: &str, open: bool, width: f32, palette: Palette, id: Id) -> bool {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::hover());
    let painter = ui.painter().clone();
    let response = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let font = FontId::new(13.0, fonts::regular());
    let text_x = rect.left();
    let available = rect.width().max(0.0);
    let counts_galley = (!counts.is_empty()).then(|| {
        barehand_ui::widgets::truncated_line(
            ui.ctx(),
            counts,
            font.clone(),
            palette.faint,
            (available * 0.45).max(0.0),
        )
    });
    let counts_width = counts_galley.as_ref().map_or(0.0, |galley| galley.size().x);
    let hover = barehand_ui::motion::hover(ui.ctx(), id.with("hover"), response.hovered() || response.has_focus());
    let label_galley = barehand_ui::widgets::truncated_line(
        ui.ctx(),
        label,
        font,
        palette.muted.lerp_to_gamma(palette.ink, hover),
        (available - counts_width - 21.0).max(0.0),
    );
    let label_width = label_galley.size().x;
    let painter = painter.with_clip_rect(rect.intersect(ui.clip_rect()));
    let chrome = chrome_cursor(ui);
    barehand_ui::widgets::paint_galley_text_band_centered(&painter, text_x, rect.center().y, label_galley);
    if let Some(counts_galley) = counts_galley {
        barehand_ui::widgets::paint_galley_text_band_centered(
            &painter,
            text_x + label_width,
            rect.center().y,
            counts_galley,
        );
    }
    mark_chrome(ui, chrome);
    barehand_ui::widgets::disclosure(
        ui,
        &painter,
        id,
        Pos2::new(text_x + label_width + counts_width + 14.0, rect.center().y),
        open,
        palette.faint,
    );
    response.clicked()
}

/// Fast path for persisted Working nodes only. Streaming tools always recheck the current
/// output. Cached advances include the exact spacing of this parent and expire on edits/reflow.
#[allow(clippy::too_many_arguments)]
fn history_tool(
    ui: &mut Ui,
    state: &mut ConversationUiState,
    item: &ConvItem,
    header: Id,
    width: f32,
    palette: Palette,
    language: Language,
    can_skip: bool,
) {
    let ConvItem::Tool {
        id, name, args, result, ..
    } = item
    else {
        unreachable!()
    };
    let fold = Id::unique((header, "tool-unfold", *id));
    let top = ui.cursor().top();
    let open = state.open_tools.contains(id);
    if can_skip
        && open
        && let Some(&height) = state.layout.open_card_heights.get(&header)
        && outside_viewport(ui, height)
        && barehand_ui::motion::fraction_at_rest(ui.ctx(), fold.with("progress"), 1.0)
    {
        ui.allocate_space(Vec2::new(width, height - ui.spacing().item_spacing.y));
        return;
    }
    ui.with_auto_id_scope(header.with("tool"), |ui| {
        draw_tool(
            ui,
            *id,
            name,
            args,
            result.as_ref(),
            None,
            false,
            false,
            width,
            palette,
            language,
            header,
            state,
        );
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

#[allow(clippy::too_many_arguments)]
fn draw_tool(
    ui: &mut Ui,
    id: Symbol,
    name: &str,
    args: &Value,
    result: Option<&ToolResultInfo>,
    live_output: Option<&str>,
    running: bool,
    thread: bool,
    width: f32,
    palette: Palette,
    language: Language,

    base_id: Id,
    state: &mut ConversationUiState,
) {
    let open = state.open_tools.contains(&id);
    let fold_id = Id::unique((base_id, "tool-unfold", id));
    let progress_id = fold_id.with("progress");
    let step_top = ui.cursor().min.y;
    if !open
        && outside_viewport(ui, 22.0)
        && (!state.tool_cards.contains_key(&base_id)
            || barehand_ui::motion::fraction_at_rest(ui.ctx(), progress_id, 0.0))
    {
        ui.allocate_space(Vec2::new(width, 22.0));
        state.tool_cards.remove(&base_id);
        #[cfg(test)]
        SKIPPED_TOOL_NODES.with(|n| n.set(n.get() + 1));
        return;
    }
    let command = args.get("command").and_then(Value::as_str);
    let raw_command = command.unwrap_or(name);
    let description = args
        .get("description")
        .and_then(Value::as_str)
        .map(single_line)
        .filter(|s| !s.is_empty());
    let status = tool_status(result, running, language);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::hover());
    let painter = ui.painter().clone();
    let header = ui.interact(rect, Id::unique((base_id, "tool-header", id)), Sense::click());
    let step_failed = result.is_some_and(|result| result.exit_code.unwrap_or(0) != 0 || result.killed);
    let (dot_fill, dot_border) = if running {
        (palette.pink, palette.pink)
    } else if step_failed {
        (palette.red, palette.red)
    } else if raw_command != name {
        (palette.bg, palette.ink)
    } else {
        (palette.bg, palette.faint)
    };
    let dot = Pos2::new(rect.left() + 3.5, rect.top() + 11.0);
    painter.circle_filled(dot, 3.5, dot_fill);
    painter.circle_stroke(dot, 3.5, Stroke::new(1.5, dot_border));
    let status_galley = if status.is_empty() {
        None
    } else {
        Some(barehand_ui::widgets::truncated_line(
            ui.ctx(),
            &status,
            FontId::new(12.0, fonts::regular()),
            if step_failed { palette.red } else { palette.faint },
            width * 0.35,
        ))
    };
    let status_width = status_galley.as_ref().map(|g| g.size().x + 12.0).unwrap_or(8.0);
    let text_x = rect.left() + 18.0;
    let arrow_width = if description.is_some() { 18.0 } else { 0.0 };
    let chip_width = if description.is_none() { 8.0 } else { 0.0 };
    let summary_width = (width - 18.0 - status_width - arrow_width - chip_width).max(0.0);
    let (header_text, header_font) = match &description {
        Some(description) => (description.as_str(), FontId::new(13.0, fonts::regular())),
        None => (raw_command, FontId::new(12.5, fonts::named(fonts::MONO))),
    };
    let hover = barehand_ui::motion::hover(ui.ctx(), base_id.with("hover"), header.hovered() || header.has_focus());
    let summary_galley = barehand_ui::widgets::truncated_line(
        ui.ctx(),
        header_text,
        header_font,
        palette.soft.lerp_to_gamma(palette.ink, hover),
        summary_width,
    );
    let summary_width_rendered = summary_galley.size().x;
    let header_painter = painter.with_clip_rect(rect.intersect(ui.clip_rect()));
    if description.is_none() {
        let height = summary_galley.size().y + 2.0;
        header_painter.rect_filled(
            Rect::from_center_size(
                Pos2::new(text_x + summary_width_rendered * 0.5, rect.center().y),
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
    barehand_ui::widgets::paint_galley_text_band_centered(&header_painter, text_x, rect.center().y, summary_galley);
    mark_chrome(ui, summary_chrome);
    let status_chrome = chrome_cursor(ui);
    if let Some(status_galley) = status_galley {
        barehand_ui::widgets::paint_galley_text_band_centered(
            &header_painter,
            rect.right() - 8.0 - status_galley.size().x,
            rect.center().y,
            status_galley,
        );
    }
    mark_chrome(ui, status_chrome);
    if description.is_some() {
        barehand_ui::widgets::disclosure(
            ui,
            &header_painter,
            base_id,
            Pos2::new(text_x + summary_width_rendered + 9.0, rect.center().y),
            open,
            palette.faint,
        );
    }
    if header.clicked() {
        if open {
            state.open_tools.remove(&id);
        } else {
            state.open_tools.insert(id);
        }
    }
    header.on_hover_cursor(CursorIcon::PointingHand);
    let open_now = state.open_tools.contains(&id);

    // The opened command/output is a real fold. Closed frames still call this so the transition
    // target is registered at zero and a first open grows from nothing. While collapsing, the
    // measured card height shrinks and fades in place, so the next timeline node moves with it.
    let command = command.map(|text| text.trim_end_matches(['\r', '\n']));
    let output = result
        .map(|result| result.result.as_str())
        .or(live_output)
        .unwrap_or("")
        .trim_end_matches(['\r', '\n']);
    let collapsing = !open_now && !barehand_ui::motion::fraction_at_rest(ui.ctx(), progress_id, 0.0);
    // A settled historical measurement is scoped to this revision, width and
    // scale. Don't rehash a multi-megabyte output on every scroll tick.
    if (open_now || collapsing) && !state.layout.open_card_heights.contains_key(&base_id) {
        let key = tool_card_layout_key(width, ui.ctx().pixels_per_point(), command, output);
        if state.tool_cards.get(&base_id).is_none_or(|layout| layout.key != key) {
            let layout = build_tool_card_layout(ui.ctx(), width, key, command, output, palette);
            state.tool_cards.insert(base_id, layout);
            #[cfg(test)]
            TOOL_CARD_LAYOUTS.with(|count| count.set(count.get() + 1));
        }
    }
    let _ = fold_body(ui, fold_id, open_now, width, FOLD_LIFT, true, |ui| {
        let Some(layout) = state.tool_cards.get(&base_id) else {
            return ui.cursor().min.y;
        };
        if !layout.has_content {
            return ui.cursor().min.y;
        }
        // The card sits below the 22 px header row with enough air that its border does not
        // read as the header's underline. The timeline applies the matching bottom gap after
        // the card, so an opened node separates from both neighbours.
        let border = 1.0;
        let pad = 12.0;
        // Keep the card's rounded top clear of the node header above it.
        ui.add_space(TOOL_CARD_TOP_GAP);
        let (row, _) = ui.allocate_exact_size(Vec2::new(width, layout.row_height), Sense::hover());
        let box_rect = Rect::from_min_size(
            Pos2::new(row.left() + 18.0, row.top()),
            Vec2::new(layout.body_width, layout.row_height),
        );
        // Allocate the entire card exactly once above. Labels below are positioned within it;
        // only their drawing and hit registration are virtualized, never the fold's height.
        let bands = LayoutBands::new(ui);
        if !bands.overlaps(box_rect.top(), box_rect.height()) {
            return ui.cursor().min.y;
        }
        let painter = ui.painter().clone();
        painter.rect_filled(box_rect, 8.0, palette.codebg);
        painter.rect_stroke(box_rect, 8.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
        let mut y = box_rect.top() + border + 8.0;
        if let Some(text) = command {
            if bands.overlaps(y, layout.command_height) {
                let width = (layout.body_width - 2.0 * (border + pad)).max(20.0);
                let galley = tool_line(ui.ctx(), text, width, palette);
                super::selectable::galley_at(ui, Pos2::new(box_rect.left() + border + pad, y), galley);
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
        let output_text_x = box_rect.left() + border + pad + layout.gutter + 8.0;
        // Keep the row identity independent of the viewport and selected span.
        let mut next = 0;
        let scale = ui.ctx().pixels_per_point();
        for index in bands.lines(&layout.output, y) {
            ui.skip_ahead_auto_ids(index - next);
            next = index + 1;
            let line = output[layout.output[index].start..].lines().next().unwrap_or_default();
            let galley = tool_line(ui.ctx(), line, layout.output_width, palette);
            let number = state.gutter_numbers.get(ui.ctx(), index + 1, scale);
            let top = y + line_top(&layout.output, index);
            let number_top = barehand_ui::widgets::gutter_number_top(Some(&galley), &number, top, TOOL_LINE_HEIGHT);
            let chrome = chrome_cursor(ui);
            painter.galley_with_override_text_color(
                Pos2::new(output_text_x - 8.0 - number.size().x, number_top),
                number,
                palette.faint,
            );
            mark_chrome(ui, chrome);
            super::selectable::galley_at(ui, Pos2::new(output_text_x, top), galley);
        }
        ui.skip_ahead_auto_ids(layout.output.len() - next);
        ui.cursor().min.y
    });
    if !open_now && barehand_ui::motion::fraction_at_rest(ui.ctx(), progress_id, 0.0) {
        state.tool_cards.remove(&base_id);
    }
    let step_bottom = ui.cursor().min.y;
    if thread {
        painter.line_segment(
            [
                Pos2::new(rect.left() + 3.5, step_top + 17.0),
                Pos2::new(rect.left() + 3.5, step_bottom + 12.0),
            ],
            Stroke::new(1.0, palette.hair),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_turn_end(
    ui: &mut Ui,
    status: &str,
    summary: &str,
    retry: Option<&RetryRequest>,
    width: f32,
    palette: Palette,
    language: Language,
    icons: &mut IconCache,
    id: Id,
) -> bool {
    match status {
        "error" | "context_full" | "refused" => {
            let text = match status {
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
                _ if summary.trim().is_empty() => t(language, "The turn failed.", "本轮失败。").to_owned(),
                _ => summary.to_owned(),
            };
            super::status_card::draw_failed_turn(
                ui,
                icons,
                id,
                &text,
                retry.is_some(),
                t(language, "Try again", "重试"),
                t(
                    language,
                    "Rewind the conversation to before this message and send it again",
                    "把对话回退到此消息之前，然后重新发送",
                ),
                width,
                palette,
            )
        }
        "interrupted" => {
            draw_note(ui, t(language, "Stopped", "已停止"), width, palette.muted);
            false
        }
        other => {
            let text = match language {
                Language::Chinese => format!("本轮已结束（{other}）。"),
                Language::English => format!("The turn ended ({other})."),
            };
            draw_note(ui, &text, width, palette.muted);
            false
        }
    }
}

/// Whether a tool node is showing its command/output card. The timeline gives those nodes more
/// breathing room before the next node; compact headers stay close.
fn tool_card_is_open(
    state: &ConversationUiState,
    id: Symbol,
    args: &Value,
    result: Option<&ToolResultInfo>,
    live_output: Option<&str>,
) -> bool {
    if !state.open_tools.contains(&id) {
        return false;
    }
    let command = args.get("command").and_then(Value::as_str).is_some();
    let output = result.is_some_and(|result| !result.result.trim_end_matches(['\r', '\n']).is_empty())
        || live_output.is_some_and(|output| !output.trim_end_matches(['\r', '\n']).is_empty());
    command || output
}

/// A steering message mid-turn: amber node mark and header like a model switch, reasoning-style
/// collapsible body. Only the expanded body shows full text and attachment links.
#[allow(clippy::too_many_arguments)]
fn draw_steer(
    ui: &mut Ui,
    text: &str,
    images: &[String],
    audio: &[String],
    files: &[String],
    images_dir: &Path,
    open_image: &mut Option<ImageOpen>,
    open_file_request: &mut Option<PathBuf>,
    link_base: Option<&Path>,
    id: Id,
    open: bool,
    width: f32,
    palette: Palette,
    language: Language,
) -> bool {
    if closed_fold_offscreen(ui, id.with("unfold"), open) {
        ui.allocate_space(Vec2::new(width, 22.0));
        return false;
    }
    let title = t(language, "Steer", "插话").to_owned();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::hover());
    let response = ui.interact(rect, id, Sense::click());
    let hover = barehand_ui::motion::hover(ui.ctx(), id.with("hover"), response.hovered() || response.has_focus());
    let ink = palette.amber.lerp_to_gamma(palette.ink, hover * 0.25);
    let galley = barehand_ui::widgets::truncated_line(
        ui.ctx(),
        &title,
        FontId::new(12.5, fonts::regular()),
        ink,
        (width - 40.0).max(0.0),
    );
    let painter = ui.painter().clone();
    painter.circle_stroke(
        Pos2::new(rect.left() + 3.5, rect.center().y),
        3.5,
        Stroke::new(1.5, palette.amber),
    );
    let chrome = chrome_cursor(ui);
    barehand_ui::widgets::paint_galley_text_band_centered(
        &painter,
        rect.left() + 18.0,
        rect.center().y,
        galley.clone(),
    );
    mark_chrome(ui, chrome);
    let center = Pos2::new(rect.left() + 18.0 + galley.size().x + 9.0, rect.center().y);
    barehand_ui::widgets::disclosure(ui, &painter, id, center, open, palette.faint);
    // The "Steer" title is chrome; the message body below stays selectable and searchable.

    let audio_dir = images_dir
        .parent()
        .map(|dir| dir.join("audio"))
        .unwrap_or_else(|| images_dir.to_path_buf());
    let mut action = None;
    let _ = fold_body(ui, id.with("unfold"), open, width, FOLD_LIFT, true, |ui| {
        ui.add_space(3.0);
        let top = ui.cursor().min.y;
        if !text.trim().is_empty() {
            draw_note_body(ui, text, width, palette.soft);
        }
        let links = steer_links(images, audio, files);
        if !links.is_empty() {
            ui.add_space(4.0);
            for (link_index, link) in links.iter().enumerate() {
                let inner_width = (width - 18.0).max(20.0);
                let font = FontId::new(13.0, fonts::regular());
                let row = Rect::from_min_size(
                    Pos2::new(ui.cursor().min.x + 18.0, ui.cursor().top()),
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
                let galley = barehand_ui::widgets::truncated_line(
                    ui.ctx(),
                    &link.label,
                    font,
                    palette.link.lerp_to_gamma(palette.ink, link_hover * 0.35),
                    inner_width,
                );
                let label_response = super::selectable::galley(ui, row, galley);
                let response_clicked = link_response.clicked();
                link_response.on_hover_cursor(CursorIcon::PointingHand);
                if response_clicked || label_response.clicked() {
                    action = Some(match &link.kind {
                        SteerLinkKind::Image(index) => SteerAction::OpenImage(ImageOpen {
                            images: images.to_vec(),
                            index: *index,
                        }),
                        SteerLinkKind::Audio => {
                            let clip = audio.get(audio_idx_for_link(&links[..link_index])).unwrap_or(&audio[0]);
                            SteerAction::Path(audio_dir.join(clip))
                        }
                        SteerLinkKind::File(name) => {
                            let candidate = PathBuf::from(name);
                            let resolved = if candidate.is_absolute() || candidate.exists() {
                                candidate
                            } else {
                                link_base
                                    .map(|base| base.join(name))
                                    .filter(|path| path.exists())
                                    .unwrap_or(candidate)
                            };
                            SteerAction::File(resolved)
                        }
                    });
                }
            }
        }
        let bottom = ui.cursor().min.y;
        if bottom > top {
            ui.painter().line_segment(
                [
                    Pos2::new(rect.left() + 3.5, top),
                    Pos2::new(rect.left() + 3.5, bottom - 2.0),
                ],
                Stroke::new(1.0, palette.amber.gamma_multiply(0.35)),
            );
        }
        ui.add_space(5.0);
    });
    match action {
        Some(SteerAction::OpenImage(open_request)) => {
            *open_image = Some(open_request);
        }
        Some(SteerAction::Path(path)) => {
            let _ = barehand_platform::system::open_path(&path);
        }
        Some(SteerAction::File(path)) => *open_file_request = Some(path),
        None => {}
    }
    let clicked = response.clicked();
    response.on_hover_cursor(CursorIcon::PointingHand);
    clicked
}

enum SteerAction {
    OpenImage(ImageOpen),
    Path(PathBuf),
    File(PathBuf),
}

fn audio_idx_for_link(prior: &[SteerLink]) -> usize {
    prior
        .iter()
        .filter(|link| matches!(link.kind, SteerLinkKind::Audio))
        .count()
}

fn draw_note(ui: &mut Ui, text: &str, width: f32, color: Color32) {
    let font = FontId::new(12.5, fonts::regular());
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::hover());
    let painter = ui.painter().clone();
    let galley = barehand_ui::widgets::truncated_line(ui.ctx(), text, font, color, (width - 30.0).max(0.0));
    let dot = Pos2::new(rect.left() + 3.5, rect.center().y);
    painter.circle_stroke(dot, 3.5, Stroke::new(1.5, color));
    barehand_ui::widgets::paint_galley_text_band_centered(
        &painter.with_clip_rect(rect.intersect(ui.clip_rect())),
        rect.left() + 18.0,
        rect.center().y,
        galley,
    );
}

fn draw_note_body(ui: &mut Ui, text: &str, width: f32, color: Color32) {
    draw_note_inner(ui, text, width, color, false);
}

fn draw_note_inner(ui: &mut Ui, text: &str, width: f32, color: Color32, marked: bool) {
    let font = FontId::new(13.5, fonts::regular());
    let text_width = (width - 18.0).max(20.0);
    let galley = layout_text(ui.ctx(), text, font, color, text_width, Some(13.5 * 1.55));
    let height = galley.size().y.max(13.5 * 1.55);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter().clone();
    if marked {
        let dot = Pos2::new(rect.left() + 3.5, rect.top() + 10.0);
        painter.circle_filled(dot, 3.5, Color32::TRANSPARENT);
        painter.circle_stroke(dot, 3.5, Stroke::new(1.5, color));
    }
    super::selectable::galley(
        ui,
        Rect::from_min_size(Pos2::new(rect.left() + 18.0, rect.top()), Vec2::new(text_width, height)),
        galley,
    );
}

fn tool_description(name: &str, args: &Value) -> String {
    args.get("description")
        .and_then(Value::as_str)
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| name.to_owned())
}

fn tool_status(result: Option<&ToolResultInfo>, running: bool, language: Language) -> String {
    // Every status is a sentence: the row reads "Exit 0", "Stopped", "Running", never a mix.
    let Some(result) = result else {
        return if running {
            t(language, "Running", "运行中").into()
        } else {
            String::new()
        };
    };
    if result.cancelled || result.killed {
        return t(language, "Stopped", "已停止").into();
    }
    match result.exit_code {
        Some(0) => match language {
            Language::Chinese => "退出码0".into(),
            Language::English => "Exit 0".into(),
        },
        Some(code) => match language {
            Language::Chinese => format!("退出码{code}"),
            Language::English => format!("Exit {code}"),
        },
        None => t(language, "Done", "完成").into(),
    }
}

fn single_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ⏎ ")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let (bottom, menu, _) = render_with_menu_and_find(ctx, items, state, width, origin_y, live, events, None, 0.0);
        (bottom, menu)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_with_menu_and_find(
        ctx: &egui::Context,
        items: &[ConvItem],
        state: &mut ConversationUiState,
        width: f32,
        origin_y: f32,
        live: Option<&LiveTurn>,
        events: Vec<egui::Event>,
        find: Option<(&str, usize, usize)>,
        origin_x: f32,
    ) -> (f32, Option<ContextMenu>, Vec<egui::epaint::ClippedShape>) {
        render_with_menu_and_find_at(ctx, None, items, state, width, origin_y, live, events, find, origin_x)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_with_menu_and_find_at(
        ctx: &egui::Context,
        time: Option<f64>,
        items: &[ConvItem],
        state: &mut ConversationUiState,
        width: f32,
        origin_y: f32,
        live: Option<&LiveTurn>,
        events: Vec<egui::Event>,
        find: Option<(&str, usize, usize)>,
        origin_x: f32,
    ) -> (f32, Option<ContextMenu>, Vec<egui::epaint::ClippedShape>) {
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
            render(
                &mut ui,
                items,
                live,
                width,
                0.0,
                Palette::light(),
                Language::English,
                FontChoice::System,
                14.0,
                Density::Comfortable,
                &mut icons,
                Id::unique(10001),
                state,
                &mut images,
                &PathBuf::new(),
                &mut None,
                &mut None,
                &mut None,
                &mut None,
                &mut None,
                &mut None,
                None,
                &mut menu,
                find.as_ref().map(|(query, target, ordinal)| (query, *target, *ordinal)),
            );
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
            });
            items.push(tool(&turn.to_string(), 3.0, None));
            items.push(ConvItem::Assistant {
                text: turn.to_string(),
                ts: 4.0,
                final_reply: true,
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
        let mut state = ConversationUiState::default();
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
                exit_code: Some(0),
                killed: false,
                cancelled: false,
                result: long_output,
            }),
            ts: 1.0,
        });
        items.push(ConvItem::Reasoning {
            text: "Reasoning summary below the tool".into(),
            summary: true,
            ts: 2.0,
        });
        let mut state = ConversationUiState::default();
        state.open_tools.insert(tool_id);
        // The card lives inside a "Worked" run body, so the run itself must be expanded too
        // (this is the real screenshot scenario: Working block expanded + its tool card expanded).
        for run in work_runs(&items) {
            state.open_work.insert(run.key);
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
                                        &items,
                                        None,
                                        700.0,
                                        0.0,
                                        Palette::light(),
                                        Language::English,
                                        FontChoice::System,
                                        14.0,
                                        Density::Comfortable,
                                        &mut icons,
                                        Id::unique(90001),
                                        &mut state,
                                        &mut images,
                                        &PathBuf::new(),
                                        &mut None,
                                        &mut None,
                                        &mut None,
                                        &mut None,
                                        &mut None,
                                        &mut None,
                                        None,
                                        &mut None,
                                        None,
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
    fn summary_nodes_render_formatted_text_without_a_false_fold_action() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut icons = IconCache::new();
        for width in [180.0, 360.0, 760.0] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 600.0))),
                    ..Default::default()
                },
                |ui| {
                    assert!(!draw_reasoning_node(
                        ui,
                        &ReasoningNode {
                            text: "**Checking layout**\n\nAlign `code` with surrounding 中文 text.",
                            summary: true,
                            open: false,
                            width,
                            id: Id::unique("summary-qa")
                        },
                        Palette::light(),
                        Language::English,
                        &mut icons,
                    ));
                    assert!(ui.min_rect().right() <= width + 0.01);
                },
            );
            output.textures_delta.clear();
        }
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
        let positions = state.item_tops.clone();
        assert!(positions.last().unwrap().is_some());
        live.apply(&AgentEvent::TextDelta {
            text: "A live **reply**".repeat(20),
        });
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, Some(&live));
        assert_eq!(positions[..items.len() - 1], state.item_tops[..items.len() - 1]);
        assert!(state.item_tops.last().unwrap().is_some());
        assert!(!state.live_work_open);
        live.apply(&AgentEvent::Retrying {
            retry: 2,
            delay_ms: 1000,
            message: "retry".into(),
        });
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, Some(&live));
        assert_eq!(positions[..items.len() - 1], state.item_tops[..items.len() - 1]);
        assert!(state.item_tops.last().unwrap().is_some());
        assert!(state.live_work_open);
        assert!(live.assistant_text.is_empty());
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
        let load = std::time::Instant::now();
        let first = cursor.refresh(&path).unwrap();
        let cold = load.elapsed();
        eprintln!(
            "20,000 turns ({} KB journal): cold load {:?}, {} rows",
            source.len() / 1024,
            cold,
            first.appended.len()
        );
        let mut items = Vec::new();
        first.apply(&mut items);
        // One more full turn: three events, two new rows, one late result.
        let mut bytes = Vec::new();
        for event in [result_event("pending", "late"), event_user("next"), call("pending")] {
            bytes.extend(journal_line(&event));
        }
        append_bytes(&path, &bytes);
        let turn = std::time::Instant::now();
        let delta = cursor.refresh(&path).unwrap();
        let apply = turn.elapsed();
        let read = cursor.last_read;
        let verified = cursor.verified;
        assert!(cursor.pending.capacity() <= VERIFY_BLOCK);
        delta.apply(&mut items);
        eprintln!(
            "next turn: {:?}, read {} bytes of {}, re-verified {}",
            apply,
            read,
            cursor.source_len(),
            verified
        );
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
    fn streaming_journal_loading_keeps_tool_pairing_final_flags_and_user_indices() {
        use std::io::{BufWriter, Write};
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("barehand-history-{}-{nonce}", std::process::id()));
        let store = SessionStore::new(barehand_core::paths::Paths::rooted(&root));
        let files = store.files("stress").unwrap();
        std::fs::create_dir_all(files.journal().parent().unwrap()).unwrap();
        let mut file = BufWriter::new(std::fs::File::create(files.journal()).unwrap());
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
        let items = load_items(&store, "stress");
        assert_eq!(items.len(), 20_001 * 3 + 1);
        assert!(matches!(&items[1], ConvItem::Tool { result: Some(result), .. } if result.exit_code == Some(0)));
        assert!(matches!(&items[2], ConvItem::Assistant { final_reply: true, .. }));
        assert!(matches!(items.last(), Some(ConvItem::User { user_index: 20_001, .. })));
        std::fs::remove_dir_all(root).unwrap();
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
        state.open_work.insert(turn.key.clone());
        render_frame(&ctx, &items, &mut state, 500.0, offset, None);
        assert!(state.item_tops[turn.start].unwrap() > 0.0);
        assert!(state.item_tops[turn.start + 1] > state.item_tops[turn.start]);
        state.open_work.clear();
        render_frame(&ctx, &items, &mut state, 500.0, 0.0, None);
        // Closing offscreen must not cut the animation short. Once settled, the original
        // anchor positions must be restored exactly.
        assert!(state.item_tops[turn.answer] > positions[turn.answer]);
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
                    summary: false,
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
            let key = folded_turns(&items).pop().unwrap().key;
            state.toggle_work(&key);
            state.note_items_revision(rev);
            let expanded = render_frame(&ctx, &items, &mut state, width, 0.0, None);
            assert!(expanded > height);
            state.note_items_revision(rev);
            let warm = render_frame(&ctx, &items, &mut state, width, -expanded + 500.0, None);
            assert!((warm - expanded).abs() < 1.0);
            assert!(state.layout.visited < PAGE_ROWS * 2, "{}", state.layout.visited);
            state.toggle_work(&key);
            for _ in 0..3 {
                state.note_items_revision(rev);
                render_frame(&ctx, &items, &mut state, width, 0.0, None);
            }
            assert!(!state.layout.pages.is_empty());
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
            "40,002 rows: cold {:?}; warm {:?}; measured {}; skipped {}",
            cold_time,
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
        // The application supplies a revision on every render, unlike the
        // deliberately unversioned compatibility checks above.
        let mut elapsed = Vec::new();
        for i in 0..=16 {
            state.note_items_revision(42);
            let start = std::time::Instant::now();
            let target = 20_000 + i * 1000;
            let height = render_frame(&ctx, &items, &mut state, 500.0, -positions[target].unwrap(), None);
            if i > 0 {
                elapsed.push(start.elapsed());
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
        elapsed.sort_unstable();
        eprintln!(
            "40,002 rows, versioned viewport sweep: median {:?}, max {:?}",
            elapsed[8], elapsed[15]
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
            },
        ];
        let runs = work_runs(&items);
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!((run.start, run.end), (1, 3));
        assert_eq!(run.key, "work-1");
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
                summary: false,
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
            },
            turn_end("replied"),
        ];
        let turns = folded_turns(&items);
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!((turn.start, turn.end, turn.answer), (1, 4, 4));
        assert_eq!(folded_label(turn, Language::English), "Worked for 6s");
        assert_eq!(folded_counts(turn, Language::English), " · 1 failed");
        assert_eq!(folded_counts(turn, Language::Chinese), " · 1 个失败");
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
        });
        items.push(tool("c", 5.0, None));
        let runs = work_runs(&items);
        assert_eq!(runs.len(), 2);
        assert_eq!((runs[1].start, runs[1].end), (4, 5));
        assert_eq!(runs[1].started, 4.0);
        assert_eq!(runs[1].ended, 5.0);
    }

    #[test]
    fn live_nodes_are_ordered_by_events_not_by_kind() {
        let mut live = LiveTurn::default();
        live.apply(&AgentEvent::ReasoningDelta {
            text: "first".to_owned(),
        });
        live.apply(&AgentEvent::Notice {
            text: "network retry".to_owned(),
        });
        live.apply(&AgentEvent::ToolCall {
            id: "t1".to_owned(),
            name: "shell".to_owned(),
            arguments: "{}".to_owned(),
            args: serde_json::json!({}),
        });
        live.apply(&AgentEvent::Notice {
            text: "after tool".to_owned(),
        });
        assert_eq!(
            live.nodes,
            vec![
                LiveNode::Reasoning,
                LiveNode::Note(0),
                LiveNode::Tool(0),
                LiveNode::Note(1)
            ]
        );
    }

    #[test]
    fn durations_and_live_descriptions_match_the_working_line() {
        assert_eq!(format_duration(0.6), "1s");
        assert_eq!(format_duration(59.0), "59s");
        assert_eq!(format_duration(61.0), "1m 1s");
        assert_eq!(format_duration(3605.0), "1h 0m");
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
    fn retrying_targets_the_latest_failed_turns_user_message() {
        let items = vec![
            user("first", 0, false),
            ConvItem::Assistant {
                text: "an answer".to_owned(),
                ts: 1.5,
                final_reply: true,
            },
            turn_end("replied"),
            user("second", 1, false),
            turn_end("error"),
        ];
        let target = retry_target(&items).unwrap();
        assert_eq!(target.user_index, 1);
        assert_eq!(target.text, "second");
        assert_eq!(target.images, vec!["0001.png".to_owned()]);

        let mut not_latest = items.clone();
        not_latest.push(user("third", 2, false));
        assert!(retry_target(&not_latest).is_none());
        assert!(retry_target(&[user("queued", 0, true), turn_end("error")]).is_none());
        assert!(retry_target(&[user("first", 0, false), turn_end("interrupted")]).is_none());
        let steered = vec![
            user("first", 0, false),
            ConvItem::Assistant {
                text: "working".to_owned(),
                ts: 1.5,
                final_reply: false,
            },
            user("steer", 1, false),
            turn_end("error"),
        ];
        assert_eq!(retry_target(&steered).unwrap().text, "first");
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
        assert!(retry_target(&items).is_none(), "a completed turn is not a retry target");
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
        assert!(retry_target(&items).is_some(), "a failed tail is a retry target");
        let retry = retry_target(&items).unwrap();
        assert_eq!(retry.user_index, 20_001);
        assert_eq!(retry.text, "retry this", "never rewind an earlier successful turn");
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
        let warm = started.elapsed();
        let started = std::time::Instant::now();
        let uncached_runs = work_runs(&items);
        let uncached_folded = folded_turns(&items);
        eprintln!(
            "20,001 work turns: cold topology {:?}; unchanged validation {:?}; uncached traversal {:?}",
            cold,
            warm,
            started.elapsed()
        );
        assert_eq!(uncached_runs.len(), structure.runs.len());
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
        let answer = structure.folded[0].answer;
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
        assert!((middle.1 - 0.8 * 0.94375).abs() < 0.001);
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
    fn timeline_headers_share_one_optical_axis_in_both_palettes() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        for palette in [Palette::light(), Palette::dark()] {
            for width in [180.0, 360.0, 760.0] {
                let mut icons = IconCache::new();
                let mut state = ConversationUiState::default();
                let mut centers = Vec::new();
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    centers.push(ui.cursor().top() + 11.0);
                    draw_reasoning_node(
                        ui,
                        &ReasoningNode {
                            text: "Fixture",
                            summary: false,
                            open: false,
                            width,
                            id: Id::unique("axis-reasoning"),
                        },
                        palette,
                        Language::English,
                        &mut icons,
                    );
                    centers.push(ui.cursor().top() + 11.0);
                    draw_tool(
                        ui,
                        test_symbol("t1"),
                        "shell",
                        &serde_json::json!({"description":"检查 alignment", "command":"pwd"}),
                        Some(&ToolResultInfo {
                            result: "ok".into(),
                            exit_code: Some(0),
                            killed: false,
                            cancelled: false,
                        }),
                        None,
                        false,
                        false,
                        width,
                        palette,
                        Language::English,
                        Id::unique("axis-tool"),
                        &mut state,
                    );
                    centers.push(ui.cursor().top() + 11.0);
                    draw_note(ui, "Waiting for network", width, palette.amber);
                });
                let mut labels = 0;
                for shape in &output.shapes {
                    if let egui::Shape::Text(text) = &shape.shape {
                        let center = text.pos.y + barehand_ui::widgets::midline_center(&text.galley);
                        assert!(
                            centers.iter().any(|axis| (axis - center).abs() < 0.01),
                            "label {:?} at {center}, axes {centers:?}",
                            text.galley.job.text
                        );
                        labels += 1;
                    }
                }
                assert!(labels >= 4, "headers and status labels should all be tested");
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn find_hit_is_a_weak_wash_on_the_matched_text() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let items = vec![
            text_user("first row", 0),
            ConvItem::Assistant {
                text: "second row".into(),
                ts: 1.0,
                final_reply: true,
            },
        ];
        let mut state = ConversationUiState::default();
        let expected = Palette::light().find_highlight();
        let (_, _, shapes) = render_with_menu_and_find(
            &ctx,
            &items,
            &mut state,
            500.0,
            0.0,
            None,
            Vec::new(),
            Some(("second", 1, 0)),
            72.0,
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

        let (_, _, plain) =
            render_with_menu_and_find(&ctx, &items, &mut state, 500.0, 0.0, None, Vec::new(), None, 72.0);
        assert!(
            !plain
                .iter()
                .any(|shape| { matches!(&shape.shape, egui::Shape::Rect(rect) if rect.fill == expected) })
        );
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
    fn find_highlight_skips_markdown_code_line_numbers() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let items = vec![ConvItem::Assistant {
            text: "Before:\n\n```rust\n1\n2\n3\n```\n".into(),
            ts: 1.0,
            final_reply: true,
        }];
        let mut state = ConversationUiState::default();
        let (_, _, shapes) = render_with_menu_and_find(
            &ctx,
            &items,
            &mut state,
            500.0,
            0.0,
            None,
            Vec::new(),
            Some(("1", 0, 0)),
            72.0,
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
                summary: true,
                ts: 0.0,
            },
            ConvItem::Assistant {
                text: "step 3".into(),
                ts: 1.0,
                final_reply: false,
            },
            ConvItem::Assistant {
                text: "done".into(),
                ts: 3.0,
                final_reply: true,
            },
        ];
        let mut state = ConversationUiState::default();
        let turn = folded_turns(&items).remove(0);
        assert_eq!(folded_label(&turn, Language::English), "Worked for 3s");
        state.open_work.insert(turn.key);
        let (_, _, shapes) = render_with_menu_and_find(
            &ctx,
            &items,
            &mut state,
            500.0,
            0.0,
            None,
            Vec::new(),
            Some(("3", 2, 0)),
            72.0,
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
    fn find_reveal_opens_the_folded_turn_and_the_tool_card() {
        let items = vec![
            user("question", 0, false),
            ConvItem::Assistant {
                text: "checking".into(),
                ts: 2.0,
                final_reply: false,
            },
            tool("t1", 3.0, None),
            ConvItem::Assistant {
                text: "answer".into(),
                ts: 4.0,
                final_reply: true,
            },
            turn_end("replied"),
        ];
        let mut state = ConversationUiState::default();
        reveal_find_target(&items, 1, &mut state);
        assert!(state.open_work.contains("turn-1-3"), "{:?}", state.open_work);
        reveal_find_target(&items, 2, &mut state);
        assert!(state.open_work.contains("turn-1-3"));
        assert!(state.open_tools.contains(&test_symbol("t1")));
    }

    #[test]
    fn revealing_a_collapsed_tool_or_reasoning_requests_a_layout_remeasure() {
        let items = vec![
            text_user("question", 0),
            ConvItem::Reasoning {
                text: "needle in thought".into(),
                summary: false,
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
                summary: false,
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
        assert!(find.scope_matches_work(&items));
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
            let (_, _, shapes) = render_with_menu_and_find_at(
                &ctx,
                Some(time),
                &items,
                &mut state,
                500.0,
                0.0,
                None,
                Vec::new(),
                Some(("needleunique", target, ordinal)),
                72.0,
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
        // Model switches used to be painted as errors. The old producer text now falls through to
        // the ordinary note ink rather than staying red.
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
    fn fold_body_eases_height_and_lift_without_a_last_frame_spacing_snap() {
        let ctx = egui::Context::default();
        barehand_ui::motion::set_enabled(&ctx, true);
        let id = Id::unique("test-fold-body");
        let frame = |time: f64, open: bool| -> (f32, Option<f32>, u8) {
            let mut height = 0.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    let top = ui.cursor().top();
                    fold_body(ui, id, open, 200.0, 4.0, true, |ui| {
                        ui.add_space(5.0);
                        let (rect, _) = ui.allocate_exact_size(Vec2::new(200.0, 60.0), Sense::hover());
                        ui.painter().rect_filled(rect, 0.0, Color32::from_rgb(1, 2, 3));
                    });
                    height = ui.cursor().top() - top;
                },
            );
            let mut painted = None;
            for clipped in &output.shapes {
                if let egui::Shape::Rect(rect) = &clipped.shape
                    && (rect.rect.width() - 200.0).abs() < 0.01
                    && (rect.rect.height() - 60.0).abs() < 0.01
                {
                    painted = Some((clipped.transform_after_tessellation.translation.y, rect.fill.a()));
                }
            }
            output.textures_delta.clear();
            (
                height,
                painted.map(|(top, _)| top),
                painted.map_or(0, |(_, alpha)| alpha),
            )
        };
        assert_eq!(frame(0.0, false), (0.0, None, 0));
        assert_eq!(frame(0.01, true).0, 0.0);
        let (early, early_lift, early_alpha) = frame(0.05, true);
        let (mid, _, _) = frame(0.10, true);
        let (open, resting_lift, open_alpha) = frame(0.20, true);
        assert!(
            early > 0.0 && early < mid && mid < open,
            "height eases open: {early}, {mid}, {open}"
        );
        assert!(
            early_alpha > 0 && early_alpha < open_alpha,
            "the body fades while it moves: {early_alpha} of {open_alpha}"
        );
        assert!(
            early_lift.unwrap() + 0.5 < resting_lift.unwrap(),
            "the opening body settles down from its lift: {:?} vs {:?}",
            early_lift,
            resting_lift
        );
        assert_eq!(frame(0.21, false).0, open);
        let closing = frame(0.30, false).0;
        assert!(closing > 0.0 && closing < open);
        let near = frame(0.385, false).0;
        let closed = frame(0.40, false);
        assert!(near < 3.0, "closing does not hold on to the 3 pt item spacing: {near}");
        assert_eq!(closed, (0.0, None, 0));
        barehand_ui::motion::set_enabled(&ctx, false);
        assert_eq!(frame(0.50, false).0, 0.0);
        assert_eq!(frame(0.51, true).0, open);
        assert_eq!(frame(0.52, false).0, 0.0);
        barehand_ui::motion::set_enabled(&ctx, true);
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
                            summary: false,
                            open,
                            width: 300.0,
                            id: reasoning_id,
                        },
                        Palette::light(),
                        Language::English,
                        &mut icons,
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
                        tool_id,
                        "shell",
                        &tool_args,
                        Some(&tool_result),
                        None,
                        false,
                        false,
                        300.0,
                        Palette::light(),
                        Language::English,
                        tool_base,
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
                        card,
                        "shell",
                        &args,
                        Some(result),
                        None,
                        false,
                        false,
                        300.0,
                        Palette::light(),
                        Language::English,
                        base,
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
        let open_ptr = state.tool_cards.get(&base).unwrap().output.as_ptr();
        frame(&mut state, 0.08, &result);
        frame(&mut state, 0.30, &result);
        assert_eq!(
            TOOL_CARD_LAYOUTS.with(std::cell::Cell::get),
            1,
            "an unchanged open card reuses its row geometry"
        );
        assert_eq!(state.tool_cards.get(&base).unwrap().output.as_ptr(), open_ptr);

        let mut changed = result.clone();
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
        // The legacy entry point, with no revision supplied, keeps hashing as its safe fallback.
        let mut legacy = ConversationUiState::default();
        render_frame(&ctx, &items, &mut legacy, 500.0, 0.0, None);
        assert_eq!(legacy.layout.hashed, items.len());
        render_frame(&ctx, &items, &mut legacy, 500.0, 0.0, None);
        assert_eq!(
            legacy.layout.hashed,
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
        // `format_duration` rounds, so the label changes on half-second boundaries too.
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

    // ---------------------------------------------------------------------------------------------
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

    #[allow(clippy::too_many_arguments)]
    fn log_frame(
        ctx: &egui::Context,
        state: &mut ConversationUiState,
        items: &[ConvItem],
        live: Option<&LiveTurn>,
        width: f32,
        time: f64,
        events: Vec<egui::Event>,
        override_offset: Option<f32>,
    ) -> LogProbe {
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
                                    items,
                                    live,
                                    width,
                                    0.0,
                                    Palette::light(),
                                    Language::English,
                                    FontChoice::System,
                                    14.0,
                                    Density::Comfortable,
                                    &mut icons,
                                    Id::unique(10001),
                                    state,
                                    &mut images,
                                    &PathBuf::new(),
                                    &mut None,
                                    &mut None,
                                    &mut None,
                                    &mut None,
                                    &mut None,
                                    &mut None,
                                    None,
                                    &mut None,
                                    None,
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
                    log_frame(&ctx, &mut state, &items, None, 520.0, t, events, None)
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
        }];
        let mut state = ConversationUiState::default();
        let mut t = 0.0;
        let mut tick = |events| log_tick(&ctx, &mut state, &items, None, 520.0, &mut t, events, None);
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
        });
        let mut state = ConversationUiState::default();
        let mut t = 0.0;
        let mut tick = |events, offset| {
            state.note_items_revision(1);
            let probe = log_tick(&ctx, &mut state, &items, None, 520.0, &mut t, events, offset);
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

    #[allow(clippy::too_many_arguments)]
    fn log_tick(
        ctx: &egui::Context,
        state: &mut ConversationUiState,
        items: &[ConvItem],
        live: Option<&LiveTurn>,
        width: f32,
        time: &mut f64,
        events: Vec<egui::Event>,
        override_offset: Option<f32>,
    ) -> LogProbe {
        *time += 0.016;
        log_frame(ctx, state, items, live, width, *time, events, override_offset)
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
            });
            items.push(turn_end("replied"));
        }
        items
    }

    /// A burst of quick trackpad pulls at the very top must not shiver or drift outward.
    ///
    /// The physics returned to the edge from wherever the fingers left it. A release, though, used
    /// to feed the gesture's own momentum back into the spring, so the content kept sliding away
    /// from the finger after it stopped and settled about twice as far out. Repeating that every
    /// few frames read as a shiver, and the viewport never got back before the next pull, which is
    /// what made the scrolling that followed feel like it had lost its place.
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
                log_tick(&ctx, &mut state, &items, None, 500.0, &mut time, $events, None)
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
                log_frame(&ctx, &mut state, &items, None, 500.0, time, events, offset)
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
                log_frame(&ctx, &mut state, &items, None, 500.0, time, events, offset)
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
                log_frame(&ctx, &mut state, &items, None, 500.0, time, events, offset)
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
        let mut frame =
            |events: Vec<egui::Event>| log_tick(&ctx, &mut state, &items, None, 500.0, &mut time, events, None);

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
            log_tick(&ctx, &mut state, &items, None, width, &mut time, events, None)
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
                    500.0,
                    &mut time,
                    $events,
                    None,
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
                    $width,
                    &mut time,
                    vec![log_pointer()],
                    None,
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
                    $width,
                    &mut time,
                    $events,
                    $override_offset,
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
            let target = state.settle_viewport_reflow(ui.ctx(), 300.0, 100.0, 0.0, false, false);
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
                    .settle_viewport_reflow(ui.ctx(), 500.0, 100.0, 0.0, false, false)
                    .is_none()
            );
        });
        output.drop_without_applying_deltas();

        state.item_tops = vec![Some(-100.0), Some(20.0), Some(70.0)];
        let mut pass = 0usize;
        let mut first_target = None;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            pass += 1;
            let target = state.settle_viewport_reflow(ui.ctx(), 300.0, 100.0, 0.0, false, false);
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
        // The first width change of a run gets the same-frame replay (no half-reflowed frame).
        // A second change while the window is still being dragged uses the one-frame override
        // instead; replaying the whole UI on every drag frame doubles work and trips egui's
        // repeated-discard warning.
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
                    .settle_viewport_reflow(ui.ctx(), 500.0, 100.0, 0.0, false, false)
                    .is_none()
            );
        });
        output.drop_without_applying_deltas();
        state.item_tops = vec![Some(-100.0), Some(20.0), Some(70.0)];
        let mut first = None;
        let mut pass = 0;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            pass += 1;
            let target = state.settle_viewport_reflow(ui.ctx(), 300.0, 100.0, 0.0, false, false);
            if pass == 1 {
                first = target;
            } else {
                assert_eq!(target, None, "the replay must settle");
            }
        });
        output.textures_delta.clear();
        assert_eq!(first, Some(120.0));
        assert_eq!(output.platform_output.num_completed_passes, 2);

        state.item_tops = vec![Some(-80.0), Some(30.0), Some(80.0)];
        let mut next = None;
        let mut discarded = false;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            next = state.settle_viewport_reflow(ui.ctx(), 280.0, 120.0, 0.0, false, false);
            discarded = ui.ctx().will_discard();
        });
        output.textures_delta.clear();
        // The test keeps the layout fixed across the replay, so the anchor re-bases to item 0;
        // the point of this test is that the second width change does not discard again.
        assert!(
            next.is_some_and(|next| (next - 131.666_66).abs() < 0.01),
            "the continuous reflow keeps the new fractional anchor: {next:?}"
        );
        assert!(!discarded, "a continuous resize must not replay again");
        assert_eq!(output.platform_output.num_completed_passes, 1);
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
                    500.0,
                    &mut time,
                    vec![log_pointer()],
                    None,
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
        // The sidebar / Workbench slide changes the visible width. The rows must keep wrapping at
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
        // The old code switched from 38/32 pads to 52/14 exactly at main width 760, jumping the
        // column 14 px sideways and changing its wrap width by 4 px during a resize. The ramp
        // must make both continuous across that point.
        let above = log_column(760.01, 760.01);
        let below = log_column(759.99, 759.99);
        // The only width difference left is the 0.02 px the window itself changed. The old
        // switch added a 4 px rewrap on top of that.
        assert!((above.content_width - below.content_width).abs() < 0.05);
        assert!((above.left - below.left).abs() < 0.02);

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
                                            items,
                                            None,
                                            500.0,
                                            0.0,
                                            Palette::light(),
                                            Language::English,
                                            FontChoice::System,
                                            14.0,
                                            Density::Comfortable,
                                            &mut icons,
                                            Id::unique(30001),
                                            state,
                                            &mut images,
                                            &PathBuf::new(),
                                            &mut None,
                                            &mut None,
                                            &mut None,
                                            &mut None,
                                            &mut None,
                                            &mut None,
                                            None,
                                            &mut None,
                                            None,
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
        // Sanity check pointer rect / hit geometry alignment via interactive label positions:
        // Track top-most visible row's (item index, screen y): across consecutive frames where content
        // is unchanged, its screen position must move by EXACTLY -(offset_now - offset_prev), never
        // a different delta (which was the paint_delta layout/paint split).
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
                ts: 2.0,
            },
        ];
        let mut state = ConversationUiState::default();
        state.open_work.insert(folded_turns(&items).remove(0).key);
        state.open_tools.insert(id);
        let mut height = None;
        for (i, offset) in [0.0, 198_765.0, 397_000.0, 30_000.0, 0.0].into_iter().enumerate() {
            state.note_items_revision(1);
            let frame = log_frame(
                &ctx,
                &mut state,
                &items,
                None,
                500.0,
                i as f64 * 0.02,
                vec![],
                Some(offset),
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
        });
        items.push(turn_end("replied"));
        let mut state = ConversationUiState::default();
        for t in folded_turns(&items) {
            state.open_work.insert(t.key);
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
            log_frame(&ctx, &mut state, &items, None, 500.0, t, vec![log_pointer()], Some(0.0));
        }
        let mut baseline_height = None;
        assert_eq!(state.open_tools.len(), 40);
        assert_eq!(state.tool_cards.len(), 40);
        TOOL_CARD_LAYOUTS.with(|n| n.set(0));
        for step in 0..40 {
            t += 1.0 / 60.0;
            let off = 500.0 + step as f32 * 180.0;
            state.note_items_revision(1);
            let p = log_frame(&ctx, &mut state, &items, None, 500.0, t, vec![log_pointer()], Some(off));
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
            500.0,
            time,
            vec![log_pointer()],
            Some(0.0),
        );
        time += 1.0 / 60.0;
        log_frame(
            &ctx,
            &mut state,
            &items,
            None,
            500.0,
            time,
            vec![log_pointer(), log_wheel(200.0)],
            None,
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
                let probe = log_frame(&ctx, &mut state, &items, None, 500.0, time, evs, None);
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
