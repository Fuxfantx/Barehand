//! The model's context viewer: the transcript it reads, item by item, with a guarded manual trim.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;

use barehand_agent::history::read_context;
use barehand_core::config::{Language, TokenEstimation};
use barehand_core::transcript;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, fold_body, layout_text};
use egui::{Color32, CursorIcon, FontId, Id, Pos2, Rect, Sense, Ui, Vec2};
use serde_json::Value;

use super::workbench_header;
use crate::format_count as format_tokens;
use crate::gui::background;
use crate::gui::i18n::t;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    User,
    Assistant,
    Call,
    Result,
    Note,
}

impl Kind {
    fn label(self, language: Language) -> &'static str {
        match self {
            Self::User => t(language, "You", "你"),
            Self::Assistant => t(language, "The model", "模型"),
            Self::Call => t(language, "Commands", "命令"),
            Self::Result => t(language, "Output", "输出"),
            Self::Note => t(language, "Notes", "备注"),
        }
    }

    fn color(self) -> Color32 {
        match self {
            Self::User => Color32::from_rgb(0x3a, 0x78, 0xff),
            Self::Assistant => Color32::from_rgb(0x7a, 0x4d, 0xff),
            Self::Call => Color32::from_rgb(0xff, 0x4d, 0x8d),
            Self::Result => Color32::from_rgb(0xff, 0x8a, 0x2a),
            Self::Note => Color32::from_rgb(0x9a, 0xa0, 0xa8),
        }
    }
}

#[derive(Clone, Debug)]
struct ContextItem {
    kind: Kind,
    // Stable across appended items, removal of old meter notes, and rewriting
    // a call's arguments or output. A row number alone does not identify it.
    key: Id,
    tokens: u64,
    preview: String,
    complete: bool,
    images: usize,
    audio: usize,
}

impl ContextItem {
    fn media_label(&self, language: Language) -> Option<String> {
        use std::fmt::Write as _;
        let (images, audio) = (self.images, self.audio);
        if images == 0 && audio == 0 {
            return None;
        }
        let mut label = String::with_capacity(48);
        if images > 0 {
            match language {
                Language::Chinese => write!(label, "[{images} 张图片]"),
                Language::English => write!(label, "[{images} image{}]", if images == 1 { "" } else { "s" }),
            }
            .unwrap();
        }
        if audio > 0 {
            if images > 0 {
                label.push(' ');
            }
            match language {
                Language::Chinese => write!(label, "[{audio} 段音频]"),
                Language::English => write!(label, "[{audio} audio clip{}]", if audio == 1 { "" } else { "s" }),
            }
            .unwrap();
        }
        Some(label)
    }

    /// Distinguish repeated messages of one kind without making unrelated
    /// insertions or removal of an old meter change this row's identity.
    fn identify(&mut self, session_id: Id, occurrences: &mut HashMap<Id, usize>) {
        let number = occurrences.entry(self.key).or_default();
        self.key = session_id.with((self.key, *number));
        *number += 1;
    }
}

/// One body per open or closing row. A closing fold keeps exactly what it painted until rest.
type FullText = HashMap<usize, Body>;

#[derive(Debug, PartialEq, Eq)]
enum Body {
    Preview,
    Loading,
    Text(String),
    Failed,
}

/// What the worker read from a session's transcript.
enum Reading {
    Overview(Box<Readout>),
    Details(FullText),
    Replaced,
}

#[derive(Debug)]
enum ReadError {
    Missing,
    Stopped,
    Other(String),
}

impl ReadError {
    fn message(&self, language: Language) -> Cow<'_, str> {
        match self {
            Self::Missing => t(
                language,
                "The transcript has not been written yet.",
                "对话记录尚未写入。",
            )
            .into(),
            Self::Stopped => t(
                language,
                "The context reader stopped unexpectedly.",
                "上下文读取意外中止。",
            )
            .into(),
            Self::Other(error) => match language {
                Language::Chinese => format!("无法读取对话记录：{error}"),
                Language::English => format!("The transcript could not be read: {error}"),
            }
            .into(),
        }
    }
}

struct Readout {
    items: Vec<ContextItem>,
    chart: TokenChart,
    full: FullText,
    tokens: u64,
    path: PathBuf,
    stamp: Option<barehand_agent::FileStamp>,
    error: Option<ReadError>,
}

/// Idle edits confirm the exact reviewed file. Live edits confirm a specific
/// running turn, whose transcript can advance while the dialog is open.
pub(crate) enum TrimMode {
    Blocked,
    Idle,
    Working(barehand_agent::TrimRequests),
}

enum TrimTarget {
    Idle(barehand_agent::FileStamp),
    Working(barehand_agent::TrimRequests),
}

#[derive(Default)]
pub(crate) struct ContextState {
    method: TokenEstimation,
    session: Option<PathBuf>,
    watch: background::FileWatch,
    confirming: Option<TrimTarget>,
    items: Vec<ContextItem>,
    chart: TokenChart,
    expanded: HashSet<usize>,
    full: FullText,
    tokens: u64,
    transcript_path: Option<PathBuf>,
    error: Option<ReadError>,
    stamp: Option<barehand_agent::FileStamp>,
    reader: Option<background::Worker<Reading>>,
    refresh: bool,
}

impl ContextState {
    /// A mode switch invalidates the counts, not the open rows or the file watch.
    pub(crate) fn set_context(&mut self, session: Option<&Path>, method: TokenEstimation) {
        if session == self.session.as_deref() {
            if self.method != method {
                self.cancel_read();
                self.method = method;
                self.refresh = true;
            }
            return;
        }
        self.cancel_read();
        *self = Self {
            method,
            session: session.map(Path::to_path_buf),
            reader: self.reader.take(),
            ..Self::default()
        };
    }

    pub(super) fn confirming(&self) -> bool {
        self.confirming.is_some()
    }

    pub(super) fn trim_matches(&self, mode: &TrimMode) -> bool {
        match (&self.confirming, mode) {
            (Some(TrimTarget::Working(target)), TrimMode::Working(active)) => {
                target.same_turn(active) && active.ready()
            }
            (Some(TrimTarget::Idle(stamp)), TrimMode::Idle) => {
                Some(*stamp) == self.stamp
                    && Some(*stamp) == self.watch.stamp()
                    && !self.refresh
                    && self.reader.is_none()
            }
            _ => false,
        }
    }

    pub(super) fn resolve_trim(
        &mut self,
        ctx: &egui::Context,
        accept: bool,
    ) -> std::io::Result<Option<background::Worker<Result<bool, String>>>> {
        let stamp = match self.confirming.take().filter(|_| accept) {
            Some(TrimTarget::Idle(stamp)) => stamp,
            Some(TrimTarget::Working(requests)) => {
                if !requests.request() {
                    return Err(std::io::Error::other(
                        "The turn has ended. Review the updated context and try again.",
                    ));
                }
                return Ok(None);
            }
            None => return Ok(None),
        };
        let Some(path) = self.transcript_path.clone() else {
            return Ok(None);
        };
        background::Worker::spawn(ctx, "barehand-trim", move |_, sender| {
            let _ = sender.send(barehand_agent::history::trim_context(&path, stamp));
        })
        .map(Some)
    }

    fn cancel_read(&mut self) {
        // JSON decoding can't be interrupted. Keep ownership until the reader exits:
        // even across session switches there can be only one parse in flight.
        if let Some(worker) = &self.reader {
            self.refresh = true;
            worker.cancel();
        }
    }

    pub(super) fn update(&mut self, ctx: &egui::Context, visible: bool) {
        if !visible {
            self.watch.stop();
            self.cancel_read();
            return;
        }
        let Some(session) = &self.session else { return };
        if self.reader.is_some() {
            return;
        }
        match self.watch.changed(ctx, session, "transcript.json") {
            Ok(changed) => self.refresh |= changed,
            Err(error) => self.error = Some(ReadError::Other(error.to_string())),
        }
        if std::mem::take(&mut self.refresh) {
            let method = self.method;
            let session = session.clone();
            let open = self.open_keys();
            let slots = self.expanded.clone();
            match background::Worker::read(ctx, "barehand-context", move |cancel| {
                Reading::Overview(Box::new(read_transcript(&session, method, &open, &slots, cancel)))
            }) {
                Ok(reader) => self.reader = Some(reader),
                Err(error) => self.error = Some(ReadError::Other(error.to_string())),
            }
        } else {
            self.request_full(ctx);
        }
    }

    fn open_keys(&self) -> HashSet<Id> {
        self.expanded
            .iter()
            .filter_map(|&i| self.items.get(i).map(|item| item.key))
            .collect()
    }

    /// Only truncated or whitespace-normalized previews need a detail read.
    pub(crate) fn request_full(&mut self, ctx: &egui::Context) {
        if self.refresh || self.reader.is_some() || self.expanded.is_empty() {
            return;
        }
        let Some(session) = &self.session else { return };
        let mut indices = Vec::new();
        for &index in &self.expanded {
            let body = self.full.entry(index).or_insert_with(|| {
                if self.items[index].complete {
                    Body::Preview
                } else {
                    Body::Loading
                }
            });
            // A fold can reopen after its first result was discarded mid-close.
            if matches!(body, Body::Loading) {
                indices.push(index);
            }
        }
        if indices.is_empty() {
            return;
        }
        let path = session.join("transcript.json");
        let stamp = self.stamp;
        match background::Worker::read(ctx, "barehand-context-full", move |cancel| {
            let doc = read_context(&path).ok();
            // An expansion can race a replacement before its directory notice reaches the UI.
            if doc.as_ref().is_some_and(|(_, version)| *version != stamp) {
                return Reading::Replaced;
            }
            let mut full = FullText::with_capacity(indices.len());
            for index in indices {
                if cancel.is_cancelled() {
                    break;
                }
                let item = doc.as_ref().and_then(|(doc, _)| doc.items.get(index));
                full.insert(
                    index,
                    item.map_or(Body::Failed, |item| Body::Text(item_text(item).into_owned())),
                );
            }
            Reading::Details(full)
        }) {
            Ok(worker) => self.reader = Some(worker),
            Err(_) => self.fail_loading(),
        }
    }

    fn fail_loading(&mut self) {
        for body in self.full.values_mut() {
            if matches!(body, Body::Loading) {
                *body = Body::Failed;
            }
        }
    }

    pub(crate) fn collect(&mut self) {
        let Some(reader) = &self.reader else { return };
        let result = reader.try_recv();
        if matches!(result, Err(TryRecvError::Empty)) {
            return;
        }
        let cancelled = reader.cancelled();
        self.reader = None;
        if cancelled {
            return;
        }
        match result {
            Ok(Reading::Overview(readout)) => self.apply(*readout),
            Ok(Reading::Details(rows)) => self
                .full
                .extend(rows.into_iter().filter(|(index, _)| self.expanded.contains(index))),
            Ok(Reading::Replaced) => self.refresh = true,
            Err(_) => {
                self.fail_loading();
                self.error = Some(ReadError::Stopped);
            }
        }
    }

    fn apply(&mut self, readout: Readout) {
        self.stamp = readout.stamp;
        // A trim can remove several meters before an open row. Never attach
        // a fold to whichever item happened to take its old position.
        if !self.expanded.is_empty()
            && self
                .expanded
                .iter()
                .any(|&i| self.items.get(i).map(|item| item.key) != readout.items.get(i).map(|item| item.key))
        {
            let open = self.open_keys();
            // An in-place edit of an ordinary message can keep its visual slot,
            // but never transfer it to a new occupant after insertion or reorder.
            let edited = self.items.len() == readout.items.len()
                && self
                    .items
                    .iter()
                    .zip(&readout.items)
                    .all(|(old, new)| old.kind == new.kind);
            let edited = edited.then(|| {
                let keys = |items: &[ContextItem]| items.iter().map(|item| item.key).collect::<HashSet<_>>();
                (keys(&self.items), keys(&readout.items))
            });
            self.expanded.retain(|&i| {
                edited.as_ref().is_some_and(|(before, after)| {
                    self.items.get(i).is_some_and(|old| {
                        matches!(old.kind, Kind::User | Kind::Assistant)
                            && old.key != readout.items[i].key
                            && !after.contains(&old.key)
                            && !before.contains(&readout.items[i].key)
                    })
                })
            });
            self.expanded.extend(
                readout
                    .items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, item)| open.contains(&item.key).then_some(i)),
            );
        }
        self.full = readout.full;
        self.full.retain(|index, _| self.expanded.contains(index));
        self.chart = readout.chart;
        self.items = readout.items;
        self.tokens = readout.tokens;
        self.transcript_path = Some(readout.path);
        self.error = readout.error;
    }
}

/// Read and summarize one transcript. Each item is summarized once, here, never per frame.
fn read_transcript(
    session: &Path,
    method: TokenEstimation,
    expanded: &HashSet<Id>,
    slots: &HashSet<usize>,
    cancel: &barehand_core::CancelToken,
) -> Readout {
    let path = session.join("transcript.json");
    let empty = |error| Readout {
        items: Vec::new(),
        chart: TokenChart::default(),
        full: FullText::new(),
        tokens: 0,
        path: path.clone(),
        stamp: None,
        error: Some(error),
    };
    method.prewarm();
    match read_context(&path) {
        Ok((doc, stamp)) => {
            let session_id = Id::unique(session);
            let mut occurrences = HashMap::with_capacity(doc.items.len());

            let mut full = FullText::with_capacity(expanded.len());
            let mut total = transcript::TokenEstimate::default();
            let mut items = Vec::with_capacity(doc.items.len());
            let estimates = method.item_estimates(&doc.items, Some(cancel));
            for (index, (item, cost)) in doc.items.iter().zip(estimates).enumerate() {
                let text = item_text(item);
                // Apportion rounded prefix differences so the rows, chart and agent agree.
                let before = total.tokens();
                total += cost;
                let mut summary = summarize_item(item, &text, total.tokens() - before);
                summary.identify(session_id, &mut occurrences);
                // In-place rewrites are recognized when applying the overview.
                // Load both candidates here to avoid a second full-file parse.
                if expanded.contains(&summary.key) || slots.contains(&index) {
                    let body = if summary.complete {
                        Body::Preview
                    } else {
                        Body::Text(text.into_owned())
                    };
                    full.insert(index, body);
                }
                items.push(summary);
            }
            Readout {
                tokens: total.tokens(),
                chart: TokenChart::new(&items),
                items,
                full,
                path,
                stamp,
                error: None,
            }
        }
        Err(barehand_core::Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            empty(ReadError::Missing)
        }
        Err(error) => empty(ReadError::Other(error.to_string())),
    }
}

/// The full text one transcript item contributes. Classification and preview are separate so the
/// overview never has to keep this text; only an expanded row asks for it again on the worker.
fn item_text(item: &Value) -> Cow<'_, str> {
    match item.get("type").and_then(Value::as_str) {
        Some("function_call") => {
            let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
            let args = item.get("arguments").and_then(Value::as_str).unwrap_or_default();
            // Keep the readable command first, but never discard the rest of the call.
            if let Ok(Value::Object(mut fields)) = serde_json::from_str(args)
                && let Some(Value::String(command)) = fields.remove("command")
            {
                let mut text = format!("{name} {command}");
                if !fields.is_empty() {
                    use std::fmt::Write as _;
                    write!(text, "\n{}", Value::Object(fields)).unwrap();
                }
                text.into()
            } else {
                format!("{name} {args}").into()
            }
        }
        Some("function_call_output") => item.get("output").and_then(Value::as_str).unwrap_or_default().into(),
        _ if transcript::is_message(item, "developer") || transcript::is_message(item, "user") => {
            transcript::display_note(transcript::message_text(item))
        }
        _ => transcript::message_text(item),
    }
}

#[cfg(test)]
fn summarize(item: &Value) -> ContextItem {
    summarize_item(item, &item_text(item), TokenEstimation::default().item(item).tokens())
}

fn summarize_item(item: &Value, text: &str, tokens: u64) -> ContextItem {
    let preview: String = crate::compact_chars(text).take(160).collect();
    let kind = match item["type"].as_str() {
        Some("function_call") => Kind::Call,
        Some("function_call_output") => Kind::Result,
        _ => match item["role"].as_str() {
            Some("user") if !preview.starts_with(transcript::NOTE_PREFIX) => Kind::User,
            Some("assistant") => Kind::Assistant,
            _ => Kind::Note,
        },
    };
    let mut images = 0;
    let mut audio = 0;
    if let Some(parts) = item["content"].as_array() {
        for part in parts {
            match part["type"].as_str() {
                Some("input_image") => images += 1,
                Some("input_audio") => audio += 1,
                _ => {}
            }
        }
    }
    let call_id = item["call_id"].as_str().filter(|id| !id.is_empty());
    let key = Id::unique((
        kind as usize,
        call_id,
        call_id.is_none().then_some(text),
        // Two media-only messages can have identical (empty) text.
        (images + audio > 0).then(|| &item["content"]),
    ));
    ContextItem {
        kind,
        key,
        tokens,
        complete: preview == text,
        preview,
        images,
        audio,
    }
}

pub(crate) fn draw(
    ui: &mut Ui,
    icons: &mut IconCache,
    state: &mut ContextState,
    window: Option<u32>,
    mode: TrimMode,
    palette: Palette,
    language: Language,
) {
    let width = (ui.available_width() - 2.0 * workbench_header::LEFT_INSET).max(0.0);
    let target = match mode {
        TrimMode::Working(requests) if requests.ready() => Some(TrimTarget::Working(requests)),
        TrimMode::Idle if state.error.is_none() && !state.refresh && state.reader.is_none() => state
            .stamp
            .filter(|stamp| Some(*stamp) == state.watch.stamp())
            .map(TrimTarget::Idle),
        _ => None,
    };
    let (head, trim) = workbench_header::Header {
        site: "context",
        title: t(language, "The model's context", "模型上下文"),
        leading_icon: None,
        subtitle: None,
        action: state
            .transcript_path
            .as_ref()
            .map(|_| ("copy", t(language, "Copy path", "复制路径"))),
    }
    .draw_actions(
        ui,
        icons,
        palette,
        Some(("cut", t(language, "Trim", "精简"), target.is_some())),
    );
    if trim {
        state.confirming = target;
    }
    if head.clicked()
        && let Some(path) = &state.transcript_path
    {
        ui.ctx().copy_text(path.display().to_string());
    }
    if let Some(error) = &state.error {
        paragraph(ui, width, &error.message(language), palette.muted, 12.5);
        return;
    }
    if state.transcript_path.is_none() && (state.watch.running() || state.reader.is_some()) {
        paragraph(
            ui,
            width,
            t(language, "Reading context…", "正在读取上下文…"),
            palette.muted,
            12.5,
        );
        return;
    }
    let count = state.items.len();
    let capacity = window
        .map(|n| format!("{}{}", t(language, " of ", "，共 "), format_tokens(u64::from(n))))
        .unwrap_or_default();
    let lede = match language {
        Language::Chinese => format!(
            "{} 项，约 {} 个 token{}。这是模型每一步都会读取并自行编辑的记录：不再需要的内容会被它裁掉。",
            count,
            format_tokens(state.tokens),
            capacity
        ),
        Language::English => format!(
            "{} {}, about {} tokens{}. This is the transcript the model reads on every step and edits itself: when something is no longer needed, it cuts it out.",
            count,
            if count == 1 { "item" } else { "items" },
            format_tokens(state.tokens),
            capacity
        ),
    };
    paragraph(ui, width, &lede, palette.soft, 12.5);
    ui.add_space(12.0);
    if state.items.is_empty() {
        paragraph(
            ui,
            width,
            t(language, "The transcript is empty.", "对话记录为空。"),
            palette.muted,
            12.5,
        );
        return;
    }
    draw_strip(ui, &state.chart, width, palette);
    ui.add_space(8.0);
    draw_legend(ui, &state.chart, palette, language);
    ui.add_space(12.0);
    draw_table(
        ui,
        &state.items,
        &mut state.expanded,
        &mut state.full,
        width,
        palette,
        language,
    );
}

fn paragraph(ui: &mut Ui, width: f32, text: &str, color: Color32, size: f32) {
    text_block(ui, width, text, color, size, false);
}

fn text_block(ui: &mut Ui, width: f32, text: &str, color: Color32, size: f32, selectable: bool) {
    let galley = layout_text(
        ui.ctx(),
        text,
        FontId::new(size, fonts::regular()),
        color,
        width,
        Some(size * 1.55),
    );
    let height = galley.size().y.max(size * 1.55);
    // Wrap, select and measure the fold with the very same galley. Nested horizontal
    // rows otherwise negotiate a second width and vertically centre their child.
    let pos = ui.cursor().left_top() + Vec2::new(workbench_header::LEFT_INSET, 0.0);
    let cell = Rect::from_min_size(pos, Vec2::new(width, height));
    if selectable {
        super::selectable::galley_in_cell(ui, cell, pos, galley);
    } else {
        ui.allocate_space(Vec2::new(ui.available_width(), height));
        ui.painter().galley(pos, galley, Color32::PLACEHOLDER);
    }
}

/// The legend and timeline share a cumulative distribution built once per read.
/// Endpoints let painting skip subpixel runs without accumulating rounding drift.
#[derive(Default)]
struct TokenChart {
    sums: [u64; 5],
    ends: Vec<(Kind, u64)>,
}

impl TokenChart {
    fn new(items: &[ContextItem]) -> Self {
        let mut chart = Self {
            ends: Vec::with_capacity(items.len()),
            ..Default::default()
        };
        let mut total = 0u64;
        for item in items.iter().filter(|item| item.tokens > 0) {
            let weight = item.tokens;
            chart.sums[item.kind as usize] += weight;
            total += weight;
            chart.ends.push((item.kind, total));
        }
        chart
    }
}

fn draw_strip(ui: &mut Ui, chart: &TokenChart, width: f32, palette: Palette) {
    // The 12 px track is its own row; a horizontal wrapper would make the row 34 px tall and open
    // 22 px of empty space between the lede and the legend.
    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 12.0), Sense::hover());
    let rect = Rect::from_min_size(
        Pos2::new(row.left() + workbench_header::LEFT_INSET, row.top()),
        Vec2::new(width, 12.0),
    );
    if !ui.is_rect_visible(rect) || width <= 0.0 {
        return;
    }
    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, palette.side);
    let Some(&(_, total)) = chart.ends.last() else { return };
    let scale = f64::from(width) / total as f64;
    let pixel = ui.ctx().pixels_per_point().recip();
    let mut x = 0.0;
    let mut rest = chart.ends.as_slice();
    while !rest.is_empty() && x < width {
        // Sample the midpoint of the next available pixel, not the last
        // sliver that happens to overpaint it. Never emit more bars than pixels.
        let midpoint = f64::from(x + pixel * 0.5);
        let skip = rest
            .partition_point(|&(_, end)| end as f64 * scale < midpoint)
            .min(rest.len() - 1);
        let (kind, end) = rest[skip];
        let right = ((end as f64 * scale) as f32).max(x + pixel).min(width);
        let span = right - x;
        let gap = if span >= 3.0 { 1.0 } else { 0.0 };
        let fill = Rect::from_min_size(rect.min + Vec2::new(x, 0.0), Vec2::new(span - gap, rect.height()));
        painter.rect_filled(fill, 3.0, kind.color());
        x = right;
        rest = &rest[skip + 1..];
    }
}

fn draw_legend(ui: &mut Ui, chart: &TokenChart, palette: Palette, language: Language) {
    // Calls and results share a single wrap unit; neither dots nor labels need a Vec.
    const GROUPS: [&[Kind]; 4] = [
        &[Kind::User],
        &[Kind::Assistant],
        &[Kind::Call, Kind::Result],
        &[Kind::Note],
    ];
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(workbench_header::LEFT_INSET);
        let sum = |kind: Kind| chart.sums[kind as usize];
        for &dots in &GROUPS {
            if dots.iter().all(|&kind| sum(kind) == 0) {
                continue;
            }
            let label = if let &[call, result] = dots {
                format!(
                    "{} {} · {}",
                    t(language, "Tool", "工具"),
                    format_tokens(sum(call)),
                    format_tokens(sum(result))
                )
            } else {
                let kind = dots[0];
                format!("{} {}", kind.label(language), format_tokens(sum(kind)))
            };
            let galley = layout_text(
                ui.ctx(),
                &label,
                FontId::new(11.5, fonts::regular()),
                palette.muted,
                f32::INFINITY,
                None,
            );
            let dot_pitch = 6.0;
            let label_x = 14.0 + dot_pitch * dots.len().saturating_sub(1) as f32;
            let (rect, _) = ui.allocate_exact_size(Vec2::new(label_x + galley.size().x + 8.0, 22.0), Sense::hover());
            let painter = ui.painter();
            for (index, kind) in dots.iter().enumerate() {
                painter.circle_filled(
                    Pos2::new(rect.left() + 5.0 + index as f32 * dot_pitch, rect.center().y),
                    3.0,
                    kind.color(),
                );
            }
            // Dots and labels share the row's optical midline: the label's main body (ink top to
            // baseline) is centred on the same axis as the dots, so descenders hang below instead
            // of lifting one label above its neighbours.
            widgets::paint_galley_midline_centered(painter, rect.left() + label_x, rect.center().y, galley);
            ui.add_space(6.0);
        }
    });
}

const COLUMN_GAP: f32 = 6.0;

/// Size the two short fields in the row font; only Preview grows with the panel.
fn table_columns(ctx: &egui::Context, width: f32) -> [f32; 3] {
    let measure = |sample| {
        widgets::line(ctx, sample, FontId::new(12.0, fonts::regular()), Color32::WHITE)
            .size()
            .x
            .ceil()
            + COLUMN_GAP
    };
    let kind = measure("0000000000").max(measure(Kind::Call.label(Language::English)));
    let tokens = measure("1,000,000");
    let content = (width - 22.0).max(0.0); // disclosure gutter
    let scale = (content / (kind + tokens)).min(1.0);
    [kind * scale, tokens * scale, (content - kind - tokens).max(0.0)]
}

fn draw_table(
    ui: &mut Ui,
    items: &[ContextItem],
    expanded: &mut HashSet<usize>,
    full: &mut FullText,
    width: f32,
    palette: Palette,
    language: Language,
) {
    let [kind_width, token_width, preview_width] = table_columns(ui.ctx(), width);
    let previous_spacing_y = ui.spacing().item_spacing.y;
    ui.spacing_mut().item_spacing.y = 0.0;
    let slot_width = ui.available_width();
    const ROW: f32 = 28.0;
    let allocate_row = |ui: &mut Ui| {
        let (slot, _) = ui.allocate_exact_size(Vec2::new(slot_width, ROW), Sense::hover());
        Rect::from_min_size(
            slot.min + Vec2::new(workbench_header::LEFT_INSET, 0.0),
            Vec2::new(width, slot.height()),
        )
    };
    let rect = allocate_row(ui);
    let mut x = rect.left();
    for (label, column) in [
        (t(language, "Kind", "类型"), kind_width),
        (t(language, "Tokens", "Token"), token_width),
        (t(language, "Preview", "预览"), preview_width),
    ] {
        let galley = widgets::truncated_line(
            ui.ctx(),
            label,
            FontId::new(11.0, fonts::regular()),
            palette.faint,
            (column - COLUMN_GAP).max(0.0),
        );
        widgets::paint_galley_text_band_centered(
            &ui.painter().with_clip_rect(Rect::from_min_size(
                Pos2::new(x, rect.top()),
                Vec2::new(column, rect.height()),
            )),
            x,
            rect.center().y,
            galley,
        );
        x += column;
    }

    let clip = ui.clip_rect();
    let mut index = 0usize;
    while index < items.len() {
        // A closed row is exactly 28 points. Jump whole stretches outside the
        // viewport, stopping only for open or still-closing variable-height rows.
        let top = ui.cursor().top();
        let until = if top >= clip.bottom() {
            items.len()
        } else {
            (items.len() - index).min(((clip.top() - top) / ROW).floor() as usize) + index
        };
        if until > index {
            let end = expanded
                .iter()
                .chain(full.keys())
                .copied()
                .filter(|&i| i >= index && i < until)
                .min()
                .unwrap_or(until);
            if end > index {
                ui.allocate_space(Vec2::new(slot_width, (end - index) as f32 * ROW));
                index = end;
                if index == items.len() {
                    break;
                }
            }
        }
        let item = &items[index];
        let was_expanded = expanded.contains(&index);
        let row = allocate_row(ui);
        let row_id = ui.make_persistent_id(("context-row", item.key));
        let response = ui
            .interact(row, row_id, Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let painter = ui.painter();
        widgets::disclosure_info(&response, item.kind.label(language), was_expanded);
        widgets::paint_row(ui, row, &response, false, palette);
        if ui.is_rect_visible(row) {
            let font = FontId::new(12.0, fonts::regular());
            let kind = widgets::truncated_line(
                ui.ctx(),
                item.kind.label(language),
                font.clone(),
                item.kind.color(),
                (kind_width - COLUMN_GAP).max(0.0),
            );
            widgets::paint_galley_text_band_centered(
                &painter.with_clip_rect(Rect::from_min_size(row.min, Vec2::new(kind_width, row.height()))),
                row.left(),
                row.center().y,
                kind,
            );
            let tokens = widgets::truncated_line(
                ui.ctx(),
                crate::grouped_count(item.tokens, &mut [0; 26]),
                font.clone(),
                palette.soft,
                (token_width - COLUMN_GAP).max(0.0),
            );
            widgets::paint_galley_text_band_centered(
                &painter.with_clip_rect(Rect::from_min_size(
                    row.min + Vec2::new(kind_width, 0.0),
                    Vec2::new(token_width, row.height()),
                )),
                row.left() + kind_width,
                row.center().y,
                tokens,
            );
            let preview = match item.media_label(language) {
                Some(label) if item.preview.is_empty() => Cow::Owned(label),
                Some(label) => Cow::Owned(format!("{}  {label}", item.preview)),
                None => Cow::Borrowed(item.preview.as_str()),
            };
            let preview = widgets::truncated_line(ui.ctx(), &preview, font, palette.muted, preview_width);
            widgets::paint_galley_text_band_centered(
                &painter.with_clip_rect(Rect::from_min_size(
                    row.min + Vec2::new(kind_width + token_width, 0.0),
                    Vec2::new(preview_width, row.height()),
                )),
                row.left() + kind_width + token_width,
                row.center().y,
                preview,
            );
            widgets::disclosure(
                ui,
                painter,
                response.id.with("context-disclosure"),
                Pos2::new(row.right() - 11.0, row.center().y),
                was_expanded,
                palette.faint,
            );
        }
        if response.clicked() {
            if was_expanded {
                expanded.remove(&index);
            } else {
                expanded.insert(index);
            }
        }
        let painted = fold_body(
            ui,
            Id::unique(("context-row-body", item.key)),
            expanded.contains(&index),
            slot_width,
            0.0,
            true,
            |ui| {
                let (body, loading_line) = match full.get(&index) {
                    Some(Body::Text(text)) => (text.as_str(), false),
                    Some(Body::Loading) => (t(language, "Loading the full text…", "正在加载全文…"), true),
                    Some(Body::Failed) => (
                        t(
                            language,
                            "Could not read this item. Refresh to retry.",
                            "无法读取此项，请刷新重试。",
                        ),
                        true,
                    ),
                    Some(Body::Preview) | None => (item.preview.as_str(), false),
                };
                let color = if loading_line { palette.faint } else { palette.muted };
                let media = item.media_label(language);
                if !body.is_empty() || media.is_none() {
                    text_block(ui, width, body, color, 12.0, !loading_line);
                }
                if let Some(label) = media {
                    paragraph(ui, width, &label, palette.faint, 12.0);
                }
                ui.add_space(8.0);
            },
        );
        if painted.is_none() {
            full.remove(&index);
        }
        index += 1;
    }
    ui.spacing_mut().item_spacing.y = previous_spacing_y;
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::transcript::TranscriptDocument;
    use serde_json::json;

    #[test]
    fn context_columns_fit_tiny_and_wide_widths() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        for width in [0.0, 22.0, 64.0, 120.0, 164.0, 200.0, 280.0, 600.0] {
            let columns = table_columns(&ctx, width);
            assert!(columns.iter().all(|column| *column >= 0.0));
            if width >= 200.0 {
                assert_eq!(columns[..2], table_columns(&ctx, 200.0)[..2]);
            }
            assert!((columns.iter().sum::<f32>() + 22.0 - width.max(22.0)).abs() < 0.001);
        }
    }

    #[test]
    fn large_context_table_only_builds_visible_rows_and_keeps_exact_height() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let items: Vec<_> = (0..5_000)
            .map(|_| summarize(&json!({"role":"assistant", "content":"row text"})))
            .collect();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
                ..Default::default()
            },
            |ui| {
                ui.set_width(336.0);
                ui.set_clip_rect(Rect::from_min_size(Pos2::ZERO, Vec2::new(336.0, 300.0)));
                let top = ui.cursor().top();
                draw_table(
                    ui,
                    &items,
                    &mut HashSet::new(),
                    &mut FullText::default(),
                    300.0,
                    Palette::dark(),
                    Language::English,
                );
                assert!((ui.cursor().top() - top - (28.0 + 5_000.0 * 28.0)).abs() < 0.5);
            },
        );
        let text_shapes = output
            .shapes
            .iter()
            .filter(|shape| matches!(shape.shape, egui::Shape::Text(_)))
            .count();
        assert!(text_shapes < 100, "offscreen rows painted text: {text_shapes}");
        output.textures_delta.clear();
    }

    #[test]
    fn expanded_body_uses_the_scroll_column_not_a_wide_unbroken_run() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let body = format!(
            "中文 Mixed English\n{}\n{}\n{}\nEND",
            "a".repeat(370),
            "汉字排版，汉。".repeat(40),
            "C:\\A\\Long-Dotted.Works\\".repeat(24)
        );
        let items = [summarize(&json!({"role":"assistant", "content":"preview"}))];
        for scale in [1.0, 1.25, 1.5, 2.0] {
            ctx.set_pixels_per_point(scale);
            for width in [200.0, 300.0, 387.0, 439.5] {
                let mut frame = ctx.run_ui(egui::RawInput::default(), |ui| {
                    ui.set_width(width);
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        let width = ui.available_width();
                        draw_table(
                            ui,
                            &items,
                            &mut HashSet::from([0]),
                            &mut FullText::from([(0, Body::Text(body.clone()))]),
                            width - 2. * workbench_header::LEFT_INSET,
                            Palette::dark(),
                            Language::English,
                        );
                        assert!(
                            ui.min_rect().width() <= width + 1.,
                            "width {} > {}",
                            ui.min_rect().width(),
                            width
                        );
                    });
                });
                frame.textures_delta.clear();
                let (clip, text) = frame
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(text) if text.galley.text().starts_with("中文 Mixed") => {
                            Some((s.clip_rect, text))
                        }
                        _ => None,
                    })
                    .expect("expanded text");
                let right = text.pos.x + text.galley.mesh_bounds.right();
                assert!(
                    right <= clip.right() + 0.5 && right <= width - workbench_header::LEFT_INSET + 3.,
                    "right {right}, clip {clip:?}, scale {scale}, width {width}, origin {:?}, size {:?}",
                    text.pos,
                    text.galley.size()
                );
                assert!(!text.galley.elided);
                assert_eq!(text.galley.text(), body);
            }
        }
    }

    #[test]
    fn expanded_cjk_ink_fits_the_fold_clip_at_the_right_margin() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let body = "汉字排版".repeat(40);
        let items = [summarize(&json!({"role":"assistant", "content":"preview"}))];
        for width in [168.0, 300.0, 387.0] {
            let frame = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(width + 2.0 * workbench_header::LEFT_INSET);
                draw_table(
                    ui,
                    &items,
                    &mut HashSet::from([0]),
                    &mut FullText::from([(0, Body::Text(body.clone()))]),
                    width,
                    Palette::dark(),
                    Language::Chinese,
                );
            });
            let (ink, clip) = frame
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == body => {
                        Some((text.pos.x + text.galley.mesh_bounds.right(), shape.clip_rect.right()))
                    }
                    _ => None,
                })
                .unwrap();
            frame.drop_without_applying_deltas();
            assert!(ink <= clip, "{width}: ink {ink} clipped at {clip}");
        }
    }

    #[test]
    fn context_table_is_single_line_aligned_and_does_not_expand_narrow_ui() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let items = vec![summarize(&json!({"role":"assistant", "content":[
            {"type":"output_text", "text":"long preview ".repeat(1000)}
        ]}))];
        for width in [64.0, 164.0, 200.0, 380.0] {
            for language in [Language::English, Language::Chinese] {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    ui.set_width(width + 36.0);
                    let left = ui.cursor().left();
                    draw_table(
                        ui,
                        &items,
                        &mut Default::default(),
                        &mut FullText::default(),
                        width,
                        Palette::dark(),
                        language,
                    );
                    assert!(ui.min_rect().right() <= left + width + 36.0 + 0.01);
                });
                let mut rows = 0;
                for shape in &output.shapes {
                    if let egui::Shape::Text(text) = &shape.shape {
                        assert_eq!(text.galley.rows.len(), 1);
                        rows += 1;
                    }
                }
                assert_eq!(rows, 6);
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn trim_confirmation_cannot_follow_a_new_turn_or_cross_a_session_switch() {
        let first = barehand_agent::TrimRequests::default();
        let second = barehand_agent::TrimRequests::default();
        let mut state = ContextState {
            confirming: Some(TrimTarget::Working(first.clone())),
            ..Default::default()
        };
        assert!(state.trim_matches(&TrimMode::Working(first.clone())));
        assert!(!state.trim_matches(&TrimMode::Working(second.clone())));
        assert!(!state.trim_matches(&TrimMode::Idle));
        let ctx = egui::Context::default();
        assert!(state.resolve_trim(&ctx, true).unwrap().is_none());
        assert!(!first.ready());
        assert!(second.ready());
        state.confirming = Some(TrimTarget::Working(second.clone()));
        state.set_context(Some(Path::new("another-session")), TokenEstimation::default());
        assert!(!state.confirming());
        assert!(second.ready());
    }

    #[test]
    fn removing_an_early_meter_moves_the_open_row_not_its_old_body() {
        let note = json!({"role":"developer", "content":"old meter"});
        let user = json!({"role":"user", "content":"question"});
        let reply = json!({"role":"assistant", "content":"answer"});
        let mut state = ContextState {
            items: vec![summarize(&note), summarize(&user), summarize(&reply)],
            expanded: HashSet::from([1]),
            ..Default::default()
        };
        state.apply(Readout {
            items: vec![summarize(&user), summarize(&reply)],
            chart: TokenChart::default(),
            full: FullText::from([(1, Body::Text("answer".into()))]),
            tokens: 20,
            path: PathBuf::from("transcript.json"),
            stamp: None,
            error: None,
        });
        assert_eq!(state.expanded, HashSet::from([0]));
        assert!(state.full.is_empty());
    }

    #[test]
    fn context_disclosure_uses_keyboard_focus_and_sleeps_when_settled() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let items = vec![summarize(&json!({"role":"assistant", "content":[
            {"type":"output_text", "text":"a".repeat(400)}
        ]}))];
        let mut expanded = std::collections::HashSet::new();
        let mut full = FullText::default();
        let mut frame = |time: f64, enter: bool| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    events: if enter {
                        vec![egui::Event::Key {
                            key: egui::Key::Enter,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: Default::default(),
                        }]
                    } else {
                        vec![]
                    },
                    ..Default::default()
                },
                |ui| {
                    let id = ui.make_persistent_id(("context-row", items[0].key));
                    if enter {
                        ui.memory_mut(|memory| memory.request_focus(id));
                    }
                    draw_table(
                        ui,
                        &items,
                        &mut expanded,
                        &mut full,
                        300.0,
                        Palette::dark(),
                        Language::English,
                    );
                },
            );
            let delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            output.textures_delta.clear();
            (expanded.contains(&0), delay)
        };
        frame(0.0, false);
        assert!(frame(0.02, true).0, "Enter should expand a focused row");
        for step in 0..20 {
            frame(0.04 + step as f64 * 0.02, false);
        }
        assert!(frame(1.0, false).1 > std::time::Duration::from_millis(100));
        barehand_ui::motion::set_enabled(&ctx, false);
        assert!(!frame(1.02, true).0, "Enter should collapse the same stable row");
    }

    #[test]
    fn every_row_shows_a_disclosure_and_clicking_a_short_row_expands_and_collapses_it() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let items = vec![
            summarize(&json!({"type":"message","role":"user","content":[
                {"type":"input_text","text":"hi"}
            ]})),
            summarize(&json!({"type":"message","role":"assistant","content":[
                {"type":"output_text","text":"ok"}
            ]})),
        ];
        assert!(items.iter().all(|item| item.preview.chars().count() <= 2));
        let mut expanded = std::collections::HashSet::new();
        let mut full = FullText::default();
        let mut frame = |time: f64, events: Vec<egui::Event>| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(336.0);
                    draw_table(
                        ui,
                        &items,
                        &mut expanded,
                        &mut full,
                        300.0,
                        Palette::dark(),
                        Language::English,
                    );
                },
            );
            output.textures_delta.clear();
            (output, (expanded.contains(&0), expanded.contains(&1)))
        };
        let (first, _) = frame(0.0, Vec::new());
        let disclosures = first
            .shapes
            .iter()
            .filter(|shape| matches!(&shape.shape, egui::Shape::Path(path) if path.points.len() == 3))
            .count();
        assert_eq!(disclosures, 2, "short rows need the same chevron as long rows");
        let (row_text, row_y) = first
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "You" => {
                    let axis = text.pos.y + widgets::ink_bounds(&text.galley).center().y;
                    Some((text.pos.x, axis))
                }
                _ => None,
            })
            .expect("the first row's kind label");
        let pointer = Pos2::new(row_text + 40.0, row_y);
        let button = |pressed| egui::Event::PointerButton {
            pos: pointer,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(0.02, vec![egui::Event::PointerMoved(pointer)]);
        frame(0.04, vec![button(true)]);
        frame(0.06, Vec::new());
        let (_, open) = frame(0.08, vec![button(false)]);
        assert!(open.0, "a short row must open from a click anywhere on it");
        assert!(!open.1, "the click must only toggle its own row");
        frame(0.10, Vec::new());
        frame(0.12, vec![button(true)]);
        frame(0.14, Vec::new());
        let (_, closed) = frame(0.16, vec![button(false)]);
        assert!(!closed.0, "clicking the same short row collapses it");
    }

    #[test]
    fn summaries_name_kinds_and_previews() {
        let user = json!({
            "type": "message",
            "role": "user",
            "content": [
                {"type": "input_text", "text": "  hello   world  "},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "auto"}
            ]
        });
        let user = summarize(&user);
        assert_eq!(user.kind, Kind::User);
        assert_eq!(user.preview, "hello world");
        assert_eq!(user.images, 1);

        let call_json = json!({
            "type": "function_call",
            "call_id": "c",
            "name": "shell",
            "arguments": "{\"command\":\"echo hi\"}"
        });
        let call = summarize(&call_json);
        assert_eq!(call.kind, Kind::Call);
        assert_eq!(call.preview, "shell echo hi");
        assert_eq!(item_text(&call_json), "shell echo hi");

        let result = summarize(&json!({
            "type": "function_call_output",
            "call_id": "c",
            "output": "done"
        }));
        assert_eq!(result.kind, Kind::Result);
        assert_eq!(result.preview, "done");

        let note = summarize(&json!({
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": "meter"}]
        }));
        assert_eq!(note.kind, Kind::Note);
        let long_json = json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "x".repeat(400)}]
        });
        let long = summarize(&long_json);
        assert_eq!(long.preview.chars().count(), 160);
        assert_eq!(item_text(&long_json).chars().count(), 400);
    }

    #[test]
    fn context_retains_call_options_and_distinguishes_media_only_messages() {
        let call = transcript::function_call("c", "shell", r#"{"command":"dir","cwd":"D:/work"}"#);
        assert_eq!(item_text(&call), "shell dir\n{\"cwd\":\"D:/work\"}");
        let voice = |url: &str| {
            summarize(&transcript::user_message_with_audio(
                "",
                &[],
                &[transcript::audio_part(url, "wav", "test.wav", None)],
            ))
        };
        let first = voice("data:audio/wav;base64,AAAA");
        assert_ne!(first.key, voice("data:audio/wav;base64,BBBB").key);
        assert_eq!(first.media_label(Language::English).as_deref(), Some("[1 audio clip]"));
        assert_eq!(first.media_label(Language::Chinese).as_deref(), Some("[1 段音频]"));
        assert!(!first.preview.contains("base64"));
    }

    #[test]
    fn merged_tool_legend_stays_on_one_row() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let mut items = Vec::new();
        for (kind, tokens) in [
            (Kind::User, 10u64),
            (Kind::Assistant, 20),
            (Kind::Call, 30),
            (Kind::Result, 40),
            (Kind::Note, 50),
        ] {
            items.push(ContextItem {
                key: Id::unique(items.len()),
                kind,
                tokens,
                preview: String::new(),
                images: 0,
                audio: 0,
                complete: true,
            });
        }
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw_legend(ui, &TokenChart::new(&items), Palette::dark(), Language::English);
        });
        let mut labels = Vec::new();
        for shape in &output.shapes {
            if let egui::Shape::Text(text) = &shape.shape {
                labels.push((text.galley.text().to_owned(), text.pos.y));
            }
        }
        assert_eq!(labels.len(), 4, "{labels:?}");
        assert!(
            labels.iter().any(|(text, _)| text.starts_with("Tool 30 \u{b7} 40")),
            "{labels:?}"
        );
        let first_y = labels[0].1;
        assert!(
            labels.iter().all(|(_, y)| (y - first_y).abs() < 0.5),
            "legend wrapped: {labels:?}"
        );
        output.textures_delta.clear();
    }

    #[test]
    fn legend_dots_and_labels_share_one_optical_midline() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let items: Vec<ContextItem> = [
            (Kind::User, 43u64),
            (Kind::Assistant, 564),
            (Kind::Call, 226),
            (Kind::Result, 1348),
            (Kind::Note, 278),
        ]
        .into_iter()
        .map(|(kind, tokens)| ContextItem {
            key: Id::unique((kind as usize, tokens)),
            kind,
            tokens,
            preview: String::new(),
            images: 0,
            audio: 0,
            complete: true,
        })
        .collect();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw_legend(ui, &TokenChart::new(&items), Palette::dark(), Language::English);
        });
        let mut dots = Vec::new();
        let mut labels = Vec::new();
        for shape in &output.shapes {
            match &shape.shape {
                egui::Shape::Circle(circle) => dots.push(circle.center.y),
                egui::Shape::Text(text) => labels.push((
                    text.galley.text().to_owned(),
                    text.pos.y + widgets::midline_center(&text.galley),
                )),
                _ => {}
            }
        }
        output.textures_delta.clear();
        assert_eq!(labels.len(), 4, "{labels:?}");
        assert_eq!(dots.len(), 5, "the merged tool group keeps both colored dots: {dots:?}");
        assert!(labels.iter().any(|(text, _)| text.starts_with("You 43")), "{labels:?}");
        assert!(
            labels.iter().any(|(text, _)| text.starts_with("Tool 226 \u{b7} 1,348")),
            "{labels:?}"
        );
        let axis = dots[0];
        assert!(
            dots.iter().all(|y| (y - axis).abs() < 0.01),
            "colored dots do not share the row midline: {dots:?}"
        );
        for (text, y) in &labels {
            assert!(
                (y - axis).abs() < 0.01,
                "{text:?} label body sits at {y}, not on the dot axis {axis}"
            );
        }
    }

    #[test]
    fn legacy_notes_use_the_new_prefix_without_changing_saved_messages() {
        for item in [
            transcript::developer_note("[harness] Warning"),
            transcript::user_message("[harness] Warning", &[]),
            transcript::developer_note("[BH] Warning"),
        ] {
            let summary = summarize(&item);
            assert_eq!(summary.kind, Kind::Note);
            assert_eq!(summary.preview, "[BH] Warning");
            assert_eq!(item_text(&item), "[BH] Warning");
        }
        assert_eq!(
            item_text(&transcript::assistant_message("[harness] quote")),
            "[harness] quote"
        );
    }

    #[test]
    fn switching_estimators_refreshes_the_same_file_and_preserves_open_rows() {
        let root = crate::test_support::temp_dir("context-method");
        let doc = TranscriptDocument::new(vec![
            transcript::user_message("你", &[]),
            transcript::assistant_message("好"),
            serde_json::Value::Null,
        ]);
        transcript::save(&root.join("transcript.json"), &doc).unwrap();
        let mut state = ContextState::default();
        let ctx = egui::Context::default();
        for (method, expected) in [
            (TokenEstimation::Typical, 10),
            (TokenEstimation::Fast, 9),
            (TokenEstimation::Typical, 10),
        ] {
            state.set_context(Some(&root), method);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                state.update(&ctx, true);
                state.collect();
                if state.tokens == expected || std::time::Instant::now() > deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert_eq!(state.tokens, expected);
            assert_eq!(state.chart.sums.iter().sum::<u64>(), expected);
            assert_eq!(state.chart.ends.last().unwrap().1, expected);
            assert_eq!(state.items.iter().map(|item| item.tokens).sum::<u64>(), expected);
            if !state.expanded.insert(0) {
                assert_eq!(state.full[&0], Body::Preview);
            }
        }
        drop(state);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_viewer_loads_a_transcript_and_counts_tokens() {
        let root = crate::test_support::temp_dir("context-view");
        let doc = TranscriptDocument::new(vec![
            transcript::system_message("instructions"),
            transcript::user_message("hello", &[]),
            transcript::assistant_message("hi"),
        ]);
        transcript::save(&root.join("transcript.json"), &doc).unwrap();
        let read = |open: &HashSet<_>| {
            read_transcript(
                &root,
                TokenEstimation::default(),
                open,
                &HashSet::new(),
                &Default::default(),
            )
        };
        let first = read(&HashSet::new());
        let readout = read(&HashSet::from([first.items[0].key, first.items[2].key]));
        assert!(readout.error.is_none(), "{:?}", readout.error);
        assert_eq!(readout.items.len(), 3);
        assert_eq!(readout.tokens, TokenEstimation::default().items(&doc.items).tokens());
        assert_eq!(readout.full.len(), 2);
        assert_eq!(readout.full[&0], Body::Preview);
        assert_eq!(readout.full[&2], Body::Preview);
        let [note, user, assistant] = &readout.items[..] else {
            panic!("three items");
        };
        assert!(note.kind == Kind::Note);
        assert!(user.kind == Kind::User);
        assert!(assistant.kind == Kind::Assistant);
        assert_eq!(readout.path, root.join("transcript.json"));
        let _ = std::fs::remove_dir_all(root);
    }

    fn verify_scrolled_selection(state: &mut ContextState, body: &str) {
        use egui::{Event, PointerButton, RawInput};
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        ctx.set_zoom_factor(1.5);
        ctx.run_ui(RawInput::default(), |_| {}).textures_delta.clear();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(208.0, 136.0));
        let mut frame = |offset: f32, events: Vec<Event>| {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::ScrollArea::vertical()
                        .vertical_scroll_offset(offset)
                        .show(ui, |ui| {
                            let width = ui.available_width() - 28.0;
                            draw_table(
                                ui,
                                &state.items,
                                &mut state.expanded,
                                &mut state.full,
                                width,
                                Palette::dark(),
                                Language::English,
                            );
                            assert!(ui.min_rect().right() <= screen.right() + 1.0);
                        });
                },
            );
            out.textures_delta.clear();
            let (origin, clip) = out
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == body => Some((text.pos, shape.clip_rect)),
                    _ => None,
                })
                .expect("expanded text");
            assert!(clip.bottom() <= screen.bottom() + 1.0);
            (origin, out.platform_output.commands)
        };
        let (before, _) = frame(0.0, vec![]);
        let (origin, _) = frame(72.0, vec![]);
        assert!(before.y - origin.y > 70.0);
        let start = origin + Vec2::new(5.0, 24.0);
        let end = start + Vec2::new(76.0, 0.0);
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(72.0, vec![Event::PointerMoved(start), button(start, true)]);
        frame(72.0, vec![Event::PointerMoved(end)]);
        frame(72.0, vec![button(end, false)]);
        let (_, commands) = frame(72.0, vec![Event::Copy]);
        assert!(commands.iter().any(
            |command| matches!(command, egui::OutputCommand::CopyText(text) if text.len()>2 && body.contains(text))
        ));
    }

    #[test]
    fn full_text_is_fetched_only_for_an_expanded_row_and_released_on_collapse() {
        let root = crate::test_support::temp_dir("context-lazy");
        let long = "x".repeat(400);
        let document = TranscriptDocument::new(vec![
            transcript::user_message(&long, &[]),
            transcript::assistant_message(&long),
        ]);
        transcript::save(&root.join("transcript.json"), &document).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut state = ContextState::default();
        state.set_context(Some(&root), TokenEstimation::default());
        let ctx = egui::Context::default();
        while state.items.is_empty() && std::time::Instant::now() < deadline {
            state.update(&ctx, true);
            state.collect();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(state.items.len(), 2);
        assert!(
            state.full.is_empty(),
            "loading the overview must keep only previews, never full text"
        );
        state.expanded.insert(0);
        state.request_full(&egui::Context::default());
        assert_eq!(state.full[&0], Body::Loading);
        while state.full[&0] == Body::Loading && std::time::Instant::now() < deadline {
            state.collect();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(state.full[&0], Body::Text(long.clone()));
        // Reopen before a closing fold's retained loading line is released.
        state.full.insert(0, Body::Loading);
        state.request_full(&ctx);
        assert!(state.reader.is_some());
        while state.reader.is_some() && std::time::Instant::now() < deadline {
            state.collect();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(state.full[&0], Body::Text(long.clone()));
        assert!(!state.full.contains_key(&1), "a collapsed row is not loaded");
        verify_scrolled_selection(&mut state, &long);
        state.expanded.remove(&0);
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            draw_table(
                ui,
                &state.items,
                &mut state.expanded,
                &mut state.full,
                300.0,
                Palette::dark(),
                Language::English,
            );
        });
        output.textures_delta.clear();
        assert!(state.full.is_empty(), "collapsing releases the full text again");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_verbatim_preview_expands_without_rereading_the_file() {
        let root = crate::test_support::temp_dir("context-short-lazy");
        let message = "hi";
        let document = TranscriptDocument::new(vec![transcript::user_message(message, &[])]);
        transcript::save(&root.join("transcript.json"), &document).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut state = ContextState::default();
        state.set_context(Some(&root), TokenEstimation::default());
        let ctx = egui::Context::default();
        while state.items.is_empty() && std::time::Instant::now() < deadline {
            state.update(&ctx, true);
            state.collect();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].preview, message);
        assert!(state.full.is_empty(), "a closed short row keeps only its preview");
        state.expanded.insert(0);
        state.request_full(&egui::Context::default());
        assert!(state.reader.is_none());
        assert_eq!(state.full[&0], Body::Preview);
        for text in [" two words", "two  words", "two\nwords", &"中".repeat(161)] {
            assert!(!summarize(&transcript::user_message(text, &[])).complete);
        }
        state.set_context(None, TokenEstimation::default());
        assert!(state.full.is_empty() && state.reader.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn context_header_keeps_the_compact_top_inset_and_following_gap() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let mut icons = IconCache::new();
        let mut state = ContextState::default();
        state.set_context(Some(Path::new(".")), TokenEstimation::default());
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(520.0, 600.0))),
                ..Default::default()
            },
            |ui| {
                ui.set_width(520.0);
                draw(
                    ui,
                    &mut icons,
                    &mut state,
                    None,
                    TrimMode::Idle,
                    Palette::dark(),
                    Language::English,
                );
            },
        );
        output.textures_delta.clear();
        let title = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "The model's context" => Some((
                    text.pos.y + widgets::ink_bounds(&text.galley).center().y,
                    text.pos.y,
                    text.pos.y + text.galley.size().y,
                )),
                _ => None,
            })
            .expect("the Context title was not painted");
        let lede = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text().starts_with("0 items") => Some(text.pos.y),
                _ => None,
            })
            .expect("the Context summary was not painted");
        // The title's optical midline sits in the middle of the shared 24 px header row after
        // workbench_header::TOP_INSET.
        let expected_axis = workbench_header::TOP_INSET + workbench_header::ROW_HEIGHT * 0.5;
        assert!(
            (title.0 - expected_axis).abs() < 0.1,
            "Context title axis {} should be {expected_axis}",
            title.0
        );
        // The next block starts one 4 px item gap below the shared 24 px header row.
        let row_bottom = workbench_header::TOP_INSET + workbench_header::ROW_HEIGHT;
        assert!(
            (lede - row_bottom - 4.0).abs() < 0.01,
            "Context content starts at {lede}, expected {row_bottom} + 4"
        );
        assert!(title.1 >= workbench_header::TOP_INSET);
    }

    #[test]
    fn the_chinese_lede_uses_a_chinese_window_suffix() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let mut icons = IconCache::new();
        let mut state = ContextState::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(520.0);
            draw(
                ui,
                &mut icons,
                &mut state,
                Some(200_000),
                TrimMode::Idle,
                Palette::dark(),
                Language::Chinese,
            );
        });
        output.textures_delta.clear();
        let lede = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text().contains("项，约") => {
                    Some(text.galley.text().to_owned())
                }
                _ => None,
            })
            .expect("the Chinese lede was not painted");
        assert!(
            lede.contains("，共 200,000"),
            "the window suffix must be Chinese: {lede}"
        );
        assert!(
            !lede.contains(" of "),
            "an English suffix must not be spliced into Chinese: {lede}"
        );
    }

    #[test]
    fn the_context_table_header_shares_the_row_axis_and_the_token_column_left_edge() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        let mut item = summarize(&json!({"role":"assistant", "content":"Preview text"}));
        item.tokens = 1_000_000;
        let items = [item];
        let token_text = format_tokens(items[0].tokens);
        for width in [380.0_f32, 200.0] {
            let mut expanded = std::collections::HashSet::new();
            let mut full = FullText::default();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(width + 36.0);
                draw_table(
                    ui,
                    &items,
                    &mut expanded,
                    &mut full,
                    width,
                    Palette::dark(),
                    Language::English,
                );
            });
            output.textures_delta.clear();
            let find = |text: &str| {
                output
                    .shapes
                    .iter()
                    .find_map(|clipped| match &clipped.shape {
                        egui::Shape::Text(shape) if shape.galley.text() == text => Some((shape, clipped.clip_rect)),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("width {width}: {text:?} was not painted"))
            };
            let axis = |shape: &egui::epaint::TextShape| {
                shape.pos.y + widgets::text_band(&shape.galley).expect("one-line band").center()
            };
            let header = find("Tokens");
            let kind_header = find("Kind");
            let row_kind = find("The model");
            let row_tokens = find(&token_text);
            // Both are centred in the 28 px box; each label's clip rect is that box, so the axis
            // relative to the box top must agree across the header and the data row.
            let header_row_axis = axis(header.0) - header.1.top();
            let data_row_axis = axis(row_kind.0) - row_kind.1.top();
            assert!(
                (header_row_axis - data_row_axis).abs() < 0.01
                    && (header_row_axis - (axis(kind_header.0) - kind_header.1.top())).abs() < 0.01,
                "width {width}: header axis {header_row_axis} vs row axis {data_row_axis}"
            );
            let [kind_width, token_width, _] = table_columns(&ctx, width);
            let left = row_kind.0.pos.x + kind_width;
            assert!((header.0.pos.x - left).abs() < 0.01);
            assert!((row_tokens.0.pos.x - left).abs() < 0.01);
            assert!(row_tokens.0.galley.size().x + COLUMN_GAP <= token_width);
            assert!(!row_tokens.0.galley.elided);
            assert!((find("Preview").0.pos.x - left - token_width).abs() < 0.01);
        }
    }

    fn body_texts(output: &egui::FullOutput) -> Vec<String> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn an_expanded_row_folds_its_body_over_time_and_keeps_its_text_while_closing() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let mut items = vec![
            summarize(&json!({"role":"assistant", "content":[
                {"type":"output_text", "text":"the full body text ".repeat(12)}
            ]})),
            summarize(&json!({"role":"assistant", "content":[
                {"type":"output_text", "text":"second row ".repeat(6)}
            ]})),
        ];
        let mut occurrences = HashMap::new();
        for item in &mut items {
            item.identify(Id::unique("fold-session"), &mut occurrences);
        }
        let mut expanded = HashSet::new();
        let mut full = FullText::default();
        let mut now = 0.0_f64;
        // Steps one frame: returns the painted texts and where the second row's label sits.
        let mut run = |expanded: &mut HashSet<usize>, full: &mut FullText| {
            now += 0.02;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(336.0);
                    draw_table(ui, &items, expanded, full, 300.0, Palette::dark(), Language::English);
                },
            );
            let texts = body_texts(&output);
            let height = output
                .shapes
                .iter()
                .fold(0.0_f32, |bottom, clipped| match &clipped.shape {
                    egui::Shape::Text(text) if text.galley.job.text.starts_with("second row ") => {
                        bottom.max(text.pos.y)
                    }
                    _ => bottom,
                });
            output.textures_delta.clear();
            (texts, height)
        };
        // The loaded full text carries a marker the 160-character row preview never shows.
        const BODY: &str = "FULLBODY-MARKER the loaded full text FULLBODY-MARKER the loaded full text FULLBODY-MARKER the loaded full text FULLBODY-MARKER the loaded full text FULLBODY-MARKER the loaded full text FULLBODY-MARKER the loaded full text";
        // Closed: the second row sits right under the first; opening eases it down.
        let (_, closed_top) = run(&mut expanded, &mut full);
        expanded.insert(0);
        full.insert(0, Body::Text(BODY.to_owned()));
        let (mut texts, mut mid) = (Vec::new(), 0.0_f32);
        for _ in 0..4 {
            (texts, mid) = run(&mut expanded, &mut full);
        }
        assert!(
            mid > closed_top + 0.5,
            "the row below must be pushed down while the body eases open: closed {closed_top}, mid {mid}"
        );
        assert!(
            texts.iter().any(|text| text.contains("FULLBODY-MARKER")),
            "the expanded body must be painted mid-fold: {texts:?}"
        );
        let mut open_top = mid;
        for _ in 0..14 {
            (_, open_top) = run(&mut expanded, &mut full);
        }
        assert!(
            open_top > mid + 1.0,
            "the body keeps easing to its full height: mid {mid}, open {open_top}"
        );

        // Collapse: the body stays painted with its last text while its height eases out, and is
        // gone once the fold has finished.
        expanded.remove(&0);
        let (first_close, _) = run(&mut expanded, &mut full);
        assert!(
            first_close.iter().any(|text| text.contains("FULLBODY-MARKER")),
            "a closing row must keep its full text for the fade: {first_close:?}"
        );
        let mut closing_top = f32::INFINITY;
        for _ in 0..8 {
            let (_, height) = run(&mut expanded, &mut full);
            closing_top = closing_top.min(height);
        }
        assert!(
            closing_top < open_top - 1.0 && closing_top > closed_top,
            "the closing row eases back down instead of jumping: open {open_top}, interim min {closing_top}, closed {closed_top}"
        );
        let mut settled = Vec::new();
        let mut settled_top = 0.0;
        for _ in 0..20 {
            (settled, settled_top) = run(&mut expanded, &mut full);
        }
        assert!(
            (settled_top - closed_top).abs() < 0.01,
            "the row below returns to its closed place: {settled_top} vs {closed_top}"
        );
        assert!(
            !settled.iter().any(|text| text.contains("FULLBODY-MARKER")),
            "the closed body is released: {settled:?}"
        );
        assert!(full.is_empty(), "a settled fold must release the cached body too");
    }

    #[test]
    fn inserted_same_role_does_not_steal_an_expanded_row_even_with_the_same_preview() {
        let user = |suffix| summarize(&json!({"role":"user", "content": format!("{}{suffix}", "a".repeat(170))}));
        let mut state = ContextState {
            items: vec![user(1), user(2)],
            expanded: HashSet::from([1]),
            ..Default::default()
        };
        state.apply(Readout {
            items: vec![user(3), user(1), user(2)],
            chart: TokenChart::default(),
            full: FullText::new(),
            tokens: 123,
            stamp: None,
            path: PathBuf::new(),
            error: None,
        });
        assert_eq!(state.expanded, HashSet::from([2]));
    }

    #[test]
    fn large_overview_coalesces_atomic_saves_and_reopens_on_the_latest_revision() {
        let root = crate::test_support::temp_dir("large-context-watch");
        let path = root.join("transcript.json");
        let ctx = egui::Context::default();
        let mut state = ContextState::default();
        state.set_context(Some(&root), TokenEstimation::default());
        let text = "abcdefg".repeat(64);
        let mut doc = TranscriptDocument::new(
            (0..8192)
                .map(|i| json!({"role":"user", "content":format!("{i} {text}")}))
                .collect(),
        );
        let bytes = transcript::encode(&doc);
        barehand_core::paths::atomic_write(&path, bytes.as_bytes()).unwrap();
        let started = std::time::Instant::now();
        let mut worst = std::time::Duration::ZERO;
        let mut poll = |state: &mut ContextState, expected: &str| {
            loop {
                let now = std::time::Instant::now();
                state.update(&ctx, true);
                state.collect();
                worst = worst.max(now.elapsed());
                if state.items.first().is_some_and(|it| it.preview.starts_with(expected)) {
                    break;
                }
                assert!(started.elapsed() < std::time::Duration::from_secs(15));
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        poll(&mut state, "0 ");
        assert_eq!(state.items.len(), 8192);
        let read = started.elapsed();
        state.expanded.insert(5000);
        state.update(&ctx, true);
        for i in 0..16 {
            doc.items.truncate(1);
            doc.items[0]["content"] = json!(format!("revision-{i:02}"));
            barehand_core::paths::atomic_write(&path, transcript::encode(&doc).as_bytes()).unwrap();
        }
        poll(&mut state, "revision-15");
        assert!(state.full.is_empty() && state.expanded.is_empty());
        state.update(&ctx, false);
        barehand_core::paths::atomic_write(&path, bytes.as_bytes()).unwrap();
        poll(&mut state, "0 ");
        state.update(&ctx, false);
        eprintln!(
            "BH-LARGE: bytes={}, first={read:?}, total={:?}, max_poll={worst:?}",
            bytes.len(),
            started.elapsed()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_tracks_creation_replacement_hidden_edits_and_deletion() {
        let root = crate::test_support::temp_dir("context-watch");
        let path = root.join("transcript.json");
        let ctx = egui::Context::default();
        let mut state = ContextState::default();
        state.set_context(Some(&root), TokenEstimation::default());
        let wait = |state: &mut ContextState, expected: Option<&str>| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                state.update(&ctx, true);
                state.collect();
                if match expected {
                    Some(text) => state.items.first().is_some_and(|item| item.preview == text),
                    None => state.error.is_some() && state.items.is_empty(),
                } {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "waiting for {expected:?}");
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        let write = |text: &str| {
            transcript::save(
                &path,
                &TranscriptDocument::new(vec![transcript::user_message(text, &[])]),
            )
            .unwrap()
        };
        wait(&mut state, None);
        let missing = state.error.as_ref().unwrap();
        assert_eq!(missing.message(Language::Chinese), "对话记录尚未写入。");
        assert_eq!(
            missing.message(Language::English),
            "The transcript has not been written yet."
        );
        write("first");
        wait(&mut state, Some("first"));
        state.expanded.insert(0);
        state.request_full(&ctx);
        write("other");
        wait(&mut state, Some("other"));
        assert_eq!(state.full[&0], Body::Preview);
        state.update(&ctx, false);
        assert!(!state.watch.running());
        write("third");
        wait(&mut state, Some("third"));
        assert_eq!(state.full[&0], Body::Preview);
        std::fs::remove_file(&path).unwrap();
        wait(&mut state, None);
        assert!(state.full.is_empty());
        state.set_context(None, TokenEstimation::default());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_row_closed_while_loading_keeps_its_loading_line_until_the_fold_ends() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let items = vec![summarize(&json!({"role":"assistant", "content":[
            {"type":"output_text", "text":"preview marker body text"}
        ]}))];
        let mut expanded = HashSet::new();
        expanded.insert(0);
        let mut full = FullText::from([(0, Body::Loading)]);
        let mut now = 0.0_f64;
        let mut run = |expanded: &mut HashSet<usize>, full: &mut FullText| {
            now += 0.02;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(336.0);
                    draw_table(ui, &items, expanded, full, 300.0, Palette::dark(), Language::English);
                },
            );
            let texts = body_texts(&output);
            output.textures_delta.clear();
            texts
        };
        let loading_label = t(Language::English, "Loading the full text…", "正在加载全文…");
        for _ in 0..8 {
            let texts = run(&mut expanded, &mut full);
            assert!(texts.iter().any(|text| text == loading_label), "{texts:?}");
        }

        // A closing fold must keep painting its original loading line.
        expanded.remove(&0);
        let fold = Id::unique(("context-row-body", items[0].key)).with("progress");
        let first_close = run(&mut expanded, &mut full);
        assert!(
            first_close.iter().any(|text| text == loading_label),
            "first closing frame must keep the loading line: {first_close:?}"
        );
        assert!(
            !barehand_ui::motion::fraction_at_rest(&ctx, fold, 0.0),
            "the fold is mid-close, not snapping shut"
        );
        for _ in 0..4 {
            let _ = run(&mut expanded, &mut full);
            if !barehand_ui::motion::fraction_at_rest(&ctx, fold, 0.0) {
                // While the fold is still easing out, the retained body is still the loading line
                // (never swapped back to the short preview mid-fade), even though the front-loaded
                // ease curve has already clipped the painted label to a sliver.
                assert_eq!(full[&0], Body::Loading);
            }
        }
        for _ in 0..20 {
            let texts = run(&mut expanded, &mut full);
            if barehand_ui::motion::fraction_at_rest(&ctx, fold, 0.0) {
                assert!(
                    !texts.iter().any(|text| text == loading_label),
                    "the loading line is released once the fold closes: {texts:?}"
                );
                assert!(full.is_empty());
                return;
            }
        }
        panic!("the closing fold never reached rest");
    }
}
